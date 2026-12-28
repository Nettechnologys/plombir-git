//! `docs/credentials.md`, executed (card_91156df41056).
//!
//! The document says what every credential opens. Here its table is read back
//! and each cell becomes one request against a real server, so the table can be
//! neither stale nor short:
//!
//! - a route the server mounts belongs to a door ([`door_of`]), worked out from
//!   the access its row of the route table declares and from the extractor its
//!   handler takes. A door without a row fails, and so does an extractor or a
//!   transport this file has never heard of;
//! - code that recognises a secret is listed in [`RECOGNISERS`] with the columns
//!   it stands for. A new one fails until it is given a column, or a reason not
//!   to have one;
//! - a row nothing opens, and a column that opens nothing, prove a broken
//!   request or a dead credential rather than a refusal, and fail as such.
//!
//! It lives in this binary because `GET /metrics` answers `200` only where the
//! Prometheus registry is installed, which is process-wide.

use std::collections::{BTreeMap, BTreeSet};

use rg_db::sea_orm::{ActiveValue::Set, NotSet};
use rg_http::route_table::{Access, RouteFact};
use sha2::{Digest as _, Sha256};

use crate::common::source_scan::{
    anchored_aliases, crate_relative, handler_type_name, handlers, param_type,
    production_rust_code_only, relative, rust_files, signature_params, src_root, workspace_crates,
};
use crate::common::{
    build_test_app_state_with, register_full, seed_artifact, setup_test_db, wait_for_listener,
    StateOverrides,
};

const DOCUMENT: &str = include_str!("../../../../docs/credentials.md");

const OWNER: &str = "cred-owner";
const REPO: &str = "vault";
const PASSWORD: &str = "Qz7$wRtm";
const JWT_SECRET: &str = "test-secret-key";
const METRICS_TOKEN: &str = "scrape-me-and-nothing-else";

// ── The document ───────────────────────────────────────────────────────────

struct Row {
    door: String,
    method: String,
    /// The route as the route table spells it.
    route: String,
    query: Option<String>,
    sent_as: String,
    expected: BTreeMap<String, u16>,
}

impl Row {
    fn label(&self) -> String {
        format!("{} {} ({})", self.method, self.route, self.sent_as)
    }
}

/// The cells of every line of the table whose first heading is `heading`.
fn table(heading: &str) -> Vec<Vec<String>> {
    let cells = |line: &str| -> Vec<String> {
        line.trim()
            .trim_matches('|')
            .split('|')
            .map(|cell| cell.trim().to_string())
            .collect()
    };
    let lines: Vec<Vec<String>> = DOCUMENT
        .lines()
        .skip_while(|line| !line.starts_with(&format!("| {heading} |")))
        .take_while(|line| line.starts_with('|'))
        .map(cells)
        .collect();
    assert!(lines.len() > 2, "no table under `{heading}`");
    lines
}

fn rows() -> (Vec<String>, Vec<Row>) {
    let lines = table("Door");
    let columns = lines[0][3..].to_vec();
    let rows = lines[2..]
        .iter()
        .map(|cells| {
            assert_eq!(cells.len(), lines[0].len(), "a ragged row: {cells:?}");
            let request = cells[1].trim_matches('`');
            let (method, address) = request.split_once(' ').expect("`METHOD /address`");
            let (route, query) = match address.split_once('?') {
                Some((route, query)) => (route, Some(query.to_string())),
                None => (address, None),
            };
            Row {
                door: cells[0].clone(),
                method: method.to_string(),
                route: route.to_string(),
                query,
                sent_as: cells[2].clone(),
                expected: columns
                    .iter()
                    .cloned()
                    .zip(cells[3..].iter().map(|cell| {
                        cell.parse()
                            .unwrap_or_else(|_| panic!("`{cell}` is not a status: {cells:?}"))
                    }))
                    .collect(),
            }
        })
        .collect();
    (columns, rows)
}

// ── Doors ──────────────────────────────────────────────────────────────────

/// What a handler asks of its caller, by the extractor it takes, strictest
/// first. Every extractor of the crate is here; see [`unknown_extractors`].
const EXTRACTORS: &[(&str, Option<&str>)] = &[
    ("SudoUser", Some(", recent login")),
    ("SessionUser", Some(", login session")),
    ("LoginSession", Some(", login session")),
    ("CiRead", Some(", CI job may read")),
    ("AuthUser", Some("")),
    ("InstanceAdmin", Some("")),
    ("OrgRead", Some("")),
    ("OrgAdmin", Some("")),
    ("OrgOwner", Some("")),
    ("RepoRead", Some("")),
    ("RepoAuthRead", Some("")),
    ("RepoWrite", Some("")),
    ("RepoOwner", Some("")),
    ("RepoAdmin", Some("")),
    ("NamespaceWrite", Some("")),
    ("NamespaceCreate", Some("")),
    ("NamespaceAsked", Some("")),
    ("AnchoredRead", Some("")),
    ("AnchoredWrite", Some("")),
    // They read the request, not the caller.
    ("InQuery", None),
    ("PullHead", None),
    ("Asked", None),
];

/// Doors of their own among the routes that declare an ordinary access level:
/// their handlers read a credential no extractor stands for.
const DOORS_BY_ADDRESS: &[(&str, &str)] = &[
    ("/metrics", "Metrics"),
    ("/v2/auth/token", "Container registry, sign-in"),
    ("/api/v1/mcp", "MCP"),
];

