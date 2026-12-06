//! Speed limits for Internet traffic and rate meters for the UI.
//!
//! The LAN is never limited (SPEC §7G.3), but in an isolated QA run that asks for it ([`QA_LIMIT_LAN`]). A limit is a token bucket: a request may take the bucket into
//! debt (a chunk can be bigger than one second's allowance), and the next one waits until it is paid off,
//! so the average holds without splitting chunks.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

// The bucket runs on tokio's clock, so tests with paused time see it move.
use tokio::time::Instant as TokioInstant;

use crate::shared::lock;

/// A token bucket in bytes per second (0 = unlimited).
pub struct Bucket {
    rate: AtomicU64,
    state: Mutex<(f64, TokioInstant)>,
}

impl Default for Bucket {
    fn default() -> Self {
        Bucket { rate: AtomicU64::new(0), state: Mutex::new((0.0, TokioInstant::now())) }
    }
}

impl Bucket {
    /// Sets the rate, bytes per second (0 = unlimited).
    pub fn set_rate(&self, bytes_per_s: u64) {
        self.rate.store(bytes_per_s, Ordering::Relaxed);
    }

    /// The rate, bytes per second (0 = unlimited).
    pub fn rate(&self) -> u64 {
        self.rate.load(Ordering::Relaxed)
    }

    /// Waits until `n` bytes may pass.
    pub async fn take(&self, n: u64) {
        loop {
            let wait = {
                let rate = self.rate() as f64;
                if rate == 0.0 {
                    return;
                }
                let mut s = lock(&self.state);
                let now = TokioInstant::now();
                // At most half a second of allowance builds up while idle.
                let burst = (rate / 2.0).max(64.0 * 1024.0);
                s.0 = (s.0 + now.duration_since(s.1).as_secs_f64() * rate).min(burst);
                s.1 = now;
                if s.0 >= 0.0 {
                    s.0 -= n as f64;
                    return;
                }
                Duration::from_secs_f64((-s.0 / rate).min(5.0))
            };
            tokio::time::sleep(wait).await;
        }
    }
}

/// Counts bytes and tells a recent rate (an average over the last few seconds).
#[derive(Default)]
pub struct Meter {
    total: AtomicU64,
    sample: Mutex<Option<(u64, Instant, f64)>>,
}

impl Meter {
    /// `n` more bytes went through.
    pub fn add(&self, n: u64) {
        self.total.fetch_add(n, Ordering::Relaxed);
    }

    /// Bytes so far.
    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    /// Bytes per second recently. Each call at least a second after the last updates the average
    /// (weight 0.5, so a stopped transfer reads 0 within a few seconds).
    pub fn rate(&self) -> u64 {
        let total = self.total();
        let now = Instant::now();
        let mut s = lock(&self.sample);
        match *s {
            None => {
                *s = Some((total, now, 0.0));
                0
            }
            Some((last, at, avg)) => {
                let dt = now.duration_since(at).as_secs_f64();
                if dt < 1.0 {
                    return avg as u64;
                }
                let inst = total.saturating_sub(last) as f64 / dt;
                let avg = if avg == 0.0 { inst } else { avg * 0.5 + inst * 0.5 };
                let avg = if inst == 0.0 && avg < 1024.0 { 0.0 } else { avg };
                *s = Some((total, now, avg));
                avg as u64
            }
        }
    }
}

/// A window ([`window_for`]) while a device's link has no rate measured yet: an unknown link may be slow.
pub const WINDOW_START: u64 = 4 << 20;
/// The smallest window: a few chunks, however slow the link.
pub const WINDOW_MIN: u64 = 1 << 20;
/// The largest window (a fast link: the puller's own most).
pub const WINDOW_MAX: u64 = 64 << 20;
/// The seconds of a link's rate in one window.
const WINDOW_SECS: u64 = 4;

/// The bytes to ask of a device in one window: [`WINDOW_SECS`] of its link's `rate` (bytes a second), between
/// [`WINDOW_MIN`] and [`WINDOW_MAX`]; [`WINDOW_START`] while no rate is measured. Below 256 KiB/s the floor takes more
/// than [`WINDOW_SECS`]. The rate is the device's whole link: windows running at once (other lanes, other folders) each
/// take this much of it, so together they take longer.
pub fn window_for(rate: Option<u64>) -> u64 {
    rate.map_or(WINDOW_START, |r| r.saturating_mul(WINDOW_SECS).clamp(WINDOW_MIN, WINDOW_MAX))
}

/// A window as it was sized ([`size_window`]): its bytes, the links' rates and the download limit it was sized from.
pub type WindowSized = (u64, Vec<Option<u64>>, Option<u64>);

