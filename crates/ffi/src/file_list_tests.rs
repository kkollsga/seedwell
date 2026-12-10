//! The file lists (SPEC 8.2, 8.3): open and closed lists, reading the files and when, the selection and its keys,
//! edits on their way to the engine, and what the window and the menu draw.

use super::*;
use crate::host::host_windows_all;
use crate::row_text::tests::row as plain_row;
use crate::types::TransferState;
use FilePriority::*;

fn file(i: u32, path: &str, len: u64, done: u64, p: FilePriority) -> TorrentFile {
    let name = path.rsplit('/').next().unwrap_or(path).to_string();
    TorrentFile {
        index: i,
        path: path.into(),
        disk_path: format!("/nowhere/{path}"),
        is_video: name.ends_with(".mkv"),
        name,
        length: len,
        done,
        uploaded: 0,
        wanted: p != Skip,
        priority: p,
        is_mp4_family: false,
        availability_pct: None,
    }
}

/// One folder: a sample (skipped) in Extras, two episodes, an .nfo.
fn season() -> Vec<TorrentFile> {
    vec![
        file(0, "Show S01/Show.S01E10.mkv", 300, 300, Normal),
        file(1, "Show S01/Show.S01E02.mkv", 200, 100, Normal),
        file(2, "Show S01/Extras/sample.mkv", 50, 0, Skip),
        file(3, "Show S01/info.nfo", 1, 1, Skip),
    ]
}

fn window() -> Arc<FileLists> {
    let l = FileLists::new(FileListPlace::Window);
    assert!(l.expand("t".into()), "a new list is read");
    l.loaded("t".into(), Some(season()), 0);
    l
}

fn names(l: &FileLists) -> Vec<String> {
    l.view("t".into(), false).unwrap().rows.iter().map(|r| r.file.name.clone()).collect()
}

fn node(l: &FileLists, name: &str) -> u32 {
    l.find("t".into(), name.into()).unwrap_or_else(|| panic!("no row {name}"))
}

#[test]
fn a_list_loads_then_shows_its_header_and_rows_with_one_top_folder_open() {
    let l = FileLists::new(FileListPlace::Window);
    assert!(l.view("t".into(), false).is_none(), "not open");
    l.expand("t".into());
    let v = l.view("t".into(), false).unwrap();
    assert_eq!((v.status.as_deref(), v.rows.len(), v.header.is_none()), (Some("Loading files…"), 0, true));
    assert_eq!((v.refresh_ms, v.flush_ms), (1_000, 250));
    l.loaded("t".into(), None, 0);
    assert_eq!(l.view("t".into(), false).unwrap().status.as_deref(), Some("Couldn't read the files."));
    l.loaded("t".into(), Some(season()), 0);
    let v = l.view("t".into(), false).unwrap();
    assert_eq!(v.status, None);
    // Subselected torrent (2 of 4 selected): defaults to showing only the selected files, with a button to show all.
    assert_eq!(names(&l), ["Show S01", "Show.S01E02.mkv", "Show.S01E10.mkv"]);
    let h = v.header.unwrap();
    assert_eq!(h.summary, "2 of 4 files · 500 bytes of 551 bytes selected");
    assert_eq!(h.summary_help, "Skipped files stay on disk");
    assert!(h.filter.is_none() && h.show_all.is_none(), "a short list has neither");
    assert_eq!(
        h.show_skipped,
        Some(FileListButton { title: "Show All Files".into(), help: "Show skipped files too (2 hidden)".into(), enabled: true })
    );
    assert_eq!((h.select_all.title.as_str(), h.select_all.help.as_str(), h.select_all.enabled), ("Select All", "Download every file", true));
    assert_eq!((h.select_none.title.as_str(), h.select_none.help.as_str(), h.select_none.enabled), ("Select None", "Skip every file; skipped files stay on disk", true));
    assert_eq!((v.priority_help.as_str(), v.complete_label.as_str(), v.max_rows), ("Priority", "Complete", Some(13)));
    // Clicking "Show All Files" reveals the skipped files and flips the button to "Selected Only".
    l.toggle_show_skipped("t".into());
    let v = l.view("t".into(), false).unwrap();
    assert_eq!(names(&l), ["Show S01", "Extras", "info.nfo", "Show.S01E02.mkv", "Show.S01E10.mkv"]);
    assert_eq!(
        v.header.unwrap().show_skipped,
        Some(FileListButton { title: "Selected Only".into(), help: "Show only the selected files".into(), enabled: true })
    );
}

#[test]
fn every_row_says_what_its_controls_do() {
    let l = window();
    l.set_show_skipped("t".into(), true);
    let v = l.view("t".into(), false).unwrap();
    let r = |name: &str| v.rows.iter().find(|r| r.file.name == name).unwrap();
    let top = r("Show S01");
    assert_eq!((top.fold_help.as_str(), top.fold_label.as_str()), ("Collapse this folder", "Collapse"));
    assert_eq!((top.check_help.as_str(), top.check_value.as_str()), ("Download this", "Some files"));
    let extras = r("Extras");
    assert_eq!((extras.fold_help.as_str(), extras.fold_label.as_str()), ("Expand this folder", "Expand"));
    assert_eq!(extras.check_value, "Skipped");
    let e10 = r("Show.S01E10.mkv");
    assert_eq!((e10.check_help.as_str(), e10.check_value.as_str()), ("Skip this; the file stays on disk if already downloaded", "Downloading"));
    assert!(e10.fold_help.is_empty());
    assert_eq!(e10.size_label, "300 bytes, downloaded");
    assert_eq!(r("Show.S01E02.mkv").size_label, "200 bytes, 50 percent downloaded");
    assert_eq!(extras.size_label, "50 bytes");
    assert_eq!(e10.play.as_ref().map(|p| p.help.as_str()), Some("Play Show.S01E10.mkv"));
    assert!(r("info.nfo").play.is_none() && extras.play.is_none());
    assert_eq!(e10.priorities.iter().map(|p| (p.title.as_str(), p.checked)).collect::<Vec<_>>(), [("High", false), ("Normal", true), ("Low", false)]);
}

