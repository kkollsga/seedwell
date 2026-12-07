//! Global download/upload limiter with priority classes (SPEC 7.3, ENGINE.md 2).
//!
//! A token bucket per direction, split into three class buckets (High / Normal / Low) with
//! weights 4 : 2 : 1. Tokens are produced at the configured rate and shared by weight among the
//! classes that asked for bandwidth in the last second, so an idle class never wastes its share
//! and a saturated limit divides 4 : 2 : 1 between busy classes.
//!
//! Callers *reserve* a budget before moving bytes and *refund* whatever a short read did not use.
//! Because no peer reads or sends without a grant from the bucket, total throughput across any
//! number of peers cannot exceed the configured limit (the older post-read debt model capped waits
//! at 5 s, so dozens of peers reading 64–128 KiB apiece broke the limit and drove debt to -inf).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::api::Priority;

/// Transfer direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    /// Bytes received.
    Down,
    /// Bytes sent.
    Up,
}

/// Answer of a reservation request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reserve {
    /// Allowed to move up to this many bytes now (`>= 1`).
    Grant(usize),
    /// Bucket has no room for a chunk right now; retry after this duration.
    Wait(Duration),
}

const CLASSES: usize = 3;
const WEIGHTS: [f64; CLASSES] = [4.0, 2.0, 1.0];
/// A class that has not asked for bandwidth for this long stops receiving a share.
const ACTIVE_WINDOW: Duration = Duration::from_millis(1000);
/// Longest wakeup delay handed out: shorter than `ACTIVE_WINDOW` so a waiting class keeps its share
/// and a raised or removed limit takes effect quickly.
const MAX_WAIT: Duration = Duration::from_millis(500);
const MIN_WAIT: Duration = Duration::from_millis(2);

/// Burst capacity for `rate` bytes/s: 250 ms of rate (smooth on coarse OS timers without multi-MB
/// spikes), with a floor large enough for at least one block.
fn burst_for(rate: u64) -> f64 {
    (rate as f64 * 0.25).max(32.0 * 1024.0)
}

#[derive(Clone, Copy, Debug)]
struct Bucket {
    tokens: f64,
    last_demand: Option<Instant>,
    /// Next staggered wakeup instant for peers waiting on this bucket (avoids thundering herds).
    next_wakeup: Option<Instant>,
}

impl Bucket {
    fn empty() -> Self {
        Self { tokens: 0.0, last_demand: None, next_wakeup: None }
    }

    fn schedule_wait(&mut self, now: Instant, need: f64, chunk: f64, share: f64) -> Duration {
        let rate = share.max(1.0);
        let base = Duration::from_secs_f64((need / rate).clamp(MIN_WAIT.as_secs_f64(), MAX_WAIT.as_secs_f64()));
        let step = Duration::from_secs_f64((chunk / rate).clamp(0.001, 0.25));
        let earliest = now + base;
        let max_at = now + MAX_WAIT;
        let slot = self.next_wakeup.map_or(earliest, |w| w.max(earliest)).min(max_at);
        self.next_wakeup = Some((slot + step).min(max_at));
        slot.saturating_duration_since(now).max(MIN_WAIT)
    }
}

#[derive(Debug)]
struct Direction {
    /// Bytes per second; 0 = unlimited.
    rate: u64,
    last_refill: Option<Instant>,
    buckets: [Bucket; CLASSES],
}

impl Direction {
    fn new(rate: Option<u64>) -> Self {
        Self {
            rate: rate.unwrap_or(0),
            last_refill: None,
            buckets: [Bucket::empty(); CLASSES],
        }
    }

    fn set_rate(&mut self, rate: Option<u64>) {
        let r = rate.unwrap_or(0);
        self.rate = r;
        if r == 0 {
            self.last_refill = None;
            self.buckets = [Bucket::empty(); CLASSES];
            return;
        }
        let cap = burst_for(r);
        for b in &mut self.buckets {
            if b.tokens > cap {
                b.tokens = cap;
            }
            b.next_wakeup = None;
        }
    }

