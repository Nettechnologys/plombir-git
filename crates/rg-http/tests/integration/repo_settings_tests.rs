//! card_3625a7b89abb: a repository's settings can be edited after it is
//! created — description, visibility, default branch and name — through
//! `PATCH /repos/{owner}/{name}`.
//!
//! * The default branch is what `git clone` checks out, not only what the UI
//!   reads.
//! * Making a repository private closes anonymous reads on the next request.
//! * A rename keeps everything the repository holds: its issues, its release
//!   assets (blob storage keyed by `<owner>/<name>`), its Git history.

use std::path::Path;

use crate::common::{register_full, spawn_test_app_with_db_and_repo_root};

async fn api(
    method: reqwest::Method,
    url: String,
    token: Option<&str>,
    body: Option<serde_json::Value>,
) -> (u16, serde_json::Value) {
    let mut request = reqwest::Client::new().request(method, url);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    let text = response.text().await.unwrap();
    (
        status,
        serde_json::from_str(&text).unwrap_or(serde_json::json!(text)),
    )
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let output = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .unwrap()
        .run_with_env(
            args,
            Some(cwd),
            &[
                ("GIT_AUTHOR_NAME", "settings"),
                ("GIT_AUTHOR_EMAIL", "settings@example.com"),
                ("GIT_COMMITTER_NAME", "settings"),
                ("GIT_COMMITTER_EMAIL", "settings@example.com"),
            ],
        )
        .unwrap();
    assert!(
        output.success(),
        "git {args:?}: {}{}",
        output.stdout_str(),
        output.stderr_str()
    );
    output.stdout_str().trim().to_string()
}

