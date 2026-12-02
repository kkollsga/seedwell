//! The space rule (SPEC §7.3, *Disk space*): a torrent downloads, or takes more wanted files, only when what it still
//! has to download fits where it writes.
//!
//! *What it still has to download* is the bytes of its wanted pieces that are not verified yet, padding aside (BEP 47
//! padding is never written). *Fits* means: the free space of the volume, less what every other running download on
//! that volume still needs (so that two downloads that each fit alone never fill the disk together), less [`RESERVE`]
//! (the margin a move keeps too). A torrent that writes to two volumes (a staging folder elsewhere) must fit on both.
//! Free space that cannot be read (some network volumes) does not hold anything back.
//!
//! The session applies the rule (`session/space.rs`); this module holds the numbers, the words and a cache of free
//! space by volume, so that every torrent on a volume costs one `statvfs` every few seconds at most.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::util::human_bytes;

/// Bytes always left free on a volume: the margin moving a torrent keeps (`seedwell_storage::DEFAULT_RESERVE`).
pub const RESERVE: u64 = seedwell_storage::DEFAULT_RESERVE;

/// [`RESERVE`] in the words the texts use.
pub const RESERVE_WORDS: &str = "1 GB";

/// The room on one volume, as one torrent sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Room {
    /// Free bytes on the volume.
    pub free: u64,
    /// What the other running downloads on the volume still need.
    pub others: u64,
}

impl Room {
    /// What the torrent may still take: the free space less the reserve and the other downloads.
    pub fn usable(&self) -> u64 {
        self.alone().saturating_sub(self.others)
    }

    /// What it could take with no other download: the free space less the reserve.
    pub fn alone(&self) -> u64 {
        self.free.saturating_sub(RESERVE)
    }
}

/// Why a torrent does not download: what it needs and the room it has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shortfall {
    /// Bytes it still has to download.
    pub need: u64,
    /// The room on the volume that is too small.
    pub room: Room,
}

impl Shortfall {
    /// It would not fit even with no other download running: waiting for them changes nothing.
    pub fn even_alone(&self) -> bool {
        self.need > self.room.alone()
    }
}

/// The row's words, and a refusal's: "Not enough space: 3.0 GB still to download, 2.5 GB free (1 GB stays free)";
/// with other downloads on the volume "(1.2 GB for other downloads, 1 GB stays free)". Starts with "Not enough
/// space", which the row's short label reads as "Disk full".
impl fmt::Display for Shortfall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Not enough space: {} still to download, {} free (", human_bytes(self.need), human_bytes(self.room.free))?;
        if self.room.others > 0 {
            write!(f, "{} for other downloads, ", human_bytes(self.room.others))?;
        }
        write!(f, "{RESERVE_WORDS} stays free)")
    }
}

/// The rule: `need` bytes against the room on each volume the torrent writes to (volumes whose free space is unknown
/// are left out). Nothing to download always fits.
pub fn verdict(need: u64, rooms: &[Room]) -> Result<(), Shortfall> {
    if need == 0 {
        return Ok(());
    }
    match rooms.iter().find(|r| need > r.usable()) {
        Some(r) => Err(Shortfall { need, room: *r }),
        None => Ok(()),
    }
}

/// "Not enough space for all of it (25 MB free, not counting the 1 GB kept free): pick what to download, or cancel
/// the add": why the default of a held torrent that does not fit has nothing to start. `room` is the free space less
/// the reserve, as the chooser shows it.
pub fn not_enough_space_text(room: u64) -> String {
    format!(
        "Not enough space for all of it ({} free, not counting the {RESERVE_WORDS} kept free): pick what to download, or cancel the add",
        human_bytes(room)
    )
}

