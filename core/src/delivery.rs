//! Who fetches the current media and how it spreads, from the
//! state alone (Dart `session/delivery.dart`): the members card's
//! source line and each member's route and buffer. Pure functions
//! of the broadcast; the app supplies the server clock reading.

use crate::protocol::{Member, StateBroadcast};
use crate::sync_rules::buffer_need_at;
use crate::time::parse_iso8601_utc_ms;

/// "4.1 MB/s", "850 kB/s" (Dart `formatRate`, delivery.dart:66-72).
pub fn format_rate(bytes_per_sec: i64) -> String {
    if bytes_per_sec >= 1_000_000 {
        let mb = bytes_per_sec as f64 / 1e6;
        // One decimal, dropped when whole (Dart toStringAsFixed(1|0)).
        let shown = (mb * 10.0).round() / 10.0;
        if shown == shown.trunc() {
            format!("{} MB/s", shown as i64)
        } else {
            format!("{shown:.1} MB/s")
        }
    } else {
        format!("{} kB/s", (bytes_per_sec as f64 / 1000.0).round() as i64)
    }
}

/// "3 min" / "40 s": how long since [since_ms] at [now_ms]
/// (Dart `sinceText`, party.dart:23-27).
pub fn since_text(since_ms: i64, now_ms: i64) -> String {
    let d = now_ms - since_ms;
    if d >= 60_000 {
        format!("{} min", d / 60_000)
    } else {
        format!("{} s", (d / 1000).clamp(0, 59))
    }
}

/// How the current media reaches the party.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryKind {
    /// A link every app opens itself.
    Link,
    /// The hosting app's file, read by everyone from its server.
    HostFile,
    /// A file the dedicated server was started with.
    ServerFile,
    /// A member's machine passes it on through the server.
    MemberRelay,
    /// The server reads the link itself.
    ServerFetch,
    /// Jellyfin: own accounts, the server's login for the rest.
    Jellyfin,
}

/// How a member gets the bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryRoute {
    /// It serves them (a relay source, the host's file).
    Source,
    /// It reads them from the server.
    Server,
    /// It fetches them itself (a link, its own Jellyfin account).
    Direct,
}

/// A member's buffer at a glance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferHealth {
    Good,
    Low,
    Starving,
}

/// The relay source's condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceState {
    Ok,
    /// Measured slower than the media's bitrate.
    Slow,
    /// Its channel is down (or the server has not read the link yet).
    Waiting,
    /// The source member's connection dropped (within its grace).
    Gone,
    /// It left the server.
    Left,
}

/// One member's route and buffer (Dart `MemberDelivery`).
#[derive(Debug, Clone, PartialEq)]
pub struct MemberDelivery {
    pub route: Option<DeliveryRoute>,
    pub kind: DeliveryKind,
    pub jellyfin: bool,
    pub rate: i64,
    pub health: Option<BufferHealth>,
    pub buffered: f64,
}

impl MemberDelivery {
    /// "via server · 3.2 MB/s", "direct", "passes it on"; empty
    /// when unknown (Dart `short`).
    pub fn short(&self) -> String {
        match self.route {
            Some(DeliveryRoute::Source) => {
                if self.kind == DeliveryKind::HostFile {
                    "hosts the file".to_owned()
                } else {
                    "passes it on".to_owned()
                }
            }
            Some(DeliveryRoute::Server) => {
                if self.rate > 0 {
                    format!("via server · {}", format_rate(self.rate))
                } else {
                    "via server".to_owned()
                }
            }
            Some(DeliveryRoute::Direct) => {
                if self.jellyfin {
                    "own Jellyfin account".to_owned()
                } else {
                    "direct".to_owned()
                }
            }
            None => String::new(),
        }
    }

    /// [short] and the buffer (Dart `detail`).
    pub fn detail(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        let short = self.short();
        if !short.is_empty() {
            parts.push(short);
        }
        if let Some(health) = self.health {
            if health == BufferHealth::Starving {
                parts.push("buffer empty".to_owned());
            } else {
                parts.push(format!("{} s buffered", self.buffered.round() as i64));
            }
        }
        parts.join(" · ")
    }
}

