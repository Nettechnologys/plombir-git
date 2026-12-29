//! Central secret masking for text published by an agent run
//! (card_048494b497e6).
//!
//! Mounted per-route by [`crate::route_table::RouteTable`] on every route in
//! [`MASKED_ROUTES`]. Because every MCP tool call is dispatched in-process back
//! through this same router with the caller's [`TokenGrant`], mounting here
//! covers both MCP tool calls and direct HTTP API calls with an agent run token
//! in one place.
//!
//! - Ordinary user sessions and non-run PATs (`agent_run_attempt_id == None`)
//!   return immediately with zero DB queries and zero body inspection.
//! - Agent run requests load both the bot profile's current model key and the
//!   job's sealed mask snapshot (`rg_core::agent::mask::secrets_for_attempt`)
//!   and mask all listed JSON string fields using the exact same `LogMask` as
//!   job logs before the handler runs — so text length limits are evaluated
//!   after masking.
//! - Failure is closed: if either secret source fails to decrypt or a started
//!   job has no snapshot, the write is refused before reaching the handler.

use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::agent_scope::TokenGrant;
use crate::error::AppError;
use crate::AppState;

/// Body ceiling for JSON text-writing endpoints masked here — matches Axum's
/// default 2 MiB `Json` extractor limit.
const MAX_MASKED_BODY_BYTES: usize = 2 * 1024 * 1024;

/// Every text-publishing route whose JSON string fields are masked for an
/// agent run token, and the fields masked on each one.
///
/// The integration guard test walks every mounted issue/PR write route and
/// every non-read MCP tool route against this table: adding a new text-writing
/// route without adding it here fails the build.
pub const MASKED_ROUTES: &[(&str, &str, &[&str])] = &[
    // Issues & issue comments
    (
        "POST",
        "/api/v1/repos/{owner}/{name}/issues",
        &["title", "body"],
    ),
    (
        "PATCH",
        "/api/v1/repos/{owner}/{name}/issues/{number}",
        &["title", "body"],
    ),
    (
        "POST",
        "/api/v1/repos/{owner}/{name}/issues/{number}/comments",
        &["body"],
    ),
    (
        "PATCH",
        "/api/v1/repos/{owner}/{name}/issues/comments/{comment_id}",
        &["body"],
    ),
    (
        "POST",
        "/api/v1/repos/{owner}/{name}/issues/{number}/agent-question",
        &["body"],
    ),
    (
        "POST",
        "/api/v1/repos/{owner}/{name}/issues/{number}/time",
        &["description"],
    ),
    // Pull requests, reviews, inline comments & thread replies
    (
        "POST",
        "/api/v1/repos/{owner}/{name}/pulls",
        &["title", "body"],
    ),
    (
        "PATCH",
        "/api/v1/repos/{owner}/{name}/pulls/{number}",
        &["title", "body"],
    ),
    (
        "POST",
        "/api/v1/repos/{owner}/{name}/pulls/{number}/reviews",
        &["body"],
    ),
    (
        "POST",
        "/api/v1/repos/{owner}/{name}/pulls/{number}/reviews/{id}/dismiss",
        &["message"],
    ),
    (
        "POST",
        "/api/v1/repos/{owner}/{name}/pulls/{number}/comments",
        &["path", "body", "suggestion"],
    ),
    (
        "PATCH",
        "/api/v1/repos/{owner}/{name}/pulls/{number}/comments/{id}",
        &["body"],
    ),
];

/// The JSON fields to mask for `(method, route)`, if this route publishes
/// agent-authored text.
pub fn masked_fields(method: &str, route: &str) -> Option<&'static [&'static str]> {
    MASKED_ROUTES
        .iter()
        .find(|&&(m, r, _)| m == method && r == route)
        .map(|&(_, _, fields)| fields)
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

/// Mask configured JSON string fields when the request is authenticated with
/// an agent run token (`TokenGrant::agent_run_attempt_id().is_some()`).
pub(crate) async fn mask_request(
    state: AppState,
    fields: &'static [&'static str],
    req: Request,
    next: Next,
) -> Response {
    let Some(attempt_id) = req
        .extensions()
        .get::<TokenGrant>()
        .and_then(TokenGrant::agent_run_attempt_id)
    else {
        return next.run(req).await;
    };

    let secrets = match rg_core::agent::mask::secrets_for_attempt(
        &state.db,
        &state.encryption_key,
        attempt_id,
    )
    .await
    {
        Ok(secrets) => secrets,
        Err(error) => return AppError::from(error).into_response(),
    };

    if !is_json(req.headers()) {
        // Every route in `MASKED_ROUTES` extracts `Json<T>`, so Axum refuses
        // non-JSON content types with 415 before any handler runs.
        return next.run(req).await;
    }

    let (mut parts, body) = req.into_parts();
    let bytes = match axum::body::to_bytes(body, MAX_MASKED_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(error) => {
            if crate::body_limit::is_length_limit_error(&error) {
                return StatusCode::PAYLOAD_TOO_LARGE.into_response();
            }
            if crate::body_limit::is_idle_error(&error) {
                return AppError::TooSlow("request body timed out".to_string()).into_response();
            }
            return AppError::bad_request("could not read request body").into_response();
        }
    };

    let rewritten = match serde_json::from_slice::<serde_json::Value>(&bytes) {
        Ok(serde_json::Value::Object(mut map)) => {
            if !secrets.is_empty() {
                let mask = rg_core::agent::mask::build_mask(&secrets);
                for &field in fields {
                    if let Some(serde_json::Value::String(text)) = map.get_mut(field) {
                        *text = mask.mask(text);
                    }
                }
            }
            match serde_json::to_vec(&serde_json::Value::Object(map)) {
                Ok(vec) => {
                    parts.headers.remove(header::CONTENT_LENGTH);
                    Body::from(vec)
                }
                Err(error) => {
                    return AppError::AgentMaskUnavailable(format!(
                        "re-serialize masked agent request body: {error}"
                    ))
                    .into_response();
                }
            }
        }
        // Invalid JSON or non-object JSON: hand the original bytes to Axum's
        // `Json<T>` extractor, which rejects them with 400 before the handler.
        _ => Body::from(bytes),
    };

    let req = Request::from_parts(parts, rewritten);
    next.run(req).await
}
