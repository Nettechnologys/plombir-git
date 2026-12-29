//! Shared HTTP response-body helpers — the download-side slow-drip defense, in
//! two shapes for the two ways a payload comes into being.
//!
//! [`buffered_body_with_idle`] is for a handler that has *already* buffered its
//! whole payload into a `Vec` because it genuinely needed it whole — to run an
//! integrity hash over it, say. Handing that `Vec` here instead of to
//! `Body::from` turns a single in-memory frame a slow client can pin
//! indefinitely into a backpressure-sensitive, idle-guarded stream.
//!
//! [`reader_body_with_idle`] is for a payload that is still being produced, and
//! must not be collected at all: a clone is sized by the repository, so the
//! upload-pack transport streams `git pack-objects` straight through to the
//! socket. It adds the piece a copy loop lacks — the producer's verdict,
//! delivered after the last byte, so a late failure breaks the body instead of
//! ending it as if the answer were complete.
//!
//! [`file_body_with_idle`] is the third case: a payload that already lives on
//! disk as one file. The handler proves the file's digest by streaming it once
//! into [`hash_local_file`], then hands the file itself to
//! [`reader_body_with_idle`] — the archive is never held in memory, and a
//! digest mismatch is a `500` decided before the first byte of body leaves.

use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use axum::body::{Body, Bytes};

/// Slice size for streaming a buffered response body to the client.
pub(crate) const RESPONSE_CHUNK_BYTES: usize = 64 * 1024;

/// How long a git whose output came to a bad end has to end by itself, before it
/// is stopped.
const GIT_ENDS_WITHIN: std::time::Duration = std::time::Duration::from_secs(1);

/// Bounded channel depth for the response streamer. Small on purpose: this is
/// the coupling point where a stalled reader's socket backpressure propagates
/// back to the producer as a blocked `send`, so a shallow queue makes the idle
/// timeout bite promptly instead of after several megabytes have been enqueued.
const RESPONSE_CHANNEL_DEPTH: usize = 4;

/// Where the producer of a body puts its chunks, while a client takes them out
/// of the [`Outflow`] at its own pace.
///
/// The body is whole only if the producer says so, with [`Outlet::finish`]. One
/// that ends in any other way, be it an error, a client given up on or a panic,
/// ends in an error, which hyper turns into a broken connection. So nothing has
/// to be sent to say that something went wrong: there may be no room for it, and
/// a client that has stopped reading would be waited for.
pub(crate) struct Outlet {
    chunks: tokio::sync::mpsc::Sender<Bytes>,
    end: Arc<Mutex<Option<std::io::Result<()>>>>,
}

/// The other side of an [`Outlet`].
pub(crate) struct Outflow {
    chunks: tokio::sync::mpsc::Receiver<Bytes>,
    /// `None` once it has been told.
    end: Option<Arc<Mutex<Option<std::io::Result<()>>>>>,
}

/// The two sides, with room for `depth` chunks between them.
pub(crate) fn outlet(depth: usize) -> (Outlet, Outflow) {
    let (sender, receiver) = tokio::sync::mpsc::channel(depth);
    let end = Arc::default();
    let outflow = Outflow {
        chunks: receiver,
        end: Some(Arc::clone(&end)),
    };
    let outlet = Outlet {
        chunks: sender,
        end,
    };
    (outlet, outflow)
}

impl Outlet {
    /// The body is whole.
    pub(crate) fn finish(self) {
        self.end_with(Ok(()));
    }

    /// The body breaks off here, for this reason.
    pub(crate) fn fail(self, error: std::io::Error) {
        self.end_with(Err(error));
    }

    fn end_with(self, end: std::io::Result<()>) {
        *self.end.lock().unwrap_or_else(PoisonError::into_inner) = Some(end);
    }

    /// Whether the client is gone.
    pub(crate) fn is_closed(&self) -> bool {
        self.chunks.is_closed()
    }

    /// Hand over a chunk from a thread that may wait. An error means that the
    /// client is gone.
    pub(crate) fn blocking_send(&self, chunk: Bytes) -> std::io::Result<()> {
        self.chunks.blocking_send(chunk).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "the client stopped reading")
        })
    }

    /// Hand over a chunk, and wait for a client that is behind no longer than
    /// `idle_secs`; 0 is for ever. `false` means that there is nobody to go on for.
    async fn send_chunk(&self, chunk: Bytes, idle_secs: u64) -> bool {
        let send = self.chunks.send(chunk);
        if idle_secs == 0 {
            return send.await.is_ok();
        }
        let idle = std::time::Duration::from_secs(idle_secs);
        match tokio::time::timeout(idle, send).await {
            Ok(sent) => sent.is_ok(),
            Err(_elapsed) => {
                tracing::warn!(
                    idle_secs,
                    "response idle timeout — slow client stopped reading, dropped the rest"
                );
                false
            }
        }
    }
}

impl futures::Stream for Outflow {
    type Item = std::io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Some(chunk) = std::task::ready!(self.chunks.poll_recv(context)) {
            return Poll::Ready(Some(Ok(chunk)));
        }
        // Whoever had the outlet is through with it.
        let Some(end) = self.end.take() else {
            return Poll::Ready(None);
        };
        let end = end.lock().unwrap_or_else(PoisonError::into_inner).take();
        Poll::Ready(match end {
            Some(Ok(())) => None,
            Some(Err(error)) => Some(Err(error)),
            None => Some(Err(std::io::Error::other("the response was cut short"))),
        })
    }
}

impl Outflow {
    fn into_body(self) -> Body {
        let frames = futures::StreamExt::map(self, |chunk| chunk.map(http_body::Frame::data));
        Body::new(http_body_util::StreamBody::new(frames))
    }
}

/// Deliver an already-buffered response as a **backpressure-sensitive,
/// idle-guarded** stream instead of a single in-memory frame.
///
/// Some handlers legitimately buffer their whole payload before responding: the
/// git upload-pack / v2 handlers need the pack fully produced before they know
/// the `200 / 500 / 504` outcome, and the artifact / cache download handlers
/// verify a sha256 over the complete buffer before serving a byte. Buffering is
/// justified there — but handing the finished `Vec` to `Body::from` turns it
/// into a single frame hyper owns and holds until the client has drained every
/// byte. A client that reads one byte at a time — or stops reading entirely —
/// then pins the whole payload-sized buffer in server memory for as long as it
/// likes. The subprocess is already dead and the check already passed, yet the
/// memory + connection are held unbounded — the download-side twin of the
/// slow-drip *upload* that `stage_git_body` defends.
///
/// The fix pumps `output` through a bounded channel in [`RESPONSE_CHUNK_BYTES`]
/// slices. Hyper only pulls the next chunk after flushing the previous one to
/// the socket, so a stalled reader stops draining → the channel fills → the
/// producer's `send().await` blocks. We bound that `send` with `idle_secs`; on a
/// stall the producer drops both the unsent remainder and the channel, releasing
/// the payload-sized buffer immediately instead of holding it until the kernel
/// eventually resets the dead TCP connection. A legit slow-but-progressing
/// client drains at least one chunk per idle window and never trips — the same
/// semantics the upload side already has.
///
/// This does not restructure how the payload is produced (the bytes are already
/// in hand), so there is no correctness/quality regression: it only changes how
/// the finished bytes are handed to the socket. Callers that know the length
/// (they always do — the buffer is complete) should still set a `Content-Length`
/// header. An idle abort breaks the connection with or without one.
///
/// `idle_secs == 0` disables the bound (plain, unbounded streaming).
pub(crate) fn buffered_body_with_idle(
    output: impl Into<axum::body::Bytes>,
    idle_secs: u64,
) -> Body {
    let mut buf = output.into();
    let (outlet, outflow) = outlet(RESPONSE_CHANNEL_DEPTH);
    tokio::spawn(async move {
        while !buf.is_empty() {
            let take = buf.len().min(RESPONSE_CHUNK_BYTES);
            // `split_to` moves the head out and shrinks `buf`, so the unsent
            // remainder is all that is retained between iterations. On an idle
            // stall it is dropped, and the response breaks off.
            if !outlet.send_chunk(buf.split_to(take), idle_secs).await {
                return;
            }
        }
        outlet.finish();
    });
    outflow.into_body()
}

