//! card_5938062699b0: a job in the queue of a concurrency group of its own.

use rg_db::entities::{pipeline, pipeline_job, pipeline_job_turn, runner_job_stop};
use rg_db::ops::pipeline_concurrency_ops::{
    self as groups, begin_joining, has_stopped, jobs_wait_for, make_room_for_a_pipeline, waits_for,
    EndedPipeline, JobJoining, Joining, Seen,
};
use rg_db::ops::pipeline_condition_ops::{release_deferred_job, set_deferred_condition, Release};
use rg_db::sea_orm::PaginatorTrait;

use super::*;

const SHA: &str = "1111111111111111111111111111111111111111";

/// A repository whose pipelines and jobs join groups.
#[derive(Clone)]
struct Repository {
    db: DatabaseConnection,
    id: i64,
}

impl Repository {
    fn of(fixture: &Fixture) -> Self {
        Self {
            db: fixture.db.clone(),
            id: fixture.repo_id,
        }
    }

    /// With a connection to a server database for each of several that meet.
    async fn with_connections(fixture: &Fixture) -> Self {
        let mut repository = Self::of(fixture);
        if let Ok(url) = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL") {
            if !url.is_empty() {
                repository.db =
                    rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 12)
                        .await
                        .expect("connect to the test database");
            }
        }
        repository
    }
}

fn joining(group: &str, cancel_in_progress: bool) -> Joining<'_> {
    Joining {
        group,
        cancel_in_progress,
        roll_up: true,
    }
}

impl Repository {
    /// A pipeline that joins `group` as the trigger makes one join, with a job in
    /// each of `stages`.
    async fn pipeline(&self, group: Option<&str>, stages: usize) -> (i64, Vec<i64>) {
        let tx = begin_joining(&self.db).await.expect("begin a trigger");
        if let Some(group) = group {
            pipeline_ops::acquire_pipeline_concurrency_lock(&tx, self.id, group)
                .await
                .expect("lock the group");
            make_room_for_a_pipeline(&tx, self.id, joining(group, false))
                .await
                .expect("make room");
        }
        let new = pipeline_ops::NewPipeline {
            repo_id: self.id,
            commit_sha: SHA,
            ref_name: "refs/heads/main",
            trigger_type: "push",
            triggered_by: None,
            concurrency_group: group,
            dispatch_inputs: None,
            base_branch: None,
            head_branch: None,
            previous_sha: None,
            schedule: None,
            run_name: None,
        };
        let pipeline = pipeline_ops::create_pipeline_row(&tx, new)
            .await
            .expect("create a pipeline");
        let mut jobs = Vec::new();
        for number in 0..stages {
            let stage = pipeline_ops::create_stage(&tx, pipeline.id, "stage", number as i32)
                .await
                .expect("create a stage");
            jobs.push(self.job_in(&tx, stage.id).await);
        }
        tx.commit().await.expect("commit a pipeline");
        (pipeline.id, jobs)
    }

    async fn job_in(&self, db: &impl ConnectionTrait, stage_id: i64) -> i64 {
        let job = pipeline_ops::create_job(
            db, stage_id, "job", "true", None, None, None, None, None, None, false, None, None,
            None,
        )
        .await
        .expect("create a job");
        set_deferred_condition(db, job.id, "{}")
            .await
            .expect("hold the job");
        job.id
    }

    async fn job(&self, id: i64) -> pipeline_job::Model {
        pipeline_ops::get_job(&self.db, id)
            .await
            .expect("read a job")
            .expect("the job is there")
    }

    async fn status(&self, pipeline_id: i64) -> String {
        pipeline_ops::get_pipeline(&self.db, pipeline_id)
            .await
            .expect("read a pipeline")
            .expect("the pipeline is there")
            .status
    }

    /// Release a held job, into a group when it has one.
    async fn release(&self, id: i64, joining: Option<Joining<'_>>) -> Release {
        self.release_as(id, joining, None, false).await
    }

    /// With what was seen of the group before.
    async fn release_as(
        &self,
        id: i64,
        joining: Option<Joining<'_>>,
        seen: Option<&Seen>,
        looks_again: bool,
    ) -> Release {
        let held = self.job(id).await;
        let joining = joining.map(|joining| JobJoining {
            joining,
            seen,
            looks_again,
        });
        release_deferred_job(&self.db, &held, joining, |tx| async move { (tx, Ok(())) })
            .await
            .expect("release a job")
    }