/// The current media's path for everyone (Dart `Delivery`).
#[derive(Debug, Clone, PartialEq)]
pub struct Delivery {
    pub kind: DeliveryKind,
    pub source_id: String,
    pub source_name: String,
    pub source_is_self: bool,
    pub state: SourceState,
    /// [SourceState::Gone]: since when (epoch ms).
    pub gone_since_ms: Option<i64>,
    /// When the line is read (epoch ms).
    pub at_ms: i64,
    pub rate: i64,
    pub need: i64,
    pub via_server: i64,
    pub direct: i64,
}

impl Delivery {
    /// Rate against bitrate, both known: 1 = exactly what the
    /// media needs (the headroom bar's fraction ×2).
    pub fn headroom(&self) -> Option<f64> {
        if self.state == SourceState::Left || self.state == SourceState::Gone {
            return None;
        }
        if self.rate > 0 && self.need > 0 {
            Some(self.rate as f64 / self.need as f64)
        } else {
            None
        }
    }

    fn gone_for(&self) -> String {
        match self.gone_since_ms {
            Some(since) if self.at_ms - since >= 60_000 => {
                format!(" ({})", since_text(since, self.at_ms))
            }
            _ => String::new(),
        }
    }

    /// The source line's title (Dart `title`).
    pub fn title(&self) -> String {
        let who = if self.source_is_self { "You".to_owned() } else { self.source_name.clone() };
        match self.kind {
            DeliveryKind::Link => "Everyone plays the link directly".to_owned(),
            DeliveryKind::ServerFile => "The server has the file".to_owned(),
            DeliveryKind::HostFile => {
                if self.source_is_self {
                    "You host the file".to_owned()
                } else {
                    format!("{who} hosts the file")
                }
            }
            DeliveryKind::Jellyfin => {
                if self.via_server == 0 {
                    "Everyone streams it from Jellyfin".to_owned()
                } else {
                    "From Jellyfin".to_owned()
                }
            }
            DeliveryKind::ServerFetch => match self.state {
                SourceState::Waiting => "The server is getting the video…".to_owned(),
                SourceState::Slow => "The server fetches it slower than it plays".to_owned(),
                _ => "The server fetches it".to_owned(),
            },
            DeliveryKind::MemberRelay => match self.state {
                SourceState::Left => {
                    format!("{} left — playing what the server has", self.source_name)
                }
                SourceState::Gone => {
                    if self.source_is_self {
                        "Reconnecting you to the server…".to_owned()
                    } else {
                        format!(
                            "{}'s connection dropped — playing what the server has{}",
                            self.source_name,
                            self.gone_for()
                        )
                    }
                }
                SourceState::Waiting => {
                    if self.source_is_self {
                        "Reconnecting you to the server…".to_owned()
                    } else {
                        format!("Waiting for {who} to reconnect")
                    }
                }
                SourceState::Slow => {
                    if self.source_is_self {
                        "Your upload is slower than the video".to_owned()
                    } else {
                        format!("{who}'s upload is slower than the video")
                    }
                }
                SourceState::Ok => {
                    if self.source_is_self {
                        "You pass it on through the server".to_owned()
                    } else {
                        format!("{who} passes it on through the server")
                    }
                }
            },
        }
    }

    /// "3 through the server · 4.1 MB/s, needs 2.3 MB/s" (Dart
    /// `detail`); empty when there is nothing to add.
    pub fn detail(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.direct > 0
            && (self.kind == DeliveryKind::Jellyfin || self.kind == DeliveryKind::MemberRelay)
        {
            parts.push(format!("{} with their own account", self.direct));
        }
        if self.via_server > 0 && self.kind != DeliveryKind::Link {
            parts.push(format!("{} through the server", self.via_server));
        }
        if self.rate > 0 && self.state != SourceState::Left && self.state != SourceState::Gone {
            if self.need > 0 {
                parts.push(format!(
                    "{}, needs {}",
                    format_rate(self.rate),
                    format_rate(self.need)
                ));
            } else {
                parts.push(format_rate(self.rate));
            }
        }
        parts.join(" · ")
    }