    fn active_weight(&self, now: Instant, also: usize) -> f64 {
        let mut w = 0.0;
        for (i, b) in self.buckets.iter().enumerate() {
            let busy = i == also
                || b.last_demand
                    .is_some_and(|t| now.saturating_duration_since(t) < ACTIVE_WINDOW);
            if busy {
                w += WEIGHTS[i];
            }
        }
        w
    }

    fn class_cap(&self, class: usize, total_w: f64) -> f64 {
        (burst_for(self.rate) * WEIGHTS[class] / total_w).max(16.0 * 1024.0)
    }

    fn refill(&mut self, now: Instant, charging: usize) {
        let Some(last) = self.last_refill else {
            self.last_refill = Some(now);
            return;
        };
        let dt = now.saturating_duration_since(last).as_secs_f64();
        if dt <= 0.0 {
            return;
        }
        self.last_refill = Some(now);
        let produced = self.rate as f64 * dt;
        let total_w = self.active_weight(now, charging);
        let burst = burst_for(self.rate);
        for (i, (b, w)) in self.buckets.iter_mut().zip(WEIGHTS).enumerate() {
            let busy = i == charging
                || b.last_demand.is_some_and(|t| now.saturating_duration_since(t) < ACTIVE_WINDOW);
            if !busy {
                continue;
            }
            let share = produced * w / total_w;
            let cap = (burst * w / total_w).max(16.0 * 1024.0);
            b.tokens = (b.tokens + share).min(cap);
        }
    }
}

/// Shared limiter. Cheap to clone behind an `Arc`.
#[derive(Debug)]
pub struct RateLimiter {
    down_rate: AtomicU64,
    up_rate: AtomicU64,
    inner: Mutex<[Direction; 2]>,
}

fn class_of(p: Priority) -> usize {
    match p {
        Priority::High => 0,
        Priority::Normal => 1,
        Priority::Low => 2,
    }
}

impl RateLimiter {
    /// New limiter; `None` is unlimited.
    pub fn new(down: Option<u64>, up: Option<u64>) -> Self {
        Self {
            down_rate: AtomicU64::new(down.unwrap_or(0)),
            up_rate: AtomicU64::new(up.unwrap_or(0)),
            inner: Mutex::new([Direction::new(down), Direction::new(up)]),
        }
    }

    /// Change the limits at runtime (alt-speed toggles, settings).
    pub fn set_limits(&self, down: Option<u64>, up: Option<u64>) {
        let mut g = self.lock();
        g[0].set_rate(down);
        g[1].set_rate(up);
        self.down_rate.store(down.unwrap_or(0), Ordering::Relaxed);
        self.up_rate.store(up.unwrap_or(0), Ordering::Relaxed);
    }

    /// Current limit for `dir` in bytes/s (`None` = unlimited). Lock-free.
    pub fn rate(&self, dir: Dir) -> Option<u64> {
        let r = match dir {
            Dir::Down => self.down_rate.load(Ordering::Relaxed),
            Dir::Up => self.up_rate.load(Ordering::Relaxed),
        };
        (r != 0).then_some(r)
    }

