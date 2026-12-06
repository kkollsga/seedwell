using System.Diagnostics;
using Microsoft.UI.Dispatching;
using uniffi.seedwell_ffi;

namespace Seedwell;

/// <summary>
/// When the UI thread was busy with the renderer's own captures (RenderTargetBitmap, for a render or a QA shot): the work
/// it was asked to do, not the app holding the user up, so the watchdog leaves it out of a stutter (the Mac's
/// RendererCaptures). A stall is a stall all the same, and the app's own work between two captures still counts. A
/// capture here spans awaits: RenderTargetBitmap draws in a frame of its own. Times in <see cref="HangWatch.Now"/> seconds.
/// </summary>
sealed class RendererCaptures
{
    /// <summary>The renderer's and QA's (the app's watchdog reads it).</summary>
    internal static readonly RendererCaptures Shared = new();

    readonly object gate = new();
    readonly List<(double From, double To)> spans = [];
    double open;
    int depth;

    /// <summary>A capture from now until the result is disposed.</summary>
    internal IDisposable Capture()
    {
        lock (gate)
        {
            if (depth++ == 0) open = HangWatch.Now;
        }
        return new End(this);
    }

    sealed class End(RendererCaptures owner) : IDisposable
    {
        public void Dispose()
        {
            var end = HangWatch.Now;
            lock (owner.gate)
            {
                if (--owner.depth > 0) return;
                owner.spans.Add((owner.open, end));
                // A minute is more than any stutter window looks back.
                owner.spans.RemoveAll(s => s.To < end - 60);
            }
        }
    }

    /// <summary>The captures that ran after <paramref name="since"/>, up to <paramref name="now"/> (one still running: until now).</summary>
    internal (double From, double To)[] Spans(double since, double now)
    {
        lock (gate)
        {
            var all = spans.Where(s => s.To > since).ToList();
            if (depth > 0) all.Add((open, now));
            return [.. all];
        }
    }
}

/// <summary>What late beats came to: one stall, or many short ones in a row.</summary>
abstract record HangLate
{
    /// <summary>The UI thread did not answer for this many milliseconds, <see cref="PausedMs"/> of them with the whole process paused (the watch thread's own sleeps overslept that much).</summary>
    internal sealed record Stall(ulong Ms) : HangLate
    {
        internal ulong PausedMs { get; init; }
    }

    /// <summary>The UI thread was held up for this much of the window, in stalls each too short to be one: the app feels frozen while no single stall shows.</summary>
    internal sealed record Stutter(ulong BusyMs, ulong WindowMs) : HangLate;
}

/// <summary>
/// When a beat of the UI thread came late: the watchdog's bookkeeping, apart from threads and clocks (the self-test drives
/// it with its own times, in seconds). The Mac's HangDetector, docs/CROSS-PLATFORM.md §1.
/// <paramref name="fails"/>: whether a stall of (ms, of them paused ms) fails the run now, the core's
/// <c>ui_stall_verdict</c> in the app; by default the app's own part against <paramref name="fail"/>.
/// </summary>
sealed class HangDetector(double report, double? fail, double stutterWindow = 3, double busyShare = 0.6, Func<ulong, ulong, bool>? fails = null)
{
    internal enum TurnKind { Ping, Wait, Fail }

    double? askedAt;
    bool failed;
    ulong pausedMs;

    /// <summary>How much of the wait for the beat on its way the whole process was paused, in ms (reset with each ping).</summary>
    internal ulong PausedMs => pausedMs;

    /// <summary>
    /// The watch thread slept: asked for <paramref name="askedMs"/>, it took <paramref name="tookMs"/>. While a beat is on
    /// its way, the core's <c>ui_watch_paused_part</c> of it adds to <see cref="PausedMs"/>: only a sleep late by a whole
    /// ping counts (the host's contract, docs/CROSS-PLATFORM.md §1), so a loaded machine's ordinary lateness never adds
    /// up to an excuse for a real hang.
    /// </summary>
    internal void Slept(ulong askedMs, ulong tookMs)
    {
        if (askedAt is not null) pausedMs += SeedwellFfiMethods.UiWatchPausedPart(askedMs, tookMs);
    }
    /// <summary>The short stalls in the last window, each from its ping to its beat: only the time the UI thread surely was busy (a beat waiting for it) is counted, never more.</summary>
    readonly List<(double From, double To)> held = [];

