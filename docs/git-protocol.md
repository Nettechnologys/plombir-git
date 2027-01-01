# Git Protocol Implementation Notes

> This document records the key technical details, protocol specifics, and hard-won
> lessons from implementing the Git Smart Protocol (V1 + V2) in Plombir Git.
> Intended for developers who maintain or extend the `rg-git` crate.

---

## Table of Contents

1. [pkt-line format](#1-pkt-line-format)
2. [Sideband-64k multiplexing](#2-sideband-64k-multiplexing)
3. [git-upload-pack (clone/fetch)](#3-git-upload-pack-clonefetch)
4. [git-receive-pack (push)](#4-git-receive-pack-push)
5. [SSH transport (russh)](#5-ssh-transport-russh)
6. [HTTP transport (Axum)](#6-http-transport-axum)
7. [Pitfalls log](#7-pitfalls-log)
8. [Git Smart Protocol V2](#8-git-smart-protocol-v2)

---

## 1. pkt-line format

### Packet types added in V2

Protocol V2 introduces two new special packets:

| Packet | Hex | Description |
|--------|-----|-------------|
| Flush | `0000` | End of the current phase (same as V1) |
| Delimiter | `0001` | Separates sections of a message (new in V2) |
| Response-End | `0002` | End of a response over a stateless connection (new in V2) |

### V1 pkt-line format

```
<4 hex digits of total length><payload>
```

- The 4-byte length header is hex and **includes its own 4 bytes**.
- So the maximum payload length is `0xffff - 4 = 65531` bytes (in practice usually capped at 65516).
- `0000` is the flush packet, signalling the end of the current "phase".

### Example

```
# "hello\n" (6-byte payload) -> total length 10
000ahello\n

# Flush packet
0000

# Delimiter packet (V2)
0001

# Response-End packet (V2)
0002
```

pkt-line is the basic transport unit of the Git protocol.

### Implementation location

`crates/rg-git/src/pkt_line.rs`

Key functions:
- `read_pkt_line(reader: &mut BufReader<R>)` — read one pkt-line
- `write_pkt_line(writer, pkt)` — write one pkt-line
- `write_flush(writer)` — write `0000`

### ⚠️ Common mistake

**Never use `read_line()` to read a pkt-line.**

`BufReader::read_line()` reads the 4-byte length header (e.g. `004a` in `004ahello\n`) as if it were part of the text content. When it later hits the binary bytes of a packfile it produces a UTF-8 decode error: `stream did not contain valid UTF-8`.

The correct approach:
```rust
let mut reader = BufReader::new(stream);
loop {
    match read_pkt_line(&mut reader).await? {
        PktLine::Flush => break,
        PktLine::Data(bytes) => { /* ... */ }
    }
}
```

---

## 2. Sideband-64k multiplexing

### Concept

sideband-64k lets the server send several kinds of data over a single connection:

| Band | Description |
|------|-------------|
| Band 1 (`\x01`) | Main data stream (packfile or report-status) |
| Band 2 (`\x02`) | Progress messages (shown on the client's stderr) |
| Band 3 (`\x03`) | Error messages (fatal error) |

### Format

```
<pkt-line containing a 1-byte band prefix + payload>
```

For example, sending 10 bytes of band-1 data:

```
# total = 4 (header) + 1 (band) + 10 (data) = 15 = 0x0f
000f\x01<10 bytes data>
```

### Flush semantics

A sideband flush (`0000`) signals the end of the entire sideband stream. Once the client
receives it, it stops reading sideband data.

### Implementation location

`crates/rg-git/src/sideband.rs`

Key functions:
- `write_sideband_data(writer, data)` — send band-1 data (auto-chunked)
- `write_sideband_progress(writer, message)` — send band-2 progress
- `write_sideband_error(writer, message)` — send band-3 error
- `write_sideband_flush(writer)` — send the sideband flush `0000`

---

## 3. git-upload-pack (clone/fetch)

### Protocol flow (Smart Protocol V1)

```
Client                          Server
  |                               |
  |  GET /info/refs?service=      |
  |  git-upload-pack              |
  |------------------------------>|
  |                               |
  |  <service header pkt-line>    |
  |  <ref advertisement>          |
  |  <flush>                      |
  |<------------------------------|
  |                               |
  | POST /git-upload-pack         |
  | want <sha1>\0<capabilities>   |
  | want <sha2>                   |
  | <flush>                       |
  | done                          |
  |------------------------------>|
  |                               |
  | NAK                           |
  | <packfile in sideband-64k>    |
  | <sideband flush>              |
  |<------------------------------|
```

In SSH mode the `GET /info/refs` step is skipped; a bidirectional stream is established
directly via `exec_request`.

No lock is held while a repository is read, so it can be renamed meanwhile. The server
opens its directory, checks that the repository the client was let in to still has that
address and, on Linux, that the address leads to what is open, and reads everything
through what it has open (`HeldDirectory`, `/proc/<pid>/fd/<n>`): refs, objects, and what
a `git` it starts is given. That needs Linux and a `/proc` the server can read its own
entry in; elsewhere the directory is read by its name, and the log warns of that once
("repositories are read by their name"). Forks have all their objects themselves, so
nothing is read from another repository.

Where the directory is read by its name, the server looks up the address of the repository
again once it has read the refs, or checked what a fetch asks for and already has, and
before it tells the client any of that. If the repository has another address by then, or
is deleted, the client is asked to try again: `503` with `Retry-After` for the refs in the
answer to `GET /info/refs`, and an `ERR` packet for the rest over HTTP and for everything
over SSH. The pack is sent after the last of these checks, without another one.

A rename moves the directory first and the address last. A request that comes in between
waits for up to two seconds, then follows the rename or finds nothing at the address. If the
rename takes longer, the answer is `503` with `Retry-After`, and over SSH "this repository
is being renamed or moved right now; try again in a moment". Up to 64 requests wait
at once; one more has that answer without the wait.

### Ref advertisement format

```
<pkt-line: "sha1 refname\0caps\n">  <- first line carries capabilities
<pkt-line: "sha2 refs/heads/main\n">
...
<flush: 0000>
```

### Capabilities (what we advertise)

```
SSH:  multi_ack_detailed side-band-64k thin-pack ofs-delta shallow deepen-since deepen-not deepen-relative agent=plombir-git/0.1
HTTP: multi_ack_detailed no-done side-band-64k thin-pack ofs-delta shallow deepen-since deepen-not deepen-relative agent=plombir-git/0.1
```

> Both strings live in `crates/rg-git/src/protocol/upload_pack.rs`
> (`UPLOAD_PACK_CAPABILITIES`, `HTTP_UPLOAD_PACK_CAPABILITIES`); the HTTP `info/refs`
> answer (`build_info_refs()` in `crates/rg-http/src/git_http.rs`) takes the second.
> `no-done` belongs to the stateless transport only.

### Shallow fetches over v0/v1

A v0/v1 request may carry `shallow <oid>` lines (the client's current boundaries) and one
of `deepen <n>`, `deepen-since <timestamp>` or `deepen-not <ref>` after its wants;
`deepen-relative` is a capability there, not a line. They are read into the same
`ShallowRequest` the v2 `fetch` command uses and answered by the same
`build_shallow_update`:

```
Client                                   Server
  | want <sha1>\0... deepen-relative?     |
  | shallow <oid>*                        |
  | deepen 1                              |
  | <flush>                               |
  |-------------------------------------->|
  |                    shallow <oid>*     |  <- new boundaries
  |                  unshallow <oid>*     |  <- boundaries that moved
  |                            <flush>    |
  |<--------------------------------------|
  | have ... / done                       |  <- negotiation as usual
```

Over HTTP every request repeats the wants and the depth, so every response starts with the
shallow update again. A stateless client with a depth first sends its wants alone and reads
only the update back; that request ends there, without a `NAK` — the client reads one there as
`expected shallow list` and dies. A depth-changing pack is built with the boundaries as
`--shallow` lines and without excluding the client's haves (card_28f9a52fcd9a).

### The two forms of want/have

In practice the macOS git client sends two forms, both of which must be supported:

**Form A** (NUL-separated capabilities):
```
want <sha1>\0side-band-64k ofs-delta\n
```

**Form B** (space-separated, common with macOS git):
```
want <sha1> side-band-64k ofs-delta\n
```

Implementation: first check whether a `\0` is present — if so it is Form A; otherwise check
position 46 (`"want " + 40-char SHA + space`).

### Pack generation

```bash
git -C <repo_path> pack-objects --revs --stdout
```

Standard input takes the wanted commits, one per line, and `^<sha>` for each commit
the client already has. Every want has been checked against the refs the client is
shown.

The pack is **never collected**. `git pack-objects` streams it out as it builds it, and
`protocol::pack_stream::stream_pack_objects` is the one place that reads it: one 65515-byte
chunk (the sideband payload ceiling, so a full chunk is exactly one band-1 pkt-line) moves from
git's stdout to the client at a time, for both V1 and V2. Collecting it into a `Vec` would make
the peak memory of a single clone the size of the repository, chosen by whoever runs
`git clone`.

Streaming moves the failure report: the exit status is only known after the last byte, by which
time part of the pack is already on the wire. A non-zero exit is therefore announced on
**sideband band 3** before the handler returns `Err`, so the client prints the reason and fails
rather than seeing an unexplained short pack.

---

## 4. git-receive-pack (push)

### Protocol flow

```
Client                          Server
  |                               |
  | <ref advertisement>           |
  | <flush>                       |
  |<------------------------------|
  |                               |
  | old_sha new_sha refname\0caps | <- update commands
  | old_sha new_sha refname       |
  | <flush>                       |
  | <packfile (raw bytes)>        |
  |------------------------------>|
  |                               |
  | <sideband band-1:             |
  |   report-status pkt-lines>    |
  | <sideband flush>              |
  |<------------------------------|
```

### Update command format

```
<old_sha> <new_sha> <refname>\0<capabilities>\n   <- first entry carries capabilities
<old_sha> <new_sha> <refname>\n                   <- subsequent entries
<flush: 0000>
<packfile binary data>
```

Special SHAs:
- `old_sha` all zeros: create a new ref
- `new_sha` all zeros: delete a ref

### Thin pack handling

The client sends a **thin pack** (whose delta bases are not necessarily contained in the pack).
It must be converted to a complete pack with `--fix-thin`:

```bash
git -C <repo_path> index-pack --fix-thin --stdin
```

Over both transports the push is first received whole, in memory if it is small and
in a file under `<repo_root>/.tmp/git-requests` otherwise: a client may take hours, and the repository can be
renamed meanwhile. Then the server takes the lock of the repository by its id, checks
that the push still has its address and its right to write, and only then indexes the
pack in a quarantine among the repository's objects, checks it and writes the refs
(`ArrivedPush` for SSH, `handle_git_receive_pack` for HTTP). Nothing of a push is in a
repository before that. A push that finds the disk full, in either place, is refused
with that reason and moves no ref.

**Experimental native path (opt-in, default off).** Setting
`PLOMBIR_GIT_NATIVE_INDEX_PACK=true` makes receive-pack index the
incoming pack in-process via `gix_pack::Bundle::write_to_directory` instead of
the `git index-pack` subprocess. The repository is passed as the thin-pack
base-object lookup — the native equivalent of `--fix-thin` — and the unpack is
interrupt-driven (a tripped wall-clock/idle watchdog aborts it). It is a PoC:
parity-tested against `git index-pack --fix-thin` on real thin packs, but it does
**not** remove the git dependency (pack generation, verify-commit, archive, etc.
still shell out), so it stays off by default.

### Requests that are still arriving

A git request up to 64 KiB is kept in memory. A larger one waits in a file, for which it
needs a place first (`rg_core::git_sessions::GitBodyRoom`):

| Limit | Value |
|---|---|
| Pushes on the disk at once, HTTP and SSH together | two for each core, at least 8 |
| Fetch requests on the disk at once | as many again |
| Of these for one account, or one address without an account | half |
| Time to arrive | 60 s, 1 s for each 16 KiB received, and for a push `[timeouts].git_idle_secs` once more, an hour at most |

Without a place nothing is written. Over HTTP the answer is `503` with `Retry-After`,
before the body is read if it says how long it is; over SSH it is in the report of the
push. A request over HTTP that arrives too slowly is answered `504`; a push over SSH is
closed. The time of a push runs from when it has its place, so git may pack its objects
before; that of a fetch, which is all there before it is sent, runs from the beginning,
for small ones too. With `git_idle_secs = 0` a push is allowed an hour of silence.

`[timeouts].git_idle_secs` applies besides, to small requests too. A push of more than
`http.postBuffer` (1 MiB) is sent while git still packs it. If that takes git longer than
`git_idle_secs` without sending anything, the push is cut off: raise the setting, or
`http.postBuffer` on the client, which then packs everything first.

These places are not those of the git sessions: a request takes one of those when all of
it is there, so slow uploads keep nobody from a clone or a fetch.

A push over HTTP that finds the disk full is answered `200` with a report that refuses
each of its refs, since git shows its user nothing of an answer with an error status. A
fetch gets `507`.

### Limits on a pushed pack

| Limit | Value | Past it |
|---|---|---|
| Packed size | 1 GiB | the push is refused |
| Unpacked size of all objects, deltas counted as sent | 16 GiB | refused at the header of the object that does not fit |
| Memory the indexer may ask for at once (the result of a delta) | 1 GiB | refused |
| Pack of a push that was refused already, packed or unpacked | 256 MiB | the rest is not read; the report is the same |

A refusal is a report, not a dropped connection: `unpack <reason>` and
`ng <ref> <reason>`. The memory limit is `GIT_ALLOC_LIMIT` of `git index-pack`
and `alloc_limit_bytes` of the native indexer. A file above
`core.bigFileThreshold` (512 MiB) is not affected by it: git sends such a file
whole and `index-pack` streams it. Only the native indexer holds it in memory.

### Checks on many refs at once

What a push is held to before any ref moves — complete objects, fast-forward rules,
required signatures, LFS locks — is asked about all of its refs together
(`protocol/push_checks.rs`), so the number of git processes does not grow with the number
of refs (card_b66ea260e2d8). A push that fails the completeness or the lock check costs
more: it is searched for the refs that are to blame.

That search asks at most 64 times. Up to 33 bad refs are always told apart, and so is one
among thousands; past that, the refs not settled are refused with *"too many refs of this
push are incomplete to tell which"* (or *"… change locked paths …"*). Some of them may be
good: push fewer at once.

The signatures under a required-signature rule are checked by one `git log` for the whole
push (card_455e0b5ad45b), which starts `gpg` or `ssh-keygen` for every signed commit. That
has two minutes. A ref with a commit that was not reached by then is refused with *"too many
commits to verify their signatures in the time allowed; push fewer of them at once"*, unless
one of its commits is already known to have no good signature: then that commit is named. The
check ends early when the client leaves.

### Report-status response format (critical!)

This is the most error-prone part. The correct format, **verified by capturing real
git-receive-pack traffic with `GIT_TRACE_PACKET=1`**:

```
# One sideband band-1 pkt-line whose payload is a sequence of report-status pkt-lines
<pkt-line: \x01 + "000eunpack ok\n" + "0017ok refs/heads/main\n" + "0000">
# sideband flush
0000
```

The wrong approach (**do not do this**):
```
# X send the sideband flush first, then plain pkt-lines
0000                    <- the client thinks the sideband is over
000eunpack ok\n         <- the client never reads this!
...
```

The correct implementation (see `send_response()` in `receive_pack.rs`):

```rust
// 1. Write the report-status sequence into an in-memory buffer
let mut report_buf: Vec<u8> = Vec::new();
write_pkt_line(&mut report_buf, &PktLine::text("unpack ok")).await?;
for result in results {
    if result.status == "ok" {
        write_pkt_line(&mut report_buf, &PktLine::text(&format!("ok {}", result.refname))).await?;
    } else {
        write_pkt_line(&mut report_buf, &PktLine::text(&format!("ng {} {}", result.refname, result.message))).await?;
    }
}
write_flush(&mut report_buf).await?;

// 2. Emit the whole buffer as band-1 sideband data
sideband::write_sideband_data(writer, &report_buf).await?;

// 3. sideband flush terminates the entire sideband stream
sideband::write_sideband_flush(writer).await?;
```

### Capabilities (what we advertise)

```
report-status report-status-v2 side-band-64k agent=plombir-git/0.1
```

---

## 5. SSH transport (russh)

### Session lifecycle

```
russh::server::Server::new_client()  -> create SshHandler
SshHandler::channel_open_session()   -> store the Channel under its ChannelId
SshHandler::exec_request()           -> parse the git command, take THAT channel, tokio::spawn
  |-- handle_upload_pack_stream() or receive_push()
    |-- exit_status_request()        -> send exit code
    |-- stream.shutdown()            -> send SSH EOF
    |-- stream drop                  -> channel close
SshHandler::channel_close()          -> forget a channel that never ran a command
```

One connection can carry several session channels (`ssh` multiplexing opens them side by side),
so channels are kept per id: an exec streams over the channel it arrived on, never over the one
opened last.

### Refusals never leave the handler as an error

russh answers an `Err` from any handler method by dropping the whole connection. The client then
sees `Broken pipe` / exit 255, which git and git-lfs read as a network failure and retry. So every
refusal is answered on its own channel, the way a failed command would be: `channel_success`,
the reason on stderr, `exit_status_request(1)`, `close` (`reject_git_exec`). That covers an
unknown command, a bad path, a denied or missing repository, a repository whose directory is gone,
and a shell or subsystem request (`ssh -T`, `sftp`).

A terminal or display request (`pty-req`, `x11-req`) gets a plain `channel_failure`, and so does a
second exec on a channel whose git process is already running, since writing stderr there would
corrupt that session's stream.

russh does not reply to `shell`, `subsystem`, `pty-req` or `x11-req` by itself: a handler that
leaves them at the default leaves the client waiting for an answer that never comes, and OpenSSH,
which matches replies to requests in order, hands the next reply to the wrong request.

### Ordering of exit_status and stream.shutdown()

**The following order must be followed strictly:**

```rust
// (1) Send exit-status first (the channel is still alive and can accept the request)
handle.exit_status_request(channel_id, exit_code).await?;

// (2) Then shut down the stream (send SSH EOF)
// This guarantees all data written to the stream has been flushed to the client
stream.shutdown().await?;

// (3) stream drop -> channel close (happens automatically)
```

If `exit_status` is not sent before `shutdown()`, the client may block waiting for the exit code.
If `shutdown()` is not called, data buffered inside russh may be lost when the stream is dropped.

### exec_request command format

The git client sends:
```
git-upload-pack '/owner/repo'
git-receive-pack '/owner/repo.git'
```

Handling rules:
1. Split on the first space: service / path
2. Strip leading and trailing quotes from the path (single or double)
3. Strip the leading `/` from the path
4. Look up the full path first, then try appending a `.git` suffix

### ChannelStream behavior notes

russh's `ChannelStream` implements `AsyncRead + AsyncWrite`, but has a few special behaviors:

1. **Every `write_all` call immediately emits an SSH channel data packet** (there is no internal
   buffer), so writing many small fragments produces many small packets. This is normal — russh
   coalesces or reframes them internally.

2. **`flush()` is a no-op** on `ChannelStream` (it has no real effect). Data reliability is
   guaranteed by `shutdown()`.

3. **When wrapping the stream in a `BufReader` to read pkt-lines**, the `BufReader`'s internal
   read-ahead buffer must be dropped before `process_push` returns, otherwise the stream cannot
   be reused to write the response:

```rust
// OK: scope the BufReader's lifetime with a block
let results = {
    let mut reader = BufReader::new(&mut *stream);
    process_push(repo_path, &mut reader).await?
};  // BufReader dropped here
send_response(stream, &results).await?;
```

---

## 6. HTTP transport (Axum)

### Routing structure

```
Router::nest("/git", ...)
├── GET  /{owner}/{repo}/info/refs
├── POST /{owner}/{repo}/git-upload-pack
└── POST /{owner}/{repo}/git-receive-pack

GET /health
```

> **Note**: the full URL is `/git/<owner>/<repo>/...`, not `/<owner>/<repo>/...`.

### Pipe bridging pattern

`handle_upload_pack_http` and friends want an `AsyncRead` for the request and an `AsyncWrite` for
the response, and neither side may be materialised whole: a push is as large as the client sends,
a clone as large as the repository.

**Request** — read whole by `stage_git_body` under a byte ceiling and a per-frame idle timeout:
up to 64 KiB in memory, and past that in a temporary file (see
[Requests that are still arriving](#requests-that-are-still-arriving)). The handler gets it as an
`AsyncRead`.

**Response** — a `tokio::io::duplex(64 KiB)` window between the handler and the socket. The
handler runs in its own task and writes into it; the response body reads out of it. That window,
plus a shallow bounded channel inside `http_stream::reader_body_with_idle`, is the whole
server-side cost of a clone's body:

```rust
let (mut buf_reader, mut buf_writer) = tokio::io::duplex(64 * 1024);
let handler = tokio::spawn(async move {
    let outcome = with_git_timeout(secs, handle_upload_pack_http(&repo_path, bytes, &mut buf_writer)).await;
    buf_writer.flush().await?;
    drop(buf_writer); // <- end-of-stream for the reader; without it the body never ends
    outcome
});

// Read the first chunk before answering: until a byte is out, the status is still ours.
let first = buf_reader.read(&mut head).await?;
// first == 0 → the handler produced nothing, so its verdict is the whole answer (200 / 500 / 504).
// first  > 0 → 200, and the rest streams; a late failure ends the body with an error rather
//              than a terminating chunk, so a partial pack cannot read as a complete clone.
```

Receive-pack keeps the older drain-then-answer shape: its response is a per-ref status report
bounded by the push's own ref count, not by anything the client chooses.

### info/refs response format

The info/refs response is **not identical** to the SSH ref advertisement — it needs an extra wrapper:

```
# Service header (one pkt-line)
<pkt-line: "# service=git-upload-pack\n">
# Flush
0000
# then the ref advertisement (same as SSH)
<ref advertisement pkt-lines>
0000
```

The `Content-Type` response header must be set correctly, and it depends on the service:
- `git-upload-pack`  -> `application/x-git-upload-pack-advertisement` (for `info/refs`),
  `application/x-git-upload-pack-result` (for the POST result)
- `git-receive-pack` -> `application/x-git-receive-pack-advertisement` /
  `application/x-git-receive-pack-result`

A wrong or missing `Content-Type` makes git clients fall back to the "dumb" protocol or reject
the response outright, so this is easy to get wrong (see pitfall #3 for a related failure mode).

---

## 7. Pitfalls log

The following are pitfalls actually hit during Phase 1 development. **Each one took a while to track down.**

### Pitfall 1: using read_line to read a pkt-line causes a UTF-8 error

**Symptom**: `stream did not contain valid UTF-8`
**Cause**: `BufReader::read_line()` reads the 4-byte pkt-line length header (e.g. `004a`) as text; it crashes outright when it reaches binary packfile data.
**Fix**: use `read_pkt_line()`, which parses the 4-byte length header correctly and returns only the payload.

### Pitfall 2: receive-pack response `bad band #110`

**Symptom**: `error: remote unpack failed: bad band #110`
**Cause**: `#110` is `0x6e`, i.e. the letter `n` — from the first byte of "unpack ok". The server sent `unpack ok` as a plain pkt-line, but in sideband mode the client read `u` (`0x75`) as the band number.
**Fix**: wrap the whole report-status in a sideband band-1 packet.

### Pitfall 3: receive-pack response `bad line length character: unpa`

**Symptom**: after receiving the sideband flush `0000` the client stops reading; the plain pkt-lines sent afterwards are ignored, causing `fatal: the remote end hung up unexpectedly`.
**Cause**: the mistaken belief that the correct format is "send the sideband flush first, then plain pkt-lines" — in reality the client considers the response finished once it receives the sideband flush.
**Fix**: by capturing real git-receive-pack traffic with `GIT_TRACE_PACKET=1`, we found that report-status must be sent as band-1 **before** the sideband flush.

### Pitfall 4: SSH data loss (timing of russh stream.shutdown())

**Symptom**: the server log shows "Receive-pack response sent", but the client only receives the sideband flush `0000` and the trailing data is lost.
**Cause**: the stream is dropped when the task ends, but russh may discard not-yet-sent buffered data when the channel closes.
**Fix**: call `stream.shutdown().await` explicitly before the stream is dropped, so all data is flushed before the SSH EOF is sent.

### Pitfall 5: thin pack makes index-pack fail

**Symptom**: `git index-pack failed: error: pack has X unresolved deltas`
**Cause**: the client sends a thin pack (delta bases may be existing objects not present in the pack); without `--fix-thin` they cannot be resolved.
**Fix**: use `git index-pack --fix-thin --stdin`.

### Pitfall 6: git rev-parse HEAD returns the literal "HEAD" on an empty repo

**Symptom**: in an empty bare repo, `git rev-parse HEAD` does not return an error code but instead outputs the literal string `"HEAD"`.
**Cause**: `HEAD` points at `refs/heads/main`, but the main branch does not exist yet. rev-parse returns a success status code but emits the unresolved symbolic ref.
**Fix**: validate the result as a 40-char hex SHA and otherwise ignore it:

```rust
if sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit()) {
    Some(sha)
} else {
    None
}
```

### Pitfall 7: argon2 0.5's SaltString::generate needs CryptoRngCore

**Symptom**: `the trait bound ThreadRng: CryptoRngCore is not satisfied`
**Cause**: rand 0.9's `rng()` returns `ThreadRng`, which does not satisfy `password_hash::rand_core::CryptoRngCore`.
**Fix**:

```rust
use password_hash::rand_core::OsRng;
let salt = SaltString::generate(&mut OsRng);
```

### Pitfall 8: Command::arg() does not allow NUL bytes

**Symptom**: `nul byte found in provided data`
**Cause**: the first line of a git update command is `old_sha new_sha refname\0capabilities`; passing the whole line to `Command::arg()` is rejected by the OS (NUL terminates a C string).
**Fix**: split on `\0` and keep only the refname part:

```rust
let clean_line = if line.contains('\0') {
    line.split('\0').next().unwrap_or(line)
} else {
    line
};
```

---

## 8. Git Smart Protocol V2

Protocol V2 is a major improvement over V1, offering a cleaner command architecture and better performance.

### Main differences from V1

| Feature | V1 | V2 |
|---------|----|----|
| Ref advertisement | Everything pushed on the first request | On-demand (ls-refs command) |
| Command reuse | None | Multiple commands over one connection |
| Protocol format | Fixed service name | Parameterized command line |
| Stateless support | Poor | Native |
| Shallow clone | Needs extra negotiation | Built-in |

### V2 protocol flow

```
Client                          Server
  |                               |
  | GET /info/refs?service=       |
  |   Git-Protocol: version=2     |
  |------------------------------>|
  |                               |
  | version 2                     | <- version declaration
  | ls-refs                       | <- supported capabilities
  | fetch=shallow filter          |
  | object-format=sha1            |
  | 0000                          |
  |<------------------------------|
  |                               |
  | POST /git-upload-pack         |
  | command=ls-refs               | <- command request
  | 0001                          | <- delimiter
  | ref-prefix refs/heads/        |
  | peel                          |
  | 0000                          |
  |------------------------------>|
  |                               |
  | <ref advertisement>           |
  | 0000                          |
  |<------------------------------|
  |                               |
  | POST /git-upload-pack         |
  | command=fetch                 | <- fetch command
  | want <sha>                    |
  | have <sha>                    |
  | 0001                          |
  | done                          |
  | 0000                          |
  |------------------------------>|
  |                               |
  | ACK <sha>                     | <- acknowledgement
  | <packfile in sideband>        |
  | 0000                          |
  |<------------------------------|
```

### Activating V2 over HTTP

The client activates V2 via an HTTP header:

```http
GET /git/owner/repo/info/refs?service=git-upload-pack HTTP/1.1
Git-Protocol: version=2
```

The server responds with the V2 capability advertisement, then the client sends commands.

### Capability advertisement format

```
<length>version 2\n
<length>agent=plombir-git/0.1\n
<length>ls-refs\n
<length>fetch=shallow filter\n
<length>object-format=sha1\n
<length>server-option\n
0000
```

> The advertised set is sourced from `ADVERTISED_CAPABILITIES` in
> `crates/rg-git/src/protocol/v2.rs`. Shallow/deepen and partial-clone filters are only
> advertised once they are implemented end to end and covered against real git clients.

### V2 command format

**ls-refs command**:
```
command=ls-refs\n
0001
ref-prefix <prefix>\n
peel\n
symrefs\n
0000
```

**fetch command**:
```
command=fetch\n
want <sha>\n
have <sha>\n
0001
filter blob:none\n
deepen 10\n
done\n
0000
```

What a client may ask for is what it is shown, over V0/V1 as well:

- a `want` that is no advertised tip is served if it is a commit an advertised
  ref reaches; a tag is held to the rule for the commit it leads to. A tree or a
  blob is refused if only the refs the server keeps for itself reach it;
- the filters are `blob:none`, `blob:limit=<n>[kmg]` and `tree:<n>`;
- a command that is not advertised, `object-info` among them, is refused.

What one request may cost does not grow with what it names (card_9bc785ad81e7):

| Limit | Value |
|---|---|
| lines of one negotiation (`want`, `have`, `shallow`, …) | 100 000, and 16 MiB |
| git processes that check the wants | one for all commits, one for everything else |
| time to check them | 60 s |
| commands in one HTTP request | one, like git's `--stateless-rpc` |

A refusal reaches the client as an `ERR` packet.

A fetch ends with its client: when the connection goes away, or the SSH channel
is closed, whatever git works for it is killed at once and its place among the
git sessions is free again, also while nothing is sent. A push is not cut short:
what the server has received in full it finishes without the client.

A pack with a shallow boundary has to stay a thin one if the client asks for it.
Without `--thin`, `pack-objects` looks at nothing the client has when the boundary
parts it from the new commit: one commit on, `fetch --depth 1` of this repository
is 12 MB instead of 29 KB.

### Implementation location

`crates/rg-git/src/protocol/v2.rs`

Key functions:
- `handle_v2()` — HTTP-mode V2 handler
- `handle_v2_stream()` — SSH-mode V2 handler
- `send_capability_advertisement()` — send the capability declaration
- `read_command_request()` — parse a command request
- `handle_ls_refs()` — handle the ls-refs command
- `handle_fetch()` — handle the fetch command

### Pitfalls log

#### Pitfall 9: V2 must handle Delim/ResponseEnd packets

**Symptom**: `read_pkt_line()` returns new enum variants when it receives `0001` or `0002`.
**Cause**: V2 introduced new packet types.
**Fix**: handle `PktLine::Delim` and `PktLine::ResponseEnd` at every pkt-line read site.

---

## References

- [Git Protocol V2 Reference](https://git-scm.com/docs/protocol-v2)
- [Git Pack Protocol Reference](https://git-scm.com/docs/pack-protocol)
- [Git HTTP Backend](https://git-scm.com/docs/git-http-backend)
- [Git Smart HTTP Transfer Protocols](https://git-scm.com/docs/http-protocol)
- [russh documentation](https://docs.rs/russh/)
- [gitoxide (gix)](https://github.com/Byron/gitoxide) — candidate library for replacing shell-out git commands
