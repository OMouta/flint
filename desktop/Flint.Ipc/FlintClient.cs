using System.Collections.Concurrent;
using System.IO.Pipes;
using System.Runtime.CompilerServices;
using System.Text.Json;
using System.Text.Json.Nodes;
using System.Threading.Channels;

namespace Flint.Ipc;

/// <summary>What the client is currently doing, for diagnostics (spec §23).</summary>
public enum ConnectionState
{
    Disconnected,
    Connecting,
    Connected,

    /// <summary>The core refused this client's protocol version.</summary>
    Incompatible,
}

/// <summary>Tuning for <see cref="FlintClient"/>.</summary>
public sealed record FlintClientOptions
{
    /// <summary>
    /// Points the client at a different core, matching the core's own override.
    /// </summary>
    /// <remarks>
    /// Both halves read the same variable so a test, or a second development instance, can run
    /// a complete Flint without touching the one already running.
    /// </remarks>
    public const string PipeNameEnvironmentVariable = "FLINT_PIPE_NAME";

    public string PipeName { get; init; } = Protocol.PipeName;
    public string ClientName { get; init; } = "flint-ui";
    public string ClientVersion { get; init; } = "0.1.0";

    /// <summary>First reconnect delay. Doubles up to <see cref="MaxRetryDelay"/>.</summary>
    public TimeSpan InitialRetryDelay { get; init; } = TimeSpan.FromMilliseconds(100);

    public TimeSpan MaxRetryDelay { get; init; } = TimeSpan.FromSeconds(5);

    /// <summary>How long a call waits for a live connection before giving up.</summary>
    public TimeSpan ConnectTimeout { get; init; } = TimeSpan.FromSeconds(10);

    /// <summary>Defaults, with <see cref="PipeNameEnvironmentVariable"/> applied if set.</summary>
    public static FlintClientOptions FromEnvironment()
    {
        var configured = Environment.GetEnvironmentVariable(PipeNameEnvironmentVariable);
        if (string.IsNullOrEmpty(configured))
        {
            return new FlintClientOptions();
        }

        // The core is configured with the full path; .NET wants just the name. Accepting both
        // keeps one variable meaning one thing on either side.
        const string prefix = @"\\.\pipe\";
        var name = configured.StartsWith(prefix, StringComparison.OrdinalIgnoreCase)
            ? configured[prefix.Length..]
            : configured;

        return new FlintClientOptions { PipeName = name };
    }
}

/// <summary>
/// Typed client for the Flint core.
/// </summary>
/// <remarks>
/// <para>
/// Owns a single connection and re-establishes it on its own, so callers never manage
/// connection state. The core restarting is an ordinary event, not an error the UI has to
/// handle (spec §10.1).
/// </para>
/// <para>
/// A plain call answers once. A subscription answers many times and ends with a completion.
/// Both share one id space and both can be cancelled.
/// </para>
/// </remarks>
public sealed class FlintClient : IAsyncDisposable
{
    private readonly FlintClientOptions _options;
    private readonly ConcurrentDictionary<ulong, IPendingCall> _pending = new();
    private readonly SemaphoreSlim _writeLock = new(1, 1);
    private readonly CancellationTokenSource _lifetime = new();
    private readonly Task _connectionLoop;

    private ulong _nextId;

    /// <summary>Completed whenever a connection is live; replaced on every disconnect.</summary>
    private volatile TaskCompletionSource<Stream> _connected =
        new(TaskCreationOptions.RunContinuationsAsynchronously);

    public FlintClient(FlintClientOptions? options = null)
    {
        _options = options ?? new FlintClientOptions();
        _connectionLoop = Task.Run(() => RunConnectionLoopAsync(_lifetime.Token));
    }

    /// <summary>Raised on every state transition. Handlers run on the connection thread.</summary>
    public event Action<ConnectionState>? StateChanged;

    public ConnectionState State { get; private set; } = ConnectionState.Disconnected;

    /// <summary>Version reported by the core, once connected.</summary>
    public string? CoreVersion { get; private set; }

    /// <summary>Calls <paramref name="method"/> and deserializes the single result.</summary>
    /// <exception cref="FlintCallException">The core returned a structured error.</exception>
    /// <exception cref="FlintDisconnectedException">The connection dropped mid-call.</exception>
    public async Task<TResult> InvokeAsync<TResult>(
        string method,
        object? parameters = null,
        CancellationToken ct = default)
    {
        var id = NextId();
        var call = new UnaryCall();
        _pending[id] = call;

        try
        {
            await SendRequestAsync(id, method, parameters, ct).ConfigureAwait(false);

            await using var _ = ct.Register(() => CancelRemote(id)).ConfigureAwait(false);
            var result = await call.Completion.Task.WaitAsync(ct).ConfigureAwait(false);

            return Deserialize<TResult>(result);
        }
        finally
        {
            _pending.TryRemove(id, out _);
        }
    }

