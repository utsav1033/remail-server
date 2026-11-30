//! Mail storage behind a trait, so the protocol code doesn't care where
//! messages live.
//!
//! The mailbox index (which messages each user has) is in RAM. Message bodies
//! are in RAM when small and in spool files on disk when big (see `body.rs`).

mod body;
mod memory;

use std::ops::RangeInclusive;

pub use body::{Body, CHUNK_SIZE, SPOOLED_BYTES, Spool};
pub use memory::MemoryStore;

/// One stored message: its UID plus a handle to its bytes.
///
/// `Body` is reference-counted: cloning it bumps a counter instead of copying
/// the message. One message delivered to 100 mailboxes and fetched by 10,000
/// connections is still stored exactly once.
#[derive(Debug, Clone)]
pub struct Message {
    pub uid: u32,
    pub body: Body,
}

/// What `SELECT` needs to report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MailboxStatus {
    pub exists: u32,
    pub uid_next: u32,
    pub uid_validity: u32,
}

/// How a FETCH range is interpreted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Addressing {
    /// 1-based position in the mailbox (`FETCH`).
    Sequence,
    /// The message's stable UID (`UID FETCH`).
    Uid,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum StoreError {
    #[error("no such mailbox: {0}")]
    NoSuchMailbox(String),
}

/// `Send + Sync` because one store is shared by every connection task
/// (behind an `Arc`) across Tokio's worker threads.
///
/// The methods are synchronous on purpose: they only touch the in-RAM index
/// and never wait. Disk I/O for big bodies happens outside the store, while
/// receiving (`Spool`) and sending (`Body::write_to`), without holding any lock.
pub trait MailStore: Send + Sync {
    fn has_mailbox(&self, user: &str) -> bool;

    /// Appends the same message to every recipient's INBOX.
    /// Each mailbox gets a cheap `Body` clone, not a copy.
    fn deliver(&self, recipients: &[String], body: Body) -> Result<(), StoreError>;

    fn status(&self, user: &str) -> Result<MailboxStatus, StoreError>;

    /// Returns `(sequence number, message)` for every message whose
    /// sequence number or UID (see `by`) is in `range`, appending to `out`
    /// so the caller can reuse one Vec for a multi-range FETCH.
    fn fetch(
        &self,
        user: &str,
        range: RangeInclusive<u32>,
        by: Addressing,
        out: &mut Vec<(u32, Message)>,
    ) -> Result<(), StoreError>;
}
