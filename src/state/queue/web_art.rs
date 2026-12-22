//! Optional page artwork for a queue add. Never forward the page request's
//! cookies, media headers or thumbnail URL to the room.
use crate::media::ProbedLink;
use std::{io::Cursor, sync::mpsc, time::Duration};

pub(crate) struct WebArt {
    pub link: ProbedLink,
    pub result: mpsc::Receiver<String>,
}

impl WebArt {
    pub fn start(
        link: ProbedLink,
        url: String,
        cached: Option<std::sync::Arc<[u8]>>,
        wake: Option<rune::Waker>,
    ) -> Self {
        let (send, result) = mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("starsync-queue-art".into())
            .spawn(move || {
                let thumb = match cached {
                    Some(bytes) => encode(&bytes),
                    None => fetch(&url).as_deref().and_then(encode),
                }.unwrap_or_default();
                let _ = send.send(thumb);
                if let Some(wake) = wake {
                    wake();
                }
            });
        Self { link, result }
    }
}

fn fetch(url: &str) -> Option<Vec<u8>> {
    let address = url::Url::parse(url).ok()?;
    if !matches!(address.scheme(), "http" | "https")
        || !address.username().is_empty()
        || address.password().is_some()
    {
        return None;
    }
    static AGENT: std::sync::LazyLock<ureq::Agent> = std::sync::LazyLock::new(|| {
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(3)))
            .user_agent("Starsync/0.1")
            .build()
            .new_agent()
    });
    crate::state::avatars::fetch(&AGENT, address.as_str()).ok()
}

fn encode(bytes: &[u8]) -> Option<String> {
    if bytes.len() > crate::state::avatars::MAX_AVATAR_FETCH_BYTES {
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
    let image = reader.decode().ok()?;
    // Re-encode even small images to strip embedded metadata.
    for edge in [640, 320] {
        let small = image.thumbnail(edge, edge).to_rgb8();
        let mut buf = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 82)
            .encode_image(&small)
            .ok()?;
        if buf.len() <= starsync_core::constants::MAX_POSTER_BYTES as usize {
            return Some(super::base64_encode(&buf));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_unusable_art() {
        assert!(fetch("file:///tmp/a.png").is_none());
        assert!(fetch("https://user:pass@example.invalid/a.jpg").is_none());
        assert!(encode(b"<html>not a thumbnail").is_none());
        assert!(encode(&vec![1; (1 << 20) + 1]).is_none());
    }
    #[test]
    fn page_picture_becomes_a_bounded_jpeg() {
        let data = encode(&crate::demo_art_png()).unwrap();
        assert!(data.starts_with("/9j/"));
        assert!(
            data.len() <= ((starsync_core::constants::MAX_POSTER_BYTES as usize).div_ceil(3) * 4)
        );
    }
}
