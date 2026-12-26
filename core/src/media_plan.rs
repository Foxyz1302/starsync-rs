//! The plan step of the media pipeline, viewer side: from the server's
//! state, this member's capabilities and where its server is, where
//! this app reads the current media from. A pure port of the viewer
//! branches of Dart `planMedia` (media_plan.dart:183-230) and its
//! helpers (`relayWaitsForSource` :170-175, `linkResolvers` :177-180,
//! `ServerAddress` :41-64); the table is Dart's `media_plan_test.dart`.
//!
//! The origin branches (mediaplan.dart:190,203-210): what this member
//! itself put up and passes on — its file (`OwnFile`) or its link
//! (`OwnLink`) — claimed from the swap that names this member as the
//! relay's source. Without an origin (a restarted app) this member's
//! own relay falls through to the relay branch below, exactly Dart's
//! forgotten-origin row (`media_plan_test.dart:86-88`).
//!
//! The swapper side is also here: when a member's own swap goes
//! relayed (this member reads it and serves it) vs direct — a file
//! always relays (session_coordinator.dart `swapFile` :1756-1780; the
//! host's own file is the embedded-host's, not this client's), a link
//! follows the selected mode even before others join, and a Jellyfin
//! item always relayed by the member who put it up
//! (session_coordinator.dart `swapJellyfin`/`swapLink` jellyfin
//! branch).

use crate::link_probe::{has_media_extension, scheme_of};
use crate::protocol::{JellyfinRef, Media, MediaRelay, Member, RelayTrackSpec};
use crate::relay::{DEFAULT_SID, hosted_file_url, jellyfin_relay_url, relay_url};

/// Room state is supplied by other members (or a compatible server). Never
/// hand an arbitrary mpv/FFmpeg protocol to the player from `media.url`.
pub fn safe_room_url(raw: &str) -> bool {
    if raw.trim() != raw || raw.chars().any(char::is_control) {
        return false;
    }
    if !raw.get(..7).is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        && !raw.get(..8).is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
    {
        return false;
    }
    url::Url::parse(raw).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some_and(|host| !host.is_empty())
    })
}

/// Where this app's server is, as this member dialled it (Dart
/// `ServerAddress`, media_plan.dart:41-64). `token` is this member's
/// `welcome.token` (empty before welcome).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ServerEndpoint {
    pub host: String,
    pub port: u16,
    pub token: String,
}

impl ServerEndpoint {
    /// This viewer's `/m/…` URL of the hosted file [name]
    /// (media_plan.dart:48-49).
    pub fn file_url(&self, name: &str) -> String {
        hosted_file_url(&self.host, self.port, DEFAULT_SID, &self.token, name)
    }

    /// This viewer's `/r/…` URL of a relay ([key]: the media id, or the
    /// queue id of one started in Up next); with tracks, a pieces
    /// playlist or an mpv EDL of every track (media_plan.dart:51-55).
    pub fn relay_url(&self, name: &str, key: &str, tracks: &[RelayTrackSpec]) -> String {
        relay_url(
            &self.host,
            self.port,
            DEFAULT_SID,
            &self.token,
            key,
            name,
            tracks,
        )
    }

    /// This member's `/j/…` URL of [ref]'s item (media_plan.dart:57-58).
    pub fn jellyfin_url(&self, item_id: &str) -> String {
        jellyfin_relay_url(&self.host, self.port, DEFAULT_SID, &self.token, item_id)
    }
}

/// One resolved stream of a link this member passes on ("through
/// me"): where to read its bytes from (the serving side fetches them
/// per pull; the headers never leave this machine — Dart
/// `HttpRelayBytes`, relay.dart:122-130). A page's relay tracks
/// (core `YtDlpTrack`) become these; `kind` is `video`/`audio`, empty
/// for a single file holding both.
#[derive(Debug, Clone, PartialEq)]
pub struct LinkTrackSource {
    pub pieces: Option<std::sync::Arc<crate::relay_pieces::UpstreamPieces>>,
    pub kind: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    /// yt-dlp's `http_chunk_size` for this track's format, bounding
    /// each upstream GET (Dart `HttpRelayBytes.chunkSize`).
    pub chunk_size: Option<u64>,
    /// The track's byte size as the swap-time probe learned it
    /// (range probe, else exact yt-dlp `filesize`): swap-size
    /// metadata only — serving re-probes the authoritative length
    /// for its `info` (Dart `HttpRelayBytes.size`).
    pub known_size: Option<u64>,
}

