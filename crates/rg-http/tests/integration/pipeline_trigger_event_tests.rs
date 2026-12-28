//! card_e87a1b6f9633: `pipeline.trigger_type` is the *event name*, not a label.
//!
//! It is what `Workflow::matches_event` is asked about and what reaches the job
//! as `CI_EVENT` / `${{ github.event_name }}`. The Run button used to send
//! `"manual"` and Retry `"retry"` — two words no `on:` clause can carry — so a
//! repository whose CI lives in `.gitea/workflows/` got an error back from both
//! buttons for a completely valid file, and `github.event_name` inside a job was
//! a name that exists nowhere in the Actions vocabulary.
//!
//! `rg-ci`'s own tests cover the matcher; these cover what the handlers *send*,
//! which is the half the matcher cannot fix on its own.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::common::{build_test_app_state, register_full, setup_test_db, wait_for_listener};
use tokio::sync::Notify;

struct TriggerGate {
    entered: Notify,
    release: Notify,
}

#[derive(Default)]
struct RecordingCiEngine {
    config_verdict: Mutex<Option<Result<bool, String>>>,
    triggered: Mutex<Vec<String>>,
    refs: Mutex<Vec<String>>,
    dispatch_inputs: Mutex<Vec<std::collections::HashMap<String, String>>>,
    /// The other two values a retry has to replay off the pipeline row
    /// (card_74d58ec3ac1e). Recorded as `Option` because "the run had none" is
    /// the answer that has to survive too: `Some(default branch)` would be the
    /// engine inventing one.
    base_branches: Mutex<Vec<Option<String>>>,
    /// The pull request's source branch, `github.head_ref` (card_af3833480552).
    head_branches: Mutex<Vec<Option<String>>>,
    previous_shas: Mutex<Vec<Option<String>>>,
    dispatch_schema: Mutex<rg_core::ci::WorkflowDispatchSchema>,
    schema_queries: Mutex<Vec<(PathBuf, String)>>,
    pipeline_ids: Mutex<Vec<i64>>,
    gate: Mutex<Option<Arc<TriggerGate>>>,
    no_match_ref: Mutex<Option<String>>,
}

impl RecordingCiEngine {
    fn gate_next_trigger(&self) -> Arc<TriggerGate> {
        let gate = Arc::new(TriggerGate {
            entered: Notify::new(),
            release: Notify::new(),
        });
        let previous = self.gate.lock().unwrap().replace(gate.clone());
        assert!(
            previous.is_none(),
            "only one trigger can be gated at a time"
        );
        gate
    }

    fn refuse_next_trigger_for_ref(&self, ref_name: &str) {
        let previous = self
            .no_match_ref
            .lock()
            .unwrap()
            .replace(ref_name.to_string());
        assert!(
            previous.is_none(),
            "only one refusal can be armed at a time"
        );
    }
}

impl rg_core::ci::CiTrigger for RecordingCiEngine {
    fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
        true
    }

    fn has_ci_config_checked(&self, _repo_path: &Path, _commit_sha: &str) -> anyhow::Result<bool> {
        match &*self.config_verdict.lock().unwrap() {
            Some(Ok(present)) => Ok(*present),
            Some(Err(message)) => anyhow::bail!("{message}"),
            None => Ok(true),
        }
    }

    fn has_workflow_for_event(&self, _query: rg_core::ci::WorkflowEventQuery<'_>) -> bool {
        true
    }

    fn workflow_dispatch_schema(
        &self,
        query: rg_core::ci::WorkflowDispatchSchemaQuery<'_>,
    ) -> anyhow::Result<rg_core::ci::WorkflowDispatchSchema> {
        self.schema_queries
            .lock()
            .unwrap()
            .push((query.repo_path.to_path_buf(), query.commit_sha.to_owned()));
        Ok(self.dispatch_schema.lock().unwrap().clone())
    }

    fn trigger_pipeline<'a>(
        &'a self,
        params: rg_core::ci::TriggerPipelineParams<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<i64>> + Send + 'a>> {
        let event = params.trigger_type.to_string();
        let ref_name = params.ref_name.to_string();
        let inputs = params.inputs.cloned().unwrap_or_default();
        let base_branch = params.base_branch.map(str::to_string);
        let head_branch = params.head_branch.map(str::to_string);
        let previous_sha = params.previous_sha.map(str::to_string);
        let gate = self.gate.lock().unwrap().take();
        let no_match_ref = self.no_match_ref.lock().unwrap().take();
        Box::pin(async move {
            if let Some(ref_name) = no_match_ref {
                return Err(anyhow::Error::new(rg_core::ci::NoMatchingCiJobs::new(
                    ref_name,
                )));
            }
            let build_full_graph = gate.is_some();
            if let Some(gate) = &gate {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
            self.triggered.lock().unwrap().push(event);
            self.refs.lock().unwrap().push(ref_name);
            // The real engine records the caller's dispatch inputs on the row
            // so a retry can replay them; the double has to do the same or the
            // retry handler is tested against a row production never writes.
            let stored_inputs = (!inputs.is_empty())
                .then(|| serde_json::to_string(&inputs))
                .transpose()?;
            self.dispatch_inputs.lock().unwrap().push(inputs);
            self.base_branches.lock().unwrap().push(base_branch.clone());
            self.head_branches.lock().unwrap().push(head_branch.clone());
            self.previous_shas
                .lock()
                .unwrap()
                .push(previous_sha.clone());
            let pipeline = rg_db::ops::pipeline_ops::create_pipeline_row(
                params.db,
                rg_db::ops::pipeline_ops::NewPipeline {
                    repo_id: params.repo_id,
                    commit_sha: params.commit_sha,
                    ref_name: params.ref_name,
                    trigger_type: params.trigger_type,
                    triggered_by: params.triggered_by,
                    concurrency_group: None,
                    dispatch_inputs: stored_inputs.as_deref(),
                    base_branch: base_branch.as_deref(),
                    head_branch: head_branch.as_deref(),
                    previous_sha: previous_sha.as_deref(),
                    schedule: None,
                    run_name: None,
                },
            )
            .await?;
            if build_full_graph {
                let stage =
                    rg_db::ops::pipeline_ops::create_stage(params.db, pipeline.id, "race-stage", 0)
                        .await?;
                rg_db::ops::pipeline_ops::create_job(
                    params.db,
                    stage.id,
                    "race-job",
                    "echo should-not-run",
                    None,
                    Some(r#"["linux"]"#),
                    None,
                    None,
                    None,
                    None,
                    false,
                    None,
                    None,
                    None,
                )
                .await?;
            }
            self.pipeline_ids.lock().unwrap().push(pipeline.id);
            Ok(pipeline.id)
        })
    }

    fn resume_pipeline<'a>(
        &'a self,
        _params: rg_core::ci::ResumePipelineParams<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
}

struct Harness {
    base: String,
    token: String,
    db: rg_db::DatabaseConnection,
    repo_id: i64,
    owner: String,
    repo_path: PathBuf,
    engine: Arc<RecordingCiEngine>,
    delivery_tracker: rg_core::task_tracker::TaskTracker,
}

impl Harness {
    /// Let every detached post-push hook finish, then forget what it recorded.
    ///
    /// The fixture commit runs the same hooks a `git push` does and triggers a
    /// `push` pipeline of its own, on a task the request does not wait for — so
    /// without this the assertion below races that task instead of reading the
    /// button's own trigger.
    async fn settle(&self) {
        self.delivery_tracker.close();
        tokio::time::timeout(
            std::time::Duration::from_secs(120),
            self.delivery_tracker.wait(),
        )
        .await
        .expect("post-push hooks drained within timeout");
        self.delivery_tracker.reopen();
        self.engine.triggered.lock().unwrap().clear();
        self.engine.refs.lock().unwrap().clear();
        self.engine.dispatch_inputs.lock().unwrap().clear();
        self.engine.base_branches.lock().unwrap().clear();
        self.engine.head_branches.lock().unwrap().clear();
        self.engine.previous_shas.lock().unwrap().clear();
        self.engine.schema_queries.lock().unwrap().clear();
        self.engine.pipeline_ids.lock().unwrap().clear();
        *self.engine.gate.lock().unwrap() = None;
        *self.engine.no_match_ref.lock().unwrap() = None;
    }
}

