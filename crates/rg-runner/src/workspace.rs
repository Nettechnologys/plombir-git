//! Runner-owned job paths and recovery of work interrupted with the process.
//!
//! A normal job removes its checkout and transfer archives before returning,
//! but `SIGKILL`, the OOM killer and a container restart run none of that code.
//! Everything lives below one directory the runner chose for itself, so a
//! later runner process can safely retire entries that are too old to belong
//! to a live job. Keeping the producers and the sweep's recognisers here is
//! deliberate: a new filename must not silently land outside recovery.

use std::path::{Path, PathBuf};
use std::time::Duration;

const RUNNER_DIRECTORY: &str = "plombir-git-runner";
const JOBS_DIRECTORY: &str = "jobs";
const WORKSPACE_DOWNLOAD_SUFFIX: &str = ".workspace.download.tar";
const ARTIFACT_SUFFIX: &str = ".artifact.tar";
const CACHE_DOWNLOAD_SUFFIX: &str = ".cache.download.tar";
const CACHE_ARCHIVE_SUFFIX: &str = ".cache.tar";
/// See [`crate::job_mark`] for these three.
const MARK_SUFFIX: &str = ".job.lock";
const MARK_DRAFT_SUFFIX: &str = ".job.lock.new";
const PROCESSES_SUFFIX: &str = ".processes.lock";
/// Every file name a job writes beside its workspace, and so every one the
/// startup sweep has to recognise. A cache transfer is up to a gigabyte; one
/// left by a `SIGKILL` mid-transfer that no sweep knows stays in `TMPDIR`.
const OWNED_FILE_SUFFIXES: [&str; 7] = [
    WORKSPACE_DOWNLOAD_SUFFIX,
    ARTIFACT_SUFFIX,
    CACHE_DOWNLOAD_SUFFIX,
    CACHE_ARCHIVE_SUFFIX,
    MARK_SUFFIX,
    MARK_DRAFT_SUFFIX,
    PROCESSES_SUFFIX,
];

/// Longest execution deadline the server can hand an external runner.
pub(crate) const MAX_EXTERNAL_JOB_TIMEOUT_SECS: i64 = 86_400;

/// Twice the longest job deadline an external runner accepts (24 hours).
///
/// A second runner process can share `TMPDIR` during a rolling restart. Dating
/// entries instead of deleting the directory wholesale keeps that process's
/// live job, and the extra day also covers workspace download and publication
/// around the bounded execution itself.
pub(crate) const STALE_JOB_ENTRY_AGE: Duration =
    Duration::from_secs(2 * MAX_EXTERNAL_JOB_TIMEOUT_SECS as u64);

/// What one startup pass did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SweepReport {
    pub(crate) removed: usize,
    pub(crate) retained: usize,
    pub(crate) failed: usize,
}

fn jobs_root_in(temp_root: &Path) -> PathBuf {
    temp_root.join(RUNNER_DIRECTORY).join(JOBS_DIRECTORY)
}

pub(crate) fn job_workspace_path_in(temp_root: &Path, job_id: i64) -> PathBuf {
    // Job ids belong to one server, not to the host. A fresh, unguessable
    // suffix also separates two processes registered as the same runner during
    // a rolling restart; neither cleanup can name the other's live checkout.
    jobs_root_in(temp_root).join(format!("{job_id}-{}", uuid::Uuid::new_v4()))
}

/// `RUNNER_TOOL_CACHE`: beside the jobs directory `workspace` is in, never
/// swept with them, so a toolchain an action downloaded is there for this
/// runner's next job. The runner serves one repository, so no other
/// repository's job reads it.
pub(crate) fn tool_cache_path(workspace: &Path) -> Option<PathBuf> {
    Some(workspace.parent()?.parent()?.join(TOOL_CACHE_DIRECTORY))
}

const TOOL_CACHE_DIRECTORY: &str = "tool-cache";

pub(crate) fn job_workspace_path(job_id: i64) -> PathBuf {
    job_workspace_path_in(&std::env::temp_dir(), job_id)
}

pub(crate) fn workspace_download_spool_path(workspace: &Path) -> PathBuf {
    workspace.with_extension(WORKSPACE_DOWNLOAD_SUFFIX.trim_start_matches('.'))
}

pub(crate) fn job_artifact_path(workspace: &Path) -> PathBuf {
    workspace.with_extension(ARTIFACT_SUFFIX.trim_start_matches('.'))
}

