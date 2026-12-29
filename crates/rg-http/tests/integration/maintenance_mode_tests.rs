//! Maintenance mode, end to end (`card_42d82e91dbe3`,
//! `card_a71309a8a7d3`).
//!
//! Two things were wrong and only one of them was visible. The middleware
//! rejected mutating requests with a `200 OK` carrying an error body, so every
//! client saw a success; and `build_test_router` never mounted the layer, so no
//! test could have noticed. The second defect is what kept the first alive —
//! these tests exist so neither can come back quietly.

use std::path::Path;

use crate::common::{
    build_test_app_state, register_full, setup_test_db, spawn_test_app_with_db,
    spawn_test_app_with_overrides, wait_for_listener, StateOverrides, TEST_SOURCE_URL,
};
use crate::security_headers_tests::assert_security_headers;
use base64::Engine as _;
use reqwest::header;
use sha2::{Digest, Sha256};

fn git_output(args: &[&str], cwd: Option<&Path>) -> rg_git::cli_gateway::GitOutput {
    rg_git::cli_gateway::global_gateway()
        .as_ref()
        .expect("git gateway must initialize")
        .run(args, cwd)
        .expect("git invocation must start")
}

fn git(args: &[&str], cwd: Option<&Path>) -> String {
    let output = git_output(args, cwd);
    assert!(
        output.success(),
        "git invocation failed: {}",
        output.stderr_str().trim()
    );
    output.stdout_str().trim().to_string()
}

/// Promote a freshly registered user to instance admin and hand back its token.
pub(crate) async fn admin_token(base: &str, db: &rg_db::DatabaseConnection, name: &str) -> String {
    let (token, id) = register_full(base, name, &format!("{name}@example.com")).await;
    rg_db::ops::user_ops::update_by_id(db, id, None, None, Some(true), None)
        .await
        .unwrap()
        .expect("registered user must exist");
    token
}

/// Flip maintenance mode through the public admin API and assert it took.
pub(crate) async fn set_maintenance(base: &str, token: &str, on: bool) -> reqwest::Response {
    reqwest::Client::new()
        .patch(format!("{base}/api/v1/admin/settings"))
        .bearer_auth(token)
        .json(&serde_json::json!({ "maintenance_mode": on }))
        .send()
        .await
        .unwrap()
}

