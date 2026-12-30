use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::process::{Command, Output};

use rg_db::sea_orm::{self, ConnectionTrait};

fn run_restore(database_url: &str, backup: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_plombir-git"))
        .args([
            "restore-db",
            backup.to_str().expect("temporary path must be UTF-8"),
            "--db-url",
            database_url,
            "--force",
        ])
        .output()
        .expect("run the standalone restore process")
}

fn command_output(output: &Output) -> String {
    format!(
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn bytes(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
struct MetadataSnapshot {
    dev: u64,
    ino: u64,
    mode: u32,
    nlink: u64,
    uid: u32,
    gid: u32,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
}

#[cfg(unix)]
impl MetadataSnapshot {
    fn read(path: &Path, follow_symlink: bool) -> Self {
        use std::os::unix::fs::MetadataExt;

        let metadata = if follow_symlink {
            std::fs::metadata(path)
        } else {
            std::fs::symlink_metadata(path)
        }
        .unwrap_or_else(|error| panic!("read metadata for {}: {error}", path.display()));
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
            mode: metadata.mode(),
            nlink: metadata.nlink(),
            uid: metadata.uid(),
            gid: metadata.gid(),
            size: metadata.size(),
            mtime: metadata.mtime(),
            mtime_nsec: metadata.mtime_nsec(),
        }
    }
}

#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
struct FileSnapshot {
    bytes: Vec<u8>,
    followed: MetadataSnapshot,
    directory_entry: MetadataSnapshot,
}

#[cfg(unix)]
impl FileSnapshot {
    fn read(path: &Path) -> Self {
        Self {
            bytes: bytes(path),
            followed: MetadataSnapshot::read(path, true),
            directory_entry: MetadataSnapshot::read(path, false),
        }
    }
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
enum SameFileAlias {
    Direct,
    Dot,
    DotDot,
    Symlink,
    Hardlink,
}

#[cfg(unix)]
fn same_file_target(alias: SameFileAlias, input: &Path) -> PathBuf {
    let parent = input.parent().unwrap();
    match alias {
        SameFileAlias::Direct => input.to_path_buf(),
        SameFileAlias::Dot => parent.join(".").join(input.file_name().unwrap()),
        SameFileAlias::DotDot => {
            let detour = parent.join("detour");
            std::fs::create_dir(&detour).unwrap();
            detour.join("..").join(input.file_name().unwrap())
        }
        SameFileAlias::Symlink => {
            use std::os::unix::fs::symlink;

            let target = parent.join("target-symlink.db");
            symlink(input, &target).unwrap();
            target
        }
        SameFileAlias::Hardlink => {
            let target = parent.join("target-hardlink.db");
            std::fs::hard_link(input, &target).unwrap();
            target
        }
    }
}

#[cfg(unix)]
#[test]
fn restore_rejects_every_same_file_alias_before_touching_database_files() {
    for alias in [
        SameFileAlias::Direct,
        SameFileAlias::Dot,
        SameFileAlias::DotDot,
        SameFileAlias::Symlink,
        SameFileAlias::Hardlink,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("backup.db");
        std::fs::write(&input, format!("original database for {alias:?}")).unwrap();
        let target = same_file_target(alias, &input);
        let wal = PathBuf::from(format!("{}-wal", target.display()));
        let shm = PathBuf::from(format!("{}-shm", target.display()));
        std::fs::write(&wal, format!("WAL for {alias:?}")).unwrap();
        std::fs::write(&shm, format!("SHM for {alias:?}")).unwrap();

        let canonical_target = target.canonicalize().unwrap();
        let lock = PathBuf::from(format!("{}.plombir-git.lock", canonical_target.display()));
        assert!(!lock.exists(), "test precondition failed for {alias:?}");

        let before = [
            FileSnapshot::read(&input),
            FileSnapshot::read(&target),
            FileSnapshot::read(&wal),
            FileSnapshot::read(&shm),
        ];
        let database_url = format!("sqlite://{}?mode=rwc", target.display());

        let rejected = run_restore(&database_url, &input);
        let rejected_output = command_output(&rejected);
        assert!(
            !rejected.status.success(),
            "{alias:?} unexpectedly restored:\n{rejected_output}"
        );
        assert!(
            rejected_output.contains("backup input and target database refer to the same file")
                && rejected_output
                    .contains("choose a different backup input or target database path"),
            "{alias:?} returned a non-actionable error:\n{rejected_output}"
        );

        assert_eq!(
            FileSnapshot::read(&input),
            before[0],
            "{alias:?} changed the backup input"
        );
        assert_eq!(
            FileSnapshot::read(&target),
            before[1],
            "{alias:?} changed the target entry"
        );
        assert_eq!(
            FileSnapshot::read(&wal),
            before[2],
            "{alias:?} changed the WAL"
        );
        assert_eq!(
            FileSnapshot::read(&shm),
            before[3],
            "{alias:?} changed the SHM"
        );
        assert!(
            !lock.exists(),
            "{alias:?} reached the process lease before the identity preflight"
        );
    }
}

#[tokio::test]
async fn restore_refuses_a_live_sqlite_pool_without_touching_any_database_file() {
    let dir = tempfile::tempdir().unwrap();
    let database_path = dir.path().join("plombir-git.db");
    let database_url = format!("sqlite://{}?mode=rwc", database_path.display());
    let wal_path = Path::new(&format!("{}-wal", database_path.display())).to_path_buf();
    let shm_path = Path::new(&format!("{}-shm", database_path.display())).to_path_buf();
    let lock_path =
        Path::new(&format!("{}.plombir-git.lock", database_path.display())).to_path_buf();
    let backup_path = dir.path().join("backup.db");
    let backup_url = format!("sqlite://{}?mode=rwc", backup_path.display());

    let backup = rg_db::connect_with_pool(&backup_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
        .await
        .unwrap();
    // `restore-db` takes only a database of this project.
    rg_db::run_migrations(&backup).await.unwrap();
    backup
        .execute_unprepared("CREATE TABLE marker (value TEXT NOT NULL)")
        .await
        .unwrap();
    backup
        .execute_unprepared("INSERT INTO marker (value) VALUES ('restored')")
        .await
        .unwrap();
    backup.close().await.unwrap();

    let server_guard = rg_db::sqlite_process_guard::acquire_server(&database_url)
        .unwrap()
        .unwrap();
    let live = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 4)
        .await
        .unwrap();
    live.execute_unprepared("CREATE TABLE marker (value TEXT NOT NULL)")
        .await
        .unwrap();
    live.execute_unprepared("INSERT INTO marker (value) VALUES ('live')")
        .await
        .unwrap();

    assert!(wal_path.is_file(), "the live pool must own a WAL file");
    assert!(shm_path.is_file(), "the live pool must own a SHM file");
    let before = [
        bytes(&database_path),
        bytes(&wal_path),
        bytes(&shm_path),
        bytes(&backup_path),
    ];

    let blocked = run_restore(&database_url, &backup_path);
    let blocked_output = command_output(&blocked);
    assert!(!blocked.status.success(), "{blocked_output}");
    assert!(
        blocked_output.contains("SQLite restore requires the Plombir Git server to be stopped"),
        "{blocked_output}"
    );
    assert_eq!(bytes(&database_path), before[0], "target database changed");
    assert_eq!(bytes(&wal_path), before[1], "WAL changed");
    assert_eq!(bytes(&shm_path), before[2], "SHM changed");
    assert_eq!(bytes(&backup_path), before[3], "backup input changed");
    assert!(
        lock_path.is_file(),
        "the persistent process-lease sidecar must not be cleaned up"
    );

    let live_row = live
        .query_one_raw(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "SELECT value FROM marker".to_owned(),
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(live_row.try_get::<String>("", "value").unwrap(), "live");
    live.close().await.unwrap();
    drop(server_guard);
    // `close` answers before the connections have let go of the file, and a
    // restore refuses a database that is still open.
    let open_lock =
        std::fs::File::open(format!("{}.open.plombir-git.lock", database_path.display())).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while open_lock.try_lock().is_err() {
        assert!(
            std::time::Instant::now() < deadline,
            "the closed pool still holds its lock"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    drop(open_lock);

    let restored = run_restore(&database_url, &backup_path);
    let restored_output = command_output(&restored);
    assert!(restored.status.success(), "{restored_output}");
    assert_eq!(bytes(&database_path), before[3]);
    assert!(!wal_path.exists(), "restore must remove the old WAL");
    assert!(!shm_path.exists(), "restore must remove the old SHM");
    assert!(
        lock_path.is_file(),
        "restore must preserve the process-lease sidecar"
    );

    let reopened = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
        .await
        .unwrap();
    let restored_row = reopened
        .query_one_raw(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "SELECT value FROM marker".to_owned(),
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        restored_row.try_get::<String>("", "value").unwrap(),
        "restored"
    );
}

#[cfg(unix)]
const HOLD_SHM_LOCK_PATH: &str = "PLOMBIR_TEST_HOLD_SHM_LOCK_PATH";

#[cfg(unix)]
const HOLD_SHM_LOCK_READY: &str = "PLOMBIR_TEST_HOLD_SHM_LOCK_READY";

#[cfg(unix)]
#[test]
fn hold_shm_lock_child() {
    use std::io::Read;
    use std::os::unix::io::AsRawFd;

    let Some(path) = std::env::var_os(HOLD_SHM_LOCK_PATH) else {
        return;
    };
    let ready_path = std::env::var_os(HOLD_SHM_LOCK_READY)
        .expect("ready marker path must be set for lock holder helper");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap_or_else(|error| panic!("open SHM sidecar {path:?}: {error}"));
    // Zero-initialize so platform-specific fields on libc::flock stay portable.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_WRLCK as _;
    lock.l_whence = libc::SEEK_SET as _;
    lock.l_start = 120;
    lock.l_len = 1;
    let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &mut lock) };
    assert_eq!(
        rc,
        0,
        "acquire POSIX write lock on {path:?}: {}",
        std::io::Error::last_os_error()
    );
    std::fs::write(&ready_path, b"ready")
        .unwrap_or_else(|error| panic!("write ready marker {ready_path:?}: {error}"));

    // Wait for parent stdin EOF, bounded by a 60s lifetime cap so the helper
    // can never linger as an orphan even if the parent dies unexpectedly.
    // Only a clean stdin EOF exits with status 0; poll errors or hitting the
    // lifetime cap fail loudly.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let mut stdin = std::io::stdin();
    let mut buf = [0u8; 64];
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "SHM lock holder helper hit 60s lifetime cap without stdin EOF"
        );
        let timeout_ms = remaining.as_millis().min(1000) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            panic!("poll(STDIN_FILENO) failed in SHM lock holder helper: {error}");
        }
        if ready == 0 {
            continue;
        }
        assert!(
            pfd.revents & (libc::POLLERR | libc::POLLNVAL) == 0,
            "unexpected poll error revents={:#x} on stdin in SHM lock holder helper",
            pfd.revents
        );
        if pfd.revents & libc::POLLIN != 0 {
            match stdin.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(error) => {
                    panic!("read(STDIN_FILENO) failed in SHM lock holder helper: {error}")
                }
            }
        } else if pfd.revents & libc::POLLHUP != 0 {
            break;
        }
    }
    drop(file);
}

