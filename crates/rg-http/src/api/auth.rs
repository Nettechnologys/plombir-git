//! Shared JWT authentication helpers.
//! Provides centralized Bearer token extraction to eliminate duplicate
//! auth patterns across API handlers.
//!
//! ## Token types supported
//!
//! - **User tokens**: Full-access tokens with username claim, issued at login.
//!   Validated by `extract_user_id` and `extract_bearer_claims`.
//! - **CI Job tokens** (`CI_JOB_TOKEN`): Least-privilege tokens scoped to a
//!   specific repository. Validated by `extract_ci_job_claims`. Used by CI jobs
//!   to call selected read-only Plombir Git APIs.
//!
//! ## H-3: Unified Axum Extractor
//!
//! `AuthenticatedUser` implements `FromRequestParts<AppState>`, allowing handlers
//! to declare authentication at the signature level:
//!
//! ```ignore
//! pub async fn handler(
//!     State(state): State<AppState>,
//!     AuthUser(user_id): AuthUser,
//! ) -> impl IntoResponse { ... }
//! ```
//!
//! This provides compile-time auth guarantees — handlers that need auth simply
//! include `AuthUser` in their signature. The legacy `extract_user_id()` helper
//! remains for cases where conditional auth is needed (e.g., anonymous-read repos).

use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use rg_core::auth::jwt::Claims;

/// H-3: Unified auth extractor — handlers include this in their signature
/// to get compile-time authentication guarantees.
///
/// Extracts user_id from the HttpOnly auth cookie or `Authorization: Bearer <jwt>` header.
/// Returns 401 if the token is missing, invalid, or not a user token.
#[derive(Debug, Clone, Copy)]
pub struct AuthUser(pub i64);

impl FromRequestParts<crate::AppState> for AuthUser {
    type Rejection = crate::error::AppError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &crate::AppState,
    ) -> Result<Self, Self::Rejection> {
        let user_id = extract_user_id(&parts.headers, &state.jwt_secret)
            .ok_or_else(|| crate::error::AppError::unauthorized("authentication required"))?;
        Ok(AuthUser(user_id))
    }
}

/// An account authenticated by a login session, not by a delegated PAT.
///
/// Use this for routes that issue credentials which can outlive the request.
/// The PAT middleware attaches `TokenGrant` even when a request also carries
/// a session cookie, so mixed credentials cannot launder a PAT into a session.
#[derive(Debug, Clone, Copy)]
pub struct SessionUser(pub i64);

impl FromRequestParts<crate::AppState> for SessionUser {
    type Rejection = crate::error::AppError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &crate::AppState,
    ) -> Result<Self, Self::Rejection> {
        let (user_id, _) = login_session(parts, state)?;
        Ok(SessionUser(user_id))
    }
}

/// A login session together with the claims it was minted with, for the one
/// handlers that re-issue it (sudo and remembered session renewal). Refuses a PAT as
/// [`SessionUser`] does.
#[derive(Debug, Clone)]
pub struct LoginSession {
    pub user_id: i64,
    pub claims: Claims,
}

impl FromRequestParts<crate::AppState> for LoginSession {
    type Rejection = crate::error::AppError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &crate::AppState,
    ) -> Result<Self, Self::Rejection> {
        let (user_id, claims) = login_session(parts, state)?;
        Ok(LoginSession { user_id, claims })
    }
}

/// The login session a request presents: its account and the claims it was
/// minted with. A PAT is refused in either spelling — the `pat_id` claim of
/// the translated token, or the `TokenGrant` the PAT middleware attached.
fn login_session(
    parts: &Parts,
    state: &crate::AppState,
) -> Result<(i64, Claims), crate::error::AppError> {
    let claims = session_claims(&parts.headers, &state.jwt_secret)
        .ok_or_else(|| crate::error::AppError::unauthorized("authentication required"))?;
    if claims.pat_id.is_some()
        || parts
            .extensions
            .get::<crate::agent_scope::TokenGrant>()
            .is_some()
    {
        return Err(crate::error::AppError::forbidden(
            "this sensitive action requires a login session",
        ));
    }
    let user_id = claims
        .sub
        .parse::<i64>()
        .map_err(|_| crate::error::AppError::unauthorized("authentication required"))?;
    Ok((user_id, claims))
}

/// The session claims a request presents: the HttpOnly cookie first, then
/// `Authorization: Bearer`. One reading for [`SessionUser`], [`SudoUser`] and
/// `POST /users/me/sudo`, which re-issues exactly the token they read.
pub(crate) fn session_claims(headers: &HeaderMap, jwt_secret: &str) -> Option<Claims> {
    extract_token_from_cookie(headers)
        .and_then(|token| rg_core::auth::jwt::validate_token(&token, jwt_secret))
        .or_else(|| extract_bearer_claims(headers, jwt_secret))
}

/// A login session whose holder authenticated within
/// [`rg_core::auth::jwt::SUDO_TTL`] — "sudo mode".
///
/// [`SessionUser`] answers which credential a request carries; this answers
/// how recently its holder proved who they are. The routes that mint
/// something outliving the session — SSH, deploy and signing keys, personal
/// and bot tokens, passkeys, SSO links, runner tokens — take this, so a stolen
/// session cannot turn itself into permanent access. A session outside the
/// window is answered `403` with `reason: "sudo_required"`, which the web
/// client turns into a prompt and one retry.
///
/// A session enters the window by a login that proved a secret here
/// (password, directory password, passkey, second factor), by
/// `POST /users/me/sudo`, or by re-authenticating through its SSO provider
/// (`POST /auth/sso/{slug}/reauthenticate`).
#[derive(Debug, Clone, Copy)]
pub struct SudoUser(pub i64);

