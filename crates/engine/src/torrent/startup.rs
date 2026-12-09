//! Loading, validating and (if needed) rechecking a torrent before it serves peers.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use seedwell_metainfo::Metainfo;
use seedwell_storage::{
    FileFingerprint, FilePath, FileSpec, FileStatus, Layout, Location, Mode, RecheckOptions,
    TorrentConfig,
};
use seedwell_wire::Bitfield;

use super::{Meta, ReadyInfo, Torrent, TorrentCmd, TorrentMsg, TorrentReport};
use crate::peer::{DiskCtx, SharedHave};
use crate::persist::{Placement, ResumeRecord};
use crate::picker::{Picker, piece_priorities};

/// How startup ended.
pub(super) enum Flow {
    Run,
    Exit,
}

/// Why a torrent could not start.
pub(super) enum Fail {
    /// Data is gone (unplugged volume, deleted files): nothing is rewritten.
    Missing(String),
    /// The disk refuses writes (full, read-only, not permitted): may clear by itself.
    Blocked(String),
    /// Anything else.
    Error(String),
}

impl Fail {
    /// A storage error as a start-up failure, decided by the error, never by its words: a missing file, folder or
    /// volume (an unplugged disk, a network drive that cannot be reached) waits for it; a disk that refuses writes
    /// waits for room; anything else is an error until the user acts.
    pub(super) fn storage(e: seedwell_storage::StorageError) -> Self {
        use crate::peer::FaultKind;
        match crate::peer::fault_kind(&e) {
            FaultKind::Missing => Fail::Missing(e.to_string()),
            FaultKind::Blocked => Fail::Blocked(e.to_string()),
            FaultKind::Other => Fail::Error(e.to_string()),
        }
    }

    /// An I/O error outside storage (settling a file's two names, creating empty files) the same way: a volume that
    /// cannot be reached waits for it, a disk that refuses writes waits for room.
    pub(super) fn io(e: std::io::Error) -> Self {
        use crate::peer::FaultKind;
        if seedwell_platform::fs::is_unreachable_volume(&e) {
            return Fail::Missing(format!("the save location is not available ({e})"));
        }
        let m = e.to_string();
        match crate::peer::fault_kind_of_text(&m) {
            FaultKind::Blocked => Fail::Blocked(m),
            _ => Fail::Error(m),
        }
    }
}

/// Inputs of startup that are not needed afterwards.
pub(crate) struct StartParams {
    pub resume: Option<ResumeRecord>,
    pub fresh: bool,
    pub force_recheck: bool,
    pub staged: bool,
    pub file_prios: Vec<u8>,
    pub has_metadata: bool,
    pub first: Vec<TorrentMsg>,
    /// Files that exist under two edge names (`edgefix`): settled before anything is trusted.
    pub edge_conflicts: Vec<crate::edgefix::Conflict>,
}

/// Layout for a parsed torrent: multi-file torrents live below a directory named like the torrent.
/// Files with recorded per-file paths get their own absolute path.
pub(crate) fn build_layout(mi: &Metainfo, placement: Option<&Placement>) -> Result<Layout, String> {
    let multi = mi.is_multi_file();
    let files = mi.files().map(|f| {
        let custom = placement.and_then(|p| p.files.get(f.index)).and_then(|d| d.as_ref());
        let path = match custom {
            Some(abs) if !f.is_padding() => FilePath::Absolute(abs.clone()),
            _ => {
                let mut comps: Vec<String> = Vec::new();
                if multi {
                    comps.push(mi.name.to_string());
                }
                comps.extend(f.components().map(str::to_owned));
                FilePath::Relative(comps)
            }
        };
        FileSpec { path, length: f.length, is_padding: f.is_padding() }
    });
    Layout::new(mi.piece_length, mi.total_length, mi.piece_count() as u32, files)
        .map_err(|e| format!("cannot build the file layout: {e:?}"))
}

/// Zero-length files get no piece and so no write; create them so the folder is complete.
fn create_empty_files(mi: &Metainfo, handle: &seedwell_storage::TorrentHandle) -> std::io::Result<()> {
    for f in mi.files() {
        if f.length != 0 || f.is_padding() || f.is_symlink() {
            continue;
        }
        let Ok(p) = handle.file_path(f.index as u32, Location::Final) else { continue };
        if p.exists() {
            continue;
        }
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&p)?;
    }
    Ok(())
}

