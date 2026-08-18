using System.Diagnostics;

namespace Flint.App.Palette;

/// <summary>
/// Times the path from hotkey press to a palette that accepts typing.
/// </summary>
/// <remarks>
/// <para>
/// Spec §15.1 makes this an acceptance criterion, not a statistic, so it is measured on every
/// activation rather than sampled during a profiling session. Regressions should be obvious
/// before release (spec §24).
/// </para>
/// <para>
/// The core stamps the press with <c>QueryPerformanceCounter</c>. <see cref="Stopwatch"/> reads
/// the same system-wide counter, so subtracting the two gives a real cross-process duration
/// instead of the difference between two unrelated clocks.
/// </para>
/// </remarks>
public sealed class ActivationLatency
{
    private readonly long _pressedAt;
    private long _visibleAt;

    public ActivationLatency(long pressedAtQpc)
    {
        _pressedAt = pressedAtQpc;
    }

    /// <summary>Whether the core supplied a usable timestamp.</summary>
    public bool IsMeasurable => _pressedAt > 0;

    /// <summary>Marks the moment the window became visible.</summary>
    public void MarkVisible() => _visibleAt = Stopwatch.GetTimestamp();

    /// <summary>Microseconds from the key press to the window being on screen.</summary>
    public long HotkeyToVisibleMicroseconds => Microseconds(_pressedAt, _visibleAt);

    /// <summary>Microseconds from the window appearing to the search field taking input.</summary>
    public long VisibleToInputReadyMicroseconds =>
        Microseconds(_visibleAt, Stopwatch.GetTimestamp());

    private static long Microseconds(long from, long to)
    {
        if (from <= 0 || to <= from)
        {
            return 0;
        }

        return (to - from) * 1_000_000 / Stopwatch.Frequency;
    }
}
