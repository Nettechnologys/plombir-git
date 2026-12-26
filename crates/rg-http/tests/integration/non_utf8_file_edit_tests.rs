//! A file that is not UTF-8 cannot be destroyed through the contents API (F58).
//!
//! `GET /blob/{path}` answers with JSON, so a CP1251 file reaches a client with
//! every Cyrillic byte replaced by U+FFFD. Saving that text back used to commit
//! the replacement characters over the file and answer `200`. The browser is
//! only one such client: `write_file` of the MCP server and any script built on
//! read-modify-write do the same, so the refusal belongs to the server.
//!
//! What is asserted is the committed bytes, read with git and not through the
//! API whose reading of them is the defect.

use std::path::{Path, PathBuf};

use crate::common::{
    build_test_app_state, create_repo, register_full, setup_test_db, wait_for_listener,
};

/// `Привет, мир!` and an ASCII line in CP1251 — no NUL, so it reads as text.
const CP1251: &[u8] = b"\xcf\xf0\xe8\xe2\xe5\xf2, \xec\xe8\xf0!\nplain ascii line\n";
/// Valid UTF-8 that happens to contain the replacement character itself.
const UTF8_WITH_REPLACEMENT: &str = "the replacement character is \u{FFFD}\n";

/// Run git through the sanctioned gateway (the `test_no_raw_git_command_in_crates`
/// regression guard forbids raw git process construction).
fn git(args: &[&str], cwd: &Path) -> Vec<u8> {
    let output = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .expect("git gateway must initialize")
        .run(args, Some(cwd))
        .expect("git invocation failed");
    assert!(
        output.success(),
        "git {args:?} failed: {}",
        output.stderr_str().trim()
    );
    output.stdout
}

struct Fixture {
    base: String,
    token: String,
    bare: PathBuf,
    client: reqwest::Client,
    server: tokio::task::JoinHandle<()>,
}

impl Fixture {
    /// A live server with one repository holding the two files above.
    async fn start() -> Self {
        let (db, dir) = setup_test_db().await;
        let repo_root = dir.path().join("repos");
        std::fs::create_dir_all(&repo_root).unwrap();
        let bare = repo_root.join("legacy/demo.git");
        let app = rg_http::create_router_for_test(build_test_app_state(db, repo_root));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let _dir = dir;
            axum::serve(listener, app).await.unwrap();
        });
        wait_for_listener(&addr).await;
        let base = format!("http://{addr}");
        let (token, _) = register_full(&base, "legacy", "legacy@example.com").await;
        create_repo(&base, &token, "demo").await;

        let worktree = tempfile::tempdir().unwrap();
        let work = worktree.path();
        git(&["init", "--initial-branch=main"], work);
        git(&["config", "user.name", "Legacy"], work);
        git(&["config", "user.email", "legacy@example.com"], work);
        std::fs::write(work.join("readme.txt"), CP1251).unwrap();
        std::fs::write(work.join("unicode.txt"), UTF8_WITH_REPLACEMENT).unwrap();
        git(&["add", "."], work);
        git(&["commit", "-m", "seed"], work);
        git(
            &["push", "--force", bare.to_str().unwrap(), "main:main"],
            work,
        );

        Self {
            base,
            token,
            bare,
            client: reqwest::Client::new(),
            server,
        }
    }

    fn head(&self) -> Vec<u8> {
        git(&["rev-parse", "refs/heads/main"], &self.bare)
    }

    fn committed(&self, path: &str) -> Vec<u8> {
        git(&["show", &format!("refs/heads/main:{path}")], &self.bare)
    }

    async fn blob(&self, path: &str) -> serde_json::Value {
        let response = self
            .client
            .get(format!(
                "{}/api/v1/repos/legacy/demo/blob/{path}?ref=main",
                self.base
            ))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        response.json().await.unwrap()
    }

    /// Save `content` over `path` the way the web editor does.
    async fn save(
        &self,
        path: &str,
        branch: &str,
        content: &str,
        sha: &str,
    ) -> (u16, serde_json::Value) {
        let response = self
            .client
            .post(format!(
                "{}/api/v1/repos/legacy/demo/contents/{path}",
                self.base
            ))
            .bearer_auth(&self.token)
            .json(&serde_json::json!({
                "branch": branch,
                "content": content,
                "message": "edit",
                "sha": sha,
            }))
            .send()
            .await
            .unwrap();
        (
            response.status().as_u16(),
            response.json().await.unwrap_or_default(),
        )
    }
}

