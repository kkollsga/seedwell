use super::*;
use crate::types::{Category, MoveItemInfo, MoveSkipInfo};
use seedwell_state::rules::{ContentRule, Rule, SeedingGoal};

fn row(id: &str, name: &str, own_seeding: bool) -> AttrRow {
    AttrRow {
        id: id.into(),
        profile: None,
        private: false,
        category: Category::Tv,
        name: name.into(),
        goal_user: own_seeding,
        priority_user: own_seeding,
        forced_rule: None,
        path: format!("/dl/{name}"),
    }
}

fn rules() -> RuleSet {
    let mut rs = RuleSet::default();
    rs.add_rule(Rule { id: "tv".into(), name: "TV seeding".into(), when: seedwell_state::rules::Match { category: vec![seedwell_classify::Category::Tv], ..Default::default() }, ..Rule::default() }, None).unwrap();
    rs.add_content(ContentRule {
        id: "reality".into(),
        name: "Reality".into(),
        terms: vec!["below deck".into()],
        finished_dir: Some(media("Reality")),
        ..ContentRule::default()
    })
    .unwrap();
    rs
}

fn torrents_now() -> Vec<AttrRow> {
    vec![
        row("a", "Below.Deck.S11E02", false),
        row("b", "below_deck_s11e03", true),
        row("c", "BelowDeck.S11E04", false),
        row("d", "Other.Show.S01E01", true),
    ]
}

/// `/media/<rest>`, made absolute on this system.
fn media(rest: &str) -> String {
    format!("{}/media/{rest}", if cfg!(windows) { "C:" } else { "" })
}

fn item(id: &str, to: &str) -> MoveItemInfo {
    MoveItemInfo { id: id.into(), name: id.into(), bytes: 1_000_000_000, from: format!("/dl/{id}"), to: to.into(), cross_volume: false }
}

/// The engine's proposal: every torrent of the group but `c` (it is there already), and the unrelated `d`.
fn proposal() -> MoveProposalInfo {
    MoveProposalInfo {
        items: vec![item("a", &media("Reality/Below.Deck.S11E02")), item("b", &media("Reality/below_deck_s11e03")), item("d", &media("TV/Other.Show"))],
        total_bytes: 3_000_000_000,
        cross_volume: 0,
        skipped: vec![MoveSkipInfo { id: "x".into(), reason: "its files are missing".into() }],
    }
}

/// Failure: the question promised a number of moves that the run then did not queue (or moved torrents the
/// question did not name): the plan's moves are exactly what the run hands to the engine, and the report counts
/// what the engine queued.
#[test]
fn the_plan_counts_what_the_run_then_does() {
    let p = plan(&rules(), &TrackerProfiles::default(), &torrents_now(), &proposal(), "reality", "Reality");
    assert_eq!(p.move_ids, vec!["a".to_string(), "b".into()], "the group's torrents that are elsewhere; c is in place, d is not in the group");
    let at = media("Reality");
    assert!(p.text.starts_with("Moves 2 torrents ("), "{}", p.text);
    assert!(p.text.contains(&format!(") to {at};")), "the one folder they go to: {}", p.text);
    // Named by their folder (single files), the destinations are that folder too.
    let mut same = proposal();
    for i in &mut same.items {
        i.to = at.clone();
    }
    let q = plan(&rules(), &TrackerProfiles::default(), &torrents_now(), &same, "reality", "Reality");
    assert!(q.text.contains(&format!(") to {at};")), "{}", q.text);
    assert!(p.follow_goal_ids.is_empty() && p.follow_priority_ids.is_empty(), "the group sets no seeding");
    assert!(!p.nothing);
    let r = report(&p, &MoveResult { queued: p.move_ids.len() as u32, refused: Vec::new() });
    assert_eq!((r.text.as_str(), r.problem), ("Moving 2 torrents; the rows show how far.", false));
}

