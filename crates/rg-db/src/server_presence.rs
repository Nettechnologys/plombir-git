//! Which PostgreSQL or MySQL database a Plombir Git server is running on.
//!
//! `rotate-encryption-key` seals every stored secret anew in one transaction. A
//! server that runs meanwhile keeps the old key in memory, and what it stores
//! opens with neither key afterwards. On file-backed SQLite the lease of
//! [`crate::sqlite_process_guard`] keeps the two apart; a server database has no
//! file to lock, so the lock is inside it.
//!
//! Every server holds a place in it for as long as it runs, side by side with
//! the other servers of the same database. The rotation asks for the whole lock,
//! and gets it only when no server holds a place. Neither waits for the other:
//! both refuse and say who is in the way, as on SQLite.
//!
//! PostgreSQL has shared and exclusive advisory locks. MySQL has only exclusive
//! ones, so there the places are [`MYSQL_PLACES`] locks of their own: a server
//! takes any one that is free, a rotation takes all of them.
//!
//! Such a lock belongs to a session, which is what makes it right after a crash:
//! it ends with the process. It can also end before the process does, when the
//! database restarts or the connection is lost. Hence [`ServerPresence::check`],
//! which its owner has to go on calling.

use std::time::Duration;

use anyhow::{Context, Result};
use sea_orm::sqlx::mysql::MySqlConnection;
use sea_orm::sqlx::postgres::PgConnection;
use sea_orm::sqlx::{query_scalar, Connection as _};
use sea_orm::{DatabaseConnection, DatabaseConnectionType};
use sha2::{Digest as _, Sha256};
use tokio::sync::Mutex;

/// The advisory lock of PostgreSQL: `PLOMBSRV` in ASCII. Such locks are scoped
/// to the current database.
const POSTGRES_KEY: i64 = 0x504C_4F4D_4253_5256;

/// How many servers can run on one MySQL database at a time.
const MYSQL_PLACES: usize = 64;

/// How long the lock's session may take to open, or to answer.
const SESSION_TIMEOUT: Duration = Duration::from_secs(30);

/// Somebody holds the lock in a way that shuts the asker out. Found on an error
/// with `is::<ShutOut>()`; any other error says nothing about who holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShutOut {
    /// For a server: the secrets are being sealed under another key.
    ByRotation,
    /// For a rotation: at least one server runs.
    ByServer,
}

impl std::fmt::Display for ShutOut {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::ByRotation => {
                "`plombir-git rotate-encryption-key` is running on this database; wait for it to \
                 finish, and from then on use the new key"
            }
            Self::ByServer => {
                "this requires every Plombir Git server to be stopped that uses this database, \
                 and at least one is running: what it stored in the meantime would open with \
                 neither key. Nothing has been changed"
            }
        })
    }
}

impl std::error::Error for ShutOut {}

/// What is asked of the lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Share {
    /// One place, beside other servers.
    OnePlace,
    /// All of it.
    Everything,
}

/// The connection a lock belongs to. Dropping it ends the session, and with it
/// the lock.
enum Session {
    Postgres(Box<PgConnection>),
    MySql {
        connection: Box<MySqlConnection>,
        /// What this session holds.
        places: Vec<String>,
    },
}

/// The place of a running server.
///
/// It is held until this value is dropped, or [`check`](Self::check) says it is
/// gone.
pub struct ServerPresence {
    db: DatabaseConnection,
    /// `None` between the loss of a session and the next successful check.
    session: Mutex<Option<Session>>,
}

/// No server runs on the database, and none starts while this is held.
pub struct ServersKeptOut {
    /// `None` on SQLite, where the process lease keeps them out.
    session: Option<Mutex<Session>>,
}

/// What [`ServerPresence::check`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Presence {
    /// The place was held all the time.
    Held,
    /// It was lost and taken again. A rotation can have come and gone in
    /// between, so the owner has to check its key.
    Regained,
}

/// Take a place for a process that seals secrets on `db` with the key it has.
/// `None` on SQLite, where there is nothing to hold.
///
/// Refused with [`ShutOut::ByRotation`] while the stored secrets are being
/// sealed under another key. A server takes its place before it checks its key:
/// then a rotation either sees the server, or is over and has left its mark.
pub async fn announce(db: &DatabaseConnection) -> Result<Option<ServerPresence>> {
    if !has_sessions(db) {
        return Ok(None);
    }
    Ok(Some(ServerPresence {
        session: Mutex::new(Some(open(db, Share::OnePlace).await?)),
        db: db.clone(),
    }))
}

/// Keep every server off `db`, or be refused with [`ShutOut::ByServer`].
pub async fn keep_servers_out(db: &DatabaseConnection) -> Result<ServersKeptOut> {
    let session = if has_sessions(db) {
        Some(Mutex::new(open(db, Share::Everything).await?))
    } else {
        None
    };
    Ok(ServersKeptOut { session })
}

