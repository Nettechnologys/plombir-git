//! Large bodies that are in memory whole, read within what all of one kind may take
//! together: file edits, manifests of container images and messages of agents, and
//! apart from those what runners report of their jobs.
//!
//! An edit is a JSON document that is in memory until the file in it is committed:
//! some 12 MB for a file of 5 MB, and edits of one repository wait for each other.
//! Nothing said how many there may be (card_2ef646d5da5c).
//!
//! The bound is a [`GitSessionLimiter`], as for clones and archives, with bytes for
//! its places. It is asked before the body is read, by whoever sends it, and once it
//! is read keeps no more than it takes. An account that finds no room is told to come
//! again; a runner waits for its turn first, for what it reports exists nowhere else.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::body::Body;
use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequest, Request};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::Json;
use http_body_util::BodyExt as _;
use rg_core::git_sessions::{
    GitSessionLimiter, GitSessionPermit, GitSessionsSaturated, SessionSource,
};
use serde::de::DeserializeOwned;
use tokio::time::Instant;

use super::repo_content::CONTENT_EDIT_JSON_MAX_BYTES;
use crate::error::AppError;

/// The bodies of accounts at a time. In memory one takes up to three times as much:
/// for an edit the body, the text out of it, and that of the file.
const ACCOUNTS_BYTES: usize = 128 * 1024 * 1024;

/// Those of one account: the rest is for everybody else.
const ACCOUNT_BYTES: usize = ACCOUNTS_BYTES / 4;

/// What runners report at a time: as much as may wait to be written into the logs of
/// jobs, past which a log is refused.
const RUNNERS_BYTES: usize = rg_core::ci::log_write_queue::PENDING_BYTE_CAPACITY;

/// How long a runner waits for room before it is told to come again. A step is
/// reported three times within seconds, and its log is lost with the last.
const RUNNER_WAITS: Duration = Duration::from_secs(30);
const LOOK_AGAIN: Duration = Duration::from_millis(200);

/// A body of this size is not counted, so that an ordinary source file can be saved
/// while others have all the room. `[server].max_http_connections` bounds these.
const UNCOUNTED_BYTES: usize = 64 * 1024;

/// How long a body may take to arrive: this, and a second more for each
/// [`BYTES_A_SECOND`]. Room is kept for all of it meanwhile, and a client that sends a
/// byte now and then would keep it for good.
const ARRIVES_WITHIN: Duration = Duration::from_secs(60);
/// A line of 1 Mbit/s: five minutes for the largest edit, and for a whole log as long as
/// its runner tries.
const BYTES_A_SECOND: usize = 128 * 1024;

// The largest there is finds room.
const _: () = assert!(CONTENT_EDIT_JSON_MAX_BYTES <= ACCOUNT_BYTES);
const _: () = assert!(crate::oci::MANIFEST_MAX_BYTES <= ACCOUNT_BYTES);
const _: () = assert!(super::mcp::MCP_REQUEST_MAX_BYTES <= ACCOUNT_BYTES);
const _: () = assert!(super::runners::JOB_LOG_MAX_BYTES <= RUNNERS_BYTES);

/// What the bodies of one kind may take together.
pub(crate) struct BodyRoom {
    bytes: GitSessionLimiter,
    /// How long one waits for its turn.
    waits: Duration,
}

/// The room of what accounts send.
fn of_accounts() -> &'static BodyRoom {
    static ROOM: OnceLock<BodyRoom> = OnceLock::new();
    ROOM.get_or_init(|| BodyRoom {
        bytes: GitSessionLimiter::new(ACCOUNTS_BYTES, ACCOUNT_BYTES),
        waits: Duration::ZERO,
    })
}

/// The room of what runners report: no account can take it from them.
fn of_runners() -> &'static BodyRoom {
    static ROOM: OnceLock<BodyRoom> = OnceLock::new();
    ROOM.get_or_init(|| BodyRoom {
        bytes: GitSessionLimiter::new(RUNNERS_BYTES, RUNNERS_BYTES),
        waits: RUNNER_WAITS,
    })
}

/// Why a body was not read.
pub(crate) enum NotRead<R> {
    NoRoom(GitSessionsSaturated),
    /// It did not arrive within the time for its size.
    TooSlow,
    Refused(R),
}

impl<R> NotRead<R> {
    /// The answer to a client that sent one of `what`, or the refusal of the body.
    pub(crate) fn told(self, what: &str) -> Result<AppError, R> {
        Ok(match self {
            Self::NoRoom(GitSessionsSaturated::Server) => AppError::Busy(format!(
                "the server is taking as many {what} as it can; try again shortly"
            )),
            Self::NoRoom(GitSessionsSaturated::Source) => AppError::Busy(format!(
                "you are already sending as many {what} as one account may at a time; \
                 try again when one is done"
            )),
            Self::TooSlow => AppError::TooSlow(format!("it took too long to send the {what}")),
            Self::Refused(rejection) => return Err(rejection),
        })
    }