impl Torrent {
    /// A file exists under its clean name and its hidden one. Check the torrent's pieces against
    /// each and keep the better one (ties keep the recorded path) at the recorded path; the other
    /// is set aside, never deleted. `false`: the actor was told to exit meanwhile.
    async fn settle_edge_conflicts(
        &mut self,
        mi: &Metainfo,
        hashes: &Arc<[u8]>,
        conflicts: &[crate::edgefix::Conflict],
    ) -> Result<bool, Fail> {
        let Some(pl) = self.placement.clone() else { return Ok(true) };
        for c in conflicts {
            let mut other = pl.clone();
            if let Some(f) = other.files.get_mut(c.file) {
                *f = Some(c.alt.clone());
            }
            let mut valid = [0u32; 2];
            for (k, p) in [&pl, &other].into_iter().enumerate() {
                let layout = Arc::new(build_layout(mi, Some(p)).map_err(Fail::Error)?);
                let h = self.sh.disk.add_torrent(
                    layout,
                    TorrentConfig {
                        root: self.save_path.clone(),
                        staging: None,
                        mode: Mode::Seed,
                        location: Location::Final,
                        preallocate: false,
                    },
                );
                let opts = RecheckOptions::new(hashes.clone());
                let cancel = opts.cancel.clone();
                let pending = h.recheck(opts).map_err(Fail::storage)?;
                match self.interruptible(pending).await {
                    None => {
                        cancel.cancel();
                        return Ok(false);
                    }
                    Some(Ok(rep)) => valid[k] = rep.valid,
                    Some(Err(e)) => return Err(Fail::storage(e)),
                }
            }
            crate::edgefix::settle(c, valid[0] >= valid[1]).map_err(Fail::io)?;
        }
        Ok(true)
    }

    /// Await `f`, but stay responsive to shutdown. `None` means the actor must exit.
    pub(super) async fn interruptible<F: Future>(&mut self, f: F) -> Option<F::Output> {
        tokio::pin!(f);
        loop {
            tokio::select! {
                r = &mut f => return Some(r),
                m = self.rx.recv() => match m {
                    None => return None,
                    Some(TorrentMsg::Cmd(TorrentCmd::Shutdown(reply))) => {
                        self.shutting_down = true;
                        let _ = reply.send(self.shutdown_info());
                        return None;
                    }
                    Some(TorrentMsg::AddPeers(v)) => self.offer_peers(v),
                    Some(TorrentMsg::Cmd(TorrentCmd::SetFilePriorities(p))) => {
                        self.pending_prios = Some(p);
                    }
                    Some(TorrentMsg::Cmd(TorrentCmd::Admit(on))) => self.set_admitted(on),
                    Some(TorrentMsg::Cmd(TorrentCmd::SwitchLocation(sw))) => {
                        self.pending_switch = Some(sw);
                    }
                    Some(TorrentMsg::Cmd(TorrentCmd::Detail(reply))) => {
                        let _ = reply.send(self.detail());
                    }
                    Some(TorrentMsg::Incoming(c)) => self.answer_early(c),
                    Some(TorrentMsg::TrackerPeers(v, incomplete)) => {
                        self.no_leechers = incomplete == Some(0);
                        self.offer_peers(v);
                    }
                    // Nothing else can come before the torrent is ready.
                    Some(_) => {}
                }
            }
        }
    }

