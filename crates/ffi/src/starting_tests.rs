//! The starting notifier (SPEC 7A.7, 8.6): which torrents it shows, each countdown, the choice blocks and the magnet
//! links fetching their files, when it shows, stays and closes, which block owns the keys, and its buttons.

use std::sync::atomic::Ordering;

use super::*;
use crate::chooser::tests::{at_home, choices, Fake};
use crate::chooser::HeldKey;
use crate::row_text::tests::row as plain_row;
use crate::types::{PendingStart, TransferState};

/// 2027-01-15, in ms.
const T0: u64 = 1_800_000_000_000;

impl PendingSource for Fake {
    fn choose(&self, id: &str) -> Result<bool, CoreError> {
        self.pending.lock().unwrap().push(format!("choose {id}"));
        self.choose.lock().unwrap().ok_or(CoreError::NotFound { id: id.into() })
    }
    fn pause(&self, id: &str, pause: bool) {
        if let Some(d) = *self.slow.lock().unwrap() {
            std::thread::sleep(d);
        }
        self.pending.lock().unwrap().push(format!("{} {id}", if pause { "pause" } else { "resume" }));
    }
    fn start_now(&self, id: &str) {
        self.pending.lock().unwrap().push(format!("start {id}"));
    }
}

/// A countdown's stop reaches the engine in time with a quick engine; the tests wait for it a little (it runs on a
/// thread of its own, within `UI_WAIT`).
fn asked(fake: &Fake) -> Vec<String> {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let want = |v: &Vec<String>| v.iter().filter(|a| a.starts_with("pause ")).count();
    let mut last = fake.pending.lock().unwrap().clone();
    while std::time::Instant::now() < end {
        std::thread::sleep(std::time::Duration::from_millis(5));
        let now = fake.pending.lock().unwrap().clone();
        if want(&now) == want(&last) && !now.is_empty() {
            return now;
        }
        last = now;
    }
    last
}

/// A look as the host's timer makes them: again until the checklists of the torrents that wait for a choice are in
/// (each is read and built on a thread of its own, waited for `UI_WAIT` at most per look).
fn look(s: &Starting, rows: Vec<TransferRow>, now_ms: u64, launch: bool) -> StartingPage {
    let waiting: Vec<String> = rows.iter().filter(|r| r.awaiting_choice && r.size_bytes > 0).map(|r| r.id.clone()).collect();
    let mut p = s.refresh(rows.clone(), now_ms, launch);
    for _ in 0..500 {
        if waiting.iter().all(|id| s.choices.loaded(id.clone()).is_some()) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        p = s.refresh(rows.clone(), now_ms, false);
    }
    p
}

fn starting() -> (Arc<Starting>, Arc<Fake>) {
    let (c, fake) = choices();
    (Starting::with(c, fake.clone(), Some("/Users/me".into())), fake)
}

fn wait(starts_in_ms: u64) -> Option<PendingStart> {
    Some(PendingStart { starts_at_ms: T0 + starts_in_ms, remaining_ms: starts_in_ms, paused: false })
}

fn row(id: &str, pending: Option<PendingStart>, awaiting: bool) -> TransferRow {
    let mut r = plain_row(id, TransferState::Queued);
    r.display_name = if id == "b" { "Sintel (2010)".into() } else { "Night of the Living Dead (1968)".into() };
    r.category = Category::Movie;
    r.size_bytes = 1_000_000_000;
    r.save_path = format!("/Users/me/Media/Movies/{id}");
    r.pending = pending;
    r.awaiting_choice = awaiting;
    r
}

fn magnet(id: &str) -> TransferRow {
    let mut r = row(id, None, false);
    r.size_bytes = 0;
    r.category = Category::Other;
    r.save_path = "/Users/me/Downloads/abcdef".into();
    r
}

fn ids(p: &StartingPage) -> Vec<&str> {
    p.blocks.iter().map(|b| b.id.as_str()).collect()
}

fn countdown(b: &StartingBlock) -> StartingCountdown {
    match b.state {
        StartingBlockState::Countdown { countdown } => countdown,
        ref s => panic!("not a countdown: {s:?}"),
    }
}

