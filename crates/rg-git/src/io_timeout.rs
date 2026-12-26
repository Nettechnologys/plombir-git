//! Idle-timeout wrapper for a streaming git transport.
//!
//! [`IdleTimeout`] wraps an [`AsyncRead`] + [`AsyncWrite`] and trips when a
//! single read or write makes **no progress** for longer than an idle window.
//! It is the second watchdog alongside the wall-clock bound (`with_git_timeout`
//! in `rg-http` / `rg-ssh`): the wall-clock caps *total* time, while the idle
//! timeout catches a **slow-drip** peer that dribbles a byte every few seconds —
//! progressing just often enough to stay under the wall-clock budget while
//! pinning a `git` subprocess + connection for the whole window.
//!
//! ## Where this bites (and where it doesn't)
//!
//! This is a wrapper over the raw transport stream. It provides real protection
//! only where that stream is the **network** itself — i.e. the SSH transport
//! (`ChannelStream`), where a slow-drip `git push` upload stalls a wrapped
//! `read` and a slow-drip `git fetch` download stalls a wrapped `write`. When
//! the tripped read/write returns `ErrorKind::TimedOut`, the protocol handler
//! errors out and drops its `git` child → `kill_on_drop` reaps the subprocess,
//! exactly like the wall-clock path.
//!
//! The HTTP transport buffers the whole request/response body in memory (axum
//! `Bytes`), so the git handlers there never face the network directly — their
//! idle defense lives one layer up, at the request-body buffering step. See
//! `rg-http`'s `git_http` for that.
//!
//! ## Semantics
//!
//! The idle timer is armed only while the inner I/O is `Pending`, and is reset
//! on every `Ready` poll (data moved, or a clean EOF). Total transfer time may
//! far exceed the idle window as long as no single gap between progress does —
//! mirroring `tower_http`'s `TimeoutBody`. Read and write directions each own
//! an independent timer, so a quiet read direction can't trip a busy write one.
//! An idle window of `None` (constructed from `secs == 0`) is a transparent
//! pass-through — the wrapper adds no timer and never trips.
//!
//! ## Waiting for the peer to speak
//!
//! [`IdleTimeout::idle_after_first_read`] leaves the read direction unwatched
//! until the peer's first byte. That is the shape of an SSH push: the server
//! advertises its refs and then waits while the client runs its `pre-push`
//! hook — Git LFS uploads every new object from there, over connections of its
//! own, and the receive-pack channel stays silent for as long as that takes.
//! The silence is the client working, not a slow drip, so an idle trip there
//! killed every push whose LFS upload outlasted the window (card_627912af0312).
//! The caller still bounds that wait; the signal tells it when the peer spoke.
//!
//! ## Waiting for the next request
//!
//! A session that serves one request after another has such a wait before each
//! of them. [`IdleTimeout::rest_between_requests`] gives those waits a window
//! of their own: the code that reads the requests says with [`PeerRest::begin`]
//! that it expects a new one, and the first byte of it ends the rest, so a
//! request that stalls half-way is still caught by the idle window. The window
//! is one for all the rests in a row: only [`PeerRest::earned`] starts it anew,
//! so a peer whose requests do nothing does not stay for ever.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::Notify;
use tokio::time::{Instant, Sleep};

/// Whether the peer owes nothing right now: every request it sent is answered,
/// and when it sends the next one is its own business. See
/// [`IdleTimeout::rest_between_requests`].
#[derive(Clone, Debug, Default)]
pub struct PeerRest(Arc<Mutex<Rest>>);

#[derive(Debug, Default)]
struct Rest {
    on: bool,
    /// The begin of the first rest since the peer last did something.
    since: Option<Instant>,
}

impl PeerRest {
    fn lock(&self) -> MutexGuard<'_, Rest> {
        // Two plain fields: a poisoned lock still holds the truth.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A new request is expected and no byte of it has been read. The next byte
    /// off the stream ends the rest.
    pub fn begin(&self) {
        let mut rest = self.lock();
        rest.on = true;
        rest.since.get_or_insert_with(Instant::now);
    }

    /// The peer did what the session is there for: the next rest has the whole
    /// window again.
    pub fn earned(&self) {
        self.lock().since = None;
    }

    fn end(&self) {
        self.lock().on = false;
    }

    /// What is left of `window`, when the peer rests.
    fn left_of(&self, window: Duration) -> Option<Duration> {
        let rest = self.lock();
        let since = rest.since.filter(|_| rest.on)?;
        Some(window.saturating_sub(since.elapsed()))
    }
}

