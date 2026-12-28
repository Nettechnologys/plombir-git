//! card_21a8aba84190: each workflow file is judged on its own, as on GitHub. One that
//! cannot be run is a failed job with its name and the reason, and the others run.

use std::collections::BTreeMap;

use rg_db::entities::pipeline_job;
use rg_db::ops::pipeline_ops;

use crate::runner::PipelineRunner;
use crate::step_model_tests::{publish_workflows_for, TestEvent};
use crate::{trigger_pipeline, CiNotifications, TriggerPipelineParams};

const GOOD: &str = r#"
on: [push, pull_request, merge_group, workflow_dispatch]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - run: echo tested
"#;

const RELEASE: &str = r#"
on: release
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: echo built
"#;

const REFUSED: &str = "CI configuration: release.yml";

struct Ran {
    db: rg_db::DatabaseConnection,
    repo_id: i64,
    pipeline: i64,
    temp: tempfile::TempDir,
}

impl Ran {
    /// What `files` leave of `event` once the runner is through with it.
    async fn of(files: &[(&str, &str)], event: TestEvent<'_>) -> anyhow::Result<Self> {
        let (db, pipeline, repo_id, temp) = publish_workflows_for(files, &[], event).await?;
        let ran = Self {
            db,
            repo_id,
            pipeline,
            temp,
        };
        ran.run(pipeline).await;
        Ok(ran)
    }

    async fn run(&self, pipeline: i64) {
        let repo_path = self.temp.path().join("step-owner/steps");
        let root = self.temp.path();
        let mut runner =
            PipelineRunner::new_local_only(self.db.clone(), root, &repo_path, pipeline);
        runner.set_repo_id(self.repo_id);
        runner.set_allow_host_runner(true);
        runner.run().await.unwrap();
    }

    async fn jobs(&self) -> BTreeMap<String, pipeline_job::Model> {
        let jobs = pipeline_ops::list_jobs_by_pipeline(&self.db, self.pipeline).await;
        let jobs = jobs.unwrap().into_iter();
        jobs.map(|job| (job.name.clone(), job)).collect()
    }

    /// The status of each job, and after them that of the pipeline.
    async fn statuses(&self) -> Vec<(String, String)> {
        let jobs = self.jobs().await.into_iter();
        let mut statuses: Vec<_> = jobs.map(|(name, job)| (name, job.status)).collect();
        let pipeline = pipeline_ops::get_pipeline(&self.db, self.pipeline).await;
        statuses.push(("pipeline".into(), pipeline.unwrap().unwrap().status));
        statuses
    }

    async fn log(&self, job: &str) -> String {
        let job = self.jobs().await.remove(job).unwrap();
        job.log.unwrap_or_default()
    }

    async fn trigger(
        &self,
        event: &str,
        schedule: Option<rg_core::ci::ScheduledRun<'_>>,
    ) -> anyhow::Result<i64> {
        let first = pipeline_ops::get_pipeline(&self.db, self.pipeline).await;
        let params = TriggerPipelineParams {
            db: &self.db,
            repo_root: self.temp.path(),
            repo_path: &self.temp.path().join("step-owner/steps"),
            repo_id: self.repo_id,
            commit_sha: &first.unwrap().unwrap().commit_sha,
            ref_name: "refs/heads/main",
            trigger_type: event,
            base_branch: None,
            head_branch: None,
            previous_sha: None,
            inputs: None,
            schedule,
            triggered_by: None,
            docker_enabled: false,
            external_runners: true,
            allow_host_runner: true,
            jwt_secret: Some("secret"),
            encryption_key: Some("secret"),
            external_url: None,
            by_hand: false,
        };
        trigger_pipeline(params, &CiNotifications::default()).await
    }
}

fn expected(jobs: &[(&str, &str)]) -> Vec<(String, String)> {
    let owned = |(name, status): &(&str, &str)| ((*name).to_owned(), (*status).to_owned());
    jobs.iter().map(owned).collect()
}

