//! `POST /api/v1/mcp` — the MCP tools, served by the server itself
//! (card_60a80311d512).
//!
//! The `plombir-git-mcp` binary speaks MCP over stdio and calls this API over the
//! network with a PAT. That works, and it is also why the server could never
//! tell an agent's request from its owner's, nor which tool a request served:
//! all it saw was REST calls. Here the same tools (`rg-mcp`) run inside the
//! server, and each API call a tool makes is dispatched in-process through the
//! very router that serves this endpoint — every middleware layer, every gate,
//! with the caller's own credential. Two things ride along that no client can
//! forge, because they exist only as request extensions:
//!
//! - [`McpToolCall`] names the tool, so a token confined to some tools is
//!   refused the rest, and the audit rows those calls write say which tool
//!   they came through. It also carries the API routes the tool declares, and
//!   the per-route layer refuses an inner call that lands anywhere else — a
//!   tool's arguments are spliced into its path, and that is not where a
//!   tool's reach may be decided (card_5b6ce4ccc0a7);
//! - the caller's [`TokenGrant`], so the narrowing the PAT middleware resolved
//!   once applies to every inner call without the raw token travelling again.
//!
//! Transport: the "Streamable HTTP" shape without a stream — one JSON-RPC
//! request per `POST`, answered with one JSON body; a notification is answered
//! `202` with no body; `GET` is `405`, which the specification allows a server
//! that offers no server-initiated stream to answer.

use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};

use axum::body::Bytes;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use tower::ServiceExt;

use super::auth::AuthUser;
use super::body_room;
use crate::agent_scope::{McpToolCall, TokenGrant};
use crate::AppState;
use rg_mcp::protocol::{make_error, JsonRpcRequest};

/// Largest JSON-RPC message the endpoint reads. A tool call is a handful of
/// arguments — an issue body, a review comment — so this is generous; it is a
/// ceiling this router chose rather than Axum's 2 MiB default.
pub const MCP_REQUEST_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Largest body one in-process API call may answer a tool with. The tools
/// buffer whole responses, exactly as they do over HTTP; this bounds what one
/// call can make the server hold for them.
const INNER_RESPONSE_MAX_BYTES: usize = 64 * 1024 * 1024;

/// Per-call ceiling, the in-process twin of `plombir-git-mcp`'s HTTP timeout.
const INNER_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// What the audit log keeps of a tool name this server does not have. The
/// names it does have are far shorter.
const TOOL_NAME_MAX_CHARS: usize = 100;

/// What the audit log keeps of a path a tool call names.
const PATH_MAX_CHARS: usize = 1024;

/// JSON-RPC error code for a tool the caller's token does not admit.
const TOOL_NOT_PERMITTED: i32 = -32003;

/// The router this state is mounted in.
///
/// Filled once the router exists — it contains this endpoint, so it cannot be
/// passed in while it is being built. The router then holds the state that
/// holds the slot that holds the router: a cycle, deliberately never
/// collected, because a router lives exactly as long as the process serving it.
#[derive(Clone, Default)]
pub struct McpRouterSlot(Arc<OnceLock<axum::Router>>);

impl McpRouterSlot {
    pub(crate) fn publish(&self, router: &axum::Router) {
        // A second publish into one slot would mean two routers share it;
        // `routes` gives every router a fresh slot, so the first one stands.
        if self.0.set(router.clone()).is_err() {
            tracing::warn!("the MCP router slot was published twice; keeping the first router");
        }
    }

    fn router(&self) -> Option<axum::Router> {
        self.0.get().cloned()
    }
}

/// What a tool's API call is sent with: the caller's credential and the
/// request facts the gates and the audit log read, nothing else.
struct InProcessTransport {
    router: axum::Router,
    /// `Authorization` as the PAT middleware left it — a JWT the handlers
    /// accept, never the raw token.
    authorization: Option<HeaderValue>,
    forwarded: Vec<(header::HeaderName, HeaderValue)>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    grant: Option<TokenGrant>,
    /// The tool (or the tool a resource read is gated by) every call serves,
    /// with the routes it may reach. `None` refuses every call: an inner
    /// request must be bound, or it is not sent.
    binding: Option<McpToolCall>,
}

