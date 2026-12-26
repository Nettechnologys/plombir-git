//! Cross-process exclusion for file-backed SQLite schema changes.
//!
//! SQLite coordinates individual transactions, but it cannot refresh schema
//! state cached by a connection pool in another process. Plombir Git therefore
//! treats a file-backed SQLite server as an offline-migration deployment: the
//! server holds this lease for its whole lifetime, and a standalone migrator
//! must acquire the same lease before it opens a pool.
//!
//! A lease dies with its process, and `restore-db` can die between two of the
//! renames it replaces a database with. What outlives it is the record it keeps
//! beside the database meanwhile ([`RESTORE_RECORD_SUFFIX`]): no other lease is
//! granted, and no pool opened, while that file is there.
//!
//! The lease says who may run, not who has the files open: `backup-db` and other
//! online commands work beside a live server without one. So there is a second
//! lock. Every SQLite pool this crate opens holds it shared for as long as any
//! of its connections has the file open ([`share_files`]), and a restore holds
//! it exclusively, on top of the lease.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Appended to the database's file name, this names the record of a restore that
/// is replacing its files. `restore-db` writes it before the first rename and
/// removes it after the last.
pub const RESTORE_RECORD_SUFFIX: &str = ".restore-in-progress";

/// The lock file behind [`SqliteProcessGuard`].
const LEASE_SUFFIX: &str = ".plombir-git.lock";

/// The lock file of [`share_files`].
const FILES_LOCK_SUFFIX: &str = ".open.plombir-git.lock";

/// An OS-owned lease on the sidecar belonging to one file-backed SQLite DB.
///
/// The sidecar deliberately persists after this value is dropped. Deleting a
/// locked file would let another process open a new inode and bypass the lease;
/// only the OS lock is transient and it is released automatically on exit.
#[derive(Debug)]
pub struct SqliteProcessGuard {
    _file: File,
    /// A restore's exclusive hold on the files themselves.
    _files: Option<File>,
}

#[derive(Clone, Copy)]
enum Purpose {
    Server,
    Migration,
    /// A one-shot command that keeps SQLite's single write lock for the whole
    /// of a whole-database pass. Carries the operator-facing name of the
    /// operation, because the reason to stop the server differs from the
    /// migration one and an operator reading "migrations require…" out of
    /// `rebuild-fts` would reasonably conclude the message was for someone else.
    Maintenance(&'static str),
    Restore,
}

/// Acquire the lease a Plombir Git server holds until HTTP and SSH have stopped.
///
/// Returns `None` for non-SQLite and in-memory SQLite URLs: neither shares a
/// file-backed SQLite schema with a separate process.
pub fn acquire_server(database_url: &str) -> Result<Option<SqliteProcessGuard>> {
    acquire(database_url, Purpose::Server)
}

/// Acquire the lease required before a standalone SQLite migration opens.
///
/// A contended lease is an actionable offline-contract failure, not something
/// to wait out while a live server continues accepting requests.
pub fn acquire_migration(database_url: &str) -> Result<Option<SqliteProcessGuard>> {
    acquire(database_url, Purpose::Migration)
}

/// Acquire the lease required before a whole-database maintenance pass.
///
/// The migration lease answers a schema question — another process caches a
/// schema this one is about to change. This one answers a *duration* question,
/// which is a different reason for the same refusal: the pass keeps SQLite's
/// single write lock from its first statement to its commit, and a live writer
/// that meets a held write lock is refused with `database is locked` either
/// immediately or after `busy_timeout`. Fewer than a dozen write paths in the
/// tree retry contention at all, so "the server keeps running, just slower" is
/// not what an operator gets — they get user-visible write failures for as long
/// as the pass takes (card_74c8b8754e97).
///
/// `operation` is what the message names, so the refusal reads as being about
/// the command the operator actually ran.
pub fn acquire_maintenance(
    database_url: &str,
    operation: &'static str,
) -> Result<Option<SqliteProcessGuard>> {
    acquire(database_url, Purpose::Maintenance(operation))
}

/// Acquire the lease required before replacing a file-backed SQLite database,
/// and shut out every pool besides.
///
/// The guard must be held from before the first look at the files until the last
/// rename. Otherwise a live pool can keep writing through its old open inode
/// while the restored database already occupies the configured path.
///
/// The one lease an interrupted restore does not refuse: its holder is who
/// resolves it.
pub fn acquire_restore(database_url: &str) -> Result<Option<SqliteProcessGuard>> {
    acquire(database_url, Purpose::Restore)
}

/// The database whose replacement by `restore-db` was interrupted, or is still
/// running, if `database_url` names one: its real path, links resolved.
pub fn interrupted_restore(database_url: &str) -> Result<Option<PathBuf>> {
    let Some(path) = crate::sqlite_database_file(database_url) else {
        return Ok(None);
    };
    let database = match real_database_path(&path) {
        Ok(database) => database,
        // No directory, so no record in it.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("resolve SQLite database path `{}`", path.display()))
        }
    };
    let record = with_suffix(&database, RESTORE_RECORD_SUFFIX);
    match record.symlink_metadata() {
        Ok(_) => Ok(Some(database)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("inspect `{}`", record.display())),
    }
}

