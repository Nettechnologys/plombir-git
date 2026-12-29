//! The source contract check compares every published handler signature with
//! its `#[utoipa::path]` declaration. This test owns the other boundary: the
//! declarations added by that check must survive macro expansion and reach the
//! document the production router serves.

use std::collections::BTreeSet;

use serde_json::Value;

use crate::common::{register_user, spawn_test_app_with_routes};

fn operation<'a>(doc: &'a Value, method: &str, path: &str) -> &'a Value {
    doc.get("paths")
        .and_then(|paths| paths.get(path))
        .and_then(|item| item.get(method))
        .unwrap_or_else(|| panic!("published OpenAPI has no {method} {path}"))
}

fn query_parameter_names(operation: &Value) -> BTreeSet<&str> {
    operation
        .get("parameters")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|parameter| parameter.get("in").and_then(Value::as_str) == Some("query"))
        .filter_map(|parameter| parameter.get("name").and_then(Value::as_str))
        .collect()
}

#[tokio::test]
async fn handler_inputs_reach_the_published_openapi_document() {
    let (base, _) = spawn_test_app_with_routes().await;
    let jwt = register_user(&base, "specinput", "specinput@example.com", "Qz7$wRtm").await;
    let doc: Value = reqwest::Client::new()
        .get(format!("{base}/api-docs/openapi.json"))
        .bearer_auth(jwt)
        .send()
        .await
        .expect("fetch the published OpenAPI document")
        .json()
        .await
        .expect("published OpenAPI is JSON");

    let multipart_uploads = [
        "/repos/{owner}/{name}/issues/{number}/assets",
        "/repos/{owner}/{name}/pulls/{number}/assets",
        "/repos/{owner}/{name}/issues/comments/{comment_id}/assets",
        "/repos/{owner}/{name}/pulls/comments/{comment_id}/assets",
    ];
    for path in multipart_uploads {
        let operation = operation(&doc, "post", path);
        assert!(
            operation
                .pointer("/requestBody/content/multipart~1form-data")
                .is_some(),
            "POST {path} consumes Multipart but the published operation has no \
             multipart/form-data request body: {operation}"
        );
        assert_eq!(
            query_parameter_names(operation),
            BTreeSet::from(["name"]),
            "POST {path} consumes Query<UploadQuery>"
        );
    }

    let release_upload = operation(
        &doc,
        "post",
        "/repos/{owner}/{name}/releases/{release_id}/assets",
    );
    assert!(
        release_upload
            .pointer("/requestBody/content/application~1octet-stream")
            .is_some(),
        "release asset upload consumes raw Body but the published operation has no \
         application/octet-stream request body: {release_upload}"
    );

    for (method, path, expected) in [
        ("get", "/admin/users", &["page", "per_page", "q"][..]),
        ("get", "/admin/orgs", &["page", "per_page"][..]),
        (
            "get",
            "/notifications",
            &["page", "per_page", "unread_only"][..],
        ),
        ("get", "/search", &["page", "per_page", "q", "type"][..]),
        (
            "get",
            "/repos/{owner}/{name}/pipelines",
            &["page", "per_page"][..],
        ),
        (
            "get",
            "/repos/{owner}/{name}/issues",
            // `label` and `labels` are the two spellings of the same filter, and
            // both have to stay published: `labels` is the legacy comma-split
            // string, `label` the repeated key that is the only way to name a
            // label whose own name contains a comma (card_84d081b18275).
            &[
                "label",
                "labels",
                "milestone_id",
                "page",
                "per_page",
                "state",
            ][..],
        ),
        ("get", "/repos/{owner}/{name}/milestones", &["state"][..]),
        // The one thing that tells two builds of a gem apart when their written
        // versions are the same, so a client has to be told of it.
        (
            "delete",
            "/repos/{owner}/{name}/packages/{pkg_type}/{pkg_name}/{version}",
            &["version_id"][..],
        ),
        // `session`, `pat` and `ssh_key` are the spellings of the credential half
        // of a signed URL — a session generation, an `access_tokens.id`, or the
        // SSH key behind `git-lfs-authenticate` — and exactly one of them is ever
        // present on a minted URL (card_e4e177acd095, card_d8d274ed134d).
        // `deploy_key` replaces `actor` + credential for a deploy key. All are
        // published, because a client redeeming a URL sends whichever it was
        // handed.
        (
            "put",
            "/repos/{owner}/{name}/lfs/objects/{oid}",
            &[
                "actor",
                "deploy_key",
                "expires",
                "pat",
                "session",
                "signature",
                "ssh_key",
            ][..],
        ),
        (
            "get",
            "/repos/{owner}/{name}/lfs/objects/{oid}",
            &[
                "actor",
                "deploy_key",
                "expires",
                "pat",
                "session",
                "signature",
                "ssh_key",
            ][..],
        ),
        (
            "post",
            "/repos/{owner}/{name}/packages/{pkg_type}/publish",
            &[
                "description",
                "homepage",
                "name",
                "repository_url",
                "semver",
                "version",
            ][..],
        ),
        (
            "post",
            "/repos/{owner}/{name}/packages/npm/publish",
            &[
                "description",
                "homepage",
                "name",
                "repository_url",
                "semver",
                "version",
            ][..],
        ),
        (
            "get",
            "/repos/{owner}/{name}/pulls",
            &[
                "label",
                "labels",
                "milestone_id",
                "page",
                "per_page",
                "state",
            ][..],
        ),
        (
            "get",
            "/repos/{owner}/{name}/releases",
            &["page", "per_page"][..],
        ),
        (
            "delete",
            "/repos/{owner}/{name}/contents/{*path}",
            &["branch", "message", "sha"][..],
        ),
        (
            "delete",
            "/repos/{owner}/{name}/collaborators/{id}",
            &["revoke_left_access"][..],
        ),
        (
            "delete",
            "/orgs/{name}/members/{user_id}",
            &["revoke_left_access"][..],
        ),
        (
            "patch",
            "/repos/{owner}/{name}/collaborators/{id}",
            &["revoke_left_access"][..],
        ),
        (
            "post",
            "/repos/{owner}/{name}/transfer",
            &["revoke_left_access"][..],
        ),
        (
            "get",
            "/repos/{owner}/{name}/transfer/left-access",
            &["new_owner"][..],
        ),
        (
            "get",
            "/repos/{owner}/{name}/collaborators/{id}/left-access",
            &["permission"][..],
        ),
        (
            "patch",
            "/orgs/{name}/members/{user_id}",
            &["revoke_left_access"][..],
        ),
        (
            "get",
            "/orgs/{name}/members/{user_id}/left-access",
            &["role"][..],
        ),
        (
            "delete",
            "/orgs/{name}/membership",
            &["revoke_left_access"][..],
        ),
        (
            "delete",
            "/orgs/{name}/teams/{team_id}",
            &["revoke_left_access"][..],
        ),
        (
            "delete",
            "/orgs/{name}/teams/{team_id}/members/{user_id}",
            &["revoke_left_access"][..],
        ),
        ("get", "/repos/{owner}/{name}/blob/{*path}", &["ref"][..]),
        ("get", "/repos/{owner}/{name}/tree", &["path", "ref"][..]),
        (
            "get",
            "/repos/{owner}/{name}/stargazers",
            &["page", "per_page"][..],
        ),
        (
            "get",
            "/repos/{owner}/{name}/forks",
            &["page", "per_page"][..],
        ),
        (
            "get",
            "/repos/{owner}/{name}/issues/{number}/time",
            &["page", "per_page"][..],
        ),
    ] {
        assert_eq!(
            query_parameter_names(operation(&doc, method, path)),
            expected.iter().copied().collect(),
            "{} {path} publishes the wrong query surface",
            method.to_uppercase()
        );
    }

    let mark_read = operation(&doc, "post", "/notifications/{id}/read");
    assert!(
        mark_read.get("requestBody").is_none(),
        "mark_read takes no body, but the published operation still advertises one: {mark_read}"
    );
}

