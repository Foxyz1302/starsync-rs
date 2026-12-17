#!/usr/bin/env bash
# Package the Linux release tarball: dist/starsync-<version>-linux-x64.tar.gz
# containing one top-level folder with starsync-rs, starsync-server, the
# update script, the systemd service, desktop entry/icons, third-party
# licenses and packaging notes. See scripts/sign-update.py for separate signed
# release assets.
#
# Usage: scripts/package-linux.sh [--skip-build]
#   --skip-build  reuse the existing release binaries in the target dir
# The build goes through scripts/cargo.sh (OOM guardrails: -j2,
# shared on-disk target, MemoryMax scope). If the release link is
# killed by the scope, raise it for this run only, e.g.:
#   CARGO_MEMORY_MAX=16G scripts/package-linux.sh
# Both binaries are stamped with VERSION: starsync-rs reads
# STARSYNC_RELEASE_VERSION, the dedicated server (server-core) reads
# APP_VERSION, so the build sets both.
set -euo pipefail

SKIP_BUILD=0
for arg in "$@"; do
  case "$arg" in
    --skip-build) SKIP_BUILD=1 ;;
    *) echo "usage: $0 [--skip-build]" >&2; exit 1 ;;
  esac
done

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
NAME="starsync"
ARCH="x64"

VERSION="${VERSION:-$(sed -n 's/^version = "\([^"]*\)".*/\1/p' "$ROOT/Cargo.toml" | head -n 1)}"
if [[ -z "$VERSION" ]]; then echo "error: version not found in $ROOT/Cargo.toml" >&2; exit 1; fi

if [[ "$SKIP_BUILD" != "1" ]]; then
  STARSYNC_RELEASE_VERSION="$VERSION" APP_VERSION="$VERSION" \
    "$ROOT/scripts/cargo.sh" build --release -p starsync -p starsync-server
fi

# Mirror scripts/cargo.sh's target-dir default (shared on-disk dir).
TARGET_DIR="${CARGO_TARGET_DIR:-/home/foxyz/Projects/Apps/starsync/target}"
if [[ ! -x "$TARGET_DIR/release/starsync-rs" && -x "$ROOT/target/release/starsync-rs" ]]; then
  TARGET_DIR="$ROOT/target"
fi
BIN="$TARGET_DIR/release/starsync-rs"
SERVER_BIN="$TARGET_DIR/release/starsync-server"
[[ -x "$BIN" ]] || { echo "error: release binary missing (build first): $BIN" >&2; exit 1; }
[[ -x "$SERVER_BIN" ]] || { echo "error: release server binary missing (build first): $SERVER_BIN" >&2; exit 1; }

SERVER_VERSION_LINE="$("$SERVER_BIN" --help 2>/dev/null | head -n 1 || true)"
if [[ "$SERVER_VERSION_LINE" =~ ^starsync-server\ ([^[:space:]]+)\ \(proto\ [0-9]+\)$ ]]; then
  if [[ "${BASH_REMATCH[1]}" != "$VERSION" ]]; then
    echo "error: starsync-server is stamped ${BASH_REMATCH[1]}, expected $VERSION (set STARSYNC_RELEASE_VERSION and APP_VERSION when building, or omit --skip-build)" >&2
    exit 1
  fi
elif [[ "$SKIP_BUILD" == "1" ]]; then
  echo "warning: could not read the embedded version from $SERVER_BIN" >&2
fi

FOLDER="$NAME-$VERSION-linux-$ARCH"
DIST="$ROOT/dist"
STAGE_ROOT="$DIST/.package-stage"
STAGE="$STAGE_ROOT/$FOLDER"
TARBALL="$DIST/$FOLDER.tar.gz"
rm -rf "$STAGE_ROOT"
mkdir -p "$STAGE/share/applications" "$STAGE/share/doc/$NAME" "$DIST"

install -m 755 "$BIN" "$STAGE/starsync-rs"
install -m 755 "$SERVER_BIN" "$STAGE/starsync-server"
install -m 755 "$ROOT/packaging/linux/update.sh" "$STAGE/update.sh"
install -m 644 "$ROOT/packaging/update.py" "$STAGE/update.py"
install -m 644 "$ROOT/packaging/linux/starsync.service" "$STAGE/starsync.service"
install -m 644 "$ROOT/packaging/linux/starsync.desktop" "$STAGE/share/applications/starsync-rs.desktop"
cp -r "$ROOT/packaging/linux/icons" "$STAGE/share/icons"
install -m 644 "$ROOT/packaging/linux/README.packaging.txt" "$STAGE/share/doc/$NAME/README.packaging.txt"
if [[ -f "$ROOT/LICENSE" ]]; then
  install -m 644 "$ROOT/LICENSE" "$STAGE/LICENSE"
fi
python3 "$ROOT/scripts/third-party-licenses.py" linux "$STAGE/THIRD_PARTY_LICENSES.txt"

tar -czf "$TARBALL" -C "$STAGE_ROOT" "$FOLDER"
rm -rf "$STAGE_ROOT"
echo "packaged: $TARBALL"
tar -tzf "$TARBALL"
ls -lh "$TARBALL"
