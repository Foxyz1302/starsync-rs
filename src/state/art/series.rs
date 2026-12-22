//! Resolve artwork for an accepted swap, including queue promotions that
//! bypass the library UI. Source URLs and account details stay on this side.
use super::{ArtKind, PendingArt, State};
use crate::{
    files::anilist,
    jellyfin::{AccountSnap, client::JellyfinClient},
};
use starsync_core::{
    ImageRef, ImageType, ItemKind,
    constants::{MAX_BANNER_BYTES, MAX_POSTER_BYTES},
};
use std::{
    io::{Cursor, Read},
    path::PathBuf,
    sync::mpsc,
    time::Duration,
};

#[derive(Default)]
struct Pictures {
    poster: Option<Vec<u8>>,
    banner: Option<Vec<u8>>,
}

pub(crate) struct Job {
    pub(super) id: i64,
    receive: mpsc::Receiver<Pictures>,
    fallback: Option<PendingArt>,
}

enum Source {
    Jellyfin(AccountSnap, String),
    AniList {
        cover: Option<String>,
        banner: Option<String>,
        dir: PathBuf,
    },
}

// Decode under allocation limits, strip metadata and enforce each wire limit.
// Resolution is chosen adaptively as high as the wire byte cap allows:
// try the largest edge first, easing JPEG quality before stepping the
// edge down (a small source is never upscaled).
pub(super) fn picture(bytes: &[u8], banner: bool) -> Option<Vec<u8>> {
    use image::ImageEncoder as _;
    if bytes.len() > 4 << 20 {
        return None;
    }
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 << 20);
    reader.limits(limits);
    let img = reader.decode().ok()?;
    let (edges, cap): (&[u32], i64) = if banner {
        (&[2560, 1920, 1280, 640], MAX_BANNER_BYTES)
    } else {
        (&[960, 640, 320], MAX_POSTER_BYTES)
    };
    const QUALITIES: [u8; 4] = [85, 80, 72, 60];
    let mut last_dims: Option<(u32, u32)> = None;
    for &bound in edges {
        let scaled = img
            .thumbnail(bound.min(img.width()), bound.min(img.height()))
            .to_rgb8();
        let dims = (scaled.width(), scaled.height());
        if last_dims == Some(dims) {
            continue;
        }
        last_dims = Some(dims);
        for &quality in &QUALITIES {
            let mut out = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality)
                .encode_image(&scaled)
                .ok()?;
            if out.len() <= cap as usize {
                return Some(out);
            }
        }
    }
    None
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn jellyfin(account: AccountSnap, id: &str) -> Pictures {
    const TIMEOUT: Duration = Duration::from_secs(5);
    let client = JellyfinClient::with_auth(
        &account.base_url,
        account.client_info,
        Some(account.token),
        Some(account.user_id),
        TIMEOUT,
    );
    let Some(item) = client.item(id).ok().filter(|i| i.id == id) else {
        return Pictures::default();
    };
    let mut poster = item
        .series_id
        .as_ref()
        .zip(item.series_primary_image_tag.as_ref())
        .filter(|(sid, tag)| valid_id(sid) && !tag.is_empty())
        .map(|(sid, tag)| ImageRef::new(sid.clone(), ImageType::Primary, tag.clone()));
    let mut banner = item
        .image(ImageType::Backdrop)
        .or_else(|| item.own_image(ImageType::Banner, 0));
    if (poster.is_none() || banner.is_none())
        && let Some(sid) = item.series_id.as_deref().filter(|v| valid_id(v))
        && let Ok(series) = client.item(sid)
        && series.id == sid
        && series.kind() == ItemKind::Series
    {
        poster = poster.or_else(|| series.image(ImageType::Primary));
        banner = banner
            .or_else(|| series.image(ImageType::Backdrop))
            .or_else(|| series.own_image(ImageType::Banner, 0));
    }
    // Only authenticate requests built for this account's own server.
    static AGENT: std::sync::LazyLock<ureq::Agent> = std::sync::LazyLock::new(|| {
        ureq::Agent::config_builder()
            .timeout_global(Some(TIMEOUT))
            .max_redirects(0)
            .build()
            .new_agent()
    });
    let fetch = |r: ImageRef, wide: bool| {
        if !valid_id(&r.item_id) {
            return None;
        }
        let url = client.image_url(&r, wide.then_some(2560), (!wide).then_some(960), 85);
        let mut req = AGENT.get(&url);
        for (name, value) in client.auth_headers() {
            req = req.header(name, value);
        }
        let mut response = req.call().ok()?;
        let mut bytes = Vec::new();
        response
            .body_mut()
            .as_reader()
            .take((4 << 20) + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        picture(&bytes, wide)
    };
    Pictures {
        poster: poster
            .and_then(|r| fetch(r, false))
            .or_else(|| fetch(item.image(ImageType::Primary)?, false)),
        banner: banner.and_then(|r| fetch(r, true)),
    }
}

impl State {
    fn series_source(&self) -> Option<Source> {
        let side = self.sync.as_ref()?;
        let media = side.coord.last_state()?.media.as_ref()?;
        if let Some(jf) = &media.jellyfin {
            if !valid_id(&jf.item_id)
                || crate::state::lock(self.jellyfin_accounts.as_ref()?)
                    .account(&jf.server_id)?
                    .expired
            {
                return None;
            }
            return Some(Source::Jellyfin(
                self.account_snap(&jf.server_id)?,
                jf.item_id.clone(),
            ));
        }
        // Never search for a filename or follow a URL from a room frame.
        // Match the public ID to this install's selected season or pin.
        let id = media.ref_.as_ref()?.get("anilistId")?.as_u64()?;
        let entry = self.identification.art_entry(id)?;
        Some(Source::AniList {
            cover: entry.cover.clone(),
            banner: entry.banner.clone(),
            dir: self.anilist_cache.clone(),
        })
    }

    pub(crate) fn start_series_art(&mut self, id: i64) {
        let Some(source) = self.series_source() else {
            return;
        };
        let (tx, receive) = mpsc::channel();
        let wake = self.waker.clone();
        std::thread::spawn(move || {
            let pictures = match source {
                Source::Jellyfin(account, item) => jellyfin(account, &item),
                Source::AniList { cover, banner, dir } => {
                    let get = |url: String, wide| picture(&anilist::artwork(&url, &dir)?, wide);
                    Pictures {
                        poster: cover.and_then(|url| get(url, false)),
                        banner: banner.and_then(|url| get(url, true)),
                    }
                }
            };
            if tx.send(pictures).is_ok()
                && let Some(wake) = wake
            {
                wake();
            }
        });
        let fallback = self
            .pending_art
            .take_if(|p| p.after < id && p.triggered.is_none());
        self.series_art = Some(Job {
            id,
            receive,
            fallback,
        });
    }

    pub(super) fn poll_series_art(&mut self) -> bool {
        let Some(job) = self.series_art.as_ref() else {
            return false;
        };
        let pictures = match job.receive.try_recv() {
            Ok(value) => value,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => Pictures::default(),
        };
        let job = self.series_art.take().unwrap();
        if super::state_media_changed(&self.sync, job.id) {
            return false;
        }
        if pictures.poster.is_none() && pictures.banner.is_none() {
            if self.pending_art.is_none() {
                self.pending_art = job.fallback;
            }
            return false;
        }
        let poster = pictures.poster.or_else(|| match job.fallback?.kind {
            ArtKind::Given(bytes) if bytes.len() <= MAX_POSTER_BYTES as usize => Some(bytes),
            ArtKind::FilePath(path) => self
                .thumb_bytes
                .get(&path)
                .filter(|b| b.len() <= MAX_POSTER_BYTES as usize)
                .cloned(),
            _ => None,
        });
        if let Some(side) = &self.sync {
            self.jf_art_handled = Some((side.coord.own_member_id().to_owned(), job.id));
        }
        self.send_art_pair(job.id, poster, pictures.banner);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern_png(w: u32, h: u32, noisy: bool) -> Vec<u8> {
        use image::ImageEncoder as _;
        let img = image::RgbImage::from_fn(w, h, |x, y| {
            if noisy {
                let n = x.wrapping_mul(2654435761) ^ y.wrapping_mul(2246822519);
                image::Rgb([(n & 255) as u8, ((n >> 8) & 255) as u8, ((n >> 16) & 255) as u8])
            } else {
                let r = (x * 255 / w.max(1)) as u8;
                let g = (y * 255 / h.max(1)) as u8;
                let stripe = if ((x + y) / 16) % 2 == 0 { 40 } else { 0 } as u8;
                image::Rgb([r, g.saturating_add(stripe), 180])
            }
        });
        let mut out = Vec::new();
        image::codecs::png::PngEncoder::new(&mut out)
            .write_image(img.as_raw(), w, h, image::ExtendedColorType::Rgb8)
            .expect("pattern png encodes");
        out
    }

    #[test]
    fn bound_images_and_reject_invalid_art() {
        assert!(picture(b"not a picture", true).is_none());
        assert!(picture(&vec![0; (4 << 20) + 1], false).is_none());
        let data = crate::demo_art_png();
        for wide in [true, false] {
            let jpeg = picture(&data, wide).unwrap();
            assert_eq!(
                image::guess_format(&jpeg).unwrap(),
                image::ImageFormat::Jpeg
            );
            assert!(
                jpeg.len()
                    <= if wide {
                        MAX_BANNER_BYTES
                    } else {
                        MAX_POSTER_BYTES
                    } as usize
            );
            // Small sources are never upscaled.
            let decoded = image::load_from_memory(&jpeg).unwrap();
            assert_eq!((decoded.width(), decoded.height()), (120, 180));
        }
    }

    #[test]
    fn banner_and_poster_encode_at_the_highest_resolution_the_wire_caps_allow() {
        // A detailed 2560×1440 source fits the banner cap at the top
        // ladder edge (old code stopped at 1280 wide).
        let banner_src = pattern_png(2560, 1440, false);
        if let Some(jpeg) = picture(&banner_src, true) {
            assert!(jpeg.len() <= MAX_BANNER_BYTES as usize);
            let decoded = image::load_from_memory(&jpeg).unwrap();
            assert!(
                decoded.width() > 1280,
                "banner stayed at {}x{} instead of using the higher ladder",
                decoded.width(),
                decoded.height()
            );
            assert!(decoded.width().max(decoded.height()) <= 2560);
        }
        // Heavy detail falls down the ladder but always lands within
        // the banner cap.
        let noisy_src = pattern_png(1280, 720, true);
        let jpeg = picture(&noisy_src, true).expect("noisy banner still encodes under cap");
        assert!(jpeg.len() <= MAX_BANNER_BYTES as usize);
        let decoded = image::load_from_memory(&jpeg).unwrap();
        assert!(decoded.width().max(decoded.height()) <= 2560);
        // Poster: 2:3 1200×1800 source encodes up to 640×960 (old cap
        // 427×640) within MAX_POSTER_BYTES.
        let poster_src = pattern_png(1200, 1800, false);
        let jpeg = picture(&poster_src, false).expect("poster encodes");
        assert!(jpeg.len() <= MAX_POSTER_BYTES as usize);
        let decoded = image::load_from_memory(&jpeg).unwrap();
        assert!(decoded.width() <= 640 && decoded.height() <= 960);
        assert_eq!(decoded.height(), 960, "poster uses the 960-edge cap");
    }

    #[test]
    fn jellyfin_fetch_caps_request_high_resolution_sources() {
        // The sender fetch URLs must ask for enough detail for the
        // picture ladder above (poster maxHeight 960, banner maxWidth 2560).
        use std::io::{BufRead as _, BufReader, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let paths = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let paths_srv = std::sync::Arc::clone(&paths);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_srv = std::sync::Arc::clone(&stop);
        let poster_png = pattern_png(32, 48, false);
        let banner_png = pattern_png(64, 36, false);
        let poster_srv = poster_png.clone();
        let banner_srv = banner_png.clone();
        let server = std::thread::spawn(move || {
            while !stop_srv.load(std::sync::atomic::Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut line = String::new();
                        let _ = reader.read_line(&mut line);
                        loop {
                            let mut h = String::new();
                            if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" || h == "\n" {
                                break;
                            }
                        }
                        let target = line.split_whitespace().nth(1).unwrap_or("").to_owned();
                        let path = target.split('?').next().unwrap_or("").to_owned();
                        paths_srv.lock().unwrap().push(target.clone());
                        let (ctype, body): (&str, Vec<u8>) = match path.as_str() {
                            "/Items/ep1" => (
                                "application/json",
                                r#"{"Id":"ep1","Name":"Ep 1","Type":"Episode","SeriesId":"show1","SeriesPrimaryImageTag":"seriesTag","ImageTags":{"Primary":"stillTag"},"BackdropImageTags":["backdropTag"]}"#.as_bytes().to_vec(),
                            ),
                            "/Items/show1/Images/Primary" => ("image/png", poster_srv.clone()),
                            "/Items/ep1/Images/Backdrop/0" => ("image/png", banner_srv.clone()),
                            _ => ("application/json", b"{}".to_vec()),
                        };
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(&body);
                        let _ = stream.flush();
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2))
                    }
                    Err(_) => break,
                }
            }
        });
        let snap = AccountSnap {
            server_id: "srv1".to_owned(),
            base_url: format!("http://{addr}"),
            token: "T".to_owned(),
            user_id: "u1".to_owned(),
            client_info: crate::jellyfin::AccountsStore::ephemeral().client_info(),
        };
        let pictures = jellyfin(snap, "ep1");
        assert!(pictures.poster.is_some(), "poster fetched");
        assert!(pictures.banner.is_some(), "banner fetched");
        stop.store(true, std::sync::atomic::Ordering::Release);
        let _ = std::net::TcpStream::connect(addr);
        server.join().unwrap();
        let paths = paths.lock().unwrap().clone();
        let poster = paths.iter().find(|p| p.contains("/Items/show1/Images/Primary")).expect("poster path");
        assert!(poster.contains("maxHeight=960"), "poster asks 960 height: {poster}");
        let banner = paths.iter().find(|p| p.contains("/Items/ep1/Images/Backdrop/0")).expect("banner path");
        assert!(banner.contains("maxWidth=2560"), "banner asks 2560 width: {banner}");
    }
}
