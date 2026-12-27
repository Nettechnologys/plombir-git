use crate::common::{
    register_full, spawn_test_app_with_db, spawn_test_app_with_oci_root, spawn_test_app_with_state,
};
use axum::{
    body::to_bytes,
    extract::{Path, State},
    http::{header, HeaderMap},
};
use base64::Engine as _;
use sea_orm::ConnectionTrait;
use sha2::Digest as _;

async fn create_repo(base: &str, token: &str, name: &str, is_private: bool) {
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{}/api/v1/repos", base))
        .bearer_auth(token)
        .json(&serde_json::json!({
            "name": name,
            "is_private": is_private
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201, "create repo failed");
}

fn basic_auth(username: &str, password: &str) -> String {
    let raw = format!("{}:{}", username, password);
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(raw)
    )
}

/// The raw scoped bearer token `GET /v2/auth/token` hands out — the string a
/// docker client then presents on every request until it expires.
async fn request_oci_token_raw(base: &str, scope: &str, auth_header: Option<String>) -> String {
    let client = reqwest::Client::new();
    let mut req = client
        .get(format!("{}/v2/auth/token", base))
        .query(&[("service", "plombir-git-registry"), ("scope", scope)]);
    if let Some(auth) = auth_header {
        req = req.header(reqwest::header::AUTHORIZATION, auth);
    }

    let resp = req.send().await.unwrap();
    assert_eq!(resp.status(), 200, "token request failed");
    let body: serde_json::Value = resp.json().await.unwrap();
    body["token"]
        .as_str()
        .expect("token in response")
        .to_string()
}

async fn request_oci_token(
    base: &str,
    scope: &str,
    auth_header: Option<String>,
) -> rg_core::auth::oci_token::OciTokenClaims {
    let token = request_oci_token_raw(base, scope, auth_header).await;
    rg_core::auth::oci_token::validate_oci_token(&token, "test-secret-key")
        .expect("valid OCI token")
}

#[tokio::test]
async fn private_oci_tags_require_read_access() {
    let (base, _db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();
    let (owner_token, _owner_id) = register_full(&base, "oci_owner", "oci_owner@example.com").await;
    let (other_token, _other_id) = register_full(&base, "oci_other", "oci_other@example.com").await;
    create_repo(&base, &owner_token, "private-oci", true).await;

    let anon_resp = client
        .get(format!("{}/v2/oci_owner/private-oci/tags/list", base))
        .send()
        .await
        .unwrap();
    assert_eq!(anon_resp.status(), 401);

    let other_resp = client
        .get(format!("{}/v2/oci_owner/private-oci/tags/list", base))
        .bearer_auth(&other_token)
        .send()
        .await
        .unwrap();
    assert_eq!(other_resp.status(), 401);

    let owner_resp = client
        .get(format!("{}/v2/oci_owner/private-oci/tags/list", base))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(owner_resp.status(), 404);
}

#[tokio::test]
async fn oci_token_endpoint_grants_only_authorized_scopes() {
    let (base, _db) = spawn_test_app_with_db().await;
    let (owner_token, _owner_id) =
        register_full(&base, "oci_token_owner", "oci_token_owner@example.com").await;
    let (_other_token, _other_id) =
        register_full(&base, "oci_token_other", "oci_token_other@example.com").await;
    create_repo(&base, &owner_token, "public-image", false).await;
    create_repo(&base, &owner_token, "private-image", true).await;

    let public_pull =
        request_oci_token(&base, "repository:oci_token_owner/public-image:pull", None).await;
    assert_eq!(
        public_pull.scope.as_deref(),
        Some("repository:oci_token_owner/public-image:pull")
    );

    let private_anon =
        request_oci_token(&base, "repository:oci_token_owner/private-image:pull", None).await;
    assert!(private_anon.scope.is_none());

    let owner_push = request_oci_token(
        &base,
        "repository:oci_token_owner/private-image:pull,push",
        Some(basic_auth("oci_token_owner", "Qz7$wRtm")),
    )
    .await;
    assert_eq!(
        owner_push.scope.as_deref(),
        Some("repository:oci_token_owner/private-image:pull,push")
    );

    let other_push = request_oci_token(
        &base,
        "repository:oci_token_owner/private-image:pull,push",
        Some(basic_auth("oci_token_other", "Qz7$wRtm")),
    )
    .await;
    assert!(other_push.scope.is_none());
}

/// A push that mounts a layer from another repository asks for a token with a
/// `scope` parameter for each of the two, as the token specification has it.
/// All of them count, and each is granted on its own: one the caller may not
/// have adds nothing (card_f6487c4558ac).
#[tokio::test]
async fn every_scope_parameter_is_granted_on_its_own() {
    let (base, _db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();
    let (owner, _) = register_full(&base, "oci_scopes", "oci_scopes@example.com").await;
    let (stranger, _) = register_full(&base, "oci_stranger", "oci_stranger@example.com").await;
    create_repo(&base, &owner, "app", true).await;
    create_repo(&base, &owner, "neighbour", true).await;
    create_repo(&base, &stranger, "secret", true).await;
    create_repo(&base, &stranger, "open", false).await;

    let ask = |scopes: &[&str]| {
        let mut query = vec![("service", "plombir-git-registry".to_string())];
        query.extend(scopes.iter().map(|scope| ("scope", scope.to_string())));
        client
            .get(format!("{base}/v2/auth/token"))
            .query(&query)
            .header("authorization", basic_auth("oci_scopes", "Qz7$wRtm"))
            .send()
    };
    let answer = ask(&[
        "repository:oci_scopes/app:pull,push",
        "repository:oci_scopes/neighbour:pull",
        "repository:oci_stranger/secret:pull,push",
        "repository:oci_stranger/open:pull,push",
    ])
    .await
    .unwrap();
    assert_eq!(answer.status(), 200);
    let body: serde_json::Value = answer.json().await.unwrap();
    let token = body["token"].as_str().unwrap();
    let claims = rg_core::auth::oci_token::validate_oci_token(token, "test-secret-key").unwrap();
    assert_eq!(
        claims.scope.as_deref(),
        Some(
            "repository:oci_scopes/app:pull,push repository:oci_scopes/neighbour:pull \
             repository:oci_stranger/open:pull"
        )
    );

    // The layer of the neighbour, mounted with that one token.
    let layer = b"a layer both images have";
    let digest = format!("sha256:{}", hex::encode(sha2::Sha256::digest(layer)));
    let started = start_upload_with(&base, "oci_scopes", "neighbour", &owner).await;
    assert_eq!(started.status(), 202);
    let upload = started.headers()["location"].to_str().unwrap().to_string();
    let pushed = client
        .put(format!("{base}{upload}"))
        .query(&[("digest", digest.as_str())])
        .bearer_auth(&owner)
        .body(layer.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(pushed.status(), 201, "{}", pushed.text().await.unwrap());
    let mount = |from: &'static str| {
        client
            .post(format!("{base}/v2/oci_scopes/app/blobs/uploads/"))
            .query(&[("mount", digest.as_str()), ("from", from)])
            .bearer_auth(token)
            .send()
    };
    let mounted = mount("oci_scopes/neighbour").await.unwrap();
    assert_eq!(mounted.status(), 201, "{}", mounted.text().await.unwrap());
    // Not granted, so not mounted: an ordinary upload begins, and it does not
    // say why.
    let refused = mount("oci_stranger/secret").await.unwrap();
    assert_eq!(refused.status(), 202);
    assert!(!refused.headers().contains_key("docker-content-digest"));

    // Every scope is a permission check, so one request cannot ask for any
    // number of them.
    let many: Vec<String> = (0..200)
        .map(|n| format!("repository:oci_scopes/image-{n}:pull"))
        .collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    assert_eq!(ask(&many).await.unwrap().status(), 400);
    assert_eq!(ask(&[many.join(" ").as_str()]).await.unwrap().status(), 400);
}

/// The spec's version check is `GET /v2/`, trailing slash included.
///
/// Endpoint end-1 of the OCI distribution spec, and the very first request any
/// docker/podman/containerd client sends: it is how a client discovers that the
/// host speaks the registry protocol and where to get a token. Under `nest` an
/// inner `"/"` route answers the prefix *without* the slash, so the spelling the
/// clients actually send fell through to the SPA fallback and the whole registry
/// looked absent. Both spellings have to answer.
#[tokio::test]
async fn the_registry_answers_the_spec_version_check_path() {
    let (base, _db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();

    for path in ["/v2/", "/v2"] {
        let resp = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(
            resp.status(),
            401,
            "GET {path} must be the registry's version check, not a fallback"
        );
        assert_eq!(
            resp.headers()
                .get("Docker-Distribution-API-Version")
                .and_then(|v| v.to_str().ok()),
            Some("registry/2.0"),
            "GET {path} must identify itself as a registry"
        );
        assert!(
            resp.headers()
                .contains_key(reqwest::header::WWW_AUTHENTICATE),
            "GET {path} must carry the auth challenge that starts the token flow"
        );
    }
}

/// Endpoint end-4a, `POST /v2/{name}/blobs/uploads/`, and the bare alias beside it.
///
/// The trailing slash is what docker, podman and containerd send, and every push
/// test in this tree sends it too. `routes.rs` mounts the slashless form as a
/// second registration so "a hand-typed URL or a proxy that strips the slash
/// still reaches the registry" — a claim nothing exercised, which means the
/// alias could be dropped by a refactor with the whole suite green and the
/// failure would surface as an HTML page handed to a push client.
///
/// Both spellings are written out rather than assembled, so the route the
/// request addresses is visible to a reader and to `docs/ui-inventory.json`,
/// which reads test sources (card_d482cf7e098e).
#[tokio::test]
async fn both_spellings_of_the_upload_start_path_open_a_session() {
    let (base, _db) = spawn_test_app_with_db().await;
    let (owner_token, _) = register_full(&base, "ocialias", "ocialias@example.com").await;
    create_repo(&base, &owner_token, "alias-image", false).await;
    let token = request_oci_token_raw(
        &base,
        "repository:ocialias/alias-image:pull,push",
        Some(basic_auth("ocialias", "Qz7$wRtm")),
    )
    .await;
    let client = reqwest::Client::new();

    for path in [
        "/v2/ocialias/alias-image/blobs/uploads/",
        "/v2/ocialias/alias-image/blobs/uploads",
    ] {
        let response = client
            .post(format!("{base}{path}"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            202,
            "POST {path} must open an upload session, not fall through to the SPA"
        );
        assert!(
            response.headers().contains_key(reqwest::header::LOCATION),
            "POST {path} opened a session without saying where to send the bytes"
        );
    }
}

/// The other half of the version check, and the half that was missing: with
/// credentials it has to say `200`.
///
/// `docker login` is defined as ping → challenge → token → ping again, and it
/// reads the second ping's `200` as "these credentials are good". Answering
/// `401` to everyone meant login could never succeed, so no client could hold
/// credentials for a private repository at all. Proved live by
/// `oci_live_client_tests`; pinned here so the guarantee does not depend on a
/// Docker daemon being installed.
#[tokio::test]
async fn the_version_check_accepts_the_credentials_docker_login_presents() {
    let (base, _db) = spawn_test_app_with_db().await;
    let (user_token, _id) = register_full(&base, "v2pinger", "v2pinger@example.invalid").await;
    let client = reqwest::Client::new();

    let with_user_jwt = client
        .get(format!("{base}/v2/"))
        .bearer_auth(&user_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        with_user_jwt.status(),
        200,
        "a Plombir Git user JWT is a credential the registry accepts"
    );

    // The token `docker login` actually comes back with — minted by the realm
    // out of the challenge, for the scope the challenge names.
    let scoped = request_oci_token_raw(
        &base,
        "registry:catalog:*",
        Some(basic_auth("v2pinger", "Qz7$wRtm")),
    )
    .await;
    let with_scoped_token = client
        .get(format!("{base}/v2/"))
        .bearer_auth(&scoped)
        .send()
        .await
        .unwrap();
    assert_eq!(
        with_scoped_token.status(),
        200,
        "the second ping of the login round trip must succeed, or `docker login` fails"
    );

    // And the refusal still refuses: a token minted for nobody is not a login.
    let anonymous = request_oci_token_raw(&base, "registry:catalog:*", None).await;
    let with_anonymous_token = client
        .get(format!("{base}/v2/"))
        .bearer_auth(&anonymous)
        .send()
        .await
        .unwrap();
    assert_eq!(
        with_anonymous_token.status(),
        401,
        "an anonymous token is what a caller with no credentials gets — treating it as a login \
         would report success for a password the registry never accepted"
    );
}

/// card_87107a1e40bd: a `401` from a repository endpoint has to say where to
/// authenticate, and for *which* scope.
///
/// Only `GET /v2/` used to carry the challenge. A client that reads it off the
/// failing request — which is what the distribution spec describes — had
/// nothing to read, and one that reads the scope out of it got a percent-encoded
/// string the token endpoint cannot parse.
#[tokio::test]
async fn a_refused_repository_request_carries_a_challenge_for_its_own_scope() {
    let (base, _db) = spawn_test_app_with_db().await;
    let (token, _id) = register_full(&base, "challengeowner", "challenge@example.invalid").await;
    create_repo(&base, &token, "images", true).await;

    let refused = reqwest::Client::new()
        .get(format!("{base}/v2/challengeowner/images/manifests/v1"))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 401);

    let challenge = refused
        .headers()
        .get(reqwest::header::WWW_AUTHENTICATE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(
        challenge.contains(&format!(r#"realm="{base}/v2/auth/token""#)),
        "the challenge must point at the realm this registry serves: {challenge}"
    );
    assert!(
        challenge.contains(r#"scope="repository:challengeowner/images:pull""#),
        "the scope must be the refused operation's, verbatim — a percent-encoded one buys a token \
         that is refused again: {challenge}"
    );

    // The challenge is only useful if the realm honours the scope it names.
    let scoped = request_oci_token_raw(
        &base,
        "repository:challengeowner/images:pull",
        Some(basic_auth("challengeowner", "Qz7$wRtm")),
    )
    .await;
    let retried = reqwest::Client::new()
        .get(format!("{base}/v2/challengeowner/images/manifests/v1"))
        .bearer_auth(&scoped)
        .send()
        .await
        .unwrap();
    assert_ne!(
        retried.status(),
        401,
        "following the challenge must get the client past authentication"
    );
}

/// The realm in the challenge has to be a path this registry actually serves.
///
/// A client does not guess the token endpoint: it reads `realm=` out of the
/// `WWW-Authenticate` header of the 401 and requests its token there. Pointing
/// it at a path we do not route means `docker login` and every pull of a private
/// image fail at the first hop, with the registry answering the question
/// correctly and the client never seeing it.
#[tokio::test]
async fn the_advertised_token_realm_is_a_path_the_registry_serves() {
    let (base, _db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();
    let (owner_token, _owner_id) =
        register_full(&base, "oci_realm_owner", "oci_realm_owner@example.com").await;
    create_repo(&base, &owner_token, "realm-image", false).await;

    let challenge = client
        .get(format!("{base}/v2/"))
        .send()
        .await
        .unwrap()
        .headers()
        .get(reqwest::header::WWW_AUTHENTICATE)
        .and_then(|v| v.to_str().ok())
        .expect("the version check must issue a challenge")
        .to_string();

    let realm = challenge
        .split_once("realm=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(realm, _)| realm.to_string())
        .expect("the challenge must name a realm");

    let resp = client
        .get(&realm)
        .query(&[
            ("service", "plombir-git-registry"),
            ("scope", "repository:oci_realm_owner/realm-image:pull"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "the advertised realm {realm} is not a route this registry serves"
    );
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(
        body["token"].as_str().is_some_and(|t| !t.is_empty()),
        "the realm must issue a token: {body}"
    );
}

/// `201 Created` on a blob push has to mean the blob is retrievable.
///
/// The registry writes the bytes to blob storage and the locating row to the
/// database as two separate steps. When the second one was discarded, the push
/// still answered `201` with a `Docker-Content-Digest` — and the very next
/// `HEAD .../blobs/<digest>` returned 404. A client has no reason to retry
/// something it was told succeeded, so the image stayed broken. This walks the
/// real push sequence and then reads the blob back.
///
/// The same invariant runs in reverse too: once storage confirms the bytes,
/// missing or unreadable metadata must be a server error rather than a
/// successful zero-byte blob. The routed `HEAD` proves the wire status; a direct
/// call to the same production handler also exposes the OCI envelope that HTTP
/// correctly omits from a HEAD response body.
#[tokio::test]
async fn a_created_blob_is_retrievable_right_after_the_push() {
    let (base, db, state) = spawn_test_app_with_state().await;
    let client = reqwest::Client::new();
    let (token, _user_id) =
        register_full(&base, "oci_push_owner", "oci_push_owner@example.com").await;
    create_repo(&base, &token, "pushed-image", false).await;

    let payload = b"plombir-git-oci-blob-roundtrip";
    let digest = format!(
        "sha256:{}",
        hex::encode(<sha2::Sha256 as sha2::Digest>::digest(payload))
    );

    let start = client
        .post(format!(
            "{}/v2/oci_push_owner/pushed-image/blobs/uploads/",
            base
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    let start_status = start.status();
    if start_status != 202 {
        panic!(
            "start upload failed: {start_status} body={:?}",
            start.text().await.unwrap()
        );
    }
    let location = start
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .expect("start upload must return a Location")
        .to_string();

    let chunk = client
        .patch(format!("{}{}", base, location))
        .bearer_auth(&token)
        .body(payload.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(chunk.status(), 202, "chunk upload failed");

    let finish = client
        .put(format!("{}{}", base, location))
        .query(&[("digest", digest.as_str())])
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    crate::common::assert_blob_push_created(finish, payload.len()).await;

    // The invariant: whatever the push claimed, the blob must now be there.
    let head = client
        .head(format!(
            "{}/v2/oci_push_owner/pushed-image/blobs/{}",
            base, digest
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        head.status(),
        200,
        "push answered 201 but the blob is not retrievable"
    );
    let expected_length = payload.len().to_string();
    assert_eq!(
        head.headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()),
        Some(expected_length.as_str()),
        "HEAD must report the recorded blob size"
    );

    let fetched = client
        .get(format!(
            "{}/v2/oci_push_owner/pushed-image/blobs/{}",
            base, digest
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(fetched.status(), 200);
    assert_eq!(fetched.bytes().await.unwrap().as_ref(), payload);

    db.execute_unprepared("DELETE FROM oci_blob")
        .await
        .expect("delete blob metadata");

    let missing_row = client
        .head(format!(
            "{}/v2/oci_push_owner/pushed-image/blobs/{}",
            base, digest
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        missing_row.status(),
        500,
        "stored bytes without their metadata row must not become 200 Content-Length: 0"
    );

    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        format!("Bearer {token}").parse().unwrap(),
    );
    let missing_row = rg_http::oci::head_blob(
        State(state.clone()),
        headers.clone(),
        Path((
            "oci_push_owner".to_string(),
            "pushed-image".to_string(),
            digest.clone(),
        )),
    )
    .await;
    assert_eq!(missing_row.status(), 500);
    let missing_body: serde_json::Value = serde_json::from_slice(
        &to_bytes(missing_row.into_body(), usize::MAX)
            .await
            .expect("read missing-row OCI envelope"),
    )
    .expect("missing-row response is OCI JSON");
    assert_eq!(missing_body["errors"][0]["code"], "UNKNOWN");

    db.execute_unprepared("DROP TABLE oci_blob")
        .await
        .expect("drop oci_blob");
    let broken_lookup = rg_http::oci::head_blob(
        State(state),
        headers,
        Path((
            "oci_push_owner".to_string(),
            "pushed-image".to_string(),
            digest,
        )),
    )
    .await;
    assert_eq!(broken_lookup.status(), 500);
    let broken_body: serde_json::Value = serde_json::from_slice(
        &to_bytes(broken_lookup.into_body(), usize::MAX)
            .await
            .expect("read lookup-failure OCI envelope"),
    )
    .expect("lookup failure is OCI JSON");
    assert_eq!(broken_body["errors"][0]["code"], "UNKNOWN");
}

/// Start an upload session and stage `payload` in it, returning the session
/// `Location` and its UUID.
async fn staged_upload(
    base: &str,
    token: &str,
    owner: &str,
    repo: &str,
    payload: &[u8],
) -> (String, String) {
    let client = reqwest::Client::new();
    let start = client
        .post(format!("{base}/v2/{owner}/{repo}/blobs/uploads/"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert_eq!(start.status(), 202, "start upload failed");
    let location = start
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .expect("start upload must return a Location")
        .to_string();
    let uuid = location.rsplit('/').next().unwrap().to_string();

    let chunk = client
        .patch(format!("{base}{location}"))
        .bearer_auth(token)
        .body(payload.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(chunk.status(), 202, "chunk upload failed");

    (location, uuid)
}

/// A failed `PUT .../blobs/uploads/{uuid}?digest=` has to say *whose* fault it
/// was.
///
/// Every way of failing used to answer `400 DIGEST_INVALID`, including the ones
/// the registry caused itself. `docker push` does not retry a 400: it prints
/// `digest invalid` and stops, so an unwritable staging directory sent the
/// operator to inspect an image that was fine. Both halves of the distinction
/// are checked against the same request shape.
#[tokio::test]
async fn a_failed_finalize_separates_a_wrong_digest_from_a_broken_registry() {
    let (base, repo_root, oci_root) = spawn_test_app_with_oci_root().await;
    let client = reqwest::Client::new();
    let (token, _user_id) =
        register_full(&base, "oci_blame_owner", "oci_blame_owner@example.com").await;
    create_repo(&base, &token, "blamed-image", false).await;

    let payload = b"plombir-git-oci-blame";
    let digest = format!(
        "sha256:{}",
        hex::encode(<sha2::Sha256 as sha2::Digest>::digest(payload))
    );

    // 1. The client named a digest its own bytes do not hash to — its fault.
    let (location, _) = staged_upload(
        &base,
        &token,
        "oci_blame_owner",
        "blamed-image",
        b"different bytes",
    )
    .await;
    let mismatch = client
        .put(format!("{base}{location}"))
        .query(&[("digest", digest.as_str())])
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        mismatch.status(),
        400,
        "a digest mismatch is the client's fault"
    );
    let body: serde_json::Value = mismatch.json().await.unwrap();
    assert_eq!(body["errors"][0]["code"], "DIGEST_INVALID");

    // 2. Same request, correct digest, correct bytes — but the blob store the
    //    verified upload gets published into cannot host it. That is the
    //    registry's own failure: `500`, and the body says what broke. Where is
    //    for the log of the server (card_9a9460eaaa32).
    let (location, uuid) =
        staged_upload(&base, &token, "oci_blame_owner", "blamed-image", payload).await;
    let occupied = repo_root.join("oci");
    std::fs::write(&occupied, b"not a directory").unwrap();

    let ours = client
        .put(format!("{base}{location}"))
        .query(&[("digest", digest.as_str())])
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        ours.status(),
        500,
        "a blob store that cannot take the blob is the registry's fault, not a bad digest"
    );
    let body: serde_json::Value = ours.json().await.unwrap();
    assert_eq!(body["errors"][0]["code"], "UNKNOWN");
    assert_blames_the_storage(&body, &repo_root);
    std::fs::remove_file(&occupied).unwrap();

    // 3. And the staging file itself, which the registry owns just as much:
    //    replaced by a directory, the same PUT must still be a 500 naming it.
    let staged = oci_root
        .join("oci-uploads")
        .join("oci_blame_owner")
        .join("blamed-image")
        .join(&uuid)
        .join("data");
    assert!(
        staged.is_file(),
        "staged upload not at {}",
        staged.display()
    );
    std::fs::remove_file(&staged).unwrap();
    std::fs::create_dir(&staged).unwrap();

    let staging = client
        .put(format!("{base}{location}"))
        .query(&[("digest", digest.as_str())])
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        staging.status(),
        500,
        "an unusable staging file is the registry's fault, not a bad digest"
    );
    let body: serde_json::Value = staging.json().await.unwrap();
    assert_eq!(body["errors"][0]["code"], "UNKNOWN");
    assert_blames_the_storage(&body, &oci_root);

    // 4. So does every other question about that session.
    let url = format!("{base}{location}");
    for request in [client.get(&url), client.patch(&url).body("more")] {
        let answer = request.bearer_auth(&token).send().await.unwrap();
        assert_eq!(answer.status(), 500);
        let body = answer.json().await.unwrap();
        assert_blames_the_storage(&body, &oci_root);
    }

    // 5. A staging file that is not what the session recorded.
    std::fs::remove_dir(&staged).unwrap();
    std::fs::write(&staged, b"short").unwrap();
    let put = client.put(&url).query(&[("digest", digest.as_str())]);
    for request in [client.get(&url), client.patch(&url).body("more"), put] {
        let answer = request.bearer_auth(&token).send().await.unwrap();
        assert_eq!(answer.status(), 500);
        let body: serde_json::Value = answer.json().await.unwrap();
        let message = body["errors"][0]["message"].as_str().unwrap();
        assert!(message.contains("does not match"), "{message}");
        assert!(!message.contains(oci_root.to_str().unwrap()), "{message}");
    }
}

/// A registry failure names the storage, and not where the server keeps it.
fn assert_blames_the_storage(body: &serde_json::Value, root: &std::path::Path) {
    let message = body["errors"][0]["message"].as_str().unwrap();
    assert!(message.contains("storage"), "{message}");
    assert!(!message.contains(root.to_str().unwrap()), "{message}");
}

// ── A scoped token outliving the access it was minted for ────────────────
//
// An OCI scoped token is a capability: `get_token` runs the repository gate and
// freezes its answer into the `scope` string. What the string cannot carry is
// the answer's shelf life. Drop the collaborator, deactivate the account, and
// the token keeps saying `pull,push` for the rest of its 300 seconds — long
// enough to push a tag into a private registry, and invisible to
// `session_standing_middleware`, which parses `sub` as a user id while an OCI
// token carries a username there.
//
// Every test below mints its baseline *before* the revocation and in the same
// run: a token that answers 401 proves nothing on its own, since a token that
// was never good answers 401 too.

/// Add `username` to `owner/repo` as a writer, returning the id the removal
/// route takes.
async fn add_collaborator(
    base: &str,
    owner_token: &str,
    owner: &str,
    repo: &str,
    username: &str,
) -> i64 {
    let response = reqwest::Client::new()
        .post(format!("{base}/api/v1/repos/{owner}/{repo}/collaborators"))
        .bearer_auth(owner_token)
        .json(&serde_json::json!({"username": username, "permission": "write"}))
        .send()
        .await
        .unwrap();
    assert!(
        response.status().is_success(),
        "fixture: adding '{username}' to {owner}/{repo} failed: {}",
        response.status()
    );
    response.json::<serde_json::Value>().await.unwrap()["user_id"]
        .as_i64()
        .expect("collaborator user_id")
}

async fn remove_collaborator(base: &str, owner_token: &str, owner: &str, repo: &str, user_id: i64) {
    let response = reqwest::Client::new()
        .delete(format!(
            "{base}/api/v1/repos/{owner}/{repo}/collaborators/{user_id}"
        ))
        .bearer_auth(owner_token)
        .send()
        .await
        .unwrap();
    assert!(
        response.status().is_success(),
        "fixture: removing collaborator {user_id} failed: {}",
        response.status()
    );
}

/// `POST /v2/{owner}/{repo}/blobs/uploads/` — the first request of a
/// `docker push`, and the cheapest one that needs `push`.
async fn start_upload_with(
    base: &str,
    owner: &str,
    repo: &str,
    oci_token: &str,
) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{base}/v2/{owner}/{repo}/blobs/uploads/"))
        .bearer_auth(oci_token)
        .send()
        .await
        .unwrap()
}

/// `GET /v2/{owner}/{repo}/tags/list` — the cheapest request that needs `pull`.
async fn list_tags_with(base: &str, owner: &str, repo: &str, oci_token: &str) -> reqwest::Response {
    reqwest::Client::new()
        .get(format!("{base}/v2/{owner}/{repo}/tags/list"))
        .bearer_auth(oci_token)
        .send()
        .await
        .unwrap()
}

/// Dropping a collaborator has to reach the scoped tokens they already hold.
#[tokio::test]
async fn a_scoped_token_stops_working_when_the_collaborator_is_dropped() {
    let (base, _db) = spawn_test_app_with_db().await;
    let (owner_token, _) = register_full(&base, "ocirevowner", "ocirevowner@example.com").await;
    register_full(&base, "ocirevmate", "ocirevmate@example.com").await;
    create_repo(&base, &owner_token, "revoke-oci", true).await;
    let mate_id = add_collaborator(
        &base,
        &owner_token,
        "ocirevowner",
        "revoke-oci",
        "ocirevmate",
    )
    .await;

    // The collaborator takes a token while they still may. The gate ran here,
    // and its answer is now frozen into the token for the next five minutes.
    let token = request_oci_token_raw(
        &base,
        "repository:ocirevowner/revoke-oci:pull,push",
        Some(basic_auth("ocirevmate", "Qz7$wRtm")),
    )
    .await;

    let push_before = start_upload_with(&base, "ocirevowner", "revoke-oci", &token).await;
    assert_eq!(
        push_before.status(),
        202,
        "the token never granted a push, so it failing later would prove nothing"
    );
    let pull_before = list_tags_with(&base, "ocirevowner", "revoke-oci", &token).await;
    assert_ne!(
        pull_before.status(),
        401,
        "the token never granted a pull, so it failing later would prove nothing"
    );

    remove_collaborator(&base, &owner_token, "ocirevowner", "revoke-oci", mate_id).await;

    let push_after = start_upload_with(&base, "ocirevowner", "revoke-oci", &token).await;
    assert_eq!(
        push_after.status(),
        401,
        "a dropped collaborator's token still starts a push into the private registry"
    );
    let pull_after = list_tags_with(&base, "ocirevowner", "revoke-oci", &token).await;
    assert_eq!(
        pull_after.status(),
        401,
        "a dropped collaborator's token still pulls from the private registry"
    );

    // The refusal has to be one docker can read: the OCI envelope, not the
    // AppError body, and the code the spec names for it.
    let body: serde_json::Value = push_after.json().await.unwrap();
    assert_eq!(
        body["errors"][0]["code"], "UNAUTHORIZED",
        "the refusal must keep the OCI error-envelope: {body}"
    );
    assert!(
        body.get("error").is_none(),
        "the refusal must not be the AppError JSON body: {body}"
    );
}

/// Deactivating an account has to reach the scoped tokens it already holds.
///
/// This is the half `session_standing_middleware` cannot reach: it resolves a
/// caller by parsing `sub` as a user id, and an OCI token puts a username
/// there, so an offboarded account's token was never even looked at.
#[tokio::test]
async fn deactivating_an_account_revokes_its_unexpired_oci_token() {
    let (base, db) = spawn_test_app_with_db().await;
    let (owner_token, owner_id) =
        register_full(&base, "ocigoneowner", "ocigoneowner@example.com").await;
    create_repo(&base, &owner_token, "gone-oci", true).await;

    let token = request_oci_token_raw(
        &base,
        "repository:ocigoneowner/gone-oci:pull,push",
        Some(basic_auth("ocigoneowner", "Qz7$wRtm")),
    )
    .await;

    let before = start_upload_with(&base, "ocigoneowner", "gone-oci", &token).await;
    assert_eq!(
        before.status(),
        202,
        "the token never granted a push, so it failing later would prove nothing"
    );

    crate::common::standby_administrator(&db).await;
    rg_db::ops::user_ops::update_by_id(&db, owner_id, None, None, None, Some(false))
        .await
        .expect("deactivate user")
        .expect("registered user must exist");

    let after = start_upload_with(&base, "ocigoneowner", "gone-oci", &token).await;
    assert_eq!(
        after.status(),
        401,
        "a deactivated account's unexpired token still pushes to its private registry"
    );
    let pull = list_tags_with(&base, "ocigoneowner", "gone-oci", &token).await;
    assert_eq!(
        pull.status(),
        401,
        "a deactivated account's unexpired token still pulls from its private registry"
    );
}

/// A scoped token names its owner by username and outlives the request that
/// minted it. Retirement or DELETE between minting and use must turn the next
/// use into `Gone`, never into a `TokenSubject::User` for the account as it
/// was when the token was issued.
#[tokio::test]
async fn retirement_or_delete_wins_oci_scoped_token_owner_finalization() {
    for (index, delete) in [false, true].into_iter().enumerate() {
        let (base, db) = spawn_test_app_with_db().await;
        let username = format!("oci_owner_finish_{index}");
        let repo = format!("owner-finish-{index}");
        let (owner_token, user_id) =
            register_full(&base, &username, &format!("{username}@example.invalid")).await;
        create_repo(&base, &owner_token, &repo, true).await;

        let scope = format!("repository:{username}/{repo}:pull,push");
        let token =
            request_oci_token_raw(&base, &scope, Some(basic_auth(&username, "Qz7$wRtm"))).await;
        let baseline = start_upload_with(&base, &username, &repo, &token).await;
        assert_eq!(
            baseline.status(),
            202,
            "the healthy OCI scoped token never reached its owner finalizer"
        );

        db.execute_unprepared(&if delete {
            format!("DELETE FROM users WHERE id = {user_id}")
        } else {
            format!(
                "UPDATE users SET deleted_at = CURRENT_TIMESTAMP, \
                 updated_at = CURRENT_TIMESTAMP WHERE id = {user_id}"
            )
        })
        .await
        .expect("retire or delete the OCI capability owner");

        let rejected = start_upload_with(&base, &username, &repo, &token).await;
        assert_eq!(
            rejected.status(),
            401,
            "OCI published a positive actor verdict after owner lifecycle loss"
        );

        let owner = rg_db::ops::user_ops::find_by_id(&db, user_id)
            .await
            .expect("read OCI capability owner after lifecycle loss");
        if delete {
            assert!(owner.is_none(), "physical owner deletion did not happen");
        } else {
            assert!(
                owner
                    .expect("retirement keeps the owner row")
                    .deleted_at
                    .is_some(),
                "owner retirement did not happen"
            );
        }
    }
}

/// A token that outlived its *repository* rather than its holder.
///
/// The anonymous case: a public image's token is minted for `anonymous` and the
/// gate admits it because the repository is public. Flip the repository to
/// private and the frozen scope still says `pull`.
#[tokio::test]
async fn an_anonymous_scoped_token_stops_working_when_the_repository_turns_private() {
    let (base, db) = spawn_test_app_with_db().await;
    let (owner_token, _) = register_full(&base, "ociflipowner", "ociflipowner@example.com").await;
    create_repo(&base, &owner_token, "flip-oci", false).await;

    let token = request_oci_token_raw(&base, "repository:ociflipowner/flip-oci:pull", None).await;

    let before = list_tags_with(&base, "ociflipowner", "flip-oci", &token).await;
    assert_ne!(
        before.status(),
        401,
        "the anonymous token never pulled, so it failing later would prove nothing"
    );

    // No REST route flips visibility, so the fixture writes the row the read
    // gate reads on every request — the same way the LFS revocation tests do.
    {
        use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
        let repo = rg_db::entities::repository::Entity::find()
            .filter(rg_db::entities::repository::Column::Name.eq("flip-oci"))
            .one(&db)
            .await
            .unwrap()
            .expect("fixture repository");
        let repo_id = repo.id;
        let mut repo: rg_db::entities::repository::ActiveModel = repo.into();
        repo.is_private = Set(true);
        repo.update(&db).await.expect("flip repository to private");
        rg_core::repo::service::invalidate_perm_cache_all(&db);
        let _ = repo_id;
    }

    let after = list_tags_with(&base, "ociflipowner", "flip-oci", &token).await;
    assert_eq!(
        after.status(),
        401,
        "a token minted while the repository was public still pulls after it turned private"
    );
}

/// A database that cannot answer is not a credentials problem.
///
/// The scoped branch now makes DB calls of its own — resolving `sub` to an
/// account, then asking the repository gate — and each is a place where a
/// failure could be folded into "not allowed". Folded, it answers 401, which is
/// the one status that sends docker straight back to the token endpoint to loop
/// instead of backing off. With a perfectly valid token presented, an outage
/// must still read as an outage.
#[tokio::test]
async fn a_database_outage_under_a_scoped_token_is_503_not_401() {
    let (base, db) = spawn_test_app_with_db().await;
    let (owner_token, _) = register_full(&base, "ocioutowner", "ocioutowner@example.com").await;
    create_repo(&base, &owner_token, "outage-oci", true).await;

    let token = request_oci_token_raw(
        &base,
        "repository:ocioutowner/outage-oci:pull,push",
        Some(basic_auth("ocioutowner", "Qz7$wRtm")),
    )
    .await;

    db.close().await.expect("close pool");

    let response = list_tags_with(&base, "ocioutowner", "outage-oci", &token).await;
    assert_eq!(
        response.status(),
        503,
        "an outage under a valid scoped token must stay retryable, not read as a bad credential"
    );
    let body: serde_json::Value = response.json().await.unwrap();
    assert!(
        body.get("errors").and_then(|e| e.as_array()).is_some(),
        "the outage must keep the OCI error-envelope: {body}"
    );
}

// ── What a registry token was issued for ───────────────────────────────────
//
// A registry token stands for the credential that was shown to get it, and
// ends with it: the same rule, and the same check, as a signed LFS address
// (`lfs_signed_url_tests`).

const PASSWORD: &str = "Qz7$wRtm";
const NEXT_PASSWORD: &str = "Nw9#pLqz";

/// An owner with a private repository, and an administrator beside them.
struct Registry {
    base: String,
    db: rg_db::DatabaseConnection,
    admin: String,
    owner: String,
    owner_id: i64,
}

impl Registry {
    async fn start() -> Self {
        let (base, db) = spawn_test_app_with_db().await;
        let (admin, admin_id) = register_full(&base, "ociadmin", "ociadmin@example.com").await;
        rg_db::ops::user_ops::update_by_id(&db, admin_id, None, None, Some(true), None)
            .await
            .unwrap()
            .expect("the administrator exists");
        let (owner, owner_id) = register_full(&base, "ociowner", "ociowner@example.com").await;
        create_repo(&base, &owner, "image", true).await;
        Self {
            base,
            db,
            admin,
            owner,
            owner_id,
        }
    }

    /// What `docker login` gets for this secret.
    async fn token_for(&self, secret: &str) -> String {
        request_oci_token_raw(
            &self.base,
            "repository:ociowner/image:pull,push",
            Some(basic_auth("ociowner", secret)),
        )
        .await
    }

    /// The answers to the first request of a push and to one of a pull, which
    /// lists the tags: none, once a push has begun.
    async fn answers(&self, token: &str) -> (u16, u16) {
        let push = start_upload_with(&self.base, "ociowner", "image", token).await;
        let pull = list_tags_with(&self.base, "ociowner", "image", token).await;
        (push.status().as_u16(), pull.status().as_u16())
    }

    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        session: Option<&str>,
        body: serde_json::Value,
    ) -> serde_json::Value {
        let mut request = reqwest::Client::new()
            .request(method.clone(), format!("{}/api/v1{path}", self.base))
            .json(&body);
        if let Some(session) = session {
            request = request.bearer_auth(session);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let answer = response.json().await.unwrap_or_default();
        assert!(status.is_success(), "{method} {path}: {status} {answer}");
        answer
    }

    /// A personal access token: its id and its secret.
    async fn access_token(&self) -> (i64, String) {
        let created = self
            .send(
                reqwest::Method::POST,
                "/users/tokens",
                Some(&self.owner),
                serde_json::json!({ "name": "build-host", "scopes": "repo" }),
            )
            .await;
        (
            created["id"].as_i64().expect("token id"),
            created["token"].as_str().expect("token").to_string(),
        )
    }
}

const ADMITTED: (u16, u16) = (202, 200);
const REFUSED: (u16, u16) = (401, 401);

#[tokio::test]
async fn a_registry_token_ends_with_the_access_token_it_was_issued_for() {
    let registry = Registry::start().await;
    let (revoked_id, revoked) = registry.access_token().await;
    let (_, kept) = registry.access_token().await;
    let of_revoked = registry.token_for(&revoked).await;
    let of_kept = registry.token_for(&kept).await;
    let of_password = registry.token_for(PASSWORD).await;
    for token in [&of_revoked, &of_kept, &of_password] {
        assert_eq!(registry.answers(token).await, ADMITTED);
    }

    registry
        .send(
            reqwest::Method::DELETE,
            &format!("/users/tokens/{revoked_id}"),
            Some(&registry.owner),
            serde_json::Value::Null,
        )
        .await;

    assert_eq!(
        registry.answers(&of_revoked).await,
        REFUSED,
        "the registry token outlived the access token it was issued for"
    );
    for token in [&of_kept, &of_password] {
        assert_eq!(
            registry.answers(token).await,
            ADMITTED,
            "a registry token ended with an access token it has nothing to do with"
        );
    }
}

/// An access token that runs out takes the registry token with it, although
/// its row is still there.
#[tokio::test]
async fn a_registry_token_ends_when_the_access_token_expires() {
    use sea_orm::{ActiveModelTrait, EntityTrait, Set};

    let registry = Registry::start().await;
    let (id, secret) = registry.access_token().await;
    let token = registry.token_for(&secret).await;
    assert_eq!(registry.answers(&token).await, ADMITTED);

    let row = rg_db::entities::access_token::Entity::find_by_id(id)
        .one(&registry.db)
        .await
        .unwrap()
        .expect("the access token's row");
    let mut row: rg_db::entities::access_token::ActiveModel = row.into();
    row.expires_at = Set(Some(
        (chrono::Utc::now() - chrono::Duration::seconds(1)).into(),
    ));
    row.update(&registry.db).await.unwrap();

    assert_eq!(registry.answers(&token).await, REFUSED);
}

/// Everything that ends the sessions of an account ends the registry tokens
/// its password got. An access token is another credential and stays, and so
/// does what it got; the password that is right from then on gets a new one.
#[tokio::test]
async fn a_registry_token_for_a_password_ends_with_the_sessions_of_the_account() {
    use reqwest::Method;
    use serde_json::json;

    for act in [
        "sign out",
        "change",
        "reset by link",
        "reset by administrator",
    ] {
        let registry = Registry::start().await;
        let (_, access_token) = registry.access_token().await;
        let of_password = registry.token_for(PASSWORD).await;
        let of_access_token = registry.token_for(&access_token).await;
        for token in [&of_password, &of_access_token] {
            assert_eq!(registry.answers(token).await, ADMITTED, "before: {act}");
        }

        let owner = Some(registry.owner.as_str());
        let password_now = match act {
            "sign out" => {
                registry
                    .send(Method::POST, "/users/logout", owner, json!({}))
                    .await;
                Some(PASSWORD)
            }
            "change" => {
                let body = json!({
                    "current_password": PASSWORD,
                    "new_password": NEXT_PASSWORD,
                });
                registry
                    .send(Method::PUT, "/users/me/password", owner, body)
                    .await;
                Some(NEXT_PASSWORD)
            }
            "reset by link" => {
                let link = "registry-reset-link";
                rg_db::ops::password_reset_token_ops::create(
                    &registry.db,
                    registry.owner_id,
                    &hex::encode(sha2::Sha256::digest(link.as_bytes())),
                    chrono::Utc::now() + chrono::Duration::minutes(15),
                )
                .await
                .expect("a reset link");
                let body = json!({ "token": link, "new_password": NEXT_PASSWORD });
                registry
                    .send(Method::POST, "/users/reset-password", None, body)
                    .await;
                Some(NEXT_PASSWORD)
            }
            _ => {
                let path = format!("/admin/users/{}/password-reset", registry.owner_id);
                registry
                    .send(Method::POST, &path, Some(&registry.admin), json!({}))
                    .await;
                // The new one opens the web login only, until it is changed.
                None
            }
        };

        assert_eq!(
            registry.answers(&of_password).await,
            REFUSED,
            "the registry token outlived this: {act}"
        );
        assert_eq!(
            registry.answers(&of_access_token).await,
            ADMITTED,
            "an access token stays after this, and what it got does too: {act}"
        );
        if let Some(password) = password_now {
            let next = registry.token_for(password).await;
            assert_eq!(registry.answers(&next).await, ADMITTED, "after: {act}");
        }
    }
}

/// A second factor signs nobody out: the sessions the account has stay, and
/// what they opened does too — a registry token and a signed LFS address
/// alike. The password itself gets no new registry token from then on.
#[tokio::test]
async fn a_second_factor_leaves_what_the_password_already_opened() {
    let registry = Registry::start().await;
    let token = registry.token_for(PASSWORD).await;
    let content = b"stored under a session older than the second factor";
    let oid = hex::encode(sha2::Sha256::digest(content));
    let batch = registry
        .send(
            reqwest::Method::POST,
            "/repos/ociowner/image/lfs/objects/batch",
            Some(&registry.owner),
            serde_json::json!({
                "operation": "upload",
                "objects": [{ "oid": oid, "size": content.len() }],
            }),
        )
        .await;
    let href = batch["objects"][0]["actions"]["upload"]["href"]
        .as_str()
        .expect("an upload address")
        .to_string();

    rg_db::ops::user_ops::enable_mfa(&registry.db, registry.owner_id)
        .await
        .expect("enable the second factor");

    assert_eq!(registry.answers(&token).await, ADMITTED);
    let stored = reqwest::Client::new()
        .put(href)
        .body(content.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(stored.status(), 200);
    let refused = reqwest::Client::new()
        .get(format!("{}/v2/auth/token", registry.base))
        .header("authorization", basic_auth("ociowner", PASSWORD))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 401);
}

/// A token from before the server recorded what it was issued for works until
/// it expires, while its account does: an upgrade interrupts no push.
#[tokio::test]
async fn a_registry_token_from_before_an_upgrade_works_while_its_account_does() {
    let registry = Registry::start().await;
    let now = chrono::Utc::now().timestamp();
    let token = jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &serde_json::json!({
            "iss": "plombir-git",
            "sub": "ociowner",
            "aud": "plombir-git-registry",
            "iat": now,
            "exp": now + 300,
            "scope": "repository:ociowner/image:pull,push",
        }),
        &jsonwebtoken::EncodingKey::from_secret(b"test-secret-key"),
    )
    .unwrap();
    assert_eq!(registry.answers(&token).await, ADMITTED);

    rg_db::ops::user_ops::update_by_id(
        &registry.db,
        registry.owner_id,
        None,
        None,
        None,
        Some(false),
    )
    .await
    .unwrap()
    .expect("the owner exists");
    assert_eq!(registry.answers(&token).await, REFUSED);
}

/// Reading a public image takes no credential, and showing one that no longer
/// stands is still refused, as it is over git and for LFS: the client learns
/// that it has to sign in again instead of reading on as nobody.
#[tokio::test]
async fn a_registry_token_that_ended_is_refused_on_a_public_repository() {
    let registry = Registry::start().await;
    for name in ["open", "beside"] {
        create_repo(&registry.base, &registry.owner, name, false).await;
    }
    let (id, secret) = registry.access_token().await;
    let token = request_oci_token_raw(
        &registry.base,
        "repository:ociowner/open:pull",
        Some(basic_auth("ociowner", &secret)),
    )
    .await;
    // The repositories hold no image yet, so an admitted pull is a `404`.
    let pull = |repo: &'static str| list_tags_with(&registry.base, "ociowner", repo, &token);
    for repo in ["open", "beside"] {
        assert_eq!(pull(repo).await.status(), 404, "{repo}");
    }

    registry
        .send(
            reqwest::Method::DELETE,
            &format!("/users/tokens/{id}"),
            Some(&registry.owner),
            serde_json::Value::Null,
        )
        .await;

    for repo in ["open", "beside"] {
        let refused = pull(repo).await;
        assert_eq!(refused.status(), 401, "{repo}");
        assert!(refused
            .headers()
            .contains_key(reqwest::header::WWW_AUTHENTICATE));
    }
    let nobody = reqwest::get(format!("{}/v2/ociowner/open/tags/list", registry.base))
        .await
        .unwrap();
    assert_eq!(nobody.status(), 404, "a pull without a credential");
}

/// `anonymous` is what a token issued to nobody names, and also a name an
/// account may have. What the token was issued for tells the two apart.
#[tokio::test]
async fn an_account_named_anonymous_uses_the_registry_as_itself() {
    let (base, _db) = spawn_test_app_with_db().await;
    let (owner, _) = register_full(&base, "anonymous", "anonymous@example.com").await;
    create_repo(&base, &owner, "image", true).await;
    let scope = "repository:anonymous/image:pull,push";
    let own = request_oci_token_raw(&base, scope, Some(basic_auth("anonymous", PASSWORD))).await;
    let nobodys = request_oci_token_raw(&base, scope, None).await;

    for (token, version, push, pull) in [(&own, 200, 202, 200), (&nobodys, 401, 401, 401)] {
        let check = reqwest::Client::new()
            .get(format!("{base}/v2/"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_eq!(check.status(), version);
        let started = start_upload_with(&base, "anonymous", "image", token).await;
        assert_eq!(started.status(), push);
        let listed = list_tags_with(&base, "anonymous", "image", token).await;
        assert_eq!(listed.status(), pull);
    }
}
