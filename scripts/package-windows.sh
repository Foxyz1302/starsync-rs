#!/usr/bin/env bash
# Package the Windows release: dist/starsync-<version>-windows-x64.zip
# (or .tar.gz when zip is unavailable) containing one top-level folder
# with starsync-rs.exe, starsync-server.exe, libmpv-2.dll, update.bat,
# third-party licenses and packaging notes. See scripts/sign-update.py for
# separate signed release assets.
#
# Usage: scripts/package-windows.sh [--stage-only] [--skip-build]
#   --stage-only   assemble the package from prebuilt exes + DLL
#                  (no cargo invocation; used to verify staging)
#   --skip-build   reuse the existing release exes for $TARGET
#
# Toolchain (TARGET env, default by host):
#   - On a Windows host (MSYS2/MINGW/Cygwin shell): x86_64-pc-windows-msvc.
#     The Rune pin's README recommends MSVC — rustup's default, needs
#     only the Visual Studio C++ build tools (or rust-lld as linker,
#     the pin repo's own .cargo/config.toml trick).
#   - Cross from Linux: x86_64-pc-windows-gnu, which needs MinGW-w64
#     binutils on PATH (dlltool for raw-dylib imports) plus a mingw
#     gcc — see the pin README's GNU paragraph.
# Linking needs a libmpv import library for `-lmpv` (rsmpv-sys):
# MPV_LIBRARY_DIR points the linker at a folder containing it —
# MSVC: mpv.lib; GNU: libmpv.dll.a (generate from the DLL with
# gendef + dlltool when your build ships only the DLL).
#
# The DLL (MPV_DLL_PATH) MUST be an LGPL build (`-Dgpl=false`):
# this app is MIT/Apache and the GPL libmpv build must never ship
# in its packages. The script verifies presence and name and
# prints this note; it cannot verify the build flags from the DLL.
# MPV_LICENSE_PATH (optional) copies the DLL's license text in as
# libmpv-licenses.txt and includes it in THIRD_PARTY_LICENSES.txt.
#
# Both exes are stamped with VERSION: starsync-rs reads
# STARSYNC_RELEASE_VERSION, the dedicated server (server-core) reads
# APP_VERSION, so the build sets both.
#
# The build goes through scripts/cargo.sh (OOM guardrails: -j2,
# shared on-disk target, MemoryMax scope).
set -euo pipefail

SKIP_BUILD=0
STAGE_ONLY=0
for arg in "$@"; do
  case "$arg" in
    --skip-build) SKIP_BUILD=1 ;;
    --stage-only) STAGE_ONLY=1 ;;
    *) echo "usage: $0 [--stage-only] [--skip-build]" >&2; exit 1 ;;
  esac
done
if [[ "$STAGE_ONLY" == "1" && "$SKIP_BUILD" == "1" ]]; then
  echo "error: --stage-only and --skip-build are mutually exclusive" >&2; exit 1
fi

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
NAME="starsync"
ARCH="x64"

# Default target by host shell: msvc on Windows hosts (pin README:
# MSVC is rustup's default there), gnu for Linux cross builds.
if [[ -z "${TARGET:-}" ]]; then
  case "$(uname -s)" in
    MINGW*|MSYS*|CYGWIN*) TARGET="x86_64-pc-windows-msvc" ;;
    *) TARGET="x86_64-pc-windows-gnu" ;;
  esac
fi

VERSION="${VERSION:-$(sed -n 's/^version = "\([^"]*\)".*/\1/p' "$ROOT/Cargo.toml" | head -n 1)}"
if [[ -z "$VERSION" ]]; then echo "error: version not found in $ROOT/Cargo.toml" >&2; exit 1; fi

# --- libmpv DLL: presence + licensing gate (always, both modes) ---
echo "packaging: libmpv-2.dll must be an LGPL (-Dgpl=false) build —"
echo "  Starsync is MIT/Apache; never package the GPL libmpv build."
if [[ -z "${MPV_DLL_PATH:-}" ]]; then
  echo "error: MPV_DLL_PATH is not set (path to the LGPL libmpv-2.dll)" >&2
  exit 1
fi
[[ -f "$MPV_DLL_PATH" ]] || { echo "error: MPV_DLL_PATH not found: $MPV_DLL_PATH" >&2; exit 1; }
if [[ "$(basename "$MPV_DLL_PATH")" != "libmpv-2.dll" ]]; then
  echo "error: DLL must be named libmpv-2.dll (the import library encodes that name): $MPV_DLL_PATH" >&2
  exit 1
fi
if command -v file >/dev/null 2>&1; then
  desc="$(file -b "$MPV_DLL_PATH")"
  case "$desc" in
    *PE32+*x86-64*) : ;;
    *) echo "warning: $MPV_DLL_PATH does not look like a PE32+ x86-64 DLL: $desc" >&2 ;;
  esac
