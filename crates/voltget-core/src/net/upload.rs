// SPDX-License-Identifier: AGPL-3.0-only
//! A request body read a chunk at a time: what an upload sends (K9 a).
//!
//! The body holds one chunk at most, never the file. Its length is known
//! before it starts, so `Content-Length` goes out and no server is made to
//! take chunked encoding. It is never rewound: a request that fails is sent
//! again by its caller, from the file, at the offset the caller still needs.
//! The transport does not decide what was delivered.

use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::{Bytes, BytesMut};
use http_body_util::Full;
use hyper::body::{Body, Frame, SizeHint};
use tokio::io::{AsyncRead, AsyncSeekExt, ReadBuf};

/// How much of the file one read takes, and so the most the body holds.
pub const UPLOAD_CHUNK: usize = 256 * 1024;

/// The bytes of an upload, read as the connection takes them.
pub struct UploadBody {
    reader: Pin<Box<dyn AsyncRead + Send>>,
    len: u64,
    remaining: u64,
    chunk: usize,
    /// Bytes handed to the connection. For a speed reading only: what the
    /// provider confirmed is what was uploaded, and this is not that.
    sent: Arc<AtomicU64>,
    /// The caller's cancel flag, as a download's.
    cancel: Arc<AtomicBool>,
    /// Set by the transport when nothing more of this body may go out: the
    /// request failed, was given up, or was answered and the answer read.
    abort: Arc<AtomicBool>,
}

impl UploadBody {
    /// `len` bytes from `reader`. Fewer is an error; more are never read.
    pub fn new(reader: impl AsyncRead + Send + 'static, len: u64) -> Self {
        Self {
            reader: Box::pin(reader),
            len,
            remaining: len,
            chunk: UPLOAD_CHUNK,
            sent: Arc::default(),
            cancel: Arc::default(),
            abort: Arc::default(),
        }
    }

    /// `len` bytes of the file at `path`, from `offset`. Opened afresh for
    /// each request, which is how a retry starts again from the file.
    pub async fn from_file(path: &Path, offset: u64, len: u64) -> io::Result<Self> {
        let mut file = tokio::fs::File::open(path).await?;
        let size = file.metadata().await?.len();
        if offset.checked_add(len).is_none_or(|end| end > size) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "the part asked for runs past the end of the file"));
        }
        file.seek(io::SeekFrom::Start(offset)).await?;
        Ok(Self::new(file, len))
    }

    /// Read at most `bytes` at a time.
    pub fn chunk(mut self, bytes: usize) -> Self {
        self.chunk = bytes.max(1);
        self
    }

    /// Stop the body (and with it the request) when `flag` is set.
    pub fn cancel_with(mut self, flag: Arc<AtomicBool>) -> Self {
        self.cancel = flag;
        self
    }

    /// The length declared for the whole body.
    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Bytes handed to the connection so far, live.
    pub fn sent(&self) -> Arc<AtomicU64> {
        self.sent.clone()
    }

    pub(crate) fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }

    pub(crate) fn abort_flag(&self) -> Arc<AtomicBool> {
        self.abort.clone()
    }
}

