//! Personal Access Token / JWT authentication middleware.
//!
//! Bridges Personal Access Tokens (PATs) to the JWT-only API handlers and
//! extracts the authenticated actor for the Git-over-HTTP endpoints.

use axum::extract::State;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use sea_orm::DatabaseConnection;

use crate::error;
use crate::AppState;

/// Resolve a Personal Access Token, honouring expiry and the owner's standing.
///
/// Returns the token together with the account it belongs to, so no caller has
/// to remember to look the owner up: a PAT is a standing delegation of that
/// account's rights, and deactivating the account has to revoke it. Resolving
/// the owner here rather than at each call site is what makes that true for
/// the REST middleware, git-over-HTTP and the registry's Basic auth at once.
/// `agents_enabled` is the server's own setting: without it the token of an
/// agent run resolves to nothing, like a revoked one.
pub(crate) async fn resolve_pat(
    db: &DatabaseConnection,
    db_write: &DatabaseConnection,
    agents_enabled: bool,
    token: &str,
) -> anyhow::Result<
    Option<(
        rg_db::entities::access_token::Model,
        rg_db::entities::user::Model,
    )>,
> {
    // Issuance hashes with the same function (`rg_db::token_digest`), so a token
    // minted by any path resolves here and nowhere else can disagree with it.
    let hash = rg_db::token_digest(token);

    let Some(tok) = rg_db::ops::token_ops::find_by_hash(db, &hash).await? else {
        return Ok(None);
    };
    if let Some(expires_at) = tok.expires_at {
        if expires_at < chrono::Utc::now() {
            return Ok(None); // expired
        }
    }
    if rg_core::auth::access_token::is_switched_off(&tok, agents_enabled) {
        tracing::warn!(
            user_id = tok.user_id,
            token_id = tok.id,
            "rejecting the token of an agent run: agents are switched off on this server"
        );
        return Ok(None);
    }
    // `None` as well for a bot whose owner cannot act: it has no standing of
    // its own (card_60a80311d512).
    let Some(owner) =
        rg_db::ops::user_ops::finalize_standing_credential_owner(db, tok.user_id).await?
    else {
        return Ok(None);
    };
    if !owner.is_usable() {
        tracing::warn!(
            user_id = tok.user_id,
            token_id = tok.id,
            "rejecting personal access token: account is disabled or gone"
        );
        return Ok(None);
    }
    // Usage time is observability, not part of the credential proof. Match the
    // SSH/deploy-key contract: record accepted use — at most once a minute per
    // token, so a burst of requests stays reads only — but do not turn a
    // write-only failure into either an invalid-token answer or an auth
    // outage. Lookup failures above still propagate because they leave the
    // credential's validity unknown.
    //
    // The stamp is a write on every authenticated door, so it queues on the
    // write pool rather than parking a reader's connection in SQLite's busy
    // handler (card_a84b25c9efbe). One statement, no transaction: nothing
    // here holds `db_write` while reaching for it again.
    if let Err(error) =
        rg_db::ops::token_ops::touch_last_used(db_write, tok.id, tok.last_used_at).await
    {
        tracing::warn!(
            token_id = tok.id,
            user_id = tok.user_id,
            error = %format!("{error:#}"),
            "failed to update personal access token usage time"
        );
    }
    Ok(Some((tok, owner)))
}

/// A credential presented in `Authorization` that names nothing live
/// (card_a4af86811bd9): an access token — its `ifp_` prefix says what it is —
/// whose row is gone (revoked, its agent run ended), expired, or whose owner
/// no longer stands; or a session token of this server past its expiry.
///
/// Served as anonymous, such a request read a public repository with
/// anonymous rights and got `404` for a private one, so a client with a dead
/// token was told the repository was gone. Every door that resolves these
/// credentials answers it `401` instead, before any resource is looked at, so
/// the answer says nothing about the resource. A request with no credential
/// at all is untouched, and so is a token of another kind (a CI job's, a
/// registry's), which its own door resolves.
#[derive(Debug)]
pub(crate) struct DeadCredential;

impl std::fmt::Display for DeadCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("bad credentials")
    }
}

impl std::error::Error for DeadCredential {}

