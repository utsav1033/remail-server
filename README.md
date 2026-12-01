# remail-server

A prototype email server in Rust, built to answer one question: can a single machine keep 100,000 email users connected at the same time, where most emails are around 100 KB and 1 in 10 carries an image of up to 5 MB, without memory getting out of hand?

It receives mail over SMTP and serves it to mail apps over IMAP. Every connection is handled by an event-driven core (Tokio), so an idle connection costs about 3 KB instead of a thread. Each email is stored once no matter how many people open it, and anything over 128 KB lives on disk and moves in 64 KB pieces. At 100k users that comes to roughly 11 GB of memory and 50 GB of disk, with the network, not the server, as the limit.

The design, numbers and trade-offs are in [WRITEUP.md](WRITEUP.md).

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

## What's not here

Mail isn't kept across restarts, and there's no encryption, login security, delivery to other providers, or folders, search and push. Those are what a production server builds on top of this core.
