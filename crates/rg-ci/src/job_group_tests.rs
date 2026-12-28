//! card_5938062699b0: `jobs.<id>.concurrency` of a workflow, from the file to the
//! embedded runner.

use std::collections::{BTreeMap, HashMap};

use rg_db::concurrency_key::concurrency_key;
use rg_db::entities::pipeline_job;
use rg_db::ops::{pipeline_concurrency_ops, pipeline_ops};

use crate::runner::PipelineRunner;
use crate::step_model_tests::{publish_workflows_for, TestEvent};
use crate::{trigger_pipeline, CiNotifications, TriggerPipelineParams};

/// A repository with workflows, one pipeline of them, and more on demand.
struct Stand {
    db: rg_db::DatabaseConnection,
    repo_id: i64,
    first: i64,
    temp: tempfile::TempDir,
}

impl Stand {
    async fn of(files: &[(&str, &str)], event: TestEvent<'_>) -> anyhow::Result<Self> {
        let (db, first, repo_id, temp) = publish_workflows_for(files, &[], event).await?;
        Ok(Self {
            db,
            repo_id,
            first,
            temp,
        })
    }

    /// Another pipeline of the same commit, for `event`.
    async fn another(&self, event: &str) -> i64 {
        let commit = pipeline_ops::get_pipeline(&self.db, self.first)
            .await
            .unwrap()
            .unwrap()
            .commit_sha;
        trigger_pipeline(
            TriggerPipelineParams {
                db: &self.db,
                repo_root: self.temp.path(),
                repo_path: &self.temp.path().join("step-owner/steps"),
                repo_id: self.repo_id,
                commit_sha: &commit,
                ref_name: "refs/heads/main",
                trigger_type: event,
                base_branch: None,
                head_branch: None,
                previous_sha: None,
                inputs: None,
                schedule: None,
                triggered_by: None,
                docker_enabled: false,
                // Published only: the runner below is driven and awaited.
                external_runners: true,
                allow_host_runner: false,
                jwt_secret: Some("secret"),
                encryption_key: Some("secret"),
                external_url: None,
                by_hand: false,
            },
            &CiNotifications::default(),
        )
        .await
        .unwrap()
    }

    fn runner(&self, pipeline_id: i64) -> PipelineRunner {
        let repo_path = self.temp.path().join("step-owner/steps");
        let mut runner = PipelineRunner::new_local_only(
            self.db.clone(),
            self.temp.path(),
            &repo_path,
            pipeline_id,
        );
        runner.set_repo_id(self.repo_id);
        runner.set_allow_host_runner(true);
        // How often it asks whether its job has been canceled.
        runner.set_job_heartbeat_interval(std::time::Duration::from_millis(200));
        runner
    }

    fn start(&self, pipeline_id: i64) -> tokio::task::JoinHandle<()> {
        let runner = self.runner(pipeline_id);
        tokio::spawn(async move { runner.run().await.unwrap() })
    }

    async fn jobs(&self, pipeline_id: i64) -> BTreeMap<String, pipeline_job::Model> {
        let jobs = pipeline_ops::list_jobs_by_pipeline(&self.db, pipeline_id)
            .await
            .unwrap();
        jobs.into_iter()
            .map(|job| (job.name.split_once('/').unwrap().1.to_owned(), job))
            .collect()
    }

    /// The status of each job of a pipeline and, under an empty name, its own.
    async fn statuses(&self, pipeline_id: i64) -> BTreeMap<String, String> {
        let jobs = self.jobs(pipeline_id).await.into_iter();
        let mut statuses: BTreeMap<_, _> = jobs.map(|(name, job)| (name, job.status)).collect();
        let pipeline = pipeline_ops::get_pipeline(&self.db, pipeline_id).await;
        statuses.insert(String::new(), pipeline.unwrap().unwrap().status);
        statuses
    }

