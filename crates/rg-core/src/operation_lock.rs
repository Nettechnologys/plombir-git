//! Who may move the bytes of a repository right now.
//!
//! Deleting or moving a repository, and deleting the account or organization it
//! belongs to, renames directories and writes rows in two stores that share no
//! transaction. Recovery finishes such an operation when the process running it
//! died, and the one thing it may never do is finish one that is still running:
//! both would then move the same bytes, each against a row the other is about to
//! change. Neither the age of a journal entry nor a lease in the database tells
//! the two apart. A process that was paused between its last look at a lease and
//! its next `rename` still makes that `rename`, however long ago somebody else
//! took the lease over.
//!
//! An OS file lock does. It belongs to the process, so a paused one keeps it and
//! a dead one loses it, and whoever holds it knows that nobody else is at work.
//! Every operation holds the lock of what it works on from before its first
//! journal entry or claim until its last one is dropped, and recovery works only
//! under a lock it took without waiting.
//!
//! - **The files stay.** A lock is on an inode: were the file deleted, two
//!   processes could each lock a file of the same name. The exception is the
//!   file of a server that is gone, whose name nobody uses again.
//! - **Within one process** two holders exclude each other as well, and that does
//!   not take a file: the process keeps a list of what it is working on.
//! - **A step outlives its caller.** Aborting a task does not stop a change
//!   already handed to a blocking thread, so [`rename`] and its neighbours, and
//!   [`crate::blocking::change_repository`] for what git writes, take the lock
//!   along and it is free only when that thread is done. A repository's
//!   lock taken while deleting an account holds the account's in the same way.
//! - **A process outlives its server.** The shell of a CI job is not killed with
//!   the server that started it, and it is still at work. It inherits the file
//!   of its pipeline's lock ([`OperationLock::file`]), and the system keeps a
//!   lock until the last process that has the file open is gone.
//! - **Nobody waits.** A request that meets a held lock is refused, recovery
//!   comes back later. An import, which nobody sits in front of, asks again. The order is the account or organization first, then the
//!   repository.
//!
//! # What this rests on
//!
//! All servers of one database share one repository root, and file locks on it
//! work between their hosts. That holds for a local disk. It has to be checked
//! for a network file system, and a lock that was granted proves nothing there:
//! NFS mounted with `nolock` or `local_lock=flock` grants it to every host, and
//! an NFSv4 client that lost its connection can lose its locks without being
//! told. On such a mount only one server may run.
//!
//! A process that is alive but stuck keeps its lock for as long as it lives, and
//! what it was working on stays closed to everybody else until it is stopped.
//! That is the price of never taking a repository from under a running server.
//!
//! Where locks are not supported at all, only one server may run, and no command
//! that moves or deletes anything beside it. That server still keeps its own
//! operations apart by its list, so they go on there, and say in their journal
//! entries that no lock speaks for them. Recovery has nothing to go by and changes
//! nothing; what an interrupted operation left is settled by the next one on the
//! same repository. Any other failure to lock is no answer at all, and nothing
//! begins on it.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions, TryLockError};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::Context as _;

/// Where the lock files are, under the repository root. A leading dot is a name
/// no account, organization or blob key can have.
const DIRECTORY: &str = ".locks";

/// What the lock file of a running server is called, before its number.
const SERVER_FILE: &str = "server-";

tokio::task_local! {
    /// The lock the running operation works under.
    static HELD: OperationLock;
}

/// What one operation has to itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Subject {
    /// A running server, by a number of its own ([`crate::lease`]).
    Server(i64),
    Repository(i64),
    Account(i64),
    Organization(i64),
    /// The merge of one pull request.
    Merge(i64),
    /// The embedded runner's execution of one pipeline, with its workspace.
    Pipeline(i64),
}

impl Subject {
    fn path(self, repo_root: &Path) -> PathBuf {
        let name = match self {
            Self::Server(id) => format!("{SERVER_FILE}{id:016x}.lock"),
            Self::Repository(id) => format!("repository-{id}.lock"),
            Self::Account(id) => format!("account-{id}.lock"),
            Self::Organization(id) => format!("organization-{id}.lock"),
            Self::Merge(id) => format!("merge-{id}.lock"),
            Self::Pipeline(id) => format!("pipeline-{id}.lock"),
        };
        repo_root.join(DIRECTORY).join(name)
    }

