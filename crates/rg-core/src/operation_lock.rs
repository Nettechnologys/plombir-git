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
//!   lock until the last process that has the file open is gone. One started under
//!   several locks, by a merge that keeps the objects too, inherits them all.
//!   So does the git of a mirror with the lock of the clone it writes to
//!   ([`Subject::MirrorClone`]).
//! - **Some work goes on side by side.** Deleting a release or a package version
//!   moves bytes *under the name* of a repository, a change of the default branch
//!   writes `HEAD` there, and any number of such operations get along with each
//!   other, only not with one that takes the name away. They [`share`] the lock:
//!   together they keep out whoever asks for it alone, and the other way round.
//! - **Nobody waits.** A request that meets a held lock is refused, recovery
//!   comes back later. An import, which nobody sits in front of, asks again. The
//!   order is the account or organization first, then the repository, then the
//!   clone of its mirror.
//! - **But for an upload that has arrived.** Refusing it means sending all of it
//!   again, and a rename is over in a moment, so it asks for a while before it is
//!   refused ([`share_for_upload`]). It holds no lock on a repository meanwhile.
//!   A push is one too, until its refs are written.
//! - **And for the one that is held for a moment.** [`Subject::Bases`] covers a
//!   look at the database and one write, and is waited for ([`wait`]). It is
//!   taken after every other lock and never inside a database transaction.
//! - **And the one that everybody shares.** [`Subject::Objects`] is shared by
//!   whoever puts a ref on objects of a repository or stores an LFS object or a
//!   layer in it, and is for whoever deletes some to hold alone
//!   ([`crate::repo::objects`]). It is taken after the lock of a merge and before
//!   [`Subject::Bases`]. A merge from a fork then shares the locks of both
//!   repositories and of their objects, for the LFS objects it takes over. That
//!   is the other way round, and nobody waits in a circle for two reasons:
//!   whoever has a repository to itself never asks for the lock of a merge, and
//!   whoever is to have the objects alone takes them only if they are free that
//!   moment ([`take_if_free`]).
//! - **A pass of a mirror goes the other way round too.** It holds the clone
//!   ([`Subject::MirrorClone`]) to its end, and shares the lock of the repository
//!   for each LFS object it stores and that of the objects for its refs, waiting
//!   for both. Whoever deletes or moves the repository has it alone and asks for
//!   the clone then. Nobody waits in a circle because nobody ever waits for a
//!   clone: it is [`take`]n or refused, the repository is let go with the refusal,
//!   and the pass gets it. So the lock of a clone must not be waited for.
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
//! begins on it: a lock manager that has none for one server can have given it to
//! another. Whoever wants to share [`Subject::Objects`] is told to come back.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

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
    /// The worker of one import ([`crate::import::abandoned`]).
    Import(i64),
    /// Which branches of one repository open pull requests go into: whoever
    /// deletes a branch, and whoever opens a pull request, looks at both under
    /// it ([`wait`]).
    Bases(i64),
    /// The objects of one repository, git's, those of Git LFS and the layers of its
    /// images ([`crate::repo::objects`]).
    Objects(i64),
    /// The clone a mirror keeps of its upstream, by its repository: for a pass
    /// from its fetch to its end, and for whoever moves or deletes the clone,
    /// with the repository or without it ([`crate::mirror::service::take_clone`]).
    /// Never waited for.
    MirrorClone(i64),
}

impl Subject {
    pub(crate) fn path(self, repo_root: &Path) -> PathBuf {
        let name = match self {
            Self::Server(id) => format!("{SERVER_FILE}{id:016x}.lock"),
            Self::Repository(id) => format!("repository-{id}.lock"),
            Self::Account(id) => format!("account-{id}.lock"),
            Self::Organization(id) => format!("organization-{id}.lock"),
            Self::Merge(id) => format!("merge-{id}.lock"),
            Self::Pipeline(id) => format!("pipeline-{id}.lock"),
            Self::Import(id) => format!("import-{id}.lock"),
            Self::Bases(id) => format!("bases-{id}.lock"),
            Self::Objects(id) => format!("objects-{id}.lock"),
            Self::MirrorClone(id) => format!("mirror-clone-{id}.lock"),
        };
        repo_root.join(DIRECTORY).join(name)
    }