async fn harness(suffix: &str) -> Harness {
    harness_on_branch(suffix, None).await
}

async fn harness_on_branch(suffix: &str, default_branch: Option<&str>) -> Harness {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();

    let engine = Arc::new(RecordingCiEngine::default());
    let mut state = build_test_app_state(db.clone(), repo_root.clone());
    state.ci_engine = engine.clone();
    let delivery_tracker = state.delivery_tracker.clone();
    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let _dir = dir;
        axum::serve(listener, app).await.unwrap();
    });
    wait_for_listener(&addr).await;
    let base = format!("http://{addr}");

    let owner = format!("trg{suffix}");
    let (token, _) = register_full(&base, &owner, &format!("{owner}@example.test")).await;
    let repo_id = match default_branch {
        None => crate::common::create_repo(&base, &token, "trg-repo").await,
        Some(branch) => {
            let created = reqwest::Client::new()
                .post(format!("{base}/api/v1/repos"))
                .bearer_auth(&token)
                .json(&serde_json::json!({"name": "trg-repo", "default_branch": branch}))
                .send()
                .await
                .expect("create repo");
            assert_eq!(created.status(), 201);
            created.json::<serde_json::Value>().await.expect("body")["id"]
                .as_i64()
                .expect("repo id")
        }
    };

    Harness {
        base,
        token,
        db,
        repo_id,
        repo_path: repo_root.join(&owner).join("trg-repo.git"),
        owner,
        engine,
        delivery_tracker,
    }
}

async fn write_default_branch(h: &Harness, filename: &str) {
    let response = reqwest::Client::new()
        .post(format!(
            "{}/api/v1/repos/{}/trg-repo/contents/{filename}",
            h.base, h.owner
        ))
        .bearer_auth(&h.token)
        .json(&serde_json::json!({"content": "hello\n", "message": "fixture commit"}))
        .send()
        .await
        .expect("write fixture commit");
    assert_eq!(response.status(), 200, "the fixture commit must land");
}

fn ref_sha(repo_path: &Path, ref_name: &str) -> String {
    let repo = gix::open(repo_path).expect("open fixture repository");
    let mut reference = repo
        .find_reference(ref_name)
        .expect("fixture ref must exist");
    reference
        .peel_to_id()
        .expect("fixture ref must peel to a commit")
        .to_string()
}

fn delete_ref(repo_path: &Path, ref_name: &str) {
    use gix::refs::transaction::{Change, PreviousValue, RefEdit, RefLog};

    let repo = gix::open(repo_path).expect("open fixture repository");
    repo.edit_reference(RefEdit {
        change: Change::Delete {
            expected: PreviousValue::Any,
            log: RefLog::AndReference,
        },
        name: ref_name.try_into().expect("valid fixture ref name"),
        deref: false,
    })
    .expect("delete fixture ref");
}

/// card_d0e36a8901d8: the web form must inspect the same immutable revision the
/// subsequent manual trigger will execute, through the injected CI engine rather
/// than by teaching `rg-http` to parse Actions YAML itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_manual_run_form_reads_the_selected_refs_dispatch_schema() {
    let h = harness("schema").await;
    write_default_branch(&h, "README.md").await;
    h.settle().await;
    let expected_sha = ref_sha(&h.repo_path, "refs/heads/main");
    let input = rg_core::ci::WorkflowDispatchInput {
        name: "target".into(),
        description: Some("Where to deploy".into()),
        required: true,
        input_type: "choice".into(),
        default: Some("staging".into()),
        options: vec!["staging".into(), "production".into()],
    };
    *h.engine.dispatch_schema.lock().unwrap() = rg_core::ci::WorkflowDispatchSchema {
        inputs: vec![input.clone()],
        workflows: vec![rg_core::ci::WorkflowDispatchWorkflow {
            path: ".gitea/workflows/deploy.yml".into(),
            name: "Deploy".into(),
            inputs: vec![input],
        }],
        notes: vec![rg_core::ci::WorkflowNote {
            path: ".gitea/workflows/release.yml".into(),
            reason: "nothing emits release".into(),
        }],
    };

    let response = reqwest::Client::new()
        .get(format!(
            "{}/api/v1/repos/{}/trg-repo/pipelines/workflow-dispatch?ref=main",
            h.base, h.owner
        ))
        .bearer_auth(&h.token)
        .send()
        .await
        .expect("load the manual-run form");
    assert_eq!(response.status(), 200, "the schema route must outrank /:id");
    let body = response
        .json::<serde_json::Value>()
        .await
        .expect("schema body");
    assert_eq!(body["ref_name"], "refs/heads/main");
    assert_eq!(body["commit_sha"], expected_sha);
    assert_eq!(body["inputs"][0]["name"], "target");
    assert_eq!(body["inputs"][0]["type"], "choice");
    assert_eq!(body["workflows"][0]["path"], ".gitea/workflows/deploy.yml");
    assert_eq!(
        body["notes"],
        serde_json::json!([{
            "path": ".gitea/workflows/release.yml",
            "reason": "nothing emits release",
        }])
    );
    assert_eq!(body["workflows"][0]["inputs"][0]["name"], "target");
    assert_eq!(body["workflows"][0]["inputs"][0]["type"], "choice");
    assert_eq!(body["workflows"][0]["inputs"][0]["required"], true);
    assert_eq!(body["workflows"][0]["inputs"][0]["default"], "staging");
    assert_eq!(
        body["workflows"][0]["inputs"][0]["options"],
        serde_json::json!(["staging", "production"])
    );
    assert_eq!(
        h.engine.schema_queries.lock().unwrap().as_slice(),
        [(h.repo_path.clone(), expected_sha)],
        "the handler inspected a different repository revision than the selected ref"
    );
}

/// The Run button asks for the event the Actions vocabulary calls a manual run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_run_button_triggers_the_workflow_dispatch_event() {
    let h = harness("run").await;
    let client = reqwest::Client::new();

    // A commit for HEAD to resolve to — the handler reads the ref before it
    // reaches the engine.
    let written = client
        .post(format!(
            "{}/api/v1/repos/trgrun/trg-repo/contents/README.md",
            h.base
        ))
        .bearer_auth(&h.token)
        .json(&serde_json::json!({"content": "hello\n", "message": "init"}))
        .send()
        .await
        .expect("write a file");
    assert_eq!(written.status(), 200, "the fixture commit must land");
    h.settle().await;

    let resp = client
        .post(format!("{}/api/v1/repos/trgrun/trg-repo/pipelines", h.base))
        .bearer_auth(&h.token)
        .json(&serde_json::json!({
            "inputs": {
                "deploy": "true",
                "target": "staging"
            }
        }))
        .send()
        .await
        .expect("trigger pipeline");
    assert_eq!(resp.status(), 201, "the Run button must start a pipeline");

    assert_eq!(
        h.engine.triggered.lock().unwrap().as_slice(),
        [rg_core::ci::WORKFLOW_DISPATCH_EVENT.to_string()],
        "the manual run asked for an event no `on:` clause can declare"
    );
    assert_eq!(
        h.engine.dispatch_inputs.lock().unwrap().as_slice(),
        [std::collections::HashMap::from([
            ("deploy".to_string(), "true".to_string()),
            ("target".to_string(), "staging".to_string()),
        ])],
        "the HTTP request discarded workflow_dispatch inputs before the CI engine"
    );
}

