//! One IMAP connection.
//!
//! ```text
//! NotAuthenticated --LOGIN--> Authenticated --SELECT--> Selected
//!                                                 (LOGOUT from any state closes)
//! ```
//!
//! Memory matters most here: IMAP clients stay connected for hours, so a
//! server holds far more idle IMAP connections than anything else. While a
//! connection is idle we keep only: a small read buffer, the state enum, and
//! one `Arc` to shared state. Line and response buffers are freed between
//! commands (measured: ~0.5 KB less per idle connection; the cost is one
//! small allocation per command, which is noise next to a network round trip).

use std::io::Write as _;
use std::sync::Arc;

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use super::command::{self, Command, FetchItem, Part};
use super::sequence::SequenceSet;
use crate::net::{self, LineError, trim_crlf};
use crate::store::{Addressing, Message};
use crate::{Shared, stats};

enum State {
    NotAuthenticated,
    Authenticated {
        user: Box<str>,
    },
    Selected {
        user: Box<str>,
        /// Messages this client has been told about. Sequence numbers above
        /// this must not be revealed until we send a new `* n EXISTS`.
        exists: u32,
    },
}

/// Should the connection stay open after a command?
#[derive(PartialEq, Eq)]
enum Flow {
    Continue,
    Close,
}

struct Session<S> {
    conn: BufReader<S>,
    shared: Arc<Shared>,
    state: State,
    /// Response being built; written to the socket by `flush`.
    out: Vec<u8>,
}

pub async fn run<S>(stream: S, shared: Arc<Shared>) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut line = Vec::new();
    let mut session = Session {
        conn: BufReader::with_capacity(shared.config.imap_read_buffer, stream),
        shared,
        state: State::NotAuthenticated,
        out: Vec::new(),
    };
    session
        .send(b"* OK [CAPABILITY IMAP4rev1] remail ready\r\n")
        .await?;

    loop {
        let config = &session.shared.config;
        let read = net::read_line(
            &mut session.conn,
            &mut line,
            config.max_line_len,
            config.imap_idle_timeout(),
        )
        .await;
        match read {
            Ok(()) => {}
            Err(LineError::TooLong(_)) => return session.send(b"* BYE Line too long\r\n").await,
            Err(LineError::Timeout) => {
                return session
                    .send(b"* BYE Autologout; idle for too long\r\n")
                    .await;
            }
            Err(LineError::Closed) => return Ok(()),
            Err(LineError::Io(err)) => return Err(err.into()),
        }

        let flow = match std::str::from_utf8(trim_crlf(&line)) {
            Err(_) => session
                .send(b"* BAD Invalid UTF-8\r\n")
                .await
                .map(|()| Flow::Continue)?,
            Ok(text) => match command::parse(text) {
                Ok(request) => session.handle(request.tag, request.command).await?,
                Err(err) => {
                    session.out.clear();
                    write!(session.out, "{} BAD {}\r\n", err.tag, err.message)?;
                    session.flush().await?;
                    Flow::Continue
                }
            },
        };
        if flow == Flow::Close {
            return Ok(());
        }

        // Back to idle: free the buffers (assigning a new empty Vec drops the
        // old allocation; `Vec::new()` itself allocates nothing).
        line = Vec::new();
        session.out = Vec::new();
    }
}