impl FromRequestParts<crate::AppState> for SudoUser {
    type Rejection = crate::error::AppError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &crate::AppState,
    ) -> Result<Self, Self::Rejection> {
        let (user_id, claims) = login_session(parts, state)?;
        let user = rg_db::ops::user_ops::find_by_id(&state.db, user_id)
            .await?
            .filter(|user| user.is_usable())
            .ok_or_else(|| crate::error::AppError::unauthorized("authentication required"))?;
        require_sudo_for_user(&claims, &user, &state.jwt_secret)?;
        Ok(SudoUser(user_id))
    }
}

/// A fresh proof must cover the currently enrolled factor, not just the
/// password proved before MFA was enabled. Rotation also retires old proof.
pub(crate) fn require_sudo_for_user(
    claims: &Claims,
    user: &rg_db::entities::user::Model,
    jwt_secret: &str,
) -> Result<(), crate::error::AppError> {
    if claims.session_version != user.session_version {
        return Err(crate::error::AppError::SessionRevoked(
            "session is no longer valid".to_owned(),
        ));
    }
    require_sudo(claims)?;
    if user.mfa_enabled && !claims.sudo_covers_mfa(user.totp_secret.as_deref(), jwt_secret) {
        return Err(crate::error::AppError::sudo_required(
            "confirm the current second factor before changing credentials",
        ));
    }
    Ok(())
}

/// Refuse a session outside its sudo window.
fn require_sudo(claims: &Claims) -> Result<(), crate::error::AppError> {
    if claims.sudo_active_at(chrono::Utc::now().timestamp()) {
        Ok(())
    } else {
        Err(crate::error::AppError::sudo_required(
            "confirm it is you before creating credentials or changing the second factor",
        ))
    }
}

/// Cookie name used for HttpOnly JWT storage (M-4).
pub(crate) const AUTH_COOKIE_NAME: &str = "plombir_git_token";

/// Extract a JWT from the `Cookie` header (M-4: HttpOnly cookie auth).
///
/// Returns the raw token string if a non-empty [`AUTH_COOKIE_NAME`] cookie is
/// present. This is the *only* reader of that cookie in the crate — a second one
/// lived in [`crate::ws`] with the name written out as a literal, which is how a
/// rename would have quietly stopped authenticating browser WebSockets
/// (card_24a8ef566056).
fn extract_token_from_cookie(headers: &HeaderMap) -> Option<String> {
    cookie_value(headers, AUTH_COOKIE_NAME).map(str::to_owned)
}

/// Read cookies consistently when HTTP/2 splits them across header fields.
pub(crate) fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    cookie_values(headers, name).next()
}

/// Every non-empty cookie called `name`, for a reader that can tell which of
/// them is its own.
pub(crate) fn cookie_values<'a, 'n>(
    headers: &'a HeaderMap,
    name: &'n str,
) -> impl Iterator<Item = &'a str> + use<'a, 'n> {
    headers
        .get_all(axum::http::header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|cookie| cookie.trim().split_once('='))
        .filter_map(move |(key, value)| (key == name && !value.is_empty()).then_some(value))
}

/// Extract authenticated user_id from either the HttpOnly cookie (M-4, preferred)
/// or the `Authorization: Bearer` header (fallback for API clients / Git).
/// Returns Some(user_id) if the JWT is a valid **user token**, None otherwise.
///
/// CI job tokens are intentionally rejected — use `extract_ci_or_user_id` for
/// repository-scoped operations during CI job execution.
pub(crate) fn extract_user_id(headers: &HeaderMap, jwt_secret: &str) -> Option<i64> {
    extract_user_session(headers, jwt_secret).map(|(user_id, _)| user_id)
}

/// The account this request's credentials name, *and* which credential named
/// it — a session with its generation, or the personal access token the
/// request presented.
///
/// [`extract_user_session`] is this reading with the distinction collapsed,
/// which is all a caller behind [`session_standing_middleware`] needs. The
/// exception is a caller that mints something outliving the request: a
/// presigned LFS action URL is redeemed hours later by a request carrying no
/// credentials at all, so *what to re-check* has to travel inside the
/// capability — and the two credentials are revoked by different acts
/// (card_e4e177acd095).
pub(crate) fn extract_user_credential(
    headers: &HeaderMap,
    jwt_secret: &str,
) -> Option<(i64, rg_core::lfs::service::LfsCredential)> {
    let claims = extract_token_from_cookie(headers)
        .and_then(|token| rg_core::auth::jwt::validate_token(&token, jwt_secret))
        .or_else(|| extract_bearer_claims(headers, jwt_secret))?;
    let user_id = claims.sub.parse::<i64>().ok()?;
    let credential = match claims.pat_id {
        Some(id) => rg_core::lfs::service::LfsCredential::Token { id },
        None => rg_core::lfs::service::LfsCredential::Session {
            version: claims.session_version,
        },
    };
    Some((user_id, credential))
}

