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
    id: i64,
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
fn picture(bytes: &[u8], banner: bool) -> Option<Vec<u8>> {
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
    let (edge, cap) = if banner {
        (1280, MAX_BANNER_BYTES)
    } else {
        (640, MAX_POSTER_BYTES)
    };
    for bound in [edge, edge / 2] {
        let scaled = img
            .thumbnail(bound.min(img.width()), bound.min(img.height()))
            .to_rgb8();
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85)
            .encode_image(&scaled)
            .ok()?;
        if out.len() <= cap as usize {
            return Some(out);
        }
    }
    None
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn jellyfin(account: AccountSnap, id: &str) -> Pictures {
    let timeout = Duration::from_secs(5);
    let client = JellyfinClient::with_auth(
        &account.base_url,
        account.client_info,
        Some(account.token),
        Some(account.user_id),
        timeout,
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
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .max_redirects(0)
        .build()
        .new_agent();
    let fetch = |r: ImageRef, wide: bool| {
        if !valid_id(&r.item_id) {
            return None;
        }
        let url = client.image_url(&r, wide.then_some(1280), (!wide).then_some(450), 85);
        let mut req = agent.get(&url);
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
        self.send_art_pair(job.id, poster, pictures.banner);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        }
    }
}
