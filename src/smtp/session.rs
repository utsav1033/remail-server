//! One SMTP connection: a small state machine driven by command lines.
//!
//! ```text
//! Connected --HELO/EHLO--> Greeted --MAIL--> MailFrom --RCPT--> RcptTo --DATA--> (store) --> Greeted
//!                             ^------------------------- RSET -------------------------|
//! ```

use std::io::Write as _;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tracing::debug;

use super::command::{self, Command};
use crate::Shared;
use crate::net::{self, LineError, trim_crlf};
use crate::store::{Body, Spool};

/// SMTP sessions are short-lived and may stream megabytes of DATA, so a
/// larger read buffer means fewer syscalls. (IMAP uses a much smaller one.)
const READ_BUFFER: usize = 8 * 1024;

enum State {
    /// Waiting for HELO/EHLO.
    Connected,
    /// Ready for a new transaction (MAIL FROM).
    Greeted,
    /// Have a sender; need at least one recipient.
    MailFrom { size_hint: usize },
    /// Have one or more recipients; more RCPTs or DATA may follow.
    RcptTo {
        recipients: Vec<String>,
        size_hint: usize,
    },
}

/// Drives one connection until QUIT, an error, a timeout, or disconnect.
///
/// Generic over the stream type so tests can use an in-memory pipe
/// (`tokio::io::duplex`) instead of a real socket.
pub async fn run<S>(stream: S, shared: Arc<Shared>) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let config = &shared.config;
    // One buffered value used for both directions: reads go through the
    // BufReader, writes go to the inner stream via `get_mut()`. This avoids
    // `split()`, which would allocate (it shares the stream behind an Arc).
    let mut conn = BufReader::with_capacity(READ_BUFFER, stream);
    let mut line = Vec::with_capacity(256);
    let mut out = Vec::with_capacity(256); // reusable reply buffer
    let mut state = State::Connected;

    write!(out, "220 {} ESMTP remail ready\r\n", config.hostname)?;
    send(&mut conn, &out).await?;

    loop {
        match net::read_line(
            &mut conn,
            &mut line,
            config.max_line_len,
            config.smtp_timeout(),
        )
        .await
        {
            Ok(()) => {}
            Err(LineError::TooLong(_)) => {
                return send(&mut conn, b"500 5.5.2 Line too long\r\n").await;
            }
            Err(LineError::Timeout) => {
                return send(&mut conn, b"421 4.4.2 Timeout, closing connection\r\n").await;
            }
            Err(LineError::Closed) => return Ok(()),
            Err(LineError::Io(err)) => return Err(err.into()),
        }
        let Ok(text) = std::str::from_utf8(trim_crlf(&line)) else {
            send(&mut conn, b"500 5.5.2 Invalid characters in command\r\n").await?;
            continue;
        };

        out.clear();
        match command::parse(text) {
            Command::Helo(_) => {
                state = State::Greeted;
                write!(out, "250 {}\r\n", config.hostname)?;
            }
            Command::Ehlo(_) => {
                state = State::Greeted;
                // Multi-line reply: "250-" on every line but the last.
                write!(
                    out,
                    "250-{}\r\n250-SIZE {}\r\n250-8BITMIME\r\n250 PIPELINING\r\n",
                    config.hostname, config.max_message_size
                )?;
            }
            Command::MailFrom { size, .. } => match state {
                State::Greeted => match size {
                    Some(size) if size > config.max_message_size => {
                        out.extend_from_slice(b"552 5.3.4 Message size exceeds limit\r\n");
                    }
                    _ => {
                        state = State::MailFrom {
                            size_hint: size.unwrap_or(0),
                        };
                        out.extend_from_slice(b"250 2.1.0 OK\r\n");
                    }
                },
                _ => out.extend_from_slice(b"503 5.5.1 Bad sequence of commands\r\n"),
            },
            Command::RcptTo(address) => rcpt(&mut state, address, &shared, &mut out),
            Command::Data => {
                if !matches!(state, State::RcptTo { .. }) {
                    send(&mut conn, b"503 5.5.1 Bad sequence of commands\r\n").await?;
                    continue;
                }
                // Move the recipients out of the state (no clone), leaving
                // `Greeted`: after DATA, a new transaction starts anyway.
                let State::RcptTo {
                    recipients,
                    size_hint,
                } = std::mem::replace(&mut state, State::Greeted)
                else {
                    unreachable!("checked just above");
                };
                send(&mut conn, b"354 End data with <CR><LF>.<CR><LF>\r\n").await?;

                match read_data(&mut conn, &mut line, size_hint, &shared).await? {
                    Some(body) => {
                        let size = body.len();
                        shared.store.deliver(&recipients, body)?;
                        let id = shared.messages_received.fetch_add(1, Ordering::Relaxed) + 1;
                        debug!(id, size, recipients = recipients.len(), "message stored");
                        write!(out, "250 2.0.0 OK queued as {id}\r\n")?;
                    }
                    None => {
                        // Too big: we stopped reading mid-message, so the
                        // stream is out of sync. Reply and hang up.
                        return send(&mut conn, b"552 5.3.4 Message size exceeds limit\r\n").await;
                    }
                }
                // DATA can grow `line`; don't keep a big buffer around.
                net::shrink_if_large(&mut line, 1024);
            }
            Command::Rset => {
                if !matches!(state, State::Connected) {
                    state = State::Greeted;
                }
                out.extend_from_slice(b"250 2.0.0 OK\r\n");
            }
            Command::Noop => out.extend_from_slice(b"250 2.0.0 OK\r\n"),
            Command::Quit => return send(&mut conn, b"221 2.0.0 Bye\r\n").await,
            Command::Unknown => out.extend_from_slice(b"502 5.5.1 Command not implemented\r\n"),
            Command::Syntax(msg) => write!(out, "501 5.5.4 {msg}\r\n")?,
        }
        send(&mut conn, &out).await?;
    }
}

