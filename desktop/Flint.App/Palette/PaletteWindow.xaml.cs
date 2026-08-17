using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Media;
using Windows.Graphics;

namespace Flint.App.Palette;

/// <summary>
/// The command palette.
/// </summary>
/// <remarks>
/// <para>
/// Constructed once at startup and then shown and hidden. Spec §35.2 forbids the hot path from
/// building anything: by the time the hotkey arrives this window already exists, is laid out,
/// and only needs positioning and focus.
/// </para>
/// <para>
/// Never appears in the taskbar or Alt+Tab. It is a transient surface, not a place the user
/// navigates to (spec §20).
/// </para>
/// </remarks>
public sealed partial class PaletteWindow : Window
{
    /// <summary>Width in logical pixels. Fixed: a resizable palette is a fiddly palette.</summary>
    private const int LogicalWidth = 720;

    /// <summary>Height of the search field alone, before any results are shown.</summary>
    private const int LogicalCollapsedHeight = 64;

    /// <summary>
    /// How far down the display the palette sits, as a fraction of the work area.
    /// </summary>
    /// <remarks>
    /// Above centre. The eye goes there first, and it leaves room for results to grow downward
    /// without the window having to move.
    /// </remarks>
    private const double VerticalPositionFraction = 0.22;

    private readonly AppWindow _appWindow;
    private readonly OverlappedPresenter _presenter;

    public PaletteWindow()
    {
        InitializeComponent();

        Handle = Interop.HandleOf(this);
        _appWindow = Interop.AppWindowOf(this);

        _presenter = OverlappedPresenter.Create();
        _presenter.SetBorderAndTitleBar(hasBorder: false, hasTitleBar: false);
        _presenter.IsResizable = false;
        _presenter.IsMaximizable = false;
        _presenter.IsMinimizable = false;
        // Games and full-screen apps sit above ordinary windows, so the palette has to be
        // topmost to appear over them at all (spec §20).
        _presenter.IsAlwaysOnTop = true;
        _appWindow.SetPresenter(_presenter);

        // Keeps it out of the taskbar and Alt+Tab.
        _appWindow.IsShownInSwitchers = false;

        SystemBackdrop = new DesktopAcrylicBackdrop();

        Title = "Flint";

        // Clicking away is a dismissal. Anything else would leave a topmost window stranded
        // over whatever the user turned to instead (spec §20).
        Activated += OnActivated;

        // Preview, so Escape dismisses even while the text box has focus and would otherwise
        // swallow it (spec §19.4).
        Root.PreviewKeyDown += OnPreviewKeyDown;
    }

    /// <summary>Native handle, cached because the hot path should not re-derive it.</summary>
    public IntPtr Handle { get; }

    /// <summary>Whether the palette is currently on screen.</summary>
    public bool IsShown { get; private set; }

    /// <summary>
    /// Whether the last <see cref="ShowPalette"/> managed to take input focus.
    /// </summary>
    /// <remarks>
    /// Recorded rather than assumed: a palette that appears without focus looks like it is
    /// ignoring the keyboard, and that needs to show up in diagnostics rather than as a
    /// mystery report (spec §23).
    /// </remarks>
    public bool FocusedOnLastShow { get; private set; }

    /// <summary>Raised when the palette hides, whatever the reason.</summary>
    public event EventHandler? Dismissed;

    /// <summary>
    /// Positions, shows, and focuses the palette.
    /// </summary>
    /// <remarks>
    /// Everything here is cheap by design: no construction, no layout pass over new content,
    /// no I/O. Spec §15.1 treats the time from hotkey to visible as an acceptance criterion.
    /// </remarks>
    public void ShowPalette()
    {
        PositionOnActiveDisplay();

        _appWindow.Show(activateWindow: true);
        IsShown = true;

        // Three steps, because no single one is sufficient here. Show makes the window
        // visible, Activate is WinUI's own activation path, and SetForegroundWindow is what
        // actually moves input focus across processes — the core grants us the right to call
        // it just before publishing the activation (spec §20).
        Activate();
        FocusedOnLastShow = Interop.Focus(Handle);

        // Focus the field rather than the window, so the first keystroke is text rather than
        // something the shell has to route (spec §19.4).
        SearchBox.Focus(FocusState.Programmatic);
        SearchBox.SelectAll();
    }

    /// <summary>Hides the palette and clears transient state.</summary>
    public void HidePalette()
    {
        if (!IsShown)
        {
            return;
        }

        IsShown = false;
        _appWindow.Hide();

        // The next invocation starts fresh. Spec §20 says query state is preserved only where
        // that is deliberately designed, and the default state is empty (spec §19.1).
        SearchBox.Text = string.Empty;

        Dismissed?.Invoke(this, EventArgs.Empty);
    }

    private void OnActivated(object sender, WindowActivatedEventArgs args)
    {
        if (args.WindowActivationState == WindowActivationState.Deactivated)
        {
            HidePalette();
        }
    }

    private void OnPreviewKeyDown(object sender, Microsoft.UI.Xaml.Input.KeyRoutedEventArgs args)
    {
        if (args.Key != Windows.System.VirtualKey.Escape)
        {
            return;
        }

        // Escape steps backward, and from the default state backward is closed (spec §19.4).
        // Nested views take this over when they exist (T088).
        args.Handled = true;
        HidePalette();
    }

    /// <summary>
    /// Moves the palette onto the display the user is working on.
    /// </summary>
    /// <remarks>
    /// The foreground window decides, falling back to the pointer, then to the primary display.
    /// Spec §20 allows either rule; the foreground window is the better default because the
    /// palette is usually summoned while working in something, and the pointer often sits
    /// somewhere the user is not looking.
    /// </remarks>
    private void PositionOnActiveDisplay()
    {
        var display = ActiveDisplay();
        var work = display.WorkArea;

        // Sizing happens per-show rather than once: the palette can move between displays with
        // different scaling, and a window sized for 100% would be half-size at 200% (spec §23).
        var scale = Interop.ScaleOf(Handle);
        var width = (int)Math.Round(LogicalWidth * scale);
        var height = (int)Math.Round(LogicalCollapsedHeight * scale);

        // Never wider than the display it lands on, however small that display is.
        width = Math.Min(width, work.Width);

        var x = work.X + ((work.Width - width) / 2);
        var y = work.Y + (int)Math.Round(work.Height * VerticalPositionFraction);

        _appWindow.MoveAndResize(new RectInt32(x, y, width, height));
    }

    private DisplayArea ActiveDisplay()
    {
        var foreground = Interop.ForegroundWindow();
        if (foreground != IntPtr.Zero && foreground != Handle)
        {
            var id = Microsoft.UI.Win32Interop.GetWindowIdFromWindow(foreground);
            var area = DisplayArea.GetFromWindowId(id, DisplayAreaFallback.Nearest);
            if (area is not null)
            {
                return area;
            }
        }

        if (Interop.CursorPosition() is { } cursor)
        {
            var area = DisplayArea.GetFromPoint(cursor, DisplayAreaFallback.Nearest);
            if (area is not null)
            {
                return area;
            }
        }

        return DisplayArea.Primary;
    }
}
