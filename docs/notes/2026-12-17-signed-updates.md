# Signed desktop updates

Settings → Updates → Check now fetches release metadata on request. Stable considers
final releases. Dev picks the higher eligible SemVer from stable and prerelease feeds.
Build metadata alone never triggers a reinstall. The current build is the version
floor. A mirror could withhold newer releases. There is no feed freshness guarantee.

Install requires a second click. Linux and Windows x64 clients stream the selected
executable into a temporary folder beside the app and check its signed length,
SHA-256 and file magic. Linux keeps a hard link to the old executable before renaming
the replacement. Windows moves the original aside and tries to restore it if
replacement fails. Keep the app open until completion, then restart manually.
The previous executable remains under the displayed .starsync-backup-* directory.
To roll back, close the app and copy the saved executable back over the new one.
Remove the backup once the upgrade is confirmed. Use the full package for changes
to libmpv, icons or other supporting files, or for a read-only installation.

## Publisher setup

This implements the detached Ed25519 signing convention from Flutter's
distribution.dart and signing.dart, with a separate Rust product, feed and
executable format. Flutter archives are ineligible. The default trust anchor is
the Starsync publisher public key from distribution.dart. To use another publisher,
set STARSYNC_UPDATE_PUBLIC_KEY to the Base64 raw 32-byte Ed25519 public key
**at build time** for all clients before distributing them. Mirrors cannot supply
keys. Keep the signing key offline. Rotation requires a trusted new build.

No release is included. To make an example Linux release, from the repository root
on the build host run

```sh
VERSION=0.2.0 CARGO_TARGET_DIR="$PWD/target" bash scripts/package-linux.sh
```

For Windows use scripts/package-windows.sh with the same VERSION. Packaging embeds
STARSYNC_RELEASE_VERSION. For prebuilt executables set that variable during the
original Cargo build. Check the displayed version, architecture and launch behavior
on each target. Transfer the tested binaries to the signing host. With Python 3 and
OpenSSL 3 run

```sh
python3 scripts/sign-update.py --key /offline/publisher.pem \
  --output dist/update-0.2.0 --version 0.2.0 \
  --base-url https://github.com/Foxyz1302/starsync-rs/releases/download/v0.2.0 \
  --linux target/release/starsync-rs --notes 'Release notes'
```

Add --windows followed by the path to starsync-rs.exe for Windows. The tool prints
the public key. Compare it with the client pin before publishing. It writes raw
versioned assets and a schema 1 starsync-rs manifest plus a Base64 signature over
its exact bytes. Check the protocol number (default 17). Upload the assets to the
specified HTTPS directory first. Then publish manifest.json and manifest.json.sig
together under updates/ on Foxyz1302/starsync-rs main, without reformatting. A
prerelease version such as 0.2.1-dev.1 generates manifest-dev.json and its .sig.
Each executable must fit within 512 MiB. The client limits JSON to 256 KiB and
signature files to 4 KiB.

An optional HTTPS config address under More requires its own adjacent .sig made
with the same key. An unavailable or invalid configured document fails the check.
Clear the address to restore defaults. Example signed JSON content follows.

```json
{"product":"starsync-rs","schema":1,"updates":{"stable":["https://example.org/manifest.json"],"dev":[]}}
```

Each channel tries up to three configured manifests followed by the built-in
GitHub raw URL. Each requires its own signature. Invalid signatures stop the check.
Use HTTPS addresses without credentials, query strings or fragments.

## Local verification

```sh
bash scripts/cargo.sh test --locked -p starsync -- update::
bash scripts/cargo.sh test --locked -p starsync -- publisher_tool_to_verified_install --ignored
```

The second test runs on Linux with a temporary key and a synthetic executable.
It checks publishing, verification, installation and backup without running the
payload or contacting a live release server.
