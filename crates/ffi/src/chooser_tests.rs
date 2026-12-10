//! The chooser (SPEC 7A.6): the torrent's own folder tree with what the classification adds to it, what starts ticked,
//! the ticks, folds, filter, picks and counts, Start, Cancel and a category change on the shared choosers, the words of
//! Cancel, Start and Pause, and what a host's look at 200 000 files costs.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use super::*;
use crate::types::{Category, ChoiceFileInfo, ChoiceGroupInfo, ChoiceGroupKind, ChoiceInfo, ChoiceItemInfo};

pub(crate) fn file(label: &str, bytes: u64, idx: u32, selected: bool) -> ChoiceItemInfo {
    ChoiceItemInfo { label: label.into(), bytes, files: vec![idx], selected, in_library: false, other_quality: false, quality: None, this_mac: false }
}

fn path(p: &str, bytes: u64) -> ChoiceFileInfo {
    ChoiceFileInfo { path: p.into(), bytes, padding: false }
}

/// A season of two episodes (ticked) and an Extras group with a sample (unticked, the engine's preselection), in a
/// wrapper folder `Show.S01/` with the sample in `Sample/`.
pub(crate) fn info(id: &str) -> ChoiceInfo {
    ChoiceInfo {
        id: id.into(),
        name: "Show.S01".into(),
        display_name: "Show S01".into(),
        tracker: String::new(),
        awaiting: true,
        reasons: vec![],
        unsure: false,
        structure: "tv".into(),
        groups: vec![
            ChoiceGroupInfo { label: "Season 1".into(), kind: ChoiceGroupKind::Season, items: vec![file("S01E01", 400, 0, true), file("S01E02", 600, 1, true)] },
            ChoiceGroupInfo { label: "Extras".into(), kind: ChoiceGroupKind::Extras, items: vec![file("sample.mkv", 50, 2, false)] },
        ],
        files: vec![path("Show.S01/Show.S01E01.mkv", 400), path("Show.S01/Show.S01E02.mkv", 600), path("Show.S01/Sample/sample.mkv", 50)],
        file_count: 3,
        total_bytes: 1050,
        selected_bytes: 1000,
        free_bytes: Some(1_000_000),
        destination: Some("/Users/me/Media/TV".into()),
        category: Category::Tv,
        confidence: 0.9,
        library_checked: false,
        rule_name: String::new(),
        then_text: String::new(),
        summary_text: String::new(),
        content: None,
    }
}

/// A stand-in for the core: records what it was asked.
#[derive(Default)]
pub(crate) struct Fake {
    pub(crate) confirmed: Mutex<Vec<(String, Vec<bool>)>>,
    pub(crate) cancelled: Mutex<Vec<(String, bool)>>,
    pub(crate) loads: AtomicU32,
    pub(crate) fail: AtomicBool,
    pub(crate) categories: Mutex<Vec<Category>>,
    pub(crate) sources: Mutex<Vec<String>>,
    pub(crate) note: Mutex<Option<CancelNote>>,
    /// What "Choose Files…" answers (`None`: an error) and what the countdown calls were.
    pub(crate) choose: Mutex<Option<bool>>,
    pub(crate) pending: Mutex<Vec<String>>,
    /// The free space a load reports (`None`: the fixture's).
    pub(crate) free: Mutex<Option<u64>>,
    /// How long a countdown's stop takes (`None`: at once): a busy engine.
    pub(crate) slow: Mutex<Option<Duration>>,
    /// How long a load takes (`None`: at once): the engine planning a big torrent.
    pub(crate) load_delay: Mutex<Option<Duration>>,
    /// What a load returns instead of the fixture (its id set to the one asked for).
    pub(crate) info: Mutex<Option<ChoiceInfo>>,
}

impl ChoiceSource for Fake {
    fn load(&self, id: &str, _reopen: bool) -> Result<ChoiceInfo, CoreError> {
        self.loads.fetch_add(1, Ordering::SeqCst);
        if let Some(d) = *self.load_delay.lock().unwrap() {
            std::thread::sleep(d);
        }
        if self.fail.load(Ordering::SeqCst) {
            return Err(CoreError::NotFound { id: id.into() });
        }
        let mut i = self.info.lock().unwrap().clone().map_or_else(|| info(id), |mut i| {
            i.id = id.into();
            i
        });
        if let Some(&c) = self.categories.lock().unwrap().last() {
            i.category = c;
            i.destination = Some(if c == Category::Tv { "/Users/me/Media/TV" } else { "/Users/me/Media/Other" }.into());
        }
        if let Some(free) = *self.free.lock().unwrap() {
            i.free_bytes = Some(free);
        }
        Ok(i)
    }
    fn confirm(&self, id: &str, files: &[bool]) -> Result<(), CoreError> {
        self.confirmed.lock().unwrap().push((id.into(), files.to_vec()));
        Ok(())
    }
    fn cancel(&self, id: &str, keep_file: bool) -> Option<CancelNote> {
        self.cancelled.lock().unwrap().push((id.into(), keep_file));
        self.note.lock().unwrap().clone()
    }
    fn has_source(&self, id: &str) -> bool {
        self.sources.lock().unwrap().iter().any(|s| s == id)
    }
    fn set_category(&self, _id: &str, category: Category) {
        self.categories.lock().unwrap().push(category);
    }
}

pub(crate) fn choices() -> (Arc<Choices>, Arc<Fake>) {
    let fake = Arc::new(Fake::default());
    (Choices::with(fake.clone(), Some("/Users/me".into())), fake)
}