/// The account this request's credentials name, *and* the session generation
/// they were minted under.
///
/// [`extract_user_id`] is this reading with the generation thrown away, which is
/// all most callers need: they are behind
/// [`session_standing_middleware`], which has already refused any request
/// carrying an older generation. The exception is a caller that mints something
/// outliving the request — a presigned LFS action URL is redeemed hours later,
/// by a request that presents no session at all, so the generation has to be
/// carried into the capability for the redeeming side to have anything to
/// compare (card_c742da1794e4).
pub(crate) fn extract_user_session(headers: &HeaderMap, jwt_secret: &str) -> Option<(i64, i64)> {
    // M-4: Check HttpOnly cookie first, then fall back to Bearer header
    let claims = extract_token_from_cookie(headers)
        .and_then(|token| rg_core::auth::jwt::validate_token(&token, jwt_secret))
        .or_else(|| extract_bearer_claims(headers, jwt_secret))?;
    Some((claims.sub.parse::<i64>().ok()?, claims.session_version))
}

/// Extract and validate the Bearer JWT Claims from the Authorization header.
/// Returns Some(Claims) for valid user tokens, None for invalid or CI tokens.
///
/// Deliberately narrower than `pub(crate)`: this reads **one** of the shapes a
/// session arrives in, so every gate that called it directly was a gate a
/// browser could not pass — the HttpOnly cookie is invisible to it. Four such
/// gates were found and fixed one at a time (card_7210b02c0ae9,
/// card_b38bfb0f2b40, card_64aeec457364, card_fb094ba6d323); the visibility is
/// what stops a fifth from being written. Callers outside this module want
/// [`extract_user_id`] or the [`AuthUser`] extractor, both of which read the
/// cookie first and fall back to this.
fn extract_bearer_claims(headers: &HeaderMap, jwt_secret: &str) -> Option<Claims> {
    let auth = headers.get("authorization")?.to_str().ok()?;
    let token = auth.strip_prefix("Bearer ")?;
    rg_core::auth::jwt::validate_token(token, jwt_secret)
}

/// Every `bearer.<jwt>` token offered in the `Sec-WebSocket-Protocol` header,
/// each paired with the protocol string it was offered as.
///
/// The browser WebSocket API does not allow setting custom headers, so the
/// subprotocol field is the only way to pass a token without exposing it in the
/// URL — query parameters leak into server logs, browser history and the
/// `Referer` header. The protocol string comes back alongside the token because
/// a server that does not echo the client's selected subprotocol fails the
/// handshake (RFC 6455 §4.1).
///
/// One reader, two consumers: [`presented_session_versions`] below checks every
/// offered token against the revocation gate, and [`ws_session`] resolves the
/// first one — the one a handler will actually act on.
fn bearer_subprotocols(headers: &HeaderMap) -> Vec<(String, String)> {
    let Some(raw) = headers
        .get("sec-websocket-protocol")
        .and_then(|value| value.to_str().ok())
    else {
        return Vec::new();
    };
    raw.split(',')
        .map(str::trim)
        .filter_map(|protocol| {
            protocol
                .strip_prefix("bearer.")
                .map(|token| (protocol.to_string(), token.to_string()))
        })
        .collect()
}

/// The account a WebSocket handshake authenticated, and the session generation
/// it was authenticated under.
///
/// The two travel as one value rather than as an id with a version alongside it,
/// because a socket holding the id and not the generation can only ask half of
/// the revocation question — which is precisely what both socket loops did
/// (card_7898025803a6): they re-asked on an interval whether the account still
/// stood, and had nothing left to compare a logout or a password reset against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WsSessionUser {
    pub(crate) user_id: i64,
    /// The `users.session_version` the presented JWT was minted under. A reset
    /// or a `POST /users/logout` bumps that column; see
    /// [`rg_db::ops::user_ops::invalidate_sessions`].
    pub(crate) session_version: i64,
}

/// The session a WebSocket handshake presented, and the subprotocol to echo.
pub(crate) struct WsSession {
    /// The `Sec-WebSocket-Protocol` value to select in the upgrade response,
    /// when the token arrived as one. `None` for the cookie shape, which offers
    /// no subprotocol to echo.
    pub(crate) protocol_echo: Option<String>,
    /// The session this handshake authenticated, or `None` when no shape carried
    /// a valid user session.
    pub(crate) user: Option<WsSessionUser>,
}

