//! Pipeline-scoped artifact queries (`list_by_pipeline`, `count_by_job`,
//! `existing_job_with_artifact_name`, `get_in_pipeline`) across SQLite,
//! PostgreSQL, MySQL and MariaDB.
//!
//! `PLOMBIR_GIT_TEST_DATABASE_URL` points the test at a server database; when
//! unset it runs against a temporary SQLite file.

use chrono::{Duration, Utc};
use rg_db::entities::repository;
use rg_db::ops::artifact_ops::Publication;
use rg_db::ops::{artifact_ops, pipeline_ops, repo_ops, user_ops};
use rg_db::sea_orm::{
    ActiveValue::{NotSet, Set},
    DatabaseConnection,
};

async fn setup() -> (DatabaseConnection, tempfile::TempDir) {
    let temp = tempfile::tempdir().expect("temp dir for sqlite");
    let url = match std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL") {
        Ok(url) if !url.is_empty() => url,
        _ => format!(
            "sqlite://{}?mode=rwc",
            temp.path().join("artifacts.db").display()
        ),
    };
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 4)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");
    (db, temp)
}

async fn seed_pipeline_with_jobs(
    db: &DatabaseConnection,
    repo_id: i64,
    job_names: &[&str],
) -> (i64, Vec<i64>) {
    let pipeline = pipeline_ops::create_pipeline(
        db,
        repo_id,
        "4444444444444444444444444444444444444444",
        "refs/heads/main",
        "push",
        None,
    )
    .await
    .expect("create pipeline");
    let stage = pipeline_ops::create_stage(db, pipeline.id, "build", 0)
        .await
        .expect("create stage");
    let mut job_ids = Vec::with_capacity(job_names.len());
    for name in job_names {
        let job = pipeline_ops::create_job(
            db, stage.id, name, name, None, None, None, None, None, None, false, None, None, None,
        )
        .await
        .expect("create job");
        job_ids.push(job.id);
    }
    (pipeline.id, job_ids)
}