/// The bytes to ask in one window of the devices whose links run at `rates` (each one's measured rate, bytes a second;
/// `None`: not measured yet), with the download limit `limit` (bytes a second) where it applies, at most `max`: each
/// device's [`window_for`], no more than the limit's own window, times their number (requests are spread over them),
/// and the limit's own window at most (one limit for all of them). Under a limit the measured rate is not the limit's:
/// the limit paces the asks, and the answers come as fast as the link lets them, so it is capped here.
pub fn size_window(rates: &[Option<u64>], limit: Option<u64>, max: u64) -> u64 {
    let capped = |w: u64| limit.map_or(w, |l| w.min(window_for(Some(l))));
    let each = rates.iter().map(|r| capped(window_for(*r))).min().unwrap_or_else(|| capped(window_for(None)));
    capped(each.saturating_mul(rates.len().max(1) as u64)).min(max).max(1)
}

/// A sample of [`LinkRate`] ends after this long with requests on their way, or [`SAMPLE_BYTES`] answered.
const SAMPLE_BUSY: Duration = Duration::from_secs(1);
const SAMPLE_BYTES: u64 = 16 << 20;

/// How fast a device answers our requests: the bytes it answered over the time some of ours were on their way to it
/// (its serving, its upload limit, the link, our download limit: all that a window waits for). Idle time between
/// windows does not count. A sample (about a second busy, or 16 MiB) slower than the rate is the rate at once (a window
/// sized for a link that slowed would outlast the stall); a faster one moves it half way. Only data and requests that
/// got no answer in time say how fast the link is: a sample with a refusal in it (Busy: the session stopped reading
/// while our own folder's core was held, `PeerHandle::hold_reading`; the session closed; the request not sent) is not
/// counted.
#[derive(Default)]
pub struct LinkRate {
    state: Mutex<LinkState>,
}

#[derive(Default)]
struct LinkState {
    /// Bytes asked and not answered.
    asked: u64,
    /// Since when some are (`None`: none are).
    since: Option<Instant>,
    /// Busy time and bytes answered in the sample so far (`busy` without the stretch under way).
    busy: Duration,
    bytes: u64,
    rate: Option<f64>,
}

impl LinkRate {
    /// `n` bytes asked of the device.
    pub fn asking(&self, n: u64) {
        self.asking_at(n, Instant::now());
    }

    /// The answer to `n` bytes asked came (`got` bytes of data), or none came in time (`got` 0).
    pub fn answered(&self, n: u64, got: u64) {
        self.answered_at(n, got, Instant::now());
    }

    /// The `n` bytes asked were refused (answered Busy or another refusal, the session closed, the request not sent):
    /// not how fast the link is. The sample under way is not counted.
    pub fn refused(&self, n: u64) {
        self.refused_at(n, Instant::now());
    }

    /// Bytes a second, once a sample was measured.
    pub fn rate(&self) -> Option<u64> {
        lock(&self.state).rate.map(|r| r as u64)
    }

    fn asking_at(&self, n: u64, now: Instant) {
        let mut s = lock(&self.state);
        if s.asked == 0 {
            s.since = Some(now);
        }
        s.asked += n;
    }

    fn refused_at(&self, n: u64, now: Instant) {
        let mut s = lock(&self.state);
        s.asked = s.asked.saturating_sub(n);
        (s.busy, s.bytes) = (Duration::ZERO, 0);
        s.since = (s.asked > 0).then_some(now);
    }

    fn answered_at(&self, n: u64, got: u64, now: Instant) {
        let mut s = lock(&self.state);
        s.asked = s.asked.saturating_sub(n);
        s.bytes += got;
        let busy = s.busy + s.since.map_or(Duration::ZERO, |t| now.saturating_duration_since(t));
        if busy >= SAMPLE_BUSY || s.bytes >= SAMPLE_BYTES {
            if !busy.is_zero() {
                let r = s.bytes as f64 / busy.as_secs_f64();
                s.rate = Some(s.rate.map_or(r, |a| if r < a { r } else { a * 0.5 + r * 0.5 }));
            }
            (s.busy, s.bytes) = (Duration::ZERO, 0);
            s.since = (s.asked > 0).then_some(now);
        } else if s.asked == 0 {
            (s.busy, s.since) = (busy, None);
        }
    }
}

/// **QA only:** with this set to `1`, the speed limits apply to LAN sessions too, so a check over loopback sees a
/// transfer take its time. Honoured only in an isolated run: a state folder inside a temporary folder (as
/// `SEEDWELL_QA_TRASH_DIR` is), never in the user's own Seedwell.
pub const QA_LIMIT_LAN: &str = "SEEDWELL_QA_LIMIT_LAN";

