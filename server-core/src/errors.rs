// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/errors.rs
//! Port of `packages/core/lib/src/errors.dart`.
//!
//! Dart's abstract `SyncRelayException implements Exception` maps to the
//! [`SyncRelayException`] trait; each concrete exception is its own struct
//! with a public `message` field, a positional [`ConfigException::new`]-style
//! constructor, and Dart-compatible `Display` output (`<TypeName>: <message>`).
//!
//! Other Dart modules add their own subclasses of `SyncRelayException`
//! (e.g. `JellyfinException` in `jellyfin/http.dart`, `RelayPiecesException`
//! in `relay_pieces.dart`); those live in their own ported modules and can
//! implement this trait.

use std::error::Error;

/// Base of every Starsync exception (`SyncRelayException` in Dart).
///
/// Every concrete exception also implements [`std::error::Error`] and uses
/// Dart's `RuntimeType: message` formatting for [`std::fmt::Display`].
/// [`message`](SyncRelayException::message) returns the raw message without
/// the type prefix, matching Dart's `.message` field.
pub trait SyncRelayException: Error + Send + Sync + 'static {
    /// The exception message, without the `TypeName: ` prefix.
    fn message(&self) -> &str;
}

macro_rules! relay_exception {
    ($(#[$meta:meta])* $name:ident, $display:literal) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
        #[error($display)]
        pub struct $name {
            /// The exception message (`message` in Dart).
            pub message: String,
        }

        impl $name {
            /// Creates the exception with `message`.
            pub fn new(message: impl Into<String>) -> Self {
                Self { message: message.into() }
            }

            /// The exception message, without the type prefix.
            pub fn message(&self) -> &str {
                &self.message
            }
        }

        impl SyncRelayException for $name {
            fn message(&self) -> &str {
                &self.message
            }
        }
    };
}

relay_exception!(
    /// Bad configuration value or config file (`ConfigException` in Dart).
    ConfigException,
    "ConfigException: {message}"
);

relay_exception!(
    /// Malformed, unsupported or invalid protocol frame (`ProtocolException`
    /// in Dart).
    ProtocolException,
    "ProtocolException: {message}"
);

relay_exception!(
    /// Authentication or authorization failure (`AuthException` in Dart).
    AuthException,
    "AuthException: {message}"
);

relay_exception!(
    /// Media handling failure (`MediaException` in Dart).
    MediaException,
    "MediaException: {message}"
);

relay_exception!(
    /// Tunnel/relay transport failure (`TunnelException` in Dart).
    TunnelException,
    "TunnelException: {message}"
);

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send_sync<T: Send + Sync + 'static>() {}

    #[test]
    fn messages_are_kept_verbatim() {
        let e = ConfigException::new("bad --port: x");
        assert_eq!(e.message, "bad --port: x");
        assert_eq!(e.message(), "bad --port: x");
        assert_eq!(SyncRelayException::message(&e), "bad --port: x");

        let e = ProtocolException::new("not a hello message");
        assert_eq!(e.message, "not a hello message");

        let e = AuthException::new("avatar too large");
        assert_eq!(e.message, "avatar too large");

        let e = MediaException::new("media not found");
        assert_eq!(e.message, "media not found");

        let e = TunnelException::new("tunnel closed");
        assert_eq!(e.message, "tunnel closed");
    }

    #[test]
    fn constructors_accept_strings_and_str() {
        assert_eq!(ConfigException::new("x").message, "x");
        assert_eq!(ConfigException::new(String::from("y")).message, "y");
        assert_eq!(ProtocolException::new("x").message, "x");
        assert_eq!(AuthException::new("x").message, "x");
        assert_eq!(MediaException::new("x").message, "x");
        assert_eq!(TunnelException::new("x").message, "x");
    }

    #[test]
    fn display_matches_dart_runtime_type_prefix() {
        assert_eq!(
            ConfigException::new("bad --port: x").to_string(),
            "ConfigException: bad --port: x"
        );
        assert_eq!(
            ProtocolException::new("not a swap intent").to_string(),
            "ProtocolException: not a swap intent"
        );
        assert_eq!(
            AuthException::new("avatar too large").to_string(),
            "AuthException: avatar too large"
        );
        assert_eq!(
            MediaException::new("bad media").to_string(),
            "MediaException: bad media"
        );
        assert_eq!(
            TunnelException::new("closed").to_string(),
            "TunnelException: closed"
        );
    }

    #[test]
    fn concrete_types_implement_std_error_and_base_trait() {
        assert_send_sync::<ConfigException>();
        assert_send_sync::<ProtocolException>();
        assert_send_sync::<AuthException>();
        assert_send_sync::<MediaException>();
        assert_send_sync::<TunnelException>();

        fn as_error<E: Error + SyncRelayException>(e: E) -> Box<dyn SyncRelayException> {
            Box::new(e)
        }

        let e = as_error(ProtocolException::new("bad frame"));
        assert_eq!(e.message(), "bad frame");
        assert_eq!(e.to_string(), "ProtocolException: bad frame");

        let boxed: Box<dyn Error + Send + Sync> = Box::new(ConfigException::new("bad config"));
        assert_eq!(boxed.to_string(), "ConfigException: bad config");

        // std::error::Error::source is none, as in Dart.
        assert!(ConfigException::new("x").source().is_none());
    }

    #[test]
    fn clone_and_equality_behave_like_value_objects() {
        let a = AuthException::new("denied");
        let b = a.clone();
        assert_eq!(a, b);
        assert_ne!(a, AuthException::new("other"));
        assert_eq!(a.message, b.message);
    }
}
