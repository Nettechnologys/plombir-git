//! card_706418977f45: a `pending` job needs somebody whose job it is to run it.
//!
//! `pipeline_jobs.status = 'pending'` means "waiting for an executor". On an
//! instance with `ci.external_runners = false` — the default, and what a fresh
//! install runs — the only executor is the embedded runner, and it does not
//! poll: it walks one pipeline's stages top to bottom and, once its task ends,
//! nothing ever comes back to that pipeline. So a server stopped mid-build left
//! the pipeline `running` and its job `pending` for good. The UI said
//! "building", forever, with no success, no failure and no deadline.
//!
//! Imports already had this recovery (`recover_abandoned_imports`, on the same
//! startup path); pipelines had none. These tests hold both halves: the
//! leftovers are picked up, and the runs this process is *itself* executing are
//! not — a second runner on a live pipeline runs somebody's deploy twice.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::common::{build_test_app_state, create_repo, register_full, setup_test_db};

/// One `resume_pipeline` call, as the recovery made it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ResumedPipeline {
    repo_id: i64,
    pipeline_id: i64,
    repo_path: PathBuf,
}

/// A CI engine that records what it was asked to resume.
///
/// The recovery's whole output is that one trait call, so recording it is the
/// only way to see the difference between "handed to a runner" and "left where
/// it was" without linking `rg-ci` into this crate's tests.
#[derive(Default)]
struct RecordingCiEngine {
    resumed: Mutex<Vec<ResumedPipeline>>,
}

impl RecordingCiEngine {
    fn resumed(&self) -> Vec<ResumedPipeline> {
        self.resumed.lock().unwrap().clone()
    }
}

impl rg_core::ci::CiTrigger for RecordingCiEngine {
    fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
        true
    }

    fn has_workflow_for_event(&self, _query: rg_core::ci::WorkflowEventQuery<'_>) -> bool {
        true
    }

    fn trigger_pipeline<'a>(
        &'a self,
        _params: rg_core::ci::TriggerPipelineParams<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<i64>> + Send + 'a>> {
        Box::pin(async { Ok(0) })
    }

    fn resume_pipeline<'a>(
        &'a self,
        params: rg_core::ci::ResumePipelineParams<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>> {
        let entry = ResumedPipeline {
            repo_id: params.repo_id,
            pipeline_id: params.pipeline_id,
            repo_path: params.repo_path.to_path_buf(),
        };
        Box::pin(async move {
            self.resumed.lock().unwrap().push(entry);
            Ok(())
        })
    }
}

struct Fixture {
    state: rg_http::AppState,
    ci_engine: Arc<RecordingCiEngine>,
    db: rg_db::DatabaseConnection,
    repo_root: PathBuf,
    owner: String,
    repo_name: String,
    repo_id: i64,
    _dir: tempfile::TempDir,
    _server: tokio::task::JoinHandle<()>,
}

/// A real user and repository, plus an `AppState` whose CI engine records.
///
/// The server is up because `create_repo` is the production path that puts the
/// repository on disk under the owner directory the recovery has to rebuild
/// from the database alone — the point of the `repo_path` assertion below.
async fn fixture(owner: &str, repo_name: &str) -> Fixture {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).expect("create the test repo root");

    let ci_engine = Arc::new(RecordingCiEngine::default());
    let mut state = build_test_app_state(db.clone(), repo_root.clone());
    state.ci_engine = ci_engine.clone();

    let app = rg_http::create_router_for_test(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let base = format!("http://{addr}");
    crate::common::wait_for_listener(&addr).await;

    let (token, _) = register_full(&base, owner, &format!("{owner}@example.test")).await;
    let repo_id = create_repo(&base, &token, repo_name).await;

    Fixture {
        state,
        ci_engine,
        db,
        repo_root,
        owner: owner.to_string(),
        repo_name: repo_name.to_string(),
        repo_id,
        _dir: dir,
        _server: server,
    }
}