#[cfg(unix)]
struct HeldShmLock {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    _ready_dir: tempfile::TempDir,
    reaped: bool,
}

#[cfg(unix)]
impl HeldShmLock {
    fn acquire(shm_path: &Path) -> Self {
        use std::process::Stdio;
        use std::time::{Duration, Instant};

        let ready_dir = tempfile::tempdir().expect("create private ready-marker directory");
        let ready_path = ready_dir.path().join("ready");
        let mut child = Command::new(std::env::current_exe().expect("current test executable"))
            .args(["--exact", "sqlite_restore_offline::hold_shm_lock_child"])
            .env(HOLD_SHM_LOCK_PATH, shm_path)
            .env(HOLD_SHM_LOCK_READY, &ready_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn SHM lock holder helper");

        let stdin = child.stdin.take();
        let mut guard = Self {
            child,
            stdin,
            _ready_dir: ready_dir,
            reaped: false,
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if ready_path.exists() {
                return guard;
            }
            match guard.child.try_wait() {
                Ok(Some(status)) => {
                    guard.reaped = true;
                    panic!("SHM lock holder helper exited before acquiring lock: {status}");
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Ok(None) => {
                    panic!("timed out waiting for SHM lock holder helper to acquire lock");
                }
                Err(error) => {
                    panic!("failed to inspect SHM lock holder helper: {error}");
                }
            }
        }
    }

    fn wait_after_eof(
        &mut self,
        timeout: std::time::Duration,
    ) -> std::io::Result<Option<std::process::ExitStatus>> {
        if self.reaped {
            return Ok(None);
        }
        drop(self.stdin.take());
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match self.child.try_wait()? {
                Some(status) => {
                    self.reaped = true;
                    return Ok(Some(status));
                }
                None if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                None => return Ok(None),
            }
        }
    }

    fn release(mut self) {
        let status = self
            .wait_after_eof(std::time::Duration::from_secs(10))
            .expect("wait for SHM lock holder helper after EOF")
            .expect("SHM lock holder helper did not exit within 10s after stdin EOF");
        assert!(
            status.success(),
            "SHM lock holder helper exited with {status}"
        );
    }
}

#[cfg(unix)]
impl Drop for HeldShmLock {
    fn drop(&mut self) {
        if self.reaped {
            return;
        }
        std::mem::drop(self.wait_after_eof(std::time::Duration::from_secs(5)));
    }
}

#[cfg(unix)]
async fn seed_live_database_with_closed_wal(database_path: &Path) -> (PathBuf, PathBuf) {
    let database_url = format!("sqlite://{}?mode=rwc", database_path.display());
    let wal_path = PathBuf::from(format!("{}-wal", database_path.display()));
    let shm_path = PathBuf::from(format!("{}-shm", database_path.display()));

    let live = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
        .await
        .unwrap();
    live.execute_unprepared("CREATE TABLE marker (value TEXT NOT NULL)")
        .await
        .unwrap();
    live.execute_unprepared("INSERT INTO marker (value) VALUES ('live')")
        .await
        .unwrap();
    let seeded_wal = bytes(&wal_path);
    let seeded_shm = bytes(&shm_path);
    live.close().await.unwrap();
    let open_lock =
        std::fs::File::open(format!("{}.open.plombir-git.lock", database_path.display())).unwrap();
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
    (wal_path, shm_path)
}

#[cfg(unix)]
async fn seed_restored_backup(backup_path: &Path) {
    let backup_url = format!("sqlite://{}?mode=rwc", backup_path.display());
    let backup = rg_db::connect_with_pool(&backup_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
        .await
        .unwrap();
    // `restore-db` takes only a database of this project.
    rg_db::run_migrations(&backup).await.unwrap();
    backup
        .execute_unprepared("CREATE TABLE marker (value TEXT NOT NULL)")
        .await
        .unwrap();
    backup
        .execute_unprepared("INSERT INTO marker (value) VALUES ('restored')")
        .await
        .unwrap();
    backup.close().await.unwrap();
}

#[cfg(unix)]
fn restoring_entries_in(dir: &Path) -> Vec<std::ffi::OsString> {
    std::fs::read_dir(dir)
        .expect("list target directory")
        .filter_map(|entry| {
            let name = entry.expect("read directory entry").file_name();
            name.to_string_lossy()
                .contains(".restoring-")
                .then_some(name)
        })
        .collect()
}

#[cfg(unix)]
fn assert_locked_shm_refuses_without_touching_files(
    restore_url: &str,
    real_db: &Path,
    real_wal: &Path,
    real_shm: &Path,
    backup_path: &Path,
) {
    let target_dir = real_db.parent().expect("target database parent directory");
    assert!(
        restoring_entries_in(target_dir).is_empty(),
        "unexpected pre-existing .restoring-* files in target directory"
    );

    let holder = HeldShmLock::acquire(real_shm);
    let before = [
        bytes(real_db),
        bytes(real_wal),
        bytes(real_shm),
        bytes(backup_path),
    ];
    let refused = run_restore(restore_url, backup_path);
    let refused_output = command_output(&refused);
    holder.release();

    assert!(!refused.status.success(), "{refused_output}");
    assert!(
        refused_output.contains("active process") && refused_output.contains("-shm"),
        "{refused_output}"
    );
    assert_eq!(bytes(real_db), before[0], "live database changed");
    assert_eq!(bytes(real_wal), before[1], "active WAL deleted");
    assert_eq!(bytes(real_shm), before[2], "active SHM deleted");
    assert_eq!(bytes(backup_path), before[3], "backup input changed");
    assert!(
        restoring_entries_in(target_dir).is_empty(),
        "refused restore left a .restoring-* staged file behind"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn restore_with_force_refuses_an_active_unleased_wal_without_touching_files() {
    let dir = tempfile::tempdir().unwrap();
    let backup_path = dir.path().join("backup.db");
    let database_path = dir.path().join("plombir-git.db");
    let database_url = format!("sqlite://{}?mode=rwc", database_path.display());

    seed_restored_backup(&backup_path).await;
    // Seed the target database, then close Plombir Git's own pool so neither
    // `.plombir-git.lock` nor `.open.plombir-git.lock` is held. A separate
    // helper process then holds a WAL write lock on `-shm` (byte 120, len 1),
    // just as an external SQLite process (sqlite3, a script, an older binary)
    // would.
    let (wal_path, shm_path) = seed_live_database_with_closed_wal(&database_path).await;
    assert_locked_shm_refuses_without_touching_files(
        &database_url,
        &database_path,
        &wal_path,
        &shm_path,
        &backup_path,
    );

    let restored = run_restore(&database_url, &backup_path);
    let restored_output = command_output(&restored);
    assert!(restored.status.success(), "{restored_output}");
    let reopened = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
        .await
        .unwrap();
    let restored_row = reopened
        .query_one_raw(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "SELECT value FROM marker".to_owned(),
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        restored_row.try_get::<String>("", "value").unwrap(),
        "restored"
    );
}

/// On Linux (where directories accept arbitrary non-UTF-8 byte names), prove
/// end-to-end that a UTF-8 symlink pointing into a non-UTF-8 directory still
/// inspects the real target's `-shm` sidecar before staging, refuses because
/// of the active `-shm` lock (not a later SQLite UTF-8 path error), leaves no
/// `.restoring-*` file behind, and preserves the symlink itself.
///
/// Post-unlock restore is not asserted here: `sqlx-sqlite` requires UTF-8
/// filenames when `open_file_for_inspection` opens the staged copy in that
/// directory.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn restore_with_force_refuses_an_active_unleased_wal_through_utf8_symlink_to_non_utf8_dir() {
    use std::ffi::{OsStr, OsString};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let backup_path = dir.path().join("backup.db");
    let seed_db = dir.path().join("seed.db");
    seed_restored_backup(&backup_path).await;
    let (seed_wal, seed_shm) = seed_live_database_with_closed_wal(&seed_db).await;

    let non_utf8_dir = dir.path().join(OsStr::from_bytes(b"non-utf8-\xff"));
    std::fs::create_dir(&non_utf8_dir).unwrap();
    let real_db = non_utf8_dir.join("plombir-git.db");
    let beside = |base: &Path, suffix: &str| -> PathBuf {
        let mut raw = OsString::from(base.as_os_str());
        raw.push(suffix);
        PathBuf::from(raw)
    };
    let real_wal = beside(&real_db, "-wal");
    let real_shm = beside(&real_db, "-shm");
    std::fs::copy(&seed_db, &real_db).unwrap();
    std::fs::copy(&seed_wal, &real_wal).unwrap();
    std::fs::copy(&seed_shm, &real_shm).unwrap();

    let link_db = dir.path().join("link.db");
    symlink(&real_db, &link_db).unwrap();
    let link_url = format!("sqlite://{}?mode=rwc", link_db.display());

    assert_locked_shm_refuses_without_touching_files(
        &link_url,
        &real_db,
        &real_wal,
        &real_shm,
        &backup_path,
    );
    assert!(
        std::fs::symlink_metadata(&link_db)
            .unwrap()
            .file_type()
            .is_symlink(),
        "restore replaced the symlink instead of its target"
    );
    assert_eq!(
        std::fs::read_link(&link_db).unwrap(),
        real_db,
        "symlink target changed during restore"
    );
}
