//! Server configuration: listen addresses, users and resource limits.
//!
//! Every field has a default, so an empty (or missing) config file works.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Name used in greetings (`220 <hostname> ESMTP`).
    pub hostname: String,
    /// The mail domain we accept: `RCPT TO:<user@domain>`.
    pub domain: String,
    pub smtp_addr: SocketAddr,
    pub imap_addr: SocketAddr,

    /// Max concurrent connections per protocol. When full, we stop calling
    /// `accept()` and new clients wait in the kernel's listen backlog.
    pub smtp_max_connections: usize,
    pub imap_max_connections: usize,

    /// Longest command line we buffer. Bounds memory per connection.
    pub max_line_len: usize,
    /// Largest message SMTP will accept (also advertised via EHLO `SIZE`).
    pub max_message_size: usize,
    /// Max `RCPT TO` per SMTP transaction.
    pub max_recipients: usize,

    /// SMTP: close the connection if a client is silent this long.
    pub smtp_timeout_secs: u64,
    /// IMAP: RFC 3501 says idle clients must be allowed at least 30 minutes.
    pub imap_idle_timeout_secs: u64,
    /// Per-connection IMAP read buffer. Kept small because idle IMAP
    /// connections are the ones we have 100k of. Typical commands are under
    /// 100 bytes; longer ones still work, they just take more than one read.
    pub imap_read_buffer: usize,

    /// Messages up to this many bytes are kept in RAM. Bigger ones are
    /// streamed to a spool file on disk in 64 KB chunks. 0 = everything on disk.
    pub memory_threshold: usize,
    /// Where spool files go. They are created already deleted, so nothing is
    /// left here after the server exits.
    pub spool_dir: PathBuf,
    /// Max disk-to-socket streams at once. Each holds one 64 KB chunk, so this
    /// is a memory budget: 2048 x 64 KB = 128 MB. Extra readers wait their turn.
    pub max_disk_streams: usize,

    /// Enable the non-standard `XSTATS` IMAP command used by `remail-bench`.
    pub enable_xstats: bool,

    /// Explicit `user -> password` accounts. Each gets an INBOX.
    pub users: HashMap<String, String>,
    /// Also create `user0 .. user{N-1}` (password `password`) for load tests.
    pub demo_users: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            hostname: "localhost".into(),
            domain: "local".into(),
            smtp_addr: ([0, 0, 0, 0], 2525).into(),
            imap_addr: ([0, 0, 0, 0], 1143).into(),
            smtp_max_connections: 1_024,
            imap_max_connections: 120_000,
            max_line_len: 4 * 1024,
            max_message_size: 10 * 1024 * 1024,
            max_recipients: 100,
            smtp_timeout_secs: 60,
            imap_idle_timeout_secs: 30 * 60,
            imap_read_buffer: 256,
            memory_threshold: 128 * 1024,
            spool_dir: std::env::temp_dir(),
            max_disk_streams: 2048,
            enable_xstats: false,
            users: HashMap::from([("utsav".into(), "password".into())]),
            demo_users: 0,
        }
    }
}

impl Config {
    /// Reads a TOML file; `None` means "use defaults".
    pub fn load(path: Option<&Path>) -> anyhow::Result<Self> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("parsing config {}", path.display()))
    }

    pub fn smtp_timeout(&self) -> Duration {
        Duration::from_secs(self.smtp_timeout_secs)
    }

    pub fn imap_idle_timeout(&self) -> Duration {
        Duration::from_secs(self.imap_idle_timeout_secs)
    }

    /// All accounts (explicit + generated demo users), names lowercased.
    /// `Box<str>` instead of `String`: we never grow these, so we skip
    /// the unused capacity field (16 bytes instead of 24 per string).
    pub fn accounts(&self) -> HashMap<Box<str>, Box<str>> {
        let mut accounts = HashMap::with_capacity(self.users.len() + self.demo_users as usize);
        for (name, password) in &self.users {
            accounts.insert(name.to_ascii_lowercase().into(), password.as_str().into());
        }
        for i in 0..self.demo_users {
            accounts.insert(format!("user{i}").into(), "password".into());
        }
        accounts
    }
}
