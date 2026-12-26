//! A NUL character is refused where a request is taken apart.
//!
//! PostgreSQL's `text` cannot hold `U+0000`: a value with one in it fails the
//! statement, and the caller read `500` for text MySQL and SQLite stored
//! (card_eccda2fd5010). No column of any backend has a use for it, so it is a
//! `400` on all three, decided here for every route of the table instead of
//! field by field.
//!
//! In JSON the character can only be spelled `\u0000`, so the body of a route
//! that takes JSON is watched as the handler's own extractor reads it: nothing
//! is buffered twice, a body limit still answers first, and so does a refused
//! credential. In an address it can only be spelled `%00`.

use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::Request;
use axum::http::{header, HeaderMap, Uri};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::MethodRouter;
use axum::BoxError;
use http_body::{Frame, SizeHint};

use crate::error::AppError;
use crate::AppState;

pub(crate) const REFUSAL: &str = "text must not contain a NUL character (U+0000)";

/// Reads JSON out of the raw body itself, to check a signature over it first.
const JSON_FROM_RAW_BYTES: &str = "/repos/{owner}/{name}/webhooks/external/ci";

/// Whether every string in this route's JSON body is text for a column.
///
/// A handler that takes the raw body stores a file, or takes one apart itself:
/// a release asset, an LFS object, an artifact, a package, an avatar. The type
/// a client gives a file says nothing about what the route does with it, so
/// these are left alone whatever it is; their names and what is read out of
/// them are checked where they are stored.
///
/// Three more that are not text:
/// * a file written through the contents API is bytes, and a file may hold a
///   NUL;
/// * the MCP endpoint sends each tool call through this same table again, and
///   the route it names decides;
/// * a runner reports what a job printed. Refusing that would lose the log, so
///   `rg_db` stores it with the character replaced.
fn body_is_text(prefix: &str, path: &str, takes_raw_body: bool) -> bool {
    prefix == "/api/v1"
        && (!takes_raw_body || path == JSON_FROM_RAW_BYTES)
        && path != "/mcp"
        && path != "/repos/{owner}/{name}/contents/{*path}"
        && !path.starts_with("/runners/{id}/jobs/")
}

/// Whether the last of a handler's extractors, the one that gets the body,
/// hands it over as it came. `T` is the tuple `Handler` is implemented for.
///
/// Read off the type's name, for want of a trait that tells. A spelling this
/// does not know counts as text, which `raw_bodies_are_recognised` would show.
fn takes_raw_body<T>() -> bool {
    let extractors = std::any::type_name::<T>()
        .trim_end_matches(')')
        .trim_end_matches(',');
    [
        "axum_core::body::Body",
        "axum_core::body::Body>",
        "bytes::bytes::Bytes",
        "axum::extract::multipart::Multipart",
    ]
    .iter()
    .any(|raw| extractors.ends_with(raw))
}

/// Refuse a NUL before `method_router`'s handler can act on it. The innermost
/// layer of the route, so the limits and credentials around it answer first.
///
/// `T` is the handler's tuple of extractors.
pub(crate) fn refuse<T>(
    prefix: &'static str,
    path: &'static str,
    method_router: MethodRouter<AppState>,
) -> MethodRouter<AppState> {
    let watch_body = body_is_text(prefix, path, takes_raw_body::<T>());
    method_router.layer(axum::middleware::from_fn(
        move |request: Request, next: Next| answer(watch_body, request, next),
    ))
}

async fn answer(watch_body: bool, request: Request, next: Next) -> Response {
    if address_has_a_nul(request.uri()) {
        return AppError::bad_request(REFUSAL).into_response();
    }
    if !watch_body || !is_json(request.headers()) {
        return next.run(request).await;
    }
    let found = Arc::new(AtomicBool::new(false));
    let request = request.map(|body| {
        Body::new(WatchedBody {
            body,
            escape: Escape::default(),
            found: Arc::clone(&found),
        })
    });
    let response = next.run(request).await;
    if found.load(Ordering::Relaxed) {
        // The body ended in an error, so no handler saw it whole; what came
        // back is an extractor's account of a broken upload.
        return AppError::bad_request(REFUSAL).into_response();
    }
    response
}

/// `%2500` is the text `%00`, and does not contain it.
fn address_has_a_nul(uri: &Uri) -> bool {
    uri.path().contains("%00") || uri.query().is_some_and(|query| query.contains("%00"))
}

fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|essence| {
            let essence = essence.trim().to_ascii_lowercase();
            essence == "application/json" || essence.ends_with("+json")
        })
}

/// How far into a `\u0000` the bytes read so far are.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Escape {
    #[default]
    None,
    Backslash,
    /// `\u` and this many zeros.
    Zeros(u8),
}

impl Escape {
    /// Read on, keeping the position for the next piece of the body.
    fn finds_a_nul(&mut self, bytes: &[u8]) -> bool {
        for &byte in bytes {
            *self = match (*self, byte) {
                (Self::Zeros(3), b'0') => return true,
                (Self::Zeros(zeros), b'0') => Self::Zeros(zeros + 1),
                (Self::Backslash, b'u') => Self::Zeros(0),
                // Whatever a backslash escapes — another one, too — is spent.
                (Self::Backslash, _) => Self::None,
                (_, b'\\') => Self::Backslash,
                _ => Self::None,
            };
        }
        false
    }
}

