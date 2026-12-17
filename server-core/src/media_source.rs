// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/media_source.rs
//! Media sources: port of `packages/core/lib/src/media_source.dart`.
//!
//! `MediaSource` is what a player host reads local media through: a total
//! size, a display name, ranged reads and a close. Dart's methods are
//! futures only because Dart local-file IO is async; the port is
//! synchronous (`std::fs`), so callers wrap it in `spawn_blocking` if they
//! must not block.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;

/// Where media bytes come from: a length and ranged reads, plus a name to
/// show. Object safe (usable as `Box<dyn MediaSource>`); IO errors surface
/// as `std::io::Result`, like Dart's future errors.
pub trait MediaSource {
    /// Total length in bytes.
    fn size(&self) -> std::io::Result<u64>;

    /// The name shown to the user: the file's own name, no directory.
    fn display_name(&self) -> String;

    /// Up to `length` bytes at `start` (fewer at the end of the file,
    /// possibly none past it), like Dart's `RandomAccessFile.read`.
    fn read(&mut self, start: u64, length: usize) -> std::io::Result<Vec<u8>>;

    /// Closes the underlying handle; a later read opens it again.
    fn close(&mut self);
}

/// A local file, read through one cached handle.
pub struct FileMediaSource {
    pub file: PathBuf,
    handle: Option<File>,
}

impl FileMediaSource {
    pub fn new(file: impl Into<PathBuf>) -> Self {
        Self {
            file: file.into(),
            handle: None,
        }
    }
}

impl MediaSource for FileMediaSource {
    fn size(&self) -> std::io::Result<u64> {
        fs::metadata(&self.file).map(|m| m.len())
    }

    fn display_name(&self) -> String {
        self.file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    fn read(&mut self, start: u64, length: usize) -> std::io::Result<Vec<u8>> {
        if self.handle.is_none() {
            self.handle = Some(File::open(&self.file)?);
        }
        let handle = self.handle.as_mut().expect("handle just opened");
        handle.seek(SeekFrom::Start(start))?;
        let mut out = vec![0u8; length];
        let mut filled = 0;
        while filled < length {
            let n = handle.read(&mut out[filled..])?;
            if n == 0 {
                break; // end of file: Dart's `read` returns fewer bytes
            }
            filled += n;
        }
        out.truncate(filled);
        Ok(out)
    }

    fn close(&mut self) {
        self.handle = None; // the File closes when dropped
    }
}

/// A parsed HTTP `Range` request against a resource of [`RangeRequest::size`]
/// bytes. [`RangeRequest::end`] is inclusive, `None` for an open-ended
/// (`bytes=N-`) or suffix (`bytes=-N`) request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeRequest {
    pub start: i64,
    pub end: Option<i64>,
    pub size: i64,
}

impl RangeRequest {
    /// The bytes this request wants: `(end ?? size - 1) - start + 1`.
    pub fn content_length(&self) -> i64 {
        (self.end.unwrap_or(self.size - 1)) - self.start + 1
    }

    /// The `content-range` response header value.
    pub fn content_range(&self) -> String {
        format!(
            "bytes {}-{}/{}",
            self.start,
            self.end.unwrap_or(self.size - 1),
            self.size
        )
    }

    /// Parses a `Range` header; `None` (a full 200) when the header is
    /// missing, empty, malformed or unsatisfiable.
    pub fn parse(header: Option<&str>, size: i64) -> Option<Self> {
        let header = header?;
        if header.is_empty() {
            return None;
        }
        let value = header.trim();
        let spec = value.strip_prefix("bytes=")?;
        if let Some(rest) = spec.strip_prefix('-') {
            // `bytes=-N`: the last N bytes, clamped to the resource.
            let suffix = rest.parse::<i64>().ok()?;
            if suffix <= 0 {
                return None;
            }
            let start = (size - suffix).max(0).min(size);
            return Some(Self {
                start,
                end: None,
                size,
            });
        }
        let parts: Vec<&str> = spec.split('-').collect();
        if parts.len() != 2 {
            return None;
        }
        let start = parts[0].trim().parse::<i64>().ok()?;
        if start < 0 || start >= size {
            return None;
        }
        if parts[1].trim().is_empty() {
            return Some(Self {
                start,
                end: None,
                size,
            });
        }
        let end = parts[1].trim().parse::<i64>().ok()?;
        if end < start {
            return None;
        }
        let end = end.max(0).min(size - 1);
        Some(Self {
            start,
            end: Some(end),
            size,
        })
    }
}