/// `Access::Foreign` routes, by the note of their gate.
const FOREIGN_DOORS: &[(&str, &str)] = &[
    ("git-over-HTTP", "Git"),
    ("OCI registry: registry-scoped", "Container registry"),
    (
        "OCI registry: `WWW-Authenticate`",
        "Container registry, version check",
    ),
    ("Git LFS batch protocol", "Git LFS objects"),
    ("Git LFS locking protocol", "Git LFS locks"),
    ("CI runner", "CI runner"),
    ("CI job token", "CI job identity"),
    ("WebSocket: session from", "Notification socket"),
    ("WebSocket: session via", "Job log socket"),
];

/// The extractors each handler takes, by the name its route records.
fn extractors_by_handler() -> BTreeMap<String, Vec<String>> {
    let anchored: BTreeMap<String, String> = anchored_aliases()
        .into_iter()
        .map(|anchor| (anchor.alias, format!("Anchored{:?}", anchor.kind)))
        .collect();
    let mut files = Vec::new();
    rust_files(&src_root(), &mut files);
    let mut found = BTreeMap::new();
    for file in &files {
        let text = std::fs::read_to_string(file).expect("read source file");
        for handler in handlers(&text) {
            let params = signature_params(&text, &handler.name).unwrap_or_default();
            // `Result<SudoUser, _>` leaves the decision to the handler, which
            // asks for the proof only of some requests: not a door of its own.
            let types = params
                .iter()
                .filter_map(|param| param_type(param))
                .filter_map(|ty| ty.split('<').next()?.rsplit("::").next())
                .map(|name| {
                    let name = name.trim();
                    anchored
                        .get(name)
                        .cloned()
                        .unwrap_or_else(|| name.to_string())
                })
                .collect();
            found.insert(handler_type_name(&relative(file), &handler.name), types);
        }
    }
    found
}

/// The door a route is part of: what the document calls every address that
/// treats credentials the way this one does.
fn door_of(fact: &RouteFact, handlers: &BTreeMap<String, Vec<String>>) -> Result<String, String> {
    if let Some((_, door)) = DOORS_BY_ADDRESS.iter().find(|(path, _)| *path == fact.path) {
        return Ok((*door).to_string());
    }
    if let Access::Foreign(gate) = fact.access {
        return FOREIGN_DOORS
            .iter()
            .find(|(note, _)| gate.note().starts_with(note))
            .map(|(_, door)| (*door).to_string())
            .ok_or_else(|| {
                format!(
                    "{} is gated by \"{}\", which no door stands for",
                    fact.label(),
                    gate.note()
                )
            });
    }
    // Behind the token bridge an address belongs to the scope it asks for.
    let area = if fact.path.starts_with("/api/v1/") {
        match rg_http::pat_auth::required_pat_scope(&fact.path) {
            Some("repo") => "Repository area",
            Some("user") => "Account area",
            Some("admin") => "Administration",
            other => return Err(format!("{} asks for the scope {other:?}", fact.label())),
        }
    } else if fact.path.starts_with("/api-docs/") {
        "API description"
    } else {
        "Server"
    };
    if fact.access.is_public() {
        return Ok(format!("{area}, open"));
    }
    let taken = handlers
        .get(fact.handler)
        .ok_or_else(|| format!("the source of {} was not found", fact.handler))?;
    EXTRACTORS
        .iter()
        .find_map(|(name, door)| door.filter(|_| taken.iter().any(|taken| taken == name)))
        .map(|suffix| format!("{area}{suffix}"))
        .ok_or_else(|| {
            format!(
                "{} takes none of the extractors that ask who is calling",
                fact.label()
            )
        })
}

/// Extractors this crate implements that [`EXTRACTORS`] does not name, and
/// names there that are gone.
fn unknown_extractors() -> Vec<String> {
    let mut files = Vec::new();
    rust_files(&src_root(), &mut files);
    let mut implemented = BTreeSet::new();
    for file in &files {
        let code = production_rust_code_only(&std::fs::read_to_string(file).expect("read source"));
        // `rustfmt` breaks a long header, so it is read up to its brace.
        for header in code.split("\nimpl").skip(1) {
            let header = header.split('{').next().unwrap_or_default();
            let header = header.split_whitespace().collect::<Vec<_>>().join(" ");
            let header = header.split(" where ").next().unwrap_or_default();
            let Some((of, target)) = header.split_once(" for ") else {
                continue;
            };
            if of.contains("FromRequestParts<") || of.contains("FromRequest<") {
                let name: String = target
                    .rsplit("::")
                    .next()
                    .unwrap_or(target)
                    .chars()
                    .take_while(|c| c.is_alphanumeric())
                    .collect();
                implemented.insert(name);
            }
        }
    }
    let named: BTreeSet<String> = EXTRACTORS.iter().map(|(n, _)| (*n).to_string()).collect();
    implemented
        .symmetric_difference(&named)
        .map(|name| format!("the extractor `{name}` is on one side only"))
        .collect()
}

// ── Credentials ────────────────────────────────────────────────────────────

enum Stands {
    /// The columns of the table this code recognises.
    For(&'static [&'static str]),
    /// It recognises something that opens no door, and why.
    Not(&'static str),
}
use Stands::{For, Not};