/// What a volume is called in the notice of downloads that stopped for room: the name of a mounted volume
/// (`/Volumes/Data` is "Data"), a Windows drive ("C:"), else the folder's own name.
pub fn volume_name(folder: &Path) -> String {
    use std::path::Component;
    if let Some(mp) = seedwell_storage::volume_mount_point(folder) {
        return mp.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    }
    if let Some(Component::Prefix(p)) = folder.components().next() {
        return p.as_os_str().to_string_lossy().into_owned();
    }
    folder.file_name().map_or_else(|| "the disk".into(), |n| n.to_string_lossy().into_owned())
}

/// The notice that `waiting` downloads stopped because `volume` is nearly full (`free` bytes left): its title and body.
/// Said once per volume per 30 minutes ([`crate::EngineEvent::SpaceLow`]); the rows say the rest.
pub fn paused_notice(volume: &str, free: u64, waiting: u32) -> (String, String) {
    let (who, verb, they, self_) =
        if waiting == 1 { ("1 download".to_owned(), "waits", "It continues", "itself") } else { (format!("{waiting} downloads"), "wait", "They continue", "themselves") };
    (
        "Downloads paused: disk almost full".into(),
        format!("{who} {verb} for room on {volume} ({} free). {they} by {self_} when there is space.", human_bytes(free)),
    )
}

/// The free space for a torrent alone at `paths` (its destination and staging root): the smallest known, less the
/// reserve. `None` when none is known. Blocking (`statvfs`); for the chooser and the add's plan, off the actor.
pub(crate) fn room_alone(override_free: Option<u64>, paths: &[&Path]) -> Option<u64> {
    let free = match override_free {
        Some(v) => Some(v),
        None => paths.iter().filter_map(|p| seedwell_storage::available_space(p).ok()).min(),
    };
    free.map(|f| Room { free: f, others: 0 }.alone())
}

/// Is any of the files `prios` chooses already at its destination (a torrent added for data it has: cross-seeding)?
/// The 64 biggest chosen files are looked at, one `stat` each. Blocking: off the session. A held torrent with data
/// there starts without the up-front refusal: verifying writes nothing, and its admission at `Ready` decides with what
/// it really misses.
pub(crate) fn chosen_on_disk(store: &dyn crate::persist::Store, id: &crate::api::TorrentId, save: &Path, placed: bool, prios: &[u8]) -> bool {
    let Ok(Some(bytes)) = store.load_torrent_file(id) else { return false };
    let Ok(mi) = seedwell_metainfo::Metainfo::from_bytes(&bytes) else { return false };
    let placement = if placed { store.load_placement(id).ok().flatten() } else { None };
    let mut files: Vec<(u64, PathBuf)> = mi
        .files()
        .filter(|f| !f.is_padding() && f.length > 0 && prios.get(f.index).copied().unwrap_or(2) > 0)
        .map(|f| {
            let custom = placement.as_ref().and_then(|p| p.files.get(f.index).cloned().flatten());
            (f.length, custom.unwrap_or_else(|| crate::organize::source_path(save, &mi, f.path)))
        })
        .collect();
    files.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
    files.truncate(64);
    files.iter().any(|(_, p)| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() > 0))
}

/// Which pool of free space a folder draws on (`seedwell_storage::space_pool_of_nearest_existing`): the volume, or on
/// the Mac the APFS container all its volumes share. Reservations are summed per pool.
pub(crate) type VolKey = u64;

/// How long a folder's pool is trusted.
const KEY_FOR: Duration = Duration::from_secs(30);
/// How long a pool's free space is trusted. The session's look at running downloads comes every few seconds; this
/// keeps every torrent of one volume at one `statvfs` between looks.
pub(crate) const FREE_FOR: Duration = Duration::from_secs(2);
/// The longest the session waits for one look at a volume. A network volume that does not answer (a hung SMB or NFS
/// `statvfs`) costs this once: its look goes on apart, and until it answers the volume's last answer is used, or none
/// (free space unknown, which holds nothing back). The engine is never held up for longer.
pub(crate) const LOOK_WAIT: Duration = Duration::from_millis(300);

/// One cached answer about a volume, and the look still under way when the last one took too long.
struct Look<T> {
    last: Option<(T, Instant)>,
    waiting: Option<std::sync::mpsc::Receiver<T>>,
}