/// card_64804da48693: the branch the caller asks for is the branch that is built.
///
/// The struct field was `ref_name` with no rename while every client sends
/// `ref`, so `serde` filled it with `None` for every request and the handler
/// substituted a literal `refs/heads/main`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_manual_run_builds_the_ref_the_caller_named() {
    let h = harness("ref").await;
    let client = reqwest::Client::new();

    let written = client
        .post(format!(
            "{}/api/v1/repos/trgref/trg-repo/contents/README.md",
            h.base
        ))
        .bearer_auth(&h.token)
        .json(&serde_json::json!({"content": "hello\n", "message": "init"}))
        .send()
        .await
        .expect("write a file");
    assert_eq!(written.status(), 200, "the fixture commit must land");

    // A second branch, so "the ref the caller named" is distinguishable from
    // "whatever the repository would have picked". A write that says what its
    // branch starts from creates it.
    let branched = client
        .post(format!(
            "{}/api/v1/repos/trgref/trg-repo/contents/FEATURE.md",
            h.base
        ))
        .bearer_auth(&h.token)
        .json(&serde_json::json!({
            "content": "feature\n",
            "message": "branch off",
            "branch": "feature",
            "from": "HEAD",
        }))
        .send()
        .await
        .expect("write a file on a new branch");
    assert_eq!(branched.status(), 200, "the fixture branch must be created");
    h.settle().await;

    // The wire name every client uses.
    let resp = client
        .post(format!("{}/api/v1/repos/trgref/trg-repo/pipelines", h.base))
        .bearer_auth(&h.token)
        .json(&serde_json::json!({"ref": "refs/heads/feature"}))
        .send()
        .await
        .expect("trigger pipeline");
    assert_eq!(resp.status(), 201, "a named ref must start a pipeline");
    assert_eq!(
        h.engine.refs.lock().unwrap().as_slice(),
        ["refs/heads/feature".to_string()],
        "the ref the caller named did not reach the engine"
    );

    // A bare branch name is a branch, and it reaches the engine in the
    // canonical form the `on:` filters read.
    h.engine.refs.lock().unwrap().clear();
    let resp = client
        .post(format!("{}/api/v1/repos/trgref/trg-repo/pipelines", h.base))
        .bearer_auth(&h.token)
        .json(&serde_json::json!({"ref": "feature"}))
        .send()
        .await
        .expect("trigger pipeline");
    assert_eq!(resp.status(), 201);
    assert_eq!(
        h.engine.refs.lock().unwrap().as_slice(),
        ["refs/heads/feature".to_string()],
        "a bare branch name must reach the engine as a full ref"
    );

    // The old struct name stays accepted, so a caller written against it is not
    // broken by the rename.
    h.engine.refs.lock().unwrap().clear();
    let resp = client
        .post(format!("{}/api/v1/repos/trgref/trg-repo/pipelines", h.base))
        .bearer_auth(&h.token)
        .json(&serde_json::json!({"ref_name": "refs/heads/feature"}))
        .send()
        .await
        .expect("trigger pipeline");
    assert_eq!(resp.status(), 201);
    assert_eq!(
        h.engine.refs.lock().unwrap().as_slice(),
        ["refs/heads/feature".to_string()],
        "the legacy `ref_name` spelling stopped being accepted"
    );
}

/// card_11b94dc347ac: the server keeps commits of its own under other refs — the
/// head of a fork's pull request among them. The form showed their workflow to
/// every reader, and a run by hand built them with nobody's approval. A run takes
/// a branch or a tag; any other name gets the answer of one that does not exist.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_by_hand_and_its_form_know_branches_and_tags_only() {
    let h = harness("own-refs").await;
    write_default_branch(&h, "README.md").await;
    h.settle().await;
    let client = reqwest::Client::new();
    let repo = format!("{}/api/v1/repos/{}/trg-repo", h.base, h.owner);
    let sha = ref_sha(&h.repo_path, "refs/heads/main");
    let ask = |ref_name: &'static str| {
        let (client, repo, token) = (&client, &repo, &h.token);
        async move {
            let form = client
                .get(format!("{repo}/pipelines/workflow-dispatch"))
                .query(&[("ref", ref_name)])
                .bearer_auth(token)
                .send()
                .await
                .expect("ask for the form");
            let run = client
                .post(format!("{repo}/pipelines"))
                .bearer_auth(token)
                .json(&serde_json::json!({ "ref": ref_name }))
                .send()
                .await
                .expect("start a run");
            let mut answers = Vec::new();
            for answer in [form, run] {
                let status = answer.status().as_u16();
                let body: serde_json::Value = answer.json().await.expect("body");
                let message = body["error"]["message"].as_str().map(str::to_owned);
                answers.push((status, message));
            }
            answers
        }
    };
    let absent = |ref_name: &str| {
        let message = format!("cannot resolve commit SHA for ref {ref_name}");
        vec![(400, Some(message)); 2]
    };

    assert_eq!(
        ask("refs/heads/missing").await,
        absent("refs/heads/missing")
    );
    for hidden in [
        "refs/plombir/pr/1/head",
        "refs/forks/7/head",
        "refs/merge-queue/1",
        "refs/imported-pulls/3/head",
        "refs/pull/3/head",
        "refs/notes/commits",
    ] {
        rg_git::cli_gateway::GitCommandGateway::new()
            .expect("git must be installed")
            .run_or_bail(&["update-ref", hidden, &sha], Some(&h.repo_path))
            .expect("write a ref as the server does");
        assert_eq!(ask(hidden).await, absent(hidden), "{hidden}");
    }
    assert!(h.engine.schema_queries.lock().unwrap().is_empty());
    assert!(h.engine.triggered.lock().unwrap().is_empty());

    rg_git::cli_gateway::GitCommandGateway::new()
        .expect("git must be installed")
        .run_or_bail(&["update-ref", "refs/tags/v1", &sha], Some(&h.repo_path))
        .expect("tag the commit");
    for known in ["refs/heads/main", "main", "refs/tags/v1"] {
        let statuses: Vec<u16> = ask(known).await.iter().map(|(status, _)| *status).collect();
        assert_eq!(statuses, [200, 201], "{known}");
    }
}

/// A run somebody started on such a ref before that is history: it does not run
/// again, and what waits in it for a person goes no further.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_old_run_of_a_ref_of_the_servers_goes_no_further() {
    use rg_db::ops::pipeline_ops;

    let h = harness("old-refs").await;
    write_default_branch(&h, "README.md").await;
    h.settle().await;
    let ref_name = "refs/plombir/pr/1/head";
    let sha = ref_sha(&h.repo_path, "refs/heads/main");
    rg_git::cli_gateway::GitCommandGateway::new()
        .expect("git must be installed")
        .run_or_bail(&["update-ref", ref_name, &sha], Some(&h.repo_path))
        .expect("keep a pull request's head");
    let pipeline = pipeline_ops::create_pipeline(
        &h.db,
        h.repo_id,
        &sha,
        ref_name,
        rg_core::ci::WORKFLOW_DISPATCH_EVENT,
        None,
    )
    .await
    .expect("seed the old run");
    let stage = pipeline_ops::create_stage(&h.db, pipeline.id, "deploy", 0)
        .await
        .expect("seed its stage");
    let job = pipeline_ops::create_job(
        &h.db,
        stage.id,
        "deploy",
        "true",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        None,
        Some("manual"),
        None,
    )
    .await
    .expect("seed its manual job");
    pipeline_ops::update_stage_status(&h.db, stage.id, "manual", None, None)
        .await
        .expect("park the stage");
    pipeline_ops::update_pipeline_status(&h.db, pipeline.id, "manual", None, None)
        .await
        .expect("park the run");

    let client = reqwest::Client::new();
    let run = format!(
        "{}/api/v1/repos/{}/trg-repo/pipelines/{}",
        h.base, h.owner, pipeline.id
    );
    for action in [format!("jobs/{}/play", job.id), "retry".to_string()] {
        let answer = client
            .post(format!("{run}/{action}"))
            .bearer_auth(&h.token)
            .send()
            .await
            .expect("go on with the old run");
        assert_eq!(answer.status(), 409, "{action}");
    }
    assert!(h.engine.triggered.lock().unwrap().is_empty());
    let job = pipeline_ops::get_job(&h.db, job.id)
        .await
        .expect("read the job")
        .expect("the job is there");
    assert_eq!(job.status, "manual");
}

