//! card_42ff5428c21d: what a route reads from a git directory is from the
//! repository the request was let in to.
//!
//! The directory is found by the name in the path, and the name can pass to another
//! repository once access has been decided. The route then says that there is no such
//! repository.

use std::path::Path;
use std::time::Duration;

use rg_db::entities::{pull_request, repository};
use sea_orm::{ActiveModelTrait as _, ColumnTrait as _, EntityTrait as _, QueryFilter as _, Set};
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

    // The last is a file the other repository does not have.
    for path in ["raw/mark.txt", "tree", "log", "raw/for-this-token"] {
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
            status == 404 && said.contains("repository not found") && !said.contains(THEIRS),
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
    "merge_is_undecided",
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

/// The pipe in place of the HEAD of the repository at `path`, and what was in it.
/// Whoever opens the repository waits for it.
fn hold_head(path: &Path) -> Vec<u8> {
    let head = std::fs::read(path.join("HEAD")).unwrap();
    std::fs::remove_file(path.join("HEAD")).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(path.join("HEAD"))
        .status();
    assert!(made.expect("run mkfifo").success());
    head
}

/// Everything in the directory `from`, to `to`.
fn copy_directory(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let to = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_directory(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), to).unwrap();
        }
    }
}

/// Whether a directory can be held open here, and read wherever it is by then.
const HOLDS_DIRECTORIES: bool = cfg!(target_os = "linux");

