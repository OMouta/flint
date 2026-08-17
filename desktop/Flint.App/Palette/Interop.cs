using System.Runtime.InteropServices;
using Microsoft.UI;
using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;

namespace Flint.App.Palette;

/// <summary>
/// The Win32 calls WinUI does not surface.
/// </summary>
/// <remarks>
/// The palette has window-management requirements a normal app does not (spec §20), and
/// <see cref="AppWindow"/> covers most but not all of them. Anything here is present because
/// there is no managed equivalent.
/// </remarks>
internal static class Interop
{
    /// <summary>Default DPI, against which scale factors are expressed.</summary>
    public const double BaseDpi = 96.0;

    public static IntPtr HandleOf(Window window) =>
        WinRT.Interop.WindowNative.GetWindowHandle(window);

    public static AppWindow AppWindowOf(Window window)
    {
        var handle = HandleOf(window);
        return AppWindow.GetFromWindowId(Win32Interop.GetWindowIdFromWindow(handle));
    }

    /// <summary>Scale factor of the display the window is on, e.g. 1.5 at 150%.</summary>
    public static double ScaleOf(IntPtr window) => GetDpiForWindow(window) / BaseDpi;

    /// <summary>
    /// Brings <paramref name="window"/> to the foreground.
    /// </summary>
    /// <remarks>
    /// Windows only honours this from a process that owns the foreground or has been granted
    /// permission. The core grants it on every hotkey press, because the key event arrives
    /// there rather than here — see <c>AllowSetForegroundWindow</c> on the Rust side.
    /// </remarks>
    public static bool Focus(IntPtr window) => SetForegroundWindow(window);

    public static IntPtr ForegroundWindow() => GetForegroundWindow();

    /// <summary>Cursor position in physical screen pixels, or null if unavailable.</summary>
    public static Windows.Graphics.PointInt32? CursorPosition() =>
        GetCursorPos(out var point) ? new Windows.Graphics.PointInt32(point.X, point.Y) : null;

    [DllImport("user32.dll")]
    private static extern uint GetDpiForWindow(IntPtr hwnd);

    [DllImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool SetForegroundWindow(IntPtr hwnd);

    [DllImport("user32.dll")]
    private static extern IntPtr GetForegroundWindow();

    [DllImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool GetCursorPos(out POINT point);

    [StructLayout(LayoutKind.Sequential)]
    private struct POINT
    {
        public int X;
        public int Y;
    }
}
