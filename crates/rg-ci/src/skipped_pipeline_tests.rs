//! card_76d60cbcebca: a pipeline that ran nothing says so. It was a `success`, and a
//! branch that asks for a green pipeline let such a merge through.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use rg_db::ops::pipeline_ops;

use crate::runner::PipelineRunner;
use crate::step_model_tests::{publish_workflows_for, TestEvent};
use crate::{trigger_pipeline, CiNotifications, TriggerPipelineParams};

/// The workflow of issue #142: its one job is for pull requests.
const FOR_PULL_REQUESTS: &str = "on: [push, pull_request]\njobs:\n  test:\n    if: github.event_name == 'pull_request'\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo tested\n";

/// The second job is skipped for the first, once its own stage is reached.
const LATER: &str = "on: push\njobs:\n  probe:\n    if: github.event_name == 'pull_request'\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo probed\n  after:\n    needs: probe\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo after\n";

struct Stand {
    db: rg_db::DatabaseConnection,
    repo_id: i64,
    first: i64,
    temp: tempfile::TempDir,
}

impl Stand {
    async fn publish(files: &[(&str, &str)]) -> Self {
        let (db, first, repo_id, temp) =
            publish_workflows_for(files, &[], TestEvent::on("push", None))
                .await
                .expect("the workflows publish a pipeline");
        Self {
            db,
            repo_id,
            first,
            temp,
        }
    }

    fn repo_path(&self) -> std::path::PathBuf {
        self.temp.path().join("step-owner/steps")
    }

    /// What the embedded runner makes of `pipeline`.
    async fn run(&self, pipeline: i64) {
        let mut runner = PipelineRunner::new_local_only(
            self.db.clone(),
            self.temp.path(),
            &self.repo_path(),
            pipeline,
        );
        runner.set_repo_id(self.repo_id);
        runner.set_allow_host_runner(true);
        runner.run().await.unwrap();
    }

    /// The same push once more, on a server whose jobs external runners take.
    async fn push_again(&self) -> i64 {
        let first = self.pipeline(self.first).await;
        let params = TriggerPipelineParams {
            db: &self.db,
            repo_root: self.temp.path(),
            repo_path: &self.repo_path(),
            repo_id: self.repo_id,
            commit_sha: &first.commit_sha,
            ref_name: "refs/heads/main",
            trigger_type: "push",
            event_action: None,
            base_branch: None,
            head_branch: None,
            previous_sha: None,
            inputs: None,
            schedule: None,
            triggered_by: None,
            docker_enabled: false,
            external_runners: true,
            allow_host_runner: true,
            jwt_secret: Some("secret"),
            encryption_key: Some("secret"),
            external_url: None,
            by_hand: false,
        };
        trigger_pipeline(params, &CiNotifications::default())
            .await
            .unwrap()
    }

    async fn pipeline(&self, id: i64) -> rg_db::entities::pipeline::Model {
        let pipeline = pipeline_ops::get_pipeline(&self.db, id).await;
        pipeline.unwrap().expect("the pipeline")
    }

    async fn jobs(&self, id: i64) -> BTreeMap<String, String> {
        let jobs = pipeline_ops::list_jobs_by_pipeline(&self.db, id).await;
        let jobs = jobs.unwrap().into_iter();
        jobs.map(|job| (job.name, job.status)).collect()
    }
}