    /// <summary>
    /// Calls <paramref name="method"/> and yields every event until the core completes it.
    /// </summary>
    /// <remarks>
    /// Abandoning the enumeration cancels the subscription on the core, so a closed palette
    /// stops costing work immediately.
    /// </remarks>
    public async IAsyncEnumerable<TEvent> SubscribeAsync<TEvent>(
        string method,
        object? parameters = null,
        [EnumeratorCancellation] CancellationToken ct = default)
    {
        var id = NextId();
        var call = new StreamingCall();
        _pending[id] = call;

        try
        {
            await SendRequestAsync(id, method, parameters, ct).ConfigureAwait(false);

            while (await call.Events.Reader.WaitToReadAsync(ct).ConfigureAwait(false))
            {
                while (call.Events.Reader.TryRead(out var payload))
                {
                    yield return Deserialize<TEvent>(payload);
                }
            }
        }
        finally
        {
            _pending.TryRemove(id, out _);
            CancelRemote(id);
        }
    }

    public async ValueTask DisposeAsync()
    {
        await _lifetime.CancelAsync().ConfigureAwait(false);

        try
        {
            await _connectionLoop.ConfigureAwait(false);
        }
        catch (OperationCanceledException)
        {
            // Expected: cancelling the lifetime is how the loop is asked to stop.
        }

        _lifetime.Dispose();
        _writeLock.Dispose();
    }

    private ulong NextId() => Interlocked.Increment(ref _nextId);

    private static TResult Deserialize<TResult>(JsonElement value)
    {
        var result = value.Deserialize<TResult>(Protocol.Json);
        if (result is null)
        {
            throw new FlintProtocolException(
                $"the core returned null where a {typeof(TResult).Name} was expected");
        }

        return result;
    }

    private async Task SendRequestAsync(
        ulong id,
        string method,
        object? parameters,
        CancellationToken ct)
    {
        var request = new RequestMessage
        {
            Id = id,
            Method = method,
            Params = parameters is null
                ? null
                : JsonSerializer.SerializeToNode(parameters, Protocol.Json),
        };

        await SendAsync(request, ct).ConfigureAwait(false);
    }

    /// <summary>
    /// Tells the core to stop work we no longer want. Failure is ignored on purpose: cancel is
    /// best effort, and if the connection is already gone the work died with it.
    /// </summary>
    private void CancelRemote(ulong id)
    {
        if (!_pending.ContainsKey(id) && _connected.Task.Status != TaskStatus.RanToCompletion)
        {
            return;
        }

        _ = Task.Run(async () =>
        {
            try
            {
                await SendAsync(new CancelMessage { Id = id }, CancellationToken.None)
                    .ConfigureAwait(false);
            }
            catch (Exception)
            {
                // Nothing to do: the request is already abandoned locally.
            }
        });
    }

    private async Task SendAsync(ClientMessage message, CancellationToken ct)
    {
        var stream = await WaitForConnectionAsync(ct).ConfigureAwait(false);
        var payload = JsonSerializer.SerializeToUtf8Bytes(message, Protocol.Json);

        await _writeLock.WaitAsync(ct).ConfigureAwait(false);
        try
        {
            await FrameStream.WriteFrameAsync(stream, payload, ct).ConfigureAwait(false);
        }
        catch (Exception exception) when (exception is IOException or ObjectDisposedException)
        {
            throw new FlintDisconnectedException("the connection dropped while sending");
        }
        finally
        {
            _writeLock.Release();
        }
    }

    private async Task<Stream> WaitForConnectionAsync(CancellationToken ct)
    {
        using var timeout = CancellationTokenSource.CreateLinkedTokenSource(ct, _lifetime.Token);
        timeout.CancelAfter(_options.ConnectTimeout);

        try
        {
            return await _connected.Task.WaitAsync(timeout.Token).ConfigureAwait(false);
        }
        catch (OperationCanceledException) when (!ct.IsCancellationRequested)
        {
            throw new FlintDisconnectedException(
                $"no connection to the Flint core within {_options.ConnectTimeout.TotalSeconds:0.#}s");
        }
    }

    /// <summary>Connects, serves, and reconnects until disposed.</summary>
    private async Task RunConnectionLoopAsync(CancellationToken ct)
    {
        var delay = _options.InitialRetryDelay;

        while (!ct.IsCancellationRequested)
        {
            try
            {
                SetState(ConnectionState.Connecting);
                await using var pipe = new NamedPipeClientStream(
                    ".",
                    _options.PipeName,
                    PipeDirection.InOut,
                    PipeOptions.Asynchronous);

                await pipe.ConnectAsync(ct).ConfigureAwait(false);

                var accepted = await HandshakeAsync(pipe, ct).ConfigureAwait(false);
                CoreVersion = accepted.CoreVersion;

                // A successful connection resets the backoff, so one bad restart does not leave
                // the client waiting seconds for every later attempt.
                delay = _options.InitialRetryDelay;

                _connected.TrySetResult(pipe);
                SetState(ConnectionState.Connected);

                await ReadLoopAsync(pipe, ct).ConfigureAwait(false);
            }
            catch (OperationCanceledException) when (ct.IsCancellationRequested)
            {
                break;
            }
            catch (FlintIncompatibleException exception)
            {
                // Keep retrying, slowly: the fix is an update on one side, which shows up as a
                // core restart rather than as anything this client can do.
                SetState(ConnectionState.Incompatible);
                FailPending(exception);
                delay = _options.MaxRetryDelay;
            }
            catch (Exception)
            {
                // Any other failure is a disconnect; the retry below is the whole response.
            }

            ResetConnection();

            try
            {
                await Task.Delay(delay, ct).ConfigureAwait(false);
            }
            catch (OperationCanceledException)
            {
                break;
            }

            delay = TimeSpan.FromMilliseconds(
                Math.Min(delay.TotalMilliseconds * 2, _options.MaxRetryDelay.TotalMilliseconds));
        }

        ResetConnection();
    }