    pub(super) async fn startup(&mut self) -> Result<Flow, Fail> {
        let Some(mut sp) = self.start.take() else {
            return Err(Fail::Error("torrent started twice".into()));
        };
        let mut first = std::mem::take(&mut sp.first);
        if sp.has_metadata {
            // The peer that woke us gets its answer before the files are looked at.
            for m in std::mem::take(&mut first) {
                match m {
                    TorrentMsg::Incoming(c) => self.answer_early(c),
                    m => first.push(m),
                }
            }
        }
        if !sp.has_metadata {
            self.meta_fetch = Some(super::MetaFetch::new());
            self.after_ready(first).await;
            return Ok(Flow::Run);
        }
        self.live.verifying.store(true, Ordering::Relaxed);
        self.checking = true;
        // At most `STARTUP_SLOTS` torrents load and validate at once; a recheck (which can take
        // minutes) is waited for without holding the slot, so a Cold torrent that wakes for a
        // peer is never queued behind big rechecks.
        let mut slot = match self.interruptible(self.sh.startup_slot()).await {
            None => return Ok(Flow::Exit),
            Some(s) => s,
        };
        if !self.cfg.test_startup_delay.is_zero() && self.interruptible(tokio::time::sleep(self.cfg.test_startup_delay)).await.is_none() {
            return Ok(Flow::Exit);
        }
        let store = self.sh.store.clone();
        let id = self.id;
        let parse = tokio::task::spawn_blocking(move || -> Result<Metainfo, String> {
            let bytes = store
                .load_torrent_file(&id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "the stored .torrent file is missing".to_string())?;
            Metainfo::from_bytes(&bytes).map_err(|e| e.to_string())
        });
        let mi = match self.interruptible(parse).await {
            None => return Ok(Flow::Exit),
            Some(Ok(Ok(mi))) => mi,
            Some(Ok(Err(e))) => return Err(Fail::Error(e)),
            Some(Err(e)) => return Err(Fail::Error(e.to_string())),
        };
        if mi.info_hash.swarm_id() != Some(self.id) {
            return Err(Fail::Error("the stored .torrent does not match its id".into()));
        }
        if mi.piece_count() == 0 {
            return Err(Fail::Error("BitTorrent v2-only torrents are not supported yet".into()));
        }
        let layout = Arc::new(build_layout(&mi, self.placement.as_ref()).map_err(Fail::Error)?);
        let hashes: Arc<[u8]> = Arc::from(mi.piece_hashes());
        if !sp.edge_conflicts.is_empty() && !self.settle_edge_conflicts(&mi, &hashes, &sp.edge_conflicts).await? {
            return Ok(Flow::Exit);
        }
        let piece_count = mi.piece_count() as u32;
        let mut staged = sp.staged;
        let staging_present = self.staging.as_ref().is_some_and(|s| s.is_dir());
        // Staged, but its incomplete folder is gone while the folder holding it is there: either
        // the move finished (the process died before the record said so) or all wanted files of a
        // partial torrent finished and staging had no edge files left to keep. When the folder
        // holding it is not there either (its drive is away, or a network drive cannot be reached),
        // wait for it: looking at the final place would find nothing and download it all again.
        if staged && !sp.fresh && let Some(s) = self.staging.as_ref() && !staging_present {
            if let Some(p) = s.parent().filter(|p| !p.is_dir()) {
                // (Named: the user can tell which drive to connect.) The folder that is missing: the incomplete folder
                // when one is set; else the save folder, which holds the default one.
                let what = if *s == self.save_path.join(".incomplete") { "save" } else { "incomplete" };
                return Err(Fail::Missing(crate::util::folder_away(what, p, false)));
            }
            if s.parent().is_none() {
                return Err(Fail::Missing("the incomplete folder is not available".into()));
            }
            if sp.resume.as_ref().is_some_and(|r| r.complete) {
                staged = false;
            }
        }
        let handle = self.sh.disk.add_torrent(
            layout.clone(),
            TorrentConfig {
                root: self.save_path.clone(),
                staging: self.staging.clone().filter(|_| staged),
                mode: Mode::Download,
                location: Location::Final,
                preallocate: self.cfg.preallocate,
            },
        );

        // A staged torrent that ran before: where each file is, the incomplete folder or, for one a move put there
        // already (a move cut off partway, or finished just before the app quit), its final place. The handle reads,
        // checks and writes each file where it is, also in a recheck.
        let look = if staged && !sp.fresh {
            handle.set_location(Location::Staging);
            let (full, partial) = self.move_journals();
            let pending = handle.look_staged(full, Some(partial)).map_err(Fail::storage)?;
            match self.interruptible(pending).await {
                None => return Ok(Flow::Exit),
                Some(r) => Some(r.map_err(Fail::storage)?),
            }
        } else {
            None
        };
        let mut have: Option<Bitfield> = None;
        let mut trusted_adopted: Vec<bool> = Vec::new();
        let mut fresh_fingerprints = false;
        if let (Some(r), false, false) = (sp.resume.as_ref(), sp.fresh, sp.force_recheck) {
            if staged {
                handle.set_location(Location::Staging);
            }
            have = self.validate_resume(&handle, &layout, r, piece_count, look.as_ref(), staging_present, &mut trusted_adopted).await?;
            if have.is_some() && r.complete {
                self.fps = Some(r.fingerprints.clone());
            }
            if have.is_none() && self.shutting_down {
                return Ok(Flow::Exit);
            }
        }
        if have.is_none() {
            // Fresh add (data may already exist: cross-seeding), forced recheck, or stale resume. A staged torrent
            // that has run before is checked where each file is (`look`: the incomplete folder, which exists, or the
            // final place of a file a move put there), and stays staged: switching it to the final place would leave
            // the files in the incomplete folder behind and download them again (a move cut off partway is finished
            // by the move, whose journal resumes).
            let in_staging = staged && !sp.fresh;
            handle.set_location(if in_staging { Location::Staging } else { Location::Final });
            // The startup slot is not held while waiting for a hashing slot (a Cold torrent that
            // wakes for a peer must not queue behind rechecks).
            slot = None;
            // "Waiting to verify" only while it really waits: a free slot is taken at once.
            let permit = match self.sh.verify_slots.clone().try_acquire_owned() {
                Ok(p) => Some(Some(p)),
                Err(_) => {
                    self.live.verify_wait.store(true, Ordering::Relaxed);
                    let p = self.interruptible(self.sh.verify_slot()).await;
                    self.live.verify_wait.store(false, Ordering::Relaxed);
                    p
                }
            };
            let Some(Some(permit)) = permit else { return Ok(Flow::Exit) };
            let in_use = self.cfg.verify_slots.max(1).saturating_sub(self.sh.verify_slots.available_permits()) as u64;
            self.sh.diag.verify_peak.fetch_max(in_use, Ordering::Relaxed);
            self.sh.diag.rechecks.fetch_add(1, Ordering::Relaxed);
            let opts = RecheckOptions::new(hashes.clone());
            let cancel = opts.cancel.clone();
            let pending = handle.recheck(opts).map_err(Fail::storage)?;
            let rep = match self.interruptible(pending).await {
                None => {
                    cancel.cancel();
                    return Ok(Flow::Exit);
                }
                Some(Ok(rep)) => rep,
                Some(Err(e)) => return Err(Fail::storage(e)),
            };
            drop(permit);
            let mut bf = Bitfield::new(piece_count);
            for i in rep.have.iter_ones() {
                bf.set(i);
            }
            if let Some(look) = &look {
                Self::keep_adopted(&handle, &layout, look, &mut bf);
            }
            if staged && !in_staging {
                if rep.valid == 0 {
                    handle.set_location(Location::Staging);
                } else {
                    // Data already lives at its final place: keep working there.
                    staged = false;
                    handle.set_paths(self.save_path.clone(), None);
                }
            }
            fresh_fingerprints = true;
            have = Some(bf);
            self.resume_dirty = true;
        }
        if !fresh_fingerprints && let Some(look) = &look && look.adopting.iter().any(|a| *a) {
            // Accepted without a recheck: keep files we trusted as already-placed when staging was
            // cleanly pruned, and clear any other unjournaled final file so foreign files are never adopted.
            let mut placed = handle.placed();
            for (i, (p, a)) in placed.iter_mut().zip(&look.adopting).enumerate() {
                if *a && !trusted_adopted.get(i).copied().unwrap_or(false) {
                    *p = false;
                }
            }
            handle.set_placed(placed);
        }
        let have = have.unwrap_or_else(|| Bitfield::new(piece_count));
        drop(slot);
        self.live.verifying.store(false, Ordering::Relaxed);
        self.checking = false;
        let complete = have.is_complete();

        // File priorities -> piece priorities.
        let nfiles = layout.file_count();
        let mut file_prio = sp.file_prios.clone();
        file_prio.resize(nfiles, 2);
        let prio = piece_priorities(
            mi.piece_length,
            piece_count,
            (0..nfiles).map(|i| (layout.file_start(i), layout.file_len(i), file_prio[i], layout.file_is_padding(i))),
        );
        let max_open = (self.cfg.write_cache_bytes / mi.piece_length.max(1) as usize).clamp(8, 512);
        let picker = (!complete).then(|| {
            let mut seed = [0u8; 8];
            seed.copy_from_slice(&self.id[8..16]);
            let mut pk = Picker::new(mi.piece_length, mi.total_length, have.clone(), prio, max_open, u64::from_le_bytes(seed));
            pk.set_padding(crate::picker::PiecePadding::new(mi.piece_length, mi.files().map(|f| (f.offset, f.length, f.is_padding()))));
            pk
        });
        let wanted_done = picker.as_ref().is_none_or(Picker::wanted_done);
        let left = mi.total_length - have.iter_ones().map(|i| u64::from(piece_size(&mi, i))).sum::<u64>();

        let shared_have = SharedHave::new(piece_count);
        for i in have.iter_ones() {
            shared_have.set(i);
        }
        let disk_ctx = DiskCtx {
            handle: handle.clone(),
            have: shared_have,
            piece_count,
            piece_len: mi.piece_length,
            total_len: mi.total_length,
            layout: layout.clone(),
        };
        if self.ctx.disk.set(disk_ctx).is_err() {
            return Err(Fail::Error("storage attached twice".into()));
        }
        if complete {
            handle.set_mode(Mode::Seed);
            self.ctx.complete.store(true, Ordering::Relaxed);
        } else {
            handle.attach_hashes(hashes.clone()).map_err(Fail::storage)?;
            // Late duplicate blocks for pieces we already hold must not open fresh buffers.
            handle.set_verified(have.iter_ones());
        }
        if !complete || !staged {
            if !wanted_done {
                handle.ensure_root().map_err(|e| match e {
                    seedwell_storage::StorageError::MissingRoot => {
                        Fail::Missing(crate::util::folder_away("save", &self.save_path, false))
                    }
                    seedwell_storage::StorageError::UnreachableRoot { source } => {
                        Fail::Missing(format!("{} ({source})", crate::util::folder_away("save", &self.save_path, false)))
                    }
                    other => Fail::storage(other),
                })?;
            }
            if !staged {
                create_empty_files(&mi, &handle).map_err(Fail::io)?;
            }
        }

        self.counters.set_left(left);
        self.live.done_bytes.store(mi.total_length - left, Ordering::Relaxed);
        self.live.wanted_done.store(wanted_done, Ordering::Relaxed);
        self.ctx
            .metadata_size
            .store(mi.info_range.len() as u32, Ordering::Relaxed);
        let announce: Vec<Vec<String>> = mi
            .announce_tiers
            .iter()
            .map(|t| t.iter().map(|u| u.to_string()).collect())
            .collect();
        let wanted_length: u64 = (0..nfiles)
            .filter(|&i| !layout.file_is_padding(i) && file_prio[i] > 0)
            .map(|i| layout.file_len(i))
            .sum();
        self.counters.set_wanted_done(picker.as_ref().map_or(wanted_length, |pk| pk.wanted_done_bytes(wanted_length)));
        self.live.wanted_remaining.store(picker.as_ref().map_or(0, Picker::wanted_remaining_bytes), Ordering::Relaxed);
        let wanted_placed = wanted_done
            && (!staged
                || (0..nfiles).all(|i| {
                    layout.file_is_padding(i)
                        || file_prio[i] == 0
                        || handle.is_placed(i)
                }));
        self.partial_finalized_reported = staged && !complete && wanted_placed;
        self.meta = Some(Meta {
            wanted_len: wanted_length,
            layout: layout.clone(),
            comment: mi.comment.as_deref().map(str::to_owned),
            piece_count,
            piece_len: mi.piece_length,
            total_len: mi.total_length,
            file_prio,
            picker,
            hashes: (!complete).then_some(hashes),
            staged,
        });
        self.downloading = !wanted_done && self.download_allowed;

        self.report(TorrentReport::Ready(Box::new(ReadyInfo {
            name: mi.name.to_string(),
            total_length: mi.total_length,
            wanted_length,
            piece_length: mi.piece_length,
            private: mi.private,
            complete,
            wanted_done,
            announce,
            staged,
            wanted_placed,
        })));
        if fresh_fingerprints && complete {
            self.spawn_fingerprints();
        }
        self.live.ready.store(true, Ordering::Release);
        self.after_ready(first).await;
        Ok(Flow::Run)
    }

