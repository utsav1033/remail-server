//! `remail-bench`: load test for remail-server.
//!
//! 1. Seed: deliver a text message (default 100 KB) to every demo user over
//!    SMTP, plus an "image" (default 5 MB) to a share of users (default 10%).
//! 2. Connect: open N IMAP connections. Each logs in, selects INBOX and
//!    fetches one message: the image if its user has one, else the text.
//! 3. Hold: keep every connection open (idle) and ask the server for its
//!    memory via `XSTATS`, then report memory per connection.
//!
//! The server needs `demo_users >= --users` and `enable_xstats = true`
//! (see config/bench.toml).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use clap::Parser;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::Semaphore;

#[derive(Parser, Clone)]
#[command(about = "Load test: many IMAP connections fetching 100 KB mails and 5 MB images")]
struct Args {
    /// Server SMTP address.
    #[arg(long, default_value = "127.0.0.1:2525")]
    smtp: SocketAddr,
    /// Server IMAP address(es), comma separated. Connections are spread
    /// across them. Each destination IP gives the client its own ~64k
    /// ephemeral ports, so on one machine use e.g.
    /// 127.0.0.1:1143,127.0.0.2:1143 to go past 64k connections.
    #[arg(long, value_delimiter = ',', default_value = "127.0.0.1:1143")]
    imap: Vec<SocketAddr>,
    /// Number of demo users (user0..userN-1) to spread connections over.
    #[arg(long, default_value_t = 1000)]
    users: u32,
    /// IMAP connections to open and hold.
    #[arg(long, default_value_t = 10_000)]
    connections: u32,
    /// Size of the text message every user gets.
    #[arg(long, default_value_t = 100)]
    text_kb: usize,
    /// Size of the image message.
    #[arg(long, default_value_t = 5)]
    image_mb: usize,
    /// Percent of users (and so of connections) that have and fetch an image.
    #[arg(long, default_value_t = 10)]
    image_percent: u32,
    /// Recipients per SMTP message while seeding. 1 = every mailbox gets its
    /// own copy (realistic). Higher = one stored copy shared by N mailboxes.
    #[arg(long, default_value_t = 1)]
    rcpt_per_message: usize,
    /// Parallel SMTP connections while seeding.
    #[arg(long, default_value_t = 16)]
    smtp_parallel: usize,
    /// Max IMAP connects + fetches in flight at once while ramping up.
    #[arg(long, default_value_t = 1000)]
    ramp: usize,
    /// How long to hold all connections open (idle) before closing them.
    #[arg(long, default_value_t = 20)]
    hold_secs: u64,
    /// Skip seeding (the server already has the mail).
    #[arg(long)]
    skip_seed: bool,
}