/// Two jobs in one stage: the first one the dead process was executing, the
/// second one waiting behind it. Returns `(pipeline_id, executing_job_id,
/// waiting_job_id)`.
async fn seed_pipeline(fixture: &Fixture, pipeline_status: &str) -> (i64, i64, i64) {
    let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
        &fixture.db,
        fixture.repo_id,
        "1111111111111111111111111111111111111111",
        "refs/heads/main",
        "push",
        None,
    )
    .await
    .expect("create the pipeline");
    let stage = rg_db::ops::pipeline_ops::create_stage(&fixture.db, pipeline.id, "test", 0)
        .await
        .expect("create the stage");
    let executing = create_job(fixture, stage.id, "build").await;
    let waiting = create_job(fixture, stage.id, "deploy").await;

    // What a killed process leaves behind: the job it held never reached
    // `hand_job_back`, so it is still `running` in the database.
    rg_db::ops::pipeline_ops::update_job_result(
        &fixture.db,
        executing,
        "running",
        None,
        None,
        None,
        None,
    )
    .await
    .expect("leave the first job as the dead process held it");
    rg_db::ops::pipeline_ops::update_pipeline_status(
        &fixture.db,
        pipeline.id,
        pipeline_status,
        None,
        None,
    )
    .await
    .expect("set the pipeline status");

    (pipeline.id, executing, waiting)
}

async fn create_job(fixture: &Fixture, stage_id: i64, name: &str) -> i64 {
    rg_db::ops::pipeline_ops::create_job(
        &fixture.db,
        stage_id,
        name,
        "echo ok",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        None,
        None,
        None,
    )
    .await
    .expect("create the job")
    .id
}

async fn job_status(db: &rg_db::DatabaseConnection, job_id: i64) -> String {
    rg_db::ops::pipeline_ops::get_job(db, job_id)
        .await
        .expect("read the job")
        .expect("the job still exists")
        .status
}

fn now() -> chrono::NaiveDateTime {
    chrono::Utc::now().naive_utc()
}

#[tokio::test]
async fn a_pipeline_interrupted_by_a_restart_is_handed_back_to_a_runner() {
    let fixture = fixture("recovery-owner", "recovery-repo").await;
    let (pipeline_id, executing, waiting) = seed_pipeline(&fixture, "running").await;
    // What the jobs logged is megabytes, and nobody needs it for this.
    crate::common::make_job_logs_unreadable(&fixture.db).await;

    // The cutoff a fresh process takes at startup: everything seeded above
    // belongs to the process that is no longer running.
    rg_http::recover_interrupted_pipelines(&fixture.state, now()).await;

    assert_eq!(
        fixture.ci_engine.resumed(),
        vec![ResumedPipeline {
            repo_id: fixture.repo_id,
            pipeline_id,
            // Rebuilt from the database alone — there is no request to read the
            // owner off, which is why the recovery resolves it itself.
            repo_path: fixture
                .repo_root
                .join(format!("{}/{}.git", fixture.owner, fixture.repo_name)),
        }],
        "the interrupted pipeline must be handed to a runner"
    );
    crate::common::empty_job_logs(&fixture.db).await;
    assert_eq!(
        job_status(&fixture.db, executing).await,
        "running",
        "the job that was being executed may have a container at work: the runner puts it back \
         in the queue once there is none"
    );
    assert_eq!(
        job_status(&fixture.db, waiting).await,
        "pending",
        "the job that was waiting stays waiting"
    );
}

#[tokio::test]
async fn a_pipeline_this_process_started_is_never_resumed_underneath_its_runner() {
    let fixture = fixture("live-owner", "live-repo").await;
    // Taken *before* the pipeline exists, exactly as `run` takes it before
    // anything of this process can create one.
    let created_before = now();
    let (_pipeline_id, executing, _waiting) = seed_pipeline(&fixture, "running").await;

    rg_http::recover_interrupted_pipelines(&fixture.state, created_before).await;

    assert!(
        fixture.ci_engine.resumed().is_empty(),
        "a pipeline created after the cutoff has a runner of its own in this process — resuming \
         it would execute the same job twice"
    );
    assert_eq!(
        job_status(&fixture.db, executing).await,
        "running",
        "and its running job must not be taken away from the runner holding it"
    );
}

