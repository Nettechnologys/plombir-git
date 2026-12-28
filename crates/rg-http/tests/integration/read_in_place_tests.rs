//! card_42ff5428c21d: what a route reads from a git directory is from the
//! repository the request was let in to.
//!
//! The directory is found by the name in the path, and the name can pass to another
//! repository once access has been decided. The route then says that there is no such
//! repository.

use std::path::Path;
use std::time::Duration;

use rg_db::entities::repository;
use sea_orm::{ActiveModelTrait as _, Set};
use tokio::io::AsyncWriteExt as _;

use crate::common::{
    create_initialised_repo,
    name_swap::{OURS, THEIRS},
    register_full,
    source_scan::{reaches_any, rust_code_only, src_root},
    spawn_test_app_with_db_and_repo_root,
};

pub(crate) async fn call_it(db: &rg_db::DatabaseConnection, id: i64, name: &str) {
    repository::ActiveModel {
        id: Set(id),
        name: Set(name.to_string()),
        ..Default::default()
    }
    .update(db)
    .await
    .unwrap();
}

/// A file with `mark` in it, one called `mark`, and a commit that says it.
pub(crate) fn mark(repository: &Path, work: &Path, mark: &str) {
    let run = |args: &[&str], cwd: &Path| {
        let ran = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .expect("git gateway")
            .run_with_env(
                args,
                Some(cwd),
                &[
                    ("GIT_AUTHOR_NAME", "alice"),
                    ("GIT_AUTHOR_EMAIL", "alice@example.com"),
                    ("GIT_COMMITTER_NAME", "alice"),
                    ("GIT_COMMITTER_EMAIL", "alice@example.com"),
                ],
            )
            .expect("run git");
        assert!(ran.success(), "git {args:?}: {}", ran.stderr_str());
    };
    let at = [repository.to_str().unwrap(), work.to_str().unwrap()];
    run(&["clone", "-q", at[0], at[1]], work.parent().unwrap());
    std::fs::write(work.join("mark.txt"), mark).unwrap();
    std::fs::write(work.join(mark), mark).unwrap();
    run(&["add", "."], work);
    run(&["commit", "-q", "-m", mark], work);
    run(&["push", "-q", "origin", "HEAD"], work);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_route_reads_is_from_the_repository_the_request_was_let_in_to() {
    let (base, db, root) = spawn_test_app_with_db_and_repo_root().await;
    let work = tempfile::tempdir().unwrap();
    let (session, _) = register_full(&base, "alice", "alice@example.com").await;
    let ours = create_initialised_repo(&base, &session, "app").await;
    let theirs = create_initialised_repo(&base, &session, "other").await;
    let at = |name: &str| root.join(format!("alice/{name}.git"));
    mark(&at("app"), &work.path().join("app"), OURS);
    mark(&at("other"), &work.path().join("other"), THEIRS);

    let http = reqwest::Client::new();
    let made = http
        .post(format!("{base}/api/v1/users/tokens"))
        .bearer_auth(&session)
        .json(&serde_json::json!({
            "name": "confined", "scopes": "repo", "repositories": ["alice/app"],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(made.status(), 201);
    let token = made.json::<serde_json::Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();

    for path in ["raw/mark.txt", "tree", "log"] {
        let request = http
            .get(format!("{base}/api/v1/repos/alice/app/{path}"))
            .bearer_auth(&token);
        let ask = || {
            let request = request.try_clone().unwrap();
            tokio::spawn(async move {
                let answer = request.send().await.unwrap();
                (answer.status().as_u16(), answer.text().await.unwrap())
            })
        };
        let (status, said) = ask().await.unwrap();
        assert_eq!(status, 200, "{path}: {said}");
        assert!(said.contains(OURS) && !said.contains(THEIRS), "{said}");

        // Whoever opens the repository waits for its HEAD. Access is decided then,
        // and next to nothing is read.
        let head = std::fs::read(at("app").join("HEAD")).unwrap();
        std::fs::remove_file(at("app").join("HEAD")).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(at("app").join("HEAD"))
            .status();
        assert!(made.expect("run mkfifo").success());
        let asked = ask();
        let mut pipe = opened(&at("app").join("HEAD")).await;

        std::fs::rename(at("app"), at("gone")).unwrap();
        call_it(&db, ours, "gone").await;
        std::fs::rename(at("other"), at("app")).unwrap();
        call_it(&db, theirs, "app").await;
        // One that goes on in the directory it has opened need not wait for the next HEAD.
        std::fs::write(at("gone").join("head"), &head).unwrap();
        std::fs::rename(at("gone").join("head"), at("gone").join("HEAD")).unwrap();
        pipe.write_all(&head).await.unwrap();
        drop(pipe);
        let (status, said) = asked.await.unwrap();
        assert!(
            status == 404 && !said.contains(THEIRS),
            "{path} is read from a repository the token was not issued for: {status} {said}"
        );

        std::fs::rename(at("app"), at("other")).unwrap();
        call_it(&db, theirs, "other").await;
        std::fs::rename(at("gone"), at("app")).unwrap();
        call_it(&db, ours, "app").await;
        let (status, said) = ask().await.unwrap();
        assert!(status == 200 && said.contains(OURS), "{path}: {said}");
    }
}

/// The pipe at `path`, once somebody has it open to read.
pub(crate) async fn opened(path: &Path) -> tokio::net::unix::pipe::Sender {
    for _ in 0..1000 {
        if let Ok(pipe) = tokio::net::unix::pipe::OpenOptions::new().open_sender(path) {
            return pipe;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("nobody opens {}", path.display());
}

/// What opens the git directory of the name in a path, or hands it on.
const OPENS: &[&str] = &[
    "ensure_repository_storage",
    "hold_repository_storage",
    "tree_listing_response",
    "compute_diff",
    "commit_diff",
    "compare_branches",
    "read_commit_subjects",
    "discover_issue_templates",
    "read_issue_config",
    "read_pull_request_template",
];

#[test]
fn every_route_that_reads_a_git_directory_answers_in_place() {
    let source = src_root();
    let routes = std::fs::read_to_string(source.join("routes.rs")).unwrap();
    let code = rust_code_only(&routes);
    let (mut in_place, mut outside) = (0, Vec::new());
    for (at, _) in code.match_indices(".get") {
        let Some(route) = code[at..].split_once('(') else {
            continue;
        };
        let end = route.1.find("\n        )").unwrap_or(route.1.len());
        let route = (route.0, &route.1[..end]);
        if !matches!(route.0, ".get" | ".get_with") {
            continue;
        }
        let Some((module, handler)) = route
            .1
            .split(',')
            .find_map(|part| part.trim().strip_prefix("api::")?.split_once("::"))
        else {
            continue;
        };
        if handler.contains("::") {
            continue;
        }
        let text = std::fs::read_to_string(source.join(format!("api/{module}.rs")))
            .or_else(|_| std::fs::read_to_string(source.join(format!("api/{module}/mod.rs"))))
            .unwrap_or_else(|error| panic!("the module of {module}::{handler}: {error}"));
        // A handler that comes from another file by `pub use` reads no directory here.
        if reaches_any(&text, handler, OPENS) != Some(true) {
            continue;
        }
        if route.1.contains("&in_place") {
            in_place += 1;
        } else {
            outside.push(format!("{module}::{handler}"));
        }
    }
    assert!(
        outside.is_empty(),
        "these read a git directory by the name in the path: {outside:?}\n\
         Declare them with `.get_with(…, &in_place)`, so that a name that has passed to \
         another repository is not answered from it"
    );
    assert!(
        in_place > 15,
        "only {in_place} routes found: the scan is broken"
    );
}