/// Handles `RCPT TO`, writing the reply into `out`.
fn rcpt(state: &mut State, address: &str, shared: &Shared, out: &mut Vec<u8>) {
    if !matches!(state, State::MailFrom { .. } | State::RcptTo { .. }) {
        out.extend_from_slice(b"503 5.5.1 Bad sequence of commands\r\n");
        return;
    }
    let user = command::local_part(address, &shared.config.domain)
        .map(str::to_ascii_lowercase)
        .filter(|user| shared.store.has_mailbox(user));
    let Some(user) = user else {
        // State unchanged: a rejected RCPT must not make DATA acceptable.
        out.extend_from_slice(b"550 5.1.1 No such user here\r\n");
        return;
    };

    // First valid recipient: MailFrom -> RcptTo.
    if let State::MailFrom { size_hint } = *state {
        *state = State::RcptTo {
            recipients: Vec::with_capacity(1),
            size_hint,
        };
    }
    let State::RcptTo { recipients, .. } = state else {
        unreachable!("state is RcptTo after the transition above");
    };
    if recipients.len() >= shared.config.max_recipients {
        out.extend_from_slice(b"452 4.5.3 Too many recipients\r\n");
    } else {
        // Listing the same address twice must not deliver twice.
        if !recipients.contains(&user) {
            recipients.push(user);
        }
        out.extend_from_slice(b"250 2.1.5 OK\r\n");
    }
}

/// Reads the message body after `354` up to the lone `.` line.
/// Returns `None` if it exceeds the size limit.
///
/// Memory per message being received: the whole message while it is under
/// `memory_threshold` (128 KB), and one 64 KB chunk after that, however big
/// the message gets. See `store::Spool`.
async fn read_data<S>(
    conn: &mut BufReader<S>,
    line: &mut Vec<u8>,
    size_hint: usize,
    shared: &Shared,
) -> Result<Option<Body>, LineError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let config = &shared.config;
    // The size hint comes from the client, so it's capped before use.
    let size_hint = size_hint.min(config.max_message_size);
    let mut spool = Spool::new(&config.spool_dir, config.memory_threshold, size_hint);
    loop {
        net::read_line(conn, line, config.max_line_len, config.smtp_timeout()).await?;
        if trim_crlf(line) == b"." {
            break;
        }
        // Dot-unstuffing (RFC 5321 4.5.2): the client doubled any leading
        // dot so a "." line inside the message isn't taken as the end.
        let content = line.strip_prefix(b".").unwrap_or(line);
        if spool.len() + content.len() as u64 > config.max_message_size as u64 {
            return Ok(None); // dropping the spool deletes any partial file
        }
        spool.push_line(content).await?;
    }
    Ok(Some(spool.finish().await?))
}