    async fn join(&self, id: i64, group: &str, cancel_in_progress: bool) -> Vec<EndedPipeline> {
        match self
            .release(id, Some(joining(group, cancel_in_progress)))
            .await
        {
            Release::Released(ended) => ended,
            other => panic!("job {id} did not join {group}: {other:?}"),
        }
    }

    /// The jobs a runner would be offered.
    async fn offered(&self) -> Vec<i64> {
        let mut offered = Vec::new();
        while let Some(job) = pipeline_ops::next_pending_job(
            &self.db,
            self.id,
            &[],
            offered.last().copied().unwrap_or(0),
            |_| true,
        )
        .await
        .expect("ask for a job")
        {
            offered.push(job.id);
        }
        offered
    }

    async fn finish(&self, id: i64) {
        let job = self.job(id).await;
        let pipeline_id = pipeline_ops::get_stage_by_id(&self.db, job.stage_id)
            .await
            .expect("read a stage")
            .expect("the stage is there")
            .pipeline_id;
        pipeline_ops::finish_embedded_job(
            &self.db,
            pipeline_id,
            job.stage_id,
            id,
            "success",
            Some(0),
            None,
            Some(chrono::Utc::now().naive_utc()),
        )
        .await
        .expect("finish a job");
    }

    async fn holder_for_the_pipeline(&self, id: i64) -> Option<i64> {
        let pipeline = pipeline::Entity::find_by_id(id)
            .one(&self.db)
            .await
            .expect("read a pipeline")
            .expect("the pipeline is there");
        waits_for(&self.db, &[pipeline])
            .await
            .expect("ask what it waits for")
            .remove(&id)
    }

    async fn holder_for_the_job(&self, id: i64) -> Option<i64> {
        jobs_wait_for(&self.db, [id])
            .await
            .expect("ask what it waits for")
            .remove(&id)
    }

    async fn turns(&self) -> u64 {
        pipeline_job_turn::Entity::find()
            .filter(pipeline_job_turn::Column::RepoId.eq(self.id))
            .count(&self.db)
            .await
            .expect("count the places")
    }
}

/// One group, one queue: a job waits for a pipeline and a pipeline for a job, one
/// at a time and in the order they came, and the newest takes the place of the one
/// that waited.
#[tokio::test]
async fn jobs_and_pipelines_wait_in_one_queue_on_every_backend() {
    let fixture = fixture().await;
    let repository = Repository::of(&fixture);
    // Its id is lower than those of the others: it joins later all the same.
    let (early, early_jobs) = repository.pipeline(None, 1).await;
    let (holder, holder_jobs) = repository.pipeline(Some("Deploy"), 1).await;
    repository.release(holder_jobs[0], None).await;
    assert_eq!(repository.offered().await, holder_jobs);

    assert!(repository
        .join(early_jobs[0], "deploy", false)
        .await
        .is_empty());
    assert_eq!(repository.offered().await, holder_jobs, "the job waits");
    assert_eq!(
        repository.holder_for_the_job(early_jobs[0]).await,
        Some(holder)
    );

    // A pipeline takes the place of the job that waits, whose pipeline ends.
    let (next, next_jobs) = repository.pipeline(Some("deploy"), 1).await;
    let replaced = repository.job(early_jobs[0]).await;
    assert_eq!(replaced.status, "canceled");
    assert!(
        replaced
            .log
            .as_deref()
            .is_some_and(|log| log.contains("a newer pipeline of the concurrency group 'deploy'")),
        "{:?}",
        replaced.log
    );
    assert_eq!(repository.status(early).await, "canceled");
    assert_eq!(repository.holder_for_the_pipeline(next).await, Some(holder));

    // And a job the place of that pipeline.
    let (_, later_jobs) = repository.pipeline(None, 1).await;
    let ended = repository.join(later_jobs[0], "deploy", false).await;
    let ended: Vec<_> = ended
        .iter()
        .map(|ended| (ended.pipeline.id, ended.by_its_last_job))
        .collect();
    assert_eq!(ended, [(next, false)]);
    assert_eq!(repository.status(next).await, "canceled");
    assert_eq!(repository.job(next_jobs[0]).await.status, "canceled");

    // The holder is done: the job has its turn, and a new pipeline waits for it.
    repository.finish(holder_jobs[0]).await;
    assert_eq!(repository.offered().await, later_jobs);
    assert_eq!(repository.holder_for_the_job(later_jobs[0]).await, None);
    let (last, last_jobs) = repository.pipeline(Some("deploy"), 1).await;
    assert_eq!(
        repository.holder_for_the_pipeline(last).await,
        Some(repository.pipeline_of(later_jobs[0]).await)
    );
    repository.release(last_jobs[0], None).await;
    assert_eq!(repository.offered().await, later_jobs, "the pipeline waits");
    assert!(
        pipeline_ops::start_job_if_active(&fixture.db, later_jobs[0], None)
            .await
            .expect("start")
    );
    assert_eq!(repository.offered().await, Vec::<i64>::new());
    repository.finish(later_jobs[0]).await;
    assert_eq!(repository.offered().await, last_jobs);
}

