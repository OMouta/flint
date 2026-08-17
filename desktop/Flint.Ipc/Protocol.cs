using System.Text.Json;
using System.Text.Json.Nodes;
using System.Text.Json.Serialization;

namespace Flint.Ipc;

/// <summary>
/// The wire contract, mirroring <c>flint-proto</c>. The Rust side owns the shape; these types
/// exist to read and write it.
/// </summary>
/// <remarks>
/// Serialization settings live in <see cref="Protocol.Json"/> and are what make the property
/// names line up. Changing them silently breaks the contract, so both sides have tests
/// asserting the exact JSON.
/// </remarks>
public static class Protocol
{
    /// <summary>Protocol version this client speaks.</summary>
    public const uint Version = 1;

    /// <summary>Pipe name, without the <c>\\.\pipe\</c> prefix that .NET adds itself.</summary>
    public const string PipeName = "flint-core";

    internal static readonly JsonSerializerOptions Json = new()
    {
        PropertyNamingPolicy = JsonNamingPolicy.SnakeCaseLower,
        DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull,
        Converters = { new JsonStringEnumConverter(JsonNamingPolicy.SnakeCaseLower) },
    };
}

/// <summary>First message the client sends.</summary>
public sealed record ClientHello
{
    public required uint ProtocolVersion { get; init; }
    public required string ClientName { get; init; }
    public required string ClientVersion { get; init; }
}

/// <summary>The core's answer to <see cref="ClientHello"/>.</summary>
[JsonPolymorphic(TypeDiscriminatorPropertyName = "type")]
[JsonDerivedType(typeof(ServerHelloAccepted), "accepted")]
[JsonDerivedType(typeof(ServerHelloRejected), "rejected")]
public abstract record ServerHello;

public sealed record ServerHelloAccepted : ServerHello
{
    /// <summary>The version both sides agreed on, which may be older than the core's own.</summary>
    public required uint ProtocolVersion { get; init; }
    public required string CoreVersion { get; init; }
}

public sealed record ServerHelloRejected : ServerHello
{
    public required ProtocolError Error { get; init; }
}

/// <summary>Anything the client sends after a successful handshake.</summary>
[JsonPolymorphic(TypeDiscriminatorPropertyName = "type")]
[JsonDerivedType(typeof(RequestMessage), "request")]
[JsonDerivedType(typeof(CancelMessage), "cancel")]
public abstract record ClientMessage
{
    public required ulong Id { get; init; }
}

public sealed record RequestMessage : ClientMessage
{
    public required string Method { get; init; }
    public JsonNode? Params { get; init; }
}

public sealed record CancelMessage : ClientMessage;

/// <summary>Anything the core sends after a successful handshake.</summary>
[JsonPolymorphic(TypeDiscriminatorPropertyName = "type")]
[JsonDerivedType(typeof(ResponseMessage), "response")]
[JsonDerivedType(typeof(ErrorMessage), "error")]
[JsonDerivedType(typeof(EventMessage), "event")]
[JsonDerivedType(typeof(CompletedMessage), "completed")]
public abstract record ServerMessage
{
    public required ulong Id { get; init; }
}

public sealed record ResponseMessage : ServerMessage
{
    public JsonElement Result { get; init; }
}

public sealed record ErrorMessage : ServerMessage
{
    public required ProtocolError Error { get; init; }
}

public sealed record EventMessage : ServerMessage
{
    public JsonElement Payload { get; init; }
}

public sealed record CompletedMessage : ServerMessage;

/// <summary>A structured failure from the core.</summary>
public sealed record ProtocolError
{
    public required ErrorCode Code { get; init; }
    public required string Message { get; init; }

    /// <summary>Machine-readable context, present only for codes that carry specifics.</summary>
    public JsonElement? Detail { get; init; }
}

/// <summary>
/// Machine-readable failure categories. Mirrors the Rust enum; an unknown value from a newer
/// core fails to deserialize rather than being silently misread.
/// </summary>
public enum ErrorCode
{
    UnsupportedProtocolVersion,
    MalformedMessage,
    UnknownMethod,
    InvalidParams,
    Cancelled,
    PermissionDenied,
    Unavailable,
    Internal,
}
