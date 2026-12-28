//! card_1ef6c4e9e8cf: a job is taken, run and ended without its log being read.
//!
//! A log may be megabytes, and a runner asks about its job many times. On SQLite the
//! logs here cannot be read as text, so a statement that asks for one fails.

use rg_db::entities::pipeline_job;
use rg_db::ops::pipeline_ops::FinishRunnerJobTransition;

use super::*;

struct Graph {
    pipeline_id: i64,
    /// A matrix of two jobs that fails fast, and a stage of one after it.
    stages: [i64; 2],
    jobs: [i64; 3],
}

async fn graph(fixture: &Fixture) -> Graph {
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
    let mut stages = [0; 2];
    for (order, stage) in (0..).zip(&mut stages) {
        *stage = pipeline_ops::create_stage(db, pipeline.id, &format!("stage {order}"), order)
            .await
            .expect("create a stage")
            .id;
    }
    let mut jobs = [0; 3];
    for (job, (stage, name)) in
        jobs.iter_mut()
            .zip([(stages[0], "one"), (stages[0], "two"), (stages[1], "after")])
    {
        *job = pipeline_ops::create_job(
            db, stage, name, "true", None, None, None, None, None, None, false, None, None, None,
        )
        .await
        .expect("create a job")
        .id;
    }
    pipeline_job::Entity::update_many()
        .col_expr(pipeline_job::Column::MatrixGroup, Expr::value("matrix"))
        .col_expr(pipeline_job::Column::MatrixFailFast, Expr::value(true))
        .filter(pipeline_job::Column::StageId.eq(stages[0]))
        .exec(db)
        .await
        .expect("make a matrix of the first stage");
    let graph = Graph {
        pipeline_id: pipeline.id,
        stages,
        jobs,
    };
    graph.write_logs(db).await;
    graph
}

impl Graph {
    async fn write_logs(&self, db: &DatabaseConnection) {
        let log = match db.get_database_backend() {
            DatabaseBackend::Sqlite => "X'FF'",
            _ => "'a log'",
        };
        for job in self.jobs {
            let written = db
                .execute_unprepared(&format!(
                    "UPDATE pipeline_jobs SET log = {log} WHERE id = {job}"
                ))
                .await
                .expect("write a log");
            assert_eq!(written.rows_affected(), 1);
        }
    }

    async fn statuses(&self, db: &DatabaseConnection) -> Vec<(String, String)> {
        let mut statuses = pipeline_ops::job_names_and_statuses(db, self.pipeline_id)
            .await
            .expect("read the statuses");
        statuses.sort();
        statuses
    }
}

fn statuses(after: &str, one: &str, two: &str) -> Vec<(String, String)> {
    [("after", after), ("one", one), ("two", two)]
        .map(|(name, status)| (name.to_string(), status.to_string()))
        .into()
}

#[tokio::test]
async fn a_job_read_without_its_log_is_otherwise_the_same_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let graph = graph(&fixture).await;
    // It stands in the place of the last one, so behind the one written after it.
    pipeline_job::Entity::update_many()
        .col_expr(
            pipeline_job::Column::InPlaceOf,
            Expr::value(Some(graph.jobs[2])),
        )
        .filter(pipeline_job::Column::Id.eq(graph.jobs[0]))
        .exec(db)
        .await
        .expect("move a job");
    let mut whole = Vec::new();
    for job in graph.jobs {
        pipeline_ops::update_job_log(db, job, "a log")
            .await
            .expect("write a log that can be read");
        let mut job = pipeline_ops::get_job(db, job)
            .await
            .expect("read a job")
            .expect("the job");
        assert_eq!(job.log.take().as_deref(), Some("a log"));
        whole.push(job);
    }

    for job in &whole {
        let read = pipeline_ops::get_job_without_log(db, job.id).await;
        assert_eq!(read.expect("read a job").as_ref(), Some(job));
    }
    whole.swap(0, 1);
    let listed = pipeline_ops::list_jobs_by_pipeline_without_logs(db, graph.pipeline_id)
        .await
        .expect("list the jobs of a pipeline");
    assert_eq!(listed, whole);
    let listed = pipeline_ops::list_jobs_by_stage_without_logs(db, graph.stages[0])
        .await
        .expect("list the jobs of a stage");
    assert_eq!(listed, whole[..2]);
}

