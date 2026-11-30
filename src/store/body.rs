//! Message bodies: small ones live in RAM, big ones in a spool file on disk.
//! Both directions move big bodies in 64 KB chunks, so a 5 MB message never
//! sits whole in memory, whether it's arriving (SMTP) or leaving (IMAP).
//!
//! ```text
//! SMTP DATA lines ─► Spool ─┬─ total <= threshold ─► Body::Memory (one Bytes buffer)
//!                           └─ total >  threshold ─► Body::Disk   (64 KB chunk writes)
//!
//! IMAP FETCH ◄─ Body::write_to ─┬─ Memory: write straight from the shared buffer
//!                               └─ Disk:   read 64 KB, send it, repeat
//! ```

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt; // read_exact_at: positional reads (Linux/macOS)
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::Semaphore;

/// Size of one disk read/write. Big enough that per-chunk costs (a syscall
/// and a hop to Tokio's blocking thread pool) are small next to copying the
/// bytes, and small enough that thousands of streams fit in a little RAM.
pub const CHUNK_SIZE: usize = 64 * 1024;

/// Bytes currently held in spool files (reported by XSTATS).
pub static SPOOLED_BYTES: AtomicU64 = AtomicU64::new(0);

/// A stored message's bytes plus the two sizes IMAP needs.
/// Cloning is cheap: it copies a pointer and bumps a reference count.
#[derive(Debug, Clone)]
pub struct Body {
    len: u64,
    /// Length of the header section (up to and including the first blank line).
    header_len: u64,
    data: Data,
}

#[derive(Debug, Clone)]
enum Data {
    Memory(Bytes),
    Disk(Arc<SpoolFile>),
}

/// A spool file. It is created already deleted (it has no name on disk), so
/// the kernel frees its space when the last handle closes, i.e. when the last
/// `Arc<SpoolFile>` is dropped or the process exits. No cleanup code, and
/// nothing left behind after a crash.
#[derive(Debug)]
struct SpoolFile {
    file: File,
    len: u64,
}

impl Drop for SpoolFile {
    fn drop(&mut self) {
        SPOOLED_BYTES.fetch_sub(self.len, Ordering::Relaxed);
    }
}

impl Body {
    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn header_len(&self) -> u64 {
        self.header_len
    }

    pub fn is_on_disk(&self) -> bool {
        matches!(self.data, Data::Disk(_))
    }

    /// The in-memory buffer, if the body is in RAM.
    pub fn as_memory(&self) -> Option<&Bytes> {
        match &self.data {
            Data::Memory(bytes) => Some(bytes),
            Data::Disk(_) => None,
        }
    }

    /// Writes the first `len` bytes (the whole body, or just the header) to `out`.
    ///
    /// Disk bodies are sent one 64 KB chunk at a time, so each stream holds
    /// at most one chunk in RAM. `disk_streams` caps how many disk streams run
    /// at once: a global memory budget of `permits × 64 KB`. Extra readers
    /// wait their turn instead of growing memory (backpressure).
    pub async fn write_to<W>(
        &self,
        out: &mut W,
        len: u64,
        disk_streams: &Semaphore,
    ) -> io::Result<()>
    where
        W: AsyncWrite + Unpin,
    {
        let len = len.min(self.len);
        let spool = match &self.data {
            // Already in RAM: hand the shared bytes straight to the socket. No copy.
            Data::Memory(bytes) => return out.write_all(&bytes[..len as usize]).await,
            Data::Disk(spool) => spool,
        };

        let _permit = disk_streams.acquire().await.map_err(io::Error::other)?;
        let mut chunk = Vec::with_capacity(CHUNK_SIZE.min(len as usize));
        let mut offset = 0;
        while offset < len {
            let n = (len - offset).min(CHUNK_SIZE as u64) as usize;
            chunk.resize(n, 0);
            let spool = Arc::clone(spool);
            // Reading a file blocks the thread, and the #1 rule of an event loop
            // is "never block it". So the read runs on Tokio's separate
            // blocking-thread pool; this task just waits (costing no thread)
            // and gets the filled buffer back.
            chunk = tokio::task::spawn_blocking(move || {
                spool.file.read_exact_at(&mut chunk, offset).map(|()| chunk)
            })
            .await
            .map_err(io::Error::other)??;
            out.write_all(&chunk).await?;
            offset += n as u64;
        }
        Ok(())
    }
}

/// Wraps an in-memory message (handy for tests and small messages).
impl From<Bytes> for Body {
    fn from(data: Bytes) -> Self {
        let header_len = data
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map_or(data.len(), |i| i + 4);
        Self {
            len: data.len() as u64,
            header_len: header_len as u64,
            data: Data::Memory(data),
        }
    }
}

/// Collects an incoming message line by line. Stays in RAM up to
/// `threshold` bytes; past that, spills to a spool file and from then on
/// writes in 64 KB chunks.
pub struct Spool<'a> {
    dir: &'a Path,
    threshold: usize,
    /// The whole message while small; afterwards, the chunk being filled.
    buf: Vec<u8>,
    file: Option<tokio::fs::File>,
    len: u64,
    header_len: Option<u64>,
}

