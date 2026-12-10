//! Command handlers and the lifecycle of torrents (start, stop, queue, remove).

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use tokio::sync::oneshot;
use seedwell_metainfo::Metainfo;
use seedwell_wire::Handshake;

use super::cold::*;
use super::pending::PendingAct;
use super::{After, Cmd, Live, RemoveWait, Session, SessionMsg};
use crate::api::*;
use crate::persist::{Placement, StatDelta};
use crate::queue::{QueueItem, plan};
use crate::tier::Tier;
use crate::torrent::{self, LiveStats, TorrentCmd, TorrentInit, TorrentMsg};
use crate::tracker_driver::TrackerCmd;
use crate::util::{hex, unix_secs};

impl Session {
    pub(super) fn on_cmd(&mut self, c: Cmd) {
        match c {
            Cmd::AddPrepared { p, opts, origin, reply } => {
                let r = if self.shutting_down { Err(EngineError::ShuttingDown) } else { self.add_prepared(*p, *opts, origin) };
                let _ = reply.send(r);
            }
            Cmd::AddMagnet { uri, opts, reply } => {
                let r = if self.shutting_down { Err(EngineError::ShuttingDown) } else { self.add_magnet(&uri, *opts) };
                let _ = reply.send(r);
            }
            Cmd::Exists(id, reply) => {
                let _ = reply.send(self.table.get(&id).map(|e| e.cold.name.to_string()));
            }
            Cmd::AddDownload { url, opts, reply } => {
                let _ = reply.send(self.add_download(url, *opts));
            }
            Cmd::SetDownloadLimit(id, l) => self.set_download_limit(id, l),
            Cmd::ForgetFinished(ids) => self.forget_finished(ids),
            Cmd::SetPolicy(p) => self.set_policy(p),
            Cmd::Pause(ids) => {
                for id in ids {
                    self.user_pause(id);
                }
            }
            Cmd::PauseByApp(ids) => {
                for id in ids {
                    self.app_pause(id);
                }
            }
            Cmd::ResumeByApp(ids) => self.resume_by_app(&ids),
            Cmd::Resume(ids) => {
                for id in ids {
                    self.user_resume(id);
                }
            }
            Cmd::Remove { ids, delete_files, reply } => {
                // The reply comes when every torrent is stopped and (if asked) its files are gone.
                let w = RemoveWait::new(ids.len(), reply);
                for id in ids {
                    self.remove_waiting(id, delete_files, Some(w.clone()));
                }
            }
            Cmd::Recheck(ids) => {
                for id in ids {
                    self.recheck(id);
                }
            }
            Cmd::MoveToTop(ids) => {
                for id in ids.into_iter().rev() {
                    self.move_to_top(id);
                }
                self.replan();
            }
            Cmd::SetPriority(ids, p) => {
                for id in ids {
                    if let Some(e) = self.table.get_mut(&id) {
                        e.cold.priority = p.to_u8();
                        e.cold.set2(G_PRIO_USER, true);
                        if let Some(l) = &e.live {
                            let _ = l.tx.try_send(TorrentMsg::Cmd(TorrentCmd::SetPriority(p)));
                        }
                        self.mark_record(id);
                    }
                }
                self.replan();
            }
            Cmd::SetFilePriorities(id, p, on_disk, reply) => {
                let r = self.set_file_priorities_on(id, p, on_disk);
                if r.is_ok() {
                    self.apply_edge_policy(id);
                }
                let _ = reply.send(r);
            }
            Cmd::ClearSkippedFiles(id, reply) => self.clear_skipped_files(id, reply),
            Cmd::SetSeedGoal(ids, g) => {
                for id in ids {
                    if let Some(e) = self.table.get_mut(&id) {
                        e.cold.seed_goal = g;
                        e.cold.set2(G_GOAL_USER, true);
                        self.mark_record(id);
                    }
                    // The floor and the action at goal stay the rule's.
                    if let Some(p) = self.sh.policy() {
                        self.apply_policy_to(id, &p);
                    }
                }
                self.ensure_goal_job();
                self.goal_check();
            }
            Cmd::FollowRules(ids, goal, priority) => {
                let pol = self.sh.policy();
                for id in ids {
                    let Some(e) = self.table.get_mut(&id) else { continue };
                    let (g, p) = (goal && e.cold.has2(G_GOAL_USER), priority && e.cold.has2(G_PRIO_USER));
                    if !g && !p {
                        continue;
                    }
                    if g {
                        e.cold.set2(G_GOAL_USER, false);
                        e.cold.seed_goal = SeedGoal::FOREVER;
                    }
                    if p {
                        e.cold.set2(G_PRIO_USER, false);
                    }
                    if let Some(p) = &pol {
                        self.apply_policy_to(id, p);
                    }
                    self.mark_record(id);
                }
                self.replan();
                self.ensure_goal_job();
                self.goal_check();
            }
            Cmd::ClearSeedGoal(ids) => {
                let pol = self.sh.policy();
                for id in ids {
                    let Some(e) = self.table.get_mut(&id) else { continue };
                    if !e.cold.has2(G_GOAL_USER) {
                        continue;
                    }
                    e.cold.set2(G_GOAL_USER, false);
                    // Without rules the goal is "seed forever"; with them the rule decides again.
                    e.cold.seed_goal = SeedGoal::FOREVER;
                    if let Some(p) = &pol {
                        self.apply_policy_to(id, p);
                    }
                    self.mark_record(id);
                }
                self.ensure_goal_job();
                self.goal_check();
            }
            Cmd::SetCategory(ids, cat) => self.set_category(ids, cat),
            Cmd::ChoiceInfo(id, reply) => {
                let _ = reply.send(self.choice_job(id));
            }
            Cmd::ConfirmChoice { id, prios, on_disk, reply } => {
                let _ = reply.send(self.confirm_choice(id, prios, on_disk));
            }
            Cmd::CancelChoice { id, reply } => self.cancel_choice(id, reply),
            Cmd::ProbeAvailability(id, reply) => {
                let _ = reply.send(self.probe_availability(id));
            }
            Cmd::AvailabilityProbe(id, reply) => {
                let _ = reply.send(self.availability_probe(id));
            }
            Cmd::PendingAct { id, act, reply } => {
                let _ = reply.send(self.pending_act(id, act));
            }
            Cmd::MoveTorrents { ids, target, reply } => {
                let _ = reply.send(self.queue_moves(ids, target));
            }
            Cmd::ProposeMoves(reply) => self.propose_moves(reply),
            Cmd::CancelMoves(ids) => self.cancel_moves(ids),
            Cmd::SetRule(ids, rule) => self.set_rule(ids, rule),
            Cmd::PauseAll => self.pause_all(),
            Cmd::ResumeAll => self.resume_all(),
            Cmd::VolumesChanged => self.volumes_changed(),
            Cmd::UpdateConfig(f) => self.on_update_config(f),
            Cmd::Reannounce(ids, force, reply) => {
                let mut waits = Vec::new();
                for id in ids {
                    let (tx, rx) = oneshot::channel();
                    if self.tracker.is_some() && self.table.contains_key(&id) {
                        self.tracker_send(TrackerCmd::Reannounce(id, force, tx));
                        waits.push(rx);
                    }
                }
                tokio::spawn(async move {
                    let mut out = Vec::new();
                    for rx in waits {
                        if let Ok(v) = rx.await {
                            out.extend(v);
                        }
                    }
                    let _ = reply.send(out);
                });
            }
            Cmd::AddPeers(id, peers) => {
                if let Some(e) = self.table.get(&id) {
                    if let Some(l) = &e.live {
                        let _ = l.tx.try_send(TorrentMsg::AddPeers(peers));
                    } else if e.cold.want == Want::Active && !e.cold.has(F_QUEUED) && !e.cold.awaiting() && !self.mover.blocks(&id) && !self.clearing_skipped.contains(&id) && !self.boot.holds(&id) {
                        // Handed over as news once the actor is up: a seed dials them at once (a boost).
                        self.spawn_torrent(id, vec![TorrentMsg::AddPeers(peers)], Vec::new());
                    }
                }
            }
            Cmd::NetworkChanged => self.on_network_changed(true),
            Cmd::PathChanged(satisfied) => {
                self.tracker_send(TrackerCmd::Path(satisfied));
                // Online and a path appeared: the old network-change work (port mapping refresh,
                // failed announces). During an outage the same work happens once, at recovery.
                if satisfied && !self.sh.net.held() {
                    self.on_network_changed(true);
                }
            }
            Cmd::WillSleep => self.tracker_send(TrackerCmd::WillSleep),
            Cmd::DidWake => self.tracker_send(TrackerCmd::DidWake),
            Cmd::Snapshot(reply) => {
                let _ = reply.send(self.snapshot());
            }
            Cmd::Totals(reply) => {
                let _ = reply.send(self.totals());
            }
            Cmd::Places(reply) => {
                let _ = reply.send(self.places());
            }
            Cmd::Detail(id, reply) => self.detail(id, reply),
            Cmd::Config(reply) => {
                let _ = reply.send((*self.sh.cfg()).clone());
            }
            Cmd::Flush(reply) => {
                self.flush_persist();
                self.writer.flush();
                let _ = reply.send(());
            }
            Cmd::Shutdown { .. } => {}
            c @ (Cmd::StreamOpen { .. } | Cmd::StreamsClosed) => self.on_stream_cmd(c),
            Cmd::PublicDht(reply) => {
                let dht = self.dht.clone().filter(|_| self.sh.cfg().dht_enabled);
                let _ = reply.send(dht);
            }
            Cmd::SetExtraMappedPort(port) => self.set_extra_mapped_port(port),
            Cmd::TestStall(d) => std::thread::sleep(d),
            Cmd::TestHold(held, reached) => {
                reached.store(true, std::sync::atomic::Ordering::SeqCst);
                while held.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            }
        }
    }

