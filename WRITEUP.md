# remail-server: design notes

## 1. What it is

A minimal mail server in async Rust: **SMTP** to receive mail for local users and
**IMAP** to read it (log in, select INBOX, list and fetch). The goal is to show the
core of a Rust mail server, with a focus on what was asked in the interview: lots of
concurrent IMAP connections, a mix of 100 KB mails and 5 MB images, and low memory
per connection. Small mails live in RAM; big ones are streamed to disk in 64 KB chunks.
Out of scope on purpose: TLS, SMTP AUTH, outbound delivery, SPF/DKIM/DMARC,
flags/folders/SEARCH/IDLE, and durability (the disk is overflow space, not a database:
mail does not survive a restart).

## 2. Architecture

```
            ┌────────────── tokio runtime (one worker thread per core) ──────────────┐
SMTP :2525 ─┤ accept loop ─► task per connection ─► Spool ─► deliver(Body) ────┐   │
            │                                                                   ▼   │
            │   MailStore (trait): index in RAM, HashMap<user, RwLock<Mailbox>>     │
            │   Body: ≤128 KB → RAM (Bytes) | >128 KB → spool file (64 KB chunks)   │
            │                                                                   │   │
IMAP :1143 ─┤ accept loop ─► task per connection ─► fetch() → Body.write_to ◄───┘   │
            └────────────────────────────────────────────────────────────────────────┘
```

`net.rs` holds the shared plumbing: the accept loop and a line reader. `smtp/` and `imap/`
each have a pure parser (unit-tested) and a session state machine. They are generic over
the stream type, so tests run them over in-memory pipes. Storage sits behind
`trait MailStore`; message bytes sit behind `Body`, so the protocol code doesn't know
or care whether a message is in RAM or on disk.

## 3. Concurrency model

- **One Tokio task per connection.** A task is a heap-allocated state machine (the IMAP
  session future is **≤ 1 KB**, enforced by a test), not an OS thread with an MB-sized
  stack. 100k connections means 100k small heap objects multiplexed over epoll by a
  handful of threads.
- **Locks: one `RwLock` per mailbox; none on the mailbox map.** Users are fixed at
  startup, so the map is immutable and needs no lock. Different users never contend.
  IMAP (reads) far outnumbers SMTP (writes), so readers of a mailbox share its lock. It's
  `std::sync::RwLock`, because the critical sections only push to a Vec or copy pointers
  and never `.await`. **The lock is never held while writing to a socket**, so a slow
  client can't block delivery.
- **Backpressure.** A `Semaphore` per protocol caps connections. A permit is taken
  *before* `accept()`, so when the server is full it stops accepting and clients wait in
  the kernel backlog. Every read has a timeout (SMTP 60 s; IMAP 30 min, per the RFC).
  Lines and messages have size limits, so no client can make us buffer without bound.

## 4. Memory choices

- **Small mail in RAM, big mail on disk** (threshold configurable, default 128 KB). Receiving:
  a message is collected in RAM until it passes 128 KB, then written to a spool file in
  64 KB chunks, so **a message being received never holds more than ~128 KB of RAM**,
  whether it's 200 KB or 10 MB. Sending: disk bodies go out in 64 KB chunks; at most
  2,048 disk streams run at once (a fixed **128 MB budget**), and extra readers wait.
- **Stored once, shared by reference.** RAM bodies are `Bytes`, disk bodies an
  `Arc<file>`; delivering to N recipients or serving N readers copies a pointer, not
  the message. RAM bodies are written straight from the shared buffer to the socket.
- **Spool files are created already deleted** (`O_TMPFILE`): the kernel frees the
  space when the last reference is dropped or the process exits. No cleanup code, and no
  orphaned files after a crash.
- **Idle IMAP connections are lean.** 256-byte read buffer; line and response buffers
  freed after every command; no `BufWriter` (8 KB × 100k = 800 MB); no stream `split()`.

## 5. Throughput, latency and memory: measured

