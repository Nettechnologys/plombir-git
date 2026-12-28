//! Places for the files clients upload: LFS objects, packages, the files of a release and
//! attachments.
//!
//! Each waits in a file of its own until all of it is there, up to gigabytes, and is
//! checked and stored then. Nothing said how many there may be at a time
//! (card_9303121925b7). So an upload needs a place before anything of it is kept, and
//! keeps that until its file is gone.
//!
//! `git lfs push` sends eight files at once, and on many servers all of CI is one
//! account. So an upload that finds no place waits for one before it is refused, reading
//! little more than [`READ_AHEAD_BYTES`]: enough to notice most clients that leave. Of one
//! that asks first whether to send (`Expect: 100-continue`) nothing is read. Those
//! that wait have nothing but a connection, whose number is bounded by
//! `[server].max_http_connections`.
//!
//! A refusal has a status that its client tries again after a while: git-lfs only heeds
//! `Retry-After` with a `429`, npm, Maven and Twine try a `503` again.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::OnceLock;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{FromRequest, Multipart, Request};
use axum::http::{header, HeaderMap, HeaderValue};
use axum::response::{IntoResponse as _, Response};
use axum::BoxError;
use http_body::{Frame, SizeHint};
use http_body_util::BodyExt as _;
use rg_core::git_sessions::{
    GitSessionLimiter, GitSessionPermit, GitSessionsSaturated, SessionSource,
};
use rg_git::protocol::pace::Pace;
use tokio::time::{Instant, Sleep};

use crate::error::AppError;
use crate::AppState;

/// An upload of this size needs no place, and one that waits is read up to it.
const READ_AHEAD_BYTES: usize = 64 * 1024;

/// How long an upload waits for a place. git-lfs gives a connection up on which nothing
/// has moved for 30 seconds.
const WAITS: Duration = Duration::from_secs(20);
const LOOK_AGAIN: Duration = Duration::from_millis(100);

/// When git-lfs comes again. It tries an object eight times.
const LFS_RETRY_AFTER_SECS: HeaderValue = HeaderValue::from_static("10");

/// The places for uploads of one kind.
pub struct UploadRoom {
    places: GitSessionLimiter,
    waits: Duration,
}

/// The places of a server for uploads over HTTP. Those over SSH have others.
pub struct UploadRooms {
    pub lfs: UploadRoom,
    /// Packages and the files of releases.
    pub packages: UploadRoom,
    pub attachments: UploadRoom,
}

impl UploadRooms {
    /// Those of the whole process. They do not go by its processors: an upload mostly
    /// waits for its client.
    pub fn global() -> &'static Self {
        static ROOMS: OnceLock<UploadRooms> = OnceLock::new();
        ROOMS.get_or_init(|| Self {
            lfs: UploadRoom::new(512, 128, WAITS),
            packages: UploadRoom::new(256, 128, WAITS),
            attachments: UploadRoom::new(64, 16, WAITS),
        })
    }
}

/// The place of an upload, if it needs one. Keep it until the file of the upload is gone.
#[must_use = "the place is given back as soon as this is dropped"]
pub(crate) struct UploadPlace {
    _taken: Option<GitSessionPermit>,
}

/// The request of a handler that takes a form, but not before it has a place for it:
/// [`UploadRoom::receive_form`] makes the [`Multipart`] of it.
pub struct UnreadForm(pub Request);

impl<S: Send + Sync> FromRequest<S> for UnreadForm {
    type Rejection = Infallible;

    async fn from_request(request: Request, _: &S) -> Result<Self, Infallible> {
        Ok(Self(request))
    }
}

/// Why an upload was not received. Nothing of it was kept.
#[derive(Debug)]
pub(crate) enum NotReceived {
    NoPlace(GitSessionsSaturated),
    /// The server is told to stop.
    Stopping,
    /// The client left, or sent something that is no body.
    BrokenOff(String),
}