#[tokio::test]
async fn an_instance_with_external_runners_leaves_the_work_to_them() {
    let mut fixture = fixture("external-owner", "external-repo").await;
    fixture.state.external_runners = true;
    let (_pipeline_id, executing, _waiting) = seed_pipeline(&fixture, "running").await;

    rg_http::recover_interrupted_pipelines(&fixture.state, now()).await;

    assert!(
        fixture.ci_engine.resumed().is_empty(),
        "a registered runner polls for `pending` jobs, so it is the producer here — spawning an \
         embedded runner beside it is the double execution this sweep exists to avoid"
    );
    assert_eq!(
        job_status(&fixture.db, executing).await,
        "running",
        "the job may still belong to a live external runner; the watchdog reclaims it on its own \
         deadline"
    );
}

#[tokio::test]
async fn a_pipeline_waiting_for_a_person_is_left_where_it_is() {
    let fixture = fixture("manual-owner", "manual-repo").await;
    let (_pipeline_id, _executing, _waiting) = seed_pipeline(&fixture, "manual").await;

    rg_http::recover_interrupted_pipelines(&fixture.state, now()).await;

    assert!(
        fixture.ci_engine.resumed().is_empty(),
        "a restart does not interrupt a pipeline parked on a manual job — it is waiting for a \
         person, and resuming it answers a question nobody asked"
    );
}

// card_111ac7923d7c: the runner can die without the process dying.
//
// The startup sweep above is a one-shot whose safety comes from a cutoff no
// mid-life tick has. But `spawn_internal_runner`'s task can end early on its
// own — a panic, or the error `runner.run()` only logs — and then the pipeline
// keeps its `running` status with nothing inside it. The watchdog's stuck-job
// reset renames the row to `pending`, which on an instance with no external
// runner is a word, not an executor; and a runner that died between jobs leaves
// no `running` job for that sweep to see at all. What tells the two apart is
// the in-process lease a live runner holds.

#[tokio::test]
async fn a_pipeline_whose_runner_died_inside_this_process_is_handed_to_a_new_one() {
    let fixture = fixture("abandoned-owner", "abandoned-repo").await;
    let (pipeline_id, executing, waiting) = seed_pipeline(&fixture, "running").await;

    // No lease is held for this pipeline: whatever the database still shows,
    // nothing in this process is executing it.
    rg_http::recover_abandoned_pipelines(&fixture.state, now()).await;

    assert_eq!(
        fixture.ci_engine.resumed(),
        vec![ResumedPipeline {
            repo_id: fixture.repo_id,
            pipeline_id,
            repo_path: fixture
                .repo_root
                .join(format!("{}/{}.git", fixture.owner, fixture.repo_name)),
        }],
        "a pipeline no runner is holding must be handed to one — `pending` on an instance with \
         no external runner has no producer at all"
    );
    assert_eq!(
        job_status(&fixture.db, executing).await,
        "running",
        "the job that was being executed may have a container at work: the runner puts it back \
         in the queue once there is none"
    );
    assert_eq!(
        job_status(&fixture.db, waiting).await,
        "pending",
        "the job that was waiting stays waiting"
    );
}

#[tokio::test]
async fn a_pipeline_whose_runner_is_alive_is_left_to_it() {
    let fixture = fixture("live-runner-owner", "live-runner-repo").await;
    let (pipeline_id, executing, _waiting) = seed_pipeline(&fixture, "running").await;

    // What `spawn_internal_runner` takes before it spawns.
    let _lease = rg_core::ci::embedded_runners::claim_embedded_runner(pipeline_id);
    rg_http::recover_abandoned_pipelines(&fixture.state, now()).await;

    assert!(
        fixture.ci_engine.resumed().is_empty(),
        "a runner is executing this pipeline in this process — a stale row is its problem, and a \
         second runner beside it runs somebody's deploy twice"
    );
    assert_eq!(
        job_status(&fixture.db, executing).await,
        "running",
        "and its job must not be taken away from the runner holding it"
    );
}