/// Failure: a torrent whose files are missing, or that is busy moving, was counted as moved or dropped silently: it
/// is named with the engine's reason, before the run and in its report.
#[test]
fn a_torrent_with_missing_files_or_a_busy_one_is_skipped_with_its_reason() {
    let mut pr = proposal();
    pr.skipped = vec![
        MoveSkipInfo { id: "c".into(), reason: "its files are missing".into() },
        MoveSkipInfo { id: "a".into(), reason: "already moving".into() },
        MoveSkipInfo { id: "d".into(), reason: "waiting for a choice".into() },
    ];
    pr.items.retain(|i| i.id == "b");
    let p = plan(&rules(), &TrackerProfiles::default(), &torrents_now(), &pr, "reality", "Reality");
    assert_eq!(p.move_ids, vec!["b".to_string()]);
    assert_eq!(p.skipped, vec!["Below.Deck.S11E02: already moving".to_string(), "BelowDeck.S11E04: its files are missing".into()], "d is not in the group");
    assert!(p.text.contains("Leaves 2 torrents as they are: 1 torrent: already moving (Below.Deck.S11E02); 1 torrent: its files are missing (BelowDeck.S11E04)."), "{}", p.text);
    let r = report(&p, &MoveResult { queued: 1, refused: vec!["already moving".into()] });
    assert!(r.problem, "the engine refused one");
    assert!(r.text.starts_with("Moving 1 torrent;") && r.text.contains("2 torrents: already moving (Below.Deck.S11E02)") && r.text.contains("its files are missing"), "{}", r.text);
}

/// Failure: a question listed hundreds of names (a library of torrents left alone for one reason): each reason is
/// said once, with its count and at most a few names.
#[test]
fn many_left_alone_for_one_reason_are_counted_not_listed() {
    let rows: Vec<AttrRow> = (0..40).map(|n| row(&format!("t{n}"), &format!("Below.Deck.E{n:02}"), false)).collect();
    let pr = MoveProposalInfo { items: Vec::new(), total_bytes: 0, cross_volume: 0, skipped: rows.iter().map(|r| MoveSkipInfo { id: r.id.clone(), reason: "its files are missing".into() }).collect() };
    let p = plan(&rules(), &TrackerProfiles::default(), &rows, &pr, "reality", "Reality");
    assert_eq!(p.skipped.len(), 40);
    assert!(p.text.contains("40 torrents: its files are missing (Below.Deck.E00, Below.Deck.E01, Below.Deck.E02 and 37 more)"), "{}", p.text);
    assert!(p.text.len() < 300, "{}", p.text);
}

/// Failure: running an entry moved torrents whose folder another entry decides: a seeding rule with a folder moved the
/// group's torrents, or a content type moved a torrent whose rule has a folder of its own. Each entry moves only the
/// torrents whose Finished folder it decides (SPEC §7A.4).
#[test]
fn an_entry_moves_only_the_torrents_whose_folder_it_decides() {
    let mut rs = rules();
    rs.rules[0].finished_dir = Some(media("TV"));
    rs.default.finished_dir = Some(media("Default"));
    let all = proposal();
    let p = plan(&rs, &TrackerProfiles::default(), &torrents_now(), &all, "tv", "TV seeding");
    assert_eq!(p.move_ids, vec!["d".to_string()], "the group decides a and b, the rule only d: {p:?}");
    let p = plan(&rs, &TrackerProfiles::default(), &torrents_now(), &all, "type.tv", "TV");
    assert!(p.move_ids.is_empty(), "the rule's own folder decides d, not the content type: {p:?}");
    let p = plan(&rs, &TrackerProfiles::default(), &torrents_now(), &all, "*", "Default");
    assert!(p.move_ids.is_empty(), "every torrent has a rule: {p:?}");
    // A tracker's folder decides before the Default rule's and the content type's.
    let mut profiles = TrackerProfiles::default();
    let mut tz = seedwell_state::trackers::Profile { id: "tz".into(), name: "TZ".into(), urls: vec![seedwell_state::trackers::UrlPattern::parse("tz.example").unwrap()], ..Default::default() };
    tz.location.finished_dir = Some(media("TZ"));
    profiles.add(tz).unwrap();
    rs.rules[0].finished_dir = None;
    let mut rows = torrents_now();
    rows[3].profile = Some("tz".into());
    let p = plan(&rs, &profiles, &rows, &all, "tv", "TV seeding");
    assert!(p.move_ids.is_empty(), "the tracker's folder decides d: {p:?}");
}