/// Stream a still-running producer's output as the response body, under the
/// same idle guard [`buffered_body_with_idle`] gives a finished one.
///
/// The sibling above exists for payloads that are *already* whole. Upload-pack
/// is the opposite case: `git pack-objects` streams the clone out as it builds
/// it, so collecting it first would make one clone cost a repository of server
/// memory — the whole point of not collecting it is that nothing between git
/// and the socket ever holds more than a chunk.
///
/// `head` is the part already read (the caller reads it to decide the status
/// code — see `git_http::stream_upload_pack_response`), `reader` is the rest,
/// and `completion` is the producer's verdict, awaited *after* the reader ends.
///
/// The verdict is the half a plain copy loop gets wrong. A response that has
/// begun cannot be un-sent, so a producer that fails late has no status code
/// left to fail with; ending the stream normally would hand the client a
/// well-formed, complete-looking, truncated answer. Instead the error is yielded
/// into the body, which hyper turns into a connection abort with no terminating
/// chunk — the client sees a broken transfer, which is the truth.
///
/// Only the *send* is idle-bounded, not the read: a stalled client is what this
/// defends against, whereas a slow producer is git legitimately thinking, and is
/// already bounded by the caller's wall-clock timeout. `idle_secs == 0` disables
/// the bound.
///
/// A client that is gone ends it at once, in the middle of a read too: `reader`
/// and `completion` are dropped, and what they own should end with them.
pub(crate) fn reader_body_with_idle<R, F>(
    head: axum::body::Bytes,
    reader: R,
    completion: F,
    idle_secs: u64,
) -> Body
where
    R: tokio::io::AsyncRead + Send + Unpin + 'static,
    F: std::future::Future<Output = std::io::Result<()>> + Send + 'static,
{
    use tokio::io::AsyncReadExt as _;

    let (outlet, outflow) = outlet(RESPONSE_CHANNEL_DEPTH);
    tokio::spawn(async move {
        let mut reader = reader;
        let mut chunk = head;

        loop {
            if !chunk.is_empty() && !outlet.send_chunk(chunk, idle_secs).await {
                return;
            }

            let mut buf = vec![0u8; RESPONSE_CHUNK_BYTES];
            let read = tokio::select! {
                read = reader.read(&mut buf) => read,
                () = outlet.chunks.closed() => return,
            };
            match read {
                Ok(0) => break,
                Ok(read) => {
                    buf.truncate(read);
                    chunk = Bytes::from(buf);
                }
                Err(error) => return outlet.fail(error),
            }
        }

        match completion.await {
            Ok(()) => outlet.finish(),
            Err(error) => outlet.fail(error),
        }
    });
    outflow.into_body()
}

/// Where a streamed git subprocess came from, for the log line a failure
/// discovered mid-stream leaves behind.
///
/// By the time any of this is known the status code is spent, so the warn line
/// is the only report an operator gets: it has to name *which* repository — and,
/// for the CI workspace download, *which* job — was handed a truncated payload.
pub(crate) struct GitStreamSource {
    /// The CI job the stream belongs to, where there is one.
    pub job_id: Option<i64>,
    /// The repository git was run in.
    pub repo_path: std::path::PathBuf,
    /// What the payload is, in operator words: `workspace tar`, `repository
    /// archive`.
    pub what: &'static str,
}

/// A spawned git child with its pipes split out, ready to be streamed.
///
/// The child travels with the stream rather than being dropped by the handler:
/// `spawn_async` sets `kill_on_drop`, so dropping it early would kill git
/// mid-archive. Holding it here means the process lives exactly as long as the
/// body that reads it, and is reaped by [`git_child_body_with_idle`].
pub(crate) struct GitChildStream {
    /// The child itself, minus the pipes below.
    pub child: tokio::process::Child,
    /// git's stdout, taken out of the child so the caller may read a head chunk
    /// from it before committing to a status code — or a stream derived from
    /// it, such as the LFS-carrying archive (`crate::archive_lfs`), whose read
    /// error is then the body's.
    pub stdout: Box<dyn tokio::io::AsyncRead + Send + Unpin>,
    /// The concurrent stderr drain. It must run from the moment git starts: the
    /// pipe is small, and an unread full one deadlocks git mid-write.
    pub stderr: tokio::task::JoinHandle<Vec<u8>>,
    /// Bytes already read from `stdout` by the caller, replayed as the first
    /// frame of the body. Empty when the caller read nothing.
    pub head: axum::body::Bytes,
    /// The place in the git-session limiter this download holds, if it needs
    /// one: given back when the body ends or its reader is gone.
    pub session: Option<rg_core::git_sessions::GitSessionPermit>,
    /// The repository made for this one archive, which goes once git has ended.
    pub whole_tree: Option<rg_git::whole_tree::WholeTree>,
    /// The git directory git works in, if it is not that of the repository.
    pub refs: Option<rg_git::archive_refs::ClientRefs>,
    /// The repository git reads, wherever it is by then.
    pub directory: Option<rg_core::platform::held_directory::HeldDirectory>,
}

/// Close stdin, start the stderr drain and take stdout off a freshly spawned
/// git child.
///
/// The three do not belong to the caller separately — forget the stdin close and
/// git waits for an EOF that never comes; forget the stderr drain and a chatty
/// git blocks writing into a full pipe with the archive half-written. Both are
/// mistakes with no symptom until a repository is big or broken enough, so the
/// prelude is one call that both download paths make.
pub(crate) fn split_git_child(mut child: tokio::process::Child) -> std::io::Result<GitChildStream> {
    use tokio::io::AsyncReadExt as _;

    // Neither download writes to git; close stdin so it never waits on EOF.
    drop(child.stdin.take());

    let pipe = child.stderr.take();
    let stderr = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(mut pipe) = pipe {
            if let Err(error) = pipe.read_to_end(&mut buf).await {
                tracing::warn!(%error, "failed to drain git stderr");
            }
        }
        buf
    });

    let stdout = child.stdout.take().ok_or_else(|| {
        std::io::Error::other("spawned git child has no stdout pipe to stream from")
    })?;

    Ok(GitChildStream {
        child,
        stdout: Box::new(stdout),
        stderr,
        head: axum::body::Bytes::new(),
        session: None,
        whole_tree: None,
        refs: None,
        directory: None,
    })
}

