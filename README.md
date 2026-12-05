# remail-server

A prototype email server in Rust, built to answer one question: can a single machine keep 100,000 email users connected at the same time, where most emails are around 100 KB and 1 in 10 carries an image of up to 5 MB, without memory getting out of hand?

It receives mail over SMTP and serves it to mail apps over IMAP. Every connection is handled by an event-driven core (Tokio), so an idle connection costs about 3 KB instead of a thread. Each email is stored once no matter how many people open it, and anything over 128 KB lives on disk and moves in 64 KB pieces. At 100k users that comes to roughly 11 GB of memory and 50 GB of disk, with the network, not the server, as the limit.

The full design write-up is in [WRITEUP.md](WRITEUP.md).

## How it works

![one path for every request](docs/images/full.png)

- **Event-driven core.** Each connection is a Tokio task. The OS (epoll) reports which sockets have activity, and 16 worker threads (one per core) run only those tasks. An idle connection is its saved task state, about 3 KB in RAM, and costs no CPU.
- **Connection caps as backpressure.** A semaphore caps connections (120,000 IMAP, 1,024 SMTP). A slot is taken before `accept()`, so at the cap new clients wait in the kernel's accept queue instead of being dropped.
- **Mailbox store.** An in-memory map of user to mailbox, fixed at startup so the map itself needs no lock. Each mailbox has its own read-write lock, held only to append a delivery or copy out pointers, never while sending bytes.
- **Stored once, shared by reference.** Message bodies are reference-counted (`Bytes` / `Arc`), so delivering to 100 recipients or serving 10,000 readers copies a pointer, not the email.
- **Size split at 128 KB.** Smaller bodies live in RAM. Bigger ones are streamed to an unnamed spool file on disk in 64 KB chunks while they arrive, and streamed back out in 64 KB chunks on fetch. Disk I/O runs on Tokio's blocking pool, and at most 2,048 disk streams run at once (a 128 MB ceiling on chunk buffers).
- **Limits and timeouts.** 4 KB max command line, 10 MB max email, 100 recipients; idle timeouts of 60 s (SMTP) and 30 min (IMAP).

**At 100k connections** (10% of users with a 5 MB image): about 11 GB of RAM and 50 GB of disk, throughput capped by the 2 Gbps network at roughly 2,500 emails of 100 KB per second. Opening a 100 KB email takes 0.3 to 0.4 ms for a single user. CPU per email is about 0.5 ms to receive and parse a 100 KB email and 0.07 ms to send one, so full network load in both directions keeps about 2 of 16 cores busy. Almost half of the receive cost is per-line function-call overhead (an async read and a timeout for every line), so reading incoming mail in larger blocks is the next optimization. Measured on a 4-core machine up to 19k connections; the 100k figures are projected.

**Protocol support (a subset).** SMTP: `HELO`/`EHLO` (SIZE, 8BITMIME, PIPELINING), `MAIL FROM`, `RCPT TO`, `DATA`, `RSET`, `NOOP`, `QUIT`. IMAP: `CAPABILITY`, `LOGIN`, `SELECT`/`EXAMINE` INBOX (read-only), `LIST`, `FETCH`/`UID FETCH` (FLAGS, UID, RFC822.SIZE, BODY[], BODY.PEEK[], BODY[HEADER]), `NOOP`, `LOGOUT`.

## Getting started

You need Docker. Start the server:

```bash
git clone https://github.com/utsav1033/remail-server
cd remail-server
docker compose up -d --build server
```

It listens on port 2525 for SMTP and 1143 for IMAP.

## Load test

The load tester needs no real data. It creates test accounts and sample emails (100 KB of text, plus a 5 MB image for 10% of users), delivers them over SMTP, opens the IMAP connections, downloads, keeps them idle, and prints memory per connection, throughput and latency.

100k connections spread over 1,000 accounts:

```bash
docker compose run --rm bench
```

100k connections where every user has their own emails (needs about 55 GB of free disk):

```bash
docker compose run --rm bench --imap 127.0.0.1:1143,127.0.0.2:1143 --connections 100000 --users 100000
```

20k downloads at the same moment:

```bash
docker compose run --rm bench --connections 20000 --users 20000 --ramp 20000
```

The tester connects through two local addresses because one address can only open about 64k connections to a single port. `docker compose run --rm bench --help` lists every option.

## Send and read an email by hand

Send one with curl:

```bash
printf 'Subject: hello\r\n\r\nHi there.\r\n' > mail.txt
```

```bash
curl smtp://localhost:2525 --mail-from me@example.com --mail-rcpt utsav@local -T mail.txt
```

Read it back:

```bash
curl "imap://localhost:1143/INBOX;UID=1" -u utsav:password
```

## Without Docker

Needs Rust 1.85 or newer. For load tests, raise the open-file limit first (`ulimit -n` above the number of connections) in both terminals.

```bash
cargo run --release -- --config config/bench.toml
```

```bash
cargo run --release --bin remail-bench -- --connections 10000
```

Run the tests:

```bash
cargo test
```

## Configuration

Settings live in a TOML file; every key is optional. [`config/remail.toml`](config/remail.toml) lists them all with their defaults (ports, users, connection caps, size limits, timeouts, the 128 KB memory threshold, the spool folder, the disk-stream cap). [`config/bench.toml`](config/bench.toml) is the load-test setup: 100k demo accounts and the `XSTATS` command the tester uses to read server memory.

## Code layout

```
src/
  main.rs            start the server, stop on Ctrl-C / SIGTERM
  lib.rs             shared state and the two listeners
  config.rs          settings and defaults
  net.rs             accept loop with connection cap; line reader with size limit and timeout
  smtp/              SMTP command parser and session state machine
  imap/              IMAP command parser, sequence sets, session
  store/             mailbox index (memory.rs) and RAM/disk bodies with 64 KB streaming (body.rs)
  bin/remail-bench.rs  load tester
tests/end_to_end.rs  real sockets: send over SMTP, read over IMAP
```

## What's not here

Mail isn't kept across restarts, and there's no encryption, login security, delivery to other providers, or folders, search and push. Those are what a production server builds on top of this core.