    // ---- lifecycle ----------------------------------------------------------------------

    /// Pause everything that runs, in one pass: the wants change first and the queue is planned
    /// once, so n torrents cost O(n), not n plans of n.
    fn pause_all(&mut self) {
        // A grace countdown stops (the torrent would start by itself); what the app paused by
        // itself becomes the user's pause.
        let held: Vec<_> = self.table.iter().filter(|(_, e)| e.cold.pending() && e.cold.want == Want::Active).map(|(i, _)| *i).collect();
        for id in held {
            let _ = self.pending_act(id, PendingAct::Pause);
        }
        let apps: Vec<_> = self
            .table
            .iter()
            .filter(|(_, e)| e.cold.want == Want::Paused && e.cold.flags3 & H3_APP_PAUSED != 0)
            .map(|(i, _)| *i)
            .chain(self.directs.iter().filter(|(_, e)| e.app_paused).map(|(i, _)| *i))
            .collect();
        for id in apps {
            self.claim_pause(id);
        }
        let ids: Vec<_> = self.table.iter().filter(|(_, e)| e.cold.want == Want::Active && !e.cold.pending()).map(|(i, _)| *i).collect();
        for id in ids {
            self.set_want_inner(id, Want::Paused, false, false);
        }
        let dids: Vec<_> = self.directs.keys().copied().collect();
        for id in dids {
            self.direct_set_want_with(id, false, false);
        }
        self.replan();
    }

    /// Resume everything the user paused, in one pass. Torrents that need an actor (unfinished,
    /// rechecking, fetching metadata) come up through the start queue, a couple per tick, in queue
    /// order, exactly as at launch; finished ones stay Cold and cost nothing.
    fn resume_all(&mut self) {
        let stopped: Vec<_> = self.table.keys().copied().filter(|id| self.countdown_stopped(id) == Some(true)).collect();
        for id in stopped {
            let _ = self.pending_act(id, PendingAct::Resume);
        }
        let mut ids: Vec<_> = self.table.iter().filter(|(_, e)| e.cold.want == Want::Paused).map(|(i, e)| (e.cold.queue_pos, e.cold.added_at, *i)).collect();
        ids.sort_unstable();
        for (_, _, id) in ids {
            if self.prepare_resume(id) {
                self.set_want_inner(id, Want::Active, false, true);
            }
        }
        let dids: Vec<_> = self.directs.keys().copied().collect();
        for id in dids {
            self.direct_set_want_with(id, true, false);
        }
        self.replan();
        self.boot_begin();
    }

    /// What a user resume does before the want changes (a reached goal becomes "keep sharing", an
    /// error is forgotten). `false` = nothing to resume.
    fn prepare_resume(&mut self, id: TorrentId) -> bool {
        self.retries.remove(&id);
        let Some(e) = self.table.get_mut(&id) else { return false };
        if !matches!(e.cold.want, Want::Paused | Want::GoalReached | Want::Error) {
            return false;
        }
        // Resuming past a reached goal means "keep sharing": with the goal left as it was, the
        // next goal check would stop it again within a minute. The goal becomes the user's own
        // "forever" (the rule's floor and action stay); Rule Default hands it back.
        if e.cold.want == Want::GoalReached {
            let g = e.cold.seed_goal;
            e.cold.seed_goal =
                SeedGoal { min_seed_secs: g.min_seed_secs, at_goal: g.at_goal, idle_mb: g.idle_mb, idle_hours: g.idle_hours, ..SeedGoal::FOREVER };
            e.cold.set2(G_GOAL_USER, true);
        }
        // A resume by hand restarts the inactive condition's window (SPEC §7.5): the user's choice
        // is not undone an hour later.
        e.cold.idle = None;
        e.cold.flags3 &= !H3_APP_PAUSED;
        e.cold.error = None;
        e.cold.set2(G_MISSING, false);
        true
    }

    /// The user's pause: it outlives a restart (SPEC §10). A torrent in its grace countdown has
    /// the countdown stopped instead (SPEC 7A.7), the way the menu's check does.
    pub(crate) fn user_pause(&mut self, id: TorrentId) {
        if self.countdown_stopped(&id).is_some() && self.table.get(&id).is_some_and(|e| e.cold.want == Want::Active) {
            let _ = self.pending_act(id, PendingAct::Pause);
            return;
        }
        self.claim_pause(id);
        self.set_want(id, Want::Paused);
    }

    /// A pause the app makes by itself (on battery): only a running torrent that is not held (or a
    /// running direct download), and stored as running, so it ends with the run.
    fn app_pause(&mut self, id: TorrentId) {
        if let Some(d) = self.directs.get_mut(&id) {
            if d.rec.state == crate::persist::DirectState::Active {
                d.app_paused = true;
                self.direct_set_want(id, false);
            }
            return;
        }
        let Some(e) = self.table.get_mut(&id) else { return };
        if e.cold.want != Want::Active || e.cold.awaiting() {
            return;
        }
        e.cold.flags3 |= H3_APP_PAUSED;
        self.set_want(id, Want::Paused);
    }

    /// Ends the app's own pause of those it still holds (`H3_APP_PAUSED`, a direct download's
    /// `app_paused`), in one pass through the start queue like Resume All. A torrent the user has
    /// paused, resumed or paused again since is not the app's any more and is left as it is.
    fn resume_by_app(&mut self, ids: &[TorrentId]) {
        let mut mine: Vec<_> = ids
            .iter()
            .filter_map(|id| self.table.get(id).map(|e| (e, id)))
            .filter(|(e, _)| e.cold.want == Want::Paused && e.cold.flags3 & H3_APP_PAUSED != 0)
            .map(|(e, id)| (e.cold.queue_pos, e.cold.added_at, *id))
            .collect();
        mine.sort_unstable();
        for (_, _, id) in mine {
            self.set_want_inner(id, Want::Active, false, true);
        }
        let directs: Vec<_> = ids.iter().copied().filter(|id| self.directs.get(id).is_some_and(|e| e.app_paused)).collect();
        for id in directs {
            self.direct_set_want_with(id, true, false);
        }
        self.replan();
        self.boot_begin();
    }

    /// The pause becomes the user's (it was the app's): it is kept across a restart from now on.
    fn claim_pause(&mut self, id: TorrentId) {
        if let Some(d) = self.directs.get_mut(&id)
            && d.app_paused
        {
            d.app_paused = false;
            let rec = d.rec.clone();
            self.dirty_direct(rec);
            return;
        }
        if let Some(e) = self.table.get_mut(&id)
            && e.cold.flags3 & H3_APP_PAUSED != 0
        {
            e.cold.flags3 &= !H3_APP_PAUSED;
            self.mark_record(id);
        }
    }

    pub(crate) fn user_resume(&mut self, id: TorrentId) {
        if self.directs.contains_key(&id) {
            return self.direct_set_want(id, true);
        }
        // A countdown the user stopped runs on (at least a few seconds, `pending.rs`).
        if self.countdown_stopped(&id) == Some(true) && self.table.get(&id).is_some_and(|e| e.cold.want == Want::Active) {
            let _ = self.pending_act(id, PendingAct::Resume);
            return;
        }
        if self.prepare_resume(id) {
            self.user_start(id, |s| s.set_want(id, Want::Active));
            // The inactive condition's window starts again from this resume.
            self.goal_check_soon();
        }
    }

    pub(crate) fn set_want(&mut self, id: TorrentId, want: Want) {
        if self.directs.contains_key(&id) {
            return self.direct_set_want(id, want == Want::Active);
        }
        self.set_want_inner(id, want, true, false);
    }

    /// `replan: false` for the bulk callers, which plan the queue once at the end. `hold`: a
    /// torrent that needs an actor to come back waits in the start queue instead of starting now.
    pub(crate) fn set_want_inner(&mut self, id: TorrentId, want: Want, replan: bool, hold: bool) {
        let Some(e) = self.table.get_mut(&id) else { return };
        // The app's own pause only ever marks a paused torrent: whatever else it becomes, the mark goes.
        if want != Want::Paused {
            e.cold.flags3 &= !H3_APP_PAUSED;
        }
        if e.cold.want == want {
            return;
        }
        e.cold.want = want;
        // Somebody asked for this one: it does not wait for its turn.
        self.boot.release(&id);
        self.update_error(id);
        self.update_seed_clock(id);
        self.mark_record(id);
        self.mark_counters(id);
        if let Some(e) = self.table.get(&id) {
            let st = e.cold.state(e.live.as_ref().map(|l| &*l.stats));
            self.sh.emit(EngineEvent::StateChanged { id, state: st });
        }
        if replan {
            self.replan();
        }
        if hold && want == Want::Active && self.table.get(&id).is_some_and(|e| e.live.is_none()) && self.actor_need(&id).1 {
            self.boot.hold(id);
            self.boot_begin();
        }
        self.reconcile(id);
    }

