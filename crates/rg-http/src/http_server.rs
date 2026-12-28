//! The HTTP listener: accepts connections, over TLS if it is given a
//! certificate, and decides how long each of them may be kept.
//!
//! A server that waits for ever is held by whoever opens a connection and goes
//! quiet, on purpose or because a laptop was closed. There are four ways to go
//! quiet, and each has its bound here:
//!
//! - before a request, or in the middle of its head, TLS handshake included:
//!   [`HttpConnectionLimits::header_timeout`];
//! - in the middle of its body: [`IdleBody`];
//! - while an answer is being sent, by not reading it: [`Connection`].
//!
//! How long the last two wait is for the request to say: [`IdleLimits`].
//!
//! A request may be answered before its body is read: it is too large, there is no
//! room for it, or nobody may send it. What the client has still under way is then
//! thrown away for a while before the socket is closed: [`Lingering`].
//!
//! None of them bounds a request as a whole. The last two are started over by
//! every byte that moves, and none runs while the server itself is what the
//! client waits for, so a clone over a slow link, a long `pack-objects` and a
//! WebSocket with nothing to say go on for as long as they take.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::ConnectInfo;
use axum::http::StatusCode;
use axum::{BoxError, Router};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch, OwnedSemaphorePermit, Semaphore};
use tokio::time::{Instant, Sleep};
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt as _;

/// How many HTTP connections the server keeps and how long it waits for a
/// quiet one. Zero is no bound.
#[derive(Clone, Copy, Debug)]
pub struct HttpConnectionLimits {
    /// Connections open at once. One over it waits to be accepted until another
    /// closes.
    pub max_connections: u32,
    /// Seconds a client has for its TLS handshake, and then for the head of
    /// each request. It runs from the end of the previous answer, so it is also
    /// how long an unused keep-alive connection is kept.
    pub header_timeout_secs: u64,
    /// Seconds without a byte of a request's body arriving, or without the
    /// client taking a byte of its answer. A request of git's own protocol has
    /// [`crate::HttpServerConfig::git_idle_timeout_secs`] instead.
    pub idle_timeout_secs: u64,
}

impl HttpConnectionLimits {
    fn header_timeout(&self) -> Option<Duration> {
        (self.header_timeout_secs > 0).then(|| Duration::from_secs(self.header_timeout_secs))
    }
}

/// Seconds a client may keep still, which depends on what it asked for. Zero is
/// no bound.
#[derive(Clone, Copy)]
struct IdleLimits {
    git: u64,
    other: u64,
}

impl IdleLimits {
    fn of(self, path: &str) -> u64 {
        match crate::middleware::transport_of(path) {
            Some("git") => self.git,
            _ => self.other,
        }
    }
}

/// How long a client that was answered early may go on sending, altogether and
/// without a byte arriving, and how much. Neither time is longer than any other client
/// may keep still: [`IdleLimits`]. The last is past the largest body that is taken into
/// memory; an upload of gigabytes is not received to be thrown away.
const LINGERS: Duration = Duration::from_secs(30);
const LINGERS_IN_SILENCE: Duration = Duration::from_secs(5);
const LINGERS_FOR_BYTES: usize = 64 * 1024 * 1024;