#[test]
fn a_host_that_cannot_play_gets_no_play_button() {
    let l = window();
    l.set_host_windows(host_windows_all().into_iter().filter(|w| *w != HostWindow::Player).collect());
    let v = l.view("t".into(), false).unwrap();
    assert!(v.rows.iter().all(|r| r.play.is_none()), "no Play on any row without a player window");
    l.set_host_windows(host_windows_all());
    let v = l.view("t".into(), false).unwrap();
    assert!(v.rows.iter().any(|r| r.play.is_some()), "with one, videos have it");
}

#[test]
fn a_filter_shows_the_matching_files_and_says_when_none_match() {
    let many: Vec<TorrentFile> = (0..25).map(|i| file(i, &format!("Album/{i:02} Track.flac"), 10, 0, Normal)).collect();
    let l = FileLists::new(FileListPlace::Window);
    l.expand("t".into());
    l.loaded("t".into(), Some(many), 0);
    let v = l.view("t".into(), false).unwrap();
    let h = v.header.unwrap();
    let f = h.filter.unwrap();
    assert_eq!((f.placeholder.as_str(), f.clear_help.as_str(), f.clear_label.as_str()), ("Filter files", "Clear the file filter", "Clear filter"));
    assert_eq!(h.show_all.map(|b| b.title), Some("Show All".into()), "26 rows overflow the 13 shown");
    assert!(!h.select_all.enabled, "everything is wanted already");
    l.set_filter("t".into(), "07".into());
    let v = l.view("t".into(), false).unwrap();
    assert_eq!(v.rows.iter().map(|r| r.file.name.as_str()).collect::<Vec<_>>(), ["Album", "07 Track.flac"]);
    assert!(v.header.unwrap().select_all.enabled, "with a filter it acts on what it shows");
    l.set_filter("t".into(), "zzz".into());
    assert_eq!(l.view("t".into(), false).unwrap().empty.as_deref(), Some("No files match."));
    let v = l.view("t".into(), true).unwrap();
    assert_eq!(v.header.unwrap().show_all.map(|b| (b.title, b.help)), Some(("Show Less".into(), "Scroll long file lists inside their row again".into())));
    assert_eq!(v.max_rows, Some(13), "no rows: nothing to grow");
    l.set_filter("t".into(), String::new());
    assert_eq!(l.view("t".into(), true).unwrap().max_rows, None, "Show All: as tall as its rows");
    let empty = FileLists::new(FileListPlace::Window);
    empty.expand("e".into());
    empty.loaded("e".into(), Some(vec![]), 0);
    assert_eq!(empty.view("e".into(), false).unwrap().empty.as_deref(), Some("No files."));
}

#[test]
fn select_all_and_none_cover_what_the_filter_shows() {
    let l = window();
    assert!(l.select_all("t".into(), false));
    assert_eq!(l.view("t".into(), false).unwrap().header.unwrap().wanted_count, 0);
    l.set_filter("t".into(), "E02".into());
    assert!(l.select_all("t".into(), true));
    let h = l.view("t".into(), false).unwrap().header.unwrap();
    assert_eq!((h.wanted_count, h.file_count), (1, 4));
    assert!(!l.select_all("t".into(), true), "nothing left to change");
}

#[test]
fn clicks_select_one_row_command_adds_or_removes_and_shift_takes_the_range() {
    let l = window();
    l.set_show_skipped("t".into(), true);
    let (e02, e10, nfo) = (node(&l, "S01E02"), node(&l, "S01E10"), node(&l, "info.nfo"));
    l.click("t".into(), e02, false, false);
    assert_eq!(l.selection(), Some(FileSelection { torrent_id: "t".into(), nodes: vec![e02] }));
    for _ in 0..5 {
        l.click("t".into(), nfo, true, false);
    }
    assert_eq!(l.selection().unwrap().nodes, [e02, nfo].into_iter().collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>());
    l.click("t".into(), nfo, true, false);
    assert_eq!(l.selection().unwrap().nodes, [e02]);
    l.click("t".into(), e02, false, false);
    l.click("t".into(), nfo, false, true);
    let rows: Vec<u32> = l.view("t".into(), false).unwrap().rows.iter().filter(|r| r.selected).map(|r| r.file.id).collect();
    assert_eq!(rows.len(), 2, "info.nfo and E02 are next to each other: {rows:?}");
    l.click("t".into(), e10, false, true);
    assert_eq!(l.selection().unwrap().nodes.len(), 2, "the range from the last plain click (E02), to E10");
    l.clear_selection();
    assert_eq!(l.selection(), None);
    l.click("t".into(), e10, false, true);
    assert_eq!(l.selection().unwrap().nodes, [e10], "no anchor: a plain select");
}

#[test]
fn another_list_starts_fresh_and_closing_a_list_drops_only_its_selection() {
    let l = window();
    l.expand("u".into());
    l.loaded("u".into(), Some(season()), 0);
    let e02 = node(&l, "S01E02");
    l.click("t".into(), e02, false, false);
    l.click("u".into(), e02, true, false);
    assert_eq!(l.selection(), Some(FileSelection { torrent_id: "u".into(), nodes: vec![e02] }));
    l.collapse("t".into());
    assert!(l.selection().is_some());
    l.collapse("u".into());
    assert_eq!(l.selection(), None);
    for _ in 0..50 {
        l.toggle("t".into());
    }
    assert!(!l.is_expanded("t".into()) && l.view("t".into(), false).is_none());
    assert!(l.toggle("t".into()), "opened again: read again");
    assert_eq!(l.expanded(), ["t"]);
}

