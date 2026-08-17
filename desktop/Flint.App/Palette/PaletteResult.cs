using Microsoft.UI.Xaml;

namespace Flint.App.Palette;

/// <summary>
/// One row in the palette.
/// </summary>
/// <remarks>
/// Presentation only. The core decides what a result is and how it ranks (spec §9.1); this is
/// the shape the UI needs to draw it, and nothing more. Information density is deliberately
/// capped — every field here has to earn its place on the row (spec §19.2).
/// </remarks>
public sealed record PaletteResult
{
    /// <summary>Stable identifier, used to tell the core which result was invoked.</summary>
    public required string Id { get; init; }

    /// <summary>Primary label, e.g. <c>VALORANT</c>.</summary>
    public required string Title { get; init; }

    /// <summary>Secondary label, e.g. a profile name or a path.</summary>
    public string? Subtitle { get; init; }

    /// <summary>Where it came from, e.g. <c>Steam</c>.</summary>
    public string? Source { get; init; }

    /// <summary>
    /// What Enter will do, e.g. <c>Play</c>. Shown on the selected row only, so the palette
    /// explains itself through structure rather than through instructions (spec §19.2).
    /// </summary>
    public string? ActionHint { get; init; }

    /// <summary>
    /// Placeholder shown until real artwork loads.
    /// </summary>
    /// <remarks>
    /// Text results must render without waiting for icons (spec §15.5), so every row has
    /// something to draw from the moment it exists. Real artwork arrives in T037.
    /// </remarks>
    public string Initial => string.IsNullOrEmpty(Title) ? "?" : Title[..1].ToUpperInvariant();

    // Collapsing empty fields keeps a sparse row from reserving space it never uses. Computed
    // here rather than through value converters, which would be more plumbing for the same
    // result.
    public Visibility SubtitleVisibility => Shown(Subtitle);

    public Visibility SourceVisibility => Shown(Source);

    public Visibility ActionHintVisibility => Shown(ActionHint);

    private static Visibility Shown(string? value) =>
        string.IsNullOrWhiteSpace(value) ? Visibility.Collapsed : Visibility.Visible;
}
