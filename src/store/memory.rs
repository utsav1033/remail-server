//! In-memory mailbox index: one `RwLock` per mailbox. (Big message bodies
//! live on disk; the index only holds a handle to them.)
//!
//! Locking design:
//! - The set of mailboxes is fixed at startup (users come from config), so
//!   the outer `HashMap` is never mutated and needs no lock at all.
//! - Each mailbox has its own `RwLock`, so two users never contend, and
//!   many IMAP readers of the same mailbox proceed in parallel. Only an SMTP
//!   delivery to *that* mailbox briefly takes the write lock.
//! - `std::sync::RwLock` (not Tokio's): critical sections are a Vec push or
//!   a few refcount bumps, and we never `.await` while holding the lock.
//!   An async lock would only add overhead here.

use std::collections::HashMap;
use std::ops::RangeInclusive;
use std::sync::{PoisonError, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use super::{Addressing, Body, MailStore, MailboxStatus, Message, StoreError};

#[derive(Debug)]
struct Mailbox {
    /// Sorted by UID, because UIDs only grow and we never expunge.
    messages: Vec<Message>,
    next_uid: u32,
}

#[derive(Debug)]
pub struct MemoryStore {
    mailboxes: HashMap<Box<str>, RwLock<Mailbox>>,
    /// Nothing survives a restart, so UIDs from a previous run are meaningless.
    /// A new UIDVALIDITY per process start tells IMAP clients to resync
    /// instead of trusting cached UIDs. This is correct behaviour for a
    /// non-persistent store.
    uid_validity: u32,
}

impl MemoryStore {
    pub fn new<'a>(users: impl IntoIterator<Item = &'a str>) -> Self {
        let mailboxes = users
            .into_iter()
            .map(|user| {
                let mailbox = Mailbox {
                    messages: Vec::new(),
                    next_uid: 1,
                };
                (Box::from(user), RwLock::new(mailbox))
            })
            .collect();
        let uid_validity = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(1, |d| d.as_secs() as u32);
        Self {
            mailboxes,
            uid_validity,
        }
    }

    fn mailbox(&self, user: &str) -> Result<&RwLock<Mailbox>, StoreError> {
        self.mailboxes
            .get(user)
            .ok_or_else(|| StoreError::NoSuchMailbox(user.to_owned()))
    }
}

impl MailStore for MemoryStore {
    fn has_mailbox(&self, user: &str) -> bool {
        self.mailboxes.contains_key(user)
    }

    fn deliver(&self, recipients: &[String], body: Body) -> Result<(), StoreError> {
        // Check all recipients first so delivery is all-or-nothing.
        for user in recipients {
            self.mailbox(user)?;
        }
        for user in recipients {
            // A poisoned lock means another thread panicked while holding it.
            // Our writes are a single push, so the data is still consistent:
            // take the guard anyway instead of failing every later request.
            let mut mailbox = self
                .mailbox(user)?
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            let uid = mailbox.next_uid;
            mailbox.next_uid += 1;
            mailbox.messages.push(Message {
                uid,
                body: body.clone(), // refcount bump, not a copy
            });
        }
        Ok(())
    }

    fn status(&self, user: &str) -> Result<MailboxStatus, StoreError> {
        let mailbox = self
            .mailbox(user)?
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        Ok(MailboxStatus {
            exists: mailbox.messages.len() as u32,
            uid_next: mailbox.next_uid,
            uid_validity: self.uid_validity,
        })
    }

    fn fetch(
        &self,
        user: &str,
        range: RangeInclusive<u32>,
        by: Addressing,
        out: &mut Vec<(u32, Message)>,
    ) -> Result<(), StoreError> {
        let mailbox = self
            .mailbox(user)?
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let messages = &mailbox.messages;
        let (lo, hi) = (*range.start(), *range.end());

        // Turn the request into a slice index range [start, end).
        let (start, end) = match by {
            // Sequence numbers are 1-based positions.
            Addressing::Sequence => (lo.max(1) as usize - 1, (hi as usize).min(messages.len())),
            // UIDs are sorted, so binary-search instead of scanning.
            Addressing::Uid => (
                messages.partition_point(|m| m.uid < lo),
                messages.partition_point(|m| m.uid <= hi),
            ),
        };
        if start < end {
            out.reserve(end - start);
            for (i, message) in messages[start..end].iter().enumerate() {
                out.push(((start + i + 1) as u32, message.clone()));
            }
        }
        Ok(())
        // The read guard drops here: the lock is held only while copying
        // pointers, never while we write bytes to a (possibly slow) socket.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    fn store() -> MemoryStore {
        MemoryStore::new(["alice", "bob"])
    }

    #[test]
    fn deliver_assigns_increasing_uids() {
        let store = store();
        store
            .deliver(&["alice".into()], Bytes::from_static(b"one").into())
            .unwrap();
        store
            .deliver(&["alice".into()], Bytes::from_static(b"two").into())
            .unwrap();

        let status = store.status("alice").unwrap();
        assert_eq!(status.exists, 2);
        assert_eq!(status.uid_next, 3);
    }

    #[test]
    fn one_copy_shared_by_all_recipients() {
        let store = store();
        let data = Bytes::from(vec![b'x'; 100 * 1024]);
        store
            .deliver(&["alice".into(), "bob".into()], data.clone().into())
            .unwrap();

        let mut out = Vec::new();
        store
            .fetch("alice", 1..=1, Addressing::Sequence, &mut out)
            .unwrap();
        store
            .fetch("bob", 1..=1, Addressing::Sequence, &mut out)
            .unwrap();
        // Same pointer = same allocation: zero copies across mailboxes.
        assert_eq!(out[0].1.body.as_memory().unwrap().as_ptr(), data.as_ptr());
        assert_eq!(out[1].1.body.as_memory().unwrap().as_ptr(), data.as_ptr());
    }

    #[test]
    fn fetch_by_sequence_and_uid() {
        let store = store();
        for body in [&b"a"[..], b"b", b"c"] {
            store
                .deliver(&["bob".into()], Bytes::copy_from_slice(body).into())
                .unwrap();
        }
        let mut out = Vec::new();
        store
            .fetch("bob", 2..=u32::MAX, Addressing::Sequence, &mut out)
            .unwrap();
        assert_eq!(out.iter().map(|(seq, _)| *seq).collect::<Vec<_>>(), [2, 3]);

        out.clear();
        store
            .fetch("bob", 3..=3, Addressing::Uid, &mut out)
            .unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(&out[0].1.body.as_memory().unwrap()[..], b"c");

        out.clear();
        store
            .fetch("bob", 10..=20, Addressing::Uid, &mut out)
            .unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn unknown_mailbox_is_an_error_and_delivery_is_all_or_nothing() {
        let store = store();
        let err = store.deliver(&["alice".into(), "nobody".into()], Bytes::new().into());
        assert_eq!(err, Err(StoreError::NoSuchMailbox("nobody".into())));
        assert_eq!(store.status("alice").unwrap().exists, 0);
    }
}
