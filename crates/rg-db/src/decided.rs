//! Reading a row whose last writer may not be finished with it.

use anyhow::{Context, Result};
use sea_orm::{
    ConnectionTrait as _, DatabaseBackend, DatabaseConnection, DatabaseTransaction, EntityTrait,
    IsolationLevel, PrimaryKeyTrait, QuerySelect as _, TransactionTrait as _,
};

/// The row `id` as every transaction that has changed it so far has left it,
/// deleted or not.
///
/// A client that is gone, or that lost its connection, says nothing about the
/// `COMMIT` it sent: the database can still be carrying it out. An ordinary
/// `SELECT` does not wait for that. It answers with the row as it was, on
/// PostgreSQL and on MySQL alike, and whoever moves files by that answer can be
/// contradicted a moment later. This read waits, by asking for the row the way
/// a writer would.
///
/// An error, a wait that ran out included, says nothing about the row, and the
/// caller has to leave everything as it is. PostgreSQL would wait for ever, so
/// it is told not to; MySQL gives up after `innodb_lock_wait_timeout`, 50
/// seconds unless configured, and SQLite is asked again for as long as a request
/// may take ([`crate::contention::REQUEST_WRITE_BUDGET`]).
///
/// The answer holds for as long as nobody else may write the row. Keeping other
/// writers out is the caller's business.
pub async fn read_decided<E>(db: &DatabaseConnection, id: i64) -> Result<Option<E::Model>>
where
    E: EntityTrait,
    E::PrimaryKey: PrimaryKeyTrait<ValueType = i64>,
{
    let transaction = begin_deciding(db).await?;
    let row = E::find_by_id(id)
        .lock_exclusive()
        .one(&transaction)
        .await
        .context("db: read a row once every change to it is decided")?;
    transaction
        .rollback()
        .await
        .context("db: finish reading a decided row")?;
    Ok(row)
}

/// A transaction that reads what is committed by the time of each statement, and
/// does not wait for ever.
///
/// On SQLite the wait of its first statement is not to be relied on. A table
/// with a full-text index has triggers that write to it, and a connection that
/// is new, or meets a changed schema, opens that index while it prepares the
/// statement. That reads, inside the transaction, and SQLite lets nobody who
/// has read wait for the writer: it refuses at once, whatever `busy_timeout`
/// says. So a refused transaction is begun again; by then the index is open.
async fn begin_deciding(db: &DatabaseConnection) -> Result<DatabaseTransaction> {
    match db.get_database_backend() {
        DatabaseBackend::Sqlite => {
            crate::contention::retry_transaction("wait for the writer before a read", || {
                begin_deciding_once(db)
            })
            .await
        }
        DatabaseBackend::Postgres | DatabaseBackend::MySql => begin_deciding_once(db).await,
    }
}

async fn begin_deciding_once(db: &DatabaseConnection) -> Result<DatabaseTransaction> {
    let backend = db.get_database_backend();
    // A stricter level would answer from a snapshot, or refuse, where this has
    // to see what was just committed. SQLite has no levels to choose from.
    let isolation = match backend {
        DatabaseBackend::Sqlite => None,
        DatabaseBackend::Postgres | DatabaseBackend::MySql => Some(IsolationLevel::ReadCommitted),
    };
    let transaction = db
        .begin_with_config(isolation, None)
        .await
        .context("db: begin reading a row that may be in the middle of a change")?;
    match backend {
        DatabaseBackend::Postgres => {
            transaction
                .execute_unprepared("SET LOCAL lock_timeout = '10s'")
                .await
                .context("db: limit the wait for a row lock")?;
        }
        // There are no row locks to ask for, and one writer at a time. A write
        // that changes nothing waits for the one before it, and as the first
        // statement it leaves no older snapshot to read from.
        DatabaseBackend::Sqlite => {
            transaction
                .execute_unprepared("UPDATE repositories SET updated_at = updated_at WHERE 1 = 0")
                .await
                .context("db: wait for the writer before this read")?;
        }
        DatabaseBackend::MySql => {}
    }
    Ok(transaction)
}
