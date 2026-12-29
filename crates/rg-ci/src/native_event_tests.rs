//! card_d14d47db1b34: `on:` of `.plombir-git-ci.yml`.

use rg_core::ci::{NoMatchingCiJobs, WorkflowEventQuery};
use rg_core::error::InvalidRequest;

use crate::matrix_tests::commit_repo;
use crate::refused_workflow_tests::{expected, Ran};
use crate::step_model_tests::TestEvent;
use crate::{read_ci_config_for_test, unnamed_event, workflow_matches_event_at, CiEngine};

const FILE: &str = ".plombir-git-ci.yml";
const JOB: &str = "check:\n  script: [echo checked]\n";
const EVENTS: [&str; 4] = ["push", "pull_request", "workflow_dispatch", "merge_group"];

/// The jobs that `event` gets of `files`, on the ref such an event has.
fn jobs_of(files: &[(&str, &str)], event: &str) -> anyhow::Result<Vec<String>> {
    let files: Vec<_> = files.iter().map(|(p, c)| (*p, c.as_bytes())).collect();
    let (repo, sha) = commit_repo(&files);
    let (ref_name, base) = match event {
        "pull_request" => ("refs/pull/1/head", Some("main")),
        _ => ("refs/heads/main", None),
    };
    let config = read_ci_config_for_test(repo.path(), &sha, ref_name, event, base, None);
    if event == "pull_request" {
        // What is asked before anything is started says the same.
        let matches = workflow_matches_event_at(repo.path(), &sha, event, ref_name, base);
        match &config {
            Ok(_) => assert!(matches.unwrap()),
            Err(error) if error.is::<NoMatchingCiJobs>() => assert!(!matches.unwrap()),
            Err(_) => drop(matches.unwrap_err()),
        }
    }
    Ok(config?.jobs.into_keys().collect())
}

fn native(on: &str) -> String {
    format!("{on}{JOB}")
}

#[test]
fn a_native_file_is_started_by_the_events_it_names() {
    let cases: [(&str, &[&str]); 7] = [
        ("", &["push", "workflow_dispatch", "merge_group"]),
        ("on: pull_request\n", &["pull_request"]),
        ("on: push\n", &["push"]),
        ("\"on\": [push, pull_request]\n", &["push", "pull_request"]),
        ("on: [merge_group]\n", &["merge_group"]),
        ("on:\n  - workflow_dispatch\n", &["workflow_dispatch"]),
        (
            "on: [merge_group, workflow_dispatch, pull_request, push]\n",
            &EVENTS,
        ),
    ];
    for (on, starts) in cases {
        let yaml = native(on);
        for event in EVENTS {
            let jobs = jobs_of(&[(FILE, &yaml)], event);
            if starts.contains(&event) {
                assert_eq!(jobs.unwrap(), ["check"], "{on}{event}");
            } else {
                // Not a mistake in the file: nothing is published for it.
                let error = jobs.unwrap_err();
                assert!(error.is::<NoMatchingCiJobs>(), "{on}{event}: {error:#}");
                let said = error.to_string();
                assert!(said.contains(event) && said.contains(FILE), "{said}");
            }
        }
    }
}

/// `on` was a name for a job before it was a key, and still is.
#[test]
fn a_job_of_a_native_file_may_be_called_on() {
    let yaml = "stages: [on]\nfirst:\n  stage: on\n  script: [echo 1]\non:\n  stage: on\n  \
                script: [echo 2]\nlast:\n  stage: on\n  script: [echo 3]\n";
    for event in ["push", "workflow_dispatch", "merge_group"] {
        let jobs = jobs_of(&[(FILE, yaml)], event).unwrap();
        assert_eq!(jobs, ["first", "on", "last"], "{event}");
    }
    let error = jobs_of(&[(FILE, yaml)], "pull_request").unwrap_err();
    assert!(error.is::<NoMatchingCiJobs>(), "{error:#}");
    // What is wrong in it is told as in any other job.
    let error = jobs_of(
        &[(FILE, "on:\n  script: [echo]\n  scirpt: [echo]\n")],
        "push",
    );
    let error = error.unwrap_err();
    assert!(error.is::<InvalidRequest>());
    assert!(error.to_string().contains("scirpt"), "{error:#}");
}