/// card_64804da48693: no ref asked for means *this repository's* default branch.
///
/// The literal `refs/heads/main` answered `400 cannot resolve commit SHA for
/// ref` on a repository whose default branch is `develop` — about a branch the
/// caller never named, while the right one sat in the row the access gate had
/// already read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_manual_run_without_a_ref_builds_the_repositorys_default_branch() {
    let h = harness_on_branch("dflt", Some("develop")).await;
    let client = reqwest::Client::new();

    let written = client
        .post(format!(
            "{}/api/v1/repos/trgdflt/trg-repo/contents/README.md",
            h.base
        ))
        .bearer_auth(&h.token)
        .json(&serde_json::json!({"content": "hello\n", "message": "init"}))
        .send()
        .await
        .expect("write a file");
    assert_eq!(written.status(), 200, "the fixture commit must land");
    h.settle().await;

    let resp = client
        .post(format!(
            "{}/api/v1/repos/trgdflt/trg-repo/pipelines",
            h.base
        ))
        .bearer_auth(&h.token)
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("trigger pipeline");
    assert_eq!(
        resp.status(),
        201,
        "an empty body must build the repository's own default branch"
    );
    assert_eq!(
        h.engine.refs.lock().unwrap().as_slice(),
        ["refs/heads/develop".to_string()],
        "the fallback built a branch the repository does not use"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn manual_ci_config_gate_keeps_absent_and_unreadable_responses() {
    let h = harness("config-gate").await;
    write_default_branch(&h, "README.md").await;
    h.settle().await;
    let client = reqwest::Client::new();

    for verdict in [Ok(false), Err("unreadable Git store".to_string())] {
        *h.engine.config_verdict.lock().unwrap() = Some(verdict);
        let response = client
            .post(format!(
                "{}/api/v1/repos/{}/trg-repo/pipelines",
                h.base, h.owner
            ))
            .bearer_auth(&h.token)
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("trigger pipeline");
        assert_eq!(response.status(), 400);
        let body = response.text().await.expect("read response");
        assert!(body.contains(rg_core::ci::NO_CI_CONFIG_MESSAGE), "{body}");
    }
    assert!(
        h.engine.pipeline_ids.lock().unwrap().is_empty(),
        "a rejected config gate must not create a pipeline"
    );
}

/// card_8ce245b79376: the deleted-ref cancellation pass and a manual producer
/// overlap. The pass sees everything that existed before the request publishes;
/// the producer must close the other ordering after its own graph is durable.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_manual_run_published_after_ref_deletion_cancels_its_exact_graph() {
    let h = harness("delete-race").await;
    write_default_branch(&h, "README.md").await;
    h.settle().await;

    let gate = h.engine.gate_next_trigger();
    let base = h.base.clone();
    let token = h.token.clone();
    let request = tokio::spawn(async move {
        reqwest::Client::new()
            .post(format!(
                "{base}/api/v1/repos/trgdelete-race/trg-repo/pipelines"
            ))
            .bearer_auth(token)
            .json(&serde_json::json!({"ref": "refs/heads/main"}))
            .send()
            .await
            .expect("manual pipeline request")
    });

    tokio::time::timeout(std::time::Duration::from_secs(10), gate.entered.notified())
        .await
        .expect("manual producer reached the pre-publication barrier");

    delete_ref(&h.repo_path, "refs/heads/main");
    let visible =
        rg_db::ops::pipeline_ops::find_active_pipelines_by_ref(&h.db, h.repo_id, "refs/heads/main")
            .await
            .expect("deletion cancellation lookup");
    assert!(
        !visible.is_empty(),
        "the fixture's earlier push must prove the cancellation pass really ran"
    );
    for pipeline in visible {
        rg_db::ops::pipeline_ops::cancel_pipeline_chain(&h.db, pipeline.id)
            .await
            .expect("cancel graph visible during ref deletion");
    }
    assert!(
        rg_db::ops::pipeline_ops::find_active_pipelines_by_ref(
            &h.db,
            h.repo_id,
            "refs/heads/main",
        )
        .await
        .expect("read active pipelines after deletion pass")
        .is_empty(),
        "the deletion pass must finish before the delayed producer resumes"
    );

    gate.release.notify_one();
    let response = tokio::time::timeout(std::time::Duration::from_secs(10), request)
        .await
        .expect("manual request finished after release")
        .expect("manual request task did not panic");
    assert_eq!(
        response.status(),
        reqwest::StatusCode::CONFLICT,
        "a vanished ref is a resource-state conflict"
    );
    let body = response.text().await.expect("conflict body");
    assert!(
        body.contains("pipeline ref no longer exists: refs/heads/main"),
        "the conflict must name the ref whose lifetime ended: {body}"
    );

    let pipeline_ids = h.engine.pipeline_ids.lock().unwrap().clone();
    assert_eq!(pipeline_ids.len(), 1, "the delayed producer made one graph");
    let pipeline_id = pipeline_ids[0];
    let pipeline = rg_db::ops::pipeline_ops::get_pipeline(&h.db, pipeline_id)
        .await
        .expect("read compensated pipeline")
        .expect("compensated pipeline still records its history");
    assert_eq!(pipeline.status, "canceled");
    let stages = rg_db::ops::pipeline_ops::list_stages_by_pipeline(&h.db, pipeline_id)
        .await
        .expect("read compensated stages");
    assert_eq!(stages.len(), 1);
    assert_eq!(stages[0].status, "canceled");
    let jobs = rg_db::ops::pipeline_ops::list_jobs_by_stage_without_logs(&h.db, stages[0].id)
        .await
        .expect("read compensated jobs");
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].status, "canceled");
    assert!(
        rg_db::ops::pipeline_ops::find_active_pipelines_by_ref(
            &h.db,
            h.repo_id,
            "refs/heads/main",
        )
        .await
        .expect("read final active pipelines")
        .is_empty(),
        "the producer must not reopen work after the deletion pass"
    );
}

/// A durable pipeline row is history, not proof that its branch still exists.
/// Retry must refuse before it invokes the engine or creates another graph.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retrying_a_pipeline_whose_ref_is_gone_is_a_conflict_without_a_graph() {
    let h = harness("retry-gone").await;
    let original = rg_db::ops::pipeline_ops::create_pipeline(
        &h.db,
        h.repo_id,
        "2222222222222222222222222222222222222222",
        "refs/heads/deleted",
        "push",
        None,
    )
    .await
    .expect("seed historical pipeline");

    let response = reqwest::Client::new()
        .post(format!(
            "{}/api/v1/repos/{}/trg-repo/pipelines/{}/retry",
            h.base, h.owner, original.id
        ))
        .bearer_auth(&h.token)
        .send()
        .await
        .expect("retry missing ref");
    assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
    let body = response.text().await.expect("conflict body");
    assert!(
        body.contains("pipeline ref no longer exists: refs/heads/deleted"),
        "the state conflict must name the missing ref: {body}"
    );
    assert!(
        h.engine.triggered.lock().unwrap().is_empty(),
        "a stable missing-ref retry must stop before invoking the engine"
    );
    assert!(
        h.engine.pipeline_ids.lock().unwrap().is_empty(),
        "a stable missing-ref retry must not create a graph"
    );
}