/// Resolve the session a WebSocket handshake presents.
///
/// Two spellings are accepted, in this order: the HttpOnly cookie (what a
/// browser sends on a same-origin upgrade, and the *only* shape it can offer on
/// `/ws/notifications`) and a `bearer.<jwt>` subprotocol. The legacy `?token=`
/// query parameter is deliberately not one of them: a URL is written to access
/// logs, proxy logs, browser history and `Referer` headers, and the request
/// span carried it into every log line the server wrote (security audit
/// finding #9). A handshake offering only that shape is anonymous.
///
/// This lives here rather than in [`crate::ws`] because it is a reading of a
/// session, and the copy that lived there had already drifted: it spelled the
/// cookie's name as a literal instead of [`AUTH_COOKIE_NAME`], so renaming the
/// constant would have left the browser's only way into the notification socket
/// looking for a cookie nobody sets — and failing silently, since an
/// unauthenticated notification socket opens and then reports the error in a
/// frame (card_24a8ef566056). Both WebSocket handlers now share this one
/// resolution, and it sits next to [`presented_session_versions`], which has to
/// agree with it about what counts as a presented session.
pub(crate) fn ws_session(headers: &HeaderMap, jwt_secret: &str) -> WsSession {
    let (protocol_echo, token) = match extract_token_from_cookie(headers) {
        Some(token) => (None, Some(token)),
        None => match bearer_subprotocols(headers).into_iter().next() {
            Some((protocol, token)) => (Some(protocol), Some(token)),
            None => (None, None),
        },
    };

    let user = token
        .as_deref()
        .and_then(|token| rg_core::auth::jwt::validate_token(token, jwt_secret))
        .and_then(|claims| {
            claims.sub.parse::<i64>().ok().map(|user_id| WsSessionUser {
                user_id,
                session_version: claims.session_version,
            })
        });

    WsSession {
        protocol_echo,
        user,
    }
}

/// Credentials accepted by the REST bridge, before any normalization. The
/// session-standing gate and the bridge must share this parser: accepting a
/// new spelling in only the bridge would bypass revocation for that spelling.
pub(crate) fn authorization_credentials(auth: &str) -> Vec<String> {
    if let Some(token) = auth
        .strip_prefix("Bearer ")
        .or_else(|| auth.strip_prefix("token "))
    {
        vec![token.to_string()]
    } else if let Some(encoded) = auth.strip_prefix("Basic ") {
        use base64::Engine as _;
        let creds = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .ok()
            .and_then(|raw| String::from_utf8(raw).ok());
        match creds.as_deref().and_then(|value| value.split_once(':')) {
            Some((user, pass)) => [pass, user]
                .into_iter()
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .collect(),
            None => Vec::new(),
        }
    } else if !auth.contains(' ') && !auth.is_empty() {
        // Cargo sends the registry credential without an authorization scheme.
        // Unknown schemes containing a space remain unsupported.
        vec![auth.to_string()]
    } else {
        Vec::new()
    }
}

/// Every session JWT this request presents, resolved to its user id and
/// generation. Shared by admission and the Git post-staging recheck.
///
/// A session may arrive in any of the shapes this server accepts: the HttpOnly
/// cookie, `Authorization: Bearer`, the `token ` spelling some clients use,
/// a scheme-less `Authorization` credential (Cargo),
/// HTTP Basic with the JWT in either field (how git clients carry it), and —
/// because a browser cannot set headers on a WebSocket handshake — the
/// `bearer.<jwt>` subprotocol. All of them are collected here, because a gate
/// that reads one shape is a gate with a documented way around it. A request
/// normally presents exactly one session; duplicates are folded.
///
/// The query string is not read: no handler accepts a session from it any
/// more (see [`ws_session`]), so a `?token=` there is not a presentation but
/// noise, and a gate that resolved it would be the one place on the server
/// still treating a URL as a credential.
///
/// Anything that is not a valid *user* JWT yields nothing: a Personal Access
/// Token, a CI job token, an OCI registry token and an MFA challenge all fail
/// `validate_token` (different claim shape or a domain-separated key), and each
/// carries its own owner check where it is resolved.
pub(crate) fn presented_session_versions(headers: &HeaderMap, jwt_secret: &str) -> Vec<(i64, i64)> {
    let mut candidates: Vec<String> = Vec::new();

    if let Some(token) = extract_token_from_cookie(headers) {
        candidates.push(token);
    }

    // The WebSocket handshake shape a browser client uses — see `ws_session`.
    for (_, token) in bearer_subprotocols(headers) {
        candidates.push(token);
    }

    if let Some(auth) = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
    {
        candidates.extend(authorization_credentials(auth));
    }

    let mut sessions = Vec::new();
    for candidate in candidates {
        if let Some(claims) = rg_core::auth::jwt::validate_token(&candidate, jwt_secret) {
            if let Ok(id) = claims.sub.parse::<i64>() {
                let session = (id, claims.session_version);
                if !sessions.contains(&session) {
                    sessions.push(session);
                }
            }
        }
    }
    sessions
}

