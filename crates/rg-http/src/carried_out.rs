//! A request that changes something is carried out to its end, whether or not
//! its client stays to hear the answer.
//!
//! hyper drops the future of a request when its connection goes away, at
//! whichever `.await` it is parked on. For a handler that writes and then has
//! more to do — tell the people a comment mentions, start the bot it calls,
//! deliver a webhook, write the row of the audit log — that left the first half
//! standing without the second, and nothing would redo it: the comment is
//! there, so nobody sends it again (card_1087254d08d2). Nearly every route that
//! changes something has a second half, if only the audit row, so this is a
//! property of the route table and not of the handlers that thought of it.
//!
//! The request runs as a task of its own on the delivery tracker, which a
//! graceful stop waits for, and the connection only waits for the answer. What
//! the client did not finish *sending* is still cut short by its leaving: the
//! body then ends in an error, never in what looks like its end.
//!
//! [`crate::AppState::tracked_ref_operation`] remains for an operation that is
//! started some other way — by a scheduler, by git over HTTP — and for a part of
//! a request that must go on after the rest of it was refused. [`to_its_end`] is
//! for the one thing any request may owe, a refusal in the audit log.
//!
//! A line of the audit log that is written outside all of these stops a build
//! with debug assertions: see [`rg_core::task_tracker::while_the_client_stays`].

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::Request;
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use axum::BoxError;
use http_body::{Frame, SizeHint};
use rg_core::task_tracker::TaskTracker;
use tokio::sync::oneshot;

use crate::error::AppError;

/// The one `GET` that writes: a provider sends the browser back to it, and the
/// account, the link to it and the session come into being there.
const SIGN_IN_CALLBACK: &str = "/api/v1/auth/sso/{slug}/callback";

/// Whether a request of `method` to the route `path` may change something.
///
/// A runner asking for work is a `GET` as well, and is left out on purpose: a
/// job must not be handed to a runner that is no longer there.
pub(crate) fn applies_to(method: &str, path: &str) -> bool {
    matches!(method, "POST" | "PUT" | "PATCH" | "DELETE") || path == SIGN_IN_CALLBACK
}

/// Answer `request` from a task of its own.
pub(crate) async fn carry_out(tracker: TaskTracker, request: Request, next: Next) -> Response {
    // Held for as long as somebody waits here, which is what the body asks.
    let (client, gone) = oneshot::channel::<()>();
    let request = request.map(|body| {
        Body::new(SentBody {
            body,
            client: Some(gone),
        })
    });
    let answer = crate::spawn_in_request_context(&tracker, next.run(request)).await;
    drop(client);
    match answer {
        Ok(response) => response,
        // The panic of a handler is answered where every other one is.
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(error) => {
            AppError::from(anyhow::Error::new(error).context("the request was cut short"))
                .into_response()
        }
    }
}

/// Do `work` to its end, also where the caller may be dropped with its client.
pub(crate) async fn to_its_end(work: impl Future<Output = ()> + Send + 'static) {
    let Some(tracker) = rg_core::task_tracker::may_be_dropped() else {
        return work.await;
    };
    match crate::spawn_in_request_context(&tracker, work).await {
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        // Cut short with the whole runtime, or done.
        Err(_) | Ok(()) => {}
    }
}

/// A request body that ends in an error once its client is gone.
struct SentBody {
    body: Body,
    /// Resolves when the client is gone; `None` from then on.
    client: Option<oneshot::Receiver<()>>,
}

