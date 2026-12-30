//! Administrative helpers: SQLite backup/restore and JWT secret generation
//! and validation.

use std::path::{Path, PathBuf};

use anyhow::Context;
use rg_core::platform::fs::sync_directory_of;

use crate::restore_swap::{beside, is_taken, name_for_the_copy, unique_beside, Recovered};

pub(crate) async fn backup_sqlite_db(
    db_url: &str,
    output: &PathBuf,
    force: bool,
) -> anyhow::Result<()> {
    if !db_url.starts_with("sqlite:") {
        anyhow::bail!(
            "database backup is only supported for the SQLite backend in this version; \
             use your PostgreSQL/MySQL server's native dump tool (pg_dump / mysqldump) for other backends"
        );
    }
    if let Some(source) = sqlite_backup_source_path(db_url) {
        let source_exists = source.try_exists().with_context(|| {
            format!(
                "failed to inspect source database path before backup: {}",
                source.display()
            )
        })?;
        let output_exists = output.try_exists().with_context(|| {
            format!(
                "failed to inspect backup output path before backup: {}",
                output.display()
            )
        })?;
        if source_exists
            && output_exists
            && same_file::is_same_file(&source, output).with_context(|| {
                format!(
                    "failed to compare source database {} with backup output {}",
                    source.display(),
                    output.display()
                )
            })?
        {
            anyhow::bail!(
                "refusing to create SQLite backup: source database and backup output refer to the \
                 same file (source: {}, output: {}); choose a different backup output path",
                source.display(),
                output.display()
            );
        }
    }
    if output.exists() && !force {
        anyhow::bail!(
            "backup output already exists: {} (use --force to overwrite)",
            output.display()
        );
    }
    // The log of whatever used to be at this path would be replayed into the
    // new backup by the first program that opens it.
    if let Some(sidecar) = sidecar_with_content(output)? {
        anyhow::bail!(
            "refusing to write a backup to {}: {} belongs to another database and would be \
             replayed into the backup when it is opened; remove it or choose a different backup \
             output path",
            output.display(),
            sidecar.display()
        );
    }
    tracing::info!(db_url = %rg_db::redact_database_url(db_url), output = %output.display(), "Creating SQLite backup");
    // Through `dbconn`, not `rg_db` directly: that is where a file-backed
    // SQLite database that does not exist is refused instead of created
    // (card_8baddb74fa82), and where an unwritable data directory gains the
    // uid to `chown` to.
    //
    // Both checks run before anything is written, so a refusal costs nothing.
    let db = crate::dbconn::connect_online(
        db_url,
        "plombir-git backup-db",
        // `VACUUM INTO` reads the source and writes a *different* file, so it
        // never asks for the source's write lock and a live writer is not held
        // off by it. The server runs the same statement on a schedule against
        // its own live database for exactly that reason (`rg_core::backup`).
        crate::dbconn::OnlineAccess::NoWriteLockOnTheSource,
    )
    .await?;
    refuse_an_empty_source(&db, db_url).await?;

    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            // A snapshot is the whole database and `VACUUM INTO` writes it
            // `0644`, so a directory this command creates for it is created
            // owner-only — the same answer `[backup].dir` gets on the server.
            rg_core::platform::fs::create_dir_all_owner_only(parent).with_context(|| {
                format!("failed to create backup directory: {}", parent.display())
            })?;
        }
    }
    // Written under a name of its own and renamed only once it is whole: a
    // `VACUUM INTO` that fails halfway, or a host that loses power during it,
    // must not have cost the operator the backup `--force` was replacing.
    let partial = unique_beside(output, "partial");
    let written = write_backup_snapshot(&db, &partial).await.and_then(|()| {
        if !force && output.exists() {
            anyhow::bail!(
                "backup output appeared while the backup was being written: {} (use --force to \
                 overwrite)",
                output.display()
            );
        }
        std::fs::rename(&partial, output)
            .with_context(|| format!("failed to put the backup in place: {}", output.display()))
    });
    if let Err(error) = written {
        rg_core::platform::fs::discard_file("partial database backup", &partial);
        return Err(error);
    }
    // Not undone: the file is whole, and the one it replaced is gone. But a
    // schedule that reads the exit status must not count it as a backup.
    sync_directory_of(output).with_context(|| {
        format!(
            "the backup is in place at {}, but its directory could not be synced, so it is not \
             confirmed that it survives a power loss",
            output.display()
        )
    })?;

    tracing::info!(output = %output.display(), "SQLite backup complete");
    println!("Backup written to {}", output.display());
    Ok(())
}