    /// <summary>The watch thread's turn at <paramref name="now"/>: ask for a beat, wait for the one on its way, or (Fail, how many ms) the run fails now.</summary>
    internal (TurnKind Kind, ulong Ms) Turn(double now)
    {
        if (askedAt is not double asked)
        {
            askedAt = now;
            pausedMs = 0;
            return (TurnKind.Ping, 0);
        }
        var stalled = (ulong)((now - asked) * 1000);
        if (fail is double limit && !failed && (fails?.Invoke(stalled, pausedMs) ?? stalled - Math.Min(pausedMs, stalled) >= limit * 1000))
        {
            failed = true;
            return (TurnKind.Fail, stalled);
        }
        return (TurnKind.Wait, 0);
    }

    /// <summary>
    /// The UI thread gave the beat at <paramref name="now"/>: a stall (this beat was that late), a stutter (the short
    /// stalls of the last window add up to the share of it: said once, the next one needs a span of its own), or null.
    /// <paramref name="excused"/>: the renderer's own captures, left out of a stutter's time; a stall counts whole.
    /// </summary>
    internal HangLate? Beat(double now, (double From, double To)[]? excused = null)
    {
        if (askedAt is not double asked) return null;
        askedAt = null;
        failed = false;
        var late = now - asked;
        if (late >= report)
        {
            // Said as a stall: the time around it is not said again as a stutter.
            held.Clear();
            return new HangLate.Stall((ulong)(late * 1000)) { PausedMs = pausedMs };
        }
        if (late <= 0) return null;
        var start = now - stutterWindow;
        held.Add((asked, now));
        held.RemoveAll(h => h.To <= start);
        double busy = 0;
        foreach (var h in held)
        {
            var from = Math.Max(h.From, start);
            // The captures in it (they never overlap: each runs on the UI thread).
            var own = (excused ?? []).Sum(c => Math.Max(0, Math.Min(h.To, c.To) - Math.Max(from, c.From)));
            busy += Math.Max(0, h.To - from - own);
        }
        if (busy < busyShare * stutterWindow) return null;
        held.Clear();
        return new HangLate.Stutter((ulong)Math.Round(busy * 1000), (ulong)Math.Round(stutterWindow * 1000));
    }
}

/// <summary>
/// The hang watchdog (docs/CROSS-PLATFORM.md §1, the Mac's HangWatchdog): a thread of its own asks the UI thread for a
/// beat every <c>ping_ms</c>; a beat later than <c>report_ms</c> is a stall, noted with the core's line
/// (<c>Core::ui_stall</c>) once it ends; shorter stalls that hold the UI thread up for <c>stutter_busy_pct</c> of
/// <c>stutter_window_ms</c> are a stutter, noted the same way (<c>Core::ui_stutter</c>), the renderer's own captures left
/// out. In a QA or render run a stall of <c>fail_ms</c> or a stutter fails the run: its line goes to the log and stderr
/// and the run's exit code says so. Policy and words are the core's (<c>ui_watchdog</c>).
/// </summary>
sealed class HangWatch
{
    readonly DispatcherQueue ui;
    readonly Func<Core?> core;
    readonly UiWatchdog policy = SeedwellFfiMethods.UiWatchdog();
    readonly bool testRun;
    readonly HangDetector detector;
    readonly object gate = new();
    /// <summary>The long step seen while the beat on its way waited: by the beat, the step is over, and the stall's line names it all the same.</summary>
    volatile string waitedIn = "";

    /// <summary>The watchdog's clock, in seconds (fine-grained: a short stall is what it measures).</summary>
    internal static double Now => Stopwatch.GetTimestamp() / (double)Stopwatch.Frequency;

    /// <summary>What the user (or a QA command) did last, for the stall's line.</summary>
    internal static string LastAction { get; set; } = "";

    /// <summary>The long step the UI thread is in, if any: a stall's line names it.</summary>
    internal static string Doing { get; set; } = "";

    /// <summary>A QA or render run had a stall of fail_ms or more, or a stutter (the run fails).</summary>
    internal static bool Failed { get; private set; }

    /// <summary>That stall's or stutter's line: how long, and what was done last.</summary>
    internal static string? FailedLine { get; private set; }

