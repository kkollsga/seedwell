using Microsoft.UI.Text;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media;
using uniffi.seedwell_ffi;

namespace Seedwell;

/// <summary>
/// Choose what to download (SPEC 7A.6; the Mac's ChooserView), over the library window, drawn from the core's
/// <c>ChooserPage</c>: the header, the category card with its Change menu, the rule card, the notice, the quick picks,
/// the list (groups with tri-state boxes, folds, "In library" badges, sizes), the totals and Cancel and Start. Nothing
/// downloads before Start. Every tick goes to the shared chooser (<see cref="ChoiceStore"/>), so the notifier and the
/// list under a held row show the same ticks; the dialog closes when the torrent is resolved anywhere.
/// </summary>
sealed class ChooserDialog
{
    /// <summary>The one open (one at a time), for QA.</summary>
    internal static ChooserDialog? Open { get; private set; }

    readonly App app;
    readonly string id;
    readonly ContentDialog dialog;
    readonly ContentControl body = new() { HorizontalContentAlignment = HorizontalAlignment.Stretch };

    internal string TorrentId => id;

    /// <summary>Its popup has opened and laid out (QA).</summary>
    internal bool QaShown { get; private set; }

    ChooserDialog(App app, string id, XamlRoot root)
    {
        this.app = app;
        this.id = id;
        dialog = new ContentDialog { XamlRoot = root, Content = body };
        dialog.Opened += (_, _) => QaShown = true;
        // The page is 640 wide (the Mac's); the dialog's own limit is narrower.
        dialog.Resources["ContentDialogMaxWidth"] = 720.0;
        dialog.Resources["ContentDialogMaxHeight"] = 900.0;
        app.Choices.Changed += Redraw;
        app.Choices.Resolved += Closed;
        dialog.Closed += (_, _) =>
        {
            app.Choices.Changed -= Redraw;
            app.Choices.Resolved -= Closed;
            if (app.Choices.Loaded(id) is Chooser c && !c.Awaiting()) app.Choices.Drop(id);
            if (Open == this) Open = null;
            AppLog.Write($"chooser closed: {Short(id)}");
        };
        // Escape closes the dialog as Cancel would (the core's Cancel is its button, with the question it may ask).
        dialog.Closing += (_, e) =>
        {
            if (e.Result == ContentDialogResult.None && !closing) e.Cancel = !Dismiss();
        };
    }

    bool closing;

    /// <summary>
    /// Opens the chooser of <paramref name="id"/> (a held torrent's, or a running one's Choose… with
    /// <paramref name="reopen"/>), loaded off the UI thread when no surface has it yet.
    /// </summary>
    internal static async void Show(App app, string id, bool reopen = false)
    {
        if (Open?.id == id) return;
        Open?.Close();
        // A torrent that does not wait for a choice (a running one's Choose…) opens on what it downloads now.
        var awaiting = app.TakeSnapshot().Downloading.Any(r => r.Id == id && r.AwaitingChoice);
        // Whether Cancel would move a .torrent file (looked at off the UI thread), then the chooser itself.
        try { await Task.Run(() => app.Choices.Choices.HasSourceFile(id)); } catch { }
        if (await app.Choices.Load(id, reopen || !awaiting) is null)
        {
            // Nothing to choose (the core cannot say): the window on the torrent instead.
            AppLog.Write($"chooser of {Short(id)}: nothing to choose");
            app.ShowTransfer(id);
            return;
        }
        if (await AddFolderDialog.Root(app) is not XamlRoot root) return;
        var d = new ChooserDialog(app, id, root);
        Open = d;
        d.Redraw();
        AppLog.Write($"chooser shown: {Short(id)}");
        if (Quiet.On)
        {
            // A QA run: shown in the window's popup layer as a click shows it, never waited on.
            _ = d.dialog.ShowAsync();
            return;
        }
        try { await d.dialog.ShowAsync(); }
        catch (Exception e) { AppLog.Write($"chooser not shown: {e.Message}"); }
    }

