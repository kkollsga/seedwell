using System.Collections.Concurrent;
using System.Runtime.InteropServices;
using Microsoft.UI.Dispatching;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Media;
using Microsoft.UI.Xaml.Media.Imaging;

namespace Seedwell;

/// <summary>
/// The system's icon for a file type (the Mac's document icons): Explorer's own icon for the extension, or the folder
/// icon for an empty one, through SHGetFileInfo with SHGFI_USEFILEATTRIBUTES (no file is touched), from the system
/// image list that is crisp at the window's scaling: 32 px at 100-125 %, 48 px up to 150 %, the 256 px jumbo icons
/// scaled down above that. One per extension and size, kept for the app's life; null when Windows has none.
/// <para>
/// The lookup is the shell's (it can load handlers, and took 66 ms on the UI thread for a list's first few types), so
/// it runs on a thread of its own: a type not looked up yet is drawn with its glyph, and its icon takes the glyph's
/// place when it comes. Only the image is made on the UI thread, from the PNG the lookup made.
/// </para>
/// </summary>
static class FileIcons
{
    // UI thread only: the icons made, and the callers waiting for one.
    static readonly Dictionary<(string, int), ImageSource?> cache = [];
    static readonly Dictionary<(string, int), List<Action<ImageSource?>>> waiting = [];
    static readonly BlockingCollection<Action> lookups = [];
    static int uiThread = -1;

    /// <summary>QA: lookups still on their way.</summary>
    internal static int Pending => waiting.Count;

    /// <summary>QA, the guard: shell lookups that ran on the UI thread (none should), and all of them.</summary>
    internal static int UiLookups, Lookups;

    static FileIcons()
    {
        // One thread for every lookup, single-threaded COM as the shell's image lists expect.
        var t = new Thread(() => { foreach (var work in lookups.GetConsumingEnumerable()) work(); }) { IsBackground = true, Name = "file icons" };
        t.SetApartmentState(ApartmentState.STA);
        t.Start();
    }

    static int List(double scale) => scale <= 1.25 ? SHIL_LARGE : scale <= 1.5 ? SHIL_EXTRALARGE : SHIL_JUMBO;

    /// <summary>
    /// The icon if it is known (null: none, or not looked up yet: the lookup starts, and <paramref name="arrived"/>
    /// gets it on the UI thread when it comes).
    /// </summary>
    /// <param name="scale">The window's rasterization scale (XamlRoot.RasterizationScale).</param>
    public static ImageSource? For(string ext, double scale, Action<ImageSource?>? arrived = null)
    {
        uiThread = Environment.CurrentManagedThreadId;
        var key = (ext.ToLowerInvariant(), List(scale));
        if (cache.TryGetValue(key, out var known))
        {
            return known;
        }
        if (waiting.TryGetValue(key, out var others))
        {
            if (arrived is not null) others.Add(arrived);
            return null;
        }
        waiting[key] = arrived is null ? [] : [arrived];
        var queue = DispatcherQueue.GetForCurrentThread();
        lookups.Add(() =>
        {
            byte[]? png = null;
            try { png = Load(key.Item1, key.Item2); } catch { }
            queue.TryEnqueue(() =>
            {
                ImageSource? image = null;
                if (png is not null)
                {
                    try
                    {
                        var bitmap = new BitmapImage();
                        bitmap.SetSource(new MemoryStream(png).AsRandomAccessStream());
                        image = bitmap;
                    }
                    catch { }
                }
                cache[key] = image;
                var callers = waiting.Remove(key, out var w) ? w : [];
                foreach (var c in callers) c(image);
            });
        });
        return null;
    }

    /// <summary>The icon, once it is looked up (the render's sheet of icons).</summary>
    public static Task<ImageSource?> Get(string ext, double scale)
    {
        var done = new TaskCompletionSource<ImageSource?>();
        var now = For(ext, scale, i => done.TrySetResult(i));
        if (now is not null || cache.ContainsKey((ext.ToLowerInvariant(), List(scale)))) done.TrySetResult(now);
        return done.Task;
    }