/// The response content type for a media file name (unknown extensions are
/// a generic byte stream).
pub fn content_type_for_file(filename: &str) -> &'static str {
    let ext = match filename.rfind('.') {
        Some(dot) => filename[dot..].to_lowercase(),
        None => String::new(),
    };
    match ext.as_str() {
        ".mkv" => "video/x-matroska",
        ".mp4" | ".m4v" => "video/mp4",
        ".webm" => "video/webm",
        ".avi" => "video/x-msvideo",
        ".mov" => "video/quicktime",
        ".ts" => "video/mp2t",
        ".mp3" => "audio/mpeg",
        ".mka" => "audio/x-matroska",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Port of the RangeRequest group in packages/core/test/core_test.dart.
    #[test]
    fn range_open_ended() {
        let r = RangeRequest::parse(Some("bytes=100-"), 1000).unwrap();
        assert_eq!(r.start, 100);
        assert_eq!(r.end, None);
        assert_eq!(r.content_length(), 900);
    }

    #[test]
    fn range_closed() {
        let r = RangeRequest::parse(Some("bytes=0-99"), 1000).unwrap();
        assert_eq!(r.content_length(), 100);
        assert_eq!(r.content_range(), "bytes 0-99/1000");
    }

    #[test]
    fn range_suffix_maps_to_tail() {
        let r = RangeRequest::parse(Some("bytes=-500"), 1000).unwrap();
        assert_eq!(r.start, 500);
        assert_eq!(r.content_length(), 500);
    }

    #[test]
    fn range_missing_header_returns_none() {
        assert_eq!(RangeRequest::parse(None, 1000), None);
        assert_eq!(RangeRequest::parse(Some(""), 1000), None);
        assert_eq!(RangeRequest::parse(Some("   "), 1000), None);
    }

    #[test]
    fn range_out_of_range_start_rejected() {
        assert_eq!(RangeRequest::parse(Some("bytes=5000-6000"), 1000), None);
    }

    // Edge cases.
    #[test]
    fn range_suffix_larger_than_size_clamps_to_zero() {
        let r = RangeRequest::parse(Some("bytes=-5000"), 1000).unwrap();
        assert_eq!(r.start, 0);
        assert_eq!(r.content_length(), 1000);
    }

    #[test]
    fn range_suffix_zero_or_negative_rejected() {
        assert_eq!(RangeRequest::parse(Some("bytes=-0"), 1000), None);
        assert_eq!(RangeRequest::parse(Some("bytes=--5"), 1000), None);
    }

    #[test]
    fn range_end_clamped_to_size() {
        let r = RangeRequest::parse(Some("bytes=0-9999"), 1000).unwrap();
        assert_eq!(r.end, Some(999));
        assert_eq!(r.content_length(), 1000);
        assert_eq!(r.content_range(), "bytes 0-999/1000");
    }

    #[test]
    fn range_end_before_start_rejected() {
        assert_eq!(RangeRequest::parse(Some("bytes=500-100"), 1000), None);
    }

    #[test]
    fn range_malformed_rejected() {
        assert_eq!(RangeRequest::parse(Some("bytes=0-5,10-15"), 1000), None);
        assert_eq!(RangeRequest::parse(Some("bytes=5"), 1000), None);
        assert_eq!(RangeRequest::parse(Some("bytes=abc-9"), 1000), None);
        assert_eq!(RangeRequest::parse(Some("items=0-5"), 1000), None);
        assert_eq!(RangeRequest::parse(Some("bytes=-"), 1000), None);
        assert_eq!(RangeRequest::parse(Some("bytes=0-9"), 0), None);
    }

    #[test]
    fn range_last_byte() {
        let r = RangeRequest::parse(Some("bytes=999-"), 1000).unwrap();
        assert_eq!(r.content_length(), 1);
        assert_eq!(r.content_range(), "bytes 999-999/1000");
    }

    // Port of the content-type expectations in
    // packages/server/test/media_endpoint_test.dart, plus the rest of the
    // table.
    #[test]
    fn content_types() {
        assert_eq!(content_type_for_file("x.MKV"), "video/x-matroska");
        assert_eq!(content_type_for_file("x.mp4"), "video/mp4");
        assert_eq!(content_type_for_file("x.m4v"), "video/mp4");
        assert_eq!(content_type_for_file("x.webm"), "video/webm");
        assert_eq!(content_type_for_file("x.avi"), "video/x-msvideo");
        assert_eq!(content_type_for_file("x.mov"), "video/quicktime");
        assert_eq!(content_type_for_file("x.ts"), "video/mp2t");
        assert_eq!(content_type_for_file("x.TS"), "video/mp2t");
        assert_eq!(content_type_for_file("x.mp3"), "audio/mpeg");
        assert_eq!(content_type_for_file("x.mka"), "audio/x-matroska");
        assert_eq!(
            content_type_for_file("x.unknown"),
            "application/octet-stream"
        );
        assert_eq!(content_type_for_file("noext"), "application/octet-stream");
        assert_eq!(
            content_type_for_file("archive.mp4.bak"),
            "application/octet-stream"
        );
    }

    #[test]
    fn file_media_source_reads_ranges_and_reopens_after_close() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("Episode 06.mkv");
        std::fs::write(&path, b"abcdefghij")?;

        let mut s = FileMediaSource::new(&path);
        assert_eq!(s.size()?, 10);
        assert_eq!(s.display_name(), "Episode 06.mkv");
        assert_eq!(s.read(2, 3)?.as_slice(), b"cde");
        assert_eq!(s.read(8, 5)?.as_slice(), b"ij"); // short read at the end
        assert_eq!(s.read(10, 4)?.as_slice(), b""); // at EOF
        assert_eq!(s.read(0, 10)?.as_slice(), b"abcdefghij");
        s.close();
        assert_eq!(s.read(1, 2)?.as_slice(), b"bc"); // reopens the handle
        Ok(())
    }

    #[test]
    fn file_media_source_is_object_safe() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.mp4");
        std::fs::write(&path, b"xyz").unwrap();
        let mut s: Box<dyn MediaSource> = Box::new(FileMediaSource::new(&path));
        assert_eq!(s.display_name(), "a.mp4");
        assert_eq!(s.size().unwrap(), 3);
        assert_eq!(s.read(0, 3).unwrap().as_slice(), b"xyz");
        s.close();
    }
}