impl<T> Default for Look<T> {
    fn default() -> Self {
        Self { last: None, waiting: None }
    }
}

impl<T: Clone + Send + 'static> Look<T> {
    /// The answer, at most `max_age` old when it can be had within [`LOOK_WAIT`]; else the last one, else `None`. A
    /// look that is still under way is never waited for again.
    fn get(&mut self, max_age: Duration, look: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        let now = Instant::now();
        if let Some(rx) = &self.waiting {
            match rx.try_recv() {
                Ok(v) => {
                    self.last = Some((v, now));
                    self.waiting = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return self.last.as_ref().map(|l| l.0.clone()),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.waiting = None,
            }
        }
        if let Some((v, at)) = &self.last
            && now.saturating_duration_since(*at) < max_age
        {
            return Some(v.clone());
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let job = move || {
            let _ = tx.send(look());
        };
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => drop(rt.spawn_blocking(job)),
            Err(_) => drop(std::thread::spawn(job)),
        }
        match rx.recv_timeout(LOOK_WAIT) {
            Ok(v) => {
                self.last = Some((v.clone(), Instant::now()));
                Some(v)
            }
            Err(_) => {
                self.waiting = Some(rx);
                self.last.as_ref().map(|l| l.0.clone())
            }
        }
    }
}

/// How a pool and its free space are found: the storage layer's, or a test's.
type LookFn = fn(&Path) -> std::io::Result<u64>;

/// Pools and their free space, cached, each look bounded by [`LOOK_WAIT`]. With the test hook `free_space_override`
/// every folder is in one pool with that much free, and nothing is looked up.
pub(crate) struct Volumes {
    keys: HashMap<PathBuf, Look<Option<VolKey>>>,
    free: HashMap<VolKey, Look<Option<u64>>>,
    pool_of: LookFn,
    free_of: LookFn,
}

impl Default for Volumes {
    fn default() -> Self {
        Self::with(seedwell_storage::space_pool_of_nearest_existing, seedwell_storage::available_space)
    }
}

impl Volumes {
    fn with(pool_of: LookFn, free_of: LookFn) -> Self {
        Self { keys: HashMap::new(), free: HashMap::new(), pool_of, free_of }
    }

    /// The pool of `p` (`None`: not known, nothing is checked there).
    pub fn key(&mut self, override_free: Option<u64>, p: &Path) -> Option<VolKey> {
        if override_free.is_some() {
            return Some(0);
        }
        if self.keys.len() > 4096 {
            self.keys.clear();
        }
        let (f, path) = (self.pool_of, p.to_path_buf());
        self.keys.entry(p.to_path_buf()).or_default().get(KEY_FOR, move || f(&path).ok()).flatten()
    }

