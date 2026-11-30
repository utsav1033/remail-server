//! Mail storage behind a trait, so the protocol code doesn't care where
//! messages live (memory today; Maildir/object storage later).

mod memory;

use std::ops::RangeInclusive;

use bytes::Bytes;

pub use memory::MemoryStore;

/// One stored message.
///
/// `data` is the raw RFC 5322 message. `Bytes` is a reference-counted,
/// immutable byte buffer: cloning it bumps a counter instead of copying the
/// bytes. One message delivered to 100 mailboxes and fetched by 10,000
/// connections still lives in memory exactly once.
#[derive(Debug, Clone)]
pub struct Message {
    pub uid: u32,
    pub data: Bytes,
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
/// The methods are synchronous on purpose: the in-memory store never
/// waits, so making them `async` would only add overhead. A disk-backed
/// store would make these async (or run them on `spawn_blocking`).
pub trait MailStore: Send + Sync {
    fn has_mailbox(&self, user: &str) -> bool;

    /// Appends the same message to every recipient's INBOX.
    /// Each mailbox gets a cheap `Bytes` clone, not a copy.
    fn deliver(&self, recipients: &[String], data: Bytes) -> Result<(), StoreError>;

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
