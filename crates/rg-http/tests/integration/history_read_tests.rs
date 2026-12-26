//! What reads a whole history is read once and kept (card_3cd50483d20c) — for
//! whoever may still see the repository, and for that repository only.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::common::{register_full, spawn_test_app_with_repo_root};

const OWNER: &str = "history-owner";
const REPO: &str = "history-repo";

/// Every answer that is kept.
const READS: [&str; 5] = [
    "tree/commits",
    "commit-count",
    "languages",
    "files",
    "log?path=old.rs&limit=1",
];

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
    work: tempfile::TempDir,
}

impl Fixture {
    async fn start() -> Self {
        let (base, repo_root) = spawn_test_app_with_repo_root().await;
        let (token, _) = register_full(&base, OWNER, "history@example.com").await;
        let fixture = Self {
            base,
            token,
            bare: repo_root.join(format!("{OWNER}/{REPO}.git")),
            work: tempfile::tempdir().expect("tempdir"),
        };
        fixture.create().await;
        let work = fixture.work.path();
        git(work, &["init", "-q", "-b", "main"]);
        git(work, &["config", "user.name", "Seed"]);
        git(work, &["config", "user.email", "seed@example.test"]);
        fixture.commit("old.rs", "first");
        fixture.commit("new.rs", "second");
        fixture.push();
        fixture
    }

    async fn create(&self) {
        let response = reqwest::Client::new()
            .post(format!("{}/api/v1/repos", self.base))
            .bearer_auth(&self.token)
            .json(&json!({"name": REPO, "is_private": false}))
            .send()
            .await
            .expect("create");
        assert_eq!(response.status(), 201);
    }

    /// Commit `file` and return the id of the commit.
    fn commit(&self, file: &str, message: &str) -> String {
        let work = self.work.path();
        std::fs::write(work.join(file), message).expect("write");
        git(work, &["add", "-A"]);
        git(work, &["commit", "-q", "-m", message]);
        git(work, &["rev-parse", "HEAD"])
    }

    fn push(&self) {
        let bare = self.bare.to_string_lossy().into_owned();
        git(self.work.path(), &["push", "-q", "-f", &bare, "main"]);
    }

    async fn get(&self, token: Option<&str>, what: &str) -> (u16, Value) {
        let mut request =
            reqwest::Client::new().get(format!("{}/api/v1/repos/{OWNER}/{REPO}/{what}", self.base));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.expect("request");
        let status = response.status().as_u16();
        (status, response.json().await.expect("JSON"))
    }

    async fn owner_gets(&self, what: &str) -> Value {
        let (status, body) = self.get(Some(&self.token), what).await;
        assert_eq!(status, 200, "{what}: {body}");
        body
    }
}

#[tokio::test]
async fn the_same_question_does_not_walk_the_history_again() {
    let fixture = Fixture::start().await;
    let mut first = Vec::new();
    for what in READS {
        first.push(fixture.owner_gets(what).await);
    }
    assert_eq!(first[0]["entries"]["old.rs"]["message"], "first");
    assert_eq!(first[1]["count"], 2);
    assert_eq!(first[4]["commits"][0]["message"], "first");
    assert_eq!(first[4]["complete"], true);

    // Without its first commit the history cannot be walked to the end.
    let root = git(
        fixture.work.path(),
        &["rev-list", "--max-parents=0", "main"],
    );
    std::fs::remove_file(
        fixture
            .bare
            .join("objects")
            .join(&root[..2])
            .join(&root[2..]),
    )
    .expect("the first commit is a loose object");
    for (what, before) in READS.into_iter().zip(&first) {
        assert_eq!(&fixture.owner_gets(what).await, before, "{what}");
    }
    // The page asked for is part of the question.
    let (status, _) = fixture
        .get(Some(&fixture.token), "log?path=old.rs&limit=2")
        .await;
    assert_eq!(status, 500, "the object is missed when it is read");
}

#[tokio::test]
async fn a_push_is_seen_at_once() {
    let fixture = Fixture::start().await;
    for what in READS {
        fixture.owner_gets(what).await;
    }
    fixture.commit("old.rs", "third");
    fixture.push();
    assert_eq!(
        fixture.owner_gets("tree/commits").await["entries"]["old.rs"]["message"],
        "third"
    );
    assert_eq!(fixture.owner_gets("commit-count").await["count"], 3);
    assert_eq!(
        fixture.owner_gets("log?path=old.rs&limit=1").await["commits"][0]["message"],
        "third"
    );
}

#[tokio::test]
async fn an_answer_is_not_kept_for_who_may_no_longer_ask() {
    let fixture = Fixture::start().await;
    let (stranger, _) =
        register_full(&fixture.base, "history-stranger", "stranger@example.com").await;
    for what in READS {
        for token in [None, Some(stranger.as_str())] {
            assert_eq!(fixture.get(token, what).await.0, 200, "{what}");
        }
    }

    let response = reqwest::Client::new()
        .patch(format!("{}/api/v1/repos/{OWNER}/{REPO}", fixture.base))
        .bearer_auth(&fixture.token)
        .json(&json!({"is_private": true}))
        .send()
        .await
        .expect("make private");
    assert_eq!(response.status(), 200);
    for what in READS {
        for token in [None, Some(stranger.as_str())] {
            let (status, body) = fixture.get(token, what).await;
            assert!(matches!(status, 401 | 404), "{what}: {status} {body}");
        }
        fixture.owner_gets(what).await;
    }
}

#[tokio::test]
async fn a_repository_made_anew_under_the_name_answers_for_itself() {
    let fixture = Fixture::start().await;
    let old_tip = git(fixture.work.path(), &["rev-parse", "main"]);
    for what in READS {
        fixture.owner_gets(what).await;
        let separator = if what.contains('?') { '&' } else { '?' };
        fixture
            .owner_gets(&format!("{what}{separator}ref={old_tip}"))
            .await;
    }
    let response = reqwest::Client::new()
        .delete(format!("{}/api/v1/repos/{OWNER}/{REPO}", fixture.base))
        .bearer_auth(&fixture.token)
        .send()
        .await
        .expect("delete");
    assert!(response.status().is_success(), "{}", response.status());
    fixture.create().await;

    let work = fixture.work.path();
    git(work, &["checkout", "-q", "--orphan", "anew"]);
    fixture.commit("old.rs", "another history");
    git(work, &["branch", "-M", "main"]);
    fixture.push();
    assert_eq!(fixture.owner_gets("commit-count").await["count"], 1);
    assert_eq!(
        fixture.owner_gets("tree/commits").await["entries"]["old.rs"]["message"],
        "another history"
    );
    // The commit of the repository before is not one of this one.
    for what in READS {
        let separator = if what.contains('?') { '&' } else { '?' };
        let (status, body) = fixture
            .get(
                Some(&fixture.token),
                &format!("{what}{separator}ref={old_tip}"),
            )
            .await;
        assert_eq!(status, 404, "{what}: {body}");
    }
}