async fn send<S>(conn: &mut BufReader<S>, bytes: &[u8]) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    conn.get_mut().write_all(bytes).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::store::Addressing;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn shared() -> Arc<Shared> {
        Arc::new(Shared::new(Config::default()))
    }

    /// Runs a session over an in-memory pipe, sends `input`, and returns
    /// every reply line the server wrote.
    async fn converse(shared: &Arc<Shared>, input: &str) -> Vec<String> {
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let task = tokio::spawn(run(server, Arc::clone(shared)));
        client.write_all(input.as_bytes()).await.unwrap();
        let mut replies = Vec::new();
        let mut reader = BufReader::new(client);
        let mut buf = String::new();
        while reader.read_line(&mut buf).await.unwrap() > 0 {
            replies.push(buf.trim_end().to_owned());
            buf.clear();
        }
        task.await.unwrap().unwrap();
        replies
    }

    fn codes(replies: &[String]) -> Vec<&str> {
        replies.iter().map(|r| &r[..3]).collect()
    }

    #[tokio::test]
    async fn full_transaction_is_stored() {
        let shared = shared();
        let replies = converse(
            &shared,
            "EHLO me\r\nMAIL FROM:<a@b.c>\r\nRCPT TO:<utsav@local>\r\nDATA\r\nSubject: hi\r\n\r\nhello\r\n.\r\nQUIT\r\n",
        )
        .await;
        // EHLO's reply is 4 lines (hostname, SIZE, 8BITMIME, PIPELINING).
        assert_eq!(
            codes(&replies),
            [
                "220", "250", "250", "250", "250", "250", "250", "354", "250", "221"
            ]
        );

        let mut out = Vec::new();
        shared
            .store
            .fetch("utsav", 1..=1, Addressing::Sequence, &mut out)
            .unwrap();
        assert_eq!(
            &out[0].1.body.as_memory().unwrap()[..],
            b"Subject: hi\r\n\r\nhello\r\n"
        );
    }

    #[tokio::test]
    async fn dot_unstuffing() {
        let shared = shared();
        converse(
            &shared,
            "HELO me\r\nMAIL FROM:<a@b.c>\r\nRCPT TO:<utsav@local>\r\nDATA\r\n..leading dot\r\n...\r\n.\r\nQUIT\r\n",
        )
        .await;
        let mut out = Vec::new();
        shared
            .store
            .fetch("utsav", 1..=1, Addressing::Sequence, &mut out)
            .unwrap();
        assert_eq!(
            &out[0].1.body.as_memory().unwrap()[..],
            b".leading dot\r\n..\r\n"
        );
    }

    #[tokio::test]
    async fn rejects_out_of_order_commands_and_unknown_users() {
        let shared = shared();
        let replies = converse(
            &shared,
            "MAIL FROM:<a@b.c>\r\nHELO me\r\nDATA\r\nRCPT TO:<x@local>\r\nMAIL FROM:<a@b.c>\r\nRCPT TO:<nobody@local>\r\nRCPT TO:<utsav@elsewhere.com>\r\nDATA\r\nRSET\r\nQUIT\r\n",
        )
        .await;
        assert_eq!(
            codes(&replies),
            // greet, MAIL before HELO, HELO, DATA too early, RCPT too early,
            // MAIL ok, unknown user, foreign domain, DATA without RCPT, RSET, QUIT
            [
                "220", "503", "250", "503", "503", "250", "550", "550", "503", "250", "221"
            ]
        );
    }

    #[tokio::test]
    async fn rejects_oversized_messages() {
        let config = Config {
            max_message_size: 10,
            ..Config::default()
        };
        let shared = Arc::new(Shared::new(config));

        let replies = converse(&shared, "HELO me\r\nMAIL FROM:<a@b> SIZE=11\r\nQUIT\r\n").await;
        assert_eq!(codes(&replies), ["220", "250", "552", "221"]);

        let replies = converse(
            &shared,
            "HELO me\r\nMAIL FROM:<a@b>\r\nRCPT TO:<utsav@local>\r\nDATA\r\n0123456789abcdef\r\n.\r\n",
        )
        .await;
        assert_eq!(codes(&replies), ["220", "250", "250", "250", "354", "552"]);
        assert_eq!(shared.store.status("utsav").unwrap().exists, 0);
    }
}