/// Serve `app` on `listener` until `shutdown` fires, then give the requests
/// under way `grace` to finish.
///
/// Answers with the moment the stop was asked for, from which the time the
/// whole process has left is counted.
pub(crate) async fn serve(
    listener: TcpListener,
    tls: Option<TlsAcceptor>,
    app: Router,
    limits: HttpConnectionLimits,
    git_idle_timeout_secs: u64,
    shutdown: watch::Receiver<bool>,
    grace: Duration,
) -> Instant {
    let idle = IdleLimits {
        git: git_idle_timeout_secs,
        other: limits.idle_timeout_secs,
    };
    let places = Arc::new(Semaphore::new(match limits.max_connections {
        0 => Semaphore::MAX_PERMITS,
        max => max as usize,
    }));
    // Every connection holds a sender and nothing is ever sent, so the receiver
    // ends with the last of them. An upgraded connection has left by then: a
    // WebSocket is not a request to be waited for.
    let (open, mut all_closed) = mpsc::channel::<()>(1);
    let mut warned_at = None;
    let stop = crate::shutdown_signal(shutdown.clone());
    tokio::pin!(stop);

    loop {
        let place = tokio::select! {
            biased;
            () = &mut stop => break,
            place = free_place(&places, limits.max_connections, &mut warned_at) => place,
        };
        let (socket, peer) = tokio::select! {
            biased;
            () = &mut stop => break,
            accepted = accept(&listener) => accepted,
        };
        let idle_secs = Arc::new(AtomicU64::new(idle.other));
        let unread = Arc::new(AtomicBool::new(false));
        let connection = Connection {
            socket,
            patience: Patience::new(idle_secs.clone()),
            unread: unread.clone(),
            stopped: shutdown.clone(),
            lingering: None,
            _place: place,
        };
        let app = Watched {
            app: app.clone(),
            idle,
            idle_secs,
            unread,
        };
        let (tls, shutdown) = (tls.clone(), shutdown.clone());
        let open = open.clone();
        tokio::spawn(async move {
            match tls {
                None => serve_connection(connection, peer, app, limits, shutdown, grace).await,
                Some(tls) => {
                    let handshake = within(limits.header_timeout(), tls.accept(connection));
                    let secured = tokio::select! {
                        () = crate::shutdown_signal(shutdown.clone()) => return,
                        secured = handshake => secured,
                    };
                    match secured {
                        Ok(secured) => {
                            serve_connection(secured, peer, app, limits, shutdown, grace).await;
                        }
                        Err(error) => tracing::debug!(%peer, %error, "TLS handshake failed"),
                    }
                }
            }
            drop(open);
        });
    }

    let asked_at = Instant::now();
    // A client that connects now is refused rather than left waiting.
    drop(listener);
    drop(open);
    tracing::info!(
        grace_secs = grace.as_secs(),
        "shutdown signal received — finishing the HTTP requests under way"
    );
    // Ends when the channel closes: each connection keeps to `grace` itself.
    if all_closed.recv().await.is_none() {
        tracing::info!("HTTP connections closed on shutdown");
    }
    asked_at
}

/// A place for one more connection, waited for if all are taken.
async fn free_place(
    places: &Arc<Semaphore>,
    max: u32,
    warned_at: &mut Option<Instant>,
) -> OwnedSemaphorePermit {
    if places.available_permits() == 0
        && warned_at.is_none_or(|at| at.elapsed() > Duration::from_secs(60))
    {
        *warned_at = Some(Instant::now());
        tracing::warn!(
            max_http_connections = max,
            "as many HTTP connections are open as the server keeps; new ones wait"
        );
    }
    match places.clone().acquire_owned().await {
        Ok(place) => place,
        // Only a closed semaphore refuses, and nothing closes this one.
        Err(_closed) => std::future::pending().await,
    }
}