/// Reject a session whose account no longer stands — the revocation gate.
///
/// A JWT is a bearer credential that answers for itself: the signature is
/// valid, the expiry has not passed, and nothing in that answer knows the
/// account was disabled an hour ago. Every other credential Plombir Git accepts
/// (password, SSH key, PAT, docker login, reset token) resolves an owner and
/// consults [`is_usable`](rg_db::entities::user::Model::is_usable) at that
/// moment; a session issued *before* the deactivation presents no credential to
/// re-check, so without this layer it keeps working for the rest of its seven
/// days. That is the whole distance between "the administrator revoked access"
/// and "the administrator revoked access, eventually".
///
/// This lives as one middleware over the whole router rather than inside
/// `extract_user_id`, for the same reason `is_usable` exists at all: the
/// helpers that read a session are called from ~80 places, and a check copied
/// into each of them is 80 chances to forget one. Here there is exactly one,
/// and it also covers the paths that never call those helpers — git-over-HTTP
/// resolves its actor itself, and the OCI registry has its own extractor.
///
/// Cost is one primary-key read per *authenticated* request; anonymous traffic,
/// `/health` and `/metrics` present no session and touch the database not at
/// all. Measured on SQLite in release (see `session_gate_cost_tests`): 31.8µs
/// for the lookup against 122µs for a whole `GET /users/me` — a quarter of the
/// lightest authenticated endpoint there is, and noise next to anything that
/// actually reads a repository. A cache is deliberately absent: it would buy
/// those microseconds back and pay for them with a revocation window plus the
/// shared-state bug class `PERM_CACHE` is still working through. Re-measure
/// before dismissing this on a networked database, where the read is a round
/// trip rather than a page fetch.
pub(crate) async fn session_standing_middleware(
    State(state): State<crate::AppState>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let is_https = crate::public_url::request_is_https(&state, req.headers());
    let cookie = extract_token_from_cookie(req.headers());
    let cookie_session = cookie.as_deref().and_then(|token| {
        rg_core::auth::jwt::validate_token(token, &state.jwt_secret)
            .and_then(|claims| Some((claims.sub.parse::<i64>().ok()?, claims.session_version)))
    });
    let mut clear_cookie = cookie.is_some() && cookie_session.is_none();
    if clear_cookie {
        remove_auth_cookie(req.headers_mut());
    }
    let presented = presented_session_versions(req.headers(), &state.jwt_secret);
    // `presented_session_versions` puts the cookie first and deduplicates
    // (user, version) pairs. Keep those invariants when adding credential forms.
    let mut live_cookie_user = None;
    for (user_id, session_version) in presented {
        // The cookie is the first candidate and has already passed the DB
        // check before any explicit credential reaches this branch. Even a
        // revoked bearer of another account must not trigger a cookie-only
        // logout retry that would revoke this account instead.
        if let Some(cookie_user) = live_cookie_user.filter(|cookie_user| *cookie_user != user_id) {
            tracing::warn!(
                cookie_user,
                explicit_user = user_id,
                "refusing mixed-account credentials"
            );
            return session_refusal(req.uri().path(), SessionRefusal::IdentityConflict);
        }
        match rg_db::ops::user_ops::find_by_id(&state.db, user_id).await {
            Ok(Some(user)) if user.is_usable() && user.session_version == session_version => {
                if cookie_session == Some((user_id, session_version)) {
                    live_cookie_user = Some(user_id);
                }
            }
            Ok(_) => {
                // A browser attaches its cookie to public pages and to a new
                // login too. Drop a revoked cookie before routing, so those
                // requests can proceed anonymously. Explicit credentials still
                // fail closed, and protected handlers still require a session.
                if cookie_session == Some((user_id, session_version)) {
                    tracing::debug!(user_id, "stripping revoked ambient session cookie");
                    remove_auth_cookie(req.headers_mut());
                    clear_cookie = true;
                    if !presented_session_versions(req.headers(), &state.jwt_secret)
                        .contains(&(user_id, session_version))
                    {
                        continue;
                    }
                }
                tracing::warn!(
                    user_id,
                    "rejecting session token: account is disabled, gone, or its session was revoked"
                );
                return clear_revoked_cookie(
                    session_refusal(req.uri().path(), SessionRefusal::Revoked),
                    clear_cookie,
                    is_https,
                );
            }
            Err(e) => {
                // Fail closed, but say which of the two it is: "revoked" and
                // "could not tell" are different answers and a client retrying
                // a 503 is right where retrying a 401 is not.
                tracing::error!(
                    user_id,
                    error = %format!("{e:#}"),
                    "could not verify account standing for a session token"
                );
                return session_refusal(req.uri().path(), SessionRefusal::Unavailable);
            }
        }
    }
    clear_revoked_cookie(next.run(req).await, clear_cookie, is_https)
}