const ISSUES: Stands = Not("makes the credential, recognises nothing");
const MAILED_LINK: Stands = Not("a link sent by mail, spent on the one form it opens");
const SSO_STATE: Stands = Not("ties an SSO answer to the browser that asked for it");
const MESSAGE_KEY: Stands = Not("names a message or its recipient, not a caller");

const PASSWORD_FORM: Stands = Not("the account password, on the form that asks for it");
const PASSWORD_CHECK: Stands = Not("compares a password; who asked for it is listed apart");
const COOKIE_JAR: Stands = Not("finds a cookie by name; what is in it is checked elsewhere");
const PASSKEY_STATE: Stands = Not("ties a passkey ceremony to the browser that began it");

/// Every function that recognises a secret, or reads what a request brings one
/// in: `Authorization`, a cookie, a header of a client's own.
const RECOGNISERS: &[(&str, Stands)] = &[
    ("rg-core/src/auth/access_token.rs::token_row", ISSUES),
    (
        "rg-core/src/auth/ci_token.rs::validate_ci_token_signature",
        For(&["job"]),
    ),
    (
        "rg-core/src/auth/ci_token.rs::append_word",
        Not("keeps the token out of a stored log"),
    ),
    (
        "rg-core/src/auth/jwt.rs::mfa_proof_binding",
        Not("a claim inside a session"),
    ),
    (
        "rg-core/src/auth/jwt.rs::validate_token",
        For(&["cookie", "session"]),
    ),
    (
        "rg-core/src/auth/jwt.rs::is_expired_session_token",
        Not("tells a session that ran out from a stranger's token"),
    ),
    (
        "rg-core/src/auth/jwt.rs::validate_mfa_challenge",
        For(&["mfa"]),
    ),
    (
        "rg-core/src/auth/oci_token.rs::validate_oci_token",
        For(&["registry"]),
    ),
    (
        "rg-core/src/auth/totp.rs::matching_step_at",
        Not("the code of a second factor, spent on the sign-in that asked for it"),
    ),
    (
        "rg-core/src/auth/webauthn.rs::unseal_state",
        Not("the state of a passkey ceremony, worth nothing without the passkey"),
    ),
    (
        "rg-core/src/auth/password.rs::verify_password",
        PASSWORD_CHECK,
    ),
    (
        "rg-core/src/auth/password.rs::verify_password_blocking",
        PASSWORD_CHECK,
    ),
    (
        "rg-core/src/auth/password.rs::verify_password_or_dummy",
        PASSWORD_CHECK,
    ),
    (
        "rg-core/src/auth/password.rs::verify_password_or_dummy_blocking",
        PASSWORD_CHECK,
    ),
    (
        "rg-core/src/auth/password.rs::burn_dummy_verification_blocking",
        PASSWORD_CHECK,
    ),
    ("rg-core/src/lfs/service.rs::sign_action_url", ISSUES),
    (
        "rg-core/src/lfs/service.rs::verify_action_url",
        Not("an address that is its own credential, for the one object it names"),
    ),
    ("rg-core/src/lfs/service.rs::sign_ssh_grant", ISSUES),
    (
        "rg-core/src/lfs/service.rs::verify_ssh_grant",
        For(&["ssh-lfs"]),
    ),
    ("rg-core/src/notification/browser.rs::mac", MESSAGE_KEY),
    ("rg-core/src/notification/browser.rs::verify", MESSAGE_KEY),
    ("rg-core/src/notification/browser.rs::complete", MESSAGE_KEY),
    ("rg-core/src/notification/dispatch.rs::prepare", MESSAGE_KEY),
    (
        "rg-core/src/notification/settings.rs::enqueue_previous",
        MESSAGE_KEY,
    ),
    ("rg-core/src/user/account.rs::new_link_token", ISSUES),
    ("rg-core/src/user/account.rs::confirm", MAILED_LINK),
    (
        "rg-core/src/user/account.rs::change_password",
        PASSWORD_FORM,
    ),
    (
        "rg-core/src/user/registration.rs::accepts",
        Not("the setup token, spent on registering the first administrator"),
    ),
    ("rg-core/src/user/service.rs::new_reset_token", ISSUES),
    ("rg-core/src/user/service.rs::reset_password", MAILED_LINK),
    (
        "rg-core/src/user/service.rs::verify_local_login",
        PASSWORD_FORM,
    ),
    (
        "rg-core/src/webhook/service.rs::deliver",
        Not("signs what this server sends"),
    ),
    (
        "rg-db/src/ops/notification_delivery_ops.rs::destination_hash",
        MESSAGE_KEY,
    ),
    (
        "rg-db/src/ops/notification_delivery_ops.rs::thread_event_id",
        MESSAGE_KEY,
    ),
    ("rg-db/src/ops/runner_ops.rs::register_runner_once", ISSUES),
    (
        "rg-db/src/ops/runner_ops.rs::find_by_token",
        For(&["runner"]),
    ),
    (
        "rg-http/src/api/account.rs::set_initial_password",
        PASSWORD_FORM,
    ),
    (
        "rg-http/src/api/auth.rs::extract_token_from_cookie",
        For(&["cookie"]),
    ),
    ("rg-http/src/api/auth.rs::cookie_value", COOKIE_JAR),
    ("rg-http/src/api/auth.rs::cookie_values", COOKIE_JAR),
    ("rg-http/src/api/auth.rs::remove_auth_cookie", COOKIE_JAR),
    (
        "rg-http/src/api/auth.rs::bearer_subprotocols",
        For(&["session"]),
    ),
    (
        "rg-http/src/api/auth.rs::extract_bearer_claims",
        For(&["session"]),
    ),
    (
        "rg-http/src/api/auth.rs::presented_session_versions",
        For(&["session"]),
    ),
    (
        "rg-http/src/api/auth.rs::extract_ci_job_claims",
        For(&["job"]),
    ),
    (
        "rg-http/src/api/browser_notifications.rs::bootstrap",
        MESSAGE_KEY,
    ),
    (
        "rg-http/src/api/browser_notifications.rs::completed",
        MESSAGE_KEY,
    ),
    ("rg-http/src/api/ci_oidc.rs::bearer", For(&["job"])),
    (
        "rg-http/src/api/lfs.rs::presented_ssh_grant",
        For(&["ssh-lfs"]),
    ),
    (
        "rg-http/src/api/mcp.rs::mcp_endpoint",
        Not("passes on what the token bridge has already recognised"),
    ),
    (
        "rg-http/src/api/mfa.rs::extract_mfa_challenge",
        For(&["mfa"]),
    ),
    (
        "rg-http/src/api/mfa.rs::confirm_account_password",
        PASSWORD_FORM,
    ),
    ("rg-http/src/api/passkeys.rs::extract_cookie", PASSKEY_STATE),
    (
        "rg-http/src/api/runners.rs::authenticate_runner",
        For(&["runner"]),
    ),
    ("rg-http/src/api/sso.rs::read_session_choice", SSO_STATE),
    ("rg-http/src/api/sso.rs::verify_state_cookie", SSO_STATE),
    ("rg-http/src/api/sso.rs::intent_cookie_raw", SSO_STATE),
    ("rg-http/src/api/sso.rs::read_intent", SSO_STATE),
    ("rg-http/src/api/sso.rs::intent_cookie_value", SSO_STATE),
    (
        "rg-http/src/api/sso.rs::link_intent_cookie_value",
        SSO_STATE,
    ),
    ("rg-http/src/api/sso.rs::set_state_cookie", SSO_STATE),
    ("rg-http/src/api/sso.rs::start_link", SSO_STATE),
    ("rg-http/src/api/sso.rs::reauthenticate", SSO_STATE),
    ("rg-http/src/api/sso.rs::sign_cookie_value", SSO_STATE),
    ("rg-http/src/api/sso.rs::intent_mac", SSO_STATE),
    (
        "rg-http/src/api/users.rs::refresh_session",
        For(&["cookie"]),
    ),
    (
        "rg-http/src/api/webhooks_external.rs::verify_hub_signature",
        Not("a second lock on a door the caller's own credential opens"),
    ),
    ("rg-http/src/metrics.rs::admits", For(&["metrics"])),
    (
        "rg-http/src/oci.rs::bearer_token",
        For(&["session", "registry"]),
    ),
    ("rg-http/src/oci.rs::authenticate_basic", For(&["repo"])),
    (
        "rg-http/src/pat_auth.rs::resolve_pat",
        For(&["repo", "user", "admin", "tools", "run"]),
    ),
    (
        "rg-http/src/pat_auth.rs::pat_to_bearer_jwt",
        For(&["session", "repo", "user", "admin", "tools", "run"]),
    ),
    (
        "rg-http/src/pat_auth.rs::extract_git_credential",
        For(&["session", "repo", "run"]),
    ),
    (
        "rg-http/src/registry_challenge.rs::accept_nuget_api_key",
        For(&["session", "repo"]),
    ),
    (
        "rg-http/src/same_origin.rs::carries_session_cookie",
        Not("asks where a request came from when it brings the cookie"),
    ),
    (
        "rg-ssh/src/lib.rs::password_verdict",
        Not("the account password over SSH, which has no address here"),
    ),
];