4-vCPU sandbox, load generator on the same machine (so these are conservative).
1,000 users, 100 KB text each + a 5 MB image for 10%; 10% of connections fetch an image.

| measure                                             | result                                 |
|-----------------------------------------------------|----------------------------------------|
| server memory per idle IMAP connection              | **2.5–3.1 KB**                         |
| one user, idle server: login + select + fetch 100 KB | **0.3–0.4 ms**                        |
| one user, idle server: fetch a 5 MB image from disk | **6–8 ms**                             |
| under load (1,000 in flight): p50 / p99             | 50–90 ms / 0.6–1.5 s                   |
| new connections (connect + LOGIN + SELECT + FETCH)  | 4,700–7,400 / s                        |
| FETCH throughput: all in RAM / RAM+disk / all disk  | 4.3 / 2.8–3.6 / 2.4 GB/s               |
| SMTP ingest                                         | 430–700 MB/s (~5,000 × 100 KB mails/s) |
| RAM used to store 598 MB of mail (RAM+disk mode)    | 106 MB (images on disk)                |

**Cost of chunking and parsing.** Streaming from disk costs ~3× the CPU per byte of
streaming from RAM (~1 vs ~0.35 CPU-seconds per GB): one extra copy (page cache → our
64 KB chunk) plus a hop to Tokio's blocking pool per chunk. RAM cost is fixed: 64 KB per
active stream, capped at 128 MB. Parsing: profiling showed byte-by-byte line scanning was
60% of ingest CPU; switching to SIMD `memchr` halved ingest instructions (132M → 66M per
10 MB, ~6.6 instructions per byte). What remains is per-line async and timer overhead.

**Projection for 100k on the 16 vCPU / 32 GB VM:** ~0.3 GB for connection state,
~0.4 GB kernel socket state, ≤128 MB of disk-stream chunks, plus whatever mail is kept in
RAM: **~1–1.5 GB** for 100k connections. Unique mail per user (90k × 100 KB + 10k × 5 MB)
= 9 GB in RAM + 50 GB on disk: fits the VM (32 GB RAM, 100 GB disk).

**Bottlenecks, in order:**
1. **Network.** Loopback runs at GB/s; a real 2 Gbps NIC is 250 MB/s, i.e. ~2,500
   × 100 KB fetches/s. On the VM the NIC saturates long before CPU or RAM.
2. **Copying bytes** (RAM → socket, disk → chunk → socket). `sendfile` would remove a copy.
3. **Kernel send buffers** for big fetches: each socket can queue up to `tcp_wmem` max
   (4 MB). The 2,048-stream cap bounds ours; `SO_SNDBUF` tuning bounds the kernel's.
4. Lock contention is unlikely: locks are per mailbox and held for nanoseconds.

## 6. Next steps

- **Durability:** named spool files + an on-disk index (Maildir or append-only log),
  fsync on delivery, recovery on startup; flags persisted (then drop READ-ONLY).
- **Zero-copy disk FETCH** with `sendfile`, and `io_uring` instead of the blocking pool.
- **TLS (STARTTLS / implicit) via rustls, SMTP AUTH, hashed passwords** (argon2),
  login rate-limiting.
- **Outbound delivery** with a durable retry queue; SPF/DKIM/DMARC checks on inbound mail.
- **More IMAP:** IDLE (push on delivery via a `tokio::sync::broadcast` per mailbox),
  STORE/EXPUNGE, SEARCH, multiple folders, literals in commands.
- **Even leaner idle connections:** wait with `readable()` and `try_read()` into a
  per-thread buffer, so an idle connection holds *no* read buffer at all; `mimalloc`.
- **Decoupled ingest:** SMTP hands finished messages over an `mpsc` channel to a writer
  task (a natural point for disk batching and backpressure).
- **Ops:** Prometheus metrics instead of `XSTATS`, graceful drain on shutdown, sharding
  mailboxes across nodes.
