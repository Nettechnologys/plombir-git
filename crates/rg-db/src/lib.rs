//! Plombir Git database layer — SeaORM + SQLite.
//!
//! # Usage
//!
//! ```rust,no_run
//! #[tokio::main]
//! async fn main() -> anyhow::Result<()> {
//!     let db = rg_db::connect("sqlite:///tmp/plombir-git/plombir-git.db?mode=rwc").await?;
//!     rg_db::run_migrations(&db).await?;
//!     Ok(())
//! }
//! ```

mod close;
pub mod contention;
mod decided;
pub mod entities;
#[cfg(test)]
mod entity_schema_guard;
pub mod exact;
pub mod far_date;
#[cfg(test)]
mod fts_rebuild_tests;
pub mod instance_schema;
pub mod namespace_locks;
pub mod notification;
pub mod ops;
#[cfg(test)]
mod query_plan_tests;
pub mod server_presence;
pub mod sqlite_process_guard;
/// Contention helpers for tests, here and in `rg-db-migration`'s, which reach
/// them through the `test-support` feature of their dev-dependency on this
/// crate. A binary never enables it.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod token_digest;
pub mod user_grants;

pub use close::close;
pub use decided::{commit_transaction, find_decided, read_decided, CommitOutcomeUnknown};
pub use token_digest::token_digest;

// The schema history lives in `rg-db-migration`, below this crate, so an edit
// here does not recompile 145 migrations. Re-exported under the paths callers
// have always used.
use rg_db_migration::serialized_user_grants;
pub use rg_db_migration::{
    concurrency_key, email_address, migration_lock, migration_names, migrations, package_name_key,
    package_version_key, prepare_sql, run_migrations,
};

use std::any::Any;
use std::collections::HashMap;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock, Weak};
use std::time::Duration;

use anyhow::{Context, Result};
use sea_orm::sqlx::sqlite::{
    SqliteConnectOptions, SqliteConnection, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous,
};
use sea_orm::{DatabaseConnectionType, SqlxSqliteConnector};

pub use sea_orm;
pub use sea_orm::DatabaseConnection;

/// Which database backend a `database_url` selects, inferred from its scheme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbBackend {
    /// SQLite (embedded, zero-dependency, default).
    Sqlite,
    /// PostgreSQL.
    Postgres,
    /// MySQL / MariaDB.
    MySql,
}

/// Redact a password embedded in a database URL before logging or returning
/// the URL in an error. Usernames, hosts, ports, database names and the other
/// query options remain visible for diagnostics.
pub fn redact_database_url(db_url: &str) -> String {
    let shown = redact_url_password(db_url);
    // PostgreSQL takes the password as an option as well.
    let Some((address, options)) = shown.split_once('?') else {
        return shown;
    };
    let options: Vec<&str> = options
        .split('&')
        .map(|option| match option.split_once('=') {
            Some(("password", _)) => "password=***",
            _ => option,
        })
        .collect();
    format!("{address}?{}", options.join("&"))
}

fn redact_url_password(db_url: &str) -> String {
    let Some(scheme_end) = db_url.find("://") else {
        return "<invalid database URL>".to_string();
    };
    let authority_start = scheme_end + 3;
    let authority_end = db_url[authority_start..]
        .find(['/', '?', '#'])
        .map(|offset| authority_start + offset)
        .unwrap_or(db_url.len());
    let authority = &db_url[authority_start..authority_end];
    let Some(at) = authority.rfind('@') else {
        return db_url.to_string();
    };
    let user_info = &authority[..at];
    let Some(password_separator) = user_info.find(':') else {
        return db_url.to_string();
    };

    format!(
        "{}{}:***@{}",
        &db_url[..authority_start],
        &user_info[..password_separator],
        &db_url[authority_start + at + 1..]
    )
}

/// The on-disk file a SQLite `database_url` names, or `None` when the URL is
/// not file-backed SQLite (another backend, `:memory:`, `?mode=memory`).
///
/// The one parser for that question. It used to be spelled four times — the
/// process lease, the CLI's connect diagnostics, and both halves of
/// backup/restore each had their own — and the copies disagreed about
/// `sqlite3:`, about bare `sqlite:` and about which spellings mean memory, so
/// a URL could be file-backed to one caller and not to the next.
///
/// The path is the one the connection opens, so `%20` in the URL is a space in
/// it (card_889f99d29038). A relative path stays relative: callers that need a
/// filesystem answer resolve it themselves, and the one that reports it to an
/// operator wants to show both forms anyway.
pub fn sqlite_database_file(db_url: &str) -> Option<PathBuf> {
    let rest = db_url
        .strip_prefix("sqlite://")
        .or_else(|| db_url.strip_prefix("sqlite3://"))
        .or_else(|| db_url.strip_prefix("sqlite:"))
        .or_else(|| db_url.strip_prefix("sqlite3:"))?;
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    // A name that is not UTF-8 is refused by the connection; it is given back
    // as it was written, for the message about it.
    let path = urlencoding::decode(path).unwrap_or(path.into());
    let is_memory = matches!(path.as_ref(), "" | ":memory:" | "/:memory:")
        || query.split('&').any(|pair| pair == "mode=memory");
    if is_memory {
        return None;
    }
    Some(PathBuf::from(path.as_ref()))
}

/// The `database_url` of the SQLite file at `path`, created when it is missing:
/// the reverse of [`sqlite_database_file`].
pub fn sqlite_database_url(path: &str) -> String {
    let path = path.replace('%', "%25").replace('?', "%3F");
    format!("sqlite://{path}?mode=rwc")
}