/// See the [module docs](self). `T` must be `Unpin` (every transport we wrap —
/// `ChannelStream`, tokio duplex halves, `BufReader` over them — already is),
/// which lets the wrapper stay `Unpin` and project without `unsafe`.
pub struct IdleTimeout<T> {
    inner: T,
    /// `None` = disabled (transparent pass-through).
    idle: Option<Duration>,
    /// Armed lazily on the first `Pending` read; reset to `None` on progress.
    read_sleep: Option<Pin<Box<Sleep>>>,
    /// Independent write-direction timer (shared by write + flush).
    write_sleep: Option<Pin<Box<Sleep>>>,
    /// Set by [`Self::idle_after_first_read`]: notified once, when the first
    /// read completes. While it is still here the read direction has no timer.
    first_read: Option<Arc<Notify>>,
    /// Set by [`Self::rest_between_requests`]: the read window while the peer
    /// rests, in place of `idle`.
    rest: Option<(PeerRest, Duration)>,
}

impl<T> IdleTimeout<T> {
    /// Wrap `inner` with an explicit idle window. `None` disables the timer.
    pub fn new(inner: T, idle: Option<Duration>) -> Self {
        Self {
            inner,
            idle,
            read_sleep: None,
            write_sleep: None,
            first_read: None,
            rest: None,
        }
    }

    /// Give the read direction `window` instead of the idle window while
    /// `rest` is on, for all the rests until [`PeerRest::earned`] together. A
    /// disabled watchdog stays disabled.
    pub fn rest_between_requests(mut self, rest: PeerRest, window: Duration) -> Self {
        self.rest = Some((rest, window));
        self
    }

    /// Do not watch the read direction until the peer's first read completes
    /// (bytes, a clean EOF or an error), then notify `spoke` once and guard
    /// every later read as usual. The write direction is unaffected.
    ///
    /// The wait itself is unbounded here: the caller owns that bound, and
    /// `spoke` is how it learns the wait is over. See the [module docs](self).
    pub fn idle_after_first_read(mut self, spoke: Arc<Notify>) -> Self {
        self.first_read = Some(spoke);
        self
    }

    /// Wrap `inner` with an idle window given in whole seconds. `secs == 0`
    /// disables the timer (transparent pass-through), matching the `0 = off`
    /// convention of the wall-clock `with_git_timeout` helpers.
    pub fn from_secs(inner: T, secs: u64) -> Self {
        Self::new(inner, (secs > 0).then(|| Duration::from_secs(secs)))
    }

    /// Borrow the wrapped stream (e.g. to send an SSH exit-status before the
    /// wrapper is dropped).
    pub fn get_mut(&mut self) -> &mut T {
        &mut self.inner
    }

    /// Unwrap, returning the inner stream.
    pub fn into_inner(self) -> T {
        self.inner
    }
}

/// Poll `slot`'s timer against `idle`, arming it if needed. Returns `true` when
/// the idle window has elapsed (caller should surface `TimedOut`).
fn idle_elapsed(
    slot: &mut Option<Pin<Box<Sleep>>>,
    idle: Option<Duration>,
    cx: &mut Context<'_>,
) -> bool {
    let Some(idle) = idle else {
        return false; // disabled → never trips
    };
    let sleep = slot.get_or_insert_with(|| Box::pin(tokio::time::sleep(idle)));
    sleep.as_mut().poll(cx).is_ready()
}

fn timed_out(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        format!("git stream idle timeout: no {what} progress within the idle window"),
    )
}