/// A job canceled alone leaves the others of its pipeline to go on, and what waits
/// for it is skipped or not by its own rule. The pipeline is no success, and no
/// failure either.
#[tokio::test]
async fn a_job_canceled_by_its_group_ends_only_itself_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let repository = Repository::of(&fixture);
    let (_, holder_jobs) = repository.pipeline(None, 1).await;
    repository.join(holder_jobs[0], "deploy", false).await;
    let (pipeline, jobs) = repository.pipeline(None, 2).await;
    let beside = repository
        .job_in(db, repository.job(jobs[0]).await.stage_id)
        .await;
    repository.release(beside, None).await;
    // Allowed to fail is not allowed to be left out.
    pipeline_job::Entity::update_many()
        .col_expr(pipeline_job::Column::AllowFailure, Expr::value(true))
        .filter(pipeline_job::Column::Id.eq(jobs[0]))
        .exec(db)
        .await
        .expect("allow the job to fail");
    repository.join(jobs[0], "deploy", false).await;

    let (_, newer_jobs) = repository.pipeline(None, 1).await;
    assert!(
        repository
            .join(newer_jobs[0], "deploy", false)
            .await
            .is_empty(),
        "the pipeline goes on"
    );
    assert_eq!(repository.job(jobs[0]).await.status, "canceled");
    assert_eq!(repository.status(pipeline).await, "pending");
    assert!(repository.offered().await.contains(&beside));
    repository.finish(beside).await;
    assert_eq!(repository.status(pipeline).await, "canceled");
    assert_eq!(repository.job(jobs[1]).await.status, "skipped");
}