#[test]
fn each_torrent_counts_down_to_its_own_deadline() {
    let (s, _) = starting();
    let p = look(&s, vec![row("a", wait(10_000), false), row("b", wait(7_000), false), row("c", None, false)], T0, false);
    assert_eq!(ids(&p), ["a", "b"]);
    assert_eq!(starting_tick(countdown(&p.blocks[0]), T0 + 3_000).line, "Starting in 7 s");
    assert_eq!(starting_tick(countdown(&p.blocks[1]), T0 + 3_000).line, "Starting in 4 s", "each torrent counts to its own deadline");
    assert_eq!(p.blocks[0].line, "Starting in 10 s");
    assert_eq!(p.blocks[0].detail, format!("Movie · 1.0 GB · {}", at_home("Media/Movies")));
    assert_eq!(p.blocks[0].open_help, "Open in Seedwell");
    assert_eq!(p.show, StartingShow::Show { stays: false }, "a countdown alone can be clicked away");
    assert!(p.compact && p.close_help.is_some());
    assert_eq!(p.tick_ms, 1_000);
}

#[test]
fn the_line_counts_whole_seconds_down_and_only_says_zero_when_it_starts() {
    let c = StartingCountdown { starts_at_ms: T0 + 10_000, total_ms: 10_000, stopped_ms: None };
    assert_eq!(starting_tick(c, T0).line, "Starting in 10 s");
    assert_eq!(starting_tick(c, T0 + 2_990).line, "Starting in 8 s", "7.01 s left is still 8 on the clock");
    assert_eq!(starting_tick(c, T0 + 9_800).line, "Starting in 1 s");
    assert_eq!(starting_tick(c, T0 + 10_000).line, "Starting…");
    let t = starting_tick(StartingCountdown { stopped_ms: Some(4_000), ..c }, T0 + 60_000);
    assert_eq!((t.line.as_str(), t.paused), ("Paused", true));
}

#[test]
fn the_ring_starts_full_empties_at_the_deadline_and_keeps_its_scale() {
    let (s, _) = starting();
    let p = look(&s, vec![row("a", wait(10_000), false)], T0, false);
    let c = countdown(&p.blocks[0]);
    assert_eq!(starting_tick(c, T0).fraction, 1.0);
    assert!((starting_tick(c, T0 + 5_000).fraction - 0.5).abs() < 1e-9);
    assert_eq!(starting_tick(c, T0 + 10_000).fraction, 0.0);
    assert_eq!(starting_tick(c, T0 + 30_000).fraction, 0.0);
    // The next look: the full circle is the wait as first seen, not what is left now.
    let p = look(&s, vec![row("a", wait(10_000), false)], T0 + 4_000, false);
    let c = countdown(&p.blocks[0]);
    assert_eq!(c.total_ms, 10_000);
    assert!((starting_tick(c, T0 + 4_000).fraction - 0.6).abs() < 1e-9);
}

#[test]
fn pausing_stops_the_number_and_resuming_runs_it_again() {
    let (s, fake) = starting();
    look(&s, vec![row("a", wait(10_000), false)], T0, false);
    let paused = Some(PendingStart { starts_at_ms: 0, remaining_ms: 6_000, paused: true });
    let p = look(&s, vec![row("a", paused, false)], T0 + 4_000, false);
    let c = countdown(&p.blocks[0]);
    assert_eq!(starting_tick(c, T0 + 60_000).line, "Paused");
    assert_eq!(p.blocks[0].line, "Paused");
    s.toggle_pause("a".into());
    // Resumed: the engine says it starts 11.5 s after T0.
    let p = look(&s, vec![row("a", wait(11_500), false)], T0 + 5_000, false);
    assert_eq!(starting_tick(countdown(&p.blocks[0]), T0 + 6_000).line, "Starting in 6 s");
    s.toggle_pause("a".into());
    s.start_now("a".into());
    assert_eq!(*fake.pending.lock().unwrap(), ["resume a", "pause a", "start a"]);
}

#[test]
fn a_torrent_that_started_leaves_and_the_notifier_closes_when_none_is_left() {
    let (s, _) = starting();
    look(&s, vec![row("a", wait(9_000), false), row("b", wait(9_000), false)], T0, false);
    assert_eq!(ids(&look(&s, vec![row("b", wait(9_000), false)], T0 + 1_000, false)), ["b"]);
    let p = look(&s, vec![], T0 + 2_000, false);
    assert!(p.blocks.is_empty());
    assert_eq!(p.show, StartingShow::Close);
}

