//! card_76d60cbcebca: a pipeline every job of which was skipped is `skipped`, and says
//! so in the transaction that ends its last job.

use super::*;

/// What a job came to, and whether it was allowed to fail.
type Job = (&'static str, bool);

const SKIPPED: Job = ("skipped", false);

/// A pipeline of `stages`, whose jobs have their statuses and nothing above them does.
/// The pipeline and its stages.
async fn graph(fixture: &Fixture, stages: &[&[Job]]) -> (i64, Vec<i64>) {
    let db = &fixture.db;
    let pipeline =
        pipeline_ops::create_pipeline(db, fixture.repo_id, "a1", "refs/heads/main", "push", None)
            .await
            .expect("create a pipeline");
    let mut ids = Vec::new();
    for (order, jobs) in (0..).zip(stages) {
        let stage = pipeline_ops::create_stage(db, pipeline.id, &format!("stage {order}"), order)
            .await
            .expect("create a stage");
        for (number, (status, may_fail)) in jobs.iter().enumerate() {
            let name = format!("job {number}");
            let job = pipeline_ops::create_job(
                db, stage.id, &name, "true", None, None, None, None, None, None, *may_fail, None,
                None, None,
            )
            .await
            .expect("create a job");
            pipeline_ops::update_job_result(db, job.id, status, None, None, None, None)
                .await
                .expect("write what the job came to");
        }
        ids.push(stage.id);
    }
    (pipeline.id, ids)
}

async fn status_of(db: &DatabaseConnection, pipeline_id: i64) -> String {
    pipeline_ops::get_pipeline(db, pipeline_id)
        .await
        .expect("read the pipeline")
        .expect("the pipeline")
        .status
}

#[tokio::test]
async fn a_published_pipeline_comes_to_what_its_jobs_did_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let ran = ("success", false);
    let cases: [(&[&[Job]], &str); 11] = [
        (&[&[SKIPPED]], "skipped"),
        (&[&[SKIPPED, SKIPPED], &[SKIPPED]], "skipped"),
        // A stage of no jobs says nothing.
        (&[&[], &[SKIPPED]], "skipped"),
        (&[&[]], "success"),
        (&[&[SKIPPED], &[ran]], "success"),
        (&[&[ran, SKIPPED]], "success"),
        (&[&[SKIPPED], &[("failed", true)]], "success"),
        (&[&[SKIPPED], &[("failed", false)]], "failed"),
        (&[&[SKIPPED], &[("canceled", false)]], "canceled"),
        (&[&[SKIPPED], &[("pending", false)]], "pending"),
        (&[&[SKIPPED], &[("manual", false)]], "manual"),
    ];
    for (stages, expected) in cases {
        let (pipeline, ids) = graph(&fixture, stages).await;
        let ended = pipeline_ops::settle_initial_graph(db, pipeline)
            .await
            .expect("settle the graph");
        assert_eq!(status_of(db, pipeline).await, expected, "{stages:?}");
        assert_eq!(
            ended.map(|ended| ended.status),
            (!pipeline_ops::is_active_pipeline_work(expected)).then(|| expected.to_string()),
            "{stages:?}"
        );
        if stages[0] == [SKIPPED] {
            let stage = pipeline_ops::get_stage_by_id(db, ids[0]).await;
            let stage = stage.expect("read the stage").expect("the stage");
            assert_eq!(stage.status, "success", "the next one begins: {stages:?}");
        }
        // Nobody is told of one end twice.
        let again = pipeline_ops::settle_initial_graph(db, pipeline)
            .await
            .expect("settle it again");
        assert_eq!(again, None, "{stages:?}");
        assert_eq!(status_of(db, pipeline).await, expected, "{stages:?}");
    }
}

/// The last job is skipped once its stage is reached: held until then, by the embedded
/// runner, or for a stage the runner skips whole.
#[tokio::test]
async fn the_last_job_that_is_skipped_ends_its_pipeline_as_skipped_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    for how in ["held", "embedded", "stage"] {
        for (before, expected) in [(SKIPPED, "skipped"), (("success", false), "success")] {
            let (pipeline, stages) = graph(&fixture, &[&[before], &[("pending", false)]]).await;
            let published = pipeline_ops::settle_initial_graph(db, pipeline).await;
            assert_eq!(published.expect("settle the graph"), None);
            let jobs = pipeline_ops::list_jobs_by_stage_without_logs(db, stages[1]).await;
            let mut job = jobs.expect("list the jobs").remove(0);
            let ended = match how {
                "held" => {
                    pipeline_job::Entity::update_many()
                        .col_expr(pipeline_job::Column::DeferredCondition, Expr::value("{}"))
                        .filter(pipeline_job::Column::Id.eq(job.id))
                        .exec(db)
                        .await
                        .expect("hold the job");
                    job.deferred_condition = Some("{}".to_string());
                    let log = "Skipped: not for this event.\n";
                    rg_db::ops::pipeline_condition_ops::settle_held_job(db, &job, "skipped", log)
                        .await
                        .expect("skip the job")
                        .map(|pipeline| pipeline.status)
                }
                "embedded" => {
                    pipeline_ops::finish_embedded_job(
                        db, pipeline, stages[1], job.id, "skipped", None, None, None,
                    )
                    .await
                    .expect("skip the job")
                    .pipeline_status
                }
                _ => {
                    pipeline_ops::skip_embedded_stage(db, pipeline, stages[1])
                        .await
                        .expect("skip the stage")
                        .pipeline_status
                }
            };
            assert_eq!(ended.as_deref(), Some(expected), "{how}");
            assert_eq!(status_of(db, pipeline).await, expected, "{how}");
        }
    }
}
