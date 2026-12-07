import AppKit
import Foundation
import Testing
@testable import SeedwellApp

/// What a watchdog saw, from whichever thread told it.
private final class Seen: @unchecked Sendable {
    private let lock = NSLock()
    private var items: [(ms: UInt64, action: String)] = []

    func add(_ ms: UInt64, _ action: String) {
        lock.lock()
        items.append((ms, action))
        lock.unlock()
    }

    var all: [(ms: UInt64, action: String)] {
        lock.lock()
        defer { lock.unlock() }
        return items
    }

    /// The test's own "last UI action" (UIAction is the app's, which other suites mark meanwhile).
    private var marked = ""
    /// How long the last hold really held the queue, from when it was queued, in ms (`held`: a sleep may wake late on a
    /// busy machine).
    private var heldFor: UInt64 = 0

    func heldMs(_ ms: UInt64) {
        lock.lock()
        heldFor = ms
        lock.unlock()
    }

    var lastHoldMs: UInt64 {
        lock.lock()
        defer { lock.unlock() }
        return heldFor
    }

    func mark(_ action: String) {
        lock.lock()
        marked = action
        lock.unlock()
    }

    var action: String {
        lock.lock()
        defer { lock.unlock() }
        return marked
    }
}

/// A stand-in for the main thread: the watchdog watches this queue, and a test holds it as long work would hold the
/// main thread (the real one stays free for the other suites, whose timing a held main thread would upset).
private func held(_ q: DispatchQueue, seconds: Double, marking action: String, in last: Seen) {
    // (Counted from when it is queued: a ping queued after it waits from then, also while the queue is slow to start it.)
    let queued = Date()
    q.async {
        last.mark(action)
        Thread.sleep(forTimeInterval: seconds)
        last.heldMs(UInt64(Date().timeIntervalSince(queued) * 1000))
    }
}

/// A test's own limit for a stall, through the core's rule (`ui_stall_fails`): the app's part reaches `ms`.
private func limit(_ ms: UInt64) -> HangDetector.Fails {
    { uiStallFails(stalledMs: $0, pausedMs: $1, failMs: ms) }
}

@Suite("Hang watchdog", .timeLimit(.minutes(1)))
struct HangWatchdogTests {
    @Test func aLateBeatIsAStallAndAnOnTimeOneIsNot() {
        var d = HangDetector(report: 1.0, fails: nil)
        #expect(d.turn(now: 0) == .ping)
        #expect(d.turn(now: 0.25) == .wait)
        #expect(d.beat(now: 0.3) == nil, "on time")
        #expect(d.turn(now: 0.5) == .ping)
        #expect(d.turn(now: 5) == .wait, "no failing outside a test run")
        #expect(d.beat(now: 1.9) == .stall(ms: 1400, pausedMs: 0), "1.4 s late")
        #expect(d.beat(now: 2) == nil, "a beat nobody asked for")
    }

    /// Beats `late` seconds late, one per ping of 0.25 s from `from` for `seconds`: what each beat was said to be.
    private func beats(_ d: inout HangDetector, from: Double, seconds: Double, late: Double) -> [HangDetector.Late] {
        var said: [HangDetector.Late] = []
        var t = from
        while t < from + seconds {
            #expect(d.turn(now: t) == .ping)
            if let l = d.beat(now: t + late) { said.append(l) }
            // The next ping at the watch thread's next turn after the beat.
            t += (late / 0.25).rounded(.down) * 0.25 + 0.25
        }
        return said
    }