    fn busy(self) -> anyhow::Error {
        let refusal = crate::error::conflict(match self {
            Self::Server(_) => "this server is running",
            Self::Repository(_) => {
                "this repository is being moved, deleted or imported into right now; wait for that \
                 to finish and try again"
            }
            Self::Account(_) => "this account is being deleted right now",
            Self::Organization(_) => "this organization is being deleted right now",
            Self::Merge(_) => "another merge attempt is already in progress",
            Self::Pipeline(_) => "this pipeline is being executed right now",
        });
        refusal.context(Busy)
    }
}

/// Marks a refusal that says nothing but that somebody else is at work.
#[derive(Debug, thiserror::Error)]
#[error("another operation is under way")]
struct Busy;

/// Whether `error` comes from a lock that somebody else holds, and trying again
/// later is all there is to do about it.
pub(crate) fn is_busy(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Busy>().is_some()
}

/// The right to work on one [`Subject`], given back when the last clone goes.
#[derive(Clone)]
pub struct OperationLock(Arc<Holding>);

struct Holding {
    /// Nothing where the file system has no locks.
    file: Option<Arc<File>>,
    /// Given back after the file, or the next one here could meet its lock.
    _at_work: AtWork,
    /// The lock of the operation this one is a part of.
    _outer: Option<OperationLock>,
}

impl Drop for Holding {
    /// Say that the work is done, rather than let the last descriptor say it: a
    /// process that inherited one and got away from its job would go on holding
    /// what nobody is working on.
    fn drop(&mut self) {
        if let Some(Err(error)) = self.file.as_ref().map(|file| file.unlock()) {
            tracing::warn!(%error, "a lock could not be given back; it goes with the last process that has its file open");
        }
    }
}

/// The lock files of what this process is working on.
static AT_WORK: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// One entry of [`AT_WORK`], taken off it when dropped.
struct AtWork(PathBuf);

impl AtWork {
    /// Nothing when this process is at work on it already.
    fn begin(path: PathBuf) -> Option<Self> {
        let mut at_work = AT_WORK.lock().unwrap_or_else(PoisonError::into_inner);
        at_work.insert(path.clone()).then(|| Self(path))
    }
}

impl Drop for AtWork {
    fn drop(&mut self) {
        AT_WORK
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.0);
    }
}

impl OperationLock {
    fn new(at_work: AtWork, file: Option<File>) -> Self {
        Self(Arc::new(Holding {
            file: file.map(Arc::new),
            _at_work: at_work,
            _outer: held(),
        }))
    }

    /// Run `operation` under this lock.
    ///
    /// It is put on the heap here. Such scopes are nested, and a future is as
    /// large as all it holds: without a break in between, a deletion does not fit
    /// the stack of a worker thread.
    pub fn scope<F: Future>(&self, operation: F) -> impl Future<Output = F::Output> + use<'_, F> {
        let operation = Box::pin(operation);
        async move { HELD.scope(self.clone(), operation).await }
    }

    /// The locked file, for a child process that is to hold the lock too should
    /// this one be killed. Nothing where the file system has no locks.
    pub fn file(&self) -> Option<Arc<File>> {
        self.0.file.clone()
    }
}

/// The lock the running operation works under, for a step that may outlive the
/// task that asked for it.
pub(crate) fn held() -> Option<OperationLock> {
    HELD.try_with(Clone::clone).ok()
}

/// Whether the running operation holds a lock that other processes can ask about.
/// Without one it only has this process's word that nobody else is at work.
pub(crate) fn is_held() -> bool {
    HELD.try_with(|held| held.0.file.is_some()).unwrap_or(false)
}

/// Whether an operation of a version that takes these locks ever worked on
/// `subject`. Older versions leave no file, so a free lock says nothing of them.
pub(crate) fn is_known(repo_root: &Path, subject: Subject) -> bool {
    subject.path(repo_root).exists()
}

/// Where the lock files of `repo_root` are.
pub(crate) fn directory(repo_root: &Path) -> PathBuf {
    repo_root.join(DIRECTORY)
}

/// The server whose lock file is called `name`, if it is one's.
pub(crate) fn server_of_file(name: &str) -> Option<i64> {
    let number = name.strip_prefix(SERVER_FILE)?.strip_suffix(".lock")?;
    i64::from_str_radix(number, 16).ok()
}

