//! card_fe430ffc928e: a delivery is journaled whoever else is writing.
//!
//! `create_delivery` read its hook and then inserted the row, in a deferred
//! transaction. SQLite refuses such a transaction the write lock at once when
//! another connection holds it or has committed since the read, whatever
//! `busy_timeout` says. The dispatcher only logs that refusal, so under a burst
//! of pushes a fifth of the journal was missing.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rg_db::entities::{repository, webhook, webhook_delivery};
use rg_db::ops::{oci_ops, runner_ops, webhook_ops};
use sea_orm::{
    ConnectionTrait, DatabaseConnection, EntityTrait, NotSet, PaginatorTrait, Set, TransactionTrait,
};

struct Fixture {
    db: DatabaseConnection,
    user_id: i64,
    repo_id: i64,
    _dir: tempfile::TempDir,
}

/// A database file with enough connections for its writers to meet.
async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("create a directory for the SQLite file");
    let url = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("hooks.db").display()
    );
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 12)
        .await
        .expect("connect to the test database");
    rg_db::run_migrations(&db).await.expect("run migrations");
    let user = rg_db::ops::user_ops::create_user(&db, "hooks", "hooks@example.com", "", "Hooks")
        .await
        .expect("create an account");
    let now = chrono::Utc::now();
    let repo = rg_db::ops::repo_ops::create(
        &db,
        repository::ActiveModel {
            id: NotSet,
            owner_id: Set(user.id),
            name: Set("hooks".to_string()),
            description: Set(None),
            is_private: Set(false),
            default_branch: Set("main".to_string()),
            fork_id: Set(None),
            stars_count: Set(0),
            forks_count: Set(0),
            org_id: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            deleted_at: Set(None),
            origin_repo_id: Set(None),
        },
    )
    .await
    .expect("create a repository");
    Fixture {
        db,
        user_id: user.id,
        repo_id: repo.id,
        _dir: dir,
    }
}

fn hook(repo_id: i64) -> webhook::ActiveModel {
    let now = chrono::Utc::now();
    webhook::ActiveModel {
        id: NotSet,
        repo_id: Set(repo_id),
        scope_kind: Set("repo".to_string()),
        scope_id: Set(repo_id),
        url: Set("https://example.com/hook".to_string()),
        content_type: Set("json".to_string()),
        secret_encrypted: Set(None),
        active: Set(true),
        events: Set("push".to_string()),
        created_by_id: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
    }
}

fn delivery(webhook_id: i64) -> webhook_delivery::ActiveModel {
    webhook_delivery::ActiveModel {
        id: NotSet,
        webhook_id: Set(webhook_id),
        event: Set("push".to_string()),
        delivery_id: Set(uuid::Uuid::new_v4().to_string()),
        response_status: Set(Some(200)),
        request_payload: Set(Some("{}".to_string())),
        response_body: Set(None),
        duration_ms: Set(Some(1)),
        created_at: Set(chrono::Utc::now()),
    }
}