    /// Make the world match what the torrent should be doing.
    pub(crate) fn reconcile(&mut self, id: TorrentId) {
        if self.shutting_down {
            return;
        }
        let Some(e) = self.table.get(&id) else { return };
        let (run_ok, need_task) = self.actor_need(&id);
        let (has_live, stopping) = (e.live.is_some(), e.live.as_ref().is_some_and(|l| l.stopping));
        if need_task && !has_live && self.boot.holds(&id) {
            // Start-up: this one waits for its turn (`boot_step`), so that not every torrent
            // that needs an actor is verified and resident at the same moment.
        } else if need_task && !has_live && self.must_wait_to_verify(&id) {
            // All hashing slots are taken: wait in the start queue, with no actor.
            self.boot.hold(id);
            self.boot_begin();
        } else if need_task && !has_live {
            let peers = self.hint_peers.remove(&id).unwrap_or_default();
            self.spawn_torrent(id, Vec::new(), peers);
        } else if !run_ok && has_live && !stopping {
            self.stop_live(id, After::Nothing);
        }
        self.sync_tracker(id);
        self.update_seed_clock(id);
    }

    /// `(may run, needs an actor)`: a torrent that is verifying, fetching metadata or downloading
    /// needs one, and so does a finished one whose files have not left the incomplete folder yet
    /// (its move failed, say its drive was away, or the app quit before it); a finished one whose
    /// files are in place does not (Cold) until a peer shows up.
    pub(crate) fn actor_need(&self, id: &TorrentId) -> (bool, bool) {
        let Some(e) = self.table.get(id) else { return (false, false) };
        let c = &e.cold;
        let run_ok = c.want == Want::Active && !c.has(F_QUEUED) && !c.awaiting() && !self.mover_blocks(id) && !self.clearing_skipped.contains(id);
        let unmoved = c.unmoved() && c.finished();
        let need = run_ok && (!c.has_metadata() || c.has2(G_UNVERIFIED) || c.has2(G_RECHECK) || (!c.complete() && !c.has(F_WANTED_DONE)) || unmoved);
        (run_ok, need)
    }

    /// Run `f` as the user's start of `id`: the tracker session it opens announces `started` at
    /// once (the start jitter only staggers automatic starts). The mark stays until that `started`
    /// is sent (a .torrent file registers with its tracker only after its check), and goes the
    /// moment the torrent cannot start now (queued, awaiting a choice, paused) or the session
    /// closes: a later automatic start of it is jittered as usual.
    pub(crate) fn user_start<R>(&mut self, id: TorrentId, f: impl FnOnce(&mut Self) -> R) -> R {
        // Nothing to mark where no tracker session can ever open.
        if self.tracker.is_some() && self.sh.cfg().trackers_enabled {
            self.prompt_start.insert(id);
        }
        let r = f(self);
        self.sync_tracker(id);
        self.drop_prompt_if_blocked(id);
        r
    }

    /// The user's mark on `id` does not wait for a torrent that cannot start now.
    fn drop_prompt_if_blocked(&mut self, id: TorrentId) {
        if !self.prompt_start.contains(&id) {
            return;
        }
        let live = self.table.get(&id).is_some_and(|e| {
            let c = &e.cold;
            c.want == Want::Active && !c.has(F_QUEUED) && !c.awaiting() && !c.has2(G_TRACKER_STARTED)
        });
        if !live {
            self.prompt_start.remove(&id);
        }
    }

    /// Tell the tracker driver whether a session should be open.
    pub(crate) fn sync_tracker(&mut self, id: TorrentId) {
        if self.tracker.is_none() {
            return;
        }
        let Some(e) = self.table.get_mut(&id) else {
            self.prompt_start.remove(&id);
            return;
        };
        let c = &mut e.cold;
        let want = c.want == Want::Active && !c.has(F_QUEUED) && !c.awaiting() && c.has(F_TRACKER_REG);
        let started = c.has2(G_TRACKER_STARTED);
        if want && !started {
            c.set2(G_TRACKER_STARTED, true);
            let prompt = self.prompt_start.remove(&id);
            self.tracker_send(TrackerCmd::Start(id, prompt));
        } else if !want && started {
            c.set2(G_TRACKER_STARTED, false);
            self.prompt_start.remove(&id);
            self.tracker_send(TrackerCmd::Stop(id));
        } else if !want {
            self.drop_prompt_if_blocked(id);
        }
    }

    pub(crate) fn spawn_torrent(&mut self, id: TorrentId, first: Vec<TorrentMsg>, peers: Vec<SocketAddr>) {
        let cfg = self.sh.cfg();
        let epoch = self.next_epoch();
        let staging = self.table.get(&id).and_then(|e| self.staging_for(&e.cold));
        let tracker_pex = self.table.get(&id).is_some_and(|e| e.cold.private() && self.tracker_pex_of(&e.cold));
        if self.table.get(&id).is_none_or(|e| e.live.is_some()) {
            return;
        }
        let newest = if self.table.get(&id).is_some_and(|e| e.cold.has2(G_UNVERIFIED)) { None } else { self.newest_resume(&id) };
        let Some(e) = self.table.get_mut(&id) else { return };
        self.sh.diag.actors_spawned.fetch_add(1, Ordering::Relaxed);
        let c = &mut e.cold;
        let placement = if c.has2(G_PLACED) { self.sh.store.load_placement(&id).ok().flatten() } else { None };
        // A crash between an edge file's rename and its record is repaired here; a file that
        // exists under two names is settled by the actor, and the torrent is rechecked after it.
        let edge_conflicts = placement.as_ref().map(crate::edgefix::reconcile).unwrap_or_default();
        let fresh = c.has2(G_UNVERIFIED);
        let force = c.has2(G_RECHECK) || !edge_conflicts.is_empty();
        c.set2(G_RECHECK, false);
        let resume = newest;
        let mut peers = peers;
        if let Some(p) = self.paused_peers.remove(&id) {
            peers.extend(p);
        }
        // Seeds the torrent knew when it went Cold: the actor does not dial them while it only uploads, and
        // the cached peers it starts with are the others (the cache still holds the download's seeds).
        let known_seeds = c.take_known_seeds();
        if !fresh
            && let Ok(p) = self.sh.store.load_peers(&id) {
                peers.extend(p.into_iter().filter(|a| !known_seeds.contains(&crate::net::canonical(*a))).take(32));
            }
        let incomplete = !c.complete() && !c.has(F_WANTED_DONE);
        let tier = if incomplete || fresh { Tier::Hot } else { Tier::Warm };
        let stats = Arc::new(LiveStats::new(tier));
        // Counts as verifying from the moment it is started, so the gate sees it before the actor runs.
        stats.verifying.store(c.has_metadata(), Ordering::Relaxed);
        let (tx, rx) = crate::chan::channel(4096);
        let init = TorrentInit {
            id,
            epoch,
            shared: self.sh.clone(),
            private: c.private(),
            tracker_pex,
            has_metadata: c.has_metadata(),
            save_path: self.roots.get(c.save_root as usize).cloned().unwrap_or_default(),
            staged: c.has(F_STAGED),
            file_prios: c.file_prios.as_deref().map(<[u8]>::to_vec).unwrap_or_default(),
            priority: c.priority(),
            resume,
            counters: c.counters.clone(),
            // Leave to download comes from the session once the actor is ready (the space rule, `space.rs`).
            download_allowed: false,
            fresh,
            force_recheck: force,
            peers,
            known_seeds,
            first,
            up_limit: c.up_limit(),
            group: ColdTorrent::opt(c.tracker_profile).and_then(|i| self.ids.get(i)).and_then(|p| self.sh.groups.get(p)),
            placement,
            edge_conflicts,
            staging,
            tier,
            rx,
            tx: tx.clone(),
            live: stats.clone(),
        };
        let _ = cfg;
        let task = tokio::spawn(torrent::run(init));
        e.live = Some(Box::new(Live { tx, stats, epoch, stopping: false, after: After::Nothing, ready: false, admitted: false, held: false, task: Some(task) }));
        self.sh.diag.promotions.fetch_add(0, std::sync::atomic::Ordering::Relaxed);
        self.stat_baseline(id);
        self.ensure_counters_job();
    }

    pub(crate) fn stop_live(&mut self, id: TorrentId, after: After) {
        // Responses end before storage is torn down or the files move (otherwise a read could meet
        // `MissingData`); a pause, a move, a recheck and a removal all come through here.
        if self.table.get(&id).is_some_and(|e| e.live.is_some()) {
            self.close_streams(&id);
        }
        // Release this torrent's upload-slot demand at once so demoted/paused/stopped torrents
        // never hold phantom upload slots for DEMAND_TTL (60 s).
        self.sh.alloc.remove(&id);
        let Some(e) = self.table.get_mut(&id) else { return };
        let Some(l) = e.live.as_mut() else { return };
        if l.stopping {
            l.after = l.after.then(after);
            return;
        }
        l.stopping = true;
        l.after = after;
        let (rtx, rrx) = oneshot::channel();
        let msg = TorrentMsg::Cmd(TorrentCmd::Shutdown(rtx));
        let epoch = l.epoch;
        let tx = l.tx.clone();
        let stx = self.sh.session.clone();
        tokio::spawn(async move {
            // The actor queue is large, but a stop must never be lost.
            let sent = tx.send(msg).await.is_ok();
            let info = if sent { rrx.await.ok() } else { None };
            let _ = stx.send(SessionMsg::Exited { id, epoch, info }).await;
        });
    }

