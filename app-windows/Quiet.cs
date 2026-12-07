using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Media;

namespace Seedwell;

/// <summary>
/// QA and visual-QA runs stay out of the user's way (the Mac's QA does the same): a run started with
/// --render-snapshots or --qa-control never activates a window, never takes the foreground or the keyboard, keeps its
/// windows off the screen and out of the taskbar and Alt+Tab, and draws every picture in-process (RenderTargetBitmap),
/// so it works with the screen locked or asleep.
/// </summary>
static class Quiet
{
    /// <summary>This run is a QA or visual-QA run.</summary>
    public static bool On => Program.Render is not null || Program.QaControl
        || (Program.StateDir is not null && Environment.GetEnvironmentVariable("SEEDWELL_QA_QUIET") == "1");

    /// <summary>Prepares a window in a quiet run before it is ever shown: off-screen, out of switchers, non-activatable.</summary>
    public static void Prepare(Window window)
    {
        if (!On) return;
        window.AppWindow.IsShownInSwitchers = false;
        window.AppWindow.Move(new Windows.Graphics.PointInt32(-32000, -32000));
        var hwnd = WinRT.Interop.WindowNative.GetWindowHandle(window);
        SetWindowLongPtr(hwnd, GWL_EXSTYLE, GetWindowLongPtr(hwnd, GWL_EXSTYLE) | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW);
    }

    /// <summary>Shows a window without activating it; in a quiet run also off the screen and out of the switchers.</summary>
    public static void Show(Window window)
    {
        if (On)
        {
            Prepare(window);
            ShowWindow(WinRT.Interop.WindowNative.GetWindowHandle(window), SW_SHOWNOACTIVATE);
            return;
        }
        window.AppWindow.Show(false);
    }

    const int GWL_EXSTYLE = -20;
    const nint WS_EX_TOOLWINDOW = 0x00000080;
    const nint WS_EX_NOACTIVATE = 0x08000000;
    const int SW_SHOWNOACTIVATE = 4;

    [System.Runtime.InteropServices.DllImport("user32.dll", EntryPoint = "GetWindowLongPtrW")]
    static extern nint GetWindowLongPtr(nint hwnd, int index);

    [System.Runtime.InteropServices.DllImport("user32.dll", EntryPoint = "SetWindowLongPtrW")]
    static extern nint SetWindowLongPtr(nint hwnd, int index, nint value);

    [System.Runtime.InteropServices.DllImport("user32.dll")]
    static extern bool ShowWindow(nint hwnd, int nCmdShow);

    /// <summary>What awaits this goes on in a dispatcher turn of its own: the UI thread answers in between.</summary>
    public static Task NextTurn()
    {
        var turn = new TaskCompletionSource();
        Microsoft.UI.Dispatching.DispatcherQueue.GetForCurrentThread().TryEnqueue(turn.SetResult);
        return turn.Task;
    }

    /// <summary>What awaits this goes on once the turns already due have run, a layout pass among them.</summary>
    public static Task AfterLayout()
    {
        var turn = new TaskCompletionSource();
        Microsoft.UI.Dispatching.DispatcherQueue.GetForCurrentThread().TryEnqueue(Microsoft.UI.Dispatching.DispatcherQueuePriority.Low, turn.SetResult);
        return turn.Task;
    }

    /// <summary>
    /// Waits until a change is laid out and drawn: a layout pass now, then the next frame XAML renders, at most
    /// <paramref name="capMs"/> (no frame comes while nothing changed; a locked screen still lays out).
    /// </summary>
    public static async Task Settle(UIElement? element, int capMs = 150)
    {
        element?.UpdateLayout();
        var frame = new TaskCompletionSource();
        void Rendered(object? s, object e) => frame.TrySetResult();
        CompositionTarget.Rendering += Rendered;
        try
        {
            await Task.WhenAny(frame.Task, Task.Delay(capMs));
        }
        finally
        {
            CompositionTarget.Rendering -= Rendered;
        }
        element?.UpdateLayout();
    }
}
