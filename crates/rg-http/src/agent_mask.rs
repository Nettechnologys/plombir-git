//! Central secret masking for text published by an agent run
//! (card_048494b497e6).
//!
//! Every text-publishing route is declared in [`MASKED_ROUTES`] with an
//! explicit [`FieldRule`] per field:
//!
//! - Standard 2 MiB JSON endpoints (`MaskExecution::RouteMiddleware`) are
//!   wrapped automatically by [`crate::route_table::RouteTable`] via
//!   [`mask_request`].
//! - File edit routes (`MaskExecution::HandlerBodyRoom`, `contents/{*path}`)
//!   keep their own `CONTENT_EDIT_JSON_MAX_BYTES` body limit and
//!   `body_room::read_edit` memory accounting and invoke
//!   [`apply_file_edit_mask`] right after reading the request, before any
//!   commit-message validation or Git write.
//!
//! Because every MCP tool call is dispatched in-process back through this same
//! router with the caller's [`TokenGrant`], both MCP tool calls and direct HTTP
//! API calls with an agent run token share this single masking implementation.
//!
//! - Ordinary user sessions and non-run PATs (`agent_run_attempt_id == None`)
//!   return immediately with zero DB queries and zero body inspection.
//! - Agent run requests load both the bot profile's current model key and the
//!   job's sealed mask snapshot (`rg_core::agent::mask::secrets_for_attempt`)
//!   and apply the exact same `LogMask` used for job logs before validation, so
//!   length limits are evaluated after masking.
//! - Failure is closed: if either secret source fails to decrypt or a started
//!   job has no snapshot, the write is refused before reaching the handler.

use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::Value;

use crate::agent_scope::TokenGrant;
use crate::error::AppError;
use crate::AppState;

/// Body ceiling for JSON text-writing endpoints masked in route middleware —
/// matches Axum's default 2 MiB `Json` extractor limit.
const MAX_MASKED_BODY_BYTES: usize = 2 * 1024 * 1024;

/// How one field of a masked route is treated when an agent run token calls it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldRule {
    /// Replace secrets with `***` before length checks and persistence.
    Mask,
    /// Refuse the request with `400 Bad Request` (without echoing the value)
    /// when masking would change the field — used for identifiers such as file
    /// paths, branch names, and inline review anchor paths where substituting
    /// `***` would silently target the wrong name.
    RejectIfMatched,
    /// Leave an inline review suggestion untouched when masking makes no
    /// change; when masking changes it, demote it into a masked quoted remark
    /// inside `body` via [`rg_core::review::service::quote_suggestion`] and
    /// clear `suggestion` so an Apply action cannot write `***` into code.
    QuoteSuggestionIfMatched,
    /// Intentionally left untouched (source file content in `write_file`).
    KeepContentUntouched,
}

/// Where a route's masking rules execute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaskExecution {
    /// Mounted automatically on the route by `RouteTable` via [`mask_request`].
    RouteMiddleware,
    /// Invoked inside the handler via [`apply_file_edit_mask`] right after
    /// `body_room::read_edit` (preserving its raised body limit and memory
    /// accounting) or after extracting `DeleteFileQuery`.
    HandlerBodyRoom,
}

/// Declarative masking contract for one route.
#[derive(Clone, Copy, Debug)]
pub struct MaskedRouteSpec {
    pub method: &'static str,
    pub path: &'static str,
    pub execution: MaskExecution,
    pub fields: &'static [(&'static str, FieldRule)],
}

