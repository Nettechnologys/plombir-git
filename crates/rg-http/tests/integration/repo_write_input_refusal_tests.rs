//! What a person can type into the web editor, or an agent into `write_file`,
//! and git will not commit (card_a4705474e77b).
//!
//! The contents API hands the request to `git add` and `git commit`, and every
//! refusal of theirs came back as a 500: a file saved without a change, an
//! empty commit message, a path `.gitignore` covers, a path that ends in `/`
//! or goes through a file. Each of these is now either done or refused with a
//! reason the caller can act on.

use reqwest::StatusCode;
use serde_json::{json, Value};

use crate::common::{create_repo, register_full, spawn_test_app_with_repo_root};

const OWNER: &str = "refusal-owner";
const REPO: &str = "refusal-repo";

struct Fixture {
    base: String,
    token: String,
    bare: std::path::PathBuf,
}

impl Fixture {
    async fn with_files(files: &[(&str, &str)]) -> Self {
        let (base, repo_root) = spawn_test_app_with_repo_root().await;
        let (token, _) = register_full(&base, OWNER, "refusal@example.com").await;
        create_repo(&base, &token, REPO).await;
        let fixture = Self {
            base,
            token,
            bare: repo_root.join(format!("{OWNER}/{REPO}.git")),
        };
        for (path, content) in files {
            let (status, body) = fixture
                .write(path, json!({ "content": content, "message": "seed" }))
                .await;
            assert_eq!(status, 200, "seed {path}: {body}");
        }
        fixture
    }

    fn url(&self, path: &str) -> String {
        format!("{}/api/v1/repos/{OWNER}/{REPO}/contents/{path}", self.base)
    }

    async fn write(&self, path: &str, body: Value) -> (StatusCode, Value) {
        let request = reqwest::Client::new().post(self.url(path)).json(&body);
        self.send(request).await
    }

