//! Reading the git directory of a repository that may be renamed meanwhile.
//!
//! A directory is found by the name of its repository, and the name can pass to another
//! one while a request is served. No lock keeps it: a repository that is always being
//! cloned could never be renamed. Instead the directory is opened, and then the row is
//! asked whether it still has the name. It loses that before another repository can
//! have it, so a row that is still what it was says whose directory has been opened. The
//! rest is read from what is open, whatever is called so by then.
//!
//! The directory may have been opened while the name was another repository's, which has
//! given it back since. So the name is looked at once more, and has to lead to what is
//! open. Only Linux can tell ([`HeldDirectory::is_at`]).
//!
//! Outside Linux, and where `/proc` cannot be read, there is no path to what is open, and
//! the rest is read by the name. [`is_still_its_own`] is for that: it asks the row for the
//! address again once everything is read. If that is another one by then, or none, nothing
//! of what was read is kept or told, and whoever asked is told to try again.
//!
//! A rename moves the directory first and says so in the row last. Whoever comes in
//! between finds nothing where the row says, and waits for the rename a little.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result};
use rg_db::entities::repository;
use rg_git::protocol::{ClientRefusal, ServedRepository};
use sea_orm::DatabaseConnection;
use tokio::sync::Semaphore;

use crate::operation_lock::{self, OperationLock, Subject};
use crate::platform::held_directory::HeldDirectory;

/// How long somebody who reads waits for a rename under way. It also moves files, which
/// can take any time.
const PATIENCE: Duration = Duration::from_secs(2);

/// How many requests wait for a rename at once, of any repository. Whoever may read a
/// public one is let in without a name, and each request that waits keeps its connection.
/// One more is asked to come again at once.
const REQUESTS_THAT_WAIT: usize = 64;

static PLACES_TO_WAIT: Semaphore = Semaphore::const_new(REQUESTS_THAT_WAIT);

/// How often a repository is looked for that has another name each time, or a directory
/// opened that is another one by the time the row was read.
pub const LOOKS: usize = 8;

fn unusable(directory: &Path, error: &io::Error) -> anyhow::Error {
    let hint = crate::platform::fs::REPO_ROOT_HINT;
    crate::platform::fs::path_error("repository directory", directory, error, hint)
}

fn being_moved() -> crate::error::TryAgain {
    let message = "this repository is being renamed or moved right now; try again".to_string();
    crate::error::TryAgain { message }
}

pub fn is_moving() -> anyhow::Error {
    being_moved().into()
}

/// Off the threads that serve requests: a volume can take its time to answer.
async fn try_open(directory: &Path) -> io::Result<HeldDirectory> {
    let directory = directory.to_path_buf();
    tokio::task::spawn_blocking(move || HeldDirectory::open(&directory))
        .await
        .map_err(io::Error::other)?
}

/// Open `directory`, for whoever asks later whose it was.
pub async fn open_directory(directory: &Path) -> Result<HeldDirectory> {
    let held = try_open(directory).await;
    held.map_err(|error| unusable(directory, &error))
}

/// `held`, unless `directory` is another one by now. It was opened as that one then.
async fn if_it_is_at(directory: &Path, held: HeldDirectory) -> Result<Option<HeldDirectory>> {
    let directory = directory.to_path_buf();
    let looked = tokio::task::spawn_blocking(move || held.is_at(&directory).then_some(held));
    looked
        .await
        .context("could not look at a repository directory")
}

/// Repository `repo_id` with nobody who moves it, for as long as the lock is kept.
async fn settled(repo_root: &Path, repo_id: i64) -> Result<OperationLock> {
    let shared = Subject::Repository(repo_id);
    let shared = operation_lock::wait_to_share(repo_root, shared, PATIENCE).await;
    shared.map_err(|error| {
        if operation_lock::is_busy(&error) && !error.is::<io::Error>() {
            is_moving()
        } else {
            error
        }
    })
}