/// Delete the lock file of a server that is gone, whose lock is `held`.
///
/// The only lock file that goes. Another server never takes the same number, so
/// nobody can come to lock a second file of this name.
pub(crate) async fn remove_server_file(repo_root: &Path, server: i64, held: OperationLock) {
    let path = Subject::Server(server).path(repo_root);
    if let Err(error) = tokio::fs::remove_file(&path).await {
        tracing::warn!(
            path = %path.display(),
            %error,
            "the lock file of a server that is gone could not be deleted"
        );
    }
    drop(held);
}

/// Take the lock of `subject` if nobody holds it.
///
/// An error is not an answer, and neither is a file system without locks:
/// whoever asked in order to repair something has to leave it alone.
pub(crate) async fn attempt(
    repo_root: &Path,
    subject: Subject,
) -> anyhow::Result<Option<OperationLock>> {
    let path = subject.path(repo_root);
    let answer = lock_file(path.clone()).await;
    match answer.with_context(|| format!("failed to lock {}", path.display()))? {
        Answer::Locked(at_work, file) => Ok(Some(OperationLock::new(at_work, Some(file)))),
        Answer::Busy => Ok(None),
        Answer::Unsupported(_, error) => {
            Err(anyhow::Error::new(error).context(format!("cannot lock {}", path.display())))
        }
    }
}

/// Take the lock of `subject` for an operation somebody asked for, or refuse it
/// as a conflict while another one is at work.
pub async fn take(repo_root: &Path, subject: Subject) -> anyhow::Result<OperationLock> {
    let path = subject.path(repo_root);
    let answer = lock_file(path.clone()).await;
    match answer.with_context(|| format!("failed to lock {}", path.display()))? {
        Answer::Locked(at_work, file) => Ok(OperationLock::new(at_work, Some(file))),
        Answer::Busy => Err(subject.busy()),
        Answer::Unsupported(at_work, error) => {
            tracing::warn!(
                path = %path.display(),
                %error,
                "the file system of the repository root has no file locks: run a single server on \
                 it, and no command that moves or deletes repositories, accounts or organizations \
                 beside it. If the server dies during this operation, recovery does not finish it"
            );
            Ok(OperationLock::new(at_work, None))
        }
    }
}

/// Rename a file or directory as a step of the running operation.
pub(crate) async fn rename(from: &Path, to: &Path) -> io::Result<()> {
    let (from, to) = (from.to_path_buf(), to.to_path_buf());
    step(move || std::fs::rename(from, to)).await
}

/// Delete a directory with all it holds as a step of the running operation.
pub(crate) async fn remove_dir_all(path: &Path) -> io::Result<()> {
    let path = path.to_path_buf();
    step(move || std::fs::remove_dir_all(path)).await
}

/// Delete a file as a step of the running operation.
pub(crate) async fn remove_file(path: &Path) -> io::Result<()> {
    let path = path.to_path_buf();
    step(move || std::fs::remove_file(path)).await
}

/// Make one change to the file system.
///
/// The thread that makes it holds the operation's lock, and the leases it runs
/// under, until it is done, whatever becomes of the task that asked for it.
async fn step(change: impl FnOnce() -> io::Result<()> + Send + 'static) -> io::Result<()> {
    let held = held();
    let leases = crate::lease::current();
    tokio::task::spawn_blocking(move || {
        let changed = change();
        drop((held, leases));
        changed
    })
    .await
    .map_err(io::Error::other)?
}

/// What came of asking for a lock.
enum Answer {
    Locked(AtWork, File),
    /// Somebody else has it, in this process or in another one.
    Busy,
    /// Nobody else in this process has it, and the file system knows no locks.
    Unsupported(AtWork, io::Error),
}

/// Open the file at `path`, creating it, and lock it without waiting.
async fn lock_file(path: PathBuf) -> io::Result<Answer> {
    tokio::task::spawn_blocking(move || {
        let (Some(directory), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        };
        std::fs::create_dir_all(directory)?;
        // One name for the file, however the repository root was spelled.
        let Some(at_work) = AtWork::begin(directory.canonicalize()?.join(name)) else {
            return Ok(Answer::Busy);
        };
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        match try_lock(&file, &path) {
            Ok(()) => Ok(Answer::Locked(at_work, file)),
            Err(TryLockError::WouldBlock) => Ok(Answer::Busy),
            Err(TryLockError::Error(error)) if locks_are_unsupported(&error) => {
                Ok(Answer::Unsupported(at_work, error))
            }
            Err(TryLockError::Error(error)) => Err(error),
        }
    })
    .await
    .map_err(io::Error::other)?
}

