#!/usr/bin/env bash
# Settings › Rules with its two groups (SPEC §7, §7.1a, §7.6): Seeding and Folders by content. Builds the user's example,
# a content group "Reality" that matches "below deck", against sim torrents named Below.Deck.S11E02, below_deck_s11e03
# and BelowDeck.S11E04 (and one other show it must not take); then its editor (icon grid, names, folders, the list of
# matches), Run on Existing's question and report, and the rows' pills. Own QA root (seedwell-qa-rules).
# Shots: app/build/qa/rules-*.png.
set -uo pipefail
export QA_ROOT="/private/tmp/claude-501/seedwell-qa-rules"
source "$(dirname "$0")/env.sh"
qa_fresh
qa_write_config
qa_app_start --window-size 1180x820 --show-window || qa_end rules
"$CLI" --socket "$SOCK" dev on >/dev/null
# Into the app's own folders (--app-folder), so the rules place them; one more added with its folder chosen (pinned):
# Run on Existing leaves it where it is, and names it with the reason (the group's folder is elsewhere).
for n in "Below.Deck.S11E02.1080p.WEB.h264" "below_deck_s11e03_720p" "BelowDeck.S11E04" "Other.Show.S01E01.1080p"; do
  "$CLI" --socket "$SOCK" sim add single --name "$n" --size 2MB --app-folder >>"$QA_ROOT/sim.out" 2>&1 || { echo "  FAIL: sim add $n: $(tail -2 "$QA_ROOT/sim.out")"; FAIL=1; }
done
"$CLI" --socket "$SOCK" sim add single --name "Below.Deck.Sailing.Yacht.S01E01" --size 2MB >>"$QA_ROOT/sim.out" 2>&1 || FAIL=1
done5() { "$CLI" --socket "$SOCK" list --json | python3 -I -c 'import json,sys; t=json.load(sys.stdin)["transfers"]; sys.exit(0 if sum(1 for x in t if x.get("progress", 0) >= 1) == 5 else 1)'; }
qa_until 90 done5 || { echo "  FAIL: the sims did not finish"; FAIL=1; }
qa_cmd "appearance dark" "settings rules" "rules-section rules"
qa_shot "rules-groups" settings

echo "== a content group: Reality, below deck"
REALITY="$HOMEROOT/Media/Reality"
mkdir -p "$REALITY"
qa_cmd "rules add-content"
qa_wait "rules state ~ *New group" 10 >/dev/null || FAIL=1
qa_cmd "rules name Reality" "rules icon reality" "rules add-term" "rules term 0 below deck" "rules add-term" "rules term 1 qi" "rules finished $REALITY"
qa_shot "rules-group-draft" settings
qa_cmd "rules save"
out=$(qa_wait "rules state ~ *Reality(4)" 15); echo "  $out"
check "the group takes the four Below Deck torrents" "$out" "*Reality(4)"
lacks "the other show is not in it" "$out" "Other.Show"
qa_cmd "settings-scroll top"; qa_shot "rules-group-editor" settings
qa_cmd "settings-scroll bottom"; qa_shot "rules-group-matches" settings

echo "== Run on Existing: the question, then the report"
qa_cmd "rules run"
qa_wait "windows ~ alert" 15 >/dev/null || { echo "  FAIL: no question"; FAIL=1; }
qa_shot "rules-run-question" alert
qa_cmd "alert 1"
out=$(qa_wait "rules state ~ footer Moving 3 torrents" 20); echo "  $out"
check "it says what it did" "$out" "Moving 3 torrents"
check "it names the torrent it leaves, and why" "$out" "placed by hand (a folder chosen when it was added, or Move to…), so it stays there (Below.Deck.Sailing.Yacht.S01E01)"
qa_until 60 sh -c "ls \"$REALITY\" | grep -c . | grep -q '^3$'" || { echo "  FAIL: the files did not reach $REALITY"; FAIL=1; }
ls "$REALITY"
qa_shot "rules-run-report" settings
qa_cmd "rules select type.tv"; qa_shot "rules-type-tv" settings

echo "== the rows: the group's pill"
qa_cmd "settings close" "section sharing" "scroll top"
qa_shot "rules-pill-sharing" main
qa_cmd "appearance light"; qa_shot "rules-pill-sharing-light" main
qa_cmd "settings rules" "rules select reality"; qa_shot "rules-group-editor-light" settings
# The sims' swarm and data go with the run.
"$CLI" --socket "$SOCK" sim clear >/dev/null 2>&1 || true
qa_end rules