/// Whatever is wrong with the file, and wherever it is found: as it is parsed, as it
/// is translated, or only as its jobs are written.
#[tokio::test]
async fn a_refused_workflow_file_leaves_the_others_running() {
    let of_job =
        |rest: &str| format!("on: push\njobs:\n  build:\n    runs-on: ubuntu-latest\n{rest}");
    let steps = "    steps:\n      - run: echo built\n";
    let long = "x".repeat(300);
    let cases = [
        ("a trigger", RELEASE.to_owned(), "release"),
        ("no YAML", "on: push\njobs: [".to_owned(), "failed to parse"),
        (
            "a permission",
            format!("permissions: {{ contents: write }}\n{}", of_job(steps)),
            "contents",
        ),
        (
            "an action",
            of_job("    steps:\n      - uses: ./nowhere\n"),
            "nowhere",
        ),
        (
            "a call",
            "on: push\njobs:\n  build:\n    uses: ./.gitea/workflows/none.yml\n".to_owned(),
            "none.yml",
        ),
        (
            "a timeout",
            of_job(&format!("    timeout-minutes: 0\n{steps}")),
            "timeout",
        ),
        (
            "a condition",
            of_job(&format!("    if: nothing()\n{steps}")),
            "nothing",
        ),
        (
            "a group",
            format!("concurrency: '{long}'\n{}", of_job(steps)),
            "concurrency.group",
        ),
        (
            "a variant",
            of_job(&format!(
                "    strategy: {{ matrix: {{ os: [{long}] }} }}\n{steps}"
            )),
            "characters",
        ),
        (
            "a path of a variant",
            of_job(
                "    strategy: { matrix: { dir: [out, ../up] } }\n    steps:\n      \
                 - uses: actions/upload-artifact@v4\n        \
                 with: { path: '${{ matrix.dir }}' }\n",
            ),
            "../up",
        ),
    ];
    for (what, release, reason) in cases {
        // Before it and after it by name.
        let files = [
            ("ci.yml", GOOD),
            ("release.yml", release.as_str()),
            ("zeta.yml", GOOD),
        ];
        let ran = Ran::of(&files, TestEvent::on("push", None)).await;
        let ran = ran.unwrap_or_else(|error| panic!("{what}: {error:#}"));
        assert_eq!(
            ran.statuses().await,
            expected(&[
                (REFUSED, "failed"),
                ("ci/test", "success"),
                ("zeta/test", "success"),
                ("pipeline", "failed"),
            ]),
            "{what}: {}",
            ran.log(REFUSED).await
        );
        let log = ran.log(REFUSED).await;
        assert!(
            log.contains("release.yml") || log.contains("release/build"),
            "{what}: {log}"
        );
        assert!(log.contains(reason), "{what}: {log}");
    }
}

#[tokio::test]
async fn a_refused_workflow_file_is_shown_whatever_starts_the_others() {
    let files = [("ci.yml", GOOD), ("release.yml", RELEASE)];
    let shown = [
        (REFUSED, "failed"),
        ("ci/test", "success"),
        ("pipeline", "failed"),
    ];
    for event in ["push", "merge_group", "workflow_dispatch"] {
        let ran = Ran::of(&files, TestEvent::on(event, None)).await.unwrap();
        assert_eq!(ran.statuses().await, expected(&shown), "{event}");
        // Once more, as a retry of the run asks.
        let again = ran.trigger(event, None).await.unwrap();
        ran.run(again).await;
        let ran = Ran {
            pipeline: again,
            ..ran
        };
        assert_eq!(ran.statuses().await, expected(&shown), "{event}, again");
    }
    let event = TestEvent::pull_request("feature", "main");
    let ran = Ran::of(&files, event).await.unwrap();
    assert_eq!(ran.statuses().await, expected(&shown), "pull_request");
}