/// [`settled`], for a request: it takes one of `places` while it waits.
async fn settled_for_request(
    places: &Semaphore,
    repo_root: &Path,
    repo_id: i64,
) -> Result<OperationLock> {
    let _place = places.try_acquire().map_err(|_| is_moving())?;
    settled(repo_root, repo_id).await
}

/// Wait until `directory` is there, or repository `repo_id` has come to rest without it.
/// For whoever opens it by its name afterwards. Whether it was there at once.
pub async fn wait_until_it_is_there(
    repo_root: &Path,
    directory: &Path,
    repo_id: i64,
) -> Result<bool> {
    let there = tokio::fs::metadata(directory).await;
    let was_there = !matches!(there, Err(error) if error.kind() == io::ErrorKind::NotFound);
    if !was_there {
        settled_for_request(&PLACES_TO_WAIT, repo_root, repo_id).await?;
    }
    Ok(was_there)
}

/// Open the `directory` of the repository a request was let in to, whose row was `found`
/// then. There is none, as at any address without a repository, once it has another name.
/// While that is on its way: [`TryAgain`](crate::error::TryAgain).
pub async fn hold_directory(
    db: &DatabaseConnection,
    repo_root: &Path,
    directory: &Path,
    found: &repository::Model,
) -> Result<HeldDirectory> {
    let mut at_rest = None;
    for _ in 0..LOOKS {
        let held = try_open(directory).await;
        if !rg_db::ops::repo_ops::is_where_it_was(db, found).await? {
            return Err(crate::error::not_found("repository"));
        }
        match held {
            Ok(held) => {
                if let Some(held) = if_it_is_at(directory, held).await? {
                    return Ok(held);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound && at_rest.is_none() => {
                let settled = settled_for_request(&PLACES_TO_WAIT, repo_root, found.id);
                at_rest = Some(settled.await?);
            }
            Err(error) => return Err(unusable(directory, &error)),
        }
    }
    Err(is_moving())
}

/// Whether `held`, which was opened as the directory of repository `repo_id`, is still in
/// place for whoever has read it.
///
/// To be asked once everything is read, of a failure too, and before any of it is kept or
/// told.
pub async fn is_still_its_own(
    db: &DatabaseConnection,
    repo_root: &Path,
    held: &HeldDirectory,
    repo_id: i64,
) -> Result<bool> {
    if !held.is_by_name() {
        return Ok(true);
    }
    let now = super::service::current_address(db, repo_id).await?;
    let now = now.map(|(owner, name)| repo_root.join(owner).join(format!("{name}.git")));
    Ok(now.as_deref() == Some(held.path()))
}

/// The directory of a repository that a git client is served from, for as long as the
/// client takes.
pub struct ServedDirectory {
    pub db: DatabaseConnection,
    pub repo_root: PathBuf,
    pub repo_id: i64,
    pub held: HeldDirectory,
}

impl ServedRepository for ServedDirectory {
    fn path(&self) -> &Path {
        self.held.path()
    }

    async fn still_in_place(&self) -> Result<()> {
        if is_still_its_own(&self.db, &self.repo_root, &self.held, self.repo_id).await? {
            return Ok(());
        }
        Err(ClientRefusal::new(being_moved().message).into())
    }
}

/// Open the directory of repository `repo_id`, for whoever knows it by its id. A new
/// name is followed, and one that is on its way is [`TryAgain`](crate::error::TryAgain).
pub async fn hold_directory_of(
    db: &DatabaseConnection,
    repo_root: &Path,
    repo_id: i64,
) -> Result<HeldDirectory> {
    let found = follow_directory_of(None, db, repo_root, repo_id).await?;
    found.map_err(|missing| missing.said(repo_id))
}

/// [`hold_directory_of`], for whoever asks again and again: nothing is logged, and the
/// error says what is not there.
pub async fn look_for_directory_of(
    db: &DatabaseConnection,
    repo_root: &Path,
    repo_id: i64,
) -> Result<HeldDirectory> {
    let found = follow_directory_of(None, db, repo_root, repo_id).await?;
    found.map_err(|Missing(error)| error.context(being_moved()))
}

/// [`hold_directory_of`], for a request.
pub async fn hold_directory_of_for_request(
    db: &DatabaseConnection,
    repo_root: &Path,
    repo_id: i64,
) -> Result<HeldDirectory> {
    let found = follow_directory_of(Some(&PLACES_TO_WAIT), db, repo_root, repo_id).await?;
    found.map_err(|missing| missing.said(repo_id))
}

/// Nobody moves the repository, and it is not where its row says: a rename or a deletion
/// was cut off by the end of its server, and is undone or finished later.
struct Missing(anyhow::Error);

impl Missing {
    fn said(self, repo_id: i64) -> anyhow::Error {
        let Self(error) = self;
        tracing::warn!(repo_id, "a repository is not where its row says: {error}");
        is_moving()
    }
}

async fn follow_directory_of(
    places: Option<&Semaphore>,
    db: &DatabaseConnection,
    repo_root: &Path,
    repo_id: i64,
) -> Result<Result<HeldDirectory, Missing>> {
    let address = || super::service::current_address(db, repo_id);
    let mut now = address().await?;
    let mut at_rest = None;
    for _ in 0..LOOKS {
        let Some((owner, name)) = &now else {
            return Err(crate::error::not_found("repository"));
        };
        let directory = repo_root.join(owner).join(format!("{name}.git"));
        let held = try_open(&directory).await;
        let then = address().await?;
        if then != now {
            now = then;
            continue;
        }
        match held {
            Ok(held) => {
                if let Some(held) = if_it_is_at(&directory, held).await? {
                    return Ok(Ok(held));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound && at_rest.is_none() => {
                at_rest = Some(match places {
                    Some(places) => settled_for_request(places, repo_root, repo_id).await?,
                    None => settled(repo_root, repo_id).await?,
                });
                now = address().await?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Err(Missing(unusable(&directory, &error))));
            }
            Err(error) => return Err(unusable(&directory, &error)),
        }
    }
    Err(is_moving())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::test_support::TwoRepositories;
    use sea_orm::TransactionTrait as _;

    fn whose(held: &HeldDirectory) -> io::Result<String> {
        std::fs::read_to_string(held.path().join("whose"))
    }

    #[tokio::test]
    async fn a_name_that_has_passed_to_another_repository_leads_nowhere() {
        let repos = TwoRepositories::new().await;
        let at = |name: &str| repos.at(name);
        let (db, root) = (&repos.db, repos.root.path());
        let (app, other) = (&repos.app, &repos.other);
        let before = hold_directory(db, root, &at("app"), app).await.unwrap();

        repos.swap().await;

        assert_eq!(whose(&before).unwrap(), "app");
        let refused = hold_directory(db, root, &at("app"), app).await.unwrap_err();
        assert!(refused.is::<crate::error::NotFound>(), "{refused:#}");
        // Whoever has the id finds it under its new name.
        for (repo, name) in [(app, "app"), (other, "other")] {
            let held = hold_directory_of(db, root, repo.id).await.unwrap();
            assert_eq!(whose(&held).unwrap(), name);
        }

        // Nobody moves it, and it is not there, as after a rename that was cut off.
        std::fs::rename(at("gone"), at("moved")).unwrap();
        let missing = hold_directory_of(db, root, app.id).await.unwrap_err();
        assert!(missing.is::<crate::error::TryAgain>(), "{missing:#}");
    }

    /// The directory is at its new address, and the row still says the old one.
    #[tokio::test]
    async fn a_rename_under_way_is_waited_for() {
        let repos = TwoRepositories::new().await;
        let (db, root, app) = (&repos.db, repos.root.path(), &repos.app);
        let old = repos.at("app");
        let subject = Subject::Repository(app.id);

        let rename = operation_lock::take(root, subject).await.unwrap();
        std::fs::rename(&old, repos.at("gone")).unwrap();
        let (known, by_id, there) = tokio::join!(
            hold_directory(db, root, &old, app),
            hold_directory_of(db, root, app.id),
            wait_until_it_is_there(root, &old, app.id),
        );
        for refused in [known.map(drop), by_id.map(drop), there.map(drop)] {
            let refused = refused.unwrap_err();
            assert!(refused.is::<crate::error::TryAgain>(), "{refused:#}");
        }

        let ends = async {
            tokio::time::sleep(PATIENCE / 4).await;
            repos.call(app, "gone").await;
            drop(rename);
        };
        let (known, by_id, there, ()) = tokio::join!(
            hold_directory(db, root, &old, app),
            hold_directory_of(db, root, app.id),
            wait_until_it_is_there(root, &old, app.id),
            ends,
        );
        let known = known.unwrap_err();
        assert!(known.is::<crate::error::NotFound>(), "{known:#}");
        assert_eq!(whose(&by_id.unwrap()).unwrap(), "app");
        assert!(!there.unwrap());
        // Nobody who has read is in the way of the next one.
        operation_lock::take(root, subject).await.unwrap();
    }

    /// The directory is opened while the name is another repository's, which has given
    /// it back by the time the row is read.
    #[tokio::test]
    async fn a_name_that_went_and_came_back_is_looked_at_again() {
        let repos = TwoRepositories::new().await;
        let at = |name: &str| repos.at(name);
        // Whoever asks for the row waits for the only connection.
        let ahead = repos.db.begin().await.unwrap();
        std::fs::rename(at("app"), at("gone")).unwrap();
        std::fs::rename(at("other"), at("app")).unwrap();
        let (db, root, app) = (
            repos.db.clone(),
            repos.root.path().to_path_buf(),
            repos.app.clone(),
        );
        let directory = at("app");
        let held = tokio::spawn(async move { hold_directory(&db, &root, &directory, &app).await });

        let name = std::fs::canonicalize(at("app")).unwrap();
        let is_open = || {
            let open = std::fs::read_dir("/proc/self/fd").unwrap();
            open.flatten()
                .any(|it| std::fs::read_link(it.path()).is_ok_and(|it| it == name))
        };
        for _ in 0..1000 {
            if is_open() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(is_open(), "nobody opens the directory");
        std::fs::rename(at("app"), at("other")).unwrap();
        std::fs::rename(at("gone"), at("app")).unwrap();
        ahead.rollback().await.unwrap();

        let held = held.await.unwrap().unwrap();
        assert_eq!(whose(&held).unwrap(), "app");
    }

    /// One that finds no place to wait is answered at once, and has not kept one.
    #[tokio::test]
    async fn only_so_many_requests_wait_for_a_rename() {
        // Made ready first: nobody waits longer than `PATIENCE`.
        let repos = TwoRepositories::new().await;
        let (db, at, app) = (&repos.db, repos.root.path(), repos.app.id);
        let _moving = operation_lock::take(at, Subject::Repository(app))
            .await
            .unwrap();
        std::fs::rename(repos.at("app"), repos.at("gone")).unwrap();
        let root = tempfile::tempdir().unwrap();
        let subject = Subject::Repository(7);
        let rename = operation_lock::take(root.path(), subject).await.unwrap();
        let places = Semaphore::new(1);
        let ask = || settled_for_request(&places, root.path(), 7);
        let waiting = ask();
        tokio::pin!(waiting);
        assert!(futures::poll!(&mut waiting).is_pending());

        let begun = std::time::Instant::now();
        let refused = ask().await.map(drop).unwrap_err();
        assert!(refused.is::<crate::error::TryAgain>(), "{refused:#}");
        assert!(begun.elapsed() < PATIENCE, "it waited");
        // Nor does one that knows the repository by its id.
        let begun = std::time::Instant::now();
        let by_id = follow_directory_of(Some(&places), db, at, app).await;
        let refused = by_id.map(drop).unwrap_err();
        assert!(refused.is::<crate::error::TryAgain>(), "{refused:#}");
        assert!(begun.elapsed() < PATIENCE, "it waited");

        drop(rename);
        waiting.await.unwrap();
        ask().await.unwrap();
    }
}