/// Infer the backend from a `database_url` scheme.
///
/// Accepted schemes: `sqlite://` (`sqlite3://`), `postgres://` / `postgresql://`,
/// `mysql://`. Anything else fails loudly so misconfiguration is caught early.
pub fn detect_backend(db_url: &str) -> Result<DbBackend> {
    if db_url.starts_with("sqlite:") || db_url.starts_with("sqlite3:") {
        Ok(DbBackend::Sqlite)
    } else if db_url.starts_with("postgres:") || db_url.starts_with("postgresql:") {
        Ok(DbBackend::Postgres)
    } else if db_url.starts_with("mysql:") {
        Ok(DbBackend::MySql)
    } else {
        anyhow::bail!(
            "unsupported database_url scheme in '{}': expected sqlite://, postgres://, or mysql://",
            redact_database_url(db_url)
        )
    }
}

/// True when this database error is the backend's UNIQUE-constraint violation.
///
/// Answered from the backend's own error code — SQLite 1555/2067, PostgreSQL
/// 23505, MySQL 1062 — via [`sea_orm::DbErr::sql_err`], not by looking for the
/// word "unique" in the message: the wording differs per backend and per
/// version, and a substring match also claims an error that merely *mentions* a
/// uniquely-named index.
///
/// Narrow on purpose. A caller uses this to turn one specific loss — someone
/// else inserted the row I was about to insert — into a normal outcome, so
/// every other failure (foreign key, check constraint, disk, outage) must stay
/// an error rather than become a fabricated success.
pub fn is_unique_violation(error: &sea_orm::DbErr) -> bool {
    matches!(
        error.sql_err(),
        Some(sea_orm::SqlErr::UniqueConstraintViolation(_))
    )
}

/// [`is_unique_violation`] for a `DbErr` a higher layer wrapped in `anyhow`
/// context.
///
/// `rg_db::ops::user_ops` returns `anyhow::Result` and attaches a `db: ...`
/// context to every call, so its callers never see the `DbErr` directly. The
/// whole chain is walked rather than just the source: context can be added more
/// than once on the way up.
pub fn is_unique_violation_anyhow(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<sea_orm::DbErr>()
            .is_some_and(is_unique_violation)
    })
}

/// Whether the database failed, and not something about the thing at hand.
pub fn is_database_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<sea_orm::DbErr>())
}

/// True when PostgreSQL refused a value for being past one of its own limits
/// (`program_limit_exceeded`): the text of a row that does not fit a `tsvector`,
/// for one. The same value is refused again however often it is written.
///
/// The code does not say which limit, and the message is in the language of the
/// server. A key too long for a B-tree index has the same code: whoever asks has
/// to know that the table has no index on such a column.
pub fn is_program_limit_exceeded(error: &anyhow::Error) -> bool {
    use sea_orm::sqlx::postgres::PgDatabaseError;
    use sea_orm::{DbErr, RuntimeErr, SqlxError};

    error.chain().any(|cause| {
        let Some(
            DbErr::Exec(RuntimeErr::SqlxError(error)) | DbErr::Query(RuntimeErr::SqlxError(error)),
        ) = cause.downcast_ref::<DbErr>()
        else {
            return false;
        };
        let SqlxError::Database(error) = error.as_ref() else {
            return false;
        };
        error
            .try_downcast_ref::<PgDatabaseError>()
            .is_some_and(|error| error.code() == "54000")
    })
}

/// What the backend's own error says about the other writers it met.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Contention {
    /// The transaction is over, and the same one may go through now.
    Refused,
    /// It waited for a lock for as long as the backend lets it.
    WaitedInVain,
}

/// Asked of the driver whose error it is, because the codes are not of one
/// kind: PostgreSQL and SQLite answer `code()` with their own, MySQL with an
/// SQLSTATE, which is `HY000` for most of what it says. Its number is elsewhere.
fn contention_in(error: &sea_orm::DbErr) -> Option<Contention> {
    use sea_orm::sqlx::{mysql::MySqlDatabaseError, postgres::PgDatabaseError};
    use sea_orm::{RuntimeErr, SqlxError};

    let (sea_orm::DbErr::Conn(runtime)
    | sea_orm::DbErr::Exec(runtime)
    | sea_orm::DbErr::Query(runtime)) = error
    else {
        return None;
    };
    let RuntimeErr::SqlxError(error) = runtime else {
        return None;
    };
    let SqlxError::Database(database_error) = error.as_ref() else {
        return None;
    };

    if let Some(error) = database_error.try_downcast_ref::<MySqlDatabaseError>() {
        return match error.number() {
            // A deadlock, and on MariaDB a row changed since it was read.
            1213 | 1020 => Some(Contention::Refused),
            // `innodb_lock_wait_timeout`.
            1205 => Some(Contention::WaitedInVain),
            _ => None,
        };
    }
    if let Some(error) = database_error.try_downcast_ref::<PgDatabaseError>() {
        return match error.code() {
            // A serialization failure and a deadlock.
            "40001" | "40P01" => Some(Contention::Refused),
            // `lock_timeout`.
            "55P03" => Some(Contention::WaitedInVain),
            _ => None,
        };
    }
    match database_error.code().as_deref() {
        // SQLite: BUSY, LOCKED and their WAL/shared-cache/timeout variants.
        Some("5" | "6" | "261" | "262" | "517" | "518" | "773") => Some(Contention::Refused),
        _ => None,
    }
}

/// True when the backend reports that an entire transaction may be retried.
///
/// These are concurrency outcomes, not connection failures: SQLite could not
/// promote/hold a WAL write lock, PostgreSQL aborted on serialization/deadlock,
/// or MySQL chose a deadlock victim. Callers must restart the *whole*
/// transaction from a fresh read; retrying only the failed statement can reuse
/// stale decisions.
///
/// Not a wait for a lock that ran out ([`is_contention`] knows it): that was the
/// whole time a caller has, 50 seconds on MySQL, and another try would wait as
/// long again.
pub fn is_retryable_transaction_error(error: &sea_orm::DbErr) -> bool {
    contention_in(error) == Some(Contention::Refused)
}