    /// The failure this targets: **the main thread held up again and again in stalls each shorter than a second**, the
    /// app frozen for the user while the watchdog, which noted only single stalls of a second or more, said nothing
    /// (the Share window after adding a 914 GB folder, 2026-11-06). Beats 0.8 s late in a row are a stutter, said once
    /// for its span with how much of it was held up, never a stall.
    @Test func shortStallsInARowAreAStutter() {
        var d = HangDetector(report: 1.0, fails: limit(2_000), stutterWindow: 3, busyShare: 0.6)
        let said = beats(&d, from: 0, seconds: 3, late: 0.8)
        #expect(said.count == 1, "\(said)")
        guard case .stutter(let busy, let window) = said.first else {
            Issue.record("not a stutter: \(said)")
            return
        }
        #expect(busy >= 1800 && busy <= 3000 && window == 3000, "\(said)")
        // Said once: the next one needs a span of its own.
        let next = beats(&d, from: 3, seconds: 0.9, late: 0.8)
        #expect(next.isEmpty, "\(next)")
    }

    /// The main thread busy for less than the share (beats 0.1 s late every quarter second: 40 %) or briefly is no
    /// stutter, however long it goes on; nor are on-time beats.
    @Test func shortStallsWithRoomBetweenAreNotAStutter() {
        var d = HangDetector(report: 1.0, fails: limit(2_000), stutterWindow: 3, busyShare: 0.6)
        #expect(beats(&d, from: 0, seconds: 20, late: 0.1).isEmpty)
        #expect(beats(&d, from: 20, seconds: 20, late: 0).isEmpty)
        #expect(beats(&d, from: 40, seconds: 1.2, late: 0.8).isEmpty, "1.6 s held up: under 60 % of 3 s")
    }

    /// A long stall is said as a stall, and its time is not said again as part of a stutter (1.5 s of stall and 0.6 s of
    /// short stalls after it would be 70 % of 3 s).
    @Test func aStallIsNotAlsoAStutter() {
        var d = HangDetector(report: 1.0, fails: nil, stutterWindow: 3, busyShare: 0.6)
        let said = beats(&d, from: 1, seconds: 0.25, late: 1.5) + beats(&d, from: 2.5, seconds: 0.75, late: 0.2)
        #expect(said == [.stall(ms: 1500, pausedMs: 0)], "\(said)")
    }

    /// The failure this targets: **a snapshot render or QA run failing as a stutter while it does exactly what it was
    /// asked**: the renderer draws its window at 2x every 50 ms until two drawings match, render after render, and under
    /// load each drawing took 350–400 ms, most of every 3 s, so the run ended as a stutter. A render's own captures are
    /// not a stutter, but a stall between them still is: the app holding the main thread between two captures is
    /// counted as before.
    @Test func aRendersOwnCapturesAreNotAStutterButAStallBetweenThemStillIs() {
        var d = HangDetector(report: 1.0, fails: limit(2_000), stutterWindow: 3, busyShare: 0.6)
        var own: [(from: Double, to: Double)] = []
        var said: [HangDetector.Late] = []
        // Captures of 0.4 s with 50 ms between, for 6 s: a ping lands in each, its beat waits for the capture's end.
        var t = 0.0
        while t < 6 {
            own.append((t, t + 0.4))
            #expect(d.turn(now: t + 0.05) == .ping)
            if let l = d.beat(now: t + 0.4, excused: own) { said.append(l) }
            t += 0.45
        }
        #expect(said.isEmpty, "the renderer's own captures were said: \(said)")
        // Between the captures (50 ms each now), the app holds the main thread for 0.35 s.
        while t < 12 {
            own.append((t, t + 0.05))
            #expect(d.turn(now: t + 0.01) == .ping)
            if let l = d.beat(now: t + 0.4, excused: own) { said.append(l) }
            t += 0.45
        }
        #expect(said.contains { if case .stutter = $0 { true } else { false } }, "a stutter between captures went unsaid: \(said)")
    }

