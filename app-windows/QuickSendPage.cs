using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Windows.ApplicationModel.DataTransfer;
using uniffi.seedwell_ffi;

namespace Seedwell;

internal sealed class QuickSendPage
{
    static QuickSendTexts? cachedTexts;
    internal static QuickSendTexts Texts => cachedTexts ??= SeedwellFfiMethods.QuickSendTexts();

    readonly App app;
    readonly StackPanel rows = new() { Spacing = 12 };
    QuickSendRow[]? previous;
    internal ScrollViewer Root { get; }

    internal QuickSendPage(App app)
    {
        this.app = app;
        var page = app.Core.QuickSendPage();
        var body = new StackPanel { Spacing = 16, Padding = new Thickness(24), MaxWidth = 880 };
        var actions = Line();
        var send = ButtonFor(page.SendButton, () => Send(app));
        ToolTipService.SetToolTip(send, Texts.SendHelp);
        var receive = ButtonFor(page.ReceiveButton, () => Receive(app));
        ToolTipService.SetToolTip(receive, Texts.ReceiveHelp);
        actions.Children.Add(send);
        actions.Children.Add(receive);
        body.Children.Add(actions);
        body.Children.Add(rows);
        Root = new ScrollViewer { Content = body, AllowDrop = true };
        Root.DragOver += (_, e) =>
        {
            if (e.DataView.Contains(StandardDataFormats.StorageItems) || e.DataView.Contains(StandardDataFormats.Text)
                || e.DataView.Contains(StandardDataFormats.WebLink)) e.AcceptedOperation = DataPackageOperation.Copy;
        };
        Root.Drop += async (_, e) =>
        {
            e.Handled = true;
            var deferral = e.GetDeferral();
            try
            {
                var data = e.DataView;
                string[] paths = [];
                string? text = null;
                if (data.Contains(StandardDataFormats.StorageItems))
                {
                    var items = await data.GetStorageItemsAsync();
                    paths = items.OfType<Windows.Storage.StorageFile>().Select(f => f.Path).ToArray();
                    if (paths.Length == 0 && items.Count > 0) paths = items.Select(i => i.Path).ToArray();
                }
                else if (data.Contains(StandardDataFormats.WebLink)) text = (await data.GetWebLinkAsync()).AbsoluteUri;
                else if (data.Contains(StandardDataFormats.Text)) text = await data.GetTextAsync();
                switch (SeedwellFfiMethods.QuickSendRouteDrop(paths, text))
                {
                    case QuickSendDropAction.SendFile sendFile: Send(app, sendFile.Path); break;
                    case QuickSendDropAction.ReceiveLink recv: Receive(app, recv.Link); break;
                    case QuickSendDropAction.Problem problem: app.Alert(new SyncAlert(problem.Message, "")); break;
                }
            }
            catch (Exception ex) { Error(app, ex); }
            finally { deferral.Complete(); }
        };
        Draw(page);
    }