    /// The move's journals in the incomplete folder: the whole torrent's, and a partial move's (some files skipped).
    pub(super) fn move_journals(&self) -> (std::path::PathBuf, std::path::PathBuf) {
        let staging = self.staging.clone().unwrap_or_else(|| self.save_path.join(".incomplete"));
        let hex = crate::util::hex(&self.id);
        (staging.join(format!("{hex}.journal")), staging.join(format!("{hex}.p.journal")))
    }

    /// After a recheck: a file found only at its final place, without a journal saying the move put it there, is kept
    /// there only when every piece of it verified (it is this torrent's: the move finished before the app could say
    /// so). Otherwise it is someone else's: it is looked for in the incomplete folder again, never read, written over or
    /// adopted by the move, and the pieces it touches are downloaded there.
    fn keep_adopted(handle: &seedwell_storage::TorrentHandle, layout: &Layout, look: &seedwell_storage::StagedLook, bf: &mut Bitfield) {
        let mut placed = handle.placed();
        let mut changed = false;
        for i in (0..layout.file_count()).filter(|&i| look.adopting.get(i).copied().unwrap_or(false)) {
            if layout.pieces_of_file(i).all(|p| bf.has(p)) {
                continue;
            }
            if let Some(x) = placed.get_mut(i) {
                *x = false;
            }
            changed = true;
            for p in layout.pieces_of_file(i) {
                bf.clear(p);
            }
        }
        if changed {
            handle.set_placed(placed);
        }
    }