    /// The failure this targets: **a QA run failing as a hang while the app does nothing wrong**: one capture of a QA
    /// shot took 2.3 s on a loaded Mac (2026-12-02, the Rules and Folder Sync pages alike) and the watchdog, which
    /// counted a capture whole, ended the run. A capture's first `captureExcused` seconds are not the app's, neither
    /// toward the run's limit nor as a stall; the app holding the main thread around a capture is, and so is a capture
    /// that runs past its allowance (a capture that hangs still fails the run).
    @Test func aCaptureUnderLoadIsNoHangButTheAppAroundItOrAHungCaptureIs() {
        // A 2.5 s capture: past the 2 s limit, all of it excused.
        var d = HangDetector(report: 1.0, fails: limit(2_000), captureExcused: 4)
        #expect(d.turn(now: 0) == .ping)
        let capture = [(from: 0.05, to: 2.55)]
        #expect(d.turn(now: 2.5, excused: capture) == .wait, "the capture failed the run")
        #expect(d.beat(now: 2.55, excused: capture) == nil, "the capture was said as a stall")
        // The same 2.5 s held by the app: the run fails, and the stall is said.
        #expect(d.turn(now: 10) == .ping)
        #expect(d.turn(now: 12.25) == .fail(ms: 2250, pausedMs: 0))
        #expect(d.beat(now: 12.5) == .stall(ms: 2500, pausedMs: 0))
        // The app holds the main thread 1.25 s before a 0.5 s capture and 1 s after it: 2.25 s are the app's.
        #expect(d.turn(now: 20) == .ping)
        let short = [(from: 21.25, to: 21.75)]
        #expect(d.turn(now: 22.25, excused: short) == .wait, "1.75 s of the app's: under the limit")
        #expect(d.turn(now: 22.75, excused: short) == .fail(ms: 2250, pausedMs: 0))
        #expect(d.beat(now: 22.75, excused: short) == .stall(ms: 2250, pausedMs: 0))
        // A capture that hangs: its first 4 s are excused, the rest counts, and the run fails 2 s after that.
        #expect(d.turn(now: 30) == .ping)
        let hung = [(from: 30.0, to: 37.0)]
        #expect(d.turn(now: 35.75, excused: hung) == .wait)
        #expect(d.turn(now: 36.0, excused: hung) == .fail(ms: 2000, pausedMs: 0))
        #expect(d.beat(now: 37.0, excused: hung) == .stall(ms: 3000, pausedMs: 0))
    }

    @Test func aTestRunFailsOnceAStallReachesItsLimit() {
        var d = HangDetector(report: 1.0, fails: limit(2_000))
        #expect(d.turn(now: 10) == .ping)
        #expect(d.turn(now: 11.5) == .wait)
        #expect(d.turn(now: 12.25) == .fail(ms: 2250, pausedMs: 0))
        #expect(d.turn(now: 12.5) == .wait, "said once")
        #expect(d.beat(now: 13) == .stall(ms: 3000, pausedMs: 0))
    }

    /// The failures: **a paused process fails a run as the app's hang**, or **the excuse reaches the app's own hang**.
    /// When the machine stops the whole process (the PC's two test apps, 2–3 s at once, no action), the watch thread's
    /// own sleeps oversleep as much as the beat is late: that part is left out of the limit. A loaded machine's ordinary
    /// lateness (tens of ms a sleep) excuses nothing, a pause before the ping is not this stall's, and the app's own part
    /// of a stall during a pause still fails the run.
    @Test func aPausedProcessIsNoHangButTheAppsOwnPartStillIs() {
        var d = HangDetector(report: 1.0, fails: limit(2_000))
        #expect(d.turn(now: 10) == .ping)
        d.slept(askedMs: 250, tookMs: 2_500)
        #expect(d.turn(now: 12.5) == .wait, "2.25 s of the 2.5 were the machine's")
        #expect(d.beat(now: 12.5) == .stall(ms: 2500, pausedMs: 2250), "said, with its paused part, for the core's verdict")
        // Ten sleeps 60 ms late each: no excuse, the hang fails at its limit.
        #expect(d.turn(now: 20) == .ping)
        for _ in 0..<10 { d.slept(askedMs: 250, tookMs: 310) }
        #expect(d.turn(now: 22.25) == .fail(ms: 2250, pausedMs: 0))
        _ = d.beat(now: 22.5)
        // Paused with no beat on its way: not the next stall's.
        d.slept(askedMs: 250, tookMs: 3_000)
        #expect(d.turn(now: 30) == .ping)
        #expect(d.turn(now: 32.25) == .fail(ms: 2250, pausedMs: 0))
        _ = d.beat(now: 32.5)
        // Paused for 1 s of a 3 s stall: the app's 2 s still fail the run.
        #expect(d.turn(now: 40) == .ping)
        d.slept(askedMs: 250, tookMs: 1_250)
        #expect(d.turn(now: 42.5) == .wait, "1.5 s of its own")
        #expect(d.turn(now: 43.0) == .fail(ms: 3000, pausedMs: 1000))
    }

