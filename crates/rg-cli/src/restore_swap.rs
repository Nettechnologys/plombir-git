//! Replacing the files of a SQLite database so that a killed process leaves
//! either the whole previous set or a record of how to get it back.
//!
//! A database is up to four files — itself, `-wal`, `-shm`, `-journal` — and no
//! filesystem renames four files at once. Separated, they do damage quietly:
//! the previous database without its log opens and is missing its last writes,
//! and SQLite replays a log left behind into whatever database is put beside
//! it, without checking that the two belong together.
//!
//! So the swap is recorded beside the database before the first rename, and the
//! record goes last. In between, every opener refuses the database
//! ([`rg_db::sqlite_process_guard::refuse_an_interrupted_restore`]), and the
//! next `restore-db` resolves the record ([`recover`]):
//!
//! 1. the checked copy is on disk under its own name (the caller);
//! 2. the record is written, and synced with its directory;
//! 3. the previous files are renamed, and the directory is synced;
//! 4. the copy is renamed to the database's name, and the directory is synced;
//! 5. the record is removed, and the directory is synced.
//!
//! Killed before step 4 takes effect, the restore is undone; after it, there is
//! nothing left but to confirm it. Which of the two it is can be read off the
//! files ([`Swap::progress`]), so the record is never rewritten.
//!
//! Recovery renames and deletes by the record, so it does neither until the
//! record is the one that was written, whole ([`Record::seal`]), can only name
//! files a swap has ([`Record::check`]), and every file it promises is where a
//! stop at some step would have left it. Anything else is refused with nothing
//! changed.
//!
//! All of it runs under [`rg_db::sqlite_process_guard::acquire_restore`], held
//! by the caller since before it looked for a record.

use std::path::{Path, PathBuf};

use anyhow::Context;
use rg_core::platform::fs::{create_new_owner_only, discard_file};
use rg_db::sqlite_process_guard::RESTORE_RECORD_SUFFIX;
use serde::{Deserialize, Serialize};

/// A database and the files SQLite keeps beside it and reads back into it on
/// open, as what follows the database's name, in the order they are renamed.
const FILES: [&str; 4] = ["", "-wal", "-shm", "-journal"];

/// What follows the database's name in that of the checked copy, before a
/// random token of [`TOKEN_LENGTH`].
const STAGED: &str = ".restoring-";
const TOKEN_LENGTH: usize = 16;

/// What follows the database's name in that of the previous one, before the
/// time of the restore.
const KEPT: &str = ".before-restore-";

const RECORD_VERSION: u32 = 1;

/// What is on disk while a swap is running. File names only: a container and
/// its host know the same directory under different paths.
///
/// It says as little as recovery can do with. Both names of a file that moves
/// follow from `kept` and the suffix, so no record can send one file onto
/// another.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u32,
    /// The checked copy that is to become the database.
    staged: String,
    /// What the previous database is called from now on.
    kept: String,
    /// Which of [`FILES`] there were.
    files: Vec<String>,
    /// [`Record::seal`] of everything above.
    checksum: String,
}

struct Swap {
    database: PathBuf,
    record: Record,
}

/// How far a swap got, as far as it matters.
enum Progress {
    /// The copy is not the database yet, or not any more.
    Undoable,
    Installed,
}

/// What [`recover`] did about an interrupted swap.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Recovered {
    /// The previous files are back under their own names.
    Undone,
    /// The backup had already taken its place, and that is now confirmed.
    Finished,
}

/// A name for the checked copy that is to replace `database`.
pub(crate) fn name_for_the_copy(database: &Path) -> PathBuf {
    beside(
        database,
        &format!("{STAGED}{:0TOKEN_LENGTH$x}", rand::random::<u64>()),
    )
}

/// Put `staged`, named by [`name_for_the_copy`], in the place of the database at
/// `database`, which must be a resolved path, and return the names its previous
/// files are kept under.
///
/// On an error the previous files are back, unless the message says otherwise.
pub(crate) fn replace_database(staged: &Path, database: &Path) -> anyhow::Result<Vec<PathBuf>> {
    replace_database_observed(staged, database, &mut |_| {})
}