#[tokio::test]
async fn a_pipeline_younger_than_the_grace_keeps_its_runner_s_head_start() {
    let fixture = fixture("grace-owner", "grace-repo").await;
    let (_pipeline_id, executing, _waiting) = seed_pipeline(&fixture, "running").await;

    // The runner is claimed a moment *after* the pipeline row is committed. A
    // sweep that reached into that window would resume a pipeline whose runner
    // is on its way, so the cutoff stays behind it.
    rg_http::recover_abandoned_pipelines(
        &fixture.state,
        now() - chrono::Duration::seconds(rg_http::ABANDONED_PIPELINE_GRACE_SECS),
    )
    .await;

    assert!(
        fixture.ci_engine.resumed().is_empty(),
        "a pipeline created inside the grace window is one whose runner may not have claimed it \
         yet"
    );
    assert_eq!(job_status(&fixture.db, executing).await, "running");
}

#[tokio::test]
async fn an_instance_with_external_runners_leaves_the_reclaimed_job_to_its_pollers() {
    let mut fixture = fixture("external-live-owner", "external-live-repo").await;
    fixture.state.external_runners = true;
    let (_pipeline_id, executing, _waiting) = seed_pipeline(&fixture, "running").await;

    rg_http::recover_abandoned_pipelines(&fixture.state, now()).await;

    assert!(
        fixture.ci_engine.resumed().is_empty(),
        "a registered runner polls `pending`, so the watchdog's reset already produced an \
         executor here"
    );
    assert_eq!(
        job_status(&fixture.db, executing).await,
        "running",
        "the job may still belong to a live external runner; the watchdog reclaims it on its own \
         deadline"
    );
}

#[tokio::test]
async fn a_pipeline_waiting_for_a_person_is_not_an_abandoned_one() {
    let fixture = fixture("gate-owner", "gate-repo").await;
    let (_pipeline_id, _executing, _waiting) = seed_pipeline(&fixture, "waiting_approval").await;

    rg_http::recover_abandoned_pipelines(&fixture.state, now()).await;

    assert!(
        fixture.ci_engine.resumed().is_empty(),
        "pausing at a gate sets the pipeline's own status, which is what keeps a pipeline waiting \
         for a person out of a sweep that looks for pipelines waiting for nobody"
    );
}

/// Hold `pipeline_id` as another server that executes it does, or a process of
/// a job that outlived its own server: a lock on its file, which goes when
/// whoever has the file open is gone.
fn worked_on_elsewhere(repo_root: &Path, pipeline_id: i64) -> std::fs::File {
    let directory = repo_root.join(".locks");
    std::fs::create_dir_all(&directory).unwrap();
    let file = std::fs::File::create(directory.join(format!("pipeline-{pipeline_id}.lock")))
        .expect("create the pipeline's lock file");
    file.try_lock().expect("nobody else has it");
    file
}

/// W5B-R3: two servers share the database and the storage. The one that starts
/// second finds the first one's pipeline unfinished, and it is not left over:
/// it is being executed, in a workspace the recovery used to delete.
#[tokio::test]
async fn a_pipeline_another_server_is_executing_is_left_to_it() {
    let fixture = fixture("shared-owner", "shared-repo").await;
    let (pipeline_id, executing, _waiting) = seed_pipeline(&fixture, "running").await;

    let held = worked_on_elsewhere(&fixture.repo_root, pipeline_id);
    rg_http::recover_interrupted_pipelines(&fixture.state, now()).await;
    rg_http::recover_abandoned_pipelines(&fixture.state, now()).await;
    assert!(
        fixture.ci_engine.resumed().is_empty(),
        "a second runner was started beside the one that is executing the pipeline"
    );
    assert_eq!(
        job_status(&fixture.db, executing).await,
        "running",
        "the job was taken from whoever is executing it"
    );

    // That server is gone, and with it everything it had started.
    drop(held);
    rg_http::recover_abandoned_pipelines(&fixture.state, now()).await;
    assert_eq!(fixture.ci_engine.resumed().len(), 1);
    // The runner started for it puts it back, once its containers are gone.
    assert_eq!(job_status(&fixture.db, executing).await, "running");
}

/// Write down containers of `pipeline_id` as its runner does before they start.
fn leave_containers(fixture: &Fixture, pipeline_id: i64) {
    let directory = fixture
        .repo_root
        .join("_ci_workspaces")
        .join(fixture.repo_id.to_string());
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join(format!("{pipeline_id}.containers")), "{}").unwrap();
}