    /// Until the job `name` of a pipeline has `status`.
    async fn until(&self, pipeline_id: i64, name: &str, status: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            let job = self.jobs(pipeline_id).await.remove(name).unwrap();
            if job.status == status {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{name} is {} and not {status}: {:?}",
                job.status,
                job.log
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
}

async fn ended(run: tokio::task::JoinHandle<()>) {
    tokio::time::timeout(std::time::Duration::from_secs(60), run)
        .await
        .expect("the runner did not end")
        .unwrap();
}

fn statuses(of: &[(&str, &str)]) -> BTreeMap<String, String> {
    of.iter()
        .map(|(name, status)| ((*name).to_owned(), (*status).to_owned()))
        .collect()
}

fn log_of(job: &pipeline_job::Model) -> &str {
    job.log.as_deref().unwrap_or_default()
}

/// The names GitHub lets the group of a job read, in the file itself and in one it
/// calls, each variant for itself.
#[tokio::test]
async fn a_job_joins_the_group_its_expressions_name() {
    let caller = r#"
name: Release
on:
  workflow_dispatch:
    inputs:
      target: { type: string }
jobs:
  probe:
    outputs:
      region: ${{ steps.pick.outputs.region }}
    steps:
      - id: pick
        run: echo "region=eu" >> "$GITHUB_OUTPUT"
  plain:
    concurrency: just-a-name
    steps: [{ run: 'true' }]
  named:
    concurrency:
      group: ${{ github.workflow }}/${{ inputs.target }}/${{ github.event.inputs.target }}/${{ vars.ZONE }}
      cancel-in-progress: ${{ inputs.target != 'staging' }}
    steps: [{ run: 'true' }]
  after:
    needs: probe
    concurrency: ${{ format('{0}-{1}', needs.probe.outputs.region, needs.probe.result) }}
    steps: [{ run: 'true' }]
  many:
    strategy:
      matrix:
        os: [linux, bsd]
    concurrency: ${{ matrix.os }}-${{ strategy.job-index }}-${{ strategy.job-total }}-${{ strategy.max-parallel }}-${{ strategy.fail-fast }}-${{ matrix.none }}
    steps: [{ run: 'true' }]
  call:
    uses: ./.gitea/workflows/called.yml
    with:
      name: ${{ inputs.target }}
"#;
    let called = r#"
name: Called
on:
  workflow_call:
    inputs:
      name: { type: string }
jobs:
  ship:
    concurrency: ${{ github.workflow }}-called-${{ inputs.name }}
    steps: [{ run: 'true' }]
"#;
    let mut event = TestEvent::on(
        rg_core::ci::WORKFLOW_DISPATCH_EVENT,
        Some(&[("target", "it's staging")]),
    );
    event.vars = &[("ZONE", "a' || 'b")];
    let stand = Stand::of(&[("release.yml", caller), ("called.yml", called)], event)
        .await
        .unwrap();
    ended(stand.start(stand.first)).await;
    let jobs = stand.jobs(stand.first).await;
    for (name, group) in [
        ("probe", None),
        ("plain", Some("just-a-name")),
        ("named", Some("Release/it's staging/it's staging/a' || 'b")),
        ("after", Some("eu-success")),
        ("many [os=linux]", Some("linux-0-2-2-true-")),
        ("many [os=bsd]", Some("bsd-1-2-2-true-")),
        ("call/ship", Some("Release-called-it's staging")),
    ] {
        let job = jobs
            .get(name)
            .unwrap_or_else(|| panic!("no {name} in {:?}", jobs.keys()));
        assert_eq!(job.status, "success", "{name}: {:?}", job.log);
        let turn = pipeline_concurrency_ops::turn_of_job(&stand.db, job.id)
            .await
            .unwrap();
        assert_eq!(
            turn.map(|turn| turn.concurrency_key),
            group.map(concurrency_key),
            "{name}"
        );
    }
}

/// What no run can give a value is refused with the file, by the job and the key.
#[tokio::test]
async fn the_group_of_a_job_is_refused_by_its_key() {
    let job = |concurrency: &str| {
        format!(
            "on: push\njobs:\n  test:\n    steps:\n      - run: echo test\n  ship:\n    \
             concurrency: {concurrency}\n    steps:\n      - run: echo ship\n"
        )
    };
    for (written, named) in [
        ("''", "ship: concurrency.group is empty"),
        ("{ group: a, queue: max }", "queue"),
        ("{ cancel-in-progress: true }", "group"),
        ("{ group: a, cancel-in-progress: maybe }", "got `maybe`"),
        ("a-${{ env.NAME }}", "env.NAME"),
        ("a-${{ secrets.NAME }}", "secrets.NAME"),
        ("a-${{ github.actor }}", "github.actor"),
        ("a-${{ steps.one.outputs.two }}", "steps.one.outputs.two"),
        ("a-${{ inputs.typo }}", "inputs.typo"),
        ("a-${{ needs.test.result }}", "needs.test.result"),
        ("a-${{ always() }}", "always"),
        (
            "a-${{ success() && 'b' }}",
            "success() has a meaning only in an `if:`",
        ),
        (
            "{ group: a, cancel-in-progress: \"${{ success() }}\" }",
            "success() has a meaning only in an `if:`",
        ),
        ("a-${{ 'open }}", "concurrency.group"),
        (
            "{ group: a, cancel-in-progress: \"${{ env.NAME == 'x' }}\" }",
            "concurrency.cancel-in-progress",
        ),
    ] {
        let workflow = job(written);
        let error = Stand::of(&[("build.yml", &workflow)], TestEvent::on("push", None))
            .await
            .err()
            .unwrap_or_else(|| panic!("{written} started a pipeline"));
        let message = format!("{error:#}");
        assert!(
            message.contains("build.yml") && message.contains(named),
            "{written}: {message}"
        );
        assert!(
            error.is::<rg_core::error::InvalidRequest>(),
            "the workflow's mistake, not the server's: {message}"
        );
    }

    let caller =
        "on: push\njobs:\n  call:\n    concurrency: a\n    uses: ./.gitea/workflows/called.yml\n";
    let called = "on: workflow_call\njobs:\n  ship:\n    steps:\n      - run: echo ship\n";
    let error = Stand::of(
        &[("build.yml", caller), ("called.yml", called)],
        TestEvent::on("push", None),
    )
    .await
    .err()
    .expect("the called jobs would run without the group");
    assert!(
        format!("{error:#}").contains("jobs.call.concurrency:"),
        "{error:#}"
    );
}

/// What only the run shows to be no group fails the job and not the others.
#[tokio::test]
async fn a_job_that_cannot_join_a_group_fails_alone() {
    let workflow = r#"
on: push
concurrency: whole
jobs:
  probe:
    outputs:
      long: ${{ steps.pick.outputs.long }}
    steps:
      - id: pick
        run: echo "long=$(printf 'x%.0s' $(seq 256))" >> "$GITHUB_OUTPUT"
  empty:
    needs: probe
    concurrency: ${{ needs.probe.outputs.nothing }}
    steps: [{ run: 'true' }]
  long:
    needs: probe
    concurrency: ${{ needs.probe.outputs.long }}
    steps: [{ run: 'true' }]
  sometimes:
    needs: probe
    concurrency:
      group: a
      cancel-in-progress: ${{ needs.probe.result }}
    steps: [{ run: 'true' }]
  shouted:
    needs: probe
    concurrency:
      group: b
      cancel-in-progress: ${{ ' TRUE ' }}
    steps: [{ run: 'true' }]
  own:
    needs: probe
    concurrency: { group: WHOLE, cancel-in-progress: true }
    steps: [{ run: 'true' }]
  skipped:
    needs: probe
    if: ${{ needs.probe.result != 'success' }}
    concurrency: ${{ needs.probe.outputs.nothing }}
    steps: [{ run: 'true' }]
  beside:
    needs: probe
    steps: [{ run: 'true' }]
"#;
    let stand = Stand::of(&[("build.yml", workflow)], TestEvent::on("push", None))
        .await
        .unwrap();
    ended(stand.start(stand.first)).await;
    let jobs = stand.jobs(stand.first).await;
    for (name, status, said) in [
        ("empty", "failed", "is empty in this run"),
        ("long", "failed", "256 characters long"),
        ("sometimes", "failed", "gives `success`"),
        ("shouted", "success", ""),
        ("own", "failed", "of its own pipeline"),
        ("skipped", "skipped", "is false"),
        ("beside", "success", ""),
    ] {
        let job = &jobs[name];
        assert_eq!(job.status, status, "{name}: {:?}", job.log);
        assert!(log_of(job).contains(said), "{name}: {:?}", job.log);
    }
    assert_eq!(stand.statuses(stand.first).await[""], "failed");
}

/// `deploy` of each pipeline writes when it began and ended.
fn deploys(temp: &str, cancel_in_progress: bool) -> String {
    format!(
        r#"
on: push
jobs:
  deploy:
    concurrency: {{ group: deploy, cancel-in-progress: {cancel_in_progress} }}
    steps:
      - run: |
          echo "start $CI_PIPELINE_ID" >> {temp}
          for i in $(seq 600); do [ -e "{temp}.go" ] && break; sleep 0.1; done
          echo "end $CI_PIPELINE_ID" >> {temp}
  beside:
    steps:
      - run: echo "beside $CI_PIPELINE_ID" >> {temp}
  after:
    needs: deploy
    steps: [{{ run: 'true' }}]
  report:
    needs: deploy
    if: always()
    steps:
      - run: echo "deploy was ${{{{ needs.deploy.result }}}}" >> {temp}
"#
    )
}

/// The embedded runner puts off a job that waits for its group, runs those beside
/// it, and then waits: the deploys of three pipelines never meet, and the newest
/// one takes the place of the one that waited.
#[cfg(unix)]
#[tokio::test]
async fn the_embedded_runner_runs_the_jobs_of_a_group_one_by_one() {
    let journal = tempfile::tempdir().unwrap();
    let journal = journal.path().join("journal").display().to_string();
    let workflow = deploys(&journal, false);
    let stand = Stand::of(&[("build.yml", &workflow)], TestEvent::on("push", None))
        .await
        .unwrap();
    let first = stand.start(stand.first);
    stand.until(stand.first, "deploy", "running").await;
    let (waits, last) = (stand.another("push").await, stand.another("push").await);
    let second = stand.start(waits);
    stand.until(waits, "beside", "success").await;
    stand.until(waits, "deploy", "pending").await;
    let third = stand.start(last);
    stand.until(last, "beside", "success").await;
    // It is over before the first one is.
    ended(second).await;
    assert_eq!(
        stand.statuses(waits).await,
        statuses(&[
            ("", "canceled"),
            ("after", "skipped"),
            ("beside", "success"),
            ("deploy", "canceled"),
            ("report", "success"),
        ])
    );
    let replaced = &stand.jobs(waits).await["deploy"];
    assert!(
        log_of(replaced).contains("concurrency group 'deploy'"),
        "{:?}",
        replaced.log
    );
    std::fs::write(format!("{journal}.go"), "").unwrap();
    ended(first).await;
    ended(third).await;
    for pipeline in [stand.first, last] {
        assert_eq!(stand.statuses(pipeline).await[""], "success");
    }
    let written = std::fs::read_to_string(&journal).unwrap();
    let deploys: Vec<&str> = written
        .lines()
        .filter(|line| line.starts_with("start") || line.starts_with("end"))
        .collect();
    let first = stand.first;
    assert_eq!(
        deploys,
        [
            format!("start {first}"),
            format!("end {first}"),
            format!("start {last}"),
            format!("end {last}"),
        ],
        "{written}"
    );
    assert_eq!(written.matches("deploy was cancelled").count(), 1);
}

/// `cancel-in-progress` stops the job at work and nothing else of its pipeline, and
/// the group is free as soon as that has stopped.
#[cfg(unix)]
#[tokio::test]
async fn the_embedded_runner_stops_the_job_that_its_group_cancels() {
    let journal = tempfile::tempdir().unwrap();
    let journal = journal.path().join("journal").display().to_string();
    let workflow = deploys(&journal, true);
    let stand = Stand::of(&[("build.yml", &workflow)], TestEvent::on("push", None))
        .await
        .unwrap();
    let first = stand.start(stand.first);
    stand.until(stand.first, "deploy", "running").await;
    let next = stand.another("push").await;
    let second = stand.start(next);
    stand.until(next, "deploy", "running").await;
    std::fs::write(format!("{journal}.go"), "").unwrap();
    ended(first).await;
    ended(second).await;
    assert_eq!(
        stand.statuses(stand.first).await,
        statuses(&[
            ("", "canceled"),
            ("after", "skipped"),
            ("beside", "success"),
            ("deploy", "canceled"),
            ("report", "success"),
        ])
    );
    assert_eq!(stand.statuses(next).await[""], "success");
    let written = std::fs::read_to_string(&journal).unwrap();
    assert!(
        !written.contains(&format!("end {}", stand.first)),
        "it went on: {written}"
    );
}

/// A server that stops while a job waits leaves the job its place.
#[cfg(unix)]
#[tokio::test]
async fn a_job_keeps_its_place_when_the_server_stops() {
    let journal = tempfile::tempdir().unwrap();
    let journal = journal.path().join("journal").display().to_string();
    let workflow = deploys(&journal, false);
    let stand = Stand::of(&[("build.yml", &workflow)], TestEvent::on("push", None))
        .await
        .unwrap();
    let first = stand.start(stand.first);
    stand.until(stand.first, "deploy", "running").await;
    let next = stand.another("push").await;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let mut runner = stand.runner(next);
    runner.set_shutdown(Some(stopped));
    let second = tokio::spawn(async move { runner.run().await.unwrap() });
    stand.until(next, "beside", "success").await;
    let deploy = stand.jobs(next).await.remove("deploy").unwrap().id;
    let place = || async {
        pipeline_concurrency_ops::turn_of_job(&stand.db, deploy)
            .await
            .unwrap()
            .expect("it has joined")
    };
    let before = place().await;
    stop.send(true).unwrap();
    ended(second).await;
    assert_eq!(stand.statuses(next).await["deploy"], "pending");
    assert_eq!(place().await, before);

    std::fs::write(format!("{journal}.go"), "").unwrap();
    ended(first).await;
    ended(stand.start(next)).await;
    assert_eq!(stand.statuses(next).await[""], "success");
}

/// The variants of a matrix wait for each other like any jobs of one group: the
/// first runs, and of the others the last to come. None waits for ever.
#[cfg(unix)]
#[tokio::test]
async fn variants_of_one_group_leave_the_first_and_the_last() {
    let workflow =
        "on: push\njobs:\n  ship:\n    strategy:\n      matrix:\n        n: [1, 2, 3, 4]\n    \
                    concurrency: ship\n    steps:\n      - run: 'true'\n";
    let stand = Stand::of(&[("build.yml", workflow)], TestEvent::on("push", None))
        .await
        .unwrap();
    ended(stand.start(stand.first)).await;
    let mut statuses = stand.statuses(stand.first).await;
    assert_eq!(statuses.remove("").as_deref(), Some("canceled"));
    let count: HashMap<&str, usize> =
        statuses.values().fold(HashMap::new(), |mut count, status| {
            *count.entry(status.as_str()).or_default() += 1;
            count
        });
    assert_eq!(
        count,
        HashMap::from([("success", 2), ("canceled", 2)]),
        "{statuses:?}"
    );
}
