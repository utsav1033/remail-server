# remail-server

A small SMTP (receive) + IMAP (read) server in async Rust, built to show how a
mail server can hold **100k concurrent IMAP connections in a few hundred MB**.
It's a prototype: small mails in RAM and big ones spooled to disk in 64 KB chunks
(not durable across restarts), a single INBOX per user, and a focused
subset of the protocols. The design and the numbers are in [WRITEUP.md](WRITEUP.md).

```
SMTP :2525 ──► smtp::session ──► MailStore (≤128 KB in RAM, bigger on disk) ──► imap::session ──► IMAP :1143
```

## Run

```bash
cargo run --release
```

This listens on SMTP `:2525` and IMAP `:1143`, with user `utsav` / `password` and domain `local`.
Use a config file for more users and limits (all keys are optional):

```bash
cargo run --release -- --config config/remail.toml
```

## Try it

Send a message with curl:

```bash
printf 'Subject: hello\r\n\r\nHi there.\r\n' > mail.txt
```

```bash
curl smtp://localhost:2525 --mail-from me@example.com --mail-rcpt utsav@local -T mail.txt
```

Read it back with curl (curl speaks IMAP too):

```bash
curl "imap://localhost:1143/INBOX;UID=1" -u utsav:password
```

Or talk to the servers by hand (`nc localhost 2525` / `nc localhost 1143`):

```text
EHLO me                         a1 LOGIN utsav password
MAIL FROM:<me@example.com>      a2 SELECT INBOX
RCPT TO:<utsav@local>           a3 FETCH 1:* (FLAGS RFC822.SIZE)
DATA                            a4 FETCH 1 BODY[]
Subject: hi                     a5 UID FETCH 1:* (UID BODY.PEEK[HEADER])
                                a6 LOGOUT
body
.
QUIT
```

## Supported

| SMTP (RFC 5321)                                     | IMAP (RFC 3501 subset)                                    |
|-----------------------------------------------------|-----------------------------------------------------------|
| HELO, EHLO (SIZE, 8BITMIME, PIPELINING)             | CAPABILITY, NOOP (announces new mail), LOGOUT             |
| MAIL FROM (with `SIZE=`), RCPT TO, DATA             | LOGIN, SELECT / EXAMINE INBOX (read-only), LIST           |
| RSET, NOOP, QUIT                                    | FETCH / UID FETCH: sets `n`, `n:m`, `n:*`, `a,b:c`        |
| dot-unstuffing, size and recipient limits           | items FLAGS, UID, RFC822.SIZE, RFC822, BODY[], BODY.PEEK[], BODY[HEADER], RFC822.HEADER |

Limits (all in config): max connections per protocol, max line length, max message
size, max recipients, SMTP timeout, IMAP idle timeout (30 min, per the RFC).

## Test

```bash
cargo test
```

```bash
cargo clippy --all-targets -- -D warnings
```

The tests cover the store, both parsers, both session state machines (over in-memory
pipes), and an end-to-end run with real sockets (SMTP in, IMAP out, including a 5 MB message).

## Load test (100k connections)

No real users or real mail are needed. `remail-bench` creates the whole load itself:

1. **Data:** it generates dummy emails (100 KB of text; a 5 MB "image" for 10% of
   users) and delivers them to the demo accounts `user0..userN` over real SMTP.
2. **Connections:** one machine opens all N IMAP connections. A connection is just a
   socket, and one Linux box can hold hundreds of thousands. Each one logs in, selects
   INBOX, fetches its message (text or image), then stays open and idle, like a mail app.
3. **Report:** connection rate, fetch throughput, latency (p50/p99), and server memory
   per connection (read from the server via the `XSTATS` command).

Run it with Docker (recommended on the benchmark VM):

```bash
docker compose up -d --build server
```

**Scenario A: 100k connections, 1,000 mailboxes** (memory per connection; ~600 MB of mail, ~1 min):

```bash
docker compose run --rm bench
```

**Scenario B: 100k connections, every user has their own mail** (9 GB of text in RAM +
50 GB of images on disk; needs ~55 GB free disk, a few minutes to load):

```bash
docker compose run --rm bench --imap 127.0.0.1:1143,127.0.0.2:1143 --connections 100000 --users 100000
```

Other knobs: `--connections`, `--users`, `--text-kb`, `--image-mb`, `--image-percent`,
`--ramp` (fetches in flight at once), `--hold-secs`. `remail-bench --help` lists them all.

The compose file raises the open-file limit to 1M, sets the kernel listen backlog,
and runs the bench in the server's network namespace. The bench connects to two
loopback IPs, which gives it 2 × ~64k client ports, enough for 100k connections.
Loopback has no network limit, so this measures the server itself. On a real 2 Gbps
NIC, bandwidth (250 MB/s) becomes the limit first.

Without Docker (needs `ulimit -n` above the connection count in both shells):

```bash
cargo run --release -- --config config/bench.toml
```

```bash
cargo run --release --bin remail-bench -- --connections 100000 --imap 127.0.0.1:1143,127.0.0.2:1143
```

## Layout

```
src/
  main.rs            CLI: load config, start listeners, handle Ctrl-C / SIGTERM
  lib.rs             Server (bind + run) and Shared (state shared by all connections)
  config.rs          ports, users, limits (TOML)
  net.rs             accept loop with a connection limit; line reader with length limit + timeout
  stats.rs           /proc memory probes for XSTATS
  store/             MailStore trait, mailbox index (one RwLock per mailbox),
                     Body/Spool: RAM or disk bodies, 64 KB chunked streaming
  smtp/              command parser + session state machine
  imap/              command parser, sequence sets, session
  bin/remail-bench.rs  load generator
tests/end_to_end.rs  real sockets: SMTP in, IMAP out
```
