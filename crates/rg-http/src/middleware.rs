//! Shared HTTP middleware for Plombir Git.

use axum::body::{to_bytes, Body};
use axum::extract::{MatchedPath, Request, State};
use axum::http::Method;
use axum::http::{header, HeaderName, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Json, Response};
use std::time::Instant;

/// The id a request is known by: in its answer, on every log line written for
/// it, and in the requests an MCP call makes of it.
#[derive(Clone, Debug)]
pub struct RequestId(pub String);

static X_REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");

/// Safe description for transaction-local producers. This is not an auth
/// decision: existing route/session guards still authorize every mutation.
pub async fn notification_context(
    State(state): State<crate::AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    let ceremony =
        crate::api::browser_notifications::is_ceremony(request.method(), request.uri().path());
    let witness_cookie = if ceremony {
        crate::api::browser_notifications::bootstrap(&state, request.headers_mut())
    } else {
        None
    };
    // Login/reset/confirmation prove their target independently of an ambient
    // session. A cookie for A must never attribute account B's ceremony to A.
    let claims = if ceremony {
        None
    } else {
        crate::api::auth::session_claims(request.headers(), &state.jwt_secret)
    };
    let actor_id = claims
        .as_ref()
        .and_then(|claims| claims.sub.parse::<i64>().ok());
    let (ip, device) = crate::api::audit::extract_ip_and_ua(request.headers());
    let mut response = rg_db::notification::scope(
        actor_id,
        rg_db::notification::Metadata {
            actor: claims.map(|claims| claims.username),
            ip,
            device,
            ..Default::default()
        },
        next.run(request),
    )
    .await;
    crate::api::browser_notifications::append_cookie(&mut response, witness_cookie);
    response
}

/// HTTP metrics middleware - records request count, duration, and in-flight count.
///
/// Uses `MatchedPath` to normalize route templates like `/users/{id}` instead of
/// concrete paths like `/users/123` to avoid label cardinality explosion.
/// The boundary a panic in a request stops at.
///
/// With `panic = "unwind"` tokio already confines a panic to the task it
/// happened in, so the process survives — but the task is the connection, and
/// hyper drops it: the client sees a reset with no status, and keep-alive
/// neighbours on the same connection go with it. This layer catches the unwind
/// at the edge of the request instead and answers it as what it is, a failure of
/// ours: the same sanitized `500` envelope as any other internal error, with
/// the panic message in the log and never in the body (card_be36b7e817b8).
pub(crate) fn panic_boundary(
) -> tower_http::catch_panic::CatchPanicLayer<fn(Box<dyn std::any::Any + Send + 'static>) -> Response>
{
    tower_http::catch_panic::CatchPanicLayer::custom(answer_a_panic as fn(_) -> Response)
}

fn answer_a_panic(panic: Box<dyn std::any::Any + Send + 'static>) -> Response {
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&'static str>().copied())
        .unwrap_or("<non-string panic payload>");
    crate::error::AppError::internal(format!("request handler panicked: {message}")).into_response()
}

/// The `method` label of a request: one of the methods this server answers, or
/// `other`.
///
/// HTTP allows any token as a method, and every new label value is a series
/// that lives until the process ends.
fn method_label(method: &Method) -> &'static str {
    match method.as_str() {
        "GET" => "GET",
        "HEAD" => "HEAD",
        "POST" => "POST",
        "PUT" => "PUT",
        "PATCH" => "PATCH",
        "DELETE" => "DELETE",
        "OPTIONS" => "OPTIONS",
        _ => "other",
    }
}

pub async fn http_metrics_middleware(request: Request, next: Next) -> Response {
    use crate::metrics::http_requests::{IN_FLIGHT, REQUEST_COUNT, REQUEST_DURATION};

    let start = Instant::now();

    // Increment in-flight counter
    if let Some(g) = IN_FLIGHT.get() {
        g.inc();
    }

    let method = method_label(request.method());
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str().to_string())
        .unwrap_or_else(|| "unknown".to_string());

    let response = next.run(request).await;

    let elapsed = start.elapsed().as_secs_f64();
    let status = response.status().as_u16().to_string();

    // Decrement in-flight counter
    if let Some(g) = IN_FLIGHT.get() {
        g.dec();
    }

    // Record metrics
    if let Some(c) = REQUEST_COUNT.get() {
        c.with_label_values(&[method, &route, &status]).inc();
    }
    if let Some(h) = REQUEST_DURATION.get() {
        h.with_label_values(&[&route]).observe(elapsed);
    }

    response
}