impl<S> Session<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    async fn handle(&mut self, tag: &str, command: Command<'_>) -> anyhow::Result<Flow> {
        self.out.clear();
        match command {
            Command::Capability => {
                write!(
                    self.out,
                    "* CAPABILITY IMAP4rev1\r\n{tag} OK CAPABILITY completed\r\n"
                )?;
            }
            Command::Noop => {
                self.report_new_messages()?;
                write!(self.out, "{tag} OK NOOP completed\r\n")?;
            }
            Command::Logout => {
                write!(
                    self.out,
                    "* BYE Logging out\r\n{tag} OK LOGOUT completed\r\n"
                )?;
                self.flush().await?;
                return Ok(Flow::Close);
            }
            Command::Login { user, password } => self.login(tag, user, password)?,
            Command::Select { mailbox, read_only } => self.select(tag, mailbox, read_only)?,
            Command::List { pattern } => self.list(tag, pattern)?,
            Command::Fetch { set, items, by } => self.fetch(tag, &set, &items, by).await?,
            Command::XStats => self.xstats(tag)?,
        }
        self.flush().await?;
        Ok(Flow::Continue)
    }

    fn login(&mut self, tag: &str, user: &str, password: &str) -> anyhow::Result<()> {
        if !matches!(self.state, State::NotAuthenticated) {
            write!(self.out, "{tag} BAD Already logged in\r\n")?;
            return Ok(());
        }
        let user = user.to_ascii_lowercase();
        // NOTE: plain comparison; a production server would store password
        // hashes (argon2) and compare in constant time.
        match self.shared.accounts.get(user.as_str()) {
            Some(expected) if **expected == *password => {
                self.state = State::Authenticated { user: user.into() };
                write!(self.out, "{tag} OK LOGIN completed\r\n")?;
            }
            _ => write!(
                self.out,
                "{tag} NO [AUTHENTICATIONFAILED] Invalid credentials\r\n"
            )?,
        }
        Ok(())
    }

    fn select(&mut self, tag: &str, mailbox: &str, read_only: bool) -> anyhow::Result<()> {
        let command = if read_only { "EXAMINE" } else { "SELECT" };
        // Move the user name out of the old state instead of cloning it.
        let user = match std::mem::replace(&mut self.state, State::NotAuthenticated) {
            State::Authenticated { user } | State::Selected { user, .. } => user,
            State::NotAuthenticated => {
                write!(self.out, "{tag} NO Log in first\r\n")?;
                return Ok(());
            }
        };
        if !mailbox.eq_ignore_ascii_case("INBOX") {
            self.state = State::Authenticated { user };
            write!(self.out, "{tag} NO [NONEXISTENT] Only INBOX exists\r\n")?;
            return Ok(());
        }
        let status = self.shared.store.status(&user)?;
        write!(
            self.out,
            "* FLAGS (\\Seen \\Answered \\Flagged \\Deleted \\Draft)\r\n\
             * {} EXISTS\r\n\
             * 0 RECENT\r\n\
             * OK [UIDVALIDITY {}] UIDs valid\r\n\
             * OK [UIDNEXT {}] Predicted next UID\r\n\
             * OK [PERMANENTFLAGS ()] Flags are not stored\r\n\
             {tag} OK [READ-ONLY] {command} completed\r\n",
            status.exists, status.uid_validity, status.uid_next,
        )?;
        // Always READ-ONLY: this prototype doesn't persist flags, and saying
        // so up front is better than silently dropping `STORE \Seen`.
        self.state = State::Selected {
            user,
            exists: status.exists,
        };
        Ok(())
    }

    fn list(&mut self, tag: &str, pattern: &str) -> anyhow::Result<()> {
        if matches!(self.state, State::NotAuthenticated) {
            write!(self.out, "{tag} NO Log in first\r\n")?;
            return Ok(());
        }
        if pattern.is_empty() {
            // Special case from the RFC: asks for the hierarchy delimiter.
            self.out
                .extend_from_slice(b"* LIST (\\Noselect) \"/\" \"\"\r\n");
        } else if pattern == "*" || pattern == "%" || pattern.eq_ignore_ascii_case("INBOX") {
            self.out
                .extend_from_slice(b"* LIST (\\HasNoChildren) \"/\" INBOX\r\n");
        }
        write!(self.out, "{tag} OK LIST completed\r\n")?;
        Ok(())
    }

    /// If mail arrived since SELECT (or the last NOOP), tell the client.
    fn report_new_messages(&mut self) -> anyhow::Result<()> {
        if let State::Selected { user, exists } = &mut self.state {
            let now = self.shared.store.status(user)?.exists;
            if now > *exists {
                *exists = now;
                write!(self.out, "* {now} EXISTS\r\n")?;
            }
        }
        Ok(())
    }

    async fn fetch(
        &mut self,
        tag: &str,
        set: &SequenceSet,
        items: &[FetchItem],
        by: Addressing,
    ) -> anyhow::Result<()> {
        let State::Selected { user, exists } = &self.state else {
            write!(self.out, "{tag} NO Select a mailbox first\r\n")?;
            return Ok(());
        };
        let exists = *exists;
        let largest = match by {
            Addressing::Sequence => exists,
            Addressing::Uid => self.shared.store.status(user)?.uid_next - 1,
        };

        // 1. Collect matching messages. The store holds its lock only
        //    while copying (seq, uid, Bytes) handles: refcount bumps, no data.
        let mut fetched: Vec<(u32, Message)> = Vec::new();
        for range in set.resolve(largest) {
            self.shared.store.fetch(user, range, by, &mut fetched)?;
        }
        // Hide messages that arrived after the client's last EXISTS.
        fetched.retain(|(seq, _)| *seq <= exists);

        // 2. Write responses with no lock held. Message bytes go straight
        //    from the shared buffer to the socket: no copy into `out`, so a
        //    5 MB attachment never gets duplicated per reader.
        for (seq, message) in &fetched {
            write!(self.out, "* {seq} FETCH (")?;
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    self.out.push(b' ');
                }
                match *item {
                    FetchItem::Flags => self.out.extend_from_slice(b"FLAGS ()"),
                    FetchItem::Uid => write!(self.out, "UID {}", message.uid)?,
                    FetchItem::Size => write!(self.out, "RFC822.SIZE {}", message.data.len())?,
                    FetchItem::Content { part, label } => {
                        let bytes = match part {
                            Part::Full => &message.data[..],
                            Part::Header => header(&message.data),
                        };
                        // An IMAP literal: `{byte count}` CRLF, then the raw bytes.
                        write!(self.out, "{label} {{{}}}\r\n", bytes.len())?;
                        self.flush().await?;
                        self.conn.get_mut().write_all(bytes).await?;
                    }
                }
            }
            self.out.extend_from_slice(b")\r\n");
            // Batch small responses; flush once they add up.
            if self.out.len() >= 16 * 1024 {
                self.flush().await?;
            }
        }
        write!(self.out, "{tag} OK FETCH completed\r\n")?;
        Ok(())
        // `fetched` drops here: each Bytes handle decrements its refcount.
        // The message data itself stays in the store.
    }

    fn xstats(&mut self, tag: &str) -> anyhow::Result<()> {
        if !self.shared.config.enable_xstats {
            write!(self.out, "{tag} BAD Unsupported command\r\n")?;
            return Ok(());
        }
        let (smtp, imap) = self.shared.active_connections();
        let or_zero = Option::unwrap_or_default;
        write!(
            self.out,
            "* XSTATS imap_connections={imap} smtp_connections={smtp} messages_received={} \
             rss_bytes={} tcp_buffer_bytes={} host_mem_available_bytes={}\r\n{tag} OK XSTATS completed\r\n",
            self.shared
                .messages_received
                .load(std::sync::atomic::Ordering::Relaxed),
            or_zero(stats::process_rss_bytes()),
            or_zero(stats::tcp_buffer_bytes()),
            or_zero(stats::host_mem_available_bytes()),
        )?;
        Ok(())
    }

    /// Writes and clears the pending response buffer.
    async fn flush(&mut self) -> std::io::Result<()> {
        if !self.out.is_empty() {
            self.conn.get_mut().write_all(&self.out).await?;
            self.out.clear();
        }
        Ok(())
    }

    async fn send(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        self.conn.get_mut().write_all(bytes).await?;
        Ok(())
    }
}

