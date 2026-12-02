#!/usr/bin/env bash
# A torrent of many files in the chooser (SPEC 7A.6, 8.6): a sim archive of $BIG_FILES files (default 50000; try
# 200000; $BIG_SIZE its total, default 1 KB a file) is added and waits for a choice. Measures, under the latency probe (QALatency), the time from the add to
# the notifier's block with its checklist loaded, then the time of each step through the calls the clicks and keys
# make: the block's chevron (the checklist drawn), a folder's chevron, a tick, Select all, a filter typed and cleared.
# Prints one `bigchooser:` line per step, the probe's report, and shots of the popover and the chooser window.
# Fails when the block is not up within 60 s, a step takes over 1 s or a main-thread beat is over 250 ms.
# Own QA root (seedwell-qa-bigchooser).
set -uo pipefail
export QA_ROOT="/private/tmp/claude-501/seedwell-qa-bigchooser"
source "$(dirname "$0")/env.sh"
N="${BIG_FILES:-50000}"

now() { python3 -c 'import time; print(f"{time.time():.3f}")'; }
ms() { python3 -c "import sys; print(int((float(sys.argv[2]) - float(sys.argv[1])) * 1000))" "$1" "$2"; }
# step <label> <qa command...>: runs the commands, prints how long until the app had done them and laid them out.
step() {
  local label="$1"; shift
  local t0 t1 d; t0=$(now); qa_cmd "$@"; t1=$(now); d=$(ms "$t0" "$t1")
  echo "bigchooser: $label ${d} ms"
  [ "$d" -lt 1000 ] || { echo "  FAIL: $label took ${d} ms"; FAIL=1; }
}

qa_fresh
qa_write_config
qa_app_start --window-size 1180x820 || qa_end bigchooser
qa_setting transfers.ask_before_adding=always
"$CLI" --socket "$SOCK" dev on >/dev/null
qa_cmd "ui latency start"
t0=$(now)
# A small total (1 KB a file by default) keeps the sim's hashing short: tools/sysguard stops a seedwell process that runs
# for long while the Mac swaps, and the CLI waits for the hashing.
"$CLI" --socket "$SOCK" sim add archive --files "$N" --size "${BIG_SIZE:-$((N / 1000))MB}" --choose >"$QA_ROOT/sim.out" 2>&1 || {
  echo "  FAIL: sim add: $(tail -3 "$QA_ROOT/sim.out")"; FAIL=1
  for l in "${TMPDIR:-/tmp}"/seedwell-sim/*/host.log; do [ -f "$l" ] && echo "  $l: $(tail -5 "$l")"; done
}
t1=$(now)
echo "bigchooser: sim add (generate + add) $(ms "$t0" "$t1") ms"
qa_wait "starting state ~ picked" 60 >/dev/null || { echo "  FAIL: no checklist in the notifier"; FAIL=1; }
t2=$(now)
echo "bigchooser: add -> block with its chooser $(ms "$t1" "$t2") ms"
qa_shot "bigchooser-compact" popover
step "block chevron (checklist drawn)" "starting fold"
qa_shot "bigchooser-open" popover
state=$(qa_ask "choice state" | tail -1)
echo "  $state" | cut -c1-400
first=$(echo "$state" | sed -n 's/.*rows \["\([^"]*\)".*/\1/p')
step "folder chevron ($first)" "choice fold $first"
qa_shot "bigchooser-folder" popover
step "folder chevron again" "choice fold $first"
step "tick a folder" "choice tick $first"
step "every folder open" "choice open"
qa_shot "bigchooser-all-open" popover
step "select all" "choice all"
step "select all again" "choice all"
if qa_ask "choice filter page-1" | grep -q 'checked'; then
  step "filter typed" "choice filter page-12"
  step "filter narrowed" "choice filter page-123"
  qa_shot "bigchooser-filter" popover
  step "select all under the filter" "choice all"
  step "filter cleared (Esc)" "choice escape"
fi
step "chooser window" "chooser 0"
qa_wait "windows ~ chooser" 10 >/dev/null
qa_shot "bigchooser-window" chooser
qa_ask "ui latency report" | grep -E 'latency|beats|max|p99' | head -12
max=$(qa_ask "ui latency report" | grep -o '"max_ms":[0-9.]*' | head -1 | cut -d: -f2)
[ "${max%.*}" -lt 250 ] 2>/dev/null || { echo "  FAIL: a main-thread beat of ${max:-?} ms"; FAIL=1; }
"$CLI" --socket "$SOCK" sim clear >/dev/null 2>&1
# The sim's folder (in the system temp folder, ours alone: named after this root's socket), should clear leave it.
simdir=$(sed -n 's/.*data goes to \(.*seedwell-sim\/[0-9a-f]*\)\/sim[0-9]*\/data.*/\1/p' "$QA_ROOT/sim.out" | head -1)
qa_teardown
case "$simdir" in */seedwell-sim/*) rm -rf "$simdir";; esac
qa_end bigchooser