pub(crate) fn cache_download_spool_path(workspace: &Path) -> PathBuf {
    workspace.with_extension(CACHE_DOWNLOAD_SUFFIX.trim_start_matches('.'))
}

pub(crate) fn cache_archive_path(workspace: &Path) -> PathBuf {
    workspace.with_extension(CACHE_ARCHIVE_SUFFIX.trim_start_matches('.'))
}

pub(crate) fn job_mark_path(workspace: &Path) -> PathBuf {
    workspace.with_extension(MARK_SUFFIX.trim_start_matches('.'))
}

pub(crate) fn job_mark_draft_path(workspace: &Path) -> PathBuf {
    workspace.with_extension(MARK_DRAFT_SUFFIX.trim_start_matches('.'))
}

pub(crate) fn job_processes_path(workspace: &Path) -> PathBuf {
    workspace.with_extension(PROCESSES_SUFFIX.trim_start_matches('.'))
}

/// The archives a job may have beside its `workspace`.
pub(crate) fn job_files(workspace: &Path) -> [PathBuf; 4] {
    [
        workspace_download_spool_path(workspace),
        job_artifact_path(workspace),
        cache_download_spool_path(workspace),
        cache_archive_path(workspace),
    ]
}

/// The workspaces of the jobs that have a mark, whether or not they still exist
/// themselves.
pub(crate) fn marked_workspaces(temp_root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let jobs_root = jobs_root_in(temp_root);
    let entries = match std::fs::read_dir(&jobs_root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut found = Vec::new();
    for entry in entries {
        let name = entry?.file_name();
        let stem = name
            .to_str()
            .and_then(|name| name.strip_suffix(MARK_SUFFIX));
        if let Some(stem) = stem.filter(|stem| is_owned_job_stem(stem)) {
            found.push(jobs_root.join(stem));
        }
    }
    Ok(found)
}

fn is_owned_job_stem(value: &str) -> bool {
    // Recognise old numeric names too, so work abandoned by a prior version
    // remains recoverable. The UUID form is used for every new job.
    let (job_id, nonce) = value.split_once('-').unwrap_or((value, ""));
    let valid_id = job_id
        .parse::<i64>()
        .is_ok_and(|parsed| parsed.to_string() == job_id);
    valid_id
        && (nonce.is_empty()
            || uuid::Uuid::parse_str(nonce).is_ok_and(|parsed| parsed.to_string() == nonce))
}

fn is_owned_file_name(name: &str) -> bool {
    OWNED_FILE_SUFFIXES
        .iter()
        .any(|suffix| name.strip_suffix(suffix).is_some_and(is_owned_job_stem))
}

fn is_stale(metadata: &std::fs::Metadata, older_than: Duration) -> bool {
    metadata
        .modified()
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age >= older_than)
}

/// Where whoever cleans up after another runner looks for its jobs: the root
/// [`job_workspace_path`] puts them under.
pub(crate) fn cleanup_root() -> PathBuf {
    std::env::temp_dir()
}

/// Retire runner-owned job entries left by a process that could not clean up.
pub(crate) async fn sweep_stale_job_entries(older_than: Duration) -> SweepReport {
    sweep_stale_job_entries_in(&cleanup_root(), older_than).await
}

async fn sweep_stale_job_entries_in(temp_root: &Path, older_than: Duration) -> SweepReport {
    let jobs_root = jobs_root_in(temp_root);
    let mut report = SweepReport::default();
    let mut entries = match tokio::fs::read_dir(&jobs_root).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return report,
        Err(error) => {
            tracing::warn!(
                path = %jobs_root.display(),
                %error,
                "failed to read the runner jobs directory; abandoned work was not swept"
            );
            report.failed += 1;
            return report;
        }
    };

    loop {
        let entry = match entries.next_entry().await {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(error) => {
                tracing::warn!(
                    path = %jobs_root.display(),
                    %error,
                    "failed to walk the runner jobs directory; remaining work was not swept"
                );
                report.failed += 1;
                break;
            }
        };

        let path = entry.path();
        let metadata = match tokio::fs::symlink_metadata(&path).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "failed to stat runner job work");
                report.failed += 1;
                continue;
            }
        };
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let owned_directory = metadata.is_dir() && is_owned_job_stem(name);
        let owned_file = metadata.is_file() && is_owned_file_name(name);
        // Whoever holds the mark sees to the rest, and with nobody holding it
        // `stop_abandoned_jobs` does, however long that takes.
        let marked = match name.split('.').next() {
            Some(stem) if owned_directory || owned_file => {
                tokio::fs::try_exists(job_mark_path(&jobs_root.join(stem)))
                    .await
                    .unwrap_or(true)
            }
            _ => false,
        };
        if (!owned_directory && !owned_file) || marked || !is_stale(&metadata, older_than) {
            if owned_directory || owned_file {
                report.retained += 1;
            }
            continue;
        }

        let removal = if owned_directory {
            tokio::fs::remove_dir_all(&path).await
        } else {
            tokio::fs::remove_file(&path).await
        };
        match removal {
            Ok(()) => {
                tracing::info!(path = %path.display(), "removed runner job work left by a previous run");
                report.removed += 1;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "failed to remove abandoned runner job work");
                report.failed += 1;
            }
        }
    }

    report
}

