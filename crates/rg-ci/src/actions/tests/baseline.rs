// On a disposable 6626b808c checkout run bash scripts/action-baseline.sh
// after copying the files listed there. The second test uses the HTTP server's
// own dispatch check on the persisted rows.
//
// Intentional differences from 6626b808c outside these cases:
// * Composite and JS calls can absorb failures (including failed conditions).
//   An inherited flag on a built-in needs protocol 13. Synthetic status steps,
//   guarded main/post and output forwarding preserve action-local results.
// * A JS pre hook also latches setup without the flag. Failed pre skips main
//   and still allows post. Forwarded outputs can release the original budget.
// * Scalar env/with/if and output values are accepted, as are additional
//   manifest and input metadata. Expression boundaries respect both quote
//   styles and rewriting distinguishes dotted properties from functions.
// * Step ids differing only in case conflict. Allocation avoids such conflicts
//   and inner references bind case-insensitively (steps.build can name Build).
//   Wildcards omit generated __stepN and __actionN but keep __build.
use super::*;

async fn snapshot_workflow(
    db: &rg_db::DatabaseConnection,
    repo_id: i64,
    workflow: &str,
    actions: &[(&str, &str)],
) -> serde_json::Value {
    let expanded = expand(workflow, actions).expect("baseline workflow expands");
    let ctx = crate::gitea_actions::WorkflowContext {
        ref_name: "refs/heads/main".into(),
        sha: "a".repeat(40),
        event: "push".into(),
        repo_owner: "acme".into(),
        repo_name: "app".into(),
        event_schedule: None,
        head_ref: String::new(),
        base_ref: String::new(),
        event_payload: None,
    };
    expanded.validate_supported_actions().unwrap();
    let ci = expanded.to_ci_config(&ctx);

    let mut expanded_jobs = serde_json::Map::new();
    let mut job_names: Vec<&String> = expanded.jobs.keys().collect();
    job_names.sort();
    for name in job_names {
        let job = &expanded.jobs[name];
        let steps: Vec<serde_json::Value> = job
            .steps
            .iter()
            .map(|s| {
                let env: BTreeMap<&String, &String> = s.env.iter().collect();
                let with: BTreeMap<&String, &String> = s.with.iter().collect();
                serde_json::json!({
                    "name": s.name,
                    "id": s.id,
                    "uses": s.uses,
                    "run": s.run,
                    "shell": s.shell,
                    "condition": s.condition,
                    "continue_on_error": s.continue_on_error,
                    "env": env,
                    "with": with,
                    "action": s.action,
                })
            })
            .collect();
        expanded_jobs.insert(name.clone(), serde_json::Value::Array(steps));
    }

    use sea_orm::TransactionTrait as _;
    let tx = db.begin().await.unwrap();
    let pipeline = crate::PipelineGraph {
        repo_id,
        repository: crate::RepositoryName {
            owner: &ctx.repo_owner,
            name: &ctx.repo_name,
        },
        commit_sha: &ctx.sha,
        ref_name: &ctx.ref_name,
        trigger_type: &ctx.event,
        triggered_by: None,
        sender_id: None,
        concurrency_group: None,
        dispatch_inputs: None,
        base_branch: None,
        head_branch: None,
        previous_sha: None,
        schedule: None,
        event_payload: None,
        config: &ci,
    }
    .create(&tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let mut rows = BTreeMap::new();
    for job in rg_db::ops::pipeline_ops::list_jobs_by_pipeline(db, pipeline)
        .await
        .unwrap()
    {
        let mut row = serde_json::to_value(&job).unwrap();
        // Ids and clock values are local to the fixture. Compare JSON columns
        // structurally so map iteration order does not change the snapshot.
        for field in ["id", "stage_id", "updated_at", "created_at"] {
            row.as_object_mut().unwrap().remove(field);
        }
        for field in [
            "steps",
            "job_context",
            "artifacts",
            "cache_paths",
            "variables",
            "tags",
            "deferred_matrix",
            "deferred_condition",
        ] {
            if let Some(raw) = row[field].as_str() {
                row[field] = serde_json::from_str(raw).unwrap();
            }
        }
        rows.insert(job.name, row);
    }
    assert!(!rows.is_empty());
    serde_json::json!({"expanded": expanded_jobs, "rows": rows})
}

#[tokio::test]
async fn expansion_without_continue_on_error_matches_6626b808c_baseline() {
    use crate::step_model_tests::{publish_workflows_for, TestEvent};
    let (db, _, repo_id, _tmp) = publish_workflows_for(
        &[(
            "init.yml",
            "on: push\njobs:\n  init:\n    steps:\n      - run: echo ok\n",
        )],
        &[],
        TestEvent::on("push", None),
    )
    .await
    .unwrap();
    let make_n_steps = |n: usize, conditional_every: usize| {
        let mut s = String::from("runs:\n  using: composite\n  steps:\n");
        for i in 1..=n {
            s.push_str(&format!("    - name: S{i}\n      shell: sh\n"));
            if conditional_every > 0 && i % conditional_every == 0 {
                s.push_str("      if: env.FLAG == '1'\n");
            }
            s.push_str(&format!("      run: echo {i}\n"));
        }
        s
    };

    let plain_comp = "runs:\n  using: composite\n  steps:\n    - shell: sh\n      run: echo one\n    - shell: sh\n      run: echo two\n";
    let nested_outer = "runs:\n  using: composite\n  steps:\n    - uses: acme/plain@v1\n    - shell: sh\n      run: echo outer-after\n";
    let builtin_inner = "runs:\n  using: composite\n  steps:\n    - uses: actions/checkout@v4\n    - uses: actions/cache@v4\n      with:\n        path: target\n        key: k-1\n    - shell: sh\n      run: echo build > out.txt\n    - uses: actions/upload-artifact@v4\n      with:\n        name: pkg\n        path: out.txt\n";
    let builtin_outer = "runs:\n  using: composite\n  steps:\n    - uses: acme/builtin-inner@v1\n";
    let js_main_post = "runs:\n  using: node20\n  main: dist/index.js\n  post: dist/post.js\n";
    let outputs_and_status = "outputs:\n  res:\n    value: ${{ steps.a.outputs.v }}\nruns:\n  using: composite\n  steps:\n    - id: a\n      shell: sh\n      run: echo v=1 >> \"$GITHUB_OUTPUT\"\n    - shell: sh\n      if: failure()\n      run: echo on-fail\n    - shell: sh\n      if: always()\n      run: echo on-always\n";

    let s15 = make_n_steps(15, 3);
    let s16 = make_n_steps(16, 16);
    let s17 = make_n_steps(17, 1);
    let s32 = make_n_steps(32, 1);
    let s40 = make_n_steps(40, 2);

    let mut cases = serde_json::Map::new();
    cases.insert(
        "composite_plain".into(),
        snapshot_workflow(
            &db,
            repo_id,
            "on: push\njobs:\n  build:\n    steps:\n      - uses: acme/plain@v1\n",
            &[("acme/plain@v1", plain_comp)],
        )
        .await,
    );
    cases.insert(
            "composite_with_if".into(),
            snapshot_workflow(&db, repo_id,
                "on: push\njobs:\n  build:\n    steps:\n      - if: github.ref == 'refs/heads/main'\n        uses: acme/plain@v1\n",
                &[("acme/plain@v1", plain_comp)],
            ).await,
        );
    cases.insert(
            "composite_nested".into(),
            snapshot_workflow(&db, repo_id,
                "on: push\njobs:\n  plain:\n    steps:\n      - uses: acme/outer@v1\n  guarded:\n    steps:\n      - if: github.ref == 'refs/heads/main'\n        uses: acme/outer@v1\n",
                &[("acme/plain@v1", plain_comp), ("acme/outer@v1", nested_outer)],
            ).await,
        );
    cases.insert(
            "composite_with_builtins".into(),
            snapshot_workflow(&db, repo_id,
                "on: push\njobs:\n  direct:\n    steps:\n      - if: github.ref == 'refs/heads/main'\n        uses: acme/builtin-inner@v1\n  nested:\n    steps:\n      - if: github.ref == 'refs/heads/main'\n        uses: acme/builtin-outer@v1\n",
                &[
                    ("acme/builtin-inner@v1", builtin_inner),
                    ("acme/builtin-outer@v1", builtin_outer),
                ],
            ).await,
        );
    cases.insert(
        "composite_15_steps".into(),
        snapshot_workflow(
            &db,
            repo_id,
            "on: push\njobs:\n  build:\n    steps:\n      - uses: acme/s15@v1\n",
            &[("acme/s15@v1", &s15)],
        )
        .await,
    );
    cases.insert(
        "composite_16_steps".into(),
        snapshot_workflow(
            &db,
            repo_id,
            "on: push\njobs:\n  build:\n    steps:\n      - uses: acme/s16@v1\n",
            &[("acme/s16@v1", &s16)],
        )
        .await,
    );
    cases.insert(
        "composite_17_steps".into(),
        snapshot_workflow(
            &db,
            repo_id,
            "on: push\njobs:\n  build:\n    steps:\n      - uses: acme/s17@v1\n",
            &[("acme/s17@v1", &s17)],
        )
        .await,
    );
    cases.insert(
        "composite_32_steps".into(),
        snapshot_workflow(
            &db,
            repo_id,
            "on: push\njobs:\n  build:\n    steps:\n      - uses: acme/s32@v1\n",
            &[("acme/s32@v1", &s32)],
        )
        .await,
    );
    cases.insert(
        "composite_40_steps".into(),
        snapshot_workflow(
            &db,
            repo_id,
            "on: push\njobs:\n  build:\n    steps:\n      - uses: acme/s40@v1\n",
            &[("acme/s40@v1", &s40)],
        )
        .await,
    );
    cases.insert(
            "js_main_post".into(),
            snapshot_workflow(&db, repo_id,
                "on: push\njobs:\n  build:\n    steps:\n      - uses: acme/js@v1\n      - id: g\n        if: github.ref == 'refs/heads/main'\n        uses: acme/js@v1\n",
                &[("acme/js@v1", js_main_post)],
            ).await,
        );
    cases.insert(
            "composite_outputs_failure_always_matrix".into(),
            snapshot_workflow(&db, repo_id,
                "on: push\njobs:\n  build:\n    strategy:\n      matrix:\n        os: [a, b]\n    steps:\n      - id: out\n        uses: acme/out@v1\n      - uses: acme/js@v1\n      - run: echo ${{ steps.out.outputs.res }} ${{ matrix.os }}\n",
                &[
                    ("acme/out@v1", outputs_and_status),
                    ("acme/js@v1", js_main_post),
                ],
            ).await,
        );

    cases.insert(
        "deferred_matrix".into(),
        snapshot_workflow(
            &db,
            repo_id,
            r#"on: push
jobs:
  setup:
    outputs:
      m: ${{ steps.__build.outputs.m }}
    steps:
      - id: __build
        run: echo ready
  build:
    needs: setup
    strategy:
      matrix: ${{ fromJSON(needs.setup.outputs.m) }}
    steps:
      - uses: actions/cache@v4
        if: matrix.os == 'linux'
        with:
          path: target
          key: test
      - run: echo done
"#,
            &[],
        )
        .await,
    );
    assert!(cases["deferred_matrix"]["rows"]["build"]["deferred_matrix"].is_object());
    let actual = serde_json::Value::Object(cases);
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/actions_baseline_6626b808c.json"
    );
    if std::env::var_os("WRITE_ACTION_BASELINE").is_some() {
        std::fs::write(path, serde_json::to_string_pretty(&actual).unwrap() + "\n").unwrap();
        return;
    }
    let expected: serde_json::Value =
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(
        actual.as_object().unwrap().len(),
        expected.as_object().unwrap().len()
    );
    for (case, value) in actual.as_object().unwrap() {
        assert_eq!(value, &expected[case], "case {case}");
    }
}