/// W5I-R2: a pipeline that was canceled after its server had died is not an
/// unfinished one, so nobody came back for its containers. Nor did anybody where
/// jobs run on external runners by now (card_3f98140a84c1).
#[tokio::test]
async fn a_canceled_pipeline_with_containers_gets_a_runner_to_remove_them() {
    for external_runners in [false, true] {
        a_runner_removes_the_containers_of_a_canceled_pipeline(external_runners).await;
    }
}

async fn a_runner_removes_the_containers_of_a_canceled_pipeline(external_runners: bool) {
    let mut fixture = fixture("leftover-owner", "leftover-repo").await;
    fixture.state.external_runners = external_runners;
    let (pipeline_id, _executing, _waiting) = seed_pipeline(&fixture, "canceled").await;
    let runners = || fixture.ci_engine.resumed().len();

    rg_http::recover_interrupted_pipelines(&fixture.state, now()).await;
    rg_http::recover_abandoned_pipelines(&fixture.state, now()).await;
    assert_eq!(runners(), 0, "nothing is left of the pipeline");

    leave_containers(&fixture, pipeline_id);
    {
        let _held = worked_on_elsewhere(&fixture.repo_root, pipeline_id);
        rg_http::recover_interrupted_pipelines(&fixture.state, now()).await;
        rg_http::recover_abandoned_pipelines(&fixture.state, now()).await;
        assert_eq!(runners(), 0, "another server is still at work on it");
    }
    {
        let _lease = rg_core::ci::embedded_runners::claim_embedded_runner(pipeline_id);
        rg_http::recover_abandoned_pipelines(&fixture.state, now()).await;
        assert_eq!(runners(), 0, "its runner here is still at work on it");
    }

    rg_http::recover_interrupted_pipelines(&fixture.state, now()).await;
    assert_eq!(
        fixture.ci_engine.resumed(),
        vec![ResumedPipeline {
            repo_id: fixture.repo_id,
            pipeline_id,
            repo_path: fixture
                .repo_root
                .join(format!("{}/{}.git", fixture.owner, fixture.repo_name)),
        }],
        "the start of a server left the containers of a canceled pipeline at work"
    );
    // Docker may not answer at the start, so they are asked about again.
    rg_http::recover_abandoned_pipelines(&fixture.state, now()).await;
    assert_eq!(
        runners(),
        2,
        "nobody asks again about the containers of a canceled pipeline"
    );
}

/// W5I-R2: the containers of a repository that was deleted go too.
#[tokio::test]
async fn containers_of_a_deleted_repository_get_a_runner_to_remove_them() {
    let mut fixture = fixture("gone-owner", "gone-repo").await;
    fixture.repo_id += 1000;
    leave_containers(&fixture, 4242);

    rg_http::recover_abandoned_pipelines(&fixture.state, now()).await;

    let resumed: Vec<(i64, i64)> = fixture
        .ci_engine
        .resumed()
        .iter()
        .map(|resumed| (resumed.repo_id, resumed.pipeline_id))
        .collect();
    assert_eq!(resumed, [(fixture.repo_id, 4242)]);
}

/// The workspace of `pipeline_id` as a server killed in the middle leaves it.
fn leave_workspace(fixture: &Fixture, repo_id: i64, pipeline_id: i64) -> PathBuf {
    let workspace = fixture
        .repo_root
        .join(format!("_ci_workspaces/{repo_id}/{pipeline_id}"));
    std::fs::create_dir_all(workspace.join("target")).unwrap();
    std::fs::write(workspace.join("target/app"), "built").unwrap();
    workspace
}

