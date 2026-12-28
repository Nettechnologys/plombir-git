//! Which job logs are old enough to be deleted, and what is left of them
//! (card_d2d1294d9d26).
//!
//! Four databases have to pass these: SQLite in the ordinary run, the others from
//! `multi_backend_smoke`.

use chrono::{Duration, NaiveDateTime, Utc};
use rg_db::entities::{job_log_chunk, pipeline_job, pipeline_job_step, repository};
use rg_db::ops::ci_log_retention_ops::{
    chosen_days, due_logs, name_repositories, next_repository, remove_log, DueLog,
};
use rg_db::ops::{ci_retention_ops, pipeline_ops, pipeline_step_ops};
use rg_db::DatabaseConnection;
use sea_orm::sea_query::Expr;
use sea_orm::{ActiveModelTrait as _, ActiveValue::Set, ColumnTrait as _, EntityTrait as _};
use sea_orm::{PaginatorTrait as _, QueryFilter as _};

/// A repository of its own, so that a database other tests use does not matter.
struct Repository {
    db: DatabaseConnection,
    id: i64,
    stage: i64,
}

impl Repository {
    async fn new(db: &DatabaseConnection) -> Self {
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let owner = format!("logger{}", &suffix[..10]);
        let email = format!("{owner}@example.invalid");
        let owner = rg_db::ops::user_ops::create_user(db, &owner, &email, "", "Logger")
            .await
            .expect("create the owner")
            .id;
        let now = Utc::now();
        let repository = repository::ActiveModel {
            owner_id: Set(owner),
            name: Set("app".to_string()),
            is_private: Set(false),
            default_branch: Set("main".to_string()),
            stars_count: Set(0),
            forks_count: Set(0),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };
        let id = rg_db::ops::repo_ops::create(db, repository)
            .await
            .expect("create a repository")
            .id;
        let sha = "a".repeat(40);
        let main = "refs/heads/main";
        let pipeline = pipeline_ops::create_pipeline(db, id, &sha, main, "push", None)
            .await
            .expect("create a pipeline");
        let stage = pipeline_ops::create_stage(db, pipeline.id, "build", 0)
            .await
            .expect("create a stage")
            .id;
        Self {
            db: db.clone(),
            id,
            stage,
        }
    }

    /// A job in `status` that finished `days` ago.
    async fn job(&self, status: &str, days: i64) -> i64 {
        let job = pipeline_ops::create_job(
            &self.db, self.stage, "build", "true", None, None, None, None, None, None, false, None,
            None, None,
        )
        .await
        .expect("create a job");
        pipeline_job::Entity::update_many()
            .col_expr(pipeline_job::Column::Status, Expr::value(status))
            .col_expr(
                pipeline_job::Column::FinishedAt,
                Expr::value(Some(ago(days))),
            )
            .filter(pipeline_job::Column::Id.eq(job.id))
            .exec(&self.db)
            .await
            .expect("put the job into a state");
        job.id
    }

    async fn logged(&self, status: &str, days: i64) -> i64 {
        let job = self.job(status, days).await;
        for line in ["one", "two"] {
            pipeline_ops::append_job_log(&self.db, job, line)
                .await
                .expect("log something");
        }
        job
    }

    async fn step(&self, job: i64, log: Option<&str>) {
        pipeline_job_step::ActiveModel {
            job_id: Set(job),
            number: Set(1),
            name: Set("Compile".to_string()),
            status: Set("success".to_string()),
            log: Set(log.map(str::to_string)),
            ..Default::default()
        }
        .insert(&self.db)
        .await
        .expect("create a step");
    }

    async fn row(&self, job: i64) -> pipeline_job::Model {
        let row = pipeline_ops::get_job(&self.db, job).await.unwrap();
        row.expect("the job stays")
    }

    async fn content(&self, job: i64) -> String {
        let slice = pipeline_ops::get_job_log_slice(&self.db, job, 0, 1 << 20)
            .await
            .unwrap()
            .expect("the job");
        slice.content.unwrap_or_default()
    }

    async fn pieces(&self, job: i64) -> u64 {
        job_log_chunk::Entity::find()
            .filter(job_log_chunk::Column::JobId.eq(job))
            .count(&self.db)
            .await
            .unwrap()
    }

