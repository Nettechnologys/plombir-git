//! Keeps a running server's place in its PostgreSQL or MySQL database.
//!
//! `rotate-encryption-key` refuses while a server holds one, see
//! [`rg_db::server_presence`]. The place lives in a database session, and a
//! session can be lost: the database is restarted, the network drops it. Then a
//! rotation can get in beside this server, so the server has to notice, and to
//! stop once its key is no longer the one the database is on. Going on would
//! store secrets that nothing opens.

use std::sync::Arc;
use std::time::Duration;

use rg_db::server_presence::{Presence, ServerPresence, ShutOut};
use rg_db::DatabaseConnection;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// How often the session is asked whether it is still there. It is also what
/// keeps a database or a firewall from closing it as idle.
const CHECK_INTERVAL: Duration = Duration::from_secs(15);

/// The task that watches over the place, and why it stopped the server if it
/// did.
pub(crate) struct PresenceWatch(Option<JoinHandle<anyhow::Error>>);

impl PresenceWatch {
    /// Watch `presence` until the server stops, and stop the server through
    /// `shutdown` when its key is being, or has been, replaced. Nothing to
    /// watch on SQLite.
    pub(crate) fn start(
        presence: Option<Arc<ServerPresence>>,
        db: &DatabaseConnection,
        encryption_key: &str,
        shutdown: &watch::Sender<bool>,
    ) -> Self {
        let Some(presence) = presence else {
            return Self(None);
        };
        let (db, encryption_key) = (db.clone(), encryption_key.to_owned());
        let shutdown = shutdown.clone();
        Self(Some(tokio::spawn(async move {
            let reason = key_replaced(&presence, &db, &encryption_key).await;
            tracing::error!(reason = %format!("{reason:#}"), "stopping the server");
            shutdown.send_replace(true);
            reason
        })))
    }

    /// An error if this is what stopped the server. Not waited for otherwise:
    /// the server is down and the place is given back with its database.
    pub(crate) async fn finish(self) -> anyhow::Result<()> {
        let Some(task) = self.0 else {
            return Ok(());
        };
        if !task.is_finished() {
            task.abort();
        }
        match task.await {
            Ok(reason) => Err(reason),
            Err(error) if error.is_cancelled() => Ok(()),
            Err(error) => Err(anyhow::Error::new(error).context(
                "the task that tells `rotate-encryption-key` that this server is running failed",
            )),
        }
    }
}

/// Returns once `encryption_key` is not, or is about not to be, the key of the
/// database any more.
async fn key_replaced(
    presence: &ServerPresence,
    db: &DatabaseConnection,
    encryption_key: &str,
) -> anyhow::Error {
    let mut key_in_doubt = false;
    loop {
        tokio::time::sleep(CHECK_INTERVAL).await;
        match presence.check().await {
            Ok(Presence::Held) => {}
            Ok(Presence::Regained) => key_in_doubt = true,
            Err(error) if error.is::<ShutOut>() => return error,
            Err(error) => {
                tracing::warn!(
                    error = %format!("{error:#}"),
                    "could not tell the database that this server is running; until it answers, \
                     `rotate-encryption-key` does not know about it"
                );
                continue;
            }
        }
        if !key_in_doubt {
            continue;
        }
        match rg_core::auth::key_check::verify_encryption_key(db, encryption_key).await {
            Ok(_) => key_in_doubt = false,
            Err(error) if database_did_not_answer(&error) => tracing::warn!(
                error = %format!("{error:#}"),
                "could not check the encryption key; trying again"
            ),
            Err(error) => return error,
        }
    }
}

fn database_did_not_answer(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.is::<rg_db::sea_orm::DbErr>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn on_sqlite_there_is_nothing_to_watch() {
        let db = rg_db::connect_with_pool(
            "sqlite::memory:",
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            rg_db::DEFAULT_IDLE_TIMEOUT_SECS,
            1,
        )
        .await
        .expect("connect to an in-memory SQLite database");
        let (shutdown, stopped) = watch::channel(false);
        let watch = PresenceWatch::start(None, &db, "a-key", &shutdown);
        watch.finish().await.expect("the server stopped by itself");
        assert!(!*stopped.borrow());
    }

    /// The reason has to reach the exit status, or a supervisor that restarts
    /// on failure leaves the server down with nobody told.
    #[tokio::test]
    async fn the_reason_it_stopped_the_server_is_the_servers_error() {
        let task = tokio::spawn(async { anyhow::anyhow!("the key was replaced") });
        while !task.is_finished() {
            tokio::task::yield_now().await;
        }
        let error = PresenceWatch(Some(task)).finish().await.unwrap_err();
        assert_eq!(error.to_string(), "the key was replaced");

        let task = tokio::spawn(std::future::pending());
        PresenceWatch(Some(task))
            .finish()
            .await
            .expect("an ordinary stop is no failure");
    }

    /// Whether a refusal is about the key or about a database that is away
    /// decides whether the server stops.
    #[tokio::test]
    async fn only_a_wrong_key_stops_the_server() {
        let db = rg_db::connect_with_pool(
            "sqlite::memory:",
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            rg_db::DEFAULT_IDLE_TIMEOUT_SECS,
            1,
        )
        .await
        .expect("connect to an in-memory SQLite database");
        let verify = rg_core::auth::key_check::verify_encryption_key;

        let error = verify(&db, "a-key").await.expect_err("there is no schema");
        assert!(database_did_not_answer(&error), "{error:#}");

        rg_db::run_migrations(&db).await.unwrap();
        rg_core::auth::key_check::ensure_encryption_key_check(&db, "a-key")
            .await
            .unwrap();
        let error = verify(&db, "another").await.expect_err("a wrong key");
        assert!(!database_did_not_answer(&error), "{error:#}");
    }
}
