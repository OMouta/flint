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
    /// Obscure on purpose: these tests inject real key presses into the desktop session, so the
    /// shortcut must be one nothing else reacts to.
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

    [Fact]
    public async Task PressingTheHotkey_ReachesASubscriber()
    {
        using var deadline = new CancellationTokenSource(Timeout);
        using var core = CoreProcess.Start("activation", TestHotkey);
        await using var client = new FlintClient(OptionsFor(core));

        // Confirms the core is up and the hotkey registered before any keys are sent.
        var info = await client.InvokeAsync<CoreInfo>("core.info", ct: deadline.Token);
        Assert.Equal(TestHotkey, info.Hotkey);

        var activations = client.SubscribeAsync<ActivationEvent>(
            "palette.activations",
            ct: deadline.Token);

        await using var enumerator = activations.GetAsyncEnumerator(deadline.Token);
        var next = enumerator.MoveNextAsync();

        // The subscription request has to reach the core before a press can be observed.
        await Task.Delay(250, deadline.Token);
        KeyboardInput.Press(
            KeyboardInput.VkControl,
            KeyboardInput.VkMenu,
            KeyboardInput.VkShift,
            KeyboardInput.VkF19);

        Assert.True(await next, "the activation stream ended without yielding");
        Assert.True(enumerator.Current.AtMillis > 0, "the activation should carry a timestamp");
    }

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