/// Stream a spawned git child's stdout as an idle-guarded response body.
///
/// Instead of collecting git's output into a `Vec` sized by the repository, the
/// producer pumps stdout through a bounded channel in [`RESPONSE_CHUNK_BYTES`]
/// slices. Two idle points are bounded by `idle_secs`:
/// - the **read** from git's stdout — a hung git trips it (an async-spawned git
///   has no `git_cmd_secs` wall-clock, unlike the synchronous gateway call);
/// - the **send** to the client — a stalled reader stops draining, so the
///   bounded channel fills and the blocked `send` trips.
///
/// On either trip git is killed and reaped. So it is as soon as the client is
/// gone, whatever git is at. `idle_secs == 0` disables the bound.
///
/// **A late git failure breaks the body.** A response that has begun cannot be
/// un-sent, so a git that exits non-zero after the first byte has no status code
/// left to fail with — and ending the stream normally would hand the client a
/// well-formed, complete-looking, truncated archive. The error is yielded into
/// the body instead, which hyper turns into a connection abort with no
/// terminating chunk: a broken transfer, which is the truth.
///
/// A git that ended by itself is named in the log, whatever ended it: the
/// system stops one with a signal when memory is short. Only a git that was
/// stopped from here is not, nor any once the client is gone.
pub(crate) fn git_child_body_with_idle(
    stream: GitChildStream,
    idle_secs: u64,
    source: GitStreamSource,
) -> Body {
    let (outlet, outflow) = outlet(RESPONSE_CHANNEL_DEPTH);
    tokio::spawn(async move {
        let GitChildStream {
            mut child,
            mut stdout,
            stderr,
            head,
            session: _session,
            whole_tree: _whole_tree,
            refs: _refs,
            directory: _directory,
        } = stream;

        // Only kill what we interrupted: on a clean EOF git has already written
        // everything and is exiting, and a `start_kill` racing that exit turns a
        // complete archive into a signalled — that is, failed — status. Until it
        // has exited, the outlet is kept: its status says whether that was all.
        let mut unheard = false;
        let outlet = match pump_child_stdout(&mut stdout, &outlet, head, idle_secs, &source).await {
            Ok(()) => Some(outlet),
            Err(error) => {
                let abandoned = outlet.is_closed();
                outlet.fail(error);
                // What git wrote may end too early because git did, and its
                // output closes a moment before its status can be asked for.
                let ended = !abandoned
                    && matches!(
                        tokio::time::timeout(GIT_ENDS_WITHIN, child.wait()).await,
                        Ok(Ok(_))
                    );
                unheard = !ended;
                // Before git ends: whoever reads what it writes, to make an
                // archive of it, is to learn first that nobody wants it.
                drop(stdout);
                if !ended {
                    if let Err(error) = child.start_kill() {
                        tracing::debug!(%error, "git process already exited before kill");
                    }
                }
                None
            }
        };

        let failed = match child.wait().await {
            Ok(status) if status.success() => None,
            Ok(_) if unheard => None,
            Ok(status) => {
                let drained = stderr.await.unwrap_or_default();
                tracing::warn!(
                    job_id = source.job_id,
                    repo = %source.repo_path.display(),
                    what = source.what,
                    %status,
                    stderr = %String::from_utf8_lossy(&drained).trim(),
                    "git failed after the response had begun — breaking the body so the \
                     client cannot read a truncated payload as a complete one"
                );
                Some("git exited non-zero mid-response")
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    job_id = source.job_id,
                    repo = %source.repo_path.display(),
                    what = source.what,
                    "could not reap the git process that produced this response"
                );
                Some("how git ended is not known")
            }
        };
        match (outlet, failed) {
            (None, _) => {}
            (Some(outlet), None) => outlet.finish(),
            (Some(outlet), Some(why)) => outlet.fail(std::io::Error::other(why)),
        }
    });
    outflow.into_body()
}

/// Forward `head`, then everything left on `stdout`, chunk by chunk under the
/// idle bound. An error is why the body has to break off: git did not come to the
/// end of what it had to say, or nobody listens.
async fn pump_child_stdout<R>(
    stdout: &mut R,
    outlet: &Outlet,
    head: Bytes,
    idle_secs: u64,
    source: &GitStreamSource,
) -> std::io::Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt as _;

    let idle = (idle_secs > 0).then(|| std::time::Duration::from_secs(idle_secs));
    let gone = || std::io::Error::other("the client stopped reading");
    if !head.is_empty() && !outlet.send_chunk(head, idle_secs).await {
        return Err(gone());
    }

    let mut buf = vec![0u8; RESPONSE_CHUNK_BYTES];
    loop {
        // Read a chunk, bounded by the idle window (catches a hung git), and for
        // no longer than there is a client.
        let read = async {
            match idle {
                Some(dur) => tokio::time::timeout(dur, stdout.read(&mut buf)).await,
                None => Ok(stdout.read(&mut buf).await),
            }
        };
        let read = tokio::select! {
            read = read => read,
            () = outlet.chunks.closed() => return Err(gone()),
        };
        let n = match read {
            Ok(Ok(0)) => return Ok(()),
            Ok(Ok(n)) => n,
            Ok(Err(error)) => {
                tracing::warn!(
                    %error,
                    job_id = source.job_id,
                    repo = %source.repo_path.display(),
                    what = source.what,
                    "git stdout read failed — the payload is truncated"
                );
                return Err(std::io::Error::other(
                    "the payload could not be read to its end",
                ));
            }
            Err(_elapsed) => {
                tracing::warn!(
                    job_id = source.job_id,
                    repo = %source.repo_path.display(),
                    what = source.what,
                    idle_secs,
                    "git read idle timeout — killing git"
                );
                return Err(std::io::Error::other(
                    "git produced nothing within the idle window",
                ));
            }
        };
        // Send, bounded by the idle window (catches a stalled client: hyper
        // stops draining the stream → the channel fills → `send` blocks).
        if !outlet
            .send_chunk(Bytes::copy_from_slice(&buf[..n]), idle_secs)
            .await
        {
            return Err(gone());
        }
    }
}