/// The entry that names what a push did not start stands for no commit, so there is
/// nothing to run again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_record_of_refs_without_a_pipeline_is_not_retried() {
    let h = harness("retry-limit").await;
    let mut left_out = rg_core::ci::PushPipelines::default();
    left_out.leave_out("refs/heads/main");
    let record =
        rg_core::ci::publish_left_out(&h.db, None, None, h.repo_id, None.into(), &left_out)
            .await
            .expect("record what was left out")
            .expect("something was");

    let response = reqwest::Client::new()
        .post(format!(
            "{}/api/v1/repos/{}/trg-repo/pipelines/{record}/retry",
            h.base, h.owner
        ))
        .bearer_auth(&h.token)
        .send()
        .await
        .expect("retry the record");
    assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
    let body = response.text().await.expect("conflict body");
    assert!(body.contains("did not start"), "{body}");
    assert!(h.engine.triggered.lock().unwrap().is_empty());
}

/// card_4011711ebdfd: a pull request is opened from a branch that got no pipeline
/// because its push was to start too many. The branch has a failed one, and to retry
/// that is to run what the push was to run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pull_request_from_a_branch_left_out_of_its_push_can_have_it_run() {
    let h = harness("left-out").await;
    let client = reqwest::Client::new();
    let repo = format!("{}/api/v1/repos/{}/trg-repo", h.base, h.owner);
    let send = |path: &str, body: serde_json::Value| {
        let request = client.post(format!("{repo}{path}"));
        request.bearer_auth(&h.token).json(&body).send()
    };
    write_default_branch(&h, "README.md").await;
    let branch = serde_json::json!({"name": "feature", "from": "main"});
    assert_eq!(send("/branches", branch).await.unwrap().status(), 201);
    let written = send(
        "/contents/feature.md",
        serde_json::json!({"branch": "feature", "content": "x", "message": "x"}),
    );
    assert_eq!(written.await.unwrap().status(), 200);
    h.settle().await;
    let commit_sha = ref_sha(&h.repo_path, "refs/heads/feature");
    let of_the_branch = || async {
        let listed =
            rg_db::ops::pipeline_ops::list_pipelines_by_repo_paginated(&h.db, h.repo_id, 0, 50);
        let (mut listed, _) = listed.await.expect("list the pipelines");
        listed.retain(|run| run.commit_sha == commit_sha && run.ref_name == "refs/heads/feature");
        listed
    };

    // As if many more branches had come with this one.
    let started = of_the_branch().await.pop().expect("its pipeline");
    let mut left_out = rg_core::ci::PushPipelines::default();
    left_out.leave_out("refs/heads/another");
    rg_core::ci::publish_left_out(
        &h.db,
        None,
        None,
        h.repo_id,
        started.triggered_by.into(),
        &left_out,
    )
    .await
    .expect("record what was left out");
    sea_orm::ConnectionTrait::execute_unprepared(
        &h.db,
        &format!("DELETE FROM pipelines WHERE id = {}", started.id),
    )
    .await
    .expect("take its pipeline away");

    let opened = serde_json::json!({"title": "One", "head": "feature", "base": "main"});
    assert_eq!(send("/pulls", opened).await.unwrap().status(), 201);
    h.settle().await;
    let own = of_the_branch().await;
    assert_eq!(own.len(), 1, "{own:?}");
    assert_eq!(
        (own[0].status.as_str(), own[0].trigger_type.as_str()),
        ("failed", "push")
    );

    let retry = send(
        &format!("/pipelines/{}/retry", own[0].id),
        serde_json::json!({}),
    );
    assert_eq!(retry.await.unwrap().status(), 201);
    assert_eq!(*h.engine.triggered.lock().unwrap(), ["push"]);
    assert_eq!(*h.engine.refs.lock().unwrap(), ["refs/heads/feature"]);
}

/// card_6860d4a03e16: automatic producers silently omit a valid native config
/// that selects no work, but an operator explicitly pressing Run or Retry must
/// get a precise refusal. Both handlers have to preserve the typed engine
/// outcome through the HTTP boundary, and neither may leave a graph behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn manual_and_retry_no_match_are_precise_bad_requests_without_new_graphs() {
    let h = harness("no-match-http").await;
    let client = reqwest::Client::new();
    write_default_branch(&h, "README.md").await;
    h.settle().await;
    let commit_sha = ref_sha(&h.repo_path, "refs/heads/main");
    let (_, baseline) =
        rg_db::ops::pipeline_ops::list_pipelines_by_repo_paginated(&h.db, h.repo_id, 0, 20)
            .await
            .expect("record fixture pipeline baseline");

    h.engine.refuse_next_trigger_for_ref("refs/heads/main");
    let manual = client
        .post(format!(
            "{}/api/v1/repos/{}/trg-repo/pipelines",
            h.base, h.owner
        ))
        .bearer_auth(&h.token)
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("manual no-match request");
    assert_eq!(manual.status(), reqwest::StatusCode::BAD_REQUEST);
    let manual_body = manual.text().await.expect("manual refusal body");
    for expected in ["refs/heads/main", "only"] {
        assert!(
            manual_body.contains(expected),
            "manual refusal omitted {expected:?}: {manual_body}"
        );
    }

    let original = rg_db::ops::pipeline_ops::create_pipeline(
        &h.db,
        h.repo_id,
        &commit_sha,
        "refs/heads/main",
        "push",
        None,
    )
    .await
    .expect("seed the pipeline being retried");
    h.engine.refuse_next_trigger_for_ref("refs/heads/main");
    let retry = client
        .post(format!(
            "{}/api/v1/repos/{}/trg-repo/pipelines/{}/retry",
            h.base, h.owner, original.id
        ))
        .bearer_auth(&h.token)
        .send()
        .await
        .expect("retry no-match request");
    assert_eq!(retry.status(), reqwest::StatusCode::BAD_REQUEST);
    let retry_body = retry.text().await.expect("retry refusal body");
    for expected in ["refs/heads/main", "only"] {
        assert!(
            retry_body.contains(expected),
            "retry refusal omitted {expected:?}: {retry_body}"
        );
    }

    let (_, total) =
        rg_db::ops::pipeline_ops::list_pipelines_by_repo_paginated(&h.db, h.repo_id, 0, 20)
            .await
            .expect("list pipelines after both refusals");
    assert_eq!(
        total,
        baseline + 1,
        "a refused manual run or retry published a graph"
    );
    assert!(
        h.engine.pipeline_ids.lock().unwrap().is_empty(),
        "the refusing engine published a graph"
    );
}

/// A retry re-runs the pipeline, so it re-runs its event — `"retry"` was a name
/// the matcher answered `false` to for every workflow ever written.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_retry_runs_under_the_event_that_produced_the_pipeline() {
    let h = harness("retry").await;
    let client = reqwest::Client::new();
    write_default_branch(&h, "README.md").await;
    h.settle().await;
    let commit_sha = ref_sha(&h.repo_path, "refs/heads/main");
    let mut retried_ids = Vec::new();

    for original in ["push", "pull_request", rg_core::ci::WORKFLOW_DISPATCH_EVENT] {
        let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
            &h.db,
            h.repo_id,
            &commit_sha,
            "refs/heads/main",
            original,
            None,
        )
        .await
        .expect("seed the pipeline being retried");
        h.engine.triggered.lock().unwrap().clear();

        let resp = client
            .post(format!(
                "{}/api/v1/repos/trgretry/trg-repo/pipelines/{}/retry",
                h.base, pipeline.id
            ))
            .bearer_auth(&h.token)
            .send()
            .await
            .expect("retry pipeline");
        assert_eq!(resp.status(), 201, "retrying a {original} pipeline");
        let retried_id = resp.json::<serde_json::Value>().await.expect("retry body")["id"]
            .as_i64()
            .expect("retry pipeline id");
        retried_ids.push(retried_id);

        assert_eq!(
            h.engine.triggered.lock().unwrap().as_slice(),
            [original.to_string()],
            "the retry of a {original} pipeline ran under a different event"
        );
    }

    retried_ids.sort_unstable();
    retried_ids.dedup();
    assert_eq!(
        retried_ids.len(),
        3,
        "a live ref keeps each retry as a distinct pipeline run"
    );
}