#[test]
fn an_action_on_a_selected_row_covers_the_selection() {
    let l = window();
    let (e02, e10) = (node(&l, "S01E02"), node(&l, "S01E10"));
    l.click("t".into(), e02, false, false);
    l.click("t".into(), e10, true, false);
    assert!(l.toggle_check("t".into(), e10));
    let h = l.view("t".into(), false).unwrap().header.unwrap();
    assert_eq!(h.wanted_count, 0, "both skipped");
    // A row outside the selection: only that row.
    let nfo = node(&l, "info.nfo");
    l.toggle_check("t".into(), nfo);
    assert_eq!(l.view("t".into(), false).unwrap().header.unwrap().wanted_count, 1);
    assert!(l.set_priority("t".into(), e02, High));
    let v = l.view("t".into(), false).unwrap();
    assert_eq!(v.rows.iter().filter(|r| r.file.priority_label == "High").count(), 2, "none of them was wanted: all of them change (the folder is mixed)");
}

#[test]
fn space_and_the_arrows_act_on_the_selected_rows() {
    let l = window();
    l.set_show_skipped("t".into(), true);
    assert_eq!(l.space(), None, "nothing selected");
    let (top, extras, sample) = (node(&l, "Show S01"), node(&l, "Extras"), node(&l, "sample"));
    l.click("t".into(), extras, false, false);
    assert!(l.right(), "→ opens the folder");
    assert!(names(&l).contains(&"sample.mkv".to_string()));
    assert_eq!(l.space().as_deref(), Some("t"));
    assert_eq!(l.view("t".into(), false).unwrap().header.unwrap().wanted_count, 3);
    l.click("t".into(), sample, false, false);
    assert_eq!(l.left(), FileLeft { handled: true, select_torrent: None }, "a file: its folder is selected");
    assert_eq!(l.selection().unwrap().nodes, [extras]);
    assert_eq!(l.left(), FileLeft { handled: true, select_torrent: None }, "an open folder closes");
    assert!(!names(&l).contains(&"sample.mkv".to_string()));
    assert_eq!(l.left(), FileLeft { handled: true, select_torrent: None }, "a closed folder: the folder it is in");
    assert_eq!(l.selection().unwrap().nodes, [top]);
    assert_eq!(l.left(), FileLeft { handled: true, select_torrent: None }, "the top folder closes");
    assert_eq!(l.left(), FileLeft { handled: true, select_torrent: Some("t".into()) }, "the top: the torrent's own row");
    assert_eq!(l.selection(), None);
    assert_eq!(l.left(), FileLeft { handled: false, select_torrent: None });
}

#[test]
fn edits_show_at_once_and_go_out_together_and_the_list_is_not_read_meanwhile() {
    let l = window();
    let (e02, e10) = (node(&l, "S01E02"), node(&l, "S01E10"));
    assert!(l.due(5_000).contains(&"t".to_string()), "read once a second");
    assert!(!l.read("t".into(), Some(season()), 5_000), "nothing moved");
    l.toggle_check("t".into(), e02);
    l.toggle_check("t".into(), e10);
    assert!(l.has_pending("t".into()));
    assert!(l.due(10_000).is_empty(), "not while edits are on their way");
    let edits = l.take_edits("t".into()).unwrap();
    assert_eq!(edits.changes.len(), 2, "a run of clicks is one change");
    assert!(!edits.ticked);
    assert_eq!(l.take_edits("t".into()), None);
    // The engine's old answer does not undo them on screen.
    assert!(!l.read("t".into(), Some(season()), 10_500));
    assert_eq!(l.view("t".into(), false).unwrap().header.unwrap().wanted_count, 0);
    assert_eq!(l.sent("t".into(), true), FileListRead::Read);
    assert!(!l.has_pending("t".into()));
    // Ticking: a finished torrent may become a download again.
    l.toggle_check("t".into(), e02);
    assert!(l.take_edits("t".into()).unwrap().ticked);
    assert_eq!(l.sent("t".into(), false), FileListRead::Reload, "refused: everything again");
}

#[test]
fn a_list_closed_with_edits_on_their_way_keeps_them_until_they_are_sent() {
    let l = window();
    l.toggle_check("t".into(), node(&l, "S01E02"));
    l.collapse("t".into());
    assert!(l.has_pending("t".into()));
    let edits = l.take_edits("t".into()).unwrap();
    assert_eq!(edits.changes, [FilePriorityChange { index: 1, priority: Skip }]);
    assert_eq!(l.sent("t".into(), true), FileListRead::Nothing);
    assert!(!l.has_pending("t".into()));
    assert!(l.expand("t".into()), "gone: read again when opened");
}

#[test]
fn the_window_closing_forgets_the_lists_and_opening_reads_them_again() {
    let l = window();
    l.click("t".into(), node(&l, "S01E02"), false, false);
    l.suspend();
    assert_eq!(l.selection(), None);
    assert!(l.is_expanded("t".into()));
    assert!(l.view("t".into(), false).is_none(), "nothing is kept");
    assert_eq!(l.resume(), ["t"]);
    assert_eq!(l.view("t".into(), false).unwrap().status.as_deref(), Some("Loading files…"));
    l.collapse_all();
    assert!(l.expanded().is_empty());
}

#[test]
fn a_read_finds_new_numbers_and_rebuilds_a_list_that_changed_shape() {
    let l = window();
    let mut more = season();
    more[1].done = 200;
    l.due(1_000);
    assert!(l.read("t".into(), Some(more.clone()), 1_000));
    assert!(l.due(1_500).is_empty(), "not again within the second");
    l.due(2_000);
    more.push(file(4, "Show S01/new.mkv", 5, 0, Normal));
    assert!(l.read("t".into(), Some(more), 2_000));
    assert!(names(&l).contains(&"new.mkv".to_string()));
    assert!(!l.read("t".into(), None, 3_000), "a failed read changes nothing");
}

