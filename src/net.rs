//! Networking pieces shared by SMTP and IMAP: the accept loop with a
//! connection limit, and a line reader with a length limit and timeout.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufRead, AsyncBufReadExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::Semaphore;
use tracing::{debug, warn};

/// Binds a listener with a bigger accept backlog than Tokio's default (1024),
/// so a burst of thousands of connects isn't refused while we catch up.
pub fn bind(addr: SocketAddr) -> std::io::Result<TcpListener> {
    let socket = if addr.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    socket.set_reuseaddr(true)?;
    socket.bind(addr)?;
    socket.listen(8192)
}

/// Accepts connections forever, running `handler` on its own Tokio task for
/// each one.
///
/// A task per connection is cheap in Tokio: a task is a heap-allocated
/// state machine (hundreds of bytes to a few KB), not an OS thread with a
/// stack measured in MB. That's what makes 100k connections realistic.
///
/// `slots` caps concurrency. We take a permit *before* `accept()`, so when
/// we're full we simply stop accepting: new clients queue in the kernel's
/// backlog (natural backpressure) instead of us accepting and then dropping
/// them. The permit moves into the task and is released when it ends.
pub async fn serve<H, Fut>(
    listener: TcpListener,
    slots: Arc<Semaphore>,
    protocol: &'static str,
    handler: H,
) where
    H: Fn(TcpStream) -> Fut,
    Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    loop {
        let permit = Arc::clone(&slots)
            .acquire_owned()
            .await
            .expect("connection semaphore is never closed");

        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(err) => {
                // Usually EMFILE (out of file descriptors). Back off briefly
                // instead of spinning on the error.
                warn!(%protocol, %err, "accept failed");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        // Replies are small and latency-sensitive; don't let Nagle delay them.
        let _ = stream.set_nodelay(true);

        let session = handler(stream);
        tokio::spawn(async move {
            if let Err(err) = session.await {
                debug!(%protocol, %peer, %err, "session ended with error");
            }
            drop(permit);
        });
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LineError {
    #[error("connection closed")]
    Closed,
    #[error("line longer than {0} bytes")]
    TooLong(usize),
    #[error("timed out waiting for input")]
    Timeout,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Reads one line (up to and including `\n`) into `line`, which is cleared
/// first. Fails with `TooLong` instead of growing past `max` bytes.
///
/// We don't use `AsyncBufReadExt::read_line` because it has no limit: a
/// client that never sends `\n` could make us buffer gigabytes.
pub async fn read_line<R>(
    reader: &mut R,
    line: &mut Vec<u8>,
    max: usize,
    timeout: Duration,
) -> Result<(), LineError>
where
    R: AsyncBufRead + Unpin,
{
    line.clear();
    match tokio::time::timeout(timeout, read_line_inner(reader, line, max)).await {
        Ok(result) => result,
        Err(_elapsed) => Err(LineError::Timeout),
    }
}

async fn read_line_inner<R>(reader: &mut R, line: &mut Vec<u8>, max: usize) -> Result<(), LineError>
where
    R: AsyncBufRead + Unpin,
{
    loop {
        // `fill_buf` gives us whatever is already buffered (reading from the
        // socket only if the buffer is empty) without copying it.
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Err(LineError::Closed);
        }
        // `memchr` checks 16-32 bytes per CPU instruction (SIMD) instead of one
        // at a time. Profiling showed this search was ~60% of SMTP ingest CPU.
        let (chunk, found_newline) = match memchr::memchr(b'\n', available) {
            Some(i) => (&available[..=i], true),
            None => (available, false),
        };
        if line.len() + chunk.len() > max {
            return Err(LineError::TooLong(max));
        }
        line.extend_from_slice(chunk);
        let used = chunk.len();
        reader.consume(used); // tell the BufReader those bytes are taken
        if found_newline {
            return Ok(());
        }
    }
}

/// Strips a trailing `\r\n` (or a bare `\n`).
pub fn trim_crlf(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

/// After a big command or response, a reused buffer can be left holding a
/// large allocation. Idle connections are the common case (100k of them), so
/// give big buffers back to the allocator instead of keeping them per connection.
pub fn shrink_if_large(buf: &mut Vec<u8>, keep: usize) {
    if buf.capacity() > keep {
        buf.clear();
        buf.shrink_to(keep);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    const T: Duration = Duration::from_secs(1);

    #[tokio::test]
    async fn reads_lines_one_at_a_time() {
        let mut reader = BufReader::new(&b"HELO a\r\nQUIT\r\n"[..]);
        let mut line = Vec::new();
        read_line(&mut reader, &mut line, 100, T).await.unwrap();
        assert_eq!(line, b"HELO a\r\n");
        read_line(&mut reader, &mut line, 100, T).await.unwrap();
        assert_eq!(trim_crlf(&line), b"QUIT");
        assert!(matches!(
            read_line(&mut reader, &mut line, 100, T).await,
            Err(LineError::Closed)
        ));
    }

    #[tokio::test]
    async fn rejects_lines_over_the_limit() {
        // Tiny BufReader capacity so the line arrives in several chunks.
        let mut reader = BufReader::with_capacity(4, &b"0123456789\r\n"[..]);
        let mut line = Vec::new();
        let result = read_line(&mut reader, &mut line, 8, T).await;
        assert!(matches!(result, Err(LineError::TooLong(8))));
        assert!(line.len() <= 8);
    }

    #[tokio::test]
    async fn times_out_on_silent_clients() {
        let (_client, server) = tokio::io::duplex(64);
        let mut reader = BufReader::new(server);
        let mut line = Vec::new();
        let result = read_line(&mut reader, &mut line, 100, Duration::from_millis(20)).await;
        assert!(matches!(result, Err(LineError::Timeout)));
    }

    #[test]
    fn trims_line_endings() {
        assert_eq!(trim_crlf(b"a\r\n"), b"a");
        assert_eq!(trim_crlf(b"a\n"), b"a");
        assert_eq!(trim_crlf(b"a"), b"a");
    }
}