/// Run `operation` while another connection holds the write lock, and let that
/// connection commit only after `operation` had time to be refused.
async fn behind_a_writer<T>(
    db: &DatabaseConnection,
    operation: impl std::future::Future<Output = T>,
) -> T {
    let writer = db.begin().await.expect("begin the writer ahead");
    writer
        .execute_unprepared("UPDATE users SET display_name = display_name")
        .await
        .expect("take the write lock");
    let release = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        writer.commit().await.expect("commit the writer ahead");
    };
    tokio::join!(operation, release).0
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_delivery_is_journaled_while_others_write() {
    const DELIVERIES: u64 = 200;
    let fixture = fixture().await;
    let hook = webhook_ops::create_webhook(&fixture.db, hook(fixture.repo_id))
        .await
        .expect("create a hook");

    // The rest of the instance, committing all the while.
    let done = Arc::new(AtomicBool::new(false));
    let others: Vec<_> = (0..3)
        .map(|_| {
            let (db, done) = (fixture.db.clone(), Arc::clone(&done));
            tokio::spawn(async move {
                let mut written = 0_u64;
                while !done.load(Ordering::Relaxed) {
                    // A writer that lost its turn tries again; only the ones that got it compete.
                    let write =
                        db.execute_unprepared("UPDATE users SET display_name = display_name");
                    written += u64::from(write.await.is_ok());
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                written
            })
        })
        .collect();
    let deliveries: Vec<_> = (0..DELIVERIES)
        .map(|_| {
            let db = fixture.db.clone();
            let model = delivery(hook.id);
            tokio::spawn(async move { webhook_ops::create_delivery(&db, model).await })
        })
        .collect();
    let mut lost = Vec::new();
    for task in deliveries {
        if let Err(error) = task.await.expect("a delivery task panicked") {
            lost.push(format!("{error:#}"));
        }
    }
    done.store(true, Ordering::Relaxed);
    let mut written = 0;
    for task in others {
        written += task.await.expect("a writer panicked");
    }
    assert!(written > 0, "nobody else wrote, so nothing was contended");

    let journaled = webhook_delivery::Entity::find()
        .count(&fixture.db)
        .await
        .expect("count the journal");
    assert_eq!(
        (journaled, lost.first()),
        (DELIVERIES, None),
        "{} deliveries were not journaled",
        lost.len()
    );
}

#[tokio::test]
async fn a_delivery_waits_for_the_writer_ahead() {
    let fixture = fixture().await;
    let hook = webhook_ops::create_webhook(&fixture.db, hook(fixture.repo_id))
        .await
        .expect("create a hook");
    behind_a_writer(
        &fixture.db,
        webhook_ops::create_delivery(&fixture.db, delivery(hook.id)),
    )
    .await
    .expect("the delivery is journaled once the writer commits");
}

#[tokio::test]
async fn a_delivery_of_a_removed_hook_leaves_no_row() {
    let fixture = fixture().await;
    let error = webhook_ops::create_delivery(&fixture.db, delivery(4040))
        .await
        .expect_err("there is no such hook");
    assert!(error.to_string().contains("removed"), "{error:#}");
    let journaled = webhook_delivery::Entity::find()
        .count(&fixture.db)
        .await
        .expect("count the journal");
    assert_eq!(journaled, 0);
}

/// The other transactions of this crate that read before they write. A person
/// was told the instance is busy the moment anyone else was writing.
#[tokio::test]
async fn a_hook_is_created_behind_a_writer() {
    let fixture = fixture().await;
    behind_a_writer(
        &fixture.db,
        webhook_ops::create_webhook(&fixture.db, hook(fixture.repo_id)),
    )
    .await
    .expect("the hook is created once the writer commits");
}

#[tokio::test]
async fn a_runner_is_removed_behind_a_writer() {
    let fixture = fixture().await;
    let (runner, _) = runner_ops::register_runner(
        &fixture.db,
        None,
        fixture.repo_id,
        "r",
        "",
        None,
        None,
        None,
    )
    .await
    .expect("register a runner");
    let removed = behind_a_writer(
        &fixture.db,
        runner_ops::deregister_runner(&fixture.db, None, runner.id),
    )
    .await
    .expect("the runner is removed once the writer commits");
    assert!(removed.is_some());
}

#[tokio::test]
async fn a_manifest_is_deleted_behind_a_writer() {
    let fixture = fixture().await;
    let registry =
        oci_ops::find_or_create_repo(&fixture.db, fixture.repo_id, "hooks/app", fixture.user_id)
            .await
            .expect("create an OCI repository");
    let digest = format!("sha256:{}", "a".repeat(64));
    oci_ops::insert_digest_manifest(
        &fixture.db,
        registry.id,
        &digest,
        "application/vnd.oci.image.manifest.v1+json",
        2,
        "{}",
        2,
        &[],
    )
    .await
    .expect("insert a manifest");
    let outcome = behind_a_writer(
        &fixture.db,
        oci_ops::delete_manifest_by_digest(&fixture.db, registry.id, &digest, None),
    )
    .await
    .expect("the manifest is deleted once the writer commits");
    assert_eq!(outcome, oci_ops::ManifestDeleteOutcome::Deleted);
}