    private async Task<ServerHelloAccepted> HandshakeAsync(Stream stream, CancellationToken ct)
    {
        var hello = new ClientHello
        {
            ProtocolVersion = Protocol.Version,
            ClientName = _options.ClientName,
            ClientVersion = _options.ClientVersion,
        };

        var payload = JsonSerializer.SerializeToUtf8Bytes(hello, Protocol.Json);
        await FrameStream.WriteFrameAsync(stream, payload, ct).ConfigureAwait(false);

        var frame = await FrameStream.ReadFrameAsync(stream, ct).ConfigureAwait(false)
            ?? throw new FlintDisconnectedException("the core closed the connection during the handshake");

        var answer = JsonSerializer.Deserialize<ServerHello>(frame, Protocol.Json)
            ?? throw new FlintProtocolException("the core sent an empty handshake reply");

        return answer switch
        {
            ServerHelloAccepted accepted => accepted,
            ServerHelloRejected rejected => throw Rejected(rejected.Error),
            _ => throw new FlintProtocolException($"unexpected handshake reply: {answer.GetType().Name}"),
        };
    }

    private static FlintIpcException Rejected(ProtocolError error) =>
        error.Code == ErrorCode.UnsupportedProtocolVersion
            ? new FlintIncompatibleException(error)
            : new FlintCallException(error);

    private async Task ReadLoopAsync(Stream stream, CancellationToken ct)
    {
        while (!ct.IsCancellationRequested)
        {
            var frame = await FrameStream.ReadFrameAsync(stream, ct).ConfigureAwait(false);
            if (frame is null)
            {
                return;
            }

            var message = JsonSerializer.Deserialize<ServerMessage>(frame, Protocol.Json);
            if (message is null)
            {
                continue;
            }

            if (!_pending.TryGetValue(message.Id, out var call))
            {
                // A late answer to something already abandoned. Expected after a cancel.
                continue;
            }

            switch (message)
            {
                case ResponseMessage response:
                    call.Complete(response.Result);
                    break;
                case EventMessage e:
                    call.Publish(e.Payload);
                    break;
                case CompletedMessage:
                    call.Finish();
                    break;
                case ErrorMessage error:
                    call.Fail(new FlintCallException(error.Error));
                    break;
            }
        }
    }

    /// <summary>Drops the current connection and fails everything waiting on it.</summary>
    private void ResetConnection()
    {
        _connected = new TaskCompletionSource<Stream>(TaskCreationOptions.RunContinuationsAsynchronously);
        SetState(ConnectionState.Disconnected);
        FailPending(new FlintDisconnectedException("the connection to the Flint core dropped"));
    }

    private void FailPending(FlintIpcException reason)
    {
        foreach (var (id, call) in _pending)
        {
            call.Fail(reason);
            _pending.TryRemove(id, out _);
        }
    }

    private void SetState(ConnectionState state)
    {
        if (State == state)
        {
            return;
        }

        State = state;
        StateChanged?.Invoke(state);
    }

    /// <summary>One in-flight call, unary or streaming.</summary>
    private interface IPendingCall
    {
        void Complete(JsonElement result);

        void Publish(JsonElement payload);

        void Finish();

        void Fail(Exception error);
    }

    private sealed class UnaryCall : IPendingCall
    {
        public TaskCompletionSource<JsonElement> Completion { get; } =
            new(TaskCreationOptions.RunContinuationsAsynchronously);

        public void Complete(JsonElement result) => Completion.TrySetResult(result);

        public void Publish(JsonElement payload) =>
            Fail(new FlintProtocolException("the core streamed events for a plain call"));

        public void Finish() =>
            Fail(new FlintProtocolException("the core completed a plain call without a result"));

        public void Fail(Exception error) => Completion.TrySetException(error);
    }

    private sealed class StreamingCall : IPendingCall
    {
        public Channel<JsonElement> Events { get; } = Channel.CreateUnbounded<JsonElement>();

        public void Complete(JsonElement result) =>
            Fail(new FlintProtocolException("the core answered a subscription with a plain result"));

        public void Publish(JsonElement payload) => Events.Writer.TryWrite(payload);

        public void Finish() => Events.Writer.TryComplete();

        public void Fail(Exception error) => Events.Writer.TryComplete(error);
    }
}