const MIB: f64 = 1024.0 * 1024.0;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    ensure!(!args.imap.is_empty(), "need at least one --imap address");
    let stats_addr = args.imap[0];

    println!(
        "remail-bench: {} connections, {} users, text {} KB, image {} MB for {}% of users",
        args.connections, args.users, args.text_kb, args.image_mb, args.image_percent
    );

    let before_seed = xstats(stats_addr)
        .await
        .context("XSTATS failed (is enable_xstats = true?)")?;

    // ---- 1. Seed ----
    if !args.skip_seed {
        let started = Instant::now();
        let bytes = seed(&args).await?;
        let secs = started.elapsed().as_secs_f64();
        println!(
            "seed:     {:.0} MB delivered over SMTP in {secs:.1}s ({:.0} MB/s)",
            bytes as f64 / MIB,
            bytes as f64 / MIB / secs
        );
    }
    let after_seed = xstats(stats_addr).await?;

    // ---- 2. Connect + fetch ----
    let started = Instant::now();
    let (streams, results) = connect_all(&args).await;
    let elapsed = started.elapsed().as_secs_f64();
    let failures: Vec<&String> = results.iter().filter_map(|r| r.as_ref().err()).collect();
    let mut latencies: Vec<Duration> = results
        .iter()
        .filter_map(|r| r.as_ref().ok().map(|o| o.latency))
        .collect();
    let fetched: u64 = results
        .iter()
        .filter_map(|r| r.as_ref().ok().map(|o| o.bytes))
        .sum();
    latencies.sort_unstable();

    println!(
        "connect:  {} ok, {} failed in {elapsed:.1}s ({:.0} conn/s)",
        streams.len(),
        failures.len(),
        streams.len() as f64 / elapsed
    );
    if let Some(first) = failures.first() {
        println!("          first error: {first}");
    }
    println!(
        "fetch:    {:.0} MB in total, {:.0} MB/s while ramping",
        fetched as f64 / MIB,
        fetched as f64 / MIB / elapsed
    );
    if !latencies.is_empty() {
        let pct =
            |p: f64| latencies[((latencies.len() - 1) as f64 * p) as usize].as_secs_f64() * 1e3;
        println!(
            "latency:  connect+login+select+fetch p50 {:.1} ms, p99 {:.1} ms, max {:.1} ms",
            pct(0.5),
            pct(0.99),
            pct(1.0)
        );
    }

    // ---- 3. Hold idle connections and measure ----
    tokio::time::sleep(Duration::from_secs(2)).await; // let queues drain
    let peak = xstats(stats_addr).await?;
    let n = streams.len().max(1) as f64;
    let rss_delta = peak.get("rss_bytes") - after_seed.get("rss_bytes");

    println!();
    println!("server memory (RSS):");
    println!(
        "  at start         {:>9.1} MB",
        before_seed.get("rss_bytes") / MIB
    );
    println!(
        "  after seeding    {:>9.1} MB   (mail kept in RAM; {:.1} MB more spooled on disk)",
        after_seed.get("rss_bytes") / MIB,
        after_seed.get("spooled_bytes") / MIB
    );
    println!(
        "  {:>6} conns     {:>9.1} MB   (+{:.1} MB = {:.2} KB per connection)",
        peak.get("imap_connections") as u64 - 1, // minus our XSTATS connection
        peak.get("rss_bytes") / MIB,
        rss_delta / MIB,
        rss_delta / n / 1024.0
    );
    println!(
        "kernel TCP buffers {:>9.1} MB   (queued socket data, this netns)",
        peak.get("tcp_buffer_bytes") / MIB
    );
    let host_delta =
        after_seed.get("host_mem_available_bytes") - peak.get("host_mem_available_bytes");
    if host_delta > 0.0 {
        println!(
            "host memory used   {:>9.1} MB   ({:.2} KB per connection: server + kernel sockets,",
            host_delta / MIB,
            host_delta / n / 1024.0
        );
        println!(
            "                                  incl. the client side if bench runs on the same host)"
        );
    }

    println!(
        "\nholding {} idle connections for {}s...",
        streams.len(),
        args.hold_secs
    );
    tokio::time::sleep(Duration::from_secs(args.hold_secs)).await;
    let idle = xstats(stats_addr).await?;
    println!(
        "after idle hold    {:>9.1} MB RSS",
        idle.get("rss_bytes") / MIB
    );

    drop(streams);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let closed = xstats(stats_addr).await?;
    println!(
        "after closing      {:>9.1} MB RSS ({} IMAP connections left)",
        closed.get("rss_bytes") / MIB,
        closed.get("imap_connections") as u64 - 1
    );
    Ok(())
}

// ---------------------------------------------------------------- seeding

fn has_image(user: u32, percent: u32) -> bool {
    user % 100 < percent
}

/// A message of roughly `size` bytes: headers plus 76-character lines
/// (like base64 in a real attachment). No line starts with '.', so it
/// needs no dot-stuffing.
fn make_message(subject: &str, content_type: &str, size: usize) -> Vec<u8> {
    let mut msg = Vec::with_capacity(size + 80);
    msg.extend_from_slice(
        format!(
            "From: bench@example.com\r\nSubject: {subject}\r\nContent-Type: {content_type}\r\n\r\n"
        )
        .as_bytes(),
    );
    let line = b"QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVphYmNkZWZnaGlqa2xtbm9wcXJzdHV2d3h5ejAxMjM0\r\n";
    while msg.len() < size {
        msg.extend_from_slice(line);
    }
    msg
}