impl NotReceived {
    /// The answer to a client that sent one of `what`.
    pub(crate) fn told(self, what: &str) -> AppError {
        match self {
            Self::BrokenOff(error) => {
                AppError::bad_request(format!("the {what} did not arrive: {error}"))
            }
            Self::Stopping => {
                AppError::Busy("the server is being restarted; try again shortly".to_string())
            }
            Self::NoPlace(GitSessionsSaturated::Server) => AppError::Busy(format!(
                "the server is receiving as many {what} as it can; try again shortly"
            )),
            Self::NoPlace(GitSessionsSaturated::Source) => AppError::Busy(format!(
                "you are already uploading as many {what} as one account may at a time; try \
                 again when one is done"
            )),
        }
    }

    /// The same for git-lfs, which waits as long as it is told only after a `429`.
    pub(crate) fn told_to_git_lfs(self) -> Response {
        match self.told("LFS objects") {
            AppError::Busy(said) => {
                let mut answer = AppError::TooManyRequests(said).into_response();
                let headers = answer.headers_mut();
                headers.insert(header::RETRY_AFTER, LFS_RETRY_AFTER_SECS);
                answer
            }
            other => other.into_response(),
        }
    }
}

/// Whom an upload is charged to: its account, or where it comes from.
pub(crate) fn source_of(account: Option<i64>, headers: &HeaderMap) -> Option<SessionSource> {
    SessionSource::of(account, crate::client_ip::from_headers(headers))
}

impl UploadRoom {
    /// Up to `all` uploads at a time, `of_one` of them from one account. One that finds no
    /// place `waits` for it.
    pub fn new(all: usize, of_one: usize, waits: Duration) -> Self {
        Self {
            places: GitSessionLimiter::new(all, of_one),
            waits,
        }
    }

    /// Find a place for the upload of `source` that has `body`, and answer the body to
    /// read. It fails when it does not arrive at the rate [`Pace`] asks for, and its error
    /// is one of [`crate::body_limit::is_idle_error`] then.
    pub(crate) async fn receive(
        &self,
        state: &AppState,
        source: Option<SessionSource>,
        headers: &HeaderMap,
        body: Body,
    ) -> Result<(Body, UploadPlace), NotReceived> {
        let is_small = |body: &Body| {
            let most = body.size_hint().upper();
            most.is_some_and(|most| most <= READ_AHEAD_BYTES as u64)
        };
        let mut arriving = Arriving::of(body);
        arriving.is_held_back = expects_continue(headers);
        let taken = if arriving.rest.as_ref().is_some_and(is_small) {
            None
        } else {
            match self.places.try_acquire(source) {
                Ok(place) => Some(place),
                Err(_) => self.wait(state, source, &mut arriving).await?,
            }
        };
        let body = arriving.paced(state.http_idle_timeout_secs);
        Ok((body, UploadPlace { _taken: taken }))
    }

    /// Wait for a place, which one that turns out to be small does not need.
    async fn wait(
        &self,
        state: &AppState,
        source: Option<SessionSource>,
        arriving: &mut Arriving,
    ) -> Result<Option<GitSessionPermit>, NotReceived> {
        let give_up = Instant::now() + self.waits;
        let mut look_again = tokio::time::interval(LOOK_AGAIN);
        loop {
            tokio::select! {
                biased;
                () = state.stopping.cancelled() => return Err(NotReceived::Stopping),
                _ = look_again.tick() => match self.places.try_acquire(source) {
                    Ok(place) => return Ok(Some(place)),
                    Err(saturated) if Instant::now() >= give_up => {
                        tracing::warn!(?source, ?saturated, "an upload was refused: no place for it");
                        return Err(NotReceived::NoPlace(saturated));
                    }
                    Err(_) => {}
                },
                read = arriving.read_ahead() => {
                    read.map_err(NotReceived::BrokenOff)?;
                    if arriving.rest.is_none() {
                        return Ok(None);
                    }
                }
            }
        }
    }

