using System.Collections;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Media;
using uniffi.seedwell_ffi;

namespace Seedwell;

/// <summary>
/// A chooser's rows as a lazy list (<c>ChooserPage</c>: the list is a tree of the torrent's own folders and can hold
/// 200 000 files; "a host with a lazy list asks for the rows it draws, in fixed-height rows, reading them again when
/// revision moved"). It says the core's row count; a row is read from <c>Chooser.rows</c>, a window of
/// <see cref="Window"/> at a time, only when the list draws it. A change of the chooser is a new list.
/// </summary>
sealed class ChooserRows(Chooser chooser, int count) : IList
{
    internal const int Window = 64;
    readonly Dictionary<int, ChooserRow[]> windows = [];

    /// <summary>QA: how many rows were read from the core.</summary>
    internal int Read { get; private set; }

    internal ChooserRow? Row(int index)
    {
        if (index < 0 || index >= count) return null;
        var w = index / Window;
        if (!windows.TryGetValue(w, out var rows))
        {
            rows = chooser.Rows((uint)(w * Window), Window);
            windows[w] = rows;
            Read += rows.Length;
        }
        var i = index % Window;
        return i < rows.Length ? rows[i] : null;
    }

    public object? this[int index] { get => Row(index); set => throw new NotSupportedException(); }
    public int Count => count;
    public bool IsFixedSize => true;
    public bool IsReadOnly => true;
    public bool IsSynchronized => false;
    public object SyncRoot => this;
    public int Add(object? value) => throw new NotSupportedException();
    public void Clear() => throw new NotSupportedException();
    public bool Contains(object? value) => false;
    public int IndexOf(object? value) => -1;
    public void Insert(int index, object? value) => throw new NotSupportedException();
    public void Remove(object? value) => throw new NotSupportedException();
    public void RemoveAt(int index) => throw new NotSupportedException();
    public void CopyTo(Array array, int index)
    {
        for (int i = 0; i < count; i++) array.SetValue(Row(i), index + i);
    }
    public IEnumerator GetEnumerator()
    {
        for (int i = 0; i < count; i++) yield return Row(i);
    }
}

/// <summary>
/// Makes a row's element as the list draws it (a row the chooser no longer has: an empty one of the same height), in a
/// holder the list reuses. ItemsRepeater leaves a row it lets go of with its factory: a factory that dropped it kept
/// every row it ever drew a child of the repeater, arranged on each layout pass (tens of thousands after a scroll to the
/// end of 200 000 files). Here a holder let go of waits in the pool, still the repeater's child, and is the next row's:
/// the repeater holds about the rows it draws. One factory for a list's life (a new one would leave its pool behind).
/// </summary>
sealed class ChooserRowFactory(Func<ChooserRow, FrameworkElement> make) : IElementFactory
{
    // Holders let go of, still children of the one repeater this factory serves (WinUI's RecyclePool is not public here).
    readonly Stack<Border> pool = [];

    public UIElement GetElement(ElementFactoryGetArgs args)
    {
        var holder = pool.Count > 0 ? pool.Pop() : new Border();
        holder.Child = args.Data is ChooserRow r ? make(r) : new Grid { Height = Choosing.RowHeight };
        return holder;
    }

    public void RecycleElement(ElementFactoryRecycleArgs args)
    {
        if (args.Element is not Border holder) return;
        holder.Child = null;
        pool.Push(holder);
    }
}

/// <summary>
/// What the chooser surfaces draw of a chooser's list (the notifier's checklist, the list under a held row, the chooser
/// window): the filter field and the lazy list of rows with the keyboard cursor. Each surface keeps its own filter field
/// across redraws (a keystroke redraws the chooser everywhere), so typing keeps the caret.
/// </summary>
static class ChooserList
{
    // The checklist that had the keyboard when the core changed it (it is drawn again): its list takes it back.
    static string? refocus;

