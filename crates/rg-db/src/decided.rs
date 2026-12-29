//! Whether a transaction was committed, asked by those who wrote it and by those
//! who find what it was about to name.
//!
//! Bytes and the row that names them are in two stores, so one is always there
//! before the other, and whoever removes bytes has to know that no row names
//! them. The writer is told by the kind of its error: [`commit_transaction`]
//! marks the one that leaves the outcome open. Everybody else asks the database
//! and waits for its answer, [`read_decided`] for a row they know and
//! [`find_decided`] for one that may be on its way.

use anyhow::{Context, Result};
use sea_orm::{
    Condition, ConnectionTrait as _, DatabaseBackend, DatabaseConnection, DatabaseTransaction,
    EntityTrait, IsolationLevel, PrimaryKeyTrait, QueryFilter as _, QuerySelect as _,
    TransactionTrait as _,
};

/// The `COMMIT` of a transaction was sent and answered with an error, so what it
/// wrote may be there: the server can have committed and lost the connection
/// before it said so. Found on an error with `is::<CommitOutcomeUnknown>()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitOutcomeUnknown;

impl std::fmt::Display for CommitOutcomeUnknown {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("it is not known whether the transaction was committed")
    }
}

/// Commit `transaction`, whose rows somebody else's bytes depend on.
///
/// Its error is a [`CommitOutcomeUnknown`]. An error of any statement before it
/// is not, and says that nothing was written. A single statement outside a
/// transaction commits itself, and its error does not say which of the two it
/// is; that is why such a write needs a transaction of its own.
pub async fn commit_transaction(
    transaction: DatabaseTransaction,
    what: &'static str,
) -> Result<()> {
    transaction
        .commit()
        .await
        .context(what)
        .context(CommitOutcomeUnknown)
}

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

/// A row that meets `condition`, once every transaction that may be adding one
/// is decided.
///
/// The question of whoever finds bytes with a journal entry and no row: is there
/// none, or not yet? A row that is seen answers it. One that is still being
/// inserted is locked and can be waited for on MySQL, but PostgreSQL shows it to
/// nobody, not even as a lock, so there the table is asked for instead, in the
/// mode that lets readers pass and waits for every writer. Meant for recovery,
/// not for the way of a request: until the wait is over, new writers of the
/// table wait behind it.
///
/// An error says nothing about the row, as in [`read_decided`].
pub async fn find_decided<E>(
    db: &DatabaseConnection,
    condition: Condition,
) -> Result<Option<E::Model>>
where
    E: EntityTrait,
{
    let seen = E::find()
        .filter(condition.clone())
        .one(db)
        .await
        .context("db: look for a row")?;
    if seen.is_some() {
        return Ok(seen);
    }
    let transaction = begin_deciding(db).await?;
    if transaction.get_database_backend() == DatabaseBackend::Postgres {
        transaction
            .execute_unprepared(&format!(
                "LOCK TABLE \"{}\" IN SHARE MODE",
                E::default().table_name()
            ))
            .await
            .context("db: wait for the writers of a table")?;
    }
    let row = E::find()
        .filter(condition)
        .lock_exclusive()
        .one(&transaction)
        .await
        .context("db: look for a row once every writer is decided")?;
    transaction
        .rollback()
        .await
        .context("db: finish looking for a decided row")?;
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
        _ => unreachable!("no other database is supported"),
    }
}

async fn begin_deciding_once(db: &DatabaseConnection) -> Result<DatabaseTransaction> {
    let backend = db.get_database_backend();
    // A stricter level would answer from a snapshot, or refuse, where this has
    // to see what was just committed. SQLite has no levels to choose from.
    let isolation = match backend {
        DatabaseBackend::Sqlite => None,
        DatabaseBackend::Postgres | DatabaseBackend::MySql => Some(IsolationLevel::ReadCommitted),
        _ => unreachable!("no other database is supported"),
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
                .context("db: limit the wait for a lock")?;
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
        _ => unreachable!("no other database is supported"),
    }
    Ok(transaction)
}