    public HangWatch(DispatcherQueue ui, Func<Core?> core, bool testRun)
    {
        this.ui = ui;
        this.core = core;
        this.testRun = testRun;
        detector = new HangDetector(policy.ReportMs / 1000.0, testRun ? policy.FailMs / 1000.0 : null, policy.StutterWindowMs / 1000.0, policy.StutterBusyPct / 100.0, CoreFails);
        new Thread(Watch) { IsBackground = true, Name = "hang watch" }.Start();
    }

    void Watch()
    {
        while (true)
        {
            (HangDetector.TurnKind Kind, ulong Ms) turn;
            ulong paused;
            lock (gate)
            {
                turn = detector.Turn(Now);
                paused = detector.PausedMs;
            }
            var (step, fails) = AfterTurn(turn.Kind, Doing, waitedIn);
            waitedIn = step;
            if (turn.Kind == HangDetector.TurnKind.Ping) ui.TryEnqueue(DispatcherQueuePriority.High, Beat);
            // From here at once: a hang may never end.
            if (fails) Fail("ui stall", SeedwellFfiMethods.UiStallVerdict(turn.Ms, paused, step.Length == 0 ? LastAction : $"{LastAction}, in {step}", true).Line);
            var slept = Now;
            Thread.Sleep((int)policy.PingMs);
            var took = (ulong)Math.Max(0, (Now - slept) * 1000);
            lock (gate) detector.Slept(policy.PingMs, took);
        }
    }

    /// <summary>The core decides whether a stall of (ms, of them paused ms) fails a test run: only the app's own part counts (<c>ui_stall_verdict</c>).</summary>
    internal static bool CoreFails(ulong stalledMs, ulong pausedMs) => SeedwellFfiMethods.UiStallVerdict(stalledMs, pausedMs, "", true).Fails;

    /// <summary>
    /// The watch thread's turn, after the detector's: the long step the beat on its way waited in (none once a new beat
    /// is asked for; the step seen now, else the one seen before), and whether the run fails now. A Fail turn is given
    /// once, so it fails the run also inside a named step (it was lost there once: a stall in a step only noted).
    /// </summary>
    internal static (string WaitedIn, bool Fails) AfterTurn(HangDetector.TurnKind kind, string doing, string waitedIn) =>
        kind == HangDetector.TurnKind.Ping ? ("", false) : (doing.Length > 0 ? doing : waitedIn, kind == HangDetector.TurnKind.Fail);

    /// <summary>On the UI thread: the beat.</summary>
    void Beat()
    {
        var now = Now;
        var own = RendererCaptures.Shared.Spans(now - policy.StutterWindowMs / 1000.0, now);
        HangLate? late;
        lock (gate) late = detector.Beat(now, own);
        if (late is null) return;
        var action = waitedIn.Length == 0 ? LastAction : $"{LastAction}, in {waitedIn}";
        // A stutter is known only now (a long stall already failed the run from the watch thread).
        if (testRun && late is HangLate.Stutter s) Fail("ui stutter", SeedwellFfiMethods.UiStutterLine(s.BusyMs, s.WindowMs, action, true));
        // Noted off the UI thread (the log's file, the core's developer log).
        _ = Task.Run(() => Note(late, action));
    }

    void Fail(string what, string line)
    {
        if (Failed) return;
        Failed = true;
        FailedLine = line;
        Console.Error.WriteLine(line);
        AppLog.Write($"{what}: {line}");
    }

    void Note(HangLate late, string action)
    {
        try
        {
            switch (late)
            {
                case HangLate.Stall s:
                    // The machine's pause is no stall of the app's: noted under a name of its own (the core's event process-paused).
                    var v = SeedwellFfiMethods.UiStallVerdict(s.Ms, s.PausedMs, action, false);
                    AppLog.Write($"{(v.Machine ? "process paused" : "ui stall")}: {core()?.UiStallPaused(s.Ms, s.PausedMs, action) ?? v.Line}");
                    break;
                case HangLate.Stutter t:
                    AppLog.Write($"ui stutter: {core()?.UiStutter(t.BusyMs, t.WindowMs, action) ?? SeedwellFfiMethods.UiStutterLine(t.BusyMs, t.WindowMs, action, false)}");
                    break;
            }
        }
        catch (Exception e)
        {
            AppLog.Write($"ui stall not noted: {e.Message}");
        }
    }
}