async fn seed(args: &Args) -> anyhow::Result<u64> {
    let text = Arc::new(make_message(
        "bench text",
        "text/plain",
        args.text_kb * 1024,
    ));
    let image = Arc::new(make_message(
        "bench image",
        "image/jpeg",
        args.image_mb * 1024 * 1024,
    ));

    // One job per SMTP transaction: (message, recipients).
    let mut jobs = Vec::new();
    let users: Vec<u32> = (0..args.users).collect();
    for chunk in users.chunks(args.rcpt_per_message.max(1)) {
        jobs.push((Arc::clone(&text), chunk.to_vec()));
    }
    let image_users: Vec<u32> = users
        .iter()
        .copied()
        .filter(|&u| has_image(u, args.image_percent))
        .collect();
    for chunk in image_users.chunks(args.rcpt_per_message.max(1)) {
        jobs.push((Arc::clone(&image), chunk.to_vec()));
    }
    // Text first for every user, so each mailbox is [text, image?].
    let bytes: u64 = jobs.iter().map(|(m, _)| m.len() as u64).sum();

    let jobs = Arc::new(std::sync::Mutex::new(
        jobs.into_iter().rev().collect::<Vec<_>>(),
    ));
    let mut workers = Vec::new();
    for _ in 0..args.smtp_parallel.max(1) {
        let jobs = Arc::clone(&jobs);
        let addr = args.smtp;
        workers.push(tokio::spawn(async move {
            let mut smtp = Smtp::connect(addr).await?;
            loop {
                let Some((message, users)) = jobs.lock().unwrap().pop() else {
                    break;
                };
                smtp.send(&message, &users).await?;
            }
            smtp.quit().await
        }));
    }
    for worker in workers {
        worker.await??;
    }
    Ok(bytes)
}

struct Smtp {
    conn: BufReader<TcpStream>,
    line: String,
}

impl Smtp {
    async fn connect(addr: SocketAddr) -> anyhow::Result<Self> {
        let stream = TcpStream::connect(addr)
            .await
            .with_context(|| format!("SMTP connect to {addr}"))?;
        let mut smtp = Self {
            conn: BufReader::new(stream),
            line: String::new(),
        };
        smtp.expect("220").await?;
        smtp.command("EHLO bench\r\n", "250").await?;
        Ok(smtp)
    }

    /// Reads a (possibly multi-line) reply and checks its code.
    async fn expect(&mut self, code: &str) -> anyhow::Result<()> {
        loop {
            self.line.clear();
            if self.conn.read_line(&mut self.line).await? == 0 {
                bail!("SMTP server closed the connection");
            }
            if self.line.as_bytes().get(3) != Some(&b'-') {
                break;
            }
        }
        ensure!(
            self.line.starts_with(code),
            "SMTP: expected {code}, got {:?}",
            self.line.trim_end()
        );
        Ok(())
    }

    async fn command(&mut self, line: &str, code: &str) -> anyhow::Result<()> {
        self.conn.get_mut().write_all(line.as_bytes()).await?;
        self.expect(code).await
    }

    async fn send(&mut self, message: &[u8], users: &[u32]) -> anyhow::Result<()> {
        self.command(
            &format!("MAIL FROM:<bench@example.com> SIZE={}\r\n", message.len()),
            "250",
        )
        .await?;
        for user in users {
            self.command(&format!("RCPT TO:<user{user}@local>\r\n"), "250")
                .await
                .context("is demo_users in the server config >= --users?")?;
        }
        self.command("DATA\r\n", "354").await?;
        self.conn.get_mut().write_all(message).await?;
        self.command(".\r\n", "250").await
    }

    async fn quit(mut self) -> anyhow::Result<()> {
        self.command("QUIT\r\n", "221").await
    }
}

// ---------------------------------------------------------------- IMAP

struct Outcome {
    latency: Duration,
    bytes: u64,
}

/// Opens every connection (at most `ramp` in flight) and returns the open
/// streams plus a per-connection result.
async fn connect_all(args: &Args) -> (Vec<TcpStream>, Vec<Result<Outcome, String>>) {
    let ramp = Arc::new(Semaphore::new(args.ramp));
    let mut tasks = Vec::with_capacity(args.connections as usize);
    for i in 0..args.connections {
        let permit = Arc::clone(&ramp)
            .acquire_owned()
            .await
            .expect("semaphore open");
        let addr = args.imap[i as usize % args.imap.len()];
        let user = i % args.users;
        // Mailbox is [text, image?]: fetch the image (2) if there is one.
        let seq = if has_image(user, args.image_percent) {
            2
        } else {
            1
        };
        tasks.push(tokio::spawn(async move {
            let result = one_connection(addr, user, seq).await;
            drop(permit);
            result
        }));
    }

    let mut streams = Vec::with_capacity(tasks.len());
    let mut results = Vec::with_capacity(tasks.len());
    for task in tasks {
        match task.await {
            Ok(Ok((stream, outcome))) => {
                streams.push(stream);
                results.push(Ok(outcome));
            }
            Ok(Err(err)) => results.push(Err(format!("{err:#}"))),
            Err(err) => results.push(Err(err.to_string())),
        }
    }
    (streams, results)
}