#[test]
fn a_closed_notifier_stays_closed_until_a_new_torrent_waits() {
    let (s, _) = starting();
    look(&s, vec![row("a", wait(9_000), false)], T0, false);
    s.dismiss_all();
    assert_eq!(look(&s, vec![row("a", wait(9_000), false)], T0 + 1_000, false).show, StartingShow::Quiet, "the same torrent does not bring it back");
    let p = look(&s, vec![row("a", wait(9_000), false), row("b", wait(9_000), false)], T0 + 2_000, false);
    assert!(matches!(p.show, StartingShow::Show { .. }), "a new one does");
    assert_eq!(ids(&p), ["b"], "the one put away stays away");
    s.dismiss_all();
    look(&s, vec![], T0 + 20_000, false);
    let p = look(&s, vec![row("a", wait(9_000), false)], T0 + 21_000, false);
    assert!(matches!(p.show, StartingShow::Show { .. }), "once it left the list, a torrent with the same id is new again");
}

#[test]
fn a_torrent_that_waits_for_a_choice_stays_until_it_is_decided_and_its_checklist_is_loaded() {
    let (s, fake) = starting();
    let p = look(&s, vec![row("t1", None, true)], T0, false);
    assert_eq!(p.show, StartingShow::Show { stays: false });
    assert_eq!(p.close_help.as_deref(), Some("Pause all and close: the torrents wait, without downloading, in the menu and the main window"));
    let b = &p.blocks[0];
    assert_eq!(b.state, StartingBlockState::Choice { expanded: false });
    assert_eq!(b.line, "Choose what to download");
    assert_eq!(b.chevron, Some(StartingChevron { open: false, help: "Show the files".into(), label: "Expand".into() }));
    assert_eq!(b.actions.start.as_ref().map(|a| a.help.as_str()), Some("Start downloading every file. Open the list to choose"));
    assert!(b.active, "a lone block owns the keys");
    assert_eq!(fake.loads.load(Ordering::SeqCst), 1, "the checklist is loaded with the first look");
    assert_eq!(b.detail, format!("Movie · 1.0 GB · {}", at_home("Media/Movies")));
    let p = look(&s, vec![row("t1", None, true)], T0 + 1_000, false);
    assert_eq!(fake.loads.load(Ordering::SeqCst), 1, "and kept");
    // Once loaded, the chooser's own place stands in the line (it follows a category change at once).
    assert_eq!(p.blocks[0].detail, format!("Movie · 1.0 GB · {}", at_home("Media/TV")));
    s.toggle_expanded("t1".into());
    let b = &s.page_now(T0).blocks[0];
    assert_eq!(b.state, StartingBlockState::Choice { expanded: true });
    assert_eq!(b.chevron.as_ref().map(|c| c.help.as_str()), Some("Back to the short view"));
    assert_eq!(b.actions.start.as_ref().map(|a| a.help.as_str()), Some("Start downloading the ticked files"));
}

#[test]
fn start_on_a_choice_sends_the_ticks_and_cancel_happens_once() {
    let (s, fake) = starting();
    look(&s, vec![row("t1", None, true), row("t2", None, true)], T0, false);
    s.expand("t1".into());
    s.confirm("t1".into()).unwrap();
    assert_eq!(*fake.confirmed.lock().unwrap(), [("t1".to_string(), vec![true, true, false])]);
    assert!(s.page_now(T0).blocks.iter().all(|b| b.state != StartingBlockState::Choice { expanded: true }), "the open block closes");
    assert_eq!(s.cancel("t2".into(), true), StartingCancel { cancelled: true, note: None });
    assert_eq!(s.cancel("t9".into(), false), StartingCancel { cancelled: false, note: None }, "not in the notifier: nothing");
    assert_eq!(*fake.cancelled.lock().unwrap(), [("t2".to_string(), true)]);
}