/// Snapshot `db` into `partial` and wait for it to reach the disk.
///
/// SQLite does not sync the file `VACUUM INTO` writes, so without the explicit
/// sync the rename that follows could replace a good backup with one the page
/// cache still holds.
async fn write_backup_snapshot(
    db: &rg_db::DatabaseConnection,
    partial: &Path,
) -> anyhow::Result<()> {
    use rg_db::sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
    let partial_str = partial
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("backup output path is not valid UTF-8"))?;
    db.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "VACUUM INTO ?",
        [partial_str.into()],
    ))
    .await
    .context("SQLite VACUUM INTO backup failed")?;
    rg_core::platform::fs::sync_file(partial)
        .with_context(|| format!("failed to sync the backup to disk: {}", partial.display()))
}

/// Refuse to back up a database that has no tables in it.
///
/// The presence check in `dbconn` stops the *first* backup taken from the wrong
/// directory — but that first run already left an empty `plombir-git.db` behind,
/// and on the instance where this was found it did exactly that. From then on
/// the file exists, presence says yes, and the same wrong database is copied
/// out under the right name. Nothing else on this path can notice: the
/// connection opens, `VACUUM INTO` faithfully copies nothing, and the operator
/// reads `Backup written`.
///
/// A Plombir Git database always carries `seaql_migrations` plus its schema, so
/// zero tables is never a backup worth taking — it is an answer about which
/// database was addressed (card_8baddb74fa82).
async fn refuse_an_empty_source(
    db: &rg_db::DatabaseConnection,
    db_url: &str,
) -> anyhow::Result<()> {
    use rg_db::sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

    let row = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT COUNT(*) AS table_count FROM sqlite_master WHERE type = 'table'",
        ))
        .await
        .context("count the tables of the source database before backing it up")?
        .context("counting the source database's tables returned no row")?;
    let tables: i64 = row
        .try_get("", "table_count")
        .context("read the source database's table count")?;
    if tables > 0 {
        return Ok(());
    }

    let source = sqlite_backup_source_path(db_url)
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| rg_db::redact_database_url(db_url));
    anyhow::bail!(
        "refusing to write a backup of `{source}`: it contains no tables, so it is not the \
         Plombir Git database this instance runs on — check `--db-url` / `--config` and the \
         directory the command was started from"
    )
}

/// The file this SQLite URL names, or `None` when it names no file.
fn sqlite_backup_source_path(db_url: &str) -> Option<PathBuf> {
    rg_db::sqlite_database_file(db_url)
}

/// Replace the database `db_url` names with the backup at `input`.
///
/// The configured path is only ever changed by a rename, and only after the
/// exact bytes about to be installed were written beside it, synced and found
/// to be a Plombir Git database. The database they replace is renamed too —
/// together with its write-ahead log, so it still opens with everything it
/// held — and nothing here deletes it: a restore is run with one copy of the
/// data left, and the operator may yet learn that this was the wrong backup.
///
/// Run where a restore was killed halfway, the command resolves that one and
/// stops there; see [`crate::restore_swap`].
pub(crate) async fn restore_sqlite_db(
    db_url: &str,
    input: &Path,
    force: bool,
) -> anyhow::Result<()> {
    restore_sqlite_db_with_sidecar_check(db_url, input, force, refuse_locked_sqlite_sidecars).await
}

