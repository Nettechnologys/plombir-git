//! What the previous run left half done is settled by the very next start.
//!
//! The recovery pass used to leave alone anything younger than an hour, in case
//! another process was still at it. A file-backed SQLite server has no other
//! process, yet a server that died in the middle of an operation and was
//! restarted right away went on answering `500` for the repository, and nothing
//! looked again until the next restart (F72).

use std::net::TcpListener;
use std::path::Path;
use std::process::Command;

use rg_core::deletion_recovery::{self, StagedBytes};
use rg_db::sea_orm::Set;

/// Start the server over `dir` and let it go down again: with its port taken it
/// stops right after everything that comes before the first request.
pub(crate) fn start_once(dir: &Path, database_url: &str) -> String {
    let occupied = TcpListener::bind("127.0.0.1:0").expect("reserve an HTTP port");
    let output = Command::new(env!("CARGO_BIN_EXE_plombir-git"))
        .arg("serve")
        .arg("--repo-root")
        .arg(dir.join("repos"))
        .arg("--http-addr")
        .arg(occupied.local_addr().unwrap().to_string())
        .args(["--ssh-addr", "127.0.0.1:0"])
        .arg("--host-key")
        .arg(dir.join("host_ed25519"))
        .args(["--db-url", database_url])
        .args([
            "--jwt-secret",
            "test-jwt-secret-long-enough-for-startup-validation",
            "--encryption-key",
            "test-at-rest-key-independent-from-the-jwt-secret",
        ])
        .current_dir(dir)
        .output()
        .expect("run plombir-git serve");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        text.contains("failed to bind"),
        "the server did not get as far as its listener:\n{text}"
    );
    text
}

/// A migrated database with `alice/<name>` in it.
pub(crate) async fn instance_with_repository(
    database_url: &str,
    name: &str,
) -> (rg_db::DatabaseConnection, i64) {
    let db = rg_db::connect_with_pool(
        database_url,
        rg_db::TEST_CONNECT_TIMEOUT_SECS,
        rg_db::DEFAULT_IDLE_TIMEOUT_SECS,
        rg_db::DEFAULT_MAX_CONNECTIONS,
    )
    .await
    .expect("open the database");
    rg_db::run_migrations(&db).await.expect("migrate");
    let owner =
        rg_db::ops::user_ops::create_user(&db, "alice", "alice@example.invalid", "", "Alice")
            .await
            .expect("create the owner");
    let now = std::time::SystemTime::now().into();
    let repo = rg_db::ops::repo_ops::create(
        &db,
        rg_db::entities::repository::ActiveModel {
            owner_id: Set(owner.id),
            name: Set(name.to_string()),
            is_private: Set(false),
            default_branch: Set("main".to_string()),
            stars_count: Set(0),
            forks_count: Set(0),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .expect("create the repository row");
    (db, repo.id)
}

#[tokio::test]
async fn a_deletion_cut_a_moment_ago_is_settled_by_the_next_start() {
    let dir = tempfile::tempdir().expect("temporary instance directory");
    let repo_root = dir.path().join("repos");
    let database_url = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("plombir-git.db").display()
    );
    let (db, repo_id) = instance_with_repository(&database_url, "site").await;
    db.close().await.expect("close the database");

    // A deletion that died between its first rename and its row.
    let deletion_id = "0123456789abcdef0123456789abcdef";
    let live = repo_root.join("alice/site.git");
    let staged = live.with_file_name(format!("site.git.deleted-{}-{deletion_id}", repo_id));
    std::fs::create_dir_all(&staged).expect("the directory it moved aside");
    std::fs::write(staged.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    deletion_recovery::open(
        &deletion_recovery::journal_at(&repo_root),
        deletion_id,
        "repository",
        vec![StagedBytes::path(&live, &staged).unwrap()],
    )
    .await
    .expect("the entry it wrote first");

    let log = start_once(dir.path(), &database_url);

    assert!(
        live.join("HEAD").is_file(),
        "the repository is still listed and its directory is still aside, so it answers 500 \
         until some later restart:\n{log}"
    );
}