/// [`is_retryable_transaction_error`] for a `DbErr` wrapped in `anyhow` context.
pub fn is_retryable_transaction_error_anyhow(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<sea_orm::DbErr>()
            .is_some_and(is_retryable_transaction_error)
    })
}

/// True when other writers are all that was in the way: the request may be made
/// again later, whether or not the server should try it again by itself.
pub fn is_contention(error: &sea_orm::DbErr) -> bool {
    contention_in(error).is_some()
}

// ── Identity of a live database instance ────────────────────────────────

/// Identity of one live database instance, as returned by [`instance_id`].
///
/// Opaque and only ever compared for equality — the numbering is an internal
/// allocation order, not something to persist or expose.
pub type InstanceId = u64;

/// The identity of the database instance `db` talks to.
///
/// Callers that keep process-wide state keyed by database row ids need this:
/// a row id is only unique *within* one database, so a cache keyed by id alone
/// silently merges two databases that both start their autoincrement at 1.
/// That is not hypothetical — the test suite compiles into one binary per
/// crate and every test opens its own database, so `(repo_id = 1, user_id = 2)`
/// means something different in each of them.
///
/// Guarantees:
/// - Every handle onto the same pool — including clones of the
///   `DatabaseConnection` — reports the same id.
/// - Two separate pools never share an id, *even when their URLs are
///   identical*. `sqlite::memory:` is the case that matters: each connect
///   creates a private database behind the same URL, so the URL cannot be the
///   identity.
/// - `None` for a handle with no pool to identify (mock, proxy, disconnected).
///   Such a handle answers no queries, so callers should treat it as
///   "not cacheable" rather than lumping it in with a real database.
///
/// Cheap enough for a per-request call: a read-locked hash lookup on the
/// established path.
pub fn instance_id(db: &DatabaseConnection) -> Option<InstanceId> {
    let handle = connect_options_handle(db)?;
    // The address of the pool's connect-options allocation. Stable for the
    // pool's whole life, and unique among live pools — see `InstanceEntry` for
    // why a *dead* pool can never lend its address to a new one unnoticed.
    let key = Arc::as_ptr(&handle) as *const () as usize;

    let registry = instance_registry();
    if let Some(entry) = registry
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&key)
    {
        return Some(entry.id);
    }

    let mut registry = registry
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Lost the race to another thread registering the same pool.
    if let Some(entry) = registry.get(&key) {
        return Some(entry.id);
    }
    // Release the addresses of pools that have since been dropped, so the
    // registry tracks live databases rather than every one the process ever
    // opened. Safe to do here: `handle` is alive, so its own entry is never
    // the one being released.
    registry.retain(|_, entry| entry.guard.strong_count() > 0);

    let id = NEXT_INSTANCE_ID.fetch_add(1, Ordering::Relaxed);
    registry.insert(
        key,
        InstanceEntry {
            id,
            guard: Arc::downgrade(&handle),
        },
    );
    Some(id)
}

/// A pool's address, and the id handed out for it.
struct InstanceEntry {
    id: InstanceId,
    /// Pins the allocation the map is keyed by. Never upgraded: a `Weak` keeps
    /// the allocation reserved after the value inside it is dropped, so while
    /// this entry exists no other `Arc` can be handed that address — which is
    /// what makes the address a durable identity instead of a coincidence.
    /// Dropping the entry and this guard together (see the `retain` above) is
    /// therefore the only way an address is ever recycled, and it takes the
    /// stale id with it.
    guard: Weak<dyn Any + Send + Sync>,
}

static INSTANCE_REGISTRY: OnceLock<RwLock<HashMap<usize, InstanceEntry>>> = OnceLock::new();
static NEXT_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

fn instance_registry() -> &'static RwLock<HashMap<usize, InstanceEntry>> {
    INSTANCE_REGISTRY.get_or_init(Default::default)
}

/// The connect options behind `db`'s pool, type-erased.
///
/// Matched on the variant rather than [`ConnectionTrait::get_database_backend`]
/// because that panics on a disconnected handle, and the `get_*_connection_pool`
/// accessors panic on a mock one.
fn connect_options_handle(db: &DatabaseConnection) -> Option<Arc<dyn Any + Send + Sync>> {
    match &db.inner {
        DatabaseConnectionType::SqlxSqlitePoolConnection(_) => {
            Some(db.get_sqlite_connection_pool().connect_options())
        }
        DatabaseConnectionType::SqlxPostgresPoolConnection(_) => {
            Some(db.get_postgres_connection_pool().connect_options())
        }
        DatabaseConnectionType::SqlxMySqlPoolConnection(_) => {
            Some(db.get_mysql_connection_pool().connect_options())
        }
        _ => None,
    }
}

/// Default DB connect (acquire) timeout (seconds).
pub const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 10;

/// Connect (acquire) timeout for the throwaway databases the test suites build.
///
/// Deliberately far longer than [`DEFAULT_CONNECT_TIMEOUT_SECS`]. The timeout is
/// sqlx's *acquire* timeout, and [`connect_with_pool`] opens `min_connections`
/// eagerly, so it also bounds the very first connect: creating the file, running
/// the PRAGMAs and writing the WAL header must all finish inside it. A test
/// process is the one place where that budget competes with dozens of sibling
/// test processes doing the same thing on the same disk — so the short
/// production value turns machine load into a `pool timed out while waiting for
/// an open connection` panic in *setup*, which reads like a broken test rather
/// than a busy disk.
///
/// A server has the opposite need: a connect that is not answered within seconds
/// is an outage worth reporting, not something to wait out. Hence two values.
pub const TEST_CONNECT_TIMEOUT_SECS: u64 = 30;