/// Failure: two torrents sharing their files (cross-seeding) were moved one after the other, and the second found its
/// files gone or made a suffixed copy. A torrent whose files another torrent shares is left with the reason.
#[test]
fn torrents_that_share_their_files_are_left_with_the_reason() {
    let mut rows = torrents_now();
    rows.push(AttrRow { id: "a2".into(), path: rows[0].path.clone(), ..row("a2", "Below.Deck.S11E02.REPACK", false) });
    let mut pr = proposal();
    pr.items.push(item("a2", &media("Reality/Below.Deck.S11E02")));
    let p = plan(&rules(), &TrackerProfiles::default(), &rows, &pr, "reality", "Reality");
    assert_eq!(p.move_ids, vec!["b".to_string()], "{p:?}");
    assert!(p.skipped.iter().filter(|s| s.contains("shares its files")).count() == 2, "{:?}", p.skipped);
}

/// Failure: Run on Existing dropped a value the user set by hand that the entry does not replace: a group that sets
/// only a goal took the priority back too, or a group's seeding was applied to a torrent with a rule forced by hand
/// (the group's seeding does not apply there).
#[test]
fn only_what_the_entry_sets_and_applies_is_handed_back() {
    let mut rs = rules();
    rs.content[0].goal = Some(SeedingGoal::Ratio { ratio: 2.0 });
    let mut rows = torrents_now();
    rows[0].goal_user = true;
    rows[0].priority_user = true;
    rows[2].goal_user = true;
    rows[2].forced_rule = Some("tv".into());
    let p = plan(&rs, &TrackerProfiles::default(), &rows, &proposal(), "reality", "Reality");
    assert_eq!(p.follow_goal_ids, vec!["a".to_string(), "b".into()], "c has a rule forced by hand: {p:?}");
    assert!(p.follow_priority_ids.is_empty(), "the group sets no priority");
    assert!(p.text.contains("whose goal was set by hand"), "{}", p.text);
}

/// Failure: running a seeding rule moved files (it has no folder of its own) or missed the torrents whose goal was set
/// by hand, which are the only ones a run changes (the rest follow the rule already).
#[test]
fn a_seeding_rule_hands_hand_set_seeding_back_and_moves_nothing_without_a_folder() {
    let mut rs = rules();
    rs.rules[0].goal = Some(SeedingGoal::Ratio { ratio: 2.0 });
    let p = plan(&rs, &TrackerProfiles::default(), &torrents_now(), &proposal(), "tv", "TV seeding");
    assert!(p.move_ids.is_empty(), "{p:?}");
    assert_eq!(p.follow_goal_ids, vec!["b".to_string(), "d".into()]);
    assert!(p.follow_priority_ids.is_empty(), "the rule sets no priority");
    let r = report(&p, &MoveResult { queued: 0, refused: Vec::new() });
    assert_eq!(r.text, "Seeding applied to 2 torrents.");
}

/// Failure: a run with nothing to do still asked, or an unsaved entry ran on the saved rules.
#[test]
fn nothing_to_do_and_unsaved_entries_say_so() {
    let mut pr = proposal();
    pr.items.clear();
    pr.skipped.clear();
    let p = plan(&rules(), &TrackerProfiles::default(), &torrents_now(), &pr, "reality", "Reality");
    assert!(p.nothing);
    assert_eq!(p.text, "Nothing to do: the 3 torrents it applies to already follow it.");
    let p = plan(&rules(), &TrackerProfiles::default(), &torrents_now(), &pr, "not-saved", "New");
    assert!(p.nothing && p.text.starts_with("Save it first"), "{}", p.text);
}