    // Each surface's filter field for each chooser, kept across redraws.
    static readonly Dictionary<(string Surface, string Id), TextBox> filters = [];
    // The holder each field was last drawn in: emptied before the field goes into the next one.
    static readonly Dictionary<(string Surface, string Id), Border> filterHolders = [];

    // QA: what each surface drew last.
    static readonly Dictionary<string, (string Id, ItemsRepeater Repeater, ChooserRows Rows)> drawn = [];

    /// <summary>
    /// The filter field of <paramref name="id"/> on <paramref name="surface"/>: each keystroke goes to the core
    /// (<c>set_filter</c>); Escape clears it (<c>filter_escape</c>; with nothing in it Escape is Cancel's, which the core
    /// gives its key back then); Return does nothing while it holds text (the buttons carry no keys meanwhile).
    /// </summary>
    internal static FrameworkElement Filter(string surface, string id, FileFilterField f, ChoiceStore store)
    {
        if (!filters.TryGetValue((surface, id), out var box))
        {
            box = new TextBox { PlaceholderText = f.Placeholder, Text = f.Text, Tag = f.Text, FontSize = Theme.Secondary, MinHeight = 0, Padding = new Thickness(8, 4, 8, 5) };
            Microsoft.UI.Xaml.Automation.AutomationProperties.SetName(box, f.Placeholder);
            var b = box;
            b.TextChanged += (_, _) =>
            {
                if (b.Tag as string == b.Text) return;
                b.Tag = b.Text;
                store.Edit(id, c => c.SetFilter(b.Text));
            };
            b.KeyDown += (_, e) =>
            {
                if (e.Key == Windows.System.VirtualKey.Escape && Escape(id, store))
                {
                    e.Handled = true;
                }
                else if (e.Key == Windows.System.VirtualKey.Enter && b.Text.Length > 0)
                {
                    e.Handled = true;
                }
            };
            filters[(surface, id)] = box;
        }
        // Another surface (or Escape) changed it: the core's text, without sending it back. Compared against Tag (what
        // this box last sent or took from the core), not Text: a periodic redraw (StartingWindow's 1 s tick) can land
        // between a keystroke changing Text and WinUI's queued TextChanged firing, and must not overwrite the unsent
        // keystroke with the core's older text.
        if (box.Tag as string != f.Text)
        {
            box.Tag = f.Text;
            box.Text = f.Text;
            box.SelectionStart = f.Text.Length;
        }
        else if (box.Text != f.Text)
        {
            // A keystroke landed before its TextChanged ran and this redraw detaches and reattaches the box: if WinUI
            // drops the queued TextChanged across reparenting, deliver the edit on the next turn (idempotent via Tag).
            var b = box;
            b.DispatcherQueue?.TryEnqueue(() =>
            {
                if (b.Tag as string == b.Text) return;
                b.Tag = b.Text;
                store.Edit(id, c => c.SetFilter(b.Text));
            });
        }
        // Out of where it was drawn before, then in a holder of its own. Finding the old parent from the box did not
        // always find it (a held row's list drawn again after its slot let it go): adding it then threw "already the
        // child of another element" (0x800F1000) and the held list was not drawn.
        if (filterHolders.TryGetValue((surface, id), out var was)) was.Child = null;
        (box.Parent as Panel)?.Children.Remove(box);
        var holder = new Border { Child = box };
        filterHolders[(surface, id)] = holder;
        return holder;
    }

    /// <summary>Escape in a filter field: the core clears it and says so (then every surface draws it empty), or Escape is Cancel's.</summary>
    static bool Escape(string id, ChoiceStore store)
    {
        if (store.Loaded(id)?.FilterEscape() != true) return false;
        store.OnChanged();
        return true;
    }

    /// <summary>QA: types into the filter field <paramref name="surface"/> drew (its TextChanged sends it, as a user's typing does).</summary>
    internal static bool QaType(string surface, string id, string text)
    {
        if (!filters.TryGetValue((surface, id), out var box)) return false;
        box.Text = text;
        return true;
    }

