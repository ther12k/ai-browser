use serde::{de::DeserializeOwned, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Hard cap (4 MiB) preventing a compromised renderer from exhausting host shell memory.
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum FramingError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("IPC frame size {0} exceeds MAX_FRAME_BYTES ({MAX_FRAME_BYTES})")]
    FrameTooLarge(usize),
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

pub async fn read_frame<R, T>(reader: &mut R) -> Result<T, FramingError>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).await?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(FramingError::FrameTooLarge(len));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    Ok(postcard::from_bytes(&payload)?)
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
}
