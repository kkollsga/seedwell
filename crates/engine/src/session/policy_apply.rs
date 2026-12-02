//! Applying rules and tracker profiles to torrents that are already in the table, re-matching
//! profiles after `trackers.toml` changed, and the work that follows completion
//! (releasing reserved paths).

use std::sync::Arc;

use seedwell_classify::Category;
use seedwell_metainfo::{Magnet, Metainfo};

use super::cold::*;
use super::{Session, SessionMsg};
use crate::api::*;
use crate::organize;
use crate::policy::{self, PolicyData, ProfileMatch};
use crate::torrent::{TorrentCmd, TorrentMsg};

/// Whether the tracker of a private torrent allows peer exchange (`trackers.toml`): its
/// favorite's `allow_pex`, else the automatic tracker's entry (by the primary host's domain, or
/// "Other private" when there is none).
fn tracker_allows_pex(pol: &PolicyData, ids: &crate::policy::IdTable, hosts: &[Box<str>], c: &ColdTorrent) -> bool {
    let profile = ColdTorrent::opt(c.tracker_profile).and_then(|i| ids.get(i));
    let domain = hosts.get(usize::from(c.host)).filter(|h| !h.is_empty()).map(|h| seedwell_state::trackers::registrable_domain(h));
    pol.profiles.allows_pex(profile, domain.as_deref())
}

impl Session {
    /// The tracker half of the PEX rule for `c` under the policy now in force.
    pub(crate) fn tracker_pex_of(&self, c: &ColdTorrent) -> bool {
        self.sh.policy().is_some_and(|pol| tracker_allows_pex(&pol, &self.ids, &self.hosts, c))
    }

    /// Recompute the rule-derived fields of one torrent. Returns true if anything changed.
    pub(crate) fn apply_policy_to(&mut self, id: TorrentId, pol: &PolicyData) -> bool {
        self.apply_policy_to_in(id, pol, None)
    }

    /// [`Self::apply_policy_to`] with the rules' content groups keyed once (`groups`), for a pass over every torrent.
    pub(crate) fn apply_policy_to_in(&mut self, id: TorrentId, pol: &PolicyData, groups: Option<&seedwell_state::rules::ContentIndex<'_>>) -> bool {
        let Some(e) = self.table.get_mut(&id) else { return false };
        let c = &mut e.cold;
        let profile = ColdTorrent::opt(c.tracker_profile)
            .and_then(|i| self.ids.get(i))
            .filter(|p| pol.profiles.get(p).is_some());
        let m = ProfileMatch {
            profile: profile.map(str::to_owned),
            linked_rule: profile.and_then(|p| pol.profiles.get(p)).and_then(|p| p.rule.clone()),
        };
        let forced = ColdTorrent::opt(c.rule).and_then(|i| self.ids.get(i));
        let r = policy::resolve_in(&pol.rules, &m, policy::Facts { forced, private: c.private(), category: c.category().unwrap_or(Category::Other), name: &c.name }, pol.private_min_seed, pol.idle, groups);
        let mut changed = false;
        if !c.has2(G_PRIO_USER) && c.priority != r.priority.to_u8() {
            c.priority = r.priority.to_u8();
            if let Some(l) = &e.live {
                let _ = l.tx.try_send(TorrentMsg::Cmd(TorrentCmd::SetPriority(r.priority)));
            }
            changed = true;
        }
        // A user-chosen goal keeps its kind; the hit-and-run floor and the action at goal always
        // come from the rule.
        let goal = if c.has2(G_GOAL_USER) {
            SeedGoal { min_seed_secs: r.goal.min_seed_secs, at_goal: r.goal.at_goal, idle_mb: r.goal.idle_mb, idle_hours: r.goal.idle_hours, ..c.seed_goal }
        } else {
            r.goal
        };
        if goal != c.seed_goal {
            c.seed_goal = goal;
            changed = true;
        }
        let before = c.up_limit_kib;
        c.set_up_limit(r.up_limit);
        if c.up_limit_kib != before {
            if let Some(l) = &e.live {
                let _ = l.tx.try_send(TorrentMsg::Cmd(TorrentCmd::SetUpLimit(c.up_limit())));
            }
            changed = true;
        }
        // The tracker's peer exchange setting (private torrents; public ones ignore it).
        if c.private()
            && let Some(l) = &e.live
        {
            let _ = l.tx.try_send(TorrentMsg::Cmd(TorrentCmd::SetTrackerPex(tracker_allows_pex(pol, &self.ids, &self.hosts, c))));
        }
        // The tracker's shared caps: a live torrent joins, changes or leaves its group.
        if let Some(l) = &e.live {
            let group = profile.and_then(|p| self.sh.groups.get(p));
            let _ = l.tx.try_send(TorrentMsg::Cmd(TorrentCmd::SetGroup(group)));
        }
        changed
    }