/// The git transport a request path belongs to, if it belongs to one.
///
/// Smart HTTP is `…/info/refs`, `…/git-upload-pack` and `…/git-receive-pack`
/// under the root or `/git`; Git LFS is the object and lock API, which the
/// `<remote>.git/info/lfs/…` spelling a stock client derives has already been
/// rewritten to by the time any layer sees the request
/// (`crate::routes::lfs_discovery_api_path`).
pub(crate) fn transport_of(path: &str) -> Option<&'static str> {
    if ["/info/refs", "/git-upload-pack", "/git-receive-pack"]
        .iter()
        .any(|endpoint| path.ends_with(endpoint))
    {
        return Some("git");
    }
    match path.split('/').collect::<Vec<_>>().as_slice() {
        ["", "api", "v1", "repos", _, _, "lfs", "objects" | "locks", ..] => Some("lfs"),
        _ => None,
    }
}

/// One line per git or Git LFS request, whatever it answered.
///
/// The request trace logs a response only when it is a 5xx, so on the default
/// `info` filter a refused push, a `401` on the LFS batch for a password where
/// a token was needed, a `404` or a `413` left nothing in `docker logs` at all.
/// On 2026-10-15 an LFS push on a live instance failed over HTTPS and the log
/// could not say how (card_02520afde020). Every transport request now leaves a
/// line: `info` when it succeeded, `warn` when it was refused or failed.
///
/// It sits outside the rate limiter and the maintenance gate so their `429` and
/// `503` are logged too, and inside the client-address resolver so the line
/// names the client. Being outside the request trace it carries its own fields:
/// the query only as [`crate::log_redaction::redact_query`] leaves it, and no
/// header at all — `Authorization` included. `elapsed_ms` is the time to the
/// response head; a pack stream goes on after it.
pub async fn transport_access_log_middleware(request: Request, next: Next) -> Response {
    let Some(transport) = transport_of(request.uri().path()) else {
        return next.run(request).await;
    };
    let started = Instant::now();
    let method = request.method().clone();
    let path = crate::log_redaction::redact_path(request.uri().path()).into_owned();
    let query = request
        .uri()
        .query()
        .map(|query| crate::log_redaction::redact_query(query).into_owned())
        .unwrap_or_default();
    let client_ip = request
        .extensions()
        .get::<crate::client_ip::ClientIp>()
        .map(|ip| ip.0.to_string())
        .unwrap_or_default();

    let response = next.run(request).await;

    let status = response.status().as_u16();
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let request_id = response
        .headers()
        .get(&X_REQUEST_ID)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("-");
    if response.status().is_client_error() || response.status().is_server_error() {
        tracing::warn!(
            transport = %transport,
            %method,
            path = %path,
            query = %query,
            status,
            elapsed_ms,
            client_ip = %client_ip,
            request_id = %request_id,
            "{transport} request refused"
        );
    } else {
        tracing::info!(
            transport = %transport,
            %method,
            path = %path,
            query = %query,
            status,
            elapsed_ms,
            client_ip = %client_ip,
            request_id = %request_id,
            "{transport} request"
        );
    }
    response
}

/// One line for a request that was refused, so that the id a person quotes from
/// a 4xx answer is found in the log.
///
/// It runs inside the request trace, whose span gives the line its id, method,
/// path and redacted query. A 5xx is logged by that trace, and the refusal of a
/// git or LFS request by [`transport_access_log_middleware`].
pub async fn log_refused_request_middleware(request: Request, next: Next) -> Response {
    let is_transport = transport_of(request.uri().path()).is_some();
    let response = next.run(request).await;
    let status = response.status();
    if status.is_client_error() && !is_transport {
        tracing::info!(status = status.as_u16(), "request refused");
    }
    response
}