async fn restore_sqlite_db_with_sidecar_check<F>(
    db_url: &str,
    input: &Path,
    force: bool,
    mut check_sidecars: F,
) -> anyhow::Result<()>
where
    F: FnMut(&Path) -> anyhow::Result<()>,
{
    let target = sqlite_db_path_from_url(db_url)?;
    // Until the lease is held another restore may be changing what is here, so
    // this can only refuse, and prepare a directory nothing is in yet. With an
    // interrupted restore to resolve it does not even refuse: that needs no
    // backup.
    if rg_db::sqlite_process_guard::interrupted_restore(db_url)?.is_none() {
        refuse_an_unusable_input(input, &target)?;
        if let Some(parent) = target.parent() {
            if !parent.as_os_str().is_empty() {
                // What lands here is a restored database — every password hash
                // and sealed secret the instance has — so a directory created
                // for it is not left at the ambient umask either.
                rg_core::platform::fs::create_dir_all_owner_only(parent).with_context(|| {
                    format!("failed to create database directory: {}", parent.display())
                })?;
            }
        }
    }

    // Held until the restored database is in place. A live pool otherwise keeps
    // its old database/WAL inode open while this path starts naming an
    // unrelated restored database, and a second restore could write its record
    // over the one this run is about to look for.
    let _process_guard = rg_db::sqlite_process_guard::acquire_restore(db_url)?;
    if let Some(database) = rg_db::sqlite_process_guard::interrupted_restore(db_url)? {
        return resolve_an_interrupted_restore(input, &database);
    }

    // Again: the look above was skipped if an interrupted restore was there then.
    refuse_an_unusable_input(input, &target)?;
    if target.exists() && !force {
        anyhow::bail!(
            "target database already exists: {} (stop Plombir Git and use --force to overwrite)",
            target.display()
        );
    }
    let installed_at = resolve_restore_target(&target)?;
    check_sidecars(&installed_at)?;

    // Restoring onto a machine that has no database yet is the whole point of
    // the command, so a target that is not there cannot be refused the way
    // `backup-db` refuses a source that is not there. It can still be said out
    // loud: run from the wrong directory, a restore lands a full database in a
    // place nothing will ever open and prints `Restored`, which reads exactly
    // like the one that worked (card_8baddb74fa82).
    crate::dbconn::check_database_presence(
        db_url,
        "plombir-git restore-db",
        crate::dbconn::MissingDatabase::CreateFromBackup,
    )?;

    // Beside the target, so the last step is a rename within one filesystem.
    // The checks run on this copy and not on the input: what was checked is
    // then what gets installed.
    let staged = name_for_the_copy(&installed_at);
    if let Err(error) = stage_restored_database(input, &staged).await {
        rg_core::platform::fs::discard_file("staged copy of the backup", &staged);
        return Err(error);
    }
    if let Err(error) = check_sidecars(&installed_at) {
        rg_core::platform::fs::discard_file("staged copy of the backup", &staged);
        return Err(error);
    }
    let kept = crate::restore_swap::replace_database(&staged, &installed_at)?;

    tracing::info!(input = %input.display(), target = %target.display(), "SQLite restore complete");
    println!("Restored {} to {}", input.display(), target.display());
    for kept in &kept {
        println!("Previous database file kept as {}", kept.display());
    }
    Ok(())
}

/// Finish or undo the restore a killed process left at `database`, and say
/// which. It never goes on to a restore of its own: whoever ran the command had
/// not seen this outcome, and may want another one now.
///
/// A success only when what was asked for is what is in place. A script that
/// starts the server next must not take an undone restore, or one of another
/// backup, for its own.
fn resolve_an_interrupted_restore(input: &Path, database: &Path) -> anyhow::Result<()> {
    match crate::restore_swap::recover(database)? {
        Recovered::Undone => anyhow::bail!(
            "undid the interrupted restore of {}: its files are back as they were before it, and \
             nothing was restored from {}.\n  hint: to restore that backup, run the command again",
            database.display(),
            input.display()
        ),
        Recovered::Finished if matches!(same_content(input, database), Ok(true)) => {
            println!(
                "Finished the interrupted restore: {} is in place at {}",
                input.display(),
                database.display()
            );
            Ok(())
        }
        Recovered::Finished => anyhow::bail!(
            "finished the interrupted restore of {}: the backup it was installing is in place. \
             That is another file than {}, or that file cannot be read to tell, and nothing was \
             restored from it.\n  hint: to restore it over this database, run the command again",
            database.display(),
            input.display()
        ),
    }
}

/// Whether two files hold the same bytes.
fn same_content(one: &Path, other: &Path) -> anyhow::Result<bool> {
    use std::io::{BufRead as _, BufReader};

    let compare = || -> std::io::Result<bool> {
        let (one, other) = (std::fs::File::open(one)?, std::fs::File::open(other)?);
        if one.metadata()?.len() != other.metadata()?.len() {
            return Ok(false);
        }
        let mut one = BufReader::with_capacity(1 << 16, one);
        let mut other = BufReader::with_capacity(1 << 16, other);
        loop {
            let (left, right) = (one.fill_buf()?, other.fill_buf()?);
            let length = left.len().min(right.len());
            if length == 0 {
                return Ok(left.len() == right.len());
            }
            if left[..length] != right[..length] {
                return Ok(false);
            }
            one.consume(length);
            other.consume(length);
        }
    };
    compare().with_context(|| {
        format!(
            "failed to compare {} with {}",
            one.display(),
            other.display()
        )
    })
}