impl rg_mcp::ApiTransport for InProcessTransport {
    fn exchange(
        &self,
        method: rg_mcp::Method,
        path: String,
        body: Option<serde_json::Value>,
    ) -> rg_mcp::ApiFuture<'_> {
        Box::pin(async move {
            let transport_error = |what: String| rg_mcp::Error::Transport(what);
            let Some(binding) = &self.binding else {
                return Err(transport_error(format!(
                    "{path}: this MCP request is not bound to any API route"
                )));
            };
            let method = axum::http::Method::from_bytes(method.as_str().as_bytes())
                .map_err(|error| transport_error(error.to_string()))?;
            let mut builder = axum::http::Request::builder().method(method).uri(&path);
            if let Some(value) = &self.authorization {
                builder = builder.header(header::AUTHORIZATION, value.clone());
            }
            for (name, value) in &self.forwarded {
                builder = builder.header(name.clone(), value.clone());
            }
            let body = match body {
                Some(json) => {
                    let bytes = serde_json::to_vec(&json)?;
                    builder = builder
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(header::CONTENT_LENGTH, bytes.len());
                    axum::body::Body::from(bytes)
                }
                None => axum::body::Body::empty(),
            };
            let mut request = builder
                .body(body)
                .map_err(|error| transport_error(error.to_string()))?;
            let extensions = request.extensions_mut();
            extensions.insert(binding.clone());
            if let Some(grant) = &self.grant {
                extensions.insert(grant.clone());
            }
            if let Some(connect_info) = self.connect_info {
                extensions.insert(connect_info);
            }

            let response =
                tokio::time::timeout(INNER_CALL_TIMEOUT, self.router.clone().oneshot(request))
                    .await
                    .map_err(|_| transport_error(format!("{path} did not answer in time")))?
                    .unwrap_or_else(|never: std::convert::Infallible| match never {});
            let status = response.status().as_u16();
            let body = axum::body::to_bytes(response.into_body(), INNER_RESPONSE_MAX_BYTES)
                .await
                .map_err(|error| transport_error(format!("reading {path}: {error}")))?;
            Ok(rg_mcp::ApiResponse {
                status,
                body: body.to_vec(),
            })
        })
    }
}

/// The headers an inner call carries over from the agent's request: what the
/// audit log reads for the address and client, and the request id that ties
/// the inner calls to the outer one in the logs.
const FORWARDED_HEADERS: &[&str] = &["user-agent", "x-forwarded-for", "x-real-ip", "x-request-id"];

fn json_rpc(status: StatusCode, body: serde_json::Value) -> Response {
    (status, Json(body)).into_response()
}