/// Ask the system for the lock on `file`, which was opened at `path`.
#[cfg(not(all(test, unix)))]
fn try_lock(file: &File, _path: &Path) -> Result<(), TryLockError> {
    file.try_lock()
}

/// The same, unless a test has planned another answer.
#[cfg(all(test, unix))]
fn try_lock(file: &File, path: &Path) -> Result<(), TryLockError> {
    match faults::answer(path) {
        Some(error) => Err(TryLockError::Error(error)),
        None => file.try_lock(),
    }
}

/// What the system answers instead of locking. No file system at hand gives
/// these answers when asked to.
#[cfg(all(test, unix))]
pub(crate) mod faults {
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    struct Fault {
        root: PathBuf,
        errno: i32,
        /// Whether only the next request gets it.
        once: bool,
    }

    static PLANNED: Mutex<Vec<Fault>> = Mutex::new(Vec::new());

    /// Answer every request for a lock under `root` with `errno`.
    pub(crate) fn refuse(root: &Path, errno: i32) {
        plan(root, errno, false);
    }

    /// Answer the next request for a lock under `root` with `errno`.
    pub(crate) fn refuse_once(root: &Path, errno: i32) {
        plan(root, errno, true);
    }

    /// Lock under `root` again.
    pub(crate) fn clear(root: &Path) {
        PLANNED.lock().unwrap().retain(|fault| fault.root != root);
    }

    fn plan(root: &Path, errno: i32, once: bool) {
        clear(root);
        PLANNED.lock().unwrap().push(Fault {
            root: root.to_path_buf(),
            errno,
            once,
        });
    }

    pub(super) fn answer(path: &Path) -> Option<io::Error> {
        let mut planned = PLANNED.lock().unwrap();
        let at = planned
            .iter()
            .position(|fault| path.starts_with(&fault.root))?;
        let errno = planned[at].errno;
        if planned[at].once {
            planned.remove(at);
        }
        Some(io::Error::from_raw_os_error(errno))
    }
}