/// The first non-empty log beside `database`: its content is part of the
/// database, or of another one that used to be there.
fn sidecar_with_content(database: &Path) -> anyhow::Result<Option<PathBuf>> {
    // `-shm` is an index over `-wal` and holds no data of its own.
    for suffix in ["-wal", "-journal"] {
        let sidecar = beside(database, suffix);
        match std::fs::metadata(&sidecar) {
            Ok(metadata) if metadata.len() > 0 => return Ok(Some(sidecar)),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to inspect {}", sidecar.display()))
            }
        }
    }
    Ok(None)
}

fn refuse_locked_sqlite_sidecars(installed_at: &Path) -> anyhow::Result<()> {
    for path in existing_sqlite_sidecars(installed_at)? {
        if sqlite_sidecar_is_locked(&path)? {
            anyhow::bail!(
                "refusing to restore: SQLite journal sidecar `{}` is locked by an active \
                 process; stop every process using `{}` before overwriting it",
                path.display(),
                installed_at.display()
            );
        }
    }
    Ok(())
}

fn sqlite_sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    beside(db_path, suffix)
}

fn existing_sqlite_sidecars(db_path: &Path) -> anyhow::Result<Vec<PathBuf>> {
    ["-wal", "-shm"]
        .into_iter()
        .map(|suffix| sqlite_sidecar_path(db_path, suffix))
        .filter_map(|path| match path.try_exists() {
            Ok(true) => Some(Ok(path)),
            Ok(false) => None,
            Err(error) => {
                Some(Err(error).with_context(|| format!("failed to inspect {}", path.display())))
            }
        })
        .collect()
}

/// Whether another process holds a POSIX lock anywhere on a SQLite WAL/SHM
/// sidecar. A WAL-mode connection in an active transaction holds a lock on
/// `-shm`, while a crashed connection leaves an unlocked journal — including
/// a process that opened SQLite directly and never took Plombir Git's
/// `.plombir-git.lock` lease. On non-Unix hosts the OS already refuses to
/// unlink a sidecar another process holds open without delete sharing.
#[cfg(unix)]
fn sqlite_sidecar_is_locked(path: &Path) -> anyhow::Result<bool> {
    use std::os::unix::io::AsRawFd;

    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "failed to open SQLite sidecar {} to check for an active process",
                    path.display()
                )
            });
        }
    };
    let mut probe: libc::flock = unsafe { std::mem::zeroed() };
    probe.l_type = libc::F_WRLCK as _;
    probe.l_whence = libc::SEEK_SET as _;
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut probe) } == -1 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("failed to check POSIX locks on {}", path.display()));
    }
    Ok(i64::from(probe.l_type) != i64::from(libc::F_UNLCK))
}

#[cfg(not(unix))]
fn sqlite_sidecar_is_locked(_path: &Path) -> anyhow::Result<bool> {
    Ok(false)
}

/// Where the database file really is.
///
/// SQLite resolves a symlinked database before it names the `-wal` beside it,
/// and a rename onto the link would replace the link and leave the database it
/// points at — with its log — where it was.
fn resolve_restore_target(target: &Path) -> anyhow::Result<PathBuf> {
    match target.canonicalize() {
        Ok(resolved) => {
            anyhow::ensure!(
                resolved.is_file(),
                "target database is not a file: {}",
                target.display()
            );
            Ok(resolved)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            anyhow::ensure!(
                !is_taken(target)?,
                "target database {} is a symlink to a file that does not exist; mount or create \
                 the directory it points into, or pass the real path in --db-url",
                target.display()
            );
            Ok(target.to_path_buf())
        }
        Err(error) => Err(error).with_context(|| {
            format!(
                "failed to resolve target database path: {}",
                target.display()
            )
        }),
    }
}