/// Serve one MCP JSON-RPC message.
#[utoipa::path(
    post,
    path = "/mcp",
    tag = "MCP",
    request_body(content = serde_json::Value, description = "One JSON-RPC 2.0 message of the Model Context Protocol"),
    responses(
        (status = 200, description = "The JSON-RPC response", body = serde_json::Value),
        (status = 202, description = "A notification was accepted; no body"),
        (status = 400, description = "Not a single JSON-RPC message", body = serde_json::Value),
        (status = 401, description = "No bearer credential", body = serde_json::Value),
        (status = 403, description = "The token does not admit the requested tool", body = serde_json::Value),
        (status = 408, description = "The message took too long to arrive", body = serde_json::Value),
        (status = 503, description = "`SERVER_BUSY`: too many large messages at once, from this account or from all; `Retry-After` says when to come again", body = serde_json::Value),
    ),
)]
pub async fn mcp_endpoint(
    State(state): State<AppState>,
    AuthUser(user_id): AuthUser,
    grant: Option<Extension<TokenGrant>>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    let grant = grant.map(|Extension(grant)| grant);
    // An agent presents a bearer credential. A browser session cookie is not
    // accepted here: this endpoint acts on the caller's behalf across the whole
    // API, and a cookie is what another site can make a browser send.
    let Some(authorization) = headers.get(header::AUTHORIZATION).cloned() else {
        return crate::error::AppError::unauthorized(
            "the MCP endpoint takes a bearer credential: Authorization: Bearer <token>",
        )
        .into_response();
    };

    let read = body_room::read_as::<Bytes>(request, Some(user_id), MCP_REQUEST_MAX_BYTES).await;
    let (body, _room) = match read {
        Ok(read) => read,
        Err(not_read) => return not_read.answer("large messages"),
    };
    let request: JsonRpcRequest = match serde_json::from_slice::<serde_json::Value>(&body) {
        Ok(serde_json::Value::Array(_)) => {
            return json_rpc(
                StatusCode::BAD_REQUEST,
                serde_json::to_value(make_error(
                    serde_json::Value::Null,
                    -32600,
                    "batched JSON-RPC requests are not supported; send one message per request",
                ))
                .unwrap_or_default(),
            );
        }
        Ok(value) => match serde_json::from_value(value) {
            Ok(request) => request,
            Err(error) => {
                return json_rpc(
                    StatusCode::BAD_REQUEST,
                    serde_json::to_value(make_error(
                        serde_json::Value::Null,
                        -32600,
                        &format!("invalid JSON-RPC request: {error}"),
                    ))
                    .unwrap_or_default(),
                );
            }
        },
        Err(error) => {
            return json_rpc(
                StatusCode::BAD_REQUEST,
                serde_json::to_value(make_error(
                    serde_json::Value::Null,
                    -32700,
                    &format!("parse error: {error}"),
                ))
                .unwrap_or_default(),
            );
        }
    };
    if request.is_notification() {
        return StatusCode::ACCEPTED.into_response();
    }

    let param = |key: &str| {
        request
            .params
            .as_ref()
            .and_then(|params| params.get(key))
            .and_then(|value| value.as_str())
    };
    // What this message will call the API as. A tool call is its tool; a
    // resource read reads what one tool reads, and is held to that tool's
    // permission — before card_5b6ce4ccc0a7 it was held to no tool at all, so a
    // token confined to `get_issue` read any file through `file://`.
    let (tool, binding) = match request.method.as_str() {
        "tools/call" => {
            let tool = param("name").map(str::to_string);
            let binding = tool.as_deref().and_then(McpToolCall::for_tool);
            (tool, binding)
        }
        "resources/read" => {
            let binding = param("uri").and_then(McpToolCall::for_resource);
            (binding.as_ref().map(|b| b.tool().to_string()), binding)
        }
        _ => (None, None),
    };
    if let (Some(tool), Some(grant)) = (&tool, &grant) {
        let permitted = match (
            grant.agent_run_attempt_id(),
            tool.as_str() == rg_core::agent::run::CREATE_ISSUE_TOOL,
        ) {
            // Checked against the live profile on every call rather than the
            // static tool list stamped at run start (card_ea30e1eef818).
            (Some(attempt_id), true) => {
                match rg_core::agent::run::check_run_create_issue_access(&state.db, attempt_id)
                    .await
                {
                    Ok(rg_core::agent::run::RunCreateIssueAccess::Allowed) => true,
                    Ok(rg_core::agent::run::RunCreateIssueAccess::ProfileDisallows) => false,
                    // Let the inner issue handler check under lock and return 409 Conflict.
                    Ok(rg_core::agent::run::RunCreateIssueAccess::RunEnded) => true,
                    Err(error) => return crate::error::AppError::from(error).into_response(),
                }
            }
            _ => grant.admits_tool(tool),
        };
        if !permitted {
            grant
                .record_denial(
                    &headers,
                    serde_json::json!({
                        "reason": "mcp_tool",
                        "tool": rg_core::audit::clipped(tool, TOOL_NAME_MAX_CHARS),
                        "method": request.method,
                    }),
                )
                .await;
            return json_rpc(
                StatusCode::FORBIDDEN,
                serde_json::to_value(make_error(
                    request.id.clone(),
                    TOOL_NOT_PERMITTED,
                    &format!("this token may not use the tool '{tool}'"),
                ))
                .unwrap_or_default(),
            );
        }
    }

    let Some(router) = state.mcp_router.router() else {
        return crate::error::AppError::internal("the MCP endpoint has no router to dispatch to")
            .into_response();
    };
    let transport = InProcessTransport {
        router,
        authorization: Some(authorization),
        forwarded: FORWARDED_HEADERS
            .iter()
            .filter_map(|name| {
                headers
                    .get(*name)
                    .map(|value| (header::HeaderName::from_static(name), value.clone()))
            })
            .collect(),
        connect_info: connect_info.map(|Extension(info)| info),
        grant: grant.clone(),
        binding,
    };
    let mcp_state = rg_mcp::AppState::in_process(Arc::new(transport));

    // The tools are synchronous and drive their API calls with `block_on`, so
    // they run on the blocking pool, never on a runtime worker. There a tool
    // runs to its end even if the agent hangs up, so its audit row is written
    // by a task that outlives the request too — otherwise hanging up in time
    // would be the way to act without leaving one (card_e574bdc1b5c0).
    let request = Arc::new(request);
    let call = {
        let request = Arc::clone(&request);
        let state = state.clone();
        async move {
            let dispatched = {
                let request = Arc::clone(&request);
                tokio::task::spawn_blocking(move || rg_mcp::dispatch(&mcp_state, &request)).await
            };
            // One audit row per tool call; a resource read keeps the journal
            // it had. A tool that panicked was called as well.
            if let Some(tool) = tool.filter(|_| request.method == "tools/call") {
                let is_error = match &dispatched {
                    Ok(Some(response)) => tool_call_failed(response),
                    Ok(None) => false,
                    Err(_) => true,
                };
                record_tool_call(
                    &state,
                    user_id,
                    &headers,
                    &tool,
                    request.params.as_ref(),
                    is_error,
                )
                .await;
            }
            dispatched.map_err(anyhow::Error::from)
        }
    };
    let response = match state.tracked_ref_operation(call).await {
        Ok(Some(response)) => response,
        Ok(None) => return StatusCode::ACCEPTED.into_response(),
        Err(error) => {
            return crate::error::AppError::internal(format!("MCP dispatch failed: {error:#}"))
                .into_response();
        }
    };
    let mut response = match serde_json::to_value(&response) {
        Ok(value) => value,
        Err(error) => return crate::error::AppError::internal(error).into_response(),
    };

    if request.method == "tools/list" {
        let run_may_create = match grant.as_ref().and_then(TokenGrant::agent_run_attempt_id) {
            Some(attempt_id) => {
                match rg_core::agent::run::run_may_create_issues(&state.db, attempt_id).await {
                    Ok(may_create) => Some(may_create),
                    Err(error) => return crate::error::AppError::from(error).into_response(),
                }
            }
            None => None,
        };
        let allowed = grant.as_ref().and_then(TokenGrant::mcp_tools);
        if let Some(tools) = response
            .pointer_mut("/result/tools")
            .and_then(|tools| tools.as_array_mut())
        {
            tools.retain(|tool| {
                let name = tool.get("name").and_then(|name| name.as_str());
                name.is_some_and(|name| {
                    if let Some(may_create) = run_may_create {
                        if name == rg_core::agent::run::CREATE_ISSUE_TOOL {
                            return may_create;
                        }
                    }
                    match &allowed {
                        Some(allowed) => allowed.contains(&name),
                        // Only an agent run asks a question, and its token names its tools.
                        None => name != rg_core::agent::run::ASK_QUESTION_TOOL,
                    }
                })
            });
        }
    }
    // The resource twin: offer only what a read would be allowed to do.
    if request.method == "resources/list" {
        if let Some(allowed) = grant.as_ref().and_then(TokenGrant::mcp_tools) {
            if let Some(resources) = response
                .pointer_mut("/result/resources")
                .and_then(|resources| resources.as_array_mut())
            {
                resources.retain(|resource| {
                    resource
                        .get("uri")
                        .and_then(|uri| uri.as_str())
                        .and_then(rg_mcp::resources::resource_binding)
                        .is_some_and(|(tool, _)| allowed.contains(&tool))
                });
            }
        }
    }

    json_rpc(StatusCode::OK, response)
}