    /// [`Self::receive`] for an upload in a form.
    pub(crate) async fn receive_form(
        &self,
        state: &AppState,
        account: i64,
        what: &str,
        UnreadForm(request): UnreadForm,
    ) -> Result<(Multipart, UploadPlace), Response> {
        let source = source_of(Some(account), request.headers());
        let (parts, body) = request.into_parts();
        // What is no form is told so at once.
        let empty = Request::from_parts(parts.clone(), Body::empty());
        Multipart::from_request(empty, state)
            .await
            .map_err(axum::response::IntoResponse::into_response)?;
        let (body, place) = self
            .receive(state, source, &parts.headers, body)
            .await
            .map_err(|refused| refused.told(what).into_response())?;
        let form = Multipart::from_request(Request::from_parts(parts, body), state)
            .await
            .map_err(axum::response::IntoResponse::into_response)?;
        Ok((form, place))
    }
}

/// Whether the client sends the body only once it is asked for it, which the first look at
/// the body does.
fn expects_continue(headers: &HeaderMap) -> bool {
    let expected = headers.get(header::EXPECT);
    expected.is_some_and(|it| it.as_bytes().eq_ignore_ascii_case(b"100-continue"))
}

/// `body` as something that fails when it does not arrive at the rate of a [`Pace`].
pub(crate) fn paced(body: Body, idle_secs: u64) -> Body {
    Arriving::of(body).paced(idle_secs)
}

/// A body of which something may have been read already.
struct Arriving {
    ahead: VecDeque<Bytes>,
    ahead_bytes: usize,
    /// Whether nothing is read ahead, because the client would begin to send it all.
    is_held_back: bool,
    /// Nothing once all of it was read.
    rest: Option<Body>,
}

impl Arriving {
    fn of(body: Body) -> Self {
        Self {
            ahead: VecDeque::new(),
            ahead_bytes: 0,
            is_held_back: false,
            rest: Some(body),
        }
    }

    /// Read the next piece, unless more than [`READ_AHEAD_BYTES`] are here or the client
    /// waits to be asked: then this does not end.
    async fn read_ahead(&mut self) -> Result<(), String> {
        let Some(rest) = self
            .rest
            .as_mut()
            .filter(|_| !self.is_held_back && self.ahead_bytes <= READ_AHEAD_BYTES)
        else {
            return std::future::pending().await;
        };
        match rest.frame().await {
            None => self.rest = None,
            Some(Err(error)) => return Err(error.to_string()),
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data() {
                    self.ahead_bytes += data.len();
                    self.ahead.push_back(data);
                }
            }
        }
        Ok(())
    }

    fn paced(self, idle_secs: u64) -> Body {
        let pace = Pace::from_now(idle_secs);
        Body::new(PacedBody {
            late: Box::pin(tokio::time::sleep(pace.left())),
            pace,
            has_moved: false,
            arriving: self,
        })
    }
}

struct PacedBody {
    arriving: Arriving,
    pace: Pace,
    late: Pin<Box<Sleep>>,
    /// Whether something came since `late` was set.
    has_moved: bool,
}