/// The checks that read nothing but names and the input, and change nothing.
fn refuse_an_unusable_input(input: &Path, target: &Path) -> anyhow::Result<()> {
    use std::io::Read as _;

    if !input.exists() {
        anyhow::bail!("backup input does not exist: {}", input.display());
    }
    if !input.is_file() {
        anyhow::bail!("backup input is not a file: {}", input.display());
    }
    if target.try_exists().with_context(|| {
        format!(
            "failed to inspect target database path before restore: {}",
            target.display()
        )
    })? && same_file::is_same_file(input, target).with_context(|| {
        format!(
            "failed to compare backup input {} with target database {}",
            input.display(),
            target.display()
        )
    })? {
        anyhow::bail!(
            "refusing to restore: backup input and target database refer to the same file \
             (input: {}, target: {}); choose a different backup input or target database path",
            input.display(),
            target.display()
        );
    }

    const SQLITE_MAGIC: &[u8] = b"SQLite format 3\0";
    let mut header = Vec::with_capacity(SQLITE_MAGIC.len());
    std::fs::File::open(input)
        .and_then(|file| {
            file.take(SQLITE_MAGIC.len() as u64)
                .read_to_end(&mut header)
        })
        .with_context(|| format!("failed to read backup {}", input.display()))?;
    anyhow::ensure!(
        header == SQLITE_MAGIC,
        "refusing to restore {}: it is not a SQLite database. Nothing was changed",
        input.display()
    );

    // Resolved for the same reason as the target: the log is beside the file,
    // not beside a link to it.
    let resolved = input
        .canonicalize()
        .with_context(|| format!("failed to resolve backup path {}", input.display()))?;
    if let Some(sidecar) = sidecar_with_content(&resolved)? {
        anyhow::bail!(
            "refusing to restore {}: {} holds changes that are not in the database file yet, and \
             restoring the file alone would lose them. Nothing was changed.\n  hint: make the \
             backup with `plombir-git backup-db`, which writes a single complete file \
             (`--db-url` takes the path of this copy too)",
            input.display(),
            sidecar.display()
        );
    }
    Ok(())
}

/// Copy `input` to `staged`, owner-only, and check that the copy is a database
/// this command may install.
async fn stage_restored_database(input: &Path, staged: &Path) -> anyhow::Result<()> {
    copy_owner_only(input, staged).with_context(|| {
        format!(
            "failed to copy backup {} to {}",
            input.display(),
            staged.display()
        )
    })?;

    let refusal = || {
        format!(
            "refusing to restore {}: it is not a usable Plombir Git database. The current \
             database was not changed",
            input.display()
        )
    };
    let db = crate::dbconn::open_file_for_inspection(staged)
        .await
        .with_context(refusal)?;
    let verdict = inspect_backup(&db, input).await;
    if let Err(error) = db.close().await {
        tracing::debug!(%error, "closing the inspected backup failed");
    }
    verdict.with_context(refusal)
}

/// Every password hash and sealed secret of the instance is in this file, so
/// it is created `0600` instead of taking the mode the backup happened to have.
fn copy_owner_only(input: &Path, staged: &Path) -> std::io::Result<()> {
    let mut source = std::fs::File::open(input)?;
    let mut copy = rg_core::platform::fs::create_new_owner_only(staged)?;
    std::io::copy(&mut source, &mut copy)?;
    copy.sync_all()
}

/// `quick_check` reports a damaged full-text index in these words. The index is
/// derived from the tables, so it is no reason to refuse a backup in an outage.
const DAMAGED_FTS_INDEX: [&str; 2] = [
    "malformed inverted index for FTS5 table ",
    "unable to validate the inverted index for FTS5 table ",
];

async fn inspect_backup(db: &rg_db::DatabaseConnection, input: &Path) -> anyhow::Result<()> {
    use rg_db::sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

    let query = |sql: &str| Statement::from_string(DatabaseBackend::Sqlite, sql);

    let mut problems = Vec::new();
    for row in db
        .query_all_raw(query("PRAGMA quick_check"))
        .await
        .context("SQLite quick_check could not read the file")?
    {
        let line: String = row
            .try_get_by_index(0)
            .context("read a line of the SQLite quick_check report")?;
        if DAMAGED_FTS_INDEX
            .iter()
            .any(|prefix| line.starts_with(prefix))
        {
            tracing::warn!(
                backup = %input.display(),
                "the backup has a damaged full-text index ({line}); run `plombir-git rebuild-fts` \
                 before starting the server"
            );
        } else if line != "ok" {
            problems.push(line);
        }
    }
    anyhow::ensure!(
        problems.is_empty(),
        "SQLite quick_check found damage: {}",
        problems
            .iter()
            .take(3)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("; ")
    );

    rg_db::instance_schema::refuse_a_foreign_database(db).await
}

fn sqlite_db_path_from_url(db_url: &str) -> anyhow::Result<PathBuf> {
    if rg_db::detect_backend(db_url).ok() != Some(rg_db::DbBackend::Sqlite) {
        anyhow::bail!("only sqlite:// database URLs are supported");
    }
    rg_db::sqlite_database_file(db_url)
        .ok_or_else(|| anyhow::anyhow!("restore requires a file-backed SQLite database URL"))
}