    fn busy(self) -> anyhow::Error {
        let message = match self {
            Self::Server(_) => "this server is running",
            Self::Repository(_) => {
                "this repository is being moved, deleted or imported into right now, or something \
                 in it is being deleted; wait for that to finish and try again"
            }
            Self::Account(_) => "this account is being deleted right now",
            Self::Organization(_) => "this organization is being deleted right now",
            Self::Merge(_) => "another merge attempt is already in progress",
            Self::Pipeline(_) => "this pipeline is being executed right now",
            Self::Import(_) => "this import is being worked on right now",
            Self::Bases(_) => {
                "branches of this repository are being deleted, or pull requests opened, right \
                 now; try again"
            }
            Self::Objects(_) => {
                "objects of this repository are being cleaned up right now; try again in a minute"
            }
            Self::MirrorClone(_) => "this mirror is being synced right now",
        };
        let refusal = match self {
            // Housekeeping of the server's own, not what somebody else asked for.
            Self::Objects(_) => crate::error::try_again(message),
            _ => crate::error::conflict(message),
        };
        refusal.context(Busy)
    }
}

/// Marks a refusal that says nothing but that somebody else is at work, or can be.
#[derive(Debug, thiserror::Error)]
#[error("another operation is under way")]
struct Busy;

/// Whether `error` comes from a lock that somebody else holds, or may hold, and
/// trying again later is all there is to do about it.
pub(crate) fn is_busy(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Busy>().is_some()
}

/// `error`, in the words of `refusal` if it comes from a lock that somebody else
/// holds.
pub(crate) fn refused_as(
    error: anyhow::Error,
    refusal: impl FnOnce() -> anyhow::Error,
) -> anyhow::Error {
    if is_busy(&error) {
        refusal().context(Busy)
    } else {
        error
    }
}

/// The refusal of an upload whose repository somebody has to themselves.
///
/// Not a [`Conflict`](crate::error::Conflict): package clients take a `409` for a
/// version that is published already, and some are told to go on then.
#[derive(Debug, thiserror::Error)]
#[error(
    "this repository is being renamed, moved, deleted or imported into right now; try again later"
)]
pub struct RepositoryInUse;

/// The right to work on one [`Subject`], given back when the last clone goes.
#[derive(Clone)]
pub struct OperationLock(Arc<Holding>);

struct Holding {
    subject: Subject,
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

/// How a lock is held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sharing {
    Alone,
    /// Beside everybody else who holds it like this.
    Together,
}

/// The lock files of what this process is working on, each with how many hold it
/// together. Nobody holds it together with others when that is nothing.
static AT_WORK: Mutex<BTreeMap<PathBuf, usize>> = Mutex::new(BTreeMap::new());

/// One holder of an entry of [`AT_WORK`], taken off it when dropped.
struct AtWork(PathBuf);

impl AtWork {
    /// Nothing when this process is at work on it already, unless both share it.
    fn begin(path: PathBuf, sharing: Sharing) -> Option<Self> {
        let mut at_work = AT_WORK.lock().unwrap_or_else(PoisonError::into_inner);
        let together = match (at_work.get(&path).copied(), sharing) {
            (None, Sharing::Alone) => 0,
            (None, Sharing::Together) => 1,
            (Some(together @ 1..), Sharing::Together) => together + 1,
            (Some(_), _) => return None,
        };
        at_work.insert(path.clone(), together);
        Some(Self(path))
    }
}

impl Drop for AtWork {
    fn drop(&mut self) {
        let mut at_work = AT_WORK.lock().unwrap_or_else(PoisonError::into_inner);
        match at_work.get_mut(&self.0) {
            Some(together) if *together > 1 => *together -= 1,
            _ => {
                at_work.remove(&self.0);
            }
        }
    }
}

impl OperationLock {
    fn new(subject: Subject, at_work: AtWork, file: Option<File>) -> Self {
        Self(Arc::new(Holding {
            subject,
            file: file.map(Arc::new),
            _at_work: at_work,
            _outer: held(),
        }))
    }