    /// Install new rules and profiles; every torrent is re-evaluated (SPEC 7.1: "re-evaluated
    /// live when edited").
    pub(crate) fn set_policy(&mut self, pol: Option<Arc<PolicyData>>) {
        // The handle already published `pol` for adds that follow; this is the re-evaluation.
        let old = std::mem::replace(&mut self.applied_policy, pol.clone());
        // Bytes counted so far belong to the profiles that were in force.
        self.final_stats();
        self.sh.set_policy(pol.clone());
        let Some(pol) = pol else { return };
        let ids: Vec<TorrentId> = self.table.keys().copied().collect();
        let groups = pol.rules.content_index();
        for id in ids {
            if self.apply_policy_to_in(id, &pol, Some(&groups)) {
                self.mark_record(id);
            }
        }
        // A torrent stopped at its goal whose rule now seeds forever shares again, through the start queue
        // (`stopped_at_a_goal_gone`; at launch, `load` does the same).
        let unmet: Vec<TorrentId> = self.table.iter().filter(|(_, e)| stopped_at_a_goal_gone(&e.cold)).map(|(id, _)| *id).collect();
        for id in unmet {
            self.set_want_inner(id, Want::Active, false, true);
        }
        self.replan();
        self.goal_check();
        // Only a change of ids or addresses can move a torrent between trackers; a renamed, recoloured
        // or re-capped favorite keeps every torrent where it is.
        if old.as_deref().is_none_or(|o| !same_matching(&o.profiles, &pol.profiles)) {
            self.rematch_profiles(pol.clone());
        }
        // A tracker's folders changed: torrents may now sit elsewhere than they belong (SPEC 7A.5).
        if old.as_deref().is_some_and(|o| !same_locations(&o.profiles, &pol.profiles)) {
            self.announce_location_changes();
        }
    }

    /// Match every torrent's announce URLs against the new profiles, off the actor.
    fn rematch_profiles(&mut self, pol: Arc<PolicyData>) {
        let jobs: Vec<(TorrentId, bool, Option<String>)> = self
            .table
            .iter()
            .map(|(id, e)| (*id, e.cold.has_metadata(), e.cold.magnet.as_deref().map(str::to_owned)))
            .collect();
        let store = self.sh.store.clone();
        let sh = self.sh.clone();
        tokio::task::spawn_blocking(move || {
            let mut out = Vec::with_capacity(jobs.len());
            for (id, has_meta, magnet) in jobs {
                let urls: Vec<String> = if has_meta {
                    match store.load_torrent_file(&id).ok().flatten().and_then(|b| Metainfo::from_bytes(&b).ok()) {
                        Some(mi) => mi.announce_tiers.iter().flat_map(|t| t.iter().map(|u| u.to_string())).collect(),
                        None => continue,
                    }
                } else {
                    magnet.and_then(|m| Magnet::parse(&m).ok()).map(|m| m.trackers).unwrap_or_default()
                };
                out.push((id, policy::match_profile(&pol.profiles, urls.iter().map(String::as_str))));
            }
            let _ = sh.session.blocking_send(SessionMsg::Rematched(out));
        });
    }