impl ServerPresence {
    /// Make sure the place is still held, and take one again if it is not.
    ///
    /// An error that is [`ShutOut::ByRotation`] is the end: this server's key is
    /// being replaced under it. With any other error the database did not
    /// answer, and the next call tries again.
    pub async fn check(&self) -> Result<Presence> {
        let mut held = self.session.lock().await;
        if let Some(session) = held.as_mut() {
            match session.answers().await {
                Ok(()) => return Ok(Presence::Held),
                Err(error) => tracing::warn!(
                    error = %format!("{error:#}"),
                    "the database session that tells `rotate-encryption-key` that this server is \
                     running was lost; opening another"
                ),
            }
            *held = None;
        }
        *held = Some(open(&self.db, Share::OnePlace).await?);
        Ok(Presence::Regained)
    }
}

impl ServersKeptOut {
    /// Fail unless the lock was held all the time until now.
    pub async fn still(&self) -> Result<()> {
        let Some(session) = self.session.as_ref() else {
            return Ok(());
        };
        session.lock().await.answers().await.context(
            "the database session that keeps servers out during the rotation was lost, so a \
             server may have started; nothing has been changed",
        )
    }

    /// Let servers in again.
    pub async fn release(self) {
        if let Some(session) = self.session {
            session.into_inner().end().await;
        }
    }
}

/// Whether `db` is a database with sessions that can hold a lock.
fn has_sessions(db: &DatabaseConnection) -> bool {
    matches!(
        db.inner,
        DatabaseConnectionType::SqlxPostgresPoolConnection(_)
            | DatabaseConnectionType::SqlxMySqlPoolConnection(_)
    )
}

/// Open a session of its own on `db` and take `share` of the lock with it.
async fn open(db: &DatabaseConnection, share: Share) -> Result<Session> {
    let session = in_time(async {
        if matches!(
            db.inner,
            DatabaseConnectionType::SqlxPostgresPoolConnection(_)
        ) {
            let options = db.get_postgres_connection_pool().connect_options();
            let connection = PgConnection::connect_with(&options).await?;
            Ok(Session::Postgres(Box::new(connection)))
        } else {
            let options = db.get_mysql_connection_pool().connect_options();
            let connection = MySqlConnection::connect_with(&options).await?;
            Ok(Session::MySql {
                connection: Box::new(connection),
                places: Vec::new(),
            })
        }
    })
    .await
    .context("open the database session that keeps servers and key rotations apart")?;
    in_time(session.take(share)).await
}

/// `work`, given up after [`SESSION_TIMEOUT`]. A connection whose other end is
/// gone does not always say so.
async fn in_time<T>(work: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(SESSION_TIMEOUT, work)
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "the database did not answer within {}s",
                SESSION_TIMEOUT.as_secs()
            )
        })?
}

impl Session {
    async fn take(mut self, share: Share) -> Result<Self> {
        let granted = match &mut self {
            Self::Postgres(connection) => {
                let statement = match share {
                    Share::OnePlace => "SELECT pg_try_advisory_lock_shared($1)",
                    Share::Everything => "SELECT pg_try_advisory_lock($1)",
                };
                query_scalar(statement)
                    .bind(POSTGRES_KEY)
                    .fetch_one(&mut **connection)
                    .await
                    .context("ask PostgreSQL whether servers or key rotations are running")?
            }
            Self::MySql { connection, places } => take_mysql(connection, places, share).await?,
        };
        if granted {
            return Ok(self);
        }
        // Not merely dropped: MySQL gives a rotation that was refused some of
        // the places first, and a server that starts now needs one of them.
        self.end().await;
        Err(anyhow::Error::new(match share {
            Share::OnePlace => ShutOut::ByRotation,
            Share::Everything => ShutOut::ByServer,
        }))
    }

    /// Whether the session is alive. Its lock is, if it is.
    async fn answers(&mut self) -> Result<()> {
        in_time(async {
            match self {
                Self::Postgres(connection) => connection.ping().await?,
                Self::MySql { connection, .. } => connection.ping().await?,
            }
            Ok(())
        })
        .await
    }

    async fn end(self) {
        let ended = in_time(async {
            match self {
                Self::Postgres(connection) => (*connection).close().await?,
                Self::MySql {
                    mut connection,
                    places,
                } => {
                    for place in places {
                        query_scalar::<_, Option<i64>>("SELECT RELEASE_LOCK(?)")
                            .bind(place)
                            .fetch_one(&mut *connection)
                            .await?;
                    }
                    (*connection).close().await?;
                }
            }
            Ok(())
        })
        .await;
        if let Err(error) = ended {
            tracing::debug!(
                error = %format!("{error:#}"),
                "closing the session that keeps servers and key rotations apart reported an error"
            );
        }
    }
}

