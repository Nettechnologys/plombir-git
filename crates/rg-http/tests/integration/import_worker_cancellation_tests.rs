//! `DELETE /imports/{id}` is a lifecycle boundary, not a row-hiding shortcut.
//!
//! The fake GHES API accepts the worker's real HTTP request and then never
//! answers it. That leaves the production import future live at a known await
//! point. A successful DELETE must cancel that request before returning 204;
//! otherwise the peer connection stays open and this test times out.

use std::time::Duration;

use axum::http::StatusCode;
use chrono::Utc;
use rg_db::entities::import_task;
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, Set};
use tokio::io::AsyncReadExt;
use tokio::sync::oneshot;

use crate::common::{
    build_test_app_state_with, register_full, setup_test_db, spawn_test_app_with_db,
    wait_for_listener, StateOverrides,
};

async fn spawn_hanging_github_api() -> (String, oneshot::Receiver<()>, oneshot::Receiver<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake GitHub API");
    let address = listener.local_addr().expect("fake API address");
    let (entered_tx, entered_rx) = oneshot::channel();
    let (disconnected_tx, disconnected_rx) = oneshot::channel();

    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept import API request");
        let mut request = Vec::new();
        let mut buffer = [0_u8; 1024];
        loop {
            let read = stream
                .read(&mut buffer)
                .await
                .expect("read import API request");
            if read == 0 {
                return;
            }
            request.extend_from_slice(&buffer[..read]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        assert!(
            String::from_utf8_lossy(&request)
                .starts_with("GET /api/v3/repos/team/widgets/labels?per_page=100 "),
            "the import blocked at an unexpected request: {}",
            String::from_utf8_lossy(&request)
        );
        entered_tx
            .send(())
            .expect("cancellation test stopped before the worker reached the source");

        loop {
            match stream.read(&mut buffer).await {
                Ok(0) => {
                    disconnected_tx
                        .send(())
                        .expect("cancellation test stopped before observing disconnect");
                    return;
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {
                    disconnected_tx
                        .send(())
                        .expect("cancellation test stopped before observing reset");
                    return;
                }
                Err(error) => panic!("watch import API connection: {error}"),
            }
        }
    });

    (format!("http://{address}"), entered_rx, disconnected_rx)
}

/// An import whose worker waits for an answer the source never gives.
struct HangingImport {
    base: String,
    token: String,
    state: rg_http::AppState,
    task_id: i64,
    disconnected: oneshot::Receiver<()>,
}

async fn hanging_import(owner: &str) -> HangingImport {
    let (source_origin, entered, disconnected) = spawn_hanging_github_api().await;
    let trusted_import_origins =
        rg_core::import::trust::TrustedImportOrigins::parse(std::slice::from_ref(&source_origin))
            .expect("trust the fake GHES origin");

    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).expect("create repo root");
    let state = build_test_app_state_with(
        db,
        repo_root,
        StateOverrides {
            trusted_import_origins: Some(trusted_import_origins),
            ..Default::default()
        },
    );
    let app = rg_http::create_router_for_test(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test app");
    let address = listener.local_addr().expect("test app address");
    tokio::spawn(async move {
        let _dir = dir;
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .expect("serve test app");
    });
    wait_for_listener(&address.to_string()).await;
    let base = format!("http://{address}");

    let (token, _) = register_full(&base, owner, &format!("{owner}@example.com")).await;
    let started = reqwest::Client::new()
        .post(format!("{base}/api/v1/imports"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "platform": "github",
            "source_url": format!("{source_origin}/team/widgets.git"),
            "target_owner": owner,
            "target_name": "widgets",
            "import_repo": false,
            "import_issues": false,
            "import_pull_requests": false,
            "import_wiki": false,
            "import_releases": false,
            "import_labels": true,
            "import_milestones": false
        }))
        .send()
        .await
        .expect("start import");
    assert_eq!(started.status(), StatusCode::CREATED);
    let task: serde_json::Value = started.json().await.expect("import task response");
    let task_id = task["id"].as_i64().expect("import task id");

    tokio::time::timeout(Duration::from_secs(5), entered)
        .await
        .expect("import worker never reached the source API")
        .expect("fake source stopped before the request arrived");
    HangingImport {
        base,
        token,
        state,
        task_id,
        disconnected,
    }
}

