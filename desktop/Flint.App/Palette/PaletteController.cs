using System.Text.Json;
using Flint.Ipc;
using Microsoft.UI.Dispatching;

namespace Flint.App.Palette;

/// <summary>
/// Connects the core's hotkey to the palette window.
/// </summary>
/// <remarks>
/// The core owns the shortcut and the UI owns the window (spec §9.1, §9.3). This is the seam:
/// it subscribes to activations and shows the palette, and keeps doing so across core restarts
/// because the client reconnects underneath it.
/// </remarks>
public sealed class PaletteController : IAsyncDisposable
{
    private readonly FlintClient _client;
    private readonly PaletteWindow _window;
    private readonly DispatcherQueue _dispatcher;
    private readonly CancellationTokenSource _lifetime = new();
    private readonly Task _subscription;

    public PaletteController(FlintClient client, PaletteWindow window)
    {
        _client = client;
        _window = window;
        _dispatcher = window.DispatcherQueue;
        window.LatencyMeasured += OnLatencyMeasured;
        _subscription = Task.Run(() => ObserveActivationsAsync(_lifetime.Token));
    }

    public async ValueTask DisposeAsync()
    {
        await _lifetime.CancelAsync().ConfigureAwait(false);

        try
        {
            await _subscription.ConfigureAwait(false);
        }
        catch (OperationCanceledException)
        {
            // Expected on shutdown.
        }

        _lifetime.Dispose();
    }

    /// <summary>
    /// Watches for hotkey presses for as long as the app runs.
    /// </summary>
    /// <remarks>
    /// A dropped subscription is retried rather than surfaced: the core restarting is ordinary,
    /// and a palette that silently stopped responding to its shortcut would be a much worse
    /// failure than a brief gap (spec §32).
    /// </remarks>
    private async Task ObserveActivationsAsync(CancellationToken ct)
    {
        while (!ct.IsCancellationRequested)
        {
            try
            {
                // The core needs our process id to hand us foreground rights before it
                // publishes; Windows will not let a background process raise our window
                // otherwise.
                var parameters = new { process_id = Environment.ProcessId };

                await foreach (var activation in _client
                    .SubscribeAsync<PaletteActivation>("palette.activations", parameters, ct)
                    .ConfigureAwait(false))
                {
                    Show(activation);
                }
            }
            catch (OperationCanceledException) when (ct.IsCancellationRequested)
            {
                return;
            }
            catch (FlintIpcException)
            {
                // Disconnected, or no hotkey registered yet. Either way, wait and re-subscribe.
            }

            try
            {
                await Task.Delay(TimeSpan.FromSeconds(1), ct).ConfigureAwait(false);
            }
            catch (OperationCanceledException)
            {
                return;
            }
        }
    }

    /// <summary>
    /// Sends the measurement to the core, which owns the log.
    /// </summary>
    /// <remarks>
    /// Fire and forget: a dropped measurement is not worth surfacing, and it must never delay
    /// the palette that has just appeared.
    /// </remarks>
    private void OnLatencyMeasured(object? sender, ActivationLatency latency)
    {
        var report = new
        {
            hotkey_to_visible_us = latency.HotkeyToVisibleMicroseconds,
            visible_to_input_ready_us = latency.VisibleToInputReadyMicroseconds,
        };

        _ = Task.Run(async () =>
        {
            try
            {
                await _client
                    .InvokeAsync<JsonElement>("palette.report_latency", report, _lifetime.Token)
                    .ConfigureAwait(false);
            }
            catch (Exception)
            {
                // Diagnostics must never be able to break the thing they measure.
            }
        });
    }

    private void Show(PaletteActivation activation)
    {
        // Window work has to happen on the UI thread, and this arrives on a socket thread.
        _dispatcher.TryEnqueue(DispatcherQueuePriority.High, () =>
        {
            if (_window.IsShown)
            {
                // Pressing the shortcut while open is a dismissal, which makes the hotkey a
                // toggle rather than a no-op.
                _window.HidePalette();
                return;
            }

            _window.ShowPalette(new ActivationLatency(activation.Qpc));
        });
    }
}

/// <summary>One hotkey press, as published by the core.</summary>
public sealed record PaletteActivation
{
    /// <summary>Performance-counter reading at the moment the key was pressed.</summary>
    public long Qpc { get; init; }
}
