//! card_f823672b3f60: deleting an organization is a repository lifecycle, not
//! one `DELETE FROM organizations`.
//!
//! Organization repositories have no foreign key to their organization. The
//! old endpoint therefore freed the organization name while its active rows,
//! Git trees, blob prefixes and OCI repository all remained live but became
//! unreachable. These tests guard the two consequences that matter:
//!
//! * success retires every repository before the organization row and a reused
//!   name starts with an empty namespace;
//! * a repository storage failure is a failed organization deletion, leaving
//!   both the organization and that repository retryable.

use rg_core::blob_storage::BlobKey;
use sea_orm::{ActiveValue::Set, EntityTrait};
use sha2::Digest;

use crate::common::{
    fault::spawn_test_app_for_fault_sweep, register_full, spawn_test_app_with_state,
};

async fn create_org(base: &str, token: &str, name: &str) -> i64 {
    let response = reqwest::Client::new()
        .post(format!("{base}/api/v1/orgs"))
        .bearer_auth(token)
        .json(&serde_json::json!({ "name": name }))
        .send()
        .await
        .expect("create organization");
    assert_eq!(
        response.status(),
        201,
        "create organization failed: {}",
        response.text().await.unwrap_or_default()
    );
    response
        .json::<serde_json::Value>()
        .await
        .expect("read organization response")["id"]
        .as_i64()
        .expect("organization response has an id")
}

async fn create_org_repo(base: &str, token: &str, org: &str, name: &str) -> i64 {
    let response = reqwest::Client::new()
        .post(format!("{base}/api/v1/repos"))
        .bearer_auth(token)
        .json(&serde_json::json!({ "name": name, "org": org }))
        .send()
        .await
        .expect("create organization repository");
    assert_eq!(
        response.status(),
        201,
        "create organization repository failed: {}",
        response.text().await.unwrap_or_default()
    );
    response
        .json::<serde_json::Value>()
        .await
        .expect("read repository response")["id"]
        .as_i64()
        .expect("repository response has an id")
}