    static TextBlock Label(string text) => new() { Text = text, TextWrapping = TextWrapping.Wrap };
    static StackPanel Line() => new() { Orientation = Orientation.Horizontal, Spacing = 8 };
    static Button ButtonFor(string text, Action action)
    {
        var button = new Button { Content = text };
        button.Click += (_, _) => action();
        return button;
    }
    static void Error(App app, Exception ex) => app.Alert(new SyncAlert(Texts.Title, CoreCalls.Message(ex)));
    static (Microsoft.UI.Xaml.Media.Brush Fill, Microsoft.UI.Xaml.Media.Brush Border, Microsoft.UI.Xaml.Media.Brush IconTint, Microsoft.UI.Xaml.Media.Brush SubtitleInk) ToneStyle(ChatQuickSendTone tone) => tone switch
    {
        ChatQuickSendTone.Accent => (Theme.Brush(Theme.Accent, 0.06), Theme.Brush(Theme.Accent, 0.26), Theme.Brush(Theme.Accent), Theme.Res("TextFillColorSecondaryBrush")),
        ChatQuickSendTone.Success => (Theme.Brush(Theme.Color("SystemFillColorSuccessBrush"), 0.06), Theme.Brush(Theme.Color("SystemFillColorSuccessBrush"), 0.28), Theme.Res("SystemFillColorSuccessBrush"), Theme.Res("TextFillColorSecondaryBrush")),
        ChatQuickSendTone.Danger => (Theme.Brush(Theme.Color("SystemFillColorCriticalBrush"), 0.06), Theme.Brush(Theme.Color("SystemFillColorCriticalBrush"), 0.30), Theme.Res("SystemFillColorCriticalBrush"), Theme.Res("SystemFillColorCriticalBrush")),
        _ => (Theme.Faint(0.045), Theme.Faint(0.12), Theme.Res("TextFillColorSecondaryBrush"), Theme.Res("TextFillColorSecondaryBrush")),
    };
    static StackPanel Panel(string header, string subtitle, double? progress, string? glyph = null, Microsoft.UI.Xaml.Media.Brush? fill = null, Microsoft.UI.Xaml.Media.Brush? border = null, Microsoft.UI.Xaml.Media.Brush? iconTint = null, Microsoft.UI.Xaml.Media.Brush? subtitleInk = null, bool mutedTitle = false)
    {
        var box = new StackPanel
        {
            Spacing = 6,
            Padding = new Thickness(14),
            CornerRadius = new CornerRadius(8),
            Background = fill ?? Theme.Faint(0.06),
            BorderThickness = new Thickness(1),
            BorderBrush = border ?? Theme.Faint(0.10),
        };
        var title = Label(header);
        title.FontWeight = Microsoft.UI.Text.FontWeights.SemiBold;
        if (mutedTitle) title.Foreground = Theme.Res("TextFillColorSecondaryBrush");
        if (glyph is not null)
        {
            var top = Line();
            top.Children.Add(new FontIcon { Glyph = glyph, FontSize = 18, VerticalAlignment = VerticalAlignment.Center, Foreground = iconTint ?? Theme.Res("TextFillColorSecondaryBrush") });
            top.Children.Add(title);
            box.Children.Add(top);
        }
        else
        {
            box.Children.Add(title);
        }
        var sub = Label(subtitle);
        sub.Foreground = subtitleInk ?? Theme.Res("TextFillColorSecondaryBrush");
        box.Children.Add(sub);
        if (progress is double value) box.Children.Add(new ProgressBar { Maximum = 1, Value = value });
        return box;
    }

    internal void Update() => Draw(app.Core.QuickSendPage());

    void Draw(QuickSendPageModel page)
    {
        if (previous != null && previous.SequenceEqual(page.Rows)) return;
        previous = page.Rows;
        rows.Children.Clear();
        if (page.Rows.Length == 0)
            rows.Children.Add(Panel(page.EmptyTitle, page.EmptySubtitle, null));
        foreach (var row in page.Rows)
        {
            var dirGlyph = row.Direction == QuickSendDirection.Sending ? "\uE74A" : "\uE74B";
            var danger = Theme.Res("SystemFillColorCriticalBrush");
            var box = Panel(
                row.HeaderLine,
                row.DetailLine,
                row.ShowProgress ? row.Progress : null,
                dirGlyph,
                iconTint: row.IsFailed ? danger : Theme.Brush(Theme.Accent),
                subtitleInk: row.IsFailed ? danger : Theme.Res("TextFillColorSecondaryBrush"));
            var actions = Line();
            if (row.Link is string link)
            {
                Button? copy = null;
                copy = ButtonFor(Texts.CopyLink, () =>
                {
                    Copy(app, link);
                    if (copy is not null)
                    {
                        copy.Content = Texts.Copied;
                        var t = copy.DispatcherQueue.CreateTimer();
                        t.Interval = TimeSpan.FromSeconds(2);
                        t.IsRepeating = false;
                        t.Tick += (_, _) => copy.Content = Texts.CopyLink;
                        t.Start();
                    }
                });
                ToolTipService.SetToolTip(copy, Texts.CopyLinkHelp);
                actions.Children.Add(copy);
            }
            if (row.CanReveal) actions.Children.Add(ButtonFor(Texts.ShowInFolder, () => Reveal(row.Path)));
            var cancel = ButtonFor(row.CancelLabel, () => Cancel(app, row.Id));
            ToolTipService.SetToolTip(cancel, row.CancelHelp);
            actions.Children.Add(cancel);
            box.Children.Add(actions);
            rows.Children.Add(box);
        }
    }