    /// The failure: **the app decides apart from the core**. The app's decision (`HangWatchdog.coresVerdict`, the
    /// watchdog's default) fails a stall exactly when the core's verdict (`ui_stall_verdict`, which the PC's host asks
    /// too) says it fails.
    @Test func theAppsDecisionIsTheCoresVerdict() {
        for stalled in stride(from: UInt64(0), through: 6_000, by: 125) {
            for paused in stride(from: UInt64(0), through: 7_000, by: 125) {
                let core = uiStallVerdict(stalledMs: stalled, pausedMs: paused, lastAction: "", testRun: true).fails
                #expect(HangWatchdog.coresVerdict(stalled, paused) == core, "\(stalled) ms, \(paused) ms of it paused")
            }
        }
    }

    /// The real watchdog in a test run, the failure: **a paused process ends the run as a hang**. Its watch thread
    /// sleeps 0.3 s longer than asked each time, as a process the machine keeps stopping does, while the queue is held
    /// for 1.5 s: no failure (the app's part stays under the limit), and the stall is said with its paused part. The
    /// same hold with a watch thread on time fails the run (`aTestRunThatHangsFailsWhileItHangs`).
    @Test func aTestRunIsNotFailedWhileTheWholeProcessIsPaused() async throws {
        let q = DispatchQueue(label: "watched")
        let seen = Seen(), failed = Seen(), paused = Seen()
        let wd = HangWatchdog(policy: UiWatchdog(pingMs: 20, reportMs: 100, failMs: 250, stutterWindowMs: 3_000, stutterBusyPct: 60, captureExcusedMs: 4_000),
                              failing: true, fails: limit(250), queue: q, sleep: { Thread.sleep(forTimeInterval: $0 + 0.3) }, lastAction: { seen.action },
                              onLate: { late, action in
                                  if case .stall(let ms, let p) = late { seen.add(ms, action); paused.add(p, action) }
                              },
                              onFail: { late, action in if case .stall(let ms, _) = late { failed.add(ms, action) } })
        wd.start()
        defer { wd.stop() }
        try await Task.sleep(for: .milliseconds(400))
        held(q, seconds: 1.5, marking: "paused hold", in: seen)
        // Until the hold is over and its stall said (a busy machine runs both late), at most 10 s.
        let deadline = Date().addingTimeInterval(10)
        while (seen.lastHoldMs == 0 || seen.all.isEmpty) && Date() < deadline {
            try await Task.sleep(for: .milliseconds(20))
        }
        #expect(failed.all.isEmpty, "a paused process failed the run: \(failed.all)")
        let s = seen.all, p = paused.all
        #expect(s.count == 1 && s.first?.action == "paused hold", "\(s)")
        #expect((p.first?.ms ?? 0) > 0, "said with its paused part: \(s), paused \(p)")
    }

