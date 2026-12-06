using System.Runtime.InteropServices;

namespace Seedwell;

/// <summary>
/// A drive came or went: Windows' WM_DEVICECHANGE for a volume (DBT_DEVICEARRIVAL, DBT_DEVICEREMOVECOMPLETE with
/// DBT_DEVTYP_VOLUME), broadcast to every top-level window when a disk is plugged in or out and when a network drive is
/// mapped or disconnected (DBTF_NET). Watched on the tray flyout's window (kept for the app's life, as TaskbarWatch).
/// The core looks at the folders torrents save to (<c>Core::volumes_changed</c>, the Mac's didMount and didUnmount):
/// torrents on a drive that is gone say "Drive not connected" and wait; those on one that came back resume at once
/// instead of at the next retry (a minute to an hour).
/// </summary>
static class DriveWatch
{
    delegate IntPtr SubclassProc(IntPtr hwnd, uint msg, IntPtr wParam, IntPtr lParam, UIntPtr id, UIntPtr data);

    const uint WM_DEVICECHANGE = 0x0219;
    const int DBT_DEVICEARRIVAL = 0x8000;
    const int DBT_DEVICEREMOVECOMPLETE = 0x8004;
    const int DBT_DEVTYP_VOLUME = 2;
    const ushort DBTF_NET = 2;

    // Kept for the life of the app: the window calls it.
    static SubclassProc? proc;

    /// <summary>What a WM_DEVICECHANGE says, if it is a volume that came or went: (came, a network drive, the drive letters).</summary>
    internal static (bool Came, bool Net, string Letters)? Volume(int kind, int deviceType, uint unitMask, ushort flags)
    {
        if (kind is not (DBT_DEVICEARRIVAL or DBT_DEVICEREMOVECOMPLETE) || deviceType != DBT_DEVTYP_VOLUME) return null;
        var letters = string.Concat(Enumerable.Range(0, 26).Where(i => (unitMask & (1u << i)) != 0).Select(i => (char)('A' + i)));
        return (kind == DBT_DEVICEARRIVAL, (flags & DBTF_NET) != 0, letters);
    }

    public static void Start(IntPtr hwnd, Action changed)
    {
        proc = (h, msg, w, l, _, _) =>
        {
            if (msg == WM_DEVICECHANGE && l != IntPtr.Zero)
            {
                // DEV_BROADCAST_HDR (size, device type, reserved), then for a volume DEV_BROADCAST_VOLUME's unit mask and flags.
                var type = Marshal.ReadInt32(l, 4);
                var v = type == DBT_DEVTYP_VOLUME
                    ? Volume((int)w, type, (uint)Marshal.ReadInt32(l, 12), (ushort)Marshal.ReadInt16(l, 16))
                    : null;
                if (v is { } vol)
                {
                    AppLog.Write($"drives: {(vol.Net ? "network drive" : "drive")} {vol.Letters}: {(vol.Came ? "came" : "went")}");
                    changed();
                }
            }
            return DefSubclassProc(h, msg, w, l);
        };
        if (!SetWindowSubclass(hwnd, proc, (UIntPtr)1, UIntPtr.Zero))
        {
            AppLog.Write($"drives: WM_DEVICECHANGE is not watched (error {Marshal.GetLastWin32Error()})");
        }
    }

    [DllImport("comctl32.dll", SetLastError = true)]
    static extern bool SetWindowSubclass(IntPtr hwnd, SubclassProc proc, UIntPtr id, UIntPtr data);

    [DllImport("comctl32.dll")]
    static extern IntPtr DefSubclassProc(IntPtr hwnd, uint msg, IntPtr wParam, IntPtr lParam);
}