#[test]
fn a_file_rows_menu_reveals_plays_and_sets_the_priority() {
    let l = window();
    let e10 = node(&l, "S01E10");
    let r = plain_row("t", TransferState::Downloading);
    let players = vec![PlayerOption { id: "iina".into(), name: "IINA".into(), runs: true, mp4_only: false }];
    let m = l.menu("t".into(), e10, r.clone(), players.clone(), host_windows_all());
    assert_eq!(m[0], FileMenuEntry::Item { title: concat!("Show in ", file_manager!()).into(), command: FileCommand::Reveal { path: None } });
    assert_eq!(m[1], FileMenuEntry::Item { title: "Play".into(), command: FileCommand::PlayFile { node: e10, player_id: None } });
    assert_eq!(m[2], FileMenuEntry::Submenu {
        title: "Play With".into(),
        entries: vec![FileMenuEntry::Item { title: "IINA".into(), command: FileCommand::PlayFile { node: e10, player_id: Some("iina".into()) } }]
    });
    assert_eq!(m[3], FileMenuEntry::Separator);
    let FileMenuEntry::Submenu { title, entries } = &m[4] else { panic!("{m:?}") };
    assert_eq!(title, "Priority");
    let titles: Vec<String> = entries
        .iter()
        .map(|e| match e {
            FileMenuEntry::Item { title, .. } => title.clone(),
            FileMenuEntry::Separator => "-".into(),
            _ => "?".into(),
        })
        .collect();
    assert_eq!(titles, ["High", "Normal", "Low", "-", "Skip"]);
    // Without a player window, no Play; a file that is on disk is shown itself.
    let dir = tempfile::tempdir().unwrap();
    let mut files = season();
    files[0].disk_path = dir.path().join("e10.mkv").display().to_string();
    std::fs::write(&files[0].disk_path, b"x").unwrap();
    l.loaded("t".into(), Some(files.clone()), 0);
    let m = l.menu("t".into(), e10, r, players, vec![HostWindow::FileList]);
    assert_eq!(m.len(), 3);
    assert_eq!(m[0], FileMenuEntry::Item { title: concat!("Show in ", file_manager!()).into(), command: FileCommand::Reveal { path: Some(files[0].disk_path.clone()) } });
    assert_eq!(l.file("t".into(), e10).map(|f| f.index), Some(0));
    assert_eq!(l.file("t".into(), node(&l, "Extras")), None, "a folder is no file");
}

#[test]
fn the_menu_keeps_one_list_open_without_a_selection() {
    let l = FileLists::new(FileListPlace::Menu);
    l.expand("a".into());
    l.loaded("a".into(), Some(season()), 0);
    let v = l.menu_view("a".into()).unwrap();
    // Small: every folder open, the lone wrapper folder stepped into.
    assert_eq!(v.rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["Extras", "sample.mkv", "info.nfo", "Show.S01E02.mkv", "Show.S01E10.mkv"]);
    assert_eq!((v.footer.as_str(), v.more.is_none(), v.reserves_play, v.height_rows), ("2 of 4 files · 500 bytes of 551 bytes", true, true, 6));
    let e02 = l.find("a".into(), "E02".into()).unwrap();
    assert!(l.toggle_check("a".into(), e02));
    assert_eq!(l.menu_view("a".into()).unwrap().footer, "1 of 4 files · 300 bytes of 551 bytes");
    l.toggle_folder("a".into(), l.find("a".into(), "Extras".into()).unwrap());
    assert_eq!(l.menu_view("a".into()).unwrap().rows.len(), 4);
    // Another list: this one closes, its edits still go out.
    l.expand("b".into());
    assert_eq!(l.expanded(), ["b"]);
    assert!(l.take_edits("a".into()).is_some());
    let many: Vec<TorrentFile> = (0..600).map(|i| file(i, &format!("x/{i}.bin"), 1, 0, Normal)).collect();
    l.loaded("b".into(), Some(many), 0);
    let v = l.menu_view("b".into()).unwrap();
    assert_eq!((v.rows.len(), v.more.as_deref(), v.height_rows), (500, Some("Show All in Seedwell… (100 more)"), 501));
}

#[test]
fn the_rows_triangle_and_show_all_say_what_they_do() {
    assert_eq!(file_list_toggle(false), FileListToggle { help: "Show the files".into(), label: "Show files".into() });
    assert_eq!(file_list_toggle(true), FileListToggle { help: "Hide the files".into(), label: "Hide files".into() });
    assert_eq!(file_list_show_all(false).title, "Show All");
    assert_eq!(file_list_show_all(false).help, "Grow long file lists to their full height instead of scrolling inside");
}

/// Failure: expanding a multi-season torrent with only one season selected shows every skipped
/// season by default instead of only the selected files, or offers no button to reveal the rest.
#[test]
fn subselected_torrent_opens_only_selected_folders_and_toggles_to_all() {
    let files = vec![
        file(0, "Series/Season 1/S01E01.mkv", 100, 0, Skip),
        file(1, "Series/Season 1/S01E02.mkv", 100, 0, Skip),
        file(2, "Series/Season 2/S02E01.mkv", 100, 50, Normal),
        file(3, "Series/Season 2/S02E02.mkv", 100, 0, Normal),
        file(4, "Series/Season 3/S03E01.mkv", 100, 0, Skip),
    ];
    let l = FileLists::new(FileListPlace::Window);
    l.expand("t".into());
    l.loaded("t".into(), Some(files), 0);
    // Only the selected branch is visible, and the lone selected folder chain opens straight to the files.
    assert_eq!(names(&l), ["Series", "Season 2", "S02E01.mkv", "S02E02.mkv"]);
    let btn = l.view("t".into(), false).unwrap().header.unwrap().show_skipped.unwrap();
    assert_eq!((btn.title.as_str(), btn.help.as_str()), ("Show All Files", "Show skipped files too (3 hidden)"));

    // Toggling shows all seasons; selecting a skipped row and toggling back prunes the hidden selection.
    l.toggle_show_skipped("t".into());
    assert_eq!(names(&l), ["Series", "Season 1", "Season 2", "S02E01.mkv", "S02E02.mkv", "Season 3"]);
    let s1 = node(&l, "Season 1");
    l.click("t".into(), s1, false, false);
    assert_eq!(l.selection().unwrap().nodes, [s1]);
    l.toggle_show_skipped("t".into());
    assert_eq!(names(&l), ["Series", "Season 2", "S02E01.mkv", "S02E02.mkv"]);
    assert_eq!(l.selection(), None, "selection on a hidden skipped row is cleared");

    // When every file is selected, the toggle button disappears.
    l.select_all("t".into(), true);
    assert!(l.view("t".into(), false).unwrap().header.unwrap().show_skipped.is_none());
}