    /// <summary>
    /// QA, the guard against a filter field losing the keyboard as it redraws: the field <paramref name="surface"/> drew
    /// takes the focus, then each character goes in as a keystroke puts it (at the caret, the caret after it; its
    /// TextChanged sends it to the core). After the core has it and the surfaces redrew: who has the focus, and the caret.
    /// </summary>
    internal static async Task<string> QaKeys(string surface, string id, string text, ChoiceStore store, Action? tick = null)
    {
        if (!filters.TryGetValue((surface, id), out var box) || box.XamlRoot is null) return $"{surface}: no filter field";
        box.Focus(FocusState.Keyboard);
        box.Select(box.Text.Length, 0);
        var steps = new List<string>();
        foreach (var ch in text)
        {
            var at = box.SelectionStart;
            var want = box.Text.Insert(at, ch.ToString());
            box.Text = want;
            box.Select(at + 1, 0);
            // Guard (0.1.26 CI chooserlist): a periodic redraw landing between a keystroke and WinUI's queued
            // TextChanged must neither lose the character nor drop focus or caret.
            tick?.Invoke();
            for (var i = 0; i < 100 && store.Page(id)?.Filter?.Text != want; i++) await Task.Delay(20);
            // The redraws the change brought (each surface's Changed handler), done.
            await Task.Delay(150);
            var root = box.XamlRoot;
            var focus = root is not null && ReferenceEquals(FocusManager.GetFocusedElement(root), box);
            steps.Add($"{ch} focus {focus} caret {box.SelectionStart} text \"{box.Text}\"");
        }
        return $"{surface} keys: {string.Join("; ", steps)}";
    }

    /// <summary>QA: Escape in that field (what its key does).</summary>
    internal static bool QaEscape(string id, ChoiceStore store) => Escape(id, store);

    /// <summary>A chooser closed or resolved: its filter fields go.</summary>
    internal static void Forget(string id)
    {
        foreach (var key in filters.Keys.Where(k => k.Id == id).ToArray())
        {
            filters.Remove(key);
            filterHolders.Remove(key);
        }
    }

    /// <summary>
    /// The rows of <paramref name="page"/> as a lazy list, scrolling past <paramref name="maxHeight"/> (unbounded: the
    /// list grows and the scroller around it decides what is drawn). Space, Up and Down move the core's cursor while it
    /// has the keyboard, and the cursor's row is kept in view.
    /// </summary>
    internal static FrameworkElement Rows(string surface, string id, ChooserPage page, ChoiceStore store, double maxHeight, bool dividers)
    {
        if (store.Loaded(id) is not Chooser chooser) return new Grid();
        var repeater = new ItemsRepeater { Layout = new StackLayout() };
        var list = new ContentControl { IsTabStop = true, UseSystemFocusVisuals = false, HorizontalContentAlignment = HorizontalAlignment.Stretch };
        bool focused = false;
        string? first = null;
        // One factory for the list's life: its rows read whether the list has the keyboard when each is made.
        repeater.ItemTemplate = new ChooserRowFactory(r => Choosing.Row(id, r, store, focused, () => refocus = id, dividers && r.Level == 0 && r.Id != first));
        void Fill()
        {
            var rows = new ChooserRows(chooser, (int)page.RowCount);
            first = rows.Row(0)?.Id;
            repeater.ItemsSource = rows;
            drawn[surface] = (id, repeater, rows);
        }
        Fill();
        list.GotFocus += (_, _) => { if (!focused) { focused = true; Fill(); } };
        list.LostFocus += (_, _) =>
        {
            // (Focus moving to a box inside the list stays in it.)
            var now = FocusManager.GetFocusedElement(list.XamlRoot) as DependencyObject;
            if (focused && (now is null || !Within(now, list))) { focused = false; Fill(); }
        };
        // A key or a click redraws the list (the core changed it): the new one takes the keyboard back, its cursor in view.
        if (refocus == id)
        {
            refocus = null;
            list.Loaded += (_, _) =>
            {
                list.Focus(FocusState.Programmatic);
                if (page.CursorRow is uint cursor && cursor < page.RowCount) repeater.GetOrCreateElement((int)cursor).StartBringIntoView();
            };
        }
        list.KeyDown += (_, e) =>
        {
            if (e.Key is Windows.System.VirtualKey.Space or Windows.System.VirtualKey.Down or Windows.System.VirtualKey.Up) refocus = id;
            switch (e.Key)
            {
                case Windows.System.VirtualKey.Space: store.Edit(id, c => c.ToggleCursor()); e.Handled = true; break;
                case Windows.System.VirtualKey.Down: store.Edit(id, c => c.MoveCursor(1)); e.Handled = true; break;
                case Windows.System.VirtualKey.Up: store.Edit(id, c => c.MoveCursor(-1)); e.Handled = true; break;
            }
        };
        list.Content = new ScrollViewer { Content = repeater, MaxHeight = maxHeight, VerticalScrollBarVisibility = ScrollBarVisibility.Auto };
        var s = new StackPanel();
        s.Children.Add(list);
        // "No files match." while the filter shows nothing.
        if (page.Empty is string empty)
        {
            s.Children.Add(new TextBlock { Text = empty, FontSize = Theme.Secondary, Foreground = Theme.Res("TextFillColorSecondaryBrush"), HorizontalAlignment = HorizontalAlignment.Center, Margin = new Thickness(0, 10, 0, 10) });
        }
        return s;
    }

