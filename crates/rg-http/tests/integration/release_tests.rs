//! Integration tests for Releases endpoint.
//!
//! Guards:
//!   POST   /repos/:o/:r/releases        — create release
//!   GET    /repos/:o/:r/releases        — list releases (paginated)
//!   GET    /repos/:o/:r/releases/:id    — get release
//!   PATCH  /repos/:o/:r/releases/:id   — update release
//!   DELETE /repos/:o/:r/releases/:id   — delete release
//!   GET    /repos/:o/:r/releases/assets/:asset_id — get asset metadata

use crate::common::{
    create_initialised_repo, register_user, setup_test_db, spawn_test_app,
    spawn_test_app_over_db_with, StateOverrides,
};
use sea_orm::{ConnectionTrait, Statement};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PW: &str = "Qz7$wRtm";

async fn setup(suffix: &str) -> (String, String, String, String) {
    let base = spawn_test_app().await;
    let owner = format!("reluser{suffix}");
    let token = register_user(&base, &owner, &format!("reluser{suffix}@example.com"), PW).await;
    let repo = format!("relrepo{suffix}");
    create_initialised_repo(&base, &token, &repo).await;
    (base, token, owner, repo)
}

async fn create_release(
    base: &str,
    token: &str,
    owner: &str,
    repo: &str,
    tag: &str,
    title: &str,
) -> serde_json::Value {
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{}/api/v1/repos/{}/{}/releases", base, owner, repo))
        .bearer_auth(token)
        .json(&serde_json::json!({
            "tag_name": tag,
            "title": title,
            "body": "Release notes here",
            "is_draft": false,
            "is_prerelease": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        201,
        "create release '{}' failed: {}",
        tag,
        resp.status()
    );
    resp.json().await.unwrap()
}

/// The whole answer to a request that declares a `Content-Length` and then
/// sends no body — headers and body both, so a caller can assert on the
/// envelope and not only on the status line.
async fn headers_only_asset_upload_response(
    base: &str,
    path: &str,
    token: Option<&str>,
    content_length: usize,
) -> String {
    let authority = base.strip_prefix("http://").expect("HTTP test base URL");
    let mut stream = tokio::net::TcpStream::connect(authority).await.unwrap();
    let authorization = token
        .map(|token| format!("Authorization: Bearer {token}\r\n"))
        .unwrap_or_default();
    let request = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: {authority}\r\n\
         {authorization}\
         Content-Type: application/octet-stream\r\n\
         Content-Disposition: attachment; filename=boundary.bin\r\n\
         Content-Length: {content_length}\r\n\
         Connection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();

    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut response))
        .await
        .expect("the upload gate waited for a body it should not read")
        .unwrap();
    String::from_utf8_lossy(&response).into_owned()
}

async fn headers_only_asset_upload_status(
    base: &str,
    path: &str,
    token: Option<&str>,
    content_length: usize,
) -> u16 {
    let response = headers_only_asset_upload_response(base, path, token, content_length).await;
    let status_line = response.lines().next().expect("HTTP status line");
    status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap()
}