/// JWT secrets that must never sign tokens in production.
///
/// - `change-me-in-production` is the placeholder shipped in every
///   `*.example.toml` — starting with it means no secret was ever set.
/// - The base64 value below leaked in the upstream IronForge source repo
///   (committed to VCS), so it is public and forever compromised. Reject it so
///   nobody who copied an old local config can forge tokens (card_a3cd0a5de84a).
pub(crate) const KNOWN_BAD_JWT_SECRETS: &[&str] = &[
    "change-me-in-production",
    "uYT7aF/+zA2Zh6P48xnsuY0IbcHH3WdWA4SAtP/Uv6s=",
];

/// Generate a cryptographically strong JWT secret: 32 random bytes (256 bits)
/// from the OS CSPRNG, standard-base64 encoded — the `openssl rand -base64 32`
/// equivalent. Used by the `gen-secret` subcommand.
pub(crate) fn generate_jwt_secret() -> String {
    use base64::Engine as _;
    use rand::RngCore;

    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Validate JWT secret strength.
/// Common function used for CLI arg, env var, and config file values.
pub(crate) fn validate_jwt_secret(jwt_secret: &str, source: &str) -> anyhow::Result<()> {
    // A blank secret is not a weak secret to warn about — it is no secret at
    // all, and every token this instance ever signs would be forgeable by
    // anyone. It reached this far because `deploy/.env.example` ships
    // `PLOMBIR_GIT_JWT_SECRET=` and `std::env::var` reports that as `Ok("")`, so
    // an operator who followed the file and forgot step 2 got a server that
    // started cleanly and signed everything with "" — while the same file
    // promised "startup validation will fail loudly". Now it does.
    if jwt_secret.trim().is_empty() {
        tracing::error!(
            "FATAL: the secret from {} is empty. Generate one with \
             `plombir-git gen-secret`",
            source
        );
        anyhow::bail!("refusing to start with an empty secret from {source}");
    }
    if KNOWN_BAD_JWT_SECRETS.contains(&jwt_secret) {
        tracing::error!(
            "FATAL: jwt_secret from {} is a known default/compromised value. \
             Generate a fresh one with `plombir-git gen-secret` and set it via \
             PLOMBIR_GIT_JWT_SECRET, --jwt-secret, or config file [auth].jwt_secret",
            source
        );
        anyhow::bail!("refusing to start with default/compromised jwt_secret");
    }
    if jwt_secret.len() < 16 {
        tracing::warn!(
            jwt_len = jwt_secret.len(),
            "jwt_secret from {} is shorter than 16 characters — consider using a stronger secret",
            source
        );
    }
    Ok(())
}

/// [`validate_jwt_secret`], and a secret shorter than 16 characters is refused
/// rather than warned about.
///
/// For the session-signing secret and for a *new* at-rest key: the first signs
/// every session, so a short one is a key an attacker holding one token can
/// search for offline, and replacing it costs nothing but a sign-in. An at-rest
/// key already in use stays on [`validate_jwt_secret`]: the data is sealed
/// under it, `rotate-encryption-key` needs it accepted to move off it, and
/// refusing it would leave a short key with no way out.
pub(crate) fn validate_signing_secret(secret: &str, source: &str) -> anyhow::Result<()> {
    validate_jwt_secret(secret, source)?;
    if secret.len() < 16 {
        tracing::error!(
            secret_len = secret.len(),
            "FATAL: the secret from {} is shorter than 16 characters. Generate one with \
             `plombir-git gen-secret`",
            source
        );
        anyhow::bail!("refusing a secret shorter than 16 characters from {source}");
    }
    Ok(())
}

#[cfg(test)]
mod scheduled_backup_restore_tests {
    use rg_db::sea_orm::{self, ConnectionTrait};

    async fn connect(db_url: &str) -> sea_orm::DatabaseConnection {
        rg_db::connect_with_pool(db_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
            .await
            .unwrap()
    }

    /// The acceptance criterion for scheduled backups, and the only one that
    /// proves anything: a snapshot the *scheduler* produced must survive a real
    /// `restore-db` and come back with its rows. Testing that the file exists
    /// would pass just as happily on a truncated or empty database — which is
    /// exactly the class of failure `backup-db` without `--db-url` used to
    /// produce, and the reason this path exists at all.
    #[tokio::test]
    async fn a_scheduled_snapshot_restores_into_a_working_database() {
        let dir = tempfile::tempdir().unwrap();
        let live_path = dir.path().join("plombir-git.db");
        let live_url = format!("sqlite://{}?mode=rwc", live_path.display());
        let live = connect(&live_url).await;
        // `restore-db` takes only a database of this project.
        rg_db::run_migrations(&live).await.unwrap();
        live.execute_unprepared("CREATE TABLE marker (v TEXT)")
            .await
            .unwrap();
        live.execute_unprepared("INSERT INTO marker (v) VALUES ('survives-restore')")
            .await
            .unwrap();

        let config = rg_core::backup::DbBackupConfig::with_dir(dir.path().join("backups"));
        let snapshot = rg_core::backup::run_backup_once(&live, &config)
            .await
            .unwrap();

        // Restore into a *different* database file, so a pass cannot come from
        // reading the original back.
        let restored_path = dir.path().join("restored.db");
        let restored_url = format!("sqlite://{}?mode=rwc", restored_path.display());
        super::restore_sqlite_db(&restored_url, &snapshot.path, false)
            .await
            .unwrap();

        let restored = connect(&restored_url).await;
        let rows = restored
            .query_all_raw(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "SELECT v FROM marker",
            ))
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].try_get::<String>("", "v").unwrap(),
            "survives-restore"
        );
    }
}

