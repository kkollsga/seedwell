using System.Runtime.InteropServices;
using uniffi.seedwell_ffi;

namespace Seedwell;

/// <summary>
/// The PC going to sleep and waking: Windows' WM_POWERBROADCAST, sent to every top-level window, watched on the tray
/// flyout's window (kept for the app's life, as TaskbarWatch and DriveWatch; the battery is PowerWatch). PBT_APMSUSPEND calls the core's
/// <c>system_will_sleep</c>; the first resume after it (PBT_APMRESUMEAUTOMATIC, which always comes, or
/// PBT_APMRESUMESUSPEND, which comes too when a person woke the PC) calls <c>system_did_wake</c>, once: the Mac's
/// willSleep and didWake. On wake the core's announces wait for the network (or 5 s), then one probe decides.
/// </summary>
static class SleepWatch
{
    delegate IntPtr SubclassProc(IntPtr hwnd, uint msg, IntPtr wParam, IntPtr lParam, UIntPtr id, UIntPtr data);

    const uint WM_POWERBROADCAST = 0x0218;
    internal const int PBT_APMSUSPEND = 0x4;
    internal const int PBT_APMRESUMESUSPEND = 0x7;
    internal const int PBT_APMPOWERSTATUSCHANGE = 0xA;
    internal const int PBT_APMRESUMEAUTOMATIC = 0x12;
    internal const int PBT_POWERSETTINGCHANGE = 0x8013;

    internal enum Call { None, WillSleep, DidWake }

    /// <summary>
    /// Which core call a power message makes. A suspend calls will-sleep; the first resume after it calls did-wake and
    /// the other resume of the same wake calls nothing (both come when a person wakes the PC). A resume with no
    /// suspend seen (the app started while it went to sleep, or the suspend was not delivered) still wakes, once.
    /// </summary>
    internal sealed class Mapper
    {
        bool woke;

        internal Call Map(int pbt)
        {
            switch (pbt)
            {
                case PBT_APMSUSPEND:
                    woke = false;
                    return Call.WillSleep;
                case PBT_APMRESUMEAUTOMATIC or PBT_APMRESUMESUSPEND when !woke:
                    woke = true;
                    return Call.DidWake;
                default:
                    return Call.None;
            }
        }
    }

    static readonly Mapper mapper = new();
    static readonly object gate = new();
    static Func<Core?> core = () => null;
    // Kept for the life of the app: the window calls it.
    static SubclassProc? proc;

    public static void Start(IntPtr hwnd, Func<Core?> core)
    {
        SleepWatch.core = core;
        proc = (h, msg, w, l, _, _) =>
        {
            if (msg == WM_POWERBROADCAST) Handle((int)w);
            return DefSubclassProc(h, msg, w, l);
        };
        if (!SetWindowSubclass(hwnd, proc, (UIntPtr)2, UIntPtr.Zero))
        {
            AppLog.Write($"sleep: WM_POWERBROADCAST is not watched (error {Marshal.GetLastWin32Error()})");
        }
    }

    /// <summary>A power message (its PBT_ code): what the window's handler does, and what QA's sleep command calls. The core's call runs off the UI thread.</summary>
    internal static Call Handle(int pbt)
    {
        Call call;
        lock (gate) call = mapper.Map(pbt);
        switch (call)
        {
            case Call.WillSleep:
                AppLog.Write("sleep: the PC is going to sleep");
                _ = Task.Run(() => core()?.SystemWillSleep());
                break;
            case Call.DidWake:
                AppLog.Write($"sleep: the PC woke (0x{pbt:X})");
                _ = Task.Run(() => core()?.SystemDidWake());
                break;
            default:
                if (pbt is PBT_APMRESUMEAUTOMATIC or PBT_APMRESUMESUSPEND) AppLog.Write($"sleep: resume 0x{pbt:X}, already woken");
                break;
        }
        return call;
    }

    /// <summary>
    /// QA: the mapping's promises. The failures: a wake called twice for one resume (both resume messages come when a
    /// person wakes the PC), or not at all (only the automatic one comes when the PC wakes by itself, and a resume may
    /// come with no suspend seen); a second sleep's wake lost; another power message (battery, a setting) taken for
    /// sleep or wake. Answers "sleep ok", or what failed.
    /// </summary>
    internal static string SelfTest()
    {
        var failures = new List<string>();
        void Expect(Mapper mp, int pbt, Call want, string what)
        {
            var got = mp.Map(pbt);
            if (got != want) failures.Add($"{what}: 0x{pbt:X} gave {got}, not {want}");
        }
        var m = new Mapper();
        Expect(m, PBT_APMSUSPEND, Call.WillSleep, "a suspend");
        Expect(m, PBT_APMRESUMESUSPEND, Call.DidWake, "a person's wake, first message");
        Expect(m, PBT_APMRESUMEAUTOMATIC, Call.None, "a person's wake, second message");
        Expect(m, PBT_APMSUSPEND, Call.WillSleep, "a second suspend");
        Expect(m, PBT_APMRESUMEAUTOMATIC, Call.DidWake, "a wake by itself");
        Expect(m, PBT_APMRESUMESUSPEND, Call.None, "a wake by itself, then a person");
        Expect(m, PBT_APMPOWERSTATUSCHANGE, Call.None, "the battery");
        Expect(m, PBT_POWERSETTINGCHANGE, Call.None, "a power setting");
        m = new Mapper();
        Expect(m, PBT_APMRESUMEAUTOMATIC, Call.DidWake, "a resume with no suspend seen");
        Expect(m, PBT_APMRESUMEAUTOMATIC, Call.None, "that resume again");
        return failures.Count == 0 ? "sleep ok" : $"sleep failed: {string.Join(" || ", failures)}";
    }

    [DllImport("comctl32.dll", SetLastError = true)]
    static extern bool SetWindowSubclass(IntPtr hwnd, SubclassProc proc, UIntPtr id, UIntPtr data);

    [DllImport("comctl32.dll")]
    static extern IntPtr DefSubclassProc(IntPtr hwnd, uint msg, IntPtr wParam, IntPtr lParam);
}