/// Stream `inner` through, hashing every byte, and **fail the transfer** if the
/// bytes do not hash to `expected`.
///
/// A payload that is in memory already is verified *before* the first byte leaves
/// the handler, so a corrupted blob is a clean `500` there. A payload served
/// straight off the disk cannot do that without buffering it — which is exactly
/// what the streaming path exists to avoid — so the check moves to where the
/// bytes are: the digest is computed as they pass, and the verdict lands at
/// end-of-stream.
///
/// Landing it there is not enough on its own. The handler declares a
/// `Content-Length`, and hyper considers the response finished the moment that
/// many bytes have been written — an error yielded *after* the last chunk is
/// never looked at, and the client gets a complete, well-formed, corrupt file.
/// So the last chunk is **withheld**: each chunk is handed on only once its
/// successor has been read, leaving one chunk in hand when the digest verdict
/// arrives. A match releases it and the transfer ends normally; a mismatch drops
/// it and yields an error instead, so the body stops short of the declared
/// length and the client sees a broken transfer rather than a valid download.
/// One chunk (a few KiB) is the entire memory cost — the streaming path stays a
/// streaming path.
///
/// Detection is still after the fact for the bytes already on the wire, which is
/// unavoidable without buffering the whole payload; the mismatch is therefore
/// also logged with `label`, so an operator learns the blob store is rotting
/// without waiting for a user to report a bad download.
///
/// `verdict` is told how the check ended, before the withheld chunk goes out: the
/// length of what matched, or `None` for a mismatch. A stream that was not read to
/// its end has no verdict.
pub(crate) fn sha256_verified_stream<S, V>(
    inner: S,
    expected: String,
    label: String,
    verdict: V,
) -> impl futures::Stream<Item = std::io::Result<axum::body::Bytes>>
where
    S: futures::Stream<Item = std::io::Result<axum::body::Bytes>> + Unpin,
    V: FnOnce(Option<u64>),
{
    use sha2::{Digest, Sha256};

    // `None` marks the stream as finished (either drained or already failed), so
    // `unfold` stops instead of polling a spent inner stream. The third element
    // is the withheld chunk — the one already hashed but not yet handed on.
    let start = Some((
        inner,
        Sha256::new(),
        None::<axum::body::Bytes>,
        0u64,
        verdict,
    ));
    futures::stream::unfold(start, move |state| {
        let expected = expected.clone();
        let label = label.clone();
        async move {
            let (mut inner, mut hasher, mut withheld, mut length, verdict) = state?;
            loop {
                match futures::StreamExt::next(&mut inner).await {
                    Some(Ok(chunk)) => {
                        hasher.update(&chunk);
                        length += chunk.len() as u64;
                        // Release the previous chunk now that a successor exists
                        // — proof this one is not the last. On the very first
                        // chunk there is nothing to release yet, so read on.
                        if let Some(ready) = withheld.replace(chunk) {
                            let rest = Some((inner, hasher, withheld, length, verdict));
                            return Some((Ok(ready), rest));
                        }
                    }
                    Some(Err(error)) => return Some((Err(error), None)),
                    None => {
                        let actual = hex::encode(hasher.finalize());
                        verdict((actual == expected).then_some(length));
                        if actual == expected {
                            // Verified: the withheld tail is safe to hand over.
                            return withheld.map(|last| (Ok(last), None));
                        }
                        tracing::error!(
                            %label,
                            %expected,
                            %actual,
                            "integrity check failed — stored bytes do not match the digest recorded at upload; aborting the download"
                        );
                        return Some((
                            Err(std::io::Error::other(format!(
                                "{label} integrity check failed: expected sha256 {expected}, got {actual}"
                            ))),
                            None,
                        ));
                    }
                }
            }
        }
    })
}

/// Slice size for streaming a local file's bytes through the hasher.
///
/// A window this size runs at spinning-disk speed and is far below every
/// per-request memory ceiling — the point of hashing on disk instead of in a
/// buffer is that the archive itself sets no memory bound.
const FILE_HASH_BUF_BYTES: usize = 128 * 1024;

