//! An edit over HTTP costs what it changes, not what the repository holds
//! (card_cfb5003addb3).
//!
//! Saving one file, deleting one and applying a suggestion each cloned the
//! whole repository and checked all of it out. What that checkout did along the
//! way still has to hold without it: the mode of a file, the links, the
//! `.gitattributes` of the folder, and that a refused edit leaves nothing.

use std::path::{Path, PathBuf};

use reqwest::{Method, StatusCode};
use serde_json::{json, Value};

use crate::common::{create_repo, register_full, spawn_test_app_with_repo_root};

const OWNER: &str = "plain-owner";
const REPO: &str = "plain-repo";

fn git(repo: &Path, args: &[&str]) -> String {
    let output = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .expect("git gateway")
        .run(args, Some(repo))
        .expect("git runs");
    assert!(output.success(), "git {args:?}: {}", output.stderr_str());
    output.stdout_str().trim().to_string()
}

struct Fixture {
    base: String,
    token: String,
    bare: PathBuf,
    /// The clone the history was made in.
    work: tempfile::TempDir,
}

impl Fixture {
    /// A repository whose `main` is what `history` commits in a work tree.
    async fn start(history: impl FnOnce(&Path)) -> Self {
        let (base, repo_root) = spawn_test_app_with_repo_root().await;
        let (token, _) = register_full(&base, OWNER, "plain@example.com").await;
        create_repo(&base, &token, REPO).await;
        let fixture = Self {
            base,
            token,
            bare: repo_root.join(format!("{OWNER}/{REPO}.git")),
            work: tempfile::tempdir().expect("tempdir"),
        };
        let work = fixture.work.path();
        git(work, &["init", "-q", "-b", "main"]);
        git(work, &["config", "user.name", "Seed"]);
        git(work, &["config", "user.email", "seed@example.test"]);
        history(work);
        git(
            work,
            &["push", "-q", &fixture.bare.to_string_lossy(), "main"],
        );
        fixture
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut request = reqwest::Client::new()
            .request(
                method,
                format!("{}/api/v1/repos/{OWNER}/{REPO}{path}", self.base),
            )
            .bearer_auth(&self.token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.expect("request");
        let status = response.status();
        (status, response.json().await.unwrap_or_default())
    }

    /// Save `path` of `main`, whether it is there or not.
    async fn save(&self, path: &str, content: &str) -> (StatusCode, Value) {
        let sha = self.blob(path);
        self.call(
            Method::POST,
            &format!("/contents/{path}"),
            Some(json!({ "content": content, "message": "edit", "sha": sha })),
        )
        .await
    }

    async fn delete(&self, path: &str) -> (StatusCode, Value) {
        let sha = self.blob(path).expect("a file to delete");
        self.call(
            Method::DELETE,
            &format!("/contents/{path}?message=drop&sha={sha}"),
            None,
        )
        .await
    }

    /// `<mode> <type> <id>` of a path of `main`.
    fn entry(&self, path: &str) -> Option<String> {
        let line = git(&self.bare, &["ls-tree", "main", "--", path]);
        line.split_once('\t').map(|(entry, _)| entry.to_string())
    }

    fn blob(&self, path: &str) -> Option<String> {
        self.entry(path)
            .and_then(|entry| entry.rsplit(' ').next().map(str::to_string))
    }

    fn mode(&self, path: &str) -> Option<String> {
        self.entry(path)
            .and_then(|entry| entry.split(' ').next().map(str::to_string))
    }

    /// The bytes git stores, before anything is trimmed.
    fn stored(&self, path: &str) -> Vec<u8> {
        rg_git::cli_gateway::global_gateway()
            .as_ref()
            .expect("git gateway")
            .run(&["show", &format!("main:{path}")], Some(&self.bare))
            .expect("git runs")
            .stdout
    }
}

fn commit(work: &Path, message: &str) {
    git(work, &["add", "--all"]);
    git(work, &["commit", "-q", "-m", message]);
}

fn write(work: &Path, path: &str, content: &str) {
    let full = work.join(path);
    std::fs::create_dir_all(full.parent().expect("a parent")).expect("folder");
    std::fs::write(full, content).expect("write");
}

/// Two versions of `data.txt`, the older of which is then gone from the server.
/// Whoever copies the history stumbles over it.
async fn with_unreadable_history() -> Fixture {
    let fixture = Fixture::start(|work| {
        write(work, "data.txt", "the old version\n");
        write(work, "notes.md", "one\ntwo\n");
        commit(work, "old");
        write(work, "data.txt", "the new version\n");
        commit(work, "new");
    })
    .await;
    let old = git(fixture.work.path(), &["rev-parse", "main~1:data.txt"]);
    let object = fixture.bare.join("objects").join(&old[..2]).join(&old[2..]);
    std::fs::remove_file(&object).expect("the old version is a loose object of the server");
    fixture
}

#[tokio::test]
async fn an_edit_does_not_read_the_history() {
    let fixture = with_unreadable_history().await;

    let (status, body) = fixture.save("notes.md", "one\nthree\n").await;
    assert_eq!(status, 200, "update: {body}");
    let (status, body) = fixture.save("docs/new.md", "new\n").await;
    assert_eq!(status, 200, "create: {body}");
    let (status, body) = fixture.delete("notes.md").await;
    assert_eq!(status, 200, "delete: {body}");
    let (status, body) = fixture
        .call(
            Method::POST,
            "/contents/topic.md",
            Some(json!({
                "branch": "topic", "from": "main", "content": "t\n", "message": "start",
            })),
        )
        .await;
    assert_eq!(status, 200, "a new branch: {body}");

    assert_eq!(
        git(&fixture.bare, &["ls-tree", "-r", "--name-only", "topic"]),
        "data.txt\ndocs/new.md\ntopic.md",
        "every other file is still there"
    );
    assert_eq!(git(&fixture.bare, &["rev-list", "--count", "topic"]), "6");
}

#[tokio::test]
async fn applying_a_suggestion_does_not_read_the_history() {
    let fixture = with_unreadable_history().await;
    let (status, body) = fixture
        .call(
            Method::POST,
            "/contents/notes.md",
            Some(json!({
                "branch": "topic", "from": "main", "content": "one\ntwo!\n", "message": "topic",
                "sha": fixture.blob("notes.md"),
            })),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let head = body["commit_sha"].as_str().expect("a commit").to_string();
    let (status, pull) = fixture
        .call(
            Method::POST,
            "/pulls",
            Some(json!({ "title": "topic", "head": "topic", "base": "main" })),
        )
        .await;
    assert_eq!(status, 201, "{pull}");
    let number = pull["number"].as_i64().expect("a number");
    let (status, comment) = fixture
        .call(
            Method::POST,
            &format!("/pulls/{number}/comments"),
            Some(json!({
                "path": "notes.md", "line": 2, "side": "RIGHT", "body": "calmer",
                "suggestion": "two.", "commit_id": head,
            })),
        )
        .await;
    assert_eq!(status, 201, "{comment}");
    let (status, body) = fixture
        .call(
            Method::POST,
            &format!("/pulls/{number}/suggestions/apply"),
            Some(json!({ "comment_ids": [comment["id"]] })),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(git(&fixture.bare, &["show", "topic:notes.md"]), "one\ntwo.");
    assert_eq!(git(&fixture.bare, &["rev-parse", "topic~1"]), head);
}

#[cfg(unix)]
#[tokio::test]
async fn an_edit_keeps_the_mode_of_a_file_and_does_not_write_through_a_link() {
    use std::os::unix::fs::{symlink, PermissionsExt as _};

    let fixture = Fixture::start(|work| {
        write(work, "run.sh", "#!/bin/sh\n");
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(work.join("run.sh"), mode).expect("chmod");
        symlink("run.sh", work.join("start")).expect("symlink");
        commit(work, "seed");
    })
    .await;

    let (status, body) = fixture.save("run.sh", "#!/bin/sh\necho hi\n").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(fixture.mode("run.sh").as_deref(), Some("100755"));
    assert_eq!(fixture.mode("start").as_deref(), Some("120000"));

    let (status, body) = fixture.save("plain.txt", "plain\n").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(fixture.mode("plain.txt").as_deref(), Some("100644"));

    let (status, body) = fixture.save("start", "#!/bin/sh\n").await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(fixture.mode("start").as_deref(), Some("120000"));
    let (status, body) = fixture.delete("start").await;
    assert_eq!(status, 200, "a link itself can be deleted: {body}");
    assert_eq!(fixture.entry("start"), None);
    assert_eq!(fixture.stored("run.sh"), b"#!/bin/sh\necho hi\n");
}

#[tokio::test]
async fn an_edit_is_stored_as_gitattributes_says() {
    let fixture = Fixture::start(|work| {
        write(
            work,
            ".gitattributes",
            "*.txt text eol=crlf\n*.id ident\n*.u16 text working-tree-encoding=UTF-16LE-BOM\n",
        );
        write(work, "docs/.gitattributes", "*.md text\n");
        write(work, "raw.md", "a\r\nb\r\n");
        commit(work, "seed");
    })
    .await;

    for (path, content, stored) in [
        ("a.txt", "a\r\nb\r\n", "a\nb\n"),
        // The rules of a folder, which only the commit has.
        ("docs/a.md", "a\r\nb\r\n", "a\nb\n"),
        ("raw.md", "a\r\nc\r\n", "a\r\nc\r\n"),
        ("a.id", "$Id: 123 $\n", "$Id$\n"),
        // The API takes and gives what git stores, and that is UTF-8. The
        // encoding is for a checkout. It used to end in a 500.
        ("a.u16", "привет\r\n", "привет\n"),
    ] {
        let (status, body) = fixture.save(path, content).await;
        assert_eq!(status, 200, "{path}: {body}");
        assert_eq!(fixture.stored(path), stored.as_bytes(), "{path}");
    }

    // An edit of the rules themselves goes by the new ones.
    let (status, body) = fixture.save(".gitattributes", "* text\r\n").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(fixture.stored(".gitattributes"), b"* text\n");
}

/// The commit is made, and then found to be one the branch does not take.
#[tokio::test]
async fn a_refused_edit_leaves_nothing_in_the_repository() {
    let fixture = Fixture::start(|work| {
        write(work, "notes.md", "one\n");
        commit(work, "seed");
    })
    .await;
    let (status, body) = fixture
        .call(
            Method::POST,
            "/branches/protection",
            Some(json!({ "branch_name": "main", "require_signed_commits": true })),
        )
        .await;
    assert!(status.is_success(), "{status}: {body}");
    let objects = || git(&fixture.bare, &["count-objects", "-v"]);
    let before = (objects(), git(&fixture.bare, &["rev-parse", "main"]));

    let (status, body) = fixture.save("notes.md", "a text no other file has\n").await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(
        (objects(), git(&fixture.bare, &["rev-parse", "main"])),
        before
    );
    let beside: Vec<_> = std::fs::read_dir(fixture.bare.parent().expect("the owner's folder"))
        .expect("read_dir")
        .map(|entry| entry.expect("entry").file_name())
        .filter(|name| name.to_string_lossy().contains(".worktree-"))
        .collect();
    assert!(beside.is_empty(), "{beside:?}");
}

#[tokio::test]
async fn edits_of_one_branch_at_once_each_land_or_are_told_of_the_conflict() {
    let fixture = Fixture::start(|work| {
        write(work, "notes.md", "one\n");
        commit(work, "seed");
    })
    .await;
    let paths: Vec<String> = (0..6).map(|n| format!("file-{n}.md")).collect();
    let saving = &fixture;
    let answers = futures::future::join_all(paths.iter().map(|path| async move {
        let answer = saving.save(path, &format!("{path}\n")).await;
        (path, answer)
    }))
    .await;

    let mut landed = vec!["notes.md".to_string()];
    for (path, (status, body)) in answers {
        match status.as_u16() {
            200 => landed.push(path.clone()),
            409 => {}
            _ => panic!("{path}: {status} {body}"),
        }
    }
    assert!(landed.len() > 1, "one of them has nobody to lose to");
    landed.sort();
    assert_eq!(
        git(&fixture.bare, &["ls-tree", "-r", "--name-only", "main"]),
        landed.join("\n")
    );
    assert_eq!(
        git(&fixture.bare, &["rev-list", "--count", "main"]),
        landed.len().to_string()
    );
}

/// How long one edit takes beside a short and a long history. A measurement:
/// it prints and judges nothing.
///
/// `PLOMBIR_GIT_EDIT_HISTORY_MB` sets the size of the long one, 64 by default.
#[tokio::test]
#[ignore = "a measurement, run by hand with --ignored --nocapture"]
async fn measure_an_edit_by_the_size_of_the_history() {
    let long: usize = std::env::var("PLOMBIR_GIT_EDIT_HISTORY_MB")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(64);
    for megabytes in [1, long] {
        let fixture = Fixture::start(|work| {
            write(work, "notes.md", "0\n");
            let mut noise = 0x9e37_79b9_7f4a_7c15_u64;
            for step in 0..megabytes {
                let bytes: Vec<u8> = (0..131_072)
                    .flat_map(|_| {
                        noise ^= noise << 13;
                        noise ^= noise >> 7;
                        noise ^= noise << 17;
                        noise.to_le_bytes()
                    })
                    .collect();
                std::fs::write(work.join("noise.bin"), bytes).expect("write");
                commit(work, &format!("noise {step}"));
            }
        })
        .await;
        let mut times = Vec::new();
        for step in 1..=5 {
            let started = std::time::Instant::now();
            let (status, body) = fixture.save("notes.md", &format!("{step}\n")).await;
            times.push(started.elapsed());
            assert_eq!(status, 200, "{body}");
        }
        times.sort();
        println!(
            "{megabytes} MB of history: median edit {:?}, all {times:?}",
            times[2]
        );
    }
}
