//! What another server does while the `COMMIT` of a dead one is still under way,
//! on SQLite. The bodies, and the two servers that share them, are described in
//! [`crate::common::commit_in_flight`].

use crate::common::{commit_in_flight, migrated_sqlite};

/// One session for the dead server, the others for the one at work.
const CONNECTIONS: u32 = 4;

async fn database() -> (rg_db::DatabaseConnection, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let db = migrated_sqlite(&dir.path().join("in-flight.db"), CONNECTIONS).await;
    (db, dir)
}

#[tokio::test]
async fn a_rename_whose_commit_is_under_way_is_not_undone() {
    let (db, _dir) = database().await;
    commit_in_flight::a_rename_is_not_undone(&db).await;
}

#[tokio::test]
async fn a_deletion_whose_commit_is_under_way_is_not_undone() {
    let (db, _dir) = database().await;
    commit_in_flight::a_deletion_is_not_undone(&db).await;
}

#[tokio::test]
async fn an_account_deletion_goes_on_once_the_commit_is_decided() {
    let (db, _dir) = database().await;
    commit_in_flight::a_retirement_goes_on_from_the_outcome(&db).await;
}

#[tokio::test]
async fn package_rows_are_corrected_once_the_commit_is_decided() {
    let (db, _dir) = database().await;
    commit_in_flight::package_rows_wait_for_the_address(&db).await;
}

#[tokio::test]
async fn images_are_moved_once_the_commit_is_decided() {
    let (db, _dir) = database().await;
    commit_in_flight::images_wait_for_the_address(&db).await;
}

#[tokio::test]
async fn a_publication_whose_commit_is_under_way_is_not_taken_back() {
    let (db, _dir) = database().await;
    commit_in_flight::a_publication_is_not_taken_back(&db).await;
}