#[tokio::test]
async fn a_pipeline_is_skipped_when_every_job_of_it_was() {
    let variants = "on: push\njobs:\n  test:\n    if: github.event_name == 'pull_request'\n    strategy:\n      matrix:\n        n: [1, 2]\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo tested\n";
    let beside = |rest: &str| {
        format!(
            "{FOR_PULL_REQUESTS}  beside:\n    runs-on: ubuntu-latest\n{rest}    steps:\n      - run: {}\n",
            if rest.is_empty() { "echo ran" } else { "exit 1" }
        )
    };
    // It waits for the skipped one, and asks to run all the same.
    let in_the_end = LATER.replace("    needs: probe\n", "    needs: probe\n    if: always()\n");
    let passes = "on: push\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo tested\n";
    let refused = "on: push\njobs: [";
    let (one_ran, one_may_fail) = (beside(""), beside("    continue-on-error: true\n"));
    type Files<'a> = &'a [(&'a str, &'a str)];
    let cases: [(&str, Files<'_>, &str); 9] = [
        ("of the issue", &[("ci.yml", FOR_PULL_REQUESTS)], "skipped"),
        ("later", &[("ci.yml", LATER)], "skipped"),
        ("a matrix", &[("ci.yml", variants)], "skipped"),
        (
            "two files",
            &[("ci.yml", FOR_PULL_REQUESTS), ("more.yml", LATER)],
            "skipped",
        ),
        ("one that ran", &[("ci.yml", &one_ran)], "success"),
        (
            "one that ran after a skipped stage",
            &[("ci.yml", &in_the_end)],
            "success",
        ),
        // It failed and was allowed to, so it did run.
        ("one that may fail", &[("ci.yml", &one_may_fail)], "success"),
        (
            "a file that ran",
            &[("ci.yml", passes), ("other.yml", FOR_PULL_REQUESTS)],
            "success",
        ),
        (
            "a refused file",
            &[("ci.yml", FOR_PULL_REQUESTS), ("release.yml", refused)],
            "failed",
        ),
    ];
    for (what, files, expected) in cases {
        let stand = Stand::publish(files).await;
        stand.run(stand.first).await;
        let pipeline = stand.pipeline(stand.first).await;
        let jobs = stand.jobs(stand.first).await;
        assert_eq!(pipeline.status, expected, "{what}: {jobs:?}");
        assert!(pipeline.finished_at.is_some(), "{what}");
        if expected != "skipped" {
            continue;
        }
        assert!(
            jobs.values().all(|status| status == "skipped"),
            "{what}: {jobs:?}"
        );
        // The stage after a skipped one begins only because that is a success.
        let stages = pipeline_ops::list_stages_by_pipeline(&stand.db, stand.first).await;
        for stage in stages.unwrap() {
            assert_eq!(stage.status, "success", "{what}");
        }
    }
}

/// Whether it ends as it is published or by the runner, whoever listens is told once.
#[tokio::test]
async fn the_end_of_a_skipped_pipeline_is_told_and_counted_once() {
    if crate::isolated_observer_test(
        "skipped_pipeline_tests::the_end_of_a_skipped_pipeline_is_told_and_counted_once",
    ) {
        return;
    }
    static FINISHED: Mutex<Vec<String>> = Mutex::new(Vec::new());
    fn observe(status: &str) {
        FINISHED.lock().unwrap().push(status.to_string());
    }
    rg_core::metrics_hook::set_ci_pipeline_finished_observer(observe);

    for (what, workflow, ends_as_published) in [
        ("as it is published", FOR_PULL_REQUESTS, true),
        ("by the runner", LATER, false),
    ] {
        let stand = Stand::publish(&[("ci.yml", workflow)]).await;
        stand.run(stand.first).await;
        let hook = rg_core::webhook::service::create_webhook(
            &stand.db,
            None,
            stand.repo_id,
            &rg_core::webhook::service::CreateWebhookRequest {
                url: "https://hooks.example.invalid/ci".to_string(),
                content_type: None,
                secret: None,
                active: Some(true),
                events: vec!["ci.status".to_string()],
            },
            "test-encryption-key",
            rg_core::webhook::transport::WebhookTransportPolicy::default(),
        )
        .await
        .unwrap();
        // That of the first pipeline is told without being waited for.
        until(|| async { !FINISHED.lock().unwrap().is_empty() }).await;
        FINISHED.lock().unwrap().clear();

        let pipeline = stand.push_again().await;
        let status = stand.pipeline(pipeline).await.status;
        assert_eq!(status == "skipped", ends_as_published, "{what}: {status}");
        // A runner comes to it in any case, and finds nothing to do the second time.
        stand.run(pipeline).await;
        stand.run(pipeline).await;

        // Of this pipeline: the hook may be there in time for the end of the first one,
        // whose delivery nobody waits for.
        let told = || async {
            let sent = rg_core::webhook::service::list_deliveries(&stand.db, hook.id).await;
            sent.unwrap()
                .into_iter()
                .map(|sent| {
                    let body = sent.request_payload.expect("a body");
                    let body: serde_json::Value = serde_json::from_str(&body).unwrap();
                    (body["pipeline_id"].as_i64(), body["status"].clone())
                })
                .filter(|(told_of, _)| *told_of == Some(pipeline))
                .collect::<Vec<_>>()
        };
        until(|| async { !told().await.is_empty() }).await;
        // Long enough for a second one, were there any.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            told().await,
            [(Some(pipeline), serde_json::json!("skipped"))],
            "{what}"
        );
        assert_eq!(*FINISHED.lock().unwrap(), ["skipped"], "{what}");
        FINISHED.lock().unwrap().clear();
    }
}

async fn until<F: std::future::Future<Output = bool>>(so: impl Fn() -> F) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while !so().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("nobody was told");
}
