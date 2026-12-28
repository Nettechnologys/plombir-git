//! card_fd1a35f2adae: `kill -9` between the two places a default branch is
//! written to.
//!
//! `HEAD` of the repository goes first and its row second. The row's write is
//! made to last here, by a trigger that counts for longer than anybody waits, so
//! the server is killed in between and not about there. The next start has to
//! leave both at one branch, and one that exists.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use rg_db::sea_orm::ConnectionTrait as _;
use rg_db::DatabaseConnection;

use crate::running_server::RunningServer;

const PASSWORD: &str = "Zq8$defaultBranch";
const PATIENCE: Duration = Duration::from_secs(60);

/// A server with the account `alice` and her repository `site`.
struct Instance {
    directory: tempfile::TempDir,
    server: Option<RunningServer>,
    /// The test's own, beside the server's.
    db: DatabaseConnection,
    repo_id: i64,
    token: String,
}

impl Instance {
    /// `site` has the branches `main` and `dev` if it is `filled`.
    async fn with_repository(filled: bool) -> Self {
        let directory = tempfile::tempdir().expect("an instance directory");
        let server = Some(start(directory.path()));
        let url = format!(
            "sqlite://{}?mode=rwc",
            directory.path().join("plombir-git.db").display()
        );
        let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
            .await
            .expect("open the database of the server");
        let password = rg_core::auth::password::hash_password(PASSWORD)
            .await
            .expect("hash the password");
        let email = "alice@example.invalid";
        rg_db::ops::user_ops::create_user(&db, "alice", email, &password, "Alice")
            .await
            .expect("create the account");
        // The one it makes signs in at some other provider.
        db.execute_unprepared("UPDATE users SET auth_provider = 'local'")
            .await
            .expect("let her sign in with the password");
        let mut instance = Self {
            directory,
            server,
            db,
            repo_id: 0,
            token: String::new(),
        };
        let signed_in = instance
            .request(
                reqwest::Method::POST,
                "users/login",
                serde_json::json!({"username": "alice", "password": PASSWORD}),
            )
            .await;
        instance.token = signed_in["token"].as_str().expect("a token").to_string();
        let created = instance
            .request(
                reqwest::Method::POST,
                "repos",
                serde_json::json!({"name": "site", "auto_init": filled}),
            )
            .await;
        instance.repo_id = created["id"].as_i64().expect("the id of the repository");
        if filled {
            git(&["branch", "dev", "main"], &instance.bare());
        }
        instance
    }

    fn bare(&self) -> PathBuf {
        self.directory.path().join("repos/alice/site.git")
    }