    /// The hover text: what the numbers mean (Dart `explain`).
    pub fn explain(&self) -> String {
        match self.kind {
            DeliveryKind::MemberRelay | DeliveryKind::ServerFetch => {
                let mut parts: Vec<String> = Vec::new();
                if self.rate > 0 {
                    let who = if self.kind == DeliveryKind::ServerFetch {
                        "The server gets".to_owned()
                    } else if self.source_is_self {
                        "You send".to_owned()
                    } else {
                        format!("{} sends", self.source_name)
                    };
                    parts.push(format!("{who} {} while the server asks for more.", format_rate(self.rate)));
                }
                if self.need > 0 {
                    parts.push(format!("The video averages {}.", format_rate(self.need)));
                }
                if self.state == SourceState::Slow {
                    parts.push("Slower than the video: the others will pause to buffer.".to_owned());
                }
                if self.rate == 0 {
                    parts.push("The speed shows once bytes have flowed for a few seconds.".to_owned());
                }
                parts.join(" ")
            }
            DeliveryKind::HostFile | DeliveryKind::ServerFile => {
                "Everyone else reads the file from the server.".to_owned()
            }
            DeliveryKind::Jellyfin => {
                "Members with an account on that Jellyfin stream it themselves; the rest through the server."
                    .to_owned()
            }
            DeliveryKind::Link => {
                "Each app opens the link itself; the server only keeps time.".to_owned()
            }
        }
    }
}

/// Connected and not out (`in` or `brb`) — Dart `isPresentMember`.
pub fn is_present(member: &Member) -> bool {
    !member.gone() && !member.presence_parsed().is_out()
}

/// Watching right now: present, not out, no play error (Dart
/// `watchingNow`).
pub fn watching_now(member: &Member) -> bool {
    !member.gone()
        && !member.presence_parsed().is_out()
        && member.error.as_deref().is_none_or(|e| e.is_empty())
}

/// The party strip's line: "3 watching · 1 BRB · 1 out" (Dart
/// `partyLine`, status.dart:230-241).
pub fn party_line(members: &[Member]) -> String {
    let here: Vec<&Member> = members.iter().filter(|m| !m.gone()).collect();
    let watching = here
        .iter()
        .filter(|m| m.presence_parsed() == crate::presence::Presence::In)
        .count();
    let brb = here.iter().filter(|m| m.presence_parsed() == crate::presence::Presence::Brb).count();
    let out = here.iter().filter(|m| m.presence_parsed().is_out()).count();
    let mut parts = vec![format!("{watching} watching")];
    if brb > 0 {
        parts.push(format!("{brb} BRB"));
    }
    if out > 0 {
        parts.push(format!("{out} out"));
    }
    parts.join(" · ")
}

/// How [member] gets media of [kind] served by [source_id]
/// (Dart `routeOf`).
pub fn route_of(
    member: &Member,
    kind: DeliveryKind,
    source_id: &str,
    jellyfin_server_id: Option<&str>,
    jellyfin_relay: bool,
) -> Option<DeliveryRoute> {
    if !source_id.is_empty() && member.id == source_id {
        return Some(DeliveryRoute::Source);
    }
    match kind {
        DeliveryKind::Link => Some(DeliveryRoute::Direct),
        DeliveryKind::HostFile | DeliveryKind::ServerFile | DeliveryKind::ServerFetch => {
            Some(DeliveryRoute::Server)
        }
        DeliveryKind::MemberRelay | DeliveryKind::Jellyfin => {
            let own = jellyfin_server_id
                .and_then(|sid| member.jf.as_ref().and_then(|jf| jf.get(sid).copied()));
            if own == Some(true) {
                return Some(DeliveryRoute::Direct);
            }
            if kind == DeliveryKind::MemberRelay {
                return Some(DeliveryRoute::Server);
            }
            if own == Some(false) && jellyfin_relay {
                Some(DeliveryRoute::Server)
            } else {
                None
            }
        }
    }
}

