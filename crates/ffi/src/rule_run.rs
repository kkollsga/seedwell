//! What an entry of Settings › Rules applies to, and "Run on Existing" (SPEC §7, §7A.5): the preview the editor shows
//! ("Applies to 3 torrents", their names, what else decides for them), every entry's count, and the plan and the
//! report of running an entry on the torrents already in Seedwell. Pure functions of the rules, the trackers, the
//! torrents' facts and the engine's move proposal; the core calls (`Core::rule_preview`, `rule_counts`,
//! `rule_run_plan`, `rule_run`) read those and call these.

use seedwell_state::RuleSet;
use seedwell_state::rules::{RuleTarget, TorrentAttrs};
use seedwell_state::trackers::TrackerProfiles;

use crate::backend::AttrRow;
use crate::settings::{RulePreview, RulePreviewMatch, category_from};
use crate::settings_rules::RuleCount;
use crate::types::{MoveProposalInfo, MoveResult};

/// The most names a preview lists.
pub(crate) const PREVIEW_NAMES: usize = 50;

fn attrs<'a>(a: &'a AttrRow, profiles: &'a TrackerProfiles) -> TorrentAttrs<'a> {
    let linked = a.profile.as_deref().and_then(|p| profiles.get(p)).and_then(|p| p.rule.as_deref());
    TorrentAttrs { tracker: a.profile.as_deref(), linked_rule: linked, private: a.private, category: category_from(a.category), name: &a.name }
}

/// The name of the Seeding entry that governs `t`: a rule's name, or "Default".
fn seeding_name(rs: &RuleSet, t: &TorrentAttrs<'_>) -> String {
    rs.find(t).map_or_else(|| "Default".into(), |(r, _)| format!("“{}”", r.name))
}

/// What else decides for a torrent an entry applies to, in words ("seeding from “TL”", "folders from “Reality”").
fn note(rs: &RuleSet, target: &RuleTarget, t: &TorrentAttrs<'_>, group: Option<&seedwell_state::rules::ContentRule>) -> String {
    match target {
        RuleTarget::Content(id) => {
            let seeding = seeding_name(rs, t);
            match rs.content_group(id) {
                Some(g) if g.sets_seeding() && rs.protects(t) => format!("seeding from {seeding}; “{}” can only seed longer", g.name),
                Some(g) if g.sets_seeding() => format!("seeding from “{}” and {seeding}", g.name),
                _ => format!("seeding from {seeding}"),
            }
        }
        RuleTarget::Rule(_) | RuleTarget::Default => match group {
            Some(g) if g.sets_seeding() => format!("folders and some seeding from “{}”", g.name),
            Some(g) => format!("folders from “{}”", g.name),
            None => String::new(),
        },
        RuleTarget::Category(_) => String::new(),
    }
}

/// The preview of the entry `id` once `after` is saved (`before` is what is saved now): how many torrents it applies
/// to, the first [`PREVIEW_NAMES`] of them by name with what else decides for them, and how many would change their
/// seeding. `""` names the rule appended last (not saved yet). Each name and each term is keyed once: this runs on the
/// host's UI thread at every edit.
pub(crate) fn preview(before: &RuleSet, after: &RuleSet, profiles: &TrackerProfiles, rows: &[AttrRow], id: &str, goal_note: impl Fn(&seedwell_state::rules::SeedingGoal) -> String) -> RulePreview {
    let id = if id.is_empty() { after.rules.last().map(|r| r.id.clone()).unwrap_or_default() } else { id.to_owned() };
    let target = after.target(&id);
    let (mut affected, mut changed) = (0u32, 0u32);
    let mut change_note = String::new();
    let mut matches: Vec<RulePreviewMatch> = Vec::new();
    let (before_groups, after_groups) = (before.content_index(), after.content_index());
    for a in rows {
        let t = attrs(a, profiles);
        let (bg, ag) = (before_groups.group_for(&t), after_groups.group_for(&t));
        if let Some(target) = &target
            && after.governs_in(target, &t, ag)
        {
            affected += 1;
            matches.push(RulePreviewMatch { name: a.name.clone(), note: note(after, target, &t, ag) });
        }
        let (b, n) = (before.resolve_full_in(&t, None, None, bg), after.resolve_full_in(&t, None, None, ag));
        if b.goal != n.goal || b.priority != n.priority || b.up_limit != n.up_limit || b.min_seed_time != n.min_seed_time || b.idle != n.idle {
            changed += 1;
            if change_note.is_empty() && b.goal != n.goal {
                change_note = goal_note(&n.goal);
            }
        }
    }
    matches.sort_by_key(|x| x.name.to_lowercase());
    matches.truncate(PREVIEW_NAMES);
    RulePreview { affected, changed, change_note, matches }
}

/// The ids of every entry of the Rules tab: the rules, the Default rule (`*`), the content groups and the content
/// types (`type.tv`).
pub(crate) fn entry_ids(rs: &RuleSet) -> Vec<String> {
    let mut out: Vec<String> = rs.rules.iter().map(|r| r.id.clone()).collect();
    out.push("*".into());
    out.extend(rs.content.iter().map(|c| c.id.clone()));
    out.extend(seedwell_classify::Category::ALL.iter().map(|c| format!("type.{}", c.as_str())));
    out
}