    pub(crate) fn on_exited(&mut self, id: TorrentId, epoch: u64, info: Option<torrent::ShutdownInfo>) {
        // Also clear allocator demand after exit in case a racing tick reported right before Shutdown.
        self.sh.alloc.remove(&id);
        let Some(e) = self.table.get_mut(&id) else { return };
        if e.live.as_ref().map(|l| l.epoch) != Some(epoch) {
            return;
        }
        let Some(live) = e.live.take() else { return };
        if let Some(info) = info {
            e.cold.keep_known_seeds(&info.seeds);
            if let Some(r) = info.resume {
                self.dirty_resume(id, Some(r));
            }
            if !info.peers.is_empty() {
                // A restart (recheck, retry after a refused write) redials the peers it had.
                if matches!(live.after, After::Respawn { .. }) && self.hint_peers.len() < 1024 {
                    self.hint_peers.insert(id, info.peers.iter().copied().take(64).collect());
                }
                // A pause is not a demotion: remember who we were talking to for the resume.
                let paused = self.table.get(&id).is_some_and(|e| e.cold.want != Want::Active);
                if paused && self.paused_peers.len() < 1024 {
                    self.paused_peers.insert(id, info.peers.iter().copied().take(64).collect());
                }
                self.dirty_peers(id, info.peers);
            }
        }
        self.mark_counters(id);
        self.mark_record(id);
        self.final_stats();
        self.update_seed_clock(id);
        // A download whose files are about to move was waiting for its actor to stop.
        self.on_actor_gone_for_move(id);
        match live.after {
            // What the torrent should be doing may have changed while its actor stopped: `reconcile` does nothing
            // while an actor is stopping, so a resume (or a slot given back) in that window starts one only here.
            After::Nothing => self.reconcile(id),
            After::Respawn { force_recheck } => {
                if let Some(e) = self.table.get_mut(&id) {
                    e.cold.set2(G_RECHECK, force_recheck);
                }
                self.reconcile(id);
            }
            After::ClearSkipped => self.finish_clear_skipped(id),
            After::Remove { delete_files } => self.finish_remove(id, delete_files),
        }
    }

    // ---- queue --------------------------------------------------------------------------

    /// Apply the queue plan: hold back or release downloads, and admit the ready ones that fit (the space rule,
    /// `space.rs`).
    pub(crate) fn replan(&mut self) {
        if self.shutting_down {
            return;
        }
        self.sh.diag.replans.fetch_add(1, Ordering::Relaxed);
        let mut before = self.space_reserved();
        self.space_before_plan(&mut before);
        // A download held for space gives up its slot: the queue is planned once more for the next in line (a few
        // rounds at most; the space look does the rest).
        for _ in 0..4 {
            self.plan_queue();
            let mut reserved = self.space_reserved();
            if !self.space_after_plan(&mut reserved) {
                break;
            }
        }
        self.arm_space_check();
        self.arm_stall_check();
    }

    fn plan_queue(&mut self) {
        let max = self.sh.cfg().max_active_downloads;
        // Held for space without an actor: queued, and no slot.
        let waiting: HashSet<TorrentId> = self.space_held.keys().copied().filter(|id| self.space_waits(id)).collect();
        for id in &waiting {
            if let Some(e) = self.table.get_mut(id)
                && !e.cold.has(F_QUEUED)
            {
                e.cold.set(F_QUEUED, true);
                self.reconcile(*id);
            }
        }
        let mut ids: Vec<TorrentId> =
            self.table.iter().filter(|(i, e)| e.cold.wants_slot() && !waiting.contains(*i)).map(|(i, _)| *i).collect();
        ids.sort_unstable();
        let directs = self.direct_queue_items();
        // Torrents and direct downloads compete for the same slots, in one user-visible order.
        let mut items: Vec<QueueItem> = ids
            .iter()
            .map(|i| {
                let c = &self.table[i].cold;
                // A torrent somebody streams jumps the queue (SPEC 7F), without touching its own priority.
                let priority = if self.streaming.contains(i) { Priority::High } else { c.priority() };
                QueueItem { pos: c.queue_pos, priority, wants_slot: true, inactive: self.queue_inactive(i) }
            })
            .collect();
        items.extend(directs.iter().map(|(_, pos)| QueueItem { pos: *pos, priority: Priority::Normal, wants_slot: true, inactive: false }));
        let run = plan(&items, max);
        let n = ids.len();
        for (id, ok) in ids.into_iter().zip(run.iter().copied()) {
            let Some(e) = self.table.get_mut(&id) else { continue };
            let queued = e.cold.has(F_QUEUED);
            if !ok && !queued {
                e.cold.set(F_QUEUED, true);
                let st = e.cold.state(None);
                self.sh.emit(EngineEvent::StateChanged { id, state: st });
                self.reconcile(id);
            } else if ok && queued {
                e.cold.set(F_QUEUED, false);
                self.sh.emit(EngineEvent::StateChanged { id, state: TorrentState::Downloading });
                self.reconcile(id);
            }
        }
        for ((id, _), ok) in directs.into_iter().zip(run.into_iter().skip(n)) {
            self.direct_queue_verdict(id, ok);
        }
        self.direct_queue_cleanup();
        // Torrents that stopped wanting a slot (finished, paused) may have left the queued flag.
        let stale: Vec<TorrentId> = self
            .table
            .iter()
            .filter(|(_, e)| e.cold.has(F_QUEUED) && !e.cold.wants_slot())
            .map(|(i, _)| *i)
            .collect();
        for id in stale {
            if let Some(e) = self.table.get_mut(&id) {
                e.cold.set(F_QUEUED, false);
            }
            self.reconcile(id);
        }
    }

    fn move_to_top(&mut self, id: TorrentId) {
        if !self.table.contains_key(&id) {
            return;
        }
        let mut order: Vec<(u32, u32, TorrentId)> =
            self.table.iter().filter(|(i, _)| **i != id).map(|(i, e)| (e.cold.queue_pos, e.cold.added_at, *i)).collect();
        order.sort_unstable();
        if let Some(e) = self.table.get_mut(&id) {
            e.cold.queue_pos = 0;
        }
        for (n, (_, _, i)) in order.into_iter().enumerate() {
            if let Some(e) = self.table.get_mut(&i) {
                e.cold.queue_pos = n as u32 + 1;
            }
            self.mark_record(i);
        }
        self.next_pos = self.table.len() as u32 + 1;
        self.mark_record(id);
    }

    // ---- other commands -----------------------------------------------------------------

    fn recheck(&mut self, id: TorrentId) {
        let blocked = self.mover_blocks(&id);
        let Some(e) = self.table.get_mut(&id) else { return };
        e.cold.set2(G_RECHECK, true);
        self.boot.release(&id);
        if e.live.is_some() {
            self.stop_live(id, After::Respawn { force_recheck: true });
        } else if e.cold.want == Want::Error && !blocked {
            // Stopped by a fault (its files missing, a disk that refused writes): the user's check looks for the files
            // again, now, instead of waiting for the next retry. Still missing, it faults again and says so.
            e.cold.error = None;
            e.cold.set2(G_MISSING, false);
            self.retries.remove(&id);
            self.set_want_inner(id, Want::Active, true, false);
        } else {
            self.reconcile(id);
        }
    }

    /// Bytes of the wanted pieces the resume data does not have, padding aside (`None` = no resume data).
    pub(super) fn wanted_missing_bytes(&self, id: &TorrentId, mi: &Metainfo, prios: &[u8]) -> Option<u64> {
        let r = self.newest_resume(id)?;
        if r.complete {
            return Some(0);
        }
        let n = mi.piece_count() as u32;
        let bf = seedwell_wire::Bitfield::from_wire(&r.bitfield, n).ok()?;
        let pp = crate::picker::piece_priorities(
            mi.piece_length,
            n,
            mi.files().map(|f| (f.offset, f.length, prios.get(f.index).copied().unwrap_or(2), f.is_padding())),
        );
        let pad = crate::picker::PiecePadding::new(mi.piece_length, mi.files().map(|f| (f.offset, f.length, f.is_padding())));
        Some(crate::picker::missing_written(mi.piece_length, mi.total_length, &pp, &pad, |i| bf.has(i)))
    }

    pub(super) fn set_file_priorities(&mut self, id: TorrentId, p: Vec<FilePriority>) -> Result<(), EngineError> {
        self.set_file_priorities_on(id, p, false)
    }

