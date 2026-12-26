//! Statements whose SQL a server database spells differently from SQLite.
//!
//! Both defects behind this file lived in statements every SQLite test ran and
//! only one server backend refused, so each test here honours
//! `PLOMBIR_GIT_TEST_DATABASE_URL` and runs in the PostgreSQL and MySQL smoke
//! jobs. Without the variable the same assertions run on a throwaway SQLite
//! file.

use rg_db::entities::repository;
use rg_db::ops::pipeline_ops;
use rg_db::sea_orm::{DatabaseConnection, NotSet, Set};

struct Fixture {
    db: DatabaseConnection,
    repo_id: i64,
    /// Holds the SQLite file for the test's lifetime; `None` on a server.
    _dir: Option<tempfile::TempDir>,
}

/// A migrated database with an account and a repository of its own. Names carry
/// a uuid, so repeated runs against one server database never meet.
async fn fixture() -> Fixture {
    let (url, dir) = match std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL") {
        Ok(url) if !url.is_empty() => (url, None),
        _ => {
            let dir = tempfile::tempdir().expect("create a directory for the SQLite file");
            let path = dir.path().join("dialects.db");
            (format!("sqlite://{}?mode=rwc", path.display()), Some(dir))
        }
    };
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to the test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let name = format!("dialect{}", &suffix[..10]);
    let user = rg_db::ops::user_ops::create_user(
        &db,
        &name,
        &format!("{name}@example.com"),
        "",
        "Dialects",
    )
    .await
    .expect("create the account the rows hang off");
    let now = chrono::Utc::now();
    let repo = rg_db::ops::repo_ops::create(
        &db,
        repository::ActiveModel {
            id: NotSet,
            owner_id: Set(user.id),
            name: Set(name),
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
    .expect("create the repository the rows hang off");
    Fixture {
        db,
        repo_id: repo.id,
        _dir: dir,
    }
}

/// A job's log is cut by the database: `substr` over the stored base, then the
/// appended chunks. PostgreSQL refused the statement outright, so every read
/// of a log answered 500 there (card_077b1aab471d).
#[tokio::test]
async fn a_job_log_is_read_in_pages_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let pipeline = pipeline_ops::create_pipeline(
        db,
        fixture.repo_id,
        "1111111111111111111111111111111111111111",
        "refs/heads/main",
        "push",
        None,
    )
    .await
    .expect("create a pipeline");
    let stage = pipeline_ops::create_stage(db, pipeline.id, "build", 0)
        .await
        .expect("create a stage");
    let job = pipeline_ops::create_job(
        db, stage.id, "build", "true", None, None, None, None, None, None, false, None, None, None,
    )
    .await
    .expect("create a job");
    let page = |offset: i64, limit: i64| async move {
        let slice = pipeline_ops::get_job_log_slice(db, job.id, offset, limit)
            .await
            .unwrap_or_else(|error| panic!("read log at {offset}+{limit}: {error:#}"))
            .expect("the job exists");
        assert_eq!(slice.stage_id, stage.id);
        (
            slice.content.unwrap_or_default(),
            slice.total_length.unwrap_or_default(),
        )
    };

    assert_eq!(page(0, 100).await, (String::new(), 0), "no log yet");

    // The stored base: offsets count characters, not bytes.
    pipeline_ops::update_job_log(db, job.id, "héllo wörld")
        .await
        .expect("store the base log");
    assert_eq!(page(0, 5).await, ("héllo".to_string(), 11));
    assert_eq!(page(5, 100).await, (" wörld".to_string(), 11));
    // How `rg_core::agent` asks for the length alone.
    assert_eq!(page(0, 0).await, (String::new(), 11));

    // A chunk appended behind the base, and a page that spans both.
    pipeline_ops::append_job_log(db, job.id, "終 done")
        .await
        .expect("append a chunk");
    assert_eq!(page(6, 7).await, ("wörld\n終".to_string(), 18));
    assert_eq!(page(12, 100).await, ("終 done".to_string(), 18));

    // The route admits any offset below `i64::MAX`. Past the end is an empty
    // page, not a number the backend's `substr` has no overload for.
    for offset in [18, i64::from(i32::MAX), 1 << 40, i64::MAX - 1] {
        assert_eq!(page(offset, 262_144).await, (String::new(), 18));
    }
}