    /// Whether `dir` has a limit. Lock-free, for the unlimited fast path.
    pub fn is_limited(&self, dir: Dir) -> bool {
        self.rate(dir).is_some()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, [Direction; 2]> {
        // The state is plain numbers; a poisoned lock is still consistent.
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Reserve up to `want` bytes before moving data (reads, chunked streams). Returns `Grant(n)`
    /// (`1 <= n <= want`) when tokens are available, or `Wait(d)` when the caller must pause
    /// without reading. Call [`Self::refund`] with any unused bytes from a short read.
    pub fn reserve(&self, dir: Dir, priority: Priority, want: usize, now: Instant) -> Reserve {
        let want = want.max(1);
        if !self.is_limited(dir) {
            return Reserve::Grant(want);
        }
        let class = class_of(priority);
        let mut g = self.lock();
        let d = &mut g[dir as usize];
        if d.rate == 0 {
            return Reserve::Grant(want);
        }
        d.refill(now, class);
        let total_w = d.active_weight(now, class);
        let share = d.rate as f64 * WEIGHTS[class] / total_w;
        let cap = d.class_cap(class, total_w);
        let min_grant = want
            .min((share * 0.02).clamp(1024.0, 16.0 * 1024.0) as usize)
            .min(cap as usize)
            .max(1);
        let b = &mut d.buckets[class];
        b.last_demand = Some(now);
        if b.tokens >= min_grant as f64 {
            let grant = (b.tokens.floor() as usize).min(want).max(1);
            b.tokens -= grant as f64;
            b.next_wakeup = None;
            Reserve::Grant(grant)
        } else {
            let need = min_grant as f64 - b.tokens;
            Reserve::Wait(b.schedule_wait(now, need, min_grant as f64, share))
        }
    }

    /// Reserve exactly `want` bytes atomically (e.g. a whole BitTorrent block before queuing it to
    /// send). Never grants a partial chunk.
    pub fn reserve_exact(&self, dir: Dir, priority: Priority, want: usize, now: Instant) -> Reserve {
        let want = want.max(1);
        if !self.is_limited(dir) {
            return Reserve::Grant(want);
        }
        let class = class_of(priority);
        let mut g = self.lock();
        let d = &mut g[dir as usize];
        if d.rate == 0 {
            return Reserve::Grant(want);
        }
        d.refill(now, class);
        let total_w = d.active_weight(now, class);
        let share = d.rate as f64 * WEIGHTS[class] / total_w;
        let cap = d.class_cap(class, total_w);
        let need_at_least = (want as f64).min(cap);
        let b = &mut d.buckets[class];
        b.last_demand = Some(now);
        if b.tokens >= need_at_least {
            b.tokens -= want as f64;
            b.next_wakeup = None;
            Reserve::Grant(want)
        } else {
            let need = need_at_least - b.tokens;
            Reserve::Wait(b.schedule_wait(now, need, want as f64, share))
        }
    }

    /// Return unused bytes from a previous [`Self::reserve`] / [`Self::reserve_exact`].
    pub fn refund(&self, dir: Dir, priority: Priority, unused: usize, now: Instant) {
        if unused == 0 || !self.is_limited(dir) {
            return;
        }
        let class = class_of(priority);
        let mut g = self.lock();
        let d = &mut g[dir as usize];
        if d.rate == 0 {
            return;
        }
        let total_w = d.active_weight(now, class);
        let cap = d.class_cap(class, total_w);
        let b = &mut d.buckets[class];
        b.tokens = (b.tokens + unused as f64).min(cap);
        b.next_wakeup = None;
    }
}

/// A per-torrent or tracker-group cap, applied on top of the global limiter. Uses the same
/// pre-transfer reservation model as [`RateLimiter`].
#[derive(Debug, Default)]
pub struct TorrentLimit {
    /// Bytes per second; 0 = unlimited.
    rate: AtomicU64,
    state: Mutex<SingleBucket>,
}

#[derive(Debug, Default)]
struct SingleBucket {
    tokens: f64,
    last: Option<Instant>,
    next_wakeup: Option<Instant>,
}

impl TorrentLimit {
    /// Set or clear the limit.
    pub fn set(&self, bytes_per_sec: Option<u64>) {
        let r = bytes_per_sec.unwrap_or(0);
        self.rate.store(r, Ordering::Relaxed);
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if r == 0 {
            *g = SingleBucket::default();
        } else {
            let cap = burst_for(r);
            if g.tokens > cap {
                g.tokens = cap;
            }
            g.next_wakeup = None;
        }
    }

    /// Current limit in bytes/s (`None` = unlimited). Lock-free.
    pub fn rate(&self) -> Option<u64> {
        let r = self.rate.load(Ordering::Relaxed);
        (r != 0).then_some(r)
    }

    /// Whether a limit is set (lock-free fast path).
    pub fn is_limited(&self) -> bool {
        self.rate.load(Ordering::Relaxed) != 0
    }

    fn refill(g: &mut SingleBucket, rate: u64, now: Instant) -> f64 {
        let cap = burst_for(rate);
        if let Some(l) = g.last {
            let dt = now.saturating_duration_since(l).as_secs_f64();
            if dt > 0.0 {
                g.tokens = (g.tokens + dt * rate as f64).min(cap);
                g.last = Some(now);
            }
        } else {
            g.last = Some(now);
        }
        cap
    }

    fn schedule_wait(g: &mut SingleBucket, now: Instant, need: f64, chunk: f64, rate: u64) -> Duration {
        let r = (rate as f64).max(1.0);
        let base = Duration::from_secs_f64((need / r).clamp(MIN_WAIT.as_secs_f64(), MAX_WAIT.as_secs_f64()));
        let step = Duration::from_secs_f64((chunk / r).clamp(0.001, 0.25));
        let earliest = now + base;
        let max_at = now + MAX_WAIT;
        let slot = g.next_wakeup.map_or(earliest, |w| w.max(earliest)).min(max_at);
        g.next_wakeup = Some((slot + step).min(max_at));
        slot.saturating_duration_since(now).max(MIN_WAIT)
    }

    /// Reserve up to `want` bytes before moving data.
    pub fn reserve(&self, want: usize, now: Instant) -> Reserve {
        let want = want.max(1);
        let rate = self.rate.load(Ordering::Relaxed);
        if rate == 0 {
            return Reserve::Grant(want);
        }
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let cap = Self::refill(&mut g, rate, now);
        let min_grant = want
            .min((rate as f64 * 0.02).clamp(1024.0, 16.0 * 1024.0) as usize)
            .min(cap as usize)
            .max(1);
        if g.tokens >= min_grant as f64 {
            let grant = (g.tokens.floor() as usize).min(want).max(1);
            g.tokens -= grant as f64;
            g.next_wakeup = None;
            Reserve::Grant(grant)
        } else {
            let need = min_grant as f64 - g.tokens;
            Reserve::Wait(Self::schedule_wait(&mut g, now, need, min_grant as f64, rate))
        }
    }

    /// Reserve exactly `want` bytes atomically.
    pub fn reserve_exact(&self, want: usize, now: Instant) -> Reserve {
        let want = want.max(1);
        let rate = self.rate.load(Ordering::Relaxed);
        if rate == 0 {
            return Reserve::Grant(want);
        }
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let cap = Self::refill(&mut g, rate, now);
        let need_at_least = (want as f64).min(cap);
        if g.tokens >= need_at_least {
            g.tokens -= want as f64;
            g.next_wakeup = None;
            Reserve::Grant(want)
        } else {
            let need = need_at_least - g.tokens;
            Reserve::Wait(Self::schedule_wait(&mut g, now, need, want as f64, rate))
        }
    }

    /// Return unused bytes from a previous reservation.
    pub fn refund(&self, unused: usize) {
        if unused == 0 {
            return;
        }
        let rate = self.rate.load(Ordering::Relaxed);
        if rate == 0 {
            return;
        }
        let cap = burst_for(rate);
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        g.tokens = (g.tokens + unused as f64).min(cap);
        g.next_wakeup = None;
    }
}

/// The shared caps of one favorite tracker (SPEC 7E.4): one bucket per direction for all the
/// torrents of that tracker together. Only favorites that have a limit own one.
#[derive(Debug, Default)]
pub struct GroupBucket {
    /// Download cap shared by the group's torrents.
    pub down: TorrentLimit,
    /// Upload cap shared by the group's torrents.
    pub up: TorrentLimit,
}

impl GroupBucket {
    /// The bucket of `dir`.
    pub fn of(&self, dir: Dir) -> &TorrentLimit {
        match dir {
            Dir::Down => &self.down,
            Dir::Up => &self.up,
        }
    }
}

/// The buckets of all limited favorites, by profile id. An unlimited favorite has no entry, so a
/// library without tracker limits holds an empty map and pays nothing per transfer.
#[derive(Debug, Default)]
pub struct GroupLimits {
    map: Mutex<std::collections::HashMap<String, std::sync::Arc<GroupBucket>>>,
}

impl GroupLimits {
    /// Bring the buckets in line with the profiles: `(id, down, up)` of every profile. A bucket
    /// that already exists keeps its identity (torrents hold it) and just takes the new rates;
    /// a profile that lost its limits drops its bucket after the bucket is switched off.
    pub fn sync<'a>(&self, profiles: impl IntoIterator<Item = (&'a str, Option<u64>, Option<u64>)>) {
        let mut m = self.map.lock().unwrap_or_else(|p| p.into_inner());
        let mut keep = std::collections::HashSet::new();
        for (id, down, up) in profiles {
            if down.is_none() && up.is_none() {
                continue;
            }
            keep.insert(id.to_owned());
            let b = m.entry(id.to_owned()).or_default();
            b.down.set(down);
            b.up.set(up);
        }
        m.retain(|id, b| {
            let k = keep.contains(id);
            if !k {
                b.down.set(None);
                b.up.set(None);
            }
            k
        });
    }