/// Refuse to open a database `restore-db` was replacing when it was killed.
///
/// Its files are partly renamed then. A missing database would be created
/// empty, and one that lost its write-ahead log opens without the rows that
/// were only there; neither looks wrong from the inside.
pub fn refuse_an_interrupted_restore(database_url: &str) -> Result<()> {
    let Some(database) = interrupted_restore(database_url)? else {
        return Ok(());
    };
    anyhow::bail!(
        "`plombir-git restore-db` has not finished replacing the SQLite database `{}`: it is still \
         running, or it was interrupted. Some of the files may be under other names, so nothing \
         was opened or created.\n  hint: run `plombir-git restore-db` again; it undoes or finishes \
         the interrupted one and says which. The renames are recorded in `{}`",
        database.display(),
        with_suffix(&database, RESTORE_RECORD_SUFFIX).display()
    )
}

/// Hold the files of `database_url` open to use and closed to a restore.
///
/// For [`crate::connect`] and its siblings, which keep the returned file for as
/// long as SQLite has the database open. Refuses, before SQLite could create
/// anything, while a restore is running and after one was interrupted.
///
/// `None` when the URL names no file.
pub(crate) fn share_files(database_url: &str) -> Result<Option<File>> {
    let Some(database_path) = database_path(database_url)? else {
        return Ok(None);
    };
    let (lock_path, file) = open_lock(&database_path, FILES_LOCK_SUFFIX)?;
    match file.try_lock_shared() {
        // Under the lock, so a restore cannot begin after the answer.
        Ok(()) => refuse_an_interrupted_restore(database_url).map(|()| Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => anyhow::bail!(
            "`plombir-git restore-db` is replacing the SQLite database `{}` right now, so nothing \
             was opened or created; try again once it has finished",
            database_path.display()
        ),
        Err(std::fs::TryLockError::Error(error)) => Err(error).with_context(|| {
            format!(
                "lock `{}`, which keeps a restore away from the open database `{}`",
                lock_path.display(),
                database_path.display()
            )
        }),
    }
}

/// Wait for nobody: a pool may stay open for as long as its process lives.
fn take_files(database_path: &Path) -> Result<File> {
    let (lock_path, file) = open_lock(database_path, FILES_LOCK_SUFFIX)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => anyhow::bail!(
            "SQLite restore requires that no other command uses the database; `{}` is open in \
             another Plombir Git process, such as `backup-db`. Wait for it to finish",
            database_path.display()
        ),
        Err(std::fs::TryLockError::Error(error)) => Err(error).with_context(|| {
            format!(
                "lock `{}` before replacing the database `{}`",
                lock_path.display(),
                database_path.display()
            )
        }),
    }
}

/// Open the lock file `<database><suffix>`, creating it if need be.
///
/// Like the files SQLite makes beside a database, a new one is given to whoever
/// owns the database: a command run as root must not leave behind a file that
/// the server, under its own account, cannot open. Locking takes no write
/// access, so a file that is only readable will do.
fn open_lock(database_path: &Path, suffix: &str) -> Result<(PathBuf, File)> {
    let lock_path = with_suffix(database_path, suffix);
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    let opened = match options.open(&lock_path) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => File::open(&lock_path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let created = options.create(true).truncate(false).open(&lock_path);
            if let Ok(file) = &created {
                give_to_the_owner_of(database_path, file);
            }
            created
        }
        opened => opened,
    };
    let file = opened.with_context(|| {
        format!(
            "open the lock file `{}` of the SQLite database `{}`",
            lock_path.display(),
            database_path.display()
        )
    })?;
    Ok((lock_path, file))
}