/// What this member serves for the media it put up (Dart
/// `MediaOrigin`, media_plan.dart:14-39). Set at its swap, claimed
/// by the state that names this member as the relay's source.
#[derive(Debug, Clone, PartialEq)]
pub enum MediaOrigin {
    /// A file on this computer, passed on through the relay.
    File { path: String },
    /// A link this computer reads and passes on ("through me"), with
    /// the byte streams its relay reads (`tracks` empty only before a
    /// probe has landed; a serving link always carries them).
    Link {
        url: String,
        tracks: Vec<LinkTrackSource>,
    },
    /// A Jellyfin item this member put up (`JellyfinOrigin`,
    /// media_plan.dart / session_media.dart): played here with its
    /// own account when it has one, else — for a pasted link swap —
    /// the link itself ([`Self::Jellyfin::link`], the key that stays
    /// on this machine). Serving the item's bytes to viewers without
    /// an account is the relay-feeder seam the app wires from the
    /// resolved own stream; the plan only carries the origin.
    Jellyfin {
        ref_: JellyfinRef,
        link: Option<String>,
    },
}

impl MediaOrigin {
    /// The swap `relay.tracks` for a link origin's byte tracks
    /// (Dart `relayTrackSpecs`, relay.dart:295-296): empty for one
    /// file, else each track's kind (empty reads `video`).
    pub fn swap_track_specs_for_kinds(kinds: &[String]) -> Vec<RelayTrackSpec> {
        if kinds.len() <= 1 {
            return Vec::new();
        }
        kinds
            .iter()
            .map(|k| RelayTrackSpec::new(if k == "audio" { "audio" } else { "video" }, false))
            .collect()
    }
}

/// Nobody but [self_id] is connected in [members] (Dart `aloneIn`,
/// party.dart:19-20: every other member is `gone`; also true with no
/// members at all, as before the first state).
pub fn alone_in(members: &[Member], self_id: &str) -> bool {
    members.iter().filter(|m| m.id != self_id).all(|m| m.gone())
}

/// Where a member's own swap goes (the swapper-side decision):
/// `Direct` — the media goes up as a plain link everyone opens;
/// `Relay` — this member reads it and serves it through the server's
/// buffer (a file: always; a link: when not alone).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwapDecision {
    Direct,
    Relay,
}

/// A file on this computer always goes through the relay
/// (session_coordinator.dart `swapFile`, :1767-1779; this client
/// never hosts its own file). Even alone: the relay is also how its
/// own playback source is claimed, and Dart asks no picker here.
pub fn file_swap_decision() -> SwapDecision {
    SwapDecision::Relay
}

/// How a link goes up for the others (Dart `LinkRelay`,
/// picked_media.dart:15; the Link page's picker,
/// library_link.dart:333-360). `Through me` is the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LinkRelay {
    /// Everyone opens the link itself.
    Direct,
    /// The server downloads it once (`relay:{fetch:true}`).
    Server,
    /// This computer reads it and passes it on (the default).
    #[default]
    Me,
}

impl LinkRelay {
    /// The picker card titles (library_link.dart:337-351).
    pub fn label(self) -> &'static str {
        match self {
            LinkRelay::Me => "Through me",
            LinkRelay::Direct => "Everyone fetches it",
            LinkRelay::Server => "Server fetches it",
        }
    }

    /// The picker card sub-lines (library_link.dart:337-351).
    pub fn sub(self) -> &'static str {
        match self {
            LinkRelay::Me => {
                "Your computer opens it and passes it on, so it plays for everyone whenever it plays for you."
            }
            LinkRelay::Direct => "Each app plays the link itself.",
            LinkRelay::Server => "Downloaded once by the server. For links slow or blocked for some.",
        }
    }

    /// The help line under the buttons (library_link.dart:353-360).
    pub fn help(self) -> &'static str {
        match self {
            LinkRelay::Direct => {
                "Everyone streams the link themselves. Jellyfin links are shared as the item, without your sign-in."
            }
            LinkRelay::Server => {
                "The server downloads it once and streams it to everyone. It must be able to reach the link; the link is not shown to anyone."
            }
            LinkRelay::Me => {
                "This computer downloads it and passes it on through the server. Keep the app open while it plays; the link is not shown to anyone."
            }
        }
    }

    /// The handoff card's wording (shell/handoff.dart:128-131).
    pub fn handoff_way(self) -> &'static str {
        match self {
            LinkRelay::Me => "Through you",
            LinkRelay::Direct => "Everyone fetches it",
            LinkRelay::Server => "The server fetches it",
        }
    }
}