    /// The bucket of profile `id`, if it has a limit.
    pub fn get(&self, id: &str) -> Option<std::sync::Arc<GroupBucket>> {
        self.map.lock().unwrap_or_else(|p| p.into_inner()).get(id).cloned()
    }

    /// How many buckets exist.
    pub fn len(&self) -> usize {
        self.map.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    /// No bucket exists.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A torrent's link to its tracker group; empty for the common case.
#[derive(Debug, Default)]
pub struct GroupSlot {
    set: AtomicBool,
    group: std::sync::RwLock<Option<std::sync::Arc<GroupBucket>>>,
}

impl GroupSlot {
    /// Join (or leave, with `None`) a group.
    pub fn assign(&self, g: Option<std::sync::Arc<GroupBucket>>) {
        self.set.store(g.is_some(), Ordering::Relaxed);
        *self.group.write().unwrap_or_else(|p| p.into_inner()) = g;
    }

    /// Current cap of `dir`, if any.
    pub fn rate(&self, dir: Dir) -> Option<u64> {
        if !self.set.load(Ordering::Relaxed) {
            return None;
        }
        self.group.read().unwrap_or_else(|p| p.into_inner()).as_ref().and_then(|g| g.of(dir).rate())
    }

    /// Whether the group caps `dir` (lock-free when the torrent has no group).
    pub fn is_limited(&self, dir: Dir) -> bool {
        self.rate(dir).is_some()
    }

    /// Reserve up to `want` bytes from the group.
    pub fn reserve(&self, dir: Dir, want: usize, now: Instant) -> Reserve {
        if !self.set.load(Ordering::Relaxed) {
            return Reserve::Grant(want.max(1));
        }
        match &*self.group.read().unwrap_or_else(|p| p.into_inner()) {
            Some(g) => g.of(dir).reserve(want, now),
            None => Reserve::Grant(want.max(1)),
        }
    }

    /// Reserve exactly `want` bytes atomically from the group.
    pub fn reserve_exact(&self, dir: Dir, want: usize, now: Instant) -> Reserve {
        if !self.set.load(Ordering::Relaxed) {
            return Reserve::Grant(want.max(1));
        }
        match &*self.group.read().unwrap_or_else(|p| p.into_inner()) {
            Some(g) => g.of(dir).reserve_exact(want, now),
            None => Reserve::Grant(want.max(1)),
        }
    }

    /// Refund unused bytes back to the group.
    pub fn refund(&self, dir: Dir, unused: usize) {
        if unused == 0 || !self.set.load(Ordering::Relaxed) {
            return;
        }
        if let Some(g) = &*self.group.read().unwrap_or_else(|p| p.into_inner()) {
            g.of(dir).refund(unused);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn torrent_limit_paces_to_its_rate() {
        let l = TorrentLimit::default();
        assert!(!l.is_limited());
        assert_eq!(l.reserve(1 << 20, Instant::now()), Reserve::Grant(1 << 20));
        l.set(Some(100_000));
        let t0 = Instant::now();
        let mut now = t0;
        let mut moved = 0u64;
        while now < t0 + Duration::from_secs(10) {
            match l.reserve(16 * 1024, now) {
                Reserve::Grant(n) => {
                    moved += n as u64;
                    now += Duration::from_millis(1);
                }
                Reserve::Wait(w) => now += w,
            }
        }
        // 10 s at 100 kB/s (no initial burst above cap).
        assert!((950_000..=1_060_000).contains(&moved), "moved {moved}");
        l.set(None);
        assert_eq!(l.reserve(1 << 20, now), Reserve::Grant(1 << 20));
    }

    /// Drives `classes` with greedy 16 KiB callers for `secs` of simulated time and returns the
    /// bytes each moved.
    fn simulate(rate: u64, classes: &[Priority], secs: u64) -> Vec<u64> {
        let lim = RateLimiter::new(None, Some(rate));
        let t0 = Instant::now();
        let mut now = t0;
        let mut moved = vec![0u64; classes.len()];
        let mut ready_at = vec![t0; classes.len()];
        let end = t0 + Duration::from_secs(secs);
        while now < end {
            let mut progressed = false;
            for (i, p) in classes.iter().enumerate() {
                if ready_at[i] <= now {
                    match lim.reserve_exact(Dir::Up, *p, 16 * 1024, now) {
                        Reserve::Grant(n) => {
                            moved[i] += n as u64;
                            ready_at[i] = now + Duration::from_micros(100);
                        }
                        Reserve::Wait(w) => {
                            ready_at[i] = now + w;
                        }
                    }
                    progressed = true;
                }
            }
            if !progressed {
                now = *ready_at.iter().min().unwrap();
            } else {
                now += Duration::from_micros(100);
            }
        }
        moved
    }

    #[test]
    fn unlimited_never_waits() {
        let lim = RateLimiter::new(None, None);
        let now = Instant::now();
        assert!(!lim.is_limited(Dir::Down));
        assert_eq!(lim.reserve(Dir::Down, Priority::Normal, 1 << 20, now), Reserve::Grant(1 << 20));
    }

    #[test]
    fn single_class_converges_to_the_limit() {
        let rate = 1_000_000;
        let moved = simulate(rate, &[Priority::Normal], 20);
        let avg = moved[0] as f64 / 20.0;
        assert!(
            (avg - rate as f64).abs() / (rate as f64) < 0.05,
            "average {avg} vs limit {rate}"
        );
    }

    #[test]
    fn saturated_classes_share_four_two_one() {
        let rate = 7_000_000;
        let moved = simulate(rate, &[Priority::High, Priority::Normal, Priority::Low], 30);
        let total: u64 = moved.iter().sum();
        let rate_total = total as f64 / 30.0;
        assert!((rate_total - rate as f64).abs() / (rate as f64) < 0.05, "{rate_total}");
        let r = |i: usize| moved[i] as f64 / total as f64;
        assert!((r(0) - 4.0 / 7.0).abs() < 0.05, "high {}", r(0));
        assert!((r(1) - 2.0 / 7.0).abs() < 0.05, "normal {}", r(1));
        assert!((r(2) - 1.0 / 7.0).abs() < 0.05, "low {}", r(2));
    }

    #[test]
    fn an_idle_class_gives_its_share_away() {
        let rate = 3_000_000;
        // High is absent: Normal and Low split 2 : 1, using the whole limit.
        let moved = simulate(rate, &[Priority::Normal, Priority::Low], 30);
        let total: u64 = moved.iter().sum();
        assert!((total as f64 / 30.0 - rate as f64).abs() / (rate as f64) < 0.05);
        let normal = moved[0] as f64 / total as f64;
        assert!((normal - 2.0 / 3.0).abs() < 0.05, "{normal}");
    }

    /// Many peers sharing a low global download limit must never exceed the limit (the old post-read
    /// debt model let 150 peers reading 64-128 KiB each hit the 5 s clamp and run at 4-8x the cap).
    #[test]
    fn many_concurrent_peers_cannot_exceed_the_download_limit() {
        for (rate, peers, chunk) in [(500_000u64, 150usize, 65_536usize), (1_000_000, 150, 131_072), (2_000_000, 80, 65_536)] {
            let lim = RateLimiter::new(Some(rate), None);
            let t0 = Instant::now();
            let mut next = vec![0u64; peers]; // µs
            let mut moved = 0u64;
            let end = 10_000_000u64; // 10 s
            loop {
                let (i, &t) = next.iter().enumerate().min_by_key(|(_, t)| **t).unwrap();
                if t >= end {
                    break;
                }
                match lim.reserve(Dir::Down, Priority::Normal, chunk, t0 + Duration::from_micros(t)) {
                    Reserve::Grant(n) => {
                        moved += n as u64;
                        next[i] = t + 100;
                    }
                    Reserve::Wait(w) => {
                        next[i] = t + w.as_micros() as u64;
                    }
                }
            }
            let avg = moved as f64 / 10.0;
            assert!(
                avg <= rate as f64 * 1.03 && avg >= rate as f64 * 0.95,
                "rate {rate} with {peers} peers (chunk {chunk}): got {avg:.0} B/s"
            );
        }
    }

    #[test]
    fn short_reads_refund_unused_budget_without_losing_throughput() {
        let lim = RateLimiter::new(Some(1_000_000), None);
        let t0 = Instant::now();
        let mut now = t0;
        let mut moved = 0u64;
        while now < t0 + Duration::from_secs(5) {
            match lim.reserve(Dir::Down, Priority::Normal, 32 * 1024, now) {
                Reserve::Grant(g) => {
                    // Simulate every socket read returning only 4 KiB of the grant.
                    let actual = g.min(4 * 1024);
                    lim.refund(Dir::Down, Priority::Normal, g - actual, now);
                    moved += actual as u64;
                    now += Duration::from_millis(1);
                }
                Reserve::Wait(w) => now += w,
            }
        }
        let avg = moved as f64 / 5.0;
        assert!((avg - 1_000_000.0).abs() / 1_000_000.0 < 0.05, "avg {avg:.0} B/s");
    }

    #[test]
    fn unlimited_favorites_get_no_bucket_and_limits_change_live() {
        let g = GroupLimits::default();
        g.sync([("a", None, None), ("b", Some(1000), None), ("c", None, Some(5))]);
        assert!(g.get("a").is_none() && g.len() == 2);
        let b = g.get("b").unwrap();
        assert!(b.down.is_limited() && !b.up.is_limited());
        let slot = GroupSlot::default();
        assert!(!slot.is_limited(Dir::Down));
        slot.assign(Some(b.clone()));
        assert!(slot.is_limited(Dir::Down) && !slot.is_limited(Dir::Up));
        // Live: the same bucket takes the new rate, and a removed limit switches it off.
        g.sync([("b", Some(2000), Some(10))]);
        assert!(std::sync::Arc::ptr_eq(&b, &g.get("b").unwrap()));
        assert!(slot.is_limited(Dir::Up) && g.get("c").is_none());
        g.sync([("b", None, None)]);
        assert!(g.is_empty() && !slot.is_limited(Dir::Down) && !slot.is_limited(Dir::Up));
        assert_eq!(slot.reserve(Dir::Down, 1 << 20, Instant::now()), Reserve::Grant(1 << 20));
    }

    #[test]
    fn group_bucket_is_shared_by_its_torrents() {
        let g = GroupLimits::default();
        g.sync([("t", Some(100_000), None)]);
        let slots: Vec<GroupSlot> = (0..3).map(|_| GroupSlot::default()).collect();
        for s in &slots {
            s.assign(g.get("t"));
        }
        let t0 = Instant::now();
        let mut now = t0;
        let mut ready = [t0; 3];
        let mut moved = 0u64;
        while now < t0 + Duration::from_secs(10) {
            for (i, s) in slots.iter().enumerate() {
                if ready[i] <= now {
                    match s.reserve(Dir::Down, 16 * 1024, now) {
                        Reserve::Grant(n) => {
                            moved += n as u64;
                            ready[i] = now + Duration::from_micros(500);
                        }
                        Reserve::Wait(w) => ready[i] = now + w,
                    }
                }
            }
            now += Duration::from_micros(500);
        }
        assert!((950_000..=1_060_000).contains(&moved), "moved {moved}");
    }

    #[test]
    fn limits_can_change_at_runtime() {
        let lim = RateLimiter::new(Some(1000), None);
        assert!(lim.is_limited(Dir::Down));
        assert_eq!(lim.rate(Dir::Down), Some(1000));
        lim.set_limits(None, Some(10));
        assert!(!lim.is_limited(Dir::Down) && lim.is_limited(Dir::Up));
        let now = Instant::now();
        assert_eq!(lim.reserve(Dir::Down, Priority::High, 1 << 20, now), Reserve::Grant(1 << 20));
    }
}

#[cfg(test)]
mod shared_cap_tests {
    use super::*;

    /// Virtual clock: `readers` share one cap; each reserves up to `chunk` bytes before moving them
    /// and sleeps what the cap answers plus up to `late_ms` (a coarse system timer: Windows wakes
    /// up to ~16 ms late). Nobody reads during `stall` (`(ms, ending at ms)`). Returns bytes per
    /// second moved in [2 s, 7 s].
    fn window_rate(rate: u64, readers: usize, chunk: usize, late_ms: u64, seed: u64, stall: Option<(u64, u64)>) -> f64 {
        let lim = TorrentLimit::default();
        lim.set(Some(rate));
        let t0 = Instant::now();
        let mut next = vec![0u64; readers]; // µs
        let mut rng = seed;
        let mut rand = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let (from, to) = (2_000_000u64, 7_000_000u64);
        let mut window = 0u64;
        loop {
            let (i, &t) = next.iter().enumerate().min_by_key(|(_, t)| **t).expect("readers");
            if t >= to {
                break;
            }
            if let Some((len, end)) = stall
                && t + len * 1000 >= end * 1000
                && t < end * 1000
            {
                next[i] = end * 1000;
                continue;
            }
            let late = if late_ms == 0 { 0 } else { rand() % (late_ms * 1000) };
            match lim.reserve(chunk, t0 + Duration::from_micros(t)) {
                Reserve::Grant(n) => {
                    if t >= from {
                        window += n as u64;
                    }
                    next[i] = t + 50;
                }
                Reserve::Wait(wait) => {
                    next[i] = t + wait.as_micros() as u64 + late + 50;
                }
            }
        }
        window as f64 / 5.0
    }

    #[test]
    fn late_wake_ups_are_made_up_so_the_cap_holds_on_a_coarse_timer() {
        for late in [0, 16, 32] {
            for chunk in [16_384, 65_536] {
                for seed in 1..=20 {
                    let r = window_rate(800_000, 6, chunk, late, seed, None);
                    assert!((r - 800_000.0).abs() / 800_000.0 < 0.02, "late {late} ms, chunk {chunk}: {r:.0} B/s");
                }
            }
        }
    }

    #[test]
    fn after_a_pause_at_most_the_burst_comes_at_once() {
        for stall in [500, 1000, 3000] {
            let r = window_rate(800_000, 6, 65_536, 16, 1, Some((stall, 2000)));
            // 5 seconds at the cap plus at most the 250 ms burst banked during the pause.
            let most = (800_000.0 * 5.25 + 65_536.0) / 5.0;
            assert!(r <= most * 1.001, "after a {stall} ms pause: {r:.0} B/s, at most {most:.0}");
            assert!(r >= 800_000.0 * 0.99, "{r:.0}");
        }
    }
}