/// The current media's [Delivery]; null with nothing up or nobody
/// else in the server (Dart `deliveryOf`). [names] remembers a
/// source that left; [now_ms] is the server-clock reading.
pub fn delivery_of(
    state: &StateBroadcast,
    self_id: &str,
    names: &dyn Fn(&str) -> Option<String>,
    now_ms: i64,
) -> Option<Delivery> {
    let media = state.media.as_ref()?;
    if state.members.len() < 2 {
        return None;
    }
    let relay = media.relay.as_ref();
    let ref_server = media.jellyfin.as_ref().map(|r| r.server_id.clone());
    let kind = if let Some(relay) = relay {
        if relay.fetch {
            DeliveryKind::ServerFetch
        } else {
            DeliveryKind::MemberRelay
        }
    } else if ref_server.is_some() {
        DeliveryKind::Jellyfin
    } else if media.url.as_deref().is_some_and(|u| !u.is_empty()) {
        DeliveryKind::Link
    } else if state.members.iter().any(|m| m.host) {
        DeliveryKind::HostFile
    } else {
        DeliveryKind::ServerFile
    };
    let source_id = match kind {
        DeliveryKind::MemberRelay => relay.map(|r| r.source.clone()).unwrap_or_default(),
        DeliveryKind::HostFile => state
            .members
            .iter()
            .find(|m| m.host)
            .map(|m| m.id.clone())
            .unwrap_or_default(),
        _ => String::new(),
    };
    let source = state.members.iter().find(|m| m.id == source_id);
    let (mut via, mut direct) = (0i64, 0i64);
    for member in &state.members {
        if !is_present(member) || member.id == source_id {
            continue;
        }
        match route_of(member, kind, &source_id, ref_server.as_deref(), state.relay) {
            Some(DeliveryRoute::Server) => via += 1,
            Some(DeliveryRoute::Direct) => direct += 1,
            _ => {}
        }
    }
    // A Jellyfin item that everyone streams with their own
    // account: the relay stands by, nothing goes through it.
    if kind == DeliveryKind::MemberRelay && ref_server.is_some() && via == 0 && source.is_some() {
        return Some(Delivery {
            kind: DeliveryKind::Jellyfin,
            source_id: String::new(),
            source_name: String::new(),
            source_is_self: false,
            state: SourceState::Ok,
            gone_since_ms: None,
            at_ms: now_ms,
            rate: 0,
            need: 0,
            via_server: 0,
            direct,
        });
    }
    let source_state = match relay {
        None => SourceState::Ok,
        Some(relay) => {
            if kind == DeliveryKind::MemberRelay && source.is_none() {
                SourceState::Left
            } else if kind == DeliveryKind::MemberRelay
                && (relay.source_gone || source.is_some_and(|m| m.gone()))
            {
                SourceState::Gone
            } else if !relay.live {
                SourceState::Waiting
            } else if relay.slow() {
                SourceState::Slow
            } else {
                SourceState::Ok
            }
        }
    };
    let gone_since_ms = if source_state == SourceState::Gone {
        relay
            .and_then(|r| r.source_gone_since.as_deref())
            .and_then(parse_iso8601_utc_ms)
            .or_else(|| source.and_then(|m| m.gone_since.as_deref()).and_then(parse_iso8601_utc_ms))
    } else {
        None
    };
    Some(Delivery {
        kind,
        source_id: source_id.clone(),
        source_name: source
            .map(|m| m.name.clone())
            .or_else(|| names(&source_id))
            .unwrap_or_else(|| "The member passing it on".to_owned()),
        source_is_self: !source_id.is_empty() && source_id == self_id,
        state: source_state,
        gone_since_ms,
        at_ms: now_ms,
        rate: relay.map(|r| r.rate).unwrap_or(0),
        need: relay.map(|r| r.need).unwrap_or(0),
        via_server: via,
        direct,
    })
}

