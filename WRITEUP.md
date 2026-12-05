# Prototyping an email server in Rust

**Assumptions.** One machine with 16 cores, 32 GB of memory, 100 GB of storage and a 2 Gbps network. An average email is about 100 KB, and 10% of emails carry an image of up to 5 MB. 100,000 users are connected at the same time. The goal is an email server that holds all of those connections at once, using an event-driven architecture.

**Core design decisions.**

1. An idle connection costs a few KB instead of a dedicated thread. That saves a lot of memory and CPU.
2. Every email is stored once, no matter how many people open it. No duplicates.
3. Emails up to 128 KB stay in memory. Anything bigger lives on disk and moves in 64 KB pieces, so a big email is never loaded into memory whole.
4. It's written in Rust, which gives C-level control over memory without a garbage collector, and catches whole classes of memory and threading bugs at compile time instead of at runtime.

![where this server sits in email delivery](docs/images/simple.png)

When someone sends you an email, their app hands it to their provider's mail server, which delivers it over SMTP to your mail server. Your server stores it in your mailbox, and your phone and laptop read it from there over IMAP. This prototype is the recipient's mail server: receiving, storing, and serving mail to apps.

## 1. the starting point

The main job of an email server is to receive mail through SMTP (Simple Mail Transfer Protocol) and let people read it through IMAP (Internet Message Access Protocol).

The vanilla design gives every connected user a dedicated thread. When an email arrives, that thread reads the whole email into memory and then saves it to the mailbox. When someone opens an email, their thread loads the whole email into memory again and sends it. That's fine for a few hundred users, but it breaks under our load in two ways: threads stop scaling long before 100k connections, and memory grows with every email being received or read.

We'll add the load in steps: first 100k concurrent connections, then bigger emails, then many users and devices sharing the same mail.

## 2. 100k users stay connected

Most of these connections are live, but very little happens on them. Email apps don't connect, check and leave; they stay connected all day and check in every so often. So at any moment almost all 100k connections are idle. Giving each one its own thread isn't feasible: 100k threads each reserve memory just to exist, and the machine spends more time switching between them than doing actual work.

So instead of a thread per connection, we use an event-driven architecture. The OS watches all 100k connections and hands the server only the ones where something happened: a new connection, a command, room to send the next piece of a download. 16 worker threads, one per core, handle those and move on. An idle connection costs no CPU, because nothing runs for it until the OS says it's ready.

Each waiting connection is just its saved state: who's logged in and where it left off. It sits in RAM until something happens, and it costs about 3 KB.

**End to end:** say 100k apps are connected and, at the same moment, a phone checks for new mail, a laptop opens an email, and a new user logs in. The OS reports just those three connections as ready, three workers handle them in a fraction of a millisecond each and go back to waiting, while the other 99,997 connections sit as ~3 KB records using no CPU.

## 3. emails get bigger

Now that we have handled 100k connections, we see how bigger emails are handled. Given our constraint that 10% of emails are up to 5 MB, we split by size with a hard limit of 128 KB:

