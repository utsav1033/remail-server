# remail-server: design notes

## 1. What it is

A minimal mail server in async Rust: **SMTP** to receive mail for local users and
**IMAP** to read it (log in, select INBOX, list and fetch). The goal is to show the
core of a Rust mail server, with a focus on what was asked in the interview: lots of
concurrent IMAP connections, a mix of 100 KB mails and 5 MB images, and low memory
per connection. Out of scope on purpose: TLS, SMTP AUTH, outbound delivery,
SPF/DKIM/DMARC, flags/folders/SEARCH/IDLE, persistence.

## 2. Architecture

```
            ┌────────────── tokio runtime (one worker thread per core) ──────────────┐
SMTP :2525 ─┤ accept loop ─► task per connection ─► deliver(recipients, Bytes) ─┐   │
            │                                                                   ▼   │
            │                       MailStore (trait)  ─  MemoryStore:              │
            │                       HashMap<user, RwLock<Mailbox{Vec<Message>}>>    │
            │                                                                   │   │
IMAP :1143 ─┤ accept loop ─► task per connection ─► fetch() → Bytes handles ◄───┘   │
            └────────────────────────────────────────────────────────────────────────┘
```

`net.rs` holds the shared plumbing: the accept loop and a line reader. `smtp/` and `imap/`
each have a pure parser (unit-tested) and a session state machine. They are generic over
the stream type, so tests run them over in-memory pipes. Storage sits behind
`trait MailStore`, so a disk-backed store can replace it without touching protocol code.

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

- **A message is stored once, as `Bytes`** (an immutable, reference-counted buffer).
  Delivering to N recipients or serving N readers clones a pointer, not 5 MB.
  FETCH writes the literal header, then writes **straight from the shared buffer to the
  socket**: no per-reader copy, and `BODY[HEADER]` is a sub-slice of the same buffer.
- **SMTP DATA** is pre-allocated from the client's `SIZE=` hint (capped), and
  `shrink_to_fit` runs before freezing, so a 5 MB mail doesn't permanently sit in an 8 MB
  allocation. Measured overhead: 603 MB of memory for 598 MB of mail.
- **Idle IMAP connections are lean.** A 256-byte read buffer (commands are tiny); line
  and response buffers are freed after every command; no `BufWriter` (that would be
  8 KB × 100k = 800 MB); no stream `split()` (it allocates an `Arc`). The state holds
  only the user name and the `EXISTS` count.

## 5. Throughput and memory: measured

On a 4-vCPU sandbox (server and load generator on the same machine), 1,000 users,
100 KB text each plus a 5 MB image for 10% of users. 10% of connections fetch an image:

| measure                                           | result                          |
|---------------------------------------------------|---------------------------------|
| server memory per idle IMAP connection            | **2.55 KB** (RSS, 19k conns)    |
| host memory per connection (server + kernel, both socket ends) | 4.7 KB             |
| connection rate (connect + LOGIN + SELECT + FETCH) | ~6,500/s                       |
| FETCH throughput while ramping                    | ~3.8 GB/s                       |
| SMTP ingest                                       | ~400 MB/s                       |

Two measured tweaks got there: 3.47 KB → 2.99 KB (free line and response buffers while
idle) → 2.55 KB (256-byte read buffer instead of 512).

**Projection for 100k on the 16 vCPU / 32 GB VM:** about 255 MB of server memory for
connection state plus roughly 100–300 MB of kernel socket state: well under 1 GB besides
the stored mail itself. Idle connections cost no CPU (epoll only wakes active ones).

**Bottlenecks, in order:**
1. **Copying bytes into the kernel.** Every FETCH `write()` copies from our buffer into
   the socket buffer. That is where the CPU goes, not locks.
2. **Kernel send buffers for big fetches (the 5 MB / 10% case).** Each socket can queue up
   to `tcp_wmem` max (4 MB by default). 10k clients pulling 5 MB images at once could pin
   gigabytes of *kernel* memory, invisible in our RSS. Mitigations: a semaphore capping
   concurrent large literals, a smaller `SO_SNDBUF` for big transfers, or `sendfile` from disk.
3. **RAM as the store.** Fine for the demo. With unique 5 MB images per user,
   10k × 5 MB = 50 GB doesn't fit in 32 GB. That is why production needs disk + page cache.
4. Lock contention is unlikely: locks are per mailbox and held for nanoseconds.

## 6. Next steps

- **Persistence:** Maildir or an append-only file per mailbox, with `sendfile`/`mmap`
  for zero-copy FETCH from the page cache; flags and UIDs persisted (then drop READ-ONLY).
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