/// A live access token without the `repo` scope, presented to git
/// (card_af72b8f5b26b).
///
/// Served as anonymous, such a request read a public repository as nobody and
/// was asked for a password by a private one. It is refused on both, although
/// anybody may read the first: the holder asked as this token, the REST API and
/// the registry refuse it as well, and one answer for every repository says
/// nothing about any of them. Reading without rights is what a request without
/// a credential is for.
#[derive(Debug)]
pub(crate) struct RepoScopeMissing;

impl std::fmt::Display for RepoScopeMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "personal access token scope denied: git needs a token with the 'repo' scope, \
             or no token at all to read a public repository",
        )
    }
}

impl std::error::Error for RepoScopeMissing {}

/// Whether `candidate`, which resolved to nothing live, is recognisably one of
/// this server's own user credentials — see [`DeadCredential`].
fn is_dead_own_credential(candidate: &str, jwt_secret: &str) -> bool {
    candidate.starts_with(rg_core::auth::access_token::ACCESS_TOKEN_PREFIX)
        || rg_core::auth::jwt::is_expired_session_token(candidate, jwt_secret)
}

/// Scope required when a PAT is used for a REST request.
///
/// A scope only controls which API family the token may enter. Normal user,
/// repository and administrator authorization is still enforced by handlers.
///
/// The decision is made from the path *string*, because this middleware is an
/// outer layer: it runs before axum has matched anything, so a `MatchedPath`
/// does not exist yet and the route table cannot be consulted here. That is a
/// constraint, not a licence — the level each route requires is declared in
/// `route_table::Access`, and this function has to agree with it. It drifted
/// once already, which is why `/runners/register` is named literally below.
///
/// `pub` so that agreement can be *checked* rather than reviewed:
/// `route_access_sweep_tests::every_instance_admin_route_demands_the_admin_pat_scope`
/// walks the whole table and holds the two statements against each other in
/// both directions.
pub fn required_pat_scope(path: &str) -> Option<&'static str> {
    if path.starts_with("/api-docs") {
        return None;
    }
    // Axum may expose either the original URI or the path with the nested
    // `/api/v1` prefix stripped, depending on which router layer is running.
    let path = path.strip_prefix("/api/v1").unwrap_or(path);
    // `/runners/register` is the one administrative route that does not live
    // under `/admin`: it is what hands a runner its token, so the credential
    // that may call it is an instance-admin session and its declared level is
    // `Access::InstanceAdmin`. Named here rather than inferred, and checked
    // from both sides by the sweep test — if the route stops being
    // instance-admin, this line has to go with it.
    if path.starts_with("/admin") || path == "/runners/register" {
        return Some("admin");
    }
    if path.starts_with("/users")
        || path.starts_with("/notifications")
        || path.starts_with("/auth")
        || path == "/ws/notifications"
    {
        return Some("user");
    }
    Some("repo")
}