/// A request body that ends in an error at the first escaped NUL.
struct WatchedBody {
    body: Body,
    escape: Escape,
    found: Arc<AtomicBool>,
}

impl HttpBody for WatchedBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let frame = match std::task::ready!(Pin::new(&mut self.body).poll_frame(context)) {
            Some(Ok(frame)) => frame,
            // Handed on without the wrapper `Body` put around it: an extractor
            // looks for the length-limit error a fixed number of layers down,
            // and `Body::new` is about to add this one again.
            Some(Err(error)) => return Poll::Ready(Some(Err(error.into_inner()))),
            None => return Poll::Ready(None),
        };
        if frame
            .data_ref()
            .is_some_and(|data| self.escape.finds_a_nul(data))
        {
            self.found.store(true, Ordering::Relaxed);
            return Poll::Ready(Some(Err(REFUSAL.into())));
        }
        Poll::Ready(Some(Ok(frame)))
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

    fn finds(pieces: &[&str]) -> bool {
        let mut escape = Escape::default();
        pieces
            .iter()
            .any(|piece| escape.finds_a_nul(piece.as_bytes()))
    }

    #[test]
    fn an_escaped_nul_is_found_wherever_the_body_is_cut() {
        let body = r#"{"title":"a\u0000b"}"#;
        assert!(finds(&[body]));
        for cut in 0..body.len() {
            assert!(finds(&[&body[..cut], &body[cut..]]), "cut at {cut}");
        }
        // Two backslashes are one in the text; the third starts an escape.
        assert!(finds(&[r#""\\\u0000""#]));
        assert!(finds(&[r#""\u000\u0000""#]));
    }

    #[test]
    fn other_escapes_and_a_spelled_out_one_are_text() {
        for body in [
            r#""\\u0000""#,
            r#""\u0001""#,
            r#""\u000"#,
            r#""u0000 \n0000 \u0020 \u00e9""#,
        ] {
            assert!(!finds(&[body]), "{body}");
        }
    }

    #[test]
    fn a_doubly_encoded_percent_is_not_a_nul() {
        assert!(address_has_a_nul(&Uri::from_static("/search?q=a%00b")));
        assert!(address_has_a_nul(&Uri::from_static("/repos/a%00b/c")));
        assert!(!address_has_a_nul(&Uri::from_static("/search?q=a%2500b")));
    }

    #[test]
    fn a_body_that_is_not_text_is_left_alone() {
        assert!(body_is_text("/api/v1", "/users/login", false));
        assert!(!body_is_text("/api/v1", "/mcp", false));
        assert!(!body_is_text(
            "/api/v1",
            "/runners/{id}/jobs/{job_id}/steps/{number}",
            false
        ));
        assert!(!body_is_text("/v2", "/{*path}", false));
        assert!(!body_is_text("/api/v1", "/users/me/avatar", true));
        assert!(body_is_text("/api/v1", JSON_FROM_RAW_BYTES, true));
    }

    /// Asked of handlers the way the route table asks, so a new spelling of
    /// these names in axum or the compiler fails here.
    #[test]
    fn raw_bodies_are_recognised() {
        use axum::extract::{Multipart, Path};
        use axum::handler::Handler;
        use axum::Json;

        fn raw<H: Handler<T, AppState>, T: 'static>(_: H) -> bool {
            takes_raw_body::<T>()
        }

        assert!(raw(|_: Body| async {}));
        assert!(raw(|_: Path<String>, _: Body| async {}));
        assert!(raw(|_: Path<String>, _: Bytes| async {}));
        assert!(raw(|_: HeaderMap, _: Multipart| async {}));
        assert!(raw(|_: HeaderMap, _: Request| async {}));
        assert!(raw(crate::api::releases::upload_asset));
        assert!(raw(crate::api::lfs::upload_object));
        assert!(raw(crate::api::account::upload_avatar));

        assert!(!raw(|| async {}));
        assert!(!raw(|_: Path<String>| async {}));
        assert!(!raw(|_: Path<String>, _: Json<Vec<String>>| async {}));
        assert!(!raw(|_: Option<Json<Vec<String>>>| async {}));
        assert!(!raw(crate::api::issues::create_issue));
    }

    /// An oversized body is still a 413: the extractor finds the limit's error
    /// under the watcher's.
    #[tokio::test]
    async fn the_body_limit_is_still_named() {
        use axum::extract::FromRequest;

        let limited = http_body_util::Limited::new(Body::from("0123456789"), 4);
        let body = Body::new(WatchedBody {
            body: Body::new(limited),
            escape: Escape::default(),
            found: Arc::default(),
        });
        let refusal = Bytes::from_request(Request::new(body), &())
            .await
            .expect_err("ten bytes do not fit in four");
        assert_eq!(
            refusal.into_response().status(),
            axum::http::StatusCode::PAYLOAD_TOO_LARGE
        );
    }
}