/// Every text-publishing route whose fields are governed for an agent run
/// token, and the per-field rule for each one.
///
/// The integration guard test checks both route coverage (all mounted issue/PR
/// write routes and all non-read MCP tool routes) and struct field coverage
/// (every `String` field of each route's request struct must be governed here
/// or explicitly signed off as non-text).
pub const MASKED_ROUTES: &[MaskedRouteSpec] = &[
    // Issues, comments, questions & time entries
    MaskedRouteSpec {
        method: "POST",
        path: "/api/v1/repos/{owner}/{name}/issues",
        execution: MaskExecution::RouteMiddleware,
        fields: &[("title", FieldRule::Mask), ("body", FieldRule::Mask)],
    },
    MaskedRouteSpec {
        method: "PATCH",
        path: "/api/v1/repos/{owner}/{name}/issues/{number}",
        execution: MaskExecution::RouteMiddleware,
        fields: &[("title", FieldRule::Mask), ("body", FieldRule::Mask)],
    },
    MaskedRouteSpec {
        method: "POST",
        path: "/api/v1/repos/{owner}/{name}/issues/{number}/comments",
        execution: MaskExecution::RouteMiddleware,
        fields: &[("body", FieldRule::Mask)],
    },
    MaskedRouteSpec {
        method: "PATCH",
        path: "/api/v1/repos/{owner}/{name}/issues/comments/{comment_id}",
        execution: MaskExecution::RouteMiddleware,
        fields: &[("body", FieldRule::Mask)],
    },
    MaskedRouteSpec {
        method: "POST",
        path: "/api/v1/repos/{owner}/{name}/issues/{number}/agent-question",
        execution: MaskExecution::RouteMiddleware,
        fields: &[("body", FieldRule::Mask)],
    },
    MaskedRouteSpec {
        method: "POST",
        path: "/api/v1/repos/{owner}/{name}/issues/{number}/time",
        execution: MaskExecution::RouteMiddleware,
        fields: &[("description", FieldRule::Mask)],
    },
    // Pull requests, reviews, inline comments & thread replies
    MaskedRouteSpec {
        method: "POST",
        path: "/api/v1/repos/{owner}/{name}/pulls",
        execution: MaskExecution::RouteMiddleware,
        fields: &[("title", FieldRule::Mask), ("body", FieldRule::Mask)],
    },
    MaskedRouteSpec {
        method: "PATCH",
        path: "/api/v1/repos/{owner}/{name}/pulls/{number}",
        execution: MaskExecution::RouteMiddleware,
        fields: &[("title", FieldRule::Mask), ("body", FieldRule::Mask)],
    },
    MaskedRouteSpec {
        method: "POST",
        path: "/api/v1/repos/{owner}/{name}/pulls/{number}/reviews",
        execution: MaskExecution::RouteMiddleware,
        fields: &[("body", FieldRule::Mask)],
    },
    MaskedRouteSpec {
        method: "POST",
        path: "/api/v1/repos/{owner}/{name}/pulls/{number}/reviews/{id}/dismiss",
        execution: MaskExecution::RouteMiddleware,
        fields: &[("message", FieldRule::Mask)],
    },
    MaskedRouteSpec {
        method: "POST",
        path: "/api/v1/repos/{owner}/{name}/pulls/{number}/comments",
        execution: MaskExecution::RouteMiddleware,
        fields: &[
            ("path", FieldRule::RejectIfMatched),
            ("body", FieldRule::Mask),
            ("suggestion", FieldRule::QuoteSuggestionIfMatched),
        ],
    },
    MaskedRouteSpec {
        method: "PATCH",
        path: "/api/v1/repos/{owner}/{name}/pulls/{number}/comments/{id}",
        execution: MaskExecution::RouteMiddleware,
        fields: &[("body", FieldRule::Mask)],
    },
    // Repository file writes (`write_file` MCP tool & contents API):
    // content stays untouched, commit message is masked before validation,
    // and secrets in file path or branch name are refused without substitution.
    MaskedRouteSpec {
        method: "POST",
        path: "/api/v1/repos/{owner}/{name}/contents/{*path}",
        execution: MaskExecution::HandlerBodyRoom,
        fields: &[
            ("message", FieldRule::Mask),
            ("path", FieldRule::RejectIfMatched),
            ("branch", FieldRule::RejectIfMatched),
            ("content", FieldRule::KeepContentUntouched),
        ],
    },
    MaskedRouteSpec {
        method: "DELETE",
        path: "/api/v1/repos/{owner}/{name}/contents/{*path}",
        execution: MaskExecution::HandlerBodyRoom,
        fields: &[
            ("message", FieldRule::Mask),
            ("path", FieldRule::RejectIfMatched),
            ("branch", FieldRule::RejectIfMatched),
        ],
    },
];

/// Full declarative masking spec for `(method, route)`, if governed here.
pub fn route_spec(method: &str, route: &str) -> Option<&'static MaskedRouteSpec> {
    MASKED_ROUTES
        .iter()
        .find(|spec| spec.method == method && spec.path == route)
}