#[cfg(test)]
mod jwt_secret_tests {
    use super::{
        generate_jwt_secret, validate_jwt_secret, validate_signing_secret, KNOWN_BAD_JWT_SECRETS,
    };
    use base64::Engine as _;

    #[test]
    fn rejects_shipped_default() {
        assert!(validate_jwt_secret("change-me-in-production", "test").is_err());
    }

    #[test]
    fn rejects_leaked_upstream_secret() {
        // The value that leaked in the IronForge source repo must stay rejected.
        assert!(
            validate_jwt_secret("uYT7aF/+zA2Zh6P48xnsuY0IbcHH3WdWA4SAtP/Uv6s=", "test").is_err()
        );
    }

    /// `deploy/.env.example` ships `PLOMBIR_GIT_JWT_SECRET=`, and `env::var`
    /// hands that back as `Ok("")` — so this is not a hypothetical value, it is
    /// the one an operator gets by forgetting a step. Signing tokens with it
    /// makes every session forgeable.
    #[test]
    fn rejects_an_empty_or_blank_secret() {
        assert!(validate_jwt_secret("", "test").is_err());
        assert!(validate_jwt_secret("   ", "test").is_err());
        assert!(validate_jwt_secret("\n", "test").is_err());
    }

    /// A signing secret below 16 characters is refused; an at-rest key in use
    /// is only warned about, because refusing it would leave the data it
    /// sealed with no way to be re-encrypted.
    #[test]
    fn a_short_signing_secret_is_refused_and_a_short_key_in_use_is_not() {
        assert!(validate_signing_secret("short", "test").is_err());
        assert!(validate_signing_secret("fifteen-chars!!", "test").is_err());
        assert!(validate_signing_secret("sixteen-chars!!!", "test").is_ok());
        assert!(validate_signing_secret("change-me-in-production", "test").is_err());
        assert!(validate_jwt_secret("fifteen-chars!!", "test").is_ok());
    }

    #[test]
    fn accepts_strong_secret() {
        assert!(validate_jwt_secret("a-sufficiently-long-random-secret-value", "test").is_ok());
    }

    #[test]
    fn generated_secret_is_strong_and_not_known_bad() {
        let secret = generate_jwt_secret();
        // 32 bytes standard-base64 → 44 chars, well over the 16-char floor.
        assert!(secret.len() >= 16, "generated secret too short: {secret}");
        assert!(!KNOWN_BAD_JWT_SECRETS.contains(&secret.as_str()));
        // Decodes back to exactly 32 bytes of entropy.
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&secret)
            .expect("generated secret must be valid base64");
        assert_eq!(decoded.len(), 32);
        // A fresh call yields a different value (CSPRNG, not a constant).
        assert_ne!(secret, generate_jwt_secret());
        // The generated secret passes validation.
        assert!(validate_jwt_secret(&secret, "test").is_ok());
    }
}

#[cfg(test)]
mod restore_sidecar_tests {
    use std::path::Path;

    use rg_db::sea_orm::ConnectionTrait;

    #[cfg(unix)]
    #[test]
    fn sqlite_sidecar_path_preserves_non_utf8_bytes() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        use std::path::PathBuf;