/// [`replace_database`], telling `before_change` each file it is about to
/// rename, and the record it is about to remove. The tests stop the process
/// there.
fn replace_database_observed(
    staged: &Path,
    database: &Path,
    before_change: &mut dyn FnMut(&Path),
) -> anyhow::Result<Vec<PathBuf>> {
    let swap = match Swap::begin(staged, database) {
        Ok(swap) => swap,
        Err(error) => {
            discard_file("staged copy of the backup", staged);
            return Err(error);
        }
    };
    if let Err(error) = swap.rename_all(before_change) {
        return match swap.resolve(&mut |_| {}) {
            Ok(Recovered::Undone) => Err(error),
            // A filesystem may report a failure for a rename it has made.
            Ok(Recovered::Finished) => Ok(swap.kept()),
            Err(undo) => Err(error.context(format!(
                "the restore failed, and undoing it reported: {undo:#}"
            ))),
        };
    }
    swap.confirm(before_change)?;
    Ok(swap.kept())
}

/// Resolve the swap whose record is beside `database`.
pub(crate) fn recover(database: &Path) -> anyhow::Result<Recovered> {
    Swap::read(database)?.resolve(&mut |_| {})
}

impl Record {
    /// The git blob id of the other fields, written as one JSON array in the
    /// order they are declared.
    ///
    /// Damaged digits in `kept` can spell the name of a set that an earlier
    /// restore left here, and then every file is where a stop would have left
    /// it. Only this tells that record from the one that was written. It is no
    /// protection from somebody who rewrites both.
    fn seal(&self) -> anyhow::Result<String> {
        let fields = serde_json::to_vec(&(self.version, &self.staged, &self.kept, &self.files))?;
        let id = gix::objs::compute_hash(gix::hash::Kind::Sha1, gix::objs::Kind::Blob, &fields)?;
        Ok(id.to_string())
    }

    /// Refuse a record this version would not have written for `database`.
    ///
    /// Every name is the database's own with an ending of its kind, so a record
    /// that passes cannot lead out of the directory, or have the database, the
    /// record or a kept file taken for the copy.
    fn check(&self, database: &Path) -> anyhow::Result<()> {
        let database = file_name(database)?;
        let ending = |name: &str, kind: &str| {
            let ending = name.strip_prefix(&database)?.strip_prefix(kind)?;
            Some(ending.to_owned())
        };
        anyhow::ensure!(
            self.version == RECORD_VERSION,
            "it has version {}, and this program writes version {RECORD_VERSION}",
            self.version
        );
        // Before any name in it is looked at, let alone used.
        anyhow::ensure!(
            self.checksum == self.seal()?,
            "it is damaged: its contents do not match its checksum"
        );
        anyhow::ensure!(
            ending(&self.staged, STAGED).is_some_and(|token| is_token(&token)),
            "`{}` is not a name of a copy to restore",
            self.staged
        );
        anyhow::ensure!(
            ending(&self.kept, KEPT).is_some_and(|time| is_restore_time(&time)),
            "`{}` is not a name of a database that was set aside",
            self.kept
        );
        // Each at most once: the search goes on from the last one found.
        let mut known = FILES.iter();
        anyhow::ensure!(
            self.files
                .iter()
                .all(|file| known.any(|known| *known == file.as_str())),
            "{:?} are not the files of one database",
            self.files
        );
        Ok(())
    }

    fn lists(&self, suffix: &str) -> bool {
        self.files.iter().any(|file| file == suffix)
    }
}

impl Swap {
    /// Decide every name and write them down. Nothing is renamed yet.
    fn begin(staged: &Path, database: &Path) -> anyhow::Result<Self> {
        let kept_as = free_name_for_the_previous_database(database)?;
        let mut files = Vec::new();
        // Sidecars without a database are moved as well: they belong to one an
        // operator took away by hand. The suffixes stay, so the set opens as a
        // database again.
        for suffix in FILES {
            if is_taken(&beside(database, suffix))? {
                files.push(suffix.to_owned());
            }
        }
        let mut record = Record {
            version: RECORD_VERSION,
            staged: file_name(staged)?,
            kept: file_name(&kept_as)?,
            files,
            checksum: String::new(),
        };
        record.checksum = record.seal()?;
        let swap = Self {
            database: database.to_path_buf(),
            record,
        };
        swap.write_record()?;
        Ok(swap)
    }