#[test]
fn choose_files_ends_the_countdown_and_opens_the_checklist_here() {
    let (s, fake) = starting();
    look(&s, vec![row("t1", wait(8_000), false)], T0, false);
    let b = &s.page_now(T0).blocks[0];
    assert_eq!(b.chevron.as_ref().map(|c| c.help.as_str()), Some("Choose files: ends the countdown and shows the files"));
    assert_eq!(b.actions.start.as_ref().map(|a| a.help.as_str()), Some("Skip the wait and start downloading now"));
    *fake.choose.lock().unwrap() = Some(true);
    assert_eq!(s.choose_files("t1".into()), StartingChoose::Open);
    // Between the click and the engine's answer the row is neither counting nor waiting: still open.
    let p = look(&s, vec![row("t1", None, false)], T0 + 500, false);
    assert!(p.blocks.is_empty());
    let p = look(&s, vec![row("t1", None, true)], T0 + 1_000, false);
    assert_eq!(p.blocks[0].state, StartingBlockState::Choice { expanded: true });
    assert!(p.blocks[0].active);
    assert_eq!(p.show, StartingShow::Show { stays: false });
    // It goes with its torrent.
    look(&s, vec![], T0 + 2_000, false);
    look(&s, vec![row("t1", None, true)], T0 + 3_000, false);
    assert_eq!(s.page_now(T0).blocks[0].state, StartingBlockState::Choice { expanded: false });
    *fake.choose.lock().unwrap() = None;
    assert_eq!(s.choose_files("t1".into()), StartingChoose::Failed);
}

#[test]
fn a_magnet_link_fetches_its_file_list_then_shows_the_checklist() {
    let (s, fake) = starting();
    assert!(look(&s, vec![magnet("t1")], T0, false).blocks.is_empty(), "a magnet link nobody asked about stays out");
    look(&s, vec![row("t1", wait(8_000), false)], T0, false);
    *fake.choose.lock().unwrap() = Some(false);
    assert_eq!(s.choose_files("t1".into()), StartingChoose::AfterMetadata);
    let p = look(&s, vec![magnet("t1")], T0 + 1_000, false);
    let b = &p.blocks[0];
    assert_eq!(b.state, StartingBlockState::Fetching { line: "Fetching file list…".into() });
    assert_eq!((b.detail.as_str(), b.category.is_none(), b.chevron.is_none()), (format!("Magnet link · {}", at_home("Downloads")).as_str(), true, true));
    assert!(b.actions.start.is_none() && b.actions.keep_file.is_none(), "Cancel only");
    assert_eq!(b.actions.cancel.keys, [HeldKey::Escape]);
    assert_eq!(p.show, StartingShow::Show { stays: false }, "the notifier shows while the list is coming");
    assert!(s.consume_request("t1".into()));
    assert!(!s.consume_request("t1".into()));
    let p = look(&s, vec![row("t1", None, true)], T0 + 5_000, false);
    assert_eq!(p.blocks[0].state, StartingBlockState::Choice { expanded: true });
}

#[test]
fn torrents_already_waiting_at_launch_do_not_pop_up() {
    let (s, _) = starting();
    assert_eq!(look(&s, vec![row("t1", None, true)], T0, true).show, StartingShow::Quiet);
    assert!(matches!(look(&s, vec![row("t1", None, true), row("t2", None, true)], T0, false).show, StartingShow::Show { .. }));
}

#[test]
fn only_one_checklist_is_open_and_it_owns_return_and_escape() {
    let (s, fake) = starting();
    fake.sources.lock().unwrap().push("a".into());
    let p = look(&s, vec![row("a", None, true), row("b", None, true)], T0, false);
    assert!(p.blocks.iter().all(|b| !b.active && b.actions.cancel.keys.is_empty()), "compact first: nobody owns the keys");
    assert!(p.blocks[0].actions.keep_file.is_some() && p.blocks[1].actions.keep_file.is_none(), "only a .torrent file can be kept");
    s.expand("a".into());
    s.expand("b".into());
    let p = s.page_now(T0);
    assert_eq!(p.blocks.iter().map(|b| b.active).collect::<Vec<_>>(), [false, true], "one block at a time");
    let start = p.blocks[1].actions.start.as_ref().unwrap();
    assert_eq!(start.keys, [HeldKey::Return]);
    s.toggle_expanded("b".into());
    s.collapse("a".into());
    assert!(s.page_now(T0).blocks.iter().all(|b| !b.active));
}

#[test]
fn the_title_opens_the_window_after_ending_a_countdown() {
    let (s, fake) = starting();
    look(&s, vec![row("a", wait(8_000), false), row("b", None, true)], T0, false);
    *fake.choose.lock().unwrap() = Some(true);
    s.open("a".into());
    s.open("b".into());
    assert_eq!(*fake.pending.lock().unwrap(), ["choose a"], "a choice waits already");
}

