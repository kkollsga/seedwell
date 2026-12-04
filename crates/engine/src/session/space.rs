//! The space rule applied (SPEC §7.3, *Disk space*; the numbers and words are `crate::space`).
//!
//! Every download actor starts without leave to download: it loads and verifies, reports `Ready`, and asks for no
//! block until the session admits it ([`TorrentCmd::Admit`]). The session admits in queue order, in `replan`, with
//! the exact bytes the actor found still to download. Every way a torrent starts (an add, Start in a chooser, a
//! countdown, a watch folder, a magnet's metadata, resume, a launch, the queue, files ticked later) ends there, so
//! there is one gate and one text.
//!
//! * **Held for space**: a torrent that does not fit waits in [`Session::space_held`] with the reason, which the row
//!   shows ("Not enough space: …"). Without an actor it is queued and takes no download slot; one that was
//!   downloading when the room went keeps its actor in upload mode (it serves what it has, asks for nothing).
//! * **Reservations**: what every other admitted download in the same pool of free space (a volume; on the Mac an
//!   APFS container) still needs comes off the free space. Verifying, paused, queued and held downloads, and one in
//!   upload mode after a refused write, count nothing: each is checked against the admitted ones before it writes.
//! * **Looking again**: [`Session::space_check`] runs every `space_check` (5 s) while anything downloads or waits for
//!   room, with one `statvfs` per volume. A running download whose volume is down to the reserve stops asking for
//!   blocks before a write fails; held ones start when they fit, in queue order. It never runs while nothing
//!   downloads, and it re-plans only when something is held.
//! * **Refusals**: a choice (Start in a chooser, `seedwell start`, `choose_files`) or files ticked later that could
//!   not fit even with no other download running are refused with the reason, and nothing changes. What fits once
//!   the other downloads are done is accepted and waits. A held torrent never verified whose chosen files are at
//!   their destination already (cross-seeding, `space::chosen_on_disk`, looked at off the session) is let through:
//!   admission at `Ready` decides with what it really misses.
//! * **No blocking on the session**: pools and free space come from `space::Volumes`, whose looks are bounded
//!   (`LOOK_WAIT`); a volume that does not answer counts as unknown until it does.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

use super::cold::*;
use super::{Job, Session};
use crate::api::{EngineEvent, Priority, TorrentId};
use crate::space::{FREE_FOR, Room, Shortfall, VolKey, verdict};
use crate::torrent::{TorrentCmd, TorrentMsg};

/// What the running downloads still need, per volume.
pub(crate) type Reserved = HashMap<VolKey, u64>;

/// Bytes `c` still has to download: its wanted bytes not verified yet (padding aside).
pub(crate) fn need_of(c: &ColdTorrent) -> u64 {
    c.wanted_len.saturating_sub(c.wanted_done())
}

/// Where a torrent writes and what it still needs: the few fields the rule reads, copied out of the table.
#[derive(Clone, Copy)]
struct Spot {
    save_root: u32,
    stage_root: u32,
    staged: bool,
    need: u64,
}

fn spot(c: &ColdTorrent) -> Spot {
    Spot { save_root: c.save_root, stage_root: c.stage_root, staged: c.has(F_STAGED), need: need_of(c) }
}

impl Session {
    /// The folders a torrent writes to while it downloads: the staging folder while staged, and the save folder
    /// (where the data ends up). One when both are the same.
    fn space_paths(&self, s: Spot) -> Vec<PathBuf> {
        let save = self.roots.get(s.save_root as usize).cloned().unwrap_or_default();
        let mut v = Vec::with_capacity(2);
        if s.staged {
            let stage = ColdTorrent::opt(s.stage_root)
                .and_then(|i| self.roots.get(i as usize).cloned())
                .or_else(|| self.sh.cfg().incomplete_dir.clone());
            if let Some(st) = stage
                && st != save
            {
                v.push(st);
            }
        }
        v.push(save);
        v
    }