/// The next connection, which sends what is written to it at once.
///
/// A body that is made while it is sent follows its headers in a write of its own.
/// Left to itself, TCP holds that write back until the client acknowledges the
/// headers, and a client that waits for the body takes 40 ms to do so.
async fn accept(listener: &TcpListener) -> (TcpStream, SocketAddr) {
    loop {
        match listener.accept().await {
            Ok((socket, peer)) => {
                if let Err(error) = socket.set_nodelay(true) {
                    tracing::debug!(%peer, %error, "cannot turn off the delay of small writes");
                }
                return (socket, peer);
            }
            // The client left before it was accepted.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionRefused
                ) => {}
            // Out of file descriptors, most likely: closing connections free some.
            Err(error) => {
                tracing::error!(%error, "cannot accept an HTTP connection");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

async fn within<T>(
    limit: Option<Duration>,
    work: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    match limit {
        None => work.await,
        Some(limit) => match tokio::time::timeout(limit, work).await {
            Ok(result) => result,
            Err(_elapsed) => Err(io::ErrorKind::TimedOut.into()),
        },
    }
}

/// The application, as one connection reaches it.
struct Watched {
    app: Router,
    idle: IdleLimits,
    /// The limit of the request the connection is at, which its [`Patience`]s
    /// go by. HTTP/1 answers one before it starts on the next.
    idle_secs: Arc<AtomicU64>,
    /// Whether some of the body of that request has not been read.
    unread: Arc<AtomicBool>,
}

/// Answer the requests of one connection until it closes, is upgraded, or
/// outlasts the shutdown.
async fn serve_connection<S>(
    stream: S,
    peer: SocketAddr,
    watched: Watched,
    limits: HttpConnectionLimits,
    shutdown: watch::Receiver<bool>,
    grace: Duration,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let service = hyper::service::service_fn(
        move |mut request: axum::http::Request<hyper::body::Incoming>| {
            request.extensions_mut().insert(ConnectInfo(peer));
            let idle_secs = &watched.idle_secs;
            idle_secs.store(watched.idle.of(request.uri().path()), Ordering::Relaxed);
            let request = request.map(|body| {
                let unread = watched.unread.clone();
                unread.store(!http_body::Body::is_end_stream(&body), Ordering::Relaxed);
                Body::new(IdleBody {
                    body,
                    patience: Patience::new(idle_secs.clone()),
                    unread,
                })
            });
            let answer = watched.app.clone().oneshot(request);
            let unread = watched.unread.clone();
            async move {
                let answer = answer.await;
                // What follows an upgrade is no part of a request.
                if matches!(&answer, Ok(answer) if answer.status() == StatusCode::SWITCHING_PROTOCOLS)
                {
                    unread.store(false, Ordering::Relaxed);
                }
                answer
            }
        },
    );
    let mut http = hyper::server::conn::http1::Builder::new();
    http.timer(TokioTimer::new())
        .header_read_timeout(limits.header_timeout());
    let connection = http
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades();
    tokio::pin!(connection);

    let ended = tokio::select! {
        ended = connection.as_mut() => ended,
        () = crate::shutdown_signal(shutdown) => {
            connection.as_mut().graceful_shutdown();
            match tokio::time::timeout(grace, connection.as_mut()).await {
                Ok(ended) => ended,
                Err(_elapsed) => {
                    tracing::warn!(
                        %peer,
                        grace_secs = grace.as_secs(),
                        "closing an HTTP connection whose request outlasted the shutdown"
                    );
                    return;
                }
            }
        }
    };
    if let Err(error) = ended {
        tracing::debug!(%peer, %error, "HTTP connection ended early");
    }
}

/// How long to wait for the client to move, counted from when it was first
/// found not to.
struct Patience {
    limit_secs: Arc<AtomicU64>,
    waiting: Option<Pin<Box<Sleep>>>,
}

impl Patience {
    fn new(limit_secs: Arc<AtomicU64>) -> Self {
        Self {
            limit_secs,
            waiting: None,
        }
    }

    /// Pass on what the client did, or the end of the wait for it.
    fn wait_for<T>(&mut self, moved: Poll<T>, cx: &mut Context<'_>) -> Poll<Result<T, io::Error>> {
        if let Poll::Ready(moved) = moved {
            self.waiting = None;
            return Poll::Ready(Ok(moved));
        }
        let limit = match self.limit_secs.load(Ordering::Relaxed) {
            0 => return Poll::Pending,
            secs => Duration::from_secs(secs),
        };
        self.waiting
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(limit)))
            .as_mut()
            .poll(cx)
            .map(|()| {
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the client has been idle for too long",
                ))
            })
    }
}