/// card_24f475c09a17: the same run again means the same *inputs* again.
///
/// The retry re-reads the workflow at the original commit, so a run started
/// with `deploy: true` and no `target` has to arrive back at the engine that
/// way — otherwise the workflow's `default:` silently stands in for a value the
/// caller chose, and a `required:` input turns the retry of a perfectly good
/// pipeline into a refusal about a value already supplied once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_retry_replays_the_dispatch_inputs_of_the_run_it_repeats() {
    let h = harness("retryinputs").await;
    let client = reqwest::Client::new();
    write_default_branch(&h, "README.md").await;
    h.settle().await;

    let started = client
        .post(format!(
            "{}/api/v1/repos/{}/trg-repo/pipelines",
            h.base, h.owner
        ))
        .bearer_auth(&h.token)
        .json(&serde_json::json!({"inputs": {"deploy": "true"}}))
        .send()
        .await
        .expect("start a manual run");
    assert_eq!(started.status(), 201, "the manual run must start");
    let original_id = started.json::<serde_json::Value>().await.expect("body")["id"]
        .as_i64()
        .expect("manual pipeline id");
    let supplied = std::collections::HashMap::from([("deploy".to_string(), "true".to_string())]);
    assert_eq!(
        h.engine.dispatch_inputs.lock().unwrap().as_slice(),
        std::slice::from_ref(&supplied),
        "the manual run itself did not carry its inputs"
    );
    h.engine.dispatch_inputs.lock().unwrap().clear();

    let retried = client
        .post(format!(
            "{}/api/v1/repos/{}/trg-repo/pipelines/{}/retry",
            h.base, h.owner, original_id
        ))
        .bearer_auth(&h.token)
        .send()
        .await
        .expect("retry the manual run");
    assert_eq!(retried.status(), 201, "the retry must start a pipeline");
    assert_eq!(
        h.engine.dispatch_inputs.lock().unwrap().as_slice(),
        [supplied],
        "the retry reached the engine with different workflow_dispatch inputs than the run it \
         repeats — a declared default would stand in for the caller's own value"
    );

    // …and a retry does not invent inputs for a run that had none: a push
    // pipeline is repeated exactly as empty as it was.
    let commit_sha = ref_sha(&h.repo_path, "refs/heads/main");
    let pushed = rg_db::ops::pipeline_ops::create_pipeline(
        &h.db,
        h.repo_id,
        &commit_sha,
        "refs/heads/main",
        "push",
        None,
    )
    .await
    .expect("seed a push pipeline");
    h.engine.dispatch_inputs.lock().unwrap().clear();
    let retried_push = client
        .post(format!(
            "{}/api/v1/repos/{}/trg-repo/pipelines/{}/retry",
            h.base, h.owner, pushed.id
        ))
        .bearer_auth(&h.token)
        .send()
        .await
        .expect("retry the push run");
    assert_eq!(retried_push.status(), 201, "the push retry must start");
    assert_eq!(
        h.engine.dispatch_inputs.lock().unwrap().as_slice(),
        [std::collections::HashMap::new()],
        "the retry of a push pipeline arrived carrying workflow_dispatch inputs"
    );
}

/// card_2a0f4ba3b59d: an input map the pipeline row cannot keep is the
/// caller's to shrink, so it is a `400` naming the input — before the engine
/// is asked for anything — and a map exactly at the ceiling still starts a run.
///
/// Without the ceiling the same request was a `201` on SQLite and PostgreSQL
/// and a `500` on MySQL, whose `TEXT` column refuses the `INSERT`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dispatch_inputs_past_the_stored_ceiling_are_refused_by_name() {
    let h = harness("bigdispatch").await;
    let client = reqwest::Client::new();
    write_default_branch(&h, "README.md").await;
    h.settle().await;
    let url = format!("{}/api/v1/repos/{}/trg-repo/pipelines", h.base, h.owner);

    // `{"payload":"…"}` is the value plus 14 bytes of JSON around it.
    let at_ceiling = "x".repeat(rg_core::ci::MAX_DISPATCH_INPUTS_JSON_BYTES - 14);
    let fits = std::collections::HashMap::from([("payload".to_string(), at_ceiling.clone())]);
    assert_eq!(
        serde_json::to_string(&fits).unwrap().len(),
        rg_core::ci::MAX_DISPATCH_INPUTS_JSON_BYTES,
        "the fixture has to sit exactly on the ceiling"
    );
    let started = client
        .post(&url)
        .bearer_auth(&h.token)
        .json(&serde_json::json!({ "inputs": fits }))
        .send()
        .await
        .expect("start a run at the ceiling");
    assert_eq!(started.status(), 201, "a map at the ceiling must still run");
    assert_eq!(h.engine.dispatch_inputs.lock().unwrap().as_slice(), [fits]);
    h.engine.dispatch_inputs.lock().unwrap().clear();

    // One byte more, spent on escaping rather than length: a quote is two
    // bytes once stored, which is what the ceiling has to count.
    let mut over = at_ceiling;
    over.replace_range(0..1, "\"");
    let refused = client
        .post(&url)
        .bearer_auth(&h.token)
        .json(&serde_json::json!({ "inputs": { "payload": over, "target": "staging" } }))
        .send()
        .await
        .expect("start a run past the ceiling");
    assert_eq!(
        refused.status(),
        400,
        "an input map the pipeline row cannot keep must be refused as the caller's request"
    );
    let body = refused.text().await.expect("refusal body");
    assert!(
        body.contains("'payload'"),
        "the refusal must name the input that takes the room: {body}"
    );
    assert!(
        h.engine.dispatch_inputs.lock().unwrap().is_empty(),
        "the engine was asked to start a run the row cannot record"
    );
}

/// card_74d58ec3ac1e: the same run again means the same *filters* again.
///
/// `base_branch` and `previous_sha` were hardcoded `None` here, which is not
/// "this run had none" but "work it out from the repository as it stands now":
/// the matcher then judges a retried pull request against the default branch —
/// so a PR into `develop` selects no workflow and the run falls through to
/// `.plombir-git-ci.yml`, a different graph under the same `201` — and a `paths:`
/// filter diffs against the head commit's first parent instead of the range the
/// push covered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_retry_replays_the_event_context_of_the_run_it_repeats() {
    let h = harness("retryctx").await;
    let client = reqwest::Client::new();
    write_default_branch(&h, "README.md").await;
    h.settle().await;
    let commit_sha = ref_sha(&h.repo_path, "refs/heads/main");
    let previous_sha = "1111111111111111111111111111111111111111";

    // A row as its producer wrote it: a pull-request run into a branch that is
    // not this repository's default, pushed from a known earlier revision.
    let original = rg_db::ops::pipeline_ops::create_pipeline_row(
        &h.db,
        rg_db::ops::pipeline_ops::NewPipeline {
            repo_id: h.repo_id,
            commit_sha: &commit_sha,
            ref_name: "refs/heads/main",
            trigger_type: "pull_request",
            triggered_by: None,
            concurrency_group: None,
            dispatch_inputs: None,
            base_branch: Some("develop"),
            head_branch: Some("feature"),
            previous_sha: Some(previous_sha),
            schedule: None,
            run_name: None,
        },
    )
    .await
    .expect("seed the pipeline being retried");

    let retried = client
        .post(format!(
            "{}/api/v1/repos/{}/trg-repo/pipelines/{}/retry",
            h.base, h.owner, original.id
        ))
        .bearer_auth(&h.token)
        .send()
        .await
        .expect("retry the recorded run");
    assert_eq!(retried.status(), 201, "the retry must start a pipeline");
    assert_eq!(
        h.engine.base_branches.lock().unwrap().as_slice(),
        [Some("develop".to_string())],
        "the retry reached the engine without the branch its filters were matched against, so \
         it is judged against whatever this repository defaults to today"
    );
    assert_eq!(
        h.engine.head_branches.lock().unwrap().as_slice(),
        [Some("feature".to_string())],
        "the retry reached the engine without the branch the pull request comes from, so its \
         jobs read `github.head_ref` as ''"
    );
    assert_eq!(
        h.engine.previous_shas.lock().unwrap().as_slice(),
        [Some(previous_sha.to_string())],
        "the retry reached the engine without the revision the original diff was taken from, \
         so its `paths:` filters see a narrower range than the run it repeats"
    );

    // …and a retry invents neither for a run that carried neither: a manual run
    // targets no branch and has no previous revision, and must stay that way.
    let manual = rg_db::ops::pipeline_ops::create_pipeline(
        &h.db,
        h.repo_id,
        &commit_sha,
        "refs/heads/main",
        rg_core::ci::WORKFLOW_DISPATCH_EVENT,
        None,
    )
    .await
    .expect("seed a manual run");
    h.engine.base_branches.lock().unwrap().clear();
    h.engine.head_branches.lock().unwrap().clear();
    h.engine.previous_shas.lock().unwrap().clear();

    let retried_manual = client
        .post(format!(
            "{}/api/v1/repos/{}/trg-repo/pipelines/{}/retry",
            h.base, h.owner, manual.id
        ))
        .bearer_auth(&h.token)
        .send()
        .await
        .expect("retry the manual run");
    assert_eq!(
        retried_manual.status(),
        201,
        "the manual retry must start a pipeline"
    );
    assert_eq!(
        h.engine.base_branches.lock().unwrap().as_slice(),
        [None],
        "the retry of a run that targeted no branch arrived carrying one"
    );
    assert_eq!(
        h.engine.head_branches.lock().unwrap().as_slice(),
        [None],
        "the retry of a run that came from no pull request arrived carrying a head branch"
    );
    assert_eq!(
        h.engine.previous_shas.lock().unwrap().as_slice(),
        [None],
        "the retry of a run with no previous revision arrived carrying one"
    );
}