/// The shared chooser of `id` as a host gets it: it looks again until the load (on a thread of its own, waited for
/// `UI_WAIT` at most per look) is in. By a deadline, not a count of looks: a 200 000-file torrent's load in a debug
/// build under a full check took longer than 500 looks (7 s), and how fast it loads is not what these tests test.
pub(crate) fn shared(store: &Choices, id: &str) -> Arc<Chooser> {
    let end = Instant::now() + Duration::from_secs(60);
    while Instant::now() < end {
        if let Some(c) = store.chooser(id.into(), false) {
            return c;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("{id} never loaded in 60 s")
}

fn chooser(info: &ChoiceInfo) -> Arc<Chooser> {
    Chooser::with(info, "", Some("/Users/me"))
}

/// `rest`, in the test's home folder (`/Users/me`), as the core writes it for the user: `~/rest` on Unix systems, the
/// full path on Windows, where `~` means nothing (`shown_in`, as `seedwell_platform::dirs::shown`).
pub(crate) fn at_home(rest: &str) -> String {
    if cfg!(unix) { format!("~/{rest}") } else { format!("/Users/me/{rest}") }
}

fn all_rows(c: &Chooser) -> Vec<ChooserRow> {
    c.rows(0, u32::MAX)
}

fn row(c: &Chooser, title: &str) -> ChooserRow {
    all_rows(c).into_iter().find(|r| r.title == title).unwrap_or_else(|| panic!("no row {title}"))
}

/// The row id of the node named `title` (shown or not).
fn id(c: &Chooser, title: &str) -> String {
    c.find_row(title.into()).unwrap_or_else(|| panic!("no node {title}"))
}

fn titles(c: &Chooser) -> Vec<(String, u32)> {
    all_rows(c).into_iter().map(|r| (r.title, r.level)).collect()
}

#[test]
fn a_held_torrent_starts_with_everything_but_the_extras_in_one_shared_chooser() {
    let (store, fake) = choices();
    let c = shared(&store, "t1");
    assert_eq!(c.file_flags(), [true, true, false], "Start without opening the list takes everything but the Extras");
    assert_eq!((c.selected_bytes(), c.total_bytes()), (1000, 1050));
    let v = c.view(false);
    assert_eq!(v.all.check, FileCheck::Mixed);
    assert_eq!(v.origin, "Choose what to download");
    assert!(Arc::ptr_eq(&shared(&store, "t1"), &c), "one chooser per torrent");
    assert_eq!(fake.loads.load(Ordering::SeqCst), 1);
    assert_eq!(store.ids(), ["t1"]);
    assert_eq!(v.picks.iter().find(|p| p.selected).map(|p| p.title.as_str()), Some("All"), "the default is the All pick's ticks");
}

/// The list is the torrent's own folders at every depth: a lone wrapper folder is stepped into, folders come first in
/// Finder's order, and a folder's box is tri-state over everything below it and ticks or unticks all of it.
#[test]
fn the_list_is_the_torrents_folder_tree_and_a_folders_box_ticks_everything_below() {
    let mut i = info("t1");
    i.files = vec![
        path("Pack/Season 1/Disc 1/e01.mkv", 100),
        path("Pack/Season 1/Disc 1/e02.mkv", 100),
        path("Pack/Season 1/Disc 2/e03.mkv", 100),
        path("Pack/notes.txt", 1),
    ];
    i.file_count = 4;
    i.groups[0].items.push(file("S01E03", 100, 2, true));
    i.groups.pop();
    let c = chooser(&i);
    assert_eq!(titles(&c), [
        ("Season 1".to_string(), 0),
        ("Disc 1".to_string(), 1),
        ("e01.mkv".to_string(), 2),
        ("e02.mkv".to_string(), 2),
        ("Disc 2".to_string(), 1),
        ("e03.mkv".to_string(), 2),
        ("notes.txt".to_string(), 0)
    ], "the wrapper Pack/ is stepped into, folders first; a small tree starts open");
    assert!(row(&c, "Disc 1").foldable && !row(&c, "e01.mkv").foldable);
    assert_eq!(row(&c, "e01.mkv").indent, 2);
    c.toggle(id(&c, "e01.mkv"));
    assert_eq!((row(&c, "Disc 1").check, row(&c, "Season 1").check, row(&c, "Disc 2").check), (FileCheck::Mixed, FileCheck::Mixed, FileCheck::On));
    c.toggle(id(&c, "Disc 1"));
    assert_eq!(c.file_flags(), [true, true, true, false], "a mixed folder's box ticks everything in it");
    c.toggle(id(&c, "Season 1"));
    assert_eq!(c.file_flags(), [false, false, false, false], "a ticked folder's box unticks everything in it");
    assert_eq!(row(&c, "Season 1").check, FileCheck::Off);
}

/// A deep tree is indented one step per level only so far: the names keep their room.
#[test]
fn indentation_stops_growing_past_five_levels() {
    let mut i = info("t1");
    i.files[0].path = "a/b/c/d/e/f/g/h/deep.mkv".into();
    let c = chooser(&i);
    c.open_all();
    let deep = row(&c, "deep.mkv");
    assert_eq!((deep.level, deep.indent), (8, 5));
}

/// Folds start by size, as the menu's list does: a small tree (14 nodes or fewer) open, a bigger one closed. Folding
/// never changes a tick, and a file has nothing to fold.
#[test]
fn folders_start_open_or_closed_by_size_and_folding_never_changes_the_ticks() {
    let c = chooser(&info("t1"));
    assert_eq!(titles(&c).len(), 4, "Sample, its file and the two episodes: all open");
    let ticks = c.file_flags();
    c.toggle_folded(id(&c, "Sample"));
    assert!(!row(&c, "Sample").open && c.page(false, 0, 0).row_count == 3);
    let s = row(&c, "Sample");
    assert_eq!((s.fold_help.as_str(), s.fold_label.as_str()), ("Show the contents", "Expand"));
    c.toggle_folded(id(&c, "Show.S01E01.mkv"));
    assert_eq!(c.page(false, 0, 0).row_count, 3, "a file has nothing to fold");
    assert_eq!(c.file_flags(), ticks);
    let big = chooser(&chooser_sample());
    assert!(all_rows(&big).iter().all(|r| r.level == 0 && !r.open), "56 nodes: every folder starts closed");
    assert_eq!(all_rows(&big).iter().map(|r| r.title.as_str()).collect::<Vec<_>>(), ["Extras", "Season 1", "Season 2", "Season 3", "Season 4", "Season 5"]);
}

#[test]
fn select_all_none_and_the_toggle_between_them() {
    let (store, _) = choices();
    let c = shared(&store, "t1");
    c.select_all(true);
    assert_eq!((c.file_flags(), c.view(false).all.check), (vec![true, true, true], FileCheck::On));
    assert_eq!(c.view(false).all.title, "Select none");
    c.toggle_all();
    let v = c.view(false);
    assert_eq!((c.file_flags(), v.all.check, v.can_confirm), (vec![false, false, false], FileCheck::Off, false));
    assert_eq!((v.all.title.as_str(), v.all.help.as_str()), ("Select all", "Tick every file"));
    c.toggle_all();
    assert_eq!(c.view(false).all.check, FileCheck::On);
}

#[test]
fn start_sends_the_ticks_and_forgets_the_chooser() {
    let (store, fake) = choices();
    let c = shared(&store, "t1");
    c.toggle(id(&c, "Show.S01E01.mkv"));
    store.confirm("t1".into()).unwrap();
    assert_eq!(*fake.confirmed.lock().unwrap(), [("t1".to_string(), vec![false, true, false])]);
    assert!(store.loaded("t1".into()).is_none());
}

#[test]
fn cancel_removes_the_held_torrent_keeps_the_file_on_shift_and_passes_the_note_on() {
    let (store, fake) = choices();
    shared(&store, "t1");
    assert_eq!(store.cancel("t1".into(), false), None);
    assert!(store.loaded("t1".into()).is_none() && fake.confirmed.lock().unwrap().is_empty());
    let note = CancelNote { title: "Couldn't move a.torrent to the Trash".into(), body: "The torrent was removed.".into() };
    *fake.note.lock().unwrap() = Some(note.clone());
    assert_eq!(store.cancel("t2".into(), true), Some(note));
    assert_eq!(*fake.cancelled.lock().unwrap(), [("t1".to_string(), false), ("t2".to_string(), true)]);
}

#[test]
fn a_chooser_that_cannot_be_loaded_yet_is_none_and_prune_keeps_only_the_waiting() {
    let (store, fake) = choices();
    fake.fail.store(true, Ordering::SeqCst);
    assert!(store.chooser("t1".into(), false).is_none());
    fake.fail.store(false, Ordering::SeqCst);
    shared(&store, "a");
    shared(&store, "b");
    store.prune(vec!["b".into()]);
    assert_eq!(store.ids(), ["b"]);
    store.forget("b".into());
    assert!(store.ids().is_empty());
}

#[test]
fn deselecting_every_episode_then_picking_one_stays_usable() {
    // The engine's own preselection, without the held torrent's "everything".
    let c = chooser(&info("t1"));
    for t in ["Show.S01E01.mkv", "Show.S01E02.mkv"] {
        c.toggle(id(&c, t));
    }
    let v = c.view(false);
    assert_eq!((v.checked_count, v.all.check, v.can_confirm), (0, FileCheck::Off, false));
    assert_eq!(v.buttons.start.as_ref().map(|s| (s.title.as_str(), s.enabled)), Some(("Start", false)), "Start is disabled while nothing is ticked");
    assert!(v.totals_line.starts_with("Nothing selected · "));
    c.toggle(id(&c, "Show.S01E02.mkv"));
    let v = c.view(false);
    assert!(v.can_confirm && v.buttons.start.unwrap().enabled);
    assert!(v.totals_line.starts_with("1 episode · "), "{}", v.totals_line);
    assert_eq!(c.file_flags(), [false, true, false]);
}

#[test]
fn quick_picks_tick_what_they_say_and_a_tick_leaves_the_pick() {
    let c = chooser(&chooser_sample());
    let v = c.view(false);
    assert_eq!(v.picks.iter().map(|p| (p.title.as_str(), p.selected)).collect::<Vec<_>>(), [
        ("All", false),
        ("What I don't have", true),
        ("Latest season", false)
    ]);
    assert_eq!(v.picks[1].help, "Use the What I don't have preset for what to download");
    c.select_all(false);
    c.apply_pick(ChooserPick::All);
    let v = c.view(false);
    assert!(v.can_confirm && v.picks[0].selected);
    assert!(v.totals_line.starts_with("5 seasons · "), "{}", v.totals_line);
    assert_eq!(row(&c, "Extras").check, FileCheck::Off, "All leaves the Extras");
    c.apply_pick(ChooserPick::Latest);
    assert!(c.view(false).totals_line.starts_with("1 season · "));
    assert_eq!(row(&c, "Season 5").check, FileCheck::On);
    c.toggle(id(&c, "Season 4"));
    assert!(c.view(false).picks.iter().all(|p| !p.selected));
    // One pick only: no segmented control.
    let mut one = info("t1");
    one.structure = "movies".into();
    assert!(chooser(&one).view(false).picks.is_empty());
}

/// The picks follow the classification, not the folders: "Latest season" ticks the last season's episodes wherever
/// they sit (one folder for every episode, a season split over two folders), and "What I don't have" leaves exactly the
/// episodes in the library, also inside a folder that holds others.
#[test]
fn quick_picks_tick_a_seasons_files_wherever_they_sit() {
    let mut i = info("t1");
    i.groups = vec![
        ChoiceGroupInfo { label: "Season 1".into(), kind: ChoiceGroupKind::Season, items: vec![file("S01E01", 10, 0, true), file("S01E02", 10, 1, true)] },
        ChoiceGroupInfo { label: "Season 2".into(), kind: ChoiceGroupKind::Season, items: vec![file("S02E01", 10, 2, true), file("S02E02", 10, 3, true)] },
    ];
    i.groups[0].items[1].in_library = true;
    i.files = vec![
        path("All/Show.S01E01.mkv", 10),
        path("All/Show.S01E02.mkv", 10),
        path("All/Show.S02E01.mkv", 10),
        path("Late/Show.S02E02.mkv", 10),
    ];
    i.file_count = 4;
    let c = chooser(&i);
    c.apply_pick(ChooserPick::Latest);
    assert_eq!(c.file_flags(), [false, false, true, true], "season 2, in two folders");
    assert_eq!((row(&c, "All").check, row(&c, "Late").check), (FileCheck::Mixed, FileCheck::On));
    c.apply_pick(ChooserPick::Missing);
    assert_eq!(c.file_flags(), [true, false, true, true], "everything but the one episode in the library");
    assert_eq!(row(&c, "Show.S01E02.mkv").badge.as_deref(), Some("In library"));
    assert_eq!(row(&c, "All").badge, None, "a folder is badged only when every file in it is in the library");
    assert!(c.view(false).totals_line.starts_with("1 season + 1 episode · "), "{}", c.view(false).totals_line);
}

#[test]
fn whole_seasons_and_single_episodes_are_counted_apart() {
    let c = chooser(&chooser_sample());
    c.select_all(false);
    c.toggle(id(&c, "Season 3"));
    assert!(c.view(false).totals_line.starts_with("1 season · "));
    c.toggle(id(&c, "Fallen.Kingdom.S04E01.1080p.WEB-DL.x264.mkv"));
    assert!(c.view(false).totals_line.starts_with("1 season + 1 episode · "));
    c.toggle(id(&c, "Fallen.Kingdom.S04E02.1080p.WEB-DL.x264.mkv"));
    assert!(c.view(false).totals_line.starts_with("1 season + 2 episodes · "));
}

#[test]
fn the_sample_reads_as_the_chooser_window_shows_it() {
    let c = chooser(&chooser_sample());
    let v = c.view(true);
    assert_eq!(v.name, "Fallen.Kingdom.Complete.Series.S01-S05.1080p.WEB-DL.x264");
    assert_eq!(v.summary, "212 GB · 902 files · tracker-y.net");
    assert_eq!((v.category_title.as_str(), v.category_detail.as_str()), ("TV · Fallen Kingdom", "98% confident"));
    assert_eq!((v.change_title.as_str(), v.change_help.as_str()), ("Change", "Change what kind of content this is"));
    assert_eq!(v.categories.iter().filter(|c| c.checked).map(|c| c.title.as_str()).collect::<Vec<_>>(), ["TV"]);
    assert_eq!(v.categories.len(), 8);
    assert_eq!(v.rule_lines, [
        ChooserLine { label: "Rule ".into(), value: "Y – seed to 1.0".into(), emphasized: true },
        ChooserLine { label: "Saves to ".into(), value: "~/Media/TV/Fallen Kingdom".into(), emphasized: false },
        ChooserLine { label: "Then ".into(), value: "seeds until ratio 1.0".into(), emphasized: false },
    ]);
    assert_eq!(v.notice.as_deref(), Some("Seasons 1 and 2 are already in ~/Media/TV/Fallen Kingdom, so they are not selected."));
    let s1 = row(&c, "Season 1");
    assert_eq!((s1.detail.as_str(), s1.badge.as_deref(), s1.dimmed, s1.check), ("10 episodes", Some("In library"), true, FileCheck::Off));
    assert_eq!((s1.check_help.as_str(), s1.check_value.as_str()), ("Download this", "unchecked"));
    let s3 = row(&c, "Season 3");
    assert_eq!((s3.badge.as_deref(), s3.dimmed, s3.check, s3.check_help.as_str()), (None, false, FileCheck::On, "Skip this"));
    c.toggle_folded(s3.id.clone());
    assert_eq!(row(&c, "Fallen.Kingdom.S03E01.1080p.WEB-DL.x264.mkv").detail, "1080p WEB-DL", "the file that is exactly one item says its quality");
    let x = row(&c, "Extras");
    assert_eq!((x.detail.as_str(), x.dimmed), ("samples, featurettes, .nfo", true));
    assert_eq!(v.totals_line, "3 seasons · 126 GB · 412 GB free");
    assert_eq!(v.selected_line, "126 GB of 212 GB");
    assert!(!v.not_enough_space);
    assert_eq!((v.space_warning.as_str(), v.space_note.as_str()), ("Not enough space", "Not enough space at the destination"));
    assert!(v.open_groups.is_empty());
    assert_eq!(v.filter.as_ref().map(|f| f.placeholder.as_str()), Some("Filter files"), "50 files: a filter field");
}

#[test]
fn the_place_the_count_and_the_space_follow_the_info() {
    let mut i = info("t1");
    i.free_bytes = Some(10);
    i.destination = None;
    i.tracker = "tracker-y.net".into();
    let v = chooser(&i).view(false);
    assert!(v.not_enough_space);
    assert_eq!(v.rule_lines[0], ChooserLine { label: "Saves to ".into(), value: "the download folder".into(), emphasized: false });
    assert_eq!(v.summary, "1.1 KB · 3 files · tracker-y.net");
    assert!(chooser(&i).destination().is_none(), "no place of its own");
    assert_eq!(chooser(&info("t1")).destination(), Some(at_home("Media/TV")));
    assert!(v.filter.is_none(), "three files: no filter field");
}

/// A torrent bigger than the free space at its destination waits with nothing ticked: Start is disabled and the space
/// note says why (the selection fits, so it is not the "more than fits" warning).
#[test]
fn a_torrent_bigger_than_the_free_space_waits_with_nothing_ticked() {
    let (store, fake) = choices();
    *fake.free.lock().unwrap() = Some(1000);
    let c = shared(&store, "t1");
    let v = c.page(false, 0, 0);
    assert_eq!((c.file_flags(), v.can_confirm, v.checked_count), (vec![false, false, false], false, 0));
    assert!(v.not_enough_space && v.space_note.starts_with("Not enough space for all of it ("), "{}", v.space_note);
    assert!(v.picks.iter().all(|p| !p.selected), "no pick is these ticks");
    c.toggle(id(&c, "Show.S01E02.mkv"));
    let v = c.page(false, 0, 0);
    assert!(v.can_confirm && !v.not_enough_space, "600 bytes fit in 1000");
}

/// A category change (the free space can change with the place) applies the default again only to ticks nobody
/// touched: an untouched chooser follows the new place's space, a touched one keeps the user's ticks.
#[test]
fn a_category_change_applies_the_space_default_only_to_untouched_ticks() {
    let (store, fake) = choices();
    let c = shared(&store, "t1");
    assert_eq!(c.file_flags(), [true, true, false]);
    *fake.free.lock().unwrap() = Some(10);
    store.change_category("t1".into(), Category::Other);
    assert_eq!(c.file_flags(), [false, false, false], "untouched: the new place has no room, nothing ticked");
    *fake.free.lock().unwrap() = None;
    store.change_category("t1".into(), Category::Tv);
    assert_eq!(c.file_flags(), [true, true, false], "untouched: room again, the usual default");
    c.toggle(id(&c, "Show.S01E01.mkv"));
    *fake.free.lock().unwrap() = Some(10);
    store.change_category("t1".into(), Category::Movie);
    assert_eq!(c.file_flags(), [false, true, false], "touched: the user's ticks stay");
}

#[test]
fn a_build_for_this_computer_and_another_quality_say_so() {
    let mut i = info("t1");
    i.groups[0].items[0].this_mac = true;
    i.groups[0].items[0].quality = Some("arm64".into());
    i.groups[0].items[1].this_mac = true;
    i.groups[0].items[1].other_quality = true;
    let c = chooser(&i);
    assert_eq!(row(&c, "Show.S01E01.mkv").detail, concat!("arm64 · for this ", computer!()));
    assert_eq!(row(&c, "Show.S01E02.mkv").detail, concat!("for this ", computer!()));
    assert_eq!(row(&c, "Show.S01E02.mkv").badge.as_deref(), Some("Other quality"));
}

#[test]
fn a_torrent_of_other_things_counts_its_items_and_not_the_loose_files() {
    let mut i = info("t1");
    i.category = Category::Other;
    i.groups.push(ChoiceGroupInfo { label: "Other".into(), kind: ChoiceGroupKind::Other, items: vec![file("readme.txt", 1, 3, true)] });
    i.files.push(path("Show.S01/readme.txt", 1));
    i.file_count = 4;
    let c = chooser(&i);
    assert!(c.view(false).totals_line.starts_with("2 items · "), "the loose file is not counted: {}", c.view(false).totals_line);
}

/// Without the engine's paths the folders are made from the groups (a folder per season, a collection's items alone).
#[test]
fn without_paths_the_groups_make_the_folders() {
    let mut i = info("t1");
    i.files.clear();
    let c = chooser(&i);
    assert_eq!(titles(&c).iter().map(|(t, l)| (t.as_str(), *l)).collect::<Vec<_>>(), [
        ("Extras", 0),
        ("sample.mkv", 1),
        ("Season 1", 0),
        ("S01E01", 1),
        ("S01E02", 1)
    ]);
    assert_eq!(row(&c, "Season 1").detail, "2 episodes");
}

#[test]
fn a_running_torrents_files_have_cancel_and_download_and_no_pause() {
    let mut i = info("t1");
    i.awaiting = false;
    let v = chooser(&i).view(true);
    assert!(!v.awaiting);
    assert_eq!((v.buttons.cancel.title.as_str(), v.buttons.cancel.help.as_str()), ("Cancel", "Close without changing anything"));
    assert!(v.buttons.keep_file.is_none() && v.buttons.pause.is_none());
    let d = v.buttons.start.unwrap();
    assert_eq!((d.title.as_str(), d.help.as_str(), d.keys.as_slice()), ("Download", "Download the files ticked now", &[HeldKey::Return][..]));
    let held = chooser(&info("t1")).view(true).buttons;
    let p = held.pause.expect("a held torrent's window has Pause");
    assert_eq!((p.title.as_str(), p.enabled, p.keys.is_empty()), ("Pause", true, true));
}

#[test]
fn the_cursor_moves_with_the_arrows_and_space_ticks_its_row() {
    let c = chooser(&info("t1"));
    c.toggle_folded(id(&c, "Sample")); // closed: Sample, E01, E02; the click puts the cursor on Sample
    let cursor = |c: &Chooser| all_rows(c).iter().filter(|r| r.cursor).map(|r| r.title.clone()).collect::<Vec<_>>();
    assert_eq!(cursor(&c), ["Sample"]);
    assert_eq!(c.page(false, 0, 0).cursor_row, Some(0));
    c.move_cursor(5);
    assert_eq!(cursor(&c), ["Show.S01E02.mkv"], "it stops at the last row");
    c.toggle_cursor();
    assert_eq!(c.file_flags(), [true, false, false]);
    c.move_cursor(-5);
    c.toggle_cursor();
    assert_eq!(c.file_flags(), [true, false, true]);
    assert_eq!(c.find_row("s01e0".into()), Some(id(&c, "Show.S01E01.mkv")));
}

/// The filter shows the files whose path holds the text, case and accents aside, with the folders above them open,
/// says "No files match." for none, and clearing it brings the folds back as they were.
#[test]
fn the_filter_shows_matching_files_with_their_folders_and_clearing_restores_the_folds() {
    let mut i = info("t1");
    i.files[1].path = "Show.S01/Bonus/Café Scène.mkv".into();
    let c = chooser(&i);
    c.toggle_folded(id(&c, "Sample"));
    c.toggle_folded(id(&c, "Bonus"));
    assert_eq!(c.page(false, 0, 0).row_count, 3, "both folders closed");
    c.set_filter("CAFE scene".into());
    assert_eq!(titles(&c), [("Bonus".to_string(), 0), ("Café Scène.mkv".to_string(), 1)], "accents and case aside; the folder open");
    c.set_filter("sample".into());
    assert_eq!(titles(&c).len(), 2, "a folder's name matches what is in it");
    c.set_filter("zzz".into());
    let v = c.page(false, 0, 10);
    assert_eq!((v.row_count, v.empty.as_deref()), (0, Some("No files match.")));
    assert_eq!(v.filter.as_ref().map(|f| f.text.as_str()), Some("zzz"), "the field shows what was typed");
    assert!(c.filter_escape(), "Escape clears the field first");
    assert_eq!(c.page(false, 0, 0).row_count, 3, "the folds as they were");
    assert!(!c.filter_escape(), "a second Escape is Cancel's");
    // A decomposed accent (macOS names) matches too.
    c.set_filter("cafe\u{301}".into());
    assert_eq!(c.page(false, 0, 0).row_count, 2);
}

/// While a filter is on, "Select all / none" and a folder's box act on the matching files only (their help says so),
/// and the selected size still counts every tick.
#[test]
fn select_all_and_a_folders_box_act_on_the_matching_files_while_a_filter_is_on() {
    let mut i = info("t1");
    i.files[2].path = "Show.S01/Show.S01E03.sample.mkv".into();
    let c = chooser(&i);
    c.select_all(false);
    c.set_filter("e01".into());
    let v = c.page(false, 0, 0);
    assert_eq!(v.all.help, "Tick every file that matches the filter");
    c.toggle_all();
    assert_eq!(c.file_flags(), [true, false, false], "only the match");
    assert_eq!(c.page(false, 0, 0).all.check, FileCheck::On, "the box shows the matching files");
    assert_eq!(c.page(false, 0, 0).selected_line, "400 bytes of 1.1 KB");
    c.set_filter("mkv".into());
    c.toggle_all();
    assert_eq!(c.file_flags(), [true, true, true]);
    let mut nested = info("t1");
    nested.files = vec![path("P/A/x1.mkv", 1), path("P/A/y1.srt", 1), path("P/B/x2.mkv", 1)];
    let c = chooser(&nested);
    c.select_all(false);
    c.set_filter("mkv".into());
    let a = row(&c, "A");
    assert_eq!(a.check_help, "Download the files that match");
    c.toggle(a.id);
    assert_eq!(c.file_flags(), [true, false, false], "the folder's box ticks its matching file, not the subtitle");
    assert_eq!(row(&c, "A").check, FileCheck::On);
}

/// Pause, Cancel and Start have one set of words; only the block that owns them gets the keys.
#[test]
fn cancel_and_start_have_one_set_of_words_and_the_keys_go_to_the_active_block() {
    let a = held_actions(true, true, true, "Start downloading now".into());
    assert_eq!((a.cancel.title.as_str(), a.cancel.keys.as_slice()), ("Cancel", &[HeldKey::Escape][..]));
    assert_eq!(a.cancel.help, cancel_help(true));
    let keep = a.keep_file.unwrap();
    assert_eq!((keep.caption.as_str(), keep.keys.as_slice()), ("Keep .torrent file", &[HeldKey::ShiftEscape][..]));
    let s = a.start.unwrap();
    assert_eq!((s.title.as_str(), s.help.as_str(), s.enabled, s.keys.as_slice()), ("Start", "Start downloading now", true, &[HeldKey::Return][..]));
    assert!(a.pause.is_none(), "a row's actions have no Pause: leaving the row alone is the same");
    let b = held_actions(false, false, false, String::new());
    assert!(b.keep_file.is_none(), "no file, no Shift variant");
    assert!(b.cancel.keys.is_empty() && b.start.as_ref().is_some_and(|s| s.keys.is_empty() && !s.enabled), "keys only for the active block");
    assert_eq!(held(false, true, None).start, None);
}

#[test]
fn every_category_is_offered_once_and_the_current_one_is_checked() {
    let all = category_choices(Category::Game);
    assert_eq!(all.iter().map(|c| c.title.as_str()).collect::<Vec<_>>(), ["Movie", "TV", "Music", "Audiobook", "Book", "App", "Game", "Other"]);
    assert_eq!(all.iter().filter(|c| c.checked).map(|c| c.category).collect::<Vec<_>>(), [Category::Game]);
}

#[test]
fn a_category_change_rebuilds_the_shared_chooser_and_keeps_the_users_ticks_and_folds() {
    let (store, fake) = choices();
    let c = shared(&store, "t1");
    assert_eq!((c.category(), c.destination()), (Category::Tv, Some(at_home("Media/TV"))));
    // Untouched: the new plan's default again.
    store.change_category("t1".into(), Category::Other);
    assert!(Arc::ptr_eq(&store.loaded("t1".into()).unwrap(), &c), "the same chooser, rebuilt in place");
    assert_eq!((c.category(), c.destination()), (Category::Other, Some(at_home("Media/Other"))));
    assert_eq!(c.file_flags(), [true, true, false]);
    // Changed ticks and a fold stay where the same files are still there.
    c.toggle(id(&c, "Show.S01E01.mkv"));
    c.toggle_folded(id(&c, "Sample"));
    let before = c.page(false, 0, 0);
    let kept = c.file_flags();
    store.change_category("t1".into(), Category::Tv);
    let after = c.page(false, 0, 0);
    assert_eq!((c.category(), c.file_flags(), after.row_count), (Category::Tv, kept, 3));
    assert!(after.revision > before.revision, "rows read before are stale");
    // The current category again: nothing.
    store.change_category("t1".into(), Category::Tv);
    assert_eq!(*fake.categories.lock().unwrap(), [Category::Other, Category::Tv]);
    // Not loaded: the engine is told all the same.
    store.change_category("t9".into(), Category::Music);
    assert_eq!(fake.categories.lock().unwrap().last(), Some(&Category::Music));
}

#[test]
fn select_none_is_an_edit_a_category_change_keeps() {
    let (store, _) = choices();
    let c = shared(&store, "t1");
    c.select_all(false);
    store.change_category("t1".into(), Category::Other);
    assert_eq!(c.file_flags(), [false, false, false]);
}

#[test]
fn paths_in_the_home_folder_are_written_with_a_tilde() {
    if cfg!(unix) {
        assert_eq!(shown_in("/Users/me/Media/TV", Some("/Users/me")), "~/Media/TV");
        assert_eq!(shown_in("/Users/me", Some("/Users/me/")), "~");
        assert_eq!(shown_in("/Users/meg/x", Some("/Users/me")), "/Users/meg/x");
    } else {
        assert_eq!(shown_in(r"C:\Users\me\Media\TV", Some(r"C:\Users\me")), r"C:\Users\me\Media\TV", "Windows writes the full path");
    }
    assert_eq!(shown_in("/Volumes/Big", Some("/Users/me")), "/Volumes/Big");
    assert_eq!(shown_in("/x", None), "/x");
}

/// An archive of `n` files in folders of 100 (the sim's layout: `scans/box-NNNN/page-NNNNNN.jpg` and a README), held
/// for a choice as one "other files" item.
fn archive(n: u32) -> ChoiceInfo {
    let mut i = info("big");
    i.category = Category::Other;
    i.structure = "flat".into();
    i.files = (0..n - 1).map(|k| path(&format!("scans/box-{:04}/page-{k:06}.jpg", k / 100), 6000)).collect();
    i.files.push(path("README.txt", 1200));
    i.groups = vec![ChoiceGroupInfo {
        label: "Other files".into(),
        kind: ChoiceGroupKind::Other,
        items: vec![ChoiceItemInfo { files: (0..n).collect(), ..file("other files", 6000 * u64::from(n), 0, true) }],
    }];
    i.file_count = n;
    i.total_bytes = 6000 * u64::from(n);
    i
}

/// What a host's look costs on 200 000 files is the rows it asks for, never the torrent's size: the page without rows
/// and a window of 40 rows answer within the 50 ms a keystroke or a scroll may take (with room for a debug build at
/// low priority), and so do a fold, a tick on a folder and clearing the filter. Fails when a look builds every row
/// again (the old view did, on each tick of the notifier) or a filter keystroke that narrows the last one searches
/// every path. The filter keystrokes are checked by the paths they look in, counted as they look, not by a clock: the
/// first reads every path once, and a narrowing one also counts and lays out the tree, which under a full check's load
/// took 363 ms once although it looked only among the last matches.
#[test]
fn a_look_at_200000_files_costs_the_rows_asked_for() {
    const BOUND: Duration = Duration::from_millis(250);
    let c = chooser(&archive(200_000));
    let timed = |what: &str, f: &dyn Fn()| {
        let t = Instant::now();
        f();
        let took = t.elapsed();
        assert!(took < BOUND, "{what} took {took:?}");
    };
    let v = c.page(false, 0, 0);
    assert_eq!((v.row_count, v.rows.len()), (2, 0), "scans/ (closed: a big tree) and the README");
    let scans = id(&c, "scans");
    timed("a fold of 2000 folders", &|| c.toggle_folded(scans.clone()));
    timed("the page", &|| assert_eq!(c.page(false, 0, 0).row_count, 2002));
    timed("a window of 40 rows", &|| assert_eq!(c.rows(1000, 40).len(), 40));
    let folder = c.rows(1, 1)[0].clone(); // box-0000, under scans/
    timed("a folder of 100 files ticked", &|| c.toggle(folder.id.clone()));
    assert_eq!(c.page(false, 0, 0).checked_count, 199_900);
    c.set_filter("page-1".into());
    assert_eq!(c.lock().filter.searched, 200_000, "the first keystroke reads every path once");
    let first = c.lock().filter.matched.len();
    assert!(first < 100_000, "{first} paths hold page-1");
    c.set_filter("page-12".into());
    assert_eq!(c.lock().filter.searched, first, "a narrowing keystroke looked beyond the last matches");
    let v = c.page(false, 0, 40);
    assert_eq!(v.rows.len(), 40);
    assert!(v.row_count > 1000, "{}", v.row_count);
    timed("the filter cleared", &|| c.set_filter(String::new()));
    assert_eq!(c.page(false, 0, 0).row_count, 2002, "the folds as they were");
}

/// The failure: a tick worked out every file's and folder's numbers again (the tree from scratch, and every item's
/// count), so a tick of a folder of 100 files in a torrent of 200 000 cost the whole torrent: under a full check's load
/// a debug build took 258 ms for one, past the bound above. A tick costs its files and the folders above them: 2 000
/// ticks of such a folder take well under the bound (2 000 passes over the whole tree take a minute), and the counts
/// come out as one pass over the tree makes them.
#[test]
fn ticks_cost_their_files_not_the_torrent() {
    let c = chooser(&archive(200_000));
    let scans = id(&c, "scans");
    c.toggle_folded(scans);
    let folder = c.rows(1, 1)[0].clone(); // box-0000, under scans/
    let t = Instant::now();
    for _ in 0..2_000 {
        c.toggle(folder.id.clone());
    }
    let took = t.elapsed();
    assert_eq!(c.page(false, 0, 0).checked_count, 200_000, "an even number of ticks leaves it as it was");
    c.toggle(folder.id.clone());
    assert_eq!(c.page(false, 0, 0).checked_count, 199_900);
    let counted = c.lock().item_on.clone();
    c.lock().recount();
    assert_eq!(c.lock().item_on, counted, "the items' counts as a pass over the tree makes them");
    // (A debug build does this in well under a second; under load a few. A pass over the tree each: a minute.)
    assert!(took < Duration::from_secs(20), "{took:?} for 2 000 ticks");
}

/// An episode with its subtitles is one item of two files: its video says the item's quality (not the subtitles), and
/// the video ticked alone still counts as an episode in the totals. Fails when the words count files ("1 file") or the
/// detail shows only on episodes without subtitles.
#[test]
fn an_episode_with_subtitles_is_counted_and_described_by_its_video() {
    let mut i = info("t1");
    i.groups[0].items[0].files = vec![0, 3];
    i.groups[0].items[0].quality = Some("1080p WEB-DL".into());
    i.files.push(path("Show.S01/Subs/Show.S01E01.en.srt", 30));
    i.file_count = 4;
    let c = chooser(&i);
    assert_eq!(row(&c, "Show.S01E01.mkv").detail, "1080p WEB-DL");
    assert_eq!(row(&c, "Show.S01E01.en.srt").detail, "", "the subtitles say nothing");
    c.select_all(false);
    c.toggle(id(&c, "Show.S01E01.mkv"));
    assert!(c.view(false).totals_line.starts_with("1 episode · "), "{}", c.view(false).totals_line);
}

/// The notifier's look and the window's load of the same torrent share one read of the engine and one build: the UI
/// thread's look answers within `UI_WAIT` while the engine plans, and the window's load then waits for that read
/// instead of making a second chooser (two builds of a 200 000-file tree, and the one thrown away freed on the UI
/// thread, froze the notifier for a third of a second).
/// The engine's read takes 2 s here, and the look must answer within half of that. A look that waits for the read
/// fails that bound. A test thread that a busy machine delays for a moment does not: with a 300 ms read and a 250 ms
/// bound, the test failed once in a full check's utility-priority pass, when the look answered in 483 ms.
#[test]
fn a_load_under_way_is_waited_for_and_not_made_twice() {
    let (store, fake) = choices();
    *fake.load_delay.lock().unwrap() = Some(Duration::from_secs(2));
    let t = Instant::now();
    assert!(store.chooser("t1".into(), false).is_none(), "not read yet");
    assert!(t.elapsed() < Duration::from_secs(1), "the look answered in {:?}", t.elapsed());
    let other = store.clone();
    let window = std::thread::spawn(move || other.load_now("t1", false).ok());
    let c = window.join().unwrap().expect("loaded");
    assert_eq!(fake.loads.load(Ordering::SeqCst), 1, "one read for both");
    assert!(Arc::ptr_eq(&shared(&store, "t1"), &c));
}

/// No two choosers share a revision, nor does a chooser made anew: a host keeps rows by torrent and revision, and two
/// untouched choosers both at revision 2 drew one torrent's rows (and their node ids, which Start sends) in the other's
/// list. Fails when revisions count per chooser.
#[test]
fn revisions_are_never_shared_between_choosers() {
    let (store, _) = choices();
    let a = shared(&store, "a");
    let b = shared(&store, "b");
    let (ra, rb) = (a.page(false, 0, 0).revision, b.page(false, 0, 0).revision);
    assert_ne!(ra, rb);
    store.forget("a".into());
    let again = shared(&store, "a");
    assert!(again.page(false, 0, 0).revision > ra.max(rb), "a chooser made anew never repeats an old revision");
}

/// The space rule counts the bytes written, padding aside, everywhere: a torrent whose files fit while its padding
/// would not starts with the usual ticks and no space note; one that does not fit has nothing ticked and the note. Fails
/// when the default and the note compare different sizes ("nothing ticked" without the note, or the reverse).
#[test]
fn the_space_rule_counts_the_bytes_written() {
    let (store, fake) = choices();
    let mut i = info("t1");
    i.files.insert(1, ChoiceFileInfo { path: ".pad/1".into(), bytes: 500, padding: true });
    i.groups[0].items[1].files = vec![2];
    i.groups[1].items[0].files = vec![3];
    i.file_count = 4;
    i.total_bytes = 1550;
    i.free_bytes = Some(1100);
    *fake.info.lock().unwrap() = Some(i.clone());
    let c = shared(&store, "t1");
    let v = c.page(false, 0, 0);
    assert_eq!((c.file_flags(), v.not_enough_space), (vec![true, false, true, false], false), "1050 written fit in 1100");
    store.forget("t1".into());
    i.free_bytes = Some(1000);
    *fake.info.lock().unwrap() = Some(i);
    let c = shared(&store, "t1");
    let v = c.page(false, 0, 0);
    assert_eq!((v.checked_count, v.not_enough_space), (0, true), "nothing ticked comes with the note");
}

/// Start on a torrent whose default ticks nothing because it does not fit (a row's or the menu's Start) says why, and
/// sends nothing to the engine. Fails when the user only hears "nothing is selected".
#[test]
fn start_on_a_torrent_that_does_not_fit_says_why() {
    let (store, fake) = choices();
    *fake.free.lock().unwrap() = Some(1000);
    let e = store.confirm("t1".into()).unwrap_err();
    assert!(e.to_string().starts_with("Not enough space for all of it (1.0 KB free"), "{e}");
    assert!(fake.confirmed.lock().unwrap().is_empty());
}

/// Space with the cursor on a row the filter hides moves the cursor to the first row shown and ticks nothing. Fails
/// when it ticks the first row, which the user never pointed at.
#[test]
fn space_on_a_cursor_the_filter_hides_ticks_nothing() {
    let c = chooser(&info("t1"));
    c.toggle(id(&c, "Show.S01E02.mkv")); // the cursor on E02 (now unticked)
    c.toggle(id(&c, "Show.S01E02.mkv"));
    let ticks = c.file_flags();
    c.set_filter("e01".into());
    c.toggle_cursor();
    assert_eq!(c.file_flags(), ticks, "nothing ticked");
    assert_eq!(all_rows(&c).iter().filter(|r| r.cursor).map(|r| r.title.as_str()).collect::<Vec<_>>(), ["Show.S01E01.mkv"]);
    c.toggle_cursor();
    assert_ne!(c.file_flags(), ticks, "now Space ticks the row it is on");
}

/// While the filter field holds text it owns Return and Escape: the chooser window's buttons carry no keys, so Escape
/// clears the field instead of removing the torrent (AppKit offers a button's key equivalent before the field sees the
/// key). Cleared, the keys are back and a second Escape is Cancel. Fails when Cancel keeps Escape while the user types.
#[test]
fn the_filter_field_owns_return_and_escape_while_it_holds_text() {
    let c = chooser(&info("t1"));
    let keys = |c: &Chooser| {
        let b = c.page(true, 0, 0).buttons;
        (b.cancel.keys, b.start.map(|s| s.keys).unwrap_or_default())
    };
    assert_eq!(keys(&c), (vec![HeldKey::Escape], vec![HeldKey::Return]));
    c.set_filter("e0".into());
    assert_eq!(keys(&c), (vec![], vec![]));
    assert!(c.filter_escape());
    assert_eq!(keys(&c), (vec![HeldKey::Escape], vec![HeldKey::Return]));
}

/// Sibling names that share a long start keep the part that tells them apart: the core gives the title without the
/// shared start, cut after a separator so "S01E01" stays whole, for a host that cannot fit the whole name. Names that
/// share little keep none. Fails when the popover can only cut "Night.Harbor.S01E01.1080p.WEB-DL.mkv" in the middle
/// (where the episode number is).
#[test]
fn sibling_names_keep_the_part_that_tells_them_apart() {
    let mut i = info("t1");
    i.files = vec![
        path("P/Night.Harbor.S01E01.1080p.WEB-DL.mkv", 1),
        path("P/Night.Harbor.S01E02.1080p.WEB-DL.mkv", 1),
        path("P/Night.Harbor.S01.nfo", 1),
        path("P/Subs/a.srt", 1),
        path("P/Subs/b.srt", 1),
    ];
    i.groups[1].items[0].files = vec![2];
    i.file_count = 5;
    let c = chooser(&i);
    c.open_all();
    assert_eq!(row(&c, "Night.Harbor.S01E01.1080p.WEB-DL.mkv").short_title, "…S01E01.1080p.WEB-DL.mkv");
    assert_eq!(row(&c, "Night.Harbor.S01.nfo").short_title, "…S01.nfo");
    assert_eq!(row(&c, "a.srt").short_title, "", "nothing worth leaving out");
    assert_eq!(row(&c, "Subs").short_title, "", "a folder keeps its name");
}

/// A category change rebuilds a 200 000-file chooser (its filter read again, the old tree freed) without holding the
/// chooser: the host's looks meanwhile answer at once. Fails when the rebuild runs under the chooser's lock and a look
/// waits for it: that look waits about as long as the rebuild. Measured against the rebuild's own time, which a loaded
/// machine stretches as much: a full check once made an ordinary look take 195 ms (the test 18 times its time alone),
/// past a fixed 100 ms bound.
#[test]
fn a_category_change_never_holds_up_a_look() {
    let (store, fake) = choices();
    let mut big = archive(200_000);
    big.awaiting = true;
    *fake.info.lock().unwrap() = Some(big);
    let c = shared(&store, "big");
    c.set_filter("page-1".into());
    let other = store.clone();
    let began = Instant::now();
    let change = std::thread::spawn(move || other.change_category("big".into(), Category::Software));
    let mut worst = Duration::ZERO;
    while !change.is_finished() {
        let t = Instant::now();
        c.page(false, 0, 0);
        worst = worst.max(t.elapsed());
        std::thread::sleep(Duration::from_millis(2));
    }
    change.join().unwrap();
    let rebuild = began.elapsed();
    assert_eq!(c.category(), Category::Software);
    assert!(c.page(false, 0, 0).filter.is_some_and(|f| f.text == "page-1"), "the filter stays");
    assert!(worst < rebuild / 4, "a look waited {worst:?} of a rebuild of {rebuild:?}");
}

/// Exclude filters in multi-file torrent search (`james -bond`): matches items with `james` and
/// without `bond`. Adding `-bond` narrows the previous `james` results without rescanning all files,
/// while lengthening an exclude term (`-bo` -> `-bon`) rescans because fewer items are excluded.
#[test]
fn chooser_filter_supports_exclude_terms_and_sound_narrowing() {
    let mut i = info("t1");
    i.files = vec![
        path("Pack/James Bond - Casino Royale.mkv", 100),
        path("Pack/James Cameron - Aliens.mkv", 100),
        path("Pack/James Bonus Clip.mkv", 100),
        path("Pack/Other Film.mkv", 100),
    ];
    i.groups[0].items[0].files = vec![0, 1, 2];
    i.groups[1].items[0].files = vec![3];
    i.file_count = 4;
    let c = chooser(&i);
    let file_titles = |c: &Chooser| all_rows(c).into_iter().filter(|r| !r.foldable).map(|r| r.title).collect::<Vec<_>>();

    c.set_filter("james".into());
    assert_eq!(
        file_titles(&c),
        ["James Bond - Casino Royale.mkv", "James Bonus Clip.mkv", "James Cameron - Aliens.mkv"]
    );
    assert_eq!(c.lock().filter.searched, 4);

    // Adding an exclude term narrows: only the 3 previous matches are checked.
    c.set_filter("james -bond".into());
    assert_eq!(file_titles(&c), ["James Bonus Clip.mkv", "James Cameron - Aliens.mkv"]);
    assert_eq!(c.lock().filter.searched, 3, "adding -bond narrows the previous matches");

    // Typing a shorter exclude (`-bo`) excludes both Bond and Bonus.
    c.set_filter("james -bo".into());
    assert_eq!(file_titles(&c), ["James Cameron - Aliens.mkv"]);

    // Lengthening `-bo` -> `-bond` widens results (Bonus matches again), so it must rescan.
    c.set_filter("james -bond".into());
    assert_eq!(file_titles(&c), ["James Bonus Clip.mkv", "James Cameron - Aliens.mkv"]);
    assert_eq!(c.lock().filter.searched, 4, "lengthening an exclude widens results and rescans");

    // Exclude-only query: everything except James.
    c.set_filter("-james".into());
    assert_eq!(file_titles(&c), ["Other Film.mkv"]);
}

/// Failure: pre-add chooser availability probe UI fails to show Check Availability / Available Only,
/// fails to annotate files missing peers, or lets Select all tick unavailable files while filtered.
#[test]
fn chooser_availability_probe_annotates_and_filters_files() {
    let mut i = info("t1");
    i.awaiting = false;
    i.files = vec![
        path("Pack/MovieA.mkv", 100),
        path("Pack/MovieB.mkv", 100),
        path("Pack/MovieC.mkv", 100),
    ];
    i.groups[0].items[0].files = vec![0, 1];
    i.groups[1].items[0].files = vec![2];
    i.file_count = 3;
    // Reopened chooser for an active torrent does not offer the pre-add probe button.
    assert!(chooser(&i).view(false).availability_check.is_none());

    i.awaiting = true;
    let c = chooser(&i);

    // Idle state: Check Availability button shown, no Available Only filter yet.
    let p0 = c.view(false);
    assert_eq!(p0.availability_check.as_ref().map(|b| b.title.as_str()), Some("Check Availability"));
    assert!(p0.available_only.is_none());
    assert!(p0.availability_note.is_none());

    // Checking state: button disabled with progress note.
    c.set_availability(AvailabilityProbeInfo {
        state: AvailabilityProbeState::Checking,
        peers_tried: 5,
        peers_answered: 0,
        files: Vec::new(),
        note: None,
        poll_ms: 350,
    });
    let p1 = c.view(false);
    assert_eq!(p1.availability_check.as_ref().map(|b| (b.title.as_str(), b.enabled)), Some(("Checking…", false)));
    assert_eq!(p1.availability_note.as_deref(), Some("Checking 5 peers…"));

    // Done state with 1 available, 1 partial, 1 dead.
    c.set_availability(AvailabilityProbeInfo {
        state: AvailabilityProbeState::Done,
        peers_tried: 5,
        peers_answered: 2,
        files: vec![100, 45, 0],
        note: None,
        poll_ms: 350,
    });
    let p2 = c.view(false);
    assert_eq!(p2.availability_check.as_ref().map(|b| (b.title.as_str(), b.enabled)), Some(("Recheck", true)));
    assert_eq!(p2.availability_note.as_deref(), Some("1 of 3 files available (2 peers)"));
    assert_eq!(p2.available_only.as_ref().map(|b| b.title.as_str()), Some("Available Only"));
    assert!(!row(&c, "MovieA.mkv").detail.contains("available"));
    assert!(row(&c, "MovieB.mkv").detail.contains("45% available"));
    assert!(row(&c, "MovieC.mkv").detail.contains("No peers"));

    // Start with nothing selected, turn on Available Only, then Select all -> only MovieA gets ticked!
    c.select_all(false);
    c.toggle_available_only();
    let p3 = c.view(false);
    assert_eq!(p3.available_only.as_ref().map(|b| b.title.as_str()), Some("Show Unavailable"));
    let titles: Vec<_> = all_rows(&c).into_iter().filter(|r| !r.foldable).map(|r| r.title).collect();
    assert_eq!(titles, ["MovieA.mkv"]);
    c.select_all(true);
    assert_eq!(c.file_flags(), vec![true, false, false]);
}
