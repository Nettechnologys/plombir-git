//! Regression coverage for repository-scoped PR and review authorization.

use crate::common::{build_test_app_state, register_full, setup_test_db, spawn_test_app_with_db};
use chrono::Utc;
use sea_orm::Set;

async fn create_private_repo(base: &str, token: &str, name: &str) -> i64 {
    create_repo_with_visibility(base, token, name, true).await
}

async fn create_repo_with_visibility(base: &str, token: &str, name: &str, is_private: bool) -> i64 {
    let response = reqwest::Client::new()
        .post(format!("{base}/api/v1/repos"))
        .bearer_auth(token)
        .json(&serde_json::json!({"name": name, "is_private": is_private}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    response.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap()
}

#[tokio::test]
async fn draft_pr_cannot_be_merged_and_can_be_marked_ready() {
    let (base, db) = spawn_test_app_with_db().await;
    let (owner_token, owner_id) =
        register_full(&base, "draft-owner", "draft-owner@example.com").await;
    let repo_id = create_private_repo(&base, &owner_token, "draft-prs").await;
    insert_pr(&db, repo_id, owner_id, 1).await;
    let client = reqwest::Client::new();
    let pr_url = format!("{base}/api/v1/repos/draft-owner/draft-prs/pulls/1");

    let draft = client
        .patch(&pr_url)
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({"draft": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(draft.status(), 200);
    assert!(draft.json::<serde_json::Value>().await.unwrap()["is_draft"]
        .as_bool()
        .unwrap());

    let merge = client
        .post(format!("{pr_url}/merge"))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({"strategy": "merge"}))
        .send()
        .await
        .unwrap();
    assert_eq!(merge.status(), 409);

    let ready = client
        .patch(&pr_url)
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({"draft": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(ready.status(), 200);
    assert!(
        !ready.json::<serde_json::Value>().await.unwrap()["is_draft"]
            .as_bool()
            .unwrap()
    );

    let timeline = client
        .get(format!("{pr_url}/timeline"))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(timeline.status(), 200);
    let kinds = timeline
        .json::<Vec<serde_json::Value>>()
        .await
        .unwrap()
        .into_iter()
        .filter_map(|event| event["kind"].as_str().map(str::to_string))
        .collect::<Vec<_>>();
    assert!(kinds.contains(&"pull_request_converted_to_draft".to_string()));
    assert!(kinds.contains(&"pull_request_marked_ready".to_string()));
}

#[tokio::test]
async fn reviewer_requests_and_thread_resolution_enforce_permissions() {
    let (base, db) = spawn_test_app_with_db().await;
    let (owner_token, owner_id) =
        register_full(&base, "flow-owner", "flow-owner@example.com").await;
    let (reviewer_token, reviewer_id) =
        register_full(&base, "flow-reviewer", "flow-reviewer@example.com").await;
    let (outsider_token, _) =
        register_full(&base, "flow-outsider", "flow-outsider@example.com").await;
    let repo_id = create_repo_with_visibility(&base, &owner_token, "review-workflow", false).await;
    let pr = insert_pr(&db, repo_id, owner_id, 1).await;
    let client = reqwest::Client::new();
    let reviewers_url = format!("{base}/api/v1/repos/flow-owner/review-workflow/pulls/1/reviewers");

    let requested = client
        .post(&reviewers_url)
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({"username": "flow-reviewer"}))
        .send()
        .await
        .unwrap();
    assert_eq!(requested.status(), 201);

    let duplicate = client
        .post(&reviewers_url)
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({"username": "flow-reviewer"}))
        .send()
        .await
        .unwrap();
    assert_eq!(duplicate.status(), 409);

    let forbidden_remove = client
        .delete(format!("{reviewers_url}/flow-reviewer"))
        .bearer_auth(&outsider_token)
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden_remove.status(), 403);

    let review = rg_db::ops::pr_review_ops::create(
        &db,
        rg_db::entities::pr_review::ActiveModel {
            id: sea_orm::NotSet,
            pr_id: Set(pr.id),
            repo_id: Set(repo_id),
            reviewer_id: Set(reviewer_id),
            action: Set("comment".to_string()),
            body: Set(None),
            commit_id: Set(None),
            created_at: Set(Utc::now()),
            dismissed_at: Set(None),
            dismissed_by: Set(None),
            original_author: sea_orm::NotSet,
            original_author_id: sea_orm::NotSet,
            original_service: sea_orm::NotSet,
        },
    )
    .await
    .unwrap();
    let comment = rg_db::ops::review_comment_ops::create(
        &db,
        rg_db::entities::review_comment::ActiveModel {
            id: sea_orm::NotSet,
            review_id: Set(review.id),
            pr_id: Set(pr.id),
            author_id: Set(reviewer_id),
            path: Set("src/lib.rs".to_string()),
            position: Set(None),
            line: Set(Some(7)),
            start_line: Set(None),
            side: Set(Some("RIGHT".to_string())),
            start_side: Set(None),
            body: Set("Please adjust this line".to_string()),
            suggestion: Set(None),
            suggestion_applied_at: Set(None),
            suggestion_applied_by_id: Set(None),
            suggestion_commit_sha: Set(None),
            commit_id: Set(None),
            commit_named: Set(false),
            reply_to_id: Set(None),
            resolved_at: Set(None),
            resolved_by_id: Set(None),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
        },
    )
    .await
    .unwrap();
    let resolution_url = format!(
        "{base}/api/v1/repos/flow-owner/review-workflow/pulls/1/comments/{}/resolution",
        comment.id
    );

    let forbidden_resolution = client
        .patch(&resolution_url)
        .bearer_auth(&outsider_token)
        .json(&serde_json::json!({"resolved": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden_resolution.status(), 403);

    let resolved = client
        .patch(&resolution_url)
        .bearer_auth(&reviewer_token)
        .json(&serde_json::json!({"resolved": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(resolved.status(), 200);
    assert!(resolved.json::<serde_json::Value>().await.unwrap()["resolved_at"].is_string());

    let reopened = client
        .patch(&resolution_url)
        .bearer_auth(&reviewer_token)
        .json(&serde_json::json!({"resolved": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(reopened.status(), 200);
    assert!(reopened.json::<serde_json::Value>().await.unwrap()["resolved_at"].is_null());

    let removed = client
        .delete(format!("{reviewers_url}/flow-reviewer"))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(removed.status(), 204);

    let timeline = client
        .get(format!(
            "{base}/api/v1/repos/flow-owner/review-workflow/pulls/1/timeline"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(timeline.status(), 200);
    let kinds = timeline
        .json::<Vec<serde_json::Value>>()
        .await
        .unwrap()
        .into_iter()
        .filter_map(|event| event["kind"].as_str().map(str::to_string))
        .collect::<Vec<_>>();
    for expected in [
        "reviewer_requested",
        "reviewer_removed",
        "thread_resolved",
        "thread_reopened",
    ] {
        assert!(kinds.contains(&expected.to_string()), "missing {expected}");
    }
}

/// A fork PR is addressed through its target repository, but applying a batch
/// of suggestions writes to its head repository. The source writer must keep
/// this widening even without write access to the target.
#[tokio::test]
async fn batch_suggestions_accept_the_pr_source_writer_without_target_write() {
    let (base, db) = spawn_test_app_with_db().await;
    let (target_token, target_id) =
        register_full(&base, "suggestion-target", "suggestion-target@example.com").await;
    let (source_token, _source_id) =
        register_full(&base, "suggestion-source", "suggestion-source@example.com").await;
    let target_repo_id =
        create_repo_with_visibility(&base, &target_token, "suggestion-target", false).await;
    let source_repo_id =
        create_repo_with_visibility(&base, &source_token, "suggestion-source", true).await;
    let pr = insert_pr(&db, target_repo_id, target_id, 1).await;
    let mut active: rg_db::entities::pull_request::ActiveModel = pr.into();
    active.head_repo_id = Set(Some(source_repo_id));
    rg_db::ops::pull_request_ops::update(&db, active)
        .await
        .unwrap();

    let client = reqwest::Client::new();
    let reviewers_url =
        format!("{base}/api/v1/repos/suggestion-target/suggestion-target/pulls/1/reviewers");
    let no_target_write = client
        .post(&reviewers_url)
        .bearer_auth(&source_token)
        .json(&serde_json::json!({"username": "suggestion-source"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        no_target_write.status(),
        403,
        "the source owner is not a writer of the target repository"
    );

    let batch = client
        .post(format!(
            "{base}/api/v1/repos/suggestion-target/suggestion-target/pulls/1/suggestions/apply"
        ))
        .bearer_auth(&source_token)
        .json(&serde_json::json!({"comment_ids": []}))
        .send()
        .await
        .unwrap();
    let status = batch.status();
    let body = batch.text().await.unwrap();
    assert_eq!(
        status,
        400,
        "a source writer reaches suggestion validation instead of being rejected as a target outsider: {body}"
    );
    assert!(body.contains("between 1 and 100 suggestions"), "{body}");
}

async fn insert_pr(
    db: &sea_orm::DatabaseConnection,
    repo_id: i64,
    author_id: i64,
    number: i64,
) -> rg_db::entities::pull_request::Model {
    rg_db::ops::pull_request_ops::create(
        db,
        rg_db::entities::pull_request::ActiveModel {
            id: sea_orm::NotSet,
            repo_id: Set(repo_id),
            number: Set(number),
            title: Set(format!("PR {number}")),
            body: Set(Some("private changes".to_string())),
            state: Set("open".to_string()),
            is_draft: Set(false),
            auto_merge_enabled: Set(false),
            auto_merge_strategy: Set(None),
            auto_merge_enabled_by_id: Set(None),
            auto_merge_enabled_at: Set(None),
            author_id: Set(author_id),
            reviewer_id: Set(None),
            head_branch: Set("feature".to_string()),
            base_branch: Set("main".to_string()),
            head_sha: Set(None),
            merge_strategy: Set(None),
            merge_commit_sha: Set(None),
            base_sha: Set(None),
            head_repo_id: Set(None),
            head_is_external: Set(false),
            ci_approved_sha: Set(None),
            ci_approved_by: Set(None),
            ci_approved_at: Set(None),
            milestone_id: Set(None),
            labels: Set(None),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            closed_at: Set(None),
            merged_at: Set(None),
            original_author: sea_orm::NotSet,
            original_author_id: sea_orm::NotSet,
            original_service: sea_orm::NotSet,
            closing_issues: sea_orm::NotSet,
        },
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn private_prs_require_repo_read_access_and_updates_require_ownership() {
    let (base, db) = spawn_test_app_with_db().await;
    let (owner_token, owner_id) = register_full(&base, "pr-owner", "pr-owner@example.com").await;
    let (outsider_token, outsider_id) =
        register_full(&base, "pr-outsider", "pr-outsider@example.com").await;
    assert_ne!(owner_id, outsider_id);

    let repo_id = create_private_repo(&base, &owner_token, "private-prs").await;
    insert_pr(&db, repo_id, owner_id, 1).await;
    let client = reqwest::Client::new();
    let pr_url = format!("{base}/api/v1/repos/pr-owner/private-prs/pulls/1");

    let anonymous = client.get(&pr_url).send().await.unwrap();
    assert_eq!(anonymous.status(), 404);

    let outsider = client
        .get(&pr_url)
        .bearer_auth(&outsider_token)
        .send()
        .await
        .unwrap();
    assert_eq!(outsider.status(), 404);

    let update = client
        .patch(&pr_url)
        .bearer_auth(&outsider_token)
        .json(&serde_json::json!({"title": "hijacked"}))
        .send()
        .await
        .unwrap();
    assert_eq!(update.status(), 404);

    let merge = client
        .post(format!("{pr_url}/merge"))
        .bearer_auth(&outsider_token)
        .json(&serde_json::json!({"strategy": "merge"}))
        .send()
        .await
        .unwrap();
    assert_eq!(merge.status(), 404);

    let owner_update = client
        .patch(&pr_url)
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({"title": "owner edit"}))
        .send()
        .await
        .unwrap();
    assert_eq!(owner_update.status(), 200);
}

#[tokio::test]
async fn review_id_must_belong_to_the_pr_in_the_route() {
    let (base, db) = spawn_test_app_with_db().await;
    let (owner_token, owner_id) =
        register_full(&base, "review-owner", "review-owner@example.com").await;
    let repo_one = create_private_repo(&base, &owner_token, "repo-one").await;
    let repo_two = create_private_repo(&base, &owner_token, "repo-two").await;
    let pr_one = insert_pr(&db, repo_one, owner_id, 1).await;
    insert_pr(&db, repo_two, owner_id, 1).await;

    let review = rg_db::ops::pr_review_ops::create(
        &db,
        rg_db::entities::pr_review::ActiveModel {
            id: sea_orm::NotSet,
            pr_id: Set(pr_one.id),
            repo_id: Set(repo_one),
            reviewer_id: Set(owner_id),
            action: Set("comment".to_string()),
            body: Set(Some("belongs to repo one".to_string())),
            commit_id: Set(None),
            created_at: Set(Utc::now()),
            dismissed_at: Set(None),
            dismissed_by: Set(None),
            original_author: sea_orm::NotSet,
            original_author_id: sea_orm::NotSet,
            original_service: sea_orm::NotSet,
        },
    )
    .await
    .unwrap();

    let response = reqwest::Client::new()
        .get(format!(
            "{base}/api/v1/repos/review-owner/repo-two/pulls/1/reviews/{}",
            review.id
        ))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
}

/// The same scoping, for the ids that arrive in the *body* rather than the path.
///
/// `review_id` and `reply_to_id` are instance-wide primary keys posted by the
/// client, so a pull request of one's own is all it takes to name a review or a
/// comment thread of a private repository. The service does check — but it used
/// to say so with `400 "review does not belong to this PR"` while an id that
/// does not exist answered `404`. The pair is an existence oracle over every
/// review and review comment on the instance, which is most of what an
/// id-walking caller wants to learn; the route-level lookups
/// (`review_id_must_belong_to_the_pr_in_the_route`) already answered `404` for
/// exactly that reason.
#[tokio::test]
async fn review_and_parent_ids_in_the_body_are_scoped_to_their_pull_request() {
    let (base, db) = spawn_test_app_with_db().await;
    let (owner_token, owner_id) =
        register_full(&base, "body-owner", "body-owner@example.com").await;
    let vault = create_private_repo(&base, &owner_token, "body-vault").await;
    let host = create_private_repo(&base, &owner_token, "body-host").await;
    let vault_pr = insert_pr(&db, vault, owner_id, 1).await;
    insert_pr(&db, host, owner_id, 1).await;

    let review = rg_db::ops::pr_review_ops::create(
        &db,
        rg_db::entities::pr_review::ActiveModel {
            id: sea_orm::NotSet,
            pr_id: Set(vault_pr.id),
            repo_id: Set(vault),
            reviewer_id: Set(owner_id),
            action: Set("comment".to_string()),
            body: Set(Some("belongs to the vault".to_string())),
            commit_id: Set(None),
            created_at: Set(Utc::now()),
            dismissed_at: Set(None),
            dismissed_by: Set(None),
            original_author: sea_orm::NotSet,
            original_author_id: sea_orm::NotSet,
            original_service: sea_orm::NotSet,
        },
    )
    .await
    .unwrap();
    let comment = rg_db::ops::review_comment_ops::create(
        &db,
        rg_db::entities::review_comment::ActiveModel {
            id: sea_orm::NotSet,
            review_id: Set(review.id),
            pr_id: Set(vault_pr.id),
            author_id: Set(owner_id),
            path: Set("src/lib.rs".to_string()),
            position: Set(None),
            line: Set(Some(1)),
            start_line: Set(None),
            side: Set(Some("RIGHT".to_string())),
            start_side: Set(None),
            body: Set("belongs to the vault".to_string()),
            suggestion: Set(None),
            suggestion_applied_at: Set(None),
            suggestion_applied_by_id: Set(None),
            suggestion_commit_sha: Set(None),
            commit_id: Set(None),
            commit_named: Set(false),
            reply_to_id: Set(None),
            resolved_at: Set(None),
            resolved_by_id: Set(None),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
        },
    )
    .await
    .unwrap();

    let client = reqwest::Client::new();
    let host_comments = format!("{base}/api/v1/repos/body-owner/body-host/pulls/1/comments");

    // A foreign review id, posted through a pull request the caller owns.
    let foreign_review = client
        .post(&host_comments)
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({
            "review_id": review.id,
            "path": "src/lib.rs",
            "line": 1,
            "side": "RIGHT",
            "body": "planted",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        foreign_review.status(),
        404,
        "a review id from another pull request must read as absent, not as a bad request"
    );

    // Same for a reply target.
    let foreign_parent = client
        .post(&host_comments)
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({
            "path": "src/lib.rs",
            "body": "planted",
            "reply_to_id": comment.id,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        foreign_parent.status(),
        404,
        "a parent comment from another pull request must read as absent"
    );

    // The baseline: an id that does not exist answers the same way, which is
    // the whole point — the two cases must be indistinguishable.
    let absent = client
        .post(&host_comments)
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({
            "review_id": 999_999,
            "path": "src/lib.rs",
            "line": 1,
            "side": "RIGHT",
            "body": "planted",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(absent.status(), 404, "an unknown review id must answer 404");

    // And the live control: the same call succeeds where the review belongs.
    let own = client
        .post(format!(
            "{base}/api/v1/repos/body-owner/body-vault/pulls/1/comments"
        ))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({
            "review_id": review.id,
            "path": "src/lib.rs",
            "line": 2,
            "side": "RIGHT",
            "body": "legitimate",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        own.status(),
        201,
        "the owner cannot comment on their own review — the fixture is broken, \
         so the 404s above prove nothing"
    );
}

#[tokio::test]
async fn inline_comment_can_create_its_comment_review_implicitly() {
    let (base, db) = spawn_test_app_with_db().await;
    let (owner_token, owner_id) =
        register_full(&base, "inline-owner", "inline-owner@example.com").await;
    let repo_id = create_repo_with_visibility(&base, &owner_token, "inline-comments", false).await;
    let pr = insert_pr(&db, repo_id, owner_id, 1).await;

    let response = reqwest::Client::new()
        .post(format!(
            "{base}/api/v1/repos/inline-owner/inline-comments/pulls/1/comments"
        ))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({
            "path": "src/lib.rs",
            "line": 12,
            "side": "RIGHT",
            "body": "Please cover this branch"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    let comment = response.json::<serde_json::Value>().await.unwrap();
    assert_eq!(comment["pr_id"], pr.id);
    assert_eq!(comment["path"], "src/lib.rs");
    assert_eq!(comment["line"], 12);

    let review = rg_db::ops::pr_review_ops::find_by_id(&db, comment["review_id"].as_i64().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(review.pr_id, pr.id);
    assert_eq!(review.action, "comment");
    assert_eq!(review.reviewer_id, owner_id);
}

#[tokio::test]
async fn creating_pr_requests_matching_codeowner_user() {
    let (db, app_dir) = setup_test_db().await;
    let repo_root = app_dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let app = rg_http::create_router_for_test(build_test_app_state(db.clone(), repo_root.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let base = format!("http://{addr}");
    let server = tokio::spawn(async move {
        let _app_dir = app_dir;
        axum::serve(listener, app).await.unwrap();
    });
    crate::common::wait_for_listener(&addr).await;

    let (owner_token, owner_id) =
        register_full(&base, "owners-owner", "owners-owner@example.com").await;
    let (reviewer_token, reviewer_id) =
        register_full(&base, "rust-reviewer", "rust-reviewer@example.com").await;
    let repo_id = create_repo_with_visibility(&base, &owner_token, "owned-code", false).await;
    // The code owner approves further down and that approval has to satisfy a
    // required-approval rule, which only a writer's does (card_25220b69c295):
    // on a public repository reading is open to every account.
    let collaborator = reqwest::Client::new()
        .post(format!(
            "{base}/api/v1/repos/owners-owner/owned-code/collaborators"
        ))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({ "username": "rust-reviewer", "permission": "write" }))
        .send()
        .await
        .unwrap();
    assert!(
        collaborator.status().is_success(),
        "{}",
        collaborator.text().await.unwrap()
    );

    let worktree = tempfile::tempdir().unwrap();
    let worktree_path = worktree.path();
    let bare_path = repo_root.join("owners-owner/owned-code.git");
    let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let worktree_arg = worktree_path.to_string_lossy();
    git.run(&["init", "--initial-branch=main", &worktree_arg], None)
        .unwrap()
        .ensure_success()
        .unwrap();
    git.run(&["config", "user.name", "Test Owner"], Some(worktree_path))
        .unwrap()
        .ensure_success()
        .unwrap();
    git.run(
        &["config", "user.email", "owner@example.com"],
        Some(worktree_path),
    )
    .unwrap()
    .ensure_success()
    .unwrap();
    std::fs::create_dir_all(worktree_path.join(".github")).unwrap();
    std::fs::create_dir_all(worktree_path.join("src")).unwrap();
    std::fs::write(
        worktree_path.join(".github/CODEOWNERS"),
        "src/** @rust-reviewer\n",
    )
    .unwrap();
    std::fs::write(
        worktree_path.join("src/lib.rs"),
        "pub fn value() -> i32 { 1 }\n",
    )
    .unwrap();
    git.run(&["add", "."], Some(worktree_path))
        .unwrap()
        .ensure_success()
        .unwrap();
    git.run(&["commit", "-m", "base"], Some(worktree_path))
        .unwrap()
        .ensure_success()
        .unwrap();
    let bare_arg = bare_path.to_string_lossy();
    git.run(&["remote", "add", "origin", &bare_arg], Some(worktree_path))
        .unwrap()
        .ensure_success()
        .unwrap();
    git.run(&["push", "origin", "main"], Some(worktree_path))
        .unwrap()
        .ensure_success()
        .unwrap();
    git.run(&["checkout", "-b", "feature"], Some(worktree_path))
        .unwrap()
        .ensure_success()
        .unwrap();
    std::fs::write(
        worktree_path.join("src/lib.rs"),
        "pub fn value() -> i32 { 2 }\n",
    )
    .unwrap();
    git.run(&["commit", "-am", "feature"], Some(worktree_path))
        .unwrap()
        .ensure_success()
        .unwrap();
    git.run(&["push", "origin", "feature"], Some(worktree_path))
        .unwrap()
        .ensure_success()
        .unwrap();

    let client = reqwest::Client::new();
    let pr = client
        .post(format!("{base}/api/v1/repos/owners-owner/owned-code/pulls"))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({
            "title": "Use the new value",
            "head": "feature",
            "base": "main"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(pr.status(), 201, "{}", pr.text().await.unwrap());

    let diff = client
        .get(format!(
            "{base}/api/v1/repos/owners-owner/owned-code/pulls/1/diff"
        ))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap();
    let diff_status = diff.status();
    let diff_body = diff.text().await.unwrap();
    assert_eq!(diff_status, 200, "{diff_body}");
    let diff = serde_json::from_str::<serde_json::Value>(&diff_body).unwrap();
    assert!(
        diff["files_changed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| file["path"] == "src/lib.rs"),
        "the native numstat must expose the nested changed file: {diff}"
    );

    let reviewers = client
        .get(format!(
            "{base}/api/v1/repos/owners-owner/owned-code/pulls/1/reviewers"
        ))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(reviewers.status(), 200);
    let reviewers = reviewers.json::<Vec<serde_json::Value>>().await.unwrap();
    assert_eq!(reviewers.len(), 1);
    assert_eq!(reviewers[0]["username"], "rust-reviewer");

    let protection = client
        .post(format!(
            "{base}/api/v1/repos/owners-owner/owned-code/branches/protection"
        ))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({
            "branch_name": "main",
            "require_pr": true,
            "require_approval": true,
            "required_approvals": 1
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(protection.status(), 201);

    let pull = |number: i64| format!("{base}/api/v1/repos/owners-owner/owned-code/pulls/{number}");
    let head = crate::common::head_of(&pull(1), &owner_token).await;
    let first_approval = client
        .post(format!(
            "{base}/api/v1/repos/owners-owner/owned-code/pulls/1/reviews"
        ))
        .bearer_auth(&reviewer_token)
        .json(&serde_json::json!({
            "action": "approve", "body": "First revision looks good", "commit_id": head,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(first_approval.status(), 201);

    std::fs::write(
        worktree_path.join("src/lib.rs"),
        "pub fn value() -> i32 { 3 }\n",
    )
    .unwrap();
    git.run(&["commit", "-am", "updated feature"], Some(worktree_path))
        .unwrap()
        .ensure_success()
        .unwrap();
    git.run(&["push", "origin", "feature"], Some(worktree_path))
        .unwrap()
        .ensure_success()
        .unwrap();
    let new_head = git
        .run(&["rev-parse", "HEAD"], Some(worktree_path))
        .unwrap()
        .stdout_str()
        .trim()
        .to_string();
    let updated_prs =
        rg_core::pull_request::refresh_open_heads(&db, repo_id, "feature", Some(&new_head), |_| {
            std::future::ready(Ok(rg_core::pull_request::HeadConsent::Stands))
        })
        .await
        .unwrap()
        .open_prs;
    assert_eq!(updated_prs.len(), 1);
    let pr_id = updated_prs[0].id;
    assert!(rg_core::branch_protection::service::check_merge_allowed(
        &db, &repo_root, repo_id, "main", pr_id,
    )
    .await
    .is_err());

    let enabled = client
        .put(format!(
            "{base}/api/v1/repos/owners-owner/owned-code/pulls/1/auto-merge"
        ))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({"strategy": "merge", "head_sha": new_head}))
        .send()
        .await
        .unwrap();
    assert_eq!(enabled.status(), 200);
    assert_eq!(
        enabled.json::<serde_json::Value>().await.unwrap()["status"],
        "pending"
    );

    let current_approval = client
        .post(format!(
            "{base}/api/v1/repos/owners-owner/owned-code/pulls/1/reviews"
        ))
        .bearer_auth(&reviewer_token)
        .json(&serde_json::json!({
            "action": "approve", "body": "Current revision looks good", "commit_id": new_head,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(current_approval.status(), 201);
    let merged = client
        .get(format!(
            "{base}/api/v1/repos/owners-owner/owned-code/pulls/1"
        ))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(merged["state"], "merged");
    assert_eq!(merged["auto_merge_enabled"], false);

    git.run(&["fetch", "origin", "main"], Some(worktree_path))
        .unwrap()
        .ensure_success()
        .unwrap();
    git.run(
        &["checkout", "-B", "queue-feature", "origin/main"],
        Some(worktree_path),
    )
    .unwrap()
    .ensure_success()
    .unwrap();
    std::fs::write(
        worktree_path.join("src/queued.rs"),
        "pub fn queued() -> bool {\n    let enabled = true;\n    // redundant\n    enabled\n}\n",
    )
    .unwrap();
    git.run(&["add", "."], Some(worktree_path))
        .unwrap()
        .ensure_success()
        .unwrap();
    git.run(&["commit", "-m", "queued change"], Some(worktree_path))
        .unwrap()
        .ensure_success()
        .unwrap();
    git.run(&["push", "origin", "queue-feature"], Some(worktree_path))
        .unwrap()
        .ensure_success()
        .unwrap();

    let queued_pr = client
        .post(format!("{base}/api/v1/repos/owners-owner/owned-code/pulls"))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({
            "title": "Queued change",
            "head": "queue-feature",
            "base": "main"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(queued_pr.status(), 201);
    let head = crate::common::head_of(&pull(2), &owner_token).await;

    let suggestion = client
        .post(format!(
            "{base}/api/v1/repos/owners-owner/owned-code/pulls/2/comments"
        ))
        .bearer_auth(&reviewer_token)
        .json(&serde_json::json!({
            "path": "src/queued.rs",
            "start_line": 1,
            "start_side": "RIGHT",
            "line": 2,
            "side": "RIGHT",
            "body": "Make the queued behavior explicit",
            "suggestion": "pub fn queued() -> bool {\n    let enabled = false;",
            "commit_id": head,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(suggestion.status(), 201);
    let suggestion = suggestion.json::<serde_json::Value>().await.unwrap();
    let suggestion_id = suggestion["id"].as_i64().unwrap();

    let deletion = client
        .post(format!(
            "{base}/api/v1/repos/owners-owner/owned-code/pulls/2/comments"
        ))
        .bearer_auth(&reviewer_token)
        .json(&serde_json::json!({
            "path": "src/queued.rs",
            "start_line": 3,
            "start_side": "RIGHT",
            "line": 3,
            "side": "RIGHT",
            "body": "Remove the body line",
            "suggestion": "",
            "commit_id": head,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(deletion.status(), 201);
    let deletion = deletion.json::<serde_json::Value>().await.unwrap();
    let deletion_id = deletion["id"].as_i64().unwrap();
    let head_before_batch = git
        .run(&["rev-parse", "refs/heads/queue-feature"], Some(&bare_path))
        .unwrap();
    head_before_batch.ensure_success().unwrap();
    let head_before_batch = head_before_batch.stdout_str().trim().to_string();
    let overlap = client
        .post(format!(
            "{base}/api/v1/repos/owners-owner/owned-code/pulls/2/comments"
        ))
        .bearer_auth(&reviewer_token)
        .json(&serde_json::json!({
            "path": "src/queued.rs",
            "start_line": 2,
            "start_side": "RIGHT",
            "line": 3,
            "side": "RIGHT",
            "body": "This overlaps the other suggestions",
            "suggestion": "    false",
            "commit_id": head,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(overlap.status(), 201);
    let overlap_id = overlap.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();
    let rejected_overlap = client
        .post(format!(
            "{base}/api/v1/repos/owners-owner/owned-code/pulls/2/suggestions/apply"
        ))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({"comment_ids": [suggestion_id, overlap_id]}))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected_overlap.status(), 400);
    assert!(rejected_overlap.text().await.unwrap().contains("overlap"));
    let unchanged_head = git
        .run(&["rev-parse", "refs/heads/queue-feature"], Some(&bare_path))
        .unwrap();
    unchanged_head.ensure_success().unwrap();
    assert_eq!(unchanged_head.stdout_str().trim(), head_before_batch);

    let applied = client
        .post(format!(
            "{base}/api/v1/repos/owners-owner/owned-code/pulls/2/suggestions/apply"
        ))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({"comment_ids": [suggestion_id, deletion_id]}))
        .send()
        .await
        .unwrap();
    assert_eq!(applied.status(), 200, "{}", applied.text().await.unwrap());
    let applied = applied.json::<serde_json::Value>().await.unwrap();
    assert_eq!(applied["comments"].as_array().unwrap().len(), 2);
    assert_eq!(applied["comments"][0]["id"], suggestion_id);
    assert_eq!(applied["comments"][1]["id"], deletion_id);
    assert_eq!(
        applied["comments"][0]["suggestion_commit_sha"],
        applied["commit_sha"]
    );
    // Applying a suggestion moves Git first, then schedules post-push branch
    // maintenance. Approval must target the new PR head; on a busy workspace
    // the maintenance can finish after the review, invalidating that approval.
    let applied_sha = applied["commit_sha"].as_str().unwrap().to_string();
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let current = rg_core::pull_request::get_pr(&db, "owners-owner", "owned-code", 2)
                .await
                .expect("read PR after suggestion push");
            if current.head_sha.as_deref() == Some(applied_sha.as_str()) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("post-push maintenance did not publish the suggestion commit as PR head");
    let applied_content = git
        .run(
            &["show", "refs/heads/queue-feature:src/queued.rs"],
            Some(&bare_path),
        )
        .unwrap();
    applied_content.ensure_success().unwrap();
    assert_eq!(
        applied_content.stdout_str(),
        "pub fn queued() -> bool {\n    let enabled = false;\n    enabled\n}\n"
    );
    let batch_commit_count = git
        .run(
            &[
                "rev-list",
                "--count",
                &format!("{head_before_batch}..refs/heads/queue-feature"),
            ],
            Some(&bare_path),
        )
        .unwrap();
    batch_commit_count.ensure_success().unwrap();
    assert_eq!(batch_commit_count.stdout_str().trim(), "1");

    let already_applied = client
        .post(format!(
            "{base}/api/v1/repos/owners-owner/owned-code/pulls/2/comments/{suggestion_id}/suggestion/apply"
        ))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap();
    // Already applied is a *state* problem, not a malformed request: the same
    // call would succeed against a suggestion that has not been applied yet, so
    // it answers 409 like the sibling "outdated" case rather than telling the
    // caller to fix a payload that was correct.
    assert_eq!(already_applied.status(), 409);

    let enqueue = client
        .put(format!(
            "{base}/api/v1/repos/owners-owner/owned-code/pulls/2/merge-queue"
        ))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({"strategy": "squash", "head_sha": applied_sha}))
        .send()
        .await
        .unwrap();
    assert_eq!(enqueue.status(), 200);
    assert!(
        enqueue.json::<serde_json::Value>().await.unwrap()["process"]["waiting_reason"]
            .as_str()
            .unwrap()
            .contains("approval")
    );

    let queue = client
        .get(format!(
            "{base}/api/v1/repos/owners-owner/owned-code/merge-queue"
        ))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap()
        .json::<Vec<serde_json::Value>>()
        .await
        .unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0]["position"], 1);
    assert_eq!(queue[0]["pr_number"], 2);

    let queue_approval = client
        .post(format!(
            "{base}/api/v1/repos/owners-owner/owned-code/pulls/2/reviews"
        ))
        .bearer_auth(&reviewer_token)
        .json(&serde_json::json!({
            "action": "approve", "body": "Ready from the queue", "commit_id": applied_sha,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(queue_approval.status(), 201);
    // The approval runs the queue, but the pass that merges may be one the
    // post-push maintenance above already started: it holds the entry as
    // `running` and finishes after this `201`. The merge is the contract, not
    // that it lands inside the review's response, so wait for it.
    let pr_url = format!("{base}/api/v1/repos/owners-owner/owned-code/pulls/2");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let queued_pr = loop {
        let pr = client
            .get(&pr_url)
            .bearer_auth(&owner_token)
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap();
        if pr["state"] == "merged" || std::time::Instant::now() >= deadline {
            break pr;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    let queue_pr = rg_core::pull_request::get_pr(&db, "owners-owner", "owned-code", 2)
        .await
        .unwrap();
    let queue_entry = rg_db::ops::merge_queue_ops::find_by_pr(&db, queue_pr.id)
        .await
        .unwrap();
    assert_eq!(
        queued_pr["state"], "merged",
        "queue entry: {queue_entry:?}; PR head: {:?}; approved head: {applied_sha}",
        queue_pr.head_sha
    );
    assert!(rg_db::ops::merge_queue_ops::list_by_repo(&db, repo_id)
        .await
        .unwrap()
        .is_empty());
    let timeline = client
        .get(format!(
            "{base}/api/v1/repos/owners-owner/owned-code/pulls/2/timeline"
        ))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(timeline.status(), 200);
    let timeline = timeline.json::<Vec<serde_json::Value>>().await.unwrap();
    let timeline_kinds = timeline
        .iter()
        .filter_map(|event| event["kind"].as_str())
        .collect::<Vec<_>>();
    for expected in [
        "pull_request_opened",
        "code_suggestion",
        "suggestion_applied",
        "merge_queue_enqueued",
        "review_approve",
        "merge_queue_merged",
        "pull_request_merged",
    ] {
        assert!(timeline_kinds.contains(&expected), "missing {expected}");
    }
    assert!(timeline.windows(2).all(|events| {
        events[0]["created_at"].as_str().unwrap() <= events[1]["created_at"].as_str().unwrap()
    }));
    assert_eq!(timeline[0]["actor"]["username"], "owners-owner");

    let org = rg_db::ops::org_ops::create_org(
        &db,
        "code-org",
        Some("Code Org"),
        None,
        owner_id,
        "public",
    )
    .await
    .unwrap();
    let team = rg_db::ops::org_ops::create_team(&db, org.id, "reviewers", None, "write")
        .await
        .unwrap();
    rg_db::ops::org_ops::add_org_member(&db, org.id, reviewer_id, "member")
        .await
        .unwrap();
    rg_db::ops::org_ops::add_team_member(&db, team.id, reviewer_id, "member", None)
        .await
        .unwrap();
    git.run(&["fetch", "origin", "main"], Some(worktree_path))
        .unwrap()
        .ensure_success()
        .unwrap();
    git.run(
        &["checkout", "-B", "main", "origin/main"],
        Some(worktree_path),
    )
    .unwrap()
    .ensure_success()
    .unwrap();
    std::fs::write(
        worktree_path.join(".github/CODEOWNERS"),
        "src/** @code-org/reviewers @rust-reviewer\n",
    )
    .unwrap();
    git.run(&["commit", "-am", "team codeowners"], Some(worktree_path))
        .unwrap()
        .ensure_success()
        .unwrap();
    git.run(&["push", "origin", "main"], Some(worktree_path))
        .unwrap()
        .ensure_success()
        .unwrap();

    let team_pr = insert_pr(&db, repo_id, owner_id, 3).await;
    let mut repository =
        rg_db::ops::repo_ops::find_personal_by_owner_and_name(&db, owner_id, "owned-code")
            .await
            .unwrap()
            .unwrap();
    repository.org_id = Some(org.id);
    let outcome = rg_core::review::codeowners::request_codeowners(
        &db,
        &bare_path,
        "main",
        &rg_core::pull_request::ChangedPaths {
            paths: vec!["src/team_owned.rs".to_string()],
            complete: true,
        },
        &repository,
        team_pr.id,
        owner_id,
        owner_id,
    )
    .await
    .unwrap();
    assert_eq!(outcome.requested, ["rust-reviewer"]);
    assert!(outcome.diagnostics.is_empty(), "{:?}", outcome.diagnostics);
    assert_eq!(
        rg_db::ops::pr_reviewer_request_ops::list_by_pr(&db, team_pr.id)
            .await
            .unwrap()
            .len(),
        1
    );
    server.abort();
}

/// Withdrawing a review request: the "×" next to a requested reviewer.
///
/// The neighbouring test above pins the *denial* — an outsider gets 403 — and
/// stopped there, so nothing asserted that the button, pressed by someone
/// entitled to press it, removes anything at all. The request row is what makes
/// the PR show up in that person's review queue, so a delete reported as `204`
/// that leaves the row behind keeps summoning them forever.
#[tokio::test]
async fn withdrawing_a_review_request_removes_it() {
    let (base, db) = spawn_test_app_with_db().await;
    let (owner_token, owner_id) =
        register_full(&base, "withdraw-owner", "withdraw-owner@example.com").await;
    let (reviewer_token, _reviewer_id) =
        register_full(&base, "withdraw-reviewer", "withdraw-reviewer@example.com").await;
    let repo_id = create_repo_with_visibility(&base, &owner_token, "withdrawals", false).await;
    insert_pr(&db, repo_id, owner_id, 1).await;
    let client = reqwest::Client::new();

    let requested = client
        .post(format!(
            "{base}/api/v1/repos/withdraw-owner/withdrawals/pulls/1/reviewers"
        ))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({"username": "withdraw-reviewer"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        requested.status(),
        201,
        "baseline: the review was requested"
    );

    let unknown_person = client
        .delete(format!(
            "{base}/api/v1/repos/withdraw-owner/withdrawals/pulls/1/reviewers/nobody-here"
        ))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        unknown_person.status(),
        404,
        "a username matching no account is the caller's mistake, not a removal"
    );

    let withdrawn = client
        .delete(format!(
            "{base}/api/v1/repos/withdraw-owner/withdrawals/pulls/1/reviewers/withdraw-reviewer"
        ))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(withdrawn.status(), 204);

    let listed = client
        .get(format!(
            "{base}/api/v1/repos/withdraw-owner/withdrawals/pulls/1/reviewers"
        ))
        .bearer_auth(&reviewer_token)
        .send()
        .await
        .unwrap();
    assert_eq!(listed.status(), 200);
    assert!(
        listed
            .json::<Vec<serde_json::Value>>()
            .await
            .unwrap()
            .is_empty(),
        "the request row is gone, so the PR no longer sits in anybody's review queue"
    );

    let again = client
        .delete(format!(
            "{base}/api/v1/repos/withdraw-owner/withdrawals/pulls/1/reviewers/withdraw-reviewer"
        ))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        again.status(),
        404,
        "there is nothing left to withdraw the second time"
    );
}

/// `card_7360e65022ec` — the reviewer-facing half of the submodule defect.
///
/// A pull request that adds a submodule used to fail its whole tree diff, and
/// because `create_pr` treats CODEOWNERS as advisory, the failure was silent:
/// the PR was created with `201` and nobody was requested to review it, while
/// `GET /pulls/1/diff` answered an error and showed not one file — including
/// the ordinary source file changed in the same commit.
#[tokio::test]
async fn creating_a_pr_that_adds_a_submodule_still_requests_the_codeowner() {
    let (db, app_dir) = setup_test_db().await;
    let repo_root = app_dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let app = rg_http::create_router_for_test(build_test_app_state(db.clone(), repo_root.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let base = format!("http://{addr}");
    let server = tokio::spawn(async move {
        let _app_dir = app_dir;
        axum::serve(listener, app).await.unwrap();
    });
    crate::common::wait_for_listener(&addr).await;

    let (owner_token, _owner_id) =
        register_full(&base, "vendor-owner", "vendor-owner@example.com").await;
    let (_reviewer_token, _reviewer_id) =
        register_full(&base, "rust-reviewer", "rust-reviewer@example.com").await;
    let _repo_id = create_repo_with_visibility(&base, &owner_token, "vendored", false).await;

    let scratch = tempfile::tempdir().unwrap();
    let inner_path = scratch.path().join("inner");
    let worktree = scratch.path().join("work");
    let bare_path = repo_root.join("vendor-owner/vendored.git");
    let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();

    for repo in [&inner_path, &worktree] {
        git.run(
            &["init", "--initial-branch=main", &repo.to_string_lossy()],
            None,
        )
        .unwrap()
        .ensure_success()
        .unwrap();
        for args in [
            ["config", "user.name", "Test Owner"],
            ["config", "user.email", "owner@example.com"],
            ["config", "commit.gpgsign", "false"],
        ] {
            git.run(&args, Some(repo))
                .unwrap()
                .ensure_success()
                .unwrap();
        }
    }

    std::fs::write(inner_path.join("inner.txt"), "vendored\n").unwrap();
    git.run(&["add", "."], Some(&inner_path))
        .unwrap()
        .ensure_success()
        .unwrap();
    git.run(&["commit", "-m", "vendored base"], Some(&inner_path))
        .unwrap()
        .ensure_success()
        .unwrap();

    std::fs::create_dir_all(worktree.join(".github")).unwrap();
    std::fs::create_dir_all(worktree.join("src")).unwrap();
    std::fs::write(
        worktree.join(".github/CODEOWNERS"),
        "src/** @rust-reviewer\n",
    )
    .unwrap();
    std::fs::write(worktree.join("src/lib.rs"), "pub fn value() -> i32 { 1 }\n").unwrap();
    git.run(&["add", "."], Some(&worktree))
        .unwrap()
        .ensure_success()
        .unwrap();
    git.run(&["commit", "-m", "base"], Some(&worktree))
        .unwrap()
        .ensure_success()
        .unwrap();
    git.run(
        &["remote", "add", "origin", &bare_path.to_string_lossy()],
        Some(&worktree),
    )
    .unwrap()
    .ensure_success()
    .unwrap();
    git.run(&["push", "origin", "main"], Some(&worktree))
        .unwrap()
        .ensure_success()
        .unwrap();

    git.run(&["checkout", "-b", "feature"], Some(&worktree))
        .unwrap()
        .ensure_success()
        .unwrap();
    std::fs::write(worktree.join("src/lib.rs"), "pub fn value() -> i32 { 2 }\n").unwrap();
    // git refuses the file transport for submodules by default since 2.38, and
    // a fixture cloning a sibling directory is the case that switch guards.
    git.run(
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &inner_path.to_string_lossy(),
            "vendor",
        ],
        Some(&worktree),
    )
    .unwrap()
    .ensure_success()
    .unwrap();
    git.run(&["add", "-A"], Some(&worktree))
        .unwrap()
        .ensure_success()
        .unwrap();
    git.run(&["commit", "-m", "vendor a dependency"], Some(&worktree))
        .unwrap()
        .ensure_success()
        .unwrap();
    git.run(&["push", "origin", "feature"], Some(&worktree))
        .unwrap()
        .ensure_success()
        .unwrap();

    let client = reqwest::Client::new();
    let pr = client
        .post(format!("{base}/api/v1/repos/vendor-owner/vendored/pulls"))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({
            "title": "Vendor a dependency",
            "head": "feature",
            "base": "main"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(pr.status(), 201, "{}", pr.text().await.unwrap());

    // Asked before the diff on purpose: a broken diff makes `GET /diff` answer
    // `500`, which would abort this test before it reached the half only this
    // layer can prove — that the failure is SILENT, the pull request created
    // and nobody asked to review it.
    let reviewers = client
        .get(format!(
            "{base}/api/v1/repos/vendor-owner/vendored/pulls/1/reviewers"
        ))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(reviewers.status(), 200);
    let reviewers = reviewers.json::<Vec<serde_json::Value>>().await.unwrap();
    assert_eq!(
        reviewers.len(),
        1,
        "the CODEOWNERS entry for `src/**` still owns the source file: {reviewers:?}"
    );
    assert_eq!(reviewers[0]["username"], "rust-reviewer");

    let diff = client
        .get(format!(
            "{base}/api/v1/repos/vendor-owner/vendored/pulls/1/diff"
        ))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap();
    let diff_status = diff.status();
    let diff_body = diff.text().await.unwrap();
    assert_eq!(diff_status, 200, "{diff_body}");
    let diff = serde_json::from_str::<serde_json::Value>(&diff_body).unwrap();
    let paths = diff["files_changed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["path"].as_str().unwrap_or_default().to_string())
        .collect::<Vec<_>>();
    assert!(
        paths.iter().any(|path| path == "vendor"),
        "the submodule is a changed path of this pull request: {paths:?}"
    );
    assert!(
        paths.iter().any(|path| path == "src/lib.rs"),
        "the ordinary file changed in the same commit must not be lost with it: {paths:?}"
    );

    server.abort();
}

/// card_6abf2e3c4287: a requested review wrote its inbox row deep inside
/// `review::service`, which knew nothing of the WebSocket hub, so the reviewer's
/// open tab heard about it only on the next periodic re-read. The socket is
/// opened the way a browser opens it — by the session cookie — before the
/// request is made, and the event has to arrive on it without any polling.
#[tokio::test]
async fn a_requested_reviewer_hears_about_it_on_their_open_notification_socket() {
    use futures::StreamExt;
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

    let (base, db) = spawn_test_app_with_db().await;
    let (owner_token, owner_id) =
        register_full(&base, "ws-rr-owner", "ws-rr-owner@example.com").await;
    let (reviewer_token, reviewer_id) =
        register_full(&base, "ws-rr-reviewer", "ws-rr-reviewer@example.com").await;
    let repo_id = create_repo_with_visibility(&base, &owner_token, "ws-review", false).await;
    insert_pr(&db, repo_id, owner_id, 1).await;

    let mut request = format!(
        "{}/api/v1/ws/notifications",
        base.replacen("http://", "ws://", 1)
    )
    .into_client_request()
    .unwrap();
    request.headers_mut().insert(
        "cookie",
        format!("plombir_git_token={reviewer_token}")
            .parse()
            .unwrap(),
    );
    let (mut socket, _) = tokio_tungstenite::connect_async(request)
        .await
        .expect("the reviewer opens their notification socket");
    async fn next_text<S>(socket: &mut S) -> serde_json::Value
    where
        S: futures::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
    {
        match tokio::time::timeout(std::time::Duration::from_secs(10), socket.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => serde_json::from_str(&text).unwrap(),
            other => panic!("no notification frame on the reviewer's socket: {other:?}"),
        }
    }
    let welcome = next_text(&mut socket).await;
    assert_eq!(welcome["type"], "connected", "{welcome}");

    let requested = reqwest::Client::new()
        .post(format!(
            "{base}/api/v1/repos/ws-rr-owner/ws-review/pulls/1/reviewers"
        ))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({"username": "ws-rr-reviewer"}))
        .send()
        .await
        .unwrap();
    assert_eq!(requested.status(), 201);

    let event = next_text(&mut socket).await;
    assert_eq!(event["event_type"], "review_requested", "{event}");
    assert_eq!(event["data"]["user_id"], reviewer_id, "{event}");
    let payload = &event["data"]["payload"];
    assert_eq!(payload["subject_type"], "pull_request", "{payload}");
    assert_eq!(
        payload["link"], "/ws-rr-owner/ws-review/pulls/1",
        "{payload}"
    );

    // The row the event announces is already readable when the event arrives.
    let inbox: serde_json::Value = reqwest::Client::new()
        .get(format!("{base}/api/v1/notifications"))
        .bearer_auth(&reviewer_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        inbox["data"]
            .as_array()
            .expect("notification list")
            .iter()
            .any(|row| row["reason"] == "review_requested"),
        "{inbox}"
    );
    if socket.close(None).await.is_err() {
        // The server may have closed first — the frames above are the assertion.
    }
}