    /// The volumes of a torrent with the folder to look at on each (deduplicated; unknown ones left out).
    fn space_vols(&mut self, s: Spot) -> Vec<(VolKey, PathBuf)> {
        let over = self.sh.cfg().smart_add.free_space_override;
        let mut out: Vec<(VolKey, PathBuf)> = Vec::with_capacity(2);
        for p in self.space_paths(s) {
            if let Some(k) = self.vols.key(over, &p)
                && !out.iter().any(|(o, _)| *o == k)
            {
                out.push((k, p));
            }
        }
        out
    }

    fn spot_of(&self, id: &TorrentId) -> Option<Spot> {
        self.table.get(id).map(|e| spot(&e.cold))
    }

    /// Add (or take off) `need` of the torrent at `s` to what its volumes reserve.
    fn space_count(&mut self, reserved: &mut Reserved, s: Spot, need: u64, add: bool) {
        for (k, _) in self.space_vols(s) {
            let v = reserved.entry(k).or_default();
            *v = if add { v.saturating_add(need) } else { v.saturating_sub(need) };
        }
    }

    /// Does `id` hold room now: an admitted download (leave to download given, a slot, not held for space) that is not
    /// in upload mode after a refused write (`recover.rs`: it downloads nothing until its retry, and that retry checks
    /// the room again).
    ///
    /// Downloads that are still verifying, or ready and not admitted yet, hold nothing: they write nothing before the
    /// session admits them, and admission (in queue order, each one counted as it is admitted) checks them against
    /// what is admitted then. Counting them would let a download that is verifying, or one behind in the queue, hold
    /// back the one ahead of it.
    fn reserving(&self, id: &TorrentId) -> bool {
        let upload_mode = self.retries.get(id).is_some_and(|r| r.kind == super::recover::RetryKind::Disk && !r.probing);
        self.table.get(id).is_some_and(|e| {
            e.live.as_ref().is_some_and(|l| l.admitted && !l.stopping)
                && e.cold.wants_slot()
                && !e.cold.has(F_QUEUED)
                && !self.space_held.contains_key(id)
                && !upload_mode
        })
    }

    /// What every running download still needs, per volume.
    pub(super) fn space_reserved(&mut self) -> Reserved {
        let ids: Vec<TorrentId> = self.table.keys().copied().filter(|id| self.reserving(id)).collect();
        let mut r = Reserved::new();
        for id in ids {
            let Some(s) = self.spot_of(&id) else { continue };
            if s.need > 0 {
                self.space_count(&mut r, s, s.need, true);
            }
        }
        r
    }

    /// The rule for `id` wanting `need` bytes, against `reserved` (its own share left out). `alone`: as if no other
    /// download ran.
    pub(super) fn space_verdict(&mut self, id: &TorrentId, need: u64, reserved: &Reserved, alone: bool) -> Result<(), Shortfall> {
        let Some(s) = self.spot_of(id) else { return Ok(()) };
        let own = if self.reserving(id) { s.need } else { 0 };
        let over = self.sh.cfg().smart_add.free_space_override;
        let mut rooms = Vec::with_capacity(2);
        for (k, p) in self.space_vols(s) {
            let Some(free) = self.vols.free(over, k, &p, FREE_FOR) else { continue };
            let others = if alone { 0 } else { reserved.get(&k).copied().unwrap_or(0).saturating_sub(own) };
            rooms.push(Room { free, others });
        }
        verdict(need, &rooms)
    }

    /// Torrents that wanted a slot, in the order the queue serves them (High first, then the user's order).
    fn space_order(&self, keep: impl Fn(&TorrentId, &super::Entry) -> bool) -> Vec<TorrentId> {
        let mut v: Vec<(Priority, u32, u32, TorrentId)> = self
            .table
            .iter()
            .filter(|(id, e)| e.cold.wants_slot() && keep(id, e))
            .map(|(id, e)| {
                let p = if self.streaming.contains(id) { Priority::High } else { e.cold.priority() };
                (p, e.cold.queue_pos, e.cold.added_at, *id)
            })
            .collect();
        v.sort_unstable();
        v.into_iter().map(|t| t.3).collect()
    }

