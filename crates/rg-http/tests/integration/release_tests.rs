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

/// card_6192557f2471: `on: release` triggers exactly once on publication
/// (direct publish and draft -> published), ignores drafts, repeated edits,
/// and imported releases, enforces tag protection even on existing tags, and
/// emits two separate events (`push` + `release`) when publishing creates a new
/// tag.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn release_publication_triggers_ci_once_and_honours_draft_prerelease_tag_protection_and_two_events(
) {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    let (db, _db_dir) = setup_test_db().await;
    let repo_dir = tempfile::tempdir().unwrap();
    let ci_engine: std::sync::Arc<dyn rg_core::ci::CiTrigger> =
        std::sync::Arc::new(rg_ci::CiEngine::new());
    let mut state = crate::common::build_test_app_state(db.clone(), repo_dir.path().to_path_buf());
    state.ci_engine = ci_engine;
    state.external_runners = true;
    let tracker = state.delivery_tracker.clone();

    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    crate::common::wait_for_listener(&addr.to_string()).await;

    let (jwt, user_id) = crate::common::register_full(&base, "relci", "relci@example.com").await;
    let repo_id = crate::common::create_repo(&base, &jwt, "rel-ci-repo").await;
    let repo_url = format!("{base}/api/v1/repos/relci/rel-ci-repo");
    let client = reqwest::Client::new();

    // Workflow 1: listens to `push` on tags AND `release` (`types: [published]`).
    let wf_publish = "on:\n  push:\n    tags: ['v*']\n  release:\n    types: [published]\njobs:\n  pub:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo published\n";
    // Workflow 2: listens only to `release` (`types: [released]`) — must skip pre-releases.
    let wf_released = "on:\n  release:\n    types: [released]\njobs:\n  stable:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo stable\n";
    for (path, content) in [
        (".github/workflows/publish.yml", wf_publish),
        (".github/workflows/stable.yml", wf_released),
    ] {
        let resp = client
            .post(format!("{repo_url}/contents/{path}"))
            .bearer_auth(&jwt)
            .json(&serde_json::json!({
                "content": content,
                "message": format!("add {path}"),
                "branch": "main",
            }))
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success(), "{}", resp.text().await.unwrap());
    }
    crate::pull_request_ci_tests::drain_delivery_tracker(&tracker, "seed workflows").await;

    let pipelines_by_trigger = |trigger: &'static str| {
        let db = db.clone();
        async move {
            rg_db::entities::pipeline::Entity::find()
                .filter(rg_db::entities::pipeline::Column::RepoId.eq(repo_id))
                .filter(rg_db::entities::pipeline::Column::TriggerType.eq(trigger))
                .all(&db)
                .await
                .unwrap()
        }
    };

    // 1. Direct publish with a brand-new tag v1.0.0 -> TWO separate events (`push` on tag + `release`).
    let push_before = pipelines_by_trigger("push").await.len();
    let r1 = client
        .post(format!("{repo_url}/releases"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "tag_name": "v1.0.0",
            "title": "v1.0.0",
            "is_draft": false,
            "is_prerelease": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), 201, "{}", r1.text().await.unwrap());
    crate::pull_request_ci_tests::drain_delivery_tracker(&tracker, "direct release v1.0.0").await;
    assert_eq!(
        pipelines_by_trigger("push").await.len(),
        push_before + 1,
        "creating a tag during release publication must emit a separate push event"
    );
    let rel_pipelines = pipelines_by_trigger("release").await;
    assert_eq!(
        rel_pipelines.len(),
        1,
        "direct publish must trigger exactly one release pipeline"
    );
    assert_eq!(rel_pipelines[0].ref_name, "refs/tags/v1.0.0");

    // 2. Saving a draft emits ZERO release pipelines.
    let draft_resp = client
        .post(format!("{repo_url}/releases"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "tag_name": "v2.0.0",
            "title": "Draft v2",
            "is_draft": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        draft_resp.status(),
        201,
        "{}",
        draft_resp.text().await.unwrap()
    );
    let draft_id = draft_resp.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();
    crate::pull_request_ci_tests::drain_delivery_tracker(&tracker, "draft release v2.0.0").await;
    assert_eq!(
        pipelines_by_trigger("release").await.len(),
        1,
        "saving a draft must not trigger release CI"
    );

    // 3. Transition draft -> published triggers exactly ONE release pipeline.
    let pub_resp = client
        .patch(format!("{repo_url}/releases/{draft_id}"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({ "is_draft": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(pub_resp.status(), 200, "{}", pub_resp.text().await.unwrap());
    crate::pull_request_ci_tests::drain_delivery_tracker(&tracker, "publish draft v2.0.0").await;
    assert_eq!(pipelines_by_trigger("release").await.len(), 2);

    // 4. Repeated save / edit of an already-published release triggers ZERO extra pipelines.
    let edit_resp = client
        .patch(format!("{repo_url}/releases/{draft_id}"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({ "is_draft": false, "title": "Edited v2" }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        edit_resp.status(),
        200,
        "{}",
        edit_resp.text().await.unwrap()
    );
    crate::pull_request_ci_tests::drain_delivery_tracker(&tracker, "edit published v2.0.0").await;
    assert_eq!(
        pipelines_by_trigger("release").await.len(),
        2,
        "repeated save of an already-published release must not re-trigger CI"
    );

    // 5. Pre-release triggers `types: [published]` (publish/pub) and skips `types: [released]` (stable/stable).
    let pre_resp = client
        .post(format!("{repo_url}/releases"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "tag_name": "v3.0.0-rc1",
            "title": "RC1",
            "is_draft": false,
            "is_prerelease": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(pre_resp.status(), 201, "{}", pre_resp.text().await.unwrap());
    crate::pull_request_ci_tests::drain_delivery_tracker(&tracker, "prerelease v3.0.0-rc1").await;
    let rel_pipelines = pipelines_by_trigger("release").await;
    assert_eq!(rel_pipelines.len(), 3);
    let pre_pipeline = rel_pipelines
        .iter()
        .find(|p| p.ref_name == "refs/tags/v3.0.0-rc1")
        .expect("prerelease pipeline");
    let pre_jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&db, pre_pipeline.id)
        .await
        .unwrap();
    let job_names: Vec<&str> = pre_jobs.iter().map(|j| j.name.as_str()).collect();
    assert!(
        job_names.contains(&"publish/pub"),
        "prerelease must run types: [published]: {job_names:?}"
    );
    assert!(
        !job_names.contains(&"stable/stable"),
        "prerelease must NOT run types: [released]: {job_names:?}"
    );

    // 6. Import path (`rg_core::release::service::create_release`) triggers ZERO release pipelines.
    let bare = repo_dir.path().join("relci/rel-ci-repo.git");
    rg_core::release::service::create_release(
        &db,
        repo_id,
        user_id,
        "v0.1.0-imported",
        "Imported",
        None,
        "main",
        false,
        false,
        &bare,
    )
    .await
    .unwrap();
    crate::pull_request_ci_tests::drain_delivery_tracker(&tracker, "imported release").await;
    assert_eq!(
        pipelines_by_trigger("release").await.len(),
        3,
        "importing a release must not trigger release CI"
    );

    // 7. Existing protected tag: create tag v9.0.0 first, then protect `v9*` with
    //    empty allow-list -> publishing a release on the EXISTING tag v9.0.0 is
    //    refused (409) and triggers ZERO CI.
    let tag_out = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .unwrap()
        .run(&["tag", "v9.0.0", "refs/heads/main"], Some(&bare))
        .unwrap();
    assert!(tag_out.success(), "{}", tag_out.stderr_str());
    let prot = client
        .post(format!("{repo_url}/tags/protection"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({ "pattern": "v9*" }))
        .send()
        .await
        .unwrap();
    assert_eq!(prot.status(), 201, "{}", prot.text().await.unwrap());
    let blocked = client
        .post(format!("{repo_url}/releases"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "tag_name": "v9.0.0",
            "title": "Guarded existing tag",
            "is_draft": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        blocked.status(),
        409,
        "publishing a release on an existing protected tag must be refused: {}",
        blocked.text().await.unwrap()
    );
    crate::pull_request_ci_tests::drain_delivery_tracker(&tracker, "blocked protected release")
        .await;
    assert_eq!(pipelines_by_trigger("release").await.len(), 3);

    server.abort();
}

/// card_6192557f2471: `on: release` runs on both the embedded runner and an
/// external runner, receiving the peeled tag commit SHA (`GITHUB_SHA`),
/// `refs/tags/<tag>` (`GITHUB_REF`), `release` (`GITHUB_EVENT_NAME`), and
/// repository CI secrets.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn release_workflow_runs_on_both_embedded_and_external_runners_with_peeled_tag_commit_and_secrets(
) {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    let (db, _db_dir) = setup_test_db().await;
    let repo_dir = tempfile::tempdir().unwrap();
    let mut state = crate::common::build_test_app_state(db.clone(), repo_dir.path().to_path_buf());
    state.ci_engine = std::sync::Arc::new(rg_ci::CiEngine::new());
    state.allow_host_runner = true;
    state.external_runners = false;
    let tracker = state.delivery_tracker.clone();

    let app = rg_http::create_router_for_test(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    crate::common::wait_for_listener(&addr.to_string()).await;

    let (jwt, user_id) = crate::common::register_full(&base, "relrun", "relrun@example.com").await;
    // Promote user so they can register an external runner in part B.
    rg_db::ops::user_ops::update_by_id(&db, user_id, None, None, Some(true), None)
        .await
        .unwrap();
    let repo_id = crate::common::create_repo(&base, &jwt, "rel-run-repo").await;
    let repo_url = format!("{base}/api/v1/repos/relrun/rel-run-repo");
    let client = reqwest::Client::new();

    // Add a repository secret.
    let sec = client
        .put(format!("{repo_url}/actions/secrets/RELEASE_TOKEN"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "value": "s3cr3t-release-val",
        }))
        .send()
        .await
        .unwrap();
    assert!(sec.status().is_success(), "{}", sec.text().await.unwrap());

    // Commit workflow on main.
    let wf = r#"
on:
  release:
    types: [published]
jobs:
  ship:
    runs-on: ubuntu-latest
    steps:
      - name: Print release env
        env:
          TOK: ${{ secrets.RELEASE_TOKEN }}
        run: |
          echo "SHA=$GITHUB_SHA"
          echo "REF=$GITHUB_REF"
          echo "EVENT=$GITHUB_EVENT_NAME"
          echo "TOK_LEN=${#TOK}"
"#;
    let commit = client
        .post(format!("{repo_url}/contents/.github/workflows/release.yml"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "content": wf,
            "message": "add release workflow",
            "branch": "main",
        }))
        .send()
        .await
        .unwrap();
    assert!(
        commit.status().is_success(),
        "{}",
        commit.text().await.unwrap()
    );
    let commit_sha = commit.json::<serde_json::Value>().await.unwrap()["commit_sha"]
        .as_str()
        .unwrap()
        .to_string();
    crate::pull_request_ci_tests::drain_delivery_tracker(&tracker, "seed commit").await;

    // Create an ANNOTATED tag v1.2.3 so tag object SHA != commit SHA!
    let bare = repo_dir.path().join("relrun/rel-run-repo.git");
    let tag_out = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .unwrap()
        .run(
            &[
                "-c",
                "user.name=Rel",
                "-c",
                "user.email=rel@example.com",
                "tag",
                "-a",
                "v1.2.3",
                "-m",
                "Annotated release tag",
                &commit_sha,
            ],
            Some(&bare),
        )
        .unwrap();
    assert!(tag_out.success(), "{}", tag_out.stderr_str());
    let tag_obj_sha = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .unwrap()
        .run(&["rev-parse", "refs/tags/v1.2.3"], Some(&bare))
        .unwrap()
        .stdout_str()
        .trim()
        .to_string();
    assert_ne!(tag_obj_sha, commit_sha, "must be an annotated tag object");

    // Part A: Embedded runner executes the release workflow on annotated tag v1.2.3.
    let rel1 = client
        .post(format!("{repo_url}/releases"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "tag_name": "v1.2.3",
            "title": "Release 1.2.3",
            "is_draft": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(rel1.status(), 201, "{}", rel1.text().await.unwrap());
    crate::pull_request_ci_tests::drain_delivery_tracker(&tracker, "embedded release CI").await;

    // Wait for the embedded pipeline to settle.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let embedded_pipeline = loop {
        let rows = rg_db::entities::pipeline::Entity::find()
            .filter(rg_db::entities::pipeline::Column::RepoId.eq(repo_id))
            .filter(rg_db::entities::pipeline::Column::TriggerType.eq("release"))
            .all(&db)
            .await
            .unwrap();
        if let Some(p) = rows.into_iter().find(|p| p.status == "success") {
            break p;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "embedded release pipeline did not finish"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(embedded_pipeline.commit_sha, commit_sha);
    assert_eq!(embedded_pipeline.ref_name, "refs/tags/v1.2.3");
    let jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&db, embedded_pipeline.id)
        .await
        .unwrap();
    assert_eq!(jobs.len(), 1);
    let log = jobs[0].log.as_deref().unwrap_or("");
    assert!(log.contains(&format!("SHA={commit_sha}")), "{log}");
    assert!(log.contains("REF=refs/tags/v1.2.3"), "{log}");
    assert!(log.contains("EVENT=release"), "{log}");
    assert!(log.contains("TOK_LEN=18"), "{log}");
    assert!(!log.contains("s3cr3t-release-val"), "secret leaked: {log}");
    server.abort();

    // Part B: External runner polls and receives the exact same release job context.
    let mut ext_state =
        crate::common::build_test_app_state(db.clone(), repo_dir.path().to_path_buf());
    ext_state.ci_engine = std::sync::Arc::new(rg_ci::CiEngine::new());
    ext_state.allow_host_runner = false;
    ext_state.external_runners = true;
    let ext_tracker = ext_state.delivery_tracker.clone();
    let ext_app = rg_http::create_router_for_test(ext_state);
    let ext_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ext_addr = ext_listener.local_addr().unwrap();
    let ext_base = format!("http://{ext_addr}");
    let ext_server = tokio::spawn(async move {
        axum::serve(ext_listener, ext_app).await.unwrap();
    });
    crate::common::wait_for_listener(&ext_addr.to_string()).await;

    let reg = client
        .post(format!("{ext_base}/api/v1/runners/register"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "repository": "relrun/rel-run-repo",
            "name": "ext-release-runner",
            "labels": ["ubuntu-latest"],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(reg.status(), 201, "{}", reg.text().await.unwrap());
    let reg_json: serde_json::Value = reg.json().await.unwrap();
    let runner_id = reg_json["id"].as_i64().unwrap();
    let runner_token = reg_json["token"].as_str().unwrap().to_string();

    let rel2 = client
        .post(format!(
            "{ext_base}/api/v1/repos/relrun/rel-run-repo/releases"
        ))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "tag_name": "v1.2.4",
            "title": "Release 1.2.4",
            "is_draft": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(rel2.status(), 201, "{}", rel2.text().await.unwrap());
    crate::pull_request_ci_tests::drain_delivery_tracker(&ext_tracker, "external release CI").await;

    let poll = client
        .get(format!(
            "{ext_base}/api/v1/runners/{runner_id}/jobs/poll?timeout=5"
        ))
        .bearer_auth(&runner_token)
        .header(
            rg_core::ci::RUNNER_PROTOCOL_HEADER,
            rg_core::ci::BUILT_IN_CONDITIONS_PROTOCOL.to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(poll.status(), 200, "{}", poll.text().await.unwrap());
    let polled: serde_json::Value = poll.json().await.unwrap();
    let vars = polled["variables"].as_object().expect("variables map");
    assert_eq!(vars["CI_SHA"].as_str(), Some(commit_sha.as_str()));
    assert_eq!(vars["CI_REF"].as_str(), Some("refs/tags/v1.2.4"));
    assert_eq!(vars["CI_REF_NAME"].as_str(), Some("v1.2.4"));
    assert_eq!(vars["CI_EVENT"].as_str(), Some("release"));
    assert_eq!(
        vars["RELEASE_TOKEN"].as_str(),
        Some("s3cr3t-release-val"),
        "external runner must receive the same repository secrets"
    );

    ext_server.abort();
}

/// M1 + H2:
/// - Multiple `on: release` workflows with different `types:` (`[created]` vs
///   bare `on: release`) each receive their own matched `github.event.action`
///   (`"created"` vs `"published"`), while a non-matching `[prereleased]`
///   workflow is not triggered.
/// - Retrying that release pipeline selects the same two workflows with the
///   same per-workflow `action` values and still skips `[prereleased]`.
/// - A collaborator with `RepoWrite` who is NOT on a protected tag's allowlist
///   can still edit text on an already-published release without tag rights,
///   but cannot publish a draft on that protected tag.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn release_per_workflow_action_retry_and_published_edit_without_tag_permission() {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    let (db, _db_dir) = setup_test_db().await;
    let repo_dir = tempfile::tempdir().unwrap();
    let ci_engine: std::sync::Arc<dyn rg_core::ci::CiTrigger> =
        std::sync::Arc::new(rg_ci::CiEngine::new());
    let mut state = crate::common::build_test_app_state(db.clone(), repo_dir.path().to_path_buf());
    state.ci_engine = ci_engine;
    state.external_runners = true;
    let tracker = state.delivery_tracker.clone();

    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    crate::common::wait_for_listener(&addr.to_string()).await;

    let (owner_jwt, owner_id) =
        crate::common::register_full(&base, "relact", "relact@example.com").await;
    let (collab_jwt, _) =
        crate::common::register_full(&base, "relcollab", "relcollab@example.com").await;
    let repo_id = crate::common::create_repo(&base, &owner_jwt, "rel-act-repo").await;
    let repo_url = format!("{base}/api/v1/repos/relact/rel-act-repo");
    let client = reqwest::Client::new();

    // Grant collaborator write access to the repo.
    let add_collab = client
        .post(format!("{repo_url}/collaborators"))
        .bearer_auth(&owner_jwt)
        .json(&serde_json::json!({ "username": "relcollab", "permission": "write" }))
        .send()
        .await
        .unwrap();
    assert!(
        add_collab.status().is_success(),
        "{}",
        add_collab.text().await.unwrap()
    );

    let wf_created = "on:\n  release:\n    types: [created]\njobs:\n  on_created:\n    if: github.event.action == 'created'\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo created\n";
    let wf_bare = "on: release\njobs:\n  on_bare:\n    if: github.event.action == 'published'\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo bare\n";
    let wf_pre = "on:\n  release:\n    types: [prereleased]\njobs:\n  on_pre:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo pre\n";
    for (path, content) in [
        (".github/workflows/created.yml", wf_created),
        (".github/workflows/bare.yml", wf_bare),
        (".github/workflows/pre.yml", wf_pre),
    ] {
        let resp = client
            .post(format!("{repo_url}/contents/{path}"))
            .bearer_auth(&owner_jwt)
            .json(&serde_json::json!({
                "content": content,
                "message": format!("add {path}"),
                "branch": "main",
            }))
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success(), "{}", resp.text().await.unwrap());
    }
    crate::pull_request_ci_tests::drain_delivery_tracker(&tracker, "seed release workflows").await;

    // Protect `v*` tags for owner only.
    let protect = client
        .post(format!("{repo_url}/tags/protection"))
        .bearer_auth(&owner_jwt)
        .json(&serde_json::json!({
            "pattern": "v*",
            "allowed_user_ids": [owner_id],
        }))
        .send()
        .await
        .unwrap();
    assert!(
        protect.status().is_success(),
        "{}",
        protect.text().await.unwrap()
    );

    // 1. Owner publishes a non-prerelease release v2.0.0.
    let created_rel = client
        .post(format!("{repo_url}/releases"))
        .bearer_auth(&owner_jwt)
        .json(&serde_json::json!({
            "tag_name": "v2.0.0",
            "title": "Release 2.0.0",
            "is_draft": false,
            "is_prerelease": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        created_rel.status(),
        201,
        "{}",
        created_rel.text().await.unwrap()
    );
    let release_id = created_rel.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();
    crate::pull_request_ci_tests::drain_delivery_tracker(&tracker, "publish v2.0.0").await;

    let mut rel_pipes = rg_db::entities::pipeline::Entity::find()
        .filter(rg_db::entities::pipeline::Column::RepoId.eq(repo_id))
        .filter(rg_db::entities::pipeline::Column::TriggerType.eq("release"))
        .all(&db)
        .await
        .unwrap();
    rel_pipes.sort_by_key(|p| p.id);
    assert_eq!(rel_pipes.len(), 1);
    let orig_pipe_id = rel_pipes[0].id;

    let assert_release_jobs = |jobs: &[rg_db::entities::pipeline_job::Model], label: &str| {
        let by_name: std::collections::HashMap<&str, &rg_db::entities::pipeline_job::Model> =
            jobs.iter().map(|j| (j.name.as_str(), j)).collect();
        assert!(
            !by_name.keys().any(|name| name.contains("on_pre")),
            "{label}: prereleased workflow must not trigger: {:?}",
            by_name.keys().collect::<Vec<_>>()
        );
        let created_job = by_name
            .iter()
            .find(|(name, _)| name.contains("on_created"))
            .map(|(_, job)| *job)
            .expect("on_created job present");
        assert_eq!(
            created_job.status, "pending",
            "{label}: on_created must not be skipped (its action is 'created')"
        );
        let created_ctx: serde_json::Value =
            serde_json::from_str(created_job.job_context.as_deref().unwrap()).unwrap();
        assert_eq!(created_ctx["event"]["action"].as_str(), Some("created"));

        let bare_job = by_name
            .iter()
            .find(|(name, _)| name.contains("on_bare"))
            .map(|(_, job)| *job)
            .expect("on_bare job present");
        assert_eq!(
            bare_job.status, "pending",
            "{label}: on_bare must not be skipped (its action is 'published')"
        );
        let bare_ctx: serde_json::Value =
            serde_json::from_str(bare_job.job_context.as_deref().unwrap()).unwrap();
        assert_eq!(bare_ctx["event"]["action"].as_str(), Some("published"));
    };

    let orig_jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&db, orig_pipe_id)
        .await
        .unwrap();
    assert_release_jobs(&orig_jobs, "initial publish");

    // 2. Retry the release pipeline: must rerun the same two workflows with the
    // same per-workflow `action` values and still skip `on_pre`.
    let retry = client
        .post(format!("{repo_url}/pipelines/{orig_pipe_id}/retry"))
        .bearer_auth(&owner_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(retry.status(), 201, "{}", retry.text().await.unwrap());
    let retried_id = retry.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();
    let retried_jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&db, retried_id)
        .await
        .unwrap();
    assert_release_jobs(&retried_jobs, "retried release");

    // 3. H2: Collaborator WITHOUT protected-tag permission can still edit the
    // title/body of the already-published release (no `ensure_release_tag` call).
    let edit_ok = client
        .patch(format!("{repo_url}/releases/{release_id}"))
        .bearer_auth(&collab_jwt)
        .json(&serde_json::json!({
            "title": "Release 2.0.0 (updated notes)",
            "is_draft": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        edit_ok.status(),
        200,
        "editing an already-published release must not require tag permission: {}",
        edit_ok.text().await.unwrap()
    );

    // 4. Collaborator still cannot publish a draft on protected tag `v2.1.0`.
    let draft_rel = client
        .post(format!("{repo_url}/releases"))
        .bearer_auth(&owner_jwt)
        .json(&serde_json::json!({
            "tag_name": "v2.1.0",
            "title": "Draft 2.1.0",
            "is_draft": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        draft_rel.status(),
        201,
        "{}",
        draft_rel.text().await.unwrap()
    );
    let draft_id = draft_rel.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();

    let publish_denied = client
        .patch(format!("{repo_url}/releases/{draft_id}"))
        .bearer_auth(&collab_jwt)
        .json(&serde_json::json!({ "is_draft": false }))
        .send()
        .await
        .unwrap();
    assert!(
        publish_denied.status() == 403 || publish_denied.status() == 409,
        "publishing draft on protected tag without tag permission must be refused, got {}",
        publish_denied.status()
    );

    server.abort();
}