/// What recognising a secret looks like in this tree.
const RECOGNISING: &[&str] = &[
    "decode::<",
    "token_digest(",
    "new_from_slice(",
    ".ct_eq(",
    ".verify_slice(",
    "jsonwebtoken::decode(",
    "verify_password",
    "header::COOKIE",
    ".get(COOKIE)",
    ".get(\"cookie\")",
    ".get_all(\"cookie\")",
    "cookie_value(",
    "cookie_values(",
    ".get(\"sec-websocket-protocol\")",
    ".get(\"x-nuget-apikey\")",
    ".get(AUTHORIZATION)",
    ".get_all(header::AUTHORIZATION)",
    ".get(header::AUTHORIZATION)",
    ".get(axum::http::header::AUTHORIZATION)",
    ".get(\"authorization\")",
];

/// `crate/src/file.rs::function` of every production line that matches
/// [`RECOGNISING`].
fn recognising_functions() -> BTreeSet<String> {
    let mut files = Vec::new();
    rust_files(&workspace_crates(), &mut files);
    let mut found = BTreeSet::new();
    for file in &files {
        let name = crate_relative(file);
        if !name.contains("/src/") || name.starts_with("rg-db-migration/") {
            continue;
        }
        let text = std::fs::read_to_string(file).expect("read source file");
        let code = production_rust_code_only(&text);
        let mut function = String::from("?");
        for (line, code) in text.lines().zip(code.lines()) {
            if let Some((_, declared)) = code.split_once("fn ") {
                let declared: String = declared
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                if !declared.is_empty() {
                    function = declared;
                }
            }
            let recognises = RECOGNISING.iter().any(|needle| {
                // The code view blanks literals, so only what precedes one is
                // looked for there.
                let bare = needle.split('"').next().unwrap_or(needle);
                line.match_indices(needle)
                    .any(|(at, _)| code.get(at..).is_some_and(|rest| rest.starts_with(bare)))
            });
            if recognises && function != "token_digest" {
                found.insert(format!("{name}::{function}"));
            }
        }
    }
    found
}