    /// Held without an actor, or with one stopped because it was held at its start: it waits for room and takes no
    /// slot. That actor counts as gone from the moment its stop begins (`space_after_plan`): a plan before it has gone
    /// must not give it its slot back, or it comes back without the room and is held "in upload mode" as if it had
    /// been downloading, its row saying Downloading for good instead of waiting in the queue. Any other actor on its
    /// way out (a restart for a recheck, a move, a magnet's metadata) keeps its slot and starts again.
    pub(super) fn space_waits(&self, id: &TorrentId) -> bool {
        self.space_held.contains_key(id) && self.table.get(id).is_some_and(|e| e.live.as_ref().is_none_or(|l| l.stopping && l.held))
    }

    /// Before the queue is planned: forget holds of torrents that no longer want to download, and let the held ones
    /// without an actor that fit now compete for a slot again (their actor's exact check follows at `Ready`).
    pub(super) fn space_before_plan(&mut self, reserved: &mut Reserved) {
        let gone: Vec<TorrentId> =
            self.space_held.keys().copied().filter(|id| !self.table.get(id).is_some_and(|e| e.cold.wants_slot())).collect();
        for id in gone {
            self.space_held.remove(&id);
        }
        if self.space_held.is_empty() {
            return;
        }
        for id in self.space_order(|id, e| e.live.is_none() && self.space_held.contains_key(id)) {
            let Some(s) = self.spot_of(&id) else { continue };
            match self.space_verdict(&id, s.need, reserved, false) {
                Ok(()) => {
                    self.space_held.remove(&id);
                    // Counted from now on, so that the next one in line sees it.
                    self.space_count(reserved, s, s.need, true);
                }
                Err(s) => {
                    self.space_held.insert(id, s);
                }
            }
        }
    }

    /// After the queue is planned: admit the downloads whose actor is ready, in queue order, or hold them. `true` when
    /// one was held and gave up its slot (the queue is planned once more).
    pub(super) fn space_after_plan(&mut self, reserved: &mut Reserved) -> bool {
        let ready = self.space_order(|_, e| {
            !e.cold.has(F_QUEUED) && e.live.as_ref().is_some_and(|l| l.ready && !l.admitted && !l.stopping)
        });
        let mut freed = false;
        for id in ready {
            let Some(s) = self.spot_of(&id) else { continue };
            let need = s.need;
            let upload = self.space_held.contains_key(&id);
            let counted = self.reserving(&id);
            match self.space_verdict(&id, need, reserved, false) {
                Ok(()) => {
                    self.space_held.remove(&id);
                    if !counted {
                        self.space_count(reserved, s, need, true);
                    }
                    self.space_admit(id, true);
                    if upload {
                        self.bump_state(id);
                    }
                }
                Err(why) => {
                    self.space_held.insert(id, why);
                    if counted {
                        self.space_count(reserved, s, need, false);
                    }
                    if upload {
                        // It was downloading when the room went: it keeps serving in upload mode.
                        continue;
                    }
                    // Never admitted: it waits without an actor, queued, and its slot goes to the next one.
                    if let Some(e) = self.table.get_mut(&id) {
                        e.cold.set(F_QUEUED, true);
                        if let Some(l) = e.live.as_mut() {
                            l.held = true;
                        }
                    }
                    self.bump_state(id);
                    self.reconcile(id);
                    freed = true;
                }
            }
        }
        freed
    }

    /// Give (or take back) the actor's leave to download.
    pub(super) fn space_admit(&mut self, id: TorrentId, on: bool) {
        let Some(l) = self.table.get_mut(&id).and_then(|e| e.live.as_mut()) else { return };
        if l.admitted == on {
            return;
        }
        l.admitted = on;
        // The actor queue is large; a lost word would leave it waiting until the next look.
        if l.tx.try_send(TorrentMsg::Cmd(TorrentCmd::Admit(on))).is_err() {
            l.admitted = false;
        }
    }