    fn read(database: &Path) -> anyhow::Result<Self> {
        let path = beside(database, RESTORE_RECORD_SUFFIX);
        let content = std::fs::read(&path)
            .with_context(|| format!("failed to read the restore record {}", path.display()))?;
        serde_json::from_slice::<Record>(&content)
            .map_err(anyhow::Error::new)
            .and_then(|record| record.check(database).map(|()| record))
            .map(|record| Self {
                database: database.to_path_buf(),
                record,
            })
            .with_context(|| {
                format!(
                    "{} is not a restore record this version can act on, so nothing was changed.\n  \
                     hint: {MANUAL_WAY_OUT}",
                    path.display()
                )
            })
    }

    /// Written under another name first, so the record is whole or absent.
    fn write_record(&self) -> anyhow::Result<()> {
        use std::io::Write as _;

        let path = self.record_path();
        self.record
            .check(&self.database)
            .context("this restore could not be recorded; the current database was not changed")?;
        // The rename below would replace it, and with it the only account of
        // which files belong together. No other restore can write one meanwhile:
        // the caller holds the lease.
        anyhow::ensure!(
            !is_taken(&path)?,
            "another restore was interrupted, and its record {} is still to be resolved; the \
             files were not changed",
            path.display()
        );

        let failed = || {
            format!(
                "failed to record the restore in {}; the current database was not changed",
                path.display()
            )
        };
        let draft = unique_beside(&path, "partial");
        let content = serde_json::to_vec_pretty(&self.record).with_context(failed)?;
        let published = create_new_owner_only(&draft)
            .and_then(|mut file| {
                file.write_all(&content)?;
                file.sync_all()
            })
            .and_then(|()| std::fs::rename(&draft, &path));
        if let Err(error) = published {
            discard_file("draft of the restore record", &draft);
            return Err(error).with_context(failed);
        }
        if let Err(error) = sync_directory_of(&path) {
            // This one is ours, and nothing was renamed under it.
            discard_file("restore record", &path);
            return Err(error).with_context(failed);
        }
        Ok(())
    }

    fn rename_all(&self, before_change: &mut dyn FnMut(&Path)) -> anyhow::Result<()> {
        for suffix in &self.record.files {
            let from = beside(&self.database, suffix);
            before_change(&from);
            rename(&from, &self.kept_as(suffix))?;
        }
        // On disk before the next rename is: a database in place then proves
        // that no file of the previous one is still beside it.
        sync_directory_of(&self.database).with_context(|| {
            format!(
                "failed to sync the directory of {} after setting the previous database aside",
                self.database.display()
            )
        })?;
        let staged = self.staged();
        before_change(&staged);
        rename(&staged, &self.database)
    }

    /// Undo the swap or confirm it, whichever the files call for.
    fn resolve(&self, before_change: &mut dyn FnMut(&Path)) -> anyhow::Result<Recovered> {
        match self.progress()? {
            Progress::Installed => self.confirm(before_change).map(|()| Recovered::Finished),
            Progress::Undoable => self.undo(before_change).map(|()| Recovered::Undone),
        }
    }

    /// Where the swap stopped, or an error if no stop explains the files.
    ///
    /// Looked at in full before the first change, so a refusal changes nothing.
    fn progress(&self) -> anyhow::Result<Progress> {
        let staged = is_taken(&self.staged())?;
        let mut installed = !staged;
        let mut undoable = true;
        let mut any_aside = false;
        for suffix in FILES {
            let listed = self.record.lists(suffix);
            let in_place = is_taken(&beside(&self.database, suffix))?;
            let aside = is_taken(&self.kept_as(suffix))?;
            // The copy arrives alone, after everything there was has left.
            installed &= aside == listed && in_place == suffix.is_empty();
            // Each file is under one of its two names; one the record does not
            // know has appeared since, or was dropped from the record.
            undoable &= if listed {
                in_place != aside
            } else {
                !in_place && !aside
            };
            any_aside |= aside;
        }
        // The copy is deleted only once everything is back.
        undoable &= staged || !any_aside;
        if installed {
            return Ok(Progress::Installed);
        }
        if undoable {
            return Ok(Progress::Undoable);
        }
        Err(self.unexplained()?)
    }

