//! Run on Existing (SPEC §7.6): one entry of the rules (a seeding rule, the Default rule, a content group, a content
//! type) applied to the torrents already here. The plan in words before it runs, and the report after: the app's
//! Settings › Rules and the agents' `rules_run` (`seedwell rules run`) both use these, so they say and do the same.
//!
//! Pure functions of the rules, the trackers, the torrents' facts and the engine's move proposal. An entry moves only
//! the torrents whose Finished folder it is what decides (a group's folder, a rule's own, the Default rule's, a content
//! type's: SPEC §7A.4), and hands back only the hand-set values its own settings replace.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use seedwell_classify::Category;
use seedwell_state::RuleSet;
use seedwell_state::rules::{ContentRule, Rule, RuleTarget, TorrentAttrs};
use seedwell_state::trackers::TrackerProfiles;

/// A torrent as Run on Existing looks at it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunTorrent {
    /// Its id (hex).
    pub id: String,
    /// Its name (content groups match it).
    pub name: String,
    /// Its tracker profile (favorite) id.
    pub profile: Option<String>,
    /// BEP 27 private.
    pub private: bool,
    /// Its detected or chosen category.
    pub category: Category,
    /// Its goal was set by hand.
    pub goal_user: bool,
    /// Its priority was set by hand.
    pub priority_user: bool,
    /// A rule forced on it by hand.
    pub forced_rule: Option<String>,
    /// Where its files are now (its file or folder); empty when not known.
    pub path: String,
}

/// A move the engine's proposal holds (where the rules now put a torrent that sits elsewhere).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunMove {
    /// The torrent's id (hex).
    pub id: String,
    /// Its bytes.
    pub bytes: u64,
    /// Where it would go (the torrent's file or folder there).
    pub to: String,
}

/// What running would do: the question's words and the exact work.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct RunPlan {
    /// The entry's id.
    pub rule_id: String,
    /// "Run “Reality” on existing torrents?"
    pub title: String,
    /// "Moves 12 torrents (34 GB) to /Volumes/Media/Reality; seeding goes on meanwhile. …"
    pub text: String,
    /// The torrents to move to where the rules now put them.
    pub move_ids: Vec<String>,
    /// The torrents whose goal set by hand goes back to the rules (the entry sets the goal that then applies).
    pub follow_goal_ids: Vec<String>,
    /// The torrents whose priority set by hand goes back to the rules.
    pub follow_priority_ids: Vec<String>,
    /// "Name: why", for the torrents it leaves alone.
    pub skipped: Vec<String>,
    /// Nothing to do: no question; `text` says why.
    pub nothing: bool,
    /// The button that runs it.
    pub run_title: String,
}

/// The facts of `t` as the rules look at them.
pub fn attrs<'a>(t: &'a RunTorrent, profiles: &'a TrackerProfiles) -> TorrentAttrs<'a> {
    let linked = t.profile.as_deref().and_then(|p| profiles.get(p)).and_then(|p| p.rule.as_deref());
    TorrentAttrs { tracker: t.profile.as_deref(), linked_rule: linked, private: t.private, category: t.category, name: &t.name }
}

/// The name of the entry `id` as the Rules tab shows it: a rule's or a group's name, "Default", a content type's label.
pub fn entry_title(rs: &RuleSet, id: &str, type_label: impl Fn(Category) -> String) -> String {
    match rs.target(id) {
        Some(RuleTarget::Rule(id)) => rs.get(&id).map_or(id, |r| r.name.clone()),
        Some(RuleTarget::Content(id)) => rs.content_group(&id).map_or(id, |r| r.name.clone()),
        Some(RuleTarget::Default) => "Default".into(),
        Some(RuleTarget::Category(c)) => type_label(c),
        None => id.into(),
    }
}

/// "Movie", "TV", "App": a content type as the Rules tab names it (the app's `category_label` says the same).
pub fn type_label(c: Category) -> String {
    match c {
        Category::Movie => "Movie",
        Category::Tv => "TV",
        Category::Music => "Music",
        Category::Audiobook => "Audiobook",
        Category::Book => "Book",
        Category::Software => "App",
        Category::Game => "Game",
        Category::Other => "Other",
    }
    .into()
}

fn torrents(n: usize) -> String {
    if n == 1 { "1 torrent".into() } else { format!("{n} torrents") }
}

/// The folder a list of destinations shares, when there is one. The engine names a single file's destination by its
/// folder and a torrent folder's by the folder itself, so the same place, or the one folder they are all in, is it.
fn common_parent(paths: &[&str]) -> Option<String> {
    let first = *paths.first()?;
    if paths.iter().all(|p| *p == first) {
        return Some(first.to_owned());
    }
    let parent = Path::new(first).parent()?;
    paths.iter().all(|p| Path::new(p).parent() == Some(parent)).then(|| parent.display().to_string())
}