    async fn delete(&self, path: &str, message: &str, sha: &str) -> (StatusCode, Value) {
        let request = reqwest::Client::new()
            .delete(self.url(path))
            .query(&[("message", message), ("sha", sha)]);
        self.send(request).await
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> (StatusCode, Value) {
        let response = request
            .bearer_auth(&self.token)
            .send()
            .await
            .expect("request");
        let status = response.status();
        (status, response.json().await.unwrap_or_default())
    }

    fn git(&self, args: &[&str]) -> String {
        let output = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .expect("git gateway")
            .run(args, Some(&self.bare))
            .expect("git runs");
        assert!(output.success(), "git {args:?}: {}", output.stderr_str());
        output.stdout_str().trim().to_string()
    }

    fn head(&self) -> String {
        self.git(&["rev-parse", "refs/heads/main"])
    }

    fn blob(&self, path: &str) -> String {
        self.git(&["rev-parse", &format!("main:{path}")])
    }

    fn files(&self) -> String {
        self.git(&["ls-tree", "-r", "--name-only", "main"])
    }
}

fn message(body: &Value) -> &str {
    body["error"]["message"].as_str().unwrap_or_default()
}

#[tokio::test]
async fn an_empty_commit_message_is_refused() {
    let fixture = Fixture::with_files(&[("README.md", "readme\n")]).await;
    let head = fixture.head();
    let sha = fixture.blob("README.md");

    for empty in ["", " \n\t"] {
        for (path, body) in [
            ("new.md", json!({ "content": "x", "message": empty })),
            (
                "README.md",
                json!({ "content": "x", "message": empty, "sha": sha }),
            ),
        ] {
            let (status, body) = fixture.write(path, body).await;
            assert_eq!(status, 400, "write {path} with {empty:?}: {body}");
            assert!(message(&body).contains("commit message"), "{body}");
        }
        let (status, body) = fixture.delete("README.md", empty, &sha).await;
        assert_eq!(status, 400, "delete with {empty:?}: {body}");
        assert!(message(&body).contains("commit message"), "{body}");
    }
    assert_eq!(fixture.head(), head, "a refused edit commits nothing");
}

/// To `git commit` a message of trailers alone is an empty one.
#[tokio::test]
async fn a_commit_message_of_a_sign_off_alone_is_a_message() {
    let fixture = Fixture::with_files(&[]).await;
    let sign_off = "Signed-off-by: A Person <a@example.com>";
    let (status, body) = fixture
        .write("a.md", json!({ "content": "a\n", "message": sign_off }))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(fixture.git(&["log", "-1", "--format=%B", "main"]), sign_off);
    let (status, body) = fixture
        .delete("a.md", sign_off, &fixture.blob("a.md"))
        .await;
    assert_eq!(status, 200, "{body}");
}

/// Saved as it was — or changed only in what git does not store, such as the
/// line ends of a file `.gitattributes` calls text.
#[tokio::test]
async fn saving_a_file_without_a_change_says_there_is_none() {
    let fixture = Fixture::with_files(&[
        (".gitattributes", "*.txt text\n"),
        ("notes.txt", "one\ntwo\n"),
    ])
    .await;
    let head = fixture.head();
    let sha = fixture.blob("notes.txt");

    for content in ["one\ntwo\n", "one\r\ntwo\r\n"] {
        let (status, body) = fixture
            .write(
                "notes.txt",
                json!({ "content": content, "message": "touch", "sha": sha }),
            )
            .await;
        assert_eq!(status, 409, "{content:?}: {body}");
        assert_eq!(
            message(&body),
            "the edit does not change the file, so there is nothing to commit"
        );
    }
    assert_eq!(fixture.head(), head, "a refused edit commits nothing");
}

/// `.gitignore` keeps `git add .` from picking a file up. Here the person has
/// named the file.
#[tokio::test]
async fn a_path_gitignore_covers_can_be_written_updated_and_deleted() {
    let fixture = Fixture::with_files(&[(".gitignore", "*.log\nbuild/\n")]).await;

    for path in ["run.log", "build/out.txt"] {
        let (status, body) = fixture
            .write(path, json!({ "content": "one\n", "message": "add" }))
            .await;
        assert_eq!(status, 200, "create {path}: {body}");
        let (status, body) = fixture
            .write(
                path,
                json!({ "content": "two\n", "message": "update", "sha": fixture.blob(path) }),
            )
            .await;
        assert_eq!(status, 200, "update {path}: {body}");
        assert_eq!(fixture.git(&["show", &format!("main:{path}")]), "two");
        let (status, body) = fixture.delete(path, "drop", &fixture.blob(path)).await;
        assert_eq!(status, 200, "delete {path}: {body}");
    }
    assert_eq!(fixture.files(), ".gitignore");
}

#[tokio::test]
async fn a_path_that_names_no_file_is_refused() {
    let fixture = Fixture::with_files(&[("README.md", "readme\n")]).await;
    let head = fixture.head();
    let sha = fixture.blob("README.md");
    let long = "x".repeat(300);

    for path in [
        "notes/",
        "README.md/",
        "docs//guide.md",
        "README.md/guide.md",
        "README.md/deep/guide.md",
        "git~1/config",
        &long,
    ] {
        let (status, body) = fixture
            .write(path, json!({ "content": "x", "message": "add" }))
            .await;
        assert_eq!(status, 400, "create {path}: {body}");
        assert!(!message(&body).is_empty(), "{body}");
        let (status, body) = fixture
            .write(
                path,
                json!({ "content": "x", "message": "update", "sha": sha }),
            )
            .await;
        assert!(
            matches!(status.as_u16(), 400 | 404),
            "update {path}: {status} {body}"
        );
        let (status, body) = fixture.delete(path, "drop", &sha).await;
        assert!(
            matches!(status.as_u16(), 400 | 404),
            "delete {path}: {status} {body}"
        );
    }
    let (_, body) = fixture
        .write(
            "README.md/guide.md",
            json!({ "content": "x", "message": "add" }),
        )
        .await;
    assert!(message(&body).contains("is a file"), "{body}");
    assert_eq!(fixture.head(), head, "a refused edit commits nothing");
}

/// The path is a name, not a pattern: deleting the file `a*.txt` took every
/// file the pattern matches with it, and `:notes.txt` was git's own syntax.
#[tokio::test]
async fn a_file_name_is_not_read_as_a_pattern() {
    let fixture = Fixture::with_files(&[("ab.txt", "ab\n")]).await;

    for (path, name) in [("a%2A.txt", "a*.txt"), (":notes.txt", ":notes.txt")] {
        let (status, body) = fixture
            .write(path, json!({ "content": "x\n", "message": "add" }))
            .await;
        assert_eq!(status, 200, "create {name}: {body}");
        let sha = fixture.blob(name);
        let (status, body) = fixture.delete(path, "drop", &sha).await;
        assert_eq!(status, 200, "delete {name}: {body}");
        assert_eq!(fixture.files(), "ab.txt", "only {name} is deleted");
    }
}