    static void Reveal(string path)
    {
        if (!Quiet.On) Shell.Start(new System.Diagnostics.ProcessStartInfo("explorer.exe", $"/select,\"{path}\"") { UseShellExecute = true });
    }

    static async void Cancel(App app, string id, Action? onChanged = null)
    {
        try
        {
            await app.Core.QuickSendCancel(id);
            app.LibraryWindowIfCreated?.Pane.Refresh();
            onChanged?.Invoke();
        }
        catch (Exception ex) { Error(app, ex); }
    }

    static void Copy(App app, string link)
    {
        if (Quiet.On) return;
        try
        {
            var package = new DataPackage();
            package.SetText(link);
            Clipboard.SetContent(package);
        }
        catch (Exception ex) { Error(app, ex); }
    }

    static ContentDialog Dialog(App app, string title, string primary, StackPanel body) => new()
    {
        XamlRoot = app.LibraryWindow.Content.XamlRoot,
        Title = title,
        Content = body,
        PrimaryButtonText = primary,
        CloseButtonText = Texts.Cancel,
        DefaultButton = ContentDialogButton.Primary,
    };

    internal static async void Send(App app, string? path = null, Action<string>? insert = null)
    {
        if (Quiet.On) return;
        try
        {
            var t = Texts;
            var body = new StackPanel { Spacing = 12, MinWidth = 420 };
            var pathBox = new TextBox { PlaceholderText = t.SendPlaceholder, Text = path ?? "", HorizontalAlignment = HorizontalAlignment.Stretch };
            var pickRow = new Grid { ColumnSpacing = 8 };
            pickRow.ColumnDefinitions.Add(new ColumnDefinition());
            pickRow.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
            pickRow.Children.Add(pathBox);
            var choose = ButtonFor(t.ChooseButton, async () =>
            {
                try
                {
                    var picker = new Windows.Storage.Pickers.FileOpenPicker { CommitButtonText = t.SelectPrompt };
                    picker.FileTypeFilter.Add("*");
                    WinRT.Interop.InitializeWithWindow.Initialize(picker, WinRT.Interop.WindowNative.GetWindowHandle(app.LibraryWindow));
                    if ((await picker.PickSingleFileAsync())?.Path is string picked) pathBox.Text = picked;
                }
                catch (Exception ex) { Error(app, ex); }
            });
            Grid.SetColumn(choose, 1);
            pickRow.Children.Add(choose);
            body.Children.Add(pickRow);
            var copy = new CheckBox { Content = t.TempCopyLabel };
            var copyHelp = Label(t.TempCopyHelp);
            copyHelp.FontSize = Theme.Caption;
            copyHelp.Foreground = Theme.Res("TextFillColorSecondaryBrush");
            var options = t.ExpiryOptions;
            var defaultIndex = Array.FindIndex(options, o => o.Seconds == t.DefaultExpirySecs);
            var expiry = new ComboBox
            {
                Header = t.ExpiresLabel,
                ItemsSource = options.Select(o => o.Label).ToArray(),
                SelectedIndex = defaultIndex >= 0 ? defaultIndex : 0,
            };
            body.Children.Add(copy);
            body.Children.Add(copyHelp);
            body.Children.Add(expiry);
            var dialog = Dialog(app, t.SendTitle, insert == null ? t.CreateLink : t.InsertLink, body);
            void RefreshCanCreate() => dialog.IsPrimaryButtonEnabled = SeedwellFfiMethods.QuickSendCanCreate(pathBox.Text, false);
            pathBox.TextChanged += (_, _) => RefreshCanCreate();
            RefreshCanCreate();
            if (await dialog.ShowAsync() != ContentDialogResult.Primary) return;
            var chosenPath = pathBox.Text.Trim();
            if (!SeedwellFfiMethods.QuickSendCanCreate(chosenPath, false)) return;
            var idx = expiry.SelectedIndex >= 0 && expiry.SelectedIndex < options.Length ? expiry.SelectedIndex : 0;
            var expiresSecs = options.Length > 0 ? options[idx].Seconds : t.DefaultExpirySecs;
            var result = await app.Core.QuickSendCreate(chosenPath, copy.IsChecked == true, expiresSecs);
            app.LibraryWindowIfCreated?.Pane.Refresh();
            if (result.Link is not string link) throw new InvalidOperationException(result.Error ?? result.StatusText);
            Copy(app, link);
            if (insert != null) { insert(link); return; }
            var ready = new StackPanel { Spacing = 10 };
            ready.Children.Add(Label(t.LinkReadyHint));
            var headerLabel = Label(result.HeaderLine);
            headerLabel.FontWeight = Microsoft.UI.Text.FontWeights.SemiBold;
            ready.Children.Add(headerLabel);
            ready.Children.Add(new TextBox { Text = link, IsReadOnly = true, TextWrapping = TextWrapping.Wrap });
            ready.Children.Add(Label(t.LinkCopied));
            var created = Dialog(app, t.LinkReadyTitle, t.CopyLink, ready);
            created.CloseButtonText = t.Done;
            if (await created.ShowAsync() == ContentDialogResult.Primary) Copy(app, link);
        }
        catch (Exception ex) { Error(app, ex); }
    }