#[test]
fn the_category_pill_names_the_category_once_the_files_are_known() {
    let (s, fake) = starting();
    let p = look(&s, vec![row("t1", None, true)], T0, false);
    let c = p.blocks[0].category.as_ref().unwrap();
    assert_eq!((c.title.as_str(), c.help.as_str()), ("Movie", "Category: Movie — click to change"));
    assert_eq!(c.choices.iter().filter(|x| x.checked).count(), 1);
    s.change_category("t1".into(), Category::Music);
    assert_eq!(*fake.categories.lock().unwrap(), [Category::Music]);
}

#[test]
fn the_folder_is_where_the_files_go_written_from_home() {
    let home = Some("/Users/me");
    if cfg!(unix) {
        assert_eq!(folder_of("/Users/me/Media/Movies/X", home).as_deref(), Some("~/Media/Movies"));
        assert_eq!(folder_of("/Users/me/X", home).as_deref(), Some("~"));
    } else {
        assert_eq!(folder_of(r"C:\Users\me\Media\Movies\X", Some(r"C:\Users\me")).as_deref(), Some(r"C:\Users\me\Media\Movies"));
    }
    assert_eq!(folder_of("/Volumes/Big/Movies/X", home).as_deref(), Some("/Volumes/Big/Movies"));
    assert_eq!(folder_of("", home), None);
    assert_eq!(folder_of("X", home).as_deref(), Some("X"));
}

/// Pause on a block that waits for a choice puts the block away and nothing else: the torrent stays held (nothing is
/// confirmed, started or cancelled) and waits in Downloads and the menu. Its words are the core's, with no key.
#[test]
fn pause_on_a_choice_puts_the_block_away_and_leaves_the_torrent_held() {
    let (s, fake) = starting();
    let p = look(&s, vec![row("a", None, true), row("b", None, true)], T0, false);
    let pause = p.blocks[0].actions.pause.as_ref().expect("a choice has Pause");
    assert_eq!((pause.title.as_str(), pause.keys.is_empty()), ("Pause", true));
    assert_eq!(pause.help, "Decide later: the torrent waits, without downloading, in the menu and the main window");
    s.expand("a".into());
    s.pause("a".into());
    let p = look(&s, vec![row("a", None, true), row("b", None, true)], T0 + 1_000, false);
    assert_eq!(ids(&p), ["b"], "the paused block is put away");
    assert!(p.blocks[0].active, "the block left owns the keys");
    s.pause("b".into());
    assert_eq!(look(&s, vec![row("a", None, true), row("b", None, true)], T0 + 2_000, false).show, StartingShow::Quiet);
    assert!(fake.confirmed.lock().unwrap().is_empty() && fake.cancelled.lock().unwrap().is_empty() && fake.pending.lock().unwrap().is_empty());
    assert_eq!(store_ids(&s), ["a", "b"], "both still wait with their checklists");
    s.reveal("a".into());
    assert_eq!(ids(&look(&s, vec![row("a", None, true), row("b", None, true)], T0 + 3_000, false)), ["a"], "added again: it shows again");
}

fn store_ids(s: &Starting) -> Vec<String> {
    s.choices.ids()
}

/// Pause on a countdown stops it (the engine's pause-countdown) and puts the block away: the torrent then waits for the
/// user. A countdown already stopped is not stopped again.
#[test]
fn pause_on_a_countdown_stops_it_and_puts_the_block_away() {
    let (s, fake) = starting();
    let p = look(&s, vec![row("a", wait(9_000), false)], T0, false);
    assert_eq!(
        p.blocks[0].actions.pause.as_ref().map(|a| a.help.as_str()),
        Some("Stop the countdown: the torrent waits, without downloading, until you start it from the menu or the main window")
    );
    s.pause("a".into());
    assert_eq!(asked(&fake), ["pause a"]);
    let stopped = Some(PendingStart { starts_at_ms: 0, remaining_ms: 9_000, paused: true });
    assert_eq!(look(&s, vec![row("a", stopped, false)], T0 + 1_000, false).show, StartingShow::Quiet);
    s.pause("a".into());
    assert_eq!(asked(&fake), ["pause a"], "once");
}