    /// A download whose need grew (files ticked) and that no longer fits next to the others stops asking for blocks
    /// and waits like the others; `need` is what it needs now.
    pub(super) fn space_regrow(&mut self, id: TorrentId, need: u64) {
        if !self.table.get(&id).and_then(|e| e.live.as_ref()).is_some_and(|l| l.admitted) {
            return;
        }
        let reserved = self.space_reserved();
        if let Err(s) = self.space_verdict(&id, need, &reserved, false) {
            self.space_admit(id, false);
            self.space_held.insert(id, s);
            self.bump_state(id);
        }
    }

    /// The look every `space_check`: a running download whose volume is down to the reserve stops asking for blocks
    /// (it keeps its actor and serves what it has); held torrents are tried again. One `statvfs` per volume.
    pub(super) fn space_check(&mut self) {
        if self.shutting_down {
            return;
        }
        let cfg = self.sh.cfg();
        let over = cfg.smart_add.free_space_override;
        let every = cfg.space_check;
        let admitted: Vec<TorrentId> = self
            .table
            .iter()
            .filter(|(_, e)| e.cold.wants_slot() && e.live.as_ref().is_some_and(|l| l.admitted && !l.stopping))
            .map(|(id, _)| *id)
            .collect();
        let mut low: HashMap<VolKey, Option<u64>> = HashMap::new();
        let mut stop = Vec::new();
        for id in admitted {
            let Some(s) = self.spot_of(&id) else { continue };
            for (k, p) in self.space_vols(s) {
                let free = match low.get(&k) {
                    Some(f) => *f,
                    None => {
                        let f = self.vols.free(over, k, &p, every.min(FREE_FOR));
                        low.insert(k, f);
                        f
                    }
                };
                if let Some(f) = free.filter(|f| *f <= crate::space::RESERVE) {
                    stop.push((id, k, p, f));
                    break;
                }
            }
        }
        let stopped = !stop.is_empty();
        if stopped {
            let reserved = self.space_reserved();
            // Per volume: how many were stopped, the free space and a folder to name it by.
            let mut said: HashMap<VolKey, (PathBuf, u64, u32)> = HashMap::new();
            for (id, k, p, free) in stop {
                let Some(s) = self.spot_of(&id) else { continue };
                let need = s.need;
                // The others on the volume that ran low, with this one left out.
                let others = reserved.get(&k).copied().unwrap_or(0).saturating_sub(need);
                self.space_admit(id, false);
                self.space_held.insert(id, Shortfall { need, room: Room { free, others } });
                self.bump_state(id);
                said.entry(k).or_insert((p, free, 0)).2 += 1;
            }
            self.space_say(said);
        }
        let unsent = self.table.iter().any(|(id, e)| {
            e.cold.wants_slot() && !e.cold.has(F_QUEUED) && !self.space_held.contains_key(id) && e.live.as_ref().is_some_and(|l| l.ready && !l.admitted)
        });
        if stopped || unsent || !self.space_held.is_empty() {
            self.replan();
        }
        self.arm_space_check();
    }

    /// Tell the app, once per volume, that downloads stopped for room (`EngineEvent::SpaceLow`): not when the volume
    /// was told less than `space_notice_every` ago (the downloads can stop and start again many times while the disk
    /// hovers at the reserve). Only the look above calls it: a torrent refused at its start, a new one waiting for
    /// room, and a choice that does not fit are said by their row and their chooser.
    fn space_say(&mut self, said: HashMap<VolKey, (PathBuf, u64, u32)>) {
        let gap = self.sh.cfg().space_notice_every;
        let now = Instant::now();
        let mut said: Vec<_> = said.into_iter().collect();
        said.sort_unstable_by_key(|(k, _)| *k);
        for (k, (path, free, waiting)) in said {
            if self.space_told.get(&k).is_some_and(|at| now.saturating_duration_since(*at) < gap) {
                continue;
            }
            self.space_told.insert(k, now);
            self.sh.emit(EngineEvent::SpaceLow { volume: crate::space::volume_name(&path), free, waiting });
        }
    }

