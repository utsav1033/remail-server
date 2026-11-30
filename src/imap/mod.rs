//! IMAP reading side (small subset of RFC 3501 / 9051): log in, open INBOX,
//! list and fetch messages.

pub mod command;
pub mod sequence;
pub mod session;