/// Failure: the preview's count and its list disagreed, the list was not sorted for reading, or it did not say where
/// a group's torrents get their seeding.
#[test]
fn the_preview_lists_the_matches_with_what_else_decides() {
    let rs = rules();
    let p = preview(&rs, &rs, &TrackerProfiles::default(), &torrents_now(), "reality", |_| String::new());
    assert_eq!(p.affected, 3);
    let names: Vec<&str> = p.matches.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(names, ["Below.Deck.S11E02", "below_deck_s11e03", "BelowDeck.S11E04"]);
    assert!(p.matches.iter().all(|m| m.note == "seeding from “TV seeding”"), "{:?}", p.matches);
    let p = preview(&rs, &rs, &TrackerProfiles::default(), &torrents_now(), "tv", |_| String::new());
    assert_eq!(p.affected, 4);
    assert_eq!(p.matches.iter().filter(|m| m.note == "folders from “Reality”").count(), 3);
    // A goal set by the group shows in its torrents' notes, and changes the preview's count.
    let mut after = rs.clone();
    after.content[0].goal = Some(SeedingGoal::Ratio { ratio: 2.0 });
    let p = preview(&rs, &after, &TrackerProfiles::default(), &torrents_now(), "reality", |_| "ratio 2".into());
    assert_eq!((p.changed, p.change_note.as_str()), (3, "ratio 2"));
    assert!(p.matches[0].note.starts_with("seeding from “Reality” and"), "{:?}", p.matches[0]);
    // Many matches: the list is capped.
    let many: Vec<AttrRow> = (0..80).map(|n| row(&format!("{n}"), &format!("Below.Deck.{n:03}"), false)).collect();
    let p = preview(&rs, &rs, &TrackerProfiles::default(), &many, "reality", |_| String::new());
    assert_eq!((p.affected, p.matches.len()), (80, PREVIEW_NAMES));
}

/// Failure: an entry of the tab had no count, or a torrent was counted under a content type its group took.
#[test]
fn every_entry_has_a_count() {
    let rs = rules();
    let c = counts(&rs, &TrackerProfiles::default(), &torrents_now());
    let of = |id: &str| c.iter().find(|x| x.rule_id == id).map(|x| x.count);
    assert_eq!((of("tv"), of("*"), of("reality"), of("type.tv"), of("type.movie")), (Some(4), Some(0), Some(3), Some(1), Some(0)));
    assert_eq!(c.len(), 1 + 1 + 1 + 8);
}

/// Many groups and many torrents: 10 groups of 30 names, 2000 torrents, 5 rules.
fn big() -> (RuleSet, Vec<AttrRow>) {
    let mut rs = rules();
    for r in 0..5 {
        rs.add_rule(Rule { id: format!("r{r}"), name: format!("R{r}"), ..Rule::default() }, None).unwrap();
    }
    for g in 0..10 {
        let terms = (0..30).map(|t| format!("show {g} {t}")).collect();
        rs.add_content(ContentRule { id: format!("g{g}"), name: format!("G{g}"), terms, ..ContentRule::default() }).unwrap();
    }
    let rows = (0..2000).map(|n| row(&format!("{n}"), &format!("Show.{}.{}.S01E{:02}", n % 12, n % 31, n % 20), n % 7 == 0)).collect();
    (rs, rows)
}