/// Putting the notifier away in any way (its ×, a click elsewhere, Escape, the menu bar menu) is Pause for every block
/// it shows: each torrent stays held and unstarted (countdowns stopped, choices waiting), and none comes back until a
/// new torrent does, which then shows alone.
#[test]
fn a_dismissal_leaves_every_shown_torrent_held_and_unstarted() {
    let (s, fake) = starting();
    let rows = || vec![row("a", wait(9_000), false), row("b", None, true), row("c", wait(5_000), false)];
    let p = look(&s, rows(), T0, false);
    assert_eq!(ids(&p), ["a", "b", "c"]);
    assert!(p.close_help.is_some(), "the × is there");
    s.dismiss_all();
    let mut stops = Vec::new();
    for _ in 0..100 {
        stops = fake.pending.lock().unwrap().clone();
        if stops.len() == 2 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    stops.sort();
    assert_eq!(stops, ["pause a", "pause c"], "both countdowns stopped, nothing started");
    assert!(fake.confirmed.lock().unwrap().is_empty() && fake.cancelled.lock().unwrap().is_empty());
    assert_eq!(look(&s, rows(), T0 + 1_000, false).show, StartingShow::Quiet);
    let mut more = rows();
    more.push(row("d", None, true));
    assert_eq!(ids(&look(&s, more, T0 + 2_000, false)), ["d"]);
}

/// At launch the torrents already waiting for the user stay put away: a choice and a countdown the user stopped; a
/// running countdown shows.
#[test]
fn a_stopped_countdown_at_launch_does_not_pop_up_and_a_running_one_does() {
    let (s, _) = starting();
    let stopped = Some(PendingStart { starts_at_ms: 0, remaining_ms: 9_000, paused: true });
    let p = look(&s, vec![row("a", stopped, false), row("b", wait(9_000), false)], T0, true);
    assert_eq!(ids(&p), ["b"]);
}

/// Pause and the dismissal run on the host's UI thread: they answer within `UI_WAIT` while the engine takes its time
/// over a countdown's stop, and the blocks are put away at once, so a look meanwhile does not bring them back. Fails
/// when the UI thread waits for the engine.
#[test]
fn a_dismissal_answers_at_once_while_the_engine_is_busy() {
    let (s, fake) = starting();
    *fake.slow.lock().unwrap() = Some(std::time::Duration::from_millis(600));
    look(&s, vec![row("a", wait(9_000), false), row("b", None, true)], T0, false);
    let t = std::time::Instant::now();
    s.dismiss_all();
    assert!(t.elapsed() < std::time::Duration::from_millis(300), "{:?}", t.elapsed());
    assert_eq!(look(&s, vec![row("a", wait(9_000), false), row("b", None, true)], T0 + 100, false).show, StartingShow::Quiet);
}

/// Putting the notifier away answers within `UI_WAIT` however many countdowns it shows, while the engine is slow to
/// stop each one: the stops go in one call off the UI thread. Fails when each countdown costs its own wait.
#[test]
fn a_dismissal_of_many_countdowns_answers_at_once() {
    let (s, fake) = starting();
    *fake.slow.lock().unwrap() = Some(std::time::Duration::from_millis(100));
    let rows: Vec<TransferRow> = (0..12).map(|k| row(&format!("c{k}"), wait(9_000), false)).collect();
    look(&s, rows.clone(), T0, false);
    let t = std::time::Instant::now();
    s.dismiss_all();
    assert!(t.elapsed() < std::time::Duration::from_millis(250), "{:?}", t.elapsed());
    assert_eq!(look(&s, rows, T0 + 100, false).show, StartingShow::Quiet);
}

/// The expanded block's Cancel and Start carry no keys while its filter field holds text (Escape clears the field;
/// AppKit would offer the button's Escape first and remove the torrent behind the user's typing). Fails when the
/// keys stay.
#[test]
fn an_expanded_block_gives_its_keys_to_the_filter_field_while_it_holds_text() {
    let (s, _) = starting();
    let p = look(&s, vec![row("t1", None, true)], T0, false);
    assert_eq!(p.blocks[0].actions.cancel.keys, [HeldKey::Escape]);
    s.expand("t1".into());
    s.choices.loaded("t1".into()).unwrap().set_filter("e0".into());
    let a = &s.page_now(T0).blocks[0].actions;
    assert!(a.cancel.keys.is_empty() && a.start.as_ref().unwrap().keys.is_empty() && a.keep_file.as_ref().is_none_or(|k| k.keys.is_empty()));
    s.choices.loaded("t1".into()).unwrap().set_filter(String::new());
    assert_eq!(s.page_now(T0).blocks[0].actions.cancel.keys, [HeldKey::Escape], "cleared: Escape is Cancel again");
}
