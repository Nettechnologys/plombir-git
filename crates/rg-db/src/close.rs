//! Closing a database before the process ends.
//!
//! A process that merely exits leaves its connections to the operating system.
//! For SQLite that means the last writes stay in the `-wal` file: nothing is
//! lost, but the `.db` file alone is not the database, and it is what gets
//! copied when somebody backs up a stopped server.

use std::time::Duration;

use sea_orm::{ConnectionTrait as _, DatabaseBackend, DatabaseConnection, Statement};

/// How long moving the WAL into the database, and then closing it, may each
/// take. A supervisor kills a process that takes too long to stop, and nothing
/// is lost when this does not finish.
const STEP_TIMEOUT: Duration = Duration::from_secs(5);

/// Close the pools of one database: `db`, and `writer` if writes have a pool of
/// their own. On SQLite everything is in the database file afterwards.
///
/// Every clone of these connections is closed with them, so this comes after
/// the work that uses them. A statement still running is waited for.
pub async fn close(db: &DatabaseConnection, writer: Option<&DatabaseConnection>) {
    let writer = writer.unwrap_or(db);
    if writer.get_database_backend() == DatabaseBackend::Sqlite {
        empty_the_wal(writer).await;
    }
    // At the same time: one that is stuck must not keep the other open.
    let closing = async { tokio::join!(close_pool(db), close_pool(writer)) };
    if tokio::time::timeout(STEP_TIMEOUT, closing).await.is_err() {
        tracing::warn!(
            timeout_secs = STEP_TIMEOUT.as_secs(),
            "the database is still in use at the end of the process; leaving it open"
        );
    }
}

async fn close_pool(db: &DatabaseConnection) {
    if let Err(error) = db.close_by_ref().await {
        tracing::warn!(%error, "closing the database reported an error");
    }
}

/// Move the WAL into the database file and cut it to nothing.
///
/// SQLite does it by itself when the last connection closes. This is for the
/// stop that cannot wait for that: one stuck reader is enough to keep a
/// connection open.
async fn empty_the_wal(db: &DatabaseConnection) {
    let checkpoint = db.query_one(Statement::from_string(
        DatabaseBackend::Sqlite,
        "PRAGMA wal_checkpoint(TRUNCATE)",
    ));
    let busy = match tokio::time::timeout(STEP_TIMEOUT, checkpoint).await {
        Ok(Ok(Some(row))) => row.try_get_by_index::<i32>(0).map(|busy| busy != 0),
        Ok(Ok(None)) => Ok(false),
        Ok(Err(error)) => Err(error),
        Err(_) => Ok(true),
    };
    match busy {
        Ok(false) => {}
        Ok(true) => tracing::info!(
            "the database is in use, so its -wal file could not be emptied yet; it belongs to the \
             database as long as it is there"
        ),
        Err(error) => tracing::warn!(%error, "could not empty the -wal file of the database"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn open_database(url: &str) -> DatabaseConnection {
        crate::connect_with_pool(
            url,
            crate::TEST_CONNECT_TIMEOUT_SECS,
            crate::DEFAULT_IDLE_TIMEOUT_SECS,
            2,
        )
        .await
        .expect("open the database")
    }

    /// A reader that never finishes, e.g. an export to a client that is gone,
    /// must neither hold up the stop nor keep the writes out of the file.
    #[tokio::test]
    async fn a_connection_still_in_use_does_not_keep_the_writes_out_of_the_file() {
        use sea_orm::TransactionTrait as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stop.db");
        let url = format!("sqlite://{}?mode=rwc", path.display());
        let db = open_database(&url).await;
        let writer = crate::open_write_pool(
            &url,
            crate::TEST_CONNECT_TIMEOUT_SECS,
            crate::DEFAULT_IDLE_TIMEOUT_SECS,
            &db,
        )
        .await
        .unwrap();
        writer
            .execute_unprepared("CREATE TABLE t (n INTEGER); INSERT INTO t VALUES (1)")
            .await
            .unwrap();
        // Out of the pool, and in no snapshot of its own.
        let stuck = db.begin().await.unwrap();

        close(&db, Some(&writer)).await;

        let wal = std::fs::metadata(dir.path().join("stop.db-wal")).map_or(0, |file| file.len());
        assert_eq!(wal, 0, "the writes are still beside the database");
        assert!(
            writer.execute_unprepared("SELECT 1").await.is_err(),
            "the pool still hands out connections"
        );
        drop(stuck);
    }

    #[tokio::test]
    async fn a_large_write_does_not_leave_a_large_wal_behind() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_database(&format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("limit.db").display()
        ))
        .await;
        let limit: i64 = db
            .query_one(Statement::from_string(
                DatabaseBackend::Sqlite,
                "PRAGMA journal_size_limit",
            ))
            .await
            .unwrap()
            .expect("a value")
            .try_get_by_index(0)
            .unwrap();
        assert_eq!(limit.to_string(), crate::WAL_SIZE_LIMIT_BYTES);
    }
}