#[tokio::test]
async fn deleting_a_running_import_stops_its_worker_before_204() {
    let HangingImport {
        base,
        token,
        state: _state,
        task_id,
        disconnected,
    } = hanging_import("cancel-importer").await;
    let client = reqwest::Client::new();

    let deleted = tokio::time::timeout(
        Duration::from_secs(5),
        client
            .delete(format!("{base}/api/v1/imports/{task_id}"))
            .bearer_auth(&token)
            .send(),
    )
    .await
    .expect("DELETE did not wait for cancellation to settle")
    .expect("delete running import");
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);

    tokio::time::timeout(Duration::from_secs(5), disconnected)
        .await
        .expect("204 returned while the import still held its source connection")
        .expect("fake source stopped before observing worker cancellation");

    let absent = client
        .get(format!("{base}/api/v1/imports/{task_id}"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("read the deleted import");
    assert_eq!(absent.status(), StatusCode::NOT_FOUND);
}

/// Whoever administers the repository, or the server, can stop the import that
/// has it: it may wait for its source for hours, and nobody can move or delete
/// the repository until then (card_88c9369d31bd).
#[tokio::test]
async fn an_import_is_stopped_by_whoever_administers_its_repository_or_the_server() {
    for administers_the_server in [false, true] {
        let import = hanging_import("waiting-importer").await;
        let (base, db) = (&import.base, &import.state.db);
        let url = format!("{base}/api/v1/imports/{}", import.task_id);
        let client = reqwest::Client::new();
        let (other, other_id) = register_full(base, "other", "other@example.com").await;
        let delete = || client.delete(&url).bearer_auth(&other).send();

        let refused = delete().await.expect("cancel somebody else's import");
        assert_eq!(refused.status(), StatusCode::NOT_FOUND);
        assert_eq!(import_row(db, import.task_id).await.status, "importing");

        let repo =
            rg_core::repo::service::find_repo_by_owner_name(db, "waiting-importer", "widgets")
                .await
                .unwrap()
                .expect("the import has its repository");
        if administers_the_server {
            let (id, admin) = (other_id, Some(true));
            rg_db::ops::user_ops::update_by_id(db, id, None, None, admin, None)
                .await
                .expect("make the other an administrator");
        } else {
            let added = client
                .post(format!(
                    "{base}/api/v1/repos/waiting-importer/widgets/collaborators"
                ))
                .bearer_auth(&import.token)
                .json(&serde_json::json!({ "username": "other", "permission": "admin" }))
                .send()
                .await
                .expect("add a collaborator");
            assert!(added.status().is_success(), "{}", added.status());
        }

        // Its owner learns what is in the way, and how to end it.
        let deleted = client
            .delete(format!("{base}/api/v1/repos/waiting-importer/widgets"))
            .bearer_auth(&import.token)
            .send()
            .await
            .expect("delete the repository");
        assert_eq!(deleted.status(), StatusCode::CONFLICT);
        let refusal = deleted.text().await.unwrap();
        for part in [
            format!("import {} of 'waiting-importer'", import.task_id),
            "waiting-importer/widgets".to_string(),
            "DELETE /api/v1/imports/".to_string(),
        ] {
            assert!(refusal.contains(&part), "{part:?} is not in {refusal}");
        }

        let stopped = tokio::time::timeout(Duration::from_secs(5), delete())
            .await
            .expect("the cancellation settles")
            .expect("cancel the import");
        assert_eq!(stopped.status(), StatusCode::NO_CONTENT);
        tokio::time::timeout(Duration::from_secs(5), import.disconnected)
            .await
            .expect("204 returned while the import was still at work")
            .expect("the source saw it end");

        // Its importer finds out; to the other it is gone.
        let row = import_row(db, import.task_id).await;
        assert_eq!(
            (row.status.as_str(), row.repo_id),
            ("failed", Some(repo.id))
        );
        let error = row.error.unwrap_or_default();
        assert!(error.contains("stopped"), "{error:?}");
        assert_eq!(delete().await.unwrap().status(), StatusCode::NOT_FOUND);
        let read = client.get(&url).bearer_auth(&other).send().await.unwrap();
        assert_eq!(read.status(), StatusCode::NOT_FOUND);
        let listed = client
            .get(format!("{base}/api/v1/imports"))
            .bearer_auth(&other);
        let listed: serde_json::Value = listed.send().await.unwrap().json().await.unwrap();
        assert_eq!(listed, serde_json::json!([]));
        rg_core::operation_lock::take(
            &import.state.repo_root,
            rg_core::operation_lock::Subject::Repository(repo.id),
        )
        .await
        .expect("the repository is free");
    }
}

/// The row of an import that no worker of this process has, last written at
/// `updated_at`.
async fn seed_import(
    db: &rg_db::DatabaseConnection,
    user_id: i64,
    owner: &str,
    updated_at: chrono::DateTime<Utc>,
) -> import_task::Model {
    rg_db::ops::import_task_ops::create(
        db,
        import_task::ActiveModel {
            user_id: Set(user_id),
            platform: Set("github".to_string()),
            source_url: Set("https://github.example/team/widgets.git".to_string()),
            target_owner: Set(owner.to_string()),
            target_name: Set("widgets".to_string()),
            status: Set("importing".to_string()),
            progress: Set(50),
            import_repo: Set(true),
            import_issues: Set(false),
            import_pull_requests: Set(false),
            import_wiki: Set(false),
            import_releases: Set(false),
            import_labels: Set(false),
            import_milestones: Set(false),
            created_at: Set(updated_at),
            updated_at: Set(updated_at),
            ..Default::default()
        },
    )
    .await
    .expect("seed an import no worker here has")
}

#[tokio::test]
async fn delete_does_not_acknowledge_a_running_import_without_a_local_worker() {
    let (base, db) = spawn_test_app_with_db().await;
    let (token, user_id) =
        register_full(&base, "remote-importer", "remote-importer@example.com").await;
    let task = seed_import(&db, user_id, "remote-importer", Utc::now()).await;

    let response = reqwest::Client::new()
        .delete(format!("{base}/api/v1/imports/{}", task.id))
        .bearer_auth(token)
        .send()
        .await
        .expect("delete remotely owned import");
    assert_eq!(response.status(), StatusCode::CONFLICT);

    let retained = rg_db::ops::import_task_ops::find_by_id(&db, task.id)
        .await
        .expect("read remotely owned import after rejected delete");
    assert!(retained.is_some(), "409 must leave the worker's row intact");
}

async fn import_row(db: &rg_db::DatabaseConnection, id: i64) -> import_task::Model {
    rg_db::ops::import_task_ops::find_by_id(db, id)
        .await
        .expect("read the import")
        .expect("the import is still there")
}

/// B7: a clone, or a page of comments, takes longer than any time without
/// progress one could name. An import that is being worked on was declared
/// failed after ten minutes of it, and its repository could be deleted.
#[tokio::test]
async fn an_import_at_work_is_not_abandoned_however_long_it_says_nothing() {
    let import = hanging_import("patient-importer").await;
    let db = &import.state.db;
    import_task::Entity::update_many()
        .col_expr(
            import_task::Column::UpdatedAt,
            Expr::value(Utc::now() - chrono::Duration::hours(3)),
        )
        .filter(import_task::Column::Id.eq(import.task_id))
        .exec(db)
        .await
        .expect("let three hours go by without progress");

    rg_http::recover_abandoned_imports(&import.state).await;
    let row = import_row(db, import.task_id).await;
    assert_eq!(
        (row.status.as_str(), row.error.as_deref()),
        ("importing", None),
        "an import was declared over with its worker still at it"
    );

    // What another server sees of it.
    let lock = import
        .state
        .repo_root
        .join(format!(".locks/import-{}.lock", import.task_id));
    let file = std::fs::File::open(&lock).expect("the import has a lock file");
    assert!(
        matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
        "another server could take the import for an abandoned one"
    );
}

/// B12: two servers share the database and the storage. The one that starts
/// second failed whatever the first one was importing.
#[tokio::test]
async fn an_import_of_another_server_is_left_to_it_until_that_server_is_gone() {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    let locks = repo_root.join(".locks");
    std::fs::create_dir_all(&locks).expect("create the lock directory");
    let state = build_test_app_state_with(db.clone(), repo_root, StateOverrides::default());
    let user = rg_db::ops::user_ops::create_user(
        &db,
        "two-servers",
        "two-servers@example.com",
        "unused",
        "Two Servers",
    )
    .await
    .expect("create the importer");
    let silent_since = Utc::now() - chrono::Duration::hours(3);
    let theirs = seed_import(&db, user.id, "two-servers", silent_since).await;
    let nobodys = seed_import(&db, user.id, "two-servers", silent_since).await;
    // Its worker may not have come to its lock yet.
    let new = seed_import(&db, user.id, "two-servers", Utc::now()).await;

    // The lock is on the open file, so this one stands for the other server's.
    let held = std::fs::File::create(locks.join(format!("import-{}.lock", theirs.id)))
        .expect("create the lock file of the import");
    held.try_lock().expect("nobody else has it");

    rg_http::recover_abandoned_imports(&state).await;
    assert_eq!(
        import_row(&db, theirs.id).await.status,
        "importing",
        "a server that started declared over what another one is importing"
    );
    assert_eq!(import_row(&db, new.id).await.status, "importing");
    let row = import_row(&db, nobodys.id).await;
    assert_eq!(row.status, "failed", "nobody is working on this one");
    assert!(row.error.is_some());

    drop(held);
    rg_http::recover_abandoned_imports(&state).await;
    assert_eq!(import_row(&db, theirs.id).await.status, "failed");
}