/// `cancel-in-progress` cancels who holds the group. It stays busy until the runner
/// says that it has stopped, the registered one and the embedded one.
#[tokio::test]
async fn a_canceled_job_holds_its_group_until_it_has_stopped_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let repository = Repository::of(&fixture);
    let (runner, _) =
        runner_ops::register_runner(db, None, fixture.repo_id, "turns", "[]", None, None, None)
            .await
            .expect("register a runner");
    for embedded in [false, true] {
        for whole_pipeline in [false, true] {
            let case = format!("embedded {embedded}, whole pipeline {whole_pipeline}");
            let (pipeline, jobs) = repository.pipeline(None, 1).await;
            repository.join(jobs[0], "deploy", false).await;
            if !embedded {
                assert!(pipeline_ops::assign_job(db, jobs[0], runner.id)
                    .await
                    .expect("hand the job out"));
            }
            assert!(pipeline_ops::start_job_if_active(db, jobs[0], None)
                .await
                .expect("start"));
            if whole_pipeline {
                assert!(pipeline_ops::cancel_pipeline_chain(db, pipeline)
                    .await
                    .expect("cancel"));
            }
            let (_, next) = repository.pipeline(None, 1).await;
            let ended = repository.join(next[0], "deploy", true).await;
            assert_eq!(ended.len(), usize::from(!whole_pipeline), "{case}");
            assert_eq!(repository.status(pipeline).await, "canceled", "{case}");
            assert_eq!(repository.offered().await, Vec::<i64>::new(), "{case}");
            assert_eq!(
                repository.holder_for_the_job(next[0]).await,
                Some(pipeline),
                "{case}"
            );
            if embedded {
                has_stopped(db, jobs[0]).await.expect("say it has stopped");
            } else {
                let canceled = repository.job(jobs[0]).await;
                pipeline_ops::finish_runner_job(
                    db,
                    runner.id,
                    &canceled,
                    "failed",
                    Some(-1),
                    None,
                    None,
                )
                .await
                .expect("report the end");
            }
            assert_eq!(repository.offered().await, next, "{case}");
            assert_eq!(repository.holder_for_the_job(next[0]).await, None, "{case}");
            repository.finish(next[0]).await;
        }
    }
    // Whoever joins clears the places of those that have ended: there are the last
    // one and whom it canceled.
    assert_eq!(repository.turns().await, 2);
    let stops = runner_job_stop::Entity::find()
        .filter(runner_job_stop::Column::RepoId.eq(fixture.repo_id))
        .count(db)
        .await
        .expect("count the stops");
    assert_eq!(stops, 0);
    // Nobody may ever join the group again: the server clears it by itself, and
    // leaves whoever waits.
    let (_, waits) = repository.pipeline(None, 1).await;
    repository.join(waits[0], "commit", false).await;
    let (_, gone) = repository.pipeline(None, 1).await;
    repository.join(gone[0], "another commit", false).await;
    repository.finish(gone[0]).await;
    assert_eq!(repository.turns().await, 4);
    groups::forget_ended_jobs(db, 1000).await.expect("clear");
    assert_eq!(repository.turns().await, 1);
    assert_eq!(repository.offered().await, waits);
    // A row goes with its job, and with the repository.
    pipeline_job::Entity::delete_by_id(waits[0])
        .exec(db)
        .await
        .expect("delete a job");
    assert_eq!(repository.turns().await, 0);
    let (_, last) = repository.pipeline(None, 1).await;
    repository.join(last[0], "commit", false).await;
    assert_eq!(repository.turns().await, 1);
    rg_db::ops::repo_ops::soft_delete_unless_mirror_syncing(
        db,
        fixture.repo_id,
        chrono::Utc::now(),
    )
    .await
    .expect("delete the repository");
    assert_eq!(repository.turns().await, 0);
}

/// A job that would wait for its own pipeline is refused, whether that holds the
/// group itself or through others, and its hold stays for whoever fails it.
#[tokio::test]
async fn a_job_that_would_wait_for_itself_is_refused_on_every_backend() {
    let fixture = fixture().await;
    let repository = Repository::of(&fixture);
    let (first, first_jobs) = repository.pipeline(Some("a"), 1).await;
    let refused = |release: Release| match release {
        Release::Never(reason) => reason,
        other => panic!("it would wait for ever: {other:?}"),
    };
    for cancel_in_progress in [false, true] {
        let reason = refused(
            repository
                .release(first_jobs[0], Some(joining("A", cancel_in_progress)))
                .await,
        );
        assert!(reason.contains("of its own pipeline"), "{reason}");
    }
    assert!(repository
        .job(first_jobs[0])
        .await
        .deferred_condition
        .is_some());

    // a waits for b, b for c, and c is to wait for a.
    let (_, second_jobs) = repository.pipeline(Some("b"), 1).await;
    let (_, third_jobs) = repository.pipeline(Some("c"), 1).await;
    repository.join(first_jobs[0], "b", false).await;
    repository.join(second_jobs[0], "c", false).await;
    let reason = refused(
        repository
            .release(third_jobs[0], Some(joining("a", false)))
            .await,
    );
    assert!(reason.contains(&format!("pipeline #{first}")), "{reason}");

    // It may cancel the one it would wait for, and jobs in a row are no circle.
    let (_, fourth_jobs) = repository.pipeline(Some("d"), 1).await;
    repository.join(fourth_jobs[0], "a", false).await;
    let ended = repository.join(third_jobs[0], "a", true).await;
    let ended: Vec<i64> = ended.iter().map(|ended| ended.pipeline.id).collect();
    assert_eq!(ended.first(), Some(&first), "{ended:?}");
}