    /// Run `operation` under this lock. The processes it starts by itself have the
    /// file of the lock open, and that of every lock it was taken under, so they
    /// stay taken until those are done, should this one be killed. For a step that
    /// blocks see
    /// [`crate::blocking::change_repository`].
    ///
    /// It is put on the heap here. Such scopes are nested, and a future is as
    /// large as all it holds: without a break in between, a deletion does not fit
    /// the stack of a worker thread.
    pub fn scope<F: Future>(&self, operation: F) -> impl Future<Output = F::Output> + use<'_, F> {
        let operation = Box::pin(operation);
        let operation = rg_process::with_file_held_by_children(self.files(), operation);
        async move { HELD.scope(self.clone(), operation).await }
    }

    /// [`Self::scope`] for an `operation` of another crate that may be dropped before
    /// it is done. A step that blocks goes on then, and keeps the lock until it ends
    /// (`rg_process::run_blocking`).
    pub fn scope_with_steps<F: Future>(
        &self,
        operation: F,
    ) -> impl Future<Output = F::Output> + use<'_, F> {
        let steps = rg_process::work_lock::WorkLock::new(self.file(), self.clone());
        self.scope(steps.scope(operation))
    }

    /// The locked file, for a child process that is to hold the lock too should
    /// this one be killed. Nothing where the file system has no locks.
    pub fn file(&self) -> Option<Arc<File>> {
        self.0.file.clone()
    }

    /// This lock and those it was taken under, from the inside out.
    fn chain(&self) -> impl Iterator<Item = OperationLock> {
        std::iter::successors(Some(self.clone()), |lock| lock.0._outer.clone())
    }

    fn files(&self) -> Vec<Arc<File>> {
        self.chain().filter_map(|lock| lock.file()).collect()
    }
}

/// The lock the running operation works under, for a step that may outlive the
/// task that asked for it.
pub(crate) fn held() -> Option<OperationLock> {
    HELD.try_with(Clone::clone).ok()
}

/// The locks the running operation works under, the one it took last first.
fn all_held() -> impl Iterator<Item = OperationLock> {
    held().into_iter().flat_map(|lock| lock.chain())
}

/// The lock of `subject`, if the running operation works under it.
pub(crate) fn held_on(subject: Subject) -> Option<OperationLock> {
    all_held().find(|lock| lock.0.subject == subject)
}

/// The repository whose lock the running operation works under, provided that
/// other processes can ask about it.
pub(crate) fn held_repository() -> Option<i64> {
    all_held().find_map(|lock| match lock.0.subject {
        Subject::Repository(id) if lock.0.file.is_some() => Some(id),
        _ => None,
    })
}

/// How often this process holds the lock of `subject` beside others.
#[cfg(test)]
pub(crate) fn times_shared(repo_root: &Path, subject: Subject) -> usize {
    let at_work = AT_WORK.lock().unwrap_or_else(PoisonError::into_inner);
    let path = subject.path(repo_root);
    at_work.get(&path).copied().unwrap_or_default()
}

/// Whether the running operation holds the lock of `subject`, so that other
/// processes can ask about it. Without a file it only has this process's word
/// that nobody else is at work.
pub(crate) fn is_held(subject: Subject) -> bool {
    held_on(subject).is_some_and(|lock| lock.0.file.is_some())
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
    let place = LockPlace::of(repo_root, subject);
    let path = &place.path;
    let answer = lock_file(&place, Sharing::Alone).await;
    match answer.with_context(|| format!("failed to lock {}", path.display()))? {
        Answer::Locked(at_work, file) => Ok(Some(OperationLock::new(subject, at_work, Some(file)))),
        Answer::Busy => Ok(None),
        Answer::Unsupported(_, error) => {
            Err(anyhow::Error::new(error).context(format!("cannot lock {}", path.display())))
        }
        Answer::Failed(error) => Err(could_not_lock(path, error)),
    }
}

/// Take the lock of `subject` for an operation somebody asked for, or refuse it
/// as a conflict while another one is at work.
pub async fn take(repo_root: &Path, subject: Subject) -> anyhow::Result<OperationLock> {
    hold(repo_root, subject, Sharing::Alone)
        .await?
        .ok_or_else(|| subject.busy())
}