/// [member]'s route and buffer for [delivery] (Dart
/// `memberDeliveryOf`). [server_now_ms] feeds the buffer-need gate.
pub fn member_delivery_of(
    member: &Member,
    state: &StateBroadcast,
    delivery: &Delivery,
    server_now_ms: i64,
) -> MemberDelivery {
    let counts = watching_now(member);
    let need = buffer_need_at(state, server_now_ms);
    let health = if !counts {
        None
    } else if member.buffered >= need {
        Some(BufferHealth::Good)
    } else if state.transport == "playing" && member.buffered < 1.0 {
        Some(BufferHealth::Starving)
    } else {
        Some(BufferHealth::Low)
    };
    let ref_server = state.media.as_ref().and_then(|m| m.jellyfin.as_ref()).map(|r| r.server_id.clone());
    MemberDelivery {
        route: if member.presence_parsed().is_out() {
            None
        } else {
            route_of(member, delivery.kind, &delivery.source_id, ref_server.as_deref(), state.relay)
        },
        kind: delivery.kind,
        jellyfin: ref_server.is_some(),
        rate: member.rate,
        health,
        buffered: member.buffered,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Media, MediaRelay, Member};

    fn member(id: &str, name: &str) -> Member {
        Member { id: id.to_owned(), name: name.to_owned(), ..Member::default() }
    }

    fn state_with(media: Media, members: Vec<Member>) -> StateBroadcast {
        StateBroadcast {
            transport: "playing".to_owned(),
            server_time: "2026-01-01T12:00:00Z".to_owned(),
            media: Some(media),
            members,
            ..StateBroadcast::default()
        }
    }

    #[test]
    fn member_relay_source_line_and_routes() {
        let relay = MediaRelay {
            source: "m2".to_owned(),
            live: true,
            rate: 4_100_000,
            need: 2_300_000,
            ..MediaRelay::default()
        };
        let mut bob = member("m2", "Bob");
        bob.buffered = 9.0;
        let mut me = member("m1", "Me");
        me.buffered = 0.5;
        me.rate = 3_200_000;
        let st = state_with(
            Media { name: "Ep".to_owned(), relay: Some(relay), duration: 1440.0, ..Media::default() },
            vec![me.clone(), bob],
        );
        let now = parse_iso8601_utc_ms("2026-01-01T12:00:10Z").unwrap();
        let d = delivery_of(&st, "m1", &|_| None, now).expect("delivery");
        assert_eq!(d.kind, DeliveryKind::MemberRelay);
        assert_eq!(d.title(), "Bob passes it on through the server");
        assert_eq!(d.detail(), "1 through the server · 4.1 MB/s, needs 2.3 MB/s");
        assert_eq!(d.headroom(), Some(4_100_000.0 / 2_300_000.0));
        assert_eq!(d.via_server, 1);
        let mine = member_delivery_of(&me, &st, &d, now);
        assert_eq!(mine.route, Some(DeliveryRoute::Server));
        assert_eq!(mine.short(), "via server · 3.2 MB/s");
        // Buffered 0.5s while playing, need 4s: starving is <1s.
        assert_eq!(mine.health, Some(BufferHealth::Starving));
        assert_eq!(mine.detail(), "via server · 3.2 MB/s · buffer empty");
    }

    #[test]
    fn server_fetch_waiting_and_slow_titles() {
        let relay = MediaRelay { fetch: true, live: false, ..MediaRelay::default() };
        let st = state_with(
            Media { relay: Some(relay), ..Media::default() },
            vec![member("m1", "Me"), member("m2", "Bob")],
        );
        let d = delivery_of(&st, "m1", &|_| None, 0).unwrap();
        assert_eq!(d.kind, DeliveryKind::ServerFetch);
        assert_eq!(d.state, SourceState::Waiting);
        assert_eq!(d.title(), "The server is getting the video…");
    }

    #[test]
    fn direct_link_line_and_party_line() {
        let st = state_with(
            Media { url: Some("https://x/v".to_owned()), ..Media::default() },
            vec![member("m1", "Me"), member("m2", "Bob")],
        );
        let d = delivery_of(&st, "m1", &|_| None, 0).unwrap();
        assert_eq!(d.title(), "Everyone plays the link directly");
        assert_eq!(d.detail(), "");
        let mut brb = member("m3", "Cid");
        brb.presence = "brb".to_owned();
        let mut out = member("m4", "Dee");
        out.presence = "out".to_owned();
        let mut gone = member("m5", "Eli");
        gone.gone_since = Some("2026-01-01T11:59:00Z".to_owned());
        assert_eq!(
            party_line(&[member("m1", "Me"), member("m2", "Bob"), brb, out, gone]),
            "2 watching · 1 BRB · 1 out"
        );
    }

    #[test]
    fn format_rate_and_since() {
        assert_eq!(format_rate(4_100_000), "4.1 MB/s");
        assert_eq!(format_rate(2_000_000), "2 MB/s");
        assert_eq!(format_rate(850_000), "850 kB/s");
        assert_eq!(since_text(0, 40_000), "40 s");
        assert_eq!(since_text(0, 180_000), "3 min");
    }
}