fi
export MPV_LIBRARY_DIR="${MPV_LIBRARY_DIR:-$(dirname "$MPV_DLL_PATH")}"

# --- exes ---
TARGET_DIR="${CARGO_TARGET_DIR:-/home/foxyz/Projects/Apps/starsync/target}"
EXE="$TARGET_DIR/$TARGET/release/starsync-rs.exe"
SERVER_EXE="$TARGET_DIR/$TARGET/release/starsync-server.exe"
if [[ "$STAGE_ONLY" != "1" && "$SKIP_BUILD" != "1" ]]; then
  STARSYNC_RELEASE_VERSION="$VERSION" APP_VERSION="$VERSION" \
    "$ROOT/scripts/cargo.sh" build --release --target "$TARGET" -p starsync -p starsync-server
fi
if [[ ! -f "$EXE" && -f "$ROOT/target/$TARGET/release/starsync-rs.exe" ]]; then
  EXE="$ROOT/target/$TARGET/release/starsync-rs.exe"
fi
if [[ ! -f "$SERVER_EXE" && -f "$ROOT/target/$TARGET/release/starsync-server.exe" ]]; then
  SERVER_EXE="$ROOT/target/$TARGET/release/starsync-server.exe"
fi
[[ -f "$EXE" ]] || { echo "error: release exe missing (build first): $EXE" >&2; exit 1; }
[[ -f "$SERVER_EXE" ]] || { echo "error: release server exe missing (build first): $SERVER_EXE" >&2; exit 1; }

FOLDER="$NAME-$VERSION-windows-$ARCH"
DIST="$ROOT/dist"
STAGE_ROOT="$DIST/.package-stage-windows"
STAGE="$STAGE_ROOT/$FOLDER"
rm -rf "$STAGE_ROOT"
mkdir -p "$STAGE" "$DIST"

install -m 755 "$EXE" "$STAGE/starsync-rs.exe"
install -m 755 "$SERVER_EXE" "$STAGE/starsync-server.exe"
install -m 644 "$MPV_DLL_PATH" "$STAGE/libmpv-2.dll"
install -m 644 "$ROOT/packaging/windows/update.bat" "$STAGE/update.bat"
install -m 644 "$ROOT/packaging/update.py" "$STAGE/update.py"
install -m 644 "$ROOT/packaging/windows/README.packaging.txt" "$STAGE/README.packaging.txt"
if [[ -n "${MPV_LICENSE_PATH:-}" ]]; then
  [[ -f "$MPV_LICENSE_PATH" ]] || { echo "error: MPV_LICENSE_PATH not found: $MPV_LICENSE_PATH" >&2; exit 1; }
  install -m 644 "$MPV_LICENSE_PATH" "$STAGE/libmpv-licenses.txt"
  python3 "$ROOT/scripts/third-party-licenses.py" windows "$STAGE/THIRD_PARTY_LICENSES.txt" \
    --root "$ROOT" --target "$TARGET" --libmpv-licenses "$MPV_LICENSE_PATH"
else
  echo "warning: MPV_LICENSE_PATH not set; THIRD_PARTY_LICENSES.txt has no libmpv license text" >&2
  python3 "$ROOT/scripts/third-party-licenses.py" windows "$STAGE/THIRD_PARTY_LICENSES.txt" \
    --root "$ROOT" --target "$TARGET"
fi
if [[ -f "$ROOT/LICENSE" ]]; then
  install -m 644 "$ROOT/LICENSE" "$STAGE/LICENSE"
fi

if command -v zip >/dev/null 2>&1; then
  ARCHIVE="$DIST/$FOLDER.zip"
  rm -f "$ARCHIVE"
  (cd "$STAGE_ROOT" && zip -qr "$ARCHIVE" "$FOLDER")
else
  ARCHIVE="$DIST/$FOLDER.tar.gz"
  rm -f "$ARCHIVE"
  tar -czf "$ARCHIVE" -C "$STAGE_ROOT" "$FOLDER"
fi
rm -rf "$STAGE_ROOT"
echo "packaged: $ARCHIVE"
if [[ "$ARCHIVE" == *.zip ]]; then
  unzip -l "$ARCHIVE" || true
else
  tar -tzf "$ARCHIVE"
fi
ls -lh "$ARCHIVE"