/// Take one free place, or all of them, noting in `places` what was taken.
async fn take_mysql(
    connection: &mut MySqlConnection,
    places: &mut Vec<String>,
    share: Share,
) -> Result<bool> {
    let schema: Option<String> = query_scalar("SELECT DATABASE()")
        .fetch_one(&mut *connection)
        .await
        .context("read the name of the current MySQL schema")?;
    let schema = schema.unwrap_or_default();
    for number in 0..MYSQL_PLACES {
        let place = mysql_place(&schema, number);
        let outcome: Option<i64> = query_scalar("SELECT GET_LOCK(?, 0)")
            .bind(&place)
            .fetch_one(&mut *connection)
            .await
            .context("ask MySQL whether servers or key rotations are running")?;
        match (outcome, share) {
            (Some(1), Share::OnePlace) => {
                places.push(place);
                return Ok(true);
            }
            (Some(1), Share::Everything) => places.push(place),
            (Some(0), Share::OnePlace) => {}
            (Some(0), Share::Everything) => return Ok(false),
            (other, _) => anyhow::bail!(
                "MySQL could not say whether the lock `{place}` is free (GET_LOCK returned \
                 {other:?})"
            ),
        }
    }
    Ok(share == Share::Everything)
}

/// The name of one place. MySQL locks are scoped to the server, not the schema,
/// so the schema is part of the name; as a digest, because a name is limited to
/// 64 characters and a schema may have as many.
fn mysql_place(schema: &str, number: usize) -> String {
    let digest = format!("{:x}", Sha256::digest(schema.as_bytes()));
    format!("plombir_git_server_{number}:{}", &digest[..32])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is(refused: &anyhow::Error, expected: ShutOut) -> bool {
        refused
            .downcast_ref::<ShutOut>()
            .is_some_and(|out| *out == expected)
    }

    /// End the session behind the server's back, as a restart of the database
    /// does.
    async fn lose_session(server: &ServerPresence) {
        if let Some(session) = server.session.lock().await.take() {
            session.end().await;
        }
    }

    /// One test, because every part of it needs the whole lock of the database.
    #[tokio::test]
    #[ignore = "needs PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable server database"]
    async fn servers_run_side_by_side_and_never_beside_a_rotation() {
        let url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
            .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
        assert!(!url.starts_with("sqlite"), "SQLite has a lease of its own");
        let db = crate::connect_with_pool(&url, crate::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
            .await
            .expect("connect to the disposable server database");
        let announced = || async { announce(&db).await.map(|place| place.expect("a place")) };

        let first = announced().await.expect("the first server");
        let second = announced().await.expect("a second one beside it");
        let refused = keep_servers_out(&db).await.err().expect("two servers run");
        assert!(is(&refused, ShutOut::ByServer), "{refused:#}");
        lose_session(&first).await;
        let refused = keep_servers_out(&db).await.err().expect("one still runs");
        assert!(is(&refused, ShutOut::ByServer), "{refused:#}");
        assert_eq!(second.check().await.unwrap(), Presence::Held);

        // The session goes, and the server does not notice at once.
        lose_session(&second).await;
        let rotation = keep_servers_out(&db)
            .await
            .expect("no server can be seen any more");
        for refused in [second.check().await.err(), announced().await.err()] {
            let refused = refused.expect("a rotation runs");
            assert!(is(&refused, ShutOut::ByRotation), "{refused:#}");
        }
        rotation.still().await.expect("the lock was held");
        rotation.release().await;

        assert_eq!(
            second.check().await.expect("the rotation is over"),
            Presence::Regained,
            "a server that was away has to check its key"
        );
        assert_eq!(second.check().await.unwrap(), Presence::Held);
    }

    #[tokio::test]
    async fn sqlite_has_nothing_to_hold() {
        let db = crate::connect_with_pool(
            "sqlite::memory:",
            crate::TEST_CONNECT_TIMEOUT_SECS,
            crate::DEFAULT_IDLE_TIMEOUT_SECS,
            1,
        )
        .await
        .expect("connect to an in-memory SQLite database");
        assert!(announce(&db).await.unwrap().is_none());
        let rotation = keep_servers_out(&db).await.unwrap();
        rotation.still().await.unwrap();
        rotation.release().await;
    }

    #[test]
    fn a_place_fits_mysql_and_belongs_to_one_schema() {
        let longest = "s".repeat(64);
        let last = mysql_place(&longest, MYSQL_PLACES - 1);
        assert!(last.len() <= 64, "MySQL refuses the name `{last}`");
        assert_ne!(mysql_place("a", 0), mysql_place("b", 0));
        assert_ne!(mysql_place("a", 0), mysql_place("a", 1));
    }
}