/// Failure: the counts and the preview, which the host calls on its UI thread when the tab shows and at every edit,
/// keyed every group's names again for each torrent and each entry (entries x torrents x names: seconds with a large
/// library). Each torrent's name is keyed once per rule set looked at, each name term once.
#[test]
fn counts_and_preview_key_each_name_and_term_once() {
    use seedwell_state::name_match::keyed_count;
    let (rs, rows) = big();
    let terms: u64 = rs.content.iter().map(|c| c.terms.len() as u64).sum();
    let start = keyed_count();
    let c = counts(&rs, &TrackerProfiles::default(), &rows);
    let keyed = keyed_count() - start;
    assert!(keyed <= rows.len() as u64 + terms, "counts keyed {keyed} strings for {} torrents and {terms} names", rows.len());
    assert_eq!(c.iter().filter(|x| x.rule_id.starts_with('g') || x.rule_id.starts_with("type.") || x.rule_id == "reality").map(|x| x.count).sum::<u32>(), 2000, "every torrent in one folder entry");
    let start = keyed_count();
    let p = preview(&rs, &rs, &TrackerProfiles::default(), &rows, "g3", |_| String::new());
    let keyed = keyed_count() - start;
    assert!(keyed <= 2 * (rows.len() as u64 + terms), "the preview keyed {keyed} strings");
    assert_eq!(p.affected, c.iter().find(|x| x.rule_id == "g3").unwrap().count);
}

/// Failure: tagging a list of rows with their groups keyed the groups' names again for each row (every library read).
#[test]
fn tagging_rows_keys_each_name_and_term_once() {
    use seedwell_state::name_match::keyed_count;
    let (rs, rows) = big();
    let terms: u64 = rs.content.iter().map(|c| c.terms.len() as u64).sum();
    let mut list: Vec<crate::types::TransferRow> = rows
        .iter()
        .map(|a| crate::types::TransferRow { name: a.name.clone(), category: Category::Tv, ..crate::row_text::tests::row(&a.id, crate::types::TransferState::Seeding) })
        .collect();
    let start = keyed_count();
    crate::content::tag_rows(&rs, &TrackerProfiles::default(), list.iter_mut());
    let keyed = keyed_count() - start;
    assert!(keyed <= rows.len() as u64 + terms, "{keyed} strings keyed");
    assert!(list.iter().any(|r| r.content.is_some()));
}

/// The promise of the Rules tab's counts and preview, worked out off the UI thread: an answer within 2 s of processor
/// time for a large library (3000 torrents, 30 groups of 30 names, 10 rules), in a debug build (about 0.3 s on this
/// Mac). Failure: the per-entry passes and the names keyed again per torrent took tens of seconds at this size (the
/// counts' entries x torrents x names), so the list's counts and the matches never came while the user looked. The
/// thread's processor time, not the wall clock: a machine busy with other work (a load average of 35 starved the test
/// to 3.7 s on 2026-12-02) does not make the work cost more.
#[test]
fn a_big_library_is_counted_and_previewed_within_two_seconds() {
    let mut rs = RuleSet::default();
    for r in 0..10 {
        rs.add_rule(Rule { id: format!("r{r}"), name: format!("R{r}"), when: seedwell_state::rules::Match { tracker: vec![format!("t{r}")], ..Default::default() }, ..Rule::default() }, None).unwrap();
    }
    for g in 0..30 {
        let terms = (0..30).map(|t| format!("series {g} number {t}")).collect();
        rs.add_content(ContentRule { id: format!("g{g}"), name: format!("G{g}"), terms, finished_dir: Some(media(&format!("G{g}"))), ..ContentRule::default() }).unwrap();
    }
    let rows: Vec<AttrRow> = (0..3000).map(|n| row(&format!("{n}"), &format!("Series.{}.Number.{}.S01E{:02}.1080p.WEB.h264-GROUP", n % 40, n % 33, n % 24), n % 5 == 0)).collect();
    let cpu = || seedwell_platform::proc::thread_cpu_time().expect("this system tells a thread's processor time");
    let t = cpu();
    let c = counts(&rs, &TrackerProfiles::default(), &rows);
    let p = preview(&rs, &rs, &TrackerProfiles::default(), &rows, "g7", |_| String::new());
    let took = cpu() - t;
    assert!(took < std::time::Duration::from_secs(2), "counts and preview took {took:?} of processor time");
    assert_eq!(p.affected, c.iter().find(|x| x.rule_id == "g7").unwrap().count);
    assert!(p.affected > 0);
}