impl Body for UploadBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        let this = self.get_mut();
        if this.remaining == 0 {
            return Poll::Ready(None);
        }
        if this.cancel.load(Ordering::Acquire) || this.abort.load(Ordering::Acquire) {
            return Poll::Ready(Some(Err(io::Error::new(io::ErrorKind::Interrupted, "the upload was stopped"))));
        }
        let want = this.remaining.min(this.chunk as u64) as usize;
        let mut buf = BytesMut::zeroed(want);
        let mut read = ReadBuf::new(&mut buf);
        match this.reader.as_mut().poll_read(cx, &mut read) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(e)) => Poll::Ready(Some(Err(e))),
            Poll::Ready(Ok(())) => {
                let n = read.filled().len();
                if n == 0 {
                    return Poll::Ready(Some(Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the file ended before the length the upload declared"))));
                }
                buf.truncate(n);
                this.remaining -= n as u64;
                this.sent.fetch_add(n as u64, Ordering::Relaxed);
                Poll::Ready(Some(Ok(Frame::data(buf.freeze()))))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}

/// What a pooled connection's requests carry: a body in memory, or an upload.
pub(crate) enum ReqBody {
    Full(Full<Bytes>),
    Upload(UploadBody),
}

impl Body for ReqBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        match self.get_mut() {
            ReqBody::Full(b) => Pin::new(b).poll_frame(cx).map_err(|never| match never {}),
            ReqBody::Upload(b) => Pin::new(b).poll_frame(cx),
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            ReqBody::Full(b) => b.is_end_stream(),
            ReqBody::Upload(b) => b.is_end_stream(),
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            ReqBody::Full(b) => b.size_hint(),
            ReqBody::Upload(b) => b.size_hint(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    /// Every frame, as the connection would take them.
    async fn frames(mut body: UploadBody) -> (Vec<Bytes>, Option<io::Error>) {
        let mut got = Vec::new();
        while let Some(f) = body.frame().await {
            match f {
                Ok(f) => got.push(f.into_data().unwrap()),
                Err(e) => return (got, Some(e)),
            }
        }
        (got, None)
    }

    #[tokio::test]
    async fn a_body_is_read_a_bounded_chunk_at_a_time_to_its_declared_length() {
        let data: Vec<u8> = (0..1_000_000u32).map(|i| (i % 251) as u8).collect();
        let body = UploadBody::new(std::io::Cursor::new(data.clone()), data.len() as u64).chunk(64 * 1024);
        assert_eq!(body.size_hint().exact(), Some(data.len() as u64), "the length is known before it starts");
        let sent = body.sent();
        let (got, err) = frames(body).await;
        assert!(err.is_none());
        assert!(got.iter().all(|f| f.len() <= 64 * 1024), "no frame larger than a chunk");
        assert_eq!(got.concat(), data);
        assert_eq!(sent.load(Ordering::Relaxed), data.len() as u64);
    }

    #[tokio::test]
    async fn a_source_shorter_than_declared_is_an_error_and_a_longer_one_is_cut() {
        let (got, err) = frames(UploadBody::new(std::io::Cursor::new(vec![7u8; 1000]), 1500)).await;
        assert_eq!(got.concat().len(), 1000);
        assert_eq!(err.expect("short").kind(), io::ErrorKind::UnexpectedEof);
        let (got, err) = frames(UploadBody::new(std::io::Cursor::new(vec![7u8; 1000]), 600)).await;
        assert!(err.is_none());
        assert_eq!(got.concat().len(), 600, "never more than declared");
    }

    #[tokio::test]
    async fn cancel_and_abort_stop_the_body() {
        for which in ["cancel", "abort"] {
            let flag = Arc::new(AtomicBool::new(false));
            let mut body = UploadBody::new(std::io::Cursor::new(vec![1u8; 100_000]), 100_000).chunk(10_000).cancel_with(flag.clone());
            let abort = body.abort_flag();
            assert!(body.frame().await.unwrap().is_ok());
            if which == "cancel" { flag.store(true, Ordering::Release) } else { abort.store(true, Ordering::Release) }
            let e = body.frame().await.unwrap().expect_err(which);
            assert_eq!(e.kind(), io::ErrorKind::Interrupted, "{which}");
            assert_eq!(body.sent().load(Ordering::Relaxed), 10_000, "{which}: nothing more went out");
        }
    }

    #[tokio::test]
    async fn a_file_part_is_read_from_its_offset_and_never_past_the_end() {
        let dir = std::env::temp_dir().join(format!("voltget-upload-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("part.bin");
        let data: Vec<u8> = (0..10_000u32).map(|i| (i % 253) as u8).collect();
        std::fs::write(&path, &data).unwrap();
        let (got, err) = frames(UploadBody::from_file(&path, 3000, 4000).await.unwrap().chunk(1024)).await;
        assert!(err.is_none());
        assert_eq!(got.concat(), data[3000..7000]);
        assert!(UploadBody::from_file(&path, 9000, 1001).await.is_err(), "past the end is refused before anything is sent");
        assert!(UploadBody::from_file(&path, u64::MAX, 2).await.is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