    static bool Within(DependencyObject e, DependencyObject root)
    {
        for (var d = e; d is not null; d = VisualTreeHelper.GetParent(d)) if (ReferenceEquals(d, root)) return true;
        return false;
    }

    /// <summary>QA: the list <paramref name="surface"/> drew last: its rows, how many the core was asked for, and the rows drawn now (titles first and last).</summary>
    internal static string QaDescribe(string surface)
    {
        if (!drawn.TryGetValue(surface, out var d)) return $"{surface}: no list";
        var rows = Realized(d.Repeater).Select(e => (e as Border)?.Child).OfType<Grid>().ToList();
        var titles = rows.Select(e => e.Tag as string ?? "").ToList();
        // Folds drawn (a chevron in the row's first column) and the indents drawn, as steps.
        var folds = rows.Count(g => g.Children.OfType<Button>().Any(b => Grid.GetColumn(b) == 0));
        var indents = rows.Select(g => (int)Math.Round((g.Padding.Left - 4) / 16)).Distinct().Order();
        // Every element the repeater holds, drawn or waiting in the pool (a row let go of and never reused is one).
        var held = VisualTreeHelper.GetChildrenCount(d.Repeater);
        return $"{surface}: rows {d.Rows.Count}, read {d.Rows.Read}, drawn {titles.Count} [{titles.FirstOrDefault()} .. {titles.LastOrDefault()}], held {held}, folds {folds}, indents [{string.Join(" ", indents)}]";
    }

    /// <summary>QA: the row at <paramref name="index"/> (-1: the last) brought into view as a scroll would; its title as drawn.</summary>
    internal static async Task<string> QaShow(string surface, int index)
    {
        if (!drawn.TryGetValue(surface, out var d)) return "no list";
        if (index < 0) index = d.Rows.Count - 1;
        if (index < 0 || index >= d.Rows.Count) return "no such row";
        var e = d.Repeater.GetOrCreateElement(index);
        e.StartBringIntoView();
        await Quiet.Settle(d.Repeater);
        return $"row {index} \"{((e as Border)?.Child as FrameworkElement)?.Tag as string}\", core \"{d.Rows.Row(index)?.Title}\"";
    }

    static IEnumerable<FrameworkElement> Realized(ItemsRepeater r)
    {
        for (int i = 0; i < VisualTreeHelper.GetChildrenCount(r); i++)
        {
            if (VisualTreeHelper.GetChild(r, i) is FrameworkElement e && r.GetElementIndex(e) >= 0) yield return e;
        }
    }
}