/// Default DB idle timeout (seconds).
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 600;
/// Default max pool connections.
///
/// In WAL mode SQLite allows many concurrent readers alongside a single
/// writer, so a small pool lets read-heavy API/UI traffic run in parallel
/// instead of serialising on one connection. Writers still serialise at the
/// SQLite level; `busy_timeout` (set per connection) absorbs brief overlaps.
/// For Postgres/MySQL the pool is shared by a single server, so a small pool
/// is still appropriate for an embedded-style deployment.
pub const DEFAULT_MAX_CONNECTIONS: u32 = 5;

/// Default pool size for a PostgreSQL or MySQL server.
///
/// Unlike SQLite, a database server executes writes from several connections
/// side by side, so a pool of five turns a burst of requests — the explore
/// page's per-repository lookups, an LFS batch — into a queue for no reason
/// the database imposes. Ten is sqlx's own default.
pub const DEFAULT_SERVER_MAX_CONNECTIONS: u32 = 10;

/// The pool size the server opens for `db_url` when `[database].max_connections`
/// is unset: [`DEFAULT_MAX_CONNECTIONS`] for SQLite,
/// [`DEFAULT_SERVER_MAX_CONNECTIONS`] for PostgreSQL and MySQL.
pub fn default_max_connections(db_url: &str) -> Result<u32> {
    Ok(match detect_backend(db_url)? {
        DbBackend::Sqlite => DEFAULT_MAX_CONNECTIONS,
        DbBackend::Postgres | DbBackend::MySql => DEFAULT_SERVER_MAX_CONNECTIONS,
    })
}

/// Connect to the database selected by `db_url`'s scheme (SQLite / Postgres / MySQL).
/// URL example: `sqlite:///path/to/db?mode=rwc`, `postgres://user@localhost/plombir_git`.
pub async fn connect(db_url: &str) -> Result<DatabaseConnection> {
    connect_with_timeouts(
        db_url,
        DEFAULT_CONNECT_TIMEOUT_SECS,
        DEFAULT_IDLE_TIMEOUT_SECS,
    )
    .await
}

/// Connect with configurable connect/idle timeouts and the default pool size.
pub async fn connect_with_timeouts(
    db_url: &str,
    connect_secs: u64,
    idle_secs: u64,
) -> Result<DatabaseConnection> {
    connect_with_pool(db_url, connect_secs, idle_secs, DEFAULT_MAX_CONNECTIONS).await
}

/// Connect to the database with full pool control, dispatching on the URL scheme.
///
/// SQLite applies per-connection PRAGMAs (see [`connect_sqlite`]). Postgres/MySQL
/// use their own connect options, gated behind the `db-postgres` / `db-mysql`
/// cargo features so the default binary stays SQLite-only.
pub async fn connect_with_pool(
    db_url: &str,
    connect_secs: u64,
    idle_secs: u64,
    max_connections: u32,
) -> Result<DatabaseConnection> {
    let max_connections = max_connections.max(1);
    let backend = detect_backend(db_url)?;
    tracing::info!(url = %redact_database_url(db_url), ?backend, connect_secs, idle_secs, max_connections, "Connecting to database");

    match backend {
        DbBackend::Sqlite => connect_sqlite(db_url, connect_secs, idle_secs, max_connections).await,
        DbBackend::Postgres => {
            connect_postgres(db_url, connect_secs, idle_secs, max_connections).await
        }
        DbBackend::MySql => connect_mysql(db_url, connect_secs, idle_secs, max_connections).await,
    }
}

/// The pool the instance's steady background writers queue on
/// (card_bb685235de6f).
///
/// SQLite has one writer at a time. A writer that takes a connection from the
/// shared pool and then meets another writer's lock waits *inside* SQLite's
/// busy handler — up to `busy_timeout` — while still holding that connection,
/// so a handful of writers can occupy every connection the readers need. A
/// separate pool of exactly one connection moves that wait out of SQLite and
/// into the pool's own fair queue: writers that use it wait for the
/// connection, not for the lock, and never sit on one a reader could use.
///
/// PostgreSQL and MySQL run writes from several connections side by side, so
/// for them — and for an in-memory SQLite database, which a second pool could
/// not even see — this is the pool `read` already is.
///
/// Only writers that hold the connection for their own statements belong
/// here: a caller that opens a transaction on this pool and then reaches for
/// the pool again inside it waits for the connection it is holding.
pub async fn open_write_pool(
    db_url: &str,
    connect_secs: u64,
    idle_secs: u64,
    read: &DatabaseConnection,
) -> Result<DatabaseConnection> {
    let in_memory = db_url.contains(":memory:") || db_url.contains("mode=memory");
    match detect_backend(db_url)? {
        DbBackend::Sqlite if !in_memory => connect_sqlite(db_url, connect_secs, idle_secs, 1).await,
        _ => Ok(read.clone()),
    }
}

/// What is left of the `-wal` file once its contents are in the database.
///
/// SQLite reuses the file and never makes it smaller by itself, so one large
/// write, a migration or a rebuilt index, left it at that size for as long as
/// the server ran. It still grows as far as a write needs.
const WAL_SIZE_LIMIT_BYTES: &str = "67108864";

