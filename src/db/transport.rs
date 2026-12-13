use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

// Tiberius flushes Attention before it starts decoding the acknowledgment.
// Track the underlying flush so a read failure can be distinguished from a
// send failure even when TLS encrypts the packet.
pub(super) struct FlushTracked<S> {
    inner: S,
    flushed: Arc<AtomicBool>,
}

impl<S> FlushTracked<S> {
    pub(super) fn new(inner: S, flushed: Arc<AtomicBool>) -> Self {
        Self { inner, flushed }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for FlushTracked<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for FlushTracked<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.inner).poll_flush(cx);
        if matches!(result, Poll::Ready(Ok(()))) {
            self.flushed.store(true, Ordering::Relaxed);
        }
        result
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn flags_a_completed_flush() {
        let (writer, _reader) = tokio::io::duplex(16);
        let flushed = Arc::new(AtomicBool::new(false));
        let mut writer = FlushTracked::new(writer, Arc::clone(&flushed));

        writer.write_all(b"attention").await.expect("write");
        assert!(!flushed.load(Ordering::Relaxed));
        writer.flush().await.expect("flush");
        assert!(flushed.load(Ordering::Relaxed));
    }
}