    /// The real watchdog (its thread, its pings): a queue held for 1 s is reported once, with the stall's length and
    /// the last UI action; on-time beats are not.
    @Test func aHeldQueueIsReportedWithTheLastAction() async throws {
        let q = DispatchQueue(label: "watched")
        let seen = Seen()
        let wd = HangWatchdog(policy: UiWatchdog(pingMs: 20, reportMs: 400, failMs: 1_000, stutterWindowMs: 3_000, stutterBusyPct: 60, captureExcusedMs: 4_000), failing: false, queue: q,
                              lastAction: { seen.action }, onLate: { late, action in if case .stall(let ms, _) = late { seen.add(ms, action) } })
        wd.start()
        defer { wd.stop() }
        try await Task.sleep(for: .milliseconds(250))
        #expect(seen.all.isEmpty, "a free queue answers in time")
        held(q, seconds: 1.0, marking: "test: hold the queue", in: seen)
        // Until the hold is over and its stall reported (a busy machine runs both late), at most 10 s.
        let deadline = Date().addingTimeInterval(10)
        while (seen.lastHoldMs == 0 || seen.all.isEmpty) && Date() < deadline {
            try await Task.sleep(for: .milliseconds(20))
        }
        let s = seen.all
        #expect(s.count == 1, "\(s)")
        // A stall is measured from the ping that waited for it. The watch thread sleeps between pings, and the system
        // may wake a background thread's timer late (it coalesces them: under load the ping went out 150 ms into the
        // hold, and 252 ms of the 400 were measured), so the length is between the report limit and the hold. The
        // hold as it really was: its sleep wakes late on a busy machine too (a 400 ms hold measured 616 ms at a load
        // average of 67). A stall measured from anything earlier than its ping is longer than that.
        let ms = s.first?.ms ?? 0
        let hold = seen.lastHoldMs
        #expect(hold >= 1_000, "the hold ran")
        #expect(ms >= 400 && ms <= hold + 100 && s.first?.action == "test: hold the queue", "\(s), the hold took \(hold) ms")
    }

    /// A snapshot render or QA run: a stall that reaches the limit is told at once, from the watch thread, while the
    /// queue is still held (the real `onFail` ends the process). The watch thread runs at utility priority, which a
    /// busy test run may wake late (it once missed a fixed half second entirely): the test waits for the report as long
    /// as the queue stays held, and the hold marks its end, so a report that came after it names that instead.
    @Test func aTestRunThatHangsFailsWhileItHangs() async throws {
        let q = DispatchQueue(label: "watched")
        let failed = Seen()
        let wd = HangWatchdog(policy: UiWatchdog(pingMs: 20, reportMs: 100, failMs: 250, stutterWindowMs: 3_000, stutterBusyPct: 60, captureExcusedMs: 4_000), failing: true, fails: limit(250), queue: q,
                              lastAction: { failed.action }, onLate: { _, _ in }, onFail: { late, action in if case .stall(let ms, _) = late { failed.add(ms, action) } })
        wd.start()
        defer { wd.stop() }
        try await Task.sleep(for: .milliseconds(80))
        let hold = 3.0
        q.async {
            failed.mark("render test")
            Thread.sleep(forTimeInterval: hold)
            failed.mark("released")
        }
        let start = ContinuousClock.now
        while failed.all.isEmpty, ContinuousClock.now - start < .seconds(hold - 0.2) {
            try await Task.sleep(for: .milliseconds(20))
        }
        let f = failed.all
        #expect(f.count == 1, "told while the queue is still held: \(f)")
        #expect((f.first?.ms ?? 0) >= 250 && f.first?.action == "render test", "\(f)")
    }

    /// The real watchdog in a snapshot render or QA run: a queue held again and again for 0.3 s (each hold shorter than a
    /// stall, a beat getting through between two) is a stutter, told as one and failing the run, and never a stall. The
    /// time counted is what the beats waited, which a watch thread woken late only makes smaller: the holds fill the
    /// queue, so even then most of it is counted.
    @Test func aTestRunThatStuttersFails() async throws {
        let q = DispatchQueue(label: "watched")
        let seen = Seen()
        let failed = Seen()
        let wd = HangWatchdog(policy: UiWatchdog(pingMs: 20, reportMs: 1_000, failMs: 2_000, stutterWindowMs: 1_000, stutterBusyPct: 60, captureExcusedMs: 4_000),
                              failing: true, fails: limit(2_000), queue: q, lastAction: { seen.action },
                              onLate: { late, action in if case .stall(let ms, _) = late { seen.add(ms, action) } },
                              onFail: { late, action in if case .stutter = late { failed.add(Self.ms(late), action) } })
        wd.start()
        defer { wd.stop() }
        // Each hold queues the next as it ends, behind the beat that waited for it.
        let end = Date().addingTimeInterval(4)
        func hold() {
            q.async {
                seen.mark("test: stutter")
                Thread.sleep(forTimeInterval: 0.3)
                if Date() < end { hold() }
            }
        }
        hold()
        let start = ContinuousClock.now
        while failed.all.isEmpty, ContinuousClock.now - start < .seconds(4) {
            try await Task.sleep(for: .milliseconds(20))
        }
        let f = failed.all
        #expect(f.count >= 1 && f.first?.action == "test: stutter" && (f.first?.ms ?? 0) >= 600, "\(f)")
        #expect(seen.all.isEmpty, "a hold was said as a stall: \(seen.all)")
    }

