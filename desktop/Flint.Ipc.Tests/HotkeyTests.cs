namespace Flint.Ipc.Tests;

/// <summary>Shape of a <c>palette.activations</c> event.</summary>
internal sealed record ActivationEvent
{
    public ulong AtMillis { get; init; }
}

/// <summary>Shape of the <c>core.info</c> reply.</summary>
internal sealed record CoreInfo
{
    public string Version { get; init; } = string.Empty;
    public uint ProtocolVersion { get; init; }
    public string? Hotkey { get; init; }
}

/// <summary>
/// The global hotkey, from a real key press through the core to a subscribed client.
/// </summary>
public sealed class HotkeyTests
{
    private static readonly TimeSpan Timeout = TimeSpan.FromSeconds(30);

    /// <summary>
    /// Obscure on purpose: registering a hotkey claims it machine-wide for as long as the test
    /// core runs, so it must be one nothing else wants.
    /// </summary>
    private const string TestHotkey = "Ctrl+Alt+Shift+F19";

    private static FlintClientOptions OptionsFor(CoreProcess core) => new()
    {
        PipeName = core.PipeName,
        ClientName = "flint-hotkey-tests",
        InitialRetryDelay = TimeSpan.FromMilliseconds(50),
        MaxRetryDelay = TimeSpan.FromMilliseconds(250),
        ConnectTimeout = Timeout,
    };

    [Fact]
    public async Task CoreInfo_ReportsTheRegisteredHotkey()
    {
        using var deadline = new CancellationTokenSource(Timeout);
        using var core = CoreProcess.Start("info", TestHotkey);
        await using var client = new FlintClient(OptionsFor(core));

        var info = await client.InvokeAsync<CoreInfo>("core.info", ct: deadline.Token);

        Assert.Equal(TestHotkey, info.Hotkey);
        Assert.Equal(Protocol.Version, info.ProtocolVersion);
    }

    // Deliberately absent: a test that presses the hotkey and asserts the event arrives.
    //
    // Triggering a real one means synthesising keyboard input into the developer's live
    // desktop, which is not something a test suite should do. What remains is covered
    // elsewhere — the Rust side tests activation fan-out and stream completion directly, and
    // Windows actually delivering WM_HOTKEY is left to manual checks.

    [Fact]
    public async Task Subscribing_WithoutAHotkey_ReportsUnavailable()
    {
        using var deadline = new CancellationTokenSource(Timeout);

        // Two cores, the second of which cannot claim the shortcut the first holds. The second
        // must still serve everything else (spec §32).
        using var holder = CoreProcess.Start("holder", TestHotkey);
        await using var holderClient = new FlintClient(OptionsFor(holder));
        await holderClient.InvokeAsync<CoreInfo>("core.info", ct: deadline.Token);

        using var second = CoreProcess.Start("nohotkey", TestHotkey);
        await using var client = new FlintClient(OptionsFor(second));

        var info = await client.InvokeAsync<CoreInfo>("core.info", ct: deadline.Token);
        Assert.Null(info.Hotkey);

        var failure = await Assert.ThrowsAsync<FlintCallException>(async () =>
        {
            await foreach (var _ in client.SubscribeAsync<ActivationEvent>(
                "palette.activations",
                ct: deadline.Token))
            {
                // The first read is expected to throw rather than yield.
            }
        });

        Assert.Equal(ErrorCode.Unavailable, failure.Code);
    }
}