/// Failure: unchecking one file in a torrent that opened with every file selected makes the row
/// disappear immediately under the user's cursor, instead of staying visible until toggled or
/// reopened as a subselected torrent.
#[test]
fn all_selected_torrent_keeps_newly_unchecked_file_visible_until_reopened() {
    let files = vec![
        file(0, "Pack/a.txt", 100, 0, Normal),
        file(1, "Pack/b.txt", 100, 0, Normal),
        file(2, "Pack/c.txt", 100, 0, Normal),
    ];
    let l = FileLists::new(FileListPlace::Window);
    l.expand("t".into());
    l.loaded("t".into(), Some(files.clone()), 0);
    assert_eq!(names(&l), ["Pack", "a.txt", "b.txt", "c.txt"]);
    assert!(l.view("t".into(), false).unwrap().header.unwrap().show_skipped.is_none());

    // Uncheck b.txt: it stays visible in place as skipped, and the header offers "Selected Only".
    let b = node(&l, "b.txt");
    assert!(l.toggle_check("t".into(), b));
    assert_eq!(names(&l), ["Pack", "a.txt", "b.txt", "c.txt"]);
    let view = l.view("t".into(), false).unwrap();
    assert_eq!(view.rows.iter().find(|r| r.file.name == "b.txt").unwrap().file.check, FileCheck::Off);
    assert_eq!(view.header.unwrap().show_skipped.unwrap().title, "Selected Only");

    // Flush edits, collapse, and reopen from the engine: now it opens subselected (selected only).
    let _ = l.take_edits("t".into());
    l.sent("t".into(), true);
    l.collapse("t".into());
    let mut updated = files;
    updated[1].priority = Skip;
    assert!(l.expand("t".into()));
    l.loaded("t".into(), Some(updated), 100);
    assert_eq!(names(&l), ["Pack", "a.txt", "c.txt"]);
    assert_eq!(l.view("t".into(), false).unwrap().header.unwrap().show_skipped.unwrap().title, "Show All Files");
}

/// Failure: skipping a selected row in selected-only mode leaves a stale hidden selection, or
/// clicking Select All / Select None followed by a checkbox snap-hides rows under the cursor, or
/// a bare "-" filter makes Select All miss files inside collapsed folders.
#[test]
fn subselection_edits_prune_hidden_selection_and_avoid_snap_hide() {
    let files = vec![
        file(0, "Series/Season 1/S01E01.mkv", 100, 0, Skip),
        file(1, "Series/Season 2/S02E01.mkv", 100, 0, Normal),
        file(2, "Series/Season 2/S02E02.mkv", 100, 0, Normal),
    ];
    let l = FileLists::new(FileListPlace::Window);
    l.expand("t".into());
    l.loaded("t".into(), Some(files), 0);

    // Skipping a selected file in selected-only mode prunes it from the selection.
    let e01 = node(&l, "S02E01");
    l.click("t".into(), e01, false, false);
    assert_eq!(l.space().as_deref(), Some("t"));
    assert_eq!(names(&l), ["Series", "Season 2", "S02E02.mkv"]);
    assert_eq!(l.selection(), None, "skipped row hidden in selected-only mode is pruned from selection");

    // Select All leaves subselection; unchecking one file afterward keeps it visible in place.
    assert!(l.select_all("t".into(), true));
    let e02 = node(&l, "S02E02");
    assert!(l.toggle_check("t".into(), e02));
    assert!(names(&l).contains(&"S02E02.mkv".to_string()), "newly unchecked file stays visible after Select All");
    assert_eq!(l.view("t".into(), false).unwrap().header.unwrap().show_skipped.unwrap().title, "Selected Only");

    // A bare "-" is not an active search filter, so Select All still covers collapsed folders.
    l.set_filter("t".into(), "-".into());
    assert!(l.select_all("t".into(), false));
    assert_eq!(l.view("t".into(), false).unwrap().header.unwrap().wanted_count, 0);
}