async fn create_pat(base: &str, token: &str) -> String {
    let response = reqwest::Client::new()
        .post(format!("{base}/api/v1/users/tokens"))
        .bearer_auth(token)
        .json(&serde_json::json!({ "name": "maintenance-git" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    response.json::<serde_json::Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn maintenance_mode_rejects_a_mutating_request_with_503() {
    let (base, db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();

    // Registration is itself a POST, so every account this test needs has to
    // exist before the gate closes.
    let admin = admin_token(&base, &db, "maint_503_admin").await;
    let (user, user_id) =
        register_full(&base, "maint_503_user", "maint_503_user@example.com").await;

    assert_eq!(set_maintenance(&base, &admin, true).await.status(), 200);

    let resp = client
        .post(format!("{base}/api/v1/repos"))
        .bearer_auth(&user)
        .json(&serde_json::json!({"name": "blocked-by-maintenance"}))
        .send()
        .await
        .unwrap();

    assert_eq!(
        resp.status(),
        503,
        "a request the instance refused to serve must not answer 2xx"
    );
    assert!(
        resp.headers().contains_key("retry-after"),
        "a 503 from a transient, self-clearing condition should tell the client when to come back"
    );
    assert_security_headers(resp.headers(), "maintenance-mode 503");

    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "MAINTENANCE_MODE");

    let oci = client
        .put(format!(
            "{base}/v2/maint_503_user/blocked-by-maintenance/manifests/latest"
        ))
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(oci.status(), 503);
    assert!(oci.headers().contains_key(header::RETRY_AFTER));
    assert!(
        oci.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("application/json")),
        "OCI maintenance refusal must be JSON"
    );
    let body: serde_json::Value = oci.json().await.expect("OCI maintenance JSON");
    assert_eq!(body["errors"][0]["code"], "UNAVAILABLE");
    assert!(body["errors"][0]["message"]
        .as_str()
        .is_some_and(|message| !message.is_empty()));

    let git = client
        .post(format!(
            "{base}/maint_503_user/blocked-by-maintenance/git-receive-pack"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(git.status(), 503);
    assert!(git.headers().contains_key(header::RETRY_AFTER));
    assert!(
        git.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/plain")),
        "git maintenance refusal must stay text/plain"
    );
    let body = git.text().await.expect("git maintenance text");
    assert!(!body.trim_start().starts_with('{'));

    // The repo really was not created — the rejection happened before the
    // handler, not after it.
    assert!(
        rg_db::ops::repo_ops::find_personal_by_owner_and_name(
            &db,
            user_id,
            "blocked-by-maintenance"
        )
        .await
        .unwrap()
        .is_none(),
        "the request was rejected but the write still landed"
    );
}

#[tokio::test]
async fn maintenance_mode_still_serves_reads_and_the_admin_api() {
    let (base, db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();

    let admin = admin_token(&base, &db, "maint_read_admin").await;
    let (user, _) = register_full(&base, "maint_read_user", "maint_read_user@example.com").await;
    crate::common::create_repo(&base, &user, "readable-in-maintenance").await;

    assert_eq!(set_maintenance(&base, &admin, true).await.status(), 200);

    // Safe method: read-only maintenance is still read.
    let read = client
        .get(format!(
            "{base}/api/v1/repos/maint_read_user/readable-in-maintenance"
        ))
        .bearer_auth(&user)
        .send()
        .await
        .unwrap();
    assert_eq!(read.status(), 200, "maintenance mode blocked a read");

    // Signing in writes the audit log, the login-attempt log and last-login
    // state, so it stays closed to everyone maintenance mode is about. Only an
    // administrator, who has to be able to turn the mode off, gets a session
    // (card_87f5f7b8ea29).
    let login = client
        .post(format!("{base}/api/v1/users/login"))
        .json(&serde_json::json!({
            "login": "maint_read_user",
            "password": "Qz7$wRtm"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        login.status(),
        503,
        "state-changing login bookkeeping must stay blocked"
    );

    // The admin API is the way out of the mode, so it cannot be blocked by it —
    // a mutating admin request has to go through even now.
    assert_eq!(
        set_maintenance(&base, &admin, false).await.status(),
        200,
        "maintenance mode locked out the only API that can turn it off"
    );

    // And with the mode off, the ordinary write path is open again.
    let resp = client
        .post(format!("{base}/api/v1/repos"))
        .bearer_auth(&user)
        .json(&serde_json::json!({"name": "after-maintenance"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);
}

/// The layer has to be mounted in the router the other tests drive, not just in
/// the production one — that gap is what hid the 200-instead-of-503 for as long
/// as it lived. This asserts the mounting itself, independently of any handler.
#[tokio::test]
async fn the_test_router_carries_the_maintenance_layer() {
    let (base, db) = spawn_test_app_with_db().await;
    let admin = admin_token(&base, &db, "maint_layer_admin").await;

    // An unauthenticated POST to a route no handler claims: whatever the router
    // answers on its own, it is not a 503 — so a 503 here can only come from a
    // gate mounted in front of the whole table.
    let path = format!("{base}/api/v1/there-is-no-such-route");
    let before = reqwest::Client::new().post(&path).send().await.unwrap();
    assert_ne!(before.status(), 503);

    assert_eq!(set_maintenance(&base, &admin, true).await.status(), 200);

    let after = reqwest::Client::new().post(&path).send().await.unwrap();
    assert_eq!(
        after.status(),
        503,
        "the maintenance layer is not mounted in the test router"
    );
}

#[tokio::test]
async fn maintenance_mode_allows_lfs_download_but_rejects_upload() {
    let (base, db) = spawn_test_app_with_db().await;
    let admin = admin_token(&base, &db, "maint_lfs_admin").await;
    let (token, _) = register_full(&base, "maint_lfs_user", "maint_lfs_user@example.com").await;
    crate::common::create_repo(&base, &token, "lfs-maintenance").await;

    let endpoint = format!("{base}/api/v1/repos/maint_lfs_user/lfs-maintenance/lfs/objects/batch");
    let content = b"content fetched during maintenance";
    let oid = hex::encode(Sha256::digest(content));
    let request = |operation: &str| {
        serde_json::json!({
            "operation": operation,
            "objects": [{
                "oid": oid,
                "size": content.len()
            }]
        })
    };
    let client = reqwest::Client::new();

    // Put a real object behind the read before closing the write gate. That
    // makes the later 200 prove the whole LFS download path, not merely that
    // maintenance let a request reach an early "object missing" branch.
    let prepare = client
        .post(&endpoint)
        .bearer_auth(&token)
        .json(&request("upload"))
        .send()
        .await
        .unwrap();
    assert_eq!(prepare.status(), 200);
    let prepare: serde_json::Value = prepare.json().await.unwrap();
    let upload_href = prepare["objects"][0]["actions"]["upload"]["href"]
        .as_str()
        .unwrap();
    let stored = client
        .put(upload_href)
        .body(content.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(stored.status(), 200);

    assert_eq!(set_maintenance(&base, &admin, true).await.status(), 200);

    let download = client
        .post(&endpoint)
        .bearer_auth(&token)
        .json(&request("download"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        download.status(),
        200,
        "LFS batch download is a read even though the protocol uses POST"
    );

    let upload = client
        .post(&endpoint)
        .bearer_auth(&token)
        .json(&request("upload"))
        .send()
        .await
        .unwrap();
    assert_eq!(upload.status(), 503, "LFS batch upload is a write");
    assert!(upload.headers().contains_key("retry-after"));
    let body: serde_json::Value = upload.json().await.unwrap();
    assert_eq!(body["error"]["code"], "MAINTENANCE_MODE");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn maintenance_mode_allows_http_clone_and_fetch_but_rejects_push_with_503() {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let state = build_test_app_state(db.clone(), repo_root.clone());
    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let server = tokio::spawn(async move {
        let _dir = dir;
        axum::serve(listener, app).await.unwrap();
    });
    wait_for_listener(&addr.to_string()).await;

    let admin = admin_token(&base, &db, "maint_git_admin").await;
    let (token, _) = register_full(&base, "maint_git_owner", "maint_git_owner@example.com").await;
    let create = reqwest::Client::new()
        .post(format!("{base}/api/v1/repos"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "name": "transport",
            "is_private": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), 201);
    let pat = create_pat(&base, &token).await;

    let bare = repo_root.join("maint_git_owner/transport.git");
    let bare_str = bare.to_string_lossy().to_string();
    let seed = tempfile::tempdir().unwrap();
    git(&["init", "--initial-branch=main"], Some(seed.path()));
    git(
        &["config", "user.name", "Maintenance Test"],
        Some(seed.path()),
    );
    git(
        &["config", "user.email", "maintenance@example.com"],
        Some(seed.path()),
    );
    std::fs::write(seed.path().join("README.md"), "before maintenance\n").unwrap();
    git(&["add", "."], Some(seed.path()));
    git(&["commit", "-m", "seed"], Some(seed.path()));
    git(&["push", &bare_str, "main"], Some(seed.path()));
    git(
        &[
            "--git-dir",
            &bare_str,
            "symbolic-ref",
            "HEAD",
            "refs/heads/main",
        ],
        None,
    );

    assert_eq!(set_maintenance(&base, &admin, true).await.status(), 200);

    let url = format!("{base}/maint_git_owner/transport.git");
    let basic = base64::engine::general_purpose::STANDARD.encode(format!("maint_git_owner:{pat}"));
    let auth_header = format!("Authorization: Basic {basic}");
    let auth_config = format!("http.extraHeader={auth_header}");
    let checkout_parent = tempfile::tempdir().unwrap();
    let checkout = checkout_parent.path().join("checkout");
    git(
        &[
            "-c",
            &auth_config,
            "clone",
            &url,
            &checkout.to_string_lossy(),
        ],
        None,
    );
    git(
        &["config", "http.extraHeader", &auth_header],
        Some(&checkout),
    );

    std::fs::write(
        seed.path().join("README.md"),
        "fetched during maintenance\n",
    )
    .unwrap();
    git(&["add", "README.md"], Some(seed.path()));
    git(
        &["commit", "-m", "server-side fixture update"],
        Some(seed.path()),
    );
    git(&["push", &bare_str, "main"], Some(seed.path()));
    let expected_remote = git(&["rev-parse", "HEAD"], Some(seed.path()));

    git(&["fetch", "origin"], Some(&checkout));
    let fetched_remote = git(&["rev-parse", "origin/main"], Some(&checkout));
    assert_eq!(
        fetched_remote, expected_remote,
        "fetch must receive the new upload-pack response"
    );

    git(
        &["config", "user.name", "Maintenance Client"],
        Some(&checkout),
    );
    git(
        &["config", "user.email", "maintenance-client@example.com"],
        Some(&checkout),
    );
    std::fs::write(checkout.join("blocked.txt"), "must not land\n").unwrap();
    git(&["add", "blocked.txt"], Some(&checkout));
    git(&["commit", "-m", "blocked client write"], Some(&checkout));

    let push = git_output(
        &["push", "origin", "HEAD:refs/heads/blocked-by-maintenance"],
        Some(&checkout),
    );
    assert!(!push.success(), "git push unexpectedly succeeded");
    assert!(
        push.stderr_str().contains("503"),
        "git client did not receive the maintenance status: {}",
        push.stderr_str()
    );
    let landed = git_output(
        &[
            "--git-dir",
            &bare_str,
            "show-ref",
            "--verify",
            "refs/heads/blocked-by-maintenance",
        ],
        None,
    );
    assert!(!landed.success(), "the rejected push still created its ref");

    server.abort();
}

/// card_801b8bcdb880: the banner has to reach the people it is about.
///
/// `banner_message` / `banner_type` were served only by `GET /admin/settings`,
/// which answers `403` to everyone who is not an instance admin — so an
/// operator's "planned maintenance at 22:00" was read by the admin who wrote
/// it, in that page session, and by nobody else ever. `maintenance_mode` rides
/// along for the same reason: a client that is about to be refused with `503`
/// should be able to say why before it tries.
///
/// The anonymity of the request is the assertion. A version of this test that
/// authenticated would pass against the admin-only endpoint too.
#[tokio::test]
async fn the_instance_banner_is_readable_without_logging_in() {
    let (base, db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();
    let token = admin_token(&base, &db, "bannerop").await;

    let quiet = client
        .get(format!("{base}/api/v1/instance"))
        .send()
        .await
        .unwrap();
    assert_eq!(quiet.status(), 200, "{}", quiet.text().await.unwrap());
    let quiet = quiet.json::<serde_json::Value>().await.unwrap();
    assert!(
        quiet["banner_message"].is_null(),
        "an instance with no announcement must say so with null, not with a string: {quiet}"
    );
    assert_eq!(quiet["maintenance_mode"], false);

    let set = client
        .patch(format!("{base}/api/v1/admin/settings"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "banner_message": "planned maintenance at 22:00",
            "banner_type": "warning",
            "maintenance_mode": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(set.status(), 200, "{}", set.text().await.unwrap());

    // No bearer token: this is the browser of somebody who has not logged in,
    // which is exactly the reader the admin endpoint refuses.
    let announced = client
        .get(format!("{base}/api/v1/instance"))
        .send()
        .await
        .unwrap();
    assert_eq!(announced.status(), 200);
    let announced = announced.json::<serde_json::Value>().await.unwrap();
    assert_eq!(
        announced["banner_message"], "planned maintenance at 22:00",
        "an anonymous visitor must see the operator's announcement: {announced}"
    );
    assert_eq!(announced["banner_type"], "warning");
    assert_eq!(announced["maintenance_mode"], true);

    // The admin door still refuses the same caller, so the new route is an
    // addition and not a hole punched through `require_instance_admin`.
    let refused = client
        .get(format!("{base}/api/v1/admin/settings"))
        .send()
        .await
        .unwrap();
    assert!(
        refused.status().is_client_error(),
        "the admin settings endpoint must stay closed to anonymous callers, got {}",
        refused.status()
    );
}

/// card_0960f17d6aeb: every visitor is offered the source of the build they
/// are using (AGPL §13), and the offer follows the operator's
/// `[server].source_url`.
///
/// The fixture configures a fork's URL rather than the shipped default, so a
/// handler that hard-coded upstream — the way the landing page's footer used to
/// — would fail here. Anonymous on purpose: the offer is owed to everyone the
/// instance serves, not only to signed-in users.
#[tokio::test]
async fn the_instance_offers_the_source_of_the_running_build_to_anyone() {
    let (base, _db) = spawn_test_app_with_db().await;
    let info = reqwest::Client::new()
        .get(format!("{base}/api/v1/instance"))
        .send()
        .await
        .unwrap();
    assert_eq!(info.status(), 200, "{}", info.text().await.unwrap());
    let info = info.json::<serde_json::Value>().await.unwrap();

    let commit = rg_http::build_info::source_commit().known();
    assert_eq!(
        info["source_url"],
        rg_http::build_info::source_link(TEST_SOURCE_URL, commit),
        "the link must be built from the configured source_url: {info}"
    );
    assert!(
        info["source_url"]
            .as_str()
            .is_some_and(|url| url.starts_with(TEST_SOURCE_URL)),
        "the configured fork, not upstream, must be offered: {info}"
    );
    match commit {
        Some(commit) => assert_eq!(info["source_commit"], commit, "{info}"),
        None => assert!(
            info["source_commit"].is_null(),
            "a build that recorded no commit must say null rather than guess: {info}"
        ),
    }
}

#[tokio::test]
async fn the_instance_advertises_its_configured_ssh_clone_port() {
    let (base, _db) = spawn_test_app_with_overrides(StateOverrides {
        ssh_clone_port: Some(std::num::NonZeroU16::new(2233).unwrap()),
        ..Default::default()
    })
    .await;
    let info: serde_json::Value = reqwest::get(format!("{base}/api/v1/instance"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(info["ssh_clone_port"], 2233, "{info}");

    let (default_base, _db) = spawn_test_app_with_db().await;
    let default_info: serde_json::Value = reqwest::get(format!("{default_base}/api/v1/instance"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        default_info.get("ssh_clone_port").is_none(),
        "{default_info}"
    );
}

/// card_e49592b4fd03: maintenance mode must not keep a leaked credential alive.
/// Revoking a personal or bot token, an SSH key or a deploy key, and signing out
/// everywhere, still go through; creating, editing and every neighbouring path
/// stay closed; and the handler behind a revocation still decides who may make
/// it — a stranger gets the refusal they always got, not a 503.
#[tokio::test]
async fn maintenance_mode_still_lets_credentials_be_revoked() {
    const USER_KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA maint-user";
    const DEPLOY_KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAICAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA maint-deploy";

    let (base, db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();
    let api = format!("{base}/api/v1");
    // Everything the test revokes has to exist before the gate closes.
    let admin = admin_token(&base, &db, "mrevoke_admin").await;
    let (owner, _) = register_full(&base, "mrevoke", "mrevoke@example.com").await;
    let (stranger, _) = register_full(&base, "mrevoke_other", "mrevoke_other@example.com").await;
    let create = |path: String, body: serde_json::Value| {
        let request = client
            .post(format!("{api}{path}"))
            .bearer_auth(&owner)
            .json(&body);
        async move {
            let response = request.send().await.unwrap();
            let status = response.status();
            let body: serde_json::Value = response.json().await.unwrap();
            assert_eq!(status, 201, "{path}: {body}");
            body
        }
    };
    let pat = create(
        "/users/tokens".into(),
        serde_json::json!({ "name": "leaked" }),
    )
    .await;
    let pat_id = pat["id"].as_i64().unwrap();
    let pat_secret = pat["token"].as_str().unwrap().to_string();
    create(
        "/users/bots".into(),
        serde_json::json!({ "username": "mrevoke-agent", "display_name": "Agent" }),
    )
    .await;
    let bot_token_id = create(
        "/users/bots/mrevoke-agent/tokens".into(),
        serde_json::json!({ "name": "leaked-bot" }),
    )
    .await["id"]
        .as_i64()
        .unwrap();
    let ssh_key_id = create(
        "/users/ssh-keys".into(),
        serde_json::json!({ "title": "leaked", "key": USER_KEY }),
    )
    .await["id"]
        .as_i64()
        .unwrap();
    crate::common::create_repo(&base, &owner, "mrevoke-repo").await;
    let deploy_key_id = create(
        "/repos/mrevoke/mrevoke-repo/keys".into(),
        serde_json::json!({ "title": "leaked deploy", "key": DEPLOY_KEY, "read_only": true }),
    )
    .await["id"]
        .as_i64()
        .unwrap();

    assert_eq!(set_maintenance(&base, &admin, true).await.status(), 200);

    // Creating, editing and the neighbouring paths stay closed.
    for (method, path) in [
        (reqwest::Method::POST, "/users/tokens".to_string()),
        (reqwest::Method::PATCH, format!("/users/tokens/{pat_id}")),
        (reqwest::Method::POST, format!("/users/tokens/{pat_id}")),
        (
            reqwest::Method::DELETE,
            format!("/users/tokens/{pat_id}/extra"),
        ),
        (
            reqwest::Method::DELETE,
            "/users/bots/mrevoke-agent".to_string(),
        ),
        (
            reqwest::Method::DELETE,
            format!("/users/ssh-keys/{ssh_key_id}/extra"),
        ),
        (
            reqwest::Method::DELETE,
            format!("/repos/mrevoke/mrevoke-repo/keys/{deploy_key_id}/extra"),
        ),
        (
            reqwest::Method::POST,
            "/users/me/session/refresh".to_string(),
        ),
    ] {
        let response = client
            .request(method.clone(), format!("{api}{path}"))
            .bearer_auth(&owner)
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 503, "{method} {path} must stay closed");
    }

    // Another account still gets the handler's own refusal.
    let refused = client
        .delete(format!(
            "{api}/repos/mrevoke/mrevoke-repo/keys/{deploy_key_id}"
        ))
        .bearer_auth(&stranger)
        .send()
        .await
        .unwrap();
    assert!(
        matches!(refused.status().as_u16(), 403 | 404),
        "a stranger's revocation is refused by the handler, not by maintenance: {}",
        refused.status()
    );

    // The revocations go through.
    for path in [
        format!("/users/tokens/{pat_id}"),
        format!("/users/bots/mrevoke-agent/tokens/{bot_token_id}"),
        format!("/users/ssh-keys/{ssh_key_id}"),
        format!("/repos/mrevoke/mrevoke-repo/keys/{deploy_key_id}"),
    ] {
        let response = client
            .delete(format!("{api}{path}"))
            .bearer_auth(&owner)
            .send()
            .await
            .unwrap();
        let status = response.status();
        assert!(
            status.is_success(),
            "DELETE {path} during maintenance: {status} {}",
            response.text().await.unwrap()
        );
    }
    let revoked = client
        .get(format!("{api}/users/me"))
        .bearer_auth(&pat_secret)
        .send()
        .await
        .unwrap();
    assert_eq!(
        revoked.status(),
        401,
        "the revoked token no longer signs in"
    );

    // And signing out everywhere ends the session it was sent with.
    let logout = client
        .post(format!("{api}/users/logout"))
        .bearer_auth(&owner)
        .send()
        .await
        .unwrap();
    assert!(
        logout.status().is_success(),
        "logout during maintenance: {}",
        logout.status()
    );
    let after = client
        .get(format!("{api}/users/me"))
        .bearer_auth(&owner)
        .send()
        .await
        .unwrap();
    assert_eq!(
        after.status(),
        401,
        "the session ended by logout no longer signs in"
    );
}

/// `POST /users/login`: the status, the headers and the body.
async fn sign_in(
    base: &str,
    login: &str,
    password: &str,
) -> (u16, header::HeaderMap, serde_json::Value) {
    let response = reqwest::Client::new()
        .post(format!("{base}/api/v1/users/login"))
        .json(&serde_json::json!({ "login": login, "password": password }))
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    (status, headers, response.json().await.unwrap())
}

/// Every row of every table but the login log, once nothing is still being
/// written: what a refused sign-in has to leave as it was. The login log is the
/// one record a refusal may add to.
pub(crate) async fn rows_besides_the_login_log(db: &rg_db::DatabaseConnection) -> Vec<String> {
    let mut before = every_row(db).await;
    for _ in 0..50 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let now = every_row(db).await;
        if now == before {
            return now;
        }
        before = now;
    }
    panic!("the database never came to rest");
}

async fn every_row(db: &rg_db::DatabaseConnection) -> Vec<String> {
    use rg_db::sea_orm::{ConnectionTrait, Statement};

    let strings = |sql: String| async move {
        db.query_all_raw(Statement::from_string(db.get_database_backend(), sql))
            .await
            .unwrap()
            .iter()
            .map(|row| row.try_get::<String>("", "value").unwrap())
            .collect::<Vec<_>>()
    };
    let tables = strings(
        "SELECT name AS value FROM sqlite_master WHERE type = 'table' \
         AND name NOT LIKE 'sqlite_%' AND name <> 'login_logs' \
         AND sql NOT LIKE 'CREATE VIRTUAL%' ORDER BY name"
            .to_string(),
    )
    .await;
    assert!(tables.iter().any(|table| table == "users"), "{tables:?}");
    let mut rows = Vec::new();
    for table in tables {
        let columns = strings(format!(
            "SELECT name AS value FROM pragma_table_info('{table}')"
        ))
        .await;
        let row = columns
            .iter()
            .map(|column| format!("'{column}=' || quote(\"{column}\")"))
            .collect::<Vec<_>>()
            .join(" || ' ' || ");
        rows.extend(
            strings(format!(
                "SELECT '{table}: ' || {row} AS value FROM \"{table}\" ORDER BY 1"
            ))
            .await,
        );
    }
    rows
}

/// A refusal as the person signing in could compare two of them: the status,
/// the headers and the body, without what differs between any two responses.
/// That is the value of the mark every sign-in door gives a browser that has
/// none, whoever asks for whatever account, and the nonce of the policy.
type Answer = (u16, Vec<(String, String)>, serde_json::Value);

const BROWSER_MARK: &str = rg_core::notification::browser::COOKIE_NAME;

/// `POST` to a sign-in door, and how long the answer took.
async fn ask(base: &str, door: &str, body: serde_json::Value) -> (Answer, std::time::Duration) {
    let asked = std::time::Instant::now();
    let response = reqwest::Client::new()
        .post(format!("{base}/api/v1/users/{door}"))
        .json(&body)
        .send()
        .await
        .unwrap();
    let took = asked.elapsed();
    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .filter(|(name, _)| !["date", "x-request-id"].contains(&name.as_str()))
        .map(|(name, value)| {
            let value = value.to_str().unwrap();
            let mark = value
                .strip_prefix(BROWSER_MARK)
                .filter(|_| name == "set-cookie")
                .and_then(|rest| rest.split_once(';'));
            let nonce = value
                .split_once("'nonce-")
                .filter(|_| name == "content-security-policy")
                .and_then(|(before, rest)| Some((before, rest.split_once('\'')?.1)));
            let value = match (mark, nonce) {
                (Some((_, attributes)), _) => format!("{BROWSER_MARK};{attributes}"),
                (_, Some((before, after))) => format!("{before}{after}"),
                _ => value.to_string(),
            };
            (name.to_string(), value)
        })
        .collect();
    let body = without_request_id(response.json().await.unwrap());
    ((status, headers, body), took)
}

/// The one answer of a sign-in door in maintenance mode, by status, code and
/// `Retry-After`.
fn assert_maintenance_refusal(answer: &Answer) {
    let (status, headers, body) = answer;
    assert_eq!(*status, 503, "{body}");
    assert_eq!(body["error"]["code"], "MAINTENANCE_MODE", "{body}");
    assert!(headers.iter().any(|(name, _)| name == "retry-after"));
    let cookies: Vec<_> = headers
        .iter()
        .filter(|(name, _)| name == "set-cookie")
        .collect();
    assert!(
        matches!(cookies[..], [(_, mark)] if mark.starts_with(BROWSER_MARK)),
        "a refusal signs nobody in: {cookies:?}"
    );
    // Somebody who mistyped has to learn it from the same words.
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.contains("password"), "{message}");
}

/// The least time a refused sign-in takes in maintenance mode, short of the
/// server's own floor by a margin for the clock.
const REFUSAL_FLOOR: std::time::Duration = std::time::Duration::from_millis(450);

/// A refusal without the id every response carries.
pub(crate) fn without_request_id(mut body: serde_json::Value) -> serde_json::Value {
    body["error"]
        .as_object_mut()
        .expect("an error envelope")
        .remove("request_id");
    body
}

const TEST_PASSWORD: &str = "Qz7$wRtm";

/// card_87f5f7b8ea29: an administrator who turned the mode on and signed out —
/// or whose session ran out — could not come back: the login form answered 503
/// and nothing outside a session turned the mode off.
#[tokio::test]
async fn an_administrator_without_a_session_signs_in_and_ends_maintenance() {
    let (base, db) = spawn_test_app_with_db().await;
    let admin = admin_token(&base, &db, "maint_back").await;
    register_full(&base, "maint_out", "maint_out@example.com").await;

    assert_eq!(set_maintenance(&base, &admin, true).await.status(), 200);
    let logout = reqwest::Client::new()
        .post(format!("{base}/api/v1/users/logout"))
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap();
    assert!(logout.status().is_success(), "{}", logout.status());

    let (status, _, body) = sign_in(&base, "maint_back", TEST_PASSWORD).await;
    assert_eq!(status, 200, "the administrator is locked out: {body}");
    let session = body["token"].as_str().unwrap();
    assert_eq!(set_maintenance(&base, session, false).await.status(), 200);
    let (status, _, body) = sign_in(&base, "maint_out", TEST_PASSWORD).await;
    assert_eq!(status, 200, "the mode is off again: {body}");
}

/// card_87f5f7b8ea29: the form answered `401` to a wrong password and `503` to
/// the right one of somebody who may not come in, so maintenance mode confirmed
/// a guess the brute-force lock exists to leave unconfirmed.
#[tokio::test]
async fn a_refused_sign_in_does_not_say_whether_the_password_was_right() {
    let (base, db) = spawn_test_app_with_db().await;
    let admin = admin_token(&base, &db, "maint_same").await;
    let (_, member_id) = register_full(&base, "maint_guess", "maint_guess@example.com").await;
    assert_eq!(set_maintenance(&base, &admin, true).await.status(), 200);
    let try_password = |login: &'static str, password: &'static str| {
        let base = base.clone();
        async move {
            ask(
                &base,
                "login",
                serde_json::json!({ "login": login, "password": password }),
            )
            .await
        }
    };

    // The right password first, and more often than the lock allows a wrong one.
    let untouched = rows_besides_the_login_log(&db).await;
    let (right, took) = try_password("maint_guess", TEST_PASSWORD).await;
    assert_maintenance_refusal(&right);
    assert!(took >= REFUSAL_FLOOR, "the right password: {took:?}");
    for _ in 0..rg_core::auth::lockout::MAX_FAILED_PASSWORD_ATTEMPTS {
        assert_eq!(try_password("maint_guess", TEST_PASSWORD).await.0, right);
    }
    assert_eq!(
        rows_besides_the_login_log(&db).await,
        untouched,
        "a refused sign-in wrote more than its line in the login log"
    );

    // A wrong one, a name nobody has, an administrator's name: one answer.
    for login in ["maint_guess", "maint_nobody", "maint_same"] {
        let (wrong, took) = try_password(login, "not-the-password").await;
        assert_eq!(wrong, right, "{login}");
        assert!(took >= REFUSAL_FLOOR, "{login}: {took:?}");
    }
    let member = rg_db::ops::user_ops::find_by_id(&db, member_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(member.login_attempts, 1, "a wrong password still counts");

    // And the login log tells the operator what the form does not say.
    let (log, _) = rg_db::ops::login_log_ops::list_paginated(
        &db,
        0,
        50,
        Some("maint_guess"),
        None,
        Some(false),
        None,
        None,
    )
    .await
    .unwrap();
    let reasons = |reason: &str| {
        log.iter()
            .filter(|line| line.failure_reason.as_deref() == Some(reason))
            .count()
    };
    assert_eq!(reasons("invalid_credentials"), 1);
    assert_eq!(
        reasons("maintenance"),
        rg_core::auth::lockout::MAX_FAILED_PASSWORD_ATTEMPTS as usize + 1
    );
}

/// The door that replaces a first password proves the same password, so it has
/// the same one answer — with a replacement owed and without.
#[tokio::test]
async fn a_refused_first_password_says_nothing_and_writes_nothing() {
    use rg_db::sea_orm::{ActiveModelTrait, IntoActiveModel, Set};

    let (base, db) = spawn_test_app_with_db().await;
    let admin = admin_token(&base, &db, "maint_init").await;
    register_full(&base, "maint_settled", "maint_settled@example.com").await;
    let (_, owing_id) = register_full(&base, "maint_owing", "maint_owing@example.com").await;
    let mut owing = rg_db::ops::user_ops::find_by_id(&db, owing_id)
        .await
        .unwrap()
        .unwrap()
        .into_active_model();
    owing.password_change_required = Set(true);
    // Strikes the right password would clear.
    owing.login_attempts = Set(2);
    owing.update(&db).await.unwrap();
    assert_eq!(set_maintenance(&base, &admin, true).await.status(), 200);

    let replace = |login: &'static str, password: &'static str| {
        let base = base.clone();
        async move {
            let (answer, took) = ask(
                &base,
                "password/initial",
                serde_json::json!({
                    "login": login, "password": password, "new_password": "Vb4#nLqe-Tz9w",
                }),
            )
            .await;
            assert_maintenance_refusal(&answer);
            assert!(took >= REFUSAL_FLOOR, "{login}: {took:?}");
            answer
        }
    };
    let untouched = rows_besides_the_login_log(&db).await;
    let owed = replace("maint_owing", TEST_PASSWORD).await;
    let settled = replace("maint_settled", TEST_PASSWORD).await;
    assert_eq!(rows_besides_the_login_log(&db).await, untouched);
    let wrong = replace("maint_owing", "not-the-password").await;
    assert_eq!(owed, wrong, "the right password is told from a wrong one");
    assert_eq!(settled, wrong, "a password with nothing to replace is told");
}

/// W6B-R3: the lock ends at a moment, and a door that reads the clock twice
/// can stand on both sides of it. The first-password door asked "is it locked"
/// to decide whether maintenance mode concerns the caller, then let the shared
/// settlement ask again: locked the first time and free the second, an ordinary
/// user replaced a password and was signed in. The confirmation of a directory
/// password had the same pair, and struck an account for its right password.
///
/// The moment cannot be hit from outside, so this reads the doors: whoever
/// settles an attempt leaves the lock to the settlement, or stops at the first
/// answer.
#[test]
fn a_password_door_reads_the_lock_once() {
    use crate::common::source_scan::production_rust_code_only;

    let account = production_rust_code_only(include_str!("../../src/api/account.rs"));
    assert!(account.contains("lockout::settle_"));
    assert!(
        !account.contains("locked_until"),
        "the first-password door reads the lock beside the settlement"
    );

    let sudo = production_rust_code_only(include_str!("../../src/api/sudo.rs"));
    let bind = sudo.find("login_with_configured_auth(").unwrap();
    let settle = bind + sudo[bind..].find("settle_directory_attempt(").unwrap();
    assert!(
        sudo[bind..settle].contains("AccountLocked"),
        "a lock the directory door found is settled again as a wrong password"
    );
}

/// The same way in for an administrator whose password another administrator
/// chose: it has to be replaced before it opens a session.
#[tokio::test]
async fn only_an_administrator_replaces_a_first_password_during_maintenance() {
    use rg_db::sea_orm::{ActiveModelTrait, IntoActiveModel, Set};
    const NEW_PASSWORD: &str = "Vb4#nLqe-Tz9w";

    let (base, db) = spawn_test_app_with_db().await;
    let admin = admin_token(&base, &db, "maint_first").await;
    let (_, chosen_id) = register_full(&base, "maint_chosen", "maint_chosen@example.com").await;
    let (_, member_id) = register_full(&base, "maint_plain", "maint_plain@example.com").await;
    for (id, is_admin) in [(chosen_id, true), (member_id, false)] {
        let mut user = rg_db::ops::user_ops::find_by_id(&db, id)
            .await
            .unwrap()
            .unwrap()
            .into_active_model();
        user.is_admin = Set(is_admin);
        user.password_change_required = Set(true);
        user.update(&db).await.unwrap();
    }
    assert_eq!(set_maintenance(&base, &admin, true).await.status(), 200);

    let replace = |login: &'static str| {
        let request = reqwest::Client::new()
            .post(format!("{base}/api/v1/users/password/initial"))
            .json(&serde_json::json!({
                "login": login,
                "password": TEST_PASSWORD,
                "new_password": NEW_PASSWORD,
            }));
        async move {
            let response = request.send().await.unwrap();
            let status = response.status().as_u16();
            let body: serde_json::Value = response.json().await.unwrap();
            (status, body)
        }
    };
    let hash_of = |id: i64| {
        let db = db.clone();
        async move {
            rg_db::ops::user_ops::find_by_id(&db, id)
                .await
                .unwrap()
                .unwrap()
                .password_hash
        }
    };

    let kept = hash_of(member_id).await;
    let (status, body) = replace("maint_plain").await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"]["code"], "MAINTENANCE_MODE", "{body}");
    assert_eq!(hash_of(member_id).await, kept, "the password was replaced");

    let (status, body) = replace("maint_chosen").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        set_maintenance(&base, body["token"].as_str().unwrap(), false)
            .await
            .status(),
        200
    );
}

/// card_87f5f7b8ea29: an MCP call is a POST whatever it asks for, so the mode
/// that keeps reads open closed every tool of an agent. The tool decides now:
/// what it does inside the server passes the same gate as a request from
/// outside.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn maintenance_mode_lets_mcp_read_and_refuses_what_writes() {
    let (base, db) = spawn_test_app_with_db().await;
    let admin = admin_token(&base, &db, "maint_mcp_admin").await;
    let (session, _) = register_full(&base, "maint_mcp", "maint_mcp@example.com").await;
    crate::common::create_initialised_repo(&base, &session, "tools").await;
    let (_, number) =
        crate::common::create_issue(&base, &session, "maint_mcp", "tools", "read me").await;
    let pat = create_pat(&base, &session).await;
    assert_eq!(set_maintenance(&base, &admin, true).await.status(), 200);

    let mcp = |method: &'static str, params: serde_json::Value| {
        let request = reqwest::Client::new()
            .post(format!("{base}/api/v1/mcp"))
            .bearer_auth(&pat)
            .json(&serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": method, "params": params,
            }));
        async move {
            let response = request.send().await.unwrap();
            let status = response.status().as_u16();
            let body: serde_json::Value = response.json().await.unwrap();
            assert_eq!(status, 200, "{method}: {body}");
            body
        }
    };
    let tool = |name: &'static str, arguments: serde_json::Value| {
        let call = mcp(
            "tools/call",
            serde_json::json!({ "name": name, "arguments": arguments }),
        );
        async move {
            let body = call.await;
            (
                body["result"]["isError"].as_bool().unwrap_or(false),
                body["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            )
        }
    };

    let listed = mcp("tools/list", serde_json::json!({})).await;
    assert!(
        listed["result"]["tools"]
            .as_array()
            .is_some_and(|tools| !tools.is_empty()),
        "{listed}"
    );
    let (failed, text) = tool(
        "get_issue",
        serde_json::json!({ "owner": "maint_mcp", "repo": "tools", "number": number }),
    )
    .await;
    assert!(!failed, "a reading tool is refused: {text}");
    assert!(text.contains("read me"), "{text}");

    for (name, arguments) in [
        (
            "write_file",
            serde_json::json!({
                "owner": "maint_mcp", "repo": "tools", "path": "blocked.txt",
                "content": "must not land", "message": "blocked",
            }),
        ),
        (
            "create_issue",
            serde_json::json!({ "owner": "maint_mcp", "repo": "tools", "title": "blocked" }),
        ),
    ] {
        let (failed, text) = tool(name, arguments).await;
        assert!(failed, "{name} wrote during maintenance: {text}");
        assert!(
            text.contains("maintenance mode"),
            "{name} does not say why it was refused: {text}"
        );
    }
    let (failed, text) = tool(
        "read_file",
        serde_json::json!({ "owner": "maint_mcp", "repo": "tools", "path": "blocked.txt" }),
    )
    .await;
    assert!(failed, "the refused write landed: {text}");
}