/// Hex-encoded SHA-256 of a local file, computed by streaming the file in
/// bounded [`FILE_HASH_BUF_BYTES`] windows. The file is taken open, so that the
/// caller can still say which one it was that was read.
///
/// Reading the file into a `Vec` to hash it cost the server the archive's own
/// size in heap (`card_f357f874d69e`). This is what records the digest of an
/// artifact published from disk; a download checks a file against its digest on
/// the way out instead (`crate::stored_file`).
pub(crate) async fn hash_local_file(file: &mut tokio::fs::File) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncReadExt as _;

    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; FILE_HASH_BUF_BYTES];
    loop {
        let read = file.read(&mut buf).await?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Open `path` for streaming as a response body, returning the handle and its
/// `Content-Length`.
///
/// Reading the length here rather than at the call site keeps the two steps
/// that together define \"what the client is about to receive\" in one place,
/// so a handler that forgets to advertise the length cannot silently turn a
/// truncated download into a valid-looking short read.
pub(crate) async fn open_local_file_for_stream(
    path: &std::path::Path,
) -> std::io::Result<(tokio::fs::File, u64)> {
    let file = tokio::fs::File::open(path).await?;
    let size = file.metadata().await?.len();
    Ok((file, size))
}

/// Stream `file` as the response body under the same idle guard
/// [`buffered_body_with_idle`] gives an already-buffered one.
///
/// For a file that has no recorded digest to be checked against; one that has
/// goes out through `crate::stored_file`. A slow
/// or stalled client trips the idle window and the producer drops the file
/// handle immediately, instead of pinning it (and the socket) until the kernel
/// resets the connection.
pub(crate) fn file_body_with_idle(file: tokio::fs::File, idle_secs: u64) -> Body {
    reader_body_with_idle(
        axum::body::Bytes::new(),
        file,
        std::future::ready(Ok(())),
        idle_secs,
    )
}

#[cfg(test)]
mod tests {
    use super::{
        buffered_body_with_idle, file_body_with_idle, hash_local_file, open_local_file_for_stream,
        reader_body_with_idle, sha256_verified_stream, RESPONSE_CHUNK_BYTES,
    };
    use axum::body::Body;
    use std::time::Duration;

    /// Helper: run `chunks` through the verifying stream against `expected`,
    /// returning the bytes the client would have received and whether the
    /// transfer was broken by an error.
    async fn verify_chunks(chunks: &[&[u8]], expected: &str) -> (Vec<u8>, bool) {
        let inner = futures::stream::iter(
            chunks
                .iter()
                .map(|chunk| Ok(axum::body::Bytes::copy_from_slice(chunk)))
                .collect::<Vec<_>>(),
        );
        let stream = sha256_verified_stream(
            inner,
            expected.to_string(),
            "test payload".to_string(),
            |_| (),
        );
        let mut delivered = Vec::new();
        let mut failed = false;
        let mut stream = std::pin::pin!(stream);
        while let Some(item) = futures::StreamExt::next(&mut stream).await {
            match item {
                Ok(chunk) => delivered.extend_from_slice(&chunk),
                Err(_) => {
                    failed = true;
                    break;
                }
            }
        }
        (delivered, failed)
    }

    fn sha256_hex(data: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(data))
    }

    /// The healthy path must be byte-transparent: withholding the tail chunk is
    /// an ordering trick, not a filter.
    #[tokio::test]
    async fn verified_stream_passes_matching_bytes_through_untouched() {
        let chunks: [&[u8]; 3] = [b"first ", b"second ", b"third"];
        let expected = sha256_hex(b"first second third");
        let (delivered, failed) = verify_chunks(&chunks, &expected).await;
        assert_eq!(delivered, b"first second third");
        assert!(!failed, "a matching digest must not break the transfer");
    }

    /// A mismatch must both fail the stream AND hold back the final chunk — a
    /// complete body plus a trailing error is exactly what hyper discards once
    /// `Content-Length` bytes are on the wire.
    #[tokio::test]
    async fn verified_stream_withholds_the_tail_and_fails_on_mismatch() {
        let chunks: [&[u8]; 3] = [b"first ", b"second ", b"third"];
        let expected = sha256_hex(b"what the row claims");
        let (delivered, failed) = verify_chunks(&chunks, &expected).await;
        assert!(failed, "a digest mismatch must break the transfer");
        assert_eq!(
            delivered, b"first second ",
            "the last chunk must never reach the client"
        );
    }

    /// A payload small enough to arrive in one chunk is the case where the
    /// withholding pays off most: nothing at all reaches the client.
    #[tokio::test]
    async fn verified_stream_delivers_nothing_when_a_single_chunk_mismatches() {
        let chunks: [&[u8]; 1] = [b"the whole file"];
        let expected = sha256_hex(b"a different file");
        let (delivered, failed) = verify_chunks(&chunks, &expected).await;
        assert!(failed);
        assert!(
            delivered.is_empty(),
            "a one-chunk payload must be withheld entirely: {delivered:?}"
        );
    }

    /// Helper: drain a response `Body` to completion, returning the bytes seen.
    async fn drain_body(mut body: Body) -> Vec<u8> {
        use http_body_util::BodyExt;
        let mut out = Vec::new();
        while let Some(frame) = body.frame().await {
            if let Ok(data) = frame.expect("frame error").into_data() {
                out.extend_from_slice(&data);
            }
        }
        out
    }

    /// A client that drains promptly receives the whole buffered payload, byte
    /// for byte — the idle guard must never corrupt or truncate a healthy
    /// download.
    #[tokio::test]
    async fn buffered_body_delivers_full_body_to_prompt_reader() {
        let output: Vec<u8> = (0..RESPONSE_CHUNK_BYTES * 3 + 123)
            .map(|i| (i % 251) as u8)
            .collect();
        let body = buffered_body_with_idle(output.clone(), 30);
        let got = drain_body(body).await;
        assert_eq!(
            got, output,
            "prompt reader must get the exact buffered bytes"
        );
    }

    /// `idle_secs == 0` disables the bound; delivery still completes intact.
    #[tokio::test]
    async fn buffered_body_disabled_delivers_full_body() {
        let output: Vec<u8> = (0..RESPONSE_CHUNK_BYTES + 7).map(|i| i as u8).collect();
        let got = drain_body(buffered_body_with_idle(output.clone(), 0)).await;
        assert_eq!(got, output);
    }

    /// A slow-drip downloader that stops reading trips the idle window: the
    /// producer drops the unsent tail, so the stalled client receives only what
    /// was already in flight — strictly less than the whole buffer — rather than
    /// pinning the payload-sized `Vec` until the kernel resets the socket.
    ///
    /// The stall must be observed *while no one is reading*: any read frees a
    /// channel slot, which unblocks the producer's `send` and makes the idle
    /// `timeout` see a ready inner future instead of firing. So the test parks
    /// the producer on a full channel, lets the idle window elapse without
    /// reading, and only then drains what little was buffered.
    #[tokio::test(start_paused = true)]
    async fn buffered_body_trips_on_stalled_reader() {
        use http_body_util::BodyExt;

        // Far more chunks than the channel can buffer, so the producer blocks on
        // `send` once the shallow queue fills.
        let total = RESPONSE_CHUNK_BYTES * 50;
        let output = vec![0xABu8; total];
        let mut body = buffered_body_with_idle(output, 2); // 2s idle window

        // Never read: let the producer fill the channel and park on a blocked
        // `send`, then let the idle window elapse so that `send` times out and
        // the producer drops the unsent remainder (closing the stream).
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_secs(3)).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }

        // Now drain only the few chunks that were buffered before the trip; the
        // stream must break well before the full buffer is delivered.
        let mut received = 0usize;
        let mut broken = false;
        while let Some(frame) = body.frame().await {
            match frame {
                Ok(frame) => received += frame.into_data().unwrap().len(),
                Err(_) => broken = true,
            }
        }
        assert!(
            broken,
            "a client that reads on is told that this is not all"
        );
        assert!(
            received < total,
            "stalled reader must not receive the whole buffer: got {received} of {total}"
        );
    }

    /// The streaming twin delivers head + reader byte for byte, across far more
    /// data than either the channel or one chunk can hold — the case the git
    /// transport is built on, where the producer is still running.
    #[tokio::test]
    async fn reader_body_delivers_head_then_the_rest_of_the_stream() {
        let head: Vec<u8> = (0..1024).map(|i| (i % 251) as u8).collect();
        let tail: Vec<u8> = (0..RESPONSE_CHUNK_BYTES * 5 + 77)
            .map(|i| ((i + 7) % 241) as u8)
            .collect();

        let (mut producer, reader) = tokio::io::duplex(4096);
        let written = tail.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt as _;
            producer.write_all(&written).await.unwrap();
        });

        let body = reader_body_with_idle(
            axum::body::Bytes::from(head.clone()),
            reader,
            async { Ok(()) },
            30,
        );

        let mut expected = head;
        expected.extend_from_slice(&tail);
        assert_eq!(drain_body(body).await, expected);
    }

    /// A producer that fails *after* the response began must break the body:
    /// the bytes already sent stay sent, and the stream ends with an error
    /// rather than a terminating chunk, so the client cannot read a partial
    /// answer as a complete one.
    #[tokio::test]
    async fn reader_body_breaks_the_stream_on_a_failed_completion() {
        use http_body_util::BodyExt;

        let (producer, reader) = tokio::io::duplex(64);
        // Closing the write half immediately ends the reader, so the verdict is
        // reached with the head already delivered.
        drop(producer);

        let mut body = reader_body_with_idle(
            axum::body::Bytes::from_static(b"partial git protocol response"),
            reader,
            async { Err(std::io::Error::other("producer failed late")) },
            30,
        );

        let first = body
            .frame()
            .await
            .expect("head frame")
            .expect("head is delivered")
            .into_data()
            .expect("data frame");
        assert_eq!(first.as_ref(), b"partial git protocol response");

        let verdict = body.frame().await.expect("verdict frame");
        assert!(
            verdict.is_err(),
            "a late producer failure must end the body with an error"
        );
    }

    /// The idle guard covers the streaming twin too: a client that stops
    /// reading parks the producer on a full channel, and the trip drops the
    /// stream instead of holding the connection until the kernel gives up.
    /// Same observation rule as the buffered test above — the stall is only
    /// visible while nobody reads.
    #[tokio::test(start_paused = true)]
    async fn reader_body_trips_on_stalled_reader() {
        use http_body_util::BodyExt;

        let total = RESPONSE_CHUNK_BYTES * 50;
        let (mut producer, reader) = tokio::io::duplex(RESPONSE_CHUNK_BYTES);
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt as _;
            drop(producer.write_all(&vec![0xCDu8; total]).await);
        });

        let mut body = reader_body_with_idle(
            axum::body::Bytes::new(),
            reader,
            async { Ok(()) },
            2, // 2s idle window
        );

        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_secs(3)).await;
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }

        let mut received = 0usize;
        let mut broken = false;
        while let Some(frame) = body.frame().await {
            match frame {
                Ok(frame) => received += frame.into_data().unwrap().len(),
                Err(_) => broken = true,
            }
        }
        assert!(
            broken,
            "a client that reads on is told that this is not all"
        );
        assert!(
            received < total,
            "stalled reader must not receive the whole stream: got {received} of {total}"
        );
    }

    /// The healthy path must be byte-transparent: streaming a file off disk
    /// must deliver exactly the bytes on disk, since a corrupted `file_body`
    /// would masquerade as a valid short read.
    #[tokio::test]
    async fn file_body_delivers_the_bytes_on_disk_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("payload.bin");
        let payload: Vec<u8> = (0..RESPONSE_CHUNK_BYTES * 3 + 511)
            .map(|i| ((i * 7 + 3) % 251) as u8)
            .collect();
        tokio::fs::write(&path, &payload).await.unwrap();

        let mut file = tokio::fs::File::open(&path).await.unwrap();
        let sha = hash_local_file(&mut file).await.unwrap();
        assert_eq!(
            sha,
            {
                use sha2::{Digest, Sha256};
                hex::encode(Sha256::digest(&payload))
            },
            "streamed hash must agree with an in-memory digest"
        );

        let (file, size) = open_local_file_for_stream(&path).await.unwrap();
        assert_eq!(size as usize, payload.len(), "content-length");
        let body = file_body_with_idle(file, 30);
        assert_eq!(drain_body(body).await, payload, "file body must be exact");
    }

    /// Peak resident set size, in bytes — the same probe
    /// `runners.rs::cache_upload_staging_tests` uses on the upload half.
    ///
    /// The *peak* (`VmHWM`), not the current RSS: a buffer that was collected
    /// and then dropped is back off the books by the time the reading is
    /// taken — a large allocation goes back to the kernel on `free` — so
    /// current RSS cannot tell a stream from a buffered `Vec`. The high-water
    /// mark is exactly the number the defect moves.
    fn peak_resident_bytes() -> Option<u64> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let line = status
            .lines()
            .find(|line| line.starts_with("VmHWM:"))?
            .strip_prefix("VmHWM:")?;
        let kib: u64 = line.split_whitespace().next()?.parse().ok()?;
        Some(kib * 1024)
    }

    /// The measurement the fix exists for: hashing and then streaming a
    /// cache-sized file off disk must not grow the process by the file's own
    /// size.
    ///
    /// Asserted rather than assumed, because every other test here would pass
    /// against a buffered whole-file read — a `Vec<u8>` is correct, it is only
    /// expensive, and the expense is invisible to any assertion about bytes on
    /// the wire or status codes. This test targets the primitive both
    /// `download_cache` and `download_artifact` compose (`hash_local_file` +
    /// `open_local_file_for_stream` + `file_body_with_idle`), so a mutation
    /// that reverts either handler to reading the whole file into memory turns
    /// this red.
    #[cfg_attr(not(target_os = "linux"), ignore = "reads /proc/self/status")]
    #[tokio::test]
    async fn file_body_streams_a_large_file_without_growing_the_process_by_its_own_size() {
        const CHUNK: usize = 1024 * 1024;
        const CHUNKS: usize = 256;
        const TOTAL: usize = CHUNK * CHUNKS;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.tar");
        // Write the archive to disk in bounded chunks — building the payload
        // as one `Vec` would already grow VmHWM by TOTAL and hide what the
        // streaming pass costs.
        {
            use tokio::io::AsyncWriteExt as _;
            let mut file = tokio::fs::File::create(&path).await.unwrap();
            let chunk = vec![b'c'; CHUNK];
            for _ in 0..CHUNKS {
                file.write_all(&chunk).await.unwrap();
            }
            file.flush().await.unwrap();
        }

        let before = peak_resident_bytes().expect("no /proc/self/status to measure against");

        // The exact primitive both download handlers use: hash the file off
        // disk, open it, and stream the file body. Draining collects the
        // delivered bytes only by length so the drain itself does not grow
        // the process either.
        let mut file = tokio::fs::File::open(&path).await.unwrap();
        let _sha = hash_local_file(&mut file).await.unwrap();
        let (file, size) = open_local_file_for_stream(&path).await.unwrap();
        assert_eq!(size as usize, TOTAL);
        let body = file_body_with_idle(file, 30);
        let delivered = {
            use http_body_util::BodyExt;
            let mut body = body;
            let mut n = 0usize;
            while let Some(frame) = body.frame().await {
                if let Ok(data) = frame.expect("frame error").into_data() {
                    n += data.len();
                }
            }
            n
        };
        assert_eq!(delivered, TOTAL, "the whole file must reach the client");

        let after = peak_resident_bytes().expect("no /proc/self/status to measure against");
        let grew = after.saturating_sub(before);
        let ceiling = (TOTAL / 4) as u64;
        assert!(
            grew < ceiling,
            "a {} MiB file grew the process by {} MiB — the archive is being read into memory, not streamed",
            TOTAL / (1024 * 1024),
            grew / (1024 * 1024)
        );
    }
}