    /// [`Session::set_file_priorities`]; `on_disk`: some of the chosen files are at their destination already.
    pub(super) fn set_file_priorities_on(&mut self, id: TorrentId, p: Vec<FilePriority>, on_disk: bool) -> Result<(), EngineError> {
        let e = self.table.get_mut(&id).ok_or(EngineError::NotFound)?;
        if !e.cold.has_metadata() {
            return Err(EngineError::NoMetadata);
        }
        if p.len() > seedwell_metainfo::MAX_FILES {
            return Err(EngineError::Invalid("too many file priorities".into()));
        }
        let raw: Vec<u8> = p.iter().map(|x| x.to_u8()).collect();
        let mi = match self.sh.store.load_torrent_file(&id) {
            Ok(Some(bytes)) => Metainfo::from_bytes(&bytes).ok(),
            _ => None,
        };
        // The space rule (`space.rs`): what could never fit is refused before anything changes.
        let need = match &mi {
            Some(mi) => Some(self.space_gate(&id, mi, &raw, on_disk).map_err(EngineError::NoSpace)?),
            None => None,
        };
        let e = self.table.get_mut(&id).ok_or(EngineError::NotFound)?;
        let old_done = e.cold.wanted_done();
        e.cold.file_prios = (!p.iter().all(|x| *x == FilePriority::Normal)).then(|| raw.clone().into_boxed_slice());
        // "Wanted" is what the priorities leave: the torrent file knows the lengths.
        let mut all_present = None;
        let mut newly_unplaced = false;
        if let Some(mi) = mi {
            if let Some(e) = self.table.get_mut(&id) {
                e.cold.wanted_len = crate::organize::wanted_bytes(&mi, &raw);
            }
            if self.table.get(&id).is_some_and(|e| e.live.is_none()) {
                // Nobody is counting: take the verified wanted bytes from the resume data (what
                // the old selection held, at most, when there is none).
                let missing = self.wanted_missing_bytes(&id, &mi, &raw);
                all_present = missing.map(|m| m == 0);
                if let Some(e) = self.table.get(&id) {
                    let wl = e.cold.wanted_len;
                    e.cold.counters.set_wanted_done(missing.map_or(old_done.min(wl), |m| wl.saturating_sub(m)));
                    if e.cold.has(F_STAGED) && e.cold.has2(G_WANTED_PLACED) && all_present == Some(true) {
                        let save = self.save_path(&e.cold);
                        let pl = if e.cold.has2(G_PLACED) { self.sh.store.load_placement(&id).ok().flatten() } else { None };
                        newly_unplaced = mi.files().any(|f| {
                            !f.is_padding()
                                && raw.get(f.index).copied().unwrap_or(2) > 0
                                && {
                                    let p = pl
                                        .as_ref()
                                        .and_then(|p| p.files.get(f.index))
                                        .and_then(Option::as_ref)
                                        .cloned()
                                        .unwrap_or_else(|| crate::organize::source_path(&save, &mi, f.path));
                                    !std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_file() && m.len() == f.length)
                                }
                        });
                    }
                }
            }
        }
        let e = self.table.get_mut(&id).ok_or(EngineError::NotFound)?;
        if let Some(l) = &e.live {
            // The actor tells the session (`Unfinished`) when the wanted set grew.
            let _ = l.tx.try_send(TorrentMsg::Cmd(TorrentCmd::SetFilePriorities(raw)));
        } else if e.cold.finished() && !e.cold.complete() && all_present != Some(true) {
            // More files are wanted now (or the resume data cannot tell): a download again until
            // the actor has looked at the pieces. The record keeps its `finished_at` in
            // case the pieces turn out to be there (then the original time stays).
            let was = e.cold.finished_at;
            self.reopen_download(id);
            if was != 0 {
                self.reopened_at.insert(id, was);
            }
        } else if newly_unplaced {
            // A newly selected file already has all its pieces verified (or is 0-byte) but is not
            // at its final path yet: wake the actor so it moves out of staging.
            e.cold.set2(G_WANTED_PLACED, false);
        }
        self.mark_record(id);
        // A running download that now needs more than fits next to the others waits for them.
        if let Some(need) = need {
            self.space_regrow(id, need);
        }
        self.replan();
        self.reconcile(id);
        Ok(())
    }

    /// Delete every skipped (`FilePriority::Skip`) file of `id` from disk, keeping any shared-piece
    /// edge slices strictly inside `incomplete/.<torrent>/` so adjacent wanted files stay verified and seedable.
    /// Stops any live actor first so open file handles close before deletion (required on Windows).
    fn clear_skipped_files(&mut self, id: TorrentId, reply: oneshot::Sender<Result<u32, EngineError>>) {
        let Some(e) = self.table.get(&id) else {
            let _ = reply.send(Err(EngineError::NotFound));
            return;
        };
        if !e.cold.has_metadata() {
            let _ = reply.send(Err(EngineError::NoMetadata));
            return;
        }
        if e.cold.awaiting() {
            let _ = reply.send(Ok(0));
            return;
        }
        if self.mover_blocks(&id) {
            let _ = reply.send(Err(EngineError::Invalid("files are being moved; try again in a moment".into())));
            return;
        }
        self.clear_skipped_waits.entry(id).or_default().push(reply);
        if !self.clearing_skipped.insert(id) {
            return;
        }
        if e.live.is_some() {
            self.stop_live(id, After::ClearSkipped);
        } else {
            self.finish_clear_skipped(id);
        }
    }

    fn finish_clear_skipped(&mut self, id: TorrentId) {
        if !self.table.contains_key(&id) {
            self.clearing_skipped.remove(&id);
            for tx in self.clear_skipped_waits.remove(&id).unwrap_or_default() {
                let _ = tx.send(Err(EngineError::NotFound));
            }
            return;
        }
        // Flush pending placements/torrent bytes so the blocking task sees the newest stored state.
        self.flush_persist();
        self.writer.flush();
        let Some(e) = self.table.get(&id) else { return };
        let save = self.save_path(&e.cold);
        let stage_root = self.stage_root(&e.cold).or_else(|| self.sh.cfg().incomplete_dir.clone());
        let staging = self.staging_for(&e.cold);
        let staged = e.cold.has(F_STAGED);
        let placed = e.cold.placed();
        let has_placed_record = e.cold.has2(G_PLACED);
        let prios = e.cold.file_prios.as_deref().map(<[u8]>::to_vec).unwrap_or_default();
        let all_complete = e.cold.complete();
        let resume = self.newest_resume(&id);
        let store = self.sh.store.clone();
        let stx = self.sh.session.clone();
        tokio::task::spawn_blocking(move || {
            let result = clear_skipped_on_disk(&*store, id, &save, stage_root.as_deref(), staging.as_deref(), staged, placed, has_placed_record, &prios, all_complete, resume);
            let _ = stx.blocking_send(SessionMsg::SkippedCleared { id, result });
        });
    }

    pub(super) fn on_skipped_cleared(&mut self, id: TorrentId, result: Result<ClearSkippedResult, EngineError>) {
        self.clearing_skipped.remove(&id);
        let waits = self.clear_skipped_waits.remove(&id).unwrap_or_default();
        let reply = match result {
            Err(err) => Err(err),
            Ok(res) => {
                if res.changed {
                    let stage_root_id = res.stage_root_used.map(|p| self.intern_root(p));
                    if let Some(e) = self.table.get_mut(&id) {
                        let c = &mut e.cold;
                        c.set(F_COMPLETE, false);
                        c.set(F_WANTED_DONE, res.wanted_missing == 0);
                        if let Some(s) = res.set_staged {
                            c.set(F_STAGED, s);
                            c.set2(G_WANTED_PLACED, s && res.wanted_placed);
                            if s && c.stage_root == NONE_U32
                                && let Some(sr) = stage_root_id
                            {
                                c.stage_root = sr;
                            }
                        }
                        c.counters.set_left(res.left);
                        c.counters.set_wanted_done(res.wanted_done);
                        if res.placement_changed {
                            c.set_placed(if res.placement.is_some() { crate::persist::Placed::Renamed } else { crate::persist::Placed::No });
                        }
                    }
                    if res.placement_changed {
                        self.dirty_placement(id, res.placement);
                    }
                    self.dirty_resume(id, Some(res.resume));
                    self.mark_record(id);
                    self.mark_counters(id);
                    self.flush_persist();
                    self.writer.flush();
                }
                self.replan();
                self.reconcile(id);
                Ok(res.cleared)
            }
        };
        for tx in waits {
            let _ = tx.send(reply.clone());
        }
    }

    pub(crate) fn remove_torrent(&mut self, id: TorrentId, delete_files: bool) {
        self.remove_waiting(id, delete_files, None);
    }

    pub(crate) fn remove_waiting(&mut self, id: TorrentId, delete_files: bool, wait: Option<Arc<RemoveWait>>) {
        if !self.directs.contains_key(&id) && !self.table.contains_key(&id) {
            if let Some(w) = wait {
                w.done();
            }
            return;
        }
        // A torrent that is moving is removed when the move has ended (a copy is cancelled first).
        let Some(wait) = self.defer_remove_if_moving(id, delete_files, wait) else { return };
        if let Some(w) = wait {
            self.remove_waits.entry(id).or_default().push(w);
        }
        if self.directs.contains_key(&id) {
            return self.direct_remove(id, delete_files);
        }
        self.close_streams(&id);
        let Some(e) = self.table.get_mut(&id) else { return };
        e.cold.want = Want::Paused;
        let has_live = e.live.is_some();
        self.tracker_send(TrackerCmd::Remove(id));
        if has_live {
            self.stop_live(id, After::Remove { delete_files });
        } else {
            self.finish_remove(id, delete_files);
        }
    }

    fn finish_remove(&mut self, id: TorrentId, delete_files: bool) {
        self.cancel_availability_probe(&id, false);
        self.clearing_skipped.remove(&id);
        for tx in self.clear_skipped_waits.remove(&id).unwrap_or_default() {
            let _ = tx.send(Err(EngineError::NotFound));
        }
        let Some(e) = self.table.remove(&id) else { return };
        self.prompt_start.remove(&id);
        self.pending.remove(&id);
        self.sh.release_source(&id);
        self.swarm.remove(&id);
        self.tracker_discovery.remove(&id);
        self.retries.remove(&id);
        self.stall.remove(&id);
        // A torrent that never started owns no files: its destinations may name files the user
        // already had (that is why it was held), so "delete files" has nothing to delete.
        let delete_files = delete_files && !e.cold.awaiting();
        self.paused_peers.remove(&id);
        let save = self.save_path(&e.cold);
        let staging = self.staging_for(&e.cold);
        let placement = if e.cold.has2(G_PLACED) {
            self.sh.store.load_placement(&id).ok().flatten()
        } else {
            None
        };
        if let Some(p) = &placement {
            crate::organize::release(&self.sh.reserved, p);
        }
        let waits = self.remove_waits.remove(&id).unwrap_or_default();
        let mut deleting = false;
        if delete_files && e.cold.has_metadata()
            && let Ok(Some(bytes)) = self.sh.store.load_torrent_file(&id) {
                let placed = e.cold.placed();
                deleting = true;
                let waits2 = waits.clone();
                tokio::task::spawn_blocking(move || {
                    if let Ok(mi) = Metainfo::from_bytes(&bytes) {
                        delete_data(&save, &mi, &id, staging.as_deref(), placement.as_ref(), placed);
                    }
                    for w in waits2 {
                        w.done();
                    }
                });
            }
        if !deleting {
            for w in waits {
                w.done();
            }
        }
        self.sh.alloc.remove(&id);
        self.forget_stat(&id);
        self.dirty_remove(id);
        self.push_stat(StatDelta {
            domain: self.stat_domain(&e.cold),
            private: e.cold.private(),
            at: unix_secs(),
            torrents_removed: 1,
            ..StatDelta::default()
        });
        self.sh.emit(EngineEvent::Removed { id });
        self.replan();
    }

    // ---- incoming connections -----------------------------------------------------------

    pub(super) fn on_incoming(&mut self, stream: crate::net::PeerIo, hs: Handshake, addr: SocketAddr) {
        use crate::peer::Refusal;
        let diag = self.sh.diag.clone();
        let refuse = |why| diag.refuse(why);
        // While the proxy is on no torrent takes a connection that did not come through it (SPEC §7H).
        if self.shutting_down || self.sh.proxy.on() {
            return refuse(Refusal::Torrent);
        }
        let id = hs.info_hash;
        let Some(e) = self.table.get_mut(&id) else {
            self.sh.incoming_guard.lock().unwrap_or_else(|e| e.into_inner()).record_refusal(addr.ip(), Instant::now());
            return refuse(Refusal::Torrent);
        };
        if e.cold.want != Want::Active || e.cold.has(F_QUEUED) || e.cold.awaiting() || self.mover.blocks(&id) || self.clearing_skipped.contains(&id) {
            return refuse(Refusal::Torrent);
        }
        if e.live.as_ref().is_some_and(|l| l.stopping) {
            return refuse(Refusal::Torrent);
        }
        // Only charge `max_connections` (with small transient headroom so an idle peer can be
        // evicted below) once the handshake matched a live torrent.
        let Some(permit) = self.sh.budget.try_incoming_connection(16) else {
            return refuse(Refusal::Busy);
        };
        // A peer asking for a finished torrent is activity (Sharing groups); the tick refines it.
        if e.cold.finished() {
            e.cold.last_activity = unix_secs() as u32;
        }
        let msg = TorrentMsg::Incoming(Box::new(crate::torrent::IncomingConn { stream, hs, addr, permit, answered: false }));
        match &e.live {
            Some(l) => {
                if l.tx.try_send(msg).is_err() {
                    return refuse(Refusal::Peer);
                }
            }
            None => self.spawn_torrent(id, vec![msg], Vec::new()),
        }
        // If this incoming connection used global headroom past `max_connections`, ask the live
        // seeding torrent with the most idle (uninterested) peers to drop one so incoming leechers
        // are accepted instead of refused when idle peers fill the global budget.
        let max_total = self.sh.cfg().max_connections;
        if self.sh.budget.connections() > max_total {
            let donor = self
                .table
                .iter()
                .filter_map(|(other_id, entry)| {
                    if *other_id == id || !entry.cold.finished() {
                        return None;
                    }
                    let l = entry.live.as_ref().filter(|l| !l.stopping)?;
                    let total = l.stats.peers.load(Ordering::Relaxed);
                    let interested = l.stats.interested.load(Ordering::Relaxed);
                    let idle = total.saturating_sub(interested);
                    (idle > 0).then_some((idle, total, l.tx.clone()))
                })
                .max_by_key(|(idle, total, _)| (*idle, *total));
            if let Some((_, _, tx)) = donor {
                let _ = tx.try_send(TorrentMsg::EvictIdle);
            }
        }
    }
}

