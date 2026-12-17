# Server and release packaging (Track A3)

Date: 2026-12-17. Branch `feat/server-packaging` (from `0e5e950`).

The release bundle now ships both Rust binaries — the desktop app
`starsync-rs` and the dedicated server `starsync-server` — with the
systemd unit, signed bundle update scripts, third-party license list and
install notes. The signed Ed25519 manifest/RemoteConfig scheme is kept;
the friend's unsigned archive updater is not used.

## Bundle layout

Linux `dist/starsync-<version>-linux-x64.tar.gz` (one top-level folder):

```
starsync-<version>-linux-x64/
  starsync-rs
  starsync-server
  update.sh / update.py
  starsync.service
  THIRD_PARTY_LICENSES.txt
  share/applications/starsync-rs.desktop
  share/icons/hicolor/...
  share/doc/starsync/README.packaging.txt
```

Windows `dist/starsync-<version>-windows-x64.zip`:

```
starsync-<version>-windows-x64/
  starsync-rs.exe
  starsync-server.exe
  libmpv-2.dll
  libmpv-licenses.txt        (when MPV_LICENSE_PATH is supplied)
  update.bat / update.py
  THIRD_PARTY_LICENSES.txt
  README.packaging.txt
```

`scripts/package-linux.sh` and `scripts/package-windows.sh` build both
packages with `-p starsync -p starsync-server`. The desktop entry keeps
the `starsync-rs.desktop` name and `x-scheme-handler/starsync` registration.

### Server runtime assets

Inspected `server/` and `server-core/`: the dedicated server is a
self-contained binary. `server/src/assets.rs` is the in-memory avatar/art
HTTP route store, not a static web/UI bundle; there are no `include_str!`/
`include_bytes!` assets, no built-in web page and no shipped config file.
Defaults come from CLI flags (`--help`) and `AppConfig::from_map`; yt-dlp
is downloaded into `state_dir("yt-dlp")` on first use; logs go to
`--log-dir`, else next to `--config`, else next to the binary, else
`~/.cache/watch-together/`; under systemd both use `$STATE_DIRECTORY`.
No extra runtime files are copied into the package.

### Version embedding

- `starsync-rs`: `src/sync/connection.rs` reads
  `option_env!("STARSYNC_RELEASE_VERSION")`.
- `starsync-server`: `starsync-core`'s vendored `server-core/src/constants.rs`
  and `server-core/src/updater.rs` read `option_env!("APP_VERSION")`.
- Both packaging scripts therefore export `STARSYNC_RELEASE_VERSION="$VERSION"`
  and `APP_VERSION="$VERSION"` for the cargo build. No server source change
  was needed. Linux packaging with `--skip-build` also runs the staged
  `starsync-server --help` and refuses a version mismatch; prebuilt
  executables must be built with both variables set.

## Dedicated server install / systemd

`packaging/linux/starsync.service` is the Flutter `deploy/starsync.service`
unit ported to `ExecStart=/opt/starsync/starsync-server --port 8080 --secret
change-me` with `DynamicUser=true`, `StateDirectory=starsync` and
`NoNewPrivileges=true`. Unpack the tarball, rename the folder to
`/opt/starsync`, edit the unit (prefer `--config /etc/starsync.yaml` over a
secret on the command line), copy it to `/etc/systemd/system/`, then
`systemctl enable --now starsync`. Restart it after `update.sh`.

The server's `--help` lists all flags; config YAML keys and the Jellyfin
file format are in Flutter `docs/GUIDE.md` "Dedicated server" (port, secret,
name, mediaPath, advertiseHost, ytDlp, ytDlpDir, ytDlpCookies, animeFlow,
jellyfin). A ready server prints `READY port=… name=…` and stops on
SIGINT/SIGTERM.

**Legacy flags:** `starsync-server --upgrade` / `--check-update` still call
the vendored `server-core` updater, whose manifest URLs point at the old
unsigned Gitea feed and expect the Flutter archive layout. They are **not**
the supported bundle update path for Starsync RS; `update.sh` / `update.bat`
do not call them. Wiring them to the signed feed belongs to the updater
slice (C1) and is flagged here so nobody ships them as-is.

## Signing and publishing tools

### `scripts/sign-update.py` (existing schema extended additively)

Schema 1 product `starsync-rs`, `artifact: "executable"` and raw executable
assets stay unchanged (existing publishing test and client stay
compatible). New optional flags:

- `--linux-bundle starsync-<version>-linux-x64.tar.gz`
- `--windows-bundle starsync-<version>-windows-x64.zip`