    /// <summary>
    /// The icon drawn <paramref name="size"/> square, or <paramref name="fallback"/> where there is none; a type not
    /// looked up yet draws the fallback, which the icon replaces when it comes.
    /// </summary>
    public static FrameworkElement Element(string ext, double scale, double size, Func<FrameworkElement> fallback)
    {
        Microsoft.UI.Xaml.Controls.Image Picture(ImageSource s) => new() { Source = s, Width = size, Height = size };
        var holder = new Microsoft.UI.Xaml.Controls.Border();
        var now = For(ext, scale, image => { if (image is not null) holder.Child = Picture(image); });
        if (now is not null) return Picture(now);
        holder.Child = fallback();
        return holder;
    }

    /// <summary>The shell's icon for the type as PNG bytes (on the lookup thread).</summary>
    static byte[]? Load(string ext, int list)
    {
        Interlocked.Increment(ref Lookups);
        if (Environment.CurrentManagedThreadId == uiThread) Interlocked.Increment(ref UiLookups);
        bool folder = ext.Length == 0;
        var info = new SHFILEINFO();
        // The type's index in the system image lists, then its icon from the list of the wanted size.
        var r = SHGetFileInfo(folder ? "folder" : $"file.{ext}", folder ? FILE_ATTRIBUTE_DIRECTORY : FILE_ATTRIBUTE_NORMAL, ref info, (uint)Marshal.SizeOf<SHFILEINFO>(), SHGFI_SYSICONINDEX | SHGFI_USEFILEATTRIBUTES);
        if (r == IntPtr.Zero)
        {
            return null;
        }
        var iid = typeof(IImageList).GUID;
        if (SHGetImageList(list, ref iid, out var images) != 0 || images is null)
        {
            return null;
        }
        IntPtr hIcon = IntPtr.Zero;
        if (images.GetIcon(info.iIcon, ILD_TRANSPARENT, ref hIcon) != 0 || hIcon == IntPtr.Zero)
        {
            return null;
        }
        try
        {
            using var icon = System.Drawing.Icon.FromHandle(hIcon);
            using var bitmap = icon.ToBitmap();
            using var stream = new MemoryStream();
            bitmap.Save(stream, System.Drawing.Imaging.ImageFormat.Png);
            return stream.ToArray();
        }
        finally
        {
            DestroyIcon(hIcon);
        }
    }

    const int SHIL_LARGE = 0x0, SHIL_EXTRALARGE = 0x2, SHIL_JUMBO = 0x4, ILD_TRANSPARENT = 0x1;
    const uint SHGFI_SYSICONINDEX = 0x4000, SHGFI_USEFILEATTRIBUTES = 0x10;
    const uint FILE_ATTRIBUTE_DIRECTORY = 0x10, FILE_ATTRIBUTE_NORMAL = 0x80;

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    struct SHFILEINFO
    {
        public IntPtr hIcon;
        public int iIcon;
        public uint dwAttributes;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 260)] public string szDisplayName;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 80)] public string szTypeName;
    }

    [DllImport("shell32.dll", CharSet = CharSet.Unicode)]
    static extern IntPtr SHGetFileInfo(string path, uint attributes, ref SHFILEINFO info, uint size, uint flags);

    [DllImport("user32.dll")]
    static extern bool DestroyIcon(IntPtr icon);

    [DllImport("shell32.dll")]
    static extern int SHGetImageList(int list, ref Guid iid, out IImageList? images);

    /// <summary>The system image list (commctrl IImageList): only GetIcon is used; the methods before it hold its place.</summary>
    [ComImport, Guid("46EB5926-582E-4017-9FDF-E8998DAA0950"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IImageList
    {
        [PreserveSig] int Add(IntPtr image, IntPtr mask, ref int index);
        [PreserveSig] int ReplaceIcon(int i, IntPtr icon, ref int index);
        [PreserveSig] int SetOverlayImage(int image, int overlay);
        [PreserveSig] int Replace(int i, IntPtr image, IntPtr mask);
        [PreserveSig] int AddMasked(IntPtr image, int mask, ref int index);
        [PreserveSig] int Draw(IntPtr parameters);
        [PreserveSig] int Remove(int i);
        [PreserveSig] int GetIcon(int i, int flags, ref IntPtr icon);
    }
}