    /// The real watchdog in a snapshot render or QA run, with the renderer's captures marked as `SnapshotWindow.settled`
    /// marks them: a queue held again and again by captures (0.3 s each) does not fail the run, while the same queue held
    /// between short captures by other work does. The failure this targets: a render's captures ending the run as a
    /// stutter, or the exclusion swallowing the app's own stutter along with them.
    @Test func aTestRunIsNotFailedByTheRenderersCapturesButIsByAStutterBetweenThem() async throws {
        let q = DispatchQueue(label: "watched")
        let seen = Seen()
        let failed = Seen()
        let captures = RendererCaptures()
        let wd = HangWatchdog(policy: UiWatchdog(pingMs: 20, reportMs: 1_000, failMs: 2_000, stutterWindowMs: 1_000, stutterBusyPct: 60, captureExcusedMs: 4_000),
                              failing: true, fails: limit(2_000), queue: q, captures: captures, lastAction: { seen.action },
                              onLate: { _, _ in }, onFail: { late, action in failed.add(Self.ms(late), action) })
        wd.start()
        defer { wd.stop() }
        // Each hold queues the next as it ends, behind the beat that waited for it.
        func hold(until end: Date, capture: Double, other: Double, action: String) {
            q.async {
                seen.mark(action)
                captures.capture { Thread.sleep(forTimeInterval: capture) }
                Thread.sleep(forTimeInterval: other)
                if Date() < end { hold(until: end, capture: capture, other: other, action: action) }
            }
        }
        hold(until: Date().addingTimeInterval(2.5), capture: 0.3, other: 0, action: "test: captures")
        try await Task.sleep(for: .seconds(2.6))
        #expect(failed.all.isEmpty, "the renderer's captures failed the run: \(failed.all)")
        hold(until: Date().addingTimeInterval(4), capture: 0.03, other: 0.3, action: "test: stutter between captures")
        let start = ContinuousClock.now
        while failed.all.isEmpty, ContinuousClock.now - start < .seconds(4) {
            try await Task.sleep(for: .milliseconds(20))
        }
        let f = failed.all
        #expect(f.count >= 1 && f.first?.action == "test: stutter between captures", "\(f)")
    }

