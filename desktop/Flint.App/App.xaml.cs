using Flint.App.Palette;
using Flint.Ipc;
using Microsoft.UI.Xaml;

namespace Flint.App;

/// <summary>
/// The UI process.
/// </summary>
/// <remarks>
/// Starts with no visible window. Flint's UI lives in the background waiting for a shortcut,
/// so showing something at launch would be wrong — the configuration window is opened
/// deliberately, and arrives in T053.
/// </remarks>
[System.Diagnostics.CodeAnalysis.SuppressMessage(
    "Microsoft.Design",
    "CA1001:Types that own disposable fields should be disposable",
    Justification = "These live for the whole process. WinUI offers no shutdown hook to " +
        "dispose them from, and the OS reclaims the pipe handle on exit either way.")]
public partial class App : Application
{
    private PaletteWindow? _palette;
    private FlintClient? _client;
    private PaletteController? _controller;

    public App()
    {
        InitializeComponent();
    }

    protected override void OnLaunched(LaunchActivatedEventArgs args)
    {
        // Built now, not on the hotkey. Spec §35.2 makes this structural: the hot path may
        // only show a window that already exists.
        _palette = new PaletteWindow();

        _client = new FlintClient(FlintClientOptions.FromEnvironment());
        _controller = new PaletteController(_client, _palette);
    }
}