/// card_1d3af3ad4f55: a pull request's pipeline is recorded against
/// `refs/pull/<n>/head`, a name that exists in the pipeline row and never in
/// the repository. Looked up as a git ref it was always gone, so Retry answered
/// `409 pipeline ref no longer exists` for every pull request run. What keeps
/// such a run alive is the pull request being open.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pull_request_pipeline_retries_while_its_pull_request_is_open() {
    use sea_orm::{ActiveModelTrait, EntityTrait, Set};

    let h = harness("retry-pr").await;
    let client = reqwest::Client::new();
    write_default_branch(&h, "README.md").await;
    h.settle().await;
    let commit_sha = ref_sha(&h.repo_path, "refs/heads/main");
    let repository = rg_db::entities::repository::Entity::find_by_id(h.repo_id)
        .one(&h.db)
        .await
        .expect("read the repository")
        .expect("the repository exists");
    let now = chrono::Utc::now();
    let pr = rg_db::ops::pull_request_ops::create(
        &h.db,
        rg_db::entities::pull_request::ActiveModel {
            id: sea_orm::NotSet,
            repo_id: Set(h.repo_id),
            number: Set(1),
            title: Set("retry me".to_string()),
            body: Set(None),
            state: Set("open".to_string()),
            is_draft: Set(false),
            auto_merge_enabled: Set(false),
            auto_merge_strategy: Set(None),
            auto_merge_enabled_by_id: Set(None),
            auto_merge_enabled_at: Set(None),
            author_id: Set(repository.owner_id),
            reviewer_id: Set(None),
            head_branch: Set("main".to_string()),
            base_branch: Set("main".to_string()),
            head_sha: Set(Some(commit_sha.clone())),
            merge_strategy: Set(None),
            merge_commit_sha: Set(None),
            base_sha: Set(None),
            head_repo_id: Set(None),
            head_is_external: Set(false),
            ci_approved_sha: Set(None),
            ci_approved_by: Set(None),
            ci_approved_at: Set(None),
            milestone_id: Set(None),
            labels: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            merged_at: Set(None),
            closed_at: Set(None),
            original_author: sea_orm::NotSet,
            original_author_id: sea_orm::NotSet,
            original_service: sea_orm::NotSet,
            closing_issues: sea_orm::NotSet,
        },
    )
    .await
    .expect("seed the pull request");
    let original = rg_db::ops::pipeline_ops::create_pipeline(
        &h.db,
        h.repo_id,
        &commit_sha,
        "refs/pull/1/head",
        "pull_request",
        None,
    )
    .await
    .expect("seed the pull request's pipeline");
    let retry_url = format!(
        "{}/api/v1/repos/{}/trg-repo/pipelines/{}/retry",
        h.base, h.owner, original.id
    );

    let retried = client
        .post(&retry_url)
        .bearer_auth(&h.token)
        .send()
        .await
        .expect("retry the open pull request's run");
    assert_eq!(
        retried.status(),
        201,
        "an open pull request's run must retry: {}",
        retried.text().await.unwrap_or_default()
    );
    assert_eq!(
        h.engine.refs.lock().unwrap().as_slice(),
        ["refs/pull/1/head".to_string()],
        "the retry runs on the pull request's ref, as the original did"
    );
    assert_eq!(
        h.engine.triggered.lock().unwrap().as_slice(),
        ["pull_request".to_string()]
    );

    let mut closed: rg_db::entities::pull_request::ActiveModel = pr.into();
    closed.state = Set("closed".to_string());
    closed.update(&h.db).await.expect("close the pull request");
    h.engine.triggered.lock().unwrap().clear();

    let refused = client
        .post(&retry_url)
        .bearer_auth(&h.token)
        .send()
        .await
        .expect("retry the closed pull request's run");
    assert_eq!(refused.status(), reqwest::StatusCode::CONFLICT);
    let body = refused.text().await.expect("conflict body");
    assert!(
        body.contains("pull request #1 is no longer open"),
        "the conflict must name the pull request, not a ref nobody wrote: {body}"
    );
    assert!(
        h.engine.triggered.lock().unwrap().is_empty(),
        "a closed pull request's run must not reach the engine"
    );
}

/// card_6024c6294b94: the pipeline list shows a run without a `run-name:` under
/// its commit's subject. The web page read `commit_message` for that from the
/// first day, but no handler sent it, so every such row was `#<id>`.
///
/// A pipeline outlives its commit (force-push, then gc): that row answers
/// `null` and the page around it still loads.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_pipeline_api_names_a_run_by_its_commit_subject() {
    let h = harness("subj").await;
    let client = reqwest::Client::new();

    let written = client
        .post(format!(
            "{}/api/v1/repos/{}/trg-repo/contents/README.md",
            h.base, h.owner
        ))
        .bearer_auth(&h.token)
        .json(&serde_json::json!({
            "content": "hello\n",
            "message": "Ship the parser\n\nThe body is not the subject.",
        }))
        .send()
        .await
        .expect("write a file");
    assert_eq!(written.status(), 200, "the fixture commit must land");
    h.settle().await;

    let triggered = client
        .post(format!(
            "{}/api/v1/repos/{}/trg-repo/pipelines",
            h.base, h.owner
        ))
        .bearer_auth(&h.token)
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("trigger pipeline");
    assert_eq!(triggered.status(), 201, "the fixture pipeline must start");
    let live_id = triggered.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .expect("pipeline id");

    let gone = rg_db::ops::pipeline_ops::create_pipeline_row(
        &h.db,
        rg_db::ops::pipeline_ops::NewPipeline {
            repo_id: h.repo_id,
            commit_sha: "0123456789abcdef0123456789abcdef01234567",
            ref_name: "refs/heads/main",
            trigger_type: "push",
            triggered_by: None,
            concurrency_group: None,
            dispatch_inputs: None,
            base_branch: None,
            head_branch: None,
            previous_sha: None,
            schedule: None,
            run_name: None,
        },
    )
    .await
    .expect("a pipeline whose commit the repository no longer holds");

    let get = |path: String| {
        let client = client.clone();
        let token = h.token.clone();
        async move {
            let response = client
                .get(path)
                .bearer_auth(token)
                .send()
                .await
                .expect("GET");
            assert_eq!(response.status(), 200);
            response.json::<serde_json::Value>().await.unwrap()
        }
    };
    let repo = format!("{}/api/v1/repos/{}/trg-repo", h.base, h.owner);

    let list = get(format!("{repo}/pipelines")).await;
    let listed = |id: i64| {
        list["data"]
            .as_array()
            .expect("the pipeline list")
            .iter()
            .find(|pipeline| pipeline["id"] == id)
            .unwrap_or_else(|| panic!("pipeline {id} is listed: {list}"))
            .clone()
    };
    assert_eq!(
        listed(live_id)["commit_message"],
        "Ship the parser",
        "{list}"
    );
    assert!(listed(gone.id)["commit_message"].is_null(), "{list}");

    let detail = get(format!("{repo}/pipelines/{live_id}")).await;
    assert_eq!(
        detail["pipeline"]["commit_message"], "Ship the parser",
        "{detail}"
    );
    let detail = get(format!("{repo}/pipelines/{}", gone.id)).await;
    assert!(detail["pipeline"]["commit_message"].is_null(), "{detail}");
}