    /// The real watchdog in a QA run (its thread, its pings), with captures marked as `SnapshotWindow.settled` marks
    /// them, on a queue standing in for a loaded main thread: a capture longer than the run's limit does not fail the
    /// run, the same hold by other work does, and a capture that runs past its allowance does too, while it hangs. The
    /// failure this targets: a QA shot under load ending the run as a hang (2026-12-02), or the allowance swallowing a
    /// real hang along with it.
    @Test func aQARunIsNotFailedByASlowCaptureButIsByTheAppOrAHungCapture() async throws {
        let q = DispatchQueue(label: "watched")
        let failed = Seen()
        let captures = RendererCaptures()
        let wd = HangWatchdog(policy: UiWatchdog(pingMs: 20, reportMs: 100, failMs: 250, stutterWindowMs: 3_000, stutterBusyPct: 90,
                                                 captureExcusedMs: 800),
                              failing: true, fails: limit(250), queue: q, captures: captures, lastAction: { failed.action },
                              onLate: { _, _ in }, onFail: { late, action in failed.add(Self.ms(late), action) })
        wd.start()
        defer { wd.stop() }
        /// Holds the queue for `seconds`, as a capture or not, marked `action`; waits until it has ended or the run
        /// failed (the watch thread, at utility priority, may wake late).
        func hold(_ seconds: Double, capture: Bool, action: String) async throws {
            let done = Seen()
            q.async {
                failed.mark(action)
                if capture { captures.capture { Thread.sleep(forTimeInterval: seconds) } } else { Thread.sleep(forTimeInterval: seconds) }
                failed.mark("released")
                done.add(0, "")
            }
            let start = ContinuousClock.now
            while done.all.isEmpty, ContinuousClock.now - start < .seconds(seconds + 5) {
                try await Task.sleep(for: .milliseconds(20))
            }
            // A beat after it, so the next hold starts from a fresh ping.
            try await Task.sleep(for: .milliseconds(100))
        }
        try await hold(0.6, capture: true, action: "test: slow capture")
        #expect(failed.all.isEmpty, "a capture under its allowance failed the run: \(failed.all)")
        try await hold(0.6, capture: false, action: "test: the app holds the main thread")
        #expect(failed.all.first?.action == "test: the app holds the main thread", "the app's hold went unseen: \(failed.all)")
        let before = failed.all.count
        try await hold(2.0, capture: true, action: "test: hung capture")
        let hung = failed.all.dropFirst(before)
        #expect(hung.first?.action == "test: hung capture", "a hung capture went unseen, or was seen only once it ended: \(hung)")
    }

    /// The failure this targets: **a QA shot's PNG encoding and write counted as the app's time**: they run on the main
    /// thread after the drawing (a 2360x1640 picture, up to a second under load), and a stall of 1.8 s with the
    /// drawings excused was still blamed on the app during a shot on 2026-12-02. Saving a shot is one of the renderer's
    /// captures, covering the encoding and the write (QA's shots and the snapshot renderer's windows alike).
    @Test @MainActor func savingAShotIsTheRenderersWorkNotTheApps() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("seedwell-qa-shot-save-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: dir) }
        let rep = try #require(NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: 64, pixelsHigh: 32, bitsPerSample: 8,
                                                samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB,
                                                bytesPerRow: 0, bitsPerPixel: 0))
        let captures = RendererCaptures()
        let url = dir.appendingPathComponent("shot.png")
        let before = CFAbsoluteTimeGetCurrent()
        #expect(SnapshotWindow.save(rep, to: url, captures: captures) == nil)
        let after = CFAbsoluteTimeGetCurrent()
        #expect(FileManager.default.fileExists(atPath: url.path))
        let spans = captures.spans(since: before - 1, now: after)
        #expect(spans.count == 1 && spans[0].from >= before && spans[0].to <= after, "\(spans)")
    }

    /// A late beat's length as `Seen` keeps it: a stall's, or a stutter's time held up.
    private static func ms(_ late: HangDetector.Late) -> UInt64 {
        switch late {
        case .stall(let ms, _): ms
        case .stutter(let busy, _): busy
        }
    }

    @Test func theLinesAreTheCores() {
        #expect(uiStallLine(stalledMs: 1_420, lastAction: "Pause", failing: false) == "the UI thread did not answer for 1.4 s (last action: Pause)")
        #expect(uiStallLine(stalledMs: 2_000, lastAction: "render x", failing: true).hasSuffix("so this run fails"))
        // A stall with the process paused: the core's verdict, which says it was the machine (dropped, the log
        // would blame the app).
        let paused = HangDetector.Late.stall(ms: 2_500, pausedMs: 2_300).line(lastAction: "", failing: false)
        #expect(paused == uiStallVerdict(stalledMs: 2_500, pausedMs: 2_300, lastAction: "", testRun: false).line && paused.contains("not the app"), "\(paused)")
    }
}