/// Connect to SQLite with PRAGMA optimization.
///
/// PRAGMAs are attached to the sqlx [`SqliteConnectOptions`] so they are applied
/// to **every** physical connection the pool opens — including reconnections
/// after an idle timeout. (The previous approach ran the PRAGMAs once after
/// connect, which silently lost per-connection settings such as `foreign_keys`
/// and `busy_timeout` whenever the pool re-established a connection.)
///
/// Refuses a database whose files `restore-db` is replacing or was killed while
/// replacing, and keeps the next restore away until SQLite has closed the file.
async fn connect_sqlite(
    db_url: &str,
    connect_secs: u64,
    idle_secs: u64,
    max_connections: u32,
) -> Result<DatabaseConnection> {
    let files = sqlite_process_guard::share_files(db_url)
        .with_context(|| format!("failed to connect to database: {db_url}"))?;

    // Per-connection options — applied on every connect by sqlx.
    let mut conn_opts = SqliteConnectOptions::from_str(db_url)
        .with_context(|| format!("invalid sqlite url: {db_url}"))?
        .create_if_missing(true) // honour `?mode=rwc`
        .journal_mode(SqliteJournalMode::Wal) // WAL for reader/writer concurrency
        .synchronous(SqliteSynchronous::Normal) // good balance for WAL
        .busy_timeout(Duration::from_secs(5)) // wait instead of immediate SQLITE_BUSY
        .foreign_keys(true) // enforce FK constraints
        .pragma("cache_size", "-64000") // 64MB page cache
        .pragma("temp_store", "MEMORY") // temp tables in RAM
        .pragma("mmap_size", "268435456") // 256MB memory-mapped I/O
        .pragma("journal_size_limit", WAL_SIZE_LIMIT_BYTES);

    if let Some(files) = files {
        // No statement uses this collation; it is how a connection owns the lock.
        // The pool keeps these options for its whole life, and SQLite drops the
        // function of a connection only after it has closed the file. A hold
        // beside the pool would end earlier: a dropped pool closes its
        // connections, checkpointing and removing the WAL, on their own threads.
        conn_opts = conn_opts.collation("PLOMBIR_GIT_OPEN_FILES", move |left, right| {
            let _held = &files;
            left.cmp(right)
        });
    }

    // WAL allows concurrent readers; writers serialise (busy_timeout absorbs
    // brief overlaps). Keep min_connections low to stay light on idle.
    let pool = SqlitePoolOptions::new()
        .max_connections(max_connections)
        .min_connections(1)
        .acquire_timeout(Duration::from_secs(connect_secs))
        .idle_timeout(Duration::from_secs(idle_secs))
        .after_connect(|connection, _pool| {
            Box::pin(async move {
                if let Err(error) = open_full_text_indexes(connection).await {
                    // The connection works; its first write may be refused.
                    tracing::warn!(%error, "could not open the full-text indexes of a new connection");
                }
                Ok(())
            })
        })
        .connect_with(conn_opts)
        .await
        .with_context(|| format!("failed to connect to database: {db_url}"))?;

    tracing::info!("Applied SQLite PRAGMAs via per-connection options");
    Ok(SqlxSqliteConnector::from_sqlx_sqlite_pool(pool))
}

/// Open the full-text indexes of a new connection before anybody writes on it.
///
/// SQLite would open them while it prepares the first statement that may write
/// to one, by a trigger or a foreign key included. That reads, and inside a
/// transaction SQLite lets nobody who has read wait for the writer: the
/// statement is refused at once, whatever `busy_timeout` says, although the
/// transaction began with it in order to wait.
async fn open_full_text_indexes(
    connection: &mut SqliteConnection,
) -> Result<(), sea_orm::sqlx::Error> {
    use sea_orm::sqlx;

    let indexes: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master \
         WHERE type = 'table' AND sql LIKE 'CREATE VIRTUAL TABLE%'",
    )
    .persistent(false)
    .fetch_all(&mut *connection)
    .await?;
    for index in indexes {
        let statement = format!("SELECT 1 FROM \"{}\" LIMIT 0", index.replace('"', "\"\""));
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .persistent(false)
            .execute(&mut *connection)
            .await?;
    }
    Ok(())
}

/// Connect to PostgreSQL. The sqlx Postgres driver is always linked (SeaORM's
/// default features include it), so no cargo feature gate is required.
async fn connect_postgres(
    db_url: &str,
    connect_secs: u64,
    idle_secs: u64,
    max_connections: u32,
) -> Result<DatabaseConnection> {
    use sea_orm::sqlx::postgres::{PgConnectOptions, PgPoolOptions};
    use sea_orm::SqlxPostgresConnector;

    let conn_opts = PgConnectOptions::from_str(db_url)
        .with_context(|| format!("invalid postgres url: {}", redact_database_url(db_url)))?;
    let pool = PgPoolOptions::new()
        .max_connections(max_connections)
        .min_connections(1)
        .acquire_timeout(Duration::from_secs(connect_secs))
        .idle_timeout(Duration::from_secs(idle_secs))
        .connect_with(conn_opts)
        .await
        .with_context(|| {
            format!(
                "failed to connect to postgres: {}",
                redact_database_url(db_url)
            )
        })?;
    tracing::info!("Connected to PostgreSQL");
    Ok(SqlxPostgresConnector::from_sqlx_postgres_pool(pool))
}

/// Connect to MySQL / MariaDB. The sqlx MySQL driver is always linked (SeaORM's
/// default features include it), so no cargo feature gate is required.
async fn connect_mysql(
    db_url: &str,
    connect_secs: u64,
    idle_secs: u64,
    max_connections: u32,
) -> Result<DatabaseConnection> {
    use sea_orm::sqlx::mysql::{MySqlConnectOptions, MySqlPoolOptions};
    use sea_orm::SqlxMySqlConnector;

    let conn_opts = MySqlConnectOptions::from_str(db_url)
        .with_context(|| format!("invalid mysql url: {}", redact_database_url(db_url)))?;
    let conn_opts = with_sqlx_08_collation(conn_opts);
    let pool = MySqlPoolOptions::new()
        .max_connections(max_connections)
        .min_connections(1)
        .acquire_timeout(Duration::from_secs(connect_secs))
        .idle_timeout(Duration::from_secs(idle_secs))
        .after_connect(|connection, _pool| Box::pin(write_what_has_changed(connection)))
        .connect_with(conn_opts)
        .await
        .with_context(|| {
            format!(
                "failed to connect to mysql: {}",
                redact_database_url(db_url)
            )
        })?;
    tracing::info!("Connected to MySQL");
    Ok(SqlxMySqlConnector::from_sqlx_mysql_pool(pool))
}