/// card_e7e839ab9027: a pipeline that waits for its concurrency group names the
/// one it waits for, in the list and on its own page, for as long as it waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_pipeline_names_the_one_it_waits_for() {
    let h = harness("queued").await;
    let client = reqwest::Client::new();
    write_default_branch(&h, "README.md").await;
    h.settle().await;
    let commit_sha = ref_sha(&h.repo_path, "refs/heads/main");
    let mut ids = Vec::new();
    for group in [Some("deploy"), Some("deploy"), Some("nightly"), None] {
        let pipeline = rg_db::ops::pipeline_ops::create_pipeline_row(
            &h.db,
            rg_db::ops::pipeline_ops::NewPipeline {
                repo_id: h.repo_id,
                commit_sha: &commit_sha,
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
            },
        )
        .await
        .expect("seed a pipeline");
        ids.push(pipeline.id);
    }

    let pipelines = format!("{}/api/v1/repos/{}/trg-repo/pipelines", h.base, h.owner);
    let get = |path: String| {
        let request = client.get(path).bearer_auth(&h.token);
        async move {
            let response = request.send().await.expect("GET");
            assert_eq!(response.status(), 200);
            response.json::<serde_json::Value>().await.unwrap()
        }
    };
    let list = get(pipelines.clone()).await;
    let waits_for = |id: i64| {
        list["data"]
            .as_array()
            .expect("the pipeline list")
            .iter()
            .find(|pipeline| pipeline["id"] == id)
            .unwrap_or_else(|| panic!("pipeline {id} is listed: {list}"))["waits_for"]
            .clone()
    };
    assert_eq!(waits_for(ids[1]), ids[0], "{list}");
    for free in [ids[0], ids[2], ids[3]] {
        assert!(waits_for(free).is_null(), "pipeline {free} waits: {list}");
    }
    let detail = get(format!("{pipelines}/{}", ids[1])).await;
    assert_eq!(detail["pipeline"]["waits_for"], ids[0], "{detail}");

    assert!(
        rg_db::ops::pipeline_ops::cancel_pipeline_chain(&h.db, ids[0])
            .await
            .unwrap()
    );
    let detail = get(format!("{pipelines}/{}", ids[1])).await;
    assert!(detail["pipeline"]["waits_for"].is_null(), "{detail}");
}

/// The engine of the server, with the first pipeline it is asked for held back.
struct FirstIsLate {
    engine: rg_ci::CiEngine,
    gate: Mutex<Option<Arc<TriggerGate>>>,
}

impl rg_core::ci::CiTrigger for FirstIsLate {
    fn has_ci_config(&self, repo_path: &Path, commit_sha: &str) -> bool {
        self.engine.has_ci_config(repo_path, commit_sha)
    }

    fn has_workflow_for_event(&self, query: rg_core::ci::WorkflowEventQuery<'_>) -> bool {
        self.engine.has_workflow_for_event(query)
    }

    fn trigger_pipeline<'a>(
        &'a self,
        params: rg_core::ci::TriggerPipelineParams<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<i64>> + Send + 'a>> {
        let gate = self.gate.lock().unwrap().take();
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
            self.engine.trigger_pipeline(params).await
        })
    }

    fn resume_pipeline<'a>(
        &'a self,
        params: rg_core::ci::ResumePipelineParams<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>> {
        self.engine.resume_pipeline(params)
    }
}

/// The hooks of two pushes run apart from the answers to them, and those of the first may
/// be done last. The pipeline of the second goes on then. Somebody who retries the first
/// gets it run, in the place of the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_late_pipeline_of_an_older_push_leaves_the_newer_one_alone() {
    use rg_db::entities::pipeline;
    use sea_orm::{EntityTrait, QueryOrder};

    let gate = Arc::new(TriggerGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let mut state = crate::common::build_test_app_state_with(
        db.clone(),
        repo_root,
        crate::common::StateOverrides {
            ci_engine: Some(Arc::new(FirstIsLate {
                engine: rg_ci::CiEngine::new(),
                gate: Mutex::new(Some(gate.clone())),
            })),
            ..Default::default()
        },
    );
    state.external_runners = true;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let base = format!("http://{address}");
    let app = rg_http::create_router_for_test(state);
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    wait_for_listener(&address).await;
    let (token, _) = register_full(&base, "late", "late@example.com").await;
    let post = |path: String, body: serde_json::Value| {
        let request = reqwest::Client::new()
            .post(format!("{base}/api/v1/repos{path}"))
            .bearer_auth(&token)
            .json(&body);
        async move {
            let answered = request.send().await.unwrap();
            let status = answered.status();
            let text = answered.text().await.unwrap();
            assert!(status.is_success(), "{path}: {status} {text}");
            serde_json::from_str::<serde_json::Value>(&text).unwrap()
        }
    };
    let pipelines = |count: usize| {
        let db = db.clone();
        async move {
            let settled = tokio::time::timeout(std::time::Duration::from_secs(60), async {
                loop {
                    let rows = pipeline::Entity::find()
                        .order_by_asc(pipeline::Column::Id)
                        .all(&db)
                        .await
                        .unwrap();
                    if rows.len() == count {
                        break rows;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            });
            settled.await.expect("the pipelines are there")
        }
    };

    post(String::new(), serde_json::json!({ "name": "ci" })).await;
    let config = "concurrency:\n  group: ${{ ref }}\n  cancel_in_progress: true\nbuild:\n  script: [echo one]\n";
    let mut commits = Vec::new();
    for (path, content) in [(".plombir-git-ci.yml", config), ("README.md", "newer\n")] {
        let written = post(
            format!("/late/ci/contents/{path}"),
            serde_json::json!({ "branch": "main", "content": content, "message": path }),
        )
        .await;
        commits.push(written["commit_sha"].as_str().unwrap().to_string());
        if commits.len() == 1 {
            tokio::time::timeout(std::time::Duration::from_secs(60), gate.entered.notified())
                .await
                .expect("the hooks of the first push get to its pipeline");
        }
    }
    assert_eq!(pipelines(1).await[0].commit_sha, commits[1]);

    gate.release.notify_one();
    let seen = |rows: Vec<pipeline::Model>| -> Vec<(String, String)> {
        rows.into_iter()
            .map(|row| (row.commit_sha, row.status))
            .collect()
    };
    let of = |commit: usize, status: &str| (commits[commit].clone(), status.to_string());
    let rows = pipelines(2).await;
    let late = rows[1].id;
    assert_eq!(seen(rows), [of(1, "pending"), of(0, "canceled")]);

    post(
        format!("/late/ci/pipelines/{late}/retry"),
        serde_json::json!({}),
    )
    .await;
    assert_eq!(
        seen(pipelines(3).await),
        [of(1, "canceled"), of(0, "canceled"), of(0, "pending")]
    );
    server.abort();
}
