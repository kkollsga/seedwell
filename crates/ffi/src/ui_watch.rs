//! The hosts' hang watchdog (docs/CROSS-PLATFORM.md §1: the UI thread never waits): how often a host asks its UI thread
//! for a beat, when a late beat is a stall worth noting, when a stall ends a test run, and the words for it. The host
//! runs the watch on a thread of its own (the Mac: `HangWatchdog`).

use crate::Core;

/// How a host watches its UI thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct UiWatchdog {
    /// How often the watch thread asks the UI thread for a beat.
    pub ping_ms: u32,
    /// A beat this late is a stall: noted ([`Core::ui_stall`]) once it ends.
    pub report_ms: u32,
    /// In a snapshot render or a QA run, a stall this long ends the run with an error (a hang never passes unnoticed).
    pub fail_ms: u32,
    /// A stutter: in any span this long, the UI thread was held up, in beats each later than nothing but shorter than a
    /// stall, for `stutter_busy_pct` percent of it or more (many short stalls in a row: the app feels frozen while no
    /// single stall reaches `report_ms`). Noted like a stall ([`Core::ui_stutter`]), once per span; a test run fails.
    /// The time counted is how late each beat came (from the ping to the beat), so it never counts more than the UI
    /// thread really was busy.
    pub stutter_window_ms: u32,
    pub stutter_busy_pct: u32,
    /// The renderer's own captures (a snapshot render or QA shot drawing its window, a few hundred milliseconds each,
    /// over two seconds under load) are the work the run asked for, not the app holding the UI thread up: the first
    /// this many milliseconds of each capture count toward neither a stall nor a stutter. A capture that runs longer
    /// counts from then on, so a capture that hangs still fails the run (at `fail_ms` past this).
    pub capture_excused_ms: u32,
}

/// The watchdog's timing (a ping every 250 ms; a stall over 1 s is noted; over 2 s a test run fails; the UI thread held
/// up for 60 % of 3 s in shorter stalls is a stutter, noted, and a test run fails; each renderer capture's first 4 s
/// are left out of both).
#[uniffi::export]
pub fn ui_watchdog() -> UiWatchdog {
    UiWatchdog {
        ping_ms: 250,
        report_ms: 1_000,
        fail_ms: 2_000,
        stutter_window_ms: 3_000,
        stutter_busy_pct: 60,
        capture_excused_ms: 4_000,
    }
}

/// The line for a stall of `stalled_ms` after the UI action `last_action` (empty: none known): "the UI thread did not
/// answer for 1.4 s (last action: Pause)". `failing`: it ends a test run. (A stall while the whole process may have been
/// paused: [`ui_stall_verdict`].)
#[uniffi::export]
pub fn ui_stall_line(stalled_ms: u64, last_action: String, failing: bool) -> String {
    let secs = stalled_ms as f64 / 1000.0;
    let last = if last_action.trim().is_empty() { "none".to_string() } else { last_action.trim().to_string() };
    let base = format!("the UI thread did not answer for {secs:.1} s (last action: {last})");
    if failing { format!("{base}: the app hangs, so this run fails") } else { base }
}

/// What a stall comes to, once the time the whole process was paused is left out ([`ui_stall_verdict`]).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct UiStallVerdict {
    /// The line for it, for the host's own log and a failed run's report.
    pub line: String,
    /// It ends a test run: the app itself held the UI thread up for `fail_ms` or more.
    pub fails: bool,
    /// The machine, not the app: the process was paused for all of the stall but less than `report_ms` of it.
    pub machine: bool,
}

/// A paused process shows in the line from this long (shorter: the watch thread's own sleeps are that late anyway).
const PAUSE_SHOWN_MS: u64 = 100;

/// The part of one watch-thread sleep that counts as the whole process paused ([`ui_stall_verdict`]): asked to sleep
/// `asked_ms`, it took `took_ms`. A sleep late by less than a ping (`ping_ms`) counts nothing: a loaded machine makes
/// each sleep tens of milliseconds late while the process runs, and ten such during a 2.5 s hang must not excuse 600 ms
/// of it. Late by a ping or more, the watch thread missed a beat of its own, which a running process does not: all of
/// the lateness counts.
#[uniffi::export]
pub fn ui_watch_paused_part(asked_ms: u64, took_ms: u64) -> u64 {
    let late = took_ms.saturating_sub(asked_ms);
    if late >= u64::from(ui_watchdog().ping_ms) { late } else { 0 }
}