/// The name of a fork passes to a private repository while the fork is read. The answer
/// is of the fork, or that it has to be asked again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_is_read_from_a_fork_is_from_that_fork() {
    let (base, db, root) = spawn_test_app_with_db_and_repo_root().await;
    let work = tempfile::tempdir().unwrap();
    let (alice, _) = register_full(&base, "alice", "alice@example.com").await;
    let (bob, _) = register_full(&base, "bob", "bob@example.com").await;
    create_initialised_repo(&base, &alice, "app").await;
    let http = reqwest::Client::new();
    let send = |method: reqwest::Method, path: &str, who: &str, body: serde_json::Value| {
        let request = http
            .request(method, format!("{base}/api/v1/repos/{path}"))
            .bearer_auth(who)
            .json(&body);
        async move {
            let answer = request.send().await.unwrap();
            (answer.status().as_u16(), answer.text().await.unwrap())
        }
    };
    let (status, said) = send(
        reqwest::Method::POST,
        "alice/app/fork",
        &bob,
        serde_json::json!({}),
    )
    .await;
    assert_eq!(status, 201, "{said}");
    let fork = serde_json::from_str::<serde_json::Value>(&said).unwrap()["id"]
        .as_i64()
        .unwrap();
    let secret = create_initialised_repo(&base, &bob, "other").await;
    let at = |name: &str| root.join(format!("bob/{name}.git"));
    // Of one history with the fork, or there would be nothing to compare.
    std::fs::remove_dir_all(at("other")).unwrap();
    copy_directory(&at("app"), &at("other"));
    mark(&at("app"), &work.path().join("app"), OURS);
    mark(&at("other"), &work.path().join("other"), THEIRS);
    for name in ["app", "other"] {
        let made = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .expect("git gateway")
            .run_with_env(&["branch", "feat", "main"], Some(&at(name)), &[])
            .expect("run git");
        assert!(made.success(), "{name}: {}", made.stderr_str());
    }
    repository::ActiveModel {
        id: Set(secret),
        is_private: Set(true),
        ..Default::default()
    }
    .update(&db)
    .await
    .unwrap();
    let (status, said) = send(
        reqwest::Method::POST,
        "alice/app/pulls",
        &bob,
        serde_json::json!({ "title": "one", "head": "bob:feat", "base": "main" }),
    )
    .await;
    assert_eq!(status, 201, "{said}");

    for path in ["compare?base=main&head=bob:feat", "pulls/1/diff"] {
        let ask = || {
            let request = http
                .get(format!("{base}/api/v1/repos/alice/app/{path}"))
                .bearer_auth(&alice);
            tokio::spawn(async move {
                let answer = request.send().await.unwrap();
                (answer.status().as_u16(), answer.text().await.unwrap())
            })
        };
        let (status, said) = ask().await.unwrap();
        assert_eq!(status, 200, "{path}: {said}");
        assert!(said.contains(OURS) && !said.contains(THEIRS), "{said}");

        let head = hold_head(&at("app"));
        let asked = ask();
        let mut pipe = opened(&at("app").join("HEAD")).await;
        std::fs::rename(at("app"), at("gone")).unwrap();
        call_it(&db, fork, "gone").await;
        std::fs::rename(at("other"), at("app")).unwrap();
        call_it(&db, secret, "app").await;
        std::fs::remove_file(at("gone").join("HEAD")).unwrap();
        std::fs::write(at("gone").join("HEAD"), &head).unwrap();
        pipe.write_all(&head).await.unwrap();
        drop(pipe);
        let (status, said) = asked.await.unwrap();
        let expected = if HOLDS_DIRECTORIES {
            status == 200 && said.contains(OURS)
        } else {
            status == 503 && said.contains("try again")
        };
        assert!(
            expected && !said.contains(THEIRS),
            "{path} is read from a repository that is not the fork: {status} {said}"
        );

        std::fs::rename(at("app"), at("other")).unwrap();
        call_it(&db, secret, "other").await;
        std::fs::rename(at("gone"), at("app")).unwrap();
        call_it(&db, fork, "app").await;
        let (status, said) = ask().await.unwrap();
        assert!(
            status == 200 && said.contains(OURS) && !said.contains(THEIRS),
            "{path}: {said}"
        );
    }

    // And while a pull request is opened from it.
    let tip = |name: &str| {
        let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        let ran = gateway.run_with_env(&["rev-parse", "again"], Some(&at(name)), &[]);
        ran.unwrap().stdout_str().trim().to_string()
    };
    for name in ["app", "other"] {
        let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        let made = gateway.run_with_env(&["branch", "again", "main"], Some(&at(name)), &[]);
        assert!(made.unwrap().success(), "{name}");
    }
    let (ours, theirs) = (tip("app"), tip("other"));
    assert_ne!(ours, theirs);
    let open = || {
        tokio::spawn(send(
            reqwest::Method::POST,
            "alice/app/pulls",
            &bob,
            serde_json::json!({ "title": "two", "head": "bob:again", "base": "main" }),
        ))
    };
    let head = hold_head(&at("app"));
    let asked = open();
    let mut pipe = opened(&at("app").join("HEAD")).await;
    std::fs::rename(at("app"), at("gone")).unwrap();
    call_it(&db, fork, "gone").await;
    std::fs::rename(at("other"), at("app")).unwrap();
    call_it(&db, secret, "app").await;
    std::fs::remove_file(at("gone").join("HEAD")).unwrap();
    std::fs::write(at("gone").join("HEAD"), &head).unwrap();
    pipe.write_all(&head).await.unwrap();
    drop(pipe);
    let (status, said) = asked.await.unwrap();
    let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let held = gateway.run_with_env(
        &["for-each-ref", "--format=%(objectname)"],
        Some(&root.join("alice/app.git")),
        &[],
    );
    let held = held.unwrap().stdout_str().to_string();
    assert!(!held.contains(&theirs), "{status} {said}: {held}");
    let made = pull_request::Entity::find()
        .filter(pull_request::Column::HeadBranch.eq("again"))
        .all(&db)
        .await
        .unwrap();
    let made: Vec<_> = made.into_iter().filter_map(|pr| pr.head_sha).collect();
    if HOLDS_DIRECTORIES {
        assert_eq!((status, made), (201, vec![ours]), "{said}");
    } else {
        assert!(status == 503 && made.is_empty(), "{status} {said} {made:?}");
        std::fs::rename(at("app"), at("other")).unwrap();
        call_it(&db, secret, "other").await;
        std::fs::rename(at("gone"), at("app")).unwrap();
        call_it(&db, fork, "app").await;
        let (status, said) = open().await.unwrap();
        assert!(status == 201 && said.contains(&ours), "{status} {said}");
    }
}