/// Hold the lock of `subject` beside others who share it, for an operation
/// somebody asked for, or refuse it as a conflict while one is at work that has
/// to be alone.
pub async fn share(repo_root: &Path, subject: Subject) -> anyhow::Result<OperationLock> {
    share_if_free(repo_root, subject)
        .await?
        .ok_or_else(|| subject.busy())
}

/// [`share`], for work that comes round again: nothing while somebody is at work
/// that has to be alone.
pub async fn share_if_free(
    repo_root: &Path,
    subject: Subject,
) -> anyhow::Result<Option<OperationLock>> {
    hold(repo_root, subject, Sharing::Together).await
}

/// [`take`], for a clean-up, which can come back later: nothing while somebody is
/// at work.
pub async fn take_if_free(
    repo_root: &Path,
    subject: Subject,
) -> anyhow::Result<Option<OperationLock>> {
    hold(repo_root, subject, Sharing::Alone).await
}

/// The lock of `subject`, or nothing if it is held in a way that excludes
/// `sharing`. Where there are no file locks the word of this process has to do.
async fn hold(
    repo_root: &Path,
    subject: Subject,
    sharing: Sharing,
) -> anyhow::Result<Option<OperationLock>> {
    hold_at(&LockPlace::of(repo_root, subject), subject, sharing).await
}

/// [`hold`], for whoever asks more than once.
async fn hold_at(
    place: &Arc<LockPlace>,
    subject: Subject,
    sharing: Sharing,
) -> anyhow::Result<Option<OperationLock>> {
    let path = &place.path;
    let answer = lock_file(place, sharing).await;
    match answer.map_err(|error| no_answer(path, subject, sharing, error))? {
        Answer::Locked(at_work, file) => Ok(Some(OperationLock::new(subject, at_work, Some(file)))),
        Answer::Busy => Ok(None),
        Answer::Unsupported(at_work, error) => {
            // Every push asks for the first two, every pass of a mirror for the
            // third. The server said it once, at its start.
            if matches!(
                (subject, sharing),
                (Subject::Repository(_), Sharing::Together)
                    | (Subject::Objects(_) | Subject::MirrorClone(_), _)
            ) {
                return Ok(Some(OperationLock::new(subject, at_work, None)));
            }
            tracing::warn!(
                path = %path.display(),
                %error,
                "the file system of the repository root has no file locks: run a single server on \
                 it, and no command that moves or deletes repositories, accounts or organizations \
                 beside it. If the server dies during this operation, recovery does not finish it"
            );
            Ok(Some(OperationLock::new(subject, at_work, None)))
        }
        Answer::Failed(error) => Err(no_answer(path, subject, sharing, error)),
    }
}

fn could_not_lock(path: &Path, error: io::Error) -> anyhow::Error {
    anyhow::Error::new(error).context(format!("failed to lock {}", path.display()))
}

/// [`could_not_lock`], in words for whoever writes to a repository or merges: they
/// ask for one of these locks before anything else, and it can be there again by
/// the next time.
fn no_answer(path: &Path, subject: Subject, sharing: Sharing, error: io::Error) -> anyhow::Error {
    let error = could_not_lock(path, error);
    let what = match (subject, sharing) {
        (Subject::Objects(_), Sharing::Together) => "the objects of this repository",
        (Subject::Repository(_), Sharing::Together) => "this repository",
        (Subject::Merge(_), Sharing::Alone) => "this pull request",
        _ => return error,
    };
    tracing::warn!(
        error = %format!("{error:#}"),
        "nothing is written to a repository, and nothing merged, whose lock cannot be asked for"
    );
    let refusal = crate::error::TryAgain {
        message: format!("{what} could not be locked right now; try again in a minute"),
    };
    error.context(refusal).context(Busy)
}

/// How long [`wait`] and [`share_for_upload`] ask for a lock.
const PATIENCE: std::time::Duration = std::time::Duration::from_secs(10);

/// How often whoever waits for a lock asks for it. Work that has it for long and lets
/// others go on in between has to leave it free for longer than this: the removal of
/// unused LFS objects and of layers of images, with [`Subject::Objects`].
pub const ASKS_EVERY: std::time::Duration = std::time::Duration::from_millis(10);