/// Preserve ceremony and other cookies while removing the ambient session.
fn remove_auth_cookie(headers: &mut HeaderMap) {
    let retained = headers
        .get_all(axum::http::header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .map(str::trim)
        .filter(|cookie| {
            !cookie.is_empty()
                && !cookie
                    .split_once('=')
                    .is_some_and(|(name, _)| name == AUTH_COOKIE_NAME)
        })
        .collect::<Vec<_>>()
        .join("; ");
    headers.remove(axum::http::header::COOKIE);
    if let Ok(value) = axum::http::HeaderValue::from_str(&retained) {
        if !retained.is_empty() {
            headers.insert(axum::http::header::COOKIE, value);
        }
    }
}

fn clear_revoked_cookie(mut response: Response, clear: bool, is_https: bool) -> Response {
    // A successful login may already have replaced the revoked cookie. Never
    // append a deletion after it, which would immediately erase the new login.
    let replaced = response
        .headers()
        .get_all(axum::http::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|cookie| cookie.starts_with(&format!("{AUTH_COOKIE_NAME}=")));
    if clear && !replaced {
        if let Ok(value) =
            axum::http::HeaderValue::from_str(&crate::api::users::build_clear_cookie(is_https))
        {
            response
                .headers_mut()
                .append(axum::http::header::SET_COOKIE, value);
        }
    }
    response
}

/// Why `session_standing_middleware` refused the request.
///
/// `Revoked` is a 401 the client should not retry — the session has been
/// invalidated on purpose and the caller has to reauthenticate. `Unavailable`
/// is a 503 the client is right to retry — the middleware could not ask the
/// database whether the account still stood, so failing closed is a claim about
/// this middleware's own state, not about the session.
/// `IdentityConflict` rejects mixed accounts without revoking either session
/// or inviting a mutation to be retried under the cookie's account.
#[derive(Clone, Copy)]
enum SessionRefusal {
    Revoked,
    IdentityConflict,
    Unavailable,
}

/// Answer a session-standing refusal in the envelope of the subtree the request
/// was aimed at.
///
/// The gate is one middleware mounted over the whole router, and it refuses
/// *before* the router picks a subtree — so a text/plain body escapes both the
/// REST API's `AppError` envelope (see [`crate::error::api_rejection_envelope`])
/// and the OCI registry's `{errors:[{code,message}]}` envelope (see
/// [`crate::oci::oci_transport_refusal_envelope`]), and every client under
/// `/api/v1` and `/v2` reads a shape it does not know. This looks at the
/// request path and answers in that subtree's format instead
/// (card_9a848c73f48d).
///
/// `/api/v1/...` → [`crate::error::AppError`] JSON (`{error:{code,message}}`).
/// `/v2` and `/v2/...` → OCI JSON (`{errors:[{code,message}]}`).
/// Other paths keep a plain-text body. Only Git smart-HTTP endpoints carry a
/// Basic challenge: attaching it to the SPA or health check opens a browser
/// password dialog unrelated to the site's login form.
fn session_refusal(path: &str, kind: SessionRefusal) -> Response {
    use crate::error::AppError;

    match kind {
        SessionRefusal::IdentityConflict => {
            let message = "the browser session and explicit credentials name different accounts";
            crate::refusal::pre_router_refusal_response(
                path,
                StatusCode::UNAUTHORIZED,
                || AppError::IdentityConflict(message.to_string()).into_response(),
                rg_core::package_registry::oci::types::error_codes::UNAUTHORIZED,
                message,
            )
        }
        SessionRefusal::Revoked => {
            let message = "session is no longer valid";
            crate::refusal::pre_router_refusal_response(
                path,
                StatusCode::UNAUTHORIZED,
                || AppError::SessionRevoked(message.to_string()).into_response(),
                rg_core::package_registry::oci::types::error_codes::UNAUTHORIZED,
                message,
            )
        }
        SessionRefusal::Unavailable => {
            let message = "could not verify account standing";
            crate::refusal::pre_router_refusal_response(
                path,
                StatusCode::SERVICE_UNAVAILABLE,
                || AppError::service_unavailable(message).into_response(),
                "UNAVAILABLE",
                message,
            )
        }
    }
}

/// Extract a CI job token and verify it has the required scope for the target repo.
///
/// Returns the job token claims if valid and authorized. Returns None if the token
/// is missing, invalid, expired, or lacks the required scope/repo access.
pub(crate) fn extract_ci_job_claims(
    headers: &HeaderMap,
    jwt_secret: &str,
    repo_id: i64,
    required_scope: &str,
) -> Option<rg_core::auth::ci_token::CiJobClaims> {
    let auth = headers.get("authorization")?.to_str().ok()?;
    let token = auth.strip_prefix("Bearer ")?;
    rg_core::auth::ci_token::validate_ci_token(token, jwt_secret, repo_id, required_scope)
}

/// Bind a CI job token's claims back to the rows they name, and answer whether
/// the job is still one this token may speak for.
///
/// `validate_ci_token_signature` says it in its own documentation: *callers
/// must still bind the embedded job/pipeline/repository IDs to persisted data*.
/// A signature is not a session — it is fixed when the token is minted and
/// stays good for the whole hour of its TTL, so a job that was cancelled, a
/// pipeline that was deleted, or a token that leaked into a job log keeps its
/// key until the clock runs out. Only the database knows otherwise, and it is
/// asked here so that both consumers — the OIDC exchange and the repository
/// read gate — ask it the same way.
///
/// Denials are `401`/`403` so a caller folding this into a boolean can tell
/// them apart from a failed lookup, which propagates.
pub(crate) async fn ci_job_binding(
    state: &crate::AppState,
    claims: &rg_core::auth::ci_token::CiJobClaims,
) -> Result<
    (
        rg_db::entities::pipeline_job::Model,
        rg_db::entities::pipeline::Model,
    ),
    crate::error::AppError,
> {
    use crate::error::AppError;

    let job = match rg_db::ops::pipeline_ops::get_job_without_log(&state.db, claims.job_id).await {
        Ok(Some(job)) if matches!(job.status.as_str(), "assigned" | "running") => job,
        Ok(Some(_)) => return Err(AppError::forbidden("CI job is not running")),
        Ok(None) => return Err(AppError::unauthorized("CI job no longer exists")),
        Err(error) => return Err(AppError::from(error)),
    };
    let stage = match rg_db::ops::pipeline_ops::get_stage_by_id(&state.db, job.stage_id).await {
        Ok(Some(stage)) => stage,
        Ok(None) => return Err(AppError::unauthorized("CI stage no longer exists")),
        Err(error) => return Err(AppError::from(error)),
    };
    let pipeline = match rg_db::ops::pipeline_ops::get_pipeline(&state.db, stage.pipeline_id).await
    {
        Ok(Some(pipeline))
            if pipeline.id == claims.pipeline_id && pipeline.repo_id == claims.repo_id =>
        {
            pipeline
        }
        Ok(_) => return Err(AppError::unauthorized("CI token resource binding mismatch")),
        Err(error) => return Err(AppError::from(error)),
    };
    // No runner hands an agent run's job a job token; one that names such a
    // job anyway — minted before this rule, or by a runner that forgot it —
    // speaks for nothing (`rg_core::ci::receives_ci_secrets`).
    if !rg_core::ci::receives_ci_secrets(&pipeline.trigger_type) {
        return Err(AppError::forbidden(
            "an agent run's job holds no CI job token",
        ));
    }
    let job = match rg_db::ops::pipeline_ops::finalize_ci_job_token_job(&state.db, job.id).await {
        Ok(Some(job)) => job,
        Ok(None) => return Err(AppError::forbidden("CI job is no longer running")),
        Err(error) => return Err(AppError::from(error)),
    };
    Ok((job, pipeline))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_and_ceremony_cookies_can_use_separate_header_fields() {
        let token = session(17);
        let mut headers = headers("cookie", "theme=light".to_string());
        headers.append(
            "cookie",
            format!("{AUTH_COOKIE_NAME}={token}").parse().unwrap(),
        );
        headers.append(
            "cookie",
            "plombir_git_passkey_auth=ceremony".parse().unwrap(),
        );
        assert_eq!(extract_token_from_cookie(&headers), Some(token));
        assert_eq!(
            cookie_value(&headers, "plombir_git_passkey_auth"),
            Some("ceremony")
        );
        remove_auth_cookie(&mut headers);
        assert_eq!(extract_token_from_cookie(&headers), None);
        assert_eq!(
            cookie_value(&headers, "plombir_git_passkey_auth"),
            Some("ceremony")
        );
        assert_eq!(cookie_value(&headers, "theme"), Some("light"));
    }

    const SECRET: &str = "gate-secret";

    fn headers(name: &str, value: String) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            value.parse().unwrap(),
        );
        headers
    }

    fn session(user_id: i64) -> String {
        session_at(user_id, 0)
    }

    fn session_at(user_id: i64, generation: i64) -> String {
        rg_core::auth::jwt::generate_token(user_id, "gatekeeper", generation, SECRET, 7).unwrap()
    }

    fn ws_user(user_id: i64, session_version: i64) -> Option<WsSessionUser> {
        Some(WsSessionUser {
            user_id,
            session_version,
        })
    }

    fn basic(user: &str, pass: &str) -> String {
        use base64::Engine as _;
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"))
        )
    }

    /// Every shape this server accepts has to reach the revocation gate. A
    /// shape the gate cannot read is a way to keep using a revoked session —
    /// the WebSocket handshake is the sharp edge here, since a browser cannot
    /// set headers on it and the handler grew a header-free spelling.
    #[test]
    fn every_presentation_of_a_session_is_seen() {
        let jwt = session(42);
        for (shape, name, value) in [
            ("Bearer", "authorization", format!("Bearer {jwt}")),
            ("scheme-less", "authorization", jwt.clone()),
            ("token", "authorization", format!("token {jwt}")),
            ("cookie", "cookie", format!("{AUTH_COOKIE_NAME}={jwt}")),
            ("Basic password", "authorization", basic("alice", &jwt)),
            (
                "Basic username",
                "authorization",
                basic(&jwt, "x-oauth-basic"),
            ),
            (
                "WebSocket subprotocol",
                "sec-websocket-protocol",
                format!("plombir-git, bearer.{jwt}"),
            ),
        ] {
            assert_eq!(
                presented_session_versions(&headers(name, value), SECRET),
                vec![(42, 0)],
                "a session presented as {shape} is invisible to the gate"
            );
        }
    }

    /// One session presented twice is still one account to look up — the gate
    /// pays one database read per request, not one per header.
    #[test]
    fn the_same_session_in_two_places_is_one_lookup() {
        let jwt = session(7);
        let mut h = headers("authorization", format!("Bearer {jwt}"));
        h.insert(
            "cookie",
            format!("{AUTH_COOKIE_NAME}={jwt}").parse().unwrap(),
        );
        assert_eq!(presented_session_versions(&h, SECRET), vec![(7, 0)]);
    }

    /// Credentials that are not user sessions carry their own owner check where
    /// they are resolved; the gate must not try to read them as one.
    #[test]
    fn non_session_credentials_are_ignored() {
        let foreign =
            rg_core::auth::jwt::generate_token(1, "mallory", 0, "other-secret", 7).unwrap();
        let challenge =
            rg_core::auth::jwt::generate_mfa_challenge(1, "bob", 0, "ldap", SECRET).unwrap();
        let expired = rg_core::auth::jwt::generate_token(1, "stale", 0, SECRET, -1).unwrap();
        for (what, token) in [
            ("a personal access token", "fk_pat_abcdef".to_string()),
            ("a JWT signed with another secret", foreign),
            ("an MFA challenge", challenge),
            ("an expired session", expired),
        ] {
            assert!(
                presented_session_versions(
                    &headers("authorization", format!("Bearer {token}")),
                    SECRET
                )
                .is_empty(),
                "{what} was read as a live session"
            );
        }
    }

    /// A malformed Basic payload must not panic or be mistaken for a session.
    #[test]
    fn malformed_credentials_yield_nothing() {
        for value in [
            "Basic !!!not-base64!!!".to_string(),
            format!("Basic {}", {
                use base64::Engine as _;
                base64::engine::general_purpose::STANDARD.encode("no-colon-here")
            }),
            "Bearer ".to_string(),
            "Negotiate whatever".to_string(),
        ] {
            assert!(
                presented_session_versions(&headers("authorization", value.clone()), SECRET)
                    .is_empty(),
                "{value} was read as a session"
            );
        }
    }

    /// The cookie's name is a wire contract, and this is the one place it is
    /// deliberately typed twice.
    ///
    /// Nothing in the frontend names it — the cookie is HttpOnly, so the browser
    /// attaches it without JavaScript ever seeing it. What *does* name it are
    /// out-of-crate callers a `cargo` build cannot see:
    /// `scripts/browser-admin-smoke.mjs` sets it over CDP, and
    /// `scripts/notification-websocket-contract-check.mjs` documents it as the
    /// notification socket's only credential. Renaming the constant is therefore
    /// legitimate but not free, and this assertion is what says so out loud
    /// instead of letting those two scripts break in a later run.
    #[test]
    fn the_auth_cookie_is_named_on_the_wire_as_the_out_of_crate_callers_expect() {
        assert_eq!(
            AUTH_COOKIE_NAME, "plombir_git_token",
            "renaming the auth cookie also means updating scripts/browser-admin-smoke.mjs \
             and scripts/notification-websocket-contract-check.mjs"
        );
    }

    /// The cookie is the browser's only way into `/ws/notifications`: it cannot
    /// put a header on an upgrade, and the contract check forbids the frontend
    /// from using `?token=` or a subprotocol. So a cookie handshake must resolve
    /// to an account — and must offer no subprotocol to echo, since the client
    /// selected none.
    #[test]
    fn a_handshake_carrying_only_the_auth_cookie_is_a_session() {
        let jwt = session(42);
        let resolved = ws_session(
            &headers("cookie", format!("{AUTH_COOKIE_NAME}={jwt}")),
            SECRET,
        );
        assert_eq!(resolved.user, ws_user(42, 0));
        assert!(
            resolved.protocol_echo.is_none(),
            "a cookie handshake offers no subprotocol, so none may be echoed"
        );
    }

    /// A `bearer.<jwt>` subprotocol has to come back in the upgrade response:
    /// a client that offers one and is selected none closes the connection.
    #[test]
    fn a_subprotocol_handshake_is_a_session_and_gets_its_protocol_echoed() {
        let jwt = session(7);
        let resolved = ws_session(
            &headers("sec-websocket-protocol", format!("bearer.{jwt}")),
            SECRET,
        );
        assert_eq!(resolved.user, ws_user(7, 0));
        assert_eq!(resolved.protocol_echo, Some(format!("bearer.{jwt}")));
    }

    /// The generation the token was minted under has to survive the handshake,
    /// or the socket loops that outlive it can only ask whether the *account*
    /// still stands — and a logout, which revokes the session and leaves the
    /// account alone, becomes invisible to them (card_7898025803a6).
    #[test]
    fn a_handshake_carries_the_session_generation_it_was_minted_under() {
        for (shape, headers_in) in [
            (
                "a cookie",
                headers(
                    "cookie",
                    format!("{AUTH_COOKIE_NAME}={}", session_at(42, 3)),
                ),
            ),
            (
                "a subprotocol",
                headers(
                    "sec-websocket-protocol",
                    format!("bearer.{}", session_at(42, 3)),
                ),
            ),
        ] {
            assert_eq!(
                ws_session(&headers_in, SECRET).user,
                ws_user(42, 3),
                "a handshake presenting {shape} dropped its session generation"
            );
        }
    }

    /// No shape carrying a valid user session authenticates nobody — and an
    /// invalid token must not be mistaken for one either.
    #[test]
    fn a_handshake_without_a_valid_session_authenticates_nobody() {
        for (what, headers_in) in [
            ("nothing at all", HeaderMap::new()),
            (
                "an empty cookie",
                headers("cookie", format!("{AUTH_COOKIE_NAME}=")),
            ),
            (
                "a cookie under another name",
                headers("cookie", format!("some_other_token={}", session(1))),
            ),
            (
                "a garbage subprotocol token",
                headers("sec-websocket-protocol", "bearer.not-a-jwt".to_string()),
            ),
        ] {
            assert_eq!(
                ws_session(&headers_in, SECRET).user,
                None,
                "a handshake presenting {what} was read as a session"
            );
        }
    }

    /// Precedence is cookie first, and it is load-bearing for the echo: the
    /// subprotocol that lost must not be selected in the response, because the
    /// server would then be claiming a protocol it did not authenticate with.
    #[test]
    fn the_cookie_is_preferred_over_a_subprotocol_offered_alongside_it() {
        let cookie_session = session(1);
        let protocol_session = session(2);
        let mut h = headers("cookie", format!("{AUTH_COOKIE_NAME}={cookie_session}"));
        h.insert(
            "sec-websocket-protocol",
            format!("bearer.{protocol_session}").parse().unwrap(),
        );

        let resolved = ws_session(&h, SECRET);
        assert_eq!(resolved.user, ws_user(1, 0));
        assert!(
            resolved.protocol_echo.is_none(),
            "the cookie won, so the unused subprotocol must not be selected"
        );
    }
}