    /// <summary>The page drawn again (any surface changed the chooser).</summary>
    void Redraw()
    {
        if (app.Choices.Page(id) is not ChooserPage page)
        {
            Close();
            return;
        }
        FocusKeeper.Redraw(body, dialog.XamlRoot, () => body.Content = Page(page));
    }

    void Closed(string resolved)
    {
        if (resolved == id) Close();
    }

    internal string QaFocused => FocusKeeper.Describe(body, dialog.XamlRoot);
    internal Task<string> QaWalk() => FocusKeeper.QaWalk(body, dialog.XamlRoot, Redraw);
    internal bool QaFocusFirstButton() => FocusKeeper.QaFocusFirstButton(body);

    /// <summary>QA: text typed into the window's filter field.</summary>
    internal void QaFilter(string text)
    {
        if (!ChooserList.QaType("window", id, text)) AppLog.Write("chooser: no filter field");
    }

    /// <summary>QA: Escape in the window's filter field (a held torrent's Cancel when there is nothing to clear: not pressed here).</summary>
    internal bool QaFilterEscape() => ChooserList.QaEscape(id, app.Choices);

    internal void Close()
    {
        closing = true;
        dialog.Hide();
    }

    /// <summary>
    /// Pause: decide later. The window closes and the notifier's block is put away; the torrent waits, held, in
    /// Downloads and the menu.
    /// </summary>
    internal void Pause()
    {
        Close();
        app.StartingNotifier?.Pause(id);
    }

    /// <summary>Escape: a running torrent's chooser closes without a change; a held one's stays (Cancel removes the torrent).</summary>
    bool Dismiss()
    {
        if (app.Choices.Page(id) is { Awaiting: true }) return false;
        closing = true;
        return true;
    }

    static Brush Res(string key) => Theme.Res(key);

