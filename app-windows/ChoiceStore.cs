using uniffi.seedwell_ffi;

namespace Seedwell;

/// <summary>
/// The one chooser per torrent that the starting notifier, the chooser window and the list under a held row share
/// (SPEC 7A.6), as the core keeps them (<c>Choices</c>, seedwell-ffi chooser.rs): its ticks, Start, Cancel and a category
/// change are the core's; the Mac's ChoiceStore. This only tells what draws a chooser that it changed, shows Cancel's
/// quiet note and tells the app that a torrent was resolved.
/// </summary>
sealed class ChoiceStore
{
    readonly App app;
    // Active read-only availability probe pollers, by torrent id (token prevents a cancelled poll from clearing a newer one).
    readonly Dictionary<string, (Guid Token, CancellationTokenSource Cts)> probeTasks = [];

    internal Choices Choices { get; }

    /// <summary>A chooser changed (a tick, a fold, a category, Start or Cancel): whatever draws one reads it again.</summary>
    internal event Action? Changed;

    /// <summary>Start or Cancel resolved a torrent: a chooser window open for it closes.</summary>
    internal event Action<string>? Resolved;

    public ChoiceStore(App app)
    {
        this.app = app;
        Choices = new Choices(app.Core);
    }

    /// <summary>The shared chooser of <paramref name="id"/>, loaded the first time (<paramref name="reopen"/>: a running torrent's Choose…).</summary>
    internal Chooser? Chooser(string id, bool reopen = false)
    {
        var had = Choices.Loaded(id) is not null;
        var c = Choices.Chooser(id, reopen);
        if (!had && c is not null) OnChanged();
        return c;
    }

    /// <summary>The shared chooser, loaded off the UI thread when there is none yet (a window about to open, the held list).</summary>
    internal async Task<Chooser?> Load(string id, bool reopen = false)
    {
        var had = Choices.Loaded(id) is not null;
        Chooser? c = null;
        try { c = await Task.Run(() => Choices.Load(id, reopen)); }
        catch (Exception e) { AppLog.Write($"chooser of {Short(id)} not loaded: {e.Message}"); }
        if (!had && c is not null) OnChanged();
        return c;
    }

    /// <summary>The chooser of <paramref name="id"/> when one is loaded (never loads).</summary>
    internal Chooser? Loaded(string id) => Choices.Loaded(id);

    /// <summary>Cancel would move a .torrent file to the Recycle Bin (so Shift has something to keep).</summary>
    internal bool HasSource(string id) => Choices.HasSource(id);

    /// <summary>
    /// The chooser of <paramref name="id"/> as drawn now, without its rows: a list reads the rows it draws
    /// (<see cref="ChooserRows"/>; the list can hold 200 000 files).
    /// </summary>
    internal ChooserPage? Page(string id) => Loaded(id)?.Page(HasSource(id), 0, 0);

    /// <summary>A click in a chooser: <paramref name="body"/> changes it in the core; everything that shows it draws again.</summary>
    internal void Edit(string id, Action<Chooser> body)
    {
        if (Loaded(id) is not Chooser c) return;
        body(c);
        OnChanged();
    }

    /// <summary>Starts a read-only peer availability probe for <paramref name="id"/> and polls at the core's cadence until done.</summary>
    internal Task CheckAvailability(string id)
    {
        StopProbe(id);
        var token = Guid.NewGuid();
        var cts = new CancellationTokenSource();
        probeTasks[id] = (token, cts);
        return RunProbe(id, token, cts);
    }

    async Task RunProbe(string id, Guid token, CancellationTokenSource cts)
    {
        var ct = cts.Token;
        try
        {
            AvailabilityProbeInfo initial;
            try { initial = await Task.Run(() => app.Core.ProbeAvailability(id), ct); }
            catch (OperationCanceledException) { return; }
            catch (Exception e) { AppLog.Write($"availability probe of {Short(id)} failed: {CoreCalls.Message(e)}"); return; }
            if (ct.IsCancellationRequested) return;
            Loaded(id)?.SetAvailability(initial);
            OnChanged();
            if (initial.State != AvailabilityProbeState.Checking) return;
            var pollMs = initial.PollMs;
            while (!ct.IsCancellationRequested)
            {
                try { await Task.Delay(Math.Max(100, (int)pollMs), ct); }
                catch (OperationCanceledException) { break; }
                if (ct.IsCancellationRequested || Loaded(id) is null) break;
                AvailabilityProbeInfo snap;
                try { snap = await Task.Run(() => app.Core.AvailabilityProbe(id), ct); }
                catch (OperationCanceledException) { break; }
                catch (Exception e) { AppLog.Write($"availability poll of {Short(id)} failed: {CoreCalls.Message(e)}"); break; }
                if (ct.IsCancellationRequested) break;
                Loaded(id)?.SetAvailability(snap);
                OnChanged();
                pollMs = snap.PollMs;
                if (snap.State != AvailabilityProbeState.Checking) break;
            }
        }
        finally
        {
            if (probeTasks.TryGetValue(id, out var entry) && entry.Token == token)
            {
                probeTasks.Remove(id);
            }
            cts.Dispose();
        }
    }

    internal void StopProbe(string id)
    {
        if (probeTasks.Remove(id, out var entry))
        {
            entry.Cts.Cancel();
        }
    }

    /// <summary>
    /// Start (or a running torrent's Download): the ticks go to the engine. Returns at once; what shows the chooser closes
    /// once the engine took it, or the core's reason is an alert.
    /// </summary>
    internal void Confirm(string id)
    {
        StopProbe(id);
        CoreCalls.InOrder("chooser start", () => Choices.Confirm(id), () =>
        {
            ChooserList.Forget(id);
            OnChanged();
            Resolved?.Invoke(id);
            app.Refreshed();
        }, e =>
        {
            OnChanged();
            app.Alert(new SyncAlert(e, ""));
        });
    }

    /// <summary>Cancel: the held torrent is removed, its .torrent file to the Recycle Bin unless <paramref name="keepFile"/> (Shift).</summary>
    internal void Cancel(string id, bool keepFile)
    {
        StopProbe(id);
        CoreCalls.InOrder("chooser cancel", () => Choices.Cancel(id, keepFile), note =>
        {
            ChooserList.Forget(id);
            OnChanged();
            Resolved?.Invoke(id);
            // A file that could not go never stops the removal: its note is quiet.
            if (note is CancelNote n) app.Notify(n.Title, n.Body);
            app.Refreshed();
        });
    }

    /// <summary>The pill's menu and the chooser's Change: the core plans the torrent again and rebuilds the shared chooser.</summary>
    internal void ChangeCategory(string id, Category category) =>
        CoreCalls.InOrder("chooser category", () => Choices.ChangeCategory(id, category), () => { OnChanged(); app.Refreshed(); });

    /// <summary>Start or Cancel resolved <paramref name="id"/> elsewhere (the notifier): what showed it closes; a Cancel's note is quiet.</summary>
    internal void ResolvedElsewhere(string id, CancelNote? note = null)
    {
        StopProbe(id);
        ChooserList.Forget(id);
        OnChanged();
        Resolved?.Invoke(id);
        if (note is CancelNote n) app.Notify(n.Title, n.Body);
    }

    /// <summary>A non-shared chooser closed: cancel any active probe and forget it in the core.</summary>
    internal void Drop(string id)
    {
        StopProbe(id);
        ChooserList.Forget(id);
        Choices.Forget(id);
        OnChanged();
    }

    internal void OnChanged() => Changed?.Invoke();

    static string Short(string id) => id[..Math.Min(8, id.Length)];
}