    pub(super) fn on_rematched(&mut self, v: Vec<(TorrentId, ProfileMatch)>) {
        let Some(pol) = self.sh.policy() else { return };
        self.final_stats();
        let groups = pol.rules.content_index();
        for (id, m) in v {
            let want = m.profile.as_deref().and_then(|p| self.ids.intern(p)).unwrap_or(NONE_U32);
            let Some(e) = self.table.get_mut(&id) else { continue };
            let mut changed = false;
            if e.cold.tracker_profile != want {
                e.cold.tracker_profile = want;
                changed = true;
            }
            changed |= self.apply_policy_to_in(id, &pol, Some(&groups));
            if changed {
                self.mark_record(id);
            }
        }
        self.replan();
        self.goal_check();
    }

    pub(super) fn set_category(&mut self, ids: Vec<TorrentId>, cat: Option<Category>) {
        let pol = self.sh.policy();
        let mut relocate = Vec::new();
        let mut retitle = Vec::new();
        for id in ids {
            if self.directs.contains_key(&id) {
                self.direct_set_category(id, cat);
                continue;
            }
            let Some(e) = self.table.get_mut(&id) else { continue };
            let changed = e.cold.category() != cat;
            // A new category means a new place (SPEC 7A.2: "this re-applies placement and rule"),
            // unless the user chose where this torrent lives.
            if changed && !e.cold.has2(G_PINNED) && e.cold.has_metadata() && !e.cold.awaiting() {
                relocate.push(id);
            }
            e.cold.set_category(cat);
            if changed && e.cold.has_metadata() {
                retitle.push((id, cat));
            }
            // `None` hands the choice back to detection (applied again on the next re-add).
            e.cold.set2(G_CAT_USER, cat.is_some());
            if let Some(p) = &pol {
                self.apply_policy_to(id, p);
            }
            self.mark_record(id);
        }
        self.retitle(retitle);
        self.replan();
        self.goal_check();
        if !relocate.is_empty() {
            self.queue_moves(relocate, crate::moveplan::MoveTarget::Config);
        }
    }

    pub(super) fn set_rule(&mut self, ids: Vec<TorrentId>, rule: Option<String>) {
        let pol = self.sh.policy();
        let rid = rule.as_deref().and_then(|r| self.ids.intern(r)).unwrap_or(NONE_U32);
        for id in ids {
            let Some(e) = self.table.get_mut(&id) else { continue };
            e.cold.rule = rid;
            if let Some(p) = &pol {
                self.apply_policy_to(id, p);
            }
            self.mark_record(id);
        }
        self.replan();
        self.goal_check();
    }

    // ---- placement follow-up -----------------------------------------------------------------

    /// Forget the library paths reserved for `id`: its files are in place now (or it is gone).
    pub(crate) fn release_reservations(&mut self, id: TorrentId) {
        if self.table.get(&id).is_some_and(|e| e.cold.has2(G_PLACED))
            && let Ok(Some(p)) = self.sh.store.load_placement(&id) {
                organize::release(&self.sh.reserved, &p);
            }
    }
}

/// Stopped at its seeding goal while its rule now has none: it seeds forever, so it shares again (the default became
/// "seed forever", the user's decision of 2026-11-11). A goal that was only raised leaves it stopped, as a changed
/// private floor does (SPEC 7.2): resuming that one is the user's.
pub(crate) fn stopped_at_a_goal_gone(c: &ColdTorrent) -> bool {
    c.want == Want::GoalReached && !c.seed_goal.is_set()
}

/// The profiles match the same torrents: same ids in the same order with the same addresses.
fn same_matching(a: &seedwell_state::TrackerProfiles, b: &seedwell_state::TrackerProfiles) -> bool {
    a.profiles.len() == b.profiles.len() && a.profiles.iter().zip(&b.profiles).all(|(x, y)| x.id == y.id && x.urls == y.urls)
}

/// Every profile sets the same folders as before (a profile that is new or gone counts as a change
/// only when it sets folders).
fn same_locations(a: &seedwell_state::TrackerProfiles, b: &seedwell_state::TrackerProfiles) -> bool {
    let key = |t: &seedwell_state::TrackerProfiles| -> Vec<(String, seedwell_state::config::LocationOverride, seedwell_state::config::CategoryLocations)> {
        t.profiles
            .iter()
            .filter(|p| !p.location.is_empty() || !p.categories.is_empty())
            .map(|p| (p.id.clone(), p.location.clone(), p.categories.clone()))
            .collect()
    };
    key(a) == key(b)
}