/// With nothing to run beside it, the file is refused as before.
#[tokio::test]
async fn refused_workflow_files_alone_are_refused_together() {
    let files = [
        ("release.yml", RELEASE),
        ("broken.yml", "on: push\njobs: ["),
    ];
    let refused = |error: anyhow::Error| {
        let error = error.downcast::<rg_core::error::InvalidRequest>().unwrap();
        assert!(error.message.contains("broken.yml"), "{error}");
        assert!(error.message.contains("release.yml"), "{error}");
    };
    let push = || TestEvent::on("push", None);
    refused(Ran::of(&files, push()).await.err().unwrap());
    // Nor does a file that sits this event out hide them.
    let idle = GOOD.replace(
        "[push, pull_request, merge_group, workflow_dispatch]",
        "pull_request",
    );
    let with_idle = [files[0], files[1], ("idle.yml", idle.as_str())];
    refused(Ran::of(&with_idle, push()).await.err().unwrap());
    // One that is refused only as its jobs are written.
    let late = "on: push\njobs:\n  build:\n    runs-on: ubuntu-latest\n    strategy: { matrix: \
                { dir: [../up] } }\n    steps:\n      - uses: actions/upload-artifact@v4\n        \
                with: { path: '${{ matrix.dir }}' }\n";
    let with_late = [files[0], files[1], ("late.yml", late)];
    refused(Ran::of(&with_late, push()).await.err().unwrap());
}

/// A tick is for one file.
#[tokio::test]
async fn a_tick_shows_no_refusal_but_that_of_its_own_file() {
    let nightly = GOOD.replace(
        "[push, pull_request, merge_group, workflow_dispatch]",
        "{ push: {}, schedule: [{ cron: '0 3 * * *' }] }",
    );
    let files = [("nightly.yml", nightly.as_str()), ("release.yml", RELEASE)];
    let ran = Ran::of(&files, TestEvent::on("push", None)).await.unwrap();
    let tick = |workflow| rg_core::ci::ScheduledRun {
        workflow,
        cron: "0 3 * * *",
    };
    let pipeline = ran.trigger("schedule", Some(tick("nightly.yml"))).await;
    let pipeline = pipeline.unwrap();
    ran.run(pipeline).await;
    let error = ran.trigger("schedule", Some(tick("release.yml"))).await;
    let error = format!("{:#}", error.unwrap_err());
    assert!(error.contains("release.yml"), "{error}");
    let ran = Ran { pipeline, ..ran };
    assert_eq!(
        ran.statuses().await,
        expected(&[("nightly/test", "success"), ("pipeline", "success")])
    );
}

/// The caller of a refused file is refused for it, and nobody else.
#[tokio::test]
async fn a_call_of_a_refused_workflow_file_refuses_its_caller_alone() {
    let caller = "on: push\njobs:\n  call:\n    uses: ./.gitea/workflows/release.yml\n";
    let called = "on: workflow_call\njobs: [";
    let files = [
        ("caller.yml", caller),
        ("ci.yml", GOOD),
        ("release.yml", called),
    ];
    let ran = Ran::of(&files, TestEvent::on("push", None)).await.unwrap();
    assert_eq!(
        ran.statuses().await,
        expected(&[
            ("CI configuration: caller.yml", "failed"),
            (REFUSED, "failed"),
            ("ci/test", "success"),
            ("pipeline", "failed"),
        ])
    );
    let log = ran.log("CI configuration: caller.yml").await;
    assert!(log.contains("release.yml"), "{log}");
}

/// What a refused file says of the run is not said: neither the group it would have
/// joined nor the name of the run.
#[tokio::test]
async fn a_refused_workflow_file_has_no_say_in_the_run() {
    let release = "on: push\nrun-name: Release\nconcurrency: release\njobs:\n  build:\n    \
                   runs-on: ubuntu-latest\n    strategy: { matrix: { dir: [../up] } }\n    \
                   steps:\n      - uses: actions/upload-artifact@v4\n        \
                   with: { path: '${{ matrix.dir }}' }\n";
    let files = [("ci.yml", GOOD), ("release.yml", release)];
    let ran = Ran::of(&files, TestEvent::on("push", None)).await.unwrap();
    let pipeline = pipeline_ops::get_pipeline(&ran.db, ran.pipeline).await;
    let pipeline = pipeline.unwrap().unwrap();
    assert_eq!(
        (pipeline.concurrency_group, pipeline.run_name),
        (None, None)
    );
    assert_eq!(ran.statuses().await[0], (REFUSED.into(), "failed".into()));
}