    /// Keep the look going while anything downloads or waits for room (called by `replan`).
    pub(super) fn arm_space_check(&mut self) {
        // Ready downloads not admitted yet are looked at too: a word to the actor that could not be sent is sent again.
        let any = !self.space_held.is_empty()
            || self.table.values().any(|e| e.cold.wants_slot() && e.live.as_ref().is_some_and(|l| l.admitted || l.ready));
        if any {
            let every = self.sh.cfg().space_check;
            self.schedule_after(every, Job::SpaceCheck);
        }
    }

    /// The row's words while held for space.
    pub(super) fn space_note(&self, id: &TorrentId) -> Option<String> {
        self.space_held.get(id).map(Shortfall::to_string)
    }

    /// The exact need of a choice: the bytes of the wanted files not verified yet, with `raw` as the new priorities.
    /// Without resume data (a torrent never started) every byte of the chosen files.
    pub(super) fn need_with(&self, id: &TorrentId, mi: &seedwell_metainfo::Metainfo, raw: &[u8]) -> u64 {
        let chosen = crate::organize::wanted_bytes(mi, raw);
        let Some(e) = self.table.get(id) else { return chosen };
        let from_resume = self.wanted_missing_bytes(id, mi, raw);
        // A running actor counts newer than its stored resume data: what it misses now plus the files added.
        let live = e.live.is_some().then(|| {
            let old: Vec<u8> = e.cold.file_prios.as_deref().map(<[u8]>::to_vec).unwrap_or_default();
            let added: u64 = mi
                .files()
                .filter(|f| !f.is_padding())
                .filter(|f| old.get(f.index).copied().unwrap_or(2) == 0 && raw.get(f.index).copied().unwrap_or(2) > 0)
                .map(|f| f.length)
                .sum();
            need_of(&e.cold) + added
        });
        [Some(chosen), from_resume, live].into_iter().flatten().min().unwrap_or(chosen)
    }

    /// The space rule for new priorities `raw` of `id` (a choice, files ticked): `Err` with the words when what it
    /// would then need could not fit even with no other download running. Less to download is always allowed; a held
    /// torrent's choice is always checked.
    ///
    /// `on_disk`: some of the chosen files are at their destination already (`space::chosen_on_disk`). A held torrent
    /// never verified is then let through (cross-seeding): verifying writes nothing, and its admission at `Ready`
    /// decides with what it really misses.
    pub(super) fn space_gate(&mut self, id: &TorrentId, mi: &seedwell_metainfo::Metainfo, raw: &[u8], on_disk: bool) -> Result<u64, String> {
        let Some(e) = self.table.get(id) else { return Ok(0) };
        let held = e.cold.awaiting();
        let unverified = e.cold.has2(G_UNVERIFIED);
        let now = need_of(&e.cold);
        let need = self.need_with(id, mi, raw);
        if (!held && need <= now) || (held && unverified && on_disk) {
            return Ok(need);
        }
        let reserved = Reserved::new();
        match self.space_verdict(id, need, &reserved, true) {
            Ok(()) => Ok(need),
            Err(s) if held => Err(format!("{s}: pick what to download, or cancel the add")),
            Err(s) => Err(format!("{s}: the files stay as they were")),
        }
    }

    /// A held torrent about to start as it is (its countdown over, Start Now): could what it wants ever fit, with no
    /// other download running? `Err` with the reason when not: it stays held for a choice.
    pub(super) fn space_alone(&mut self, id: &TorrentId) -> Result<(), Shortfall> {
        let Some(need) = self.table.get(id).filter(|e| e.cold.has_metadata()).map(|e| need_of(&e.cold)) else { return Ok(()) };
        self.space_verdict(id, need, &Reserved::new(), true)
    }
}
