// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/jellyfin/client_info.rs
//! Port of `packages/core/lib/src/jellyfin/client_info.dart`.

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

/// The characters Dart's `Uri.encodeComponent` leaves unencoded:
/// `A-Z a-z 0-9 - _ . ! ~ * ' ( )`.
const ENCODE_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

fn encode_component(value: &str) -> String {
    utf8_percent_encode(value, ENCODE_COMPONENT).to_string()
}

/// Identifies this app to Jellyfin. Always send all four fields: on 10.11
/// an unauthenticated request (Quick Connect, sign-in) whose
/// `Authorization: MediaBrowser ...` header lacks any of them (e.g. no
/// Version) is rejected with 400 and no body. Token-carrying requests are
/// more lenient, but progress reports are attributed by these fields.
///
/// `device_id` must be stable per install (persist a random id once).
/// Jellyfin keys devices, sessions and tokens by it: signing the same user
/// in again with the same DeviceId reuses that device entry instead of
/// piling up devices on the user's dashboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JellyfinClientInfo {
    /// App name shown in Jellyfin's dashboard ("Watch Together").
    pub client: String,
    /// Device name shown in the dashboard (e.g. the hostname).
    pub device: String,
    pub device_id: String,
    pub version: String,
}

impl JellyfinClientInfo {
    pub fn new(
        client: impl Into<String>,
        device: impl Into<String>,
        device_id: impl Into<String>,
        version: impl Into<String>,
    ) -> Self {
        Self {
            client: client.into(),
            device: device.into(),
            device_id: device_id.into(),
            version: version.into(),
        }
    }

    /// The `Authorization` header value. Values are percent-encoded (the
    /// server decodes them), so names with quotes, commas or non-ASCII
    /// characters are safe.
    pub fn authorization_header(&self, token: Option<&str>) -> String {
        let mut parts = vec![
            format!("Client=\"{}\"", encode_component(&self.client)),
            format!("Device=\"{}\"", encode_component(&self.device)),
            format!("DeviceId=\"{}\"", encode_component(&self.device_id)),
            format!("Version=\"{}\"", encode_component(&self.version)),
        ];
        if let Some(token) = token.filter(|token| !token.is_empty()) {
            parts.push(format!("Token=\"{}\"", encode_component(token)));
        }
        format!("MediaBrowser {}", parts.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::JellyfinClientInfo;

    fn info() -> JellyfinClientInfo {
        JellyfinClientInfo::new("Watch Together", "Test PC", "dev-1", "1.2.3")
    }

    #[test]
    fn authorization_header_has_all_four_fields_and_token_only_when_given() {
        assert_eq!(
            info().authorization_header(None),
            "MediaBrowser Client=\"Watch%20Together\", Device=\"Test%20PC\", DeviceId=\"dev-1\", Version=\"1.2.3\""
        );
        assert!(
            info()
                .authorization_header(Some("abc"))
                .ends_with(", Token=\"abc\"")
        );
        assert!(!info().authorization_header(Some("")).contains("Token="));
        assert!(!info().authorization_header(None).contains("Token="));
    }

    #[test]
    fn values_with_quotes_commas_and_non_ascii_are_encoded() {
        let info = JellyfinClientInfo::new("A \"B\", C", "PC", "dev", "1");
        assert_eq!(
            info.authorization_header(Some("tok en")),
            "MediaBrowser Client=\"A%20%22B%22%2C%20C\", Device=\"PC\", DeviceId=\"dev\", Version=\"1\", Token=\"tok%20en\""
        );
    }
}
