//! card_76d60cbcebca (issue #142): a pipeline every job of which was skipped is
//! `skipped`. No rule, automatic merge or merge queue takes it for a green one, and
//! whoever started it or listens is told so.

use std::sync::Arc;
use std::time::Duration;

use reqwest::Method;
use serde_json::{json, Value};

use super::merge_queue_ci_tests::{merge_of, QueueFixture};

/// A job of `events` that is for `wanted` alone, and with `later` one that needs it, so
/// that it is decided only when its stage is reached.
fn workflow(events: &str, wanted: &str, later: bool) -> String {
    let steps = "    runs-on: ubuntu-latest\n    steps:\n      - run: echo ran\n";
    let after = if later {
        format!("  after:\n    needs: test\n{steps}")
    } else {
        String::new()
    };
    format!("on: {events}\njobs:\n  test:\n    if: github.event_name == '{wanted}'\n{steps}{after}")
}

/// Both runners, and a pipeline that ends as it is published or later.
const KINDS: [(&str, bool, bool); 4] = [
    ("embedded-once", false, false),
    ("embedded-later", false, true),
    ("external-once", true, false),
    ("external-later", true, true),
];

/// A pull request of `feature` into `main` with the workflow on both, on a server that
/// runs it.
async fn stand(owner: &str, workflow: &str, external: bool) -> QueueFixture {
    let files = [(".gitea/workflows/ci.yml", workflow)];
    QueueFixture::build_on(owner, "app", &files, |state| {
        state.ci_engine = Arc::new(rg_ci::CiEngine::new());
        state.external_runners = external;
        state.allow_host_runner = !external;
    })
    .await
}

impl QueueFixture {
    async fn ask(&self, owner: &str, method: Method, path: &str, body: Value) -> (u16, Value) {
        let answer = reqwest::Client::new()
            .request(
                method,
                format!("{}/api/v1/repos/{owner}/app{path}", self.base),
            )
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = answer.status().as_u16();
        let text = answer.text().await.unwrap();
        let body = serde_json::from_str(&text).unwrap_or(Value::String(text));
        (status, body)
    }

    fn main(&self) -> String {
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        let output = git
            .run(&["rev-parse", "refs/heads/main"], Some(&self.bare))
            .unwrap();
        assert!(output.success(), "{}", output.stderr_str());
        output.stdout_str().trim().to_string()
    }

    /// Let a registered runner ask for work, and get none: that is when a server of
    /// external runners decides what waits.
    async fn a_runner_asks(&self, name: &str) {
        let runner = self.runner(name).await;
        let given = runner.poll_briefly(&self.base, "none").await;
        assert!(given.is_none(), "{given:?}");
    }

    async fn is_skipped(&self, pipeline_id: i64) {
        let last = std::sync::Mutex::new(String::new());
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let pipeline = rg_db::ops::pipeline_ops::get_pipeline(&self.db, pipeline_id).await;
                let status = pipeline.unwrap().unwrap().status;
                if status == "skipped" {
                    break;
                }
                *last.lock().unwrap() = status;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the pipeline is {}", last.lock().unwrap()));
    }