    /// What is due after a month, a page of two at a time.
    async fn due(&self) -> Vec<i64> {
        let mut found = Vec::new();
        let mut last: Option<DueLog> = None;
        loop {
            let page = due_logs(&self.db, self.id, ago(30), last, 2).await.unwrap();
            let Some(end) = page.last() else {
                return found;
            };
            last = Some(*end);
            found.extend(page.iter().map(|due| due.id));
        }
    }
}

fn ago(days: i64) -> NaiveDateTime {
    Utc::now().naive_utc() - Duration::days(days)
}

pub async fn old_job_logs_are_deleted(db: &DatabaseConnection) {
    a_repository_chooses_how_long_it_keeps_logs(db).await;
    only_logs_of_jobs_that_finished_long_ago_are_due(db).await;
    a_deleted_log_leaves_the_job(db).await;
    a_job_at_work_keeps_its_log(db).await;
    a_log_of_many_pieces_goes_altogether(db).await;
    jobs_are_found_by_repository(db).await;
}

async fn a_repository_chooses_how_long_it_keeps_logs(db: &DatabaseConnection) {
    let repo = Repository::new(db).await;
    let save = |days: Option<Option<i32>>| async move {
        let policy = ci_retention_ops::upsert_policy(db, None, repo.id, 30, 7, days).await;
        policy.unwrap().expect("a policy").is.log_retention_days
    };
    let chosen = || async { chosen_days(db).await.unwrap().get(&repo.id).copied() };

    let policy = ci_retention_ops::get_policy(db, repo.id).await.unwrap();
    assert_eq!(policy.log_retention_days, None);
    // Whoever does not know the setting changes nothing about it.
    assert_eq!(save(None).await, None);
    assert_eq!(chosen().await, None);
    assert_eq!(save(Some(Some(90))).await, Some(90));
    assert_eq!(save(None).await, Some(90));
    assert_eq!(chosen().await, Some(90));
    assert_eq!(save(Some(None)).await, None);
    assert_eq!(chosen().await, None);
}

async fn only_logs_of_jobs_that_finished_long_ago_are_due(db: &DatabaseConnection) {
    let repo = Repository::new(db).await;
    let other = Repository::new(db).await;
    other.logged("success", 40).await;

    let mut expected = Vec::new();
    for (days, status) in [
        (45, "success"),
        (44, "failed"),
        (43, "canceled"),
        (42, "skipped"),
    ] {
        expected.push(repo.logged(status, days).await);
    }
    // Its own log is empty, that of its step is not.
    let of_a_step = repo.job("success", 41).await;
    repo.step(of_a_step, Some("compiled")).await;
    expected.push(of_a_step);
    // Never had any.
    let silent = repo.job("skipped", 40).await;
    repo.step(silent, None).await;
    repo.logged("success", 29).await;
    for status in pipeline_ops::ACTIVE_WORK_STATUSES {
        repo.logged(status, 400).await;
    }

    assert_eq!(repo.due().await, expected);
}

async fn a_deleted_log_leaves_the_job(db: &DatabaseConnection) {
    let repo = Repository::new(db).await;
    let job = repo.logged("failed", 40).await;
    repo.step(job, Some("compiled")).await;
    assert_eq!(repo.content(job).await, "one\ntwo");
    let neighbour = repo.logged("failed", 40).await;

    // Not that old.
    assert!(!remove_log(db, job, ago(50), || false).await.unwrap());
    assert_eq!(repo.content(job).await, "one\ntwo");
    assert!(remove_log(db, job, ago(30), || false).await.unwrap());

    let row = repo.row(job).await;
    assert_eq!(row.status, "failed");
    assert!(row.finished_at.is_some());
    assert!(row.log_removed_at.is_some());
    assert_eq!(
        (row.log, row.log_length, row.log_kept, row.log_kept_bytes),
        (None, 0, 0, 0)
    );
    assert_eq!(repo.pieces(job).await, 0);
    let step = pipeline_step_ops::find_job_step(db, job, 1).await.unwrap();
    let step = step.expect("the step stays");
    assert_eq!((step.status.as_str(), step.log), ("success", None));
    let slice = pipeline_ops::get_job_log_slice(db, job, 0, 100)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(slice.log_removed_at, row.log_removed_at);
    let summary = pipeline_ops::get_job_summary(db, job)
        .await
        .unwrap()
        .unwrap();
    assert!(!summary.has_log);
    assert_eq!(summary.log_removed_at, row.log_removed_at);
    assert_eq!(repo.content(neighbour).await, "one\ntwo");

    // Two servers at once: one of them did it.
    assert!(!remove_log(db, job, ago(30), || false).await.unwrap());
    assert_eq!(repo.due().await, [neighbour]);

    // What comes for it now is late, and the log stays deleted.
    for text in ["late", ""] {
        let appended = pipeline_ops::append_job_log(db, job, text).await;
        let replaced = pipeline_ops::update_job_log(db, job, text).await;
        for refusal in [appended.unwrap_err(), replaced.unwrap_err()] {
            assert!(refusal.is::<pipeline_ops::LogIsDeleted>(), "{refusal:#}");
        }
    }
    let after = repo.row(job).await;
    assert_eq!(after.log_removed_at, row.log_removed_at);
    assert_eq!((after.log, after.log_length), (None, 0));
    assert_eq!(repo.pieces(job).await, 0);
    assert_eq!(repo.due().await, [neighbour]);
}

