namespace Flint.App.Palette;

/// <summary>
/// One batch of results from one producer, as published by the core.
/// </summary>
/// <remarks>
/// The local index answers first and anything slower sends its own page later, so the palette
/// never waits on a remote provider to show what it already knows.
/// </remarks>
public sealed record SearchPage
{
    /// <summary>The in-memory index. Anything else is an extension or integration id.</summary>
    public const string LocalOrigin = "local";

    public string Origin { get; init; } = LocalOrigin;

    public IReadOnlyList<SearchResult> Results { get; init; } = [];

    public bool IsLocal => Origin == LocalOrigin;
}

/// <summary>One result, exactly as the core ranked it.</summary>
public sealed record SearchResult
{
    public required string Id { get; init; }

    public required string Title { get; init; }

    public string? Subtitle { get; init; }

    public string? Source { get; init; }

    public string? IconPath { get; init; }

    public string? ActionHint { get; init; }

    /// <summary>Converts to the shape the list draws.</summary>
    public PaletteResult ToPaletteResult() => new()
    {
        Id = Id,
        Title = Title,
        Subtitle = Subtitle,
        Source = Source,
        ActionHint = ActionHint,
    };
}