/// Pipelines whose jobs join each other's groups at the same moment, many times
/// over: one of the two is refused, and neither the locks nor the rows are left in
/// a circle.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_that_join_each_others_group_at_once_are_told_apart_on_every_backend() {
    let fixture = fixture().await;
    let repository = Repository::with_connections(&fixture).await;
    for round in 0..15 {
        let (a, b) = (format!("a{round}"), format!("b{round}"));
        let (_, in_a) = repository.pipeline(Some(&a), 1).await;
        let (_, in_b) = repository.pipeline(Some(&b), 1).await;
        let (one, other) = tokio::join!(
            repository.release(in_a[0], Some(joining(&b, false))),
            repository.release(in_b[0], Some(joining(&a, false))),
        );
        assert!(
            matches!(
                (&one, &other),
                (Release::Released(_), Release::Never(_))
                    | (Release::Never(_), Release::Released(_))
            ),
            "round {round}: {one:?} and {other:?}"
        );

        // In a ring of four, the two that close it have no pipeline in common.
        let mut ring = Vec::new();
        for place in 0..4 {
            let group = format!("ring{round}-{place}");
            ring.push(repository.pipeline(Some(&group), 1).await.1[0]);
        }
        let step = |place: usize| {
            let (repository, job) = (&repository, ring[place]);
            async move {
                let next = format!("ring{round}-{}", (place + 1) % 4);
                repository.release(job, Some(joining(&next, false))).await
            }
        };
        for place in [0, 2] {
            let release = step(place).await;
            assert!(matches!(release, Release::Released(_)), "{release:?}");
        }
        let (one, other) = tokio::join!(step(1), step(3));
        assert!(
            matches!(
                (&one, &other),
                (Release::Released(_), Release::Never(_))
                    | (Release::Never(_), Release::Released(_))
            ),
            "round {round}, a ring: {one:?} and {other:?}"
        );
    }
}

/// Triggers, jobs that join and jobs that end meet in two groups, each with the
/// pipelines of the others locked in turn. None fails, and in the end one holds
/// each group and one waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn joins_and_ends_that_meet_leave_one_and_one_on_every_backend() {
    let fixture = fixture().await;
    let repository = Repository::with_connections(&fixture).await;
    let mut held = Vec::new();
    for _ in 0..24 {
        held.push(repository.pipeline(None, 2).await.1);
    }
    let join = |repository: Repository, jobs: Vec<i64>, number: usize| async move {
        let (first, second) = if number.is_multiple_of(2) {
            ("left", "right")
        } else {
            ("right", "left")
        };
        repository
            .join(jobs[0], first, number.is_multiple_of(5))
            .await;
        if number.is_multiple_of(3) {
            repository.finish(jobs[0]).await;
        }
        repository.pipeline(Some(second), 1).await;
    };
    let mut all = tokio::task::JoinSet::new();
    for (number, jobs) in held.iter().cloned().enumerate() {
        all.spawn(join(repository.clone(), jobs, number));
    }
    tokio::time::timeout(std::time::Duration::from_secs(120), all.join_all())
        .await
        .expect("somebody waits for somebody for ever");

    for group in ["left", "right"] {
        // Whoever comes now finds one holder and takes the place of the rest.
        let (newest, _) = repository.pipeline(Some(group), 1).await;
        let key = pipeline_ops::get_pipeline(&repository.db, newest)
            .await
            .expect("read a pipeline")
            .and_then(|pipeline| pipeline.concurrency_key)
            .expect("it is in a group");
        let active = pipeline_ops::ACTIVE_WORK_STATUSES;
        let pipelines = pipeline::Entity::find()
            .filter(pipeline::Column::RepoId.eq(fixture.repo_id))
            .filter(pipeline::Column::ConcurrencyKey.eq(key.as_str()))
            .filter(pipeline::Column::Status.is_in(active))
            .filter(pipeline::Column::Id.ne(newest))
            .count(&repository.db)
            .await
            .expect("count the pipelines");
        let jobs = pipeline_job_turn::Entity::find()
            .inner_join(pipeline_job::Entity)
            .filter(pipeline_job_turn::Column::RepoId.eq(fixture.repo_id))
            .filter(pipeline_job_turn::Column::ConcurrencyKey.eq(key.as_str()))
            .filter(pipeline_job::Column::Status.is_in(active))
            .count(&repository.db)
            .await
            .expect("count the jobs");
        assert!(pipelines + jobs <= 1, "{group}: {pipelines} and {jobs}");
    }
    // A pipeline whose stage was rolled up from what was there before its lock
    // would be active with nothing left to do.
    for jobs in &held {
        let mut left = 0;
        for id in jobs {
            let status = repository.job(*id).await.status;
            left += usize::from(pipeline_ops::is_active_pipeline_work(&status));
        }
        let status = repository
            .status(repository.pipeline_of(jobs[0]).await)
            .await;
        assert_eq!(
            pipeline_ops::is_active_pipeline_work(&status),
            left > 0,
            "{jobs:?} left {left}, and the pipeline is {status}"
        );
    }
    let _ = groups::turn_of_job(&repository.db, held[0][0])
        .await
        .expect("read a place");
}

