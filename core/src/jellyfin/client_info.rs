//! Identifies this app to Jellyfin (port of Dart
//! `packages/core/lib/src/jellyfin/client_info.dart`).
//!
//! Always send all four fields: on Jellyfin 10.11 an unauthenticated
//! request (Quick Connect, sign-in) whose `Authorization: MediaBrowser
//! ...` header lacks any of them (e.g. no Version) is rejected with
//! 400 and no body (client_info.dart:1-10). `device_id` must be stable
//! per install (the app side persists a random id once — Dart
//! accounts.dart:245-251,266-269): Jellyfin keys devices, sessions and
//! tokens by it.

use crate::relay::encode_component;

/// This app's identity in Jellyfin's dashboard and auth headers
/// (Dart `JellyfinClientInfo`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JellyfinClientInfo {
    /// App name shown in Jellyfin's dashboard. Dart sends
    /// `"Watch Together"` deliberately (accounts.dart:223-227: the old
    /// name, because Jellyfin lists devices under it).
    pub client: String,
    /// Device name shown in the dashboard (the hostname, or `"Desktop"`).
    pub device: String,
    /// Stable per install; `"unknown"` until the app has one
    /// (accounts.dart:226).
    pub device_id: String,
    /// App version (Dart `appVersion`, updater.dart:33).
    pub version: String,
}

impl JellyfinClientInfo {
    /// The `Authorization` header value (client_info.dart:28-37).
    /// Values are percent-encoded with Dart `Uri.encodeComponent`
    /// (the server decodes them), so names with quotes, commas or
    /// non-ASCII characters are safe. The `Token` part rides only
    /// when a non-empty token is given; unauthenticated calls still
    /// carry the four client fields with no token.
    pub fn authorization_header(&self, token: Option<&str>) -> String {
        let mut parts = vec![
            format!("Client=\"{}\"", encode_component(&self.client)),
            format!("Device=\"{}\"", encode_component(&self.device)),
            format!("DeviceId=\"{}\"", encode_component(&self.device_id)),
            format!("Version=\"{}\"", encode_component(&self.version)),
        ];
        if let Some(token) = token.filter(|t| !t.is_empty()) {
            parts.push(format!("Token=\"{}\"", encode_component(token)));
        }
        format!("MediaBrowser {}", parts.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> JellyfinClientInfo {
        JellyfinClientInfo {
            client: "Watch Together".to_owned(),
            device: "Test PC".to_owned(),
            device_id: "dev-1".to_owned(),
            version: "1.2.3".to_owned(),
        }
    }

    #[test]
    fn dart_auth_header_shape_and_encoding() {
        // jellyfin_client_test.dart:48-52.
        assert_eq!(
            info().authorization_header(None),
            "MediaBrowser Client=\"Watch%20Together\", Device=\"Test%20PC\", DeviceId=\"dev-1\", Version=\"1.2.3\""
        );
        assert!(info().authorization_header(Some("abc")).ends_with(", Token=\"abc\""));
        // An empty token is no token (client_info.dart:34).
        assert_eq!(info().authorization_header(Some("")), info().authorization_header(None));
        // Values with quotes/commas/non-ASCII are encoded so the
        // header stays one well-formed list.
        let mut weird = info();
        weird.device = "Böb's \"PC\", 2".to_owned();
        let header = weird.authorization_header(None);
        assert!(header.contains("Device=\"B%C3%B6b's%20%22PC%22%2C%202\""), "{header}");
    }
}