#[test]
fn an_on_of_a_native_file_that_says_nothing_known_is_refused() {
    let cases = [
        ("on: pusj\n", "pusj in `on:` is unknown"),
        ("on: [push, pusj]\n", "pusj in `on:` is unknown"),
        (
            "on: [push, schedule]\n",
            "schedule in `on:` is only for Actions",
        ),
        (
            "on: workflow_call\n",
            "workflow_call in `on:` is only for Actions",
        ),
        ("on: [push, push]\n", "names push twice"),
        ("on: []\n", "names no event"),
        ("on:\n", "is no name of an event"),
        ("on: ~\n", "is no name of an event"),
        ("on: true\n", "is no name of an event"),
        ("on: [push, 1]\n", "is no name of an event"),
        ("on: [[push]]\n", "is no name of an event"),
        ("on: [push, ~]\n", "is no name of an event"),
        ("on: {}\n", "only for Actions workflows"),
        (
            "on: { push: { branches: [main] } }\n",
            "only for Actions workflows",
        ),
        ("on: { pull_request: }\n", "only for Actions workflows"),
        ("on: push\non: pull_request\n", "failed to parse"),
    ];
    for (on, reason) in cases {
        let yaml = native(on);
        // Whatever the event is: which of them the file is for cannot be told.
        for event in EVENTS {
            let error = jobs_of(&[(FILE, &yaml)], event).unwrap_err();
            assert!(error.is::<InvalidRequest>(), "{on}{event}: {error:#}");
            let said = error.to_string();
            assert!(said.contains(reason) && said.contains(FILE), "{on}{said}");
        }
    }
}

/// W27N-N1: a pull request is told of such a file, as a push is.
#[tokio::test]
async fn a_native_file_without_a_job_is_refused_whatever_starts_it() {
    for event in EVENTS {
        // It is not left out as one that the event does not start.
        let yaml = format!("on: {event}\nstages: [test]\n");
        assert!(jobs_of(&[(FILE, &yaml)], event).unwrap().is_empty());
        let other = if event == "push" {
            "pull_request"
        } else {
            "push"
        };
        let error = jobs_of(&[(FILE, &yaml)], other).unwrap_err();
        assert!(error.is::<NoMatchingCiJobs>(), "{event}: {error:#}");
    }
    for event in [
        TestEvent::on("push", None),
        TestEvent::pull_request("feature", "main"),
    ] {
        let yaml = "on: [push, pull_request]\nstages: [test]\n";
        let files = [("../../.plombir-git-ci.yml", yaml)];
        let error = Ran::of(&files, event).await.err().unwrap();
        assert!(error.is::<InvalidRequest>(), "{error:#}");
        assert!(error.to_string().contains("declares no jobs"), "{error:#}");
    }
}

/// The workflows come first, and the file runs for the events that they leave.
#[test]
fn a_native_file_beside_workflows_runs_for_the_events_they_leave() {
    const WORKFLOW: &str = ".gitea/workflows/ci.yml";
    let steps = "jobs:\n  test:\n    steps:\n      - run: echo tested\n";
    let on_push = format!("on: push\n{steps}");
    let on_pull_request = format!("on: pull_request\n{steps}");
    let both = native("on: [push, pull_request]\n");
    let jobs = |workflow: &str, native: &str, event| {
        jobs_of(&[(WORKFLOW, workflow), (FILE, native)], event)
    };
    assert_eq!(jobs(&on_push, &both, "push").unwrap(), ["ci/test"]);
    assert_eq!(jobs(&on_push, &both, "pull_request").unwrap(), ["check"]);
    assert_eq!(
        jobs(&on_pull_request, &both, "pull_request").unwrap(),
        ["ci/test"]
    );
    let error = jobs(&on_push, JOB, "pull_request").unwrap_err();
    assert!(error.is::<NoMatchingCiJobs>());
    let said = error.to_string();
    assert!(
        said.contains(".gitea/workflows/") && said.contains(FILE),
        "{said}"
    );
    // A file that nothing asks for is not looked into.
    let broken = native("on: pusj\n");
    assert_eq!(jobs(&on_push, &broken, "push").unwrap(), ["ci/test"]);
}

