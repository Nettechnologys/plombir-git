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

const MISSPELT: &str = r#"
on: pusj
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: echo built
"#;

/// GitHub starts it, and nothing here does.
const RELEASE: &str = r#"
on:
  deployment:
    types: [created]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - run: echo published
"#;

const REFUSED: &str = "CI configuration: release.yml";

pub(super) struct Ran {
    pub(super) db: rg_db::DatabaseConnection,
    repo_id: i64,
    pub(super) pipeline: i64,
    temp: tempfile::TempDir,
}

impl Ran {
    /// What `files` leave of `event` once the runner is through with it.
    pub(super) async fn of(files: &[(&str, &str)], event: TestEvent<'_>) -> anyhow::Result<Self> {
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

    pub(super) async fn jobs(&self) -> BTreeMap<String, pipeline_job::Model> {
        let jobs = pipeline_ops::list_jobs_by_pipeline(&self.db, self.pipeline).await;
        let jobs = jobs.unwrap().into_iter();
        jobs.map(|job| (job.name.clone(), job)).collect()
    }

    /// The status of each job, and after them that of the pipeline.
    pub(super) async fn statuses(&self) -> Vec<(String, String)> {
        let jobs = self.jobs().await.into_iter();
        let mut statuses: Vec<_> = jobs.map(|(name, job)| (name, job.status)).collect();
        let pipeline = pipeline_ops::get_pipeline(&self.db, self.pipeline).await;
        statuses.push(("pipeline".into(), pipeline.unwrap().unwrap().status));
        statuses
    }

    pub(super) async fn log(&self, job: &str) -> String {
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
            event_action: None,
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

pub(super) fn expected(jobs: &[(&str, &str)]) -> Vec<(String, String)> {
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
        ("a trigger", MISSPELT.to_owned(), "pusj"),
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
    let files = [("ci.yml", GOOD), ("release.yml", MISSPELT)];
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
        ("release.yml", MISSPELT),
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
    let files = [("nightly.yml", nightly.as_str()), ("release.yml", MISSPELT)];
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

    let both: &[&str] = &["ci/test", "release/test"];
    let cases = [
        (GOOD, both, true),
        (MISSPELT, both, false),
        (MISSPELT, &both[..1], false),
        // Nothing of it ran, and nothing of it failed.
        (RELEASE, both, false),
        (RELEASE, &both[..1], true),
    ];
    for (release, checks, may_merge) in cases {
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
        let checks: Vec<String> = checks.iter().map(|&name| name.to_owned()).collect();
        create_protection(
            &ran.db,
            None,
            ran.repo_id,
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
        assert_eq!(allowed.is_ok(), may_merge, "{release}{allowed:?}");
        // Nothing carries the name of a job of the file.
        let has_run = ran.jobs().await.contains_key("release/test");
        assert_eq!(has_run, release == GOOD);
    }
}

/// The forms of the other files stay, and one that is asked for by name of an input
/// only a refused file could have says so.
#[tokio::test]
async fn a_refused_workflow_file_leaves_the_forms_of_the_others() {
    let deploy = "on: { workflow_dispatch: { inputs: { place: { type: string } } } }\njobs:\n  \
                  deploy:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo there\n";
    let files = [("deploy.yml", deploy), ("release.yml", MISSPELT)];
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

/// A file for an event that GitHub has and nothing here emits is told of, and is no
/// failure.
#[tokio::test]
async fn a_workflow_file_for_an_event_without_a_source_is_skipped() {
    let files = [("ci.yml", GOOD), ("release.yml", RELEASE)];
    let shown = [
        (REFUSED, "skipped"),
        ("ci/test", "success"),
        ("pipeline", "success"),
    ];
    for event in ["push", "merge_group", "workflow_dispatch"] {
        let ran = Ran::of(&files, TestEvent::on(event, None)).await.unwrap();
        assert_eq!(ran.statuses().await, expected(&shown), "{event}");
        let log = ran.log(REFUSED).await;
        for said in ["release.yml does not run", "for deployment.", "push"] {
            assert!(log.contains(said), "{said}: {log}");
        }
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

    // One that is refused fails the pipeline all the same.
    let with_refused = [files[0], files[1], ("typo.yml", MISSPELT)];
    let ran = Ran::of(&with_refused, TestEvent::on("push", None)).await;
    assert_eq!(
        ran.unwrap().statuses().await,
        expected(&[
            (REFUSED, "skipped"),
            ("CI configuration: typo.yml", "failed"),
            ("ci/test", "success"),
            ("pipeline", "failed"),
        ])
    );
}

/// By itself it makes no pipeline of every push. Who asks for a run is told why
/// there is none.
#[tokio::test]
async fn a_workflow_file_for_an_event_without_a_source_makes_no_pipeline() {
    for event in ["push", "merge_group", "workflow_dispatch"] {
        let ran = Ran::of(&[("release.yml", RELEASE)], TestEvent::on(event, None)).await;
        let error = ran.err().unwrap();
        let error = error.downcast_ref::<rg_core::ci::NoMatchingCiJobs>();
        let error = error
            .unwrap_or_else(|| panic!("{event}: a refusal"))
            .to_string();
        assert!(error.contains("release.yml does not run"), "{error}");
    }

    let files = [("ci.yml", GOOD), ("release.yml", RELEASE)];
    let ran = Ran::of(&files, TestEvent::on("push", None)).await.unwrap();
    let pipeline = pipeline_ops::get_pipeline(&ran.db, ran.pipeline).await;
    let commit = pipeline.unwrap().unwrap().commit_sha;
    let repo_path = ran.temp.path().join("step-owner/steps");
    let form = crate::workflow_dispatch_schema(&repo_path, &commit).unwrap();
    let paths = form.notes.iter().map(|note| note.path.as_str());
    let paths: Vec<&str> = paths.collect();
    assert_eq!(paths, [".gitea/workflows/release.yml"]);
    assert!(form.notes[0].reason.contains("for deployment."));
}

/// It runs for the events that this server has, a tick among them.
#[tokio::test]
async fn a_workflow_file_runs_for_those_of_its_events_that_have_a_source() {
    let mixed = GOOD.replace(
        "[push, pull_request, merge_group, workflow_dispatch]",
        "{ push: {}, deployment: { types: [created] }, pull_request_target: { types: [opened] }, \
         schedule: [{ cron: '0 3 * * *' }] }",
    );
    let files = [("ci.yml", GOOD), ("release.yml", mixed.as_str())];
    let shown = [
        (REFUSED, "skipped"),
        ("ci/test", "success"),
        ("release/test", "success"),
        ("pipeline", "success"),
    ];
    let ran = Ran::of(&files, TestEvent::on("push", None)).await.unwrap();
    assert_eq!(ran.statuses().await, expected(&shown));
    let log = ran.log(REFUSED).await;
    assert!(
        log.contains("for pull_request_target, deployment."),
        "{log}"
    );

    let pipeline = pipeline_ops::get_pipeline(&ran.db, ran.pipeline).await;
    let commit = pipeline.unwrap().unwrap().commit_sha;
    let repo_path = ran.temp.path().join("step-owner/steps");
    let schedules = crate::scheduled_workflows(&repo_path, &commit).unwrap();
    assert_eq!(schedules.len(), 1, "{schedules:?}");
    let tick = rg_core::ci::ScheduledRun {
        workflow: "release.yml",
        cron: "0 3 * * *",
    };
    let pipeline = ran.trigger("schedule", Some(tick)).await.unwrap();
    ran.run(pipeline).await;
    let ran = Ran { pipeline, ..ran };
    let of_the_tick = [shown[0], shown[2], shown[3]];
    assert_eq!(ran.statuses().await, expected(&of_the_tick));

    // It has nothing to say where it does not run,
    let ran = Ran::of(&files, TestEvent::on("merge_group", None)).await;
    let of_the_other = [shown[1], shown[3]];
    assert_eq!(ran.unwrap().statuses().await, expected(&of_the_other));
    // and only the refusal is left of one that is refused, early or late.
    let matrix = "    runs-on: ubuntu-latest\n    strategy: { matrix: { dir: [../up] } }";
    let upload = "- uses: actions/upload-artifact@v4\n        with: { path: '${{ matrix.dir }}' }";
    let late = mixed.replace("    runs-on: ubuntu-latest", matrix);
    let late = late.replace("- run: echo tested", upload);
    let early = mixed.replace("- run: echo tested", "- uses: ./nowhere");
    let inputs = "{ workflow_dispatch: { inputs: { a: { type: a } } }, pull_request_target: {} }";
    let inputs = GOOD.replace(
        "[push, pull_request, merge_group, workflow_dispatch]",
        inputs,
    );
    let cases = [
        ("push", early),
        ("push", late),
        ("workflow_dispatch", inputs),
    ];
    for (event, wrong) in cases {
        let files = [("ci.yml", GOOD), ("release.yml", wrong.as_str())];
        let ran = Ran::of(&files, TestEvent::on(event, None)).await.unwrap();
        let shown = [
            (REFUSED, "failed"),
            ("ci/test", "success"),
            ("pipeline", "failed"),
        ];
        assert_eq!(ran.statuses().await, expected(&shown), "{wrong}");
        let log = ran.log(REFUSED).await;
        assert!(!log.contains("pull_request_target"), "{log}");
    }
}