    /// [`Self::told`] in the words of the API.
    pub(crate) fn answer(self, what: &str) -> Response
    where
        R: IntoResponse,
    {
        match self.told(what) {
            Ok(error) => error.into_response(),
            Err(rejection) => rejection.into_response(),
        }
    }
}

/// What is said in `request`, an edit by `actor_id`, and the room it takes: keep that
/// for as long as the text is in memory. An error is the answer to the client.
pub(crate) async fn read_edit<T: DeserializeOwned>(
    request: Request,
    actor_id: i64,
) -> Result<(T, Option<GitSessionPermit>), Response> {
    let read = read_as::<Json<T>>(request, Some(actor_id), CONTENT_EDIT_JSON_MAX_BYTES).await;
    read.map(|(Json(edit), room)| (edit, room))
        .map_err(edit_refusal)
}

fn edit_refusal(not_read: NotRead<JsonRejection>) -> Response {
    not_read.answer("large files")
}

/// The body of `request` as an `E`, on a route that takes at most `longest` bytes, and
/// the room it takes. Ask who is there first: nobody waits for a body to be refused.
pub(crate) async fn read_as<E: FromRequest<()>>(
    request: Request,
    actor_id: Option<i64>,
    longest: usize,
) -> Result<(E, Option<GitSessionPermit>), NotRead<E::Rejection>> {
    let source = actor_id.map(SessionSource::Account);
    read_within(of_accounts(), request, source, longest).await
}

/// [`read_as`] for what a runner reports of its job.
pub(crate) async fn read_report<E: FromRequest<()>>(
    request: Request,
) -> Result<(E, Option<GitSessionPermit>), Response> {
    let longest = super::runners::JOB_LOG_MAX_BYTES;
    read_within(of_runners(), request, None, longest)
        .await
        .map_err(|not_read| not_read.answer("large logs"))
}

async fn read_within<E: FromRequest<()>>(
    room: &BodyRoom,
    request: Request,
    source: Option<SessionSource>,
    longest: usize,
) -> Result<(E, Option<GitSessionPermit>), NotRead<E::Rejection>> {
    // One that does not say how long it is may be as long as the route allows. What
    // says it is longer is refused as it is read.
    let bytes = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|length| length.to_str().ok()?.parse().ok())
        .unwrap_or(longest)
        .min(longest);
    let mut taken = if bytes <= UNCOUNTED_BYTES {
        None
    } else {
        Some(
            room_for(room, source, bytes)
                .await
                .map_err(NotRead::NoRoom)?,
        )
    };
    let (request, arrived) = counted(request);
    let seconds = u64::try_from(bytes / BYTES_A_SECOND).unwrap_or(u64::MAX);
    let arrives_within = ARRIVES_WITHIN.saturating_add(Duration::from_secs(seconds));
    match tokio::time::timeout(arrives_within, E::from_request(request, &())).await {
        Ok(Ok(body)) => {
            let arrived = arrived.load(Ordering::Relaxed);
            if arrived <= UNCOUNTED_BYTES {
                taken = None;
            }
            if let Some(taken) = &mut taken {
                taken.shrink_to(arrived);
            }
            Ok((body, taken))
        }
        Ok(Err(rejection)) => Err(NotRead::Refused(rejection)),
        Err(_elapsed) => Err(NotRead::TooSlow),
    }
}

async fn room_for(
    room: &BodyRoom,
    source: Option<SessionSource>,
    bytes: usize,
) -> Result<GitSessionPermit, GitSessionsSaturated> {
    let give_up = Instant::now() + room.waits;
    loop {
        match room.bytes.try_acquire_many(source, bytes) {
            Ok(taken) => return Ok(taken),
            Err(_) if Instant::now() < give_up => tokio::time::sleep(LOOK_AGAIN).await,
            Err(saturated) => {
                tracing::warn!(
                    ?source,
                    bytes,
                    ?saturated,
                    "a body was refused: no room for it"
                );
                return Err(saturated);
            }
        }
    }
}

/// `request`, and how many bytes of its body have been read.
fn counted(request: Request) -> (Request, Arc<AtomicUsize>) {
    let arrived = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&arrived);
    let request = request.map(|body| {
        // An error is handed on without the wrapper `Body` put around it: see
        // `crate::nul`, whose body does the same.
        Body::new(
            body.map_err(axum::Error::into_inner)
                .map_frame(move |frame| {
                    let bytes = frame.data_ref().map_or(0, |data| data.len());
                    count.fetch_add(bytes, Ordering::Relaxed);
                    frame
                }),
        )
    });
    (request, arrived)
}

