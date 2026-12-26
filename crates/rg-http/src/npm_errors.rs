//! The words npm shows its user when the registry refuses (card_01faee5afcc5).
//!
//! npm prints the `error` of an answer as it is and expects a string there. The
//! API's own envelope has an object in that place, so every refusal — a taken
//! version, a wrong name, a missing permission — read `[object Object]`. On the
//! addresses of the npm protocol the envelope is therefore turned into
//! `{"error": "<message>", "code": "<code>"}`, whichever layer it came from.

use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, HeaderValue};
use axum::middleware::Next;
use axum::response::Response;

/// More than any envelope of this server.
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// Give npm the message of a refusal as the string it prints.
///
/// Not for a browser, which says so in `Sec-Fetch-Site`: the web interface
/// reads the packument too, and takes refusals apart like the rest of the API.
pub(crate) async fn explain_refusals_to_npm(request: Request, next: Next) -> Response {
    let for_npm = crate::registry_challenge::is_npm_registry_path(request.uri().path())
        && !request.headers().contains_key("sec-fetch-site");
    let response = next.run(request).await;
    let status = response.status();
    let is_json = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"));
    if !for_npm || !is_json || !(status.is_client_error() || status.is_server_error()) {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let body = match axum::body::to_bytes(body, MAX_ERROR_BODY_BYTES).await {
        Ok(body) => body,
        Err(error) => {
            tracing::warn!(%status, %error, "could not read the refusal sent to an npm client");
            parts.headers.remove(header::CONTENT_LENGTH);
            parts.headers.remove(header::CONTENT_TYPE);
            return Response::from_parts(parts, Body::empty());
        }
    };
    let Some(reworded) = as_npm_reads_it(&body) else {
        return Response::from_parts(parts, Body::from(body));
    };
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    Response::from_parts(parts, Body::from(reworded))
}

/// The API's envelope the way npm reads one; `None` for any other body.
fn as_npm_reads_it(body: &[u8]) -> Option<String> {
    let envelope: serde_json::Value = serde_json::from_slice(body).ok()?;
    let message = envelope.pointer("/error/message")?.as_str()?;
    let code = envelope.pointer("/error/code")?.as_str()?;
    Some(serde_json::json!({ "error": message, "code": code }).to_string())
}

#[cfg(test)]
mod tests {
    use super::as_npm_reads_it;

    #[test]
    fn only_the_envelope_is_reworded() {
        let envelope = br#"{"error":{"code":"CONFLICT","message":"taken"}}"#;
        let reworded: serde_json::Value =
            serde_json::from_str(&as_npm_reads_it(envelope).unwrap()).unwrap();
        assert_eq!(
            reworded,
            serde_json::json!({ "error": "taken", "code": "CONFLICT" })
        );
        for other in [&br#"{"error":"taken"}"#[..], b"[]", b"", b"not json"] {
            assert_eq!(as_npm_reads_it(other), None);
        }
    }
}