/// How many torrents each entry applies to: one pass over the torrents (each torrent's seeding rule and content group
/// found once), not one per entry. It runs on the host's UI thread when the tab shows and after each save.
pub(crate) fn counts(rs: &RuleSet, profiles: &TrackerProfiles, rows: &[AttrRow]) -> Vec<RuleCount> {
    use std::collections::HashMap;
    let groups = rs.content_index();
    let mut n: HashMap<String, u32> = HashMap::new();
    for a in rows {
        let t = attrs(a, profiles);
        let rule = rs.find(&t).map_or_else(|| "*".to_owned(), |(r, _)| r.id.clone());
        *n.entry(rule).or_default() += 1;
        let folder = match groups.group_for(&t) {
            Some(g) => g.id.clone(),
            None => format!("type.{}", t.category.as_str()),
        };
        *n.entry(folder).or_default() += 1;
    }
    entry_ids(rs).into_iter().map(|id| RuleCount { count: n.get(&id).copied().unwrap_or(0), rule_id: id }).collect()
}

/// What "Run on Existing" would do for one entry, for the question before it runs (SPEC §7A.5).
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct RuleRunPlan {
    pub rule_id: String,
    /// The question: "Run “Reality” on existing torrents?"
    pub title: String,
    /// "Moves 12 torrents (34 GB) to /Volumes/Media/Reality. Applies its seeding to 3 set by hand. Skips 1: …"
    pub text: String,
    /// The torrents to move to where the rules now put them.
    pub move_ids: Vec<String>,
    /// The torrents whose goal set by hand goes back to the rules (the entry sets the goal that then applies to them).
    pub follow_goal_ids: Vec<String>,
    /// The torrents whose priority set by hand goes back to the rules.
    pub follow_priority_ids: Vec<String>,
    /// "Name: why", for the torrents it leaves alone.
    pub skipped: Vec<String>,
    /// Nothing to do: no question, `text` says why.
    pub nothing: bool,
    /// The button that runs it ("Run").
    pub run_title: String,
}

/// What running a plan did.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct RuleRunReport {
    pub text: String,
    /// Something could not be done (drawn in the error colour).
    pub problem: bool,
}

fn run_torrent(a: &AttrRow) -> seedwell_control::rule_run::RunTorrent {
    seedwell_control::rule_run::RunTorrent {
        id: a.id.clone(),
        name: a.name.clone(),
        profile: a.profile.clone(),
        private: a.private,
        category: category_from(a.category),
        goal_user: a.goal_user,
        priority_user: a.priority_user,
        forced_rule: a.forced_rule.clone(),
        path: a.path.clone(),
    }
}

/// The plan of running the saved entry `id` (`title` is its name as the list shows it) on the torrents it applies to
/// (`seedwell_control::rule_run::plan`, which agents' `rules_run` uses too).
pub(crate) fn plan(rs: &RuleSet, profiles: &TrackerProfiles, rows: &[AttrRow], proposal: &MoveProposalInfo, id: &str, title: &str) -> RuleRunPlan {
    let all: Vec<_> = rows.iter().map(run_torrent).collect();
    let moves: Vec<_> = proposal.items.iter().map(|i| seedwell_control::rule_run::RunMove { id: i.id.clone(), bytes: i.bytes, to: i.to.clone() }).collect();
    let skipped: Vec<(String, String)> = proposal.skipped.iter().map(|s| (s.id.clone(), s.reason.clone())).collect();
    let p = seedwell_control::rule_run::plan(rs, profiles, &all, &moves, &skipped, id, title);
    RuleRunPlan {
        rule_id: p.rule_id,
        title: p.title,
        text: p.text,
        move_ids: p.move_ids,
        follow_goal_ids: p.follow_goal_ids,
        follow_priority_ids: p.follow_priority_ids,
        skipped: p.skipped,
        nothing: p.nothing,
        run_title: p.run_title,
    }
}

/// The report of a run: what was queued and done, and what was not, with the reasons.
pub(crate) fn report(plan: &RuleRunPlan, moved: &MoveResult) -> RuleRunReport {
    let p = seedwell_control::rule_run::RunPlan {
        rule_id: plan.rule_id.clone(),
        follow_goal_ids: plan.follow_goal_ids.clone(),
        follow_priority_ids: plan.follow_priority_ids.clone(),
        skipped: plan.skipped.clone(),
        ..Default::default()
    };
    // The app's move result names no torrent, only why: counted under its reason.
    let refused: Vec<(String, String)> = moved.refused.iter().map(|why| (String::new(), why.clone())).collect();
    let (text, problem) = seedwell_control::rule_run::report(&p, moved.queued as usize, &refused);
    // (A torrent the plan left alone is named, not an error: the question said so before the run.)
    RuleRunReport { text, problem }
}

#[cfg(test)]
#[path = "rule_run_tests.rs"]
mod tests;