/// Whatever was true when the job was listed: it is asked again when its log goes.
async fn a_job_at_work_keeps_its_log(db: &DatabaseConnection) {
    let repo = Repository::new(db).await;
    for status in pipeline_ops::ACTIVE_WORK_STATUSES {
        let job = repo.logged(status, 400).await;
        assert!(
            !remove_log(db, job, ago(30), || false).await.unwrap(),
            "{status}"
        );
        assert_eq!(repo.content(job).await, "one\ntwo", "{status}");
        assert_eq!(repo.row(job).await.log_removed_at, None, "{status}");
    }
}

async fn a_log_of_many_pieces_goes_altogether(db: &DatabaseConnection) {
    let repo = Repository::new(db).await;
    // As many as go at once, one more, and several times as many.
    for pieces in [200, 201, 650] {
        let job = repo.job("success", 40).await;
        let rows = (0..pieces).map(|number| job_log_chunk::ActiveModel {
            job_id: Set(job),
            start_offset: Set(number),
            end_offset: Set(number + 1),
            content: Set("x".to_string()),
        });
        job_log_chunk::Entity::insert_many(rows)
            .exec_without_returning(db)
            .await
            .expect("write a long log");
        pipeline_job::Entity::update_many()
            .col_expr(pipeline_job::Column::LogLength, Expr::value(pieces))
            .filter(pipeline_job::Column::Id.eq(job))
            .exec(db)
            .await
            .unwrap();

        // A server that is told to stop leaves a shorter log, which is due again.
        if pieces == 650 {
            assert!(!remove_log(db, job, ago(30), || true).await.unwrap());
            let row = repo.row(job).await;
            assert_eq!((row.log_length, row.log_removed_at), (450, None));
            assert_eq!(repo.pieces(job).await, 450);
            assert_eq!(repo.due().await, [job]);
        }

        assert!(
            remove_log(db, job, ago(30), || false).await.unwrap(),
            "{pieces}"
        );
        assert_eq!(repo.pieces(job).await, 0, "{pieces}");
        assert_eq!(repo.row(job).await.log_length, 0, "{pieces}");
    }
}

async fn jobs_are_found_by_repository(db: &DatabaseConnection) {
    let (first, second) = (Repository::new(db).await, Repository::new(db).await);
    let old = first.logged("success", 40).await;
    second.logged("success", 40).await;
    assert_eq!(
        next_repository(db, first.id - 1).await.unwrap(),
        Some(first.id)
    );
    // Another test may have made one in between.
    let next = next_repository(db, first.id).await.unwrap();
    let next = next.expect("there is one more");
    assert!(first.id < next && next <= second.id, "{next}");
    assert_eq!(next_repository(db, i64::MAX - 1).await.unwrap(), None);

    // As a job that had finished before it was written down.
    pipeline_job::Entity::update_many()
        .col_expr(
            pipeline_job::Column::RepoId,
            Expr::value(Option::<i64>::None),
        )
        .filter(pipeline_job::Column::Id.eq(old))
        .exec(db)
        .await
        .unwrap();
    assert!(first.due().await.is_empty());
    name_repositories(db, Some(second.id), || false)
        .await
        .unwrap();
    assert!(first.due().await.is_empty());
    name_repositories(db, Some(first.id), || false)
        .await
        .unwrap();
    assert_eq!(first.due().await, [old]);
}