    /// The files as they are, for the operator to decide about.
    fn unexplained(&self) -> anyhow::Result<anyhow::Error> {
        let state = |path: &Path| -> anyhow::Result<&'static str> {
            Ok(if is_taken(path)? {
                "present"
            } else {
                "missing"
            })
        };
        let staged = self.staged();
        let mut found = format!("\n  {} (the backup): {}", staged.display(), state(&staged)?);
        for suffix in FILES {
            let (in_place, aside) = (beside(&self.database, suffix), self.kept_as(suffix));
            found.push_str(&format!(
                "\n  {}: {}; set aside as {}: {}{}",
                in_place.display(),
                state(&in_place)?,
                aside.display(),
                state(&aside)?,
                if self.record.lists(suffix) {
                    ""
                } else {
                    " (not in the record)"
                }
            ));
        }
        Ok(anyhow::anyhow!(
            "the files do not match the record {} of the interrupted restore, so nothing was \
             changed:{found}\n  hint: {MANUAL_WAY_OUT}",
            self.record_path().display()
        ))
    }

    /// Put every file back and forget the swap. Only after [`Self::progress`]
    /// said it can be done; starts over safely when it was itself interrupted.
    fn undo(&self, before_change: &mut dyn FnMut(&Path)) -> anyhow::Result<()> {
        // The database last: until then there is nothing under its name.
        for suffix in self.record.files.iter().rev() {
            let aside = self.kept_as(suffix);
            if is_taken(&aside)? {
                rename(&aside, &beside(&self.database, suffix))?;
            }
        }
        let staged = self.staged();
        if is_taken(&staged)? {
            discard_file("staged copy of the backup", &staged);
        }
        sync_directory_of(&self.database).with_context(|| {
            format!(
                "the previous files of {} are back under their own names, but their directory \
                 could not be synced; run `plombir-git restore-db` again to confirm it",
                self.database.display()
            )
        })?;
        self.remove_record("the previous database", before_change)
    }

    /// The backup is in place: have the disk agree, then forget the swap.
    ///
    /// An error leaves both the backup and the record. Taking the backup away
    /// again would rest on the same disk, and without the record nothing would
    /// ask whether the change survived.
    fn confirm(&self, before_change: &mut dyn FnMut(&Path)) -> anyhow::Result<()> {
        sync_directory_of(&self.database).with_context(|| {
            format!(
                "the restored database is in place at {}{}. Its directory could not be synced, so \
                 it is not confirmed that this survives a power loss, and Plombir Git will not \
                 open the database until it is.\n  hint: once the directory can be read and \
                 written again, run `plombir-git restore-db` again to confirm it",
                self.database.display(),
                self.previous_database()
            )
        })?;
        self.remove_record("the restored database", before_change)
    }

    /// The last step. `which` database is in place, and synced, by now.
    fn remove_record(
        &self,
        which: &str,
        before_change: &mut dyn FnMut(&Path),
    ) -> anyhow::Result<()> {
        let path = self.record_path();
        before_change(&path);
        std::fs::remove_file(&path).with_context(|| {
            format!(
                "{which} is confirmed at {}{}, but the restore record {} could not be removed. \
                 Plombir Git will not open the database until `plombir-git restore-db` is run \
                 again and removes it",
                self.database.display(),
                self.previous_database(),
                path.display()
            )
        })?;
        sync_directory_of(&path).with_context(|| {
            format!(
                "{which} is confirmed at {}{}; the removal of the restore record is not. After a \
                 power loss {} may be back, and the database would not open until `plombir-git \
                 restore-db` is run again and removes it",
                self.database.display(),
                self.previous_database(),
                path.display()
            )
        })
    }

    /// Where the previous database is kept, if it is, to add to a sentence.
    fn previous_database(&self) -> String {
        let kept = self.kept_as("");
        match is_taken(&kept) {
            Ok(true) => format!(", and the previous one is kept as {}", kept.display()),
            _ => String::new(),
        }
    }

    fn kept(&self) -> Vec<PathBuf> {
        self.record
            .files
            .iter()
            .map(|suffix| self.kept_as(suffix))
            .collect()
    }

    fn kept_as(&self, suffix: &str) -> PathBuf {
        beside(&self.database.with_file_name(&self.record.kept), suffix)
    }

    fn staged(&self) -> PathBuf {
        self.database.with_file_name(&self.record.staged)
    }

    fn record_path(&self) -> PathBuf {
        beside(&self.database, RESTORE_RECORD_SUFFIX)
    }
}