/// Whether a `tools/call` answer reports a failure: a tool result with
/// `isError`, or a JSON-RPC error in place of a result.
fn tool_call_failed(response: &rg_mcp::protocol::JsonRpcResponse) -> bool {
    response
        .result
        .as_ref()
        .and_then(|result| result.get("isError"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(response.error.is_some())
}

/// Write the audit row of one tool call.
async fn record_tool_call(
    state: &AppState,
    user_id: i64,
    headers: &HeaderMap,
    tool: &str,
    params: Option<&serde_json::Value>,
    is_error: bool,
) {
    let actor = rg_core::audit::AuditActor::resolve_after_the_fact(&state.db, user_id).await;
    let target = ToolCallTarget::of(params);
    let resource_id = match &target.repository {
        Some((owner, name)) => {
            rg_core::repo::service::find_repo_by_owner_name(&state.db, owner, name)
                .await
                .ok()
                .flatten()
                .map(|repository| repository.id)
        }
        None => None,
    };
    let resource_name = target
        .repository
        .as_ref()
        .map(|(owner, name)| format!("{owner}/{name}"));
    // A name this server does not implement is only what the caller typed.
    let mut details = if rg_mcp::tools::tool_routes(tool).is_some() {
        serde_json::json!({ "tool": tool, "is_error": is_error })
    } else {
        serde_json::json!({
            "tool": null,
            "unknown_tool": rg_core::audit::clipped(tool, TOOL_NAME_MAX_CHARS),
            "is_error": is_error,
        })
    };
    if let Some(number) = target.number {
        details["number"] = serde_json::json!(number);
    }
    if let Some(path) = target.path {
        details["path"] = serde_json::json!(rg_core::audit::clipped(&path, PATH_MAX_CHARS));
    }
    rg_core::audit::record(
        &state.db,
        &actor,
        MCP_TOOL_CALL_ACTION,
        resource_name.as_ref().map(|_| "repo"),
        resource_id,
        resource_name.as_deref(),
        Some(headers),
        Some(details),
    )
    .await;
}

/// The audit action every tool call through this endpoint writes.
pub const MCP_TOOL_CALL_ACTION: &str = "agent.mcp_tool_call";

/// What a tool call names as its subject, for the audit row: the repository,
/// and the issue or pull request number and file path where the tool takes
/// one.
///
/// Picked out by name, never copied whole: `write_file`'s arguments carry the
/// file's content, and `create_issue`'s its body (card_e07434639f8e). Without
/// it every `agent.mcp_tool_call` row named only the tool, and the journal
/// could not say what an agent had touched.
#[derive(Debug, Default, PartialEq)]
struct ToolCallTarget {
    repository: Option<(String, String)>,
    number: Option<i64>,
    path: Option<String>,
}

impl ToolCallTarget {
    fn of(params: Option<&serde_json::Value>) -> Self {
        let Some(arguments) = params.and_then(|params| params.get("arguments")) else {
            return Self::default();
        };
        let text = |key: &str| {
            arguments
                .get(key)
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
        };
        Self {
            repository: text("owner")
                .zip(text("repo"))
                .map(|(owner, repo)| (owner.to_string(), repo.to_string())),
            number: arguments.get("number").and_then(serde_json::Value::as_i64),
            path: text("path").map(str::to_string),
        }
    }
}

#[cfg(test)]
mod tool_call_target_tests {
    use super::ToolCallTarget;

    #[test]
    fn names_the_repository_number_and_path_and_nothing_else() {
        let params = serde_json::json!({
            "name": "write_file",
            "arguments": {
                "owner": "alice", "repo": "site", "path": "src/lib.rs",
                "content": "fn secret() {}", "message": "edit", "number": 7,
            },
        });
        let target = ToolCallTarget::of(Some(&params));
        assert_eq!(
            target,
            ToolCallTarget {
                repository: Some(("alice".into(), "site".into())),
                number: Some(7),
                path: Some("src/lib.rs".into()),
            }
        );
        assert!(!format!("{target:?}").contains("secret"));
    }

    #[test]
    fn a_tool_without_a_repository_names_none() {
        let params = serde_json::json!({ "name": "list_repos", "arguments": {} });
        assert_eq!(ToolCallTarget::of(Some(&params)), ToolCallTarget::default());
        assert_eq!(ToolCallTarget::of(None), ToolCallTarget::default());
        let half = serde_json::json!({ "arguments": { "owner": "alice" } });
        assert_eq!(ToolCallTarget::of(Some(&half)).repository, None);
    }
}