/// The most names a reason lists in a question or a report; the rest are counted.
pub const NAMES_PER_REASON: usize = 3;

/// "3 torrents: placed by hand… (A, B, C); 12 torrents: its files are missing (D, E, F and 9 more)": `(name, why)`
/// grouped by reason, each with its count and a few names, so a question stays short however many torrents it names.
pub fn grouped(items: &[(String, String)]) -> String {
    let mut by: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (name, why) in items {
        by.entry(why.as_str()).or_default().push(name.as_str());
    }
    by.into_iter()
        .map(|(why, names)| {
            // A refusal may come without a name (the app's move result): counted, not named.
            let named: Vec<&str> = names.iter().copied().filter(|n| !n.is_empty()).collect();
            let shown = named.iter().take(NAMES_PER_REASON).copied().collect::<Vec<_>>().join(", ");
            let more = named.len().saturating_sub(NAMES_PER_REASON);
            let list = match (named.is_empty(), more) {
                (true, _) => String::new(),
                (false, 0) => format!(" ({shown})"),
                (false, more) => format!(" ({shown} and {more} more)"),
            };
            format!("{}: {why}{list}", torrents(names.len()))
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// The rule that governs `t`'s seeding: the one forced on it by hand, else the one that matched (`None`: Default).
fn rule_of<'a>(rs: &'a RuleSet, t: &RunTorrent, a: &TorrentAttrs<'_>) -> Option<&'a Rule> {
    match t.forced_rule.as_deref().and_then(|id| rs.get(id)) {
        Some(r) => Some(r),
        None => rs.find(a).map(|(r, _)| r),
    }
}

/// The entry whose folder is `t`'s Finished folder (SPEC §7A.4: the group's, the rule's own, a tracker's, the Default
/// rule's, the content type's); `None`: a tracker's folder decides (no entry of the Rules tab).
fn folder_entry(rs: &RuleSet, profiles: &TrackerProfiles, t: &RunTorrent, category: Category, group: Option<&ContentRule>, rule: Option<&Rule>) -> Option<RuleTarget> {
    if let Some(g) = group.filter(|g| g.finished_dir.is_some()) {
        return Some(RuleTarget::Content(g.id.clone()));
    }
    if let Some(r) = rule.filter(|r| r.finished_dir.is_some()) {
        return Some(RuleTarget::Rule(r.id.clone()));
    }
    let tracker = t.profile.as_deref().and_then(|p| profiles.get(p)).and_then(|p| p.location_for(Some(category)).1);
    if tracker.is_some() {
        return None;
    }
    if rs.default.finished_dir.is_some() {
        return Some(RuleTarget::Default);
    }
    Some(RuleTarget::Category(category))
}

/// Why a torrent sharing its files with another is left where it is.
pub const SHARED_FILES: &str = "it shares its files with another torrent, which would lose them; move them together with Move to…";

/// The plan of running the saved entry `id` (`title`: its name) on the torrents it governs:
/// - the moves: of the engine's proposal (`moves`, and `skipped` with the engine's reasons), those of torrents whose
///   Finished folder this entry decides, except a torrent sharing its files with another (cross-seeding: moving one
///   would take the files from under the other);
/// - the hand-backs: a goal or a priority set by hand, where this entry sets that field and it then applies.
pub fn plan(rs: &RuleSet, profiles: &TrackerProfiles, all: &[RunTorrent], moves: &[RunMove], skipped: &[(String, String)], id: &str, title: &str) -> RunPlan {
    let mut out = RunPlan { rule_id: id.into(), title: format!("Run “{title}” on existing torrents?"), nothing: true, run_title: "Run".into(), ..RunPlan::default() };
    let Some(target) = rs.target(id) else {
        out.text = "Save it first: Run on Existing applies what is saved.".into();
        return out;
    };
    let groups = rs.content_index();
    let mut shared: HashMap<&str, usize> = HashMap::new();
    for t in all.iter().filter(|t| !t.path.is_empty()) {
        *shared.entry(t.path.as_str()).or_default() += 1;
    }
    let proposed: HashSet<&str> = moves.iter().map(|m| m.id.as_str()).collect();
    let mut governed = 0usize;
    let mut placed: HashSet<&str> = HashSet::new();
    let mut leave: Vec<(String, String)> = Vec::new();
    for t in all {
        let a = attrs(t, profiles);
        let group = groups.group_for(&a);
        let rule = rule_of(rs, t, &a);
        let governs = match &target {
            RuleTarget::Rule(id) => rule.is_some_and(|r| &r.id == id),
            RuleTarget::Default => rule.is_none(),
            RuleTarget::Content(id) => group.is_some_and(|g| &g.id == id),
            RuleTarget::Category(c) => a.category == *c && group.is_none(),
        };
        if !governs {
            continue;
        }
        governed += 1;
        if folder_entry(rs, profiles, t, a.category, group, rule).as_ref() == Some(&target) {
            if shared.get(t.path.as_str()).is_some_and(|n| *n > 1) {
                if proposed.contains(t.id.as_str()) {
                    leave.push((t.name.clone(), SHARED_FILES.into()));
                }
            } else {
                placed.insert(t.id.as_str());
                if let Some((_, why)) = skipped.iter().find(|(sid, _)| sid == &t.id) {
                    leave.push((t.name.clone(), why.clone()));
                }
            }
        }
        // The seeding fields this entry sets and that then apply to `t`: a group's field applies unless a rule was
        // forced by hand; a rule's unless a group overrides that field freely (a public torrent, no tracker rule).
        let free_group = group.filter(|_| t.forced_rule.is_none() && !rs.protects(&a));
        let (goal, priority) = match &target {
            RuleTarget::Rule(_) | RuleTarget::Default => {
                let sets_goal = rule.is_none_or(|r| r.goal.is_some());
                let sets_priority = rule.is_none_or(|r| r.priority.is_some());
                (sets_goal && !free_group.is_some_and(|g| g.goal.is_some()), sets_priority && !free_group.is_some_and(|g| g.priority.is_some()))
            }
            RuleTarget::Content(_) => {
                let g = group.filter(|_| t.forced_rule.is_none());
                (g.is_some_and(|g| g.goal.is_some()), g.is_some_and(|g| g.priority.is_some()))
            }
            RuleTarget::Category(_) => (false, false),
        };
        if goal && t.goal_user {
            out.follow_goal_ids.push(t.id.clone());
        }
        if priority && t.priority_user {
            out.follow_priority_ids.push(t.id.clone());
        }
    }
    let items: Vec<&RunMove> = moves.iter().filter(|m| placed.contains(m.id.as_str())).collect();
    let mut parts = Vec::new();
    if !items.is_empty() {
        let bytes: u64 = items.iter().map(|m| m.bytes).sum();
        let tos: Vec<&str> = items.iter().map(|m| m.to.as_str()).collect();
        let place = common_parent(&tos).map_or_else(|| "where it puts them".to_owned(), |p| format!("to {p}"));
        parts.push(format!("Moves {} ({}) {place}; seeding goes on meanwhile.", torrents(items.len()), crate::display::bytes(bytes)));
        out.move_ids = items.iter().map(|m| m.id.clone()).collect();
    }
    let follow: HashSet<&str> = out.follow_goal_ids.iter().chain(&out.follow_priority_ids).map(String::as_str).collect();
    if !follow.is_empty() {
        let what = match (out.follow_goal_ids.is_empty(), out.follow_priority_ids.is_empty()) {
            (false, false) => "goal or priority",
            (false, true) => "goal",
            _ => "priority",
        };
        parts.push(format!("Applies its seeding to {} whose {what} was set by hand.", torrents(follow.len())));
    }
    leave.sort();
    out.skipped = leave.iter().map(|(n, w)| format!("{n}: {w}")).collect();
    if !leave.is_empty() {
        parts.push(format!("Leaves {} as {}: {}.", torrents(leave.len()), if leave.len() == 1 { "it is" } else { "they are" }, grouped(&leave)));
    }
    out.nothing = out.move_ids.is_empty() && follow.is_empty();
    if out.nothing && leave.is_empty() {
        parts.push(match governed {
            0 => "It applies to no torrent now.".into(),
            n => format!("Nothing to do: the {} it applies to already follow it.", torrents(n)),
        });
    }
    out.text = parts.join(" ");
    out
}

/// The report of a run: what was queued and done, and what was not (the engine's refusals, then the plan's skipped
/// torrents), with the reasons, grouped. `.1`: the engine refused something the plan meant to do (the skipped torrents
/// were named in the question already, and some are the user's own choice, such as a folder chosen at add).
pub fn report(plan: &RunPlan, queued: usize, refused: &[(String, String)]) -> (String, bool) {
    let mut parts = Vec::new();
    if queued > 0 {
        parts.push(format!("Moving {}; the rows show how far.", torrents(queued)));
    }
    let follow: HashSet<&str> = plan.follow_goal_ids.iter().chain(&plan.follow_priority_ids).map(String::as_str).collect();
    if !follow.is_empty() {
        parts.push(format!("Seeding applied to {}.", torrents(follow.len())));
    }
    let mut not: Vec<(String, String)> = refused.to_vec();
    not.extend(plan.skipped.iter().map(|s| match s.split_once(": ") {
        Some((n, w)) => (n.to_owned(), w.to_owned()),
        None => (s.clone(), String::new()),
    }));
    if !not.is_empty() {
        parts.push(format!("Not moved: {}.", grouped(&not)));
    }
    if parts.is_empty() {
        parts.push("Nothing to do.".into());
    }
    (parts.join(" "), !refused.is_empty())
}