#[tokio::test]
async fn pipeline_artifact_queries_scope_order_and_expiry_on_every_backend() {
    let (db, _temp) = setup().await;
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = format!("artq-{}", &suffix[..10]);
    let user = user_ops::create_user(
        &db,
        &owner,
        &format!("{owner}@example.invalid"),
        "",
        "Owner",
    )
    .await
    .expect("create user");
    let now = Utc::now();
    let repo = repo_ops::create(
        &db,
        repository::ActiveModel {
            id: NotSet,
            owner_id: Set(user.id),
            name: Set(owner.clone()),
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
    .expect("create repo");

    let (pipeline_a, jobs_a) = seed_pipeline_with_jobs(&db, repo.id, &["build-a", "build-b"]).await;
    let (job_a1, job_a2) = (jobs_a[0], jobs_a[1]);
    let (pipeline_b, jobs_b) = seed_pipeline_with_jobs(&db, repo.id, &["foreign"]).await;
    let job_b1 = jobs_b[0];

    let future = Some(now + Duration::days(7));
    let past = Some(now - Duration::hours(1));

    let first = artifact_ops::create_artifact(
        &db,
        job_a1,
        "SARIF file",
        "artifacts/p1/1.tar",
        10,
        Some("11".repeat(32)),
        future,
    )
    .await
    .expect("create first artifact");
    let second = artifact_ops::create_artifact(
        &db,
        job_a1,
        "SARIF file",
        "artifacts/p1/2.tar",
        20,
        Some("22".repeat(32)),
        None,
    )
    .await
    .expect("create second artifact in same job");
    let expired = artifact_ops::create_artifact(
        &db,
        job_a1,
        "expired-only",
        "artifacts/p1/expired.tar",
        5,
        None,
        past,
    )
    .await
    .expect("create expired artifact");
    let foreign = artifact_ops::create_artifact(
        &db,
        job_b1,
        "foreign-only",
        "artifacts/p2/foreign.tar",
        30,
        None,
        future,
    )
    .await
    .expect("create foreign pipeline artifact");

    // count_by_job counts only live (non-expired) rows owned by that job alone.
    assert_eq!(artifact_ops::count_by_job(&db, job_a1).await.unwrap(), 2);
    assert_eq!(artifact_ops::count_by_job(&db, job_a2).await.unwrap(), 0);
    assert_eq!(artifact_ops::count_by_job(&db, job_b1).await.unwrap(), 1);

    // list_by_pipeline excludes expired and foreign rows, and breaks timestamp ties by id DESC.
    let listed = artifact_ops::list_by_pipeline(&db, pipeline_a)
        .await
        .expect("list_by_pipeline");
    let listed_ids: Vec<i64> = listed.iter().map(|row| row.id).collect();
    assert_eq!(listed_ids, vec![second.id, first.id]);

    // Second upload in the same job (excluding its own row) sees the earlier
    // upload by that job; a unique artifact excluding itself returns None.
    assert_eq!(
        artifact_ops::existing_job_with_artifact_name(&db, pipeline_a, second.id, "SARIF file")
            .await
            .unwrap()
            .as_deref(),
        Some("build-a")
    );
    assert_eq!(
        artifact_ops::existing_job_with_artifact_name(&db, pipeline_b, foreign.id, "foreign-only")
            .await
            .unwrap(),
        None
    );
    // Another job in the same pipeline sees the earlier uploader's job name.
    assert_eq!(
        artifact_ops::existing_job_with_artifact_name(&db, pipeline_a, -1, "SARIF file")
            .await
            .unwrap()
            .as_deref(),
        Some("build-a")
    );
    // Expired artifacts and foreign pipelines do not trigger duplicate warnings.
    assert_eq!(
        artifact_ops::existing_job_with_artifact_name(&db, pipeline_a, -1, "expired-only")
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        artifact_ops::existing_job_with_artifact_name(&db, pipeline_a, -1, "foreign-only")
            .await
            .unwrap(),
        None
    );

    // get_in_pipeline admits only live rows belonging to that pipeline.
    assert_eq!(
        artifact_ops::get_in_pipeline(&db, pipeline_a, second.id)
            .await
            .unwrap()
            .map(|row| row.id),
        Some(second.id)
    );
    assert!(artifact_ops::get_in_pipeline(&db, pipeline_a, expired.id)
        .await
        .unwrap()
        .is_none());
    assert!(artifact_ops::get_in_pipeline(&db, pipeline_a, foreign.id)
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        artifact_ops::get_in_pipeline(&db, pipeline_b, foreign.id)
            .await
            .unwrap()
            .map(|row| row.id),
        Some(foreign.id)
    );

    // H2: handing an interrupted running job back to the queue expires its
    // prior-attempt artifacts in the same transaction, resetting count_by_job
    // to 0, hiding them from list/get/duplicate checks, and surfacing them to
    // list_expired — while a failed-but-settled job's artifacts stay live.
    assert!(
        pipeline_ops::start_job_if_active(&db, job_a1, Some(now.naive_utc()))
            .await
            .unwrap()
    );
    pipeline_ops::update_job_result(&db, job_b1, "failed", Some(1), None, None, None)
        .await
        .unwrap();
    let handed = pipeline_ops::hand_back_active_job(&db, job_a1)
        .await
        .unwrap();
    assert!(matches!(handed, pipeline_ops::HandBack::Queued));

    assert_eq!(artifact_ops::count_by_job(&db, job_a1).await.unwrap(), 0);
    assert!(artifact_ops::list_by_pipeline(&db, pipeline_a)
        .await
        .unwrap()
        .is_empty());
    assert!(artifact_ops::get_in_pipeline(&db, pipeline_a, second.id)
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        artifact_ops::existing_job_with_artifact_name(&db, pipeline_a, -1, "SARIF file")
            .await
            .unwrap(),
        None
    );
    let expired_ids: Vec<i64> = artifact_ops::list_expired(&db)
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.id)
        .collect();
    assert!(expired_ids.contains(&first.id) && expired_ids.contains(&second.id));
    // Failed-but-settled job_b1 keeps its artifact for downstream `if: always()`.
    assert_eq!(
        artifact_ops::get_in_pipeline(&db, pipeline_b, foreign.id)
            .await
            .unwrap()
            .map(|row| row.id),
        Some(foreign.id)
    );

    // Round 3 M4: list_expired_by_job returns the expired rows of job_a1 so
    // requeue cleanup can purge their blobs/rows immediately.
    let expired_for_a1: Vec<i64> = artifact_ops::list_expired_by_job(&db, job_a1)
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.id)
        .collect();
    assert!(
        expired_for_a1.contains(&first.id)
            && expired_for_a1.contains(&second.id)
            && expired_for_a1.contains(&expired.id),
        "{expired_for_a1:?}"
    );
    assert!(artifact_ops::list_expired_by_job(&db, job_b1)
        .await
        .unwrap()
        .is_empty());

    // Round 3 H2: `create_artifact_if_job_running` atomically checks
    // `status == 'running' AND attempt == expected_attempt` under row lock.
    use rg_db::entities::pipeline_job;
    use rg_db::sea_orm::{ColumnTrait, EntityTrait, QueryFilter, TransactionTrait};

    assert!(
        pipeline_ops::start_job_if_active(&db, job_a1, Some(now.naive_utc()))
            .await
            .unwrap()
    );
    let current_attempt = pipeline_ops::attempt_of_job(&db, job_a1).await.unwrap();

    // Two immediate publications at the same attempt both succeed (guards
    // MySQL/MariaDB CLIENT_FOUND_ROWS when `updated_at` falls in the same tick).
    let live1 = artifact_ops::create_artifact_if_job_running(
        &db,
        job_a1,
        current_attempt,
        "live-1",
        "artifacts/p1/live1.tar",
        12,
        None,
        future,
        128,
    )
    .await
    .unwrap();
    let Publication::Created(live1) = live1 else {
        panic!("running job at matching attempt must commit: {live1:?}")
    };
    let live2 = artifact_ops::create_artifact_if_job_running(
        &db,
        job_a1,
        current_attempt,
        "live-2",
        "artifacts/p1/live2.tar",
        12,
        None,
        future,
        128,
    )
    .await
    .unwrap();
    let Publication::Created(live2) = live2 else {
        panic!("second upload in same tick must commit: {live2:?}")
    };
    assert_ne!(live1.id, live2.id);

    // Wrong attempt is refused without inserting a row.
    let stale = artifact_ops::create_artifact_if_job_running(
        &db,
        job_a1,
        current_attempt - 1,
        "stale-attempt",
        "artifacts/p1/stale.tar",
        12,
        None,
        future,
        128,
    )
    .await
    .unwrap();
    assert!(matches!(stale, Publication::NotRunning), "{stale:?}");

    // Controlled concurrency race: hold the exclusive row lock on `job_a1` in
    // tx1, start `create_artifact_if_job_running` concurrently, transition
    // `job_a1` out of `running` inside tx1 and commit; the waiting artifact
    // insert must wake up, observe the changed status, and return
    // `NotRunning`.
    let tx_hold = db.begin().await.unwrap();
    let locked = pipeline_job::Entity::update_many()
        .filter(pipeline_job::Column::Id.eq(job_a1))
        .col_expr(
            pipeline_job::Column::Status,
            rg_db::sea_orm::sea_query::Expr::value("pending"),
        )
        .exec(&tx_hold)
        .await
        .unwrap();
    assert_eq!(locked.rows_affected, 1);

    let db_racer = db.clone();
    let racer = tokio::spawn(async move {
        artifact_ops::create_artifact_if_job_running(
            &db_racer,
            job_a1,
            current_attempt,
            "raced-after-requeue",
            "artifacts/p1/raced.tar",
            12,
            None,
            future,
            128,
        )
        .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    assert!(
        !racer.is_finished(),
        "artifact insert must block on the pipeline_job row lock while requeue tx is open"
    );
    tx_hold.commit().await.unwrap();
    let raced = racer.await.unwrap().unwrap();
    assert!(
        matches!(raced, Publication::NotRunning),
        "late artifact insert must see requeued status and commit no row: {raced:?}"
    );
    assert!(
        !artifact_ops::list_by_pipeline(&db, pipeline_a)
            .await
            .unwrap()
            .iter()
            .any(|row| row.name == "raced-after-requeue"),
        "raced artifact must not exist in pipeline"
    );

    // Two publications for the last place a job has: one takes it. What has
    // expired takes none.
    assert!(
        pipeline_ops::start_job_if_active(&db, job_a2, Some(now.naive_utc()))
            .await
            .unwrap()
    );
    let attempt = pipeline_ops::attempt_of_job(&db, job_a2).await.unwrap();
    let most = 128;
    let mut nth = 0;
    while artifact_ops::count_by_job(&db, job_a2).await.unwrap() < most - 1 {
        nth += 1;
        let (name, path) = (format!("n-{nth}"), format!("artifacts/p1/n-{nth}.tar"));
        artifact_ops::create_artifact(&db, job_a2, &name, &path, 1, None, future)
            .await
            .unwrap();
    }
    artifact_ops::create_artifact(&db, job_a2, "old", "artifacts/p1/old.tar", 1, None, past)
        .await
        .unwrap();
    let last = |name: &'static str| {
        let db = db.clone();
        tokio::spawn(async move {
            let path = format!("artifacts/p1/{name}.tar");
            artifact_ops::create_artifact_if_job_running(
                &db, job_a2, attempt, name, &path, 1, None, future, most,
            )
            .await
            .unwrap()
        })
    };
    let (one, other) = (last("last-1"), last("last-2"));
    let came_to = [one.await.unwrap(), other.await.unwrap()];
    let created = came_to
        .iter()
        .filter(|one| matches!(one, Publication::Created(_)))
        .count();
    let refused = came_to
        .iter()
        .filter(|one| matches!(one, Publication::TooMany))
        .count();
    assert_eq!((created, refused), (1, 1), "{came_to:?}");
    assert_eq!(artifact_ops::count_by_job(&db, job_a2).await.unwrap(), most);
}