    /// The latest pipeline of `trigger`, once there is one.
    async fn pipeline_of(&self, trigger: &str) -> i64 {
        use rg_db::entities::pipeline;
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let found = pipeline::Entity::find()
                    .filter(pipeline::Column::TriggerType.eq(trigger))
                    .order_by_desc(pipeline::Column::Id)
                    .one(&self.db)
                    .await
                    .unwrap();
                if let Some(pipeline) = found {
                    break pipeline.id;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no pipeline of {trigger}"))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_with_nothing_to_run_is_answered_shown_and_told_as_skipped() {
    use sea_orm::EntityTrait;

    for (kind, external, later) in KINDS {
        let owner = format!("told-{kind}");
        let events = "[push, workflow_dispatch]";
        let stand = stand(&owner, &workflow(events, "pull_request", later), external).await;
        let (status, hook) = stand
            .ask(
                &owner,
                Method::POST,
                "/hooks",
                json!({ "url": "https://hooks.example.invalid/ci", "events": ["ci.status"] }),
            )
            .await;
        assert_eq!(status, 201, "{kind}: {hook}");

        let mut runs = Vec::new();
        let (status, run) = stand
            .ask(
                &owner,
                Method::POST,
                "/pipelines",
                json!({ "ref": "feature" }),
            )
            .await;
        assert_eq!(status, 201, "{kind}: {run}");
        runs.push(run);
        let again = format!("/pipelines/{}/retry", runs[0]["id"]);
        let (status, run) = stand.ask(&owner, Method::POST, &again, json!({})).await;
        assert_eq!(status, 201, "{kind}: {run}");
        runs.push(run);
        for run in &runs {
            if later {
                assert_ne!(run["status"], "success", "{kind}");
            } else {
                assert_eq!(run["status"], "skipped", "{kind}: it is over already");
            }
        }
        if external && later {
            assert_eq!(
                runs[0]["status"], "pending",
                "{kind}: nobody has asked for it"
            );
            stand.a_runner_asks("asks").await;
        }

        for run in &runs {
            let id = run["id"].as_i64().unwrap();
            stand.is_skipped(id).await;
            let path = format!("/pipelines/{id}");
            let (_, shown) = stand.ask(&owner, Method::GET, &path, json!({})).await;
            assert_eq!(shown["pipeline"]["status"], "skipped", "{kind}: {shown}");
            assert!(
                shown["pipeline"]["finished_at"].is_string(),
                "{kind}: {shown}"
            );
            for stage in shown["stages"].as_array().expect("the stages") {
                assert_eq!(stage["stage"]["status"], "skipped", "{kind}: {shown}");
            }
        }

        let hook = hook["id"].as_i64().expect("the hook");
        let told = || async {
            let sent = rg_core::webhook::service::list_deliveries(&stand.db, hook).await;
            let mut told: Vec<_> = sent
                .unwrap()
                .into_iter()
                .map(|sent| {
                    let body = sent.request_payload.expect("a body");
                    let body: Value = serde_json::from_str(&body).unwrap();
                    (body["pipeline_id"].as_i64(), body["status"].clone())
                })
                .collect();
            told.sort_by_key(|(id, _)| *id);
            told
        };
        let expected: Vec<_> = runs
            .iter()
            .map(|run| (run["id"].as_i64(), json!("skipped")))
            .collect();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while told().await.len() < expected.len() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Long enough for one more, were there any.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(told().await, expected, "{kind}");
        // Nothing has failed. The pull request of this very commit is its author's.
        let notices = rg_db::entities::notification::Entity::find()
            .all(&stand.db)
            .await
            .unwrap();
        assert!(notices.is_empty(), "{kind}: {notices:?}");
    }
}

/// The scenario of the issue: the rule asks for a green pipeline and names no checks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_skipped_pipeline_merges_nothing_into_a_branch_that_asks_for_a_green_one() {
    use sea_orm::ConnectionTrait;

    let runs = "on: pull_request\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ran\n  deploy:\n    if: github.event_name == 'push'\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ran\n";
    let rule = json!({
        "branch_name": "main", "require_pr": true, "require_status_check": true,
    });
    for (kind, external, later) in KINDS {
        let owner = format!("rule-{kind}");
        let stand = stand(&owner, &workflow("pull_request", "push", later), external).await;
        let (status, body) = stand
            .ask(&owner, Method::POST, "/branches/protection", rule.clone())
            .await;
        assert_eq!(status, 201, "{kind}: {body}");
        let pipeline = stand.pipeline_of("pull_request").await;
        // It waits for the pipeline, and is looked at when that ends.
        let auto = format!("{}/api/v1/repos/{owner}/app/pulls/1/auto-merge", stand.base);
        let auto = merge_of(&auto, &stand.token).await;
        let (status, waits) = stand
            .ask(&owner, Method::PUT, "/pulls/1/auto-merge", auto.clone())
            .await;
        assert_eq!(status, 200, "{kind}: {waits}");
        assert_eq!(waits["status"], "pending", "{kind}: {waits}");
        if external && later {
            stand.a_runner_asks("asks").await;
        }
        stand.is_skipped(pipeline).await;

        let before = stand.main();
        // One an older server has stored is judged by its jobs.
        for stored in ["skipped", "success"] {
            let old = format!("UPDATE pipelines SET status = '{stored}' WHERE id = {pipeline}");
            stand.db.execute_unprepared(&old).await.unwrap();
            let (status, refused) = stand
                .ask(&owner, Method::POST, "/pulls/1/merge", auto.clone())
                .await;
            assert_eq!(status, 403, "{kind}, {stored}: {refused}");
            let refused = refused.to_string();
            assert!(
                refused.contains(&format!("every job of pipeline #{pipeline} was skipped"))
                    && refused.contains("let at least one job run"),
                "{kind}, {stored}: {refused}"
            );
            // What the regular pass does with it.
            stand.state.run_auto_merges(&mut Default::default()).await;
            assert_eq!(stand.main(), before, "{kind}, {stored}: `main` has moved");
        }
    }

    // A job that ran beside a skipped one is enough.
    let stand = stand("rule-runs", runs, false).await;
    let (status, body) = stand
        .ask("rule-runs", Method::POST, "/branches/protection", rule)
        .await;
    assert_eq!(status, 201, "{body}");
    let pipeline = stand.pipeline_of("pull_request").await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let row = rg_db::ops::pipeline_ops::get_pipeline(&stand.db, pipeline).await;
        let status = row.unwrap().unwrap().status;
        if status == "success" {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "it is {status}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let url = format!("{}/api/v1/repos/rule-runs/app/pulls/1/merge", stand.base);
    let merge = merge_of(&url, &stand.token).await;
    let before = stand.main();
    let (status, merged) = stand
        .ask("rule-runs", Method::POST, "/pulls/1/merge", merge)
        .await;
    assert_eq!(status, 200, "{merged}");
    assert_ne!(stand.main(), before);
}

/// A merge group whose pipeline ran nothing leaves the queue with the reason, and the
/// next one is taken. Nobody but the pipeline wakes the queue here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_group_nothing_has_checked_leaves_the_queue() {
    use sea_orm::ConnectionTrait;

    // "old" is one that an older server has stored as a success, found by a regular pass.
    let kinds = KINDS
        .into_iter()
        .map(|(kind, external, later)| (kind, external, later, false))
        .chain([("old", true, true, true)]);
    for (kind, external, later, old) in kinds {
        let owner = format!("group-{kind}");
        let stand = stand(&owner, &workflow("merge_group", "push", later), external).await;
        // The second pull request lets the job run.
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        let worktree = stand.worktree.path();
        let run = |args: &[&str]| {
            let done = git.run(args, Some(worktree)).unwrap();
            done.ensure_success().unwrap();
        };
        run(&["checkout", "-q", "-b", "second", "main"]);
        std::fs::write(
            worktree.join(".gitea/workflows/ci.yml"),
            workflow("merge_group", "merge_group", false),
        )
        .unwrap();
        run(&["commit", "-qam", "second"]);
        run(&["push", "-q", "origin", "second"]);
        let (status, second) = stand
            .ask(
                &owner,
                Method::POST,
                "/pulls",
                json!({ "title": "Next", "head": "second", "base": "main" }),
            )
            .await;
        assert_eq!(status, 201, "{kind}: {second}");
        let second = second["id"].as_i64().expect("the second pull request");
        let before = stand.main();

        for number in [1, 2] {
            let path = format!("/pulls/{number}/merge-queue");
            let url = format!("{}/api/v1/repos/{owner}/app{path}", stand.base);
            let merge = merge_of(&url, &stand.token).await;
            let (status, queued) = stand.ask(&owner, Method::PUT, &path, merge).await;
            assert_eq!(status, 200, "{kind}: {queued}");
        }
        let group = {
            use rg_db::entities::pipeline;
            use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
            pipeline::Entity::find()
                .filter(pipeline::Column::TriggerType.eq("merge_group"))
                .order_by_asc(pipeline::Column::Id)
                .one(&stand.db)
                .await
                .unwrap()
                .expect("the pipeline of the first group")
                .id
        };
        let next = || async {
            rg_db::ops::merge_queue_ops::find_by_pr(&stand.db, second)
                .await
                .unwrap()
                .expect("the second entry")
        };
        if external && later {
            assert_eq!(stand.entry().await.status, "queued", "{kind}");
            assert_eq!(next().await.merge_group_pipeline_id, None, "{kind}");
        }
        if old {
            stand
                .db
                .execute_unprepared(&format!(
                    "UPDATE pipeline_jobs SET status = 'skipped', deferred_condition = NULL; \
                     UPDATE pipeline_stages SET status = 'success'; \
                     UPDATE pipelines SET status = 'success' WHERE id = {group}"
                ))
                .await
                .unwrap();
            stand.state.run_merge_queues().await;
        } else if external && later {
            stand
                .runner("asks")
                .await
                .poll_briefly(&stand.base, "none")
                .await;
        }

        let entry = stand.leaves_the_queue().await;
        assert_eq!(entry.status, "failed", "{kind}: {entry:?}");
        let reason = entry.failure_reason.unwrap_or_default();
        assert!(
            reason.contains(&format!(
                "every job of merge-group pipeline #{group} was skipped"
            )) && reason.contains("`merge_group`"),
            "{kind}: {reason}"
        );
        if !old {
            stand.is_skipped(group).await;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let next = next().await;
            // The embedded runner runs the second group, and it is merged.
            let taken = if external {
                next.merge_group_pipeline_id.is_some()
            } else {
                next.status == "merged"
            };
            if taken {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{kind}: the second one is not taken: {next:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let first = rg_db::ops::pull_request_ops::find_by_id(&stand.db, stand.pr_id).await;
        assert_eq!(first.unwrap().unwrap().state, "open", "{kind}");
        if external {
            assert_eq!(stand.main(), before, "{kind}: `main` has moved");
        }
    }
}
