#!/usr/bin/env bash
# bench-sync: the folder-sync pull benchmark (crates/sync-net/tests/it/bench.rs), optimised, through heavy.sh.
#
#   tools/bench-sync.sh                              20 000 files of 1-16 KB, 100 to a directory
#   tools/bench-sync.sh flat                         the same files, all in one directory
#   tools/bench-sync.sh large                        2 GB in files of 256 MB
#   tools/bench-sync.sh <shape file>                 a folder's shape (see --shape-of)
#   tools/bench-sync.sh --shape-of <folder> <file>   writes <folder>'s shape: sizes and layout, every name replaced
#
# Options before the shape: --files N (small, flat), --mb N (large), --rtt MS (each request served waits that long,
# as over a link with that round trip), --dir D (the folders are made below D: a disk's flushes decide much of a
# small file's cost), --debug (a debug build: quicker to build, slower to run).
#
# The optimised build is the release profile without its whole-program optimisation (fat LTO, one codegen unit: many
# minutes and gigabytes to build), in its own folder, target/bench, so neither the debug nor the release builds of
# other work are rebuilt. The test's folders are temporary and go when it ends.
set -euo pipefail
cd "$(dirname "$0")/.."

if [ "${1:-}" = "--shape-of" ]; then
  [ $# -eq 3 ] || { echo "usage: bench-sync.sh --shape-of <folder> <shape file>" >&2; exit 2; }
  # One line per file, "<size> <path>"; each directory and file gets a made-up name (the names say nothing of the
  # folder), the extension kept. Seedwell's own state (.seedwell) is left out.
  python3 - "$2" > "$3" <<'PY'
import os, sys
root, names = sys.argv[1], {}
def anon(part, is_file):
    if (part, is_file) not in names:
        ext = part.rsplit(".", 1)[1] if is_file and "." in part[1:] else ""
        names[(part, is_file)] = ("f%d" % len(names) if is_file else "d%d" % len(names)) + ("." + ext if ext else "")
    return names[(part, is_file)]
for top, dirs, files in os.walk(root):
    dirs[:] = sorted(d for d in dirs if not (top == root and d == ".seedwell"))
    rel = os.path.relpath(top, root)
    parts = [] if rel == "." else rel.split(os.sep)
    for f in sorted(files):
        path = os.path.join(top, f)
        if f.startswith(".seedwell") or os.path.islink(path):
            continue
        print(os.path.getsize(path), "/".join([anon(d, False) for d in parts] + [anon(f, True)]))
PY
  echo "wrote $(wc -l < "$3" | tr -d ' ') files' shape to $3"
  exit 0
fi

profile=(--release)
while [ $# -gt 0 ]; do
  case "$1" in
    --files) export SEEDWELL_BENCH_FILES="$2"; shift 2 ;;
    --mb) export SEEDWELL_BENCH_MB="$2"; shift 2 ;;
    --rtt) export SEEDWELL_BENCH_RTT_MS="$2"; shift 2 ;;
    --dir) mkdir -p "$2"; export SEEDWELL_BENCH_DIR="$(cd "$2" && pwd)"; shift 2 ;;
    --debug) profile=(); shift ;;
    -h|--help) sed -n '2,17p' "$0"; exit 0 ;;
    *) break ;;
  esac
done
export SEEDWELL_BENCH_SHAPE="${1:-small}"
if [ -f "$SEEDWELL_BENCH_SHAPE" ]; then SEEDWELL_BENCH_SHAPE="$(cd "$(dirname "$SEEDWELL_BENCH_SHAPE")" && pwd)/$(basename "$SEEDWELL_BENCH_SHAPE")"; fi
if [ ${#profile[@]} -gt 0 ]; then
  export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target/bench}"
  export CARGO_PROFILE_RELEASE_LTO=false CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 CARGO_PROFILE_RELEASE_INCREMENTAL=true
fi
exec tools/sysguard/heavy.sh cargo test ${profile[@]+"${profile[@]}"} -q -p seedwell-sync-net --test it bench::pull_bench -- --ignored --nocapture