/// Whether `id` may name a request as the client, or the proxy in front, sent it.
///
/// It is copied to the log, so it is a UUID or a run of hex digits, which is
/// what proxies and tracing libraries generate, and nothing that could be read
/// as a field of its own.
fn is_plain_request_id(id: &str) -> bool {
    let hex = |text: &str| text.bytes().all(|byte| byte.is_ascii_hexdigit());
    match id.len() {
        36 if id.contains('-') => uuid::Uuid::try_parse(id).is_ok(),
        8..=64 => hex(id),
        _ => false,
    }
}

/// Give the request its [`RequestId`].
///
/// - The client's `X-Request-Id` if it [is a plain one](is_plain_request_id),
///   a fresh v4 UUID otherwise.
/// - It replaces the header of the request, so nothing behind this layer sees
///   what was sent instead of it.
/// - The answer carries it in its header, and a 4xx/5xx JSON answer in its
///   body as well.
///
/// It runs outside the request trace, whose span records the id.
pub async fn request_id_middleware(mut request: Request, next: Next) -> Response {
    let request_id = request
        .headers()
        .get(&X_REQUEST_ID)
        .and_then(|value| value.to_str().ok())
        .filter(|id| is_plain_request_id(id))
        .map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_string);

    if let Ok(value) = request_id.parse() {
        request.headers_mut().insert(X_REQUEST_ID.clone(), value);
    }
    request
        .extensions_mut()
        .insert(RequestId(request_id.clone()));

    let mut response = next.run(request).await;

    // Add X-Request-Id to response header
    if let Ok(val) = request_id.parse() {
        response.headers_mut().insert(X_REQUEST_ID.clone(), val);
    }

    // Inject request_id into JSON error response bodies
    if (response.status().is_client_error() || response.status().is_server_error())
        && is_json_response(&response)
    {
        return inject_request_id(response, &request_id).await;
    }

    response
}

fn is_json_response(response: &Response) -> bool {
    response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|ct| ct.starts_with("application/json"))
        .unwrap_or(false)
}

/// Inject request_id into a JSON response body. Returns the (possibly modified) response.
/// If body reading or JSON parsing fails, returns the response with the original body preserved
/// when possible, or empty body on stream errors.
async fn inject_request_id(response: Response, request_id: &str) -> Response {
    let (mut parts, body) = response.into_parts();
    let bytes = match to_bytes(body, usize::MAX).await {
        Ok(b) => b,
        Err(_) => return Response::from_parts(parts, Body::empty()),
    };

    let mut json: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) => {
            // Not valid JSON, restore original body
            let body = Body::from(bytes);
            return Response::from_parts(parts, body);
        }
    };

    // Inject request_id into error body if present
    if let Some(error_obj) = json.get_mut("error") {
        if let Some(obj) = error_obj.as_object_mut() {
            obj.insert(
                "request_id".to_string(),
                serde_json::Value::String(request_id.to_string()),
            );
        }
    }

    let modified = serde_json::to_vec(&json).unwrap_or_else(|_| bytes.to_vec());
    parts.headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&modified.len().to_string()).unwrap_or_else(|_| HeaderValue::from(0)),
    );
    Response::from_parts(parts, Body::from(modified))
}

/// Whether the request is read-only even when its HTTP method normally is not.
///
/// Git Smart HTTP and LFS put their operation in the path or JSON body, so
/// treating every POST as a write blocks clone/fetch and LFS downloads. The LFS
/// batch handler performs the second half of the decision after Axum has parsed
/// the body: this outer layer must let the shared batch endpoint through without
/// buffering an untrusted body ahead of the ordinary limits and access gates.
///
/// An MCP message is a POST whatever it asks for. Its second half is this layer
/// itself: a tool does its work through requests to this same router, and each
/// of them is judged here by its own method, so a reading tool answers and a
/// writing one is refused (card_87f5f7b8ea29).
fn is_read_request(method: &Method, path: &str) -> bool {
    method == Method::OPTIONS
        || ((method == Method::GET || method == Method::HEAD) && !is_job_claim(path))
        || (method == Method::POST && is_protocol_read_post(path))
}

