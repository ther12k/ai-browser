use std::time::Duration;

use serde::{de::DeserializeOwned, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Hard cap (4 MiB) preventing a compromised renderer from exhausting host shell memory.
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Deadline for completing a frame once its first byte has
/// arrived (ADR-0097). Legitimate peers write one frame in a
/// single write (ADR-0087) over loopback, so 5s is generous;
/// a peer that starts a frame and then stalls (slow-loris)
/// is disconnected instead of holding the reader loop — and
/// every pending RPC behind it — forever. Idle connections
/// are unaffected: the first byte may wait indefinitely.
pub const FRAME_COMPLETION_DEADLINE: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum FramingError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("IPC frame size {0} exceeds MAX_FRAME_BYTES ({MAX_FRAME_BYTES})")]
    FrameTooLarge(usize),
    #[error("IPC frame payload is empty")]
    EmptyFrame,
    #[error("IPC frame payload has {0} trailing bytes after the message")]
    TrailingBytes(usize),
    #[error("IPC frame did not complete within {0:?} of its first byte")]
    FrameDeadlineExceeded(Duration),
    #[error("postcard codec error: {0}")]
    Codec(#[from] postcard::Error),
}

pub async fn write_frame<W, T>(writer: &mut W, msg: &T) -> Result<(), FramingError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let bytes = postcard::to_stdvec(msg)?;
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(FramingError::FrameTooLarge(bytes.len()));
    }
    // One write for header + payload (ADR-0087): the IPC
    // channel is a TCP loopback socket without
    // TCP_NODELAY, so a separate 4-byte header write is a
    // small segment that Nagle then holds the payload
    // behind until the peer's delayed ACK fires (~40ms
    // on Linux). That transport stall, not hit-testing,
    // was the ~41ms release-CI snapshot p95 on 10-24-tag
    // corpus fixtures. The wire format is unchanged.
    let mut frame = Vec::with_capacity(4 + bytes.len());
    frame.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    frame.extend_from_slice(&bytes);
    writer.write_all(&frame).await?;
    writer.flush().await?;
    Ok(())
}

/// Decode one frame payload fail-closed: empty payloads and
/// trailing bytes after the message are refused, so a frame
/// cannot smuggle a second interpretation past the decoder.
fn decode_payload<T: DeserializeOwned>(payload: &[u8]) -> Result<T, FramingError> {
    if payload.is_empty() {
        return Err(FramingError::EmptyFrame);
    }
    let (msg, rest) = postcard::take_from_bytes::<T>(payload)?;
    if !rest.is_empty() {
        return Err(FramingError::TrailingBytes(rest.len()));
    }
    Ok(msg)
}

async fn read_frame_body<R, T>(reader: &mut R, first: u8) -> Result<T, FramingError>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let mut len_buf = [first, 0, 0, 0];
    reader.read_exact(&mut len_buf[1..]).await?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(FramingError::FrameTooLarge(len));
    }
    if len == 0 {
        return Err(FramingError::EmptyFrame);
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    decode_payload(&payload)
}

pub async fn read_frame<R, T>(reader: &mut R) -> Result<T, FramingError>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let mut first = [0u8; 1];
    reader.read_exact(&mut first).await?;
    read_frame_body(reader, first[0]).await
}