/// A ceiling the router enforces has to be a ceiling the document names.
///
/// Every route below is mounted through a `Wrap` that layers a request-body
/// limit, so a body above it is refused with `413` before or inside the
/// handler. Silence in the published operation is not neutral: a client
/// generated from this document has no `413` branch and no idea what the
/// ceiling is, so it learns both by losing an upload. Five of these operations
/// declared `200`/`201` and nothing else while their handlers had answered
/// `413` since card_a1ced7ea4693 (card_dc66c3f6151d).
#[tokio::test]
async fn every_body_limited_upload_publishes_its_refusal() {
    let (base, _) = spawn_test_app_with_routes().await;
    let jwt = register_user(&base, "specceiling", "specceiling@example.com", "Qz7$wRtm").await;
    let doc: Value = reqwest::Client::new()
        .get(format!("{base}/api-docs/openapi.json"))
        .bearer_auth(jwt)
        .send()
        .await
        .expect("fetch the published OpenAPI document")
        .json()
        .await
        .expect("published OpenAPI is JSON");

    for (method, path) in [
        ("post", "/repos/{owner}/{name}/issues/{number}/assets"),
        (
            "post",
            "/repos/{owner}/{name}/issues/comments/{comment_id}/assets",
        ),
        ("post", "/repos/{owner}/{name}/pulls/{number}/assets"),
        (
            "post",
            "/repos/{owner}/{name}/pulls/comments/{comment_id}/assets",
        ),
        ("put", "/repos/{owner}/{name}/lfs/objects/{oid}"),
        ("post", "/repos/{owner}/{name}/webhooks/external/ci"),
        ("post", "/repos/{owner}/{name}/contents/{*path}"),
        ("post", "/repos/{owner}/{name}/releases/{release_id}/assets"),
        ("post", "/repos/{owner}/{name}/packages/pypi/legacy/"),
        ("post", "/runners/{id}/jobs/{job_id}/log"),
        ("put", "/runners/{id}/jobs/{job_id}/cache"),
        ("put", "/runners/{id}/jobs/{job_id}/artifacts/staging"),
        ("post", "/runners/{id}/jobs/{job_id}/artifacts"),
    ] {
        let operation = operation(&doc, method, path);
        assert!(
            operation.pointer("/responses/413").is_some(),
            "{} {path} is mounted under a request-body ceiling and answers 413 when it trips, \
             but the published operation never says so: {operation}",
            method.to_uppercase()
        );
    }
}