async fn seed_org_hook(
    base: &str,
    db: &rg_db::DatabaseConnection,
    token: &str,
    org: &str,
) -> (i64, i64) {
    let hook = reqwest::Client::new()
        .post(format!("{base}/api/v1/orgs/{org}/hooks"))
        .bearer_auth(token)
        .json(&serde_json::json!({
            "url": "https://hooks.example.invalid/org-delete",
            "secret": "a-signing-secret",
            "events": ["push"]
        }))
        .send()
        .await
        .expect("create organization hook");
    assert_eq!(hook.status(), 201);
    let hook_id = hook.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();
    let delivery = rg_db::ops::webhook_ops::create_delivery(
        db,
        rg_db::entities::webhook_delivery::ActiveModel {
            webhook_id: Set(hook_id),
            event: Set("push".to_string()),
            delivery_id: Set(format!("org-delete-{hook_id}")),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        },
    )
    .await
    .expect("seed organization hook delivery");
    (hook_id, delivery.id)
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at disposable PostgreSQL or MySQL"]
async fn server_database_org_delete_removes_hook_and_delivery_together() {
    let _shared = crate::common::SHARED_SERVER_DB.lock().await;
    crate::common::install_test_tracing();
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    assert!(database_url.starts_with("postgres://") || database_url.starts_with("mysql://"));
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 4)
        .await
        .expect("connect to disposable server database");
    rg_db::run_migrations(&db)
        .await
        .expect("migrate disposable server database");
    let base = crate::common::spawn_test_app_over_db(db.clone()).await;
    // A server database outlives one run, so every name carries a suffix.
    let suffix = &uuid::Uuid::new_v4().simple().to_string()[..10];
    let owner = format!("server_org_hook_{suffix}");
    let org = format!("server-hook-org-{suffix}");
    let (token, _) = register_full(&base, &owner, &format!("{owner}@example.com")).await;
    create_org(&base, &token, &org).await;
    let (hook_id, delivery_id) = seed_org_hook(&base, &db, &token, &org).await;

    let response = reqwest::Client::new()
        .delete(format!("{base}/api/v1/orgs/{org}"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("delete server database organization");
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    assert!(rg_db::entities::webhook::Entity::find_by_id(hook_id)
        .one(&db)
        .await
        .unwrap()
        .is_none());
    assert!(
        rg_db::entities::webhook_delivery::Entity::find_by_id(delivery_id)
            .one(&db)
            .await
            .unwrap()
            .is_none()
    );
    assert!(rg_db::ops::webhook_ops::create_delivery(
        &db,
        rg_db::entities::webhook_delivery::ActiveModel {
            webhook_id: Set(hook_id),
            event: Set("push".to_string()),
            delivery_id: Set(format!("late-server-org-delete-{hook_id}")),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
    )
    .await
    .is_err());
}

fn representative_blob_keys(org: &str, repo: &str) -> Vec<BlobKey> {
    vec![
        BlobKey::from_segments([
            "packages",
            org,
            repo,
            "generic",
            "demo",
            "1.0.0",
            "objects",
            "one",
            "package.bin",
        ])
        .unwrap(),
        BlobKey::from_segments([
            "lfs",
            org,
            repo,
            "cc",
            "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc.zst",
        ])
        .unwrap(),
    ]
}

fn live_blob_prefixes(org: &str, repo: &str) -> Vec<BlobKey> {
    vec![
        BlobKey::from_segments(["packages", org, repo]).unwrap(),
        BlobKey::from_segments(["lfs", org, repo]).unwrap(),
    ]
}

/// The full routed contract: Git, package/LFS and an OCI layer leave the live
/// namespace before the organization name is freed. Recreating both names must
/// not expose any byte from the old repository.
#[tokio::test]
async fn deleting_an_organization_retires_its_repositories_before_reusing_the_name() {
    let (base, db, state) = spawn_test_app_with_state().await;
    let (token, _) = register_full(&base, "org-delete-owner", "org-delete@example.com").await;
    let old_org_id = create_org(&base, &token, "recycled-org").await;
    let old_repo_id = create_org_repo(&base, &token, "recycled-org", "payloads").await;
    let (hook_id, delivery_id) = seed_org_hook(&base, &db, &token, "recycled-org").await;

    let keys = representative_blob_keys("recycled-org", "payloads");
    for (index, key) in keys.iter().enumerate() {
        state
            .blob_storage
            .put(key, format!("payload-{index}").as_bytes())
            .await
            .expect("seed organization repository blob");
    }

    let layer = b"organization-owned OCI layer";
    let layer_digest = format!("sha256:{}", hex::encode(sha2::Sha256::digest(layer)));
    state
        .oci_storage
        .store_blob("recycled-org", "payloads", &layer_digest, layer)
        .await
        .expect("seed organization OCI layer");
    assert!(state
        .oci_storage
        .blob_exists("recycled-org", "payloads", &layer_digest)
        .await
        .expect("read seeded OCI layer"));

    let bare = state.repo_root.join("recycled-org/payloads.git");
    assert!(
        bare.exists(),
        "repository creation did not seed Git storage"
    );

    let response = reqwest::Client::new()
        .delete(format!("{base}/api/v1/orgs/recycled-org"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("delete organization");
    assert_eq!(
        response.status(),
        200,
        "organization deletion failed: {}",
        response.text().await.unwrap_or_default()
    );

    assert!(
        !bare.exists(),
        "organization deletion left the Git tree live"
    );
    assert!(
        rg_db::ops::org_ops::get_org(&db, old_org_id)
            .await
            .expect("read deleted organization")
            .is_none(),
        "organization row survived a successful deletion"
    );
    assert!(rg_db::entities::webhook::Entity::find_by_id(hook_id)
        .one(&db)
        .await
        .unwrap()
        .is_none());
    assert!(
        rg_db::entities::webhook_delivery::Entity::find_by_id(delivery_id)
            .one(&db)
            .await
            .unwrap()
            .is_none()
    );
    let late_delivery = rg_db::ops::webhook_ops::create_delivery(
        &db,
        rg_db::entities::webhook_delivery::ActiveModel {
            webhook_id: Set(hook_id),
            event: Set("push".to_string()),
            delivery_id: Set(format!("late-org-delete-{hook_id}")),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        },
    )
    .await;
    assert!(
        late_delivery.is_err(),
        "a delivery finishing after org deletion must not recreate an orphan"
    );
    assert!(
        rg_db::ops::repo_ops::find_by_id(&db, old_repo_id)
            .await
            .expect("read deleted organization repository")
            .is_none(),
        "organization deletion left an active repository row"
    );
    for prefix in live_blob_prefixes("recycled-org", "payloads") {
        assert!(
            state
                .blob_storage
                .list(Some(&prefix))
                .await
                .expect("inventory retired repository prefix")
                .is_empty(),
            "organization deletion left live objects below {prefix}"
        );
    }
    assert!(
        !state
            .oci_storage
            .blob_exists("recycled-org", "payloads", &layer_digest)
            .await
            .expect("read retired OCI layer"),
        "organization deletion left its OCI layer live"
    );

    let new_org_id = create_org(&base, &token, "recycled-org").await;
    assert_ne!(
        new_org_id, old_org_id,
        "organization recreation reused the row"
    );
    let new_repo_id = create_org_repo(&base, &token, "recycled-org", "payloads").await;
    assert_ne!(
        new_repo_id, old_repo_id,
        "repository recreation reused the row"
    );
    for prefix in live_blob_prefixes("recycled-org", "payloads") {
        assert!(
            state
                .blob_storage
                .list(Some(&prefix))
                .await
                .expect("inventory recreated repository prefix")
                .is_empty(),
            "recreated organization inherited objects below {prefix}"
        );
    }
    assert!(
        !state
            .oci_storage
            .blob_exists("recycled-org", "payloads", &layer_digest)
            .await
            .expect("read recreated OCI namespace"),
        "recreated organization inherited the old OCI layer"
    );
}

/// A repository prefix move is the first cross-store prepare step. If it
/// fails, the endpoint must return `5xx`, restore the Git tree and keep both
/// metadata rows so the same request can be retried.
#[tokio::test]
async fn repository_storage_failure_does_not_delete_the_organization() {
    let app = spawn_test_app_for_fault_sweep().await;
    let (token, _) = register_full(
        &app.base,
        "org-delete-fault-owner",
        "org-delete-fault@example.com",
    )
    .await;
    let org_id = create_org(&app.base, &token, "fault-org").await;
    let repo_id = create_org_repo(&app.base, &token, "fault-org", "survivor").await;
    let (hook_id, delivery_id) = seed_org_hook(&app.base, &app.db, &token, "fault-org").await;
    let package = representative_blob_keys("fault-org", "survivor")
        .into_iter()
        .next()
        .unwrap();
    let package_path = package
        .as_str()
        .split('/')
        .fold(app.repo_root.clone(), |path, segment| path.join(segment));
    std::fs::create_dir_all(package_path.parent().unwrap()).unwrap();
    std::fs::write(&package_path, b"keep this organization blob").unwrap();
    let bare = app.repo_root.join("fault-org/survivor.git");

    app.blob_faults.fail_delete();
    let response = reqwest::Client::new()
        .delete(format!("{}/api/v1/orgs/fault-org", app.base))
        .bearer_auth(&token)
        .send()
        .await
        .expect("delete organization with failed repository storage");
    assert_eq!(
        response.status(),
        500,
        "repository storage failure was reported as a completed organization deletion"
    );

    app.blob_faults.heal();
    assert!(
        bare.exists(),
        "failed deletion did not restore the Git tree"
    );
    assert_eq!(
        std::fs::read(&package_path).unwrap(),
        b"keep this organization blob"
    );
    assert!(
        rg_db::ops::repo_ops::find_by_id(&app.db, repo_id)
            .await
            .expect("read repository after failed organization deletion")
            .is_some(),
        "failed organization deletion removed the repository row"
    );
    assert!(
        rg_db::ops::org_ops::get_org(&app.db, org_id)
            .await
            .expect("read organization after failed deletion")
            .is_some(),
        "failed repository deletion removed the organization row"
    );
    assert!(rg_db::entities::webhook::Entity::find_by_id(hook_id)
        .one(&app.db)
        .await
        .unwrap()
        .is_some());
    assert!(
        rg_db::entities::webhook_delivery::Entity::find_by_id(delivery_id)
            .one(&app.db)
            .await
            .unwrap()
            .is_some()
    );
}

/// card_6fc016d7aca1: a deletion that stops halfway leaves the organization or
/// account, and with it no line about what is gone already. So each repository
/// has its own, with whoever asked and what it was a part of.
#[tokio::test]
async fn a_deletion_that_stops_halfway_has_recorded_what_is_gone() {
    use rg_core::operation_lock::{take, Subject};
    use rg_db::entities::audit_log;
    use sea_orm::{ColumnTrait as _, QueryFilter as _};

    let (base, db, state) = spawn_test_app_with_state().await;
    let (admin, _) = register_full(&base, "half-admin", "half-admin@example.com").await;
    let (token, account) = register_full(&base, "half-gone", "half-gone@example.com").await;
    let org = create_org(&base, &admin, "half-org").await;
    let cases = [
        (
            "orgs/half-org".to_string(),
            "half-org",
            create_org_repo(&base, &admin, "half-org", "first").await,
            create_org_repo(&base, &admin, "half-org", "second").await,
            serde_json::json!({
                "action": "org.delete", "type": "org", "id": org, "name": "half-org"
            }),
        ),
        (
            format!("admin/users/{account}"),
            "half-gone",
            crate::common::create_repo(&base, &token, "first").await,
            crate::common::create_repo(&base, &token, "second").await,
            serde_json::json!({
                "action": "admin.delete_user", "type": "user", "id": account, "name": null
            }),
        ),
    ];
    for (address, owner, first, second, whole) in cases {
        let delete = || async {
            reqwest::Client::new()
                .delete(format!("{base}/api/v1/{address}"))
                .bearer_auth(&admin)
                .header(reqwest::header::USER_AGENT, "half a deletion")
                .send()
                .await
                .unwrap()
                .status()
        };
        let lines = |repo_id: i64| {
            audit_log::Entity::find()
                .filter(audit_log::Column::Action.eq("repo.delete"))
                .filter(audit_log::Column::ResourceId.eq(repo_id))
                .all(&db)
        };

        // Somebody else is at work on the second one.
        let busy = take(&state.repo_root, Subject::Repository(second))
            .await
            .unwrap();
        assert_eq!(delete().await, 409, "{owner}");
        assert_eq!(
            lines(second).await.unwrap(),
            [],
            "{owner}: it is still there"
        );
        let written = lines(first).await.unwrap();
        let [line] = written.as_slice() else {
            panic!("{owner}: the deleted repository has {written:?}");
        };
        assert_eq!(line.username.as_deref(), Some("half-admin"));
        assert_eq!(line.user_agent.as_deref(), Some("half a deletion"));
        assert_eq!(line.resource_type.as_deref(), Some("repo"));
        assert_eq!(line.resource_name, Some(format!("{owner}/first")));
        let details: serde_json::Value =
            serde_json::from_str(line.details.as_deref().unwrap()).unwrap();
        assert_eq!(
            details,
            serde_json::json!({ "owner": owner, "name": "first", "deleted_with": whole })
        );

        drop(busy);
        assert_eq!(delete().await, 200, "{owner}");
        for repo_id in [first, second] {
            assert_eq!(lines(repo_id).await.unwrap().len(), 1, "{owner}");
        }
    }
}

/// A deleted organization or account leaves no directory of its name behind,
/// and nothing that is not its own goes with it.
#[tokio::test]
async fn a_deleted_namespace_leaves_no_empty_directory() {
    let (base, db, state) = spawn_test_app_with_state().await;
    let (admin, _) = register_full(&base, "ns-admin", "ns-admin@example.com").await;
    let (member, member_id) = register_full(&base, "ns-member", "ns-member@example.com").await;
    let delete = |path: String| {
        reqwest::Client::new()
            .delete(format!("{base}/api/v1{path}"))
            .bearer_auth(&admin)
            .send()
    };
    let root = &state.repo_root;

    create_org(&base, &admin, "ns-org").await;
    create_org_repo(&base, &admin, "ns-org", "code").await;
    std::fs::create_dir_all(root.join("ns-org.lfs")).expect("the older LFS layout");
    assert!(root.join("ns-org/code.git").exists());
    assert_eq!(delete("/orgs/ns-org".into()).await.unwrap().status(), 200);
    assert!(!root.join("ns-org").exists());
    assert!(!root.join("ns-org.lfs").exists());

    crate::common::create_repo(&base, &member, "code").await;
    assert!(root.join("ns-member/code.git").exists());
    let deleted = delete(format!("/admin/users/{member_id}")).await.unwrap();
    assert_eq!(deleted.status(), 200);
    assert!(!root.join("ns-member").exists());

    // What somebody else put there is not the server's to remove.
    create_org(&base, &admin, "ns-kept").await;
    create_org_repo(&base, &admin, "ns-kept", "code").await;
    std::fs::write(root.join("ns-kept/notes.txt"), "by hand").expect("a stranger's file");
    assert_eq!(delete("/orgs/ns-kept".into()).await.unwrap().status(), 200);
    assert!(root.join("ns-kept/notes.txt").exists());
    assert!(!root.join("ns-kept/code.git").exists());

    // An organization that never had a repository has no directory to remove.
    let empty = create_org(&base, &admin, "ns-empty").await;
    assert_eq!(delete("/orgs/ns-empty".into()).await.unwrap().status(), 200);
    assert!(rg_db::ops::org_ops::get_org(&db, empty)
        .await
        .expect("read deleted organization")
        .is_none());
}
