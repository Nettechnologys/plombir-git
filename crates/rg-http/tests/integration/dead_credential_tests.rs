//! card_a4af86811bd9: a credential the client presents and the server cannot
//! resolve is refused, not served as anonymous.
//!
//! A revoked personal access token, the token of an agent run that ended, an
//! expired session: each used to fall through to the anonymous reader, so a
//! public repository answered `200` with anonymous rights and a private one
//! `404` — a CI script with a dead token was told the repository was gone.
//! They now get `401` before any repository is looked at, with the same body
//! for both, so the refusal says nothing about the resource.
//!
//! The boundary is "this server's own user credential": an `ifp_` access
//! token or a session token signed here. Anything else in `Authorization` may
//! be another door's (a CI job token, a registry token) and is left to it; a
//! request with no credential, and a stale session cookie a browser attaches
//! to every page, stay anonymous as before.

use crate::common::{
    build_test_app_state_with, register_full, register_user, setup_test_db, wait_for_listener,
    StateOverrides,
};

struct Fixture {
    db: rg_db::DatabaseConnection,
    base: String,
    http: reqwest::Client,
    jwt_secret: String,
    alice_id: i64,
    /// A live PAT of Alice's.
    live: String,
    /// A PAT of Alice's that she revoked.
    revoked: String,
    /// A live PAT of Alice's that may not touch repositories.
    user_only: String,
    _dir: tempfile::TempDir,
}

/// Alice with a private `alice/secret` and a public `alice/open`, a live PAT
/// and a revoked one.
async fn fixture() -> Fixture {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let state = build_test_app_state_with(db.clone(), repo_root.clone(), StateOverrides::default());
    let jwt_secret = state.jwt_secret.to_string();
    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    wait_for_listener(&addr).await;
    let base = format!("http://{addr}");

    register_user(&base, "root", "root@example.test", "Qz7$wRtm").await;
    let (alice, alice_id) = register_full(&base, "alice", "alice@example.test").await;
    for (name, private) in [("secret", true), ("open", false)] {
        rg_core::repo::service::create_repo(&db, alice_id, name, None, private, &repo_root, None)
            .await
            .unwrap();
    }

    let http = reqwest::Client::new();
    let mint = |name: &'static str, scopes: &'static str| {
        let http = http.clone();
        let url = format!("{base}/api/v1/users/tokens");
        let session = alice.clone();
        async move {
            let minted = http
                .post(url)
                .bearer_auth(session)
                .json(&serde_json::json!({ "name": name, "scopes": scopes }))
                .send()
                .await
                .unwrap();
            let status = minted.status();
            let body: serde_json::Value = minted.json().await.unwrap();
            assert_eq!(status, 201, "{body}");
            (
                body["id"].as_i64().unwrap(),
                body["token"].as_str().unwrap().to_string(),
            )
        }
    };
    let (_, live) = mint("live", "repo").await;
    let (revoked_id, revoked) = mint("revoked", "repo").await;
    let (_, user_only) = mint("user-only", "user").await;
    let deleted = http
        .delete(format!("{base}/api/v1/users/tokens/{revoked_id}"))
        .bearer_auth(&alice)
        .send()
        .await
        .unwrap();
    assert!(deleted.status().is_success(), "revoke the token");

    Fixture {
        db,
        base,
        http,
        jwt_secret,
        alice_id,
        live,
        revoked,
        user_only,
        _dir: dir,
    }
}