// ── The person and everything they hold ────────────────────────────────────

struct Fixture {
    base: String,
    http: reqwest::Client,
    facts: Vec<RouteFact>,
    held: BTreeMap<&'static str, String>,
    artifact_id: i64,
    runner_id: i64,
    job_id: i64,
    /// Spent one at a time, by whoever `mfa/verify` lets in.
    backup_codes: std::sync::Mutex<Vec<String>>,
    _dir: tempfile::TempDir,
}

/// The code an authenticator shows right now.
fn totp_now(secret: &str) -> String {
    let secret = totp_rs::Secret::Encoded(secret.to_string())
        .to_bytes()
        .expect("a base32 secret");
    totp_rs::TOTP::new(
        totp_rs::Algorithm::SHA1,
        6,
        1,
        30,
        secret,
        None,
        String::new(),
    )
    .expect("an authenticator")
    .generate_current()
    .expect("a clock after the epoch")
}

async fn answered(request: reqwest::RequestBuilder) -> serde_json::Value {
    let response = request.send().await.expect("fixture request");
    let status = response.status();
    let body = response.text().await.expect("fixture body");
    assert!(
        status.is_success(),
        "the fixture was refused: {status} {body}"
    );
    serde_json::from_str(&body).unwrap_or_default()
}

/// Pass the password of the sign-in and keep the cookie that owes the rest.
async fn half_signed_in(http: &reqwest::Client, base: &str) -> String {
    let response = http
        .post(format!("{base}/api/v1/users/login"))
        .json(&serde_json::json!({"login": OWNER, "password": PASSWORD}))
        .send()
        .await
        .expect("sign in");
    assert_eq!(response.status(), 200);
    let cookie = response.headers()[reqwest::header::SET_COOKIE]
        .to_str()
        .expect("a readable cookie");
    let cookie = cookie.split(';').next().expect("a cookie").to_string();
    assert!(cookie.starts_with("plombir_git_mfa_challenge="), "{cookie}");
    cookie
}

/// One tag in the container registry, so that listing them has an answer.
async fn push_an_image(http: &reqwest::Client, base: &str, registry: &str) {
    let config = "{}";
    let digest = format!("sha256:{}", hex::encode(Sha256::digest(config)));
    let image = format!("{base}/v2/{OWNER}/{REPO}");
    let upload = http
        .post(format!("{image}/blobs/uploads/"))
        .bearer_auth(registry)
        .send()
        .await
        .expect("start an upload");
    assert_eq!(upload.status(), 202);
    let at = upload.headers()["location"].to_str().expect("an address");
    let at = if at.starts_with('/') {
        format!("{base}{at}")
    } else {
        at.to_string()
    };
    let blob = http
        .put(at)
        .query(&[("digest", &digest)])
        .bearer_auth(registry)
        .body(config)
        .send()
        .await
        .expect("finish the upload");
    assert_eq!(blob.status(), 201);
    let media_type = "application/vnd.oci.image.manifest.v1+json";
    let manifest = http
        .put(format!("{image}/manifests/v1"))
        .bearer_auth(registry)
        .header("content-type", media_type)
        .body(
            serde_json::json!({
                "schemaVersion": 2, "mediaType": media_type, "layers": [],
                "config": {
                    "mediaType": "application/vnd.oci.image.config.v1+json",
                    "size": config.len(), "digest": digest,
                },
            })
            .to_string(),
        )
        .send()
        .await
        .expect("push a manifest");
    assert_eq!(manifest.status(), 201);
}