async fn one_connection(
    addr: SocketAddr,
    user: u32,
    seq: u32,
) -> anyhow::Result<(TcpStream, Outcome)> {
    let started = Instant::now();
    let stream = TcpStream::connect(addr)
        .await
        .with_context(|| format!("IMAP connect to {addr}"))?;
    stream.set_nodelay(true)?;
    let mut conn = BufReader::with_capacity(4096, stream);
    let mut line = String::new();

    conn.read_line(&mut line).await?;
    ensure!(line.starts_with("* OK"), "bad greeting {line:?}");
    imap_command(
        &mut conn,
        &mut line,
        &format!("a1 LOGIN user{user} password\r\n"),
        "a1",
    )
    .await?;
    imap_command(&mut conn, &mut line, "a2 SELECT INBOX\r\n", "a2").await?;

    // FETCH: read "* n FETCH (BODY[] {len}", then exactly len bytes.
    conn.get_mut()
        .write_all(format!("a3 FETCH {seq} BODY.PEEK[]\r\n").as_bytes())
        .await?;
    line.clear();
    conn.read_line(&mut line).await?;
    let len: u64 = line
        .rsplit_once('{')
        .and_then(|(_, rest)| rest.trim_end().strip_suffix('}'))
        .and_then(|n| n.parse().ok())
        .with_context(|| format!("unexpected FETCH response {:?}", line.trim_end()))?;
    // Discard the body without buffering it all (5 MB x 1000 in flight adds up).
    let copied = tokio::io::copy(&mut (&mut conn).take(len), &mut tokio::io::sink()).await?;
    ensure!(copied == len, "short literal");
    line.clear();
    conn.read_line(&mut line).await?; // ")"
    line.clear();
    conn.read_line(&mut line).await?;
    ensure!(line.starts_with("a3 OK"), "FETCH failed: {line:?}");

    // Keep only the socket; the BufReader's buffer is freed.
    Ok((
        conn.into_inner(),
        Outcome {
            latency: started.elapsed(),
            bytes: len,
        },
    ))
}

/// Sends a command and reads until its tagged reply, which must be OK.
async fn imap_command(
    conn: &mut BufReader<TcpStream>,
    line: &mut String,
    command: &str,
    tag: &str,
) -> anyhow::Result<()> {
    conn.get_mut().write_all(command.as_bytes()).await?;
    loop {
        line.clear();
        if conn.read_line(line).await? == 0 {
            bail!("server closed the connection");
        }
        if let Some(rest) = line.strip_prefix(tag) {
            ensure!(
                rest.starts_with(" OK"),
                "{} failed: {}",
                command.trim_end(),
                line.trim_end()
            );
            return Ok(());
        }
    }
}

// ---------------------------------------------------------------- XSTATS

struct Stats(HashMap<String, f64>);

impl Stats {
    fn get(&self, key: &str) -> f64 {
        self.0.get(key).copied().unwrap_or(0.0)
    }
}

async fn xstats(addr: SocketAddr) -> anyhow::Result<Stats> {
    let stream = TcpStream::connect(addr)
        .await
        .with_context(|| format!("IMAP connect to {addr}"))?;
    let mut conn = BufReader::new(stream);
    let mut line = String::new();
    conn.read_line(&mut line).await?;
    conn.get_mut()
        .write_all(b"s1 XSTATS\r\ns2 LOGOUT\r\n")
        .await?;
    let mut stats = HashMap::new();
    loop {
        line.clear();
        if conn.read_line(&mut line).await? == 0 {
            break;
        }
        if let Some(fields) = line.strip_prefix("* XSTATS ") {
            for field in fields.split_whitespace() {
                if let Some((key, value)) = field.split_once('=') {
                    stats.insert(key.to_owned(), value.parse().unwrap_or(0.0));
                }
            }
        }
        if line.starts_with("s1 BAD") {
            bail!("server has XSTATS disabled (set enable_xstats = true)");
        }
    }
    Ok(Stats(stats))
}