#[cfg(test)]
mod git_child_stream_tests {
    use super::*;
    use http_body_util::BodyExt;
    use tokio::io::{AsyncRead, ReadBuf};

    #[derive(Clone, Default)]
    struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

    impl CapturedLogs {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl tracing_subscriber::fmt::MakeWriter<'_> for CapturedLogs {
        type Writer = CapturedLogs;

        fn make_writer(&self) -> Self::Writer {
            self.clone()
        }
    }

    struct FailsAfterPartialChunk {
        yielded: bool,
    }

    impl AsyncRead for FailsAfterPartialChunk {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if self.yielded {
                return Poll::Ready(Err(std::io::Error::other(
                    "injected archive stdout failure",
                )));
            }
            self.yielded = true;
            buf.put_slice(b"partial tar");
            Poll::Ready(Ok(()))
        }
    }

    /// A producer that is gone without a word has not produced it all.
    #[tokio::test]
    async fn a_body_is_whole_only_if_its_producer_says_so() {
        type End = fn(Outlet);
        let ends: [(End, Option<&str>); 3] = [
            (Outlet::finish, None),
            (
                |outlet| outlet.fail(std::io::Error::other("a reason")),
                Some("a reason"),
            ),
            (drop, Some("cut short")),
        ];
        for (end, says) in ends {
            let (outlet, outflow) = outlet(1);
            assert!(outlet.send_chunk(Bytes::from_static(b"chunk"), 1).await);
            end(outlet);
            let read = outflow.into_body().collect().await;
            match (read, says) {
                (Ok(all), None) => assert_eq!(all.to_bytes(), "chunk"),
                (Err(error), Some(says)) => assert!(format!("{error}").contains(says), "{error}"),
                (read, says) => panic!("{read:?} for {says:?}"),
            }
        }
    }

    /// As many full chunks as wait for a client, and then a failure.
    struct FailsWithAFullChannel {
        left: usize,
    }

    impl AsyncRead for FailsWithAFullChannel {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if self.left == 0 {
                return Poll::Ready(Err(std::io::Error::other("no more of it")));
            }
            self.left -= 1;
            buf.put_slice(&[7; RESPONSE_CHUNK_BYTES]);
            Poll::Ready(Ok(()))
        }
    }

    /// A failure while the client is behind has no room among the chunks that wait
    /// for it, and reaches it all the same.
    #[tokio::test]
    async fn a_failure_is_not_lost_on_a_client_that_is_behind() {
        let repo = std::path::Path::new("/repos/acme/widgets.git");
        for idle_secs in [0, 30] {
            let child = gw().spawn_async(&["version"], None).await.unwrap();
            let mut stream = split_git_child(child).unwrap();
            stream.stdout = Box::new(FailsWithAFullChannel {
                left: RESPONSE_CHANNEL_DEPTH,
            });
            let mut body = git_child_body_with_idle(stream, idle_secs, source(repo));
            // Nobody reads while it fails.
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            for _ in 0..RESPONSE_CHANNEL_DEPTH {
                let chunk = body.frame().await.unwrap().unwrap().into_data().unwrap();
                assert_eq!(chunk.len(), RESPONSE_CHUNK_BYTES);
            }
            let end = body.frame().await;
            assert!(matches!(end, Some(Err(_))), "it ends as if that were all");
        }
    }

    fn source(repo: &std::path::Path) -> GitStreamSource {
        GitStreamSource {
            job_id: Some(1),
            repo_path: repo.to_path_buf(),
            what: "workspace tar",
        }
    }

    /// Collect a whole streamed body, the way a client that keeps reading does.
    async fn collect(body: Body) -> Bytes {
        body.collect().await.unwrap().to_bytes()
    }

    fn gw() -> &'static rg_git::cli_gateway::GitCommandGateway {
        rg_git::cli_gateway::global_gateway().as_ref().unwrap()
    }

    /// Run git via the sanctioned gateway (keeps the raw-git-invocation guard green).
    fn git(args: &[&str], cwd: Option<&std::path::Path>) {
        let out = gw().run(args, cwd).unwrap();
        assert!(out.success(), "git {args:?}: {}", out.stderr_str().trim());
    }

    fn seed_repo(repo: &std::path::Path, big: bool) -> Vec<u8> {
        git(&["init", "--initial-branch=main"], Some(repo));
        git(&["config", "user.name", "Archive Test"], Some(repo));
        git(&["config", "user.email", "archive@example.com"], Some(repo));
        let blob = if big {
            // Poorly-compressible content so the tar spans several 64 KiB reads,
            // exercising the multi-chunk streaming loop.
            let mut blob = Vec::with_capacity(300 * 1024);
            let mut x: u32 = 0x1234_5678;
            for _ in 0..(300 * 1024) {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                blob.push((x & 0xff) as u8);
            }
            blob
        } else {
            b"hello\n".to_vec()
        };
        std::fs::write(repo.join("big.bin"), &blob).unwrap();
        std::fs::write(repo.join("README.md"), "archive parity\n").unwrap();
        git(&["add", "."], Some(repo));
        git(&["commit", "-m", "content"], Some(repo));
        blob
    }

    /// The streamed tar must be byte-identical to a buffered `git archive` — a
    /// truncated or reordered stream would corrupt the runner's workspace.
    #[tokio::test]
    async fn streamed_archive_matches_buffered_git_archive_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        seed_repo(repo, true);

        let buffered = gw()
            .run(&["archive", "--format=tar", "HEAD"], Some(repo))
            .unwrap();
        assert!(buffered.success());
        let buffered = buffered.stdout;

        let child = gw()
            .spawn_async(&["archive", "--format=tar", "HEAD"], Some(repo))
            .await
            .unwrap();
        let stream = split_git_child(child).unwrap();
        let streamed = collect(git_child_body_with_idle(stream, 30, source(repo))).await;

        assert_eq!(
            streamed.len(),
            buffered.len(),
            "streamed tar length must match buffered"
        );
        assert_eq!(
            &streamed[..],
            &buffered[..],
            "streamed tar must be byte-identical to buffered git archive"
        );
    }

    /// `idle_secs == 0` disables the idle bound; the full tar still streams.
    #[tokio::test]
    async fn streamed_archive_idle_disabled_delivers_full_tar() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        seed_repo(repo, false);

        let buffered = gw()
            .run(&["archive", "--format=tar", "HEAD"], Some(repo))
            .unwrap()
            .stdout;
        let child = gw()
            .spawn_async(&["archive", "--format=tar", "HEAD"], Some(repo))
            .await
            .unwrap();
        let stream = split_git_child(child).unwrap();
        let streamed = collect(git_child_body_with_idle(stream, 0, source(repo))).await;
        assert_eq!(&streamed[..], &buffered[..]);
    }

    /// Once response headers are on the wire, a read failure cannot become a
    /// different status. The server log is therefore the operator's only copy
    /// of the underlying errno and the job/repository it corrupted.
    #[tokio::test]
    async fn stdout_read_failure_logs_cause_and_context_with_or_without_idle_guard() {
        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let repo_path = std::path::Path::new("/repos/acme/widgets.git");

        for idle_secs in [0, 30] {
            let mut stdout = FailsAfterPartialChunk { yielded: false };
            let (outlet, outflow) = outlet(4);

            let source = GitStreamSource {
                job_id: Some(42),
                repo_path: repo_path.to_path_buf(),
                what: "workspace tar",
            };
            let failed = pump_child_stdout(&mut stdout, &outlet, Bytes::new(), idle_secs, &source)
                .await
                .expect_err("a failed read must not read as a clean end of stream");
            outlet.fail(failed);

            let mut read: Vec<_> = futures::StreamExt::collect(outflow).await;
            // The body breaks rather than ends: a client must not read the
            // partial tar as the whole of it.
            assert!(
                matches!(read.pop(), Some(Err(_))),
                "a failed read must break the body, not end it"
            );
            assert_eq!(read.pop().unwrap().unwrap(), "partial tar");
            assert!(read.is_empty());
        }

        let rendered = logs.text();
        assert_eq!(
            rendered
                .matches("git stdout read failed — the payload is truncated")
                .count(),
            2,
            "{rendered}"
        );
        assert!(
            rendered.contains("injected archive stdout failure"),
            "{rendered}"
        );
        assert!(rendered.contains("job_id=42"), "{rendered}");
        assert!(rendered.contains("/repos/acme/widgets.git"), "{rendered}");
    }

    /// The archive endpoint reads the first chunk itself to decide the status
    /// code, then hands it back as `head`. Replaying it must reproduce git's
    /// output exactly — a head dropped, duplicated or appended at the end is a
    /// corrupt archive that still looks like a complete download.
    #[tokio::test]
    async fn a_head_read_by_the_caller_is_replayed_in_front_of_the_rest() {
        use tokio::io::AsyncReadExt as _;

        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        seed_repo(repo, true);

        let buffered = gw()
            .run(&["archive", "--format=tar", "HEAD"], Some(repo))
            .unwrap()
            .stdout;

        let child = gw()
            .spawn_async(&["archive", "--format=tar", "HEAD"], Some(repo))
            .await
            .unwrap();
        let mut stream = split_git_child(child).unwrap();

        // Deliberately not a chunk boundary: the split between head and tail
        // must not be observable in the result.
        let mut head = vec![0u8; 1000];
        let read = stream.stdout.read(&mut head).await.unwrap();
        assert!(read > 0, "git archive wrote nothing to stdout");
        head.truncate(read);
        stream.head = Bytes::from(head);

        let streamed = collect(git_child_body_with_idle(stream, 30, source(repo))).await;
        assert_eq!(
            &streamed[..],
            &buffered[..],
            "head + tail must equal the whole archive"
        );
    }

    /// A git that says nothing for as long as its input is open.
    struct Quiet {
        stream: GitChildStream,
        _input: tokio::process::ChildStdin,
    }

    async fn quiet() -> Quiet {
        let mut child = gw()
            .spawn_async(&["hash-object", "--stdin"], None)
            .await
            .unwrap();
        let input = child.stdin.take().unwrap();
        Quiet {
            stream: split_git_child(child).unwrap(),
            _input: input,
        }
    }

    fn captured() -> (CapturedLogs, tracing::subscriber::DefaultGuard) {
        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish();
        (logs, tracing::subscriber::set_default(subscriber))
    }

    /// A client that leaves takes git with it, also while git has nothing to say.
    /// That git was stopped here is no failure of git.
    #[tokio::test]
    async fn a_client_that_leaves_stops_a_git_that_is_quiet() {
        let (logs, _guard) = captured();
        let places = rg_core::git_sessions::GitSessionLimiter::new(1, 1);
        for (idle_secs, head) in [(0, ""), (0, "begun"), (30, ""), (30, "begun")] {
            let mut git = quiet().await;
            git.stream.session = Some(places.try_acquire(None).unwrap());
            git.stream.head = Bytes::from_static(head.as_bytes());
            let mut body =
                git_child_body_with_idle(git.stream, idle_secs, source("/repo".as_ref()));
            if !head.is_empty() {
                assert_eq!(
                    body.frame().await.unwrap().unwrap().into_data().unwrap(),
                    head
                );
            }
            // It waits for git by now.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            drop(body);
            let given_back = async {
                while places.try_acquire(None).is_err() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(5), given_back)
                .await
                .unwrap_or_else(|_| panic!("git goes on for nobody: idle {idle_secs}, {head:?}"));
        }
        assert_eq!(logs.text(), "");
    }

    /// Whoever makes an archive of what git writes would take a git that is killed
    /// first for one that failed.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_reader_of_a_git_goes_before_git_does() {
        struct Watching {
            git: std::path::PathBuf,
            was_there: Option<tokio::sync::oneshot::Sender<bool>>,
        }
        impl AsyncRead for Watching {
            fn poll_read(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                _buf: &mut ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Pending
            }
        }
        impl Drop for Watching {
            fn drop(&mut self) {
                let was_there = self.was_there.take().unwrap();
                was_there.send(self.git.exists()).unwrap();
            }
        }

        let mut git = quiet().await;
        let (was_there, answer) = tokio::sync::oneshot::channel();
        let pid = git.stream.child.id().unwrap();
        git.stream.stdout = Box::new(Watching {
            git: format!("/proc/{pid}").into(),
            was_there: Some(was_there),
        });
        // Its own patience ends here, the client is still there.
        let body = git_child_body_with_idle(git.stream, 1, source("/repo".as_ref()));
        body.collect().await.unwrap_err();
        assert!(answer.await.unwrap(), "git was gone before its reader");
    }

    /// A git that ended by itself is heard, also when what it wrote was found
    /// broken before it was known to have ended.
    #[tokio::test]
    async fn why_git_failed_is_logged_when_its_output_could_not_be_read() {
        let (logs, _guard) = captured();
        let child = gw()
            .spawn_async(&["cat-file", "blob", "nosuchobject"], None)
            .await
            .unwrap();
        let mut stream = split_git_child(child).unwrap();
        stream.child.wait().await.unwrap();
        stream.stdout = Box::new(FailsAfterPartialChunk { yielded: false });
        let body = git_child_body_with_idle(stream, 30, source("/repo".as_ref()));
        body.collect().await.unwrap_err();
        let logged = async {
            while !logs.text().contains("git failed after") {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), logged)
            .await
            .unwrap_or_else(|_| panic!("{}", logs.text()));
    }

    /// card_98cec52a99f6: the system stops a git too, and that one was taken for
    /// one stopped from here. It says why on stderr, and dies.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_git_the_system_killed_is_named_in_the_log() {
        let killed = "alias.killed=!echo out of memory >&2; kill -KILL $PPID";
        for reader_fails in [true, false] {
            let (logs, _guard) = captured();
            let child = gw().spawn_async(&["-c", killed, "killed"], None).await;
            let mut stream = split_git_child(child.unwrap()).unwrap();
            stream.head = Bytes::from_static(b"begun");
            if reader_fails {
                stream.stdout = Box::new(FailsAfterPartialChunk { yielded: false });
            }
            let body = git_child_body_with_idle(stream, 30, source("/repo".as_ref()));
            body.collect().await.unwrap_err();
            let logged = async {
                while !logs.text().contains("git failed after") {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            };
            let logged = tokio::time::timeout(std::time::Duration::from_secs(5), logged).await;
            assert!(logged.is_ok(), "{reader_fails}: {}", logs.text());
            let logs = logs.text();
            assert!(logs.contains("out of memory"), "{logs}");
        }
    }

    /// A git that fails after the first byte has no status code left to fail
    /// with, so the body must break rather than end cleanly — otherwise the
    /// client reads a truncated archive as a complete one. `--format=tar` on a
    /// blob resolves far enough to start writing and then dies.
    #[tokio::test]
    async fn a_late_git_failure_breaks_the_body_instead_of_ending_it() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        seed_repo(repo, false);

        // Stand in for the mid-stream failure: a head the caller already sent
        // plus a child that exits non-zero without writing anything itself.
        let child = gw()
            .spawn_async(
                &["archive", "--format=tar", "refs/heads/nosuchref"],
                Some(repo),
            )
            .await
            .unwrap();
        let mut stream = split_git_child(child).unwrap();
        stream.head = Bytes::from_static(b"partial tar");

        let body = git_child_body_with_idle(stream, 30, source(repo));
        let error = body
            .collect()
            .await
            .expect_err("a non-zero git exit after the head must break the body");
        assert!(
            format!("{error}").contains("mid-response"),
            "the broken body must carry the reason: {error}"
        );
    }
}