        let database = PathBuf::from(OsStr::from_bytes(b"/tmp/dir-\xff/plombir-git.db"));
        assert_eq!(
            super::sqlite_sidecar_path(&database, "-wal")
                .as_os_str()
                .as_bytes(),
            b"/tmp/dir-\xff/plombir-git.db-wal"
        );
        assert_eq!(
            super::sqlite_sidecar_path(&database, "-shm")
                .as_os_str()
                .as_bytes(),
            b"/tmp/dir-\xff/plombir-git.db-shm"
        );
    }

    fn restoring_entries(dir: &Path) -> Vec<std::ffi::OsString> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| {
                let name = entry.unwrap().file_name();
                name.to_string_lossy()
                    .contains(".restoring-")
                    .then_some(name)
            })
            .collect()
    }

    #[tokio::test]
    async fn late_sidecar_lock_refuses_before_replace_and_discards_staged_copy() {
        let dir = tempfile::tempdir().unwrap();
        let backup_path = dir.path().join("backup.db");
        let backup_url = format!("sqlite://{}?mode=rwc", backup_path.display());
        let backup = rg_db::connect_with_pool(&backup_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
            .await
            .unwrap();
        rg_db::run_migrations(&backup).await.unwrap();
        backup
            .execute_unprepared("CREATE TABLE marker (v TEXT NOT NULL)")
            .await
            .unwrap();
        backup
            .execute_unprepared("INSERT INTO marker (v) VALUES ('restored')")
            .await
            .unwrap();
        backup.close().await.unwrap();

        let live_path = dir.path().join("plombir-git.db");
        let live_url = format!("sqlite://{}?mode=rwc", live_path.display());
        let wal_path = crate::restore_swap::beside(&live_path, "-wal");
        let shm_path = crate::restore_swap::beside(&live_path, "-shm");
        let live = rg_db::connect_with_pool(&live_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
            .await
            .unwrap();
        live.execute_unprepared("CREATE TABLE marker (v TEXT NOT NULL)")
            .await
            .unwrap();
        live.execute_unprepared("INSERT INTO marker (v) VALUES ('live')")
            .await
            .unwrap();
        let seeded_wal = std::fs::read(&wal_path).unwrap();
        let seeded_shm = std::fs::read(&shm_path).unwrap();
        live.close().await.unwrap();
        let open_lock =
            std::fs::File::open(format!("{}.open.plombir-git.lock", live_path.display())).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while open_lock.try_lock().is_err() {
            assert!(
                std::time::Instant::now() < deadline,
                "the closed pool still holds its lock"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        drop(open_lock);
        std::fs::write(&wal_path, &seeded_wal).unwrap();
        std::fs::write(&shm_path, &seeded_shm).unwrap();

        let before = [
            std::fs::read(&live_path).unwrap(),
            std::fs::read(&wal_path).unwrap(),
            std::fs::read(&shm_path).unwrap(),
            std::fs::read(&backup_path).unwrap(),
        ];

        let mut calls = 0usize;
        let mut saw_staged = false;
        let result =
            super::restore_sqlite_db_with_sidecar_check(&live_url, &backup_path, true, |target| {
                calls += 1;
                if calls == 1 {
                    assert!(
                        restoring_entries(dir.path()).is_empty(),
                        "early check must run before staging"
                    );
                    Ok(())
                } else {
                    saw_staged = restoring_entries(dir.path()).len() == 1;
                    anyhow::bail!(
                        "refusing to restore: SQLite journal sidecar `{}` is locked by an active \
                         process",
                        crate::restore_swap::beside(target, "-shm").display()
                    );
                }
            })
            .await;

        let error = result.expect_err("late sidecar lock must refuse before replace_database");
        assert_eq!(
            calls, 2,
            "sidecar check must run both early and before replace"
        );
        assert!(
            saw_staged,
            "second sidecar check must observe the verified staged copy"
        );
        let message = error.to_string();
        assert!(
            message.contains("active process") && message.contains("-shm"),
            "{message}"
        );
        assert!(
            restoring_entries(dir.path()).is_empty(),
            "late refusal must remove its own staged copy"
        );
        assert_eq!(
            std::fs::read(&live_path).unwrap(),
            before[0],
            "live DB changed"
        );
        assert_eq!(std::fs::read(&wal_path).unwrap(), before[1], "WAL changed");
        assert_eq!(std::fs::read(&shm_path).unwrap(), before[2], "SHM changed");
        assert_eq!(
            std::fs::read(&backup_path).unwrap(),
            before[3],
            "backup changed"
        );
    }
}