    /// Which files are not at the handle's location. `None`: the actor must exit.
    async fn missing_files(&mut self, handle: &seedwell_storage::TorrentHandle) -> Result<Option<Vec<bool>>, Fail> {
        let pending = handle.check_files(Vec::new()).map_err(Fail::storage)?;
        let Some(rep) = self.interruptible(pending).await else { return Ok(None) };
        Ok(Some(rep.map_err(Fail::storage)?.status.iter().map(|s| *s == FileStatus::Missing).collect()))
    }

    /// Resume data accepted? `Ok(None)` means "recheck instead".
    #[allow(clippy::too_many_arguments)]
    async fn validate_resume(
        &mut self,
        handle: &seedwell_storage::TorrentHandle,
        layout: &Arc<Layout>,
        r: &ResumeRecord,
        piece_count: u32,
        look: Option<&seedwell_storage::StagedLook>,
        staging_present: bool,
        trusted_adopted: &mut Vec<bool>,
    ) -> Result<Option<Bitfield>, Fail> {
        use seedwell_storage::StagedFile;
        let nfiles = layout.file_count();
        if let (true, Some(look)) = (r.complete, look) {
            // A finished download whose files have not all moved yet (its move failed, its drive was away, the app
            // quit first): it has no fingerprints before the move. Trust the record, as for a download in progress,
            // when every file is in the incomplete folder at its full length or, at its full length, at the final
            // place a move journal says the move put it; the move (whose journal resumes) puts the rest in place. A
            // file in neither place is missing data, as for any finished torrent: never rehashed or downloaded again
            // by itself. Anything else (a file of the wrong length, one at the final place no journal accounts for)
            // is rechecked where it is.
            if let Some(i) = (0..nfiles).find(|&i| look.files.get(i) == Some(&StagedFile::Missing)) {
                return Err(Fail::Missing(format!("file {} is missing", display_path(layout, i))));
            }
            if look.files.contains(&StagedFile::Unsure) {
                return Ok(None);
            }
            let mut bf = Bitfield::new(piece_count);
            bf.set_all();
            return Ok(Some(bf));
        }
        if r.complete {
            let fps: Vec<Option<FileFingerprint>> = r
                .fingerprints
                .iter()
                .map(|f| f.as_ref().and_then(|b| FileFingerprint::from_bytes(&b[..])))
                .collect();
            if fps.len() != nfiles {
                return Ok(None);
            }
            let pending = handle.check_files(fps).map_err(Fail::storage)?;
            let Some(rep) = self.interruptible(pending).await else {
                self.shutting_down = true;
                return Ok(None);
            };
            let rep = rep.map_err(Fail::storage)?;
            let mut modified = false;
            for (i, st) in rep.status.iter().enumerate() {
                let empty = layout.file_len(i) == 0;
                match st {
                    FileStatus::Ok => {}
                    FileStatus::Missing if empty => {}
                    FileStatus::NoRecord if empty => {}
                    FileStatus::Missing => {
                        return Err(Fail::Missing(format!("file {} is missing", display_path(layout, i))));
                    }
                    _ => modified = true,
                }
            }
            if modified {
                return Ok(None);
            }
            let mut bf = Bitfield::new(piece_count);
            bf.set_all();
            return Ok(Some(bf));
        }
        let Ok(bf) = Bitfield::from_wire(&r.bitfield, piece_count) else {
            return Ok(None);
        };
        if let Some(look) = look {
            trusted_adopted.resize(nfiles, false);
            let pl_u64 = u64::from(layout.piece_length().max(1));
            for (i, trusted) in trusted_adopted.iter_mut().enumerate().take(nfiles) {
                let len = layout.file_len(i);
                if len == 0 {
                    if !staging_present
                        && look.adopting.get(i).copied().unwrap_or(false)
                        && look.final_lens.get(i).copied().flatten() == Some(0)
                    {
                        *trusted = true;
                    }
                    continue;
                }
                if !layout.pieces_of_file(i).any(|p| bf.has(p)) {
                    continue;
                }
                match look.files.get(i).copied() {
                    Some(StagedFile::Placed | StagedFile::Staged) => {}
                    Some(StagedFile::Unsure) => {
                        // A shrunk boundary-only edge file in staging (written by Clear Disabled):
                        // valid if its length covers every verified piece slice inside this file.
                        let f_start = layout.file_start(i);
                        let max_verified_end = layout
                            .pieces_of_file(i)
                            .filter(|&p| bf.has(p))
                            .map(|p| ((u64::from(p) + 1) * pl_u64).min(f_start + len) - f_start)
                            .max()
                            .unwrap_or(0);
                        let shrunk_edge_ok = look
                            .staged_lens
                            .get(i)
                            .copied()
                            .flatten()
                            .is_some_and(|l| l > 0 && l >= max_verified_end);
                        // A finished wanted file of a partial torrent whose staging folder was
                        // pruned because no edge files remained: present at Final at full length
                        // with all its pieces verified.
                        let pruned_placed_ok = !staging_present
                            && look.adopting.get(i).copied().unwrap_or(false)
                            && look.final_lens.get(i).copied().flatten() == Some(len)
                            && layout.pieces_of_file(i).all(|p| bf.has(p));
                        if pruned_placed_ok {
                            *trusted = true;
                        } else if !shrunk_edge_ok {
                            return Ok(None);
                        }
                    }
                    _ => return Ok(None),
                }
            }
            return Ok(Some(bf));
        }
        let Some(missing) = self.missing_files(handle).await? else {
            self.shutting_down = true;
            return Ok(None);
        };
        for (i, gone) in missing.iter().enumerate() {
            if *gone
                && layout.file_len(i) > 0
                && layout.pieces_of_file(i).any(|p| bf.has(p))
            {
                // Pieces we claim to have lived in a file that is gone.
                return Ok(None);
            }
        }
        Ok(Some(bf))
    }

    /// Fingerprint the files (size + mtime) in the background and send them back as resume data.
    pub(super) fn spawn_fingerprints(&self) {
        let Some(d) = self.ctx.disk.get() else { return };
        let Ok(p) = d.handle.fingerprints() else { return };
        let tx = self.tx.clone();
        tokio::spawn(async move {
            if let Ok(v) = p.await {
                let enc = v.into_iter().map(|f| f.map(|f| f.to_bytes())).collect();
                let _ = tx.send(TorrentMsg::Fingerprints(enc)).await;
            }
        });
    }

}

fn piece_size(mi: &Metainfo, i: u32) -> u32 {
    mi.piece_size(i as usize).unwrap_or(0)
}

pub(super) fn display_path(layout: &Layout, i: usize) -> String {
    match layout.file_path(i) {
        seedwell_storage::PathRef::Relative(p) | seedwell_storage::PathRef::Absolute(p) => p.to_string_lossy().into_owned(),
    }
}