/// The field rules to mount in route middleware for `(method, route)`.
///
/// Returns `None` for `HandlerBodyRoom` routes, which invoke
/// [`apply_file_edit_mask`] inside their handler after `body_room::read_edit`.
pub(crate) fn middleware_fields(
    method: &str,
    route: &str,
) -> Option<&'static [(&'static str, FieldRule)]> {
    route_spec(method, route)
        .filter(|spec| spec.execution == MaskExecution::RouteMiddleware)
        .map(|spec| spec.fields)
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

/// Apply the file-edit masking contract for `POST`/`DELETE .../contents/{*path}`:
///
/// - Ordinary sessions and non-run PATs return `Ok(())` immediately with zero
///   DB queries.
/// - Secrets in `path` or `branch` reject the request with `400 Bad Request`
///   without echoing the value.
/// - `message` is masked in place before any length/content validation.
/// - File `content` is never touched.
pub(crate) async fn apply_file_edit_mask(
    state: &AppState,
    grant: Option<&TokenGrant>,
    path: &str,
    branch: Option<&str>,
    message: &mut String,
) -> Result<(), Response> {
    let Some(attempt_id) = grant.and_then(TokenGrant::agent_run_attempt_id) else {
        return Ok(());
    };
    let secrets =
        rg_core::agent::mask::secrets_for_attempt(&state.db, &state.encryption_key, attempt_id)
            .await
            .map_err(|error| AppError::from(error).into_response())?;
    if secrets.is_empty() {
        return Ok(());
    }
    let mask = rg_core::agent::mask::build_mask(&secrets);
    if mask.mask(path) != path {
        return Err(
            AppError::bad_request("file path contains a secret value and was refused")
                .into_response(),
        );
    }
    if let Some(branch) = branch {
        if mask.mask(branch) != branch {
            return Err(AppError::bad_request(
                "branch name contains a secret value and was refused",
            )
            .into_response());
        }
    }
    *message = mask.mask(message);
    Ok(())
}

/// Mask configured JSON string fields when the request is authenticated with
/// an agent run token (`TokenGrant::agent_run_attempt_id().is_some()`).
pub(crate) async fn mask_request(
    state: AppState,
    fields: &'static [(&'static str, FieldRule)],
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
        // Every `RouteMiddleware` route extracts `Json<T>`, so Axum refuses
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

    let rewritten = match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(mut map)) => {
            if !secrets.is_empty() {
                let mask = rg_core::agent::mask::build_mask(&secrets);

                // 1. Refuse identifier fields (`path`, etc.) if masking would
                //    alter them, without echoing the rejected value.
                for &(field, rule) in fields {
                    if rule != FieldRule::RejectIfMatched {
                        continue;
                    }
                    if let Some(Value::String(text)) = map.get(field) {
                        if mask.mask(text) != *text {
                            return AppError::bad_request(format!(
                                "{field} contains a secret value and was refused"
                            ))
                            .into_response();
                        }
                    }
                }

                // 2. Mask free-text fields in place.
                for &(field, rule) in fields {
                    if rule != FieldRule::Mask {
                        continue;
                    }
                    if let Some(Value::String(text)) = map.get_mut(field) {
                        *text = mask.mask(text);
                    }
                }

                // 3. Inline review suggestions: if masking changes the code,
                //    demote into a masked quoted remark inside `body` and clear
                //    `suggestion` so it cannot be applied into source files.
                for &(field, rule) in fields {
                    if rule != FieldRule::QuoteSuggestionIfMatched {
                        continue;
                    }
                    let changed_suggestion = match map.get(field) {
                        Some(Value::String(suggestion)) => {
                            let masked = mask.mask(suggestion);
                            (masked != *suggestion).then_some(masked)
                        }
                        _ => None,
                    };
                    if let Some(masked_suggestion) = changed_suggestion {
                        let body_non_empty = map
                            .get("body")
                            .and_then(Value::as_str)
                            .is_some_and(|text| !text.trim().is_empty());
                        if body_non_empty {
                            if let Err(error) = rg_core::review::service::check_suggestion_range(
                                map.get("reply_to_id").and_then(Value::as_i64),
                                map.get("line").and_then(Value::as_i64),
                                map.get("start_line").and_then(Value::as_i64),
                                map.get("side").and_then(Value::as_str),
                                map.get("start_side").and_then(Value::as_str),
                            ) {
                                return AppError::from(error).into_response();
                            }
                            if let Some(Value::String(body_text)) = map.get_mut("body") {
                                *body_text = rg_core::review::service::quote_suggestion(
                                    body_text,
                                    &masked_suggestion,
                                );
                            }
                        }
                        map.insert(field.to_string(), Value::Null);
                    }
                }
            }
            match serde_json::to_vec(&Value::Object(map)) {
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