#[cfg(test)]
mod tests {
    use super::{
        cache_archive_path, cache_download_spool_path, job_artifact_path, job_mark_path,
        job_processes_path, job_workspace_path_in, sweep_stale_job_entries_in,
        workspace_download_spool_path, SweepReport, STALE_JOB_ENTRY_AGE,
    };
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    #[allow(dead_code)]
    mod rust_source {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/rust_source.rs"
        ));
    }

    fn age(path: &Path, by: Duration, directory: bool) {
        let when = SystemTime::now() - by;
        let file = std::fs::OpenOptions::new()
            .read(directory)
            .write(!directory)
            .open(path)
            .expect("open runner job entry to backdate it");
        file.set_times(std::fs::FileTimes::new().set_modified(when))
            .expect("backdate runner job entry");
    }

    #[tokio::test]
    async fn same_job_id_in_two_runner_processes_has_independent_work() {
        let temp_root = tempfile::tempdir().expect("temporary root");
        let first = job_workspace_path_in(temp_root.path(), 57);
        let second = job_workspace_path_in(temp_root.path(), 57);
        assert_ne!(first, second);
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(first.join("checkout"), b"first").unwrap();
        std::fs::write(second.join("checkout"), b"second").unwrap();

        tokio::fs::remove_dir_all(&first).await.unwrap();
        assert_eq!(std::fs::read(second.join("checkout")).unwrap(), b"second");
        let report = sweep_stale_job_entries_in(temp_root.path(), Duration::from_secs(0)).await;
        assert_eq!(report.removed, 1);
        assert!(!second.exists());
    }

    #[tokio::test]
    async fn stale_job_entries_are_removed_and_fresh_ones_are_kept() {
        let temp_root = tempfile::tempdir().expect("temporary root");
        let stale_workspace = job_workspace_path_in(temp_root.path(), 1);
        let fresh_workspace = job_workspace_path_in(temp_root.path(), 2);
        std::fs::create_dir_all(&stale_workspace).expect("stale workspace");
        std::fs::create_dir_all(&fresh_workspace).expect("fresh workspace");
        std::fs::write(stale_workspace.join("checkout"), b"old").expect("stale checkout");
        std::fs::write(fresh_workspace.join("checkout"), b"live").expect("fresh checkout");
        age(
            &stale_workspace,
            STALE_JOB_ENTRY_AGE + Duration::from_secs(60),
            true,
        );

        let stale_artifact = job_artifact_path(&job_workspace_path_in(temp_root.path(), 3));
        let fresh_artifact = job_artifact_path(&job_workspace_path_in(temp_root.path(), 4));
        std::fs::write(&stale_artifact, b"old artifact").expect("stale artifact");
        std::fs::write(&fresh_artifact, b"live artifact").expect("fresh artifact");
        age(
            &stale_artifact,
            STALE_JOB_ENTRY_AGE + Duration::from_secs(60),
            false,
        );

        let stale_download =
            workspace_download_spool_path(&job_workspace_path_in(temp_root.path(), 5));
        let fresh_download =
            workspace_download_spool_path(&job_workspace_path_in(temp_root.path(), 6));
        std::fs::write(&stale_download, b"old download").expect("stale download");
        std::fs::write(&fresh_download, b"live download").expect("fresh download");
        age(
            &stale_download,
            STALE_JOB_ENTRY_AGE + Duration::from_secs(60),
            false,
        );

        // The cache transfer files, up to a gigabyte each, used to be the two
        // names this sweep did not know.
        let stale_cache_download =
            cache_download_spool_path(&job_workspace_path_in(temp_root.path(), 7));
        let fresh_cache_download =
            cache_download_spool_path(&job_workspace_path_in(temp_root.path(), 8));
        let stale_cache_archive = cache_archive_path(&job_workspace_path_in(temp_root.path(), 9));
        let fresh_cache_archive = cache_archive_path(&job_workspace_path_in(temp_root.path(), 10));
        for (path, stale) in [
            (&stale_cache_download, true),
            (&fresh_cache_download, false),
            (&stale_cache_archive, true),
            (&fresh_cache_archive, false),
        ] {
            std::fs::write(path, b"cache").expect("cache spool");
            if stale {
                age(path, STALE_JOB_ENTRY_AGE + Duration::from_secs(60), false);
            }
        }

        let unknown = stale_workspace.parent().unwrap().join("operator-notes");
        std::fs::create_dir(&unknown).expect("unknown directory");
        age(
            &unknown,
            STALE_JOB_ENTRY_AGE + Duration::from_secs(60),
            true,
        );

        let report = sweep_stale_job_entries_in(temp_root.path(), STALE_JOB_ENTRY_AGE).await;

        assert_eq!(
            report,
            SweepReport {
                removed: 5,
                retained: 5,
                failed: 0,
            }
        );
        for stale in [
            &stale_workspace,
            &stale_artifact,
            &stale_download,
            &stale_cache_download,
            &stale_cache_archive,
        ] {
            assert!(!stale.exists(), "{} was not retired", stale.display());
        }
        for live in [
            &fresh_workspace,
            &fresh_artifact,
            &fresh_download,
            &fresh_cache_download,
            &fresh_cache_archive,
            &unknown,
        ] {
            assert!(live.exists(), "{} was removed", live.display());
        }
    }

    /// A mark that old is of a job whose container could not be stopped yet, with
    /// Docker down for two days: without it nobody would come back for it.
    #[tokio::test]
    async fn a_marked_job_is_not_forgotten_however_old_it_is() {
        let temp_root = tempfile::tempdir().expect("temporary root");
        let workspace = job_workspace_path_in(temp_root.path(), 1);
        let mark = job_mark_path(&workspace);
        let processes = job_processes_path(&workspace);
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::write(&mark, b"container").expect("mark");
        std::fs::write(&processes, b"").expect("file of the processes");
        let old = STALE_JOB_ENTRY_AGE + Duration::from_secs(60);
        age(&workspace, old, true);
        age(&mark, old, false);
        age(&processes, old, false);

        sweep_stale_job_entries_in(temp_root.path(), STALE_JOB_ENTRY_AGE).await;
        for kept in [&mark, &processes, &workspace] {
            assert!(kept.exists(), "{} was removed", kept.display());
        }

        // Without the mark the rest is as old as anything else.
        std::fs::remove_file(&mark).expect("remove the mark");
        sweep_stale_job_entries_in(temp_root.path(), STALE_JOB_ENTRY_AGE).await;
        for swept in [&processes, &workspace] {
            assert!(!swept.exists(), "{} was not retired", swept.display());
        }
    }

    #[test]
    fn producers_do_not_spell_runner_job_paths_outside_this_module() {
        let api = include_str!("api.rs");
        let commands = include_str!("commands.rs");
        let api_code = rust_source::production_rust_code_only(api);
        let commands_code = rust_source::production_rust_code_only(commands);

        assert!(!api.contains("workspace.download.tar"));
        assert!(!api_code.contains("\"cache.download.tar\""));
        assert!(!api_code.contains("\"cache.tar\""));
        assert!(!api.contains(".join(\"plombir-git-runner\")"));
        assert!(!commands.contains("artifact.tar"));
        assert!(api_code.contains("job_workspace_path(job_id)"));
        assert!(api_code.contains("workspace_download_spool_path(&workspace)"));
        assert!(api_code.contains("cache_download_spool_path(workspace)"));
        assert!(api_code.contains("cache_archive_path(workspace)"));
        assert!(commands_code.contains("job_artifact_path(workspace)"));
        assert!(commands_code.contains("sweep_stale_job_entries(STALE_JOB_ENTRY_AGE)"));
    }
}