#[allow(clippy::too_many_lines)]
async fn fixture() -> Fixture {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).expect("create the repository root");
    let mut state =
        build_test_app_state_with(db.clone(), repo_root.clone(), StateOverrides::default());
    state.metrics_access = rg_http::metrics::MetricsAccess::new(true, Some(METRICS_TOKEN));
    let (app, facts) = rg_http::create_router_for_test_with_routes(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("local address").to_string();
    tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });
    wait_for_listener(&addr).await;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    // The first account administers the instance.
    let (first, owner_id) = register_full(&base, OWNER, "cred-owner@example.com").await;
    let setup = answered(
        http.post(format!("{base}/api/v1/users/mfa/setup"))
            .bearer_auth(&first),
    )
    .await;
    let code = totp_now(setup["secret"].as_str().expect("a TOTP secret"));
    let enabled = answered(
        http.post(format!("{base}/api/v1/users/mfa/enable"))
            .bearer_auth(&first)
            .json(&serde_json::json!({"code": code, "password": PASSWORD})),
    )
    .await;
    let backup = |at: usize| {
        enabled["backup_codes"][at]
            .as_str()
            .expect("a backup code")
            .to_string()
    };
    let verified = answered(
        http.post(format!("{base}/api/v1/users/mfa/verify"))
            .header(reqwest::header::COOKIE, half_signed_in(&http, &base).await)
            .json(&serde_json::json!({"username": OWNER, "code": backup(0), "backup": true})),
    )
    .await;
    let session = verified["token"].as_str().expect("a session").to_string();

    let repo_id = answered(
        http.post(format!("{base}/api/v1/repos"))
            .bearer_auth(&session)
            .json(&serde_json::json!({"name": REPO, "is_private": true, "auto_init": true, "readme": "default"})),
    )
    .await["id"]
        .as_i64()
        .expect("a repository id");
    let artifact_id = seed_artifact(&base, &http, &db, &repo_root, repo_id, "cred-artifacts").await;
    let (runner, runner_token) = rg_db::ops::runner_ops::register_runner(
        &db,
        None,
        repo_id,
        "cred-runner",
        "[]",
        None,
        None,
        None,
    )
    .await
    .expect("register a runner");

    let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
        &db,
        repo_id,
        "0000000000000000000000000000000000000000",
        "refs/heads/main",
        "push",
        None,
    )
    .await
    .expect("create a pipeline");
    let stage = rg_db::ops::pipeline_ops::create_stage(&db, pipeline.id, "build", 0)
        .await
        .expect("create a stage");
    let job = rg_db::ops::pipeline_ops::create_job(
        &db, stage.id, "build", "true", None, None, None, None, None, None, false, None, None, None,
    )
    .await
    .expect("create a job");
    rg_db::ops::pipeline_ops::update_job_result(&db, job.id, "running", None, None, None, None)
        .await
        .expect("start the job");
    let job_token = rg_core::auth::ci_token::generate_ci_job_token_with_ttl(
        repo_id,
        pipeline.id,
        job.id,
        rg_core::ci::NATIVE_JOB_TOKEN_SCOPES,
        JWT_SECRET,
        3600,
    )
    .expect("mint a job token");

    let deploy_key = rg_db::ops::deploy_key_ops::create(
        &db,
        rg_db::entities::deploy_key::ActiveModel {
            id: NotSet,
            repo_id: Set(repo_id),
            created_by_id: Set(None),
            title: Set("ci".to_string()),
            public_key: Set("ssh-ed25519 AAAAcred test".to_string()),
            fingerprint: Set("SHA256:cred-table".to_string()),
            read_only: Set(false),
            created_at: Set(chrono::Utc::now()),
            last_used_at: Set(None),
        },
    )
    .await
    .expect("add a deploy key");
    let grant = rg_core::lfs::service::sign_ssh_grant(
        JWT_SECRET.as_bytes(),
        rg_core::lfs::service::LfsActionKind::Download,
        repo_id,
        chrono::Utc::now().timestamp() + 600,
        rg_core::lfs::service::LfsActor::DeployKey {
            key_id: deploy_key.id,
        },
    )
    .expect("sign an LFS grant");

    let mut held = BTreeMap::new();
    for (column, scopes, tools, allow_git) in [
        ("repo", "repo", None, false),
        ("user", "user", None, false),
        ("admin", "admin", None, false),
        ("tools", "repo", Some("get_issue"), false),
        ("run", "repo", Some("get_issue"), true),
    ] {
        let issued = rg_core::auth::access_token::issue(
            &db,
            rg_core::auth::access_token::NewAccessToken {
                user_id: owner_id,
                name: column.to_string(),
                scopes: scopes.to_string(),
                expires_at: None,
                repository_ids: None,
                mcp_tools: tools.map(str::to_string),
                deny_protected_merge: false,
                write_ref_prefix: None,
                allow_git,
                agent_run_attempt_id: None,
            },
        )
        .await
        .expect("issue a token");
        held.insert(column, issued.raw);
    }
    let registry = answered(
        http.get(format!("{base}/v2/auth/token"))
            .query(&[
                ("service", "plombir-git-registry"),
                ("scope", &format!("repository:{OWNER}/{REPO}:pull,push")),
            ])
            .basic_auth(OWNER, Some(&held["repo"])),
    )
    .await["token"]
        .as_str()
        .expect("a registry token")
        .to_string();

    push_an_image(&http, &base, &registry).await;

    held.insert("none", String::new());
    held.insert("cookie", format!("plombir_git_token={session}"));
    held.insert("session", session);
    held.insert("mfa", half_signed_in(&http, &base).await);
    held.insert("runner", runner_token);
    held.insert("job", job_token);
    held.insert(
        "ssh-lfs",
        format!("{} {grant}", rg_core::lfs::service::SSH_GRANT_AUTH_SCHEME),
    );
    held.insert("registry", registry);
    held.insert("metrics", METRICS_TOKEN.to_string());

    Fixture {
        base,
        http,
        facts,
        held,
        artifact_id,
        runner_id: runner.id,
        job_id: job.id,
        backup_codes: std::sync::Mutex::new((1..8).map(backup).collect()),
        _dir: dir,
    }
}

// ── One cell ───────────────────────────────────────────────────────────────