/// Only root can, and only root needs to.
fn give_to_the_owner_of(database_path: &Path, file: &File) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;

        // A database that is not there yet will belong to whom its directory does.
        let owner = database_path
            .metadata()
            .or_else(|_| directory_of(database_path).metadata());
        let given = match (owner, file.metadata()) {
            (Ok(owner), Ok(own)) if (owner.uid(), owner.gid()) != (own.uid(), own.gid()) => {
                std::os::unix::fs::fchown(file, Some(owner.uid()), Some(owner.gid()))
            }
            _ => Ok(()),
        };
        if let Err(error) = given {
            tracing::debug!(
                database = %database_path.display(),
                %error,
                "a lock file keeps the owner it was created with"
            );
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (database_path, file);
    }
}

fn acquire(database_url: &str, purpose: Purpose) -> Result<Option<SqliteProcessGuard>> {
    let Some(database_path) = database_path(database_url)? else {
        return Ok(None);
    };
    let (lock_path, file) = open_lock(&database_path, LEASE_SUFFIX)?;

    match file.try_lock() {
        Ok(()) => {
            let files = if matches!(purpose, Purpose::Restore) {
                Some(take_files(&database_path)?)
            } else {
                // Under the lease, so a restore cannot begin after the answer.
                refuse_an_interrupted_restore(database_url)?;
                None
            };
            Ok(Some(SqliteProcessGuard {
                _file: file,
                _files: files,
            }))
        }
        Err(std::fs::TryLockError::WouldBlock) => match purpose {
            Purpose::Server => anyhow::bail!(
                "SQLite database `{}` is already in use by another Plombir Git server or offline \
                 database operation; stop that process before starting this server",
                database_path.display()
            ),
            Purpose::Migration => anyhow::bail!(
                "SQLite migrations require the Plombir Git server to be stopped; database `{}` is \
                 held by another Plombir Git process",
                database_path.display()
            ),
            Purpose::Maintenance(operation) => anyhow::bail!(
                "`{operation}` holds SQLite's single write lock for the whole pass, which turns \
                 ordinary user writes into `database is locked` for as long as it runs, so it \
                 requires the Plombir Git server to be stopped; database `{}` is held by another \
                 Plombir Git process",
                database_path.display()
            ),
            Purpose::Restore => anyhow::bail!(
                "SQLite restore requires the Plombir Git server to be stopped; database `{}` is \
                 held by another Plombir Git process",
                database_path.display()
            ),
        },
        Err(std::fs::TryLockError::Error(error)) => Err(error).with_context(|| {
            format!(
                "acquire SQLite process lease `{}` for database `{}`",
                lock_path.display(),
                database_path.display()
            )
        }),
    }
}

/// The real path of the database, which its lock files are named after.
fn database_path(database_url: &str) -> Result<Option<PathBuf>> {
    let Some(path) = crate::sqlite_database_file(database_url) else {
        return Ok(None);
    };
    let absolute = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .context("resolve the working directory for the SQLite database path")?
            .join(path)
    };

    // Aliases of one file have to meet at one lock.
    real_database_path(&absolute)
        .map(Some)
        .with_context(|| format!("resolve SQLite database path `{}`", absolute.display()))
}

/// Where the database at `path` is, or would be, once every link is resolved.
///
/// It may be missing: on a first start, or while a restore has it set aside. A
/// symlink to it then dangles and is followed all the same, or the lease and the
/// restore record would be looked for beside the link.
fn real_database_path(path: &Path) -> io::Result<PathBuf> {
    match path.canonicalize() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        resolved => return resolved,
    }
    let mut named = path.to_path_buf();
    // A loop of links is an error above; the bound is for one made meanwhile.
    for _ in 0..40 {
        let Ok(target) = named.read_link() else {
            break;
        };
        named = directory_of(&named).join(target);
    }
    let file_name = named.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "the SQLite database URL does not name a file",
        )
    })?;
    Ok(directory_of(&named).canonicalize()?.join(file_name))
}