/// The header section: everything up to and including the first blank line.
/// Returns a sub-slice of the stored message, so nothing is copied.
fn header(message: &[u8]) -> &[u8] {
    match message.windows(4).position(|w| w == b"\r\n\r\n") {
        Some(i) => &message[..i + 4],
        None => message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use bytes::Bytes;
    use tokio::io::AsyncReadExt;

    async fn converse(shared: &Arc<Shared>, input: &str) -> String {
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let task = tokio::spawn(run(server, Arc::clone(shared)));
        client.write_all(input.as_bytes()).await.unwrap();
        let mut output = String::new();
        client.read_to_string(&mut output).await.unwrap();
        task.await.unwrap().unwrap();
        output
    }

    fn shared_with_mail() -> Arc<Shared> {
        let shared = Arc::new(Shared::new(Config::default()));
        let recipients = ["utsav".to_owned()];
        shared
            .store
            .deliver(
                &recipients,
                Bytes::from_static(b"Subject: one\r\n\r\nfirst\r\n"),
            )
            .unwrap();
        shared
            .store
            .deliver(
                &recipients,
                Bytes::from_static(b"Subject: two\r\n\r\nsecond\r\n"),
            )
            .unwrap();
        shared
    }

    #[tokio::test]
    async fn login_select_fetch_logout() {
        let shared = shared_with_mail();
        let output = converse(
            &shared,
            "a1 LOGIN utsav password\r\na2 SELECT INBOX\r\na3 FETCH 1:* (FLAGS RFC822.SIZE)\r\n\
             a4 FETCH 2 BODY[]\r\na5 UID FETCH 1 BODY.PEEK[HEADER]\r\na6 LOGOUT\r\n",
        )
        .await;

        for expected in [
            "a1 OK LOGIN completed\r\n",
            "* 2 EXISTS\r\n",
            "a2 OK [READ-ONLY] SELECT completed\r\n",
            "* 1 FETCH (FLAGS () RFC822.SIZE 23)\r\n* 2 FETCH (FLAGS () RFC822.SIZE 24)\r\na3 OK",
            "* 2 FETCH (BODY[] {24}\r\nSubject: two\r\n\r\nsecond\r\n)\r\na4 OK",
            "* 1 FETCH (UID 1 BODY[HEADER] {16}\r\nSubject: one\r\n\r\n)\r\na5 OK",
            "* BYE",
            "a6 OK LOGOUT completed\r\n",
        ] {
            assert!(
                output.contains(expected),
                "missing {expected:?} in:\n{output}"
            );
        }
    }

    #[tokio::test]
    async fn enforces_states_and_credentials() {
        let shared = shared_with_mail();
        let output = converse(
            &shared,
            "a1 SELECT INBOX\r\na2 LOGIN utsav wrong\r\na3 LOGIN UTSAV password\r\na4 FETCH 1 FLAGS\r\n\
             a5 SELECT Archive\r\na6 FOO\r\na7 XSTATS\r\na8 LOGOUT\r\n",
        )
        .await;
        for expected in [
            "a1 NO Log in first",
            "a2 NO [AUTHENTICATIONFAILED]",
            "a3 OK LOGIN completed", // user names are case-insensitive
            "a4 NO Select a mailbox first",
            "a5 NO [NONEXISTENT]",
            "a6 BAD Unsupported command",
            "a7 BAD Unsupported command", // XSTATS is off by default
        ] {
            assert!(
                output.contains(expected),
                "missing {expected:?} in:\n{output}"
            );
        }
    }

    #[tokio::test]
    async fn new_mail_is_announced_on_noop() {
        let shared = shared_with_mail();
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let task = tokio::spawn(run(server, Arc::clone(&shared)));
        client
            .write_all(b"a1 LOGIN utsav password\r\na2 SELECT INBOX\r\n")
            .await
            .unwrap();
        // Wait until SELECT has been answered before delivering more mail.
        let mut seen = String::new();
        let mut buf = [0u8; 1024];
        while !seen.contains("a2 OK") {
            let n = client.read(&mut buf).await.unwrap();
            seen.push_str(std::str::from_utf8(&buf[..n]).unwrap());
        }
        shared
            .store
            .deliver(&["utsav".to_owned()], Bytes::from_static(b"third"))
            .unwrap();

        client
            .write_all(b"a3 FETCH 3 FLAGS\r\na4 NOOP\r\na5 FETCH 3 FLAGS\r\na6 LOGOUT\r\n")
            .await
            .unwrap();
        let mut output = String::new();
        client.read_to_string(&mut output).await.unwrap();
        task.await.unwrap().unwrap();

        // Before NOOP, message 3 is invisible; after "* 3 EXISTS" it's fetchable.
        assert!(output.contains("a3 OK FETCH completed"));
        assert!(!output[..output.find("a3 OK").unwrap()].contains("* 3 FETCH"));
        assert!(output.contains("* 3 EXISTS\r\na4 OK"));
        assert!(output.contains("* 3 FETCH (FLAGS ())\r\na5 OK"));
    }

    /// Every idle connection is one of these futures (Tokio stores it on the
    /// heap in the task). Guard against accidentally making it bigger, e.g.
    /// by putting a large array on the "stack" of an async fn.
    #[test]
    fn session_future_stays_small() {
        let shared = Arc::new(Shared::new(Config::default()));
        let (_client, server) = tokio::io::duplex(8);
        let size = std::mem::size_of_val(&run(server, shared));
        assert!(size <= 1024, "IMAP session future grew to {size} bytes");
    }

    #[test]
    fn header_is_a_subslice() {
        let message = b"A: b\r\n\r\nbody";
        assert_eq!(header(message), b"A: b\r\n\r\n");
        assert_eq!(header(b"no blank line"), b"no blank line");
    }
}