- **emails up to 128 KB** are stored in RAM as soon as they arrive and stay there, whether or not anyone is connected. Opening one just sends it straight from memory.
- **anything bigger** is streamed to disk in 64 KB pieces as it arrives, so an incoming email never takes more than about 128 KB of RAM. It stays on disk, and only comes into RAM 64 KB at a time while someone is actually downloading it, each piece streamed onto the pipe (the user's connection) and then dropped.

The hard ceiling: at most 2,048 big downloads run at once, each holding one 64 KB piece, so all of them together never use more than 128 MB; extra downloads wait their turn.

## 4. many users, many devices, one copy

So far each of the 100k connections has been on its own. In real life they overlap: one person has their phone and laptop connected at the same time, and the same email lands in many inboxes, like a newsletter or a team announcement, and gets opened by lots of people.

None of that creates copies. Each device is just another connection to the same mailbox, and an email is stored only once: every mailbox that received it, and everyone reading it, points to that one copy. So 10,000 people opening the same 5 MB attachment use 5 MB, not 50 GB.

To stop all of this from clashing, each mailbox has its own lock. Many devices can read a mailbox at the same time, a new email locks it for an instant while it's added, and nobody holds the lock while an email is being downloaded, so a slow phone never holds up new mail. New mail shows up on every device the next time it checks in.

## resource budget for 100k users

**What the server keeps track of** (the data model):

- **each email:** an id, its size, and a pointer to where its bytes are (RAM if 128 KB or less, disk if bigger). About 56 bytes plus the email itself.
- **each mailbox:** the list of its emails and one lock. Every user's mailbox exists from startup.
- **each connection:** its ~3 KB saved state.

Now we fill up the machine one piece at a time.

**Memory (32 GB):**

| we add | it uses | running total |
|---|---|---|
| the server and 100k empty mailboxes | ~20 MB | ~0.02 GB |
| 100k connected users (~3 KB each in the server, ~3-4 KB each in the OS for the socket) | ~0.65 GB | ~0.7 GB |
| one 100 KB email per user, kept in RAM | ~10 GB | ~10.7 GB |
| emails arriving right now (up to 1,024 senders × ~128 KB) | up to ~0.13 GB | ~10.8 GB |
| big downloads in progress (up to 2,048 × 64 KB) | up to 0.13 GB | ~11 GB |

That leaves about 21 GB free, which the OS uses on its own to cache popular images from disk and to buffer network traffic.

**Disk (100 GB):** 10k users with a 5 MB image is ~50 GB. Small emails live in RAM, so that's all of it: ~50 GB used, ~50 GB free.

**CPU (16 cores), per email:**

| work | CPU per email |
|---|---|
| receive and parse a 100 KB email | ~0.5 ms |
| receive a 5 MB image (written to disk) | ~30 ms |
| send a 100 KB email (including login and lookup) | ~0.07 ms |
| send a 5 MB image (read from disk in 64 KB pieces) | ~4 ms |
| an idle connection | 0 |

Receiving costs about 7× more per byte than sending. Incoming mail is parsed line by line, and a 100 KB email is about 1,300 lines, each paying a fixed overhead of a read call, a scan for the line ending, a copy and a timeout check (roughly 500 instructions per 80-byte line). Sending is one bulk copy. At full network speed in both directions (250 MB/s each way), receiving takes about 1.25 to 1.75 cores, sending 0.2 to 0.4, and 100k apps checking in once a minute about 0.1: roughly 2 of 16 cores busy. These were measured on a 4-core machine with the load tester on the same box, so treat them as ±30%.

**Function call overhead (receive, parse, send), for one 100 KB email:**

| step | CPU | where it goes |
|---|---|---|
| receive: per-line call overhead | ~0.22 ms | an async read call for each of the ~1,300 lines, setting up and dropping its timeout timer, reading the clock |
| parse | ~0.18 ms | scanning each line for its ending, dot-unstuffing, the SMTP state machine |
| copy | ~0.05 ms | each line copied once into the email buffer |
| runtime and memory allocation | ~0.05 ms | scheduling the task, allocating buffers |
| send | ~0.07 ms | about 27k instructions of our own code (connect, login, lookup); the rest is the kernel copying the bytes to the socket |

Almost half of the cost of receiving is call overhead rather than real work, which makes reading incoming mail in large blocks instead of line by line the next optimization. The split comes from profiling the server while it received 10 MB of mail.

**Network (2 Gbps, about 250 MB/s):** this runs out first. 250 MB/s is about 2,500 small emails or 50 images per second. If 20k users open an email at the same moment (11.6 GB in total), the server alone gets through it in 3 to 4 seconds, but the network needs about 46 seconds.

**Bottom line:** about 11 of 32 GB of memory and 50 of 100 GB of disk, about 2 of 16 cores, and the network is the real limit.

## numbers

**At 100k connected users, 10% of them with 5 MB images, this is the roofline:**

- **memory:** about 11 GB of 32 GB
- **disk:** about 50 GB of 100 GB
- **CPU:** about 2 of 16 cores at full network load in both directions; the server can serve 2.4 to 4.3 GB/s, far more than the network carries
- **throughput:** capped by the network at about 250 MB/s, which is roughly 2,500 emails of 100 KB, or 50 images of 5 MB, per second
- **latency:** 0.3 to 0.4 ms to open a 100 KB email and 6 to 8 ms for a 5 MB image; 50 to 90 ms when 1,000 requests arrive at once

Measured on a 4-core test machine with up to 19,000 connections; the 100k figures are projected from those runs.

## why Rust

- **Tokio** is the Rust library that runs the event-driven part: it keeps the 100k waiting connections, gets told by the OS which ones have activity, and runs those on the 16 worker threads.
- **predictable memory:** Rust knows exactly how big each connection's saved state is before the program even runs, which is how a waiting connection stays at ~3 KB.
- **no garbage collector:** memory is freed the moment it's not needed, so there are no pauses. Go, for example, periodically scans all memory, which costs extra memory and pauses at 100k connections.
- **safe sharing:** one email copy read by thousands of people can't be deleted or changed while someone is reading it. Rust checks this when the code is compiled; in C++ this is a classic source of crashes.
- **no data corruption between threads:** code where two threads could change the same data at once doesn't compile.

## the whole system

![one path for every request](docs/images/full.png)

1. **email in:** a sender opens a TCP connection and hands over the email using SMTP. Like every connection, it's accepted under the cap, waits as a ~3 KB record, and a worker picks it up when data arrives.
2. **add:** the worker adds the email to each recipient's mailbox, stored once.
3. **store:** emails up to 128 KB go to memory; bigger ones are written to disk in 64 KB pieces.
4. **asks for mail:** a mail app, connected all along over IMAP, asks for new mail. Its waiting connection wakes up and goes to a worker.
5. **look up:** the worker briefly locks that mailbox, finds the email and gets a pointer to the stored copy.
6. **sent back:** the email goes back to the app (big ones 64 KB at a time), and the connection goes back to waiting.

## trying it

Full instructions are in the [GitHub README](https://github.com/utsav1033/remail-server). In short:

```bash
git clone https://github.com/utsav1033/remail-server
cd remail-server
docker compose up -d --build server
docker compose run --rm bench
```

To give every one of the 100k users their own emails (needs about 55 GB of free disk):

```bash
docker compose run --rm bench --imap 127.0.0.1:1143,127.0.0.2:1143 --connections 100000 --users 100000
```

## bottom line

This is a Rust prototype email server, built to load test 100k concurrent connections on this machine configuration. It isn't a complete system ready to deploy: running it for real would still need TLS, authentication, mail that survives restarts, delivery to other providers, and the rest of IMAP such as folders, search and push.