impl Repository {
    async fn pipeline_of(&self, job_id: i64) -> i64 {
        let stage_id = self.job(job_id).await.stage_id;
        pipeline_ops::get_stage_by_id(&self.db, stage_id)
            .await
            .expect("read a stage")
            .expect("the stage is there")
            .pipeline_id
    }
}

/// A job is about to join a group that one of a newer commit has come to since git was
/// read. It is told so, and leaves the group alone once it knows.
#[tokio::test]
async fn a_job_leaves_a_group_to_one_of_a_newer_commit_on_every_backend() {
    let ours = fixture().await;
    let repository = Repository::of(&ours);
    for cancels in [true, false] {
        let group = format!("late-{cancels}");
        let (older, jobs) = repository.pipeline(None, 1).await;
        let (newer, newer_jobs) = repository.pipeline(None, 1).await;
        pipeline::Entity::update_many()
            .col_expr(
                pipeline::Column::CommitSha,
                rg_db::sea_orm::sea_query::Expr::value("2".repeat(40)),
            )
            .filter(pipeline::Column::Id.eq(newer))
            .exec(&repository.db)
            .await
            .expect("give a pipeline another commit");
        let joining = Some(joining(&group, cancels));
        let nobody = Seen::default();
        repository.join(newer_jobs[0], &group, cancels).await;

        let release = repository
            .release_as(jobs[0], joining, Some(&nobody), true)
            .await;
        assert!(matches!(release, Release::Unseen), "{release:?}");
        let seen = Seen {
            others: vec![newer],
            newer: vec![newer],
        };
        let release = repository
            .release_as(jobs[0], joining, Some(&seen), false)
            .await;
        assert!(
            matches!(release, Release::Late(by) if by == newer),
            "{release:?}"
        );
        assert!(repository.job(jobs[0]).await.deferred_condition.is_some());
        assert_eq!(repository.job(newer_jobs[0]).await.status, "pending");
        assert_eq!(repository.status(newer).await, "pending");

        // The newer one was looked at, and is not newer after all.
        let seen = Seen {
            others: vec![newer],
            newer: Vec::new(),
        };
        let release = repository
            .release_as(jobs[0], joining, Some(&seen), true)
            .await;
        assert!(matches!(release, Release::Released(_)), "{release:?}");
        let left = if cancels { "canceled" } else { "pending" };
        assert_eq!(repository.job(newer_jobs[0]).await.status, left);
        assert_eq!(repository.status(older).await, "pending");
    }
}

impl Repository {
    /// Release a held job into `group` and leave it to somebody to approve.
    async fn join_to_be_approved(&self, id: i64, group: &str) {
        let held = self.job(id).await;
        let joining = JobJoining {
            joining: joining(group, false),
            seen: None,
            looks_again: false,
        };
        let released = release_deferred_job(&self.db, &held, Some(joining), |tx| async move {
            let gated = pipeline_ops::update_job_result(
                &tx,
                id,
                "waiting_approval",
                None,
                None,
                None,
                None,
            );
            let gated = gated.await;
            (tx, gated)
        })
        .await
        .expect("release a job to be approved");
        assert!(matches!(released, Release::Released(_)), "{released:?}");
    }

    async fn approve(&self, id: i64) -> pipeline_ops::ApprovalRelease {
        let pipeline_id = self.pipeline_of(id).await;
        let stage_id = self.job(id).await.stage_id;
        pipeline_ops::release_approved_job_and_resume_approval_chain(
            &self.db,
            pipeline_id,
            stage_id,
            id,
        )
        .await
        .expect("approve a job")
    }
}

