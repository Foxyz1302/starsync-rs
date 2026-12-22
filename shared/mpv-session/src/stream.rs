use mpv_engine::Engine;
use std::time::{Duration, Instant};

fn valid_header(name: &str, value: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^`|~".contains(&b))
        && !value.bytes().any(|b| b.is_ascii_control() && b != b'\t')
}

pub(super) fn set_headers(engine: &Engine, headers: &[(String, String)]) -> Result<(), String> {
    for (name, value) in headers {
        if !valid_header(name, value) {
            return Err("Invalid stream header".into());
        }
        // Append a single literal item. The string property parser splits on commas.
        engine
            .command(
                "change-list",
                &["http-header-fields", "append", &format!("{name}: {value}")],
            )
            .map_err(|_| "Cannot set stream header".to_string())?;
    }
    Ok(())
}

// Adaptive streams can change resolution without a new file-loaded event.
#[derive(Default)]
pub(super) struct SourceSize {
    pub size: Option<(u32, u32)>,
    sampled: Option<Instant>,
}

impl SourceSize {
    pub fn refresh(&mut self, engine: &Engine) -> bool {
        self.sample(Instant::now(), || {
            let w = engine.get_property::<i64>("dwidth").ok()?;
            let h = engine.get_property::<i64>("dheight").ok()?;
            Some((w.try_into().ok()?, h.try_into().ok()?))
        })
    }

    fn sample(&mut self, now: Instant, read: impl FnOnce() -> Option<(u32, u32)>) -> bool {
        if self
            .sampled
            .is_some_and(|t| now.duration_since(t) < Duration::from_millis(500))
        {
            return false;
        }
        if self.size.is_some() {
            self.sampled = Some(now);
        }
        let Some(size) = read() else { return false };
        if size.0 == 0 || size.1 == 0 || self.size == Some(size) {
            return false;
        }
        self.size = Some(size);
        self.sampled = Some(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_allow_lists_but_reject_controls_and_bad_names() {
        assert!(valid_header("Accept", "video/mp4, video/webm"));
        for name in ["", "X:Bad", "X Bad", "X\r", "X,Bad"] {
            assert!(!valid_header(name, "value"));
        }
        for value in ["a\r\nX: b", "a\nb", "a\0", "a\r", "a\x7f"] {
            assert!(!valid_header("X", value));
        }
    }

    #[test]
    fn adaptive_size_tracks_changes_and_keeps_last_good_sample() {
        let mut source = SourceSize::default();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        assert!(!source.sample(at(0), || None));
        assert!(source.sample(at(1), || Some((640, 360))));
        assert!(!source.sample(at(10), || panic!("polled too soon")));
        assert!(source.sample(at(600), || Some((1920, 1080))));
        assert!(!source.sample(at(1200), || Some((0, 0))));
        assert_eq!(source.size, Some((1920, 1080)));
        assert!(!source.sample(at(1800), || Some((1920, 1080))));
        assert!(source.sample(at(2400), || Some((640, 360))));
    }
}
