#!/usr/bin/env bash
# cargo-guard.sh — run cargo with this machine's OOM guardrails baked in.
# Usage: scripts/cargo.sh <cargo args...>
# Refuses to build when available RAM is below the floor (the machine:
# 31G RAM, no swap, heavy desktop baseline, /tmp is RAM-backed tmpfs).
set -euo pipefail

MIN_AVAIL_MB="${CARGO_GUARD_MIN_AVAIL_MB:-3072}"
avail_mb=$(free -m | awk '/^Mem:/ {print $7}')
if [ "${avail_mb:-0}" -lt "$MIN_AVAIL_MB" ]; then
  echo "cargo-guard: only ${avail_mb}MiB available (floor ${MIN_AVAIL_MB}MiB) — refusing to build. Close something or wait." >&2
  exit 1
fi

tmp_use=$(df -P /tmp | awk 'NR==2 {print $5}' | tr -d '%')
if [ "${tmp_use:-0}" -ge 85 ]; then
  echo "cargo-guard: /tmp tmpfs at ${tmp_use}% — target dirs live in RAM; delete finished target dirs before building." >&2
  exit 1
fi

export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/tmp/opencode/starsync-gpu-target}"
exec cargo "$@"
