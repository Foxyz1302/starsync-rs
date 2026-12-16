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

export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
# Shared across worktrees, on DISK (repo target/, gitignored).
# /tmp here is a 16G tmpfs — target dirs there are pinned RAM and
# caused OOMs; never point this at /tmp again.
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/home/foxyz/Projects/Apps/starsync/target}"
# Contain builds in a memory-capped scope: a runaway test binary
# (anon RSS hit 13.9G on 2026-12-17, killing opencode-serve with it)
# must only kill the build, never the parent opencode daemon.
if [ -z "${CARGO_NO_SCOPE:-}" ] && command -v systemd-run >/dev/null 2>&1; then
  exec systemd-run --user --scope --quiet -p "MemoryMax=${CARGO_MEMORY_MAX:-10G}" cargo "$@"
fi
exec cargo "$@"