Each requires the matching `--linux`/`--windows` raw executable. The tool
copies the archive into the output staging folder under its standard
release name, hashes it, and adds an optional top-level `bundles` map:

```json
"bundles": {
  "linux-x64": {"url": "…/starsync-0.2.0-linux-x64.tar.gz", "bytes": 123, "sha256": "…"},
  "windows-x64": {"url": "…/starsync-0.2.0-windows-x64.zip", "bytes": 456, "sha256": "…"}
}
```

The Rust client ignores unknown top-level keys and still reads `assets`,
`assetBytes`, `assetSha256`, `version`, `protocol`, `notes`, `channel`.
Without the bundle flags the manifest is byte-identical to before (no
`bundles` key). Example:

```sh
python3 scripts/sign-update.py --key /offline/publisher.pem \
  --output dist/update-0.2.0 --version 0.2.0 \
  --base-url https://github.com/Foxyz1302/starsync-rs/releases/download/v0.2.0 \
  --linux target/release/starsync-rs \
  --windows target/x86_64-pc-windows-gnu/release/starsync-rs.exe \
  --linux-bundle dist/starsync-0.2.0-linux-x64.tar.gz \
  --windows-bundle dist/starsync-0.2.0-windows-x64.zip \
  --notes 'Release notes'
```

See `docs/notes/2026-12-17-signed-updates.md` for the trust anchor,
protocol, feed locations and client behavior.

### `scripts/sign-config.py` (port of `tool/sign_config.dart`)

Python 3 + OpenSSL Ed25519, same `.sig` format as `sign-update.py` (one
base64 detached signature per line):

```sh
python3 scripts/sign-config.py --key /offline/publisher.pem                # normal
python3 scripts/sign-config.py --key old.pem --key new.pem                 # key handover
python3 scripts/sign-config.py --key key.pem --repo /tmp/repo --config updates/starsync-config.json --no-stage
```

It reads `updates/starsync-config.json` (relative to `--repo`, default repo
root), takes the serial from `git show HEAD:updates/starsync-config.json`
(none: 0), keeps the working file's serial when it is already above the
committed one, otherwise sets it to committed + 1, validates schema 1
(`serial` positive int, `configUrls` optional list of plain HTTPS
addresses, `updates.stable` and `updates.dev` non-empty HTTPS lists,
optional `nextKey` a base64 raw 32-byte Ed25519 public key), writes
indented JSON (`ensure_ascii=False`) and `<config>.sig`, verifies every
signature with OpenSSL, prints each public key and warns if it is not the
built-in trusted key, then stages both files with `git add` when inside a
worktree unless `--no-stage`.

`updates/starsync-config.json` is added with serial 1 and the built-in
`starsync-rs` addresses (`remote_config.dart` schema, mapped to the Rust
`src/update/remote.rs` URLs: raw GitHub `updates/starsync-config.json`,
`manifest.json`, `manifest-dev.json`). It is **unsigned in the tree**
until the owner runs `sign-config.py` with the offline key (which makes
the first published serial 2 because serial 1 is committed at HEAD).
Key rotation: sign a config carrying the new key in `nextKey` with the
current key; during a handover pass both `--key old.pem --key new.pem` so
the `.sig` has both lines. `nextKey` is optional and only a public key.

## Bundle update scripts (`update.sh` / `update.bat` + `update.py`)

`packaging/update.py` (Python 3 stdlib only, pure-Python RFC 8032 Ed25519
verification — no OpenSSL needed on client machines) is launched by thin
`update.sh` (Linux) / `update.bat` (Windows) wrappers:

- Default channel is inferred from the installed `starsync-server --help`
  version (`-dev.` → dev, else stable); `--dev`/`--channel` override.
- Reads the pinned publisher key (`STARSYNC_UPDATE_PUBLIC_KEY` overrides
  at runtime for forks), fetches the signed config (`--config-url` first,
  then built-in URL), verifies Ed25519 and uses its `updates.stable` /
  `updates.dev` lists (falling back to built-in manifest URLs); corrupted
  config is ignored and built-ins are used.
- Fetches up to three configured manifest URLs + built-in fallback per
  channel, requires `.sig` and schema 1 product `starsync-rs` matching the
  channel (stable = no prerelease, dev = prerelease), validates protocol,
  HTTPS asset URLs, 64-hex SHA-256 and 1..512 MiB bounds. `--manifest-url`
  overrides the manifest address. Refused/invalid signatures stop the
  check; missing manifests try the next address. Dev fetches both stable
  and dev and picks the newer SemVer, failing closed on refused metadata.
- `--check-update`/`--check` reports availability without changing files
  (including the required-update note when the manifest protocol is newer).