#[tokio::test]
async fn a_registered_runner_takes_and_ends_a_job_without_its_log_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let graph = graph(&fixture).await;
    let (runner, _) =
        runner_ops::register_runner(db, None, fixture.repo_id, "takes", "[]", None, None, None)
            .await
            .expect("register a runner");

    let first = pipeline_ops::find_pending_job_matching_labels(db, fixture.repo_id, &[])
        .await
        .expect("look for a job")
        .expect("a job waits");
    assert_eq!((first.id, first.log), (graph.jobs[0], None));
    assert!(pipeline_ops::assign_job(db, first.id, runner.id)
        .await
        .expect("take it"));
    let open = pipeline_ops::open_jobs_of_runner(db, runner.id, None)
        .await
        .expect("read what the runner has");
    let [job] = &open[..] else {
        panic!("one job was taken: {open:?}");
    };
    assert_eq!((job.id, &job.log), (graph.jobs[0], &None));
    let now = chrono::Utc::now().naive_utc();
    assert!(pipeline_ops::start_runner_job(db, job, now)
        .await
        .expect("start it"));
    let proven = pipeline_ops::finalize_ci_job_token_job(db, job.id)
        .await
        .expect("prove its token")
        .expect("it is running");
    assert_eq!((proven.id, proven.log), (job.id, None));

    let ended: FinishRunnerJobTransition =
        pipeline_ops::finish_runner_job(db, runner.id, job, "failed", Some(1), None, Some(now))
            .await
            .expect("end it");
    assert!(ended.job_completed_now);
    assert_eq!(
        graph.statuses(db).await,
        statuses("skipped", "failed", "canceled")
    );
}

#[tokio::test]
async fn the_embedded_runner_ends_a_job_and_skips_a_stage_without_a_log_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let graph = graph(&fixture).await;
    assert!(!pipeline_ops::stage_runs_after_failure(db, graph.stages[1])
        .await
        .expect("ask what the stage waits for"));
    let skipped = pipeline_ops::skip_embedded_stage(db, graph.pipeline_id, graph.stages[1]).await;
    skipped.expect("skip a stage");
    assert!(pipeline_ops::start_job_if_active(db, graph.jobs[0], None)
        .await
        .expect("start a job"));
    let ended = pipeline_ops::finish_embedded_job(
        db,
        graph.pipeline_id,
        graph.stages[0],
        graph.jobs[0],
        "failed",
        Some(1),
        None,
        None,
    )
    .await;
    ended.expect("end it");
    assert_eq!(
        graph.statuses(db).await,
        statuses("skipped", "failed", "canceled")
    );
}

#[tokio::test]
async fn the_result_of_a_job_that_is_gone_is_an_error_on_every_backend() {
    let fixture = fixture().await;
    let error =
        pipeline_ops::update_job_result(&fixture.db, i64::MAX, "failed", None, None, None, None)
            .await
            .expect_err("there is no such job");
    assert_eq!(error.to_string(), format!("job {} not found", i64::MAX));
}

/// MySQL can count the rows an update changed instead of the rows it found, and the
/// second of two equal results within a second changes none. The job is there all the
/// same.
#[tokio::test]
async fn the_same_result_twice_is_no_error_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let graph = graph(&fixture).await;
    let at = Some(chrono::Utc::now().naive_utc());
    // Two of them fall into one second, wherever in it the first one comes.
    for _ in 0..3 {
        pipeline_ops::update_job_result(db, graph.jobs[0], "success", Some(0), None, at, at)
            .await
            .expect("write the result");
    }
}