/// Failure: clicking, pressing Space on, or changing priority on a parent folder while a file filter is active
/// toggled or altered hidden non-matching files under that folder, or showed the unfiltered folder check state.
#[test]
fn filtered_parent_folder_toggle_only_impacts_visible_matching_files() {
    let files = vec![
        file(0, "James Bond/Dr No (1962).mkv", 1_000, 1_000, Normal),
        file(1, "James Bond/Tomorrow Never Dies (1997).mkv", 1_000, 1_000, Normal),
        file(2, "James Bond/Goldfinger (1964).mkv", 1_000, 1_000, Normal),
    ];
    let l = FileLists::new(FileListPlace::Window);
    l.expand("t".into());
    l.loaded("t".into(), Some(files), 0);

    // Filter to "dr no": only Dr No is visible under James Bond.
    l.set_filter("t".into(), "dr no".into());
    assert_eq!(names(&l), ["James Bond", "Dr No (1962).mkv"]);
    let folder = node(&l, "James Bond");

    // Clicking parent folder disables ONLY Dr No; the other two films stay active.
    assert!(l.toggle_check("t".into(), folder));
    let v = l.view("t".into(), false).unwrap();
    let folder_row = v.rows.iter().find(|r| r.file.id == folder).unwrap();
    assert_eq!(folder_row.file.check, FileCheck::Off, "filtered folder check reflects only visible files");
    assert_eq!(v.header.unwrap().wanted_count, 2, "only Dr No was disabled; the other 2 remain active");

    // Pressing Space on the selected parent folder re-enables ONLY Dr No.
    l.click("t".into(), folder, false, false);
    assert_eq!(l.space().as_deref(), Some("t"));
    let v = l.view("t".into(), false).unwrap();
    assert_eq!(v.rows.iter().find(|r| r.file.id == folder).unwrap().file.check, FileCheck::On);
    assert_eq!(v.header.unwrap().wanted_count, 3);

    // Priority change on the parent folder while filtered only changes visible files.
    assert!(l.set_priority("t".into(), folder, High));
    l.set_filter("t".into(), String::new());
    let v = l.view("t".into(), false).unwrap();
    assert_eq!(v.rows.iter().find(|r| r.file.name.contains("Dr No")).unwrap().file.priority, Some(High));
    assert_eq!(v.rows.iter().find(|r| r.file.name.contains("Goldfinger")).unwrap().file.priority, Some(Normal));
}

/// Failure: filter syntax ignored quotes around multi-word terms, did not treat `+` as OR, broke on unclosed
/// quotes while typing, or let Chooser's `narrows()` skip OR candidates.
#[test]
fn filter_supports_quoted_phrases_plus_or_and_minus_exclude() {
    let files = vec![
        file(0, "James Bond/Dr No (1962).mkv", 1_000, 0, Normal),
        file(1, "James Bond/Tomorrow Never Dies (1997).mkv", 1_000, 0, Normal),
        file(2, "James Bond/Goldfinger (1964).mkv", 1_000, 0, Normal),
    ];
    let l = FileLists::new(FileListPlace::Window);
    l.expand("t".into());
    l.loaded("t".into(), Some(files), 0);

    // dr no +"tomorrow never dies" matches BOTH films and excludes Goldfinger.
    l.set_filter("t".into(), "dr no +\"tomorrow never dies\"".into());
    assert_eq!(names(&l), ["James Bond", "Dr No (1962).mkv", "Tomorrow Never Dies (1997).mkv"]);

    // Unclosed quote while typing still matches live.
    l.set_filter("t".into(), "dr no +\"tomorrow never".into());
    assert_eq!(names(&l), ["James Bond", "Dr No (1962).mkv", "Tomorrow Never Dies (1997).mkv"]);

    // Quoted exclude -"dr no" excludes only Dr No while keeping spaces in the phrase.
    l.set_filter("t".into(), "james -\"dr no\"".into());
    assert_eq!(names(&l), ["James Bond", "Goldfinger (1964).mkv", "Tomorrow Never Dies (1997).mkv"]);

    // Bare `+` or `+"` while typing does not clear existing matches.
    l.set_filter("t".into(), "dr no +\"".into());
    assert_eq!(names(&l), ["James Bond", "Dr No (1962).mkv"]);

    // SearchQuery::narrows disables narrowing when `+` OR is present so Chooser never misses OR branches.
    let q1 = crate::files::SearchQuery::parse("dr no");
    let q2 = crate::files::SearchQuery::parse("dr no +\"tomorrow never dies\"");
    assert!(!q2.narrows(&q1), "adding an OR term widens matches and must not narrow");
}

/// Failure: Clear Disabled button showed when no disabled files had bytes on disk, stayed hidden when disabled
/// files were downloaded/partial, or left the slide-out confirmation open after cancel/re-enable/clear.
#[test]
fn clear_disabled_button_and_minimal_confirmation_lifecycle() {
    let files = vec![
        file(0, "Pack/a.mkv", 1_000_000, 1_000_000, Normal),
        file(1, "Pack/b.mkv", 2_000_000, 500_000, Normal),
        file(2, "Pack/c.mkv", 1_000_000, 0, Skip),
    ];
    let l = FileLists::new(FileListPlace::Window);
    l.expand("t".into());
    l.loaded("t".into(), Some(files.clone()), 0);

    // c.mkv is skipped with 0 bytes on disk: no Clear Disabled button.
    let h = l.view("t".into(), false).unwrap().header.unwrap();
    assert!(h.clear_skipped.is_none());
    assert!(h.clear_skipped_confirm.is_none());

    // Disable partially downloaded b.mkv: Clear Disabled button appears immediately.
    let b = node(&l, "b.mkv");
    assert!(l.toggle_check("t".into(), b));
    let h = l.view("t".into(), false).unwrap().header.unwrap();
    let btn = h.clear_skipped.expect("Clear Disabled appears for partial disabled file");
    assert_eq!(btn.title, "Clear Disabled");
    assert!(h.clear_skipped_confirm.is_none());

    // Clicking Clear Disabled opens minimal inline confirmation; Cancel closes it.
    l.ask_clear_skipped("t".into());
    let confirm = l.view("t".into(), false).unwrap().header.unwrap().clear_skipped_confirm.expect("confirmation opens");
    assert_eq!(confirm.confirm_title, "Delete");
    assert_eq!(confirm.cancel_title, "Cancel");
    assert!(confirm.message.contains("1 file"), "{}", confirm.message);
    l.cancel_clear_skipped("t".into());
    assert!(l.view("t".into(), false).unwrap().header.unwrap().clear_skipped_confirm.is_none());

    // Re-open confirmation, then reload with b.mkv cleared (done == 0): both button and confirmation disappear.
    l.ask_clear_skipped("t".into());
    let mut cleared = files;
    cleared[1].priority = Skip;
    cleared[1].done = 0;
    l.loaded("t".into(), Some(cleared), 100);
    let h = l.view("t".into(), false).unwrap().header.unwrap();
    assert!(h.clear_skipped.is_none());
    assert!(h.clear_skipped_confirm.is_none());
}

