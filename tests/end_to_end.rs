//! Starts a real server on random ports, sends mail over SMTP, and reads it
//! back over IMAP, all through real TCP sockets.

use std::net::SocketAddr;
use std::time::Duration;

use remail_server::Server;
use remail_server::config::Config;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

async fn start_server() -> (SocketAddr, SocketAddr) {
    let config = Config {
        smtp_addr: "127.0.0.1:0".parse().unwrap(), // port 0 = pick a free port
        imap_addr: "127.0.0.1:0".parse().unwrap(),
        ..Config::default()
    };
    let server = Server::bind(config).await.unwrap();
    let addrs = (server.smtp_addr().unwrap(), server.imap_addr().unwrap());
    tokio::spawn(server.run());
    addrs
}

/// Sends one line and returns the final reply line (skipping `250-` continuation lines).
async fn smtp(conn: &mut BufReader<TcpStream>, line: &str) -> String {
    conn.get_mut().write_all(line.as_bytes()).await.unwrap();
    let mut reply = String::new();
    loop {
        reply.clear();
        conn.read_line(&mut reply).await.unwrap();
        if reply.as_bytes().get(3) != Some(&b'-') {
            return reply;
        }
    }
}

/// Sends a tagged IMAP command and returns everything up to its tagged reply.
async fn imap(conn: &mut BufReader<TcpStream>, tag: &str, command: &str) -> String {
    conn.get_mut()
        .write_all(format!("{tag} {command}\r\n").as_bytes())
        .await
        .unwrap();
    let mut response = String::new();
    let done = format!("{tag} ");
    loop {
        let start = response.len();
        conn.read_line(&mut response).await.unwrap();
        if response[start..].starts_with(&done) {
            return response;
        }
    }
}

#[tokio::test]
async fn mail_sent_over_smtp_is_readable_over_imap() {
    let (smtp_addr, imap_addr) = start_server().await;

    // --- Send ---
    let mut s = BufReader::new(TcpStream::connect(smtp_addr).await.unwrap());
    let mut greeting = String::new();
    s.read_line(&mut greeting).await.unwrap();
    assert!(greeting.starts_with("220"));
    assert!(smtp(&mut s, "EHLO test\r\n").await.starts_with("250 "));
    assert!(
        smtp(&mut s, "MAIL FROM:<sender@example.com>\r\n")
            .await
            .starts_with("250")
    );
    assert!(
        smtp(&mut s, "RCPT TO:<utsav@local>\r\n")
            .await
            .starts_with("250")
    );
    assert!(smtp(&mut s, "DATA\r\n").await.starts_with("354"));
    let reply = smtp(&mut s, "Subject: hello\r\n\r\nIt works.\r\n..dot\r\n.\r\n").await;
    assert!(reply.starts_with("250"), "{reply}");
    assert!(smtp(&mut s, "QUIT\r\n").await.starts_with("221"));

    // --- Read ---
    let mut i = BufReader::new(TcpStream::connect(imap_addr).await.unwrap());
    let mut greeting = String::new();
    i.read_line(&mut greeting).await.unwrap();
    assert!(greeting.starts_with("* OK"));
    assert!(
        imap(&mut i, "a1", "LOGIN utsav password")
            .await
            .contains("a1 OK")
    );
    assert!(
        imap(&mut i, "a2", "SELECT INBOX")
            .await
            .contains("* 1 EXISTS")
    );

    let body = "Subject: hello\r\n\r\nIt works.\r\n.dot\r\n";
    let response = imap(&mut i, "a3", "UID FETCH 1:* (RFC822.SIZE BODY[])").await;
    let expected = format!(
        "* 1 FETCH (UID 1 RFC822.SIZE {len} BODY[] {{{len}}}\r\n{body})\r\na3 OK",
        len = body.len()
    );
    assert!(response.starts_with(&expected), "{response}");

    assert!(imap(&mut i, "a4", "LOGOUT").await.contains("a4 OK"));
}

#[tokio::test]
async fn large_message_round_trip() {
    let (smtp_addr, imap_addr) = start_server().await;
    // A 5 MB "image": base64-like 76-char lines, as a mail client would send.
    let line = "A".repeat(76);
    let mut body = String::from("Subject: photo\r\nContent-Type: image/jpeg\r\n\r\n");
    while body.len() < 5 * 1024 * 1024 {
        body.push_str(&line);
        body.push_str("\r\n");
    }

    let mut s = BufReader::new(TcpStream::connect(smtp_addr).await.unwrap());
    let mut greeting = String::new();
    s.read_line(&mut greeting).await.unwrap();
    smtp(&mut s, "HELO test\r\n").await;
    smtp(&mut s, &format!("MAIL FROM:<a@b> SIZE={}\r\n", body.len())).await;
    smtp(&mut s, "RCPT TO:<utsav@local>\r\n").await;
    smtp(&mut s, "DATA\r\n").await;
    let reply = smtp(&mut s, &format!("{body}.\r\n")).await;
    assert!(reply.starts_with("250"), "{reply}");

    let mut i = BufReader::new(TcpStream::connect(imap_addr).await.unwrap());
    let mut greeting = String::new();
    i.read_line(&mut greeting).await.unwrap();
    imap(&mut i, "a1", "LOGIN utsav password").await;
    imap(&mut i, "a2", "SELECT INBOX").await;
    i.get_mut()
        .write_all(b"a3 FETCH 1 BODY[]\r\n")
        .await
        .unwrap();

    let mut header = String::new();
    i.read_line(&mut header).await.unwrap();
    assert_eq!(header, format!("* 1 FETCH (BODY[] {{{}}}\r\n", body.len()));
    let mut received = vec![0; body.len()];
    tokio::time::timeout(Duration::from_secs(10), i.read_exact(&mut received))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(received, body.as_bytes());
}
