//! The body of a file edit, read within what all of them may take together.
//!
//! An edit is a JSON document that is in memory whole, as the file in it is until
//! it is committed: some 12 MB for a file of 5 MB, and edits of one repository wait
//! for each other. Nothing said how many there may be (card_2ef646d5da5c).
//!
//! The bound is a [`GitSessionLimiter`], as for clones and archives, with bytes for
//! its places. It is asked before the body is read, by the account that edits, and
//! there is no queue: who finds no room is told to come again.

use std::sync::OnceLock;
use std::time::Duration;

use axum::extract::{FromRequest, Request};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::Json;
use rg_core::git_sessions::{
    GitSessionLimiter, GitSessionPermit, GitSessionsSaturated, SessionSource,
};
use serde::de::DeserializeOwned;

use super::repo_content::CONTENT_EDIT_JSON_MAX_BYTES;
use crate::error::AppError;

/// The bodies of all edits at a time. In memory an edit takes up to three times as
/// much: the body, the text out of it, and that of the file.
const ALL_BYTES: usize = 128 * 1024 * 1024;

/// Those of one account: the other half is for everybody else.
const ACCOUNT_BYTES: usize = ALL_BYTES / 2;

/// A body of this size is not counted, so that an ordinary source file can be saved
/// while others have all the room. `[server].max_http_connections` bounds these.
const UNCOUNTED_BYTES: usize = 64 * 1024;

/// How long a body may take to arrive. Room is kept for all of it, and a client that
/// sends a byte now and then would keep it for good.
const ARRIVES_WITHIN: Duration = Duration::from_secs(5 * 60);

// The largest edit there is finds room, two of them for one account.
const _: () = assert!(CONTENT_EDIT_JSON_MAX_BYTES * 2 <= ACCOUNT_BYTES);

fn room() -> &'static GitSessionLimiter {
    static ROOM: OnceLock<GitSessionLimiter> = OnceLock::new();
    ROOM.get_or_init(|| GitSessionLimiter::new(ALL_BYTES, ACCOUNT_BYTES))
}

/// What is said in `request`, an edit by `actor_id`, and the room it takes: keep that
/// for as long as the text is in memory. An error is the answer to the client.
pub(crate) async fn read<T: DeserializeOwned>(
    request: Request,
    actor_id: i64,
) -> Result<(T, Option<GitSessionPermit>), Response> {
    read_within(room(), ARRIVES_WITHIN, request, actor_id).await
}

async fn read_within<T: DeserializeOwned>(
    room: &GitSessionLimiter,
    arrives_within: Duration,
    request: Request,
    actor_id: i64,
) -> Result<(T, Option<GitSessionPermit>), Response> {
    // One that does not say how long it is may be as long as the route allows.
    let bytes = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|length| length.to_str().ok()?.parse().ok())
        .unwrap_or(CONTENT_EDIT_JSON_MAX_BYTES);
    let taken = if bytes <= UNCOUNTED_BYTES {
        None
    } else {
        let taken = room
            .try_acquire_many(Some(SessionSource::Account(actor_id)), bytes)
            .map_err(|saturated| {
                tracing::warn!(
                    actor_id,
                    bytes,
                    ?saturated,
                    "file edit refused: no room for it"
                );
                AppError::Busy(refusal(saturated).to_string()).into_response()
            })?;
        Some(taken)
    };
    match tokio::time::timeout(arrives_within, Json::<T>::from_request(request, &())).await {
        Ok(Ok(Json(edit))) => Ok((edit, taken)),
        Ok(Err(rejection)) => Err(rejection.into_response()),
        Err(_elapsed) => Err(AppError::bad_request(
            "the file took too long to arrive; send it with git instead",
        )
        .into_response()),
    }
}

fn refusal(saturated: GitSessionsSaturated) -> &'static str {
    match saturated {
        GitSessionsSaturated::Server => {
            "the server is saving as many large files as it can; try again shortly"
        }
        GitSessionsSaturated::Source => {
            "you are already saving as many large files as one account may at a time; \
             try again when one is saved"
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::body::{Body, Bytes};
    use axum::http::StatusCode;

    use super::*;

    const ROOM: usize = 4 * UNCOUNTED_BYTES;

    fn small_room() -> GitSessionLimiter {
        GitSessionLimiter::new(ROOM, ROOM)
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

    async fn status(room: &GitSessionLimiter, length: Option<usize>, body: Body) -> StatusCode {
        match read_within::<String>(room, ARRIVES_WITHIN, request(length, body), 7).await {
            Ok(_) => StatusCode::OK,
            Err(answer) => answer.status(),
        }
    }

    #[tokio::test]
    async fn a_large_edit_needs_room_and_a_small_one_does_not() {
        let room = small_room();
        let large = ROOM - UNCOUNTED_BYTES;
        let (_, held) =
            read_within::<String>(&room, ARRIVES_WITHIN, request(Some(large), text(large)), 7)
                .await
                .unwrap();
        assert!(held.is_some());

        let busy = StatusCode::SERVICE_UNAVAILABLE;
        assert_eq!(status(&room, Some(large), text(large)).await, busy);
        // Its length is not known, so it may be the longest there is.
        assert_eq!(status(&room, None, text(100)).await, busy);
        assert_eq!(status(&room, Some(100), text(100)).await, StatusCode::OK);

        drop(held);
        assert_eq!(
            status(&room, Some(large), text(large)).await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn an_edit_that_does_not_arrive_gives_its_room_back() {
        let room = small_room();
        let never = Body::from_stream(futures::stream::pending::<std::io::Result<Bytes>>());
        let answer = read_within::<String>(
            &room,
            Duration::from_millis(20),
            request(Some(ROOM), never),
            7,
        )
        .await
        .unwrap_err();
        assert_eq!(answer.status(), StatusCode::BAD_REQUEST);

        // Nor does one that is not JSON keep it.
        let refused = status(&room, Some(ROOM), Body::from("no JSON")).await;
        assert_eq!(refused, StatusCode::BAD_REQUEST);
        assert_eq!(status(&room, Some(ROOM), text(ROOM)).await, StatusCode::OK);
    }
}