/// Name the session collation SQLx 0.8 chose when the URL names none.
///
/// SQLx 0.9 leaves it to the server. Triggers keep the session collation they
/// were created under, and string literals compare under it, so an install
/// created now has to behave and dump like an upgraded one. For every other
/// charset SQLx 0.8 chose what the server chooses by itself.
fn with_sqlx_08_collation(
    options: sea_orm::sqlx::mysql::MySqlConnectOptions,
) -> sea_orm::sqlx::mysql::MySqlConnectOptions {
    let collation = match (options.get_collation(), options.get_charset()) {
        (None, "utf8mb4") => "utf8mb4_unicode_ci",
        (None, "utf8") => "utf8_unicode_ci",
        _ => return options,
    };
    options.collation(collation)
}

/// Let a transaction write a row that has changed since it read it.
///
/// MySQL does. MariaDB refuses with an error since `innodb_snapshot_isolation`
/// is on by default, and most transactions here are not begun again after one
/// (card_f29a1809b232). MySQL and an older MariaDB do not know the setting.
async fn write_what_has_changed(
    connection: &mut sea_orm::sqlx::MySqlConnection,
) -> Result<(), sea_orm::sqlx::Error> {
    use sea_orm::sqlx::{mysql::MySqlDatabaseError, Error, Executor as _};

    const UNKNOWN_SYSTEM_VARIABLE: u16 = 1193;
    match connection
        .execute("SET SESSION innodb_snapshot_isolation = OFF")
        .await
    {
        Err(Error::Database(error))
            if error
                .try_downcast_ref::<MySqlDatabaseError>()
                .is_some_and(|error| error.number() == UNKNOWN_SYSTEM_VARIABLE) =>
        {
            Ok(())
        }
        done => done.map(|_| ()),
    }
}

/// Rebuild full-text search indexes from the main tables.
///
/// * **SQLite** — the FTS5 tables are independent virtual tables, so we
///   `DELETE` + re-`INSERT` from the source rows (mirroring the original FTS5
///   `rebuild` command).
/// * **Postgres / MySQL** — the FTS columns/tables are maintained
///   automatically (generated `tsvector` column / `FULLTEXT` index), so a
///   manual rebuild is unnecessary; we just refresh statistics.
pub async fn rebuild_fts_indexes(db: &DatabaseConnection) -> Result<()> {
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

    let backend = db.get_database_backend();
    tracing::info!(?backend, "Rebuilding FTS indexes...");

    match backend {
        DatabaseBackend::Sqlite => {
            rebuild_sqlite_fts_indexes(db, |_| async { Ok(()) }).await?;
        }
        DatabaseBackend::Postgres => {
            for t in ["repos_fts", "issues_fts", "wiki_pages_fts"] {
                db.execute_raw(Statement::from_string(backend, format!("ANALYZE {t}")))
                    .await?;
            }
            tracing::info!(
                "Postgres FTS columns are generated and self-maintaining; statistics refreshed."
            );
        }
        DatabaseBackend::MySql => {
            db.execute_raw(Statement::from_string(
                backend,
                "OPTIMIZE TABLE repos_fts, issues_fts, wiki_pages_fts",
            ))
            .await?;
            tracing::info!("MySQL FULLTEXT indexes optimized.");
        }
        _ => unreachable!("no other database is supported"),
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SqliteFtsTable {
    Repositories,
    Issues,
    WikiPages,
}

/// Rebuild every SQLite FTS table under one write transaction.
///
/// The first `DELETE` acquires SQLite's single-writer lock, so no source-table
/// write — and therefore no FTS trigger — lands until the complete rebuild
/// commits, while readers keep seeing the previous committed snapshot.
///
/// Held off is not the same as queued, which is worth stating because the
/// difference is what a caller feels. A blocked writer is refused with
/// `database is locked` either once its `busy_timeout` runs out or immediately,
/// without the busy handler being consulted at all — SQLite skips it whenever
/// waiting could deadlock. Both are ordinary contention
/// ([`is_retryable_transaction_error`]), so only a caller that re-runs its
/// transaction outlives a rebuild; `card_74c8b8754e97` tracks what that costs
/// an instance that is still serving.
///
/// The callback is a private test seam used to pause or fail after a clear
/// without relying on scheduler timing in the regression tests.
async fn rebuild_sqlite_fts_indexes<F, Fut>(db: &DatabaseConnection, after_clear: F) -> Result<()>
where
    F: Fn(SqliteFtsTable) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement, TransactionTrait};

    let backend = DatabaseBackend::Sqlite;
    let transaction = db
        .begin()
        .await
        .context("begin atomic SQLite FTS rebuild")?;

    let rebuild_result: Result<()> = async {
        tracing::info!("  Rebuilding repos_fts...");
        transaction
            .execute_raw(Statement::from_sql_and_values(
                backend,
                "DELETE FROM repos_fts",
                [],
            ))
            .await
            .context("clear repos_fts")?;
        after_clear(SqliteFtsTable::Repositories).await?;
        transaction
            .execute_raw(Statement::from_sql_and_values(
                backend,
                "INSERT INTO repos_fts(rowid, name, description) SELECT id, name, description FROM repositories WHERE deleted_at IS NULL",
                [],
            ))
            .await
            .context("repopulate repos_fts")?;

        tracing::info!("  Rebuilding issues_fts...");
        transaction
            .execute_raw(Statement::from_sql_and_values(
                backend,
                "DELETE FROM issues_fts",
                [],
            ))
            .await
            .context("clear issues_fts")?;
        after_clear(SqliteFtsTable::Issues).await?;
        transaction
            .execute_raw(Statement::from_sql_and_values(
                backend,
                "INSERT INTO issues_fts(rowid, title, body) SELECT id, title, COALESCE(body, '') FROM issues",
                [],
            ))
            .await
            .context("repopulate issues_fts")?;

        tracing::info!("  Rebuilding wiki_pages_fts...");
        transaction
            .execute_raw(Statement::from_sql_and_values(
                backend,
                "DELETE FROM wiki_pages_fts",
                [],
            ))
            .await
            .context("clear wiki_pages_fts")?;
        after_clear(SqliteFtsTable::WikiPages).await?;
        transaction
            .execute_raw(Statement::from_sql_and_values(
                backend,
                "INSERT INTO wiki_pages_fts(rowid, title, content) SELECT id, title, content FROM wiki_pages",
                [],
            ))
            .await
            .context("repopulate wiki_pages_fts")?;

        Ok(())
    }
    .await;

    match rebuild_result {
        Ok(()) => {
            transaction
                .commit()
                .await
                .context("commit atomic SQLite FTS rebuild")?;
            tracing::info!("FTS5 indexes rebuilt successfully");
            Ok(())
        }
        Err(error) => {
            if let Err(rollback_error) = transaction.rollback().await {
                return Err(error).context(format!(
                    "SQLite FTS rebuild failed and its transaction could not be rolled back: \
                     {rollback_error}"
                ));
            }
            Err(error)
        }
    }
}