/// `only:` names branches and tags, and the ref of a pull request is neither.
#[test]
fn a_pull_request_that_no_job_is_for_is_not_a_pipeline_left_out() {
    let yaml = "on: pull_request\ncheck:\n  only: [main]\n  script: [echo]\n";
    let matches = |yaml: &str| {
        let (repo, sha) = commit_repo(&[(FILE, yaml.as_bytes())]);
        let head = "refs/pull/1/head";
        workflow_matches_event_at(repo.path(), &sha, "pull_request", head, Some("main")).unwrap()
    };
    assert!(!matches(yaml));
    assert!(matches(&yaml.replace("main", "refs/pull/1/head")));
    // The trigger says what is wrong with a job.
    assert!(matches(&yaml.replace("script", "scirpt")));
}

/// As in a workflow: what only GitHub has is told of, and is no mistake.
#[tokio::test]
async fn a_native_file_may_name_an_event_that_only_github_has() {
    const NOTE: &str = "CI configuration: .plombir-git-ci.yml";
    let run = |yaml: String| async move {
        let files = [("../../.plombir-git-ci.yml", yaml.as_str())];
        Ran::of(&files, TestEvent::on("push", None)).await
    };
    let ran = run(native("on: [push, deployment]\n")).await.unwrap();
    assert_eq!(
        ran.statuses().await,
        expected(&[
            (NOTE, "skipped"),
            ("check", "success"),
            ("pipeline", "success"),
        ])
    );
    let log = ran.log(NOTE).await;
    assert!(log.contains("deployment") && log.contains(FILE), "{log}");

    // The stages stay what they are: the order of the file.
    let staged = "on: [push, deployment]\nstages: [build, test]\nbuild:\n  stage: build\n  \
                  script: [exit 1]\ntest:\n  stage: test\n  script: [echo tested]\n";
    let ran = run(staged.to_owned()).await.unwrap();
    assert_eq!(
        ran.statuses().await,
        expected(&[
            (NOTE, "skipped"),
            ("build", "failed"),
            ("test", "skipped"),
            ("pipeline", "failed"),
        ])
    );

    // Alone, or with no job for the ref beside it, it is no pipeline.
    let excluded = "on: [push, deployment]\ncheck:\n  only: [other]\n  script: [echo]\n";
    for yaml in [native("on: deployment\n"), excluded.to_owned()] {
        let error = run(yaml.clone()).await.err().unwrap();
        assert!(error.is::<NoMatchingCiJobs>(), "{yaml}{error:#}");
    }
}

#[tokio::test]
async fn a_native_job_of_a_pull_request_knows_what_it_runs_for() {
    let yaml = "on: pull_request\n\
                check:\n  if: github.event_name == 'pull_request'\n  script:\n    \
                - echo \"<$CI_EVENT|$CI_HEAD_REF|$CI_BASE_REF|$CI_REF>\"\n\
                never:\n  if: github.event_name == 'push'\n  script: [echo pushed]\n";
    let files = [("../../.plombir-git-ci.yml", yaml)];
    let event = TestEvent::pull_request("feature", "main");
    let ran = Ran::of(&files, event).await.unwrap();
    assert_eq!(
        ran.statuses().await,
        expected(&[
            ("check", "success"),
            ("never", "skipped"),
            ("pipeline", "success"),
        ])
    );
    let log = ran.log("check").await;
    assert!(
        log.contains("<pull_request|feature|main|refs/pull/1/head>"),
        "{log}"
    );
}