/// Recovery picks no file when it has to guess.
const MANUAL_WAY_OUT: &str = "see \"When the restore record cannot be used\" in docs/cli.md";

/// What [`name_for_the_copy`] ends a name with.
fn is_token(text: &str) -> bool {
    text.len() == TOKEN_LENGTH && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// What [`free_name_for_the_previous_database`] ends a name with: a date, a
/// time and, when that second was taken, a number.
fn is_restore_time(text: &str) -> bool {
    let is_number = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    let parts: Vec<&str> = text.split('-').collect();
    matches!(parts[..], [date, time] | [date, time, _] if date.len() == 8 && time.len() == 6)
        && parts.iter().all(|part| is_number(part))
}

/// `path` with `suffix` appended to its file name.
pub(crate) fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// A name beside `path` that no other run uses, so nothing has to be deleted to
/// make room for it.
pub(crate) fn unique_beside(path: &Path, what: &str) -> PathBuf {
    beside(path, &format!(".{what}-{:016x}", rand::random::<u64>()))
}

/// Whether anything — a dangling symlink included — is at `path`.
pub(crate) fn is_taken(path: &Path) -> anyhow::Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("failed to inspect {}", path.display())),
    }
}

/// Make the renames in `path`'s directory survive a power loss.
pub(crate) fn sync_directory_of(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let directory = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::File::open(directory)?.sync_all()
    }
    // A directory cannot be opened as a file elsewhere.
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

fn rename(from: &Path, to: &Path) -> anyhow::Result<()> {
    std::fs::rename(from, to)
        .with_context(|| format!("failed to rename {} to {}", from.display(), to.display()))
}

fn file_name(path: &Path) -> anyhow::Result<String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
        .with_context(|| format!("the file name of {} is not valid UTF-8", path.display()))
}

