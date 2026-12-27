//! Leases in the database that end with the work they were taken for
//! (card_a103c0da4123).
//!
//! A lease is a token in a row: whoever put it there may write some bytes, and
//! everybody else waits or is refused. Giving it back used to be the last line
//! of the work, and there are two ways never to get there.
//!
//! - **The work is dropped.** A server that stops does not wait for ever, and
//!   hyper drops a request's future when its client is gone. The requests that
//!   take a lease today are carried out without their client, but nothing here
//!   relies on it. A [`LeaseHold`] is armed before the lease is asked for and
//!   gives it back when it is dropped itself, unless told that this has been
//!   done.
//! - **The server dies.** Every running server holds the lock of a file of its
//!   own ([`Subject::Server`]) and begins its tokens with the number in that
//!   file's name. A lock that can be taken is one whose server is gone, and
//!   [`crate::deletion_recovery`] then releases what it held: at every start,
//!   and every minute for the sake of a neighbour that died. A neighbour that is
//!   alive, however slow, keeps its lock and its leases.
//!
//! Work that may take longer than its lease lasts renews it as long as it goes on
//! ([`LeaseHold::scope_renewed`]), and where nothing else keeps others away it
//! ends with the lease ([`LeaseHold::scope_while_held`]).
//!
//! Dropping work does not stop a blocking thread it has started, and that thread
//! still writes what the lease protects. It takes a clone of the hold along
//! ([`current`]), so the lease is free when the last of them is done.
//!
//! A token without a server's number is of a command, of an older version, or of
//! a server that could not lock its file. Nothing tells whether its holder
//! lives, so it lasts until its lease runs out, except where a server has the
//! database to itself.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use anyhow::Context as _;
use futures::future::BoxFuture;

use crate::operation_lock::{self, OperationLock, Subject};

tokio::task_local! {
    /// The leases the running work holds.
    static HELD: Vec<LeaseHold>;
}

/// Gives a lease back when the last clone goes.
#[derive(Clone)]
pub(crate) struct LeaseHold(Arc<GiveBack>);

struct GiveBack(Mutex<Option<BoxFuture<'static, ()>>>);

impl LeaseHold {
    /// Arm `give_back`, which says whether there was a lease to give back.
    ///
    /// Do it before asking for the lease: the answer can be lost with the
    /// future that waits for it.
    pub(crate) fn new<F>(what: &'static str, give_back: F) -> Self
    where
        F: Future<Output = anyhow::Result<bool>> + Send + 'static,
    {
        Self(Arc::new(GiveBack(Mutex::new(Some(Box::pin(async move {
            match give_back.await {
                Ok(true) => tracing::info!("gave back {what} of work that was cut short"),
                Ok(false) => {}
                Err(error) => tracing::warn!(
                    error = %format!("{error:#}"),
                    "could not give back {what} of work that was cut short; it lasts until it \
                     runs out, or until this server is started again"
                ),
            }
        }))))))
    }

    /// There is nothing to give back: it was done, or there is no lease.
    pub(crate) fn forget(&self) {
        self.0
             .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }

    /// Run `work` under this lease, so that its blocking steps hold it too. On the
    /// heap, as in [`OperationLock::scope`].
    pub(crate) fn scope<F: Future>(&self, work: F) -> impl Future<Output = F::Output> + use<'_, F> {
        let work = Box::pin(work);
        async move {
            let mut held = current();
            held.push(self.clone());
            HELD.scope(held, work).await
        }
    }
}

/// How often work that may take longer than its lease says that it goes on: a
/// third of the shortest lease there is, the quarter of an hour of a publication,
/// so that one renewal may fail.
const RENEW_EVERY: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(5 * 60)
};

impl LeaseHold {
    /// [`scope`](Self::scope) for work that may take longer than its lease lasts:
    /// `renew` puts the end off, and says whether the lease was still there.
    ///
    /// It goes on beside the work and ends with it, so a server that is gone, or
    /// work that was dropped, renews nothing. Work that has lost its lease goes on
    /// too: this is for work that something else protects as well.
    pub(crate) async fn scope_renewed<R: Future<Output = anyhow::Result<bool>>, T>(
        &self,
        renew: impl Fn() -> R,
        work: impl Future<Output = T>,
    ) -> T {
        let mut work = std::pin::pin!(self.scope(work));
        tokio::select! {
            biased;
            done = &mut work => done,
            () = renew_until_lost(renew) => work.await,
        }
    }

    /// [`scope_renewed`](Self::scope_renewed) for work that nothing but its lease
    /// protects: it is dropped as soon as the lease is lost, and there is no outcome.
    pub(crate) async fn scope_while_held<R: Future<Output = anyhow::Result<bool>>, T>(
        &self,
        renew: impl Fn() -> R,
        work: impl Future<Output = T>,
    ) -> Option<T> {
        tokio::select! {
            biased;
            done = self.scope(work) => Some(done),
            () = renew_until_lost(renew) => None,
        }
    }
}

/// Renew a lease until it is not there any more.
async fn renew_until_lost<R: Future<Output = anyhow::Result<bool>>>(renew: impl Fn() -> R) {
    loop {
        tokio::time::sleep(RENEW_EVERY).await;
        match renew().await {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!(
                    "work under way has lost its lease: it ran out before it could be renewed \
                     and somebody else took it, or what it was for is deleted"
                );
                return;
            }
            Err(error) => tracing::warn!(
                error = %format!("{error:#}"),
                "could not renew the lease of work that goes on; it is tried again"
            ),
        }
    }
}

