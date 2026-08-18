using System.Text.Json;
using Flint.Ipc;
using Microsoft.UI.Dispatching;

namespace Flint.App.Palette;

/// <summary>
/// Connects the core's hotkey to the palette window.
/// </summary>
/// <remarks>
/// The core owns the shortcut and the UI owns the window. This is the seam:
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

    /// <summary>Cancels the in-flight query when a newer one starts. UI thread only.</summary>
    private CancellationTokenSource? _query;

    public PaletteController(FlintClient client, PaletteWindow window)
    {
        _client = client;
        _window = window;
        _dispatcher = window.DispatcherQueue;
        window.LatencyMeasured += OnLatencyMeasured;
        window.QueryChanged += OnQueryChanged;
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
    /// failure than a brief gap.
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
    /// Starts a query for what has been typed, abandoning the previous one.
    /// </summary>
    /// <remarks>
    /// Raised on every keystroke and answered from the core's in-memory index, so there is
    /// nothing to debounce. The previous query is cancelled rather than awaited: its answer is
    /// about text the user has already moved past.
    /// </remarks>
    private void OnQueryChanged(object? sender, string text)
    {
        _query?.Cancel();

        if (string.IsNullOrWhiteSpace(text))
        {
            _query = null;
            _window.SetResults([]);
            return;
        }

        var query = CancellationTokenSource.CreateLinkedTokenSource(_lifetime.Token);
        _query = query;

        _ = Task.Run(() => RunQueryAsync(text, query));
    }

    /// <summary>
    /// Streams one query's pages into the list.
    /// </summary>
    /// <remarks>
    /// The local page replaces what is shown; later pages append, so a slow producer adds to
    /// the results rather than displacing the ones the user is already reading.
    /// </remarks>
    private async Task RunQueryAsync(string text, CancellationTokenSource query)
    {
        var results = new List<PaletteResult>();

        try
        {
            var parameters = new { query = text };

            await foreach (var page in _client
                .SubscribeAsync<SearchPage>("search.query", parameters, query.Token)
                .ConfigureAwait(false))
            {
                if (page.IsLocal)
                {
                    results.Clear();
                }

                results.AddRange(page.Results.Select(result => result.ToPaletteResult()));

                // Snapshot: the list is handed to the UI thread and this one keeps appending.
                var shown = results.ToArray();
                _dispatcher.TryEnqueue(DispatcherQueuePriority.High, () =>
                {
                    if (!query.IsCancellationRequested)
                    {
                        _window.SetResults(shown);
                    }
                });
            }
        }
        catch (OperationCanceledException)
        {
            // Superseded by a newer query, or the app is closing.
        }
        catch (FlintIpcException)
        {
            // The core is gone or restarting. Leaving the previous results on screen is better
            // than blanking the palette under someone mid-keystroke; the next query recovers.
        }
        finally
        {
            query.Dispose();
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
