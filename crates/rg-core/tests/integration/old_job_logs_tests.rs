//! card_d2d1294d9d26: the logs of jobs that finished long ago are deleted where
//! somebody has said for how long they are kept. What that means is in
//! [`crate::common::old_job_logs`]; the settings and the pass over them are tested in
//! `rg-http`.

use crate::common::{migrated_sqlite, old_job_logs};

#[tokio::test]
async fn sqlite_deletes_old_job_logs() {
    let dir = tempfile::tempdir().unwrap();
    let db = migrated_sqlite(&dir.path().join("logs.db"), 4).await;
    old_job_logs::old_job_logs_are_deleted(&db).await;
}
