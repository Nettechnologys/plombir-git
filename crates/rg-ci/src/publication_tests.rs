//! A pipeline is published although the database refused its transaction for the
//! sake of another writer (card_8fc4e27cb372).

use super::matrix_tests::{concurrency_trigger, trigger_fixture};
use super::*;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, ConnectionTrait, EntityTrait, QueryOrder};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// An engine whose write pool is refused at once while another connection
/// writes, and how often it was. What goes past that pool would wait instead.
async fn refused_engine(temp: &Path) -> (CiEngine, Arc<AtomicUsize>) {
    let url = format!("sqlite://{}", temp.join("refused.db").display());
    let mut writes = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
        .await
        .unwrap();
    writes
        .execute_unprepared("PRAGMA busy_timeout = 0")
        .await
        .unwrap();
    let refused = Arc::new(AtomicUsize::new(0));
    let count = refused.clone();
    writes.set_metric_callback(move |info| {
        if info.failed {
            count.fetch_add(1, Ordering::SeqCst);
        }
    });
    (CiEngine::new().with_write_pool(writes), refused)
}

/// Let `publishing` run into the open transaction `ahead`, and commit that one
/// once it has.
async fn behind<T>(
    ahead: sea_orm::DatabaseTransaction,
    refused: &AtomicUsize,
    publishing: impl std::future::Future<Output = Result<T>>,
) -> T {
    let commit = async {
        while refused.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        ahead.commit().await.unwrap();
    };
    let both = async { tokio::join!(publishing, commit) };
    let (published, ()) = tokio::time::timeout(std::time::Duration::from_secs(60), both)
        .await
        .expect("the database refused the write pool");
    published.expect("the pipeline is published once the other writer is through")
}

/// The one that was in the way published a pipeline of the same branch. Whether
/// that one is of a newer or of an older commit is asked after the refusal.
#[tokio::test]
async fn a_refused_pipeline_is_published_once_and_looks_at_its_group_again() {
    const CONFIG: &[u8] =
        b"concurrency:\n  group: deploy\n  cancel_in_progress: true\nbuild:\n  script: [echo one]\n";
    for (is_newer_ahead, statuses) in [
        (true, ["pending", "canceled"]),
        (false, ["canceled", "pending"]),
    ] {
        let (temp, old, db, user, repo) =
            trigger_fixture(&[(".plombir-git-ci.yml", CONFIG)], "refused.db").await;
        let git = |args: &[&str]| {
            let output = rg_git::cli_gateway::global_gateway()
                .as_ref()
                .unwrap()
                .run(args, Some(temp.path()))
                .unwrap();
            assert!(output.success(), "git {args:?}");
            output.stdout_str().trim().to_owned()
        };
        git(&["commit", "-q", "--allow-empty", "-m", "newer"]);
        let new = git(&["rev-parse", "HEAD"]);
        git(&["update-ref", "refs/heads/work", &new]);
        let (theirs, ours) = if is_newer_ahead {
            (&new, &old)
        } else {
            (&old, &new)
        };
        let (engine, refused) = refused_engine(temp.path()).await;

        let ahead = db.begin().await.unwrap();
        rg_db::ops::pipeline_ops::acquire_pipeline_concurrency_lock(&ahead, repo.id, "deploy")
            .await
            .unwrap();
        rg_db::ops::pipeline_ops::create_pipeline_row(
            &ahead,
            rg_db::ops::pipeline_ops::NewPipeline {
                repo_id: repo.id,
                commit_sha: theirs,
                ref_name: "refs/heads/work",
                trigger_type: "push",
                triggered_by: None,
                concurrency_group: Some("deploy"),
                dispatch_inputs: None,
                base_branch: None,
                head_branch: None,
                previous_sha: None,
                schedule: None,
                run_name: None,
            },
        )
        .await
        .unwrap();
        let publishing = trigger_pipeline_with_engine(
            TriggerPipelineParams {
                ref_name: "refs/heads/work",
                ..concurrency_trigger(&db, temp.path(), repo.id, ours, user.id, "push")
            },
            &engine,
        );
        let published = behind(ahead, &refused, publishing).await;

        let pipelines = rg_db::entities::pipeline::Entity::find()
            .order_by_asc(rg_db::entities::pipeline::Column::Id)
            .all(&db)
            .await
            .unwrap();
        let found: Vec<_> = pipelines
            .iter()
            .map(|pipeline| (pipeline.commit_sha.as_str(), pipeline.status.as_str()))
            .collect();
        assert_eq!(
            found,
            [(theirs.as_str(), statuses[0]), (ours, statuses[1])],
            "a newer one is ahead: {is_newer_ahead}"
        );
        assert_eq!(pipelines[1].id, published);
    }
}