/// The form of a manual run says why there will be none.
#[test]
fn the_form_of_a_manual_run_tells_of_a_native_file_that_has_none() {
    use rg_core::ci::{CiTrigger as _, WorkflowDispatchSchemaQuery};

    let notes = |files: &[(&str, &str)]| {
        let files: Vec<_> = files.iter().map(|(p, c)| (*p, c.as_bytes())).collect();
        let (repo, sha) = commit_repo(&files);
        let query = WorkflowDispatchSchemaQuery {
            repo_path: repo.path(),
            commit_sha: &sha,
        };
        let notes = CiEngine::new()
            .workflow_dispatch_schema(query)
            .unwrap()
            .notes;
        let told = notes.into_iter().map(|note| (note.path, note.reason));
        told.collect::<Vec<_>>()
    };
    for runs in [JOB.to_owned(), native("on: [push, workflow_dispatch]\n")] {
        assert_eq!(notes(&[(FILE, &runs)]), [], "{runs}");
    }
    for (on, reason) in [
        ("on: pull_request\n", "workflow_dispatch"),
        ("on: deployment\n", "deployment"),
        ("on: pusj\n", "pusj"),
    ] {
        let file = native(on);
        let told = notes(&[(FILE, &file)]);
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].0 == FILE && told[0].1.contains(reason), "{told:?}");
        // A workflow that runs by hand leaves nothing for the file.
        let workflow = "on: workflow_dispatch\njobs:\n  a:\n    steps:\n      - run: echo\n";
        let files = [(".gitea/workflows/ci.yml", workflow), (FILE, &file)];
        assert_eq!(notes(&files), [], "{on}");
    }
}

/// What the merge queue tells of a repository whose merges nothing checks.
#[test]
fn an_event_that_no_file_names_is_told_of() {
    const WORKFLOW: &str = ".gitea/workflows/ci.yml";
    let why = |files: &[(&str, &str)]| {
        let files: Vec<_> = files.iter().map(|(p, c)| (*p, c.as_bytes())).collect();
        let (repo, sha) = commit_repo(&files);
        unnamed_event(repo.path(), &sha, "merge_group").unwrap()
    };
    let workflow = |on: &str| format!("on: {on}\njobs:\n  a:\n    steps:\n      - run: echo\n");
    let on_push = native("on: push\n");
    let said = why(&[(FILE, &on_push)]).unwrap();
    assert!(
        said.contains(FILE) && said.contains("merge_group"),
        "{said}"
    );
    let files = [(WORKFLOW, &*workflow("push")), (FILE, &on_push)];
    let said = why(&files).unwrap();
    assert!(
        said.contains(FILE) && said.contains(".gitea/workflows/"),
        "{said}"
    );
    assert!(why(&[(WORKFLOW, &workflow("push"))]).is_some());

    // One of them runs, or cannot be read, or there is no CI.
    assert_eq!(why(&[(FILE, JOB)]), None);
    assert_eq!(why(&[(FILE, &native("on: merge_group\n"))]), None);
    assert_eq!(why(&[(FILE, &native("on: pusj\n"))]), None);
    assert_eq!(why(&[("README.md", "none")]), None);
    for on in [
        "merge_group",
        "pull_request",
        "{ pull_request: { branches: [x] } }",
    ] {
        let files = [(WORKFLOW, &*workflow(on)), (FILE, &on_push)];
        assert_eq!(why(&files), None, "{on}");
    }
    assert_eq!(
        why(&[(WORKFLOW, &workflow("pusj")), (FILE, &on_push)]),
        None
    );
}

/// The gate asked with the event of a push is the one of the limit of a push.
#[test]
fn a_push_that_starts_nothing_takes_no_place_among_its_pipelines() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    for (on, starts) in [
        ("on: pull_request\n", false),
        ("", true),
        ("on: pusj\n", true),
    ] {
        let (repo, sha) = commit_repo(&[(FILE, native(on).as_bytes())]);
        let query = WorkflowEventQuery {
            repo_path: repo.path(),
            commit_sha: &sha,
            event: "push",
            event_action: None,
            ref_name: "refs/heads/main",
            base_branch: None,
            previous_sha: None,
        };
        let engine = CiEngine::new();
        let asked = rg_core::ci::CiTrigger::would_start_pipeline_async(&engine, query);
        assert_eq!(runtime.block_on(asked).unwrap(), starts, "{on}");
    }
}