/// Axum middleware: translate a valid Personal Access Token into an equivalent
/// `Authorization: Bearer <JWT>` so the JWT-only API handlers accept PATs.
///
/// Requests already carrying a valid JWT, or no credentials, pass through
/// unchanged. The PAT may be presented as `Bearer <pat>`, `token <pat>`, or
/// HTTP Basic auth (`user:pat`).
///
/// A PAT also leaves its [`TokenGrant`] in the request extensions and publishes
/// its narrowing to `rg-core` for the rest of the request — see
/// [`crate::agent_scope`]. Two of its rules are decided right here, before any
/// routing, because they are about the *token* and not the route:
///
/// - a token confined to MCP tools is refused everywhere except the MCP
///   endpoint and the calls that endpoint dispatches (the endpoint itself
///   decides which tools);
/// - a bot account's requests are counted against its own budget.
pub(crate) async fn pat_auth_middleware(
    State(state): State<AppState>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let path = req.uri().path().to_string();
    let required_scope = required_pat_scope(&path);
    let mcp_call = req
        .extensions()
        .get::<crate::agent_scope::McpToolCall>()
        .cloned();
    let grant = match pat_to_bearer_jwt(&state, req.headers(), required_scope).await {
        Ok(Some(Bridged { jwt, grant })) => {
            if let Ok(value) = format!("Bearer {jwt}").parse() {
                req.headers_mut().insert(header::AUTHORIZATION, value);
            }
            grant
        }
        Ok(None) => None,
        Err(err) => return err.into_response(),
    };
    // An inner call the MCP endpoint dispatched carries the JWT the outer
    // request was bridged to, plus the grant resolved for it then — both set
    // in-process, neither expressible by a client. The raw token never travels
    // twice; its narrowing does.
    let grant = grant.or_else(|| {
        mcp_call.as_ref().and_then(|_| {
            req.extensions()
                .get::<crate::agent_scope::TokenGrant>()
                .cloned()
        })
    });
    let Some(grant) = grant else {
        return next.run(req).await;
    };

    // Which tool an inner call may serve was decided by the MCP endpoint, the
    // only producer of `McpToolCall`, before it dispatched; what is left here is
    // the token used anywhere else.
    // A token allowed the git transport also reaches the LFS routes `git lfs`
    // moves objects through; nothing else (`agent_scope::is_git_lfs_transfer`).
    let lfs_for_git =
        grant.allows_git() && crate::agent_scope::is_git_lfs_transfer(req.method(), &path);
    if mcp_call.is_none()
        && grant.is_mcp_only()
        && !crate::agent_scope::is_mcp_endpoint(&path)
        && !lfs_for_git
    {
        return grant
            .deny(
                req.headers(),
                "this token may be used only through the MCP endpoint",
                serde_json::json!({
                    "reason": "mcp_only",
                    "method": req.method().as_str(),
                    "path": crate::log_redaction::redact_path(&path),
                }),
            )
            .await
            .into_response();
    }

    // The MCP endpoint's own request is what counts for a tool call; the
    // in-process calls it makes on the agent's behalf are not counted again.
    if mcp_call.is_none() {
        if let Err(wait) = spend_agent_request(&state, grant.owner()) {
            let refusal = error::AppError::rate_limited(AGENT_BUDGET_SPENT);
            return crate::rate_limit::blocked(refusal.into_response(), wait);
        }
    }

    let context = grant.credential_context(mcp_call.map(|call| call.tool));
    req.extensions_mut().insert(grant);
    rg_core::auth::credential_context::scope(context, next.run(req)).await
}

/// What a bot is told, at whichever door, once its budget is spent.
pub(crate) const AGENT_BUDGET_SPENT: &str =
    "this agent account has exhausted its request budget; try again later";

/// Count one request of `account` against the budget of a bot
/// (`[rate_limit].agent_max`). `Err` is a refusal, and how long until the
/// budget is whole again; a person has no such budget.
///
/// One budget per bot account, however many tokens, addresses or doors it uses,
/// so whoever authenticates a request calls this once for it: the REST
/// middleware, git-over-HTTP and the registry's token endpoint.
pub(crate) fn spend_agent_request(
    state: &AppState,
    account: &rg_db::entities::user::Model,
) -> Result<(), std::time::Duration> {
    if !account.is_bot() {
        return Ok(());
    }
    state
        .agent_rate_limiter
        .spend(&format!("agent:{}", account.id))
}

/// What [`pat_to_bearer_jwt`] hands the middleware: the JWT to put in front of
/// the handlers, and the token behind it when it was a PAT.
struct Bridged {
    jwt: String,
    grant: Option<crate::agent_scope::TokenGrant>,
}

