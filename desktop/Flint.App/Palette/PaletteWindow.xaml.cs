using System.Collections.ObjectModel;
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

    /// <summary>Height of one result row, matching the item template.</summary>
    private const int LogicalRowHeight = 50;

    /// <summary>
    /// Most rows shown at once. Beyond this the list scrolls rather than the window growing.
    /// </summary>
    /// <remarks>
    /// A palette that can fill the screen stops reading as a palette. Eight is enough that the
    /// answer is nearly always visible without the window becoming a second desktop.
    /// </remarks>
    private const int MaxVisibleRows = 8;

    /// <summary>Padding around the list, so rows are not flush against the window edge.</summary>
    private const int LogicalResultsPadding = 8;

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
    private readonly ObservableCollection<PaletteResult> _results = [];

    public PaletteWindow()
    {
        InitializeComponent();

        Results.ItemsSource = _results;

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

        // Preview, so navigation keys are handled before the text box swallows them
        // (spec §19.4).
        Root.PreviewKeyDown += OnPreviewKeyDown;

        SearchBox.TextChanged += OnQueryChanged;
        Results.ItemClick += OnItemClick;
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

    /// <summary>Raised once the palette is up and accepting input, with how long that took.</summary>
    public event EventHandler<ActivationLatency>? LatencyMeasured;

    /// <summary>
    /// Positions, shows, and focuses the palette.
    /// </summary>
    /// <remarks>
    /// Everything here is cheap by design: no construction, no layout pass over new content,
    /// no I/O. Spec §15.1 treats the time from hotkey to visible as an acceptance criterion.
    /// </remarks>
    public void ShowPalette(ActivationLatency? latency = null)
    {
        PositionOnActiveDisplay();

        _appWindow.Show(activateWindow: true);
        IsShown = true;

        // Stamped the instant the window is up, before focus work, so the two halves of the
        // budget stay separable rather than blurring into one number.
        latency?.MarkVisible();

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

        if (latency is { IsMeasurable: true })
        {
            LatencyMeasured?.Invoke(this, latency);
        }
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
        SetResults([]);

        Dismissed?.Invoke(this, EventArgs.Empty);
    }

    private void OnActivated(object sender, WindowActivatedEventArgs args)
    {
        if (args.WindowActivationState == WindowActivationState.Deactivated)
        {
            HidePalette();
        }
    }

    /// <summary>Raised when the user invokes the selected result.</summary>
    public event EventHandler<PaletteResult>? ResultInvoked;

    /// <summary>Raised when the query changes, debounced by nothing — the core ranks fast.</summary>
    /// <remarks>
    /// No debounce on purpose: spec §15.2 budgets local search at under 10 ms, so throttling
    /// would add latency to hide a problem that should not exist. If remote providers ever make
    /// this expensive, they stream in behind local results rather than delaying them (§5.4).
    /// </remarks>
    public event EventHandler<string>? QueryChanged;

    /// <summary>
    /// Replaces the visible results.
    /// </summary>
    /// <remarks>
    /// Selection resets to the top rather than trying to follow the previously selected item.
    /// Spec §19.4 asks for predictable selection across typing, and "the best match is
    /// selected" is easier to rely on than a rule that sometimes keeps a stale row.
    /// </remarks>
    public void SetResults(IReadOnlyList<PaletteResult> results)
    {
        _results.Clear();
        foreach (var result in results)
        {
            _results.Add(result);
        }

        var hasResults = _results.Count > 0;
        var hasQuery = !string.IsNullOrWhiteSpace(SearchBox.Text);

        Results.Visibility = hasResults ? Visibility.Visible : Visibility.Collapsed;
        ResultsSeparator.Visibility = hasResults || hasQuery ? Visibility.Visible : Visibility.Collapsed;

        // An empty palette says nothing; an empty *search* needs to say so, or the user cannot
        // tell it apart from a palette that failed to respond.
        EmptyState.Visibility = !hasResults && hasQuery ? Visibility.Visible : Visibility.Collapsed;
        EmptyState.Text = hasQuery ? $"No results for “{SearchBox.Text}”" : string.Empty;

        if (hasResults)
        {
            Results.SelectedIndex = 0;
            Results.ScrollIntoView(_results[0]);
        }

        ResizeToContent();
    }

    private void OnQueryChanged(object sender, Microsoft.UI.Xaml.Controls.TextChangedEventArgs args) =>
        QueryChanged?.Invoke(this, SearchBox.Text);

    private void OnItemClick(object sender, Microsoft.UI.Xaml.Controls.ItemClickEventArgs args)
    {
        if (args.ClickedItem is PaletteResult result)
        {
            Invoke(result);
        }
    }

    private void OnPreviewKeyDown(object sender, Microsoft.UI.Xaml.Input.KeyRoutedEventArgs args)
    {
        switch (args.Key)
        {
            case Windows.System.VirtualKey.Escape:
                // Escape steps backward, and from the default state backward is closed
                // (spec §19.4). Nested views take this over when they exist (T088).
                args.Handled = true;
                HidePalette();
                break;

            // Up and Down move the selection while the caret stays in the search field, so the
            // user never has to leave the text box to choose a result (spec §19.4).
            case Windows.System.VirtualKey.Down:
                args.Handled = MoveSelection(1);
                break;

            case Windows.System.VirtualKey.Up:
                args.Handled = MoveSelection(-1);
                break;

            case Windows.System.VirtualKey.Enter:
                if (Results.SelectedItem is PaletteResult selected)
                {
                    args.Handled = true;
                    Invoke(selected);
                }

                break;

            default:
                break;
        }
    }

    /// <summary>Moves the selection, clamped at both ends.</summary>
    /// <remarks>
    /// Clamped rather than wrapping: holding Down should settle at the last result, not cycle
    /// past the best match and back to the top.
    /// </remarks>
    private bool MoveSelection(int delta)
    {
        if (_results.Count == 0)
        {
            return false;
        }

        var next = Math.Clamp(Results.SelectedIndex + delta, 0, _results.Count - 1);
        if (next == Results.SelectedIndex)
        {
            // Already at the end; still handled, so the caret does not jump instead.
            return true;
        }

        Results.SelectedIndex = next;
        Results.ScrollIntoView(_results[next]);
        return true;
    }

    private void Invoke(PaletteResult result)
    {
        // Hidden first: the palette's job is done the moment the action starts, and leaving it
        // on screen during a launch would look like it had not registered the press (spec §37).
        HidePalette();
        ResultInvoked?.Invoke(this, result);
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
        var height = (int)Math.Round(ContentHeight() * scale);

        // Never wider than the display it lands on, however small that display is.
        width = Math.Min(width, work.Width);
        height = Math.Min(height, work.Height);

        var x = work.X + ((work.Width - width) / 2);
        var y = work.Y + (int)Math.Round(work.Height * VerticalPositionFraction);

        _appWindow.MoveAndResize(new RectInt32(x, y, width, height));
    }

    /// <summary>Grows and shrinks the window as results come and go.</summary>
    private void ResizeToContent()
    {
        if (!IsShown)
        {
            // Sizing happens on the next show anyway, and resizing a hidden window would just
            // be work nobody sees.
            return;
        }

        var scale = Interop.ScaleOf(Handle);
        var height = (int)Math.Round(ContentHeight() * scale);
        var current = _appWindow.Size;

        if (current.Height != height)
        {
            _appWindow.Resize(new Windows.Graphics.SizeInt32(current.Width, height));
        }
    }

    /// <summary>Logical height needed for the current contents.</summary>
    private double ContentHeight()
    {
        if (_results.Count == 0)
        {
            return EmptyState.Visibility == Visibility.Visible
                ? LogicalCollapsedHeight + 44
                : LogicalCollapsedHeight;
        }

        var rows = Math.Min(_results.Count, MaxVisibleRows);
        return LogicalCollapsedHeight + (rows * LogicalRowHeight) + LogicalResultsPadding;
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