/// Whether a stall of `stalled_ms`, `paused_ms` of it with the whole process paused, fails a test run whose limit is
/// `fail_ms`: the app's part (the stall less the pause, a pause longer than the stall counting as all of it) reaches the
/// limit. [`ui_stall_verdict`] decides with the policy's `fail_ms`; a host's watchdog asks the verdict, and its tests,
/// which run their own limits, ask this.
#[uniffi::export]
pub fn ui_stall_fails(stalled_ms: u64, paused_ms: u64, fail_ms: u64) -> bool {
    stalled_ms - paused_ms.min(stalled_ms) >= fail_ms
}

/// A stall of `stalled_ms` during which the whole process was paused for `paused_ms`, after the UI action `last_action`
/// (empty: none known); `test_run`: a snapshot render or QA run, which a hang fails.
///
/// A host's watch thread knows `paused_ms` from its own sleeps (**the host's contract**, the same on every host): after
/// each `ping_ms` sleep it adds [`ui_watch_paused_part`] of what it asked for and how long the sleep took, and
/// `paused_ms` is that sum since it asked for the beat on its way (reset with each ping). Only a sleep late by a whole
/// ping or more counts, so the ordinary lateness of a loaded machine (tens of milliseconds a sleep) never adds up to an
/// excuse. When the machine stops the whole process (under heavy load, the PC's two test apps stalled 2–3 s at once with no
/// action and no core lock waited on), the watch thread oversleeps by about as much as the UI thread is late; when the
/// app holds its UI thread up, the watch thread is on time.
///
/// Only the app's part, `stalled_ms - paused_ms`, counts toward the run's `fail_ms`: a pause never fails a run, a
/// stall where the watch thread was on time fails it as before, and an app hang during a pause still fails once its own
/// part reaches the limit. A stall whose app part is under `report_ms` is the machine's: "the process was paused for
/// 2.3 s: the machine, not the app (the UI thread did not answer for 2.5 s; last action: none)".
#[uniffi::export]
pub fn ui_stall_verdict(stalled_ms: u64, paused_ms: u64, last_action: String, test_run: bool) -> UiStallVerdict {
    let w = ui_watchdog();
    let paused = paused_ms.min(stalled_ms);
    let own = stalled_ms - paused;
    let fails = test_run && ui_stall_fails(stalled_ms, paused, u64::from(w.fail_ms));
    let machine = paused >= PAUSE_SHOWN_MS && own < u64::from(w.report_ms);
    let secs = |ms: u64| ms as f64 / 1000.0;
    let line = if machine {
        let last = if last_action.trim().is_empty() { "none".to_string() } else { last_action.trim().to_string() };
        format!(
            "the process was paused for {:.1} s: the machine, not the app (the UI thread did not answer for {:.1} s; last action: {last})",
            secs(paused),
            secs(stalled_ms)
        )
    } else if paused >= PAUSE_SHOWN_MS {
        let base = ui_stall_line(stalled_ms, last_action, false);
        let base = format!("{base}, {:.1} s of it with the whole process paused", secs(paused));
        if fails { format!("{base}: the app hangs, so this run fails") } else { base }
    } else {
        ui_stall_line(stalled_ms, last_action, fails)
    };
    UiStallVerdict { line, fails, machine }
}

/// The line for a stutter: the UI thread held up for `busy_ms` of `window_ms` in short stalls, after the UI action
/// `last_action` (empty: none known): "the UI thread was busy for 2.1 s of 3.0 s in short stalls (last action: Share)".
/// `failing`: it ends a test run.
#[uniffi::export]
pub fn ui_stutter_line(busy_ms: u64, window_ms: u64, last_action: String, failing: bool) -> String {
    let (busy, window) = (busy_ms as f64 / 1000.0, window_ms as f64 / 1000.0);
    let last = if last_action.trim().is_empty() { "none".to_string() } else { last_action.trim().to_string() };
    let base = format!("the UI thread was busy for {busy:.1} s of {window:.1} s in short stalls (last action: {last})");
    if failing { format!("{base}: the app stutters, so this run fails") } else { base }
}

#[uniffi::export]
impl Core {
    /// The host's UI thread stuttered: held up for `busy_ms` of `window_ms` in stalls each too short to be noted alone
    /// (`last_action`: what the user, QA or the renderer did last). Noted in the developer log (`Decision`, event
    /// `ui-stutter`, while developer mode is on). Cheap and never blocks. The line, for the host's own log.
    pub fn ui_stutter(&self, busy_ms: u64, window_ms: u64, last_action: String) -> String {
        let line = ui_stutter_line(busy_ms, window_ms, last_action, false);
        self.backend.note_decision("ui-stutter", line.clone());
        line
    }
}