/// card_6d5173edf31d: a pipeline without containers that was canceled after its
/// server had died left its workspace on the disk for good. One that is not over
/// keeps it: its runner is on its way, or a person has to release it.
#[tokio::test]
async fn the_workspace_of_a_finished_pipeline_goes_at_the_next_start() {
    let fixture = fixture("disk-owner", "disk-repo").await;
    let mut kept = Vec::new();
    for status in ["running", "manual", "waiting_approval"] {
        let (pipeline_id, ..) = seed_pipeline(&fixture, status).await;
        kept.push(leave_workspace(&fixture, fixture.repo_id, pipeline_id));
    }
    let mut left = Vec::new();
    for status in ["canceled", "failed", "success"] {
        let (pipeline_id, ..) = seed_pipeline(&fixture, status).await;
        left.push(leave_workspace(&fixture, fixture.repo_id, pipeline_id));
    }
    // Its repository was deleted, and the pipeline with it.
    left.push(leave_workspace(&fixture, fixture.repo_id + 1000, 4242));

    rg_http::recover_interrupted_pipelines(&fixture.state, now()).await;

    for workspace in &left {
        assert!(!workspace.exists(), "{} was left", workspace.display());
    }
    for workspace in &kept {
        assert!(
            workspace.join("target/app").exists(),
            "{} belongs to a pipeline that is not over",
            workspace.display()
        );
    }
}

/// The lock says that somebody is at work on the pipeline: another server that
/// is still stopping it, or a process of its job that outlived the server.
#[tokio::test]
async fn the_workspace_of_a_canceled_pipeline_stays_while_its_lock_is_held() {
    let fixture = fixture("held-owner", "held-repo").await;
    let (pipeline_id, ..) = seed_pipeline(&fixture, "canceled").await;
    let workspace = leave_workspace(&fixture, fixture.repo_id, pipeline_id);

    let held = worked_on_elsewhere(&fixture.repo_root, pipeline_id);
    rg_http::recover_interrupted_pipelines(&fixture.state, now()).await;
    assert!(
        workspace.join("target/app").exists(),
        "the workspace was deleted under whoever is at work in it"
    );

    drop(held);
    rg_http::recover_interrupted_pipelines(&fixture.state, now()).await;
    assert!(!workspace.exists(), "nobody is at work in it any more");
}

/// A daemon closes the files it was started with, the lock among them, and goes
/// on in the directory of the job.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_workspace_of_a_canceled_pipeline_stays_while_a_process_is_in_it() {
    struct Daemon(std::process::Child);
    impl Drop for Daemon {
        fn drop(&mut self) {
            drop(self.0.kill());
            drop(self.0.wait());
        }
    }

    let fixture = fixture("daemon-owner", "daemon-repo").await;
    let (pipeline_id, ..) = seed_pipeline(&fixture, "canceled").await;
    let workspace = leave_workspace(&fixture, fixture.repo_id, pipeline_id);

    let daemon = Daemon(
        std::process::Command::new("sleep")
            .arg("60")
            .current_dir(workspace.join("target"))
            .spawn()
            .unwrap(),
    );
    rg_http::recover_interrupted_pipelines(&fixture.state, now()).await;
    assert!(
        workspace.join("target/app").exists(),
        "the workspace was deleted under a process that works in it"
    );

    drop(daemon);
    rg_http::recover_interrupted_pipelines(&fixture.state, now()).await;
    assert!(!workspace.exists(), "nobody is at work in it any more");
}

/// A container writes as root what the server may not delete. That is no reason
/// to leave the other workspaces.
#[cfg(unix)]
#[tokio::test]
async fn a_workspace_that_cannot_be_deleted_does_not_keep_the_others() {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = fixture("stuck-owner", "stuck-repo").await;
    let (stuck, ..) = seed_pipeline(&fixture, "canceled").await;
    let (next, ..) = seed_pipeline(&fixture, "canceled").await;
    let stuck = leave_workspace(&fixture, fixture.repo_id, stuck).join("target");
    let next = leave_workspace(&fixture, fixture.repo_id, next);
    std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o500)).unwrap();

    rg_http::recover_interrupted_pipelines(&fixture.state, now()).await;

    if stuck.exists() {
        std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    assert!(!next.exists(), "{} was left", next.display());
}