impl Fixture {
    /// The header a credential travels in on this row, if it has one.
    fn header(&self, column: &str, sent_as: &str) -> Option<(&'static str, String)> {
        let held = &self.held[column];
        match (column, sent_as) {
            ("none", _) => None,
            ("cookie" | "mfa", _) => Some(("cookie", held.clone())),
            ("ssh-lfs", _) => Some(("authorization", held.clone())),
            (_, "Bearer") => Some(("authorization", format!("Bearer {held}"))),
            // The name is nobody's: with an account's own, what is not a token
            // would count as a wrong password of that account.
            (_, "Basic") => {
                use base64::Engine as _;
                let pair = format!("token:{held}");
                let pair = base64::engine::general_purpose::STANDARD.encode(pair);
                Some(("authorization", format!("Basic {pair}")))
            }
            (_, "X-NuGet-ApiKey") => Some(("x-nuget-apikey", held.clone())),
            (_, "Subprotocol") => Some(("sec-websocket-protocol", format!("bearer.{held}"))),
            other => panic!("no way to send {other:?}"),
        }
    }

    fn address(&self, row: &Row, nth: usize) -> String {
        let id = if row.route.contains("/runners/") {
            self.runner_id
        } else {
            self.artifact_id
        };
        let path = row
            .route
            .replace("{owner}", OWNER)
            .replace("{name}", REPO)
            .replace("{repo}", REPO)
            .replace("{pkg_type}", "generic")
            .replace("{job_id}", &self.job_id.to_string())
            .replace("{id}", &id.to_string());
        assert!(!path.contains('{'), "no value for a part of {path}");
        let query = match (row.query.as_deref(), row.route.as_str()) {
            (Some(query), _) => format!("?{query}"),
            (None, route) if route.ends_with("/{pkg_type}/publish") => {
                format!("?name=sample&version=1.0.{nth}")
            }
            (None, "/api/v1/ci/oidc/token") => "?audience=sts.example".to_string(),
            (None, "/v2/auth/token") => {
                format!("?service=plombir-git-registry&scope=repository:{OWNER}/{REPO}:pull")
            }
            _ => String::new(),
        };
        format!("{path}{query}")
    }

    /// What the request of this row carries besides the credential. `nth` keeps
    /// two requests that create something from creating the same thing.
    fn body(&self, row: &Row, nth: usize) -> Option<serde_json::Value> {
        Some(match row.route.as_str() {
            "/api/v1/users/mfa/verify" => serde_json::json!({
                "username": OWNER, "backup": true,
                "code": self.backup_codes.lock().expect("the codes").last().expect("a code"),
            }),
            "/api/v1/users/tokens" => {
                serde_json::json!({"name": format!("minted-{nth}"), "scopes": "repo"})
            }
            "/api/v1/repos/{owner}/{name}/labels" => {
                serde_json::json!({"name": format!("label-{nth}"), "color": "#336699"})
            }
            "/api/v1/repos/{owner}/{name}/keys" => {
                use base64::Engine as _;
                let mut key = b"\0\0\0\x0bssh-ed25519\0\0\0\x20".to_vec();
                key.extend(nth.to_be_bytes().repeat(4));
                let key = base64::engine::general_purpose::STANDARD.encode(key);
                serde_json::json!({"title": format!("key-{nth}"), "key": format!("ssh-ed25519 {key}")})
            }
            "/api/v1/runners/register" => serde_json::json!({
                "repository": format!("{OWNER}/{REPO}"), "name": format!("registered-{nth}"),
            }),
            "/api/v1/mcp" => {
                serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})
            }
            "/api/v1/repos/{owner}/{name}/lfs/objects/batch" => serde_json::json!({
                "operation": "download", "transfers": ["basic"],
                "objects": [{"oid": "0".repeat(64), "size": 1}],
            }),
            _ => return None,
        })
    }

    async fn ask(&self, row: &Row, column: &str, nth: usize) -> (u16, String) {
        let url = format!("{}{}", self.base, self.address(row, nth));
        let header = self.header(column, &row.sent_as);
        if row.door.ends_with("socket") {
            return open_socket(&url, header).await;
        }
        let method = row.method.parse().expect("an HTTP method");
        let mut request = self.http.request(method, url);
        if let Some((name, value)) = header {
            request = request.header(name, value);
        }
        if row.route.ends_with("/{pkg_type}/publish") {
            request = request
                .header("content-disposition", "attachment; filename=\"sample.bin\"")
                .body("package bytes");
        }
        if row.route.ends_with("/nuget/publish") {
            request = request
                .header(
                    "content-disposition",
                    "attachment; filename=\"sample.nupkg\"",
                )
                .body(nuget_package(nth));
        }
        if let Some(body) = self.body(row, nth) {
            request = request.json(&body);
        }
        let response = request.send().await.expect("the request of a cell");
        let status = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        // A code works once; the next credential is not refused for that.
        if row.route == "/api/v1/users/mfa/verify" && opens(status) {
            self.backup_codes.lock().expect("the codes").pop();
        }
        (status, body.chars().take(160).collect())
    }
}

fn nuget_package(nth: usize) -> Vec<u8> {
    use std::io::Write as _;
    let mut archive = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    archive
        .start_file("Sample.nuspec", zip::write::SimpleFileOptions::default())
        .expect("a file in the package");
    write!(
        archive,
        "<package><metadata><id>Sample</id><version>1.0.{nth}</version></metadata></package>"
    )
    .expect("the manifest");
    archive.finish().expect("a package").into_inner()
}