/// A request's body that fails when nothing of it arrives for too long.
///
/// Only a handler that is asking for more waits, so one that is slow to ask
/// does not count against the client.
struct IdleBody<B> {
    body: B,
    patience: Patience,
    /// Cleared once nothing more of it is to come, for the [`Connection`] to know.
    unread: Arc<AtomicBool>,
}

impl<B> http_body::Body for IdleBody<B>
where
    B: http_body::Body<Data = Bytes> + Unpin,
    B::Error: Into<BoxError>,
{
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, BoxError>>> {
        let this = &mut *self;
        let frame = Pin::new(&mut this.body).poll_frame(cx);
        if matches!(frame, Poll::Ready(None)) || this.body.is_end_stream() {
            this.unread.store(false, Ordering::Relaxed);
        }
        match this.patience.wait_for(frame, cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(frame)) => Poll::Ready(frame.map(|frame| frame.map_err(Into::into))),
            Poll::Ready(Err(idle)) => {
                // It has been waited for long enough.
                this.unread.store(false, Ordering::Relaxed);
                Poll::Ready(Some(Err(idle.into())))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.body.size_hint()
    }
}

/// A client's socket, which fails when the client takes none of what is written
/// to it for too long, and keeps its place among the open connections until it
/// is closed, a WebSocket's included.
struct Connection<S> {
    socket: S,
    patience: Patience,
    /// Whether the last request was answered with some of its body not read.
    unread: Arc<AtomicBool>,
    /// Whether the server is to stop, which nobody is lingered for.
    stopped: watch::Receiver<bool>,
    lingering: Option<Lingering>,
    _place: OwnedSemaphorePermit,
}

/// The end of a connection whose client may still be sending.
///
/// A socket that is closed with something in it that nobody read tells the other
/// side to drop everything, the answer it has not got to included. A client that
/// writes its whole request first then sees a broken connection, and never the `413`
/// or the `Retry-After` that was the reason. So the server says that it has finished,
/// and receives what comes without keeping any of it, until the client closes its side
/// or has had long enough. The request is over by then, so a server that is to stop does
/// not wait for this.
struct Lingering {
    until: Instant,
    may_be_silent: Duration,
    /// Ends `may_be_silent` after the last byte, and not past `until`.
    silence: Pin<Box<Sleep>>,
    /// How much more is received.
    bytes: usize,
    stopped: Pin<Box<dyn Future<Output = ()> + Send>>,
}

impl Lingering {
    /// `idle_secs` is how long a client may keep still; zero is no bound.
    fn begin(idle_secs: u64, stopped: watch::Receiver<bool>) -> Self {
        let idle = match idle_secs {
            0 => Duration::MAX,
            secs => Duration::from_secs(secs),
        };
        let may_be_silent = LINGERS_IN_SILENCE.min(idle);
        Self {
            until: Instant::now() + LINGERS.min(idle),
            may_be_silent,
            silence: Box::pin(tokio::time::sleep(may_be_silent)),
            bytes: LINGERS_FOR_BYTES,
            stopped: Box::pin(crate::shutdown_signal(stopped)),
        }
    }

    /// Receive from `socket` until there is no reason to go on.
    fn poll<S: AsyncRead + Unpin>(&mut self, socket: &mut S, cx: &mut Context<'_>) -> Poll<()> {
        if self.stopped.as_mut().poll(cx).is_ready() {
            return Poll::Ready(());
        }
        let mut thrown_away = [std::mem::MaybeUninit::uninit(); 16 * 1024];
        let mut heard = None;
        loop {
            let mut part = ReadBuf::uninit(&mut thrown_away);
            match Pin::new(&mut *socket).poll_read(cx, &mut part) {
                Poll::Pending => {
                    if let Some(heard) = heard {
                        let silent_until = self.until.min(heard + self.may_be_silent);
                        self.silence.as_mut().reset(silent_until);
                    }
                    return self.silence.as_mut().poll(cx);
                }
                Poll::Ready(Err(_gone)) => return Poll::Ready(()),
                Poll::Ready(Ok(())) => {
                    let received = part.filled().len();
                    let now = Instant::now();
                    self.bytes = self.bytes.saturating_sub(received);
                    if received == 0 || self.bytes == 0 || now >= self.until {
                        return Poll::Ready(());
                    }
                    heard = Some(now);
                }
            }
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Connection<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_read(cx, buf)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for Connection<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        let written = Pin::new(&mut this.socket).poll_write(cx, buf);
        this.patience
            .wait_for(written, cx)
            .map(|written| written.and_then(|written| written))
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        let written = Pin::new(&mut this.socket).poll_write_vectored(cx, bufs);
        this.patience
            .wait_for(written, cx)
            .map(|written| written.and_then(|written| written))
    }

    fn is_write_vectored(&self) -> bool {
        self.socket.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        if this.lingering.is_none() {
            std::task::ready!(Pin::new(&mut this.socket).poll_shutdown(cx))?;
            if !this.unread.load(Ordering::Relaxed) {
                return Poll::Ready(Ok(()));
            }
        }
        let lingering = this.lingering.get_or_insert_with(|| {
            let idle_secs = this.patience.limit_secs.load(Ordering::Relaxed);
            Lingering::begin(idle_secs, this.stopped.clone())
        });
        lingering.poll(&mut this.socket, cx).map(Ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt as _;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    const IDLE: Duration = Duration::from_secs(60);

    fn patience() -> Patience {
        Patience::new(Arc::new(AtomicU64::new(IDLE.as_secs())))
    }

    fn body(
        parts: mpsc::Receiver<Result<http_body::Frame<Bytes>, io::Error>>,
    ) -> IdleBody<impl http_body::Body<Data = Bytes, Error = io::Error> + Unpin> {
        IdleBody {
            body: http_body_util::StreamBody::new(tokio_stream::wrappers::ReceiverStream::new(
                parts,
            )),
            patience: patience(),
            unread: Arc::default(),
        }
    }

    fn connection<S>(
        socket: S,
        places: &Arc<Semaphore>,
        unread: bool,
        stopped: &watch::Receiver<bool>,
    ) -> Connection<S> {
        Connection {
            socket,
            patience: patience(),
            unread: Arc::new(AtomicBool::new(unread)),
            stopped: stopped.clone(),
            lingering: None,
            _place: places.clone().try_acquire_owned().unwrap(),
        }
    }

    /// The end of the answer is told at once, and what still arrives is received
    /// for a bounded time.
    #[tokio::test(start_paused = true)]
    async fn a_client_that_is_still_sending_is_heard_out_within_bounds() {
        let places = Arc::new(Semaphore::new(8));
        let (stop, stopped) = watch::channel(false);
        let close_within = |unread, idle_secs| {
            let (server, client) = tokio::io::duplex(1024);
            let mut server = connection(server, &places, unread, &stopped);
            server.patience = Patience::new(Arc::new(AtomicU64::new(idle_secs)));
            let began = Instant::now();
            let closed = tokio::spawn(async move {
                server.shutdown().await.unwrap();
                began.elapsed()
            });
            (client, closed)
        };
        let close = |unread| close_within(unread, IDLE.as_secs());

        let (_client, closed) = close(false);
        assert_eq!(closed.await.unwrap(), Duration::ZERO, "all of it was read");

        // It sends more than there is room for on the way, and then looks.
        let (mut client, closed) = close(true);
        client.write_all(&[0; 100_000]).await.unwrap();
        let mut answer = Vec::new();
        client.read_to_end(&mut answer).await.unwrap();
        drop(client);
        assert_eq!(closed.await.unwrap(), Duration::ZERO, "the client is done");

        let (_client, closed) = close(true);
        assert_eq!(closed.await.unwrap().as_secs(), 5, "it keeps still");

        let now_and_then = |mut client: tokio::io::DuplexStream, every: u64| {
            tokio::spawn(async move {
                while client.write_all(&[0]).await.is_ok() {
                    tokio::time::sleep(Duration::from_secs(every)).await;
                }
            })
        };
        let (client, closed) = close(true);
        let sends = now_and_then(client, 4);
        assert_eq!(closed.await.unwrap().as_secs(), 30, "a byte now and then");
        sends.await.unwrap();

        // No longer than the server waits for anybody.
        for (idle_secs, silent, sending) in [(3, 3, 3), (12, 5, 12), (0, 5, 30)] {
            let (_client, closed) = close_within(true, idle_secs);
            assert_eq!(closed.await.unwrap().as_secs(), silent, "{idle_secs}");
            let (client, closed) = close_within(true, idle_secs);
            let sends = now_and_then(client, 2);
            assert_eq!(closed.await.unwrap().as_secs(), sending, "{idle_secs}");
            sends.await.unwrap();
        }

        let (mut client, closed) = close(true);
        let mut sent = 0;
        while client.write_all(&[0; 1024]).await.is_ok() {
            sent += 1024;
        }
        assert_eq!(closed.await.unwrap(), Duration::ZERO, "as fast as it can");
        assert!((LINGERS_FOR_BYTES..LINGERS_FOR_BYTES + 4096).contains(&sent));

        // Nor is anybody waited for by a server that is to stop.
        let (client, closed) = close(true);
        let sends = now_and_then(client, 4);
        tokio::time::sleep(Duration::from_secs(9)).await;
        stop.send(true).unwrap();
        assert_eq!(closed.await.unwrap().as_secs(), 9, "it stops meanwhile");
        sends.await.unwrap();
        let (_client, closed) = close(true);
        assert_eq!(closed.await.unwrap(), Duration::ZERO, "it has stopped");
    }

    /// `serve` on a port of its own, and what stops it.
    async fn served(
        app: Router,
        limits: HttpConnectionLimits,
        grace: Duration,
    ) -> (
        SocketAddr,
        watch::Sender<bool>,
        tokio::task::JoinHandle<Instant>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = watch::channel(false);
        let server = tokio::spawn(serve(listener, None, app, limits, 600, stopped, grace));
        (address, stop, server)
    }

    #[tokio::test]
    async fn a_connection_sends_what_is_written_to_it_at_once() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (socket, _peer) = accept(&listener).await;
        assert!(socket.nodelay().unwrap());
    }

    /// A request that was answered is not one to finish, whatever its client still
    /// sends. A connection that outlasts `grace` is what the warning is about.
    #[tokio::test]
    async fn a_server_that_stops_does_not_wait_for_what_it_throws_away() {
        const GRACE: Duration = Duration::from_secs(20);
        let app = Router::new().fallback(|| async { StatusCode::PAYLOAD_TOO_LARGE });
        let limits = HttpConnectionLimits {
            max_connections: 0,
            header_timeout_secs: 60,
            idle_timeout_secs: 60,
        };
        let (address, stop, server) = served(app, limits, GRACE).await;
        let mut client = TcpStream::connect(address).await.unwrap();
        let head = "POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 100000000\r\n\r\n";
        client.write_all(head.as_bytes()).await.unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).await.unwrap();
        assert!(answer.starts_with("HTTP/1.1 413 "), "{answer}");
        let sends = tokio::spawn(async move {
            while client.write_all(&[0]).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!sends.is_finished(), "it was not lingered for");

        stop.send(true).unwrap();
        let asked_at = server.await.unwrap();
        assert!(asked_at.elapsed() < GRACE / 4, "{:?}", asked_at.elapsed());
        sends.await.unwrap();
    }

    /// The place of a connection is free again as soon as it is closed for having been
    /// quiet, also when the last body on it was small and nobody read it: `hyper` has
    /// received it by then, and waits for the next request. And so it is when the body
    /// did not arrive, or the connection was upgraded.
    #[tokio::test]
    async fn a_connection_with_nothing_on_its_way_is_not_lingered_on() {
        let app = Router::new()
            .route(
                "/read",
                axum::routing::post(
                    |body: Result<Bytes, axum::extract::rejection::BytesRejection>| async move {
                        drop(body);
                        "it did not arrive"
                    },
                ),
            )
            .route(
                "/upgrade",
                axum::routing::post(|mut request: axum::extract::Request| async move {
                    let upgraded = hyper::upgrade::on(&mut request);
                    tokio::spawn(async move {
                        let mut io = TokioIo::new(upgraded.await.unwrap());
                        io.shutdown().await.unwrap();
                    });
                    let headers = [("connection", "upgrade"), ("upgrade", "test")];
                    (StatusCode::SWITCHING_PROTOCOLS, headers)
                }),
            )
            .fallback(|| async { StatusCode::FORBIDDEN });
        let limits = HttpConnectionLimits {
            max_connections: 1,
            header_timeout_secs: 1,
            // Of the lingering too, so what is measured is below twice of it.
            idle_timeout_secs: 3,
        };
        let (address, _stop, _server) = served(app, limits, Duration::ZERO).await;
        for (request, status, closes_after) in [
            (
                "POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 5\r\n\r\nsmall",
                "403",
                1,
            ),
            (
                "POST /read HTTP/1.1\r\nHost: a\r\nContent-Length: 5\r\n\r\n",
                "200",
                3,
            ),
            (
                "POST /upgrade HTTP/1.1\r\nHost: a\r\nConnection: upgrade\r\nUpgrade: test\r\n\
                 Content-Length: 5\r\n\r\n",
                "101",
                0,
            ),
        ] {
            let mut quiet = TcpStream::connect(address).await.unwrap();
            quiet.write_all(request.as_bytes()).await.unwrap();
            let began = Instant::now();
            let mut line = [0; "HTTP/1.1 200".len()];
            quiet.read_exact(&mut line).await.unwrap();
            assert!(line.ends_with(status.as_bytes()), "{line:?}");

            // There is one place, and `quiet` does not close its side.
            let mut next = TcpStream::connect(address).await.unwrap();
            let get = "GET / HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n";
            next.write_all(get.as_bytes()).await.unwrap();
            let mut answer = String::new();
            next.read_to_string(&mut answer).await.unwrap();
            assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
            let waited = began.elapsed().as_millis();
            assert!(
                waited < closes_after * 1000 + 1500,
                "{status} kept its place for {waited} ms"
            );
        }
    }

    /// A client that looks for the answer once it has sent everything, as Python's
    /// does, and `reqwest` when it is not scheduled in between.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_client_that_sends_everything_first_hears_why_it_was_refused() {
        const SENT: usize = 20 * 1024 * 1024;
        let refused = || async { (StatusCode::PAYLOAD_TOO_LARGE, "too large") };
        let app = Router::new()
            .route(
                "/read",
                axum::routing::post(|body: Bytes| async move { body.len().to_string() }),
            )
            .fallback(refused);
        let limits = HttpConnectionLimits {
            max_connections: 0,
            header_timeout_secs: 5,
            idle_timeout_secs: 5,
        };
        let (address, _stop, _server) = served(app, limits, Duration::ZERO).await;

        let sent = |path: &'static str, length: usize, close: &'static str| async move {
            let mut client = TcpStream::connect(address).await.unwrap();
            let head = format!(
                "POST {path} HTTP/1.1\r\nHost: a\r\nContent-Length: {length}\r\n{close}\r\n"
            );
            client.write_all(head.as_bytes()).await.unwrap();
            let body = vec![0; 64 * 1024];
            for _ in 0..length / body.len() {
                client.write_all(&body).await.expect("the server went away");
            }
            let mut answer = Vec::new();
            client.read_to_end(&mut answer).await.expect("an answer");
            String::from_utf8(answer).unwrap()
        };
        for close in ["", "Connection: close\r\n"] {
            let answer = sent("/", SENT, close).await;
            assert!(answer.starts_with("HTTP/1.1 413 "), "{answer}");
            assert!(answer.ends_with("too large"), "{answer}");
        }
        let began = Instant::now();
        let answer = sent("/read", 64 * 1024, "Connection: close\r\n").await;
        assert!(answer.ends_with("65536"), "{answer}");
        assert!(began.elapsed() < LINGERS_IN_SILENCE, "all of it was read");
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_fails_only_after_a_silence_longer_than_the_limit() {
        let (client, parts) = mpsc::channel(1);
        let mut body = body(parts);
        let upload = tokio::spawn(async move {
            for _ in 0..5 {
                tokio::time::sleep(IDLE - Duration::from_secs(1)).await;
                let part = http_body::Frame::data(Bytes::from_static(b"part"));
                client.send(Ok(part)).await.unwrap();
            }
            client
        });
        for _ in 0..5 {
            assert!(body.frame().await.unwrap().is_ok());
        }

        let _client = upload.await.unwrap();
        // A handler that does not ask waits for nobody.
        tokio::time::sleep(IDLE * 3).await;
        let asked = Instant::now();
        assert!(body.frame().await.unwrap().is_err());
        assert_eq!(asked.elapsed().as_secs(), IDLE.as_secs());
    }

    #[tokio::test(start_paused = true)]
    async fn a_write_fails_only_after_the_client_took_nothing_for_the_limit() {
        let (server, mut client) = tokio::io::duplex(4);
        let places = Arc::new(Semaphore::new(1));
        let (_stop, stopped) = watch::channel(false);
        let mut connection = connection(server, &places, false, &stopped);
        let slow = tokio::spawn(async move {
            let mut part = [0; 4];
            for _ in 0..5 {
                tokio::time::sleep(IDLE - Duration::from_secs(1)).await;
                client.read_exact(&mut part).await.unwrap();
            }
            client
        });
        connection.write_all(&[0; 24]).await.unwrap();

        let _client = slow.await.unwrap();
        let asked = Instant::now();
        let error = connection.write_all(&[0; 4]).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(asked.elapsed().as_secs(), IDLE.as_secs());

        assert_eq!(places.available_permits(), 0);
        drop(connection);
        assert_eq!(places.available_permits(), 1);
    }

    /// The client of a git request may take its answer as slowly as git allows,
    /// on a connection that carried another request before it.
    #[tokio::test]
    async fn an_answer_waits_for_its_client_as_long_as_its_request_says() {
        const SIZE: usize = 32 * 1024 * 1024;
        let app = Router::new()
            .route("/small", axum::routing::get(|| async { "small" }))
            .fallback(|| async { vec![0_u8; SIZE] });
        let limits = HttpConnectionLimits {
            max_connections: 0,
            header_timeout_secs: 0,
            idle_timeout_secs: 1,
        };
        let (address, _stop, _server) = served(app, limits, Duration::ZERO).await;

        let received = |path: &'static str| async move {
            let mut client = TcpStream::connect(address).await.unwrap();
            let requests = format!(
                "GET /small HTTP/1.1\r\nHost: a\r\n\r\n\
                 GET {path} HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n"
            );
            client.write_all(requests.as_bytes()).await.unwrap();
            tokio::time::sleep(Duration::from_secs(4)).await;
            let mut answer = Vec::new();
            // The one cut off may end in a reset.
            let _end = client.read_to_end(&mut answer).await;
            answer.len()
        };
        let (git, other) = tokio::join!(
            received("/git/alice/repo/git-upload-pack"),
            received("/api/v1/repos/alice/repo/raw")
        );
        assert!(git > SIZE, "git's answer broke off after {git} bytes");
        assert!(other < SIZE, "a client that kept still was waited for");
    }
}