/// Delete a torrent's files and the directories that become empty (never outside the save
/// directory, and for placed torrents never above the library root).
fn delete_data(
    save: &Path,
    mi: &Metainfo,
    id: &TorrentId,
    staging: Option<&Path>,
    placement: Option<&Placement>,
    placed: crate::persist::Placed,
) {
    use crate::persist::Placed;
    let is_file = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file());
    // Files that have paths of their own (placed by an earlier version, or by a move that found a
    // name taken).
    if let Some(pl) = placement {
        for f in mi.files() {
            let Some(Some(dest)) = pl.files.get(f.index) else { continue };
            if f.is_padding() || !is_file(dest) {
                continue;
            }
            if placed == Placed::Renamed {
                let _ = std::fs::remove_file(dest);
            }
            crate::organize::prune_empty_dirs(dest, &pl.library_root);
        }
    }
    let mut bases = vec![save.to_path_buf(), save.join(".incomplete")];
    if let Some(s) = staging {
        bases.push(s.to_path_buf());
    }
    for base in bases {
        let mut dirs: Vec<PathBuf> = Vec::new();
        for f in mi.files() {
            if f.is_padding() {
                continue;
            }
            let mut p = base.clone();
            if mi.is_multi_file() {
                p.push(&*mi.name);
            }
            p.extend(f.components());
            // Never follow a symlink out of the save directory.
            if std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_file()) {
                let _ = std::fs::remove_file(&p);
            }
            let mut d = p.parent().map(Path::to_path_buf);
            while let Some(dir) = d {
                if dir == base || !dir.starts_with(&base) {
                    break;
                }
                if !dirs.contains(&dir) {
                    dirs.push(dir.clone());
                }
                d = dir.parent().map(Path::to_path_buf);
            }
        }
        dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
        for d in dirs {
            let _ = seedwell_storage::remove_dir_if_empty(&d);
        }
    }
    // Staged copies of custom-path files and the move journals.
    let sdir = staging.map_or_else(|| save.join(".incomplete"), Path::to_path_buf);
    let _ = std::fs::remove_file(sdir.join(format!("{}.journal", hex(id))));
    let _ = std::fs::remove_file(sdir.join(format!("{}.p.journal", hex(id))));
    if let Ok(rd) = std::fs::read_dir(sdir.join(".custom")) {
        for e in rd.flatten() {
            let _ = std::fs::remove_file(e.path());
        }
    }
    let _ = std::fs::remove_dir(sdir.join(".custom"));
    seedwell_storage::prune_empty_staging(&sdir);
}

/// Outcome of deleting a torrent's skipped files off the session actor.
pub(crate) struct ClearSkippedResult {
    pub cleared: u32,
    pub changed: bool,
    pub left: u64,
    pub wanted_done: u64,
    pub wanted_missing: u64,
    pub resume: crate::persist::ResumeRecord,
    pub placement: Option<Placement>,
    pub placement_changed: bool,
    pub set_staged: Option<bool>,
    pub wanted_placed: bool,
    pub stage_root_used: Option<PathBuf>,
}