/// A runner's poll: a GET that claims the job it answers with.
///
/// Handing out a job starts new work, which is what maintenance mode holds back
/// (card_87f5f7b8ea29). The reports of a job handed out before it pass: see
/// [`is_runner_report`].
fn is_job_claim(path: &str) -> bool {
    matches!(
        path.split('/').collect::<Vec<_>>().as_slice(),
        ["", "api", "v1", "runners", _, "jobs", "poll"]
    )
}

fn is_protocol_read_post(path: &str) -> bool {
    let segments = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    matches!(
        segments.as_slice(),
        [_, _, "git-upload-pack"]
            | ["git", _, _, "git-upload-pack"]
            | ["api", "v1", "repos", _, _, "lfs", "objects", "batch"]
            | ["api", "v1", "mcp"]
    )
}

/// What a runner says about the job it already holds: that it is alive, that the
/// job started, its log, its steps, its artifact, its result.
///
/// They end work begun before maintenance mode. Refused, the result was lost,
/// the watchdog returned the job to the queue as stuck, and a deploy ran twice
/// (card_b0a248453533). The handlers take a report only from the runner the job
/// is assigned to. The artifact passes with them: a job that succeeded without
/// what it built is worse than the write. A cache is only a speed-up and stays
/// closed.
fn is_runner_report(method: &Method, path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/api/v1/runners/") else {
        return false;
    };
    let segments = rest.split('/').collect::<Vec<_>>();
    if method == Method::PUT {
        return matches!(segments.as_slice(), [_, "jobs", _, "artifacts", "staging"]);
    }
    method == Method::POST
        && matches!(
            segments.as_slice(),
            [_, "heartbeat"]
                | [_, "jobs", _, "start" | "log" | "finish" | "artifacts"]
                | [_, "jobs", _, "steps", _]
        )
}

/// The requests that end in a session: the password, the replacement of a first
/// password, the second factor and the passkey.
///
/// Maintenance mode admits them because an administrator without a session is
/// who has to turn it off (card_87f5f7b8ea29). Admitting the request is not
/// admitting the person: who is signing in is known only once the credential is
/// proved, so each handler asks [`admit_sign_in`] at that point. What a refusal
/// may say is [`answers_a_guess`]'s business.
fn is_sign_in(method: &Method, path: &str) -> bool {
    method == Method::POST
        && matches!(
            path,
            "/api/v1/users/login"
                | "/api/v1/users/password/initial"
                | "/api/v1/users/mfa/verify"
                | "/api/v1/users/passkeys/login/start"
                | "/api/v1/users/passkeys/login/finish"
        )
}

/// The sign-in doors that take a name and a proof somebody can guess at or
/// replay, so a refusal must not tell a right one from a wrong one.
///
/// The second factor is not among them. Its challenge says the password was
/// proved already, and it asks [`admit_sign_in`] before it reads the code.
fn answers_a_guess(method: &Method, path: &str) -> bool {
    method == Method::POST
        && matches!(
            path,
            "/api/v1/users/login"
                | "/api/v1/users/password/initial"
                | "/api/v1/users/passkeys/login/finish"
        )
}

/// What everybody who is not let in during maintenance is told. It speaks to an
/// administrator who mistyped too, because the answer does not say which of the
/// two happened.
pub(crate) const MAINTENANCE_SIGN_IN_REFUSAL: &str =
    "Instance is in maintenance mode. Only an administrator can sign in. \
     If you are an administrator, check your username and password.";

/// A refused sign-in is answered at the next multiple of this after it arrived.
///
/// A wrong password writes a strike and a right one does not, so without it the
/// time would say what the words no longer do. Far above one password
/// verification, so the first multiple is the ordinary case; the next ones keep
/// a server under load from answering at the moment the work ended.
const SIGN_IN_REFUSAL_STEP: std::time::Duration = std::time::Duration::from_millis(500);

