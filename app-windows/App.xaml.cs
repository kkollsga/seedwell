using H.NotifyIcon;
using Microsoft.UI.Dispatching;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using uniffi.seedwell_ffi;

namespace Seedwell;

/// <summary>
/// The app: the core, the notification-area icon (drawn live from the core's icon model), the tray flyout (the
/// core's menu model) and the library window. Closing the library window keeps the app running in the tray; Quit
/// stops the core and ends it.
/// </summary>
public partial class App : Application
{
    public static new App? Current { get; private set; }

    internal Core Core { get; private set; } = null!;
    /// <summary>The library window's state, for the app's life (the core's Library: place, search, folds, selection).</summary>
    internal Library Library { get; private set; } = null!;
    string foldsFile = "";
    /// <summary>One for the app's life: which torrents just arrived (the menu lists them first).</summary>
    internal Arrivals Arrivals { get; } = new();
    internal IconState IconState { get; } = new();
    /// <summary>The Folder Sync menu's stop-syncing confirmation (one open at a time).</summary>
    internal SyncRemoval SyncRemoval { get; } = new();
    /// <summary>
    /// The windows Windows has (the core's HostWindow): commands that need another are not offered (row_commands, the
    /// sidebar's adds and menus). Not yet: the chooser, custom goal, rules editor, player, Tracker Info, favorite
    /// editing and a channel's Share dialog.
    /// </summary>
    /// <summary>What this host can do beyond its windows (the core's HostFeature): on-demand folders, over Cloud Files.</summary>
    internal static HostFeature[] HostFeatures { get; } = [HostFeature.OnDemandFolders];

    internal static HostWindow[] HostWindows { get; } = [HostWindow.GetInfo, HostWindow.MoveTo, HostWindow.NewChannel, HostWindow.ChatDialogs, HostWindow.AddFolder, HostWindow.FolderEditor, HostWindow.FolderShare, HostWindow.ChannelShare, HostWindow.FileList, HostWindow.Chooser, HostWindow.Player, HostWindow.TrackerInfo, HostWindow.FavoriteEditing, HostWindow.RulesEditor, HostWindow.ChatGroups, HostWindow.QuickSend];
    /// <summary>Notifications (the core's Notices), the core's questions, and the settings banner.</summary>
    internal Notifier? Notifier { get; private set; }
    /// <summary>Whether other devices can reach this PC (the core's, one per run; Folder Sync's page draws it).</summary>
    internal SyncReach Reach => reach ??= new SyncReach(Core);
    SyncReach? reach;
    /// <summary>The torrent proxy, as its views share it.</summary>
    internal ProxyUi Proxy => proxy ??= new ProxyUi(this);
    ProxyUi? proxy;
    internal Prompts Prompts { get; private set; } = null!;
    internal SettingsBannerView Banner { get; } = new();
    /// <summary>The small chat dialogs (New Topic…, Rename…, Leave…, ...).</summary>
    internal ChatDialogs ChatDialogs { get; private set; } = null!;
    readonly SleepGuard sleep = new();
    /// <summary>The app's updates (the core's Updates): its timer, checks and installs.</summary>
    internal Updater Updater { get; private set; } = null!;
    bool wasDownloading;

    DispatcherQueue ui = null!;
    DispatcherQueueTimer iconTimer = null!;
    TaskbarIcon? tray;
    bool quietTray;
    string trayToolTip = "";
    QaPipe? qaPipe;
    /// <summary>QA (a --state-dir run with SEEDWELL_QA_NO_TRAY=1): the first icon fails as with no notification area.</summary>
    bool failTrayOnce = Program.StateDir is not null && Environment.GetEnvironmentVariable("SEEDWELL_QA_NO_TRAY") == "1";
    IconLook? drawn;
    string? iconError;
    MainWindow? main;
    FlyoutWindow? flyout;
    bool quitting;
    /// <summary>The core is there (it starts off the UI thread) and all that needs it is made (<see cref="CoreStarted"/>'s turns); until then what arrives waits in <see cref="pending"/>.</summary>
    bool started;

    /// <summary>The core is there and <see cref="CoreStarted"/>'s turns are running: a core event waits for the end of them too (<see cref="Dispatch"/>).</summary>
    bool startingTurns;

    /// <summary>The full icon is being made or was: its menu may ask the core (the turns after the flyout, before <see cref="started"/>).</summary>
    bool trayFull;
    bool quitBeforeCore;
    readonly List<Action> pending = [];
    /// <summary>Kept alive for its ColorValuesChanged event (the light/dark taskbar changes the icon's grey).</summary>
    readonly Windows.UI.ViewManagement.UISettings uiSettings = new();

    public App()
    {
        Current = this;
        // The visual QA run draws one theme per run (the app's theme is fixed once it starts).
        if (Program.Render is { } render)
        {
            RequestedTheme = render.Light ? ApplicationTheme.Light : ApplicationTheme.Dark;
        }
        // A QA run's pictures, likewise (qa\run.ps1 proxy).
        else if (Program.QaControl && Environment.GetEnvironmentVariable("SEEDWELL_QA_THEME") is string qaTheme)
        {
            RequestedTheme = qaTheme == "light" ? ApplicationTheme.Light : ApplicationTheme.Dark;
        }
        InitializeComponent();
        // The app ends only by Exit, after the core's shutdown: by default it ends when its last window closes, which
        // Quit does first, and the process could end before the core had saved and sent its "stopped" announces.
        DispatcherShutdownMode = DispatcherShutdownMode.OnExplicitShutdown;
    }

    internal static ulong Now() => (ulong)DateTimeOffset.UtcNow.ToUnixTimeMilliseconds();

    /// <summary>The core's snapshot; every one goes through <see cref="Arrivals"/>.</summary>
    internal Snapshot TakeSnapshot()
    {
        var s = Core.Snapshot();
        // A new download goes to the library window, which shows it, flags Downloads or remembers it (Rust decides).
        foreach (var id in Arrivals.Observe(s, Now()))
        {
            var outcome = Library.NewDownload(id, main?.Pane.Context() ?? new WindowContext(false, [], null, 0));
            AppLog.Write($"new download {id}: {outcome}");
            main?.Pane.Refresh();
        }
        return s;
    }