/// Like [`read_frame`], but once the first byte of a frame
/// arrives the rest must complete within `deadline`
/// (ADR-0097). The wait for the first byte is unbounded, so
/// an idle peer is never disconnected; a stalled partial
/// frame fails closed as
/// [`FramingError::FrameDeadlineExceeded`], which callers
/// treat exactly like any other framing error (disconnect +
/// drain pending).
pub async fn read_frame_with_deadline<R, T>(
    reader: &mut R,
    deadline: Duration,
) -> Result<T, FramingError>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let mut first = [0u8; 1];
    reader.read_exact(&mut first).await?;
    match tokio::time::timeout(deadline, read_frame_body(reader, first[0])).await {
        Ok(result) => result,
        Err(_elapsed) => Err(FramingError::FrameDeadlineExceeded(deadline)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    /// Writer that records how many `poll_write` calls a
    /// frame takes and the bytes each carries.
    #[derive(Default)]
    struct CountingWriter {
        writes: Vec<Vec<u8>>,
    }

    impl AsyncWrite for CountingWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.writes.push(buf.to_vec());
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn write_frame_is_one_write_with_unchanged_wire_format() {
        // ADR-0087 regression: header and payload must
        // leave in a single write, or Nagle + delayed ACK
        // stalls every request/response round trip by
        // ~40ms on the TCP loopback IPC channel. The
        // bytes on the wire stay length-prefixed postcard,
        // so read_frame and every peer are unaffected.
        let msg = ("snapshot".to_string(), 41u32);
        let mut writer = CountingWriter::default();
        write_frame(&mut writer, &msg).await.expect("write frame");
        assert_eq!(
            writer.writes.len(),
            1,
            "frame must be a single write, got {} writes",
            writer.writes.len()
        );
        let frame = &writer.writes[0];
        let payload = postcard::to_stdvec(&msg).expect("encode");
        assert_eq!(
            u32::from_le_bytes(frame[..4].try_into().expect("header")) as usize,
            payload.len()
        );
        assert_eq!(&frame[4..], payload.as_slice());

        let mut cursor = std::io::Cursor::new(frame.clone());
        let round_tripped: (String, u32) = read_frame(&mut cursor).await.expect("read frame");
        assert_eq!(round_tripped, msg);
    }

    #[tokio::test]
    async fn write_frame_oversized_payload_writes_nothing() {
        let msg = vec![0u8; MAX_FRAME_BYTES + 1];
        let mut writer = CountingWriter::default();
        let result = write_frame(&mut writer, &msg).await;
        assert!(matches!(result, Err(FramingError::FrameTooLarge(_))));
        assert!(writer.writes.is_empty(), "oversized frame must not write");
    }

    #[tokio::test]
    async fn read_frame_rejects_empty_and_trailing_payloads() {
        // Zero-length payload: typed refusal, not a codec error.
        let mut cursor = std::io::Cursor::new(0u32.to_le_bytes().to_vec());
        let result: Result<(String, u32), _> = read_frame(&mut cursor).await;
        assert!(matches!(result, Err(FramingError::EmptyFrame)));

        // Trailing bytes inside the payload refuse whole: the
        // frame cannot carry a second interpretation.
        let msg = ("snapshot".to_string(), 41u32);
        let mut payload = postcard::to_stdvec(&msg).expect("encode");
        payload.extend_from_slice(&[0xDE, 0xAD]);
        let mut frame = (payload.len() as u32).to_le_bytes().to_vec();
        frame.extend_from_slice(&payload);
        let mut cursor = std::io::Cursor::new(frame);
        let result: Result<(String, u32), _> = read_frame(&mut cursor).await;
        assert!(matches!(result, Err(FramingError::TrailingBytes(2))));
    }

    #[tokio::test]
    async fn read_frame_with_deadline_rejects_stalled_partial_frame() {
        // One byte arrives, then the peer stalls: the partial
        // frame must fail closed at the deadline instead of
        // holding the reader forever (ADR-0097).
        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer.write_all(&[0x10]).await.expect("first byte");
        let result: Result<(String, u32), _> =
            read_frame_with_deadline(&mut reader, Duration::from_millis(50)).await;
        assert!(matches!(
            result,
            Err(FramingError::FrameDeadlineExceeded(_))
        ));
        drop(writer);
    }

    #[tokio::test]
    async fn read_frame_with_deadline_accepts_complete_frame() {
        let msg = ("snapshot".to_string(), 41u32);
        let mut buf = Vec::new();
        write_frame(&mut buf, &msg).await.expect("write frame");
        let mut cursor = std::io::Cursor::new(buf);
        let round_tripped: (String, u32) =
            read_frame_with_deadline(&mut cursor, Duration::from_millis(50))
                .await
                .expect("complete frame within deadline");
        assert_eq!(round_tripped, msg);
    }
}
