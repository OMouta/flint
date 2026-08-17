//! Length-prefixed framing.
//!
//! Wire format is documented in [`flint_proto::ipc`]: a little-endian `u32` byte count
//! followed by that many bytes of JSON.

use std::io::ErrorKind;

use flint_proto::ipc::MAX_FRAME_BYTES;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("frame of {size} bytes exceeds the {MAX_FRAME_BYTES} byte limit")]
    TooLarge { size: u64 },

    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Reads one frame, or `Ok(None)` if the peer closed the connection cleanly.
///
/// The length is validated before allocating, so a corrupt or hostile prefix cannot make the
/// core reserve an arbitrary buffer.
pub async fn read_frame<R>(reader: &mut R) -> Result<Option<Vec<u8>>, FrameError>
where
    R: AsyncRead + Unpin,
{
    let mut length = [0u8; 4];
    match reader.read_exact(&mut length).await {
        Ok(_) => {}
        Err(error) if is_disconnect(&error) => return Ok(None),
        Err(error) => return Err(error.into()),
    }

    let size = u32::from_le_bytes(length);
    if size > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge {
            size: u64::from(size),
        });
    }

    let mut payload = vec![0u8; size as usize];
    match reader.read_exact(&mut payload).await {
        Ok(_) => Ok(Some(payload)),
        // A truncated frame is a disconnect mid-message, not a protocol violation worth
        // reporting to the peer that already left.
        Err(error) if is_disconnect(&error) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Writes one frame and flushes it.
pub async fn write_frame<W>(writer: &mut W, payload: &[u8]) -> Result<(), FrameError>
where
    W: AsyncWrite + Unpin,
{
    let size = u64::try_from(payload.len()).unwrap_or(u64::MAX);
    if size > u64::from(MAX_FRAME_BYTES) {
        return Err(FrameError::TooLarge { size });
    }

    // The cast is safe: the check above bounds size well below u32::MAX.
    writer.write_all(&(size as u32).to_le_bytes()).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;

    Ok(())
}

/// Whether an error means "the peer is gone" rather than "something went wrong".
///
/// Windows named pipes report a closed peer several different ways depending on timing.
fn is_disconnect(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::UnexpectedEof | ErrorKind::BrokenPipe | ErrorKind::ConnectionReset
    )
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_frame_survives_a_round_trip() {
        let (mut client, mut server) = tokio::io::duplex(1024);

        write_frame(&mut client, b"hello")
            .await
            .expect("should write");

        let received = read_frame(&mut server)
            .await
            .expect("should read")
            .expect("should not be end of stream");
        assert_eq!(received, b"hello");
    }

    #[tokio::test]
    async fn an_empty_frame_is_valid() {
        let (mut client, mut server) = tokio::io::duplex(1024);

        write_frame(&mut client, b"").await.expect("should write");

        let received = read_frame(&mut server)
            .await
            .expect("should read")
            .expect("should not be end of stream");
        assert!(received.is_empty());
    }

    #[tokio::test]
    async fn a_closed_connection_reads_as_end_of_stream() {
        let (client, mut server) = tokio::io::duplex(1024);
        drop(client);

        assert!(
            read_frame(&mut server)
                .await
                .expect("should read")
                .is_none()
        );
    }

    #[tokio::test]
    async fn an_oversized_length_prefix_is_refused_without_allocating() {
        let (mut client, mut server) = tokio::io::duplex(1024);

        let bogus = MAX_FRAME_BYTES + 1;
        tokio::io::AsyncWriteExt::write_all(&mut client, &bogus.to_le_bytes())
            .await
            .expect("should write the prefix");

        assert!(matches!(
            read_frame(&mut server).await,
            Err(FrameError::TooLarge { .. })
        ));
    }

    #[tokio::test]
    async fn a_truncated_frame_reads_as_end_of_stream() {
        let (mut client, mut server) = tokio::io::duplex(1024);

        // Claims eight bytes, sends three, then hangs up.
        tokio::io::AsyncWriteExt::write_all(&mut client, &8u32.to_le_bytes())
            .await
            .expect("should write the prefix");
        tokio::io::AsyncWriteExt::write_all(&mut client, b"abc")
            .await
            .expect("should write a partial body");
        drop(client);

        assert!(
            read_frame(&mut server)
                .await
                .expect("should read")
                .is_none()
        );
    }
}