- Whole-folder update when `bundles[platform]` is present: downloads to
  `.update-download` inside the install root with progress, verifies exact
  byte length and SHA-256, extracts `.tar.gz`/`.zip` into
  `.update-staging` with path-traversal/symlink checks and wrapper-folder
  stripping, requires `starsync-rs` + `starsync-server`, then swaps
  top-level entries in sorted order moving old entries to `.update-backup`
  and rolling everything back on failure (POSIX; Windows uses per-file
  `.old` renames and sweeps leftovers on the next run), deletes backup and
  staging on success. Prints the restart note (app + systemd server).
- Backward-compatible fallback when the signed manifest has no `bundles`
  entry for the platform: applies the raw executable like the in-app
  updater (ELF/MZ magic, length/SHA-256, `.starsync-backup-*` holder with
  backup kept) and says supporting files need the full release.
- Cleans stale `.update-staging`/`.update-backup`/`.update-download` (and
  Windows `*.old*`) before applying. `--current-version`/`--current-protocol`
  and `--install-root` exist for tests/offline inspection. The manual
  updater does not persist a fetched config's `configUrls`/`nextKey` or
  handed-over keys (the app does, in its data dir); after a signing-key
  handover the manual updater needs a newer bundle with the new pinned
  key, or `STARSYNC_UPDATE_PUBLIC_KEY` for a fork.

Windows `update.bat` locates `py -3` or `python` on PATH and runs the same
`update.py`; there is no bundled Python or batch-only Ed25519 verifier, so
Windows bundle updates require Python 3 (documented in
`packaging/windows/README.packaging.txt`).

## Third-party licenses

`scripts/third-party-licenses.py` writes `THIRD_PARTY_LICENSES.txt` (~14 KiB,
no full license texts per crate) from the locked normal+build dependency
graph of `starsync` and `starsync-server` via
`cargo tree --locked --offline -p starsync -p starsync-server --edges
normal,build --prefix none --format '{p}|{l}'` (260 packages on Linux, 254
on the Windows target). It carries the bundled notices (full Lucide ISC
license, full Anime4K MIT license, uosc credit, Linux system-libmpv note
or Windows LGPL `libmpv-2.dll` note + `libmpv-licenses.txt` when supplied)
and the vendored rustysync server MIT attribution from `server/NOTICE.md`.

## Verification performed (2026-12-17)

- `bash -n scripts/package-linux.sh scripts/package-windows.sh scripts/cargo.sh packaging/linux/update.sh`
- `python3 -m py_compile scripts/sign-update.py scripts/sign-config.py scripts/third-party-licenses.py packaging/update.py`
- Ed25519 verifier tested against RFC 8032 test vector 1 and OpenSSL
  signatures (good/wrong-message/tampered rejected).
- `scripts/sign-config.py` smoke in a temporary git repo with a temporary
  OpenSSL Ed25519 key: serial bump from HEAD, multi-key handover `.sig`
  (2 lines, each verifies with its key and through `update.py`), invalid
  schema/config rejection, staging via `git add`.
- `scripts/sign-update.py` with a temporary key: legacy raw executable
  manifest has no `bundles` key; bundle manifest has `bundles` entries with
  exact bytes/SHA-256, signature verifies; local HTTPS end-to-end test of
  `update.sh` (config + manifest fetch, check-update, bundle download and
  swap, already-up-to-date, tampered manifest refusal, raw executable
  fallback with backup), plus archive rollback on injected mid-swap
  failure and rejection of an archive missing `starsync-server`.
- `scripts/package-linux.sh --skip-build` with the existing release
  `starsync-rs` binary (hardlinked into a temporary target dir) and a fake
  `starsync-server` printing the matching version: tarball listing includes
  both binaries, `update.sh`, `update.py`, `starsync.service`,
  `THIRD_PARTY_LICENSES.txt`, desktop entry, icons and README.
- `scripts/package-windows.sh --stage-only` with fake PE-named exes/DLL:
  zip lists/contains `starsync-rs.exe`, `starsync-server.exe`,
  `libmpv-2.dll`, `update.bat`, `update.py`, `THIRD_PARTY_LICENSES.txt`
  (with libmpv license text), `README.packaging.txt`.
- A real release build of `starsync-server` was not run here: other agents
  were running cargo tests in the shared target/release setup, so the
  Linux staging test used the existing `target/release/starsync-rs` and a
  fake server binary; the version check path was exercised. Windows
  executable build/run and Windows `.old` swap are unverified on this Linux
  host (Windows build remains blocked as noted in
  `docs/notes/2026-12-17-windows-support.md`).