/// Two files whose jobs have the same names: neither is left out without a word.
#[tokio::test]
async fn of_two_workflow_files_of_one_name_the_second_is_refused() {
    let files = [("ci.yaml", GOOD), ("ci.yml", GOOD)];
    let ran = Ran::of(&files, TestEvent::on("push", None)).await.unwrap();
    assert_eq!(
        ran.statuses().await,
        expected(&[
            ("CI configuration: ci.yml", "failed"),
            ("ci/test", "success"),
            ("pipeline", "failed"),
        ])
    );
}

/// A refused file does not pass for one whose checks passed.
#[tokio::test]
async fn a_refused_workflow_file_holds_a_protected_branch() {
    use rg_core::branch_protection::service::{check_merge_allowed, create_protection};
    use sea_orm::{ActiveModelTrait as _, Set};

    for (release, may_merge) in [(GOOD, true), (RELEASE, false)] {
        let files = [("ci.yml", GOOD), ("release.yml", release)];
        let event = TestEvent::pull_request("feature", "main");
        let ran = Ran::of(&files, event).await.unwrap();
        let pipeline = pipeline_ops::get_pipeline(&ran.db, ran.pipeline).await;
        let pipeline = pipeline.unwrap().unwrap();
        let author = pipeline.triggered_by.unwrap();
        let now = chrono::Utc::now();
        let pull_request = rg_db::entities::pull_request::ActiveModel {
            repo_id: Set(ran.repo_id),
            number: Set(1),
            title: Set("gated".to_owned()),
            state: Set("open".to_owned()),
            is_draft: Set(false),
            auto_merge_enabled: Set(false),
            author_id: Set(author),
            head_branch: Set("feature".to_owned()),
            base_branch: Set("main".to_owned()),
            head_sha: Set(Some(pipeline.commit_sha)),
            head_is_external: Set(false),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };
        let pull_request = pull_request.insert(&ran.db).await.unwrap();
        let checks = vec!["ci/test".to_owned(), "release/test".to_owned()];
        create_protection(
            &ran.db,
            None,
            "step-owner",
            "steps",
            "main".to_owned(),
            true,
            true,
            Some(checks),
            false,
            None,
            true,
            false,
            None,
        )
        .await
        .unwrap();
        let root = ran.temp.path();
        let allowed =
            check_merge_allowed(&ran.db, root, ran.repo_id, "main", pull_request.id).await;
        assert_eq!(allowed.is_ok(), may_merge, "{allowed:?}");
        // Nothing carries the name of a job of the file.
        assert_eq!(ran.jobs().await.contains_key("release/test"), may_merge);
    }
}

/// The forms of the other files stay, and one that is asked for by name of an input
/// only a refused file could have says so.
#[tokio::test]
async fn a_refused_workflow_file_leaves_the_forms_of_the_others() {
    let deploy = "on: { workflow_dispatch: { inputs: { place: { type: string } } } }\njobs:\n  \
                  deploy:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo there\n";
    let files = [("deploy.yml", deploy), ("release.yml", RELEASE)];
    let given = [("place", "here")];
    let event = TestEvent::on("workflow_dispatch", Some(&given));
    let ran = Ran::of(&files, event).await.unwrap();
    let pipeline = pipeline_ops::get_pipeline(&ran.db, ran.pipeline).await;
    let commit = pipeline.unwrap().unwrap().commit_sha;
    let repo_path = ran.temp.path().join("step-owner/steps");
    let schema = crate::workflow_dispatch_schema(&repo_path, &commit).unwrap();
    let paths: Vec<&str> = schema
        .workflows
        .iter()
        .map(|form| form.path.as_str())
        .collect();
    assert_eq!(paths, [".gitea/workflows/deploy.yml"]);

    let given = [("other", "here")];
    let event = TestEvent::on("workflow_dispatch", Some(&given));
    let error = Ran::of(&files, event).await.err().unwrap();
    let error = format!("{error:#}");
    assert!(
        error.contains("other") && error.contains("release.yml"),
        "{error}"
    );
}