/// Keep the chosen route even if nobody else has joined yet. A later
/// viewer may lack the sender's site login. Live streams stay direct.
pub fn link_swap_decision(mode: LinkRelay, is_live: bool) -> SwapDecision {
    if mode == LinkRelay::Direct || is_live {
        SwapDecision::Direct
    } else {
        SwapDecision::Relay
    }
}

/// Where this app reads the current media from (Dart `SourcePlan`,
/// viewer subset plus the file/link origins).
#[derive(Debug, Clone, PartialEq)]
pub enum ViewerSource {
    /// No media, or nothing this app can open (yet).
    None,
    /// A link everyone opens itself; `page`: a web page this app's
    /// yt-dlp resolves (media_plan.dart:217-227).
    Direct { url: String, page: bool },
    /// A page link this app cannot resolve (no yt-dlp here):
    /// [reason] names who can pass it on (media_plan.dart:138-146,222-225).
    Unresolvable { reason: String },
    /// This member passes its file on: the player plays the file
    /// itself, the relay source feeds the server
    /// (media_plan.dart:79-86,204-205).
    OwnFile { path: String },
    /// This member passes a link on: it plays the link itself (a page
    /// through its yt-dlp), the relay source reads it for the server
    /// (media_plan.dart:88-95,206-207).
    OwnLink { url: String },
    /// The server's relay (`/r/…`): another member's relay or the
    /// server's fetch. `waiting`: nobody feeds it yet, so it opens
    /// once `relay.live` (media_pipeline.dart:451-462) — never open a
    /// silent relay URL at once, mpv gives up on it after 5 s.
    Relayed {
        url: String,
        fetch: bool,
        source_id: String,
        waiting: bool,
    },
    /// A Jellyfin item: this app's own account first (`own_account`),
    /// then the server's login (`server_login`, `/j/…`), then the
    /// member passing it on (`member_relay`, `/r/…`); the resolve
    /// step decides (media_plan.dart:125-136,193-202;
    /// session_media.dart `resolveJellyfinRef`). `origin`: this
    /// member put it up (media_plan.dart:200 — true whenever the
    /// relay names this member as its source, origin claimed or
    /// forgotten, with a `JellyfinOrigin(null)` in Dart's latter
    /// case).
    Jellyfin {
        ref_: JellyfinRef,
        own_account: bool,
        server_login: Option<String>,
        member_relay: Option<String>,
        origin: bool,
    },
    /// Your server's own file (`/m/…`, media_plan.dart:228).
    ServerFile { url: String },
}

/// What [`plan_viewer_media`] reads (Dart `PlanInput`).
pub struct ViewerPlanInput<'a> {
    /// `state.media` (null: nothing up).
    pub media: Option<&'a Media>,
    /// `state.mediaId`; the relay key when the relay names no queue id.
    pub media_id: i64,
    /// `state.relay`: the server passes Jellyfin items on (`/j/…`).
    pub state_relay: bool,
    /// `state.members`.
    pub members: &'a [Member],
    /// This member's id (`welcome.memberId`).
    pub self_id: &'a str,
    /// Where this app's server is, as dialled (`welcome.token` inside).
    pub server: &'a ServerEndpoint,
    /// This app can resolve page links through yt-dlp
    /// (`caps.resolve`, media_plan.dart:222).
    pub can_resolve_pages: bool,
    /// This app plays Jellyfin `<serverId>` with its own account
    /// (`ownJellyfin`, media_plan.dart:159): an account is linked
    /// there and not known expired.
    pub own_jellyfin: &'a dyn Fn(&str) -> bool,
    /// What this member serves for this media (`PlanInput.origin`),
    /// already claimed for this media id by the caller; honoured
    /// only when the relay names this member as its source
    /// (media_plan.dart:190).
    pub origin: Option<&'a MediaOrigin>,
}

/// A relay nobody feeds yet: the server's fetch before it is read, or a
/// member's before its channel is up while that member is still here
/// (once it is gone or left, the server's buffer is all there is: open
/// that) (media_plan.dart:170-175).
pub fn relay_waits_for_source(members: &[Member], relay: &MediaRelay) -> bool {
    !relay.live
        && !relay.source_gone
        && (relay.fetch || members.iter().any(|m| m.id == relay.source))
}

