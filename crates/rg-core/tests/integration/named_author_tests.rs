//! Who sets up a webhook or a mirror is told to the service by its caller. The right to
//! the repository is asked of that account, and the row is kept as theirs, whether or
//! not a request is under way that has an account of its own.

use rg_core::mirror::transport::MirrorTransportPolicy;
use rg_core::webhook::service::CreateWebhookRequest;
use rg_db::ops::administration_ops::NotAdministrator;
use rg_db::ops::{repo_ops, user_ops};
use sea_orm::{DatabaseConnection, Set};

const KEY: &str = "the-at-rest-key-this-instance-was-built-with";

/// Set up a `kind` in `repo_id` for `by`; answers with whom it is kept as.
async fn set_up(
    db: &DatabaseConnection,
    kind: &str,
    by: i64,
    repo_id: i64,
) -> anyhow::Result<Option<i64>> {
    let url = format!("https://{kind}.example.invalid/a.git");
    Ok(match kind {
        "webhook" => {
            let request = CreateWebhookRequest {
                url,
                content_type: None,
                secret: Some("signing-secret".to_string()),
                active: Some(true),
                events: vec!["push".to_string()],
            };
            let hook = rg_core::webhook::service::create_webhook(
                db,
                Some(by),
                repo_id,
                &request,
                KEY,
                Default::default(),
            );
            hook.await?.created_by_id
        }
        "mirror" => {
            let mirror = rg_core::mirror::service::create_mirror(
                db,
                Some(by),
                repo_id,
                url,
                None,
                None,
                3600,
                MirrorTransportPolicy::default(),
                KEY,
            );
            mirror.await?.created_by_id
        }
        "push-mirror" => {
            let new = rg_core::mirror::push::NewPushMirror {
                url,
                username: None,
                password: None,
                sync_on_commit: false,
                sync_interval_seconds: 0,
                force: false,
            };
            let mirror = rg_core::mirror::push::create_push_mirror(
                db,
                Some(by),
                repo_id,
                new,
                MirrorTransportPolicy::default(),
                KEY,
            );
            mirror.await?.created_by_id
        }
        other => unreachable!("{other}"),
    })
}

#[tokio::test]
async fn the_right_is_asked_of_whoever_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let db = crate::common::migrated_sqlite(&dir.path().join("test.db"), 2).await;
    let mut accounts = Vec::new();
    for name in ["alice", "mallory"] {
        let mail = format!("{name}@example.invalid");
        let account = user_ops::create_user(&db, name, &mail, "", name).await;
        accounts.push(account.unwrap().id);
    }
    let (owner, stranger) = (accounts[0], accounts[1]);
    let now = chrono::Utc::now();
    let repo = rg_db::entities::repository::ActiveModel {
        owner_id: Set(owner),
        name: Set("deploy".to_string()),
        is_private: Set(false),
        default_branch: Set("main".to_string()),
        stars_count: Set(0),
        forks_count: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    let repo = repo_ops::create(&db, repo).await.unwrap().id;

    for kind in ["webhook", "mirror", "push-mirror"] {
        let refused = set_up(&db, kind, stranger, repo)
            .await
            .expect_err("a stranger has set it up");
        assert!(
            refused.chain().any(|cause| cause.is::<NotAdministrator>()),
            "{kind}: {refused:#}"
        );
        let kept_as = set_up(&db, kind, owner, repo).await.unwrap();
        assert_eq!(kept_as, Some(owner), "{kind}");
    }
}