fn directory_of(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(suffix);
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    async fn open(url: &str) -> anyhow::Result<sea_orm::DatabaseConnection> {
        crate::connect_with_pool(url, crate::TEST_CONNECT_TIMEOUT_SECS, 60, 2).await
    }

    #[test]
    fn only_file_backed_sqlite_urls_get_a_process_lease() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}/plombir-git.db?mode=rwc", dir.path().display());

        let guard = super::acquire_server(&url).unwrap();
        assert!(guard.is_some());
        assert!(super::acquire_server("sqlite::memory:").unwrap().is_none());
        assert!(
            super::acquire_server("sqlite://named?mode=memory&cache=shared")
                .unwrap()
                .is_none()
        );
        assert!(super::acquire_server("postgres://localhost/plombir_git")
            .unwrap()
            .is_none());
        assert!(super::acquire_migration("postgres://localhost/plombir_git")
            .unwrap()
            .is_none());
        assert!(super::acquire_migration("mysql://localhost/plombir_git")
            .unwrap()
            .is_none());
        assert!(super::acquire_restore("postgres://localhost/plombir_git")
            .unwrap()
            .is_none());
        assert!(super::acquire_restore("mysql://localhost/plombir_git")
            .unwrap()
            .is_none());
    }

    #[test]
    fn aliases_of_one_sqlite_file_contend_on_one_lease() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let direct = format!("sqlite://{}/plombir-git.db?mode=rwc", data.display());
        let alias = format!(
            "sqlite://{}/../data/plombir-git.db?mode=rwc",
            data.display()
        );

        let server = super::acquire_server(&direct).unwrap().unwrap();
        let message = format!(
            "{:#}",
            super::acquire_migration(&alias)
                .expect_err("the alias must not bypass the live-server lease")
        );
        assert!(message.contains("server to be stopped"), "{message}");

        drop(server);
        assert!(super::acquire_migration(&alias).unwrap().is_some());
    }

    /// Both halves of the barrier: no lease but the restore's own is granted,
    /// and the path is found through a link the restore left dangling.
    #[cfg(unix)]
    #[test]
    fn an_interrupted_restore_refuses_every_lease_but_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().canonicalize().unwrap().join("data");
        std::fs::create_dir(&data).unwrap();
        let database = data.join("plombir-git.db");
        let link = dir.path().join("configured.db");
        std::os::unix::fs::symlink("data/plombir-git.db", &link).unwrap();
        let direct = format!("sqlite://{}?mode=rwc", database.display());
        let linked = format!("sqlite://{}?mode=rwc", link.display());
        assert!(super::interrupted_restore(&linked).unwrap().is_none());

        std::fs::write(data.join("plombir-git.db.restore-in-progress"), b"{}").unwrap();
        for url in [&direct, &linked] {
            assert_eq!(
                super::interrupted_restore(url).unwrap().as_deref(),
                Some(database.as_path())
            );
            for lease in [
                super::acquire_server(url),
                super::acquire_migration(url),
                super::acquire_maintenance(url, "plombir-git rebuild-fts"),
            ] {
                let message = format!("{:#}", lease.expect_err("the restore is unresolved"));
                assert!(message.contains("restore-in-progress"), "{message}");
            }
        }
        let restore = super::acquire_restore(&linked).unwrap();
        assert!(restore.is_some());
        super::acquire_restore(&direct)
            .expect_err("the link and the file it names share one lease");
    }

    /// The barrier is in the opener itself: whoever calls it, with a lease or
    /// without, gets no pool, and no empty database appears where the real one
    /// was set aside.
    #[tokio::test]
    async fn an_interrupted_restore_refuses_every_pool() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("plombir-git.db");
        let url = format!("sqlite://{}?mode=rwc", database.display());
        let other = open("sqlite::memory:").await.unwrap();
        std::fs::write(dir.path().join("plombir-git.db.restore-in-progress"), b"{}").unwrap();

        for opened in [
            open(&url).await,
            crate::open_write_pool(&url, crate::TEST_CONNECT_TIMEOUT_SECS, 60, &other).await,
        ] {
            let message = format!("{:#}", opened.expect_err("the restore is unresolved"));
            assert!(message.contains("restore-in-progress"), "{message}");
        }
        assert!(!database.exists(), "an empty database was created");
    }

    /// A restore renames files that a pool in any process may have open, so the
    /// two exclude each other for as long as either lasts.
    #[tokio::test]
    async fn a_restore_and_an_open_pool_exclude_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("plombir-git.db");
        let url = format!("sqlite://{}?mode=rwc", database.display());

        let restore = super::acquire_restore(&url).unwrap().unwrap();
        let message = format!(
            "{:#}",
            open(&url)
                .await
                .expect_err("a restore is renaming these files")
        );
        assert!(message.contains("restore-db"), "{message}");
        assert!(!database.exists(), "an empty database was created");
        drop(restore);

        let pool = open(&url).await.unwrap();
        let handle = pool.clone();
        let message = format!(
            "{:#}",
            super::acquire_restore(&url).expect_err("the pool has the files open")
        );
        assert!(message.contains("open"), "{message}");
        // Any number of pools may be open, and neither they nor the refused
        // restore stand in the way of the server's own lease.
        let second = open(&url).await.unwrap();
        drop(super::acquire_server(&url).unwrap().unwrap());

        second.close().await.unwrap();
        pool.close().await.unwrap();
        drop(handle);
        assert!(super::acquire_restore(&url).unwrap().is_some());
    }
}