/// Failure: `<`/`>` numeric filters did not match progress percent (`<5%`, `>50%`, `>10%<20%`), file size
/// (`>5mb`, `<500kb`, `>1.5gb`, `>5mb<50mb`), combinations with text/`+` OR, or flashed empty while typing.
#[test]
fn filter_supports_percent_and_size_numeric_ranges() {
    let files = vec![
        file(0, "Pack/tiny.nfo", 50_000, 0, Normal),                 // 50 KB, 0%
        file(1, "Pack/dr_no_sample.mkv", 2_000_000, 300_000, Normal), // 2 MB, 15%
        file(2, "Pack/dr_no.mkv", 10_000_000, 6_000_000, Normal),     // 10 MB, 60%
        file(3, "Pack/tomorrow_never_dies.mkv", 2_000_000_000, 2_000_000_000, Normal), // 2 GB, 100%
    ];
    let l = FileLists::new(FileListPlace::Window);
    l.expand("t".into());
    l.loaded("t".into(), Some(files), 0);

    // <5%: only tiny.nfo (0%).
    l.set_filter("t".into(), "<5%".into());
    assert_eq!(names(&l), ["Pack", "tiny.nfo"]);

    // >50%: dr_no.mkv (60%) and tomorrow_never_dies.mkv (100%).
    l.set_filter("t".into(), ">50%".into());
    assert_eq!(names(&l), ["Pack", "dr_no.mkv", "tomorrow_never_dies.mkv"]);

    // >10%<20%: only dr_no_sample.mkv (15%).
    l.set_filter("t".into(), ">10%<20%".into());
    assert_eq!(names(&l), ["Pack", "dr_no_sample.mkv"]);

    // >5mb: dr_no.mkv (10 MB) and tomorrow_never_dies.mkv (2 GB).
    l.set_filter("t".into(), ">5mb".into());
    assert_eq!(names(&l), ["Pack", "dr_no.mkv", "tomorrow_never_dies.mkv"]);

    // <500kb: only tiny.nfo (50 KB).
    l.set_filter("t".into(), "<500kb".into());
    assert_eq!(names(&l), ["Pack", "tiny.nfo"]);

    // >1.5GB (case-insensitive): only tomorrow_never_dies.mkv (2 GB).
    l.set_filter("t".into(), ">1.5GB".into());
    assert_eq!(names(&l), ["Pack", "tomorrow_never_dies.mkv"]);

    // >1mb<50mb: dr_no_sample.mkv (2 MB) and dr_no.mkv (10 MB).
    l.set_filter("t".into(), ">1mb<50mb".into());
    assert_eq!(names(&l), ["Pack", "dr_no.mkv", "dr_no_sample.mkv"]);

    // Combined with text + OR: `dr no +"tomorrow" >5mb` filters out the 2 MB sample too.
    l.set_filter("t".into(), "dr +\"tomorrow\" >5mb".into());
    assert_eq!(names(&l), ["Pack", "dr_no.mkv", "tomorrow_never_dies.mkv"]);

    // Live typing: incomplete numeric prefixes (`>5m`, `>10%<2`) do not flash empty results.
    l.set_filter("t".into(), ">5m".into());
    assert_eq!(names(&l).len(), 5, "incomplete >5m is ignored until unit completes");
    l.set_filter("t".into(), ">10%<2".into());
    assert_eq!(names(&l), ["Pack", "dr_no.mkv", "dr_no_sample.mkv", "tomorrow_never_dies.mkv"]);

    // `+`-prefixed numeric OR branch (`<5% +>90%`) ORs the two ranges instead of ANDing them.
    l.set_filter("t".into(), "<5% +>90%".into());
    assert_eq!(names(&l), ["Pack", "tiny.nfo", "tomorrow_never_dies.mkv"]);
}

/// Failure: clicking a folder's collapse chevron or pressing Left Arrow did nothing while a file filter
/// was active because filtered rendering forced every folder open and ignored user collapse toggles.
#[test]
fn folders_can_be_collapsed_and_expanded_while_filter_is_active() {
    let files = vec![
        file(0, "James Bond/Dr No (1962).mkv", 1_000, 0, Normal),
        file(1, "James Bond/Moonraker (1979).mkv", 1_000, 0, Normal),
        file(2, "James Bond/Tomorrow Never Dies (1997).mkv", 1_000, 0, Normal),
    ];
    let l = FileLists::new(FileListPlace::Window);
    l.expand("t".into());
    l.loaded("t".into(), Some(files), 0);

    // Filter to two films: parent folder starts expanded.
    l.set_filter("t".into(), "no +moonraker".into());
    assert_eq!(names(&l), ["James Bond", "Dr No (1962).mkv", "Moonraker (1979).mkv"]);
    let folder = node(&l, "James Bond");
    assert!(l.view("t".into(), false).unwrap().rows[0].file.is_open);

    // Clicking the folder chevron collapses it while keeping the filter active.
    l.toggle_folder("t".into(), folder);
    assert_eq!(names(&l), ["James Bond"]);
    assert!(!l.view("t".into(), false).unwrap().rows[0].file.is_open);

    // Clicking again re-expands it to the filtered matches.
    l.toggle_folder("t".into(), folder);
    assert_eq!(names(&l), ["James Bond", "Dr No (1962).mkv", "Moonraker (1979).mkv"]);
    assert!(l.view("t".into(), false).unwrap().rows[0].file.is_open);

    // Left Arrow collapses the selected folder while filtered; Right Arrow re-expands it.
    l.click("t".into(), folder, false, false);
    assert!(l.left().handled);
    assert_eq!(names(&l), ["James Bond"]);
    assert!(l.right());
    assert_eq!(names(&l), ["James Bond", "Dr No (1962).mkv", "Moonraker (1979).mkv"]);

    // Collapsing while filtered does not corrupt the pre-filter open state once the filter is cleared.
    l.toggle_folder("t".into(), folder);
    assert_eq!(names(&l), ["James Bond"]);
    l.set_filter("t".into(), String::new());
    assert_eq!(
        names(&l),
        ["James Bond", "Dr No (1962).mkv", "Moonraker (1979).mkv", "Tomorrow Never Dies (1997).mkv"]
    );
}