/// card_2db8bb951d6f: what kept a workspace on the disk goes away while the server
/// runs, so it is deleted without a restart. The server speaks of each one that is
/// in the way once.
#[tokio::test]
async fn a_workspace_that_could_not_be_deleted_is_tried_again() {
    let fixture = fixture("again-owner", "again-repo").await;
    let (first, ..) = seed_pipeline(&fixture, "canceled").await;
    let (second, ..) = seed_pipeline(&fixture, "canceled").await;
    let pass = || rg_http::remove_workspaces_of_finished_pipelines(&fixture.state);
    let workspace = leave_workspace(&fixture, fixture.repo_id, first);
    let held = worked_on_elsewhere(&fixture.repo_root, first);

    assert_eq!(pass().await, 1);
    assert_eq!(pass().await, 0, "it was said before");
    let other = leave_workspace(&fixture, fixture.repo_id, second);
    let other_held = worked_on_elsewhere(&fixture.repo_root, second);
    assert_eq!(pass().await, 1, "one of the two is new");

    drop((held, other_held));
    assert_eq!(pass().await, 0);
    assert!(!workspace.exists() && !other.exists());

    leave_workspace(&fixture, fixture.repo_id, first);
    let _held = worked_on_elsewhere(&fixture.repo_root, first);
    assert_eq!(pass().await, 1, "it was gone in between");
}

/// card_c81ec7f0461d: a job in the queue can be taken by a registered runner at
/// once. One the embedded runner had begun is not put there while its container
/// may be at work: a runner is asked to do it, also where jobs run on external
/// runners by now.
#[tokio::test]
async fn a_job_an_embedded_runner_left_is_for_a_runner_to_put_back() {
    for external_runners in [false, true] {
        let mut fixture = fixture("left-owner", "left-repo").await;
        fixture.state.external_runners = external_runners;
        let (pipeline_id, executing, _waiting) = seed_pipeline(&fixture, "running").await;
        leave_containers(&fixture, pipeline_id);
        let mut hearing = rg_http::hearing::Hearing::default();
        let mut at = std::time::Instant::now();
        for _ in 0..62 {
            at += std::time::Duration::from_secs(10);
            hearing.listen(at, &fixture.db, &fixture.db).await;
        }
        let resumed = || fixture.ci_engine.resumed().len();
        {
            let _lease = rg_core::ci::embedded_runners::claim_embedded_runner(pipeline_id);
            rg_http::sweep_stuck_jobs(&fixture.state, &hearing).await;
        }
        {
            let _held = worked_on_elsewhere(&fixture.repo_root, pipeline_id);
            rg_http::sweep_stuck_jobs(&fixture.state, &hearing).await;
        }
        assert_eq!(resumed(), 0, "somebody is still at work on it");

        rg_http::sweep_stuck_jobs(&fixture.state, &hearing).await;
        rg_http::recover_abandoned_pipelines(&fixture.state, now()).await;
        assert_eq!(job_status(&fixture.db, executing).await, "running");
        assert_eq!(resumed(), 1, "external runners: {external_runners}");
    }
}

/// A registered runner may take a job on a server that also runs jobs itself. It
/// goes on with it whatever becomes of the server, so its job is not given to
/// anybody else.
#[tokio::test]
async fn a_job_of_a_registered_runner_is_not_taken_from_it_by_the_recovery() {
    let fixture = fixture("registered-owner", "registered-repo").await;
    let (_pipeline_id, _executing, waiting) = seed_pipeline(&fixture, "running").await;
    let (runner, _token) = rg_db::ops::runner_ops::register_runner(
        &fixture.db,
        None,
        fixture.repo_id,
        "builder",
        "[]",
        None,
        None,
        None,
    )
    .await
    .unwrap();
    assert!(
        rg_db::ops::pipeline_ops::assign_job(&fixture.db, waiting, runner.id)
            .await
            .unwrap()
    );
    for status in ["assigned", "running"] {
        if status == "running" {
            rg_db::ops::pipeline_ops::start_job_if_active(&fixture.db, waiting, None)
                .await
                .unwrap();
        }
        rg_http::recover_interrupted_pipelines(&fixture.state, now()).await;
        rg_http::recover_abandoned_pipelines(&fixture.state, now()).await;
        assert_eq!(job_status(&fixture.db, waiting).await, status);
        assert!(fixture.ci_engine.resumed().is_empty(), "{status}");
    }
}