/// How a request carries its credential.
#[derive(Clone, Copy, Debug)]
enum Presented<'a> {
    None,
    Bearer(&'a str),
    Token(&'a str),
    /// HTTP Basic with the credential as the password.
    Basic(&'a str),
    Cookie(&'a str),
}

impl Fixture {
    async fn get(&self, path: &str, credential: Presented<'_>) -> (u16, String) {
        let request = self.http.get(format!("{}{path}", self.base));
        let request = match credential {
            Presented::None => request,
            Presented::Bearer(token) => request.bearer_auth(token),
            Presented::Token(token) => request.header("authorization", format!("token {token}")),
            Presented::Basic(token) => request.basic_auth("alice", Some(token)),
            Presented::Cookie(token) => {
                request.header("cookie", format!("plombir_git_token={token}"))
            }
        };
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        (status, response.text().await.unwrap())
    }

    /// The `Authorization` value `credential` is sent as.
    fn authorization(&self, credential: Presented<'_>) -> String {
        use base64::Engine as _;
        match credential {
            Presented::Bearer(token) => format!("Bearer {token}"),
            Presented::Token(token) => format!("token {token}"),
            Presented::Basic(token) => format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode(format!("alice:{token}"))
            ),
            Presented::None | Presented::Cookie(_) => unreachable!("not an Authorization header"),
        }
    }

    fn expired_session(&self) -> String {
        rg_core::auth::jwt::generate_token(self.alice_id, "alice", 0, &self.jwt_secret, -1).unwrap()
    }
}

#[tokio::test]
async fn a_dead_credential_is_refused_before_the_repository_is_looked_at() {
    let f = fixture().await;
    let unknown = format!(
        "{}{}",
        rg_core::auth::access_token::ACCESS_TOKEN_PREFIX,
        "0".repeat(64)
    );
    let expired = f.expired_session();
    let secret = "/api/v1/repos/alice/secret";
    let open = "/api/v1/repos/alice/open";

    // Baselines: no credential is the anonymous reader, a live token is Alice.
    assert_eq!(f.get(secret, Presented::None).await.0, 404);
    assert_eq!(f.get(open, Presented::None).await.0, 200);
    assert_eq!(f.get(secret, Presented::Bearer(&f.live)).await.0, 200);
    assert_eq!(f.get(secret, Presented::Basic(&f.live)).await.0, 200);

    for credential in [
        Presented::Bearer(&f.revoked),
        Presented::Token(&f.revoked),
        Presented::Basic(&f.revoked),
        Presented::Bearer(&unknown),
        Presented::Bearer(&expired),
    ] {
        let (secret_status, secret_body) = f.get(secret, credential).await;
        let (open_status, open_body) = f.get(open, credential).await;
        assert_eq!(
            secret_status, 401,
            "{credential:?} on the private repository: {secret_body}"
        );
        assert_eq!(
            open_status, 401,
            "{credential:?} on the public repository: {open_body}"
        );
        let code = |body: &str| {
            let body: serde_json::Value = serde_json::from_str(body).unwrap();
            (
                body["error"]["code"].clone(),
                body["error"]["message"].clone(),
            )
        };
        assert_eq!(
            code(&secret_body),
            code(&open_body),
            "{credential:?}: the refusal differs between a private and a public repository"
        );
        assert_eq!(code(&open_body).0, "UNAUTHORIZED", "{open_body}");
    }

    // Outside the boundary: a value that is no credential of this server is
    // another door's to resolve, and an ambient cookie a browser keeps
    // sending after its session ended must not lock it out of public pages.
    assert_eq!(f.get(secret, Presented::Bearer("not-a-token")).await.0, 404);
    assert_eq!(f.get(open, Presented::Bearer("not-a-token")).await.0, 200);
    assert_eq!(f.get(open, Presented::Cookie(&expired)).await.0, 200);
}

/// Git over HTTP resolves its caller itself, outside the REST middleware.
#[tokio::test]
async fn git_over_http_refuses_a_dead_token_instead_of_serving_it_anonymously() {
    let f = fixture().await;
    let refs = "/alice/open.git/info/refs?service=git-upload-pack";
    assert_eq!(f.get(refs, Presented::None).await.0, 200, "anonymous clone");
    assert_eq!(f.get(refs, Presented::Basic(&f.live)).await.0, 200);
    for credential in [Presented::Basic(&f.revoked), Presented::Bearer(&f.revoked)] {
        let response = f
            .http
            .get(format!("{}{refs}", f.base))
            .header("authorization", f.authorization(credential))
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        // The challenge is what makes `git` ask its credential helper again.
        let challenge = response
            .headers()
            .get("www-authenticate")
            .map(|value| value.to_str().unwrap().to_string());
        let body = response.text().await.unwrap();
        assert_eq!(status, 401, "{credential:?}: {body}");
        assert_eq!(body, "bad credentials");
        assert_eq!(challenge.as_deref(), Some("Basic realm=\"Plombir Git\""));
    }
}

/// card_af72b8f5b26b: a live token without the `repo` scope was served as the
/// anonymous reader: a public repository was read as nobody, and a private one
/// asked for a password as if the token had never been sent. It is refused, and
/// told why, before any repository is looked at.
///
/// `403`, not `401`: on a `401` git tells its credential helper to forget the
/// token, and this one is good, only not for this.
#[tokio::test]
async fn git_over_http_tells_a_token_without_the_repo_scope_what_it_lacks() {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    let f = fixture().await;
    let refs =
        |repo: &str, service: &str| format!("/alice/{repo}.git/info/refs?service=git-{service}");
    let mut refusals = Vec::new();
    for repo in ["open", "secret", "missing"] {
        for service in ["upload-pack", "receive-pack"] {
            for credential in [
                Presented::Basic(&f.user_only),
                Presented::Bearer(&f.user_only),
            ] {
                let (status, body) = f.get(&refs(repo, service), credential).await;
                assert_eq!(status, 403, "{repo} {service} {credential:?}: {body}");
                refusals.push(body);
            }
        }
    }
    assert!(refusals[0].contains("repo"), "no reason: {}", refusals[0]);
    assert!(
        refusals.iter().all(|body| *body == refusals[0]),
        "the refusal says something about the repository: {refusals:?}"
    );

    // The journal has it, as it has the same refusal on the REST API.
    let denials = rg_db::entities::audit_log::Entity::find()
        .filter(rg_db::entities::audit_log::Column::Action.eq("agent.scope_denied"))
        .all(&f.db)
        .await
        .unwrap();
    assert_eq!(denials.len(), refusals.len());

    // Nobody, and a token that has the scope, are answered as before.
    let upload = |repo| refs(repo, "upload-pack");
    assert_eq!(f.get(&upload("open"), Presented::None).await.0, 200);
    assert_eq!(f.get(&upload("secret"), Presented::None).await.0, 401);
    let live = Presented::Basic(&f.live);
    assert_eq!(f.get(&upload("open"), live).await.0, 200);
    assert_eq!(f.get(&upload("secret"), live).await.0, 200);
}
