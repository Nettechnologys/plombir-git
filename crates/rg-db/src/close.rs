//! Closing a database before the process ends.
//!
//! A process that merely exits leaves its connections to the operating system.
//! For SQLite that means the last writes stay in the `-wal` file: nothing is
//! lost, but the `.db` file alone is not the database, and it is what gets
//! copied when somebody backs up a stopped server.

use std::time::Duration;

use sea_orm::{sqlx, DatabaseBackend, DatabaseConnection};
use tokio::time::Instant;

/// How long all of it may take: moving the WAL into the database and closing
/// the pools. A supervisor kills a process that takes too long to stop, and
/// nothing is lost when this does not finish. What keeps the first step waiting
/// is a connection in use, and the second one waits for the same connection, so
/// they share the time instead of having it twice.
const TIME_LIMIT: Duration = Duration::from_secs(5);

/// What the first step leaves of [`TIME_LIMIT`] to the second. A pool that nobody
/// uses closes in far less, but not in no time at all.
const TIME_TO_CLOSE: Duration = Duration::from_secs(1);

/// Close the pools of one database: `db`, and `writer` if writes have a pool of
/// their own. On SQLite everything is in the database file afterwards.
///
/// Every clone of these connections is closed with them, so this comes after
/// the work that uses them. A statement still running is waited for.
pub async fn close(db: &DatabaseConnection, writer: Option<&DatabaseConnection>) {
    let writer = writer.unwrap_or(db);
    let deadline = Instant::now() + TIME_LIMIT;
    if writer.get_database_backend() == DatabaseBackend::Sqlite {
        empty_the_wal(writer, deadline - TIME_TO_CLOSE).await;
    }
    // At the same time: one that is stuck must not keep the other open.
    let closing = async { tokio::join!(close_pool(db), close_pool(writer)) };
    if tokio::time::timeout_at(deadline, closing).await.is_err() {
        tracing::warn!(
            timeout_secs = TIME_LIMIT.as_secs(),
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
async fn empty_the_wal(db: &DatabaseConnection, deadline: Instant) {
    let checkpoint = async {
        let mut connection = db.get_sqlite_connection_pool().acquire().await?;
        // SQLite waits for the readers on its own thread, where nothing stops it at
        // the deadline: the connection would still be in use when it is to be closed.
        let patience = deadline.saturating_duration_since(Instant::now());
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "PRAGMA busy_timeout = {}",
            patience.as_millis()
        )))
        .execute(&mut *connection)
        .await?;
        sqlx::query_scalar::<_, i64>("PRAGMA wal_checkpoint(TRUNCATE)")
            .fetch_one(&mut *connection)
            .await
    };
    let busy = match tokio::time::timeout_at(deadline, checkpoint).await {
        Ok(checkpoint) => checkpoint.map(|busy| busy != 0),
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
    use sea_orm::{ConnectionTrait as _, Statement};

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

    /// A read still under way keeps the WAL from being emptied and its
    /// connection from being closed. The stop waits for it once, not twice.
    #[tokio::test]
    async fn a_read_under_way_holds_up_the_stop_only_once() {
        use sea_orm::TransactionTrait as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stop.db");
        let db = open_database(&format!("sqlite://{}?mode=rwc", path.display())).await;
        db.execute_unprepared("CREATE TABLE t (n INTEGER)")
            .await
            .unwrap();
        let reading = db.begin().await.unwrap();
        reading
            .query_one_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                "SELECT COUNT(*) FROM t",
            ))
            .await
            .unwrap();
        db.execute_unprepared("INSERT INTO t VALUES (1)")
            .await
            .unwrap();

        let started = Instant::now();
        close(&db, None).await;

        let took = started.elapsed();
        assert!(
            took < TIME_LIMIT + Duration::from_secs(3),
            "closing took {took:?}"
        );
        assert!(
            db.execute_unprepared("SELECT 1").await.is_err(),
            "the pool still hands out connections"
        );
        drop(reading);
    }

    /// Whichever of the two pools is in use and takes all the time there is for the
    /// WAL, the other one is closed: its connections too, not only its door.
    #[tokio::test]
    async fn a_pool_in_use_does_not_keep_the_other_one_open() {
        use sea_orm::TransactionTrait as _;
        let stop = |writing: bool| async move {
            let dir = tempfile::tempdir().unwrap();
            let url = format!("sqlite://{}?mode=rwc", dir.path().join("stop.db").display());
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
                .execute_unprepared("CREATE TABLE t (n INTEGER)")
                .await
                .unwrap();
            let (in_use, free) = if writing {
                (&writer, &db)
            } else {
                (&db, &writer)
            };
            let working = in_use.begin().await.unwrap();
            working
                .query_one_raw(Statement::from_string(
                    DatabaseBackend::Sqlite,
                    "SELECT COUNT(*) FROM t",
                ))
                .await
                .unwrap();
            if !writing {
                writer
                    .execute_unprepared("INSERT INTO t VALUES (1)")
                    .await
                    .unwrap();
            }
            assert_ne!(free.get_sqlite_connection_pool().size(), 0);

            let started = Instant::now();
            close(&db, Some(&writer)).await;

            let took = started.elapsed();
            assert!(
                took >= TIME_LIMIT - TIME_TO_CLOSE,
                "nothing was in the way, writing: {writing}, {took:?}"
            );
            assert!(
                took < TIME_LIMIT + Duration::from_secs(1),
                "closing took {took:?}, writing: {writing}"
            );
            assert_eq!(
                free.get_sqlite_connection_pool().size(),
                0,
                "connections of the free pool are still open, writing: {writing}"
            );
            drop(working);
        };
        tokio::join!(stop(true), stop(false));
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
            .query_one_raw(Statement::from_string(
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