/// If the Authorization header carries a valid PAT (and not already a valid
/// JWT), return a freshly-minted JWT for the token's owner. Returns the
/// existing JWT for a Basic-auth request that carries one. Otherwise `None`.
async fn pat_to_bearer_jwt(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    required_scope: Option<&str>,
) -> Result<Option<Bridged>, error::AppError> {
    let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    else {
        return Ok(None);
    };

    // Existing Bearer/token sessions need no rewriting. All other spellings
    // share the exact parser used by the outer session-standing gate.
    if auth
        .strip_prefix("Bearer ")
        .or_else(|| auth.strip_prefix("token "))
        .is_some_and(|token| rg_core::auth::jwt::validate_token(token, &state.jwt_secret).is_some())
    {
        return Ok(None);
    }
    let candidates = crate::api::auth::authorization_credentials(auth);

    let mut dead = false;
    for cand in candidates {
        // A Basic or scheme-less JWT already checked by the standing gate.
        if rg_core::auth::jwt::validate_token(&cand, &state.jwt_secret).is_some() {
            return Ok(Some(Bridged {
                jwt: cand,
                grant: None,
            }));
        }
        if let Some((pat, owner)) =
            resolve_pat(&state.db, &state.db_write, state.agents_enabled, &cand)
                .await
                .map_err(error::AppError::from)?
        {
            if let Some(scope) = required_scope
                .filter(|scope| !rg_core::auth::pat_scope::has_scope(&pat.scopes, scope))
            {
                // Reaching past the token's scope is the same kind of event as
                // reaching past its repositories, and the journal says so.
                crate::agent_scope::record_scope_denial(
                    &state.db,
                    &owner,
                    pat.id,
                    headers,
                    serde_json::json!({ "reason": "scope", "required_scope": scope }),
                )
                .await;
                return Err(error::AppError::forbidden(
                    "personal access token scope denied",
                ));
            }
            // Tagged with the token it came from. The generation still goes in
            // — `session_standing_middleware` compares it, and a PAT presented
            // by a disabled account must not sail past that — but a handler
            // minting something that outlives this request needs to know the
            // credential was a PAT, whose revocation is its row going away and
            // not a generation bump (card_e4e177acd095).
            let jwt = rg_core::auth::jwt::generate_token_for_pat(
                pat.user_id,
                &owner.username,
                owner.session_version,
                pat.id,
                &state.jwt_secret,
                1,
            )
            .map_err(error::AppError::from)?;
            let grant = crate::agent_scope::TokenGrant::load(&state.db, pat, owner)
                .await
                .map_err(error::AppError::from)?;
            return Ok(Some(Bridged {
                jwt,
                grant: Some(grant),
            }));
        }
        dead |= is_dead_own_credential(&cand, &state.jwt_secret);
    }
    if dead {
        return Err(error::AppError::unauthorized(DeadCredential.to_string()));
    }
    Ok(None)
}

/// Who is calling a git-over-HTTP endpoint, and through which token.
pub(crate) struct GitCredential {
    pub(crate) user_id: i64,
    /// The Personal Access Token presented, when it was one; `None` for a
    /// session JWT.
    pub(crate) grant: Option<crate::agent_scope::TokenGrant>,
}

/// Extract the authenticated caller from a git-over-HTTP request.
///
/// Supports both JWT session tokens and Personal Access Tokens (PATs),
/// presented either as `Authorization: Bearer <token>` or HTTP Basic auth
/// (`git clone https://user:<token>@host/...`). Returns `Ok(None)` for
/// anonymous access (public repos still work; private repos are then rejected)
/// and propagates failures while looking up a presented PAT.
///
/// Git is not behind the REST PAT middleware, so a PAT's narrowing travels out
/// of here with it and the git handlers apply it themselves.
pub(crate) async fn extract_git_credential(
    state: &AppState,
    headers: &axum::http::HeaderMap,
) -> anyhow::Result<Option<GitCredential>> {
    let Some(auth_str) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    else {
        return Ok(None);
    };

    let candidates: Vec<&str> = if let Some(token) = auth_str.strip_prefix("Bearer ") {
        vec![token]
    } else if let Some(encoded) = auth_str.strip_prefix("Basic ") {
        use base64::Engine as _;
        let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(encoded) else {
            return Ok(None);
        };
        let Ok(credentials) = String::from_utf8(decoded) else {
            return Ok(None);
        };
        // RFC 7617 allows no control character here, and PostgreSQL cannot
        // compare a name with a NUL in it.
        if credentials.contains('\0') {
            return Ok(None);
        }
        let Some((username, password)) = credentials.split_once(':') else {
            return Ok(None);
        };
        // Git clients carry the token in either the password (`user:token`) or
        // the username (`token:x-oauth-basic`) field — try both, JWT then PAT.
        return git_credential_from(
            state,
            headers,
            [password, username]
                .into_iter()
                .filter(|candidate| !candidate.is_empty()),
        )
        .await;
    } else {
        Vec::new()
    };
    git_credential_from(state, headers, candidates.into_iter()).await
}

