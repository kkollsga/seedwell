#!/usr/bin/env bash
# Pause in the notifier and what a held torrent starts with (SPEC 7A.6, 7A.7, 8.6; own QA root seedwell-qa-pause):
# a season pack waiting for a choice and a movie counting down (120 s) share the popover, each with Pause, Cancel and Start.
# The pack's checklist is the torrent's own folders (Season 1/ stepped into, Extras/ and Subs/ foldable) with the
# filter; a block's Pause puts it away and leaves the torrent held; putting the popover away (its ×, a click
# elsewhere) is Pause for every block: the countdown stops and nothing starts. Then a torrent bigger than the free
# space of its folder (a 4 MB disk image) waits with nothing ticked and Start disabled. Asserts the engine's states
# through the CLI after every step; shots: app/build/qa/pause-*.png.
set -uo pipefail
export QA_ROOT="/private/tmp/claude-501/seedwell-qa-pause"
source "$(dirname "$0")/env.sh"

qa_fresh
QA_START_DELAY=120 qa_write_config
python3 -I "$REPO/app/qa/make_torrents.py" --out "$QA_ROOT/lib" --special season --start 1 >/dev/null
qa_app_start --window-size 1180x820 || qa_end pause
qa_setting transfers.ask_before_adding=multi_file
"$CLI" --socket "$SOCK" add "$(ls "$QA_ROOT"/lib/torrents/*Night.Harbor*.torrent | head -1)" >/dev/null
qa_until 10 qa_listed awaiting-choice Harbor || { echo "  FAIL: the pack does not wait for a choice"; FAIL=1; }
python3 -I "$REPO/app/qa/make_torrents.py" --out "$QA_ROOT/movie" --count 1 --start 14 >/dev/null
"$CLI" --socket "$SOCK" add "$QA_ROOT"/movie/torrents/*.torrent >/dev/null
qa_until 10 qa_listed pending Bunny || { echo "  FAIL: the movie does not count down"; FAIL=1; }
states() { "$CLI" --socket "$SOCK" list --json --limit 50 | python3 -c "
import json,sys
for t in json.load(sys.stdin)['transfers']:
    p = t.get('pending') or {}
    print(t['name'][:14], t['state'], 'paused' if p.get('paused') else '')" | tr '\n' ';'; }

echo "== two blocks, each with Pause, Cancel and Start"
qa_wait "starting state ~ items 2" 10 >/dev/null || { echo "  FAIL: not two blocks"; FAIL=1; }
qa_shot "pause-two-blocks" popover
echo "== the pack's checklist: its own folders, then the filter"
qa_cmd "starting fold Harbor"
s=$(qa_ask "choice state" | tail -1); echo "  $s" | cut -c1-260
check "Season 1/ is stepped into: Extras/ and Subs/ at the top" "$s" 'rows ["Extras", "Subs"'
qa_cmd "choice fold Subs"
qa_shot "pause-tree" popover
s=$(qa_ask "choice filter e02" | tail -1)
check "the filter shows the matching files with their folder" "$s" 'rows ["Subs", "Night.Harbor.S01E02.en.srt", "Night.Harbor.S01E02.1080p.WEB-DL.mkv"]'
qa_shot "pause-filter" popover
s=$(qa_ask "choice escape" | tail -1)
check "Escape in the field clears it, the folds as they were" "$s" 'count 14'
qa_cmd "choice fold Subs"

echo "== a block's Pause: the block goes, the torrent stays held"
qa_cmd "starting later Harbor"
s=$(qa_ask "starting state" | tail -1)
check "only the countdown is left" "$s" "items 1"
s=$(states); check "the pack still waits for a choice" "$s" "Night.Harbor.S awaiting-choice"
qa_shot "pause-one-left" popover

echo "== putting the popover away is Pause for every block"
qa_cmd "starting dismiss"
qa_until 5 bash -c "\"$CLI\" --socket \"$SOCK\" list --json | grep -q '\"paused\": *true'" || true
s=$(states); echo "  $s"
check "the countdown stopped" "$s" "pending paused"
check "the pack still waits" "$s" "awaiting-choice"
lacks "nothing started" "$s" "downloading"
s=$(qa_ask "starting state" | tail -1)
check "the popover is closed" "$s" "shown false"

echo "== a torrent bigger than the free space of its folder waits with nothing ticked"
VOL="$QA_ROOT/vol1"; IMG="$QA_ROOT/vol1.dmg"; mkdir -p "$VOL"
hdiutil create -size 4m -type UDIF -fs "HFS+" -volname SeedwellTiny "$IMG" >/dev/null && hdiutil attach "$IMG" -mountpoint "$VOL" -nobrowse >/dev/null
qa_setting transfers.ask_before_adding=always
python3 -I "$REPO/app/qa/make_torrents.py" --out "$QA_ROOT/big" --count 1 --start 14 --seed 9 --scale 8 >/dev/null  # ~8 MB: more than the 4 MB disk, quick to make (tools/sysguard stops a long python3 while the Mac swaps)
"$CLI" --socket "$SOCK" add "$QA_ROOT"/big/torrents/*.torrent --save-path "$VOL/dl" >/dev/null
qa_wait "starting state ~ picked" 20 >/dev/null || { echo "  FAIL: no block for the big torrent ($(states))"; FAIL=1; }
s=$(qa_ask "starting state" | tail -1); echo "  $s" | cut -c1-260
check "nothing ticked" "$s" "picked 0 bytes of"
s=$(qa_ask "ui state" | tail -1)
check "Start is disabled" "$s" "confirm false"
qa_cmd "starting fold"
qa_shot "pause-nospace" popover

qa_end pause