/// Roll back a transaction whose write failed with an error that is still to be
/// told apart by the caller. A lost connection fails both, and the first error is
/// the one that says so: this one is only logged.
pub(crate) async fn roll_back_failed(transaction: sea_orm::DatabaseTransaction, what: &str) {
    if let Err(error) = transaction.rollback().await {
        tracing::error!(%error, "could not roll back {what} that was not written");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The lease, the presence check, the backup and the restore ask
    /// [`sqlite_database_file`], and the connection asks sqlx. Two answers
    /// mean two files (card_889f99d29038).
    #[test]
    fn the_database_file_is_the_one_the_connection_opens() {
        use sea_orm::sqlx::sqlite::SqliteConnectOptions;

        for url in [
            "sqlite:///data/plombir-git.db",
            "sqlite:///data/my%20files/plombir-git.db?mode=rwc",
            "sqlite:///data/what%3F/100%25.db?mode=rwc",
            "sqlite:///data/100%/plombir-git.db",
            "sqlite://./%D0%B4%D0%B0%D0%BD%D0%BD%D1%8B%D0%B5.db",
            "sqlite:a+b.db",
        ] {
            let opened: SqliteConnectOptions = url.parse().unwrap();
            assert_eq!(
                sqlite_database_file(url).as_deref(),
                Some(opened.get_filename()),
                "{url}"
            );
        }
        // SQLite opens a database in memory under this name, however it was
        // written.
        for url in ["sqlite::memory:", "sqlite://%3Amemory%3A"] {
            assert_eq!(sqlite_database_file(url), None, "{url}");
        }
    }

    #[test]
    fn a_database_server_gets_a_wider_default_pool_than_sqlite() {
        assert_eq!(
            default_max_connections("sqlite://./plombir-git.db?mode=rwc").unwrap(),
            DEFAULT_MAX_CONNECTIONS
        );
        for url in ["postgres://u@h/db", "mysql://u@h/db"] {
            assert_eq!(
                default_max_connections(url).unwrap(),
                DEFAULT_SERVER_MAX_CONNECTIONS,
                "{url}"
            );
        }
        assert!(default_max_connections("redis://h").is_err());
    }

    #[allow(
        clippy::let_underscore_must_use,
        reason = "SQLite test files may already be absent before or after the run; cleanup must not mask the assertion under test."
    )]
    fn discard_sqlite_test_file(path: impl AsRef<std::path::Path>) {
        let _ = std::fs::remove_file(path);
    }

    fn discard_sqlite_test_files(path: &std::path::Path) {
        discard_sqlite_test_file(path);
        for suffix in ["-wal", "-shm"] {
            discard_sqlite_test_file(std::path::PathBuf::from(format!(
                "{}{}",
                path.display(),
                suffix
            )));
        }
    }
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

    /// The identity has to survive being asked twice and being asked through a
    /// clone, or process-wide state keyed on it would split per call site.
    #[tokio::test]
    async fn one_database_has_one_identity() {
        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("connect");

        let id = instance_id(&db).expect("a pooled connection has an identity");
        assert_eq!(Some(id), instance_id(&db), "asking twice must not renumber");
        assert_eq!(
            Some(id),
            instance_id(&db.clone()),
            "a clone shares the pool, so it shares the identity"
        );
    }

    /// The case the callers actually need: two databases behind one URL.
    /// `sqlite::memory:` gives each connect a private database, so anything that
    /// identified a database by its URL would merge the two.
    #[tokio::test]
    async fn two_databases_behind_the_same_url_have_different_identities() {
        let first = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("connect first");
        let second = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("connect second");

        assert_ne!(instance_id(&first), instance_id(&second));
        assert!(instance_id(&first).is_some());
    }

    /// A closed database must not bequeath its identity to the next one. The
    /// allocator will happily hand the fresh pool the address the dead one had;
    /// what stops the id coming with it is the guard held in the registry.
    #[tokio::test]
    async fn a_new_database_never_inherits_a_dropped_one_s_identity() {
        let mut retired = Vec::new();
        for _ in 0..8 {
            let db = sea_orm::Database::connect("sqlite::memory:")
                .await
                .expect("connect");
            retired.push(instance_id(&db).expect("identity"));
            drop(db);
        }

        let live = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("connect live");
        let live_id = instance_id(&live).expect("identity");
        assert!(
            !retired.contains(&live_id),
            "identity {live_id} was already handed out to a closed database"
        );
    }

    #[test]
    fn a_handle_with_no_pool_has_no_identity() {
        // Nothing to identify, and no queries to cache the answers of either.
        assert_eq!(instance_id(&DatabaseConnection::default()), None);
    }

    #[test]
    fn a_mysql_url_gets_the_collation_sqlx_08_gave_it() {
        for (query, charset, collation) in [
            ("", "utf8mb4", Some("utf8mb4_unicode_ci")),
            ("?ssl-mode=required", "utf8mb4", Some("utf8mb4_unicode_ci")),
            ("?charset=utf8mb4", "utf8mb4", Some("utf8mb4_unicode_ci")),
            ("?charset=utf8", "utf8", Some("utf8_unicode_ci")),
            // Left to the server, whose default is what SQLx 0.8 named.
            ("?charset=latin1", "latin1", None),
            // A collation the URL names wins, with or without a charset.
            ("?collation=utf8mb4_bin", "utf8mb4", Some("utf8mb4_bin")),
            (
                "?charset=utf8mb4&collation=utf8mb4_bin",
                "utf8mb4",
                Some("utf8mb4_bin"),
            ),
        ] {
            let options = with_sqlx_08_collation(
                format!("mysql://u:p@db/plombir{query}")
                    .parse()
                    .expect("a valid url"),
            );
            assert_eq!(options.get_charset(), charset, "{query}");
            assert_eq!(options.get_collation(), collation, "{query}");
        }
    }

    #[test]
    fn database_urls_are_redacted_before_diagnostics() {
        assert_eq!(
            redact_database_url(
                "postgres://plombir-git:super-secret@db.internal:5432/plombir_git?sslmode=require"
            ),
            "postgres://plombir-git:***@db.internal:5432/plombir_git?sslmode=require"
        );
        assert_eq!(
            redact_database_url("mysql://root:p%40ss%3Aword@127.0.0.1:3306/plombir_git"),
            "mysql://root:***@127.0.0.1:3306/plombir_git"
        );
        assert_eq!(
            redact_database_url("postgres://plombir_git@db.internal/plombir_git"),
            "postgres://plombir_git@db.internal/plombir_git"
        );
        assert_eq!(
            redact_database_url("sqlite:///tmp/plombir-git.db?mode=rwc"),
            "sqlite:///tmp/plombir-git.db?mode=rwc"
        );
        assert_eq!(
            redact_database_url("postgres://db.internal/x?user=git&password=super-secret&a=b"),
            "postgres://db.internal/x?user=git&password=***&a=b"
        );

        let error = detect_backend("custom://root:top-secret@db/plombir-git")
            .expect_err("unsupported scheme")
            .to_string();
        assert!(!error.contains("top-secret"));
        assert!(error.contains("root:***@db"));
    }

    /// Regression guard: every connection handed out by the pool must have the
    /// per-connection PRAGMAs applied. An opener that loses `foreign_keys`
    /// (e.g. by running PRAGMAs once instead of per-connection) silently
    /// disables FK enforcement — this asserts it stays on.
    #[tokio::test]
    async fn connect_applies_per_connection_pragmas() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("plombir_git_pragma_test_{}.db", std::process::id()));
        discard_sqlite_test_file(&path);
        let url = format!("sqlite://{}?mode=rwc", path.display());

        let db = connect_with_pool(
            &url,
            TEST_CONNECT_TIMEOUT_SECS,
            DEFAULT_IDLE_TIMEOUT_SECS,
            DEFAULT_MAX_CONNECTIONS,
        )
        .await
        .expect("connect");

        let row = db
            .query_one_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                "PRAGMA foreign_keys".to_string(),
            ))
            .await
            .expect("query foreign_keys")
            .expect("one row");
        let fk: i32 = row.try_get_by_index(0).expect("fk value");
        assert_eq!(fk, 1, "foreign_keys must be ON for every connection");

        let row = db
            .query_one_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                "PRAGMA journal_mode".to_string(),
            ))
            .await
            .expect("query journal_mode")
            .expect("one row");
        let mode: String = row.try_get_by_index(0).expect("journal mode value");
        assert_eq!(mode.to_lowercase(), "wal", "journal_mode must be WAL");

        discard_sqlite_test_file(&path);
    }

    /// Stands in for a load test: hammer the multi-connection pool with
    /// concurrent writers and readers and assert nothing errors and no write
    /// is lost. Proves WAL + per-connection busy_timeout safely absorb the
    /// write contention enabled by `max_connections > 1`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_reads_and_writes_do_not_error() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!(
            "plombir_git_concurrency_test_{}.db",
            std::process::id()
        ));
        discard_sqlite_test_files(&path);
        let url = format!("sqlite://{}?mode=rwc", path.display());

        let db = connect_with_pool(
            &url,
            TEST_CONNECT_TIMEOUT_SECS,
            DEFAULT_IDLE_TIMEOUT_SECS,
            DEFAULT_MAX_CONNECTIONS,
        )
        .await
        .expect("connect");
        db.execute_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER NOT NULL)".to_string(),
        ))
        .await
        .expect("create table");

        const TASKS: i64 = 32;
        let mut handles = Vec::new();
        for n in 0..TASKS {
            let db = db.clone();
            handles.push(tokio::spawn(async move {
                // Write
                db.execute_raw(Statement::from_string(
                    DatabaseBackend::Sqlite,
                    format!("INSERT INTO t (n) VALUES ({n})"),
                ))
                .await
                .expect("concurrent insert should not error");
                // Read
                db.query_one_raw(Statement::from_string(
                    DatabaseBackend::Sqlite,
                    "SELECT COUNT(*) FROM t".to_string(),
                ))
                .await
                .expect("concurrent read should not error");
            }));
        }
        for h in handles {
            h.await.expect("task panicked");
        }

        let row = db
            .query_one_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                "SELECT COUNT(*) FROM t".to_string(),
            ))
            .await
            .expect("final count")
            .expect("one row");
        let count: i64 = row.try_get_by_index(0).expect("count value");
        assert_eq!(count, TASKS, "every concurrent write must be persisted");

        discard_sqlite_test_files(&path);
    }
}