/// The first candidate that resolves, `None` when none was presented.
///
/// Fails with [`RepoScopeMissing`] when that first one is a token not meant for
/// git, and with [`DeadCredential`] when one of this server's own credentials
/// was presented and resolved to nothing live.
async fn git_credential_from<'a>(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    candidates: impl Iterator<Item = &'a str>,
) -> anyhow::Result<Option<GitCredential>> {
    let mut dead = false;
    for candidate in candidates {
        // JWT session token first, then a PAT.
        if let Some(claims) = rg_core::auth::jwt::validate_token(candidate, &state.jwt_secret) {
            return Ok(claims.sub.parse().ok().map(|user_id| GitCredential {
                user_id,
                grant: None,
            }));
        }
        if let Some((pat, owner)) =
            resolve_pat(&state.db, &state.db_write, state.agents_enabled, candidate).await?
        {
            if !rg_core::auth::pat_scope::has_scope(&pat.scopes, "repo") {
                crate::agent_scope::record_scope_denial(
                    &state.db,
                    &owner,
                    pat.id,
                    headers,
                    serde_json::json!({
                        "reason": "scope",
                        "required_scope": "repo",
                        "transport": "git",
                    }),
                )
                .await;
                return Err(anyhow::Error::new(RepoScopeMissing));
            }
            let user_id = pat.user_id;
            let grant = crate::agent_scope::TokenGrant::load(&state.db, pat, owner).await?;
            return Ok(Some(GitCredential {
                user_id,
                grant: Some(grant),
            }));
        }
        dead |= is_dead_own_credential(candidate, &state.jwt_secret);
    }
    if dead {
        return Err(anyhow::Error::new(DeadCredential));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::resolve_pat;
    use sea_orm::{ActiveModelTrait, ActiveValue::NotSet, ConnectionTrait, Set};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

    impl CapturedLogs {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().expect("log lock").clone()).expect("logs are UTF-8")
        }
    }

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("log lock").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl tracing_subscriber::fmt::MakeWriter<'_> for CapturedLogs {
        type Writer = CapturedLogs;

        fn make_writer(&self) -> Self::Writer {
            self.clone()
        }
    }

    async fn pat_fixture() -> (rg_db::DatabaseConnection, String, i64) {
        use sea_orm::{ConnectOptions, Database};

        let mut options = ConnectOptions::new("sqlite::memory:");
        options.max_connections(1);
        let db = Database::connect(options)
            .await
            .expect("connect to in-memory db");
        rg_db::run_migrations(&db).await.expect("run migrations");
        let (raw, token_id) = seed_pat(&db).await;
        (db, raw, token_id)
    }

    /// A PAT owner and a never-used token in `db`: the raw token and its id.
    async fn seed_pat(db: &rg_db::DatabaseConnection) -> (String, i64) {
        use sha2::{Digest, Sha256};

        let now = chrono::Utc::now();
        rg_db::entities::user::ActiveModel {
            id: Set(1),
            username: Set("pat-touch".to_string()),
            email: Set("pat-touch@example.test".to_string()),
            password_hash: Set("x".to_string()),
            is_admin: Set(false),
            is_active: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert PAT owner");

        let raw = "ifp_touch_failure_fixture".to_string();
        let hash = format!("{:x}", Sha256::digest(raw.as_bytes()));
        let token = rg_db::ops::token_ops::create(
            db,
            rg_db::entities::access_token::ActiveModel {
                id: NotSet,
                user_id: Set(1),
                name: Set("touch failure".to_string()),
                token_hash: Set(hash),
                scopes: Set("user, repo".to_string()),
                expires_at: Set(None),
                last_used_at: Set(None),
                created_at: Set(chrono::Utc::now()),
                ..Default::default()
            },
            &[],
        )
        .await
        .expect("create PAT");
        (raw, token.id)
    }

    /// A token issued by `rg_core::auth::access_token::issue` — the one path
    /// both the PAT and the bot-token handlers mint through — is the token this
    /// resolver accepts, and nothing near it is (card_1274e045904e). Issuance
    /// and verification each hash on their own side; this is where they have
    /// to meet.
    #[tokio::test]
    async fn an_issued_access_token_is_the_one_the_resolver_accepts() {
        let (db, _, _) = pat_fixture().await;
        let issued = rg_core::auth::access_token::issue(
            &db,
            rg_core::auth::access_token::NewAccessToken {
                user_id: 1,
                name: "issued".to_string(),
                scopes: "repo".to_string(),
                expires_at: None,
                repository_ids: None,
                mcp_tools: None,
                deny_protected_merge: false,
                write_ref_prefix: None,
                allow_git: false,
                agent_run_attempt_id: None,
            },
        )
        .await
        .expect("issue a token");

        let (token, owner) = resolve_pat(&db, &db, true, &issued.raw)
            .await
            .expect("resolve")
            .expect("the issued token authenticates");
        assert_eq!((token.id, owner.id), (issued.token.id, 1));

        let mut altered = issued.raw.clone();
        let last = altered.pop().expect("a non-empty token");
        altered.push(if last == '0' { '1' } else { '0' });
        assert!(resolve_pat(&db, &db, true, &altered)
            .await
            .expect("resolve")
            .is_none());
    }

    /// card_a84b25c9efbe: the usage stamp is a write on every door a PAT opens,
    /// so it queues on the write pool; the credential lookups stay on the
    /// shared one. On a file-backed SQLite database the two are separate pools.
    #[tokio::test]
    async fn the_usage_stamp_is_written_through_the_write_pool() {
        use std::sync::{Arc, Mutex};

        let dir = tempfile::tempdir().expect("temporary directory");
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("pat.db").display());
        let mut db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
            .await
            .expect("open the shared pool");
        rg_db::run_migrations(&db).await.expect("run migrations");
        let (raw, _) = seed_pat(&db).await;
        let mut db_write = rg_db::open_write_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, &db)
            .await
            .expect("open the write pool");

        let record = |pool: &mut rg_db::DatabaseConnection| {
            let sent: Arc<Mutex<Vec<String>>> = Arc::default();
            let sink = Arc::clone(&sent);
            pool.set_metric_callback(move |info| {
                sink.lock().unwrap().push(info.statement.sql.clone());
            });
            sent
        };
        let on_shared = record(&mut db);
        let on_write = record(&mut db_write);

        resolve_pat(&db, &db_write, true, &raw)
            .await
            .expect("resolve")
            .expect("a valid PAT");

        let writes = |sent: &Arc<Mutex<Vec<String>>>| -> Vec<String> {
            sent.lock()
                .unwrap()
                .iter()
                .filter(|sql| sql.trim_start().to_ascii_uppercase().starts_with("UPDATE"))
                .cloned()
                .collect()
        };
        let stamped = writes(&on_write);
        assert!(
            stamped.iter().any(|sql| sql.contains("access_tokens")),
            "the usage stamp did not go through the write pool: {stamped:?}"
        );
        assert_eq!(
            writes(&on_shared),
            Vec::<String>::new(),
            "a write on the shared pool"
        );
    }

    /// A write-only failure cannot invalidate a credential that was already
    /// proven by healthy reads, but it must remain visible to the operator.
    #[tokio::test]
    async fn failed_last_used_touch_is_best_effort_and_logged() {
        let (db, raw, token_id) = pat_fixture().await;
        db.execute_unprepared(
            "CREATE TRIGGER fail_pat_touch BEFORE UPDATE ON access_tokens \
             BEGIN SELECT RAISE(ABORT, 'injected PAT touch failure'); END;",
        )
        .await
        .expect("arm PAT touch failure");
        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let resolved = resolve_pat(&db, &db, true, &raw)
            .await
            .expect("resolve valid PAT");

        assert!(
            resolved.is_some(),
            "usage bookkeeping must not reject the PAT"
        );
        let stored = rg_db::ops::token_ops::find_by_id(&db, token_id)
            .await
            .expect("reload PAT")
            .expect("PAT still exists");
        assert_eq!(
            stored.last_used_at, None,
            "the injected write really failed"
        );
        let rendered = logs.text();
        assert!(
            rendered.contains("failed to update personal access token usage time"),
            "{rendered}"
        );
        assert!(
            rendered.contains("injected PAT touch failure"),
            "{rendered}"
        );
    }

    /// Owner finalization is part of the credential proof, unlike usage
    /// bookkeeping. A failed database read must therefore remain an error and
    /// must happen before `last_used_at` is touched.
    ///
    /// The fault is a column the owner read selects and nothing before it does:
    /// the token lookup reads `access_tokens` only, so the failure lands on the
    /// finalizer and on nothing else.
    #[tokio::test]
    async fn failed_owner_finalization_is_not_an_invalid_pat() {
        let (db, raw, token_id) = pat_fixture().await;
        db.execute_unprepared(
            "ALTER TABLE users RENAME COLUMN deleted_at TO deleted_at_unreadable",
        )
        .await
        .expect("arm PAT owner-finalization failure");

        let error = resolve_pat(&db, &db, true, &raw)
            .await
            .expect_err("owner-finalization failure became an invalid PAT");
        assert!(
            format!("{error:#}").contains("read standing credential owner"),
            "the error did not come from the owner finalizer: {error:#}"
        );
        let stored = rg_db::ops::token_ops::find_by_id(&db, token_id)
            .await
            .expect("reload PAT")
            .expect("PAT still exists");
        assert_eq!(
            stored.last_used_at, None,
            "usage bookkeeping ran before mandatory owner finalization"
        );
    }

    /// The token lookup does not read the owner; the finalizer is the first
    /// and only read of it. A retirement or deletion committed before that read
    /// is therefore exactly the loss the finalizer has to catch, and the
    /// resolver must publish neither the owner nor a usage timestamp after it.
    #[tokio::test]
    async fn retirement_or_delete_wins_pat_owner_finalization() {
        for delete in [false, true] {
            let (db, raw, token_id) = pat_fixture().await;
            db.execute_unprepared(if delete {
                "DELETE FROM users WHERE id = 1"
            } else {
                "UPDATE users SET deleted_at = CURRENT_TIMESTAMP, updated_at = CURRENT_TIMESTAMP \
                 WHERE id = 1"
            })
            .await
            .expect("retire or delete the PAT owner");

            assert!(
                resolve_pat(&db, &db, true, &raw)
                    .await
                    .expect("lifecycle loss is not a database failure")
                    .is_none(),
                "PAT resolver published a stale owner after lifecycle loss"
            );
            let stored = rg_db::ops::token_ops::find_by_id(&db, token_id)
                .await
                .expect("reload PAT after lifecycle loss");
            if delete {
                assert!(
                    stored.is_none(),
                    "account deletion did not cascade to its PAT"
                );
            } else {
                assert_eq!(
                    stored
                        .expect("retirement must not delete the PAT")
                        .last_used_at,
                    None,
                    "a rejected PAT was recorded as used"
                );
            }
        }
    }

    /// card_b83b9bc36e3a: a PAT used again within the usage-stamp window is
    /// served from reads alone. Any write on `users` or `access_tokens` after
    /// the first use aborts here, so a fence that takes the owner's row lock,
    /// or a stamp written on every request, turns this red.
    #[tokio::test]
    async fn a_repeated_pat_request_writes_nothing() {
        let (db, raw, token_id) = pat_fixture().await;
        resolve_pat(&db, &db, true, &raw)
            .await
            .expect("first use")
            .expect("first use resolves");
        let stamped = rg_db::ops::token_ops::find_by_id(&db, token_id)
            .await
            .expect("reload PAT")
            .expect("PAT exists")
            .last_used_at;
        assert!(stamped.is_some(), "the first use was not recorded");

        for table in ["users", "access_tokens"] {
            db.execute_unprepared(&format!(
                "CREATE TRIGGER no_write_{table} BEFORE UPDATE ON {table} \
                 BEGIN SELECT RAISE(ABORT, 'a repeated PAT request wrote {table}'); END;"
            ))
            .await
            .expect("forbid writes");
        }
        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let resolved = resolve_pat(&db, &db, true, &raw)
            .await
            .expect("a repeated PAT request must not need a write");
        assert!(resolved.is_some(), "the repeated request was refused");
        let rendered = logs.text();
        assert!(
            !rendered.contains("wrote"),
            "a repeated PAT request attempted a write: {rendered}"
        );
    }
}