    internal static async void Receive(App app, string? link = null, Action? onChanged = null)
    {
        if (Quiet.On) return;
        try
        {
            var t = Texts;
            if (link == null)
            {
                try
                {
                    var data = Clipboard.GetContent();
                    if (data.Contains(StandardDataFormats.Text))
                    {
                        var text = (await data.GetTextAsync()).Trim();
                        if (SeedwellFfiMethods.QuickSendLooksLikeLink(text)) link = text;
                    }
                }
                catch (Exception) { /* Clipboard may be busy. Manual paste still works. */ }
            }
            var defaultDir = app.Core.QuickSendDefaultDir();
            var body = new StackPanel { Spacing = 12, MinWidth = 420 };
            var input = new TextBox { Header = t.LinkLabel, PlaceholderText = t.LinkPlaceholder };
            var previewSummary = Label("");
            previewSummary.FontWeight = Microsoft.UI.Text.FontWeights.SemiBold;
            var previewMeta = Label("");
            previewMeta.FontSize = Theme.Caption;
            var previewBox = new StackPanel { Spacing = 2, Visibility = Visibility.Collapsed };
            previewBox.Children.Add(previewSummary);
            previewBox.Children.Add(previewMeta);
            var directory = new TextBox { Header = t.DownloadToLabel, Text = defaultDir };
            var folderActions = Line();
            folderActions.Children.Add(ButtonFor(t.ChooseFolderButton, async () =>
            {
                try { if (await app.PickFolder() is string folder) directory.Text = folder; }
                catch (Exception ex)
                {
                    previewSummary.Visibility = Visibility.Collapsed;
                    previewMeta.Text = CoreCalls.Message(ex);
                    previewMeta.Foreground = Theme.Res("SystemFillColorCriticalBrush");
                    previewMeta.Visibility = Visibility.Visible;
                    previewBox.Visibility = Visibility.Visible;
                }
            }));
            var resetDefault = ButtonFor(t.DefaultFolderButton, () => directory.Text = defaultDir);
            ToolTipService.SetToolTip(resetDefault, t.DefaultFolderHelp);
            folderActions.Children.Add(resetDefault);
            var dialog = Dialog(app, t.ReceiveTitle, t.DownloadButton, body);
            body.Children.Add(input);
            body.Children.Add(previewBox);
            body.Children.Add(directory);
            body.Children.Add(folderActions);
            void Inspect()
            {
                try
                {
                    var state = app.Core.QuickSendReceiveState(input.Text, directory.Text, false);
                    previewSummary.Text = state.SummaryLine;
                    previewSummary.Visibility = state.SummaryLine.Length > 0 ? Visibility.Visible : Visibility.Collapsed;
                    previewMeta.Text = state.MetaLine;
                    previewMeta.Foreground = state.Preview.Problem is not null
                        ? Theme.Res("SystemFillColorCriticalBrush")
                        : Theme.Res("TextFillColorSecondaryBrush");
                    previewMeta.Visibility = state.MetaLine.Length > 0 ? Visibility.Visible : Visibility.Collapsed;
                    previewBox.Visibility = state.SummaryLine.Length > 0 || state.MetaLine.Length > 0 ? Visibility.Visible : Visibility.Collapsed;
                    dialog.IsPrimaryButtonEnabled = state.CanDownload;
                    dialog.PrimaryButtonText = state.ButtonLabel;
                    resetDefault.Visibility = state.ShowDefaultButton ? Visibility.Visible : Visibility.Collapsed;
                }
                catch (Exception ex)
                {
                    dialog.IsPrimaryButtonEnabled = false;
                    previewSummary.Visibility = Visibility.Collapsed;
                    previewMeta.Text = CoreCalls.Message(ex);
                    previewMeta.Foreground = Theme.Res("SystemFillColorCriticalBrush");
                    previewMeta.Visibility = Visibility.Visible;
                    previewBox.Visibility = Visibility.Visible;
                }
            }
            input.TextChanged += (_, _) => Inspect();
            directory.TextChanged += (_, _) => Inspect();
            input.Text = link ?? "";
            Inspect();
            if (await dialog.ShowAsync() == ContentDialogResult.Primary)
            {
                await app.Core.QuickSendReceive(input.Text.Trim(), directory.Text.Trim());
                app.LibraryWindowIfCreated?.Pane.Refresh();
                onChanged?.Invoke();
            }
        }
        catch (Exception ex) { Error(app, ex); }
    }

