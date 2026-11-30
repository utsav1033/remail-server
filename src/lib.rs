//! remail-server: a minimal SMTP (receive) + IMAP (read) server.
//!
//! Data flow:  SMTP client -> smtp::session -> MailStore -> imap::session -> IMAP client
//!
//! Everything is in a library so integration tests and the benchmark can
//! start a real server in-process.

pub mod config;
pub mod imap;
pub mod net;
pub mod smtp;
pub mod stats;
pub mod store;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use anyhow::Context as _;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tracing::info;

use config::Config;
use store::{MailStore, MemoryStore};

/// State shared by every connection, behind one `Arc`.
///
/// Each connection task holds one `Arc<Shared>` (8 bytes and a refcount
/// bump) instead of its own copies of the config, accounts and store.
pub struct Shared {
    pub config: Config,
    /// `user -> password`. Read-only after startup, so no lock is needed.
    pub accounts: HashMap<Box<str>, Box<str>>,
    /// `dyn MailStore` keeps the protocol code storage-agnostic. The cost is
    /// one indirect call per store operation, which is negligible next to I/O.
    pub store: Box<dyn MailStore>,
    pub smtp_slots: Arc<Semaphore>,
    pub imap_slots: Arc<Semaphore>,
    /// Caps concurrent disk-to-socket streams (see `Config::max_disk_streams`).
    pub disk_streams: Semaphore,
    /// Count of accepted messages; also used as the SMTP queue id.
    pub messages_received: AtomicU64,
}

impl Shared {
    pub fn new(config: Config) -> Self {
        let accounts = config.accounts();
        let store = MemoryStore::new(accounts.keys().map(|name| &**name));
        Self {
            smtp_slots: Arc::new(Semaphore::new(config.smtp_max_connections)),
            imap_slots: Arc::new(Semaphore::new(config.imap_max_connections)),
            disk_streams: Semaphore::new(config.max_disk_streams),
            accounts,
            store: Box::new(store),
            messages_received: AtomicU64::new(0),
            config,
        }
    }

    /// Connections currently open = permits handed out.
    pub fn active_connections(&self) -> (usize, usize) {
        (
            self.config.smtp_max_connections - self.smtp_slots.available_permits(),
            self.config.imap_max_connections - self.imap_slots.available_permits(),
        )
    }
}

/// Both listeners, bound but not yet serving. Binding separately from
/// running lets tests bind to port 0 and then ask which port they got.
pub struct Server {
    smtp: TcpListener,
    imap: TcpListener,
    shared: Arc<Shared>,
}

impl Server {
    pub async fn bind(config: Config) -> anyhow::Result<Self> {
        let smtp = net::bind(config.smtp_addr)
            .with_context(|| format!("binding SMTP on {}", config.smtp_addr))?;
        let imap = net::bind(config.imap_addr)
            .with_context(|| format!("binding IMAP on {}", config.imap_addr))?;
        Ok(Self {
            smtp,
            imap,
            shared: Arc::new(Shared::new(config)),
        })
    }

    pub fn smtp_addr(&self) -> std::io::Result<SocketAddr> {
        self.smtp.local_addr()
    }

    pub fn imap_addr(&self) -> std::io::Result<SocketAddr> {
        self.imap.local_addr()
    }

    /// Serves SMTP and IMAP until the process is stopped.
    pub async fn run(self) {
        let Self { smtp, imap, shared } = self;
        info!(
            smtp = %smtp.local_addr().map_or_else(|e| e.to_string(), |a| a.to_string()),
            imap = %imap.local_addr().map_or_else(|e| e.to_string(), |a| a.to_string()),
            accounts = shared.accounts.len(),
            "listening"
        );

        let smtp_shared = Arc::clone(&shared);
        let smtp_loop = net::serve(
            smtp,
            Arc::clone(&shared.smtp_slots),
            "smtp",
            move |stream| smtp::session::run(stream, Arc::clone(&smtp_shared)),
        );
        let imap_shared = Arc::clone(&shared);
        let imap_loop = net::serve(
            imap,
            Arc::clone(&shared.imap_slots),
            "imap",
            move |stream| imap::session::run(stream, Arc::clone(&imap_shared)),
        );

        // Both loops run forever; `join!` polls them concurrently on this task.
        tokio::join!(smtp_loop, imap_loop);
    }
}
