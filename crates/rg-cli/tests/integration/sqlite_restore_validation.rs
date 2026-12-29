//! What `restore-db` accepts, and what it leaves behind (F43, F86).
//!
//! The command runs in the middle of an outage, with one copy of the data left
//! and nobody checking its work. It used to answer `Restored` to a text file,
//! an empty file and a truncated database, having deleted the database that was
//! there; and it left the write-ahead log of a database somebody had moved away
//! beside the restored one, where SQLite replays it into the wrong file.
//!
//! These tests run the real binary against real files: every defect here is a
//! statement about what is on disk after the process has exited. Databases that
//! must be accepted are built by the real migrations.
//!
//! A process killed between two renames cannot be timed from outside, so the
//! interrupted states are laid out here by hand, record included: its name and
//! format are what a later version has to be able to read. That the command
//! really leaves these states is proven beside it, in `restore_swap.rs`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use rg_db::sea_orm::{self, ConnectionTrait};

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_plombir-git"))
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("run `plombir-git {}`: {error}", args.join(" ")))
}

fn restore(target: &Path, input: &Path, force: bool) -> Output {
    let url = url(target);
    let mut args = vec!["restore-db", utf8(input), "--db-url", &url];
    if force {
        args.push("--force");
    }
    run(&args)
}

fn diagnostic(output: &Output) -> String {
    format!(
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn utf8(path: &Path) -> &str {
    path.to_str().expect("temporary paths are UTF-8")
}

fn url(path: &Path) -> String {
    format!("sqlite://{}?mode=rwc", path.display())
}

fn beside(path: &Path, suffix: &str) -> PathBuf {
    PathBuf::from(format!("{}{suffix}", path.display()))
}

fn bytes(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

/// Every name in `dir` except the process leases, which persist by design.
fn names(dir: &Path) -> BTreeSet<String> {
    std::fs::read_dir(dir)
        .expect("list the instance directory")
        .map(|entry| entry.expect("read a directory entry").file_name())
        .map(|name| name.into_string().expect("temporary names are UTF-8"))
        .filter(|name| !name.ends_with(".plombir-git.lock"))
        .collect()
}

/// What every file in `dir` holds, the leases aside.
fn contents(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    names(dir)
        .into_iter()
        .map(|name| {
            let content = bytes(&dir.join(&name));
            (name, content)
        })
        .collect()
}

/// The names `after` has and `before` does not.
fn added(before: &BTreeSet<String>, after: &BTreeSet<String>) -> Vec<String> {
    after.difference(before).cloned().collect()
}

async fn open(path: &Path) -> sea_orm::DatabaseConnection {
    rg_db::connect_with_pool(&url(path), rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
        .await
        .unwrap_or_else(|error| panic!("open {}: {error:#}", path.display()))
}

async fn execute(db: &sea_orm::DatabaseConnection, statement: &str) {
    db.execute_unprepared(statement)
        .await
        .unwrap_or_else(|error| panic!("run `{statement}`: {error}"));
}

/// The file real migrations leave, built once per test process.
async fn migrated_file() -> &'static [u8] {
    static FILE: tokio::sync::OnceCell<Vec<u8>> = tokio::sync::OnceCell::const_new();
    FILE.get_or_init(|| async {
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let path = scratch.path().join("migrated.db");
        let db = open(&path).await;
        rg_db::run_migrations(&db)
            .await
            .expect("migrate the fixture");
        db.close().await.expect("close the migrated fixture");
        bytes(&path)
    })
    .await
}

/// An instance database, and a row that says which one it is.
async fn seed(path: &Path, marker: &str) -> sea_orm::DatabaseConnection {
    std::fs::write(path, migrated_file().await).expect("write the migrated fixture");
    let db = open(path).await;
    execute(&db, "CREATE TABLE marker (value TEXT NOT NULL)").await;
    // Into the database file, so that what follows is all the log holds.
    execute(&db, "PRAGMA wal_checkpoint(TRUNCATE)").await;
    execute(
        &db,
        &format!("INSERT INTO marker (value) VALUES ('{marker}')"),
    )
    .await;
    db
}

async fn seed_closed(path: &Path, marker: &str) {
    seed(path, marker)
        .await
        .close()
        .await
        .expect("close the fixture");
    // `close` answers before the connection has let go of the file, and a
    // restore refuses a database that is still open.
    let lock = std::fs::File::open(format!("{}.open.plombir-git.lock", path.display()))
        .expect("open the lock file of the fixture");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while lock.try_lock().is_err() {
        assert!(
            std::time::Instant::now() < deadline,
            "the closed fixture still holds its lock"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

async fn marker(path: &Path) -> String {
    let db = open(path).await;
    let value = db
        .query_one_raw(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "SELECT value FROM marker",
        ))
        .await
        .unwrap_or_else(|error| panic!("read the marker of {}: {error}", path.display()))
        .expect("the marker row")
        .try_get::<String>("", "value")
        .expect("decode the marker");
    db.close().await.expect("close the inspected database");
    value
}

/// Leave at `target` what a killed server leaves: a database whose rows are
/// still only in its write-ahead log.
async fn seed_crashed(target: &Path, marker: &str) {
    let scratch = tempfile::tempdir().expect("a scratch directory");
    let source = scratch.path().join("live.db");
    let live = seed(&source, marker).await;
    std::fs::copy(&source, target).expect("copy the database file");
    std::fs::copy(beside(&source, "-wal"), beside(target, "-wal")).expect("copy the WAL");
    live.close().await.expect("close the fixture");
    assert!(
        std::fs::metadata(beside(target, "-wal")).unwrap().len() > 0,
        "the fixture must leave rows in the WAL"
    );
}

/// As SeaORM creates it.
const MIGRATION_TABLE: &str = "CREATE TABLE seaql_migrations \
     (version VARCHAR NOT NULL PRIMARY KEY, applied_at BIGINT NOT NULL)";

async fn applied_migrations(path: &Path) -> Vec<String> {
    let db = open(path).await;
    let versions = db
        .query_all_raw(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "SELECT version FROM seaql_migrations",
        ))
        .await
        .expect("read the migration table")
        .iter()
        .map(|row| row.try_get("", "version").expect("a migration name"))
        .collect();
    db.close().await.expect("close the inspected database");
    versions
}

/// A file that is not a Plombir Git database is refused before anything in the
/// instance directory changes.
#[tokio::test]
async fn restore_force_refuses_an_unusable_backup_and_leaves_the_database_alone() {
    let backups = tempfile::tempdir().expect("a backup directory");

    let text = backups.path().join("notes.db");
    std::fs::write(&text, "these are not my backups").unwrap();

    let empty = backups.path().join("empty.db");
    std::fs::write(&empty, "").unwrap();

    let whole = backups.path().join("whole.db");
    let db = seed(&whole, "backup").await;
    for _ in 0..40 {
        execute(
            &db,
            "INSERT INTO marker (value) VALUES (printf('%.2000c', 'x'))",
        )
        .await;
    }
    db.close().await.unwrap();
    let truncated = backups.path().join("truncated.db");
    let content = bytes(&whole);
    std::fs::write(&truncated, &content[..content.len() / 2]).unwrap();

    let foreign = backups.path().join("foreign.db");
    let db = open(&foreign).await;
    execute(&db, "CREATE TABLE bookmarks (url TEXT)").await;
    db.close().await.unwrap();

    let unmigrated = backups.path().join("unmigrated.db");
    let db = open(&unmigrated).await;
    execute(&db, MIGRATION_TABLE).await;
    db.close().await.unwrap();

    // SeaORM keeps this table for every program that uses it.
    let foreign_seaorm = backups.path().join("foreign-seaorm.db");
    let db = open(&foreign_seaorm).await;
    execute(&db, MIGRATION_TABLE).await;
    execute(
        &db,
        "INSERT INTO seaql_migrations (version, applied_at) VALUES ('m20220101_000001_create_table', 1)",
    )
    .await;
    execute(&db, "CREATE TABLE cake (id INTEGER PRIMARY KEY)").await;
    db.close().await.unwrap();

    // The complete history of this project and none of its tables.
    let history_only = backups.path().join("history-only.db");
    let db = open(&history_only).await;
    execute(&db, MIGRATION_TABLE).await;
    for version in applied_migrations(&whole).await {
        execute(
            &db,
            &format!("INSERT INTO seaql_migrations (version, applied_at) VALUES ('{version}', 1)"),
        )
        .await;
    }
    db.close().await.unwrap();

    let newer = backups.path().join("newer.db");
    let db = seed(&newer, "backup").await;
    execute(
        &db,
        "INSERT INTO seaql_migrations (version, applied_at) VALUES ('m20990101_000001_not_written_yet', 1)",
    )
    .await;
    db.close().await.unwrap();

    for (what, input) in [
        ("a text file", &text),
        ("an empty file", &empty),
        ("a truncated database", &truncated),
        ("another program's database", &foreign),
        ("a database no migration was applied to", &unmigrated),
        ("another SeaORM program's database", &foreign_seaorm),
        ("a migration table without the tables", &history_only),
        ("the database of a newer version", &newer),
    ] {
        let instance = tempfile::tempdir().expect("an instance directory");
        let target = instance.path().join("plombir-git.db");
        seed_crashed(&target, "live").await;
        let wal = beside(&target, "-wal");
        let before = (bytes(&target), bytes(&wal), names(instance.path()));
        let input_before = bytes(input);

        let result = restore(&target, input, true);
        let text = diagnostic(&result);

        assert!(
            !result.status.success(),
            "{what} was accepted as a backup:\n{text}"
        );
        assert!(
            text.contains(utf8(input)),
            "the refusal of {what} must name the file:\n{text}"
        );
        assert!(
            before == (bytes(&target), bytes(&wal), names(instance.path())),
            "refusing {what} changed the instance directory:\n{text}"
        );
        assert_eq!(bytes(input), input_before, "{what}: the input changed");
        if input == &newer {
            assert!(
                text.contains("newer version") && text.contains("m20990101_000001_not_written_yet"),
                "the operator must learn that the backup is not damaged:\n{text}"
            );
        }
        assert_eq!(marker(&target).await, "live", "{what}:\n{text}");
    }
}

/// The database a restore replaces is renamed together with its write-ahead
/// log, so it still opens with everything it held; what takes its place is
/// readable by its owner alone, whatever mode the backup had.
#[tokio::test]
async fn restore_force_keeps_the_previous_database_and_installs_an_owner_only_one() {
    let instance = tempfile::tempdir().expect("an instance directory");
    let target = instance.path().join("plombir-git.db");
    seed_crashed(&target, "previous").await;
    let backups = tempfile::tempdir().expect("a backup directory");
    let backup = backups.path().join("backup.db");
    seed_closed(&backup, "restored").await;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&backup, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    let before = names(instance.path());

    let result = restore(&target, &backup, true);
    let text = diagnostic(&result);
    assert!(result.status.success(), "{text}");
    assert_eq!(
        bytes(&target),
        bytes(&backup),
        "the restored database is not the backup"
    );
    assert!(!beside(&target, "-wal").exists(), "the old WAL is in place");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600,
            "the restored database must not inherit the backup's mode"
        );
    }

    let kept: Vec<String> = added(&before, &names(instance.path()))
        .into_iter()
        .filter(|name| !name.ends_with("-wal"))
        .collect();
    assert_eq!(kept.len(), 1, "one copy of the previous database: {kept:?}");
    assert!(
        text.contains(&kept[0]),
        "the operator must be told where the previous database is:\n{text}"
    );
    assert_eq!(marker(&instance.path().join(&kept[0])).await, "previous");
    assert_eq!(marker(&target).await, "restored");
}

/// The full-text index is derived from the tables and `rebuild-fts` recreates
/// it, so damage confined to it does not make the only backup unusable.
#[tokio::test]
async fn restore_accepts_a_backup_whose_full_text_index_is_damaged() {
    let backups = tempfile::tempdir().expect("a backup directory");
    let backup = backups.path().join("backup.db");
    let db = seed(&backup, "restored").await;
    execute(
        &db,
        "CREATE VIRTUAL TABLE notes_fts USING fts5(title, body)",
    )
    .await;
    execute(
        &db,
        "INSERT INTO notes_fts (title, body) VALUES ('hello', 'world')",
    )
    .await;
    execute(&db, "UPDATE notes_fts_content SET c0 = 'something else'").await;
    db.close().await.unwrap();
    let instance = tempfile::tempdir().expect("an instance directory");
    let target = instance.path().join("plombir-git.db");

    let result = restore(&target, &backup, false);
    let text = diagnostic(&result);
    assert!(result.status.success(), "{text}");
    assert!(
        text.contains("rebuild-fts"),
        "the operator must be told how to repair the index:\n{text}"
    );
    assert_eq!(marker(&target).await, "restored");
}

/// The damaged database was moved away by hand and its `-wal` was not. No
/// `--force` is needed then, and the log of the old database must not be
/// replayed into the restored one.
#[tokio::test]
async fn restore_without_force_does_not_leave_a_foreign_wal_beside_the_database() {
    let instance = tempfile::tempdir().expect("an instance directory");
    let target = instance.path().join("plombir-git.db");
    seed_crashed(&target, "previous").await;
    std::fs::remove_file(&target).unwrap();
    std::fs::write(beside(&target, "-shm"), b"stale shared memory").unwrap();
    let stale_wal = bytes(&beside(&target, "-wal"));
    let backups = tempfile::tempdir().expect("a backup directory");
    let backup = backups.path().join("backup.db");
    seed_closed(&backup, "restored").await;
    let before = names(instance.path());

    let result = restore(&target, &backup, false);
    let text = diagnostic(&result);
    assert!(result.status.success(), "{text}");
    for suffix in ["-wal", "-shm", "-journal"] {
        assert!(
            !beside(&target, suffix).exists(),
            "a foreign `{suffix}` is beside the restored database:\n{text}"
        );
    }
    let kept_wal = added(&before, &names(instance.path()))
        .into_iter()
        .find(|name| name.ends_with("-wal"))
        .unwrap_or_else(|| panic!("the orphaned WAL was deleted, not set aside:\n{text}"));
    assert_eq!(bytes(&instance.path().join(kept_wal)), stale_wal);
    assert_eq!(marker(&target).await, "restored");
}

/// A database file copied without its `-wal` is missing whatever was only in
/// the log, so the pair is refused rather than half of it restored.
#[tokio::test]
async fn restore_refuses_a_backup_whose_rows_are_still_in_its_wal() {
    let backups = tempfile::tempdir().expect("a backup directory");
    let backup = backups.path().join("copied-by-hand.db");
    seed_crashed(&backup, "in the log").await;
    let instance = tempfile::tempdir().expect("an instance directory");
    let target = instance.path().join("plombir-git.db");

    let result = restore(&target, &backup, false);
    let text = diagnostic(&result);
    assert!(!result.status.success(), "{text}");
    assert!(text.contains("copied-by-hand.db-wal"), "{text}");
    assert!(names(instance.path()).is_empty(), "{text}");
}

/// `backup-db --force` replaces the previous backup with a finished one or not
/// at all: a snapshot that fails halfway must not have cost the last good copy.
#[tokio::test]
async fn backup_force_that_fails_keeps_the_previous_backup() {
    let instance = tempfile::tempdir().expect("an instance directory");
    let source = instance.path().join("plombir-git.db");
    // Not the migrated fixture: pages its migrations freed would be reused,
    // and the last page would not be known to hold rows of `marker`.
    let db = open(&source).await;
    execute(&db, "CREATE TABLE marker (value TEXT NOT NULL)").await;
    for _ in 0..40 {
        execute(
            &db,
            "INSERT INTO marker (value) VALUES (printf('%.2000c', 'x'))",
        )
        .await;
    }
    db.close().await.unwrap();
    // The last page belongs to `marker`: the schema still reads, so every
    // check made before the snapshot passes and `VACUUM INTO` is what fails.
    let mut content = bytes(&source);
    let last_page = content.len() - 4096;
    content[last_page..].fill(0xff);
    std::fs::write(&source, content).unwrap();

    let backups = tempfile::tempdir().expect("a backup directory");
    let output = backups.path().join("backup.db");
    seed_closed(&output, "last good copy").await;
    let before = (bytes(&output), names(backups.path()));

    let source_url = url(&source);
    let result = run(&[
        "backup-db",
        utf8(&output),
        "--db-url",
        &source_url,
        "--force",
    ]);
    let text = diagnostic(&result);
    assert!(!result.status.success(), "{text}");
    assert!(
        text.contains("VACUUM INTO"),
        "the fixture must fail in the snapshot itself:\n{text}"
    );
    assert!(
        output.exists() && before == (bytes(&output), names(backups.path())),
        "a failed backup changed the previous one:\n{text}"
    );
    assert_eq!(marker(&output).await, "last good copy");
}

/// The record `restore-db` leaves beside the database while it renames files.
fn record(target: &Path) -> PathBuf {
    beside(target, ".restore-in-progress")
}

const KEPT: &str = "plombir-git.db.before-restore-20261226-101112";
const STAGED: &str = "plombir-git.db.restoring-00112233445566aa";
const SUFFIXES: [&str; 4] = ["", "-wal", "-shm", "-journal"];

/// The record of [`interrupt_a_restore`].
fn a_record() -> serde_json::Value {
    sealed(serde_json::json!({
        "version": 1, "staged": STAGED, "kept": KEPT, "files": SUFFIXES,
    }))
}

/// `record` with the checksum a `restore-db` that meant it would have written.
fn sealed(mut record: serde_json::Value) -> serde_json::Value {
    let fields = serde_json::json!([
        record["version"],
        record["staged"],
        record["kept"],
        record["files"],
    ])
    .to_string();
    let id = gix::objs::compute_hash(
        gix::hash::Kind::Sha1,
        gix::objs::Kind::Blob,
        fields.as_bytes(),
    )
    .unwrap();
    record["checksum"] = id.to_string().into();
    record
}

/// Leave what a `restore-db` killed after `moved` renames leaves: a database
/// with every sidecar, whose row is only in the log, partly set aside.
async fn interrupt_a_restore(target: &Path, backup: &Path, moved: usize) {
    seed_crashed(target, "previous").await;
    std::fs::write(beside(target, "-shm"), b"stale shared memory").unwrap();
    // A zeroed header: present, and nothing SQLite would roll back.
    std::fs::write(beside(target, "-journal"), [0u8; 512]).unwrap();
    let directory = target.parent().expect("the instance directory");
    std::fs::copy(backup, directory.join(STAGED)).unwrap();
    std::fs::write(record(target), a_record().to_string()).unwrap();
    for suffix in &SUFFIXES[..moved] {
        std::fs::rename(
            beside(target, suffix),
            directory.join(format!("{KEPT}{suffix}")),
        )
        .unwrap();
    }
}

/// Databases, by name, that a restore set aside in `dir`.
fn kept_databases(dir: &Path) -> Vec<String> {
    names(dir)
        .into_iter()
        .filter(|name| name.contains(".before-restore-"))
        .filter(|name| !SUFFIXES[1..].iter().any(|suffix| name.ends_with(suffix)))
        .collect()
}

fn assert_no_leftovers(dir: &Path, text: &str) {
    let left: Vec<String> = names(dir)
        .into_iter()
        .filter(|name| name.contains(".restoring-") || name.contains(".restore-in-progress"))
        .collect();
    assert!(left.is_empty(), "the restore left {left:?} behind:\n{text}");
}

/// Killed after any of its renames, the command is run again. It puts the
/// database and its log back under one name, for which it does not need the
/// backup, says so, and starts nothing new; the run after that restores.
#[tokio::test]
async fn an_interrupted_restore_is_undone_without_the_backup_and_without_a_new_one() {
    let backups = tempfile::tempdir().expect("a backup directory");
    let backup = backups.path().join("backup.db");
    seed_closed(&backup, "restored").await;
    let lost = backups.path().join("lost.db");

    for moved in 0..=SUFFIXES.len() {
        for input in [&backup, &lost] {
            let instance = tempfile::tempdir().expect("an instance directory");
            let target = instance.path().join("plombir-git.db");
            interrupt_a_restore(&target, &backup, moved).await;

            let undone = restore(&target, input, true);
            let text = format!("after {moved} renames:\n{}", diagnostic(&undone));
            assert!(
                !undone.status.success() && text.contains("undid the interrupted restore"),
                "the backup is not in place, and the operator must learn why:\n{text}"
            );
            assert_no_leftovers(instance.path(), &text);
            assert!(kept_databases(instance.path()).is_empty(), "{text}");
            for suffix in &SUFFIXES {
                assert!(beside(&target, suffix).exists(), "`{suffix}`: {text}");
            }
            assert_eq!(marker(&target).await, "previous", "{text}");

            let result = restore(&target, &backup, true);
            let text = format!("after {moved} renames:\n{}", diagnostic(&result));
            assert!(result.status.success(), "{text}");
            assert_eq!(bytes(&target), bytes(&backup), "{text}");
            let kept = kept_databases(instance.path());
            assert_eq!(kept.len(), 1, "one previous database, {kept:?}, {text}");
            let migrate = run(&["migrate", "--db-url", &url(&target)]);
            assert!(migrate.status.success(), "{text}{}", diagnostic(&migrate));
            assert_eq!(marker(&target).await, "restored", "{text}");
        }
    }
}

/// Killed between the last rename and the removal of the record: the backup is
/// already in place, and any `restore-db` confirms it. Only the one that asked
/// for this very backup succeeds; the others have restored nothing.
#[tokio::test]
async fn a_restore_interrupted_after_its_last_rename_is_finished_and_no_other_begun() {
    let backups = tempfile::tempdir().expect("a backup directory");
    let backup = backups.path().join("backup.db");
    seed_closed(&backup, "restored").await;
    let other = backups.path().join("other.db");
    seed_closed(&other, "other").await;
    let lost = backups.path().join("lost.db");

    for input in [&backup, &other, &lost] {
        let instance = tempfile::tempdir().expect("an instance directory");
        let target = instance.path().join("plombir-git.db");
        interrupt_a_restore(&target, &backup, SUFFIXES.len()).await;
        std::fs::rename(instance.path().join(STAGED), &target).unwrap();

        let finished = restore(&target, input, true);
        let text = diagnostic(&finished);
        assert_eq!(finished.status.success(), input == &backup, "{text}");
        assert!(text.contains("interrupted restore"), "{text}");
        assert_eq!(bytes(&target), bytes(&backup), "{text}");
        assert_eq!(kept_databases(instance.path()), [KEPT], "{text}");
        assert_no_leftovers(instance.path(), &text);
        assert_eq!(marker(&instance.path().join(KEPT)).await, "previous");

        if input == &other {
            let replaced = restore(&target, &other, true);
            let text = diagnostic(&replaced);
            assert!(replaced.status.success(), "{text}");
            assert_eq!(bytes(&target), bytes(&other), "{text}");
            assert_eq!(kept_databases(instance.path()).len(), 2, "{text}");
        }
    }
}

/// A record that reads as JSON is not yet one this command wrote, and one that
/// it wrote may no longer describe what is on disk. Recovery deletes and
/// renames by it, so a doubt about either leaves every file as it is.
#[tokio::test]
async fn a_record_that_cannot_be_trusted_changes_nothing() {
    let backups = tempfile::tempdir().expect("a backup directory");
    let backup = backups.path().join("backup.db");
    seed_closed(&backup, "restored").await;
    // Sealed again, so each is refused for what it says and not for damage.
    let with = |field: &str, value: serde_json::Value| {
        let mut record = a_record();
        record[field] = value;
        sealed(record).to_string()
    };
    let damaged = |field: &str, value: serde_json::Value| {
        let mut record = a_record();
        record[field] = value;
        record.to_string()
    };
    // Every instance below has this set of an earlier restore as well.
    let older = "plombir-git.db.before-restore-20200102-030405";
    let mut without_a_checksum = a_record();
    without_a_checksum
        .as_object_mut()
        .unwrap()
        .remove("checksum");
    // The format without a version named every file by itself.
    let free_form = |staged: &str| {
        let moves: Vec<_> = SUFFIXES
            .iter()
            .map(|suffix| {
                serde_json::json!({
                    "from": format!("plombir-git.db{suffix}"),
                    "to": format!("{KEPT}{suffix}"),
                })
            })
            .collect();
        serde_json::json!({ "staged": staged, "moves": moves }).to_string()
    };
    let whole = a_record().to_string();

    // What the record says, how many files were moved, and one that is gone.
    for (what, record_text, moved, lost) in [
        (
            "the copy is the database",
            free_form("plombir-git.db"),
            0,
            None,
        ),
        (
            "a file is gone, free form",
            free_form(STAGED),
            1,
            Some("plombir-git.db-journal"),
        ),
        (
            "the copy is the database",
            with("staged", "plombir-git.db".into()),
            0,
            None,
        ),
        (
            "the copy is the record",
            with("staged", "plombir-git.db.restore-in-progress".into()),
            0,
            None,
        ),
        (
            "the copy is a kept file",
            with("staged", KEPT.into()),
            1,
            None,
        ),
        (
            "the copy is elsewhere",
            with(
                "staged",
                "../plombir-git.db.restoring-00112233445566aa".into(),
            ),
            0,
            None,
        ),
        (
            "the copy is below",
            with("staged", "plombir-git.db.restoring-/../../x".into()),
            0,
            None,
        ),
        ("no name for the copy", with("staged", "".into()), 0, None),
        (
            "the kept name is the database",
            with("kept", "plombir-git.db".into()),
            1,
            None,
        ),
        (
            "the kept name is another one",
            with(
                "kept",
                "plombir-git.db.before-restore-20261226-101113".into(),
            ),
            1,
            None,
        ),
        (
            "the kept name is a path",
            with(
                "kept",
                "plombir-git.db.before-restore-20261226-101112/x".into(),
            ),
            1,
            None,
        ),
        (
            "a file twice",
            with(
                "files",
                serde_json::json!(["", "", "-wal", "-shm", "-journal"]),
            ),
            1,
            None,
        ),
        (
            "an unknown file",
            with(
                "files",
                serde_json::json!(["", "-wal", "-shm", "-journal", "-other"]),
            ),
            1,
            None,
        ),
        (
            "a moved file is not listed",
            with("files", serde_json::json!(["", "-shm", "-journal"])),
            2,
            None,
        ),
        ("another version", with("version", 2.into()), 1, None),
        (
            "damaged into the name of an older set",
            damaged("kept", older.into()),
            1,
            None,
        ),
        (
            "damaged in the name of the copy",
            damaged("staged", "plombir-git.db.restoring-00112233445566ab".into()),
            1,
            None,
        ),
        (
            "damaged in the files",
            damaged("files", serde_json::json!(["", "-wal", "-shm"])),
            1,
            None,
        ),
        (
            "damaged in the checksum",
            damaged("checksum", "0".repeat(40).into()),
            1,
            None,
        ),
        ("no checksum", without_a_checksum.to_string(), 1, None),
        ("an unknown field", with("then", "delete".into()), 1, None),
        (
            "half a record",
            whole[..whole.len() / 2].to_string(),
            1,
            None,
        ),
        (
            "a file is gone",
            whole.clone(),
            1,
            Some("plombir-git.db-wal"),
        ),
        ("the copy is gone", whole.clone(), 1, Some(STAGED)),
        (
            "the previous database is gone",
            whole.clone(),
            1,
            Some(KEPT),
        ),
    ] {
        let instance = tempfile::tempdir().expect("an instance directory");
        let target = instance.path().join("plombir-git.db");
        interrupt_a_restore(&target, &backup, moved).await;
        std::fs::write(record(&target), &record_text).unwrap();
        std::fs::write(instance.path().join(older), b"an older database").unwrap();
        if let Some(lost) = lost {
            std::fs::remove_file(instance.path().join(lost)).unwrap();
        }
        let before = contents(instance.path());

        let result = restore(&target, &backup, true);
        let text = format!("{what}: {record_text}\n{}", diagnostic(&result));
        assert!(!result.status.success(), "{text}");
        assert!(text.contains(".restore-in-progress"), "{text}");
        assert!(text.contains("nothing was changed"), "{text}");
        assert!(
            contents(instance.path()) == before,
            "the files changed:\n{text}"
        );
    }
}

/// `backup-db` runs against a live server and takes no lease of its own, so
/// only the restore's exclusion of open files keeps the two apart, whichever
/// comes first.
#[tokio::test]
async fn an_online_command_and_a_restore_exclude_each_other() {
    let backups = tempfile::tempdir().expect("a backup directory");
    let backup = backups.path().join("backup.db");
    seed_closed(&backup, "restored").await;
    let instance = tempfile::tempdir().expect("an instance directory");
    let target = instance.path().join("plombir-git.db");
    seed_closed(&target, "live").await;
    let target_url = url(&target);
    let snapshot = backups.path().join("snapshot.db");

    let restoring = rg_db::sqlite_process_guard::acquire_restore(&target_url).unwrap();
    let result = run(&["backup-db", utf8(&snapshot), "--db-url", &target_url]);
    let text = diagnostic(&result);
    assert!(!result.status.success(), "{text}");
    assert!(text.contains("restore-db"), "{text}");
    assert!(!snapshot.exists(), "{text}");
    drop(restoring);

    let pool = open(&target).await;
    let before = contents(instance.path());
    let result = restore(&target, &backup, true);
    let text = diagnostic(&result);
    assert!(!result.status.success(), "{text}");
    assert!(contents(instance.path()) == before, "{text}");
    pool.close().await.expect("close the online pool");

    let result = restore(&target, &backup, true);
    assert!(result.status.success(), "{}", diagnostic(&result));
    assert_eq!(marker(&target).await, "restored");
}

/// What is at the target, an unfinished restore included, may change until the
/// lease is held, so nothing is concluded from it before.
#[tokio::test]
async fn restore_looks_at_the_target_only_under_its_lease() {
    let backups = tempfile::tempdir().expect("a backup directory");
    let backup = backups.path().join("backup.db");
    seed_closed(&backup, "restored").await;
    let instance = tempfile::tempdir().expect("an instance directory");
    let target = instance.path().join("plombir-git.db");
    seed_closed(&target, "live").await;

    let other = rg_db::sqlite_process_guard::acquire_restore(&url(&target)).unwrap();
    let result = restore(&target, &backup, false);
    let text = diagnostic(&result);
    assert!(!result.status.success(), "{text}");
    assert!(
        text.contains("held by another Plombir Git process") && !text.contains("already exists"),
        "{text}"
    );
    drop(other);
    assert_eq!(marker(&target).await, "live");
}

/// While the record is there nothing else opens the database, not even on an
/// instance without repositories, where a missing database reads as a clean
/// installation. The address is a symlink, whose target the restore moved.
#[tokio::test]
async fn no_command_opens_a_database_whose_restore_was_interrupted() {
    let backups = tempfile::tempdir().expect("a backup directory");
    let backup = backups.path().join("backup.db");
    seed_closed(&backup, "restored").await;
    let instance = tempfile::tempdir().expect("an instance directory");
    let target = instance.path().join("plombir-git.db");
    interrupt_a_restore(&target, &backup, 1).await;
    let elsewhere = tempfile::tempdir().expect("a directory with the configured path");
    #[cfg(unix)]
    let configured = {
        let link = elsewhere.path().join("configured.db");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        link
    };
    #[cfg(not(unix))]
    let configured = target.clone();
    let configured_url = url(&configured);

    // An occupied port, so a `serve` that does not refuse exits all the same.
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").expect("reserve an HTTP port");
    let http_addr = occupied.local_addr().unwrap().to_string();
    let repos = elsewhere.path().join("repos");
    let host_key = elsewhere.path().join("host_ed25519");
    let snapshot = elsewhere.path().join("snapshot.db");
    let before = names(instance.path());
    for args in [
        vec![
            "serve",
            "--repo-root",
            utf8(&repos),
            "--http-addr",
            &http_addr,
            "--ssh-addr",
            "127.0.0.1:0",
            "--host-key",
            utf8(&host_key),
            "--jwt-secret",
            "test-jwt-secret-long-enough-for-startup-validation",
            "--encryption-key",
            "test-at-rest-key-independent-from-the-jwt-secret",
            "--db-url",
            &configured_url,
        ],
        vec!["migrate", "--db-url", &configured_url],
        vec!["rebuild-fts", "--db-url", &configured_url],
        vec!["backup-db", utf8(&snapshot), "--db-url", &configured_url],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_plombir-git"))
            .args(&args)
            .current_dir(elsewhere.path())
            .output()
            .expect("run plombir-git");
        let text = format!("{}:\n{}", args[0], diagnostic(&output));
        assert!(!output.status.success(), "{text}");
        assert!(
            text.contains("restore-db") && text.contains(".restore-in-progress"),
            "the refusal must say what happened and what to run:\n{text}"
        );
        assert_eq!(names(instance.path()), before, "{text}");
        assert!(!snapshot.exists(), "{text}");
    }

    let undone = restore(&configured, &backup, true);
    assert!(!undone.status.success(), "{}", diagnostic(&undone));
    assert_eq!(marker(&target).await, "previous");
    let result = restore(&configured, &backup, true);
    let text = diagnostic(&result);
    assert!(result.status.success(), "{text}");
    assert_eq!(marker(&target).await, "restored", "{text}");
    let kept = kept_databases(instance.path());
    assert_eq!(kept.len(), 1, "{kept:?}\n{text}");
    assert_eq!(marker(&instance.path().join(&kept[0])).await, "previous");
}

/// Something wrote a database to the vacated path — an older version that does
/// not know the record would. Neither file can be chosen for the operator.
#[tokio::test]
async fn an_interrupted_restore_is_not_undone_over_a_newer_database() {
    let backups = tempfile::tempdir().expect("a backup directory");
    let backup = backups.path().join("backup.db");
    seed_closed(&backup, "restored").await;
    let instance = tempfile::tempdir().expect("an instance directory");
    let target = instance.path().join("plombir-git.db");
    interrupt_a_restore(&target, &backup, SUFFIXES.len()).await;
    // Copied in: this version opens no database beside such a record.
    let newer = backups.path().join("newer.db");
    seed_closed(&newer, "written since").await;
    std::fs::copy(&newer, &target).expect("put another database in place");
    let before = contents(instance.path());

    let result = restore(&target, &backup, true);
    let text = diagnostic(&result);
    assert!(!result.status.success(), "{text}");
    assert!(text.contains(KEPT), "{text}");
    assert!(contents(instance.path()) == before, "{text}");
}

/// The backup is in place and its name may still be lost with the power. That
/// is neither a success nor a reason to take the file away again.
#[cfg(unix)]
#[tokio::test]
async fn a_backup_whose_directory_cannot_be_synced_is_reported_and_kept() {
    use std::os::unix::fs::PermissionsExt;

    // SAFETY: `geteuid` reads the calling process's own credentials.
    if unsafe { libc::geteuid() } == 0 {
        // Permission bits mean nothing to root, so the sync would succeed.
        return;
    }
    let instance = tempfile::tempdir().expect("an instance directory");
    let source = instance.path().join("plombir-git.db");
    seed_closed(&source, "live").await;
    let backups = tempfile::tempdir().expect("a backup directory");
    let output = backups.path().join("backup.db");
    let set_mode = |mode| {
        std::fs::set_permissions(backups.path(), std::fs::Permissions::from_mode(mode)).unwrap();
    };

    // Files can be created and renamed here; the directory cannot be opened.
    set_mode(0o300);
    let source_url = url(&source);
    let result = run(&["backup-db", utf8(&output), "--db-url", &source_url]);
    set_mode(0o700);

    let text = diagnostic(&result);
    assert!(!result.status.success(), "{text}");
    assert!(
        text.contains("is in place") && text.contains("power loss"),
        "the operator must learn that the file is there:\n{text}"
    );
    assert_eq!(marker(&output).await, "live", "{text}");
}