/// Copy only the verified boundary piece slices `(file_offset, len)` from `src` into a sparse file
/// at `dst`, writing via a sibling temp file so `dst` is never half-written.
fn write_edge_slices(src: &Path, dst: &Path, slices: &[(u64, usize)]) -> std::io::Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_name = format!(
        ".{}.seedwell-tmp",
        dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "edge".into())
    );
    let tmp = dst.parent().map_or_else(|| PathBuf::from(&tmp_name), |p| p.join(&tmp_name));
    let res = (|| -> std::io::Result<()> {
        let r = std::fs::File::open(src)?;
        let w = std::fs::OpenOptions::new().create(true).truncate(true).write(true).open(&tmp)?;
        // Opt into NTFS sparse files on Windows so a slice near the end of a large movie never
        // allocates gigabytes of zeros.
        seedwell_platform::fs::set_sparse(&w);
        let mut buf = Vec::new();
        for &(off, len) in slices {
            buf.resize(len, 0);
            seedwell_platform::fs::read_exact_at(&r, &mut buf, off)?;
            seedwell_platform::fs::write_all_at(&w, &buf, off)?;
        }
        w.sync_all()?;
        // Close handles before rename (required on Windows).
        drop(w);
        drop(r);
        // Atomic replace on Unix and Windows: never leave `dst` missing on crash.
        std::fs::rename(&tmp, dst)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Delete skipped files of `id` from disk and update its resume bitfield. Partial/edge boundary
/// slices are kept strictly inside `incomplete/.<torrent>/` (never in `.seedwell-partial/` inside
/// the final location); legacy `.seedwell-partial/` and `.dispatch-partial/` copies are removed.
#[allow(clippy::too_many_arguments)]
fn clear_skipped_on_disk(
    store: &dyn crate::persist::Store,
    id: TorrentId,
    save: &Path,
    stage_root: Option<&Path>,
    staging: Option<&Path>,
    staged: bool,
    placed: crate::persist::Placed,
    has_placed_record: bool,
    prios: &[u8],
    all_complete: bool,
    resume: Option<crate::persist::ResumeRecord>,
) -> Result<ClearSkippedResult, EngineError> {
    use crate::organize::{edge_files, edge_names, hidden_edge, is_hidden_edge, proper_edge, prune_empty_dirs, source_path};
    use crate::persist::{Placed, ResumeRecord};

    let bytes = store
        .load_torrent_file(&id)
        .map_err(|e| EngineError::Io(e.to_string()))?
        .ok_or(EngineError::NoMetadata)?;
    let mi = Metainfo::from_bytes(&bytes).map_err(|e| EngineError::Invalid(e.to_string()))?;
    let nfiles = mi.file_count();
    let piece_count = mi.piece_count() as u32;
    let piece_len = mi.piece_length.max(1);
    let pl_u64 = u64::from(piece_len);
    let fp: Vec<u8> = (0..nfiles).map(|i| prios.get(i).copied().unwrap_or(2)).collect();

    let mut have = if all_complete || resume.as_ref().is_some_and(|r| r.complete) {
        let mut bf = seedwell_wire::Bitfield::new(piece_count);
        bf.set_all();
        bf
    } else if let Some(bf) = resume.as_ref().and_then(|r| seedwell_wire::Bitfield::from_wire(&r.bitfield, piece_count).ok()) {
        bf
    } else {
        seedwell_wire::Bitfield::new(piece_count)
    };

    let pp = crate::picker::piece_priorities(
        piece_len,
        piece_count,
        mi.files().map(|f| (f.offset, f.length, fp[f.index], f.is_padding())),
    );
    let piece_wanted: Vec<bool> = pp.iter().map(|&p| p > 0).collect();
    let edge = edge_files(&mi, &fp);

    let existing_placement = if has_placed_record {
        store.load_placement(&id).map_err(|e| EngineError::Io(e.to_string()))?
    } else {
        None
    };
    let mut new_placement = existing_placement.clone();
    let mut placement_changed = false;

    let is_file = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file());
    let sdir = staging.map(Path::to_path_buf).unwrap_or_else(|| match stage_root {
        Some(r) => crate::util::stage_dir(r, &id),
        None => save.join(".incomplete"),
    });
    let legacy_sdir = stage_root
        .map(|r| r.join(hex(&id)))
        .filter(|p| *p != sdir);
    let inc_root = save.join(".incomplete");
    let custom_stage = |dir: &Path, i: usize, abs: &Path| {
        let name = abs.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        dir.join(".custom").join(format!("{i}-{name}"))
    };

    let mut cleared: u32 = 0;
    let mut need_staging = false;

    for f in mi.files() {
        let i = f.index;
        if f.is_padding() || fp[i] != 0 {
            continue;
        }
        let placed_cur = existing_placement.as_ref().and_then(|pl| pl.files.get(i)).and_then(Option::as_ref);
        let save_src = source_path(save, &mi, f.path);
        let stage_src = source_path(&sdir, &mi, f.path);
        let legacy_stage_src = legacy_sdir.as_ref().map(|d| source_path(d, &mi, f.path));
        let inc_src = source_path(&inc_root, &mi, f.path);
        let proper = match (placed, placed_cur) {
            (Placed::Renamed, Some(cur)) => proper_edge(cur),
            _ => save_src.clone(),
        };
        let lib_root = existing_placement.as_ref().map_or_else(|| save.to_path_buf(), |pl| pl.library_root.clone());

        // Reset any legacy `.seedwell-partial` placement entry back to the clean path.
        if let Some(cur) = placed_cur
            && is_hidden_edge(cur)
            && let Some(pl) = new_placement.as_mut()
            && let Some(slot) = pl.files.get_mut(i)
        {
            *slot = Some(proper_edge(cur));
            placement_changed = true;
        }

        let mut all_copies: Vec<(PathBuf, PathBuf)> = Vec::new();
        if let Some(cur) = placed_cur {
            let p_clean = proper_edge(cur);
            for p in edge_names(cur) {
                all_copies.push((p, lib_root.clone()));
            }
            all_copies.push((custom_stage(&sdir, i, cur), sdir.clone()));
            all_copies.push((custom_stage(&sdir, i, &p_clean), sdir.clone()));
            all_copies.push((custom_stage(&sdir, i, &hidden_edge(&p_clean)), sdir.clone()));
            if let Some(ld) = &legacy_sdir {
                all_copies.push((custom_stage(ld, i, cur), ld.clone()));
                all_copies.push((custom_stage(ld, i, &p_clean), ld.clone()));
                all_copies.push((custom_stage(ld, i, &hidden_edge(&p_clean)), ld.clone()));
            }
        }
        for p in edge_names(&save_src) {
            all_copies.push((p, save.to_path_buf()));
        }
        all_copies.push((stage_src.clone(), sdir.clone()));
        if let Some(ls) = &legacy_stage_src
            && let Some(ld) = &legacy_sdir
        {
            all_copies.push((ls.clone(), ld.clone()));
        }
        if inc_src != stage_src {
            all_copies.push((inc_src.clone(), inc_root.clone()));
        }

        if !edge[i] || f.length == 0 {
            // Non-edge (or 0-byte) skipped file: shares no piece with any wanted file — remove every copy on disk.
            let mut removed_any = false;
            for (path, stop) in &all_copies {
                if is_file(path) {
                    std::fs::remove_file(path).map_err(|e| EngineError::Io(e.to_string()))?;
                    prune_empty_dirs(path, stop);
                    removed_any = true;
                }
            }
            if removed_any {
                cleared += 1;
            }
            continue;
        }

        // Edge skipped file: shares 1 or 2 boundary pieces with adjacent wanted files.
        let first_p = (f.offset / pl_u64) as u32;
        let last_p = ((f.offset + f.length - 1) / pl_u64) as u32;
        let mut boundary = vec![first_p];
        if last_p != first_p {
            boundary.push(last_p);
        }
        let mut slices: Vec<(u64, usize)> = Vec::new();
        for p in boundary {
            if piece_wanted.get(p as usize).copied().unwrap_or(false) && have.has(p) {
                let p_start = u64::from(p) * pl_u64;
                let p_end = (p_start + pl_u64).min(mi.total_length);
                let s = p_start.max(f.offset);
                let e = p_end.min(f.offset + f.length);
                if e > s {
                    slices.push((s - f.offset, (e - s) as usize));
                }
            }
        }

        if slices.is_empty() {
            // No verified shared boundary bytes exist: delete every copy everywhere.
            let mut removed_any = false;
            for (path, stop) in &all_copies {
                if is_file(path) {
                    std::fs::remove_file(path).map_err(|e| EngineError::Io(e.to_string()))?;
                    prune_empty_dirs(path, stop);
                    removed_any = true;
                }
            }
            if removed_any {
                cleared += 1;
            }
            continue;
        }

        // Destination for the minimal sparse boundary slice: strictly inside `incomplete/.<torrent>/`
        // (never `.seedwell-partial/` in the final location).
        let dst_edge = match (placed, placed_cur) {
            (Placed::Renamed, Some(cur)) => custom_stage(&sdir, i, &proper_edge(cur)),
            _ => stage_src.clone(),
        };

        // Pick a readable source copy (preferring staging, then final, then legacy `.seedwell-partial`).
        let src_path = if is_file(&dst_edge) {
            Some(dst_edge.clone())
        } else if is_file(&stage_src) {
            Some(stage_src.clone())
        } else if is_file(&proper) {
            Some(proper.clone())
        } else {
            all_copies.iter().find(|(p, _)| is_file(p)).map(|(p, _)| p.clone())
        };
        let Some(src_path) = src_path else {
            continue;
        };

        // Check whether there is actually anything to clear (making a second Clear Disabled a no-op).
        let has_copy_outside_dst = all_copies.iter().any(|(p, _)| *p != dst_edge && is_file(p));
        let has_non_wanted_piece = (first_p..=last_p)
            .any(|p| !piece_wanted.get(p as usize).copied().unwrap_or(false) && have.has(p));
        let max_slice_end = slices.iter().map(|&(off, len)| off + len as u64).max().unwrap_or(0);
        let slices_bytes: u64 = slices.iter().map(|&(_, len)| len as u64).sum();
        // NTFS sparse allocation granularity is 64 KiB per region (and a slice can straddle two
        // regions), so allow 128 KiB slack per boundary slice to keep repeat calls idempotent.
        let slack = (slices.len() as u64).max(1).saturating_mul(131_072);
        let dst_oversized = is_file(&dst_edge)
            && (std::fs::symlink_metadata(&dst_edge).map(|m| m.len()).unwrap_or(0) > max_slice_end
                || seedwell_platform::fs::allocated_bytes(&dst_edge).unwrap_or(0) > slices_bytes.saturating_add(slack));

        if !has_copy_outside_dst && !has_non_wanted_piece && !dst_oversized {
            // Already shrunk to only its boundary slice(s) inside staging.
            need_staging = true;
            continue;
        }

        write_edge_slices(&src_path, &dst_edge, &slices).map_err(|e| EngineError::Io(e.to_string()))?;
        need_staging = true;

        // Delete every copy outside `dst_edge` (including final and legacy `.seedwell-partial/`).
        for (path, stop) in &all_copies {
            if *path != dst_edge && is_file(path) {
                std::fs::remove_file(path).map_err(|e| EngineError::Io(e.to_string()))?;
                prune_empty_dirs(path, stop);
            }
        }
        cleared += 1;
    }

    // Clear every non-wanted piece from the verified bitfield.
    let mut bitfield_changed = false;
    for p in 0..piece_count {
        if !piece_wanted.get(p as usize).copied().unwrap_or(false) && have.has(p) {
            have.clear(p);
            bitfield_changed = true;
        }
    }

    let pad = crate::picker::PiecePadding::new(piece_len, mi.files().map(|f| (f.offset, f.length, f.is_padding())));
    let wanted_missing = crate::picker::missing_written(piece_len, mi.total_length, &pp, &pad, |p| have.has(p));
    let wanted_len = crate::organize::wanted_bytes(&mi, &fp);
    let wanted_done = wanted_len.saturating_sub(wanted_missing);

    // Update the partial-move journal when staging holds data (edge slices or active downloads) or
    // when verified wanted files are already placed at Final while more wanted pieces remain to
    // download; otherwise prune the staging folder completely when no data files remain inside it.
    let mut set_staged: Option<bool> = None;
    let mut wanted_placed = false;
    let mut stage_root_used: Option<PathBuf> = None;
    let has_staged_data = sdir.is_dir() && crate::torrent::staging_has_data_files(&sdir);
    let mut placed_files = vec![false; nfiles];
    let mut all_wanted_at_final = true;
    for f in mi.files() {
        let i = f.index;
        if f.is_padding() || fp[i] == 0 {
            continue;
        }
        let all_verified = if f.length == 0 {
            wanted_missing == 0
        } else {
            let first = (f.offset / pl_u64) as u32;
            let last = ((f.offset + f.length - 1) / pl_u64) as u32;
            (first..=last).all(|p| have.has(p))
        };
        let final_p = match (placed, new_placement.as_ref().and_then(|pl| pl.files.get(i)).and_then(Option::as_ref)) {
            (Placed::Renamed, Some(cur)) => cur.clone(),
            _ => source_path(save, &mi, f.path),
        };
        let ok = all_verified
            && std::fs::symlink_metadata(&final_p).is_ok_and(|m| m.is_file() && m.len() == f.length);
        if ok {
            placed_files[i] = true;
        } else {
            all_wanted_at_final = false;
        }
    }
    let keep_journal_for_active_download = staged && wanted_missing > 0 && placed_files.iter().any(|&p| p);
    if need_staging || (staged && has_staged_data) || keep_journal_for_active_download {
        if let Ok(layout) = crate::torrent::build_layout(&mi, new_placement.as_ref()) {
            let part_journal = sdir.join(format!("{}.p.journal", hex(&id)));
            let _ = seedwell_storage::write_placed_journal(
                &part_journal,
                nfiles,
                layout.placement_digest(),
                &placed_files,
            );
            set_staged = Some(true);
            wanted_placed = wanted_missing == 0 && all_wanted_at_final;
            stage_root_used = stage_root.map(Path::to_path_buf);
        }
    } else if sdir.is_dir() && !has_staged_data {
        let _ = std::fs::remove_file(sdir.join(format!("{}.p.journal", hex(&id))));
        let _ = std::fs::remove_file(sdir.join(format!("{}.journal", hex(&id))));
        if sdir != inc_root || !crate::torrent::staging_has_any_journal(&sdir) {
            seedwell_storage::prune_empty_staging(&sdir);
        }
    }
    if let Some(ld) = &legacy_sdir
        && ld.is_dir()
        && !crate::torrent::staging_has_data_files(ld)
    {
        let _ = std::fs::remove_file(ld.join(format!("{}.p.journal", hex(&id))));
        let _ = std::fs::remove_file(ld.join(format!("{}.journal", hex(&id))));
        seedwell_storage::prune_empty_staging(ld);
    }

    let changed = cleared > 0 || bitfield_changed || placement_changed || set_staged.is_some_and(|s| s != staged);
    let mut left: u64 = 0;
    for p in 0..piece_count {
        if !have.has(p) {
            let sz = if p + 1 == piece_count {
                mi.total_length.saturating_sub(u64::from(p) * pl_u64)
            } else {
                pl_u64
            };
            left = left.saturating_add(sz);
        }
    }
    let new_resume = ResumeRecord {
        complete: false,
        bitfield: have.as_bytes().to_vec(),
        fingerprints: Vec::new(),
        saved_at: unix_secs(),
    };

    Ok(ClearSkippedResult {
        cleared,
        changed,
        left,
        wanted_done,
        wanted_missing,
        resume: new_resume,
        placement: new_placement,
        placement_changed,
        set_staged,
        wanted_placed,
        stage_root_used,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::space::{Room, Shortfall};

    /// A session with no listener, tracker or DHT, and `id` in its table as a download that wants to run, with an
    /// actor (no task behind it) that is stopping: held for room at its start (`held`) or restarting (`after`).
    fn session_with(id: TorrentId, held: bool, after: After) -> Session {
        let disk = Arc::new(seedwell_storage::DiskIo::new(seedwell_storage::DiskConfig::default()));
        let (stx, srx) = tokio::sync::mpsc::channel(64);
        let (events, _) = tokio::sync::broadcast::channel(64);
        let store: Arc<dyn crate::persist::Store> = Arc::new(crate::persist::MemStore::new());
        let sh = Arc::new(crate::shared::Shared::new(crate::config::EngineConfig::default(), disk, store, [7; 20], events, stx));
        let mut s = Session::new(sh, srx, None, None);
        let mut cold = ColdTorrent::test_download(id);
        cold.set(F_QUEUED, held);
        let (tx, _rx) = crate::chan::channel(8);
        let live = Live { tx, stats: Arc::new(LiveStats::new(Tier::Hot)), epoch: 1, stopping: true, after, ready: true, admitted: false, held, task: None };
        s.table.insert(id, super::super::Entry { cold, live: Some(Box::new(live)) });
        // It does not fit: held for room (at its start, or while it was downloading).
        s.space_held.insert(id, Shortfall { need: 1 << 20, room: Room { free: 0, others: 0 } });
        s
    }

    /// A download paused and resumed while its actor stops gets an actor again once the old one has gone, also one
    /// that was held for room at its start (the pause forgets the hold, so the resume gives it its slot back). The
    /// failure: `reconcile` does nothing while an actor stops and an exit with nothing to do after it did not call it,
    /// so the download stayed Active, not queued and with no actor, and nothing ever started one.
    #[tokio::test]
    async fn a_download_resumed_while_its_actor_stops_gets_an_actor_again() {
        for held in [false, true] {
            let id = [3; 20];
            let mut s = session_with(id, held, After::Nothing);
            if !held {
                s.space_held.clear();
            }
            s.set_want_inner(id, Want::Paused, true, false);
            s.set_want_inner(id, Want::Active, true, false);
            assert!(s.table[&id].live.as_ref().is_some_and(|l| l.stopping), "the old actor is still stopping");
            let before = s.sh.diag.actors_spawned.load(Ordering::Relaxed);
            s.on_exited(id, 1, None);
            let e = &s.table[&id];
            assert!(!e.cold.has(F_QUEUED), "held {held}: the resumed download is queued");
            assert_eq!(s.sh.diag.actors_spawned.load(Ordering::Relaxed), before + 1, "held {held}: no actor was started");
            assert!(e.live.is_some(), "held {held}: no actor");
        }
    }

    /// A removal asked for while the actor stops for it is not undone by a restart asked for in that window (the
    /// user's recheck, a magnet's metadata): once the actor has gone the torrent is removed and the `remove` call
    /// returns. The failure: the restart replaced the removal, so the torrent stayed in the list, paused, after its
    /// tracker had been told it was removed, and the call that waited for the removal never returned.
    #[tokio::test]
    async fn a_removal_is_not_undone_by_a_restart_asked_for_while_the_actor_stops() {
        for restart in [After::Respawn { force_recheck: true }, After::Respawn { force_recheck: false }] {
            let id = [4; 20];
            let mut s = session_with(id, false, After::Nothing);
            s.space_held.clear();
            // The actor is running (not stopping) when the removal comes.
            s.table.get_mut(&id).unwrap().live.as_mut().unwrap().stopping = false;
            let (tx, mut rx) = oneshot::channel();
            s.remove_waiting(id, false, Some(RemoveWait::new(1, tx)));
            assert!(s.table[&id].live.as_ref().is_some_and(|l| l.stopping), "the removal stops the actor");
            s.stop_live(id, restart);
            s.on_exited(id, 1, None);
            assert!(!s.table.contains_key(&id), "{restart:?}: the torrent is still there");
            assert!(rx.try_recv().is_ok(), "{restart:?}: the remove call still waits");
        }
        // The order of strength, whichever comes first.
        let (nothing, again, check) = (After::Nothing, After::Respawn { force_recheck: false }, After::Respawn { force_recheck: true });
        let (remove, delete) = (After::Remove { delete_files: false }, After::Remove { delete_files: true });
        assert_eq!(nothing.then(again), again);
        assert_eq!(again.then(nothing), again);
        assert_eq!(check.then(again), check);
        assert_eq!(again.then(check), check);
        assert_eq!(check.then(remove), remove);
        assert_eq!(remove.then(check), remove);
        assert_eq!(remove.then(delete), delete);
        assert_eq!(delete.then(remove), delete);
    }

    /// A download held for room at its start is queued and its actor stopped; a queue plan before that actor has
    /// gone keeps it queued. The failure: the plan counted the stopping actor as running, gave the download its slot
    /// back and cleared the queued flag, and the actor started again without the room, to be held "in upload mode"
    /// with its row saying Downloading for good (`space::a_magnet_a_resume_and_the_queue_all_wait_for_room`, about
    /// once in 30 runs).
    #[tokio::test]
    async fn a_download_held_at_its_start_stays_queued_while_its_actor_stops() {
        let id = [1; 20];
        let mut s = session_with(id, true, After::Nothing);
        s.plan_queue();
        assert!(s.table[&id].cold.has(F_QUEUED), "the plan gave the held download its slot back");
        assert!(!s.actor_need(&id).0, "the held download may run again");
    }

    /// A download held for room while it was downloading (serving in upload mode) that restarts for a recheck keeps
    /// its slot through the restart, and starts again once its actor has gone. The failure: every stopping actor of
    /// a held download counted as gone, so a plan in that window queued it and the restart started nothing; the
    /// user's recheck waited with no actor until there was room.
    #[tokio::test]
    async fn a_held_download_restarting_for_a_recheck_starts_again() {
        let id = [2; 20];
        let mut s = session_with(id, false, After::Respawn { force_recheck: true });
        s.plan_queue();
        assert!(!s.table[&id].cold.has(F_QUEUED), "the plan queued a download that is restarting");
        assert_eq!(s.actor_need(&id), (true, true), "the restart would start nothing");
    }
}