#[tokio::test]
async fn test_create_and_get_release() {
    let (base, token, owner, repo) = setup("1").await;

    let release = create_release(&base, &token, &owner, &repo, "v1.0.0", "First Release").await;
    assert_eq!(release["tag_name"], "v1.0.0");
    assert_eq!(release["title"], "First Release");
    assert_eq!(release["is_draft"], false);

    let id = release["id"].as_i64().unwrap();
    let client = reqwest::Client::new();
    let resp = client
        .get(format!(
            "{}/api/v1/repos/{}/{}/releases/{}",
            base, owner, repo, id
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let got: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(got["id"], id);
    assert_eq!(got["tag_name"], "v1.0.0");
}

#[tokio::test]
async fn test_list_releases() {
    let (base, token, owner, repo) = setup("2").await;

    for (tag, title) in &[
        ("v0.1.0", "Alpha"),
        ("v0.2.0", "Beta"),
        ("v1.0.0", "Stable"),
    ] {
        create_release(&base, &token, &owner, &repo, tag, title).await;
    }

    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{}/api/v1/repos/{}/{}/releases", base, owner, repo))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    let releases = body["data"].as_array().unwrap();
    assert_eq!(releases.len(), 3);
}

#[tokio::test]
async fn test_update_release() {
    let (base, token, owner, repo) = setup("3").await;
    let release = create_release(
        &base,
        &token,
        &owner,
        &repo,
        "v2.0.0-draft",
        "Draft Release",
    )
    .await;
    let id = release["id"].as_i64().unwrap();

    let client = reqwest::Client::new();
    let resp = client
        .patch(format!(
            "{}/api/v1/repos/{}/{}/releases/{}",
            base, owner, repo, id
        ))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "title": "v2.0.0 Final",
            "is_draft": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "update failed: {}", resp.status());
    let updated: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(updated["title"], "v2.0.0 Final");
    assert_eq!(updated["is_draft"], false);
}

#[tokio::test]
async fn test_delete_release() {
    let (base, token, owner, repo) = setup("4").await;
    let release = create_release(&base, &token, &owner, &repo, "v9.9.9", "Delete Me").await;
    let id = release["id"].as_i64().unwrap();

    let client = reqwest::Client::new();
    let resp = client
        .delete(format!(
            "{}/api/v1/repos/{}/{}/releases/{}",
            base, owner, repo, id
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "delete failed: {}",
        resp.status()
    );

    // List should be empty
    let body: serde_json::Value = client
        .get(format!("{}/api/v1/repos/{}/{}/releases", base, owner, repo))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["data"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn test_create_release_requires_auth() {
    let (base, _token, owner, repo) = setup("5").await;
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("{}/api/v1/repos/{}/{}/releases", base, owner, repo))
        .json(&serde_json::json!({"tag_name": "v0.0.1", "title": "Unauthorized"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        401,
        "unauthenticated create_release should return 401"
    );
}

#[tokio::test]
async fn release_asset_round_trip_uses_blob_storage() {
    let (base, token, owner, repo) = setup("asset").await;
    let release = create_release(&base, &token, &owner, &repo, "v1.2.3", "Assets").await;
    let release_id = release["id"].as_i64().unwrap();
    let client = reqwest::Client::new();

    let uploaded = client
        .post(format!(
            "{base}/api/v1/repos/{owner}/{repo}/releases/{release_id}/assets"
        ))
        .bearer_auth(&token)
        .header("content-type", "text/plain")
        .header("content-disposition", "attachment; filename=notes.txt")
        .body("release asset")
        .send()
        .await
        .unwrap();
    assert_eq!(uploaded.status(), 201);
    let asset: serde_json::Value = uploaded.json().await.unwrap();
    let asset_id = asset["id"].as_i64().unwrap();

    // Upload records a SHA-256 digest of the bytes.
    let sha256 = asset["sha256"].as_str().expect("asset carries sha256");
    assert_eq!(sha256.len(), 64, "sha256 is 64 hex chars");
    assert!(sha256.bytes().all(|b| b.is_ascii_hexdigit()));
    // "release asset" → known SHA-256.
    assert_eq!(
        sha256,
        "e6abe9df7db8513616674b02b5edb26c37bf3b2f81daeec1e3c6fc8c9a802850",
    );

    let downloaded = client
        .get(format!(
            "{base}/api/v1/repos/{owner}/{repo}/releases/assets/{asset_id}/download"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(downloaded.status(), 200);
    // Download echoes the digest so clients can verify the payload.
    assert_eq!(
        downloaded
            .headers()
            .get("x-checksum-sha256")
            .and_then(|v| v.to_str().ok()),
        Some(sha256),
    );
    assert_eq!(downloaded.bytes().await.unwrap().as_ref(), b"release asset");

    let deleted = client
        .delete(format!(
            "{base}/api/v1/repos/{owner}/{repo}/releases/assets/{asset_id}"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert!(deleted.status().is_success());
}

#[tokio::test]
async fn release_asset_metadata_is_routed_and_scoped_to_its_repository() {
    let (base, token, owner, repo) = setup("assetmetadata").await;
    let release = create_release(&base, &token, &owner, &repo, "v1.2.4", "Asset metadata").await;
    let release_id = release["id"].as_i64().unwrap();
    let client = reqwest::Client::new();

    let uploaded = client
        .post(format!(
            "{base}/api/v1/repos/{owner}/{repo}/releases/{release_id}/assets"
        ))
        .bearer_auth(&token)
        .header("content-type", "text/plain")
        .header("content-disposition", "attachment; filename=metadata.txt")
        .body("release asset metadata")
        .send()
        .await
        .expect("upload the metadata fixture");
    assert_eq!(uploaded.status(), 201, "uploading the asset failed");
    let created: serde_json::Value = uploaded.json().await.unwrap();
    let asset_id = created["id"].as_i64().unwrap();

    let response = client
        .get(format!(
            "{base}/api/v1/repos/{owner}/{repo}/releases/assets/{asset_id}"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .expect("read release asset metadata through the Axum router");
    assert_eq!(response.status(), 200, "asset metadata is not routed");
    let metadata: serde_json::Value = response.json().await.unwrap();
    for field in [
        "id",
        "release_id",
        "filename",
        "size",
        "content_type",
        "download_count",
        "uploader_id",
        "sha256",
    ] {
        assert_eq!(
            metadata[field], created[field],
            "GET asset metadata changed {field}"
        );
    }

    let other_repo = format!("{repo}other");
    create_initialised_repo(&base, &token, &other_repo).await;
    let foreign = client
        .get(format!(
            "{base}/api/v1/repos/{owner}/{other_repo}/releases/assets/{asset_id}"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .expect("read the asset through a different repository");
    assert_eq!(
        foreign.status(),
        404,
        "an asset id must not escape the repository named in the route"
    );

    let missing = client
        .get(format!(
            "{base}/api/v1/repos/{owner}/{repo}/releases/assets/{}",
            asset_id + 1_000_000
        ))
        .bearer_auth(&token)
        .send()
        .await
        .expect("read missing release asset metadata");
    assert_eq!(missing.status(), 404, "a missing asset must stay a 404");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn release_asset_downloads_keep_parallel_counts_and_type_delete_races() {
    let (db, dir) = setup_test_db().await;
    let base = spawn_test_app_over_db_with(
        db.clone(),
        dir.path().join("repos"),
        StateOverrides::default(),
    )
    .await;
    let owner = "reldownloadrace".to_string();
    let token = register_user(&base, &owner, "reldownloadrace@example.com", PW).await;
    let repo = "reldownloadracerepo".to_string();
    create_initialised_repo(&base, &token, &repo).await;
    let release = create_release(
        &base,
        &token,
        &owner,
        &repo,
        "v1.0.0-download-race",
        "Concurrent downloads",
    )
    .await;
    let release_id = release["id"].as_i64().unwrap();
    let client = reqwest::Client::new();
    let uploaded = client
        .post(format!(
            "{base}/api/v1/repos/{owner}/{repo}/releases/{release_id}/assets"
        ))
        .bearer_auth(&token)
        .header("content-type", "text/plain")
        .header("content-disposition", "attachment; filename=parallel.txt")
        .body("parallel release asset")
        .send()
        .await
        .expect("upload the concurrent-download fixture");
    assert_eq!(uploaded.status(), 201);
    let asset_id = uploaded.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();
    let url = format!("{base}/api/v1/repos/{owner}/{repo}/releases/assets/{asset_id}/download");

    let (first, second) = tokio::join!(
        client.get(&url).bearer_auth(&token).send(),
        client.get(&url).bearer_auth(&token).send(),
    );
    let first = first.expect("first concurrent download");
    let second = second.expect("second concurrent download");
    assert_eq!(first.status(), 200);
    assert_eq!(second.status(), 200);
    assert_eq!(
        first.bytes().await.unwrap().as_ref(),
        b"parallel release asset"
    );
    assert_eq!(
        second.bytes().await.unwrap().as_ref(),
        b"parallel release asset"
    );

    let asset = rg_db::ops::release_ops::find_asset_by_id(&db, asset_id)
        .await
        .expect("read the asset after concurrent downloads")
        .expect("the downloaded asset still exists");
    assert_eq!(
        asset.download_count, 2,
        "both downloads must be represented in the persisted counter"
    );

    // As with attestation signing, run the competing DELETE inside the actual
    // counter UPDATE, after both repository scoping and the service read. This
    // proves the download path reports absence instead of RecordNotUpdated.
    db.execute_raw(Statement::from_string(
        db.get_database_backend(),
        format!(
            "CREATE TRIGGER delete_release_asset_before_download_increment \
             BEFORE UPDATE OF download_count ON release_assets WHEN OLD.id = {asset_id} \
             BEGIN DELETE FROM release_assets WHERE id = OLD.id; END"
        ),
    ))
    .await
    .expect("install the competing release asset delete");
    let raced = client
        .get(&url)
        .bearer_auth(&token)
        .send()
        .await
        .expect("race asset download against deletion");
    assert_eq!(
        raced.status(),
        404,
        "a DELETE after the scoped read must stay a typed missing asset"
    );
    assert!(
        rg_db::ops::release_ops::find_asset_by_id(&db, asset_id)
            .await
            .expect("look for the release asset after the download race")
            .is_none(),
        "the losing download must not recreate the deleted asset"
    );
}

#[tokio::test]
async fn release_asset_upload_crosses_axum_default_and_gates_before_reading() {
    let (base, token, owner, repo) = setup("assetboundary").await;
    let release = create_release(&base, &token, &owner, &repo, "v2.0.0", "Asset boundary").await;
    let release_id = release["id"].as_i64().unwrap();
    let path = format!("/api/v1/repos/{owner}/{repo}/releases/{release_id}/assets");
    let client = reqwest::Client::new();
    let payload = vec![b'x'; 2 * 1024 * 1024 + 1];

    let uploaded = client
        .post(format!("{base}{path}"))
        .bearer_auth(&token)
        .header("content-type", "application/octet-stream")
        .header("content-disposition", "attachment; filename=large.bin")
        .body(payload.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(
        uploaded.status(),
        201,
        "the declared release ceiling must replace Axum's hidden 2 MiB default"
    );
    let asset: serde_json::Value = uploaded.json().await.unwrap();
    let downloaded = client
        .get(format!(
            "{base}/api/v1/repos/{owner}/{repo}/releases/assets/{}/download",
            asset["id"].as_i64().unwrap()
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(downloaded.status(), 200);
    assert_eq!(downloaded.bytes().await.unwrap().as_ref(), payload);

    let over_the_ceiling =
        headers_only_asset_upload_response(&base, &path, Some(&token), 512 * 1024 * 1024 + 1).await;
    assert!(
        over_the_ceiling.starts_with("HTTP/1.1 413"),
        "an impossible Content-Length must be rejected before upload staging: {over_the_ceiling}"
    );
    // The refusal is written by the transport ceiling, above every handler —
    // and it still owes the client the API's own envelope. Without it the
    // upload dialog has nothing to show but `HTTP 413` (card_f71fddfcb23e).
    assert!(
        over_the_ceiling.contains("content-type: application/json"),
        "the refusal must stay inside the API's response contract: {over_the_ceiling}"
    );
    let refusal_body: serde_json::Value = serde_json::from_str(
        over_the_ceiling
            .split_once("\r\n\r\n")
            .expect("headers and body")
            .1,
    )
    .expect("the API envelope is JSON");
    assert_eq!(refusal_body["error"]["code"], "PAYLOAD_TOO_LARGE");
    assert!(
        refusal_body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("512 MiB"),
        "the message has to name the ceiling the upload must fit under, got: {refusal_body}"
    );
    assert_eq!(
        headers_only_asset_upload_status(&base, &path, None, 1).await,
        401,
        "RepoWrite must reject an unauthenticated request without waiting for its body"
    );
    let missing_release_path = format!(
        "/api/v1/repos/{owner}/{repo}/releases/{}/assets",
        release_id + 1_000_000
    );
    assert_eq!(
        headers_only_asset_upload_status(&base, &missing_release_path, Some(&token), 1).await,
        404,
        "release scope must be checked without waiting for the upload body"
    );
}

/// The same release sent by several clients at once is published once, and its
/// tag and archive are there afterwards (card_ae9e3de4fe5b).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_of_several_simultaneous_publications_wins_and_keeps_its_tag() {
    let (base, token, owner, repo) = setup("simultaneous").await;
    let client = reqwest::Client::new();
    let repository = format!("{base}/api/v1/repos/{owner}/{repo}");

    let answers = futures::future::join_all((0..8).map(|_| {
        client
            .post(format!("{repository}/releases"))
            .bearer_auth(&token)
            .json(&serde_json::json!({ "tag_name": "v1.0.0", "title": "First" }))
            .send()
    }))
    .await;
    let mut statuses: Vec<u16> = answers
        .into_iter()
        .map(|answer| answer.unwrap().status().as_u16())
        .collect();
    statuses.sort_unstable();
    assert_eq!(statuses, [201, 409, 409, 409, 409, 409, 409, 409]);

    let archive = client
        .get(format!("{repository}/archive/v1.0.0.zip"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(archive.status(), 200, "the published release has no tag");
}

/// card_4d406b01b722: a release names a tag that exists in git.
///
/// * a new `tag_name` is created as a tag at `target_commitish` (a branch);
/// * a tag that already exists is the release's tag, untouched;
/// * a draft creates its tag when it is published, not before;
/// * a target that names no commit is refused, and no row or tag is left;
/// * tag protection refuses the release exactly as it refuses a push.
#[tokio::test]
async fn a_release_creates_the_tag_it_names() {
    let (base, _db, repo_root) = crate::common::spawn_test_app_with_db_and_repo_root().await;
    let token = register_user(&base, "reltag", "reltag@example.com", PW).await;
    create_initialised_repo(&base, &token, "tagged").await;
    let bare = repo_root.join("reltag/tagged.git");
    let client = reqwest::Client::new();
    let releases = format!("{base}/api/v1/repos/reltag/tagged/releases");
    let tag_of = |tag: &str| {
        let output = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(
                &[
                    "rev-parse",
                    "--verify",
                    "-q",
                    &format!("refs/tags/{tag}^{{commit}}"),
                ],
                Some(&bare),
            )
            .unwrap();
        output
            .success()
            .then(|| output.stdout_str().trim().to_string())
    };
    let main = {
        let output = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(&["rev-parse", "refs/heads/main"], Some(&bare))
            .unwrap();
        output.stdout_str().trim().to_string()
    };
    let create = |body: serde_json::Value| {
        let client = client.clone();
        let releases = releases.clone();
        let token = token.clone();
        async move {
            let response = client
                .post(releases)
                .bearer_auth(token)
                .json(&body)
                .send()
                .await
                .unwrap();
            let status = response.status().as_u16();
            let body: serde_json::Value = response.json().await.unwrap_or_default();
            (status, body)
        }
    };

    let (status, body) = create(
        serde_json::json!({"tag_name": "first", "title": "First", "target_commitish": "main"}),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(
        tag_of("first"),
        Some(main.clone()),
        "the release created no tag"
    );

    // No target at all: the repository's own default branch.
    let (status, body) =
        create(serde_json::json!({"tag_name": "defaulted", "title": "Defaulted"})).await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(tag_of("defaulted"), Some(main.clone()));

    let (status, body) = create(
        serde_json::json!({"tag_name": "nowhere", "title": "Nowhere", "target_commitish": "no-such-branch"}),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(tag_of("nowhere"), None);

    // An existing tag is reused, whatever the target says.
    let (status, body) = create(
        serde_json::json!({"tag_name": "first-again", "title": "x", "target_commitish": "first"}),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let (status, body) = create(
        serde_json::json!({"tag_name": "first", "title": "dup", "target_commitish": "main"}),
    )
    .await;
    assert_eq!(status, 409, "a second release of one tag: {body}");

    // A draft creates its tag on publication.
    let (status, draft) =
        create(serde_json::json!({"tag_name": "later", "title": "Later", "is_draft": true})).await;
    assert_eq!(status, 201, "{draft}");
    assert_eq!(tag_of("later"), None, "a draft created its tag up front");
    let published = client
        .patch(format!("{releases}/{}", draft["id"]))
        .bearer_auth(&token)
        .json(&serde_json::json!({"is_draft": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(published.status(), 200);
    assert_eq!(tag_of("later"), Some(main.clone()));

    // Tag protection holds the release to what it holds a push to.
    let protected = client
        .post(format!("{base}/api/v1/repos/reltag/tagged/tags/protection"))
        .bearer_auth(&token)
        .json(&serde_json::json!({"pattern": "v*"}))
        .send()
        .await
        .unwrap();
    assert_eq!(protected.status(), 201);
    let (status, body) = create(serde_json::json!({"tag_name": "v9", "title": "Guarded"})).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(tag_of("v9"), None);
    let listed: serde_json::Value = client
        .get(&releases)
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        !listed.to_string().contains("\"v9\""),
        "a refused release left its row: {listed}"
    );
}

/// What a tag serves changes without a new upload when an asset or the release
/// is removed, a draft is published, the prerelease mark moves (both decide
/// `releases/latest`) or an attestation is signed — and none of it was on
/// record: whoever deleted `app-1.0.tar.gz` before somebody uploaded a new one
/// under that name could not be found (card_215e51dcb498).
///
/// Every mutation here is made by a write collaborator, so each row has to
/// name the account that acted, not the one the repository belongs to.
#[tokio::test]
async fn release_mutations_record_who_made_them() {
    let (base, db) = crate::common::spawn_test_app_with_db().await;
    let (owner_token, owner_id) = crate::common::register_full(
        &base,
        "release-journal-owner",
        "release-journal-owner@example.com",
    )
    .await;
    rg_db::ops::user_ops::update_by_id(&db, owner_id, None, None, Some(true), None)
        .await
        .expect("promote the owner to admin")
        .expect("the owner exists");
    let (writer_token, writer_id) = crate::common::register_full(
        &base,
        "release-journal-writer",
        "release-journal-writer@example.com",
    )
    .await;
    create_initialised_repo(&base, &owner_token, "release-journal-repo").await;
    let client = reqwest::Client::new();
    let repo = format!("{base}/api/v1/repos/release-journal-owner/release-journal-repo");
    let granted = client
        .post(format!("{repo}/collaborators"))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({"username": "release-journal-writer", "permission": "write"}))
        .send()
        .await
        .unwrap();
    assert_eq!(granted.status(), 201, "{}", granted.text().await.unwrap());

    let journal = |action: &'static str| {
        let client = client.clone();
        let base = base.clone();
        let owner_token = owner_token.clone();
        async move {
            let response = client
                .get(format!("{base}/api/v1/admin/audit/logs"))
                .query(&[("action", action), ("per_page", "100")])
                .bearer_auth(&owner_token)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            response.json::<serde_json::Value>().await.unwrap()["logs"]
                .as_array()
                .expect("`logs` array")
                .clone()
        }
    };
    let detail = |entry: &serde_json::Value| -> serde_json::Value {
        serde_json::from_str(entry["details"].as_str().expect("details are recorded"))
            .expect("details are JSON")
    };
    let only_row = |rows: Vec<serde_json::Value>, action: &str| -> serde_json::Value {
        assert_eq!(rows.len(), 1, "{action}: {rows:?}");
        let entry = rows.into_iter().next().unwrap();
        assert_eq!(entry["user_id"], writer_id, "{action}: {entry}");
        assert_eq!(
            entry["username"], "release-journal-writer",
            "{action}: {entry}"
        );
        entry
    };

    let created = client
        .post(format!("{repo}/releases"))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({
            "tag_name": "v1.0.0",
            "title": "First",
            "is_draft": true,
            "is_prerelease": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201, "{}", created.text().await.unwrap());
    let release_id = created.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();

    let patch = |body: serde_json::Value| {
        let client = client.clone();
        let url = format!("{repo}/releases/{release_id}");
        let writer_token = writer_token.clone();
        async move {
            let response = client
                .patch(url)
                .bearer_auth(&writer_token)
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
        }
    };
    patch(serde_json::json!({"is_draft": false})).await;
    // Saying it again changes nothing, so it must not claim another publish.
    patch(serde_json::json!({"is_draft": false, "title": "First, renamed"})).await;
    patch(serde_json::json!({"is_prerelease": true})).await;

    let published = only_row(journal("release.publish").await, "release.publish");
    assert_eq!(published["resource_type"], "release", "{published}");
    assert_eq!(
        published["resource_name"], "release-journal-owner/release-journal-repo@v1.0.0",
        "{published}"
    );
    let prerelease = only_row(
        journal("release.prerelease.set").await,
        "release.prerelease.set",
    );
    assert_eq!(detail(&prerelease)["prerelease"], true, "{prerelease}");
    assert!(journal("release.unpublish").await.is_empty());

    let upload = |filename: &'static str, body: &'static str| {
        let client = client.clone();
        let url = format!("{repo}/releases/{release_id}/assets");
        let owner_token = owner_token.clone();
        async move {
            let response = client
                .post(url)
                .bearer_auth(&owner_token)
                .header("content-type", "application/octet-stream")
                .header(
                    "content-disposition",
                    format!("attachment; filename={filename}"),
                )
                .body(body)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 201, "{}", response.text().await.unwrap());
            response.json::<serde_json::Value>().await.unwrap()
        }
    };
    let replaced = upload("app-1.0.tar.gz", "original bytes").await;
    let kept = upload("app-1.0.zip", "kept bytes").await;

    let deleted = client
        .delete(format!(
            "{repo}/releases/assets/{}",
            replaced["id"].as_i64().unwrap()
        ))
        .bearer_auth(&writer_token)
        .send()
        .await
        .unwrap();
    assert!(deleted.status().is_success(), "{}", deleted.status());
    let asset_delete = only_row(
        journal("release.asset.delete").await,
        "release.asset.delete",
    );
    assert_eq!(
        asset_delete["resource_type"], "release_asset",
        "{asset_delete}"
    );
    assert_eq!(
        asset_delete["resource_name"],
        "release-journal-owner/release-journal-repo@v1.0.0/app-1.0.tar.gz",
        "{asset_delete}"
    );
    assert_eq!(
        detail(&asset_delete)["sha256"],
        replaced["sha256"],
        "the row names the bytes that stopped being served: {asset_delete}"
    );

    let signed = client
        .post(format!(
            "{repo}/releases/assets/{}/attestation",
            kept["id"].as_i64().unwrap()
        ))
        .bearer_auth(&writer_token)
        .send()
        .await
        .unwrap();
    assert_eq!(signed.status(), 201, "{}", signed.text().await.unwrap());
    let attest = only_row(
        journal("release.asset.attest").await,
        "release.asset.attest",
    );
    assert_eq!(detail(&attest)["filename"], "app-1.0.zip", "{attest}");
    assert_eq!(detail(&attest)["sha256"], kept["sha256"], "{attest}");

    let removed = client
        .delete(format!("{repo}/releases/{release_id}"))
        .bearer_auth(&writer_token)
        .send()
        .await
        .unwrap();
    assert!(removed.status().is_success(), "{}", removed.status());
    let release_delete = only_row(journal("release.delete").await, "release.delete");
    assert_eq!(
        detail(&release_delete)["assets"],
        serde_json::json!([{ "filename": "app-1.0.zip", "sha256": kept["sha256"] }]),
        "the row lists what the tag stopped serving: {release_delete}"
    );
}