    internal static FrameworkElement Card(App app, ChatAttachments attachments, ChatQuickSendCard card, Action? onChanged = null)
    {
        var t = Texts;
        var (fill, border, iconTint, subtitleInk) = ToneStyle(card.Tone);
        var box = Panel(
            card.FileName,
            card.Subtitle,
            card.Progress,
            ChatAttachments.FileGlyph(card.Icon),
            fill,
            border,
            iconTint,
            subtitleInk,
            mutedTitle: card.State == ChatQuickSendState.Unavailable);
        box.MaxWidth = 420;
        ToolTipService.SetToolTip(box, card.HelpText);
        Microsoft.UI.Xaml.Automation.AutomationProperties.SetName(box, card.AccessibilityLabel);
        async void OpenLocal(string path)
        {
            try
            {
                var open = await Task.Run(() => app.Core.QuickSendOpen(path));
                if (open.Confirm is ChatFileConfirm ask && !await attachments.Confirm(ask)) return;
                if (!Quiet.On) Shell.Start(new System.Diagnostics.ProcessStartInfo(open.Path) { UseShellExecute = true });
            }
            catch (Exception ex) { Error(app, ex); onChanged?.Invoke(); }
        }
        void TriggerPrimary()
        {
            if (card.PrimaryAction == ChatQuickSendAction.Receive) Receive(app, card.Link, onChanged);
            else if (card.PrimaryAction == ChatQuickSendAction.Open && card.LocalPath is string p) OpenLocal(p);
        }
        var actions = Line();
        if (card.PrimaryAction == ChatQuickSendAction.Receive)
        {
            var dl = ButtonFor(card.ActionLabel, () => Receive(app, card.Link, onChanged));
            dl.Tapped += (_, e) => e.Handled = true;
            ToolTipService.SetToolTip(dl, t.DownloadCardHelp);
            actions.Children.Add(dl);
        }
        else if (card.PrimaryAction == ChatQuickSendAction.Open && card.LocalPath is string path)
        {
            var openBtn = ButtonFor(card.ActionLabel, () => OpenLocal(path));
            openBtn.Tapped += (_, e) => e.Handled = true;
            actions.Children.Add(openBtn);
        }
        if (card.CanReveal && card.LocalPath is string revealPath)
        {
            var revealBtn = ButtonFor(t.ShowInFolder, () => Reveal(revealPath));
            revealBtn.Tapped += (_, e) => e.Handled = true;
            actions.Children.Add(revealBtn);
        }
        if (card.CanCancel)
        {
            var cancelBtn = ButtonFor(card.ActionLabel, () => Cancel(app, card.Id, onChanged));
            cancelBtn.Tapped += (_, e) => e.Handled = true;
            actions.Children.Add(cancelBtn);
        }
        if (actions.Children.Count > 0) box.Children.Add(actions);
        if (card.PrimaryAction != ChatQuickSendAction.None) box.Tapped += (_, _) => TriggerPrimary();
        return box;
    }
}