    /// Free bytes in pool `k`, which holds `p`, looked at again when the last look is older than `max_age`.
    pub fn free(&mut self, override_free: Option<u64>, k: VolKey, p: &Path, max_age: Duration) -> Option<u64> {
        if override_free.is_some() {
            return override_free;
        }
        let (f, path) = (self.free_of, p.to_path_buf());
        self.free.entry(k).or_default().get(max_age, move || f(&path).ok()).flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1_000_000_000;

    /// The rule's arithmetic: the reserve and the other downloads come off the free space; nothing to download fits
    /// anywhere; an unknown volume holds nothing back. Fails when the reserve or the others are not counted.
    #[test]
    fn the_reserve_and_the_other_downloads_come_off_the_free_space() {
        let room = Room { free: 5 * GB, others: 2 * GB };
        assert_eq!(room.usable(), 5 * GB - RESERVE - 2 * GB);
        assert!(verdict(room.usable(), &[room]).is_ok());
        let s = verdict(room.usable() + 1, &[room]).unwrap_err();
        assert!(!s.even_alone(), "it fits once the others are done");
        assert!(verdict(5 * GB - RESERVE + 1, &[Room { free: 5 * GB, others: 0 }]).unwrap_err().even_alone());
        assert!(verdict(0, &[Room { free: 0, others: 9 * GB }]).is_ok(), "nothing left to download");
        assert!(verdict(100 * GB, &[]).is_ok(), "free space unknown");
        // Two volumes: the smaller room decides.
        let small = Room { free: 2 * GB, others: 0 };
        assert_eq!(verdict(GB, &[Room { free: 9 * GB, others: 0 }, small]).unwrap_err().room, small);
    }

    fn hangs(_: &Path) -> std::io::Result<u64> {
        std::thread::sleep(Duration::from_secs(3));
        Ok(5 * GB)
    }

    fn quick(_: &Path) -> std::io::Result<u64> {
        Ok(7)
    }

    /// A volume whose `statvfs` does not answer (a hung network share) holds the session up for at most
    /// [`LOOK_WAIT`], once: after that its free space is unknown (which holds nothing back) until the look answers,
    /// and no second look is started meanwhile. Fails when a look is waited for until it answers.
    #[test]
    fn a_volume_that_does_not_answer_is_waited_for_once_and_briefly() {
        let mut v = Volumes::with(quick, hangs);
        let p = Path::new("/net/share");
        let k = v.key(None, p).unwrap();
        let at = Instant::now();
        assert_eq!(v.free(None, k, p, FREE_FOR), None, "unknown while it does not answer");
        assert!(at.elapsed() < Duration::from_millis(1500), "waited {:?}", at.elapsed());
        let at = Instant::now();
        assert_eq!(v.free(None, k, p, FREE_FOR), None);
        assert!(at.elapsed() < Duration::from_millis(100), "the look under way is not waited for again: {:?}", at.elapsed());
        let end = Instant::now() + Duration::from_secs(20);
        while v.free(None, k, p, FREE_FOR).is_none() {
            assert!(Instant::now() < end, "its answer is used once it comes");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// The notice names the volume, the free space and how many downloads wait, and speaks of one download in the
    /// singular. Fails when the count or the volume is left out, or "1 downloads wait" comes out.
    #[test]
    fn the_notice_names_the_volume_the_room_and_the_count() {
        let (t, b) = paused_notice("Data", 900_000_000, 3);
        assert_eq!(t, "Downloads paused: disk almost full");
        assert_eq!(b, "3 downloads wait for room on Data (900 MB free). They continue by themselves when there is space.");
        let (_, b) = paused_notice("Data", 900_000_000, 1);
        assert_eq!(b, "1 download waits for room on Data (900 MB free). It continues by itself when there is space.");
        assert_eq!(volume_name(Path::new("/Volumes/Data/Torrents/x")), "Data");
        assert_eq!(volume_name(Path::new("/Users/me/Downloads")), "Downloads");
    }

    /// The words name what is missing, the free space, the other downloads when there are any, and the reserve: a row
    /// that says "2.5 GB free" for a 2 GB download must say why that is not enough.
    #[test]
    fn the_words_say_what_is_needed_and_what_is_kept() {
        let s = Shortfall { need: 3 * GB, room: Room { free: 2_500_000_000, others: 0 } }.to_string();
        // "Not enough space" first: the row's short label ("Disk full") is read from it.
        assert!(s.starts_with("Not enough space") && s.contains("3.0 GB still to download") && s.contains("2.5 GB free"), "{s}");
        assert!(s.contains("1 GB stays free") && !s.contains("other downloads"), "{s}");
        let s = Shortfall { need: 3 * GB, room: Room { free: 5 * GB, others: 1_200_000_000 } }.to_string();
        assert!(s.contains("1.2 GB for other downloads"), "{s}");
        assert!(not_enough_space_text(25_000_000).starts_with("Not enough space for all of it (25 MB free"));
        // The reserve in words is the reserve in bytes, to the GB.
        assert_eq!((RESERVE as f64 / GB as f64).round(), 1.0);
    }
}