/// Whether the speed limits apply to LAN sessions too: [`QA_LIMIT_LAN`] is `1` (`value`) and the service's state
/// folder (`state`) is inside a temporary folder.
pub fn qa_limit_lan(value: Option<&std::ffi::OsStr>, state: &std::path::Path) -> bool {
    value.is_some_and(|v| v == "1") && seedwell_platform::dirs::in_temp_folder(state)
}

/// The Internet limits of the whole service.
#[derive(Default)]
pub struct Limits {
    /// Upload (serving chunks to devices that are not on the LAN).
    pub up: Bucket,
    /// Download (fetching chunks from devices that are not on the LAN).
    pub down: Bucket,
}

impl Limits {
    /// From the settings (KiB/s, 0 = none).
    pub fn set_kib(&self, up_kib: u32, down_kib: u32) {
        self.up.set_rate(u64::from(up_kib) * 1024);
        self.down.set_rate(u64::from(down_kib) * 1024);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_bucket_holds_its_average() {
        let b = Bucket::default();
        b.set_rate(100 * 1024);
        let start = tokio::time::Instant::now();
        for _ in 0..10 {
            b.take(64 * 1024).await;
        }
        // 640 KiB at 100 KiB/s with a 64 KiB start: about 5.8 s.
        let took = start.elapsed().as_secs_f64();
        assert!((5.0..7.0).contains(&took), "{took}");
    }

    /// The failure: **a window takes longer than the stall on a slow link** (64 MiB at 1 MB/s: a minute), so a file a
    /// host asks for, given way to only between windows, gives up first; or a fast link is held to small windows. An
    /// unknown link starts at 4 MiB; once a sample is measured a window is 4 s of the rate (1 MiB at least, 64 MiB at
    /// most); idle time between windows does not count against the rate, and a link that slows down is followed at
    /// once (a window sized for the fast link would take a minute on the slow one).
    #[test]
    fn a_window_is_a_few_seconds_of_the_links_measured_rate() {
        let l = LinkRate::default();
        assert_eq!(window_for(l.rate()), WINDOW_START, "an unknown link");
        let t = Instant::now();
        // 1 MB/s: 4 MiB asked, answered over 4 s (a sample ends after a second busy).
        l.asking_at(4 << 20, t);
        for s in 1..=4u64 {
            l.answered_at(1 << 20, 1 << 20, t + Duration::from_secs(s));
        }
        let r = l.rate().expect("measured");
        assert!((900_000..1_200_000).contains(&r), "{r}");
        assert_eq!(window_for(l.rate()), 4 * r, "4 s of the rate");
        // Two small windows (half a second each at the same rate) with an idle minute between them, in one sample:
        // still about 1 MB/s.
        let t = t + Duration::from_secs(64);
        l.asking_at(512 << 10, t);
        l.answered_at(512 << 10, 512 << 10, t + Duration::from_millis(500));
        let t = t + Duration::from_secs(60);
        l.asking_at(512 << 10, t);
        l.answered_at(512 << 10, 512 << 10, t + Duration::from_millis(500));
        let r = l.rate().unwrap();
        assert!((900_000..1_200_000).contains(&r), "idle time counted: {r}");
        // A fast link: 16 MiB in 50 ms. The window grows to its most within two samples.
        let fast = LinkRate::default();
        let t = Instant::now();
        for k in 0..2u32 {
            let at = t + Duration::from_millis(100 * u64::from(k));
            fast.asking_at(16 << 20, at);
            fast.answered_at(16 << 20, 16 << 20, at + Duration::from_millis(50));
        }
        assert_eq!(window_for(fast.rate()), WINDOW_MAX);
        // The link slows to 1 MiB/s: after one sample a window is 4 s of that.
        let t = t + Duration::from_secs(10);
        fast.asking_at(2 << 20, t);
        fast.answered_at(1 << 20, 1 << 20, t + Duration::from_secs(1));
        let w = window_for(fast.rate());
        assert!((3 << 20..5 << 20).contains(&w), "one slow sample left a window of {w} bytes");
        // It speeds up again: half way a sample.
        fast.answered_at(1 << 20, 1 << 20, t + Duration::from_millis(1001));
        fast.asking_at(16 << 20, t + Duration::from_secs(2));
        fast.answered_at(16 << 20, 16 << 20, t + Duration::from_millis(2050));
        assert_eq!(window_for(fast.rate()), WINDOW_MAX);
        // An answer that never came (a timeout): the least.
        let t = t + Duration::from_secs(10);
        fast.asking_at(1 << 20, t);
        fast.answered_at(1 << 20, 0, t + Duration::from_secs(60));
        assert_eq!(window_for(fast.rate()), WINDOW_MIN);
    }

    /// The failure: **our own held core reads as a slow link**. While a session stops reading (the frames it has to
    /// apply wait for a folder's core this device holds: `PeerHandle::hold_reading`), the requests waiting are answered
    /// Busy, after as long as the core was held; counted as a link that sent little in that time, a LAN window fell to
    /// 1 MiB. Busy answers are not the link: the sample they are in is not counted, the rate stays, and the next sample
    /// counts again.
    #[test]
    fn busy_answers_are_not_a_slow_link() {
        let l = LinkRate::default();
        let t = Instant::now();
        l.asking_at(16 << 20, t);
        l.answered_at(16 << 20, 16 << 20, t + Duration::from_millis(50));
        assert_eq!(window_for(l.rate()), WINDOW_MAX);
        // Half a window came, the rest is answered Busy once the core was let go, 10 s on.
        let t = t + Duration::from_secs(1);
        l.asking_at(8 << 20, t);
        l.answered_at(4 << 20, 4 << 20, t + Duration::from_millis(20));
        l.refused_at(4 << 20, t + Duration::from_secs(10));
        assert_eq!(window_for(l.rate()), WINDOW_MAX, "a held core read as a slow link");
        let t = t + Duration::from_secs(11);
        l.asking_at(16 << 20, t);
        l.answered_at(16 << 20, 16 << 20, t + Duration::from_millis(50));
        assert_eq!(window_for(l.rate()), WINDOW_MAX);
    }

    /// The failure: **under a download limit, a window as big as the link**. The limit paces the asks, so a link's
    /// measured rate is how fast the answers come once asked (the LAN's, a burst's): without the cap, a link measured
    /// fast gets 64 MiB windows at a 1 MiB/s limit, a minute each, past the stall. A window under a limit is 4 s of the
    /// limit, however fast the links, and devices that share one limit share it.
    #[test]
    fn a_window_under_a_download_limit_is_a_few_seconds_of_the_limit() {
        let fast = Some(200 << 20);
        assert_eq!(size_window(&[fast], None, WINDOW_MAX), WINDOW_MAX, "a fast link, no limit");
        assert_eq!(size_window(&[fast], Some(1 << 20), WINDOW_MAX), 4 << 20, "a fast link under a 1 MiB/s limit");
        assert_eq!(size_window(&[fast, fast], Some(1 << 20), WINDOW_MAX), 4 << 20, "two devices share one limit");
        assert_eq!(size_window(&[Some(1 << 20), Some(1 << 20)], None, WINDOW_MAX), 8 << 20, "two devices at 1 MiB/s each");
        assert_eq!(size_window(&[None], Some(16 << 20), WINDOW_MAX), WINDOW_START, "unknown, under a high limit");
        assert_eq!(size_window(&[], None, WINDOW_MAX), WINDOW_START, "none connected");
        assert_eq!(size_window(&[fast], None, 2 << 20), 2 << 20, "the puller's own most");
    }

    /// The QA switch counts only in an isolated run: a state folder inside a temporary folder, never the user's own.
    #[test]
    fn the_lan_limit_switch_counts_only_in_an_isolated_run() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        let on = Some(std::ffi::OsStr::new("1"));
        assert!(qa_limit_lan(on, &state));
        assert!(!qa_limit_lan(None, &state), "not asked for");
        assert!(!qa_limit_lan(Some(std::ffi::OsStr::new("0")), &state));
        assert!(!qa_limit_lan(Some(std::ffi::OsStr::new("yes")), &state));
        // A state folder outside any temporary folder (as the user's own is; here one in the source tree, never touched),
        // and a relative path.
        let here = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("state");
        assert!(!seedwell_platform::dirs::in_temp_folder(&here), "the source tree is not in a temporary folder: {}", here.display());
        assert!(!qa_limit_lan(on, &here));
        assert!(!qa_limit_lan(on, std::path::Path::new("state")));
    }

    /// The failure: an unlimited bucket makes a transfer wait (a sleep, a lock held across an await). Its take is ready
    /// the first time it is polled, with no clock involved: a wall-clock bound failed under load at utility priority
    /// (the test thread descheduled for 50 ms), though nothing in the call could wait.
    #[test]
    fn unlimited_never_waits() {
        let b = Bucket::default();
        let mut take = std::pin::pin!(b.take(1 << 30));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(std::future::Future::poll(take.as_mut(), &mut cx).is_ready(), "an unlimited bucket waited");
    }
}