async fn open_socket(url: &str, header: Option<(&'static str, String)>) -> (u16, String) {
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Error};
    let mut request = url
        .replacen("http://", "ws://", 1)
        .into_client_request()
        .expect("a socket address");
    if let Some((name, value)) = header {
        request
            .headers_mut()
            .insert(name, value.parse().expect("a header value"));
    }
    match tokio_tungstenite::connect_async(request).await {
        Ok((_socket, response)) => (response.status().as_u16(), String::new()),
        Err(Error::Http(response)) => {
            let body = response.body().as_deref().unwrap_or_default();
            let body = String::from_utf8_lossy(body).chars().take(160).collect();
            (response.status().as_u16(), body)
        }
        Err(other) => panic!("the handshake with {url} failed on the way: {other:?}"),
    }
}

fn opens(status: u16) -> bool {
    status == 101 || (200..300).contains(&status)
}

// ── The table ──────────────────────────────────────────────────────────────

/// Everything wrong with the shape of the table: a door or a credential the
/// server has and the document does not, or the other way round.
fn gaps(facts: &[RouteFact], columns: &[String], rows: &[Row]) -> Vec<String> {
    let mut gaps = unknown_extractors();

    let handlers = extractors_by_handler();
    let mut doors: BTreeMap<String, String> = BTreeMap::new();
    for fact in facts {
        match door_of(fact, &handlers) {
            Ok(door) => {
                doors.entry(door).or_insert_with(|| fact.label());
            }
            Err(problem) => gaps.push(problem),
        }
    }
    for (door, example) in &doors {
        if !rows.iter().any(|row| row.door == *door) {
            gaps.push(format!("no row for the door \"{door}\", such as {example}"));
        }
    }
    for row in rows {
        let fact = facts
            .iter()
            .find(|fact| fact.method == row.method && fact.path == row.route);
        match fact.map(|fact| door_of(fact, &handlers)) {
            None => gaps.push(format!("{} is not a route of this server", row.label())),
            Some(Ok(door)) if door != row.door => gaps.push(format!(
                "{} is filed under \"{}\" and belongs to \"{door}\"",
                row.label(),
                row.door
            )),
            Some(_) => {}
        }
    }

    let recognised = recognising_functions();
    for function in &recognised {
        if !RECOGNISERS.iter().any(|(name, _)| name == function) {
            gaps.push(format!(
                "{function} recognises a secret: which column is it, or why is it none?"
            ));
        }
    }
    let mut stood_for: BTreeSet<&str> = BTreeSet::from(["none"]);
    for (function, stands) in RECOGNISERS {
        if !recognised.contains(*function) {
            gaps.push(format!("{function} recognises no secret any more"));
        }
        match stands {
            For(columns) => stood_for.extend(*columns),
            Not(reason) => assert!(!reason.is_empty(), "{function} needs a reason"),
        }
    }
    let explained: BTreeSet<String> = table("Column")[2..]
        .iter()
        .map(|cells| cells[0].clone())
        .collect();
    let drawn: BTreeSet<String> = columns.iter().cloned().collect();
    let stood_for: BTreeSet<String> = stood_for.into_iter().map(str::to_string).collect();
    for (name, one, other) in [
        ("explained above the table", &explained, &drawn),
        ("recognised by the server", &stood_for, &drawn),
    ] {
        for column in one.symmetric_difference(other) {
            gaps.push(format!(
                "the column `{column}` is either not drawn or not {name}"
            ));
        }
    }
    gaps
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_documented_table_of_credentials_is_what_the_server_answers() {
    let _serial = crate::METRIC_SERIAL.lock().await;
    rg_http::metrics::init_registry().expect("the metrics registry could not be built");

    let (columns, rows) = rows();
    let fixture = fixture().await;
    let gaps = gaps(&fixture.facts, &columns, &rows);
    assert!(
        gaps.is_empty(),
        "docs/credentials.md does not cover the server:\n  {}",
        gaps.join("\n  ")
    );

    let mut wrong = Vec::new();
    let mut measured = Vec::new();
    let mut opened: BTreeSet<&str> = BTreeSet::new();
    for (at, row) in rows.iter().enumerate() {
        let mut line = Vec::new();
        for (nth, column) in columns.iter().enumerate() {
            let expected = row.expected[column];
            let (status, body) = fixture.ask(row, column, at * columns.len() + nth).await;
            if opens(status) {
                opened.insert(column);
            }
            line.push(status);
            if status != expected {
                wrong.push(format!(
                    "{} with `{column}`: {status}, the table says {expected}: {body}",
                    row.label()
                ));
            }
        }
        if !line.iter().any(|status| opens(*status)) {
            wrong.push(format!("{}: nothing opens it", row.label()));
        }
        let line: Vec<String> = line.iter().map(u16::to_string).collect();
        measured.push(format!("{} | {}", row.label(), line.join(" | ")));
    }
    for column in &columns {
        if !opened.contains(column.as_str()) {
            wrong.push(format!("`{column}` opens nothing, so it may be a dead one"));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} cell(s) of docs/credentials.md are not what the server answers:\n  {}\n\nmeasured:\n{}",
        wrong.len(),
        wrong.join("\n  "),
        measured.join("\n")
    );
}
