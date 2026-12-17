#!/bin/sh
# Update this install from the signed Starsync RS release feed.
# Whole-folder update (app, server, icons, scripts) when the signed manifest
# carries a bundle archive; otherwise the standalone app executable.
# Needs python3 on PATH (no other dependencies).
ROOT="$(cd "$(dirname "$0")" && pwd)" || exit 1
export STARSYNC_INSTALL_ROOT="$ROOT"
if command -v python3 >/dev/null 2>&1; then
  exec python3 "$ROOT/update.py" "$@"
elif command -v python >/dev/null 2>&1; then
  exec python "$ROOT/update.py" "$@"
fi
echo "update.sh needs Python 3 on PATH" >&2
exit 1