impl HttpBody for PacedBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = &mut *self;
        if let Some(data) = this.arriving.ahead.pop_front() {
            this.arriving.ahead_bytes -= data.len();
            this.pace.arrived(data.len());
            this.has_moved = true;
            return Poll::Ready(Some(Ok(Frame::data(data))));
        }
        let Some(rest) = &mut this.arriving.rest else {
            return Poll::Ready(None);
        };
        if let Poll::Ready(frame) = Pin::new(rest).poll_frame(context) {
            this.has_moved = true;
            // An error is handed on without the wrapper `Body` put around it: see
            // `crate::nul`, whose body does the same.
            return Poll::Ready(match frame {
                Some(Ok(frame)) => {
                    this.pace.arrived(frame.data_ref().map_or(0, Bytes::len));
                    Some(Ok(frame))
                }
                Some(Err(error)) => Some(Err(error.into_inner())),
                None => {
                    this.arriving.rest = None;
                    None
                }
            });
        }
        if std::mem::take(&mut this.has_moved) {
            let until = Instant::now() + this.pace.left();
            this.late.as_mut().reset(until);
        }
        std::future::Future::poll(this.late.as_mut(), context).map(|()| {
            let late = "it arrives too slowly";
            let late = std::io::Error::new(std::io::ErrorKind::TimedOut, late);
            Some(Err(late.into()))
        })
    }

    fn is_end_stream(&self) -> bool {
        let rest = self.arriving.rest.as_ref();
        self.arriving.ahead.is_empty() && rest.is_none_or(HttpBody::is_end_stream)
    }

    fn size_hint(&self) -> SizeHint {
        let ahead = self.arriving.ahead_bytes as u64;
        let rest = self.arriving.rest.as_ref().map(HttpBody::size_hint);
        let rest = rest.unwrap_or_else(|| SizeHint::with_exact(0));
        let mut all = SizeHint::new();
        all.set_lower(rest.lower().saturating_add(ahead));
        if let Some(upper) = rest.upper().and_then(|upper| upper.checked_add(ahead)) {
            all.set_upper(upper);
        }
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt as _;

    fn sent_every(pause: Duration, piece: usize) -> Body {
        Body::from_stream(futures::stream::repeat(()).then(move |()| async move {
            tokio::time::sleep(pause).await;
            Ok::<_, std::io::Error>(Bytes::from(vec![0; piece]))
        }))
    }

    async fn read(body: Body, most: usize) -> Result<usize, bool> {
        let mut data = body.into_data_stream();
        let mut read = 0;
        while let Some(piece) = data.next().await {
            let piece = piece
                .map_err(|error| crate::body_limit::is_idle_error(error.into_inner().as_ref()))?;
            read += piece.len();
            if read >= most {
                break;
            }
        }
        Ok(read)
    }

    #[tokio::test(start_paused = true)]
    async fn an_upload_that_trickles_in_has_an_end() {
        let every = Duration::from_secs(20);
        let began = Instant::now();
        let slow = read(paced(sent_every(every, 1), 30), usize::MAX).await;
        assert_eq!(slow, Err(true), "it is told that it was slow");
        assert_eq!(began.elapsed().as_secs(), 60 + 30);

        let megabyte = 1024 * 1024;
        let steady = paced(sent_every(every, megabyte), 30);
        assert_eq!(read(steady, 100 * megabyte).await, Ok(100 * megabyte));
    }

    /// What was read while the upload waited is there, and still said to be.
    #[tokio::test]
    async fn what_was_read_ahead_is_not_lost() {
        let pieces = ["one ", "two ", "three"].map(|it| Ok::<_, std::io::Error>(it.into()));
        let pieces = pieces.map(|piece: Result<Bytes, _>| piece);
        let mut arriving = Arriving::of(Body::from_stream(futures::stream::iter(pieces)));
        arriving.read_ahead().await.unwrap();
        arriving.read_ahead().await.unwrap();
        let body = arriving.paced(30);
        assert_eq!(body.size_hint().lower(), 8);
        let all = body.collect().await.unwrap().to_bytes();
        assert_eq!(all, "one two three");

        let mut whole = Arriving::of(Body::from("all of it"));
        whole.read_ahead().await.unwrap();
        whole.read_ahead().await.unwrap();
        assert!(whole.rest.is_none());
        let body = whole.paced(30);
        assert_eq!(body.size_hint().exact(), Some(9));
        assert_eq!(body.collect().await.unwrap().to_bytes(), "all of it");
    }

    /// Eight at a time from each of a dozen jobs of CI, which are one account, and room for
    /// others beside them.
    #[test]
    fn one_account_may_upload_as_much_as_its_ci_does_at_once() {
        let rooms = UploadRooms::global();
        for (room, jobs) in [(&rooms.lfs, 12), (&rooms.packages, 12)] {
            let account = SessionSource::of(Some(1), None);
            let taken: Vec<_> = (0..jobs * 8)
                .map(|_| room.places.try_acquire(account))
                .collect();
            assert!(taken.iter().all(Result::is_ok));
            let other = SessionSource::of(Some(2), None);
            assert!(room.places.try_acquire(other).is_ok());
        }
    }
}