/// [`take`], for a lock nobody holds longer than one write: asks again until it
/// is free, and refuses only when it stays taken.
pub(crate) async fn wait(repo_root: &Path, subject: Subject) -> anyhow::Result<OperationLock> {
    ask_again(repo_root, subject, Sharing::Alone, PATIENCE).await
}

/// [`share`], but wait up to `patience` for whoever has to be alone.
pub(crate) async fn wait_to_share(
    repo_root: &Path,
    subject: Subject,
    patience: std::time::Duration,
) -> anyhow::Result<OperationLock> {
    ask_again(repo_root, subject, Sharing::Together, patience).await
}

/// [`share`] the lock of a repository for an upload that has arrived. Asks again
/// for a while, and then refuses it as [`RepositoryInUse`].
pub(crate) async fn share_for_upload(
    repo_root: &Path,
    repo_id: i64,
) -> anyhow::Result<OperationLock> {
    let shared = wait_to_share(repo_root, Subject::Repository(repo_id), PATIENCE).await;
    shared.map_err(|error| {
        if is_busy(&error) && !error.is::<io::Error>() {
            anyhow::Error::new(Busy).context(RepositoryInUse)
        } else {
            error
        }
    })
}

/// Ask for the lock of `subject` until it is free, or somebody has held it for
/// `patience`. Nobody waits for a lock that could not be asked for.
///
/// Those who share a repository can be many, all who read a public one, and wait for a
/// rename or a transfer, which keeps the lock until it is done. They ask less and less
/// often. Everybody else asks every [`ASKS_EVERY`].
async fn ask_again(
    repo_root: &Path,
    subject: Subject,
    sharing: Sharing,
    patience: std::time::Duration,
) -> anyhow::Result<OperationLock> {
    const LONGEST: std::time::Duration = std::time::Duration::from_millis(100);

    let place = LockPlace::of(repo_root, subject);
    let until = tokio::time::Instant::now() + patience;
    let readers = matches!(
        (subject, sharing),
        (Subject::Repository(_), Sharing::Together)
    );
    let mut pause = ASKS_EVERY;
    loop {
        if let Some(lock) = hold_at(&place, subject, sharing).await? {
            return Ok(lock);
        }
        if tokio::time::Instant::now() >= until {
            return Err(subject.busy());
        }
        tokio::time::sleep(pause).await;
        if readers {
            pause = (pause * 2).min(LONGEST);
        }
    }
}

/// Rename a file or directory as a step of the running operation.
pub async fn rename(from: &Path, to: &Path) -> io::Result<()> {
    let (from, to) = (from.to_path_buf(), to.to_path_buf());
    step(move || std::fs::rename(from, to)).await
}

/// Delete a directory with all it holds as a step of the running operation.
pub(crate) async fn remove_dir_all(path: &Path) -> io::Result<()> {
    let path = path.to_path_buf();
    step(move || std::fs::remove_dir_all(path)).await
}

/// Delete a file as a step of the running operation.
pub async fn remove_file(path: &Path) -> io::Result<()> {
    let path = path.to_path_buf();
    step(move || std::fs::remove_file(path)).await
}