/// A repository is renamed while a git client is answered. The answer is its own, or that
/// it has to be asked again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_git_client_is_answered_while_a_repository_is_renamed() {
    let (base, db, root) = spawn_test_app_with_db_and_repo_root().await;
    let work = tempfile::tempdir().unwrap();
    let (alice, _) = register_full(&base, "alice", "alice@example.com").await;
    let app = create_initialised_repo(&base, &alice, "app").await;
    let other = create_initialised_repo(&base, &alice, "other").await;
    let at = |name: &str| root.join(format!("alice/{name}.git"));
    let run = |name: &str, args: &[&str]| {
        let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        let ran = gateway.run_with_env(args, Some(&at(name)), &[]).unwrap();
        assert!(ran.success(), "{name}: {}", ran.stderr_str());
        ran.stdout_str().trim().to_string()
    };
    for (id, name, said) in [(app, "app", OURS), (other, "other", THEIRS)] {
        mark(&at(name), &work.path().join(name), said);
        run(name, &["branch", &format!("of-{name}"), "main"]);
        repository::ActiveModel {
            id: Set(id),
            is_private: Set(id == other),
            ..Default::default()
        }
        .update(&db)
        .await
        .unwrap();
    }
    let theirs = run("other", &["rev-parse", "main"]);

    let http = reqwest::Client::new();
    let address = format!("{base}/alice/app.git");
    let listed = http.get(format!("{address}/info/refs?service=git-upload-pack"));
    let post = |body: String| {
        http.post(format!("{address}/git-upload-pack"))
            .header("content-type", "application/x-git-upload-pack-request")
            .body(body)
    };
    let listed_v2 = post("0014command=ls-refs\n00010000".to_string());
    let listed_v2 = listed_v2.header("git-protocol", "version=2");
    let fetched = post(format!("0032want {theirs}\n00000009done\n"));
    let fetched_v2 = post(format!(
        "0012command=fetch\n00010032want {theirs}\n0009done\n0000"
    ));
    let fetched_v2 = fetched_v2.header("git-protocol", "version=2");

    for (what, request, refused) in [
        ("info/refs", listed, 503),
        ("ls-refs", listed_v2, 200),
        ("upload-pack", fetched, 200),
        ("fetch", fetched_v2, 200),
    ] {
        let ask = || {
            let request = request.try_clone().unwrap();
            tokio::spawn(async move {
                let answer = request.send().await.unwrap();
                let status = answer.status().as_u16();
                let said = answer.bytes().await.unwrap();
                (status, String::from_utf8_lossy(&said).into_owned())
            })
        };
        let lists = what.ends_with("refs");
        let is_ours = |(status, said): &(u16, String)| {
            let ours = if lists {
                "refs/heads/of-app"
            } else {
                "not our ref"
            };
            *status == 200 && said.contains(ours)
        };
        let before = ask().await.unwrap();
        assert!(is_ours(&before), "{what}: {before:?}");

        let head = hold_head(&at("app"));
        let asked = ask();
        let mut pipe = opened(&at("app").join("HEAD")).await;
        std::fs::rename(at("app"), at("gone")).unwrap();
        call_it(&db, app, "gone").await;
        std::fs::rename(at("other"), at("app")).unwrap();
        call_it(&db, other, "app").await;
        std::fs::remove_file(at("gone").join("HEAD")).unwrap();
        std::fs::write(at("gone").join("HEAD"), &head).unwrap();
        pipe.write_all(&head).await.unwrap();
        drop(pipe);
        let answer = asked.await.unwrap();
        let expected = if HOLDS_DIRECTORIES {
            is_ours(&answer)
        } else {
            answer.0 == refused && answer.1.contains("try again")
        };
        assert!(
            expected && !answer.1.contains("of-other") && !answer.1.contains("PACK"),
            "{what} while the repository is renamed: {answer:?}"
        );

        std::fs::rename(at("app"), at("other")).unwrap();
        call_it(&db, other, "other").await;
        std::fs::rename(at("gone"), at("app")).unwrap();
        call_it(&db, app, "app").await;
        let after = ask().await.unwrap();
        assert!(is_ours(&after), "{what}: {after:?}");
    }
}

/// A repository that is renamed while it is read is at its new address, and whoever may
/// read it there is sent on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_that_a_rename_overtakes_is_sent_to_the_new_address() {
    use rg_db::ops::repo_redirect_ops::{record_move, Namespace};

    let (base, db, root) = spawn_test_app_with_db_and_repo_root().await;
    let (alice, alice_id) = register_full(&base, "alice", "alice@example.com").await;
    let app = create_initialised_repo(&base, &alice, "app").await;
    let at = |name: &str| root.join(format!("alice/{name}.git"));
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let head = hold_head(&at("app"));
    let asked = tokio::spawn(
        http.get(format!("{base}/api/v1/repos/alice/app/tree?ref=main"))
            .bearer_auth(&alice)
            .send(),
    );
    let mut pipe = opened(&at("app").join("HEAD")).await;
    std::fs::rename(at("app"), at("new")).unwrap();
    call_it(&db, app, "new").await;
    let home = Namespace::User(alice_id);
    record_move(&db, app, home, "app", home, "new")
        .await
        .unwrap();
    pipe.write_all(&head).await.unwrap();
    drop(pipe);
    let answer = asked.await.unwrap().unwrap();
    assert_eq!(answer.status(), 308);
    assert_eq!(
        answer.headers()["location"],
        "/api/v1/repos/alice/new/tree?ref=main"
    );
}