/// The one answer to a refused sign-in during maintenance, whether the
/// credential was wrong or its holder is not an administrator. Told apart, the
/// two confirm a guess (card_87f5f7b8ea29).
async fn uniform_sign_in_refusal(started: tokio::time::Instant, refused: Response) -> Response {
    use crate::error::AppError;

    let mut answer = AppError::Maintenance(MAINTENANCE_SIGN_IN_REFUSAL.to_string()).into_response();
    // What the inner layers put on any response: the request id, CORS.
    let own = [
        header::CONTENT_TYPE,
        header::CONTENT_LENGTH,
        header::RETRY_AFTER,
    ];
    for (name, value) in refused.headers() {
        if !own.contains(name) {
            answer.headers_mut().append(name, value.clone());
        }
    }
    let request_id = answer
        .headers()
        .get(&X_REQUEST_ID)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    if let Some(request_id) = request_id {
        answer = inject_request_id(answer, &request_id).await;
    }
    let step = SIGN_IN_REFUSAL_STEP.as_millis();
    let steps = u32::try_from(started.elapsed().as_millis() / step + 1).unwrap_or(1);
    tokio::time::sleep_until(started + SIGN_IN_REFUSAL_STEP * steps).await;
    answer
}

/// Who may sign in right now: in maintenance mode only an administrator, who is
/// the one to turn it off (card_87f5f7b8ea29). For a door that hands the answer
/// on to the service that settles the password; the others ask
/// [`admit_sign_in`].
pub(crate) async fn sign_in_audience(
    state: &crate::AppState,
) -> rg_core::user::service::SignInAudience {
    if state
        .instance_settings
        .get(&state.db)
        .await
        .maintenance_mode
    {
        rg_core::user::service::SignInAudience::Administrators
    } else {
        rg_core::user::service::SignInAudience::Everyone
    }
}

/// Refuse `user` a session while maintenance mode is on, unless they are an
/// administrator.
///
/// Call it after the credential is proved and before anything is written for the
/// sign-in: earlier, the answer would tell a guesser which names are
/// administrators; later, "read-only" would not be true.
pub(crate) async fn admit_sign_in(
    state: &crate::AppState,
    user: &rg_db::entities::user::Model,
) -> Result<(), crate::error::AppError> {
    if user.is_admin
        || !state
            .instance_settings
            .get(&state.db)
            .await
            .maintenance_mode
    {
        return Ok(());
    }
    Err(crate::error::AppError::Maintenance(
        MAINTENANCE_SIGN_IN_REFUSAL.to_string(),
    ))
}

/// Requests that withdraw a way into an account that needs no interactive
/// sign-in — a personal or bot token, an SSH key, a deploy key — or end every
/// session of the caller.
///
/// They write, but refusing them is what maintenance mode must not do: a leaked
/// token would keep working for as long as the maintenance lasted
/// (card_e49592b4fd03). Each is matched by method and by the exact shape of its
/// route, nothing longer or shorter; the handler behind it still decides who may
/// make the request.
fn is_credential_revocation(method: &Method, path: &str) -> bool {
    let segments = path.split('/').collect::<Vec<_>>();
    if method == Method::POST {
        return segments == ["", "api", "v1", "users", "logout"];
    }
    if method != Method::DELETE {
        return false;
    }
    let named = |parts: &[&str]| parts.iter().all(|part| !part.is_empty());
    match segments.as_slice() {
        ["", "api", "v1", "users", "tokens", id] | ["", "api", "v1", "users", "ssh-keys", id] => {
            named(&[*id])
        }
        ["", "api", "v1", "users", "bots", bot, "tokens", id] => named(&[*bot, *id]),
        ["", "api", "v1", "repos", owner, name, "keys", id] => named(&[*owner, *name, *id]),
        _ => false,
    }
}

/// Build the canonical response for a write rejected by maintenance mode.
pub(crate) fn maintenance_response() -> Response {
    with_maintenance_retry_after(maintenance_api_response())
}

fn maintenance_api_response() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(crate::error::ErrorResponse {
            error: crate::error::ErrorBody {
                code: "MAINTENANCE_MODE",
                message: "Instance is in maintenance mode. Read-only access only.".to_string(),
                request_id: None,
                reason: None,
            },
        }),
    )
        .into_response()
}

fn maintenance_response_for_path(path: &str) -> Response {
    let message = "Instance is in maintenance mode. Read-only access only.";
    let response = crate::refusal::pre_router_refusal_response(
        path,
        StatusCode::SERVICE_UNAVAILABLE,
        maintenance_api_response,
        "UNAVAILABLE",
        message,
    );
    with_maintenance_retry_after(response)
}

