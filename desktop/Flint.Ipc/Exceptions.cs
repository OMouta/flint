namespace Flint.Ipc;

/// <summary>Base for every failure this client raises.</summary>
public class FlintIpcException : Exception
{
    public FlintIpcException(string message)
        : base(message)
    {
    }

    public FlintIpcException(string message, Exception inner)
        : base(message, inner)
    {
    }
}

/// <summary>The core answered, and the answer was a structured failure.</summary>
public sealed class FlintCallException : FlintIpcException
{
    public FlintCallException(ProtocolError error)
        : base(error.Message)
    {
        Error = error;
    }

    public ProtocolError Error { get; }

    public ErrorCode Code => Error.Code;
}

/// <summary>
/// The connection dropped before the call finished.
/// </summary>
/// <remarks>
/// Retryable by nature: the client reconnects on its own, so the caller usually just needs to
/// try again rather than surface anything to the user (spec §32).
/// </remarks>
public sealed class FlintDisconnectedException : FlintIpcException
{
    public FlintDisconnectedException(string message)
        : base(message)
    {
    }
}

/// <summary>The peer sent something that does not fit the protocol.</summary>
public sealed class FlintProtocolException : FlintIpcException
{
    public FlintProtocolException(string message)
        : base(message)
    {
    }
}

/// <summary>
/// The core refused this client's protocol version. Retrying does not help until one side is
/// updated.
/// </summary>
public sealed class FlintIncompatibleException : FlintIpcException
{
    public FlintIncompatibleException(ProtocolError error)
        : base(error.Message)
    {
        Error = error;
    }

    public ProtocolError Error { get; }
}