async fn pat_for(base: &str, session: &str) -> String {
    let (status, body) = api(
        reqwest::Method::POST,
        format!("{base}/api/v1/users/tokens"),
        Some(session),
        Some(serde_json::json!({ "name": "git", "scopes": "repo" })),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    body["token"].as_str().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn repository_settings_are_editable_and_take_effect_where_they_are_read() {
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (owner, _) = register_full(&base, "rs_owner", "rs_owner@example.com").await;
    let (writer, _) = register_full(&base, "rs_writer", "rs_writer@example.com").await;
    let pat = pat_for(&base, &owner).await;
    let (status, body) = api(
        reqwest::Method::POST,
        format!("{base}/api/v1/repos"),
        Some(&owner),
        Some(serde_json::json!({
            "name": "proj", "auto_init": true, "readme": "default", "description": "first"
        })),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let repo_api = |name: &str| format!("{base}/api/v1/repos/rs_owner/{name}");
    let (status, body) = api(
        reqwest::Method::POST,
        format!("{}/collaborators", repo_api("proj")),
        Some(&owner),
        Some(serde_json::json!({ "username": "rs_writer", "permission": "write" })),
    )
    .await;
    assert!(status == 200 || status == 201, "{status} {body}");

    // A branch to make the default, pushed over HTTP.
    let root = tempfile::tempdir().unwrap();
    let address = base.trim_start_matches("http://").to_string();
    let root_path = root.path().to_path_buf();
    let pat_for_git = pat.clone();
    tokio::task::spawn_blocking(move || {
        let url = format!("http://rs_owner:{pat_for_git}@{address}/git/rs_owner/proj");
        git(&root_path, &["clone", "-q", &url, "work"]);
        let work = root_path.join("work");
        git(&work, &["checkout", "-q", "-b", "dev"]);
        std::fs::write(work.join("dev.txt"), "dev\n").unwrap();
        git(&work, &["add", "dev.txt"]);
        git(&work, &["commit", "-q", "-m", "dev"]);
        git(&work, &["push", "-q", "origin", "dev"]);
    })
    .await
    .unwrap();

    // What each caller may do is told to the client that draws the page.
    for (token, expected) in [
        (Some(owner.as_str()), serde_json::json!("admin")),
        (Some(writer.as_str()), serde_json::json!("write")),
        (None, serde_json::Value::Null),
    ] {
        let (status, body) = api(reqwest::Method::GET, repo_api("proj"), token, None).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["viewer_permission"], expected, "{body}");
    }

    // Only an administrator edits settings.
    let (status, body) = api(
        reqwest::Method::PATCH,
        repo_api("proj"),
        Some(&writer),
        Some(serde_json::json!({ "description": "mine now" })),
    )
    .await;
    assert_eq!(status, 403, "{body}");

    // Description: set, then cleared.
    let (status, body) = api(
        reqwest::Method::PATCH,
        repo_api("proj"),
        Some(&owner),
        Some(serde_json::json!({ "description": "second" })),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["description"], "second");
    let (status, body) = api(
        reqwest::Method::PATCH,
        repo_api("proj"),
        Some(&owner),
        Some(serde_json::json!({ "description": null })),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(body["description"].is_null(), "{body}");

    // Default branch: an unknown one is refused; an existing one moves HEAD.
    let (status, body) = api(
        reqwest::Method::PATCH,
        repo_api("proj"),
        Some(&owner),
        Some(serde_json::json!({ "default_branch": "no-such-branch" })),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    let (status, body) = api(
        reqwest::Method::PATCH,
        repo_api("proj"),
        Some(&owner),
        Some(serde_json::json!({ "default_branch": "dev" })),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["default_branch"], "dev");
    let bare = repo_root.join("rs_owner/proj.git");
    assert_eq!(git(&bare, &["symbolic-ref", "HEAD"]), "refs/heads/dev");
    let root_path = root.path().to_path_buf();
    let address = base.trim_start_matches("http://").to_string();
    let pat_for_git = pat.clone();
    let checked_out = tokio::task::spawn_blocking(move || {
        let url = format!("http://rs_owner:{pat_for_git}@{address}/git/rs_owner/proj");
        git(&root_path, &["clone", "-q", &url, "fresh"]);
        git(
            &root_path.join("fresh"),
            &["rev-parse", "--abbrev-ref", "HEAD"],
        )
    })
    .await
    .unwrap();
    assert_eq!(
        checked_out, "dev",
        "a clone checks out the new default branch"
    );

    // Visibility: anonymous readers are shut out on the very next request.
    let (status, _) = api(reqwest::Method::GET, repo_api("proj"), None, None).await;
    assert_eq!(status, 200);
    let (status, body) = api(
        reqwest::Method::PATCH,
        repo_api("proj"),
        Some(&owner),
        Some(serde_json::json!({ "is_private": true })),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let (status, _) = api(reqwest::Method::GET, repo_api("proj"), None, None).await;
    assert!(
        status == 404 || status == 401,
        "a private repository answered {status}"
    );

    // Rename: the issue, the release asset and the history all come along.
    let (status, issue) = api(
        reqwest::Method::POST,
        format!("{}/issues", repo_api("proj")),
        Some(&owner),
        Some(serde_json::json!({ "title": "stays with the repository" })),
    )
    .await;
    assert_eq!(status, 201, "{issue}");
    let (status, release) = api(
        reqwest::Method::POST,
        format!("{}/releases", repo_api("proj")),
        Some(&owner),
        Some(serde_json::json!({ "tag_name": "keep-1", "title": "Keep" })),
    )
    .await;
    assert_eq!(status, 201, "{release}");
    let uploaded = reqwest::Client::new()
        .post(format!(
            "{}/releases/{}/assets",
            repo_api("proj"),
            release["id"]
        ))
        .bearer_auth(&owner)
        .header("content-type", "text/plain")
        .header("content-disposition", "attachment; filename=notes.txt")
        .body("release asset")
        .send()
        .await
        .unwrap();
    assert_eq!(uploaded.status(), 201);
    let asset: serde_json::Value = uploaded.json().await.unwrap();

    let (status, body) = api(
        reqwest::Method::PATCH,
        repo_api("proj"),
        Some(&owner),
        Some(serde_json::json!({ "name": "bad name!" })),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    let (status, renamed) = api(
        reqwest::Method::PATCH,
        repo_api("proj"),
        Some(&owner),
        Some(serde_json::json!({ "name": "renamed" })),
    )
    .await;
    assert_eq!(status, 200, "{renamed}");
    assert_eq!(renamed["name"], "renamed");

    // The old name leads to the renamed repository (card_e83bf21a5e5b;
    // `repo_redirect_tests` pins the redirect itself).
    let (status, followed) = api(reqwest::Method::GET, repo_api("proj"), Some(&owner), None).await;
    assert_eq!(status, 200, "{followed}");
    assert_eq!(followed["name"], "renamed");
    let (status, body) = api(
        reqwest::Method::GET,
        format!("{}/issues/{}", repo_api("renamed"), issue["number"]),
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["title"], "stays with the repository");
    let downloaded = reqwest::Client::new()
        .get(format!(
            "{}/releases/assets/{}/download",
            repo_api("renamed"),
            asset["id"]
        ))
        .bearer_auth(&owner)
        .send()
        .await
        .unwrap();
    assert_eq!(downloaded.status(), 200);
    assert_eq!(downloaded.text().await.unwrap(), "release asset");
    assert!(!repo_root.join("rs_owner/proj.git").exists());
    assert_eq!(
        git(
            &repo_root.join("rs_owner/renamed.git"),
            &["symbolic-ref", "HEAD"]
        ),
        "refs/heads/dev"
    );

    // A name that is taken in the namespace is refused, and nothing moves.
    let (status, body) = api(
        reqwest::Method::POST,
        format!("{base}/api/v1/repos"),
        Some(&owner),
        Some(serde_json::json!({ "name": "taken" })),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let (status, body) = api(
        reqwest::Method::PATCH,
        repo_api("renamed"),
        Some(&owner),
        Some(serde_json::json!({ "name": "taken" })),
    )
    .await;
    assert_eq!(status, 409, "{body}");
    assert!(repo_root.join("rs_owner/renamed.git").exists());
}

/// W12AA3-N3: what one request asks for is changed together or not at all. The
/// description, the visibility and the branch used to be saved when the rename
/// beside them was refused, and the branch when the rest was.
#[tokio::test]
async fn a_refused_change_of_settings_changes_none_of_them() {
    use crate::common::fault::{fail_db_writes, spawn_test_app_for_fault_sweep, DbWrite};
    use rg_db::entities::{audit_log, repository};
    use sea_orm::EntityTrait as _;

    let app = spawn_test_app_for_fault_sweep().await;
    let (token, _) = register_full(&app.base, "together", "together@example.com").await;
    let mut kept = Vec::new();
    for (name, new_name) in [("called", Some("renamed")), ("unnamed", None)] {
        let id = crate::common::create_initialised_repo(&app.base, &token, name).await;
        let address = format!("{}/api/v1/repos/together/{name}", app.base);
        let bare = app.repo_root.join(format!("together/{name}.git"));
        git(&bare, &["branch", "dev", "HEAD"]);
        let state = || async {
            let row = repository::Entity::find_by_id(id)
                .one(&app.db)
                .await
                .unwrap()
                .unwrap();
            let bare = app.repo_root.join(format!("together/{}.git", row.name));
            let head = git(&bare, &["symbolic-ref", "--short", "HEAD"]);
            (
                row.name,
                row.description,
                row.is_private,
                row.default_branch,
                head,
            )
        };
        let mut change = serde_json::json!({
            "description": "changed", "is_private": true, "default_branch": "dev",
        });
        if let Some(new_name) = new_name {
            change["name"] = new_name.into();
        }
        let before = state().await;
        assert_ne!(before.3, "dev");

        let refused = fail_db_writes(&app.db, "audit_log", DbWrite::Insert).await;
        let (status, body) = api(
            reqwest::Method::PATCH,
            address.clone(),
            Some(&token),
            Some(change.clone()),
        )
        .await;
        refused.clear().await;
        if status != 500 || state().await != before {
            kept.push(format!("{name}: {status}, {:?}", state().await));
            continue;
        }

        let (status, body_now) =
            api(reqwest::Method::PATCH, address, Some(&token), Some(change)).await;
        assert_eq!(status, 200, "{body_now} after {body}");
        assert_eq!(
            state().await,
            (
                new_name.unwrap_or(name).to_string(),
                Some("changed".to_string()),
                true,
                "dev".to_string(),
                "dev".to_string()
            )
        );
        assert_eq!(body_now["description"], "changed", "{body_now}");
        assert_eq!(body_now["default_branch"], "dev", "{body_now}");
    }
    assert!(
        kept.is_empty(),
        "a refused change was made in part: {kept:?}"
    );
    let lines: Vec<_> = audit_log::Entity::find()
        .all(&app.db)
        .await
        .unwrap()
        .into_iter()
        .filter(|line| ["repo.visibility_change", "repo.rename"].contains(&line.action.as_str()))
        .map(|line| (line.action, line.resource_name.unwrap()))
        .collect();
    let line = |action: &str, name: &str| (action.to_string(), name.to_string());
    assert_eq!(
        lines,
        [
            line("repo.visibility_change", "together/called"),
            line("repo.rename", "together/renamed"),
            line("repo.visibility_change", "together/unnamed"),
        ]
    );
}

/// The default branch is a name in the repository's directory and another in its
/// row, so the directory has to stay where it is until both are written: whoever
/// moves, deletes or imports into a repository is not joined by a change of it.
#[tokio::test]
async fn the_default_branch_is_not_changed_while_the_repository_is_moved() {
    use rg_core::operation_lock::{take, Subject};

    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (token, _) = register_full(&base, "stays", "stays@example.com").await;
    let id = crate::common::create_initialised_repo(&base, &token, "work").await;
    let bare = repo_root.join("stays/work.git");
    git(&bare, &["branch", "dev", "HEAD"]);
    let change = async |body: serde_json::Value| {
        let address = format!("{base}/api/v1/repos/stays/work");
        api(reqwest::Method::PATCH, address, Some(&token), Some(body)).await
    };
    let to_dev = serde_json::json!({ "default_branch": "dev" });

    let moving = take(&repo_root, Subject::Repository(id)).await.unwrap();
    let (status, body) = change(to_dev.clone()).await;
    assert_eq!(status, 409, "{body}");
    assert_ne!(git(&bare, &["symbolic-ref", "--short", "HEAD"]), "dev");
    let (status, body) = change(serde_json::json!({ "description": "text" })).await;
    assert_eq!(status, 200, "only the row is asked for that: {body}");
    drop(moving);

    let (status, body) = change(to_dev).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["default_branch"], "dev");
    assert_eq!(git(&bare, &["symbolic-ref", "--short", "HEAD"]), "dev");
}

/// The same from the other side: a change of the default branch that has begun
/// keeps a rename and a deletion out until it is done.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repository_whose_default_branch_changes_is_not_moved() {
    let (base, db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (token, _) = register_full(&base, "changing", "changing@example.com").await;
    let id = crate::common::create_initialised_repo(&base, &token, "work").await;
    let bare = repo_root.join("changing/work.git");
    git(&bare, &["branch", "dev", "HEAD"]);
    let address = format!("{base}/api/v1/repos/changing/work");
    let request = |method: reqwest::Method, body: Option<serde_json::Value>| {
        let (address, token) = (address.clone(), token.clone());
        async move { api(method, address, Some(&token), body).await }
    };

    // Another process that changes the default branch: the request waits for it.
    let path = repo_root.join("changing/.work.git.default-branch.lock");
    let other = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .unwrap();
    other.lock().unwrap();
    let path = path.canonicalize().unwrap();
    let opened = || {
        std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter(|file| {
                let file = file.as_ref().unwrap().path();
                std::fs::read_link(file).is_ok_and(|file| file == path)
            })
            .count()
    };
    let changing = tokio::spawn(request(
        reqwest::Method::PATCH,
        Some(serde_json::json!({ "default_branch": "dev" })),
    ));
    let started = std::time::Instant::now();
    while opened() < 2 {
        assert!(started.elapsed().as_secs() < 30, "the change has not begun");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let rename = serde_json::json!({ "name": "renamed" });
    let (status, body) = request(reqwest::Method::PATCH, Some(rename)).await;
    assert_eq!(status, 409, "a rename: {body}");
    let (status, body) = request(reqwest::Method::DELETE, None).await;
    assert_eq!(status, 409, "a deletion: {body}");

    drop(other);
    let (status, body) = changing.await.unwrap();
    assert_eq!(status, 200, "{body}");
    assert_eq!(git(&bare, &["symbolic-ref", "--short", "HEAD"]), "dev");
    let row = rg_db::ops::repo_ops::find_by_id(&db, id).await.unwrap();
    assert_eq!(row.unwrap().default_branch, "dev");
}
