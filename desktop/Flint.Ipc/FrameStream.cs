using System.Buffers.Binary;

namespace Flint.Ipc;

/// <summary>
/// Length-prefixed framing: a little-endian <c>uint</c> byte count followed by that many bytes
/// of JSON. Must stay byte-for-byte identical to the Rust side.
/// </summary>
internal static class FrameStream
{
    /// <summary>Largest frame either side will accept.</summary>
    public const uint MaxFrameBytes = 8 * 1024 * 1024;

    /// <summary>
    /// Reads one frame, or <c>null</c> if the peer closed the connection cleanly.
    /// </summary>
    public static async Task<byte[]?> ReadFrameAsync(Stream stream, CancellationToken ct)
    {
        var header = new byte[4];
        if (!await ReadExactlyAsync(stream, header, ct).ConfigureAwait(false))
        {
            return null;
        }

        var size = BinaryPrimitives.ReadUInt32LittleEndian(header);
        if (size > MaxFrameBytes)
        {
            throw new FlintProtocolException(
                $"the core announced a {size} byte frame, above the {MaxFrameBytes} byte limit");
        }

        var payload = new byte[size];
        // A frame that starts but does not finish means the peer vanished mid-message.
        return await ReadExactlyAsync(stream, payload, ct).ConfigureAwait(false) ? payload : null;
    }

    public static async Task WriteFrameAsync(Stream stream, byte[] payload, CancellationToken ct)
    {
        if (payload.Length > MaxFrameBytes)
        {
            throw new FlintProtocolException(
                $"refusing to send a {payload.Length} byte frame, above the {MaxFrameBytes} byte limit");
        }

        var header = new byte[4];
        BinaryPrimitives.WriteUInt32LittleEndian(header, (uint)payload.Length);

        await stream.WriteAsync(header, ct).ConfigureAwait(false);
        await stream.WriteAsync(payload, ct).ConfigureAwait(false);
        await stream.FlushAsync(ct).ConfigureAwait(false);
    }

    /// <summary>
    /// Fills <paramref name="buffer"/>, returning false if the stream ended first.
    /// </summary>
    private static async Task<bool> ReadExactlyAsync(
        Stream stream,
        byte[] buffer,
        CancellationToken ct)
    {
        var offset = 0;
        while (offset < buffer.Length)
        {
            var read = await stream
                .ReadAsync(buffer.AsMemory(offset), ct)
                .ConfigureAwait(false);

            if (read == 0)
            {
                return false;
            }

            offset += read;
        }

        return true;
    }
}