/// The reproduction: read, change an ASCII word, save. On the branch itself and
/// on one the save creates — both replace the same bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lossy_reading_is_not_committed_over_a_non_utf8_file() {
    let fixture = Fixture::start().await;
    let head = fixture.head();
    let blob = fixture.blob("readme.txt").await;
    let text = blob["content"].as_str().unwrap();
    assert!(text.contains('\u{FFFD}'), "the fixture must read lossily");
    let edited = text.replace("plain", "simple");

    for branch in ["main", "edit-legacy"] {
        let (status, body) = fixture
            .save("readme.txt", branch, &edited, blob["sha"].as_str().unwrap())
            .await;
        assert_eq!(status, 400, "saving to `{branch}` answered {body}");
        assert!(
            body.to_string().contains("UTF-8"),
            "the refusal must say what is wrong with the file: {body}"
        );
    }

    assert_eq!(fixture.head(), head, "the branch moved");
    assert_eq!(fixture.committed("readme.txt"), CP1251);
    let branches = git(&["branch", "--list", "edit-legacy"], &fixture.bare);
    assert!(branches.is_empty(), "the refused edit created its branch");
    fixture.server.abort();
}

/// The same path through the MCP server, whose `read_file` hands an agent the
/// lossy text and whose `write_file` sends it back whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_write_file_cannot_overwrite_a_non_utf8_file_with_its_lossy_reading() {
    let fixture = Fixture::start().await;
    let head = fixture.head();
    let blob = fixture.blob("readme.txt").await;

    let state = rg_mcp::AppState::new(fixture.base.clone(), fixture.token.clone());
    let request = rg_mcp::protocol::JsonRpcRequest {
        jsonrpc: "2.0".into(),
        id: serde_json::Value::from(1),
        method: "tools/call".into(),
        params: Some(serde_json::json!({
            "name": "write_file",
            "arguments": {
                "owner": "legacy",
                "repo": "demo",
                "path": "readme.txt",
                "branch": "main",
                "content": blob["content"].as_str().unwrap().replace("plain", "simple"),
                "message": "edit",
                "sha": blob["sha"],
            },
        })),
    };
    // The handler blocks on the runtime it is called from, as in `main.rs`.
    let answer =
        tokio::task::spawn_blocking(move || rg_mcp::tools::call_tool(&state, &request).result)
            .await
            .expect("the handler did not panic")
            .expect("a refused write is a tool result, not a protocol error")
            .to_string();

    assert_eq!(fixture.head(), head, "the branch moved: {answer}");
    assert_eq!(fixture.committed("readme.txt"), CP1251);
    assert!(answer.contains("UTF-8"), "{answer}");
    fixture.server.abort();
}

/// A client can tell a lossy reading from the file's own text, including from
/// a UTF-8 file that contains U+FFFD itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_blob_api_says_when_its_text_is_a_lossy_reading() {
    let fixture = Fixture::start().await;

    let legacy = fixture.blob("readme.txt").await;
    assert_eq!(legacy["lossy"], serde_json::json!(true), "{legacy}");
    assert_eq!(legacy["is_binary"], serde_json::json!(false));

    let unicode = fixture.blob("unicode.txt").await;
    assert_eq!(unicode["lossy"], serde_json::json!(false), "{unicode}");
    assert_eq!(unicode["content"], UTF8_WITH_REPLACEMENT);
    fixture.server.abort();
}