/// <summary>QA: the detector's promises, ported from the Mac's HangWatchdogTests. Each names the way it can fail. Answers "detector ok", or what failed.</summary>
static class HangDetectorSelfTest
{
    /// <summary>Beats <paramref name="late"/> seconds late, one per ping of 0.25 s from <paramref name="from"/> for <paramref name="seconds"/>: what each beat was said to be.</summary>
    static List<HangLate> Beats(HangDetector d, double from, double seconds, double late, List<string> failures)
    {
        var said = new List<HangLate>();
        var t = from;
        while (t < from + seconds)
        {
            if (d.Turn(t).Kind != HangDetector.TurnKind.Ping) failures.Add($"no ping at {t}");
            if (d.Beat(t + late) is HangLate l) said.Add(l);
            // The next ping at the watch thread's next turn after the beat.
            t += Math.Floor(late / 0.25) * 0.25 + 0.25;
        }
        return said;
    }

    internal static string Run()
    {
        var failures = new List<string>();
        void Expect(bool ok, string what) { if (!ok) failures.Add(what); }

        // A hang that never ends fails the run from the watch thread, once; a stall that ends is said with its length.
        var d = new HangDetector(1.0, 2.0);
        Expect(d.Turn(10).Kind == HangDetector.TurnKind.Ping, "first turn is a ping");
        Expect(d.Turn(11).Kind == HangDetector.TurnKind.Wait, "a beat on its way is waited for");
        Expect(d.Turn(12.5) is (HangDetector.TurnKind.Fail, 2500), "a hang of 2.5 s fails the run");
        Expect(d.Turn(12.75).Kind == HangDetector.TurnKind.Wait, "a hang fails the run once");
        Expect(d.Beat(13) is HangLate.Stall(3000), "the stall that ended is 3 s long");

        // The Fail turn fails the run also inside a long step, naming it; a step seen while waiting is kept for the beat's
        // line; a new ping forgets it.
        Expect(HangWatch.AfterTurn(HangDetector.TurnKind.Fail, "the library's model", "") == ("the library's model", true), "a stall inside a named step does not fail the run");
        Expect(HangWatch.AfterTurn(HangDetector.TurnKind.Fail, "", "") == ("", true), "a stall outside a step does not fail the run");
        Expect(HangWatch.AfterTurn(HangDetector.TurnKind.Wait, "", "the library's model") == ("the library's model", false), "the step the beat waited in was forgotten before the beat");
        Expect(HangWatch.AfterTurn(HangDetector.TurnKind.Ping, "the library's model", "x") == ("", false), "a new beat kept the old step");

        // Short stalls in a row are a stutter, said once for its span, never a stall (the Share window after adding a 914 GB folder).
        d = new HangDetector(1.0, 2.0, 3, 0.6);
        var said = Beats(d, 0, 3, 0.8, failures);
        Expect(said.Count == 1 && said[0] is HangLate.Stutter { BusyMs: >= 1800 and <= 3000, WindowMs: 3000 }, $"short stalls in a row: {string.Join(", ", said)}");
        var next = Beats(d, 3, 0.9, 0.8, failures);
        Expect(next.Count == 0, $"said once, the next needs a span of its own: {string.Join(", ", next)}");

        // Busy for less than the share (40 %), or briefly, is no stutter, however long it goes on; nor are on-time beats.
        d = new HangDetector(1.0, 2.0, 3, 0.6);
        Expect(Beats(d, 0, 20, 0.1, failures).Count == 0, "40 % busy is a stutter");
        Expect(Beats(d, 20, 20, 0, failures).Count == 0, "on-time beats are a stutter");
        Expect(Beats(d, 40, 1.2, 0.8, failures).Count == 0, "1.6 s held up of 3 s is a stutter");

        // A long stall's time is not said again as part of a stutter (1.5 s of stall and 0.6 s of short stalls would be 70 %).
        d = new HangDetector(1.0, null, 3, 0.6);
        said = [.. Beats(d, 1, 0.25, 1.5, failures), .. Beats(d, 2.5, 0.75, 0.2, failures)];
        Expect(said.Count == 1 && said[0] is HangLate.Stall(1500), $"a stall is also a stutter: {string.Join(", ", said)}");

        // A run failing as a stutter while it does what it was asked (captures of 0.4 s with 50 ms between): not a stutter.
        d = new HangDetector(1.0, 2.0, 3, 0.6);
        var own = new List<(double From, double To)>();
        said = [];
        var t = 0.0;
        while (t < 6)
        {
            own.Add((t, t + 0.4));
            Expect(d.Turn(t + 0.05).Kind == HangDetector.TurnKind.Ping, "captures: a ping");
            if (d.Beat(t + 0.4, [.. own]) is HangLate l) said.Add(l);
            t += 0.45;
        }
        Expect(said.Count == 0, $"the renderer's own captures were said: {string.Join(", ", said)}");
        // But the exclusion must not swallow the app's own stutter: between short captures the app holds the thread 0.35 s.
        while (t < 12)
        {
            own.Add((t, t + 0.05));
            Expect(d.Turn(t + 0.01).Kind == HangDetector.TurnKind.Ping, "between captures: a ping");
            if (d.Beat(t + 0.4, [.. own]) is HangLate l) said.Add(l);
            t += 0.45;
        }
        Expect(said.Any(l => l is HangLate.Stutter), $"a stutter between captures went unsaid: {string.Join(", ", said)}");
        // A capture as long as a stall is still a stall.
        Expect(d.Turn(20).Kind == HangDetector.TurnKind.Ping, "a long capture: a ping");
        Expect(d.Beat(21.5, [.. own, (19.9, 21.5)]) is HangLate.Stall(1500), "a capture as long as a stall is not a stall");

        // The core's stall verdict (docs/CROSS-PLATFORM.md §1), as the app's watch thread uses it. The failures: a stall
        // in which the watch thread overslept (the machine stopped the whole process) fails the run as the app's hang;
        // or the excuse reaches a stall where the watch thread was on time, or a loaded machine's ordinary lateness
        // (each sleep 90 ms late) adds up to one.
        var w = SeedwellFfiMethods.UiWatchdog();
        HangDetector Fresh() => new(w.ReportMs / 1000.0, w.FailMs / 1000.0, w.StutterWindowMs / 1000.0, w.StutterBusyPct / 100.0, HangWatch.CoreFails);
        // The watch thread's turns while the UI thread holds the beat for `hold` s, each sleep taking what `sleep` says: whether the run failed, and the stall.
        (bool Failed, HangLate? Said) Watch(HangDetector d, double hold, Func<int, double> sleep)
        {
            var (now, n, failed) = (100.0, 0, false);
            Expect(d.Turn(now).Kind == HangDetector.TurnKind.Ping, "verdict: a ping");
            var asked = now;
            while (now < asked + hold)
            {
                var took = sleep(n++);
                d.Slept(w.PingMs, (ulong)Math.Round(took * 1000));
                now = Math.Min(now + took, asked + hold);
                if (d.Turn(now).Kind == HangDetector.TurnKind.Fail) failed = true;
            }
            return (failed, d.Beat(asked + hold));
        }
        var (hung, stall) = Watch(Fresh(), 2.5, _ => 0.25);
        Expect(hung && stall is HangLate.Stall { Ms: 2500, PausedMs: 0 }, $"an on-time watch thread and a 2.5 s UI stall did not fail the run: {hung} {stall}");
        (hung, stall) = Watch(Fresh(), 2.5, n => n == 0 ? 2.55 : 0.25);
        Expect(!hung && stall is HangLate.Stall { PausedMs: 2300 }, $"a 2.5 s stall with the watch thread 2.3 s late failed the run: {hung} {stall}");
        if (stall is HangLate.Stall p)
        {
            var v = SeedwellFfiMethods.UiStallVerdict(p.Ms, p.PausedMs, "", true);
            Expect(v.Machine && !v.Fails, $"a 2.5 s stall with the watch thread 2.3 s late is not the machine's: {v.Line}");
        }
        (hung, stall) = Watch(Fresh(), 2.5, _ => 0.34);
        Expect(hung && stall is HangLate.Stall { PausedMs: 0 }, $"a 2.5 s stall with each sleep 90 ms late was excused: {hung} {stall}");

        return failures.Count == 0 ? "detector ok" : $"detector failed: {string.Join(" || ", failures)}";
    }
}