#[uniffi::export]
impl Core {
    /// The host's UI thread was held up for `stalled_ms` (its watchdog saw a late beat; `last_action`: what the user, QA
    /// or the renderer did last). Noted in the developer log (`Decision`, event `ui-stall`, while developer mode is on).
    /// Cheap and never blocks: called from the watch thread. The line, for the host's own log (stderr in debug builds).
    pub fn ui_stall(&self, stalled_ms: u64, last_action: String) -> String {
        self.ui_stall_paused(stalled_ms, 0, last_action)
    }

    /// As [`Core::ui_stall`], for a stall during which the whole process was paused for `paused_ms` (the watch thread's
    /// own sleeps overslept that much; see [`ui_stall_verdict`]). One that was the machine's is noted as event
    /// `process-paused`. The line, for the host's own log.
    pub fn ui_stall_paused(&self, stalled_ms: u64, paused_ms: u64, last_action: String) -> String {
        let v = ui_stall_verdict(stalled_ms, paused_ms, last_action, false);
        self.backend.note_decision(if v.machine { "process-paused" } else { "ui-stall" }, v.line.clone());
        v.line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stall_is_said_with_its_length_and_the_last_action() {
        assert_eq!(ui_stall_line(1_420, "Pause".into(), false), "the UI thread did not answer for 1.4 s (last action: Pause)");
        assert_eq!(ui_stall_line(2_000, " ".into(), true), "the UI thread did not answer for 2.0 s (last action: none): the app hangs, so this run fails");
        let w = ui_watchdog();
        assert!(w.ping_ms < w.report_ms && w.report_ms < w.fail_ms);
    }

    /// A stutter says how much of how long, and what was done last; its span must hold several pings and be longer
    /// than a stall (else a single stall would also be a stutter), and its share must be a real share.
    #[test]
    fn a_stutter_is_said_with_its_share_and_the_last_action() {
        let l = ui_stutter_line(2_100, 3_000, "Share".into(), false);
        assert!(l.contains("2.1 s of 3.0 s") && l.contains("last action: Share") && !l.contains("fails"), "{l}");
        let l = ui_stutter_line(1_900, 3_000, "".into(), true);
        assert!(l.contains("last action: none") && l.ends_with("so this run fails"), "{l}");
        let w = ui_watchdog();
        assert!(w.stutter_window_ms >= 4 * w.ping_ms && w.stutter_window_ms > w.report_ms, "{w:?}");
        assert!((1..100).contains(&w.stutter_busy_pct), "{w:?}");
    }

    /// The two ways the capture allowance fails: shorter than one capture of a QA shot under load (one took 2.3 s on
    /// 2026-12-02 at a load average of 8 to 13, and the run failed as a hang), or so long that a capture that really
    /// hangs keeps a run waiting for minutes instead of failing it.
    #[test]
    fn a_capture_under_load_is_excused_and_a_hung_one_still_fails_soon() {
        let w = ui_watchdog();
        assert!(w.capture_excused_ms >= 3_000, "a loaded capture would fail the run: {w:?}");
        assert!(w.capture_excused_ms + w.fail_ms <= 10_000, "a hung capture would keep the run waiting: {w:?}");
    }

    /// The PC under heavy load: both test apps' UI threads 2–3 s late at once, no action, no core lock waited on, and
    /// the watch thread's own sleeps as late. The failures: such a stall is called the app's hang and fails the run (the
    /// machine stopped the whole process), or the excuse reaches a stall where the watch thread was on time (the app's
    /// own hang passes), or an app hang during a pause goes unfailed although its own part passed the limit.
    #[test]
    fn a_stall_of_the_whole_process_is_the_machines_and_never_excuses_the_app() {
        let w = ui_watchdog();
        let (report, fail) = (u64::from(w.report_ms), u64::from(w.fail_ms));
        // The watch thread overslept as much as the stall (a beat asked for just before the pause): the machine's.
        let v = ui_stall_verdict(2_600, 2_450, "".into(), true);
        assert!(v.machine && !v.fails, "{v:?}");
        assert!(v.line.starts_with("the process was paused for 2.5 s: the machine, not the app"), "{v:?}");
        assert!(v.line.contains("did not answer for 2.6 s") && v.line.contains("last action: none"), "{v:?}");
        // The watch thread on time: the app's hang, as before.
        let v = ui_stall_verdict(fail + 300, 5, "Pause".into(), true);
        assert!(v.fails && !v.machine, "{v:?}");
        assert_eq!(v.line, ui_stall_line(fail + 300, "Pause".into(), true));
        // Overslept a little: the excuse covers only that.
        let v = ui_stall_verdict(fail + 300, 250, "Pause".into(), true);
        assert!(v.fails && !v.machine && v.line.ends_with("so this run fails"), "{v:?}");
        // Paused for a while, and the app held its UI thread past the limit on top: still the app's hang.
        let v = ui_stall_verdict(fail + 1_500, 1_000, "Share".into(), true);
        assert!(v.fails && !v.machine, "{v:?}");
        assert!(v.line.contains("1.0 s of it with the whole process paused") && v.line.ends_with("so this run fails"), "{v:?}");
        // Paused, and the app's own part a stall but under the limit: noted as the app's, not failed.
        let v = ui_stall_verdict(report + 1_200, 1_000, "Share".into(), true);
        assert!(!v.fails && !v.machine && v.line.contains("whole process paused"), "{v:?}");
        // Outside a test run nothing fails; a pause longer than the stall counts as all of it.
        let v = ui_stall_verdict(fail + 300, 0, "".into(), false);
        assert!(!v.fails && !v.line.contains("fails"), "{v:?}");
        let v = ui_stall_verdict(1_500, 9_000, "".into(), true);
        assert!(v.machine && !v.fails && v.line.contains("paused for 1.5 s"), "{v:?}");
    }

    /// The failures: the excuse is more than the pause (a stall fails only when its whole length, not the app's part,
    /// reaches the limit), a pause longer than the stall goes negative (underflow) instead of counting as all of it, or the
    /// limit is missed by one.
    #[test]
    fn a_stall_fails_once_the_apps_part_reaches_the_limit() {
        assert!(ui_stall_fails(250, 0, 250) && !ui_stall_fails(249, 0, 250));
        assert!(!ui_stall_fails(2_500, 2_300, 250) && ui_stall_fails(2_550, 2_300, 250));
        assert!(!ui_stall_fails(1_500, 9_000, 1) && ui_stall_fails(0, 0, 0));
    }

    /// The host's watch thread, with an injected clock: it pings, sleeps `ping_ms` (each sleep taking what `sleeps`
    /// says), and adds [`ui_watch_paused_part`] of each sleep while the beat is late; once the UI thread has been late
    /// for `hang_ms`, the verdict as it would ask for it. The failures: a loaded machine's ordinary lateness (each
    /// sleep 90 ms late) excuses a real hang (630 ms "paused" of 2.4 s, the app's part under the limit), or a
    /// single 2 s oversleep (the process stopped) is not taken for a pause.
    #[test]
    fn only_a_sleep_late_by_a_whole_ping_counts_as_the_process_paused() {
        fn watch(hang_ms: u64, sleeps: impl Fn(u32) -> u64) -> UiStallVerdict {
            let ping = u64::from(ui_watchdog().ping_ms);
            let (mut now, mut paused, mut n) = (0u64, 0u64, 0u32);
            // The beat was asked for at 0; the UI thread does not answer until `hang_ms`.
            while now < hang_ms {
                let took = sleeps(n);
                paused += ui_watch_paused_part(ping, took);
                now += took;
                n += 1;
            }
            ui_stall_verdict(now, paused, "".into(), true)
        }
        // A real hang on a loaded machine: every sleep 90 ms late (counted, 630 ms of it would be excused).
        let v = watch(2_300, |_| 250 + 90);
        assert!(v.fails && !v.machine, "{v:?}");
        // A hang with every third sleep 230 ms late (counted, 690 ms of it would be excused): still the app's.
        let v = watch(2_200, |n| if n % 3 == 0 { 480 } else { 250 });
        assert!(v.fails && !v.machine, "{v:?}");
        // The process stopped for 2 s in one sleep, the UI thread answering just after: the machine's.
        let v = watch(2_400, |n| if n == 1 { 2_250 } else { 250 });
        assert!(v.machine && !v.fails, "{v:?}");
        assert_eq!(ui_watch_paused_part(250, 249), 0);
        assert_eq!(ui_watch_paused_part(250, 500), 250);
    }

    #[test]
    fn a_stall_is_noted_without_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(crate::CoreOptions {
            config_dir: dir.path().display().to_string(),
            mock: true,
            allow_loopback_trackers: false,
            forbidden_root: None,
        })
        .unwrap();
        let at = std::time::Instant::now();
        assert!(core.ui_stall(1_500, "render settings".into()).contains("1.5 s"));
        assert!(at.elapsed() < std::time::Duration::from_millis(50));
    }
}
