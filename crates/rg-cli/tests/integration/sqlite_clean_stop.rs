//! card_9b60cbdd7731: after an ordinary stop the database is one file.
//!
//! The process used to end with its connections open, so the last writes stayed
//! in the `-wal` file beside the database, which could be larger than the
//! database itself. A copy of the `.db` file alone, the obvious thing to back
//! up of a stopped server, was missing them.

use std::path::Path;
use std::process::Command;

use rg_db::sea_orm::{ConnectionTrait as _, Statement};

use crate::running_server::RunningServer;

fn assert_one_file(database: &Path, after: &str) {
    let wal = database.with_extension("db-wal");
    let left = std::fs::metadata(&wal).map_or(0, |file| file.len());
    assert_eq!(
        left, 0,
        "after {after}, {left} bytes of the database are still in its -wal file"
    );
}

/// What a copy of the one file holds.
async fn count_in_a_copy(database: &Path, table: &str) -> i64 {
    let copy = database.with_file_name("copy.db");
    std::fs::copy(database, &copy).expect("copy the one file");
    let db = rg_db::connect_with_pool(
        &format!("sqlite://{}?mode=rwc", copy.display()),
        rg_db::TEST_CONNECT_TIMEOUT_SECS,
        rg_db::DEFAULT_IDLE_TIMEOUT_SECS,
        1,
    )
    .await
    .expect("open the copy");
    let count = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            format!("SELECT COUNT(*) FROM {table}"),
        ))
        .await
        .expect("the copy has the schema")
        .expect("a count")
        .try_get_by_index(0)
        .expect("decode the count");
    db.close().await.expect("close the copy");
    count
}

fn url(database: &Path) -> String {
    format!("sqlite://{}?mode=rwc", database.display())
}

#[tokio::test]
async fn a_stopped_server_leaves_everything_in_one_file() {
    let dir = tempfile::tempdir().expect("an instance directory");
    let database = dir.path().join("plombir-git.db");
    let mut serve = Command::new(env!("CARGO_BIN_EXE_plombir-git"));
    serve
        .args(["serve", "--repo-root", "repos", "--host-key", "host_key"])
        .args(["--http-addr", "127.0.0.1:0", "--ssh-addr", "127.0.0.1:0"])
        .args(["--listen-address-file", "listening"])
        .args(["--db-url", &url(&database)])
        .args([
            "--jwt-secret",
            "test-jwt-secret-long-enough-for-startup-validation",
            "--encryption-key",
            "test-at-rest-key-independent-from-the-jwt-secret",
        ])
        .current_dir(dir.path());
    RunningServer::start(dir.path(), serve).stop();

    assert_one_file(&database, "the server stopped");
    // The last thing the start writes: the key the instance signs with.
    assert_eq!(count_in_a_copy(&database, "instance_signing_keys").await, 1);
}

#[tokio::test]
async fn an_offline_command_leaves_everything_in_one_file() {
    let dir = tempfile::tempdir().expect("an instance directory");
    let database = dir.path().join("plombir-git.db");
    for command in [
        &["migrate"][..],
        &["rebuild-fts"],
        &[
            "rotate-encryption-key",
            "--old",
            "the-key-before-the-rotation",
            "--new",
            "the-key-after-the-rotation",
            "--yes",
        ],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_plombir-git"))
            .args(command)
            .args(["--db-url", &url(&database)])
            .current_dir(dir.path())
            .output()
            .expect("run the command");
        assert!(
            output.status.success(),
            "{command:?}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_one_file(&database, command[0]);
    }
    assert_eq!(count_in_a_copy(&database, "encryption_key_check").await, 1);
}