impl Drop for GiveBack {
    fn drop(&mut self) {
        let slot = self.0.get_mut().unwrap_or_else(PoisonError::into_inner);
        // Without a runtime the process is on its way out, and the next start
        // releases what it held.
        if let (Some(give_back), Ok(runtime)) = (slot.take(), tokio::runtime::Handle::try_current())
        {
            crate::task_tracker::delivery_tracker().spawn_on(give_back, &runtime);
        }
    }
}

/// The leases the running work holds, for a blocking thread to keep until it is
/// done.
pub(crate) fn current() -> Vec<LeaseHold> {
    HELD.try_with(Clone::clone).unwrap_or_default()
}

/// This server, once it has said that it runs.
pub(crate) struct Server {
    /// Its number, which no other server ever has.
    pub(crate) number: i64,
    /// Where its lock file is, and those of the servers beside it.
    pub(crate) repo_root: PathBuf,
    tokens_begin: String,
    _lock: OperationLock,
}

static SERVER: OnceLock<Server> = OnceLock::new();

/// This server, or nothing when no other one could find out whether it runs.
pub(crate) fn this_server() -> Option<&'static Server> {
    SERVER.get()
}

/// Let other servers of this database see that this one runs, and what it holds.
///
/// Call it before taking any lease. Without file locks nobody can see it, and
/// the leases of a server that died there run out by themselves.
pub async fn announce_server(repo_root: &Path) {
    let server = (uuid::Uuid::new_v4().as_u64_pair().1 >> 1) as i64;
    match operation_lock::attempt(repo_root, Subject::Server(server)).await {
        Ok(Some(lock)) => {
            // A second call changes nothing: the first server is this process.
            SERVER
                .set(Server {
                    number: server,
                    repo_root: repo_root.to_path_buf(),
                    tokens_begin: tokens_begin(server),
                    _lock: lock,
                })
                .ok();
        }
        // Another server looked at the file between its creation and the lock.
        Ok(None) => tracing::warn!("could not lock the file that says that this server runs"),
        Err(error) => tracing::warn!(
            error = %format!("{error:#}"),
            "could not lock the file that says that this server runs; should it be killed, the \
             mirrors and uploads it was working on stay locked until their leases run out"
        ),
    }
}

/// A fresh token for one lease.
pub(crate) fn new_token() -> String {
    let token = uuid::Uuid::new_v4().simple();
    match SERVER.get() {
        Some(server) => format!("{}{token}", server.tokens_begin),
        None => token.to_string(),
    }
}

/// What the tokens of `server` begin with. 21 characters, so that a token fits
/// the shortest of the columns, which has 64.
pub(crate) fn tokens_begin(server: i64) -> String {
    format!("srv-{server:016x}-")
}

/// Every server that said it runs and has not been cleaned up after.
pub(crate) async fn announced_servers(repo_root: &Path) -> anyhow::Result<Vec<i64>> {
    let directory = operation_lock::directory(repo_root);
    let mut entries = match tokio::fs::read_dir(&directory).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", directory.display()))
        }
    };
    let mut servers = Vec::new();
    while let Some(entry) = entries
        .next_entry()
        .await
        .with_context(|| format!("failed to read {}", directory.display()))?
    {
        servers.extend(
            entry
                .file_name()
                .to_str()
                .and_then(operation_lock::server_of_file),
        );
    }
    Ok(servers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn counted() -> (Arc<AtomicUsize>, LeaseHold) {
        let given_back = Arc::new(AtomicUsize::new(0));
        let counter = given_back.clone();
        let hold = LeaseHold::new("a lease", async move {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        });
        (given_back, hold)
    }

    async fn is_given_back(count: &AtomicUsize) -> bool {
        tokio::time::timeout(Duration::from_secs(10), async {
            while count.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .is_ok()
    }

    #[tokio::test]
    async fn dropped_work_gives_its_lease_back_once() {
        let (count, hold) = counted();
        let mut work = Box::pin(hold.clone().scope_forever());
        assert!(futures::poll!(work.as_mut()).is_pending());
        drop(hold);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(count.load(Ordering::SeqCst), 0, "the work still runs");

        drop(work);
        assert!(is_given_back(&count).await);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_lease_that_was_given_back_is_not_given_back_again() {
        let (count, hold) = counted();
        hold.forget();
        drop(hold);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    /// The change to the file system goes on after the work that asked for it
    /// was dropped, and until it is made the lease is not free.
    #[tokio::test]
    async fn a_step_under_way_holds_the_lease_until_it_is_done() {
        let (count, hold) = counted();
        let (entered, begun) = tokio::sync::oneshot::channel();
        let (go_on, wait) = std::sync::mpsc::channel::<()>();
        let work = tokio::spawn(async move {
            hold.scope(async {
                let held = current();
                tokio::task::spawn_blocking(move || {
                    let _held = held;
                    entered.send(()).unwrap();
                    wait.recv().ok();
                })
                .await
                .unwrap();
            })
            .await;
        });
        begun.await.unwrap();
        work.abort();
        assert!(work.await.unwrap_err().is_cancelled());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(count.load(Ordering::SeqCst), 0, "the step is still at work");

        go_on.send(()).unwrap();
        assert!(is_given_back(&count).await);
    }

    #[test]
    fn a_hold_can_go_without_a_runtime() {
        let (count, hold) = counted();
        drop(hold);
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    impl LeaseHold {
        async fn scope_forever(self) {
            self.scope(std::future::pending::<()>()).await;
        }
    }
}