impl<'a> Spool<'a> {
    /// `size_hint` is the client's SIZE= value (0 if none), used to allocate once.
    pub fn new(dir: &'a Path, threshold: usize, size_hint: usize) -> Self {
        let capacity = if size_hint > threshold {
            CHUNK_SIZE
        } else {
            size_hint
        };
        Self {
            dir,
            threshold,
            buf: Vec::with_capacity(capacity),
            file: None,
            len: 0,
            header_len: None,
        }
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Appends one line of the message (including its line ending).
    pub async fn push_line(&mut self, line: &[u8]) -> io::Result<()> {
        // The first empty line ends the headers; remember where, for BODY[HEADER].
        if self.header_len.is_none() && (line == b"\r\n" || line == b"\n") {
            self.header_len = Some(self.len + line.len() as u64);
        }
        self.len += line.len() as u64;
        self.buf.extend_from_slice(line);

        if self.file.is_none() && self.buf.len() > self.threshold {
            self.file = Some(self.create_file().await?); // too big for RAM: spill
        }
        // Lines are ~80 bytes. Writing each one to disk would be ~800 syscalls
        // per 64 KB; batching them into one chunk makes it 1.
        if self.file.is_some() && self.buf.len() >= CHUNK_SIZE {
            self.write_chunk().await?;
        }
        Ok(())
    }

    pub async fn finish(mut self) -> io::Result<Body> {
        let header_len = self.header_len.unwrap_or(self.len);
        let Some(mut file) = self.file.take() else {
            // Small message: keep it in RAM, trimmed to its exact size.
            self.buf.shrink_to_fit();
            let data = Data::Memory(Bytes::from(self.buf));
            return Ok(Body {
                len: self.len,
                header_len,
                data,
            });
        };
        file.write_all(&self.buf).await?;
        file.flush().await?; // wait until Tokio's background write completes
        // No fsync: spool files don't survive a restart anyway (see SpoolFile),
        // so forcing them to physical disk would cost time and buy nothing.
        let file = file.into_std().await;
        SPOOLED_BYTES.fetch_add(self.len, Ordering::Relaxed);
        let spool = SpoolFile {
            file,
            len: self.len,
        };
        Ok(Body {
            len: self.len,
            header_len,
            data: Data::Disk(Arc::new(spool)),
        })
    }

    async fn write_chunk(&mut self) -> io::Result<()> {
        if let Some(file) = self.file.as_mut() {
            file.write_all(&self.buf).await?;
            self.buf.clear();
            // After a spill the buffer may hold up to `threshold` bytes;
            // from here on we only ever need one chunk.
            self.buf.shrink_to(CHUNK_SIZE);
        }
        Ok(())
    }

    async fn create_file(&self) -> io::Result<tokio::fs::File> {
        let dir = self.dir.to_path_buf();
        // `tempfile_in` creates a file with no name (O_TMPFILE on Linux).
        let file = tokio::task::spawn_blocking(move || tempfile::tempfile_in(dir))
            .await
            .map_err(io::Error::other)??;
        Ok(tokio::fs::File::from_std(file))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn spool(lines: &[&[u8]], threshold: usize) -> Body {
        let dir = std::env::temp_dir();
        let mut spool = Spool::new(&dir, threshold, 0);
        for line in lines {
            spool.push_line(line).await.unwrap();
        }
        spool.finish().await.unwrap()
    }

    async fn read_back(body: &Body, len: u64) -> Vec<u8> {
        let mut out = Vec::new();
        body.write_to(&mut out, len, &Semaphore::new(1))
            .await
            .unwrap();
        out
    }

    #[tokio::test]
    async fn small_messages_stay_in_memory() {
        let body = spool(&[b"Subject: hi\r\n", b"\r\n", b"hello\r\n"], 1024).await;
        assert!(!body.is_on_disk());
        assert_eq!(body.len(), 22);
        assert_eq!(body.header_len(), 15);
        assert_eq!(
            read_back(&body, body.header_len()).await,
            b"Subject: hi\r\n\r\n"
        );
    }

    #[tokio::test]
    async fn big_messages_spill_to_disk_and_stream_back_in_chunks() {
        // ~300 KB: crosses the threshold and several 64 KB chunks.
        let line = [b'x'; 78];
        let mut expected = b"Subject: big\r\n\r\n".to_vec();
        let mut lines: Vec<Vec<u8>> = vec![b"Subject: big\r\n".to_vec(), b"\r\n".to_vec()];
        for i in 0..3_800u32 {
            let mut l = line.to_vec();
            l[..4].copy_from_slice(&i.to_be_bytes()); // make chunks distinguishable
            l.extend_from_slice(b"\r\n");
            expected.extend_from_slice(&l);
            lines.push(l);
        }
        let refs: Vec<&[u8]> = lines.iter().map(Vec::as_slice).collect();
        let body = spool(&refs, 1024).await;

        assert!(body.is_on_disk());
        assert_eq!(body.len(), expected.len() as u64);
        assert_eq!(body.header_len(), 16);
        assert_eq!(read_back(&body, body.len()).await, expected);
        assert_eq!(
            read_back(&body, body.header_len()).await,
            b"Subject: big\r\n\r\n"
        );
    }

    #[test]
    fn header_len_from_bytes() {
        let body = Body::from(Bytes::from_static(b"A: b\r\n\r\nbody"));
        assert_eq!(body.header_len(), 8);
        let body = Body::from(Bytes::from_static(b"no blank line"));
        assert_eq!(body.header_len(), 13);
    }
}
