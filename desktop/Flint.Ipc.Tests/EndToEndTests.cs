namespace Flint.Ipc.Tests;

/// <summary>Reply shape of the core's <c>ping</c> method.</summary>
internal sealed record PingResult
{
    public bool Pong { get; init; }
}

/// <summary>One page of results from <c>search.query</c>.</summary>
internal sealed record SearchPage
{
    public string Origin { get; init; } = string.Empty;

    public IReadOnlyList<SearchResultRow> Results { get; init; } = [];
}

internal sealed record SearchResultRow
{
    public string Id { get; init; } = string.Empty;

    public string Title { get; init; } = string.Empty;
}

/// <summary>
/// The UI half and the core half, talking over a real named pipe.
/// </summary>
public sealed class EndToEndTests
{
    private static readonly TimeSpan Timeout = TimeSpan.FromSeconds(30);

    private static FlintClientOptions OptionsFor(CoreProcess core) => new()
    {
        PipeName = core.PipeName,
        ClientName = "flint-ipc-tests",
        // Keep reconnects brisk so the restart test does not spend its time waiting.
        InitialRetryDelay = TimeSpan.FromMilliseconds(50),
        MaxRetryDelay = TimeSpan.FromMilliseconds(250),
        ConnectTimeout = Timeout,
    };

    /// <summary>Bounds every test, so a hang fails instead of stalling the suite.</summary>
    private static CancellationTokenSource Deadline() => new(Timeout);

    [Fact]
    public async Task Ping_ReturnsATypedReply()
    {
        using var deadline = Deadline();
        using var core = CoreProcess.Start("ping");
        await using var client = new FlintClient(OptionsFor(core));

        var result = await client.InvokeAsync<PingResult>("ping", ct: deadline.Token);

        Assert.True(result.Pong);
        Assert.Equal(ConnectionState.Connected, client.State);
        Assert.False(string.IsNullOrEmpty(client.CoreVersion));
    }

    [Fact]
    public async Task UnknownMethod_SurfacesTheStructuredError()
    {
        using var deadline = Deadline();
        using var core = CoreProcess.Start("unknown");
        await using var client = new FlintClient(OptionsFor(core));

        var failure = await Assert.ThrowsAsync<FlintCallException>(
            () => client.InvokeAsync<PingResult>("does.not.exist", ct: deadline.Token));

        Assert.Equal(ErrorCode.UnknownMethod, failure.Code);
        Assert.Contains("does.not.exist", failure.Message, StringComparison.Ordinal);
    }

    [Fact]
    public async Task Client_ReconnectsAfterTheCoreRestarts()
    {
        using var deadline = Deadline();
        using var core = CoreProcess.Start("restart");
        await using var client = new FlintClient(OptionsFor(core));

        var before = await client.InvokeAsync<PingResult>("ping", ct: deadline.Token);
        Assert.True(before.Pong);

        // Hard kill: the core dying unexpectedly is the case the UI must survive.
        core.Kill();
        await WaitForDisconnectAsync(client, deadline.Token);

        core.Launch();

        // No manual reconnect: the client is expected to recover on its own, so simply calling
        // again must eventually work.
        var after = await client.InvokeAsync<PingResult>("ping", ct: deadline.Token);

        Assert.True(after.Pong);
        Assert.Equal(ConnectionState.Connected, client.State);
    }

    [Fact]
    public async Task Client_StartedBeforeTheCore_ConnectsOnceItAppears()
    {
        using var deadline = Deadline();

        // The UI may well launch first at login, so a missing core at startup is an ordinary
        // state rather than a failure.
        using var core = CoreProcess.Start("late");
        core.Kill();

        await using var client = new FlintClient(OptionsFor(core));
        core.Launch();

        var result = await client.InvokeAsync<PingResult>("ping", ct: deadline.Token);

        Assert.True(result.Pong);
    }

    [Fact]
    public async Task SearchQuery_StreamsALocalPageAndThenCompletes()
    {
        using var deadline = Deadline();
        using var core = CoreProcess.Start("search");
        await using var client = new FlintClient(OptionsFor(core));

        var pages = new List<SearchPage>();

        // Deliberately says nothing about what the library contains — this test is about the
        // streaming contract, and a real machine's Start menu is not a fixture.
        await foreach (var page in client.SubscribeAsync<SearchPage>(
            "search.query",
            new { query = "flint", limit = 5 },
            deadline.Token))
        {
            pages.Add(page);
        }

        var local = Assert.Single(pages);
        Assert.Equal("local", local.Origin);
        Assert.NotNull(local.Results);
    }

    private static async Task WaitForDisconnectAsync(FlintClient client, CancellationToken ct)
    {
        while (client.State == ConnectionState.Connected)
        {
            ct.ThrowIfCancellationRequested();
            await Task.Delay(25, ct);
        }
    }
}