/// W24JG-R1: a job is approved while another of its stage waits for the group it
/// holds. The runner in the server, which is still at the stage then, is not told to
/// leave.
#[tokio::test]
async fn a_job_is_approved_while_another_waits_for_its_group_on_every_backend() {
    let fixture = fixture().await;
    let repository = Repository::of(&fixture);
    let (pipeline, jobs) = repository.pipeline(None, 2).await;
    let stage = repository.job(jobs[0]).await.stage_id;
    let waits = repository.job_in(&fixture.db, stage).await;
    repository.join_to_be_approved(jobs[0], "deploy").await;
    repository.join(waits, "deploy", false).await;
    assert_eq!(repository.status(pipeline).await, "pending");
    assert_eq!(repository.offered().await, Vec::<i64>::new());

    let approved = repository.approve(jobs[0]).await;
    assert!(
        approved.released && !approved.resumed_pipeline,
        "{approved:?}"
    );
    assert_eq!(repository.offered().await, [jobs[0]]);
    let leaves = pipeline_ops::pause_embedded_stage_at_gate(
        &fixture.db,
        pipeline,
        stage,
        "waiting_approval",
    );
    assert!(!leaves.await.expect("ask to leave"));
    assert!(!repository.approve(jobs[0]).await.released, "twice");
    repository.finish(jobs[0]).await;
    assert_eq!(repository.offered().await, [waits]);

    // Not before its stage: what is ahead has not finished.
    repository.release(jobs[1], None).await;
    pipeline_ops::update_job_result(
        &fixture.db,
        jobs[1],
        "waiting_approval",
        None,
        None,
        None,
        None,
    )
    .await
    .expect("gate the job of the next stage");
    assert!(!repository.approve(jobs[1]).await.released);
    repository.finish(waits).await;
    let next = repository.job(jobs[1]).await.stage_id;
    assert!(
        pipeline_ops::pause_initial_stage_at_manual(&fixture.db, pipeline, next)
            .await
            .expect("park the pipeline")
    );
    assert_eq!(repository.status(pipeline).await, "waiting_approval");
    let approved = repository.approve(jobs[1]).await;
    assert!(
        approved.released && approved.resumed_pipeline,
        "{approved:?}"
    );
    repository.finish(jobs[1]).await;
    assert_eq!(repository.status(pipeline).await, "success");
}

/// W24JG-R2: a pipeline that waits for a person ends when its group cancels the job it
/// waits with, or goes on with what is to run after that. It does so whoever rolls the
/// others up.
#[tokio::test]
async fn a_parked_pipeline_that_loses_its_job_is_not_left_there_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let repository = Repository::of(&fixture);
    for roll_up in [false, true] {
        for stages in [1, 2] {
            let (pipeline, jobs) = repository.pipeline(None, stages).await;
            let after = jobs.get(1).copied();
            if let Some(after) = after {
                repository.release(after, None).await;
                pipeline_job::Entity::update_many()
                    .col_expr(
                        pipeline_job::Column::WhenCondition,
                        Expr::value(pipeline_ops::RUNS_AFTER_FAILURE_WHEN),
                    )
                    .filter(pipeline_job::Column::Id.eq(after))
                    .exec(db)
                    .await
                    .expect("have the job run after a failure");
            }
            let case = format!("roll_up {roll_up}, {stages} stages");
            repository.join_to_be_approved(jobs[0], &case).await;
            assert_eq!(repository.status(pipeline).await, "waiting_approval");

            let (newer, newer_jobs) = repository.pipeline(None, 1).await;
            let joining = Joining {
                group: &case,
                cancel_in_progress: true,
                roll_up,
            };
            let Release::Released(ended) = repository.release(newer_jobs[0], Some(joining)).await
            else {
                panic!("{case}: it did not join");
            };
            let ended: Vec<_> = ended
                .iter()
                .map(|ended| {
                    let status = ended.pipeline.status.as_str();
                    (ended.pipeline.id, status, ended.by_its_last_job)
                })
                .collect();
            assert_eq!(repository.job(jobs[0]).await.status, "canceled", "{case}");
            if let Some(after) = after {
                assert_eq!(ended, [(pipeline, "pending", false)], "{case}");
                assert!(repository.offered().await.contains(&after), "{case}");
                repository.finish(after).await;
            } else {
                assert_eq!(ended, [(pipeline, "canceled", true)], "{case}");
            }
            assert_eq!(repository.status(pipeline).await, "canceled", "{case}");
            repository.finish(newer_jobs[0]).await;
            assert_eq!(repository.status(newer).await, "success");
        }
    }
}
