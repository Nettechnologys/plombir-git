//! A push is held to the rules and the access that stand when its refs are
//! about to move (card_d0cf6b7ec459).
//!
//! `git-receive-pack` is asked for before the `pre-push` hook runs, and Git LFS
//! uploads from that hook for as long as it takes. What the server had decided
//! when the channel opened was hours old by the time the commands came.

use std::time::Duration;

use sea_orm::{NotSet, Set};

use crate::common::Client;
use crate::ssh_failure_semantics_tests::{authenticated_session, fixture_with, Fixture};
use crate::ssh_push_waits_for_lfs_tests::{hear, open_push, push_of_one_commit};

const OWNER: &str = "ssh-failure-owner";
const REPOSITORY: &str = "private-repo";

async fn server() -> (Fixture, Client) {
    let fixture = fixture_with(|_| {}).await;
    let session = authenticated_session(&fixture.server, fixture.owner_key.clone()).await;
    (fixture, session)
}

async fn repository(fixture: &Fixture) -> rg_db::entities::repository::Model {
    rg_core::repo::service::find_repo_by_owner_name(&fixture.db, OWNER, REPOSITORY)
        .await
        .unwrap()
        .expect("the repository of the fixture")
}

/// From now on `main` takes pull requests only.
async fn protect_main(fixture: &Fixture) {
    let now = chrono::Utc::now();
    rg_db::ops::protected_branch_ops::create_with_push_grants(
        &fixture.db,
        None,
        rg_db::entities::protected_branch::ActiveModel {
            id: NotSet,
            repo_id: Set(repository(fixture).await.id),
            branch_name: Set("main".to_string()),
            require_pr: Set(true),
            require_status_check: Set(false),
            required_status_checks: Set(None),
            require_approval: Set(false),
            required_approvals: Set(None),
            allow_force_push: Set(false),
            require_signed_commits: Set(false),
            allowed_push_user_ids: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
        },
        None,
    )
    .await
    .unwrap();
}

fn main_exists(fixture: &Fixture) -> bool {
    fixture
        .repo_root
        .join(OWNER)
        .join(format!("{REPOSITORY}.git"))
        .join("refs/heads/main")
        .exists()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_branch_protected_while_the_push_waited_does_not_move() {
    let (fixture, session) = server().await;
    let (request, _) = push_of_one_commit();
    let mut push = open_push(&session).await;

    protect_main(&fixture).await;

    push.data(request.as_slice()).await.unwrap();
    if let Err(error) = hear(&mut push, "ng refs/heads/main push to protected branch").await {
        panic!("a push past a rule made while it waited: {error}");
    }
    assert!(!main_exists(&fixture));
}

/// The pack may take as long as the wait before it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_branch_protected_while_the_pack_arrived_does_not_move() {
    let (fixture, session) = server().await;
    let (request, _) = push_of_one_commit();
    let mut push = open_push(&session).await;

    let (begun, rest) = request.split_at(request.len() - 10);
    push.data(begun).await.unwrap();
    // Time for the commands to be read and judged.
    tokio::time::sleep(Duration::from_millis(500)).await;
    protect_main(&fixture).await;

    push.data(rest).await.unwrap();
    if let Err(error) = hear(&mut push, "ng refs/heads/main push to protected branch").await {
        panic!("a push past a rule made while its pack arrived: {error}");
    }
    assert!(!main_exists(&fixture));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_taken_away_while_the_push_waited_moves_nothing() {
    let (fixture, session) = server().await;
    let (request, _) = push_of_one_commit();
    let mut push = open_push(&session).await;

    let owner = repository(&fixture).await.owner_id;
    let keys = rg_db::ops::ssh_key_ops::list_by_user(&fixture.db, owner)
        .await
        .unwrap();
    assert!(!keys.is_empty());
    for key in keys {
        assert!(rg_db::ops::ssh_key_ops::delete_by_id(&fixture.db, key.id)
            .await
            .unwrap());
    }

    push.data(request.as_slice()).await.unwrap();
    if let Err(error) = hear(&mut push, "ng refs/heads/main repository not found").await {
        panic!("a push with a key that is gone: {error}");
    }
    assert!(!main_exists(&fixture));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn maintenance_begun_while_the_push_waited_moves_nothing() {
    let settings = rg_core::instance::InstanceSettingsCache::default();
    let fixture = fixture_with(|config| config.instance_settings = settings.clone()).await;
    let session = authenticated_session(&fixture.server, fixture.owner_key.clone()).await;
    let (request, _) = push_of_one_commit();
    let mut push = open_push(&session).await;

    settings
        .update(&fixture.db, |settings| settings.maintenance_mode = true)
        .await
        .unwrap();

    push.data(request.as_slice()).await.unwrap();
    let refusal = "ng refs/heads/main Instance is in maintenance mode";
    if let Err(error) = hear(&mut push, refusal).await {
        panic!("a push into a server under maintenance: {error}");
    }
    assert!(!main_exists(&fixture));
}