/// Make one change to the file system.
///
/// The thread that makes it holds the operation's lock, the leases it runs under
/// and the work it is a part of ([`crate::storage_work`]) until it is done,
/// whatever becomes of the task that asked for it.
async fn step(change: impl FnOnce() -> io::Result<()> + Send + 'static) -> io::Result<()> {
    let held = held();
    let leases = crate::lease::current();
    let work = crate::storage_work::current();
    tokio::task::spawn_blocking(move || {
        let changed = change();
        drop((held, leases, work));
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
    /// Nobody else in this process has it, and the file system did not say
    /// whether another one does.
    Failed(io::Error),
}

/// Where the file of a lock is.
struct LockPlace {
    path: PathBuf,
    /// One name for the file, however the repository root was spelled. Known once
    /// somebody has asked for the lock.
    name: OnceLock<PathBuf>,
}

impl LockPlace {
    fn of(repo_root: &Path, subject: Subject) -> Arc<Self> {
        Arc::new(Self {
            path: subject.path(repo_root),
            name: OnceLock::new(),
        })
    }

    /// This blocks, and creates the directory of the file.
    fn find_name(&self) -> io::Result<PathBuf> {
        let (Some(directory), Some(name)) = (self.path.parent(), self.path.file_name()) else {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        };
        std::fs::create_dir_all(directory)?;
        let name = directory.canonicalize()?.join(name);
        Ok(self.name.get_or_init(|| name).clone())
    }
}

/// Open the file at `place`, creating it, and lock it without waiting.
///
/// Whoever asks again hears that somebody in this process still has it from a list, and
/// the file system is not asked.
async fn lock_file(place: &Arc<LockPlace>, sharing: Sharing) -> io::Result<Answer> {
    let mut begun = None;
    if let Some(name) = place.name.get() {
        begun = AtWork::begin(name.clone(), sharing);
        if begun.is_none() {
            return Ok(Answer::Busy);
        }
    }
    let place = Arc::clone(place);
    tokio::task::spawn_blocking(move || {
        let at_work = match begun {
            Some(at_work) => at_work,
            None => match AtWork::begin(place.find_name()?, sharing) {
                Some(at_work) => at_work,
                None => return Ok(Answer::Busy),
            },
        };
        let path = &place.path;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        match try_lock(&file, path, sharing) {
            Ok(()) => Ok(Answer::Locked(at_work, file)),
            Err(TryLockError::WouldBlock) => Ok(Answer::Busy),
            Err(TryLockError::Error(error)) if locks_are_unsupported(&error) => {
                Ok(Answer::Unsupported(at_work, error))
            }
            Err(TryLockError::Error(error)) => Ok(Answer::Failed(error)),
        }
    })
    .await
    .map_err(io::Error::other)?
}

/// Ask the system for the lock on `file`, which was opened at `path`.
#[cfg(not(all(test, unix)))]
fn try_lock(file: &File, _path: &Path, sharing: Sharing) -> Result<(), TryLockError> {
    ask_the_system(file, sharing)
}

/// The same, unless a test has planned another answer.
#[cfg(all(test, unix))]
fn try_lock(file: &File, path: &Path, sharing: Sharing) -> Result<(), TryLockError> {
    match faults::answer(path) {
        Some(error) => Err(TryLockError::Error(error)),
        None => ask_the_system(file, sharing),
    }
}

fn ask_the_system(file: &File, sharing: Sharing) -> Result<(), TryLockError> {
    match sharing {
        Sharing::Alone => file.try_lock(),
        Sharing::Together => file.try_lock_shared(),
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

    /// Between two processes it is the file that decides, within one the list
    /// does, and both have to say the same.
    #[tokio::test]
    async fn those_who_share_a_lock_keep_out_only_who_wants_it_alone() {
        let root = tempfile::tempdir().unwrap();
        let first = share(root.path(), REPOSITORY).await.unwrap();
        let second = share(root.path(), REPOSITORY).await.unwrap();
        // As another process would see it.
        let other = File::open(REPOSITORY.path(root.path())).unwrap();
        for held in [first, second] {
            assert!(is_busy(&take(root.path(), REPOSITORY).await.err().unwrap()));
            assert!(!is_free(root.path(), REPOSITORY).await);
            assert!(matches!(other.try_lock(), Err(TryLockError::WouldBlock)));
            other.try_lock_shared().unwrap();
            other.unlock().unwrap();
            drop(held);
        }

        let alone = take(root.path(), REPOSITORY).await.unwrap();
        assert!(share_if_free(root.path(), REPOSITORY)
            .await
            .unwrap()
            .is_none());
        assert!(is_busy(
            &share(root.path(), REPOSITORY).await.err().unwrap()
        ));
        drop(alone);
        assert!(share_if_free(root.path(), REPOSITORY)
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn a_part_of_an_operation_holds_the_whole() {
        let root = tempfile::tempdir().unwrap();
        let account = Subject::Account(5);
        let whole = take(root.path(), account).await.unwrap();
        assert!(!is_held(account));
        let part = whole
            .scope(async {
                assert!(is_held(account));
                assert!(!is_held(REPOSITORY));
                take(root.path(), REPOSITORY).await.unwrap()
            })
            .await;

        drop(whole);
        assert!(!is_free(root.path(), account).await);
        drop(part);
        assert!(is_free(root.path(), account).await);
        assert!(is_free(root.path(), REPOSITORY).await);
    }

    #[tokio::test]
    async fn an_upload_waits_for_a_rename_to_end() {
        let root = tempfile::tempdir().unwrap();
        let renaming = take(root.path(), REPOSITORY).await.unwrap();
        let upload = share_for_upload(root.path(), 12);
        tokio::pin!(upload);
        let early = tokio::time::timeout(std::time::Duration::from_millis(100), &mut upload);
        assert!(early.await.is_err(), "it is not refused at once");
        drop(renaming);
        upload.await.unwrap();
    }

    /// Many can wait for one rename, and none of them has the file system look for the
    /// place of the lock again each time.
    #[tokio::test]
    async fn whoever_waits_looks_for_the_place_of_the_lock_once() {
        let root = tempfile::tempdir().unwrap();
        let place = LockPlace::of(root.path(), REPOSITORY);
        let ask = || hold_at(&place, REPOSITORY, Sharing::Together);
        let renaming = take(root.path(), REPOSITORY).await.unwrap();
        assert!(ask().await.unwrap().is_none());

        let (locks, aside) = (directory(root.path()), root.path().join("aside"));
        std::fs::rename(&locks, &aside).unwrap();
        assert!(ask().await.unwrap().is_none());
        assert!(!locks.exists(), "it was looked for again");
        std::fs::rename(&aside, &locks).unwrap();

        // In another process.
        drop(renaming);
        let other = File::open(REPOSITORY.path(root.path())).unwrap();
        other.try_lock().unwrap();
        assert!(ask().await.unwrap().is_none());
        other.unlock().unwrap();
        let shared = ask().await.unwrap().expect("nobody has it");
        assert!(ask().await.unwrap().is_some(), "it is shared");
        assert!(!is_free(root.path(), REPOSITORY).await);
        drop(shared);
        assert!(is_free(root.path(), REPOSITORY).await);
    }

    /// A clean-up leaves the lock free for a moment only. Whoever has waited for a while
    /// by then is not to miss it.
    #[tokio::test(start_paused = true)]
    async fn whoever_waits_for_the_objects_gets_them_in_a_short_break() {
        let root = tempfile::tempdir().unwrap();
        let objects = Subject::Objects(12);
        let cleaning = take(root.path(), objects).await.unwrap();
        let waiting = tokio::spawn({
            let root = root.path().to_path_buf();
            async move { wait_to_share(&root, objects, PATIENCE).await }
        });
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        assert!(!waiting.is_finished());
        drop(cleaning);
        tokio::time::sleep(ASKS_EVERY * 2).await;
        assert!(waiting.is_finished(), "the break was missed");
        waiting.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn an_upload_is_refused_as_something_to_try_again_and_not_as_a_conflict() {
        let root = tempfile::tempdir().unwrap();
        let _deleting = take(root.path(), REPOSITORY).await.unwrap();
        let refused = share_for_upload(root.path(), 12).await.err().unwrap();
        assert!(is_busy(&refused));
        assert!(refused.downcast_ref::<RepositoryInUse>().is_some());
        assert!(refused.downcast_ref::<crate::error::Conflict>().is_none());
    }

    #[tokio::test]
    async fn an_operation_finds_every_lock_it_works_under() {
        let root = tempfile::tempdir().unwrap();
        assert!(held_on(REPOSITORY).is_none());
        let repository = take(root.path(), REPOSITORY).await.unwrap();
        let inside = async {
            let merge = take(root.path(), Subject::Merge(3)).await.unwrap();
            let inside = async {
                assert!(held_on(REPOSITORY).is_some());
                assert!(held_on(Subject::Merge(3)).is_some());
                assert!(held_on(Subject::Repository(13)).is_none());
                assert_eq!(held_repository(), Some(12));
            };
            merge.scope(inside).await;
        };
        repository.scope(inside).await;
        assert_eq!(held_repository(), None);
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

    /// One panic must not leave every repository in use until a restart.
    #[tokio::test]
    async fn a_panic_under_the_lock_does_not_stop_the_operations_after_it() {
        let root = tempfile::tempdir().unwrap();
        crate::test_support::poison(&AT_WORK);
        drop(take(root.path(), REPOSITORY).await.unwrap());
        assert!(is_free(root.path(), REPOSITORY).await);
    }
}
