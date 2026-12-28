//! A merge queue that met a repository on its way to another address waits for that,
//! and is looked at again once it is over.

use std::time::Duration;

use rg_db::entities::pull_request;
use sea_orm::{ActiveModelTrait as _, Set};

use crate::common::{create_repo, register_full, spawn_test_app_with_db};

/// What moves, and how.
enum Move {
    Rename,
    /// To an organization of the same owner.
    Transfer,
}

/// An entry of the queue of `alice/app` that comes from `bob/theirs` is looked at once
/// `moved` is at its new address. There is no branch to merge into, so that ends it.
async fn is_woken_by(owner: &str, moved: &str, how: Move) {
    let (base, db) = spawn_test_app_with_db().await;
    let (alice, alice_id) = register_full(&base, "alice", "alice@example.com").await;
    let (bob, bob_id) = register_full(&base, "bob", "bob@example.com").await;
    let app = create_repo(&base, &alice, "app").await;
    let theirs = create_repo(&base, &bob, "theirs").await;
    let now = chrono::Utc::now();
    let pr = pull_request::ActiveModel {
        repo_id: Set(app),
        number: Set(1),
        title: Set("from there".to_string()),
        state: Set("open".to_string()),
        is_draft: Set(false),
        auto_merge_enabled: Set(false),
        author_id: Set(bob_id),
        head_branch: Set("feature".to_string()),
        base_branch: Set("main".to_string()),
        head_sha: Set(Some("1".repeat(40))),
        head_repo_id: Set(Some(theirs)),
        head_is_external: Set(false),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();
    rg_db::ops::merge_queue_ops::enqueue(&db, app, pr.id, alice_id, "merge")
        .await
        .unwrap()
        .expect("the pull request is there");
    let status = || async {
        let entry = rg_db::ops::merge_queue_ops::find_by_pr(&db, pr.id).await;
        entry.unwrap().expect("the entry stays").status
    };
    assert_eq!(status().await, "queued");

    let http = reqwest::Client::new();
    let token = if owner == "alice" { &alice } else { &bob };
    let at = format!("{base}/api/v1/repos/{owner}/{moved}");
    let request = match how {
        Move::Rename => http
            .patch(at)
            .json(&serde_json::json!({ "name": "elsewhere" })),
        Move::Transfer => {
            let made = http
                .post(format!("{base}/api/v1/orgs"))
                .bearer_auth(token)
                .json(&serde_json::json!({ "name": "guild" }))
                .send()
                .await
                .unwrap();
            assert!(made.status().is_success(), "{}", made.text().await.unwrap());
            http.post(format!("{at}/transfer"))
                .json(&serde_json::json!({ "new_owner": "guild" }))
        }
    };
    let answer = request.bearer_auth(token).send().await.unwrap();
    assert_eq!(answer.status(), 200, "{}", answer.text().await.unwrap());

    for _ in 0..200 {
        if status().await == "failed" {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("nobody looks at the queue after {owner}/{moved} was moved");
}

#[tokio::test]
async fn a_renamed_repository_has_its_queue_looked_at() {
    is_woken_by("alice", "app", Move::Rename).await;
}

#[tokio::test]
async fn a_transferred_repository_has_its_queue_looked_at() {
    is_woken_by("alice", "app", Move::Transfer).await;
}

#[tokio::test]
async fn a_renamed_fork_has_the_queue_it_is_waited_for_in_looked_at() {
    is_woken_by("bob", "theirs", Move::Rename).await;
}