#[cfg(test)]
mod tests {
    use axum::body::Bytes;
    use axum::http::StatusCode;

    use super::*;

    const ROOM: usize = 4 * UNCOUNTED_BYTES;
    const LARGE: usize = ROOM - UNCOUNTED_BYTES;
    const BUSY: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

    fn small_room(waits: Duration) -> BodyRoom {
        BodyRoom {
            bytes: GitSessionLimiter::new(ROOM, ROOM),
            waits,
        }
    }

    fn request(length: Option<usize>, body: Body) -> Request {
        let mut request = Request::builder().header(header::CONTENT_TYPE, "application/json");
        if let Some(length) = length {
            request = request.header(header::CONTENT_LENGTH, length);
        }
        request.body(body).unwrap()
    }

    /// A JSON string that is `bytes` long with its quotes.
    fn text(bytes: usize) -> Body {
        Body::from(format!("\"{}\"", "a".repeat(bytes - 2)))
    }

    async fn read(
        room: &BodyRoom,
        length: Option<usize>,
        body: Body,
    ) -> Result<Option<GitSessionPermit>, StatusCode> {
        let source = Some(SessionSource::Account(7));
        read_within::<Json<String>>(room, request(length, body), source, ROOM)
            .await
            .map(|(_, taken)| taken)
            .map_err(|not_read| edit_refusal(not_read).status())
    }

    async fn status(room: &BodyRoom, length: Option<usize>, body: Body) -> StatusCode {
        read(room, length, body)
            .await
            .map_or_else(|status| status, |_| StatusCode::OK)
    }

    #[tokio::test]
    async fn a_large_edit_needs_room_and_a_small_one_does_not() {
        let room = small_room(Duration::ZERO);
        let held = read(&room, Some(LARGE), text(LARGE)).await.unwrap();
        assert!(held.is_some());

        assert_eq!(status(&room, Some(LARGE), text(LARGE)).await, BUSY);
        // Its length is not known, so it may be the longest there is.
        assert_eq!(status(&room, None, text(100)).await, BUSY);
        assert_eq!(status(&room, Some(100), text(100)).await, StatusCode::OK);

        drop(held);
        assert_eq!(
            status(&room, Some(LARGE), text(LARGE)).await,
            StatusCode::OK
        );
    }

    /// Room is kept for what has arrived, and not for what might have.
    #[tokio::test]
    async fn a_body_of_unknown_length_keeps_the_room_it_takes() {
        let room = small_room(Duration::ZERO);
        let small = read(&room, None, text(100)).await.unwrap();
        assert!(small.is_none());
        let some = read(&room, None, text(2 * UNCOUNTED_BYTES)).await.unwrap();
        assert!(some.is_some());
        let more = 2 * UNCOUNTED_BYTES;
        assert!(read(&room, Some(more), text(more)).await.is_ok());
        assert_eq!(status(&room, Some(more + 1), text(more + 1)).await, BUSY);
    }

    /// One that says it is longer than the route takes is no reason to come again.
    #[tokio::test]
    async fn one_that_is_too_long_is_not_told_that_there_is_no_room() {
        let room = small_room(Duration::ZERO);
        let answer = status(&room, Some(100 * ROOM), text(100)).await;
        assert_eq!(
            answer,
            StatusCode::OK,
            "the layer of the route refuses these"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_edit_that_does_not_arrive_gives_its_room_back() {
        let room = small_room(Duration::ZERO);
        let never = || Body::from_stream(futures::stream::pending::<std::io::Result<Bytes>>());
        let began = Instant::now();
        let answer = status(&room, Some(ROOM), never()).await;
        assert_eq!(answer, StatusCode::REQUEST_TIMEOUT);
        // Two seconds for 256 KiB.
        assert_eq!(began.elapsed().as_secs(), 62);

        // Nor does one that is not JSON keep it.
        let refused = status(&room, Some(ROOM), Body::from("no JSON")).await;
        assert_eq!(refused, StatusCode::BAD_REQUEST);
        assert_eq!(status(&room, Some(ROOM), text(ROOM)).await, StatusCode::OK);
    }

    #[tokio::test(start_paused = true)]
    async fn a_report_waits_for_its_turn_and_is_told_to_come_again_in_the_end() {
        let room = small_room(Duration::from_secs(30));
        let held = read(&room, Some(ROOM), text(ROOM)).await.unwrap();
        let leaves = async {
            tokio::time::sleep(Duration::from_secs(20)).await;
            drop(held);
        };
        let (taken, ()) = tokio::join!(read(&room, Some(ROOM), text(ROOM)), leaves);
        let _held = taken.unwrap();

        let began = Instant::now();
        assert_eq!(status(&room, Some(ROOM), text(ROOM)).await, BUSY);
        assert_eq!(began.elapsed().as_secs(), 30);
    }
}
