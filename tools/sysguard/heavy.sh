#!/usr/bin/env bash
# heavy: runs one heavy command (cargo build/test, a bench, a VM) only when the Mac has room, and
# only one at a time across every agent and shell.
#
#   tools/sysguard/heavy.sh cargo test --release -p seedwell-engine
#
# Waits (printing why) while another heavy job holds the lock or memory is at or below MIN_FREE
# (default 40 %, from kern.memorystatus_level), then runs the command with CARGO_BUILD_JOBS=8 (of 10 cores; the memory gate
# above is the safety, not a low job count) unless the caller set it. The lock is a directory, released when the command exits, even on Ctrl-C.
set -uo pipefail
MIN_FREE="${MIN_FREE:-40}"
# Machine-specific settings (untracked, optional): HEAVY_LOCK, SYSGUARD_LOG, SYSGUARD_EXTRA.
# A git worktree has no copy of the untracked file: it uses the main checkout's, so every worktree shares one lock.
LOCAL_ENV="$(dirname "$0")/local.env"
if [ ! -f "$LOCAL_ENV" ]; then
  common="$(git -C "$(dirname "$0")" rev-parse --path-format=absolute --git-common-dir 2>/dev/null)" &&
    LOCAL_ENV="$(dirname "$common")/tools/sysguard/local.env"
fi
# shellcheck source=/dev/null
[ -f "$LOCAL_ENV" ] && . "$LOCAL_ENV"
# Not $TMPDIR: a sandboxed session gets its own, and the lock must be one for every agent and shell of this user.
LOCK="${HEAVY_LOCK:-/tmp/seedwell-heavy-$(id -u).lock}"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-8}"
[ $# -gt 0 ] || { echo "usage: heavy.sh <command...>" >&2; exit 2; }

said=""
while true; do
  if mkdir "$LOCK" 2>/dev/null; then
    echo "$$ $(date +%T) $*" > "$LOCK/owner"
    f=$(sysctl -n kern.memorystatus_level)
    [ "$f" -gt "$MIN_FREE" ] && break
    rm -rf "$LOCK"
    why="memory ${f}% free (need > ${MIN_FREE}%)"
  else
    owner=$(cat "$LOCK/owner" 2>/dev/null)
    pid=${owner%% *}
    # A lock left by a process that no longer exists is stale.
    if [ -n "$pid" ] && ! kill -0 "$pid" 2>/dev/null; then rm -rf "$LOCK"; continue; fi
    why="another heavy job is running: ${owner:-unknown}"
  fi
  [ "$why" != "$said" ] && echo "heavy: waiting, $why" >&2 && said="$why"
  sleep 10
done
trap 'rm -rf "$LOCK"' EXIT INT TERM
# A compile cache server (sccache, when the user's cargo config uses it) keeps the TMPDIR of whoever started it. A
# session's scratch TMPDIR goes when that session ends, and every compile after it failed with "Failed to create temp
# dir" (2026-12-06). A server whose TMPDIR is gone is stopped, and one is started with the system's /tmp, which stays.
if command -v sccache >/dev/null 2>&1; then
  for p in $(pgrep -x sccache 2>/dev/null); do
    t=$(ps -E -ww -o command= -p "$p" 2>/dev/null | tr ' ' '\n' | sed -n 's/^TMPDIR=//p' | head -1)
    [ -n "$t" ] && [ ! -d "$t" ] && { echo "heavy: restarting sccache (its temp folder $t is gone)" >&2; sccache --stop-server >/dev/null 2>&1; }
  done
  pgrep -x sccache >/dev/null 2>&1 || TMPDIR=/tmp sccache --start-server >/dev/null 2>&1 || true
fi
"$@"
