// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/tests/relay_fetch_unit.rs
#![allow(clippy::all)]
//! Unit tests for the server-fetch relay mode's wire-facing rules
//! (`relay_fetch.rs`, SRV-16): the URL and open-server refusals with their
//! exact messages, the name sanitizer, and the swapper's failure text.
//! The fetch state machine itself is covered by `#[cfg(test)]` tests inside
//! `relay_fetch.rs` (with fake transports and buffers); these here use only
//! the module's public API, so they also pin that surface.

use std::time::Duration;

use starsync_core::link_probe::{NOT_A_VIDEO_PAGE_TEXT, play_error_text};
use starsync_core::protocol::ErrCode;
use starsync_core::yt_dlp::YtDlp;
use starsync_server::relay_fetch::{
    FETCH_FAIL_COOKIES, FETCH_FAIL_HEAD, FETCH_NEEDS_HTTPS_URL, FETCH_NEEDS_PASSWORD,
    check_server_fetch, fetch_fail_text, parse_fetch_url, sanitize_media_name,
};

#[test]
fn only_http_s_urls_with_a_host_are_fetched() {
    assert_eq!(FETCH_NEEDS_HTTPS_URL, "relay fetch needs an http(s) url");
    assert_eq!(FETCH_NEEDS_PASSWORD, "server fetch needs a server password");
    // Valid: parsed and normalized (scheme/host case, default port).
    let ok = parse_fetch_url(Some("HTTP://Example.COM:80/a/b.mkv?api_key=KEY")).unwrap();
    assert_eq!(ok.as_str(), "http://example.com/a/b.mkv?api_key=KEY");
    let tls = parse_fetch_url(Some("https://[2001:db8::1]:8443/v.mp4")).unwrap();
    assert_eq!(tls.host_str(), Some("[2001:db8::1]"));
    // Refused, with the exact message and code.
    for bad in [
        "",
        "file:///etc/passwd",
        "ftp://x/y",
        "http://",
        "/etc/passwd",
        "example.com/x",
        "gopher://x/y",
    ] {
        let err = parse_fetch_url(Some(bad)).unwrap_err();
        assert_eq!(
            (err.code, err.message),
            (ErrCode::Bad, FETCH_NEEDS_HTTPS_URL),
            "{bad}"
        );
    }
    assert_eq!(
        parse_fetch_url(None).unwrap_err().message,
        FETCH_NEEDS_HTTPS_URL
    );
}

#[test]
fn an_open_server_refuses_to_fetch_after_the_url_check() {
    assert!(check_server_fetch(Some("https://x/y.mp4"), true).is_ok());
    let open = check_server_fetch(Some("https://x/y.mp4"), false).unwrap_err();
    assert_eq!(
        (open.code, open.message),
        (ErrCode::Rejected, FETCH_NEEDS_PASSWORD)
    );
    // The URL error wins over the password error (the Dart order).
    let both = check_server_fetch(Some("file:///x"), false).unwrap_err();
    assert_eq!(both.code, ErrCode::Bad);
    assert_eq!(both.message, FETCH_NEEDS_HTTPS_URL);
}

#[test]
fn media_names_carry_no_url() {
    assert_eq!(
        sanitize_media_name("http://j:8096/Videos/1/stream.mkv?api_key=SECRET#x"),
        "stream.mkv"
    );
    assert_eq!(sanitize_media_name("movie.mkv"), "movie.mkv");
    assert_eq!(sanitize_media_name("http://j"), "media");
    assert_eq!(
        sanitize_media_name("https://host/a/title.webm"),
        "title.webm"
    );
    // Not URL-like: comes back as it is.
    assert_eq!(sanitize_media_name("  plain name  "), "  plain name  ");
}

#[test]
fn fetch_fail_text_says_cookies_only_when_they_would_help() {
    let dir = tempfile::tempdir().unwrap();
    let yt_dlp = YtDlp::with_options(
        dir.path().to_string_lossy().to_string(),
        true,
        Duration::from_secs(3600),
    );
    // A yt-dlp failure without cookies: the cookies hint, verbatim.
    assert_eq!(
        fetch_fail_text("yt-dlp failed (HTTP Error 412)", Some(&yt_dlp)),
        format!("{FETCH_FAIL_HEAD}: {FETCH_FAIL_COOKIES}")
    );
    assert_eq!(
        FETCH_FAIL_COOKIES,
        "it has no cookies (set them in Settings \u{2192} Player \u{2192} yt-dlp on the hosting app, or --yt-dlp-cookies)"
    );
    // A link yt-dlp does not know: cookies would not help, so the raw reason.
    let unsupported = "yt-dlp: ERROR: Unsupported URL";
    assert_eq!(play_error_text(unsupported), NOT_A_VIDEO_PAGE_TEXT);
    assert_eq!(
        fetch_fail_text(unsupported, Some(&yt_dlp)),
        format!("{FETCH_FAIL_HEAD}: {unsupported}")
    );
    // With cookies: the raw reason too.
    std::fs::write(
        dir.path().join("cookies.txt"),
        "# Netscape HTTP Cookie File\n",
    )
    .unwrap();
    assert_eq!(
        fetch_fail_text("yt-dlp failed (HTTP Error 412)", Some(&yt_dlp)),
        format!("{FETCH_FAIL_HEAD}: yt-dlp failed (HTTP Error 412)")
    );
    // Not a yt-dlp failure (no yt-dlp at all, or a disabled one): raw reason.
    assert_eq!(
        fetch_fail_text("upstream HTTP 503", None),
        format!("{FETCH_FAIL_HEAD}: upstream HTTP 503")
    );
    let disabled = YtDlp::with_options(
        tempfile::tempdir()
            .unwrap()
            .path()
            .to_string_lossy()
            .to_string(),
        false,
        Duration::from_secs(3600),
    );
    assert_eq!(
        fetch_fail_text("yt-dlp failed", Some(&disabled)),
        format!("{FETCH_FAIL_HEAD}: yt-dlp failed")
    );
}