/// `<database>.before-restore-<UTC time>`, numbered when a restore in the same
/// second already took it: a rename would silently replace what is there.
fn free_name_for_the_previous_database(database: &Path) -> anyhow::Result<PathBuf> {
    let now = rg_db::sea_orm::prelude::DateTimeUtc::from(std::time::SystemTime::now());
    let name = beside(database, &format!("{KEPT}{}", now.format("%Y%m%d-%H%M%S")));
    let mut candidate = name.clone();
    let mut attempt = 1;
    loop {
        let mut taken = false;
        for suffix in FILES {
            taken |= is_taken(&beside(&candidate, suffix))?;
        }
        if !taken {
            return Ok(candidate);
        }
        attempt += 1;
        candidate = beside(&name, &format!("-{attempt}"));
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::path::{Path, PathBuf};

    use super::{beside, recover, replace_database_observed, Recovered, RESTORE_RECORD_SUFFIX};

    /// The previous set, each file holding its own name, and a staged copy.
    struct Instance {
        dir: tempfile::TempDir,
        database: PathBuf,
        staged: PathBuf,
    }

    const PREVIOUS: [&str; 4] = ["", "-wal", "-shm", "-journal"];

    impl Instance {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let database = dir.path().join("plombir-git.db");
            for suffix in PREVIOUS {
                std::fs::write(beside(&database, suffix), format!("previous{suffix}")).unwrap();
            }
            let staged = dir.path().join("plombir-git.db.restoring-0000000000000001");
            std::fs::write(&staged, "backup").unwrap();
            Self {
                dir,
                database,
                staged,
            }
        }

        fn record(&self) -> PathBuf {
            beside(&self.database, RESTORE_RECORD_SUFFIX)
        }

        /// Stop where a killed process would: a panic runs none of the error
        /// handling, and nothing here cleans up on drop.
        fn stop_before_rename(&self, number: usize) {
            let mut seen = 0;
            let stopped = catch_unwind(AssertUnwindSafe(|| {
                replace_database_observed(&self.staged, &self.database, &mut |_| {
                    if seen == number {
                        panic!("stopped before rename {number}");
                    }
                    seen += 1;
                })
            }));
            assert!(stopped.is_err(), "rename {number} was never reached");
        }

        fn assert_previous_set_is_back(&self) {
            for suffix in PREVIOUS {
                assert_eq!(
                    std::fs::read_to_string(beside(&self.database, suffix)).unwrap(),
                    format!("previous{suffix}")
                );
            }
            let files = std::fs::read_dir(self.dir.path()).unwrap().count();
            assert_eq!(files, PREVIOUS.len(), "something was left behind");
        }
    }

    fn url(database: &Path) -> String {
        format!("sqlite://{}?mode=rwc", database.display())
    }

    /// The stops the binary's own tests lay out by hand are the ones this code
    /// makes: at each of them the record is there, the leases are refused, and
    /// recovery puts all four files back together.
    #[test]
    fn stopped_before_any_rename_the_swap_is_refused_and_then_undone() {
        // The four previous files, then the copy that replaces them.
        for number in 0..=PREVIOUS.len() {
            let instance = Instance::new();
            instance.stop_before_rename(number);

            for (at, suffix) in PREVIOUS.into_iter().enumerate() {
                assert_eq!(
                    beside(&instance.database, suffix).exists(),
                    at >= number,
                    "stopped before rename {number}: `{suffix}`"
                );
            }
            assert!(instance.staged.exists());
            rg_db::sqlite_process_guard::acquire_server(&url(&instance.database))
                .expect_err("a server must not start on half a set");
            std::fs::remove_file(beside(&instance.database, ".plombir-git.lock")).unwrap();

            assert_eq!(recover(&instance.database).unwrap(), Recovered::Undone);
            instance.assert_previous_set_is_back();
        }
    }

    /// Undoing can be killed as well, after any of its renames back.
    #[test]
    fn an_undo_that_was_interrupted_is_started_over() {
        for restored in 1..=PREVIOUS.len() {
            let instance = Instance::new();
            instance.stop_before_rename(PREVIOUS.len());
            let swap = super::Swap::read(&instance.database).unwrap();
            for suffix in PREVIOUS.iter().rev().take(restored) {
                std::fs::rename(swap.kept_as(suffix), beside(&instance.database, suffix)).unwrap();
            }

            assert_eq!(recover(&instance.database).unwrap(), Recovered::Undone);
            instance.assert_previous_set_is_back();
        }
    }

    /// The disk stops taking directory syncs right after the last rename: the
    /// backup stays, the caller hears of it, and the record waits for a restore
    /// that can confirm it.
    #[cfg(unix)]
    #[test]
    fn an_unconfirmed_swap_fails_without_being_rolled_back() {
        use std::os::unix::fs::PermissionsExt;

        // SAFETY: `geteuid` reads the calling process's own credentials.
        if unsafe { libc::geteuid() } == 0 {
            // Permission bits mean nothing to root, so the sync would succeed.
            return;
        }
        let instance = Instance::new();
        let set_mode = |mode| {
            std::fs::set_permissions(instance.dir.path(), std::fs::Permissions::from_mode(mode))
                .unwrap();
        };
        let error = replace_database_observed(&instance.staged, &instance.database, &mut |file| {
            if file == instance.staged {
                // Files can still be renamed; the directory cannot be opened.
                set_mode(0o300);
            }
        })
        .expect_err("an unconfirmed restore is not a success");
        set_mode(0o700);

        let message = format!("{error:#}");
        assert!(message.contains("is in place"), "{message}");
        assert!(message.contains("power loss"), "{message}");
        assert_eq!(
            std::fs::read_to_string(&instance.database).unwrap(),
            "backup"
        );
        assert!(instance.record().exists());

        assert_eq!(recover(&instance.database).unwrap(), Recovered::Finished);
        assert!(!instance.record().exists());
        assert_eq!(
            std::fs::read_to_string(&instance.database).unwrap(),
            "backup"
        );
    }

    /// The record is the only thing that says which files belong together. A
    /// second restore must not write its own over it, nor clean it up when it
    /// is refused.
    #[test]
    fn a_restore_does_not_replace_the_record_of_an_interrupted_one() {
        let instance = Instance::new();
        instance.stop_before_rename(1);
        let record = std::fs::read(instance.record()).unwrap();
        let second = instance
            .dir
            .path()
            .join("plombir-git.db.restoring-0000000000000002");
        std::fs::write(&second, "another backup").unwrap();

        replace_database_observed(&second, &instance.database, &mut |_| {})
            .expect_err("the first restore is unresolved");

        assert_eq!(std::fs::read(instance.record()).unwrap(), record);
        assert!(!instance.database.exists());
        assert!(beside(&instance.database, "-wal").exists());
        assert_eq!(recover(&instance.database).unwrap(), Recovered::Undone);
        instance.assert_previous_set_is_back();
    }

    /// Sets of earlier restores stay beside the database, so a record with a few
    /// wrong digits may name one of them and fit every file there is. Undoing by
    /// it would put an older database beside the log of the current one.
    #[test]
    fn a_record_damaged_into_the_name_of_an_older_set_changes_nothing() {
        let instance = Instance::new();
        let older = "plombir-git.db.before-restore-20200102-030405";
        std::fs::write(instance.dir.path().join(older), "an older database").unwrap();
        // The database is set aside, its log is not yet.
        instance.stop_before_rename(1);
        let mut record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(instance.record()).unwrap()).unwrap();
        assert_ne!(record["kept"], older);
        record["kept"] = older.into();
        std::fs::write(instance.record(), record.to_string()).unwrap();
        let contents = || -> std::collections::BTreeMap<_, _> {
            std::fs::read_dir(instance.dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .map(|path| (path.clone(), std::fs::read(path).unwrap()))
                .collect()
        };
        let before = contents();

        let error = recover(&instance.database).expect_err("the record is damaged");

        let message = format!("{error:#}");
        assert!(message.contains("nothing was changed"), "{message}");
        assert_eq!(contents(), before);
    }

    /// The last sync of all fails: the database is safe, the record may come
    /// back with the power, and the caller hears exactly that.
    #[cfg(unix)]
    #[test]
    fn an_unconfirmed_removal_of_the_record_is_not_a_success() {
        use std::os::unix::fs::PermissionsExt;

        // SAFETY: `geteuid` reads the calling process's own credentials.
        if unsafe { libc::geteuid() } == 0 {
            // Permission bits mean nothing to root, so the sync would succeed.
            return;
        }
        let instance = Instance::new();
        let record = instance.record();
        let set_mode = |mode| {
            std::fs::set_permissions(instance.dir.path(), std::fs::Permissions::from_mode(mode))
                .unwrap();
        };
        let outcome =
            replace_database_observed(&instance.staged, &instance.database, &mut |file| {
                if file == record {
                    // The record can still be removed; the directory cannot be
                    // opened to sync that.
                    set_mode(0o300);
                }
            });
        set_mode(0o700);

        let message = format!("{:#}", outcome.expect_err("the removal is not confirmed"));
        assert!(
            message.contains("the restored database is confirmed")
                && message.contains("the removal of the restore record is not"),
            "{message}"
        );
        assert!(!record.exists());
        assert_eq!(
            std::fs::read_to_string(&instance.database).unwrap(),
            "backup"
        );
    }
}