/// Whether an error says that this file system never locks, as opposed to not
/// having managed to this time.
///
/// `ENOLCK` is not among them. Linux answers it when it is out of memory for
/// locks, and an NFS client when the lock manager of its server is not there:
/// either can be over by the next request, which would then be given the lock of
/// an operation that went on without one.
fn locks_are_unsupported(error: &io::Error) -> bool {
    #[cfg(unix)]
    const NEVER: [i32; 3] = [libc::ENOTSUP, libc::EOPNOTSUPP, libc::ENOSYS];
    #[cfg(not(unix))]
    const NEVER: [i32; 0] = [];

    // The kind is what the standard library answers for a system it knows to
    // have no such call.
    error.kind() == io::ErrorKind::Unsupported
        || error
            .raw_os_error()
            .is_some_and(|code| NEVER.contains(&code))
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPOSITORY: Subject = Subject::Repository(12);

    async fn is_free(root: &Path, subject: Subject) -> bool {
        attempt(root, subject).await.unwrap().is_some()
    }

    #[tokio::test]
    async fn one_holder_at_a_time_even_within_one_process() {
        let root = tempfile::tempdir().unwrap();
        assert!(!is_known(root.path(), REPOSITORY));
        let held = take(root.path(), REPOSITORY).await.unwrap();

        assert!(!is_free(root.path(), REPOSITORY).await);
        let refused = take(root.path(), REPOSITORY).await.err().unwrap();
        assert!(is_busy(&refused));
        assert!(refused.downcast_ref::<crate::error::Conflict>().is_some());
        assert!(is_free(root.path(), Subject::Repository(13)).await);
        assert!(is_free(root.path(), Subject::Account(12)).await);

        drop(held);
        assert!(is_free(root.path(), REPOSITORY).await);
        assert!(is_known(root.path(), REPOSITORY), "the lock file stays");
    }

    #[tokio::test]
    async fn a_part_of_an_operation_holds_the_whole() {
        let root = tempfile::tempdir().unwrap();
        let account = Subject::Account(5);
        let whole = take(root.path(), account).await.unwrap();
        assert!(!is_held());
        let part = whole
            .scope(async {
                assert!(is_held());
                take(root.path(), REPOSITORY).await.unwrap()
            })
            .await;

        drop(whole);
        assert!(!is_free(root.path(), account).await);
        drop(part);
        assert!(is_free(root.path(), account).await);
        assert!(is_free(root.path(), REPOSITORY).await);
    }

    /// The blocking pool is full, so the rename waits in its queue while the
    /// task that asked for it is aborted. It is still going to run.
    #[test]
    fn a_rename_already_asked_for_keeps_the_lock_after_its_task_is_gone() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let root = tempfile::tempdir().unwrap();
            let (from, to) = (root.path().join("from"), root.path().join("to"));
            std::fs::create_dir(&from).unwrap();
            let lock = take(root.path(), REPOSITORY).await.unwrap();

            let (release, wait) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || wait.recv());
            let task = tokio::spawn({
                let (from, to) = (from.clone(), to.clone());
                async move { lock.scope(rename(&from, &to)).await }
            });
            tokio::task::yield_now().await;
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());

            // Asked without the pool, which has no thread to spare.
            let file = File::open(REPOSITORY.path(root.path())).unwrap();
            assert!(
                matches!(file.try_lock(), Err(TryLockError::WouldBlock)),
                "the lock was free with a rename still to come"
            );
            assert!(from.exists());

            release.send(()).unwrap();
            blocker.await.unwrap().unwrap();
            // The pool has one thread, so this runs after the rename.
            tokio::task::spawn_blocking(|| ()).await.unwrap();
            assert!(to.exists());
            assert!(file.try_lock().is_ok(), "nobody is left to hold the lock");
        });
    }

    /// Without file locks this process still keeps its own operations apart, and
    /// a change it cannot call back counts as one for as long as it runs.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_change_under_way_keeps_its_subject_where_there_are_no_file_locks() {
        let root = tempfile::tempdir().unwrap();
        faults::refuse(root.path(), libc::EOPNOTSUPP);
        let account = take(root.path(), Subject::Account(5)).await.unwrap();
        let lock = account
            .scope(async { take(root.path(), REPOSITORY).await.unwrap() })
            .await;
        drop(account);

        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (began, begun) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            lock.scope(step(move || {
                began.send(()).unwrap();
                wait.recv().map_err(io::Error::other)
            }))
            .await
        });
        begun.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());

        for subject in [REPOSITORY, Subject::Account(5)] {
            let refused = take(root.path(), subject).await.err();
            assert!(
                refused.is_some_and(|error| is_busy(&error)),
                "{subject:?} was given away with a change to it under way"
            );
        }

        release.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            while take(root.path(), REPOSITORY).await.is_err() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("it is free once the change is made");
    }

    /// What a killed server leaves behind: a descriptor of the lock's file in a
    /// process it started. Ended in order, the operation takes it back.
    #[tokio::test]
    async fn an_inherited_file_does_not_outlast_an_operation_that_ended() {
        let root = tempfile::tempdir().unwrap();
        let subject = Subject::Pipeline(3);
        let held = take(root.path(), subject).await.unwrap();
        // As in a child: another descriptor of the same open file.
        let inherited = held.file().unwrap().try_clone().unwrap();
        assert!(!is_free(root.path(), subject).await);

        drop(held);
        assert!(is_free(root.path(), subject).await);
        drop(inherited);
    }

    /// Set in the process that [`a_killed_process_gives_up_its_lock`] kills.
    const VICTIM_ROOT: &str = "PLOMBIR_TEST_LOCK_VICTIM_ROOT";

    /// A paused process keeps its lock for as long as it is paused, and a killed
    /// one, which runs no destructor, loses it.
    #[tokio::test]
    async fn a_killed_process_gives_up_its_lock() {
        if let Some(root) = std::env::var_os(VICTIM_ROOT) {
            let root = PathBuf::from(root);
            let _held = take(&root, REPOSITORY).await.unwrap();
            std::fs::write(root.join("ready"), b"").unwrap();
            std::future::pending::<()>().await;
        }

        let root = tempfile::tempdir().unwrap();
        let mut victim = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "operation_lock::tests::a_killed_process_gives_up_its_lock",
            ])
            .env(VICTIM_ROOT, root.path())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let ready = root.path().join("ready");
        let came_up = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            while !ready.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await;
        let busy = !is_free(root.path(), REPOSITORY).await;
        victim.kill().unwrap();
        victim.wait().unwrap();

        came_up.expect("the other process took the lock");
        assert!(busy, "two processes held one lock");
        assert!(is_free(root.path(), REPOSITORY).await);
    }
}