impl HttpBody for SentBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let gone = match &mut self.client {
            Some(client) => Pin::new(client).poll(context).is_ready(),
            None => true,
        };
        if gone {
            self.client = None;
            return Poll::Ready(Some(Err(
                "the client went away before it had sent its request".into(),
            )));
        }
        // An error is handed on without the wrapper `Body` put around it: see
        // `crate::nul`, whose body does the same.
        Pin::new(&mut self.body)
            .poll_frame(context)
            .map_err(axum::Error::into_inner)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::post;
    use axum::Router;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt as _;

    /// `POST /` reads its body, says so, waits for `finish` and notes what it
    /// read; the error it met stands for a body that did not arrive.
    struct Stand {
        router: Router,
        tracker: TaskTracker,
        read: Option<oneshot::Receiver<()>>,
        finish: oneshot::Sender<()>,
        noted: Arc<Mutex<Option<Result<Bytes, String>>>>,
    }

    fn stand() -> Stand {
        let tracker = TaskTracker::new();
        let (has_read, read) = oneshot::channel();
        let (finish, finished) = oneshot::channel::<()>();
        let noted = Arc::new(Mutex::new(None));
        let note = Arc::clone(&noted);
        let steps = Arc::new(Mutex::new(Some((has_read, finished))));
        let handler = move |request: Request| async move {
            let (has_read, finished) = steps.lock().unwrap().take().expect("one request");
            let body = axum::body::to_bytes(request.into_body(), 1024)
                .await
                .map_err(|error| error.to_string());
            has_read.send(()).ok();
            finished.await.ok();
            *note.lock().unwrap() = Some(body);
        };
        let of_requests = tracker.clone();
        let router = Router::new().route(
            "/",
            post(handler).layer(axum::middleware::from_fn(
                move |request: Request, next: Next| carry_out(of_requests.clone(), request, next),
            )),
        );
        Stand {
            router,
            tracker,
            read: Some(read),
            finish,
            noted,
        }
    }

    impl Stand {
        /// Send `body`, hang up when `cut` resolves, let the handler finish and
        /// return what it noted.
        async fn cut_at(
            self,
            body: Body,
            cut: impl std::future::Future<Output = ()>,
        ) -> Option<Result<Bytes, String>> {
            let request = Request::post("/").body(body).unwrap();
            {
                let response = self.router.oneshot(request);
                tokio::pin!(response, cut);
                tokio::select! {
                    answer = &mut response => panic!("answered {}", answer.unwrap().status()),
                    () = &mut cut => {}
                }
            }
            self.finish.send(()).ok();
            self.tracker.close();
            self.tracker.wait().await;
            let noted = self.noted.lock().unwrap().take();
            noted
        }
    }

    #[tokio::test]
    async fn a_handler_ends_what_it_started_without_its_client() {
        let mut stand = stand();
        let read = stand.read.take().unwrap();
        let noted = stand
            .cut_at(Body::from("all of it"), async { read.await.unwrap() })
            .await;
        assert_eq!(noted, Some(Ok(Bytes::from_static(b"all of it"))));
    }

    #[tokio::test]
    async fn a_body_its_client_did_not_finish_does_not_look_finished() {
        let sent = Arc::new(tokio::sync::Notify::new());
        let sending = Arc::clone(&sent);
        // A piece, and then nothing for as long as anybody asks.
        let body = Body::from_stream(futures::stream::unfold(0, move |piece| {
            let sending = Arc::clone(&sending);
            async move {
                if piece > 0 {
                    sending.notify_one();
                    std::future::pending::<()>().await;
                }
                Some((
                    Ok::<_, std::io::Error>(Bytes::from_static(b"half")),
                    piece + 1,
                ))
            }
        }));
        let noted = stand()
            .cut_at(body, async move { sent.notified().await })
            .await;
        let error = noted.expect("the handler ends").unwrap_err();
        assert!(error.contains("went away"), "{error}");
    }

    #[test]
    fn a_runner_that_left_is_not_given_a_job() {
        assert!(!applies_to("GET", "/api/v1/runners/{id}/jobs/poll"));
        assert!(!applies_to("GET", "/api/v1/repos/{owner}/{name}"));
        assert!(applies_to("GET", SIGN_IN_CALLBACK));
        for method in ["POST", "PUT", "PATCH", "DELETE"] {
            assert!(applies_to(method, "/api/v1/anything"), "{method}");
        }
    }
}