/// A native file without `on:` preserves the legacy rule for historical/internal
/// events outside `EVENTS` (`manual`, `retry`), while excluding `release`
/// (which is Actions-only and also rejected in explicit `on:`).
#[test]
fn unsaid_native_file_runs_for_legacy_manual_and_retry_but_not_release() {
    for legacy_event in ["manual", "retry"] {
        let jobs = jobs_of(&[(FILE, JOB)], legacy_event).unwrap_or_else(|e| {
            panic!("native file without on: should run for {legacy_event}: {e:#}")
        });
        assert_eq!(jobs, ["check"], "{legacy_event}");
    }

    let release_err = jobs_of(&[(FILE, JOB)], "release").unwrap_err();
    assert!(
        release_err.is::<NoMatchingCiJobs>(),
        "release must not start a native file without on:: {release_err:#}"
    );
    let msg = release_err.to_string();
    assert!(
        msg.contains("release") && !msg.contains("on: [push, release]"),
        "release refusal should not suggest invalid native syntax: {msg}"
    );

    let explicit_release = jobs_of(&[(FILE, &native("on: release\n"))], "push").unwrap_err();
    assert!(
        explicit_release.is::<InvalidRequest>(),
        "{explicit_release:#}"
    );
    assert!(
        explicit_release
            .to_string()
            .contains("release in `on:` is only for Actions"),
        "{explicit_release:#}"
    );
}

/// Round 2 #5: native `.plombir-git-ci.yml` has no `types:` filter, so it uses
/// the same default `pull_request` activity types as Actions (`opened`,
/// `synchronize`, `reopened`) and does NOT run for `ready_for_review` in either
/// the pre-check (`would_start_pipeline_async`) or config loading.
#[test]
fn native_pull_request_file_ignores_ready_for_review_in_both_checks() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let native_pr = native("on: pull_request\n");
    let bare_actions_pr =
        "on: pull_request\njobs:\n  a:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo\n";
    for files in [
        vec![(FILE, native_pr.as_bytes())],
        vec![
            (".github/workflows/pr.yml", bare_actions_pr.as_bytes()),
            (FILE, native_pr.as_bytes()),
        ],
    ] {
        let (repo, sha) = commit_repo(&files);
        let engine = CiEngine::new();
        for (action, expected) in [
            (Some("opened"), true),
            (Some("synchronize"), true),
            (Some("reopened"), true),
            (None, true),
            (Some("ready_for_review"), false),
        ] {
            let query = WorkflowEventQuery {
                repo_path: repo.path(),
                commit_sha: &sha,
                event: "pull_request",
                event_action: action,
                ref_name: "refs/pull/1/head",
                base_branch: Some("main"),
                previous_sha: None,
            };
            let precheck = runtime
                .block_on(rg_core::ci::CiTrigger::would_start_pipeline_async(
                    &engine, query,
                ))
                .unwrap();
            assert_eq!(
                precheck,
                expected,
                "pre-check mismatch for action={action:?} with {} file(s)",
                files.len()
            );

            let loaded = crate::read_ci_config_with_inputs(
                repo.path(),
                crate::RepositoryName {
                    owner: "acme",
                    name: "app",
                },
                &sha,
                "refs/pull/1/head",
                crate::WorkflowInvocation {
                    event: "pull_request",
                    event_action: action,
                    base_branch: Some("main"),
                    head_branch: Some("feat"),
                    previous_sha: None,
                    inputs: None,
                    schedule: None,
                    actions: None,
                    vars: None,
                    event_payload: None,
                },
            );
            if expected {
                assert!(
                    loaded.is_ok(),
                    "config load should accept action={action:?}: {:?}",
                    loaded.err()
                );
            } else {
                let err = loaded.unwrap_err();
                assert!(
                    err.is::<NoMatchingCiJobs>(),
                    "config load must reject ready_for_review as NoMatchingCiJobs: {err:#}"
                );
            }
        }
    }
}