/// What stays allowed: converting the file to UTF-8, which replaces it with
/// real text, and editing a UTF-8 file that contains U+FFFD.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn converting_to_utf8_and_editing_real_replacement_characters_still_work() {
    let fixture = Fixture::start().await;

    let converted = "Привет, мир!\nplain ascii line\n";
    let blob = fixture.blob("readme.txt").await;
    let (status, body) = fixture
        .save(
            "readme.txt",
            "main",
            converted,
            blob["sha"].as_str().unwrap(),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(fixture.committed("readme.txt"), converted.as_bytes());

    let edited = format!("{UTF8_WITH_REPLACEMENT}and one more line\n");
    let blob = fixture.blob("unicode.txt").await;
    let (status, body) = fixture
        .save(
            "unicode.txt",
            "main",
            &edited,
            blob["sha"].as_str().unwrap(),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(fixture.committed("unicode.txt"), edited.as_bytes());
    fixture.server.abort();
}

/// A suggestion would have to rewrite the file as text, and this one is not
/// UTF-8. That is the file's doing and not the server's, so it is a refusal
/// that says so (card_2215d3d9e134).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_suggestion_on_a_non_utf8_file_is_refused_with_the_reason() {
    let fixture = Fixture::start().await;
    let worktree = tempfile::tempdir().unwrap();
    let work = worktree.path();
    let bare = fixture.bare.to_str().unwrap();
    git(&["clone", bare, "."], work);
    git(&["config", "user.name", "Legacy"], work);
    git(&["config", "user.email", "legacy@example.com"], work);
    git(&["checkout", "-b", "feature", "origin/main"], work);
    let mut longer = CP1251.to_vec();
    longer.extend_from_slice(b"\xe5\xf9\xb8 one line\n");
    std::fs::write(work.join("readme.txt"), &longer).unwrap();
    git(&["commit", "-am", "one more line"], work);
    git(&["push", "origin", "feature"], work);
    let head = git(&["rev-parse", "refs/heads/feature"], &fixture.bare);

    let post = |path: &str, body: serde_json::Value| {
        let request = fixture
            .client
            .post(format!("{}/api/v1/repos/legacy/demo/{path}", fixture.base))
            .bearer_auth(&fixture.token)
            .json(&body);
        async move {
            let response = request.send().await.unwrap();
            (
                response.status().as_u16(),
                response
                    .json::<serde_json::Value>()
                    .await
                    .unwrap_or_default(),
            )
        }
    };
    let (status, opened) = post(
        "pulls",
        serde_json::json!({"title": "legacy", "head": "feature", "base": "main"}),
    )
    .await;
    assert_eq!(status, 201, "{opened}");
    let (status, comment) = post(
        "pulls/1/comments",
        serde_json::json!({
            "path": "readme.txt", "line": 3, "side": "RIGHT",
            "body": "shorter", "suggestion": "one line",
            "commit_id": String::from_utf8_lossy(&head).trim(),
        }),
    )
    .await;
    assert_eq!(status, 201, "{comment}");

    for (path, body) in [
        (
            format!("pulls/1/comments/{}/suggestion/apply", comment["id"]),
            serde_json::json!({}),
        ),
        (
            "pulls/1/suggestions/apply".to_string(),
            serde_json::json!({"comment_ids": [comment["id"]]}),
        ),
    ] {
        let (status, answer) = post(&path, body).await;
        assert_eq!(status, 400, "{path}: {answer}");
        let answer = answer.to_string();
        assert!(
            answer.contains("UTF-8") && answer.contains("readme.txt"),
            "{path}: the refusal must name the file and what is wrong with it: {answer}"
        );
    }
    assert_eq!(
        git(&["rev-parse", "refs/heads/feature"], &fixture.bare),
        head,
        "the branch moved"
    );
    fixture.server.abort();
}