pub(crate) fn with_maintenance_retry_after(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("120"));
    response
}

/// Maintenance mode middleware — rejects mutating requests when the instance
/// is in read-only maintenance mode. Safe HTTP methods, protocol requests whose
/// operation is read-only, and the admin panel are always allowed; a sign-in
/// reaches its handler, which lets only an administrator in, and a runner
/// finishes the job it holds.
///
/// A rejection is a `503 Service Unavailable`, not a 200 carrying an error body:
/// the request did not happen, and a client — a browser, `git`, a CI runner —
/// decides whether to retry from the status line, not by parsing the body. The
/// `Retry-After` hint is deliberately conservative; the instance cannot know how
/// long the maintenance will last, only that retrying immediately is pointless.
pub async fn maintenance_middleware(
    State(state): State<crate::AppState>,
    request: Request,
    next: Next,
) -> Response {
    let settings = state.instance_settings.get(&state.db).await;
    if settings.maintenance_mode {
        let method = request.method();
        let path = request.uri().path();

        let is_admin = path.starts_with("/api/v1/admin/");

        if !is_read_request(method, path)
            && !is_admin
            && !is_credential_revocation(method, path)
            && !is_sign_in(method, path)
            && !is_runner_report(method, path)
        {
            return maintenance_response_for_path(path);
        }
        if answers_a_guess(method, path) {
            let started = tokio::time::Instant::now();
            let response = next.run(request).await;
            if response
                .extensions()
                .get::<crate::error::CredentialRefused>()
                .is_none()
            {
                return response;
            }
            return uniform_sign_in_refusal(started, response).await;
        }
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::is_read_request;
    use axum::http::Method;

    #[test]
    fn protocol_intent_not_post_alone_decides_maintenance_reads() {
        for path in [
            "/git/alice/repo/git-upload-pack",
            "/alice/repo.git/git-upload-pack",
            "/api/v1/repos/alice/repo/lfs/objects/batch",
        ] {
            assert!(
                is_read_request(&Method::POST, path),
                "{path} must reach the protocol-aware handler"
            );
        }

        for path in [
            "/git/alice/repo/git-receive-pack",
            "/alice/repo.git/git-receive-pack",
            "/api/v1/admin/git-upload-pack",
            "/unrelated/lfs/objects/batch",
            "/api/v1/users/login",
            "/api/v1/repos",
        ] {
            assert!(
                !is_read_request(&Method::POST, path),
                "{path} must remain blocked as a write"
            );
        }
    }

    /// card_87f5f7b8ea29: an MCP message and the doors that end in a session
    /// pass; what sits next to them does not. A runner's poll is not a read.
    #[test]
    fn maintenance_admits_mcp_and_the_sign_in_doors_and_no_job_claim() {
        use super::is_sign_in;

        for method in [Method::GET, Method::HEAD] {
            assert!(!is_read_request(&method, "/api/v1/runners/7/jobs/poll"));
            assert!(is_read_request(&method, "/api/v1/runners/7/jobs/9/status"));
            assert!(is_read_request(
                &method,
                "/api/v1/runners/7/jobs/9/workspace"
            ));
        }
        assert!(is_read_request(&Method::POST, "/api/v1/mcp"));
        assert!(!is_read_request(&Method::DELETE, "/api/v1/mcp"));
        assert!(!is_read_request(&Method::POST, "/api/v1/mcp/extra"));

        for path in [
            "/api/v1/users/login",
            "/api/v1/users/password/initial",
            "/api/v1/users/mfa/verify",
            "/api/v1/users/passkeys/login/start",
            "/api/v1/users/passkeys/login/finish",
        ] {
            assert!(is_sign_in(&Method::POST, path), "{path} must pass");
            assert!(!is_sign_in(&Method::DELETE, path), "DELETE {path}");
            assert!(!is_sign_in(&Method::POST, &format!("{path}/extra")));
        }
        for path in [
            "/api/v1/users/register",
            "/api/v1/users/forgot-password",
            "/api/v1/users/reset-password",
            "/api/v1/users/mfa/setup",
            "/api/v1/users/passkeys/register/start",
            "/api/v1/users/me/session/refresh",
            "/api/v1/auth/sso/idp/link",
        ] {
            assert!(!is_sign_in(&Method::POST, path), "{path} must stay blocked");
        }
    }

    /// card_b0a248453533: the reports of a job a runner holds, and nothing else
    /// it sends.
    #[test]
    fn maintenance_admits_only_the_reports_of_a_runners_job() {
        use super::is_runner_report;

        for path in [
            "/api/v1/runners/7/heartbeat",
            "/api/v1/runners/7/jobs/9/start",
            "/api/v1/runners/7/jobs/9/log",
            "/api/v1/runners/7/jobs/9/finish",
            "/api/v1/runners/7/jobs/9/steps/2",
            "/api/v1/runners/7/jobs/9/artifacts",
        ] {
            assert!(is_runner_report(&Method::POST, path), "{path} must pass");
            assert!(!is_runner_report(&Method::PUT, path), "PUT {path}");
            assert!(!is_runner_report(&Method::POST, &format!("{path}/extra")));
        }
        let staging = "/api/v1/runners/7/jobs/9/artifacts/staging";
        assert!(is_runner_report(&Method::PUT, staging));
        assert!(!is_runner_report(
            &Method::PUT,
            "/api/v1/runners/7/jobs/9/cache"
        ));
        for path in [
            "/api/v1/runners/register",
            "/api/v1/runners/7/deregister",
            "/api/v1/runners/7/jobs/poll",
            "/api/v1/runners/7/jobs/9/artifacts/staging",
            "/api/v1/runners/7/jobs/9/cache",
            "/api/v1/repos/runners/7/heartbeat",
        ] {
            assert!(
                !is_runner_report(&Method::POST, path),
                "{path} must stay blocked"
            );
        }
    }

    /// card_e49592b4fd03: only the revocations themselves pass maintenance —
    /// the same paths under another method, and their longer or shorter
    /// neighbours, stay blocked.
    #[test]
    fn maintenance_admits_only_the_exact_credential_revocations() {
        use super::is_credential_revocation;

        for (method, path) in [
            (Method::DELETE, "/api/v1/users/tokens/7"),
            (Method::DELETE, "/api/v1/users/bots/helper/tokens/7"),
            (Method::DELETE, "/api/v1/users/ssh-keys/7"),
            (Method::DELETE, "/api/v1/repos/alice/repo/keys/7"),
            (Method::POST, "/api/v1/users/logout"),
        ] {
            assert!(
                is_credential_revocation(&method, path),
                "{method} {path} must pass maintenance"
            );
        }

        for (method, path) in [
            (Method::POST, "/api/v1/users/tokens"),
            (Method::PATCH, "/api/v1/users/tokens/7"),
            (Method::POST, "/api/v1/users/tokens/7"),
            (Method::DELETE, "/api/v1/users/tokens"),
            (Method::DELETE, "/api/v1/users/tokens/"),
            (Method::DELETE, "/api/v1/users/tokens/7/extra"),
            (Method::DELETE, "/api/v1/users/bots/helper"),
            (Method::DELETE, "/api/v1/users/bots//tokens/7"),
            (Method::DELETE, "/api/v1/users/ssh-keys/7/extra"),
            (Method::DELETE, "/api/v1/users/signing-keys/7"),
            (Method::DELETE, "/api/v1/users/passkeys/7"),
            (Method::DELETE, "/api/v1/users/me"),
            (Method::DELETE, "/api/v1/repos/alice/repo"),
            (Method::DELETE, "/api/v1/repos/alice/repo/keys/7/extra"),
            (Method::DELETE, "/api/v1/repos/alice/repo/hooks/7"),
            (Method::POST, "/api/v1/repos/alice/repo/keys"),
            (Method::DELETE, "/api/v1/users/logout"),
            (Method::POST, "/api/v1/users/logout/extra"),
            (Method::POST, "/api/v1/users/me/session/refresh"),
            (Method::DELETE, "/api/v2/users/tokens/7"),
        ] {
            assert!(
                !is_credential_revocation(&method, path),
                "{method} {path} must stay blocked"
            );
        }
    }
}
