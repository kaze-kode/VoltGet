// SPDX-License-Identifier: AGPL-3.0-only
//! Native Messaging framing: a 32-bit length in native byte order, then UTF-8
//! JSON. The same framing is used on the host↔app pipe so the host can relay
//! bytes it has validated without re-encoding them.

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::MAX_FRAME_BYTES;

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("frame of {0} bytes exceeds the {MAX_FRAME_BYTES} byte limit")]
    TooLarge(usize),
    #[error("empty frame")]
    Empty,
    #[error("stream ended inside a frame")]
    Truncated,
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// Read one frame. `Ok(None)` is a clean end of stream between frames.
///
/// The length is checked against the cap before any buffer is allocated, so a
/// claimed 4 GiB frame costs four bytes of reading, not four gigabytes of RAM.
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> Result<Option<Vec<u8>>, FrameError> {
    let mut len = [0u8; 4];
    let mut got = 0;
    while got < 4 {
        let n = r.read(&mut len[got..]).await?;
        if n == 0 {
            return if got == 0 {
                Ok(None)
            } else {
                Err(FrameError::Truncated)
            };
        }
        got += n;
    }
    let len = u32::from_ne_bytes(len) as usize;
    if len == 0 {
        return Err(FrameError::Empty);
    }
    if len > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge(len));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            FrameError::Truncated
        } else {
            FrameError::Io(e)
        }
    })?;
    Ok(Some(buf))
}

/// Write one frame and flush it.
pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, payload: &[u8]) -> Result<(), FrameError> {
    if payload.is_empty() {
        return Err(FrameError::Empty);
    }
    if payload.len() > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge(payload.len()));
    }
    let len = (payload.len() as u32).to_ne_bytes();
    w.write_all(&len).await?;
    w.write_all(payload).await?;
    w.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn round_trips_a_frame() {
        let (mut a, mut b) = tokio::io::duplex(64);
        write_frame(&mut a, br#"{"v":1}"#).await.unwrap();
        drop(a);
        assert_eq!(read_frame(&mut b).await.unwrap().unwrap(), br#"{"v":1}"#);
        assert!(read_frame(&mut b).await.unwrap().is_none(), "clean EOF after the frame");
    }

    #[tokio::test]
    async fn refuses_an_oversized_length_without_allocating_it() {
        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&u32::MAX.to_ne_bytes()).await.unwrap();
        match read_frame(&mut b).await {
            Err(FrameError::TooLarge(n)) => assert_eq!(n, u32::MAX as usize),
            other => panic!("expected TooLarge, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_stream_ending_mid_frame_is_an_error_not_an_empty_message() {
        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&10u32.to_ne_bytes()).await.unwrap();
        a.write_all(b"abc").await.unwrap();
        drop(a);
        assert!(matches!(read_frame(&mut b).await, Err(FrameError::Truncated)));

        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&[1, 0]).await.unwrap();
        drop(a);
        assert!(matches!(read_frame(&mut b).await, Err(FrameError::Truncated)));
    }

    #[tokio::test]
    async fn empty_frames_are_refused_both_ways() {
        let (mut a, mut b) = tokio::io::duplex(64);
        assert!(matches!(write_frame(&mut a, b"").await, Err(FrameError::Empty)));
        a.write_all(&0u32.to_ne_bytes()).await.unwrap();
        assert!(matches!(read_frame(&mut b).await, Err(FrameError::Empty)));
    }
}