    fn address(&self) -> String {
        let published = std::fs::read_to_string(self.directory.path().join("listening"))
            .expect("the addresses the server published");
        let http = published
            .lines()
            .find_map(|line| line.strip_prefix("http="));
        http.expect("an HTTP address").trim().to_string()
    }

    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: serde_json::Value,
    ) -> serde_json::Value {
        let response = reqwest::Client::new()
            .request(method, format!("http://{}/api/v1/{path}", self.address()))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .expect("the server answers");
        let status = response.status();
        let text = response.text().await.expect("read the answer");
        assert!(status.is_success(), "{path}: {status} {text}");
        serde_json::from_str(&text).expect("JSON")
    }

    /// Push the first commit of `site`, to a branch `trunk`.
    async fn push_trunk(&self) {
        let work = tempfile::tempdir().expect("a working directory");
        let work = work.path();
        git(&["init", "--initial-branch=trunk", "."], work);
        git(&["config", "user.name", "Alice"], work);
        git(&["config", "user.email", "alice@example.invalid"], work);
        std::fs::write(work.join("README"), "site\n").expect("write a file");
        git(&["add", "."], work);
        git(&["commit", "-m", "first"], work);
        let access = self
            .request(
                reqwest::Method::POST,
                "users/tokens",
                serde_json::json!({"name": "push", "scopes": "repo"}),
            )
            .await;
        let access = access["token"].as_str().expect("an access token");
        let remote = format!("http://alice:{access}@{}/alice/site.git", self.address());
        git(&["push", &remote, "trunk"], work);
    }

    /// The default branch `HEAD` names, and the one the row does.
    async fn default_branches(&self) -> (String, String) {
        let head = std::fs::read_to_string(self.bare().join("HEAD")).expect("read HEAD");
        let head = head.trim_end().strip_prefix("ref: refs/heads/");
        let row = rg_db::ops::repo_ops::find_by_id(&self.db, self.repo_id)
            .await
            .expect("read the row")
            .expect("the repository has a row");
        (
            head.expect("HEAD names a branch").to_string(),
            row.default_branch,
        )
    }

    /// From now on the write of a default branch into the row begins and does not
    /// end.
    async fn hold_the_row_write(&self) {
        let rows = vec!["(1)"; 200].join(", ");
        for statement in [
            "CREATE TABLE long (n INTEGER)".to_string(),
            format!("INSERT INTO long VALUES {rows}"),
            "CREATE TRIGGER held BEFORE UPDATE OF default_branch ON repositories BEGIN \
             SELECT sum(a.n + b.n + c.n + d.n + e.n + f.n + g.n) \
             FROM long a, long b, long c, long d, long e, long f, long g; END"
                .to_string(),
        ] {
            self.db
                .execute_unprepared(&statement)
                .await
                .expect("prepare the slow write");
        }
    }

    /// Kill the server once `HEAD` is at `branch`, and see that the row is not.
    async fn kill_with_head_at(&mut self, branch: &str, in_row: &str) {
        let deadline = Instant::now() + PATIENCE;
        while self.default_branches().await.0 != branch {
            assert!(
                Instant::now() < deadline,
                "HEAD never moved:\n{}",
                self.log()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        drop(self.server.take());
        assert_eq!(
            self.default_branches().await,
            (branch.to_string(), in_row.to_string()),
            "the server was not killed between the two"
        );
        for statement in ["DROP TRIGGER held", "DROP TABLE long"] {
            self.db
                .execute_unprepared(statement)
                .await
                .expect("the lock went with the server");
        }
    }

    /// Start the server again and wait until both name `branch`.
    async fn started_again_has(&mut self, branch: &str) {
        std::fs::remove_file(self.directory.path().join("listening")).expect("the old addresses");
        self.server = Some(start(self.directory.path()));
        let deadline = Instant::now() + PATIENCE;
        loop {
            let found = self.default_branches().await;
            if found == (branch.to_string(), branch.to_string()) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "HEAD and the row name {found:?}, and both should name {branch}:\n{}",
                self.log()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        git(
            &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
            &self.bare(),
        );
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.directory.path().join("server.log")).unwrap_or_default()
    }
}

fn start(directory: &Path) -> RunningServer {
    let database = directory.join("plombir-git.db");
    let mut serve = Command::new(env!("CARGO_BIN_EXE_plombir-git"));
    serve
        .args(["serve", "--repo-root", "repos", "--host-key", "host_key"])
        .args(["--http-addr", "127.0.0.1:0", "--ssh-addr", "127.0.0.1:0"])
        .args(["--listen-address-file", "listening"])
        .arg("--db-url")
        .arg(format!("sqlite://{}?mode=rwc", database.display()))
        .args([
            "--jwt-secret",
            "test-jwt-secret-long-enough-for-startup-validation",
            "--encryption-key",
            "test-at-rest-key-independent-from-the-jwt-secret",
        ])
        .current_dir(directory);
    RunningServer::start(directory, serve)
}

fn git(args: &[&str], directory: &Path) {
    let gateway = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .expect("git gateway must initialize");
    let output = gateway.run(args, Some(directory)).expect("run git");
    assert!(output.success(), "git {args:?}: {}", output.stderr_str());
}

#[tokio::test]
async fn a_change_of_the_settings_killed_halfway_leaves_one_default_branch() {
    let mut instance = Instance::with_repository(true).await;
    instance.hold_the_row_write().await;
    let request = reqwest::Client::new()
        .patch(format!(
            "http://{}/api/v1/repos/alice/site",
            instance.address()
        ))
        .bearer_auth(&instance.token)
        .json(&serde_json::json!({"default_branch": "dev"}));
    let asked = tokio::spawn(request.send());

    instance.kill_with_head_at("dev", "main").await;
    let answer = asked.await.expect("the request is over");
    assert!(answer.is_err(), "nobody was told that it is done");

    // The row never had the new one, and the request was not answered.
    instance.started_again_has("main").await;
}

#[tokio::test]
async fn a_first_push_killed_halfway_leaves_one_default_branch() {
    let mut instance = Instance::with_repository(false).await;
    instance.hold_the_row_write().await;
    // It is answered before the default branch is looked at.
    instance.push_trunk().await;

    // The row names the branch the repository was created with, and nobody made it.
    instance.kill_with_head_at("trunk", "main").await;
    instance.started_again_has("trunk").await;
}

/// card_21181a44979a: killed before it so much as looked at the default branch.
/// `HEAD` and the row agree then, on a branch nobody made.
#[tokio::test]
async fn a_first_push_killed_before_a_default_branch_is_chosen_leaves_one() {
    let mut instance = Instance::with_repository(false).await;
    // The server chooses under this lock.
    let lock = instance
        .bare()
        .with_file_name(".site.git.default-branch.lock");
    let held = std::fs::File::create(&lock).expect("open the lock");
    held.lock().expect("take the lock");
    instance.push_trunk().await;
    drop(instance.server.take());
    drop(held);
    git(
        &["rev-parse", "--verify", "refs/heads/trunk"],
        &instance.bare(),
    );
    assert_eq!(
        instance.default_branches().await,
        ("main".to_string(), "main".to_string())
    );

    instance.started_again_has("trunk").await;
}