    UIElement Page(ChooserPage page)
    {
        var s = new StackPanel { Width = 640, Spacing = 0 };
        // The header.
        s.Children.Add(new TextBlock { Text = page.Origin.ToUpperInvariant(), FontSize = Theme.Caption, FontWeight = FontWeights.SemiBold, CharacterSpacing = 40, Foreground = Res("TextFillColorSecondaryBrush") });
        s.Children.Add(new TextBlock { Text = page.Name, FontSize = Theme.Title, FontWeight = FontWeights.SemiBold, TextWrapping = TextWrapping.Wrap, MaxLines = 2, Margin = new Thickness(0, 2, 0, 0) });
        s.Children.Add(new TextBlock { Text = page.Summary, FontSize = Theme.Body, Foreground = Res("TextFillColorSecondaryBrush"), Margin = new Thickness(0, 2, 0, 0) });
        s.Children.Add(CategoryCard(page));
        if (page.RuleLines.Length > 0) s.Children.Add(RuleCard(page));
        if (page.Notice is string notice)
        {
            var line = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8, Margin = new Thickness(0, 12, 0, 0) };
            line.Children.Add(new FontIcon { Glyph = page.Unsure ? "" : "", FontSize = 14, Foreground = Res(page.Unsure ? "SystemFillColorCautionBrush" : "SystemFillColorSuccessBrush"), VerticalAlignment = VerticalAlignment.Top });
            line.Children.Add(new TextBlock { Text = notice, FontSize = Theme.Body, TextWrapping = TextWrapping.Wrap, MaxWidth = 600 });
            s.Children.Add(line);
        }
        if (page.Picks.Length > 0) s.Children.Add(Picks(page));
        s.Children.Add(List(page));
        s.Children.Add(Footer(page));
        return s;
    }

    /// <summary>The category: its label and confidence, tinted (the warning colour when the core is unsure), and Change ▸.</summary>
    UIElement CategoryCard(ChooserPage page)
    {
        var tint = page.Unsure ? Theme.Color("SystemFillColorCautionBrush") : Theme.Accent;
        var g = new Grid { ColumnSpacing = 12, Padding = new Thickness(10), Margin = new Thickness(0, 14, 0, 0), CornerRadius = new CornerRadius(12), Background = Theme.Brush(tint, 0.14), BorderBrush = Theme.Brush(tint, 0.35), BorderThickness = new Thickness(page.Unsure ? 1 : 0.5) };
        g.ColumnDefinitions.Add(new ColumnDefinition());
        g.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
        var text = new StackPanel { Spacing = 2, VerticalAlignment = VerticalAlignment.Center };
        text.Children.Add(new TextBlock { Text = page.CategoryTitle, FontSize = Theme.Heading, FontWeight = FontWeights.SemiBold, TextTrimming = TextTrimming.CharacterEllipsis });
        text.Children.Add(new TextBlock { Text = page.CategoryDetail, FontSize = Theme.Secondary, Foreground = Res("TextFillColorSecondaryBrush") });
        g.Children.Add(text);
        var change = Choosing.CategoryMenu(page.ChangeTitle, page.ChangeHelp, page.Categories, c => app.Choices.ChangeCategory(id, c), pill: false);
        change.VerticalAlignment = VerticalAlignment.Center;
        Grid.SetColumn(change, 1);
        g.Children.Add(change);
        return g;
    }

    /// <summary>Which rule applies, where the files go, what happens after.</summary>
    static UIElement RuleCard(ChooserPage page)
    {
        var s = new StackPanel { Spacing = 3, Padding = new Thickness(14, 10, 14, 10), Margin = new Thickness(0, 8, 0, 0), CornerRadius = new CornerRadius(12), Background = Theme.Faint(0.05), BorderBrush = Theme.Faint(0.08), BorderThickness = new Thickness(0.5) };
        foreach (var line in page.RuleLines)
        {
            var t = new TextBlock { FontSize = Theme.Body, TextTrimming = TextTrimming.CharacterEllipsis, TextWrapping = line.Emphasized ? TextWrapping.Wrap : TextWrapping.NoWrap };
            t.Inlines.Add(new Microsoft.UI.Xaml.Documents.Run { Text = line.Label, Foreground = Res("TextFillColorSecondaryBrush") });
            var value = new Microsoft.UI.Xaml.Documents.Run { Text = line.Value };
            if (line.Emphasized) value.FontWeight = FontWeights.SemiBold;
            t.Inlines.Add(value);
            s.Children.Add(t);
        }
        return s;
    }

    /// <summary>The quick picks as a segmented control: the chosen one filled.</summary>
    UIElement Picks(ChooserPage page)
    {
        var row = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 2, Padding = new Thickness(2), Margin = new Thickness(0, 12, 0, 0), CornerRadius = new CornerRadius(9), Background = Theme.Faint(0.06), HorizontalAlignment = HorizontalAlignment.Left };
        foreach (var p in page.Picks)
        {
            var b = new Button
            {
                Content = new TextBlock { Text = p.Title, FontSize = Theme.Body, Foreground = Res(p.Selected ? "TextFillColorPrimaryBrush" : "TextFillColorSecondaryBrush") },
                Padding = new Thickness(12, 5, 12, 5),
                CornerRadius = new CornerRadius(7),
                BorderThickness = new Thickness(0),
                Background = p.Selected ? Theme.Faint(0.16) : new SolidColorBrush(Microsoft.UI.Colors.Transparent),
            };
            ToolTipService.SetToolTip(b, p.Help);
            var pick = p.Pick;
            b.Click += (_, _) => app.Choices.Edit(id, c => c.ApplyPick(pick));
            row.Children.Add(b);
        }
        return row;
    }

    /// <summary>The filter field (a list of more than 20 files), the Select all / availability header, then the rows as a lazy list, a thin line above each group, scrolling past 12 rows.</summary>
    UIElement List(ChooserPage page)
    {
        var s = new StackPanel { Spacing = 8, Margin = new Thickness(0, 10, 0, 0) };
        if (page.Filter is FileFilterField filter)
        {
            s.Children.Add(ChooserList.Filter("window", id, filter, app.Choices));
        }
        s.Children.Add(ListHeader(page));
        s.Children.Add(new Border
        {
            CornerRadius = new CornerRadius(Theme.CodeRadius),
            BorderBrush = Theme.Faint(0.10),
            BorderThickness = new Thickness(1),
            Child = ChooserList.Rows("window", id, page, app.Choices, 12 * Choosing.RowHeight, dividers: true),
        });
        return s;
    }

    UIElement ListHeader(ChooserPage page)
    {
        var g = new Grid { ColumnSpacing = 10, Margin = new Thickness(4, 0, 2, 0) };
        g.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
        g.ColumnDefinitions.Add(new ColumnDefinition());
        g.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
        var all = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 6, VerticalAlignment = VerticalAlignment.Center };
        all.Children.Add(Choosing.Box(page.All.Check, page.All.CheckHelp, page.All.CheckValue, page.All.Title, () => app.Choices.Edit(id, c => c.ToggleAll())));
        var allTitle = new TextBlock { Text = page.All.Title, FontSize = Theme.Secondary, VerticalAlignment = VerticalAlignment.Center };
        allTitle.Tapped += (_, _) => app.Choices.Edit(id, c => c.ToggleAll());
        all.Children.Add(allTitle);
        ToolTipService.SetToolTip(all, page.All.Help);
        g.Children.Add(all);
        if (page.AvailabilityNote is string availNote)
        {
            var note = new TextBlock
            {
                Text = availNote,
                FontSize = Theme.Caption,
                Foreground = Res("TextFillColorSecondaryBrush"),
                HorizontalAlignment = HorizontalAlignment.Right,
                VerticalAlignment = VerticalAlignment.Center,
                TextTrimming = TextTrimming.CharacterEllipsis,
                MaxLines = 1,
            };
            Grid.SetColumn(note, 1);
            g.Children.Add(note);
        }
        var right = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8, VerticalAlignment = VerticalAlignment.Center };
        if (page.AvailableOnly is FileListButton availOnly)
        {
            var link = new HyperlinkButton { Content = availOnly.Title, IsEnabled = availOnly.Enabled, FontSize = Theme.Caption, Padding = new Thickness(4, 2, 4, 2), VerticalAlignment = VerticalAlignment.Center };
            ToolTipService.SetToolTip(link, availOnly.Help);
            link.Click += (_, _) => app.Choices.Edit(id, c => c.ToggleAvailableOnly());
            right.Children.Add(link);
        }
        if (page.AvailabilityCheck is FileListButton availCheck)
        {
            var link = new HyperlinkButton { Content = availCheck.Title, IsEnabled = availCheck.Enabled, FontSize = Theme.Caption, Padding = new Thickness(4, 2, 4, 2), VerticalAlignment = VerticalAlignment.Center };
            ToolTipService.SetToolTip(link, availCheck.Help);
            link.Click += (_, _) => _ = app.Choices.CheckAvailability(id);
            right.Children.Add(link);
        }
        Grid.SetColumn(right, 2);
        g.Children.Add(right);
        return g;
    }

    /// <summary>The totals (the warning colour and "Not enough space" when it does not fit), then Cancel and Start.</summary>
    UIElement Footer(ChooserPage page)
    {
        var g = new Grid { Margin = new Thickness(0, 12, 0, 0), ColumnSpacing = 12 };
        g.ColumnDefinitions.Add(new ColumnDefinition());
        g.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
        var totals = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8, VerticalAlignment = VerticalAlignment.Top, Margin = new Thickness(0, 6, 0, 0) };
        var ink = page.NotEnoughSpace ? Res("SystemFillColorCautionBrush") : Res("TextFillColorSecondaryBrush");
        totals.Children.Add(new TextBlock { Text = page.TotalsLine, FontSize = Theme.Secondary, Foreground = ink, TextWrapping = TextWrapping.Wrap });
        if (page.NotEnoughSpace) totals.Children.Add(new TextBlock { Text = page.SpaceWarning, FontSize = Theme.Secondary, FontWeight = FontWeights.SemiBold, Foreground = ink });
        g.Children.Add(totals);
        var buttons = Choosing.HeldButtons(page.Buttons, keep =>
        {
            // A running torrent's Cancel closes without a change; a held one's removes the torrent.
            if (page.Awaiting) app.Choices.Cancel(id, keep); else Close();
        }, () => app.Choices.Confirm(id), Pause);
        Grid.SetColumn(buttons, 1);
        g.Children.Add(buttons);
        return g;
    }

    static string Short(string id) => id[..Math.Min(8, id.Length)];
}