/// W23S-N1: what settles a pipeline on its arrival writes where the pipeline was
/// written, and not among the readers.
#[tokio::test]
async fn a_published_pipeline_is_settled_through_the_write_pool() {
    const CONFIG: &[u8] = b"release:\n  when: manual\n  script: [echo one]\n";
    let (temp, sha, db, user, repo) =
        trigger_fixture(&[(".plombir-git-ci.yml", CONFIG)], "settled.db").await;
    let url = format!("sqlite://{}", temp.path().join("settled.db").display());
    let [reads, writes] =
        [0, 1].map(|_| rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1));
    let (reads, writes) = (reads.await.unwrap(), writes.await.unwrap());
    reads
        .execute_unprepared("PRAGMA query_only = ON")
        .await
        .unwrap();

    let published = trigger_pipeline_with_engine(
        concurrency_trigger(&reads, temp.path(), repo.id, &sha, user.id, "push"),
        &CiEngine::new().with_write_pool(writes),
    )
    .await
    .expect("nothing is written among the readers");

    let pipeline = rg_db::entities::pipeline::Entity::find_by_id(published)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pipeline.status, "manual", "it waits at its gate");
}

/// The attempt of an agent run gets its one pipeline, too.
#[tokio::test]
async fn the_refused_pipeline_of_an_agent_run_is_published_once() {
    let (temp, sha, db, user, repo) = trigger_fixture(&[("README.md", b"hi")], "refused.db").await;
    let now = chrono::Utc::now();
    let run = rg_db::entities::agent_run::ActiveModel {
        bot_id: Set(user.id),
        repository_id: Set(repo.id),
        iteration: Set(1),
        triggered_by: Set(user.id),
        trigger_key: Set("refused".into()),
        status: Set("queued".into()),
        active: Set(Some(true)),
        created_at: Set(now),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();
    let attempt = rg_db::entities::agent_run_attempt::ActiveModel {
        run_id: Set(run.id),
        attempt: Set(1),
        created_at: Set(now),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();
    let (engine, refused) = refused_engine(temp.path()).await;

    let ahead = db.begin().await.unwrap();
    rg_db::ops::pipeline_ops::acquire_pipeline_concurrency_lock(&ahead, repo.id, "other")
        .await
        .unwrap();
    let publishing = enqueue_agent_run_with_engine(
        rg_core::ci::AgentRunPipelineParams {
            db: &db,
            repo_root: temp.path(),
            repo_path: temp.path(),
            repo_id: repo.id,
            commit_sha: &sha,
            ref_name: "refs/heads/main",
            image: "agent:1",
            command: "agent",
            runner_tags: &[],
            timeout_secs: 60,
            triggered_by: Some(user.id),
            attempt_id: attempt.id,
            docker_enabled: false,
            external_runners: true,
            allow_host_runner: false,
            jwt_secret: None,
            encryption_key: None,
            external_url: None,
        },
        &engine,
    );
    let published = behind(ahead, &refused, publishing).await;

    let pipelines = rg_db::entities::pipeline::Entity::find()
        .all(&db)
        .await
        .unwrap();
    let ids: Vec<_> = pipelines.iter().map(|pipeline| pipeline.id).collect();
    assert_eq!(ids, [published]);
    let attempt = rg_db::entities::agent_run_attempt::Entity::find_by_id(attempt.id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(attempt.pipeline_id, Some(published));
}
