# Wire probe — ground-truth frames from the Dart server (2026-12-16)

Verified 2026-12-16 against the real dedicated server, proto 17.
Capture client: `tool/wire_probe.dart` (plain `dart:io`, no packages).
Fixtures in `fixtures/wire/` are byte-true frame payloads from this run;
the welcome `token` value is redacted to `"<token>"` (all other bytes
unchanged; the real token was 32 lowercase hex chars).

## How the server was run

```
dart run bin/server.dart --port 18081 --secret probe-pw --name probe \
  --log-dir /tmp/opencode/starsync-probe-logs
```

Dart SDK 3.14.0-95.2.beta (linux_x64). Server pubspec version 2.0.1;
`/health` reported `"version":"0.0.0-dev"` (see surprises).

Deviation, forced: the first launch from the original tree
(`/mnt/torrents/.../packages/server`) failed to compile — the pub cache
had no `relic-1.2.0`, `cryptography-2.9.0` or `archive-4.3.0`. The
original tree is read-only for this task, so `packages/server` +
`packages/core` were copied to `/tmp/opencode/starsync-server-copy/`,
`dart pub get` run there (network available), and the server started
from the copy. `diff -rq` on both `lib/` trees showed no differences,
and the original repo's `git status` is unchanged (one pre-existing,
unrelated local modification in `packages/core/lib/src/link_probe.dart`
was already there before the probe and was not touched).

## `/health`

At start-up (viewers 0, uptimeSecs 0):

```json
{"ok":true,"name":"probe","proto":17,"protoMin":17,"protoMax":17,"version":"0.0.0-dev","tls":false,"viewers":0,"bytesServed":0,"uptimeSecs":0}
```

`fixtures/wire/health.json` is a later capture from the same run
(`viewers:1, uptimeSecs:31` — after the probe client disconnected; see
surprises). All other fields identical.

## Client → server sequence sent

Connection 1 (`ws://127.0.0.1:18081/sync`):

1. hello (exact bytes):
   `{"t":"hello","protoMin":17,"proto":17,"secret":"probe-pw","user":{"name":"Probe","avatar":"","color":"#7e57c2"},"media":{},"client":"probeclient0000000001","seq":1,"app":"probe","platform":"linux","caps":{"source":true,"resolve":true,"jellyfin":false}}`
2. after ~2.5 s: `{"t":"ping","c":1797449456104}`
3. `{"t":"play"}`, then ~0.8 s later `{"t":"pause"}`
4. `{"t":"report","position":0,"buffered":6,"eventId":0}` (eventId 0 taken
   from the received state)
5. socket close, no `bye`

Connection 2: same hello but `secret:"nope"`, name `Probe2`, client
`probeclient0000000002`.

Total received on connection 1: 1 welcome, 11 state, 3 feed, 1 pong.

## Frames received (connection 1)

- `welcome` (`fixtures/wire/welcome.json`): proto 17, memberId `m1`,
  resumed false, instance `AZp-RV62D2UMfl_z`, grace 600, embedded state.
  No `mediaUrl`/`relayUrl`/`feed`/`animeFlow` keys (no media up).
- standalone `state` immediately after welcome, byte-identical to
  `welcome.state` (`fixtures/wire/state.json`). 1 s heartbeats followed.
- `feed` seq 1: own `join`, after the first standalone state.
- `pong` (`fixtures/wire/pong.json`): `c` echoed, `s` = server ms.
- play → state with `wish:"play"`, feed seq 2 `play`; pause → state
  with `wish:"pause"`, feed seq 3 `pause`. Transport stayed `held`
  (no media), `eventId` stayed 0.
- report → next state shows `members[0].buffered: 6.0`.

## Frames received (connection 2, wrong secret)

`fixtures/wire/err-secret.json`, then the server closed the socket:

```json
{"t":"err","code":"secret","message":"wrong secret","for":"hello"}
```

Close code **4011**, reason `secret`. Matches the PROTOCOL.md table.

## Close codes observed

| Connection | Outcome |
|---|---|
| 1 (good hello) | client closed (1000); server logged `gone Probe (m1)`, member kept for grace |
| 2 (wrong secret) | server close **4011** `secret` after the `err` frame |

## Surprises vs docs/PROTOCOL.md

1. **`state.serverTime` freezes while held.** All 12 state frames
   (welcome.state + 11 standalone) carried the identical
   `serverTime` `2026-12-16T19:30:44.933985Z` across ~14 s of wall
   time, while feed `at` timestamps advanced normally. So
   `serverTime` is when the current `position` value was set, not a
   tick clock. A port must not extrapolate from it while `held`, and
   must not treat a frozen `serverTime` as a stale socket.
2. **Ordering: welcome → state → feed(join).** The standalone state
   right after welcome is byte-identical to `welcome.state`.
   `welcome.feed` was omitted (empty at welcome time), yet the
   member's own `join` feed line still arrived live, after welcome
   and that first state. Docs already warn welcome/state can race —
   match by `t`, and expect your own join feed post-welcome.
3. **`caps` false values are stripped.** Sent
   `jellyfin:false`; `members[].caps` echoed only
   `{"source":true,"resolve":true}`.
4. **Wish-only changes do not bump `eventId`.** play/pause with no
   media flipped `wish` and emitted feed lines, transport stayed
   `held`, `eventId` stayed 0. Consistent with "increases on seek,
   swap and transport changes", but worth pinning down.
5. **Change-driven state + feed, then the 1 s tick repeats the same
   state.** Each play/pause produced: state, feed, state again
   within the same second. Heartbeat states arrive every 1 s even
   when nothing changed (11 in ~7 s).
6. **No media up:** state has `mediaId:1` but no `media` key at all;
   a fresh member has `presence:"in"` and no `loading` key (loading
   only applies with media up).
7. **`/health` `version` is `0.0.0-dev`** under `dart run` (docs show
   app versions like `1.3.0`; server pubspec is 2.0.1). Treat
   `version` as an opaque string; gate on `proto*` fields only.
8. **`/health` `viewers` counts gone-in-grace members.** After the
   probe socket closed (no `bye`), viewers stayed 1. Docs do not
   define `viewers` precisely.
9. **Numbers on the wire are Dart doubles** where the field is a
   double: `position: 0.0`, `buffered: 0.0` / `6.0` (report sent
   ints `0`/`6`). Parsers see `6.0`; senders may send ints (accepted).
10. **Timestamps** are ISO-8601 UTC with microseconds
    (`2026-12-16T19:30:44.933985Z`) in both `serverTime` and feed
    `at`. `instance` was 22 chars of base64url alphabet.
11. **Feed frame** omits `target`/`targetId` when none, keeps
    `reason:""` even when empty, and carries `actorId` for self lines.

## Notes for the Rust port

- Match incoming frames by `t`, never order; welcome may be followed
  immediately by a duplicate standalone state.
- `welcome.state` is a full state object including its own `"t"`.
- Extrapolate position only while `transport == "playing"`;
  `serverTime` can stay frozen for the whole held period.
- `eventId` is for seek/swap/transport changes only — do not use it
  as a generic revision counter (wish changes don't move it).
- Strip `false` caps when sending/receiving `members[].caps` if
  byte-parity with the Dart client matters; parsers must tolerate
  either.
- Gate joins on `/health` proto range only; ignore `version`.
- Wrong-secret refusal: `err` code `secret`, message `wrong secret`,
  `for` `hello`, then close 4011 reason `secret`.