    protected override async void OnLaunched(LaunchActivatedEventArgs args)
    {
        ui = DispatcherQueue.GetForCurrentThread();
        if (Program.Render is { } render)
        {
            RenderSnapshots(render.Dir, render.Light);
            return;
        }
        // The app's real data folder, as the core picks it on Windows (%LOCALAPPDATA%\Seedwell), unless --state-dir.
        var dir = Program.StateDir ?? Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "Seedwell");
        AppLog.Open(dir);
        if (Program.QaControl)
        {
            qaPipe = new QaPipe(this, dir);
        }
        AppLog.Write($"launch: state {dir}, {Program.Routes.Length} to open");
        // The UI thread is watched from the start; in a QA run a stall of fail_ms fails it (qa/run.ps1 reads the log).
        _ = new HangWatch(ui, () => Core, Program.QaControl);
        if (await GoBackAfterFailedLaunches(dir))
        {
            return;
        }
        // The icon at once, in its plain look; its menu and the flyout come with the core.
        CreateTray();
        StartCore(dir, 0);
    }

    /// <summary>
    /// Starts the core off the UI thread (docs/CROSS-PLATFORM.md §1: it opens the state, loads every torrent and reads
    /// the library once, which takes a while for a big library), then <see cref="CoreStarted"/> on the UI thread. The
    /// previous run may still be quitting and hold the state (up to 120 s while trackers hear "stopped"): it is waited
    /// for quietly, as the Mac's startCore does.
    /// </summary>
    void StartCore(string dir, int waitedSecs)
    {
        // A --state-dir run (QA, tests) is isolated: the core refuses it when a configured folder lies in the user's
        // profile outside the temp folder, and it trashes into <state>\Trash, never the Recycle Bin.
        var forbidden = Program.StateDir is null ? null : Environment.GetFolderPath(Environment.SpecialFolder.UserProfile);
        // QA only (an isolated run): a core that takes this long to start (SEEDWELL_QA_SLOW_CORE_MS).
        var slow = Program.StateDir is not null && int.TryParse(Environment.GetEnvironmentVariable("SEEDWELL_QA_SLOW_CORE_MS"), out var ms) ? ms : 0;
        var clock = System.Diagnostics.Stopwatch.StartNew();
        _ = Task.Run(() =>
        {
            if (slow > 0 && waitedSecs == 0) Thread.Sleep(slow);
            var core = new Core(new CoreOptions(dir, false, false, forbidden));
            // The first library read may wait for the engine: done here, so the UI thread's reads find it.
            _ = core.Snapshot();
            // What the start looks up on the disk: here too.
            startFolds = ReadFolds(dir);
            startInstaller = Updater.HasInstaller();
            return core;
        }).ContinueWith(t => ui.TryEnqueue(() => CoreStarted(t, dir, waitedSecs, clock.ElapsedMilliseconds)));
    }

    void CoreStarted(Task<Core> t, string dir, int waitedSecs, long ms)
    {
        if (!t.IsCompletedSuccessfully)
        {
            // The core's sentence (a CoreException's own message carries its record's fields).
            var error = t.Exception is { } ex ? CoreCalls.Message(ex) : "";
            // The control socket says "another instance"; the state database, opened first, says it is locked.
            bool busy = new[] { "another instance", "Database already open", "Cannot acquire lock", "being used by another process" }.Any(b => error.Contains(b, StringComparison.OrdinalIgnoreCase));
            // Quit while waiting for a previous run: there is no core to shut down yet.
            if (quitBeforeCore)
            {
                AppLog.Write("quit: before the core started");
                Environment.Exit(0);
            }
            if (busy && waitedSecs < 150)
            {
                if (waitedSecs % 10 == 0) AppLog.Write($"launch: the previous run is still quitting; waiting ({waitedSecs} s so far)");
                var timer = ui.CreateTimer();
                timer.Interval = TimeSpan.FromSeconds(1);
                timer.IsRepeating = false;
                timer.Tick += (_, _) => StartCore(dir, waitedSecs + 1);
                timer.Start();
                return;
            }
            Fatal(dir, error);
            return;
        }
        Core = t.Result;
        startingTurns = true;
        AppLog.Write($"launch: core ready after {ms} ms");
        // Each step is a turn of the UI thread of its own, so the app answers between them (the app never hangs: all of
        // them are 270 ms on a quiet PC, 2.3 s under a Rust compile). What arrives meanwhile waits for the last one
        // (Ready, Dispatch): nothing finds a half-made app. Each is named for a stall's line and timed for the log.
        var times = new List<string>();
        // QA only (an isolated run): each step takes at least this long (SEEDWELL_QA_SLOW_START_STEP_MS).
        var slowStep = Program.StateDir is not null && int.TryParse(Environment.GetEnvironmentVariable("SEEDWELL_QA_SLOW_START_STEP_MS"), out var stepMs) ? stepMs : 0;
        var steps = new Queue<(string Doing, Action Work)>([
            ("the core's events", () =>
            {
                Notifier = new Notifier(this, Core, ui);
                Prompts = new Prompts(this);
                Banner.Changed += () => LibraryWindowIfCreated?.Pane.Refresh();
                Core.SetListener(new Listener(this));
                PowerWatch.Start(Core);
                NetWatch.Start(Core);
            }),
            ("the library window", () => CreateLibrary(dir, startFolds)),
            ("the updater", () =>
            {
                Updater = new Updater(this, Core, startInstaller);
                Updater.Changed += () => flyout?.UpdateChanged();
            }),
            // On-demand folders over Cloud Files (item 6); in an isolated run the core hosts only the folders inside its
            // own state folder.
            ("the cloud host", () => { Cloud = new CloudHost(this); Cloud.Start(); }),
            ("the settings", ApplySettings),
            ("the flyout", () =>
            {
                flyout = new FlyoutWindow(this);
                TaskbarWatch.Start(flyout!.Hwnd, TaskbarCreated);
                // A drive came or went: the core looks at the folders torrents save to (off the UI thread: it reads them).
                DriveWatch.Start(flyout.Hwnd, () => Task.Run(() => Core.VolumesChanged()));
                // The PC going to sleep and waking: the core's announces (the Mac's willSleep and didWake).
                SleepWatch.Start(flyout.Hwnd, () => Core);
            }),
            ("the tray icon", () =>
            {
                // The plain icon of the start gives way to the full one (its menu and flyout): one icon, never two.
                tray?.Dispose();
                tray = null;
                quietTray = false;
                trayFull = true;
                CreateTray();
            }),
            ("the icon", () =>
            {
                iconTimer = ui.CreateTimer();
                iconTimer.IsRepeating = false;
                iconTimer.Tick += (_, _) => UpdateIcon();
                UpdateIcon();
                // A theme change redraws the icon at once (it fires off the UI thread).
                uiSettings.ColorValuesChanged += (_, _) => ui.TryEnqueue(() =>
                {
                    drawn = null;
                    iconTimer.Stop();
                    UpdateIcon();
                });
            }),
            ("what waited", () =>
            {
                started = true;
                startingTurns = false;
                // What arrived while the core started (a second launch's links, QA commands, Show), in order.
                var waiting = pending.ToArray();
                pending.Clear();
                if (waiting.Length > 0) AppLog.Write($"launch: {waiting.Length} waited for the core");
                foreach (var run in waiting)
                {
                    run();
                }
                if (Program.Routes.Length > 0)
                {
                    Open(Program.Routes);
                }
                // Started by a click on a notification while the app was not running: what it opens.
                if (Program.NoticeClick is string click)
                {
                    Notifier!.Clicked(click);
                }
                // The files already in the watch folders, offered once ever.
                Prompts.Backlog();
            }),
        ]);
        void NextStep()
        {
            // Quit from the full icon's menu between two steps: the core is going, the rest would use it.
            if (quitting) return;
            var (doing, work) = steps.Dequeue();
            var c = System.Diagnostics.Stopwatch.StartNew();
            HangWatch.Doing = doing;
            // (Excused as a capture: a stall made here still fails the run, steps in a row made slow are not a stutter.)
            if (slowStep > 0) using (RendererCaptures.Shared.Capture()) Thread.Sleep(slowStep);
            work();
            HangWatch.Doing = "";
            times.Add($"{doing} {c.ElapsedMilliseconds}");
            if (steps.Count > 0) ui.TryEnqueue(NextStep);
            else AppLog.Write($"launch: on the UI thread, ms: {string.Join(", ", times)}");
        }
        NextStep();
    }

    /// <summary>The window on a transfer: its place, the row selected, Get Info on it (a notice's click, the Mac's showMain(nil, id)).</summary>
    internal void ShowTransfer(string id)
    {
        if (!Ready(() => ShowTransfer(id))) return;
        ShowMainWindow();
        Library.RevealRow(id);
        LibraryWindow.Pane.Refresh();
        OpenInfo(id);
    }

    /// <summary>
    /// The core could not start (a damaged state, a folder it refuses, …): the app never runs on without it. As the Mac's
    /// fatal: an alert with the core's sentence, Quit, and the core's ways out (<c>recovery_actions</c>: Go Back to the
    /// kept version, Install the Release; neither touches the data); the chosen one is started, then the app ends. An
    /// isolated run (QA, tests) shows no window nobody could answer: it logs what it would offer and ends.
    /// </summary>
    void Fatal(string dir, string error)
    {
        // The window's words need no core (it is what failed).
        var texts = SeedwellFfiMethods.StartFailureTexts();
        AppLog.Write($"launch refused: {error}");
        RecoveryAction[] actions;
        try { actions = SeedwellFfiMethods.RecoveryActions(dir, Updater.InstallDir, Updater.Repo, Updater.RelaunchArgs); }
        catch (Exception e) { AppLog.Write($"recovery actions failed: {e.Message}"); actions = []; }
        AppLog.Write($"launch: recovery offered: {(actions.Length == 0 ? "none" : string.Join(", ", actions.Select(a => a.Title)))}");
        if (Program.StateDir is not null)
        {
            Console.Error.WriteLine($"{texts.Title}: {error}");
            Environment.Exit(2);
        }
        tray?.Dispose();
        tray = null;
        var w = new Window { Title = texts.Title };
        var panel = new StackPanel { Margin = new Thickness(24), Spacing = 12, MaxWidth = 520 };
        panel.Children.Add(new TextBlock { Text = texts.Title, FontSize = 18, FontWeight = Microsoft.UI.Text.FontWeights.SemiBold, TextWrapping = TextWrapping.Wrap });
        panel.Children.Add(new TextBlock { Text = error, TextWrapping = TextWrapping.Wrap, IsTextSelectionEnabled = true });
        var buttons = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8, HorizontalAlignment = HorizontalAlignment.Right };
        var quit = new Button { Content = texts.QuitTitle, MinWidth = 80, Style = (Style)Resources["AccentButtonStyle"] };
        ToolTipService.SetToolTip(quit, texts.QuitHelp);
        quit.Click += (_, _) => Environment.Exit(1);
        buttons.Children.Add(quit);
        foreach (var a in actions)
        {
            var b = new Button { Content = a.Title, MinWidth = 80 };
            ToolTipService.SetToolTip(b, a.Help);
            var command = a.Command;
            b.Click += async (_, _) =>
            {
                AppLog.Write($"launch: recovery chosen: {a.Title}");
                await Updater.StartDetached(command);
                Environment.Exit(1);
            };
            buttons.Children.Add(b);
        }
        panel.Children.Add(buttons);
        w.Content = panel;
        w.Closed += (_, _) => Environment.Exit(1);
        w.AppWindow.Resize(new Windows.Graphics.SizeInt32(600, 280));
        w.Activate();
    }

    /// <summary>True when the core is there; else <paramref name="run"/> waits until it is (the UI thread never waits).</summary>
    bool Ready(Action run)
    {
        if (started)
        {
            return true;
        }
        pending.Add(run);
        return false;
    }

    /// <summary>
    /// What a command line or a clicked link opens (the core's LinkRoute, from command_line_routes or route_link): things
    /// to add go to <see cref="Add"/> together; each other route opens its window.
    /// </summary>
    internal void Open(LinkRoute[] routes)
    {
        if (!ui.HasThreadAccess)
        {
            ui.TryEnqueue(() => Open(routes));
            return;
        }
        if (!Ready(() => Open(routes)))
        {
            return;
        }
        var sources = routes.OfType<LinkRoute.AddSource>().Select(r => r.Source).ToArray();
        if (sources.Length > 0)
        {
            Add(sources);
        }
        foreach (var route in routes.Where(r => r is not LinkRoute.AddSource))
        {
            AppLog.Write($"open: {route.GetType().Name}");
            switch (route)
            {
                case LinkRoute.ReceiveFile receive:
                    ShowPlace(new LibraryPlace.QuickSend());
                    QuickSendPage.Receive(this, receive.Link);
                    break;
                case LinkRoute.JoinChannel j:
                    ShowMainWindow();
                    NewChannelDialog.Show(this, j.Link);
                    break;
                case LinkRoute.PairDevice p:
                    // Settings › Devices, Pair with a Link… filled in.
                    ShowPlace(new LibraryPlace.Settings());
                    // On the Devices tab, where its section is.
                    LibraryWindow.Pane.SettingsPageShown?.Show(SettingsTab.Devices);
                    LibraryWindow.Pane.SettingsPageShown?.Devices.ShowPaste(p.Link);
                    break;
                case LinkRoute.ShowFolder f:
                    ShowPlace(new LibraryPlace.FolderSync());
                    LibraryWindow.Pane.SyncPage?.Choose(f.FolderId);
                    break;
                case LinkRoute.ShareFolder sf:
                    ShowPlace(new LibraryPlace.FolderSync());
                    LibraryWindow.Pane.SyncPage?.Choose(sf.FolderId);
                    ShareDialog.Show(this, sf.FolderId);
                    break;
                case LinkRoute.SharePath sp:
                    // A folder not synced yet: its Share dialog syncs it with the first link.
                    ShareDialog.ShowNew(this, sp.Path);
                    break;
                case LinkRoute.AddFolder af:
                    ShowPlace(new LibraryPlace.FolderSync());
                    AddFolderDialog.Show(this, af.Link);
                    break;
                case LinkRoute.Problem problem:
                    Alert(new SyncAlert(problem.Title, problem.Text));
                    break;
            }
        }
    }

    /// <summary>
    /// A development build launched three times in a row without starting fine goes back to the app kept before it
    /// (SPEC 12A, Recovery): the core says so before it starts, since it may be what fails. The command it returns is
    /// started detached (it quits nothing: this launch ends instead of starting) and puts the kept app back. A release
    /// passes no version of its own: the guard acts only for a development build.
    /// </summary>
    static async Task<bool> GoBackAfterFailedLaunches(string dir)
    {
        InstallCommand? c;
        try
        {
            // (It reads the launches' record.)
            c = await Task.Run(() => SeedwellFfiMethods.LaunchGuard(dir, Updater.DevVersion ?? "", Updater.InstallDir, Updater.RelaunchArgs));
        }
        catch (Exception e)
        {
            AppLog.Write($"launch guard failed: {e.Message}");
            return false;
        }
        if (c is null)
        {
            return false;
        }
        AppLog.Write("launch: three launches without starting fine; going back to the kept app");
        if (!await Updater.StartDetached(c))
        {
            return false;
        }
        Environment.Exit(0);
        return true;
    }

    /// <summary>
    /// Adds opened .torrent files and clicked links (the Mac's application(_:open:)): each through the core, which holds
    /// it for its countdown or a choice as the settings say. The starting notifier, or the chooser, shows what was added;
    /// the tray's flyout stays as it is (the Mac's Commands.add): opening it would put the notifier away and pause the
    /// countdown of the torrent just added (SPEC 8.6).
    /// </summary>
    internal void Add(string[] sources)
    {
        if (!ui.HasThreadAccess)
        {
            ui.TryEnqueue(() => Add(sources));
            return;
        }
        // In order, off the UI thread; a failure is told in an alert.
        foreach (var source in sources)
        {
            CoreCalls.InOrder("add", () => Core.AddSource(source), failed: e => Alert(SeedwellFfiMethods.AddFailed(e)));
        }
    }

    /// <summary>
    /// The visual QA run: the simulated library (never the user's data) in a temporary state folder, every view drawn
    /// to <paramref name="dir"/>, then the app ends.
    /// </summary>
    void RenderSnapshots(string dir, bool light)
    {
        var state = Path.Combine(Path.GetTempPath(), $"seedwell-render-{Environment.ProcessId}");
        Core = new Core(new CoreOptions(state, true, false, null));
        // Beside the pictures (the state folder goes at the end): every stall is noted there, also those short of failing.
        AppLog.Open(dir);
        // A render that hangs fails (the core's fail_ms), as a QA run does.
        _ = new HangWatch(ui, () => Core, testRun: true);
        CreateLibrary(state, ReadFolds(state));
        // The menu reads its update row from it; a development build never checks by itself, so nothing goes out.
        Updater = new Updater(this, Core, Updater.HasInstaller());
        flyout = new FlyoutWindow(this);
        ui.TryEnqueue(async () =>
        {
            int code = 0;
            try
            {
                await new SnapshotRenderer(this, flyout, dir, light ? "light" : "dark").RenderAll();
            }
            catch (Exception e)
            {
                Console.Error.WriteLine(e);
                File.WriteAllText(Path.Combine(dir, $"error-{(light ? "light" : "dark")}.txt"), e.ToString());
                code = 1;
            }
            flyout.Close();
            await Task.Run(() => Core.Shutdown(10));
            try { Directory.Delete(state, true); } catch { }
            if (HangWatch.Failed && code == 0)
            {
                File.WriteAllText(Path.Combine(dir, $"error-{(light ? "light" : "dark")}.txt"), HangWatch.FailedLine ?? "the UI thread stalled");
                code = 3;
            }
            Environment.Exit(code);
        });
    }

    /// <summary>
    /// The library with the folds remembered from last time (a convenience: losing the file only unfolds the groups).
    /// </summary>
    /// <summary>The start's looks at the disk, made off the UI thread with the core (<see cref="StartCore"/>).</summary>
    string[] startFolds = [];
    bool startInstaller;

    /// <summary>The groups folded in an earlier run. Reads a file: off the UI thread.</summary>
    static string[] ReadFolds(string stateDir)
    {
        try { return File.ReadAllLines(Path.Combine(stateDir, "app-windows-folds.txt")).Where(l => l.Length > 0).ToArray(); }
        catch { return []; }
    }

    void CreateLibrary(string stateDir, string[] folded)
    {
        foldsFile = Path.Combine(stateDir, "app-windows-folds.txt");
        Library = new Library(Core, folded, new Clock());
        Library.SetHostWindows(HostWindows);
        ChatDialogs = new ChatDialogs(this);
        Files = new FilesStore(this, FileListPlace.Window);
        MenuFiles = new FilesStore(this, FileListPlace.Menu);
        Files.Changed += id => LibraryWindowIfCreated?.Pane.FilesChanged(id);
        Files.Edited += () => LibraryWindowIfCreated?.Pane.Refresh();
        MenuFiles.Changed += id => flyout?.FilesChanged(id);
        MenuFiles.Edited += () => LibraryWindowIfCreated?.Pane.Refresh();
        // The file rows' Play follows the host set (with HostWindow.Player: Play and Play With).
        Files.Lists.SetHostWindows(HostWindows);
        MenuFiles.Lists.SetHostWindows(HostWindows);
        Favorites = new FavoriteEditing(this);
        Favorites.Changed += () => LibraryWindowIfCreated?.Pane.FavoritesChanged();
        Choices = new ChoiceStore(this);
        Choices.Changed += () => LibraryWindowIfCreated?.Pane.ChoicesChanged();
        StartingNotifier = new StartingWindow(this, Choices);
        // The first look after start: torrents an earlier run left waiting.
        StartingNotifier.Refresh(launch: true);
    }

    /// <summary>The on-demand folders' host (Cloud Files), when it runs.</summary>
    internal CloudHost? Cloud { get; private set; }

    /// <summary>Favorite trackers: the one inline edit and the Remove from Favorites question (Part F).</summary>
    internal FavoriteEditing Favorites { get; private set; } = null!;

    /// <summary>The one chooser per torrent every surface shares, and the starting notifier at the tray (Part E).</summary>
    internal ChoiceStore Choices { get; private set; } = null!;
    internal StartingWindow? StartingNotifier { get; private set; }

    /// <summary>Held torrents whose checklist is open under their row (the window's list in selection mode).</summary>
    internal HashSet<string> HeldOpen { get; } = [];

    /// <summary>A held row's triangle: its checklist opens under it (the shared chooser, loaded off the UI thread), or closes.</summary>
    internal void ToggleHeld(string id)
    {
        if (!HeldOpen.Remove(id))
        {
            HeldOpen.Add(id);
            _ = Choices.Load(id);
        }
        LibraryWindowIfCreated?.Pane.ChoicesChanged();
    }

    /// <summary>The window on a torrent, selected and in view, its list open (the notifier's title).</summary>
    internal void ShowTorrent(string id)
    {
        if (!Ready(() => ShowTorrent(id))) return;
        ShowMainWindow();
        Library.RevealRow(id);
        if (TakeSnapshot().Downloading.Any(r => r.Id == id && r.AwaitingChoice))
        {
            if (HeldOpen.Add(id)) _ = Choices.Load(id);
        }
        else
        {
            Files.Expand(id);
        }
        LibraryWindow.Pane.Refresh();
    }

    /// <summary>
    /// A torrent waits for a choice (the core's event): the notifier looks first; when it shows, it is the notice and
    /// holds the checklist (SPEC 8.6); a choice someone asked for opens the chooser.
    /// </summary>
    internal void NeedsChoice(TransferRow row)
    {
        var requested = StartingNotifier?.ConsumeRequest(row.Id) == true;
        StartingNotifier?.Refresh();
        Notifier?.Event(new NoticeEvent.NeedsChoice(row, requested, StartingNotifier?.IsShown == true));
    }

    /// <summary>The file lists under the window's rows, and the tray's checklist (the core's FileLists, one per place).</summary>
    internal FilesStore Files { get; private set; } = null!;
    internal FilesStore MenuFiles { get; private set; } = null!;

    /// <summary>
    /// QA: waits until <paramref name="done"/> holds, the state a command changes (never a fixed time), looked at every 15 ms
    /// for up to <paramref name="ms"/>; whether it came.
    /// </summary>
    static async Task<bool> Until(Func<bool> done, int ms = 10_000)
    {
        var clock = System.Diagnostics.Stopwatch.StartNew();
        while (!done())
        {
            if (clock.ElapsedMilliseconds > ms) return false;
            await Task.Delay(15);
        }
        return true;
    }

    /// <summary>The QA command files: what it does is what a click does; it answers with the lists as drawn.</summary>
    async Task<string> QaFiles(string[] w, Func<int, string> arg, RowFinder row, LibraryPane pane)
    {
        string? Torrent() => row(arg(2), out _)?.Id;
        uint? Node(string id) => Files.Lists.Find(id, arg(3)) ?? MenuFiles.Lists.Find(id, arg(3));
        string done = "";
        switch (arg(1))
        {
            case "toggle" when Torrent() is string t: await Files.Toggle(t); break;
            case "click" when Torrent() is string t && Node(t) is uint n:
                if (pane.ListShown is LibraryList l) l.Files.Click(t, n); else done = "no list; ";
                break;
            case "fold" when Torrent() is string t && Node(t) is uint n: Files.ToggleFolder(t, n); break;
            case "check" when Torrent() is string t && Node(t) is uint n: Files.ToggleCheck(t, n); break;
            case "priority" when Torrent() is string t && Node(t) is uint n && Enum.TryParse<FilePriority>(arg(4), out var p): Files.SetPriority(t, n, p); break;
            case "all" when Torrent() is string t: Files.SelectAll(t, arg(3) == "on"); break;
            case "filter" when Torrent() is string t: Files.SetFilter(t, string.Join(' ', w.Skip(3))); break;
            case "filter-focus" when Torrent() is string t:
                done = pane.ListShown is LibraryList fl && fl.Files.QaFocusFilter(t) ? "focused; " : "no filter; ";
                break;
            case "filter-escape" when Torrent() is string t:
                done = pane.ListShown is LibraryList fe && fe.Files.QaFilterEscape(t) ? "cleared; " : "not cleared; ";
                break;
            case "show-skipped" when Torrent() is string t: Files.ToggleShowSkipped(t); break;
            case "available-only" when Torrent() is string t: Files.ToggleAvailableOnly(t); break;
            case "clear-ask" when Torrent() is string t: Files.AskClearSkipped(t); break;
            case "clear-cancel" when Torrent() is string t: Files.CancelClearSkipped(t); break;
            case "clear-confirm" when Torrent() is string t: await Files.ConfirmClearSkipped(t); break;
            case "flush" when Torrent() is string t: await Files.Flush(t); break;
            case "menu" when Torrent() is string t:
                if (flyout is null) { done = "no tray; "; break; }
                flyout.QaToggleFiles(t);
                break;
            case "menu-check" when Torrent() is string t && Node(t) is uint n: MenuFiles.ToggleCheck(t, n); break;
            case "describe" or "": break;
            default: done = "no such row or file; "; break;
        }
        string Rows(FileListView v) => string.Join(", ", v.Rows.Take(30).Select(r => $"{r.File.Name}:{r.File.Check}:{r.File.PriorityLabel}{(r.Selected ? "*" : "")}"));
        var lists = string.Join(" | ", Files.Views.Values.Select(v =>
            $"{v.Status ?? v.Header?.Summary ?? ""} (filter {(v.Header?.Filter is null ? "none" : $"\"{v.Header.Filter.Text}\"")}, show-skipped {(v.Header?.ShowSkipped is null ? "none" : $"\"{v.Header.ShowSkipped.Title}\"")}, available-only {(v.Header?.AvailableOnly is null ? "none" : $"\"{v.Header.AvailableOnly.Title}\"")}, clear-skipped {(v.Header?.ClearSkipped is null ? "none" : $"\"{v.Header.ClearSkipped.Title}\"")}, clear-confirm {(v.Header?.ClearSkippedConfirm is null ? "none" : $"\"{v.Header.ClearSkippedConfirm.Message}\"")}, pending {Files.Lists.HasPending(v.TorrentId)}) rows {v.Rows.Length} [{Rows(v)}]"));
        var menu = string.Join(" | ", MenuFiles.Expanded.Select(id => MenuFiles.Lists.MenuView(id) is FileMenuView m ? $"{m.Footer} rows {m.Rows.Length} [{string.Join(", ", m.Rows.Select(r => $"{r.Name}:{r.Check}"))}]" : "not read"));
        return $"{done}open {Files.Expanded.Length}, selected {Files.Selection?.Nodes.Length ?? 0}; lists {lists}; menu {menu}";
    }

    internal delegate ListRow? RowFinder(string part, out string group);

    /// <summary>The QA commands favorite and tracker-info: what each does is what a click does; they answer with what is drawn.</summary>
    async Task<string> QaFavorite(string verb, string[] w, Func<int, string> arg)
    {
        var f = Favorites;
        string? Tracker(string part) => TakeSnapshot().Trackers.FirstOrDefault(t => t.Name.Contains(part, StringComparison.OrdinalIgnoreCase))?.Id;
        // Types into the one field as a user does, then commits (Return).
        async Task Type(FavoriteTarget target, string text)
        {
            // The field drawn for it (the sidebar's, the page's) once the redraw placed it; the text sent to the editor
            // (TextChanged comes after the text is set), then Return.
            if (!await Until(() => Equals(f.View.Target, target) && f.QaType(target, text))) return;
            if (!await Until(() => f.QaEditorText == text)) return;
            f.Commit();
            await CoreCalls.Idle();
        }
        // favorite <verb> <tracker> …, tracker-info <tracker> [<verb> …].
        var id = Tracker(verb == "tracker-info" ? arg(1) : arg(2));
        switch (verb, arg(1))
        {
            case ("favorite", "save") when id is string t: f.SaveAsFavorite(t); await CoreCalls.Idle(); break;
            case ("favorite", "rename") when id is string t:
                f.BeginRename(t);
                await Type(new FavoriteTarget.SidebarName(t), string.Join(' ', w.Skip(3)));
                break;
            case ("favorite", "remove") when id is string t: f.AskRemove(t); await Quiet.Settle(LibraryWindow.Content); break;
            case ("favorite", "confirm"): f.ConfirmRemoval(); await CoreCalls.Idle(); break;
            case ("favorite", "cancel"): f.CancelRemoval(); break;
            case ("tracker-info", _) when id is string t:
                Library.SelectPlace(new LibraryPlace.Tracker(t));
                Library.SetTrackerInfo(true);
                LibraryWindow.Pane.Refresh();
                // The page, then its first read drawn.
                await Until(() => LibraryWindow.Pane.TrackerPage is not null);
                if (LibraryWindow.Pane.TrackerPage is TrackerInfoPage first) await first.Load();
                switch (arg(2))
                {
                    case "limits" when ulong.TryParse(arg(3), out var down) && ulong.TryParse(arg(4), out var up): f.SetLimits(t, down, up); await CoreCalls.Idle(); break;
                    case "pex": f.Run(t, new TrackerInfoCommand.SetPex(arg(3) == "on")); await CoreCalls.Idle(); break;
                    case "add":
                        f.Run(t, new TrackerInfoCommand.AddAddress());
                        await CoreCalls.Idle();
                        if (f.View.Target is FavoriteTarget target) await Type(target, string.Join(' ', w.Skip(3)));
                        break;
                }
                if (LibraryWindow.Pane.TrackerPage is TrackerInfoPage page) await page.Load();
                break;
            case (_, "status"): break;
            default: return "no such command or tracker";
        }
        var v = f.View;
        var m = LibraryWindow.Pane.TrackerPage?.Model;
        var info = m is null ? "none" : $"{m.Title} favorite {m.Favorite}, header {(m.Header is null ? "none" : m.Header.Stats.Length.ToString())}, now [{string.Join("; ", m.Now.Select(x => $"{x.Label}: {x.Value}"))}], limits [{string.Join("; ", m.Limits.Rows.Select(x => $"{x.Label} {x.Limit} {x.Line}"))}], folders {(m.Location.Record is null ? "none" : "editable")}, addresses [{string.Join("; ", m.Addresses.Rows.Select(x => x.Text))}]";
        var trackers = string.Join(", ", TakeSnapshot().Trackers.Select(x => $"{x.Name}{(x.Favorite ? "*" : "")}"));
        return $"editor target {v.Target?.GetType().Name ?? "none"}, hint \"{v.Hint ?? ""}\", note \"{v.Note ?? ""}\", removal \"{v.Removal?.Message ?? ""}\", busy {v.Busy}; trackers [{trackers}]; info {info}";
    }

    /// <summary>The QA commands chooser, held and starting: what each does is what a click does; they answer with what is drawn.</summary>
    async Task<string> QaChoice(string verb, string[] w, Func<int, string> arg, RowFinder row)
    {
        // A torrent by part of its name: the window's rows, else the notifier's blocks.
        string? Torrent(string part) => row(part, out _)?.Id
            ?? StartingNotifier?.Page.Blocks.FirstOrDefault(b => b.Title.Contains(part, StringComparison.OrdinalIgnoreCase))?.Id;
        string Page(string? id) => id is not null && Choices.Loaded(id) is Chooser c && Choices.Page(id) is ChooserPage p
            ? $"checked {p.CheckedCount}, rows {p.RowCount} [{string.Join(", ", c.Rows(0, 12).Select(r => $"{r.Title}:{r.Check}"))}], selected \"{p.SelectedLine}\", awaiting {p.Awaiting}, can start {p.CanConfirm}"
              + $", filter {(p.Filter is null ? "none" : $"\"{p.Filter.Text}\"")}, empty {(p.Empty is null ? "none" : $"\"{p.Empty}\"")}, keys start [{string.Join(" ", p.Buttons.Start?.Keys ?? [])}] cancel [{string.Join(" ", p.Buttons.Cancel.Keys)}], pause {(p.Buttons.Pause is null ? "none" : "shown")}"
              + $", avail-check {(p.AvailabilityCheck is null ? "none" : $"\"{p.AvailabilityCheck.Title}\":{(p.AvailabilityCheck.Enabled ? "on" : "off")}")}, avail-note {(p.AvailabilityNote is null ? "none" : $"\"{p.AvailabilityNote}\"")}, avail-only {(p.AvailableOnly is null ? "none" : $"\"{p.AvailableOnly.Title}\"")}"
            : "no chooser";
        var rest = string.Join(' ', w.Skip(3));
        switch (verb, arg(1))
        {
            case ("chooser", "show") when Torrent(arg(2)) is string t:
                ChooserDialog.Show(this, t);
                if (!await Until(() => ChooserDialog.Open?.TorrentId == t && ChooserDialog.Open.QaShown, 5000))
                    throw new InvalidOperationException($"chooser dialog did not open (xamlRoot {LibraryWindow.Content?.XamlRoot is not null})");
                break;
            case ("chooser", "close"): ChooserDialog.Open?.Close(); await Until(() => ChooserDialog.Open is null); break;
            // focus-first: its first button takes the keyboard. focused: what has it.
            case ("chooser", "focus-first") when ChooserDialog.Open is ChooserDialog cf: cf.QaFocusFirstButton(); await Quiet.Settle(LibraryWindow.Content); return $"focus \"{cf.QaFocused}\"";
            case ("chooser", "focused") when ChooserDialog.Open is ChooserDialog cq: await Quiet.Settle(LibraryWindow.Content); return $"focus \"{cq.QaFocused}\"";
            case ("chooser", _) when ChooserDialog.Open is not ChooserDialog: return "no chooser open";
            case ("chooser", "toggle"):
                var cid = ChooserDialog.Open!.TorrentId;
                if (Choices.Loaded(cid)?.FindRow(string.Join(' ', w.Skip(2))) is string r) Choices.Edit(cid, c => c.Toggle(r)); else return "no such row";
                break;
            // The list as drawn (lazy: how many rows were read and drawn), a row brought into view (end: the last), a folder's
            // chevron, the filter field's text typed and Escape in it, and Pause.
            case ("chooser", "list"): await Quiet.Settle(LibraryWindow.Content); return ChooserList.QaDescribe("window");
            case ("chooser", "show-row"): return await ChooserList.QaShow("window", arg(2) == "end" ? -1 : int.Parse(arg(2))) + "; " + ChooserList.QaDescribe("window");
            case ("chooser", "open-all"): Choices.Edit(ChooserDialog.Open!.TorrentId, c => c.OpenAll()); break;
            case ("chooser", "fold"):
                var fid = ChooserDialog.Open!.TorrentId;
                if (Choices.Loaded(fid)?.FindRow(string.Join(' ', w.Skip(2))) is string fr) Choices.Edit(fid, c => c.ToggleFolded(fr)); else return "no such row";
                break;
            case ("chooser", "filter"):
                // (The field's TextChanged comes after its text is set: done once the core has it.)
                var typed = string.Join(' ', w.Skip(2));
                var tid = ChooserDialog.Open!.TorrentId;
                ChooserDialog.Open!.QaFilter(typed);
                await Until(() => Choices.Page(tid)?.Filter?.Text == typed);
                break;
            case ("chooser", "escape"): ChooserDialog.Open!.QaFilterEscape(); break;
            // chooser keys <window|held|starting> <torrent> <text>: typed key by key into that surface's filter field.
            case ("chooser", "keys"):
                var ksurface = arg(2);
                var kid = ksurface == "window" ? ChooserDialog.Open?.TorrentId : Torrent(arg(3));
                if (kid is null) return "no such torrent";
                return await ChooserList.QaKeys(ksurface, kid, string.Join(' ', w.Skip(4)), Choices, ksurface == "starting" ? () => StartingNotifier?.Refresh() : null);
            case ("chooser", "pause"): ChooserDialog.Open!.Pause(); await Until(() => ChooserDialog.Open is null); break;
            case ("chooser", "check-availability"): await Choices.CheckAvailability(ChooserDialog.Open!.TorrentId); break;
            case ("chooser", "available-only"): Choices.Edit(ChooserDialog.Open!.TorrentId, c => c.ToggleAvailableOnly()); break;
            case ("chooser", "pick") when Enum.TryParse<ChooserPick>(arg(2), out var pick): Choices.Edit(ChooserDialog.Open!.TorrentId, c => c.ApplyPick(pick)); break;
            case ("chooser", "category") when SeedwellFfiMethods.CategoryChoices(Category.Other).FirstOrDefault(c => string.Equals(c.Title, arg(2), StringComparison.OrdinalIgnoreCase)) is CategoryChoice cc:
                Choices.ChangeCategory(ChooserDialog.Open!.TorrentId, cc.Category); await CoreCalls.Idle(); break;
            case ("chooser", "start"): Choices.Confirm(ChooserDialog.Open!.TorrentId); await CoreCalls.Idle(); break;
            case ("chooser", "cancel"): Choices.Cancel(ChooserDialog.Open!.TorrentId, arg(2) == "keep"); await CoreCalls.Idle(); break;
            case ("held", "toggle") when Torrent(arg(2)) is string t:
                ToggleHeld(t);
                for (int i = 0; i < 30 && Choices.Page(t) is null; i++) await Task.Delay(100);
                LibraryWindow.Pane.ChoicesChanged();
                break;
            case ("starting", "show"): StartingNotifier?.QaShow(); break;
            case ("starting", "close"): StartingNotifier?.QaClose(); break;
            case ("starting", "shift"): Choosing.QaShift = arg(2) switch { "on" => true, "off" => false, _ => null }; break;
            // What they start is on the core's lane; a block opened on its files waits for its chooser to be read.
            case ("starting", "chevron") when Torrent(arg(2)) is string t:
                StartingNotifier?.QaChevron(t);
                await CoreCalls.Idle();
                if (StartingNotifier?.QaExpanded(t) == true) await Until(() => Choices.Page(t) is not null);
                break;
            case ("starting", var action) when action is "ok" or "start-now" or "pause" or "cancel" or "title" or "category" or "all" or "none" or "open" or "toggle" && Torrent(arg(2)) is string t:
                StartingNotifier?.QaAction(action, t, rest);
                await CoreCalls.Idle();
                break;
            case (_, "status" or ""): break;
            default: return "no such command or row";
        }
        StartingNotifier?.Refresh();
        var open = ChooserDialog.Open?.TorrentId;
        var held = string.Join(" | ", HeldOpen.Select(id => $"{id[..8]}: {Page(id)}"));
        return $"chooser {(open is null ? "none" : $"{open[..8]}: {Page(open)}")}; held [{held}]; {StartingNotifier?.QaSummary ?? "no notifier"}";
    }

    /// <summary>The window on a torrent with its file list open (the tray checklist's "Show All in Seedwell…").</summary>
    internal void ShowFiles(string id)
    {
        if (!Ready(() => ShowFiles(id))) return;
        ShowMainWindow();
        Library.RevealRow(id);
        Files.Expand(id);
        LibraryWindow.Pane.Refresh();
    }

    /// <summary>Folds or unfolds a group and remembers the folds.</summary>
    internal void ToggleFold(string key)
    {
        var folded = Library.ToggleFold(key);
        try { File.WriteAllLines(foldsFile, folded); } catch { }
    }

    /// <summary>
    /// The settings the host implements itself (the Mac's apply(_:)): read at start and again whenever config.toml
    /// changes (<see cref="SettingsChanged"/>).
    /// </summary>
    void ApplySettings()
    {
        // A value the core could not use took its backup or safe value: the banner says which.
        try
        {
            var notes = Core.SettingsProblems();
            foreach (var problem in notes)
            {
                AppLog.Write($"settings problem: {problem}");
            }
            Banner.Notes(notes);
        }
        catch { }
        var loaded = Core.SettingsLoad();
        var general = loaded.General;
        sleep.WhileDownloading = general.PreventSleepWhileDownloading;
        sleep.ForAgents = general.KeepAwakeForAgents;
        if (Program.StateDir is null)
        {
            // The registry: off the UI thread.
            var atLogin = general.LaunchAtLogin;
            _ = Task.Run(() => { try { LoginItem.Apply(atLogin); } catch { } });
        }
        // What was applied, so a change from the CLI can be seen to arrive (QA clisettings); a run on its own state folder
        // never writes the Run entry, which is the installed app's.
        AppLog.Write($"settings applied: launch at login {general.LaunchAtLogin}{(Program.StateDir is null ? "" : " (not written: a separate state folder)")}, awake while downloading {general.PreventSleepWhileDownloading}, awake for agents {general.KeepAwakeForAgents}, update checks {loaded.Updates.Check}, automatic install {loaded.Updates.AutoInstall}");
        // The update switches may have changed outside Settings (the CLI, an agent, a hand edit): the next check again.
        Updater?.Schedule();
    }

    /// <summary>config.toml changed (the app, an agent, the CLI or a hand edit): apply its settings again.</summary>
    internal void SettingsChanged() => Dispatch(() =>
    {
        ApplySettings();
        // Settings open: read again (an agent, the CLI or a hand edit changed a value).
        LibraryWindowIfCreated?.Pane.SettingsPageShown?.Reload();
    });

    void CreateTray()
    {
        if (Quiet.On)
        {
            // In a quiet QA run, avoid H.NotifyIcon.TaskbarIcon altogether: constructing it with
            // ContextMenuMode.SecondWindow / ForceCreate() spawns and activates a hidden WinUI window
            // ("WinUI Desktop"), stealing foreground focus and cluttering the taskbar during QA.
            if (failTrayOnce)
            {
                failTrayOnce = false;
                AppLog.Write("tray: no icon (InvalidOperationException: simulated (SEEDWELL_QA_NO_TRAY)); running without it until the taskbar is created");
                quietTray = false;
                trayToolTip = "";
                return;
            }
            quietTray = true;
            trayToolTip = "Seedwell";
            drawn = null;
            AppLog.Write("tray: icon created");
            return;
        }
        // The right-click menu, made anew each time it opens: the core's app commands (File, then Transfers), then Open
        // and Quit, worded by the menu model.
        var menu = new MenuFlyout();
        menu.Opening += (_, _) =>
        {
            menu.Items.Clear();
            if (!trayFull) return;
            foreach (var item in TrayMenuItems())
            {
                menu.Items.Add(item);
            }
        };
        if (trayFull)
        {
            foreach (var item in TrayMenuItems())
            {
                menu.Items.Add(item);
            }
        }

        var icon = new TaskbarIcon
        {
            ToolTipText = "Seedwell",
            Icon = new System.Drawing.Icon(Path.Combine(AppContext.BaseDirectory, "Seedwell.ico")),
            ContextFlyout = menu,
            ContextMenuMode = ContextMenuMode.SecondWindow,
            NoLeftClickDelay = true,
            LeftClickCommand = new Command(() => { if (Ready(() => flyout?.Toggle())) flyout?.Toggle(); }),
        };
        // No notification area (Explorer not running or restarting, a session without a shell): the app runs on
        // without its icon (the core, the control socket and the window all work) and makes it when the taskbar comes.
        try
        {
            if (failTrayOnce)
            {
                failTrayOnce = false;
                throw new InvalidOperationException("simulated (SEEDWELL_QA_NO_TRAY)");
            }
            icon.ForceCreate();
            tray = icon;
            drawn = null;
            AppLog.Write("tray: icon created");
        }
        catch (Exception e)
        {
            AppLog.Write($"tray: no icon ({e.GetType().Name}: {e.Message}); running without it until the taskbar is created");
            try { icon.Dispose(); } catch { }
            tray = null;
        }
    }

    /// <summary>The tray's right-click menu: each app menu's entries, a separator between them, then Open and Quit.</summary>
    internal List<MenuFlyoutItemBase> TrayMenuItems()
    {
        var items = new List<MenuFlyoutItemBase>();
        AppMenu[] menus;
        try { menus = Core.AppCommands(); } catch (Exception e) { AppLog.Write($"app commands failed: {e.Message}"); menus = []; }
        foreach (var m in menus)
        {
            if (items.Count > 0)
            {
                items.Add(new MenuFlyoutSeparator());
            }
            foreach (var e in m.Entries)
            {
                if (e is AppMenuEntry.Item it)
                {
                    MenuFlyoutItem mi = it.Checked ? new ToggleMenuFlyoutItem { IsChecked = true } : new MenuFlyoutItem();
                    mi.Text = it.Title;
                    mi.IsEnabled = it.Enabled;
                    if (it.Shortcut is KeyShortcut k)
                    {
                        mi.KeyboardAcceleratorTextOverride = k.Label;
                    }
                    var command = it.Command;
                    mi.Click += (_, _) => RunAppCommand(command);
                    items.Add(mi);
                }
                else
                {
                    items.Add(new MenuFlyoutSeparator());
                }
            }
        }
        MenuModel model;
        try { model = SeedwellFfiMethods.MenuModel(TakeSnapshot(), Core.SyncSnapshot(), Arrivals, Now(), Updater?.Updates.AvailableVersion(), HostWindows); }
        catch { model = new MenuModel(null, [], null, null, null, "Open Seedwell…", "Quit", 1000, ""); }
        var open = new MenuFlyoutItem { Text = model.OpenTitle };
        open.Click += (_, _) => ShowMainWindow();
        var quit = new MenuFlyoutItem { Text = model.QuitTitle };
        quit.Click += (_, _) => Quit();
        if (items.Count > 0)
        {
            items.Add(new MenuFlyoutSeparator());
        }
        items.Add(open);
        items.Add(new MenuFlyoutSeparator());
        items.Add(quit);
        return items;
    }

    /// <summary>What an app command does (the tray menu, the window's shortcuts, QA): a core call or a window of the app's.</summary>
    internal void RunAppCommand(AppCommand command)
    {
        AppLog.Write($"app command {command}");
        switch (command)
        {
            case AppCommand.AddTorrentFile:
                ShowMainWindow();
                ChooseTorrentFile();
                break;
            case AppCommand.AddLink:
                ShowMainWindow();
                Library.ShowAddSheet();
                LibraryWindow.Pane.Refresh();
                break;
            case AppCommand.PauseAll: CoreCalls.InOrder("pause all", Core.PauseAll, Refreshed); return;
            case AppCommand.ResumeAll: CoreCalls.InOrder("resume all", Core.ResumeAll, Refreshed); return;
            case AppCommand.SetLimitSpeed limit: CoreCalls.InOrder("limit speed", () => Core.SetAltSpeed(limit.On), Refreshed); return;
            case AppCommand.SendFile:
                ShowPlace(new LibraryPlace.QuickSend());
                QuickSendPage.Send(this);
                return;
            case AppCommand.ReceiveFile:
                ShowPlace(new LibraryPlace.QuickSend());
                QuickSendPage.Receive(this);
                return;
        }
        LibraryWindowIfCreated?.Pane.Refresh();
    }

    /// <summary>
    /// The taskbar was created (Explorer started late or restarted; its TaskbarCreated message, or the QA command):
    /// an app without its icon makes it now. An icon that exists is put back by H.NotifyIcon itself.
    /// </summary>
    internal void TaskbarCreated()
    {
        if (tray is null && !quietTray && !quitting)
        {
            CreateTray();
            if (started) UpdateIcon();
        }
    }

    /// <summary>
    /// The tray icon from the core's icon model: redrawn only when its look changes, asked again after the model's
    /// <c>next_refresh_ms</c> (sooner while the flyout is open).
    /// </summary>
    void UpdateIcon()
    {
        if (quitting)
        {
            return;
        }
        uint next = 5000;
        try
        {
            var snapshot = TakeSnapshot();
            // The icon's refresh is also when the power needs are asked (the Mac's statusMenu.onRefresh).
            bool downloading = SeedwellFfiMethods.PowerNeeds(snapshot).Downloading;
            sleep.Update(downloading, Core.AgentsAwake() is not null);
            // Downloads stopped: an update that waited for that may install now (the core decides).
            if (wasDownloading && !downloading)
            {
                Updater.InstallIfDue();
            }
            wasDownloading = downloading;
            var model = IconState.Icon(snapshot, Now(), flyout?.IsOpen == true);
            // Without an icon (no taskbar yet) only the drawing waits; the power needs above go on.
            if (tray is not null || quietTray)
            {
                if (drawn is null || !drawn.Equals(model.Look))
                {
                    var nextIcon = TrayIcon.Draw(model.Look, TrayIcon.Size());
                    if (tray is not null)
                    {
                        var old = tray.Icon;
                        tray.Icon = nextIcon;
                        old?.Dispose();
                    }
                    else
                    {
                        nextIcon.Dispose();
                    }
                    drawn = model.Look;
                }
                if (tray is not null) tray.ToolTipText = model.AccessibilityLabel;
                trayToolTip = model.AccessibilityLabel;
            }
            next = model.NextRefreshMs;
        }
        catch (Exception e)
        {
            // The core is stopping or busy: try again later. Said once per kind, so a lasting failure is seen.
            if (iconError != e.GetType().Name)
            {
                iconError = e.GetType().Name;
                AppLog.Write($"icon refresh failed: {e.GetType().Name}: {e.Message}");
            }
        }
        iconTimer.Interval = TimeSpan.FromMilliseconds(next);
        iconTimer.Start();
    }

    /// <summary>An agent's activity: the icon (its dot while a request waits) at once, and the request toasts no longer waiting go.</summary>
    internal void AgentActivity()
    {
        iconTimer?.Stop();
        UpdateIcon();
        Notifier?.WithdrawStale();
    }

    /// <summary>The flyout opened or closed: the icon's refresh time depends on it.</summary>
    internal void FlyoutChanged()
    {
        iconTimer?.Stop();
        UpdateIcon();
    }

    /// <summary>Get Info for a row: the library window shows it on that row (the Library holds which one is open).</summary>
    internal void OpenInfo(string rowId)
    {
        ShowMainWindow();
        Library.SetInfo(rowId);
        LibraryWindow.Pane.Refresh();
    }

    /// <summary>The library window if it exists (the visual QA run lays it out without creating it).</summary>
    internal MainWindow? LibraryWindowIfCreated => main;

    /// <summary>The library window, created on first use (the visual QA run draws it too).</summary>
    internal MainWindow LibraryWindow => main ??= new MainWindow(new LibraryPane(this, Library));

    /// <summary>Shows the library window (from the menu, or when a second launch asks for it).</summary>
    public void ShowMainWindow()
    {
        if (!ui.HasThreadAccess)
        {
            ui.TryEnqueue(ShowMainWindow);
            return;
        }
        // The window needs the library (the core's): before the core is there, it opens once it is.
        if (!Ready(ShowMainWindow))
        {
            return;
        }
        flyout?.Hide();
        main = LibraryWindow;
        main.ShowAndActivate();
        // A download that arrived while the window was closed.
        Library.TakeArrival(true, main.Pane.Context());
        main.Pane.Refresh();
        AppLog.Write($"window shown, in front: {main.IsInFront}");
    }

    /// <summary>The library window on a place (the flyout's "+N more" shows Downloads, its Sharing line Sharing).</summary>
    internal void ShowPlace(LibraryPlace place)
    {
        ShowMainWindow();
        Library.SelectPlace(place);
        LibraryWindow.Pane.Refresh();
    }

    /// <summary>
    /// Add Torrent File… (Ctrl+O, the add sheet's Choose .torrent File…): the Open dialog for .torrent files, each added
    /// as an opened one (the Mac's chooseTorrentFile). A QA run opens no dialog: the log says it would have.
    /// </summary>
    internal async void ChooseTorrentFile()
    {
        if (Quiet.On)
        {
            AppLog.Write("open dialog: .torrent files");
            return;
        }
        var picker = new Windows.Storage.Pickers.FileOpenPicker();
        picker.FileTypeFilter.Add(".torrent");
        WinRT.Interop.InitializeWithWindow.Initialize(picker, WinRT.Interop.WindowNative.GetWindowHandle(LibraryWindow));
        try
        {
            var files = await picker.PickMultipleFilesAsync();
            if (files.Count > 0)
            {
                Add(files.Select(f => f.Path).ToArray());
            }
        }
        catch (Exception e)
        {
            AppLog.Write($"open dialog failed: {e.Message}");
        }
    }

    /// <summary>
    /// A folder the user picks (Move To…, the folder dialogs' Choose… with the core's <paramref name="asked"/>: its prompt
    /// as the button; Windows' picker has no message or start path), or null; a QA run takes <see cref="QaFolder"/>.
    /// </summary>
    internal async Task<string?> PickFolder(SyncFolderPicker? asked = null)
    {
        if (Quiet.On)
        {
            AppLog.Write($"folder dialog{(asked is null ? "" : $" \"{asked.Prompt}\"")}: {QaFolder ?? "(none)"}");
            return QaFolder;
        }
        var picker = new Windows.Storage.Pickers.FolderPicker();
        picker.FileTypeFilter.Add("*");
        if (asked is not null && asked.Prompt.Length > 0)
        {
            picker.CommitButtonText = asked.Prompt;
        }
        WinRT.Interop.InitializeWithWindow.Initialize(picker, WinRT.Interop.WindowNative.GetWindowHandle(LibraryWindow));
        try
        {
            return (await picker.PickSingleFolderAsync())?.Path;
        }
        catch (Exception e)
        {
            AppLog.Write($"folder dialog failed: {e.Message}");
            return null;
        }
    }

    /// <summary>The library window drawn again (after a command returned).</summary>
    internal void Refreshed() => LibraryWindowIfCreated?.Pane.Refresh();

    /// <summary>Runs <paramref name="action"/> on the UI thread (now when already there), after <see cref="CoreStarted"/>'s turns when those are running.</summary>
    internal void Dispatch(Action action)
    {
        void Run()
        {
            if (startingTurns) pending.Add(action);
            else action();
        }
        if (ui.HasThreadAccess) Run(); else ui.TryEnqueue(Run);
    }

    /// <summary>Where to save a file named <paramref name="suggested"/> (Save As…), or null; a QA run takes <see cref="QaSaveFile"/>.</summary>
    internal async Task<string?> PickSaveFile(string suggested)
    {
        if (Quiet.On)
        {
            AppLog.Write($"save dialog \"{suggested}\": {QaSaveFile ?? "(none)"}");
            return QaSaveFile;
        }
        var picker = new Windows.Storage.Pickers.FileSavePicker { SuggestedFileName = Path.GetFileNameWithoutExtension(suggested) };
        var ext = Path.GetExtension(suggested);
        picker.FileTypeChoices.Add(ext.Length > 0 ? ext : "File", [ext.Length > 0 ? ext : "."]);
        WinRT.Interop.InitializeWithWindow.Initialize(picker, WinRT.Interop.WindowNative.GetWindowHandle(LibraryWindow));
        try { return (await picker.PickSaveFileAsync())?.Path; }
        catch (Exception e) { AppLog.Write($"save dialog failed: {e.Message}"); return null; }
    }

    /// <summary>Files the user picks to attach (the core's image extensions first, any file allowed), or none in a QA run.</summary>
    internal async Task<string[]> PickFiles(IEnumerable<string> extensions)
    {
        if (Quiet.On)
        {
            AppLog.Write("open dialog: attachments");
            return [];
        }
        var picker = new Windows.Storage.Pickers.FileOpenPicker();
        picker.FileTypeFilter.Add("*");
        foreach (var e in extensions) picker.FileTypeFilter.Add(e.StartsWith('.') ? e : $".{e}");
        WinRT.Interop.InitializeWithWindow.Initialize(picker, WinRT.Interop.WindowNative.GetWindowHandle(LibraryWindow));
        try { return (await picker.PickMultipleFilesAsync()).Select(f => f.Path).ToArray(); }
        catch (Exception e) { AppLog.Write($"open dialog failed: {e.Message}"); return []; }
    }

    /// <summary>QA: the path the next save dialog answers with.</summary>
    internal string? QaSaveFile { get; set; }

    /// <summary>QA: the folder the next folder dialog answers with (the QA command pick-folder).</summary>
    internal string? QaFolder { get; set; }

    /// <summary>
    /// A quiet notification from the tray icon (no sound, held back in Do Not Disturb); logged, and not shown in a QA or
    /// render run. A balloon the shell refuses is logged: it must not end the app (it runs from the dispatcher's queue).
    /// </summary>
    internal void Notify(string title, string body)
    {
        if (!ui.HasThreadAccess)
        {
            ui.TryEnqueue(() => Notify(title, body));
            return;
        }
        AppLog.Write($"notify: {title}: {body}");
        if (Quiet.On)
        {
            return;
        }
        try
        {
            tray?.ShowNotification(title, body, H.NotifyIcon.Core.NotificationIcon.None, sound: false, respectQuietTime: true);
        }
        catch (Exception e)
        {
            AppLog.Write($"notify: not shown ({e.Message})");
        }
    }

    /// <summary>
    /// An alert (the Mac's NSAlert): over the library window when it is open, otherwise in a small window of its own;
    /// its button is the core's alert_ok_title.
    /// </summary>
    internal void Alert(SyncAlert alert)
    {
        AppLog.Write($"alert: {alert.Title}: {alert.Text}");
        if (Quiet.On)
        {
            return;
        }
        if (main?.AppWindow.IsVisible == true && main.Content.XamlRoot is XamlRoot root)
        {
            var d = new ContentDialog
            {
                XamlRoot = root,
                Title = alert.Title,
                Content = new TextBlock { Text = alert.Text, TextWrapping = TextWrapping.Wrap },
                CloseButtonText = SeedwellFfiMethods.AlertOkTitle(),
                DefaultButton = ContentDialogButton.Close,
            };
            _ = d.ShowAsync();
            return;
        }
        var w = new Window { Title = alert.Title };
        var ok = new Button { Content = SeedwellFfiMethods.AlertOkTitle(), HorizontalAlignment = HorizontalAlignment.Right, MinWidth = 80, Style = (Style)Resources["AccentButtonStyle"] };
        ok.Click += (_, _) => w.Close();
        var panel = new StackPanel { Margin = new Thickness(24), Spacing = 12 };
        panel.Children.Add(new TextBlock { Text = alert.Title, FontSize = 18, FontWeight = Microsoft.UI.Text.FontWeights.SemiBold, TextWrapping = TextWrapping.Wrap });
        panel.Children.Add(new TextBlock { Text = alert.Text, TextWrapping = TextWrapping.Wrap });
        panel.Children.Add(ok);
        Chrome.Apply(w, panel, alert.Title);
        w.SystemBackdrop = new Microsoft.UI.Xaml.Media.MicaBackdrop();
        w.AppWindow.Resize(new Windows.Graphics.SizeInt32(460, 250));
        w.Activate();
    }

    /// <summary>Stops the core (it sends its "stopped" announces and saves its state; at most 120 s) and ends.</summary>
    internal void Quit()
    {
        if (quitting)
        {
            return;
        }
        quitting = true;
        AppLog.Write("quit: begins");
        qaPipe?.Dispose();
        qaPipe = null;
        // A clean quit: this launch does not count toward a crash loop (SPEC 12A, Recovery).
        Updater?.Quitting();
        var clock = System.Diagnostics.Stopwatch.StartNew();
        iconTimer?.Stop();
        Cloud?.Stop();
        flyout?.Close();
        main?.CloseForQuit();
        tray?.Dispose();
        // On a thread of its own, never the pool's (docs/CROSS-PLATFORM.md §1): the engine's deadline bounds it.
        new Thread(() =>
        {
            var r = Core.Shutdown(120);
            AppLog.Write($"quit: shutdown confirmed {r.Confirmed}, abandoned {r.Abandoned}, finished {r.Finished}, {clock.ElapsedMilliseconds} ms");
            ui.TryEnqueue(Exit);
        }) { IsBackground = true, Name = "core shutdown" }.Start();
    }

    /// <summary>A sidebar menu's items, those in its submenus too (QA).</summary>
    static IEnumerable<SidebarMenuEntry.Item> QaMenuItems(IEnumerable<SidebarMenuEntry> entries) => entries.SelectMany(e => e switch
    {
        SidebarMenuEntry.Item it => [it],
        SidebarMenuEntry.Submenu sub => QaMenuItems(sub.Entries),
        _ => Enumerable.Empty<SidebarMenuEntry.Item>(),
    });

    /// <summary>A sidebar menu as text: "Title [x] (off) !" for checked, disabled and red; a submenu "Title > [...]" (QA).</summary>
    static string QaMenuText(IEnumerable<SidebarMenuEntry> entries) => string.Join(" | ", entries.Select(e => e switch
    {
        SidebarMenuEntry.Item it => $"{it.Title}{(it.Checked ? " [x]" : "")}{(it.Enabled ? "" : " (off)")}{(it.Destructive ? " !" : "")}",
        SidebarMenuEntry.Submenu sub => $"{sub.Title} > [{QaMenuText(sub.Entries)}]",
        _ => "-",
    }));

    /// <summary>"On all my devices" and its "Read only" as a dialog's model draws them (QA).</summary>
    static string QaFollow(FollowLine? f, ReadOnlyLine? r) => $"all devices {(f is null ? "none" : $"{f.On} enabled {f.Enabled}")}, read only {(r is null ? "none" : $"{r.On} enabled {r.Enabled} line \"{r.Line}\"")}";

    /// <summary>A QA command as the log may say it: never what a credential field is given (qa\run.ps1's Qa says the same).</summary>
    static string QaSaid(string[] w) => w is ["proxy-window", "fill" or "custom" or "copied" or "last", ..] ? $"proxy-window {w[1]} ***" : string.Join(' ', w);

    /// <summary>
    /// Runs a QA command received over <see cref="QaPipe"/> and returns the line written to <c>app.log</c>.
    /// Logs <c>second launch: qa</c> before enqueuing on the UI thread so timing checks measure UI-thread queue delay the same way.
    /// </summary>
    internal Task<string> QaViaPipe(string[] words)
    {
        var tcs = new TaskCompletionSource<string>(TaskCreationOptions.RunContinuationsAsynchronously);
        void Run()
        {
            if (!Ready(Run))
            {
                AppLog.Write($"qa {QaSaid(words)}: waits for the core");
                return;
            }
            _ = Execute();
        }
        async Task Execute()
        {
            try
            {
                var (_, line) = await QaRunWithLine(words);
                tcs.TrySetResult(line);
            }
            catch (Exception e)
            {
                var line = AppLog.WriteLine($"qa {QaSaid(words)}: failed: {e.GetType().Name}: {e.Message} {e.StackTrace?.Split(Environment.NewLine).FirstOrDefault()?.Trim()}");
                tcs.TrySetResult(line);
            }
        }
        AppLog.Write("second launch: qa");
        if (!ui.TryEnqueue(Run))
        {
            tcs.TrySetResult($"qa {QaSaid(words)}: failed: app is shutting down");
        }
        return tcs.Task;
    }

    /// <summary>
    /// Runs a QA command and comes to what it answered: its own answer, so the interactive cycle sees a command of its own
    /// that failed (a field of the last answer was overwritten by a `done` poll in between).
    /// </summary>
    async Task<string> QaRun(string[] w) => (await QaRunWithLine(w)).Result;

    async Task<(string Result, string Line)> QaRunWithLine(string[] w)
    {
        string verb = w.Length > 0 ? w[0] : "";
        HangWatch.LastAction = $"qa {QaSaid(w)}";
        string Arg(int i) => w.Length > i ? w[i] : "";
        // A folder (or channel) named by its name or its id.
        string FolderId(string name) => Core.SyncSnapshot().Folders.FirstOrDefault(f => f.Name == name)?.Id ?? Core.ChatChannels().FirstOrDefault(c => c.Name == name)?.Id ?? name;
        bool Has(string flag) => w.Skip(1).Contains(flag);
        var pane = LibraryWindow.Pane;
        ListRow? Row(string part, out string group)
        {
            group = "";
            foreach (var g in pane.Model?.List?.Groups ?? [])
            {
                foreach (var r in g.Rows)
                {
                    if (r.Title.Contains(part, StringComparison.OrdinalIgnoreCase))
                    {
                        group = g.Key;
                        return r;
                    }
                }
            }
            return null;
        }
        string result = "done";
        try
        {
            switch (verb)
            {
                case "window":
                    ShowMainWindow();
                    if (!await Until(() => LibraryWindow.Content?.XamlRoot is not null, 5000))
                        throw new InvalidOperationException("library window XamlRoot did not initialize");
                    await Quiet.Settle(LibraryWindow.Content);
                    result = $"shown, xamlRoot {LibraryWindow.Content?.XamlRoot is not null}";
                    break;
                case "menu":
                    flyout?.Toggle();
                    if (flyout?.IsOpen == true)
                    {
                        if (!await Until(() => flyout.RootElement.XamlRoot is not null, 5000))
                            throw new InvalidOperationException("flyout XamlRoot did not initialize");
                        await Quiet.Settle(flyout.RootElement);
                    }
                    break;
                case "place":
                    Library.SelectPlace(Arg(1) switch
                    {
                        "sharing" => new LibraryPlace.Sharing(),
                        "quicksend" => new LibraryPlace.QuickSend(),
                        "foldersync" => new LibraryPlace.FolderSync(),
                        "settings" => new LibraryPlace.Settings(),
                        "tracker" => new LibraryPlace.Tracker(TakeSnapshot().Trackers.FirstOrDefault(t => t.Id == Arg(2) || t.Name.Contains(Arg(2), StringComparison.OrdinalIgnoreCase))?.Id ?? Arg(2)),
                        // A channel by name or id (its General), or a private conversation by device id.
                        "chat" => new LibraryPlace.Chat(FolderId(Arg(2)), null),
                        "direct" => new LibraryPlace.Direct(Arg(2)),
                        _ => new LibraryPlace.Downloads(),
                    });
                    break;
                // The list's rows drawn again so far because file lists changed (a list opened or closed, every one closed).
                case "list-drawn": result = pane.ListDrawn is (int ld, int la) ? $"list drawn {ld} of {la}" : "no list"; break;
                // A row of the list as it is drawn (title, pill, status line, detail): the first whose title holds the words.
                // A sleep or wake message, as WM_POWERBROADCAST gives it to the window's handler (SleepWatch.Handle); selftest: the mapping's promises.
                case "sleep":
                    result = Arg(1) switch
                    {
                        "selftest" => SleepWatch.SelfTest(),
                        "suspend" => $"call {SleepWatch.Handle(SleepWatch.PBT_APMSUSPEND)}",
                        "resume-suspend" => $"call {SleepWatch.Handle(SleepWatch.PBT_APMRESUMESUSPEND)}",
                        "resume-automatic" => $"call {SleepWatch.Handle(SleepWatch.PBT_APMRESUMEAUTOMATIC)}",
                        _ => "sleep suspend|resume-suspend|resume-automatic|selftest",
                    };
                    break;
                case "list-row": result = pane.QaListRow(string.Join(' ', Enumerable.Range(1, 8).Select(Arg).Where(a => a.Length > 0))); break;
                case "files-redrew":
                    result = $"files redrew {LibraryList.FilesRedrew}";
                    break;
                // The file lists (the core's FileLists): describe | toggle <row> | click <row> <file> | check <row> <file> |
                // priority <row> <file> High|Normal|Low | all <row> on|off | filter <row> <text> | show-skipped <row> | flush <row> | menu <row>
                // (the tray's chevron) | menu-check <row> <file>. A row by part of its title, a file by part of its name.
                case "files":
                    result = await QaFiles(w, Arg, Row, pane);
                    break;
                // The chooser, the held list and the starting notifier (Part E): chooser show <row> | status | toggle <text>
                // | pick All|Missing|Latest | category <name> | start | cancel [keep] | close; held toggle <row> | status;
                // starting status | show | close | chevron <row> | <ok|start-now|cancel|title|category|all|none|open|toggle>
                // <row> [arg] | shift on|off|auto. A row by part of its title.
                // Favorites and the Info page (Part F): favorite save|rename <tracker> <name>|remove|confirm|cancel|status <tracker>;
                // tracker-info <tracker> [limits <down> <up> | pex on|off | add <url>]. A tracker by part of its name.
                case "favorite" or "tracker-info":
                    result = await QaFavorite(verb, w, Arg);
                    break;
                case "chooser" or "held" or "starting":
                    result = await QaChoice(verb, w, Arg, Row);
                    break;
                case "rowclick":
                    if (Row(Arg(1), out var group) is ListRow clicked) Library.ClickRow(group, clicked.Id, Has("command"), Has("shift"));
                    else result = "no such row";
                    break;
                case "key":
                    var key = Arg(1) switch
                    {
                        "delete" => LibraryKey.Delete,
                        "return" => LibraryKey.Return,
                        "escape" => LibraryKey.Escape,
                        "space" => LibraryKey.Space,
                        "left" => LibraryKey.Left,
                        "right" => LibraryKey.Right,
                        "up" => LibraryKey.Up,
                        "down" => LibraryKey.Down,
                        "i" => LibraryKey.I,
                        "a" => LibraryKey.A,
                        _ => (LibraryKey?)null,
                    };
                    if (key is LibraryKey k) result = $"handled {pane.PressKey(k, new KeyModifiers(Has("shift"), Has("command"), false, false), Has("list"))}";
                    else result = "no such key";
                    break;
                case "remove":
                    if (Row(Arg(1), out _) is ListRow target) Library.AskRemoval(Library.MenuRows(target.Id), Has("files"));
                    else result = "no such row";
                    break;
                case "info":
                    if (Row(Arg(1), out _) is ListRow infoRow) OpenInfo(infoRow.Id);
                    else result = "no such row";
                    break;
                // What a click on one of the row's own controls runs, named by its command (CancelHeld, Pause, ...).
                case "control":
                    if (Row(Arg(1), out _) is not ListRow controlRow) result = "no such row";
                    else if (controlRow.Controls.Select(c => c.Command).Concat(RowCommands.Held(controlRow.Transfer).Select(i => i.Command))
                        .FirstOrDefault(c => c?.GetType().Name == Arg(2)) is not RowCommand rc) result = $"no such control (the row has {string.Join(", ", controlRow.Controls.Select(c => c.Command?.GetType().Name ?? c.Kind.ToString()))})";
                    else if (main?.Content.XamlRoot is not XamlRoot controlRoot) result = "no window";
                    else RowCommands.Run(Core, rc, [controlRow.Transfer], controlRoot);
                    break;
                case "confirm": Library.ConfirmRemoval(); break;
                case "cancel": Library.CancelRemoval(); break;
                case "add-sheet": Library.ShowAddSheet(); break;
                // Ctrl+O and the add sheet's Choose .torrent File… (a QA run logs the dialog instead of opening it).
                case "add-file": ChooseTorrentFile(); break;
                // Move to… on a row, with the folder the dialog would have answered.
                case "move":
                    if (Row(Arg(1), out _) is not ListRow moveRow) result = "no such row";
                    else { QaFolder = string.Join(' ', w.Skip(2)); await RowCommands.MoveTo(Core, [moveRow.Id]); QaFolder = null; }
                    break;
                // The flyout's "+N more" line and its Sharing line.
                case "menu-line": ShowPlace(Arg(1) == "sharing" ? new LibraryPlace.Sharing() : new LibraryPlace.Downloads()); break;
                // A channel's sidebar menu entry (Mute, Unmute, ...), or its Agents choice (agents <channel> yes|no).
                // A channel's sidebar menu entry, by its command's name (Mute, Unmute, NewTopic, RenameChannel,
                // LeaveChannel, ChannelAgents, SetFollow, MoveToGroup, RemoveFromGroup, NewGroup), as its click runs it; in a
                // submenu too, and with a title after the name the entry of that title (MoveToGroup Agents).
                case "sidebar":
                    var channel = Core.ChatChannels().FirstOrDefault(c => c.Name.Contains(Arg(1), StringComparison.OrdinalIgnoreCase));
                    if (channel is null) { result = "no such channel"; break; }
                    var chatPlace = new LibraryPlace.Chat(channel.Id, null);
                    var menuItems = QaMenuItems(Library.SidebarMenu(chatPlace)).ToArray();
                    if (menuItems.FirstOrDefault(i => i.Command.GetType().Name.Equals(Arg(2), StringComparison.OrdinalIgnoreCase) && (Arg(3).Length == 0 || i.Title.Equals(string.Join(' ', w.Skip(3)), StringComparison.OrdinalIgnoreCase))) is SidebarMenuEntry.Item entry)
                    {
                        ChatDialogs.LastError = null;
                        pane.RunSidebarCommand(entry.Command, chatPlace);
                        // Mute and the like are queued: what they did shows once they returned.
                        await CoreCalls.Idle();
                        if (ChatDialogs.LastError is string sidebarErr) throw new InvalidOperationException(sidebarErr);
                        if (ChatDialogs.Shown is not null && !await Until(() => ChatDialogs.QaShown || ChatDialogs.Shown is null, 5000))
                            throw new InvalidOperationException("chat dialog did not open");
                    }
                    else { result = $"no such entry (the menu has {string.Join(", ", menuItems.Select(i => i.Command.GetType().Name))})"; break; }
                    var now = Core.ChatChannels().FirstOrDefault(c => c.Id == channel.Id);
                    pane.Refresh();
                    result = now is null ? "channel gone" : $"channel muted {now.Muted}, agents {now.Agents}, drawn muted {pane.SidebarDrawn.Contains(nameof(SidebarIcon.MutedChannel))}";
                    break;
                // A sidebar group's menu entry by its command's name (RenameGroup, SetGroupIcon <title>, MoveGroupUp,
                // MoveGroupDown, DeleteGroup), as its click runs it: group <name> <command> [title].
                case "group":
                    if (Core.ChatGroups().FirstOrDefault(g => g.Name.Equals(Arg(1), StringComparison.OrdinalIgnoreCase)) is not SyncChatGroup qaGroup) { result = "no such group"; break; }
                    var groupItems = QaMenuItems(Library.SidebarGroupMenu(qaGroup.Id)).ToArray();
                    if (groupItems.FirstOrDefault(i => i.Command.GetType().Name.Equals(Arg(2), StringComparison.OrdinalIgnoreCase) && (Arg(3).Length == 0 || i.Title.Equals(string.Join(' ', w.Skip(3)), StringComparison.OrdinalIgnoreCase))) is not SidebarMenuEntry.Item groupEntry)
                    {
                        result = $"no such entry (the menu has {string.Join(", ", groupItems.Select(i => $"{i.Command.GetType().Name} {i.Title}"))})";
                        break;
                    }
                    ChatDialogs.LastError = null;
                    pane.RunSidebarCommand(groupEntry.Command, null, qaGroup.Id);
                    await CoreCalls.Idle();
                    if (ChatDialogs.LastError is string groupErr) throw new InvalidOperationException(groupErr);
                    if (ChatDialogs.Shown is not null && !await Until(() => ChatDialogs.QaShown || ChatDialogs.Shown is null, 5000))
                        throw new InvalidOperationException("chat dialog did not open");
                    pane.Refresh();
                    await Quiet.Settle(LibraryWindow.Content);
                    result = $"rows {pane.QaSidebarRows()}";
                    break;
                // Trackers section opened or closed as its header's click does (trackers-open true|false).
                case "trackers-open":
                    Library.SetTrackersOpen(Arg(1) == "true");
                    pane.Refresh();
                    await Quiet.Settle(LibraryWindow.Content);
                    result = $"rows {pane.QaSidebarRows()}";
                    break;
                // Sharing section opened or closed as its header's click does (sharing-open true|false).
                case "sharing-open":
                    Library.SetSharingOpen(Arg(1) == "true");
                    pane.Refresh();
                    await Quiet.Settle(LibraryWindow.Content);
                    result = $"rows {pane.QaSidebarRows()}";
                    break;
                // Chats section opened or closed as its row's click does (chats-open true|false), and the sidebar as drawn.
                case "chats-open":
                    Library.SetChatsOpen(Arg(1) == "true");
                    pane.Refresh();
                    await Quiet.Settle(LibraryWindow.Content);
                    result = $"rows {pane.QaSidebarRows()}";
                    break;
                // A group opened or closed as its row's click does (group-open <name> true|false), and the sidebar as drawn.
                case "group-open":
                    if (Core.ChatGroups().FirstOrDefault(g => g.Name.Equals(Arg(1), StringComparison.OrdinalIgnoreCase)) is not SyncChatGroup toggled) { result = "no such group"; break; }
                    Library.SetGroupOpen(toggled.Id, Arg(2) == "true");
                    pane.Refresh();
                    await Quiet.Settle(LibraryWindow.Content);
                    result = $"rows {pane.QaSidebarRows()}";
                    break;
                // A channel opened or closed as its chevron's click does (channel-open <name> true|false), and the sidebar as drawn.
                case "channel-open":
                    if (Core.ChatChannels().FirstOrDefault(c => c.Name.Equals(Arg(1), StringComparison.OrdinalIgnoreCase)) is not SyncChannel openedChannel) { result = "no such channel"; break; }
                    Library.SetChannelOpen(openedChannel.Id, Arg(2) == "true");
                    pane.Refresh();
                    await Quiet.Settle(LibraryWindow.Content);
                    result = $"rows {pane.QaSidebarRows()}";
                    break;
                // The sidebar as drawn, row by row.
                case "sidebar-rows":
                    pane.Refresh();
                    await Quiet.Settle(LibraryWindow.Content);
                    result = $"rows {pane.QaSidebarRows()}";
                    break;
                // The menu of a channel (menu-of channel <name>) or of a group (menu-of group <name>), as text.
                case "menu-of":
                    SidebarMenuEntry[] menuOf = Arg(1) == "group"
                        ? Core.ChatGroups().FirstOrDefault(g => g.Name.Equals(Arg(2), StringComparison.OrdinalIgnoreCase)) is SyncChatGroup mg ? Library.SidebarGroupMenu(mg.Id) : []
                        : Core.ChatChannels().FirstOrDefault(c => c.Name.Equals(Arg(2), StringComparison.OrdinalIgnoreCase)) is SyncChannel mc ? Library.SidebarMenu(new LibraryPlace.Chat(mc.Id, null)) : [];
                    result = $"menu {QaMenuText(menuOf)}";
                    break;
                // The open chat dialog: type <text> | confirm | cancel | status.
                case "dialog":
                    switch (Arg(1))
                    {
                        case "type": ChatDialogs.QaType(string.Join(' ', w.Skip(2))); break;
                        case "confirm":
                            if (!ChatDialogs.QaConfirm()) result = "not confirmed (none open, or its action is disabled)";
                            else { await ChatDialogs.WaitClosed(); await CoreCalls.Idle(); }
                            break;
                        case "cancel": ChatDialogs.QaCancel(); await ChatDialogs.WaitClosed(); break;
                    }
                    if (result == "done") result = $"dialog {(ChatDialogs.Shown is ChatDialog sd ? $"{sd.Kind} \"{sd.Title}\"" : "none")}";
                    break;
                // A private conversation's Delete Conversation… (it has no menu on Windows until the conversation page).
                case "delete-conversation":
                    var direct = Core.ChatDirects().FirstOrDefault(d => d.Name.Contains(Arg(1), StringComparison.OrdinalIgnoreCase));
                    if (direct is null) { result = "no such conversation"; break; }
                    ChatDialogs.Show(SeedwellFfiMethods.ChatDeleteConversationDialog(direct.Name), null, direct.DeviceId);
                    if (ChatDialogs.LastError is string delErr) throw new InvalidOperationException(delErr);
                    if (ChatDialogs.Shown is not null && !await Until(() => ChatDialogs.QaShown || ChatDialogs.Shown is null, 5000))
                        throw new InvalidOperationException("delete-conversation dialog did not open");
                    break;
                // A channel's Wake Command… (in the conversation page's ⋯ menu on the Mac; no menu on Windows yet).
                case "wake-command":
                    var wakeChannel = Core.ChatChannels().FirstOrDefault(c => c.Name.Contains(Arg(1), StringComparison.OrdinalIgnoreCase));
                    if (wakeChannel is null) { result = "no such channel"; break; }
                    ChatDialogs.Show(SeedwellFfiMethods.ChatWakeCommandDialog(wakeChannel), wakeChannel);
                    if (ChatDialogs.LastError is string wakeErr) throw new InvalidOperationException(wakeErr);
                    if (ChatDialogs.Shown is not null && !await Until(() => ChatDialogs.QaShown || ChatDialogs.Shown is null, 5000))
                        throw new InvalidOperationException("wake-command dialog did not open");
                    break;
                // The New Channel window: open [link] | mode new|join | name <text> | link <text> | agents yes|no |
                // start | cancel | status.
                case "new-channel":
                    if (Arg(1) == "open")
                    {
                        NewChannelDialog.Show(this, w.Length > 2 ? w[2] : null);
                        if (!await Until(() => NewChannelDialog.Open?.QaShown == true, 5000))
                            throw new InvalidOperationException($"new-channel dialog did not open (xamlRoot {LibraryWindow.Content?.XamlRoot is not null})");
                        await Quiet.Settle(LibraryWindow.Content);
                    }
                    else if (NewChannelDialog.Open is not NewChannelDialog nc) { result = "not open"; break; }
                    else switch (Arg(1))
                    {
                        case "mode": nc.QaMode(Arg(2) == "join" ? ChatNewMode.Join : ChatNewMode.New); break;
                        case "name": nc.QaName(string.Join(' ', w.Skip(2))); break;
                        case "link": nc.QaLink(string.Join(' ', w.Skip(2))); break;
                        case "typing-link":
                            nc.QaTypeLink(string.Join(' ', w.Skip(3)), int.Parse(Arg(2)));
                            await Quiet.Settle(LibraryWindow.Content);
                            for (var waited = 0; nc.Form.Link != string.Join(' ', w.Skip(3)) && waited < 150; waited++) await Task.Delay(20);
                            await Quiet.Settle(LibraryWindow.Content);
                            break;
                        // typing <caret> <text>: the name typed, the caret there.
                        case "typing":
                            nc.QaTypeName(string.Join(' ', w.Skip(3)), int.Parse(Arg(2)));
                            await Quiet.Settle(LibraryWindow.Content);
                            for (var waited = 0; nc.Form.Name != string.Join(' ', w.Skip(3)) && waited < 150; waited++) await Task.Delay(20);
                            await Quiet.Settle(LibraryWindow.Content);
                            break;
                        case "agents": nc.QaAgents(Arg(2) == "yes"); break;
                        case "start": result = await nc.QaStart() ? "started" : "not started"; break;
                        case "cancel": nc.QaCancel(); await Until(() => NewChannelDialog.Open is null); break;
                    }
                    if (NewChannelDialog.Open is NewChannelDialog open)
                    {
                        result += $"; new channel {open.Form.Mode}, can start {open.Model.CanStart}, link line \"{open.Model.LinkLine}\", focus \"{open.QaFocused}\"";
                    }
                    break;
                // Settings: tab <General|Transfers|Folders|Network|FolderSync|Devices|Agents|Advanced> | rows | row <id> |
                // set <row id> <value> [unit] (a switch on|off, an option id, a field's text, a button's title) | describe.
                case "settings":
                    if (pane.Model?.Page != LibraryPage.Settings) { Library.SelectPlace(new LibraryPlace.Settings()); pane.Refresh(); }
                    if (pane.SettingsPageShown is not SettingsPage sp2) { result = "no settings page"; break; }
                    switch (Arg(1))
                    {
                        // dropdown open|close: this tab's first drop-down. redraw: as its refresh does. Either says whether one is open.
                        case "dropdown": sp2.QaDropDown(Arg(2) == "open"); await Quiet.Settle(LibraryWindow.Content); result = $"dropdown open {sp2.QaDropDownOpen}; "; break;
                        case "redraw": for (int i = 0, times = int.TryParse(Arg(2), out var redraws) ? redraws : 1; i < times; i++) { sp2.QaDraw(); await Quiet.Settle(LibraryWindow.Content); } result = $"dropdown open {sp2.QaDropDownOpen}; "; break;
                        case "tab": if (Enum.TryParse<SettingsTab>(Arg(2), true, out var st)) sp2.Show(st); else result = "no such tab; "; break;
                        case "rows": result = sp2.QaRows() + "; "; break;
                        case "made": result = $"made {SettingsPage.Made}; "; break;
                        case "row": result = sp2.QaRow(Arg(2)) + "; "; break;
                        case "set": result = sp2.QaSet(Arg(2), w.Skip(3).ToArray()) + "; "; sp2.QaSaveNow(); await CoreCalls.Idle(); break;
                        // Every chip drawn, with its tooltip as drawn and the core's Help (SettingsPage.QaChipTips).
                        case "chip-tips": result = sp2.QaChipTips() + "; "; break;
                        // set-after-limit <KiB/s> <row> <value...>: the download limit changed elsewhere (the menu's core call,
                        // as an agent's settings set), then the page saves another row before it can read the file again (the
                        // UI thread is held while the limit is saved, so the file watcher's reload waits behind this command).
                        case "set-after-limit":
                            var kib = ulong.Parse(Arg(2));
                            Task.Run(() => Core.SetLimits(kib * 1024, null)).Wait();
                            result = sp2.QaSet(Arg(3), w.Skip(4).ToArray()) + "; ";
                            sp2.QaSaveNow();
                            await CoreCalls.Idle();
                            break;
                        // The rules editor: rules [status | section rules|trackers | select <title> | add | remove | save | revert |
                        // move <from> <to> | new-tracker <host>]; its rows are set with set <row> as Settings' are.
                        case "rules": result = sp2.QaRulesCommand(w.Skip(2).ToArray()) + "; "; sp2.QaSaveNow(); await CoreCalls.Idle(); await sp2.QaRulesRead(); result += sp2.QaRules() + "; "; break;
                    }
                    await Quiet.Settle(LibraryWindow.Content);
                    result += sp2.QaDescribe();
                    break;
                // Notifications (a QA run posts none: it keeps them): notices (the last ones posted) | notice-click <click>
                // (what a click on a notice with that route string opens).
                case "notices":
                    result = Notifier is null ? "no notifier" : string.Join(" || ", Notifier.Posted.TakeLast(5).Select(n => $"{n.Kind}: {n.Title} | {n.Body} [{n.Key ?? "-"}] {{{Notifier.ClickArg(n.Click)}}}"));
                    if (result.Length == 0) result = "none";
                    break;
                case "notice-click":
                    Notifier?.Clicked(string.Join(' ', w.Skip(1)));
                    await Quiet.Settle(LibraryWindow.Content);
                    break;
                // A click on a notice's button: notice-action <action id> (the last notice that has buttons).
                case "notice-action":
                    if (Notifier?.Posted.LastOrDefault(n => n.Actions.Length > 0) is not Notice withButtons) { result = "no notice with buttons; "; break; }
                    // Its decision goes to the core's lane (Notifier.Decide).
                    Notifier.Clicked(Notifier.ClickArg(withButtons.Click), Arg(1));
                    await CoreCalls.Idle();
                    result = $"clicked {Arg(1)} on \"{withButtons.Title}\" [{string.Join(", ", withButtons.Actions.Select(a => a.Id))}]";
                    break;
                // Agents waiting for access: requests (the tray's line and the rows, as the core gives them).
                case "requests":
                    var rq = Core.AgentRequests(Now());
                    result = $"line \"{rq.Line ?? ""}\", rows {rq.Rows.Length} [{string.Join(" | ", rq.Rows.Select(r => r.Title))}], icon \"{tray?.ToolTipText ?? trayToolTip}\" dot {drawn?.Attention} for {drawn?.NeedsAnswer?.ToString() ?? "none"}";
                    break;
                // The question the core asks, in a QA run waiting for its answer: prompt status | yes | no.
                case "prompt":
                    // An answer lets the asker go on: the question waiting changes (to the next one, or none).
                    var asked = Prompts.Waiting;
                    if (Arg(1) is "yes" or "no") result = Prompts.QaAnswer(Arg(1) == "yes") ? "answered; " : "nothing asked; ";
                    if (result.StartsWith("answered")) await Until(() => Prompts.Waiting != asked);
                    result += $"waiting \"{Prompts.Waiting ?? ""}\"";
                    break;
                // The settings banner as the core gives it, outside Settings.
                case "banner":
                    result = Banner.QaText(false);
                    break;
                // Play on a row as its Play button does (a QA run starts no player: it logs play-url): the note shown after.
                case "play":
                    if (Row(Arg(1), out _) is not ListRow played) { result = "no such row"; break; }
                    await Player.Play(this, played.Transfer);
                    result = $"note \"{pane.NoteShown ?? ""}\"";
                    break;
                // The keyboard's place kept over a redraw, in the surface named (FocusKeeper.QaWalk): settings (every tab) | add | edit |
                // new-channel | share | chooser | starting | proxy, each of the last open.
                case "focuswalk":
                    if (Arg(1) == "settings" && pane.Model?.Page != LibraryPage.Settings) { Library.SelectPlace(new LibraryPlace.Settings()); pane.Refresh(); await Quiet.Settle(LibraryWindow.Content); }
                    result = Arg(1) switch
                    {
                        "settings" when pane.SettingsPageShown is SettingsPage walked => await walked.QaWalk(),
                        "add" when AddFolderDialog.Open is AddFolderDialog walked => await walked.QaWalk(),
                        "edit" when EditFolderDialog.Open is EditFolderDialog walked => await walked.QaWalk(),
                        "new-channel" when NewChannelDialog.Open is NewChannelDialog walked => await walked.QaWalk(),
                        "share" when ShareDialog.Open is ShareDialog walked => await walked.QaWalk(),
                        "chooser" when ChooserDialog.Open is ChooserDialog walked => await walked.QaWalk(),
                        "starting" when StartingNotifier is StartingWindow walked => await walked.QaWalk(),
                        "proxy" when ProxyWindow.Open is ProxyWindow walked => await walked.QaWalk(),
                        _ => "nothing to walk",
                    };
                    break;
                // The start's looks at the disk as it found them; shell-start: a program started as a click starts one (Shell).
                case "start-reads": result = $"folds [{string.Join(", ", startFolds)}], installer {startInstaller}"; break;
                // update-start ok|bad: a detached start as the installer's, of a program that is there or is not.
                case "update-start":
                    var startLog = Path.Combine(Core.StateDir(), "logs", "qa-update-start.log");
                    result = $"started {await Updater.StartDetached(new InstallCommand(Arg(1) == "ok" ? ["cmd.exe", "/c", "exit"] : [Path.Combine(Core.StateDir(), "no-such-program.exe")], [], startLog))}";
                    break;
                case "shell-start":
                    Shell.Start(new System.Diagnostics.ProcessStartInfo("cmd.exe", "/c exit") { UseShellExecute = false, CreateNoWindow = true });
                    result = "asked";
                    break;
                // The watchdog: selftest (the detector's promises); hold <ms> <times> [capture]: the UI thread held again and again, a beat getting through between two;
                // step <ms>: held once inside a named long step (HangWatch.Doing), as a launch step or the library's model is.
                case "hangwatch":
                    if (Arg(1) == "selftest") result = HangDetectorSelfTest.Run();
                    if (Arg(1) == "step")
                    {
                        HangWatch.Doing = "a qa step";
                        try { Thread.Sleep(int.Parse(Arg(2))); }
                        finally { HangWatch.Doing = ""; }
                        result = "held in a step";
                    }
                    if (Arg(1) == "hold")
                    {
                        var holdMs = int.Parse(Arg(2));
                        foreach (var _ in Enumerable.Range(0, int.Parse(Arg(3))))
                        {
                            if (Arg(4) == "capture") using (RendererCaptures.Shared.Capture()) Thread.Sleep(holdMs);
                            else Thread.Sleep(holdMs);
                            await Quiet.NextTurn();
                        }
                        result = "held";
                    }
                    break;
                // How interactive the app stays (InteractiveProbe): start | cycle <seconds> [first=<word,word>] [channel=<name>] [folder=<name>] (answers at once) |
                // done | report <name> (to <state>\qa\<name>.json, the cycle waited for) | core-delay <ms> (the next core call reported that late).
                // What is still held once everything unreachable has gone: what a leak cannot hide behind a collection not yet run.
                case "memory":
                    for (var collect = 0; collect < 3; collect++) { GC.Collect(); GC.WaitForPendingFinalizers(); await Task.Delay(100); }
                    using (var self = System.Diagnostics.Process.GetCurrentProcess()) result = $"handles {self.HandleCount} private {self.PrivateMemorySize64 / 1024 / 1024} managed {GC.GetTotalMemory(false) / 1024 / 1024}; ";
                    break;
                case "interactive":
                    switch (Arg(1))
                    {
                        case "start": await InteractiveProbe.Start(ui, Core); result = "started"; break;
                        case "cycle" when InteractiveProbe.Current is InteractiveProbe cycled:
                            string? Named(string name) => w.Skip(3).FirstOrDefault(a => a.StartsWith(name + "="))?[(name.Length + 1)..];
                            cycled.Cycle(double.Parse(Arg(2), System.Globalization.CultureInfo.InvariantCulture), Named("first")?.Replace(',', ' '), Named("channel"), Named("folder"), QaRun);
                            result = "cycling";
                            break;
                        case "done": result = InteractiveProbe.Current?.Cycling is { IsCompleted: false } ? "cycling" : "finished"; break;
                        case "core-delay" when InteractiveProbe.Current is InteractiveProbe delayed: delayed.DelayNextCoreCall(int.Parse(Arg(2))); break;
                        case "report" when InteractiveProbe.Current is InteractiveProbe reported:
                            result = Path.Combine(Path.GetDirectoryName(foldsFile) ?? "", "qa", $"{Arg(2)}.json");
                            await reported.Report(result);
                            break;
                        default: result = "no probe"; break;
                    }
                    break;
                // The tray flyout's Folder Sync rows: open | close | hover on|off | shot <name> | status (each row's grey line, and whether it fits).
                case "sync-flyout":
                    if (flyout is null) { result = "no flyout"; break; }
                    if (Arg(1) == "hover") flyout.QaSyncHover = Arg(2) == "on";
                    if (Arg(1) is "open" or "hover") { flyout.OpenPinned(true); await Quiet.Settle(flyout.RootElement); }
                    if (Arg(1) == "close") flyout.Hide();
                    if (Arg(1) == "shot")
                    {
                        var syncFlyoutDir = Path.Combine(Path.GetDirectoryName(foldsFile) ?? "", "qa");
                        Directory.CreateDirectory(syncFlyoutDir);
                        await SnapshotRenderer.SaveImage(flyout.RootElement, Path.Combine(syncFlyoutDir, $"{Arg(2)}.png"), flyout.RootElement.ActualTheme != ElementTheme.Dark);
                    }
                    result = flyout.QaSyncRows();
                    break;
                // The on-demand host (item 6): its roots and each file's Cloud Files state; read <folder-relative path> reads a file
                // (off the UI thread: a placeholder's read is filled by the host's callback).
                case "ondemand":
                    if (Cloud is null) { result = "no host"; break; }
                    if (Arg(1) == "read") { var rel = string.Join(' ', w.Skip(2)); result = await Task.Run(() => Cloud.QaRead(rel)) + "; "; }
                    // placeholder <full path>: whether a file or folder is still a Cloud Files placeholder (after a switch to full, none is).
                    if (Arg(1) == "placeholder") { var at = string.Join(' ', w.Skip(2)); result = $"placeholder {await Task.Run(() => CloudFiles.IsPlaceholder(at))}; "; }
                    // write-during-update <relative path> <text>: a program's write lands while the feed's item is placed.
                    if (Arg(1) == "write-during-update") { var wrel = Arg(2); var wtext = string.Join(' ', w.Skip(3)); result = await Task.Run(() => Cloud.QaWriteDuringUpdate(wrel, wtext)) + "; "; }
                    // write-when-stale <relative path> <text>: armed; the write lands when another device's change reaches the file, before it is let go of.
                    if (Arg(1) == "write-when-stale") { var srel = Arg(2); var stext = string.Join(' ', w.Skip(3)); result = Cloud.QaWriteWhenStale(srel, stext) + "; "; }
                    if (Arg(1) == "wrote-when-stale") result = $"wrote {Cloud.QaWroteWhenStale}; ";
                    // hold <relative path> <text> | release: another program holds a file with no sharing (the core says Busy) and lets go.
                    if (Arg(1) == "hold") { var hrel = Arg(2); var htext = string.Join(' ', w.Skip(3)); result = await Task.Run(() => Cloud.QaHold(hrel, htext)) + "; "; }
                    if (Arg(1) == "hold-overwrite") { var orel = Arg(2); var otext = string.Join(' ', w.Skip(3)); result = await Task.Run(() => Cloud.QaHold(orel, otext, true)) + "; "; }
                    if (Arg(1) == "release") result = await Task.Run(Cloud.QaRelease) + "; ";
                    // vanish <relative path>: a new file goes away just before the host asks the core about it (a lasting error).
                    if (Arg(1) == "vanish") { var vrel = Arg(2); result = await Task.Run(() => Cloud.QaVanish(vrel)) + "; "; }
                    if (Arg(1) == "busy-status") result = CloudHost.QaBusyStatus() + "; ";
                    result += Cloud.QaStatus();
                    break;
                // The Cloud Files plumbing's own check (item 6): a sync root in this run's temp state, no core involved.
                case "cloudfiles" when Arg(1) == "selftest":
                    var cfState = Core.StateDir();
                    result = await Task.Run(() => CloudSelfTest.Run(cfState));
                    break;
                // The players the core found on this PC (Windows: the registry and PATH), each with what Automatic plays.
                case "play-players":
                    result = string.Join(" | ", Core.PlayPlayersReport());
                    break;
                // Another Seedwell on this PC (Settings › Advanced's warning line): the process list, read off the UI thread.
                case "others":
                    result = await Task.Run(() => Core.OtherSeedwells()) ?? "none";
                    break;
                // The conversation shown: describe | type <text> | send | reply <card> | attach <path> | menu <title> | menu-text |
                // members | member-rows | member <device id> <title> (a member's menu item) | members-shot <name> (the panel's content, as a picture) |
                // file <card> <file> <action> | image <card> <image> open|fetch | tag <card> <tag> | open-answer yes|no |
                // hover <card> on|off (its time, Tag and Reply as the pointer shows them) | quote <card> (a click on its reply quote) |
                // show-image <card> <image> (an image reference's click) | escape (Escape in the field) | slow-read <ms> (each read of the
                // page takes that much longer) | focus <caret> (the field has the focus, as someone typing) | redraw (the whole page) |
                // click-send (Send takes the focus as a click gives it, then its click's call).
                // Cards count from 0; a file action is the core's kind (Download, SaveAs, Retry, Cancel, Open, ShowInFolder,
                // StopSharing).
                case "chatpage":
                    pane.Refresh();
                    if (pane.ChatPageShown is not ChatPage cp) { result = "no conversation"; break; }
                    await cp.Read();
                    var cards = cp.Model?.Messages ?? [];
                    ChatMessageCard? CardAt(string n) => int.TryParse(n, out var i) && i >= 0 && i < cards.Length ? cards[i] : null;
                    switch (Arg(1))
                    {
                        case "type": cp.QaType(string.Join(' ', w.Skip(2))); break;
                        case "send": result = await cp.Send() ? "sent; " : "not sent; "; break;
                        case "reply": cp.QaReply(int.TryParse(Arg(2), out var rn) ? rn : -1); break;
                        case "attach": await cp.Attach(new ChatImageInput(Path.GetFileName(string.Join(' ', w.Skip(2))), string.Join(' ', w.Skip(2)), null)); break;
                        case "menu": result = cp.QaMenu(Arg(2)) + "; "; await Quiet.Settle(LibraryWindow.Content); break;
                        case "menu-text": result = cp.QaMenuText() + "; "; break;
                        case "members": await cp.QaMembers(); break;
                        case "member-rows": result = $"rows {cp.QaMemberRows()}; "; break;
                        case "member": result = await cp.QaMemberPress(Arg(2), string.Join(' ', w.Skip(3))) + "; "; break;
                        case "members-shot":
                            var panelDir = Path.Combine(Path.GetDirectoryName(foldsFile) ?? "", "qa");
                            Directory.CreateDirectory(panelDir);
                            result = await cp.QaMembersShot(Path.Combine(panelDir, $"{Arg(2)}.png")) + "; ";
                            break;
                        case "hover": result = (cp.QaHover(int.TryParse(Arg(2), out var hn) ? hn : -1, Arg(3) != "off") ? "hover" : "no such card") + "; "; break;
                        case "quote": result = cp.QaQuote(int.TryParse(Arg(2), out var qn) ? qn : -1) + "; "; break;
                        case "show-image":
                            var sn = int.TryParse(Arg(2), out var sv) ? sv : -1;
                            cp.QaShowImage(sn, int.TryParse(Arg(3), out var si) ? si : 0);
                            result = $"gallery shows {cp.GalleryShown(sn)}; ";
                            break;
                        case "escape": result = (cp.Escape() ? "reply cancelled" : "passed on") + "; "; break;
                        case "drop-over" when int.TryParse(Arg(2), out var overChar): var hit = await cp.QaDropOver(overChar, string.Join(' ', w.Skip(3))); result = $"hit {hit}, draft \"{cp.Draft}\"; "; break;
                        case "drop-at" when uint.TryParse(Arg(2), out var dropAt): await cp.QaDropAt(string.Join(' ', w.Skip(3)), dropAt); result = $"draft \"{cp.Draft}\"; "; break;
                        case "open-answer": ChatAttachments.QaOpenAnswer = Arg(2) == "yes"; break;
                        case "file":
                            if (CardAt(Arg(2)) is not ChatMessageCard fc || !int.TryParse(Arg(3), out var fi) || fi < 0 || fi >= fc.Files.Length) { result = "no such file; "; break; }
                            var cardFile = fc.Files[fi];
                            if (!Enum.TryParse<ChatFileActionKind>(Arg(4), out var kind) || cardFile.Actions.All(a => a.Kind != kind)) { result = $"no {Arg(4)} on it ({string.Join(",", cardFile.Actions.Select(a => a.Kind))}); "; break; }
                            await cp.Attachments.RunFile(fc.Place, cardFile, kind, cp.Update);
                            result = $"asked \"{ChatAttachments.Asked ?? ""}\"; ";
                            break;
                        case "image":
                            if (CardAt(Arg(2)) is not ChatMessageCard ic || !int.TryParse(Arg(3), out var ii) || ii < 0 || ii >= ic.Images.Length) { result = "no such image; "; break; }
                            if (Arg(4) == "fetch") await cp.Attachments.Fetch(ic.Place, ic.Images[ii].Hash, cp.Update); else await cp.Attachments.OpenImage(ic.Place, ic.Images[ii].Hash);
                            break;
                        case "tag":
                            if (CardAt(Arg(2))?.TagMenu?.Entries.OfType<ChatPageMenuEntry.Item>().FirstOrDefault(t => t.Title.StartsWith(Arg(3))) is not ChatPageMenuEntry.Item tagItem) { result = "no such tag; "; break; }
                            await cp.Run(tagItem.Command);
                            break;
                        case "slow-read": ChatPage.QaSlowReadMs = int.TryParse(Arg(2), out var slowMs) ? slowMs : 0; break;
                        case "focus": cp.QaFocus(int.TryParse(Arg(2), out var caretAt) ? caretAt : 0); break;
                        case "redraw": await cp.QaRedraw(); break;
                        case "click-send": result = await cp.QaClickSend() ? "sent; " : "not sent; "; break;
                        case "new-subchat":
                            var parentCh = cp.Place is LibraryPlace.Chat curChat ? Core.ChatChannels().FirstOrDefault(c => c.Id == curChat.ChannelId) : null;
                            if (parentCh is null) { result = "no channel; "; break; }
                            var subCh = await Core.ChatNewSubchat(parentCh.Id, string.Join(' ', w.Skip(2)), [], false);
                            pane.Refresh();
                            ShowPlace(new LibraryPlace.Chat(subCh.Id, null));
                            await Quiet.Settle(LibraryWindow.Content);
                            if (pane.ChatPageShown is ChatPage nextCp) cp = nextCp;
                            result = $"subchat {subCh.Name} parent {subCh.ParentChannelId}; ";
                            break;
                        case "sync-folder-join":
                            if (CardAt(Arg(2))?.SyncFolders.FirstOrDefault() is not ChatSyncFolderCard sfc) { result = "no sync folder card; "; break; }
                            Open([Core.RouteLink(sfc.Link)]);
                            await Until(() => AddFolderDialog.Open?.QaShown == true, 5000);
                            await Quiet.Settle(LibraryWindow.Content);
                            result = $"add folder open {AddFolderDialog.Open is not null}; ";
                            break;
                    }
                    await cp.Read();
                    var cm = cp.Model;
                    if (cm is null) { result += "no model"; break; }
                    var lastCard = cm.Messages.LastOrDefault();
                    string BodyText(ChatMessageCard c) => c.Body switch
                    {
                        ChatMessageBody.Markdown md => string.Join(" / ", md.Blocks.Select(ChatMarkdown.Plain)),
                        ChatMessageBody.Mail ml => "mail " + string.Join(" / ", ml.Blocks.Select(ChatMarkdown.Plain)),
                        ChatMessageBody.Json js => "json " + js.Text,
                        ChatMessageBody.Unsupported un => "unsupported " + un.Text,
                        _ => "",
                    };
                    result += $"cards {cm.Messages.Length}, empty \"{cm.Empty ?? ""}\", last \"{(lastCard is null ? "" : BodyText(lastCard))}\", last images {lastCard?.Images.Length ?? 0} [{string.Join(",", lastCard?.Images.Select(i => i.State) ?? [])}], last files {lastCard?.Files.Length ?? 0} [{string.Join(",", lastCard?.Files.Select(f => $"{f.State}:{string.Join("+", f.Actions.Select(a => a.Kind))}") ?? [])}], last quicksends {lastCard?.QuickSends.Length ?? 0} [{string.Join(",", lastCard?.QuickSends.Select(q => $"{q.State}:{q.PrimaryAction}") ?? [])}], last syncfolders {lastCard?.SyncFolders.Length ?? 0} [{string.Join(",", lastCard?.SyncFolders.Select(f => $"{f.State}:{f.PrimaryAction}") ?? [])}], last tags \"{string.Join("; ", lastCard?.Tags.Select(t => t.Text) ?? [])}\", tags total {cm.Messages.Sum(m => m.Tags.Length)}, reply quote \"{(lastCard?.ReplyQuote is ChatQuote quoted ? $"{quoted.Title}: {quoted.Text}" : "")}\", bubbles {cm.Bubbles}, last who {lastCard?.Who.ToString() ?? "none"}, last meta \"{(lastCard?.Meta is ChatMessageMeta lm ? $"{lm.Name} · {lm.Detail}" : "")}\", runs {cm.Messages.Count(m => m.StartsRun)}, metas {cm.Messages.Count(m => m.Meta is not null)}, toolbar [{(cm.Toolbar.Tag is null ? "" : "tag ")}{(cm.Toolbar.Members is null ? "" : "members ")}{(cm.Toolbar.Share is null ? "" : "share ")}menu], can post {cm.Composer.CanPost} \"{cm.Composer.CannotPost ?? ""}\", attach {cm.Composer.Attach}, attached {cp.Attached}, send enabled {cp.SendEnabled}, pending {cm.Composer.Pending.Length}, replying {cp.ReplyingTo ?? "none"}, members panel {(cm.Members is null ? "none" : $"{cm.Members.Rows.Length} rows")}, open {cp.MembersOpen}, {cp.QaField}";
                    break;
                // The Folder Sync page: describe | press <title> [<folder>] (a button, or a list row's menu item; its question
                // counts as confirmed) | members (the member rows too) | member <device id> <title> (a member's menu item, its
                // question counted as confirmed) | trash on|off | remove (the Stop Syncing question's Remove) | choose <folder>. A folder is named by its name or id.
                case "syncpage":
                    if (pane.Model?.Page != LibraryPage.FolderSync) { Library.SelectPlace(new LibraryPlace.FolderSync()); pane.Refresh(); }
                    if (pane.SyncPage is not FolderSyncPage page) { result = "no page"; break; }
                    switch (Arg(1))
                    {
                        case "press": result = await page.QaPress(Arg(2), w.Length > 3 ? FolderId(Arg(3)) : null) + "; "; break;
                        case "press-twice": result = await page.QaPressTwice(Arg(2)) + "; "; break;
                        case "member": result = await page.QaMemberPress(Arg(2), string.Join(' ', w.Skip(3))) + "; "; break;
                        case "members": await page.QaLoadMembers(); break;
                        case "trash": page.QaTrash(Arg(2) == "on"); break;
                        case "remove": await page.Run(new SyncPageCommand.Remove(), page.Chosen); break;
                        case "choose": page.Choose(FolderId(Arg(2))); break;
                    }
                    await Quiet.Settle(LibraryWindow.Content);
                    page.Update();
                    result += page.QaDescribe();
                    if (Arg(1) is "member" or "members") result += $"; rows {page.QaMembers()}";
                    break;
                // Add Folder: open [link] | mode local|shared | folder <path> | link <text> | location <path> | parent <path> |
                // devices on|off | readonly on|off | ondemand on|off | start | cancel | status.
                case "add-folder":
                    if (Arg(1) == "open")
                    {
                        AddFolderDialog.Show(this, w.Length > 2 ? w[2] : null);
                        if (!await Until(() => AddFolderDialog.Open?.QaShown == true, 5000))
                            throw new InvalidOperationException($"add-folder dialog did not open (xamlRoot {LibraryWindow.Content?.XamlRoot is not null})");
                        await Quiet.Settle(LibraryWindow.Content);
                    }
                    else if (AddFolderDialog.Open is not AddFolderDialog af) { result = "not open"; break; }
                    else switch (Arg(1))
                    {
                        case "mode": af.QaMode(Arg(2) == "shared" ? SyncAddMode.Shared : SyncAddMode.Local); break;
                        case "folder": af.QaFolder(string.Join(' ', w.Skip(2))); break;
                        case "link": af.QaLink(string.Join(' ', w.Skip(2))); break;
                        // typing <caret> <text>: the link typed, the caret there; its places arrive while the user types.
                        case "typing":
                            var typedLink = string.Join(' ', w.Skip(3));
                            af.QaType(typedLink, int.Parse(Arg(2)));
                            await Quiet.Settle(LibraryWindow.Content);
                            // (Typing's TextChanged comes a moment later.)
                            for (var waited = 0; af.Form.Key != typedLink && waited < 150; waited++) await Task.Delay(20);
                            break;
                        case "location": af.QaLocation(string.Join(' ', w.Skip(2))); break;
                        case "parent": af.QaParent(string.Join(' ', w.Skip(2))); break;
                        case "devices": af.QaAllDevices(Arg(2) == "on"); break;
                        case "readonly": af.QaReadOnly(Arg(2) == "on"); break;
                        case "ondemand": af.QaOnDemand(Arg(2) == "on"); break;
                        case "start": result = await af.QaStart() ? "started" : "not started"; await Quiet.Settle(LibraryWindow.Content); break;
                        case "cancel": af.QaCancel(); await af.WaitClosed(); break;
                    }
                    if (AddFolderDialog.Open is AddFolderDialog afOpen)
                    {
                        // A joinable link's places are read off the UI thread: the line says what they came to.
                        await afOpen.PlacesRead();
                        var am = afOpen.Model;
                        result += $"; add folder {afOpen.Form.Mode}, can start {am.CanStart}, folder \"{am.FolderText}\", link line \"{am.LinkLine}\", location \"{am.Location}\", on demand \"{am.OnDemandLabel ?? "none"}\" {afOpen.Form.OnDemand} note \"{am.OnDemandNote ?? ""}\", {QaFollow(am.Follow, am.ReadOnly)}, drawn [{afOpen.Switches}], failure \"{afOpen.Failure}\", pending {afOpen.Form.PlacesPending} reading {afOpen.PlacesReading}, focus \"{afOpen.QaFocused}\"";
                    }
                    if (ShareDialog.Open is not null) result += "; share open";
                    break;
                // A folder's Edit dialog: open <folder> | name <text> | pause on|off | lan on|off | devices on|off | readonly on|off | ondemand on|off |
                // options on|off | parent <path> | share | save | cancel | status.
                case "edit-folder":
                    if (Arg(1) == "open")
                    {
                        EditFolderDialog.Show(this, FolderId(Arg(2)));
                        if (!await Until(() => EditFolderDialog.Open?.QaShown == true, 5000))
                            throw new InvalidOperationException($"edit-folder dialog did not open (xamlRoot {LibraryWindow.Content?.XamlRoot is not null})");
                        await Quiet.Settle(LibraryWindow.Content);
                    }
                    else if (EditFolderDialog.Open is not EditFolderDialog ef) { result = "not open"; break; }
                    else switch (Arg(1))
                    {
                        case "name": ef.QaName(string.Join(' ', w.Skip(2))); break;
                        case "pause": ef.QaPaused(Arg(2) == "on"); break;
                        case "lan": ef.QaLanOnly(Arg(2) == "on"); break;
                        case "devices": ef.QaAllDevices(Arg(2) == "on"); break;
                        case "readonly": ef.QaReadOnly(Arg(2) == "on"); break;
                        case "ondemand": ef.QaOnDemand(Arg(2) == "on"); break;
                        case "options": ef.QaOptions(Arg(2) == "on"); break;
                        case "parent": ef.QaParent(string.Join(' ', w.Skip(2))); break;
                        case "share": ef.QaShare(); await Quiet.Settle(LibraryWindow.Content); break;
                        case "save": result = await ef.QaSave() ? "saved" : "not saved"; break;
                        case "typing":
                            ef.QaTypeName(string.Join(' ', w.Skip(3)), int.Parse(Arg(2)));
                            await Quiet.Settle(LibraryWindow.Content);
                            for (var waited = 0; ef.Form.Name != string.Join(' ', w.Skip(3)) && waited < 150; waited++) await Task.Delay(20);
                            await Quiet.Settle(LibraryWindow.Content);
                            break;
                        case "cancel": ef.QaCancel(); await Until(() => EditFolderDialog.Open is null); break;
                    }
                    if (EditFolderDialog.Open is EditFolderDialog efOpen)
                    {
                        var em = efOpen.Model;
                        result += $"; focus \"{efOpen.QaFocused}\"";
                        result += $"; edit {em.Title}, changed {em.Changed}, can save {em.CanSave}, location \"{em.Location}\", share {(em.ShareTitle ?? "none")}, follow {(em.Follow is null ? "none" : em.Follow.On.ToString())}, on demand \"{em.OnDemandLabel ?? "none"}\" {efOpen.Form.OnDemand} note \"{em.OnDemandNote ?? ""}\", {QaFollow(em.Follow, em.ReadOnly)}, drawn [{efOpen.Switches}], failure \"{efOpen.Failure}\"";
                    }
                    if (ShareDialog.Open is not null) result += "; share open";
                    break;
                // The Share dialog: open <folder or channel> | role read_only|read_write|admin | single on|off | expires on|off
                // [days] | chat on|off [channel id] | devices on|off | readonly on|off | scroll-end | copy | revoke (the first link) | for <days> |
                // noend | cancel | status. The link copied is never printed.
                case "share":
                    // What acts on the form waits for it: it is read off the UI thread as the dialog opens.
                    if (Arg(1) is not ("open" or "status" or "cancel" or "dropdown") && ShareDialog.Open is ShareDialog reading) await reading.Ready;
                    if (Arg(1) == "open")
                    {
                        ShareDialog.Show(this, FolderId(Arg(2)));
                        await Quiet.Settle(LibraryWindow.Content);
                        // "nowait": as it opens, with its form still being read.
                        if (Arg(3) != "nowait" && ShareDialog.Open is ShareDialog opened) { await opened.Ready; await opened.Unfolded; await Quiet.Settle(LibraryWindow.Content); }
                    }
                    else if (ShareDialog.Open is not ShareDialog sd) { result = "not open"; break; }
                    else switch (Arg(1))
                    {
                        case "role": sd.QaRole(Arg(2) switch { "admin" => SyncRole.Admin, "read_write" => SyncRole.ReadWrite, _ => SyncRole.ReadOnly }); break;
                        case "single": sd.QaSingleUse(Arg(2) == "on"); break;
                        case "expires": sd.QaExpires(Arg(2) == "on", uint.TryParse(Arg(3), out var days) ? days : 0); break;
                        case "chat": sd.QaChat(Arg(2) == "on", Arg(3)); break;
                        case "devices": sd.QaDevices(Arg(2) == "on"); break;
                        case "readonly": sd.QaReadOnly(Arg(2) == "on"); break;
                        case "scroll-end": sd.QaScrollEnd(); await Quiet.Settle(LibraryWindow.Content); break;
                        case "copy": result = await sd.Copy() ? "copied" : "not copied"; break;
                        case "revoke": await sd.QaRevokeFirst(); break;
                        case "for": await sd.QaShareFor(uint.TryParse(Arg(2), out var forDays) ? forDays : 7); break;
                        case "noend": await sd.QaNoEnd(); break;
                        // extend <days>: as Extend's menu does. refresh: the core's refresh_ms ran out. dropdown open|close: the first drop-down, as a click leaves it.
                        // focus <label>: that control takes the keyboard's focus.
                        case "focus": result = sd.QaFocus(Arg(2)) ? "focused" : "not focused"; await Quiet.Settle(LibraryWindow.Content); break;
                        case "tooltip": await sd.QaTooltip(Arg(2) == "open"); await Quiet.Settle(LibraryWindow.Content); break;
                        case "extend": await sd.QaExtend(uint.TryParse(Arg(2), out var extendDays) ? extendDays : 7); break;
                        case "refresh": await sd.Refresh(); break;
                        case "dropdown": sd.QaDropDown(Arg(2) == "open"); await Quiet.Settle(LibraryWindow.Content); break;
                        case "cancel": sd.QaCancel(); await Until(() => ShareDialog.Open is null); break;
                    }
                    if (ShareDialog.Open is ShareDialog sdOpen)
                    {
                        var sm = sdOpen.Model;
                        result += $"; share {sm.Title}, role {sm.Role}, summary \"{sm.Summary}\", links {sm.Links.Length}, sharing \"{sm.Sharing?.Countdown ?? sm.Sharing?.Line ?? "none"}\", copy {(sm.CopyTitle ?? "none")}, {QaFollow(sm.Devices, sm.ReadOnly)}, drawn [{sdOpen.Switches}], setting devices {sdOpen.SettingDevices}, refusal \"{sm.Gone ?? sm.Refusal ?? ""}\", failure \"{sdOpen.Failure}\", opening {sdOpen.Opening}, draws {sdOpen.Draws}, menu open {sdOpen.MenuOpen}, focus \"{sdOpen.QaFocused}\"";
                    }
                    break;
                // The tray's right-click menu as drawn (its entries' titles, [x] when checked, (off) when disabled), or one
                // of its app commands run by name (AddTorrentFile, AddLink, PauseAll, ResumeAll, SetLimitSpeed).
                case "tray-menu":
                    result = string.Join(" | ", TrayMenuItems().Select(i => i switch
                    {
                        ToggleMenuFlyoutItem t => $"{t.Text} [x]{(t.IsEnabled ? "" : " (off)")}",
                        MenuFlyoutItem m => $"{m.Text}{(m.IsEnabled ? "" : " (off)")}",
                        _ => "-",
                    }));
                    break;
                case "app-command":
                    var appCommand = Core.AppCommands().SelectMany(m => m.Entries).OfType<AppMenuEntry.Item>()
                        .FirstOrDefault(i => i.Command.GetType().Name.Equals(Arg(1), StringComparison.OrdinalIgnoreCase))?.Command;
                    if (appCommand is null) { result = "no such app command"; break; }
                    RunAppCommand(appCommand);
                    break;
                // A link as the system would hand it over (route_link), and the window it opens.
                case "link":
                    Open([Core.RouteLink(Arg(1))]);
                    break;
                // Settings › Folder Sync › Cloudflare: use <address> | test | off | status (the section as drawn).
                case "rendezvous":
                    if (pane.Model?.Page != LibraryPage.Settings) { Library.SelectPlace(new LibraryPlace.Settings()); pane.Refresh(); }
                    if (pane.SettingsPageShown?.Rendezvous is not RendezvousSection rs) { result = "no settings page"; break; }
                    switch (Arg(1))
                    {
                        case "use": rs.QaAddress(string.Join(' ', w.Skip(2))); await rs.UseAddress(); break;
                        case "test": await rs.Run(() => Core.SyncRendezvousTest()); break;
                        case "off": await rs.Run(() => Core.SyncRendezvousTurnOff()); break;
                    }
                    var rv = Core.SyncRendezvous();
                    result = $"rendezvous {rv.State}, refused \"{rs.Refused}\", result \"{rv.Result}\", problem {rv.ResultIsProblem}";
                    break;
                // "On all my devices" for the folder the Folder Sync page shows: follow on|off, through its Edit dialog and Save.
                case "follow":
                    if (pane.Model?.Page != LibraryPage.FolderSync) { Library.SelectPlace(new LibraryPlace.FolderSync()); pane.Refresh(); }
                    if (pane.SyncPage is not FolderSyncPage sp || sp.Chosen is not string folderId) { result = "no folder"; break; }
                    EditFolderDialog.Show(this, folderId);
                    if (!await Until(() => EditFolderDialog.Open?.QaShown == true, 5000))
                        throw new InvalidOperationException($"edit-folder dialog did not open for follow (xamlRoot {LibraryWindow.Content?.XamlRoot is not null})");
                    await Quiet.Settle(LibraryWindow.Content);
                    if (EditFolderDialog.Open is not EditFolderDialog fe) { result = "no edit dialog"; break; }
                    fe.QaAllDevices(Arg(1) == "on");
                    if (!await fe.QaSave()) { result = $"not saved: {fe.Failure}; "; fe.QaCancel(); }
                    var fl = Core.SyncFollowLine(folderId);
                    result = $"follow shown {fl.Shown}, on {fl.On}, enabled {fl.Enabled}";
                    break;
                // The torrent proxy, by the calls its controls make: proxy-model | proxy-toggle | proxy-click | proxy-find-faster |
                // proxy-country <code> | proxy-menu (the right click's menu) | proxy-flyout (the flyout's shield and sentence)
                // | proxy-sheet (the contact sheet to the qa folder).
                case "proxy-model": Proxy.Poll(); result = Proxy.QaDescribe(); break;
                case "proxy-toggle": await Proxy.Toggle(); result = Proxy.QaDescribe(); break;
                // The switch's call is awaited: on a loaded machine turning it on took longer than a fixed wait (CI, 0.1.21).
                case "proxy-click": await Proxy.Click(); await Quiet.Settle(LibraryWindow.Content); result = Proxy.QaDescribe(); break;
                case "proxy-find-faster": await Proxy.FindFaster(); result = Proxy.QaDescribe(); break;
                case "proxy-country": await Proxy.SetCountry(Arg(1)); result = Proxy.QaDescribe(); break;
                case "proxy-sheet":
                    if (LibraryWindow.Content?.XamlRoot is not XamlRoot sheetRoot)
                        throw new InvalidOperationException("no XamlRoot for proxy-sheet (call 'window' first)");
                    var sheetDir = Path.Combine(Path.GetDirectoryName(foldsFile) ?? "", "qa");
                    Directory.CreateDirectory(sheetDir);
                    result = await ProxySheet.Save(sheetRoot, Path.Combine(sheetDir, "proxy-shield-win.png"));
                    break;
                // The tray flyout's shield: open | close | shot <name> | status (it stays open while a QA run has no focus to lose).
                case "proxy-flyout":
                    if (flyout is null) { result = "no flyout"; break; }
                    if (Arg(1) == "open")
                    {
                        flyout.OpenPinned(false);
                        if (!await Until(() => flyout.RootElement.XamlRoot is not null, 5000))
                            throw new InvalidOperationException("proxy-flyout XamlRoot did not initialize");
                        await Quiet.Settle(flyout.RootElement);
                    }
                    if (Arg(1) == "close") flyout.Hide();
                    if (Arg(1) == "shot")
                    {
                        var flyoutDir = Path.Combine(Path.GetDirectoryName(foldsFile) ?? "", "qa");
                        Directory.CreateDirectory(flyoutDir);
                        await SnapshotRenderer.SaveImage(flyout.RootElement, Path.Combine(flyoutDir, $"{Arg(2)}.png"), flyout.RootElement.ActualTheme != ElementTheme.Dark);
                    }
                    result = flyout.QaProxy();
                    break;
                // The SOCKS5 window: open | close | status | pane nord|custom | fill <user> <password> | enable | custom <host> <port> [<user> <password>]
                // | use-custom | replace on|off | guide on|off | copied <text> (as a new text on the clipboard: QA never reads the real one) |
                // remove | faster | hover on|off.
                case "proxy-window":
                    if (Arg(1) == "open") { var prev = ProxyWindow.QaLast; Proxy.OpenWindow(); await Until(() => ProxyWindow.QaLast != prev && (ProxyWindow.Open?.QaShown == true || ProxyWindow.QaLast?.QaDone == true)); await Quiet.Settle(LibraryWindow.Content); }
                    // A window that failed to open or was closed: what it does with a new copy (nothing).
                    else if (Arg(1) == "last") { ProxyWindow.QaLast?.QaCopied(string.Join(' ', w.Skip(2))); result = ProxyWindow.QaLast?.QaDescribe() ?? "no window yet"; break; }
                    else if (ProxyWindow.Open is not ProxyWindow pw) { result = "not open"; break; }
                    else switch (Arg(1))
                    {
                        case "close": pw.QaClose(); await Until(() => pw.QaDone); break;
                        case "pane": pw.QaPane(Arg(2) == "custom"); break;
                        case "fill": pw.QaFill(Arg(2), Arg(3)); break;
                        case "enable": await pw.EnableNordVpn(); break;
                        case "custom": pw.QaFillCustom(Arg(2), Arg(3), Arg(4), Arg(5)); break;
                        case "use-custom": await pw.UseCustom(); break;
                        case "replace": pw.QaReplace(Arg(2) == "on"); break;
                        case "guide": pw.QaGuide(Arg(2) == "on"); break;
                        case "copied": pw.QaCopied(string.Join(' ', w.Skip(2))); break;
                        case "remove": await pw.RemoveKey(); break;
                        case "faster": await pw.FindFaster(); break;
                        case "hover": pw.QaHover(Arg(2) == "on"); break;
                    }
                    await Quiet.Settle(LibraryWindow.Content);
                    Proxy.Poll();
                    result = ProxyWindow.Open?.QaDescribe() ?? "closed";
                    break;
                // The Country list, as the window's button opens it: open | key <letter or Enter or Down> | choose <index> | shot <name> | status.
                case "proxy-countries":
                    if (Arg(1) == "open" && ProxyWindow.Open?.QaOpenCountries() is Flyout countries) { await Until(() => countries.IsOpen); await Quiet.Settle(LibraryWindow.Content); }
                    if (Proxy.QaCountries is not (ListView cl, var ckey, var cchoose)) { result = "no list"; break; }
                    if (Arg(1) == "key" && Enum.TryParse<Windows.System.VirtualKey>(Arg(2), out var ck)) ckey(ck);
                    if (Arg(1) == "choose") cchoose(int.Parse(Arg(2)));
                    if (Arg(1) == "shot")
                    {
                        var listDir = Path.Combine(Path.GetDirectoryName(foldsFile) ?? "", "qa");
                        Directory.CreateDirectory(listDir);
                        await SnapshotRenderer.SaveImage(cl, Path.Combine(listDir, $"{Arg(2)}.png"), RequestedTheme == ApplicationTheme.Light);
                    }
                    await Quiet.Settle(LibraryWindow.Content);
                    result = $"list height {cl.ActualHeight} rows {cl.Items.Count} row height {(cl.ContainerFromIndex(cl.SelectedIndex < 0 ? 0 : cl.SelectedIndex) as FrameworkElement)?.ActualHeight}, selected {cl.SelectedIndex}, country \"{Proxy.Model.Country}\", open {Proxy.QaCountries is not null}";
                    break;
                // The navigation-pane entry, under the test seam only (a QA run's core gives none, and Explorer never sees those keys):
                // nav-pane <clsid> <marker> on|off <name> <target>.
                case "nav-pane":
                    if (Environment.GetEnvironmentVariable("SEEDWELL_INSTALL_TEST") != "1") { result = "refused: only under SEEDWELL_INSTALL_TEST=1"; break; }
                    NavPaneEntry.Apply(new SyncNavPane(Arg(1), Arg(4), string.Join(' ', w.Skip(5)), Arg(2), Arg(3) == "on"), Environment.ProcessPath ?? "");
                    result = NavPaneEntry.QaDescribe(Arg(1));
                    break;
                // Other devices can't reach this PC: reach (the core's model and the banner) | reach-recheck (as the button does after
                // netsh) | reach-allow no|ran (the button with UAC's answer given: the real command never runs in QA).
                case "reach" or "reach-recheck" or "reach-allow":
                    if (pane.Model?.Page != LibraryPage.FolderSync) { Library.SelectPlace(new LibraryPlace.FolderSync()); pane.Refresh(); }
                    if (pane.SyncPage is not FolderSyncPage rp) { result = "no page"; break; }
                    if (verb == "reach-recheck") await Task.Run(() => Reach.Recheck());
                    if (verb == "reach-allow") await rp.QaAllow(Arg(1) == "no");
                    rp.PollReach();
                    await Quiet.Settle(LibraryWindow.Content);
                    var rm = Reach.Model();
                    var ra = rm.Notice?.Action;
                    result = $"notice {(rm.Notice is null ? "none" : $"\"{rm.Notice.Title}\" body \"{rm.Notice.Body}\"")}, action {(ra is null ? "none" : $"\"{ra.Title}\" program \"{ra.Program}\" arguments {ra.Arguments}")}, refresh {rm.RefreshMs}, {rp.QaReachDrawn()}";
                    break;
                // Settings › Devices' calls, between two temp states: link (a temp state's, so it may be printed) | join <link> |
                // confirm (the first asking) | status.
                case "pair":
                    switch (Arg(1))
                    {
                        case "link": result = $"link {(Core.DevicesCurrentLink() ?? await Core.DevicesPairLink()).Link} ;"; break;
                        case "join": await Core.DevicesJoin(Arg(2)); break;
                        case "confirm":
                            if (Core.DevicesView().Requests.FirstOrDefault() is PairRequestRow asking) await Core.DevicesConfirm(asking.Id);
                            else result = "nobody asking; ";
                            break;
                    }
                    var pairing = Core.DevicesView();
                    result += $"devices {pairing.Kind}, rows {pairing.Rows.Length}, requests {pairing.Requests.Length}, joining \"{pairing.JoiningLine}\", problem \"{pairing.JoiningProblem}\"";
                    break;
                case "search": Library.SetSearch(string.Join(' ', w.Skip(1))); break;
                case "taskbar-created": TaskbarCreated(); result = $"tray {(tray is not null || quietTray ? "created" : "none")}"; break;
                case "update-check": Updater.Check(false); break;
                case "update-install": Updater.Install(); break;
                case "update-status": result = $"status \"{Updater.Updates.Model(Now()).Status}\", on offer {Updater.Updates.AvailableVersion() ?? "none"}, version {Updater.Updates.CurrentVersion()}"; break;
                case "shot":
                    if (Arg(2) == "dialog" && LibraryWindow.Content?.XamlRoot is null)
                        throw new InvalidOperationException("no XamlRoot for dialog shot");
                    pane.Refresh();
                    await Quiet.Settle(LibraryWindow.Content);
                    var file = Path.Combine(Path.GetDirectoryName(foldsFile) ?? "", "qa", $"{Arg(1)}.png");
                    // The whole window's content (the Get Info card and the title-bar question are part of it), or with
                    // "rendezvous" the Settings page's Cloudflare section alone (it lies below the window's fold).
                    // With "dialog" the open dialog (it lives in the popup layer, not under the window's content).
                    // (The biggest open popup that is no tooltip: a popup can be open and empty, and a tooltip the pointer or the
                    // keyboard's focus opens over the dialog has a size and draws as nothing.)
                    UIElement ShotOf()
                    {
                        var dialogPopup = Arg(2) == "dialog" && LibraryWindow.Content.XamlRoot is XamlRoot xr
                            ? Microsoft.UI.Xaml.Media.VisualTreeHelper.GetOpenPopupsForXamlRoot(xr).Where(p => p.IsOpen).Select(p => p.Child).OfType<FrameworkElement>().Where(c => c is not ToolTip && c.ActualWidth > 0 && c.ActualHeight > 0).OrderByDescending(c => c.ActualWidth * c.ActualHeight).FirstOrDefault()
                            : null;
                        // With "starting" the starting notifier (a window of its own).
                        return dialogPopup ?? (Arg(2) == "starting" && StartingNotifier?.RootElement is UIElement notifier ? notifier
                            : Arg(2) == "rendezvous" && pane.SettingsPageShown?.Rendezvous.Root is UIElement section ? section : LibraryWindow.Content);
                    }
                    var shown = ShotOf();
                    // Below the fold nothing draws it: in view first.
                    if (Arg(2) == "rendezvous" && shown is FrameworkElement below && shown != LibraryWindow.Content)
                    {
                        below.StartBringIntoView();
                        await Quiet.Settle(LibraryWindow.Content);
                    }
                    // A shot asked for is a picture, or says why not. Drawn again after the next frame, and said: not hidden.
                    var why = await SnapshotRenderer.SaveImage(shown, file, RequestedTheme == ApplicationTheme.Light);
                    var again = 0;
                    while (why is not null && again < 3)
                    {
                        again++;
                        await Quiet.Settle(LibraryWindow.Content);
                        why = await SnapshotRenderer.SaveImage(ShotOf(), file, RequestedTheme == ApplicationTheme.Light);
                    }
                    if (why is not null) throw new InvalidOperationException($"{Arg(1)}: no picture: {why}");
                    result = again == 0 ? file : $"{file}, drawn only at try {again + 1}";
                    break;
                default: result = "unknown"; break;
            }
        }
        catch (Exception e)
        {
            result = $"failed: {e.GetType().Name}: {e.Message}";
        }
        pane.Refresh();
        var m = pane.Model;
        var line = AppLog.WriteLine($"qa {QaSaid(w)}: {result}; place {m?.Place}, selection [{string.Join(", ", m?.Selection ?? [])}], removal {(m?.Removal is PendingRemoval pr ? $"{pr.RowId ?? "(title bar)"}: {pr.Question.Message}" : "none")}");
        return (result, line);
    }

    /// <summary>Quit, asked from another thread (a second launch with --quit).</summary>
    internal void QuitFromAnyThread() => ui.TryEnqueue(() =>
    {
        // Before the core is there, Quit waits for it (a core being made must be shut down cleanly), unless the start
        // only waits for a previous run: then the next retry ends the app.
        if (!started) quitBeforeCore = true;
        if (Ready(Quit)) Quit();
    });

    /// <summary>A command for the tray icon's left click.</summary>
    sealed class Command(Action run) : System.Windows.Input.ICommand
    {
        public event EventHandler? CanExecuteChanged { add { } remove { } }
        public bool CanExecute(object? parameter) => true;
        public void Execute(object? parameter) => run();
    }
}