impl<T: AsyncRead + Unpin> AsyncRead for IdleTimeout<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_read(cx, buf) {
            // Progress (bytes read, or a clean EOF) → disarm the idle timer.
            Poll::Ready(res) => {
                this.read_sleep = None;
                if let Some(spoke) = this.first_read.take() {
                    spoke.notify_one();
                }
                if let Some((rest, _)) = &this.rest {
                    rest.end();
                }
                Poll::Ready(res)
            }
            // The peer has not spoken yet: its silence is the caller's to bound.
            Poll::Pending if this.first_read.is_some() => Poll::Pending,
            Poll::Pending => {
                let resting = this
                    .rest
                    .as_ref()
                    .and_then(|(rest, window)| rest.left_of(*window));
                let window = this.idle.map(|idle| resting.unwrap_or(idle));
                if idle_elapsed(&mut this.read_sleep, window, cx) {
                    this.read_sleep = None;
                    return Poll::Ready(Err(timed_out("read")));
                }
                Poll::Pending
            }
        }
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for IdleTimeout<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_write(cx, buf) {
            Poll::Ready(res) => {
                this.write_sleep = None;
                Poll::Ready(res)
            }
            Poll::Pending => {
                if idle_elapsed(&mut this.write_sleep, this.idle, cx) {
                    this.write_sleep = None;
                    return Poll::Ready(Err(timed_out("write")));
                }
                Poll::Pending
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_flush(cx) {
            Poll::Ready(res) => {
                this.write_sleep = None;
                Poll::Ready(res)
            }
            Poll::Pending => {
                if idle_elapsed(&mut this.write_sleep, this.idle, cx) {
                    this.write_sleep = None;
                    return Poll::Ready(Err(timed_out("flush")));
                }
                Poll::Pending
            }
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // Teardown: forward unguarded. Shutdown is best-effort channel close;
        // bounding it isn't the slow-drip concern and a stuck shutdown is
        // already covered by the caller's wall-clock future.
        let this = self.get_mut();
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}

/// Detect whether an error chain was produced by an idle-timeout trip, so the
/// transport layer can log/return it distinctly from an ordinary I/O failure.
/// Walks the `anyhow` source chain looking for an `io::Error` with
/// [`io::ErrorKind::TimedOut`].
pub fn is_idle_timeout(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .is_some_and(|e| e.kind() == io::ErrorKind::TimedOut)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// card_a257909bb053: a wait for the next request has its own window, and
    /// the first byte of the request puts the idle window back. Requests that do
    /// nothing share one such window (W9E-R1).
    #[tokio::test(start_paused = true)]
    async fn a_resting_peer_has_a_window_of_its_own_until_it_speaks() {
        let (client, mut server) = tokio::io::duplex(64);
        let rest = PeerRest::default();
        let mut reader = IdleTimeout::from_secs(client, 1)
            .rest_between_requests(rest.clone(), Duration::from_secs(100));
        let mut byte = [0u8; 1];

        rest.begin();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(90)).await;
            server.write_all(&[0x42]).await.unwrap();
            std::future::pending::<()>().await;
        });
        reader.read_exact(&mut byte).await.unwrap();

        let spoke = tokio::time::Instant::now();
        let stalled = reader.read_exact(&mut byte).await.unwrap_err();
        assert_eq!(stalled.kind(), io::ErrorKind::TimedOut);
        assert!(spoke.elapsed() < Duration::from_secs(2));

        // 91 of the 100 seconds are over.
        rest.begin();
        let rested = tokio::time::Instant::now();
        let gone = reader.read_exact(&mut byte).await.unwrap_err();
        assert_eq!(gone.kind(), io::ErrorKind::TimedOut, "a rest has an end");
        assert!(rested.elapsed() < Duration::from_secs(10));

        rest.earned();
        rest.begin();
        let rested = tokio::time::Instant::now();
        let gone = reader.read_exact(&mut byte).await.unwrap_err();
        assert_eq!(gone.kind(), io::ErrorKind::TimedOut);
        assert!(rested.elapsed() >= Duration::from_secs(100));
    }

    /// A slow-drip read trips the idle timer close to the window, not the far
    /// larger wall-clock budget: the writer sends one byte, then goes quiet for
    /// much longer than the idle window, so the *second* read has no progress
    /// and must fail with `TimedOut`.
    #[tokio::test(start_paused = true)]
    async fn slow_drip_read_trips_on_idle() {
        let (client, mut server) = tokio::io::duplex(64);
        // Server dribbles one byte, then stalls for 10s (>> 100ms idle).
        tokio::spawn(async move {
            server.write_all(&[0x42]).await.unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
            if server.write_all(&[0x43]).await.is_err() {
                // The reader timed out and closed first, which is the test case.
            }
        });

        let mut reader = IdleTimeout::from_secs(client, /* 1s window (paused clock) */ 1);
        let mut byte = [0u8; 1];
        // First byte arrives.
        reader.read_exact(&mut byte).await.unwrap();
        assert_eq!(byte[0], 0x42);

        // Second read stalls past the idle window → TimedOut, well before the
        // writer's 10s quiet period would end.
        let err = reader.read_exact(&mut byte).await.unwrap_err();
        assert_eq!(
            err.kind(),
            io::ErrorKind::TimedOut,
            "slow-drip must trip idle"
        );
    }

    /// Continuous-but-slow traffic (bytes arriving faster than the idle window)
    /// must NOT trip: a legit large clone/push over a slow-but-live link.
    #[tokio::test(start_paused = true)]
    async fn continuous_progress_does_not_trip() {
        let (client, mut server) = tokio::io::duplex(64);
        tokio::spawn(async move {
            for i in 0..20u8 {
                // 300ms gap between bytes, under the 1s idle window every time.
                tokio::time::sleep(Duration::from_millis(300)).await;
                if server.write_all(&[i]).await.is_err() {
                    return;
                }
            }
        });

        let mut reader = IdleTimeout::from_secs(client, 1);
        let mut buf = [0u8; 20];
        // Reads every byte without a single gap exceeding the idle window,
        // even though the total transfer (20 × 300ms = 6s) dwarfs the window.
        reader.read_exact(&mut buf).await.unwrap();
        assert_eq!(buf, core::array::from_fn::<u8, 20, _>(|i| i as u8));
    }

    /// `secs == 0` (idle `None`) is a transparent pass-through: a long stall
    /// that would trip a live window is tolerated.
    #[tokio::test(start_paused = true)]
    async fn disabled_window_never_trips() {
        let (client, mut server) = tokio::io::duplex(64);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            server.write_all(&[0x99]).await.unwrap();
        });

        let mut reader = IdleTimeout::from_secs(client, 0); // disabled
        let mut byte = [0u8; 1];
        // Even after an hour of silence the read eventually succeeds (no trip).
        reader.read_exact(&mut byte).await.unwrap();
        assert_eq!(byte[0], 0x99);
    }

    /// The peer stays silent for ten idle windows before its first byte — an
    /// SSH client running its `pre-push` hook — and the read does not trip.
    /// The signal fires on that byte, and the silence after it is watched again.
    #[tokio::test(start_paused = true)]
    async fn silence_before_the_first_byte_is_not_idle_but_silence_after_it_is() {
        let (client, mut server) = tokio::io::duplex(64);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            server.write_all(&[0x42]).await.unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
            if server.write_all(&[0x43]).await.is_err() {
                // The reader timed out and closed first, which is the test case.
            }
        });

        let spoke = Arc::new(Notify::new());
        let mut reader = IdleTimeout::from_secs(client, 1).idle_after_first_read(spoke.clone());
        let mut byte = [0u8; 1];
        reader.read_exact(&mut byte).await.unwrap();
        assert_eq!(byte[0], 0x42);
        tokio::time::timeout(Duration::from_millis(1), spoke.notified())
            .await
            .expect("the first byte must signal that the peer spoke");

        let err = reader.read_exact(&mut byte).await.unwrap_err();
        assert_eq!(
            err.kind(),
            io::ErrorKind::TimedOut,
            "after the first byte a stall is a slow drip again"
        );
    }

    /// Without the opt-in the same initial silence trips, which is what the
    /// test above would read as green if the opt-in did nothing.
    #[tokio::test(start_paused = true)]
    async fn silence_before_the_first_byte_trips_without_the_opt_in() {
        let (client, mut server) = tokio::io::duplex(64);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            if server.write_all(&[0x42]).await.is_err() {
                // The reader timed out and closed first, which is the test case.
            }
        });
        let mut reader = IdleTimeout::from_secs(client, 1);
        let mut byte = [0u8; 1];
        let err = reader.read_exact(&mut byte).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    /// A stalled writer (peer never drains) trips the write-direction timer.
    /// `PendingWriter` always reports `Pending`, emulating full backpressure.
    struct PendingWriter {
        polls: Arc<AtomicUsize>,
    }
    impl AsyncWrite for PendingWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.polls.fetch_add(1, Ordering::SeqCst);
            Poll::Pending
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Pending
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_write_trips_on_idle() {
        let polls = Arc::new(AtomicUsize::new(0));
        let mut writer = IdleTimeout::from_secs(
            PendingWriter {
                polls: polls.clone(),
            },
            1,
        );
        let err = writer.write_all(b"packdata").await.unwrap_err();
        assert_eq!(
            err.kind(),
            io::ErrorKind::TimedOut,
            "stalled write must trip idle"
        );
        assert!(
            polls.load(Ordering::SeqCst) >= 1,
            "inner writer must have been polled"
        );
    }

    #[test]
    fn is_idle_timeout_matches_only_timedout() {
        let idle = anyhow::Error::from(timed_out("read")).context("send_packfile");
        assert!(is_idle_timeout(&idle));

        let other = anyhow::Error::from(io::Error::new(io::ErrorKind::BrokenPipe, "reset"))
            .context("send_packfile");
        assert!(!is_idle_timeout(&other));
    }
}