/// Failure: `no +moonraker +"tomorrow never dies"` failed to match all 3 movies when typed with macOS
/// smart quotes (`“`/`”`), spaces after `+`, dot/underscore scene names, or unquoted multi-word OR branches.
#[test]
fn plus_or_matches_three_movies_with_smart_quotes_spaces_and_scene_names() {
    let files = vec![
        file(0, "James.Bond/01.Dr.No.1962.1080p.mkv", 1_000, 0, Normal),
        file(1, "James.Bond/03.Goldfinger.1964.1080p.mkv", 1_000, 0, Normal),
        file(2, "James.Bond/11.Moonraker.1979.1080p.mkv", 1_000, 0, Normal),
        file(3, "James.Bond/18.Tomorrow.Never.Dies.1997.1080p.mkv", 1_000, 0, Normal),
    ];
    let l = FileLists::new(FileListPlace::Window);
    l.expand("t".into());
    l.loaded("t".into(), Some(files), 0);

    let expected = [
        "James.Bond",
        "01.Dr.No.1962.1080p.mkv",
        "11.Moonraker.1979.1080p.mkv",
        "18.Tomorrow.Never.Dies.1997.1080p.mkv",
    ];
    for query in [
        "no +moonraker +\"tomorrow never dies\"",
        "no +moonraker +\u{201C}tomorrow never dies\u{201D}",
        "no + moonraker + \"tomorrow never dies\"",
        "dr no +moonraker +tomorrow never dies",
    ] {
        l.set_filter("t".into(), query.into());
        assert_eq!(names(&l), expected, "query: {query}");
    }
}

/// Failure: "Available Only" in an active torrent's file list fails to hide files missing peers,
/// fails to show per-file availability labels, or selects hidden dead files when Select All /
/// folder checkbox is clicked.
#[test]
fn available_only_filter_hides_incomplete_files_without_peers_and_scopes_selection() {
    let mut a = file(0, "Movies/Available.mkv", 1_000, 0, Skip);
    a.availability_pct = Some(100);
    let mut b = file(1, "Movies/Partial.mkv", 1_000, 0, Skip);
    b.availability_pct = Some(42);
    let mut c = file(2, "Movies/Dead.mkv", 1_000, 0, Skip);
    c.availability_pct = Some(0);
    let mut d = file(3, "Done/LocalComplete.mkv", 1_000, 1_000, Normal);
    d.availability_pct = Some(0);

    let l = FileLists::new(FileListPlace::Window);
    l.expand("t".into());
    l.loaded("t".into(), Some(vec![a, b, c, d]), 0);
    // Show skipped files so all 4 files start visible.
    l.set_show_skipped("t".into(), true);
    l.open_all_folders("t".into());

    let v = l.view("t".into(), false).unwrap();
    let header = v.header.as_ref().unwrap();
    assert_eq!(header.available_only.as_ref().map(|b| b.title.as_str()), Some("Available Only"));
    let avail_by_name: HashMap<_, _> = v.rows.iter().map(|r| (r.file.name.as_str(), r.file.availability.as_deref())).collect();
    assert_eq!(avail_by_name.get("Available.mkv"), Some(&None));
    assert_eq!(avail_by_name.get("Partial.mkv"), Some(&Some("42% available")));
    assert_eq!(avail_by_name.get("Dead.mkv"), Some(&Some("No peers")));
    assert_eq!(avail_by_name.get("LocalComplete.mkv"), Some(&None), "locally complete file shows no missing-peers label");

    // Toggle Available Only on: only Available.mkv and LocalComplete.mkv remain.
    l.toggle_available_only("t".into());
    let v2 = l.view("t".into(), false).unwrap();
    assert_eq!(v2.header.as_ref().unwrap().available_only.as_ref().map(|b| b.title.as_str()), Some("Show Unavailable"));
    assert_eq!(names(&l), ["Done", "LocalComplete.mkv", "Movies", "Available.mkv"]);

    // Clicking Select All while Available Only is active must select only Available.mkv (not Partial/Dead).
    assert!(l.select_all("t".into(), true));
    let edits = l.take_edits("t".into()).unwrap();
    assert_eq!(edits.changes, vec![FilePriorityChange { index: 0, priority: Normal }]);

    // Refreshing with updated availability is detected as Changed.
    l.sent("t".into(), true);
    let mut a2 = file(0, "Movies/Available.mkv", 1_000, 0, Normal);
    a2.availability_pct = Some(100);
    let mut b2 = file(1, "Movies/Partial.mkv", 1_000, 0, Skip);
    b2.availability_pct = Some(100);
    let mut c2 = file(2, "Movies/Dead.mkv", 1_000, 0, Skip);
    c2.availability_pct = Some(0);
    let mut d2 = file(3, "Done/LocalComplete.mkv", 1_000, 1_000, Normal);
    d2.availability_pct = Some(0);
    assert!(l.read("t".into(), Some(vec![a2, b2, c2, d2]), 2_000));
    assert_eq!(names(&l), ["Done", "LocalComplete.mkv", "Movies", "Available.mkv", "Partial.mkv"]);
}