/// Present members that can resolve a page link (`caps.resolve`),
/// in list order (Dart `linkResolvers`, media_plan.dart:177-180;
/// present is core's `isPresentMember`: not gone, not out).
fn link_resolvers<'a>(members: &'a [Member], except: &str) -> impl Iterator<Item = &'a Member> {
    members.iter().filter(move |m| {
        m.caps.is_some_and(|c| c.resolve) && !m.gone() && !m.presence_parsed().is_out() && m.id != except
    })
}

/// Where this app reads [input]'s media from. The precedence is Dart's
/// (media_plan.dart:183-230), origin branches aside: a Jellyfin ref
/// first (the server drops any `url` beside a ref), then a relay (the
/// server broadcasts no `url` beside one either), then a direct link,
/// then the hosted file by bare name.
pub fn plan_viewer_media(input: &ViewerPlanInput<'_>) -> ViewerSource {
    let Some(media) = input.media else {
        return ViewerSource::None;
    };
    let name = media.name.as_str();
    let relay = media.relay.as_ref();
    let mine = relay.is_some_and(|r| !r.source.is_empty() && r.source == input.self_id);
    let key = match relay {
        Some(r) if !r.queue_id.is_empty() => r.queue_id.clone(),
        _ => input.media_id.to_string(),
    };
    let server = input.server;

    // media.jellyfin, viewer-valid (refOfStateMedia): parse already
    // dropped invalid refs to None; a hand-built empty-id ref is no
    // ref either.
    if let Some(ref_) = media
        .jellyfin
        .as_ref()
        .filter(|r| !r.server_id.is_empty() && !r.item_id.is_empty())
    {
        return ViewerSource::Jellyfin {
            own_account: (input.own_jellyfin)(&ref_.server_id),
            server_login: (input.state_relay && !server.token.is_empty())
                .then(|| server.jellyfin_url(&ref_.item_id)),
            member_relay: (relay.is_some() && !mine).then(|| server.relay_url(name, &key, &[])),
            origin: mine,
            ref_: ref_.clone(),
        };
    }

    // This member's own file/link it passes on (media_plan.dart:203-210):
    // claimed origins only — mine, as Dart reads `origin` (line 190).
    if mine {
        match input.origin {
            Some(MediaOrigin::File { path }) => {
                return ViewerSource::OwnFile { path: path.clone() };
            }
            Some(MediaOrigin::Link { url, .. }) => {
                return ViewerSource::OwnLink { url: url.clone() };
            }
            // A Jellyfin origin on non-Jellyfin media breaks to the
            // relay branch below, as Dart's switch does
            // (media_plan.dart:208-209); a Jellyfin media returned
            // above already.
            Some(MediaOrigin::Jellyfin { .. }) | None => {}
        }
    }

    // Another member's relay or the server's fetch; this member's own
    // relay without its origin (a restarted app) reads the server's
    // buffer here.
    if let Some(relay) = relay {
        return ViewerSource::Relayed {
            url: server.relay_url(name, &key, &relay.tracks),
            fetch: relay.fetch,
            source_id: relay.source.clone(),
            waiting: !mine && relay_waits_for_source(input.members, relay),
        };
    }

    if let Some(url) = media.url.as_deref().filter(|u| !u.is_empty()) {
        if !safe_room_url(url) {
            return ViewerSource::Unresolvable {
                reason: "This room link has an unsupported URL".to_owned(),
            };
        }
        let web = matches!(scheme_of(url).as_deref(), Some("http" | "https"));
        let page = web && !has_media_extension(url);
        if page && !input.can_resolve_pages {
            let who = link_resolvers(input.members, input.self_id).next();
            let via = match who {
                Some(member) => format!("ask {}", member.name),
                None => String::new(),
            };
            let reason = format!(
                "This device can't open web pages; {} to pass it on (Through me)",
                if via.is_empty() { "ask someone".to_owned() } else { via }
            );
            return ViewerSource::Unresolvable { reason };
        }
        return ViewerSource::Direct {
            url: url.to_owned(),
            page,
        };
    }

    if !name.is_empty() && !server.token.is_empty() {
        return ViewerSource::ServerFile {
            url: server.file_url(name),
        };
    }
    ViewerSource::None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Caps, JellyfinRef, Media, MediaRelay, Member, RelayTrackSpec};
    use crate::relay::DEFAULT_SID;

    fn server() -> ServerEndpoint {
        ServerEndpoint {
            host: "h".to_owned(),
            port: 9,
            token: "TOK".to_owned(),
        }
    }

    fn member(id: &str) -> Member {
        Member {
            id: id.to_owned(),
            name: id.to_uppercase(),
            ..Member::default()
        }
    }

    fn resolver_member(id: &str) -> Member {
        Member {
            id: id.to_owned(),
            name: id.to_uppercase(),
            caps: Some(Caps {
                resolve: true,
                ..Caps::default()
            }),
            ..Member::default()
        }
    }

    fn jf_ref() -> JellyfinRef {
        JellyfinRef {
            server_id: "S1".to_owned(),
            item_id: "I1".to_owned(),
            title: "Ep".to_owned(),
            ..JellyfinRef::default()
        }
    }

    fn plan(
        media: Option<Media>,
        members: &[Member],
        relay: bool,
        can_resolve: bool,
        accounts: &[&str],
    ) -> ViewerSource {
        plan_viewer_media(&ViewerPlanInput {
            media: media.as_ref(),
            media_id: 7,
            state_relay: relay,
            members,
            self_id: "m1",
            server: &server(),
            can_resolve_pages: can_resolve,
            own_jellyfin: &|id: &str| accounts.contains(&id),
            origin: None,
        })
    }

    fn described(source: &ViewerSource) -> String {
        match source {
            ViewerSource::None => "NoSource".to_owned(),
            ViewerSource::OwnFile { path } => format!("OwnFile {path}"),
            ViewerSource::OwnLink { url } => format!("OwnLink {url}"),
            ViewerSource::ServerFile { url } => format!("ServerFile {url}"),
            ViewerSource::Direct { url, page } => format!("DirectLink {url} page={page}"),
            ViewerSource::Unresolvable { reason } => format!("Unresolvable {reason}"),
            ViewerSource::Relayed {
                url, waiting, ..
            } => format!("RelayedSource {url} waiting={waiting}"),
            ViewerSource::Jellyfin {
                own_account,
                server_login,
                member_relay,
                ..
            } => format!(
                "JellyfinSource own={own_account} login={} member={} origin=false",
                server_login.as_deref().unwrap_or("null"),
                member_relay.as_deref().unwrap_or("null")
            ),
        }
    }

    fn relay_media(relay: MediaRelay) -> Media {
        Media {
            name: "f.mkv".to_owned(),
            relay: Some(relay),
            ..Media::default()
        }
    }

    #[test]
    fn dart_media_plan_table_viewer_rows() {
        // Dart media_plan_test.dart:51-102 (viewer rows; the origin
        // rows are the source slice's). ServerAddress('h', 9, 'TOK'),
        // self m1, mediaId 7 throughout.
        let members = [member("m1"), member("m2")];
        let rows: Vec<(&str, ViewerSource, &str)> = vec![
            ("nothing up", plan(None, &members, false, true, &[]), "NoSource"),
            (
                "your server's file",
                plan(
                    Some(Media {
                        name: "Ep 1.mkv".to_owned(),
                        size: 5,
                        ..Media::default()
                    }),
                    &members,
                    false,
                    true,
                    &[],
                ),
                "ServerFile http://h:9/m/default/TOK/Ep%201.mkv",
            ),
            (
                "a media file link",
                plan(
                    Some(Media {
                        name: "v".to_owned(),
                        url: Some("https://cdn/v.mkv".to_owned()),
                        ..Media::default()
                    }),
                    &members,
                    false,
                    true,
                    &[],
                ),
                "DirectLink https://cdn/v.mkv page=false",
            ),
            (
                "a page link",
                plan(
                    Some(Media {
                        name: "v".to_owned(),
                        url: Some("https://site/watch?v=1".to_owned()),
                        ..Media::default()
                    }),
                    &members,
                    false,
                    true,
                    &[],
                ),
                "DirectLink https://site/watch?v=1 page=true",
            ),
            (
                "a page link, no resolver here, m2 can",
                plan(
                    Some(Media {
                        name: "v".to_owned(),
                        url: Some("https://site/watch?v=1".to_owned()),
                        ..Media::default()
                    }),
                    &[member("m1"), resolver_member("m2")],
                    false,
                    false,
                    &[],
                ),
                "Unresolvable This device can't open web pages; ask M2 to pass it on (Through me)",
            ),
            (
                "another member's relay, live",
                plan(
                    Some(relay_media(MediaRelay {
                        source: "m2".to_owned(),
                        live: true,
                        ..MediaRelay::default()
                    })),
                    &members,
                    false,
                    true,
                    &[],
                ),
                "RelayedSource http://h:9/r/default/TOK/7/f.mkv waiting=false",
            ),
            (
                "another member's relay, not live yet: wait",
                plan(
                    Some(relay_media(MediaRelay {
                        source: "m2".to_owned(),
                        ..MediaRelay::default()
                    })),
                    &members,
                    false,
                    true,
                    &[],
                ),
                "RelayedSource http://h:9/r/default/TOK/7/f.mkv waiting=true",
            ),
            (
                "its source left: open what the server has",
                plan(
                    Some(relay_media(MediaRelay {
                        source: "m9".to_owned(),
                        ..MediaRelay::default()
                    })),
                    &members,
                    false,
                    true,
                    &[],
                ),
                "RelayedSource http://h:9/r/default/TOK/7/f.mkv waiting=false",
            ),
            (
                "its source gone: open what the server has",
                plan(
                    Some(relay_media(MediaRelay {
                        source: "m2".to_owned(),
                        source_gone: true,
                        ..MediaRelay::default()
                    })),
                    &members,
                    false,
                    true,
                    &[],
                ),
                "RelayedSource http://h:9/r/default/TOK/7/f.mkv waiting=false",
            ),
            (
                "the server fetches, not read yet",
                plan(
                    Some(Media {
                        name: "p".to_owned(),
                        relay: Some(MediaRelay {
                            fetch: true,
                            ..MediaRelay::default()
                        }),
                        ..Media::default()
                    }),
                    &members,
                    false,
                    true,
                    &[],
                ),
                "RelayedSource http://h:9/r/default/TOK/7/p waiting=true",
            ),
            (
                "a warm relay promoted: its queue id in the URL",
                plan(
                    Some(relay_media(MediaRelay {
                        source: "m2".to_owned(),
                        live: true,
                        queue_id: "q3".to_owned(),
                        ..MediaRelay::default()
                    })),
                    &members,
                    false,
                    true,
                    &[],
                ),
                "RelayedSource http://h:9/r/default/TOK/q3/f.mkv waiting=false",
            ),
            (
                "your relay, origin forgotten (a restart): read the server's buffer",
                plan(
                    Some(relay_media(MediaRelay {
                        source: "m1".to_owned(),
                        live: true,
                        ..MediaRelay::default()
                    })),
                    &members,
                    false,
                    true,
                    &[],
                ),
                "RelayedSource http://h:9/r/default/TOK/7/f.mkv waiting=false",
            ),
            (
                "Jellyfin, own account",
                plan(
                    Some(Media {
                        name: "Ep".to_owned(),
                        jellyfin: Some(jf_ref()),
                        ..Media::default()
                    }),
                    &members,
                    false,
                    true,
                    &["S1"],
                ),
                "JellyfinSource own=true login=null member=null origin=false",
            ),
            (
                "Jellyfin, the server's login",
                plan(
                    Some(Media {
                        name: "Ep".to_owned(),
                        jellyfin: Some(jf_ref()),
                        ..Media::default()
                    }),
                    &members,
                    true,
                    true,
                    &[],
                ),
                "JellyfinSource own=false login=http://h:9/j/default/TOK/I1 member=null origin=false",
            ),
            (
                "Jellyfin, a member passes it on",
                plan(
                    Some(Media {
                        name: "Ep".to_owned(),
                        jellyfin: Some(jf_ref()),
                        relay: Some(MediaRelay {
                            source: "m2".to_owned(),
                            ..MediaRelay::default()
                        }),
                        ..Media::default()
                    }),
                    &members,
                    false,
                    true,
                    &[],
                ),
                "JellyfinSource own=false login=null member=http://h:9/r/default/TOK/7/Ep origin=false",
            ),
        ];
        for (what, got, want) in &rows {
            assert_eq!(&described(got), want, "{what}");
        }
        assert_eq!(DEFAULT_SID, "default");
    }

    #[test]
    fn relay_tracks_plan_to_edl_and_pieces_playlist() {
        // Dart relayViewerUrl via planMedia (media_plan.dart:214):
        // video+audio tracks open as one EDL; one pieces track as its
        // .m3u8 playlist URL.
        let members = [member("m1"), member("m2")];
        let media = Media {
            name: "Ep".to_owned(),
            relay: Some(MediaRelay {
                source: "m2".to_owned(),
                live: true,
                tracks: vec![
                    RelayTrackSpec::new("video", false),
                    RelayTrackSpec::new("audio", false),
                ],
                ..MediaRelay::default()
            }),
            ..Media::default()
        };
        match plan(Some(media), &members, false, true, &[]) {
            ViewerSource::Relayed { url, waiting, .. } => {
                assert!(!waiting);
                assert!(url.starts_with("edl://!no_clip;%"), "{url}");
                assert!(url.contains(";!new_stream;"), "{url}");
                assert!(url.contains("/7/0/Ep"), "{url}");
                assert!(url.contains("/7/1/Ep"), "{url}");
            }
            other => panic!("expected relayed, got {other:?}"),
        }

        let media = Media {
            name: "Ep".to_owned(),
            relay: Some(MediaRelay {
                fetch: true,
                live: true,
                tracks: vec![RelayTrackSpec::new("video", true)],
                ..MediaRelay::default()
            }),
            ..Media::default()
        };
        assert_eq!(
            described(&plan(Some(media), &members, false, true, &[])),
            "RelayedSource http://h:9/r/default/TOK/7/0/Ep.m3u8 waiting=false"
        );
    }

    #[test]
    fn tokenless_server_never_builds_login_or_hosted_urls() {
        // Dart: serverLogin needs the token (media_plan.dart:198),
        // ServerFile needs name + token (:228).
        let endpoint = ServerEndpoint {
            host: "h".to_owned(),
            port: 9,
            token: String::new(),
        };
        let members = [member("m1")];
        let no_resolve = |_: &str| false;
        let media = Media {
            name: "Ep".to_owned(),
            jellyfin: Some(jf_ref()),
            ..Media::default()
        };
        let got = plan_viewer_media(&ViewerPlanInput {
            media: Some(&media),
            media_id: 7,
            state_relay: true,
            members: &members,
            self_id: "m1",
            server: &endpoint,
            can_resolve_pages: true,
            own_jellyfin: &no_resolve,
            origin: None,
        });
        assert_eq!(
            described(&got),
            "JellyfinSource own=false login=null member=null origin=false"
        );

        let media = Media {
            name: "Ep 1.mkv".to_owned(),
            ..Media::default()
        };
        let got = plan_viewer_media(&ViewerPlanInput {
            media: Some(&media),
            media_id: 7,
            state_relay: false,
            members: &members,
            self_id: "m1",
            server: &endpoint,
            can_resolve_pages: true,
            own_jellyfin: &no_resolve,
            origin: None,
        });
        assert_eq!(got, ViewerSource::None);
    }

    #[test]
    fn unresolvable_without_any_resolver_asks_someone() {
        let members = [member("m1"), member("m2")];
        let got = plan(
            Some(Media {
                name: "v".to_owned(),
                url: Some("https://site/watch".to_owned()),
                ..Media::default()
            }),
            &members,
            false,
            false,
            &[],
        );
        assert_eq!(
            described(&got),
            "Unresolvable This device can't open web pages; ask someone to pass it on (Through me)"
        );
    }

    #[test]
    fn room_url_rejects_player_protocols_and_controls() {
        let members = [member("m1"), member("m2")];
        for url in [
            "av://lavfi:color=size=16x16",
            "file:///tmp/video.mkv",
            "edl://!no_clip;anything",
            "http:relative",
            "https://example.test/video.mkv\n",
        ] {
            let source = plan(
                Some(Media {
                    name: "video".to_owned(),
                    url: Some(url.to_owned()),
                    ..Media::default()
                }),
                &members,
                false,
                true,
                &[],
            );
            assert!(
                matches!(source, ViewerSource::Unresolvable { .. }),
                "{url:?}: {source:?}"
            );
        }
        assert!(matches!(
            plan(
                Some(Media {
                    name: "video".to_owned(),
                    url: Some("https://example.test/video.mkv".to_owned()),
                    ..Media::default()
                }),
                &members,
                false,
                true,
                &[],
            ),
            ViewerSource::Direct { .. }
        ));
    }

    fn plan_with_origin(media: Media, members: &[Member], origin: &MediaOrigin) -> ViewerSource {
        plan_viewer_media(&ViewerPlanInput {
            media: Some(&media),
            media_id: 7,
            state_relay: false,
            members,
            self_id: "m1",
            server: &server(),
            can_resolve_pages: true,
            own_jellyfin: &|_| false,
            origin: Some(origin),
        })
    }

    #[test]
    fn own_file_and_link_origins_plan_to_themselves_when_mine() {
        // Dart media_plan.dart:203-210: mine + origin -> OwnFile/OwnLink,
        // ahead of the relay branch (the player reads the origin, the
        // relay source feeds the server).
        let members = [member("m1"), member("m2")];
        let mine = relay_media(MediaRelay {
            source: "m1".to_owned(),
            live: true,
            ..MediaRelay::default()
        });
        assert_eq!(
            described(&plan_with_origin(
                mine.clone(),
                &members,
                &MediaOrigin::File {
                    path: "/shows/Ep 06.mkv".to_owned()
                }
            )),
            "OwnFile /shows/Ep 06.mkv"
        );
        assert_eq!(
            described(&plan_with_origin(
                mine.clone(),
                &members,
                &MediaOrigin::Link {
                    url: "https://site/watch?v=1".to_owned(),
                    tracks: vec![LinkTrackSource {
                        kind: "video".to_owned(),
                        url: "https://cdn/v".to_owned(),
                        headers: vec![],
                        chunk_size: None,
                        known_size: Some(42),
                        pieces: None,
                    }],
                }
            )),
            "OwnLink https://site/watch?v=1"
        );
        // Not mine: the origin is ignored (media_plan.dart:190).
        let theirs = relay_media(MediaRelay {
            source: "m2".to_owned(),
            live: true,
            ..MediaRelay::default()
        });
        assert_eq!(
            described(&plan_with_origin(
                theirs,
                &members,
                &MediaOrigin::File {
                    path: "/shows/Ep 06.mkv".to_owned()
                }
            )),
            "RelayedSource http://h:9/r/default/TOK/7/f.mkv waiting=false"
        );
        // Mine but the origin belongs to another media (the caller
        // passes None then): the forgotten-origin row reads the buffer.
        assert_eq!(
            described(&plan(Some(mine), &members, false, true, &[])),
            "RelayedSource http://h:9/r/default/TOK/7/f.mkv waiting=false"
        );
    }

    #[test]
    fn swap_decision_table_alone_and_others_by_file_and_link() {
        assert_eq!(file_swap_decision(), SwapDecision::Relay);
        assert_eq!(link_swap_decision(LinkRelay::Me, false), SwapDecision::Relay);
        assert_eq!(link_swap_decision(LinkRelay::Server, false), SwapDecision::Relay);
        assert_eq!(link_swap_decision(LinkRelay::Direct, false), SwapDecision::Direct);
        for mode in [LinkRelay::Me, LinkRelay::Server, LinkRelay::Direct] {
            assert_eq!(link_swap_decision(mode, true), SwapDecision::Direct);
        }

        // aloneIn: only self connected (every other gone) — including
        // no state yet (empty list) and a gone-only room.
        let mut gone2 = member("m2");
        gone2.gone_since = Some("2026-01-01T00:00:00Z".to_owned());
        assert!(alone_in(&[], "m1"));
        assert!(alone_in(&[member("m1")], "m1"));
        assert!(alone_in(&[member("m1"), gone2.clone()], "m1"), "a gone other is alone");
        assert!(!alone_in(&[member("m1"), member("m2")], "m1"));
        gone2.presence = "out".to_owned();
        assert!(alone_in(&[member("m1"), gone2], "m1"), "out but gone still alone (gone is the test)");

        // Swap track specs from a link's tracks (relayTrackSpecs).
        assert!(MediaOrigin::swap_track_specs_for_kinds(&[]).is_empty());
        assert!(MediaOrigin::swap_track_specs_for_kinds(&["".to_owned()]).is_empty(), "one file");
        assert_eq!(
            MediaOrigin::swap_track_specs_for_kinds(&["video".to_owned(), "audio".to_owned()]),
            vec![RelayTrackSpec::new("video", false), RelayTrackSpec::new("audio", false)]
        );
    }
}
