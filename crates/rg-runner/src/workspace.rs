//! Runner-owned job paths and recovery of work interrupted with the process.
//!
//! A normal job removes its checkout and transfer archives before returning,
//! but `SIGKILL`, the OOM killer and a container restart run none of that code.
//! Everything lives below one directory the runner chose for itself, so a
//! later runner process can safely retire entries that are too old to belong
//! to a live job. Keeping the producers and the sweep's recognisers here is
//! deliberate: a new filename must not silently land outside recovery.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

const RUNNER_DIRECTORY: &str = "plombir-git-runner";
const JOBS_DIRECTORY: &str = "jobs";
const WORKSPACE_DOWNLOAD_SUFFIX: &str = ".workspace.download.tar";
const ARTIFACT_SUFFIX: &str = ".artifact.tar";
const ARTIFACT_DOWNLOAD_SUFFIX: &str = ".artifact.download.tar";
const CACHE_DOWNLOAD_SUFFIX: &str = ".cache.download.tar";
const CACHE_ARCHIVE_SUFFIX: &str = ".cache.tar";
/// See [`crate::job_mark`] for these three.
const MARK_SUFFIX: &str = ".job.lock";
const MARK_DRAFT_SUFFIX: &str = ".job.lock.new";
const PROCESSES_SUFFIX: &str = ".processes.lock";
/// Every file name a job writes beside its workspace, and so every one the
/// startup sweep has to recognise. A cache transfer is up to a gigabyte; one
/// left by a `SIGKILL` mid-transfer that no sweep knows stays in `TMPDIR`.
const OWNED_FILE_SUFFIXES: [&str; 8] = [
    WORKSPACE_DOWNLOAD_SUFFIX,
    ARTIFACT_SUFFIX,
    ARTIFACT_DOWNLOAD_SUFFIX,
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

/// How often a running runner tries again what its first pass left.
const STALE_JOB_ENTRIES_ASKED_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

/// What one pass did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SweepReport {
    pub(crate) removed: usize,
    pub(crate) retained: usize,
    /// Could not be removed, and that was not said before.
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

/// Where the tool caches of the refs are ([`rg_process::tool_cache`]): beside the
/// jobs directory, never swept with it, so a toolchain an action downloaded is
/// there for the next job of the ref.
const TOOL_CACHES_DIRECTORY: &str = "tool-caches";

/// The one an earlier version had for all jobs.
const SHARED_TOOL_CACHE_DIRECTORY: &str = "tool-cache";

/// The ref whose tool cache `job` uses; `None` when it gets an empty one of its
/// own.
///
/// A server that does not say has not told where the head of a pull request
/// comes from either, so there only a branch keeps one.
fn tool_cache_ref(told: Option<&Option<String>>, variables: &[(String, String)]) -> Option<String> {
    if let Some(told) = told {
        return told.clone();
    }
    let (_, reference) = variables.iter().rev().find(|(name, _)| name == "CI_REF")?;
    let reference = rg_process::tool_cache::qualified_ref(reference);
    reference.starts_with("refs/heads/").then_some(reference)
}

/// The tool cache of the ref a job is for, while the job runs. A new one begins
/// with the tools of `default`, the ref of the default branch. Those no job used
/// for long are deleted on the way, and then as many as `most` bytes have no room
/// for.
///
/// Runners of several repositories, and of several servers, may share the
/// directory: `server` and the repository tell their refs apart.
pub(crate) async fn tool_cache_of(
    server: &str,
    repository_id: Option<i64>,
    told: Option<&Option<String>>,
    default: Option<&str>,
    variables: &[(String, String)],
    most: Option<u64>,
) -> Option<rg_process::tool_cache::ToolCache> {
    let reference = tool_cache_ref(told, variables)?;
    let default = default.map(str::to_string);
    // A repository that is made under the name of a deleted one is another one. No
    // name is like a number: it has a slash.
    let repository = match repository_id {
        Some(id) => id.to_string(),
        None => variables
            .iter()
            .rev()
            .find(|(name, _)| name == "CI_REPOSITORY")
            .map_or_else(String::new, |(_, value)| value.clone()),
    };
    let repository = format!("{server}\0{repository}");
    let root = cleanup_root().join(RUNNER_DIRECTORY);
    let opened = tokio::task::spawn_blocking(move || {
        let caches = root.join(TOOL_CACHES_DIRECTORY);
        set_aside_unused_tool_caches(&root);
        let cache = rg_process::tool_cache::ToolCache::of(
            &caches,
            &repository,
            &reference,
            default.as_deref(),
        );
        // This one is in use by now, so it is not among those that go. The job does
        // not wait until they are gone.
        keep_tool_caches_within(caches, most);
        cache
    })
    .await
    .unwrap_or_else(|error| Err(std::io::Error::other(error)));
    match opened {
        Ok(cache) => Some(cache),
        Err(error) => {
            tracing::warn!(
                %error,
                "the job runs with a tool cache of its own: that of its ref could not be opened"
            );
            None
        }
    }
}

/// Take away from the jobs the tool caches that are not used any more.
fn set_aside_unused_tool_caches(root: &Path) {
    let caches = root.join(TOOL_CACHES_DIRECTORY);
    if let Err(error) = rg_process::tool_cache::set_aside_unused(&caches, |_| false) {
        tracing::warn!(%error, "failed to take unused tool caches away");
    }
    let shared = root.join(SHARED_TOOL_CACHE_DIRECTORY);
    match rg_process::tool_cache::set_aside_shared(&shared, &caches) {
        Ok(false) => {}
        Ok(true) => tracing::info!("the tool cache of an earlier version is deleted"),
        Err(error) => tracing::warn!(
            path = %shared.display(),
            %error,
            "the tool cache of an earlier version stays"
        ),
    }
}

/// Take tool caches away until those that are left take `most` bytes, and begin to
/// delete all that were taken away.
fn keep_tool_caches_within(caches: PathBuf, most: Option<u64>) {
    if let Some(most) = most {
        rg_process::tool_cache_limit::make_room(std::slice::from_ref(&caches), most);
    }
    rg_process::tool_cache::delete_in_background(vec![caches]);
}

pub(crate) fn job_workspace_path(job_id: i64) -> PathBuf {
    job_workspace_path_in(&std::env::temp_dir(), job_id)
}

pub(crate) fn workspace_download_spool_path(workspace: &Path) -> PathBuf {
    workspace.with_extension(WORKSPACE_DOWNLOAD_SUFFIX.trim_start_matches('.'))
}

pub(crate) fn job_artifact_path(workspace: &Path) -> PathBuf {
    workspace.with_extension(ARTIFACT_SUFFIX.trim_start_matches('.'))
}

pub(crate) fn artifact_download_spool_path(workspace: &Path) -> PathBuf {
    workspace.with_extension(ARTIFACT_DOWNLOAD_SUFFIX.trim_start_matches('.'))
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
pub(crate) fn job_files(workspace: &Path) -> [PathBuf; 5] {
    [
        workspace_download_spool_path(workspace),
        job_artifact_path(workspace),
        artifact_download_spool_path(workspace),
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

/// A workspace, or what its job has in a directory beside it.
fn is_owned_directory_name(name: &str) -> bool {
    is_owned_job_stem(name)
        || rg_process::job_directory::BESIDE_A_WORKSPACE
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

/// Make the directories the runner works in and see that they are its own
/// ([`crate::own_directory`]). Another account on the machine may have made them,
/// in the `/tmp` they share.
pub(crate) fn prepare_directories(
    state_permissions: rg_process::StateCreationPermissions,
) -> anyhow::Result<()> {
    prepare_directories_in(&cleanup_root(), state_permissions)
}

/// [`prepare_directories`] while the runner runs. Whatever clears a `/tmp` of what
/// is old may have deleted them since, and then anybody may make them.
pub(crate) async fn see_directories(
    state_permissions: rg_process::StateCreationPermissions,
) -> anyhow::Result<()> {
    tokio::task::spawn_blocking(move || prepare_directories(state_permissions)).await?
}

fn prepare_directories_in(
    temp_root: &Path,
    state_permissions: rg_process::StateCreationPermissions,
) -> anyhow::Result<()> {
    crate::own_directory::make_own(
        temp_root,
        RUNNER_DIRECTORY,
        &[JOBS_DIRECTORY, TOOL_CACHES_DIRECTORY],
        state_permissions == rg_process::StateCreationPermissions::GroupWritable,
    )
}

/// Where whoever cleans up after another runner looks for its jobs: the root
/// [`job_workspace_path`] puts them under.
pub(crate) fn cleanup_root() -> PathBuf {
    std::env::temp_dir()
}

/// The entries a runner has said it cannot remove. Those are the same ones each
/// time, such as what a container wrote as root, and are said once.
#[derive(Default)]
pub(crate) struct Unremoved(BTreeSet<PathBuf>);

/// Retire runner-owned job entries left by a process that could not clean up, and
/// those this one could not remove at the end of a job.
pub(crate) async fn sweep_stale_job_entries(
    older_than: Duration,
    unremoved: &mut Unremoved,
) -> SweepReport {
    let report = sweep_stale_job_entries_in(&cleanup_root(), older_than, unremoved).await;
    if report.removed > 0 || report.failed > 0 {
        tracing::info!(
            removed = report.removed,
            retained = report.retained,
            failed = report.failed,
            "swept runner job files left behind"
        );
    }
    report
}

/// [`sweep_stale_job_entries`] every few hours, for as long as this is polled: a
/// runner may go on for months, and nothing else comes back for these files. The
/// tool caches too, which otherwise wait for a job that uses one.
pub(crate) async fn keep_sweeping(
    mut unremoved: Unremoved,
    state_permissions: rg_process::StateCreationPermissions,
    most: Option<u64>,
) {
    loop {
        tokio::time::sleep(STALE_JOB_ENTRIES_ASKED_EVERY).await;
        if let Err(error) = see_directories(state_permissions).await {
            tracing::warn!(error = %format!("{error:#}"), "nothing left behind is deleted");
            continue;
        }
        sweep_stale_job_entries(STALE_JOB_ENTRY_AGE, &mut unremoved).await;
        let root = cleanup_root().join(RUNNER_DIRECTORY);
        let swept = tokio::task::spawn_blocking(move || {
            set_aside_unused_tool_caches(&root);
            let caches = root.join(TOOL_CACHES_DIRECTORY);
            keep_tool_caches_within(caches, most);
        });
        if let Err(error) = swept.await {
            tracing::warn!(%error, "the sweep of the tool caches ended early");
        }
    }
}

async fn sweep_stale_job_entries_in(
    temp_root: &Path,
    older_than: Duration,
    unremoved: &mut Unremoved,
) -> SweepReport {
    let said = std::mem::take(&mut unremoved.0);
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
        let owned_directory = metadata.is_dir() && is_owned_directory_name(name);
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

        let entry = path.clone();
        let removal =
            tokio::task::spawn_blocking(move || rg_process::job_directory::remove(&entry))
                .await
                .unwrap_or_else(|error| Err(std::io::Error::other(error)));
        match removal {
            Ok(()) => {
                tracing::info!(path = %path.display(), "removed runner job work left by a previous run");
                report.removed += 1;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                if !said.contains(&path) {
                    tracing::warn!(path = %path.display(), %error, "failed to remove abandoned runner job work");
                    report.failed += 1;
                }
                unremoved.0.insert(path);
            }
        }
    }

    report
}

#[cfg(test)]
mod tests {
    use super::{
        cache_archive_path, cache_download_spool_path, job_artifact_path, job_mark_path,
        job_processes_path, job_workspace_path_in, set_aside_unused_tool_caches,
        sweep_stale_job_entries_in, workspace_download_spool_path, SweepReport, Unremoved,
        SHARED_TOOL_CACHE_DIRECTORY, STALE_JOB_ENTRY_AGE, TOOL_CACHES_DIRECTORY,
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
        let report =
            sweep_stale_job_entries_in(temp_root.path(), Duration::ZERO, &mut Unremoved::default())
                .await;
        assert_eq!(report.removed, 1);
        assert!(!second.exists());
    }

    /// An earlier version of the runner, which may be at work on this machine,
    /// keeps one tool cache for all jobs. It goes once this version has known it
    /// for as long as an unused one is kept, and nothing in it was used since.
    #[test]
    fn the_tool_cache_of_an_earlier_version_goes_only_when_nobody_uses_it() {
        use std::fs::FileTimes;

        let temp = tempfile::tempdir().unwrap();
        let shared = temp.path().join(SHARED_TOOL_CACHE_DIRECTORY);
        let version = shared.join("node/22.0.0");
        let node = version.join("node");
        std::fs::create_dir_all(&version).unwrap();
        std::fs::write(&node, "node").unwrap();
        let long_ago = SystemTime::now() - rg_process::tool_cache::KEPT_FOR * 2;
        let date = |path: &Path, read: SystemTime, changed: SystemTime| {
            let times = FileTimes::new().set_accessed(read).set_modified(changed);
            let file = std::fs::File::open(path).unwrap();
            file.set_times(times).unwrap();
        };
        let unused = || {
            for path in [&node, &version, &shared.join("node"), &shared] {
                date(path, long_ago, long_ago);
            }
        };
        let seen = temp
            .path()
            .join(TOOL_CACHES_DIRECTORY)
            .join("tool-cache.seen");

        // Installed lately, though the directory itself is as old as it gets.
        unused();
        date(&version, long_ago, SystemTime::now());
        set_aside_unused_tool_caches(temp.path());
        assert!(node.is_file(), "a runner installed a tool lately");

        // Nothing lately, but nobody has watched it for long.
        unused();
        set_aside_unused_tool_caches(temp.path());
        assert!(node.is_file(), "it was only just seen");

        date(&seen, long_ago, long_ago);
        date(&node, SystemTime::now(), long_ago);
        set_aside_unused_tool_caches(temp.path());
        assert!(node.is_file(), "a job ran a tool lately");

        unused();
        set_aside_unused_tool_caches(temp.path());
        assert!(node.is_file(), "a job ran a tool since it was seen");

        date(&seen, long_ago, long_ago);
        set_aside_unused_tool_caches(temp.path());
        assert!(!shared.exists(), "nobody uses it");
        assert!(!seen.exists());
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

        // What a job has in directories of its own beside the workspace.
        let stale_steps = job_workspace_path_in(temp_root.path(), 11).with_extension("steps");
        let fresh_steps = job_workspace_path_in(temp_root.path(), 12).with_extension("steps");
        let stale_unpacked = job_workspace_path_in(temp_root.path(), 13).with_extension("unpacked");
        for (path, stale) in [
            (&stale_steps, true),
            (&fresh_steps, false),
            (&stale_unpacked, true),
        ] {
            std::fs::create_dir_all(path.join("temp")).expect("directory beside a workspace");
            if stale {
                age(path, STALE_JOB_ENTRY_AGE + Duration::from_secs(60), true);
            }
        }

        let unknown = stale_workspace.parent().unwrap().join("operator-notes");
        std::fs::create_dir(&unknown).expect("unknown directory");
        age(
            &unknown,
            STALE_JOB_ENTRY_AGE + Duration::from_secs(60),
            true,
        );

        let report = sweep_stale_job_entries_in(
            temp_root.path(),
            STALE_JOB_ENTRY_AGE,
            &mut Unremoved::default(),
        )
        .await;

        assert_eq!(
            report,
            SweepReport {
                removed: 7,
                retained: 6,
                failed: 0,
            }
        );
        for stale in [
            &stale_workspace,
            &stale_artifact,
            &stale_download,
            &stale_cache_download,
            &stale_cache_archive,
            &stale_steps,
            &stale_unpacked,
        ] {
            assert!(!stale.exists(), "{} was not retired", stale.display());
        }
        for live in [
            &fresh_workspace,
            &fresh_artifact,
            &fresh_download,
            &fresh_cache_download,
            &fresh_cache_archive,
            &fresh_steps,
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

        sweep_stale_job_entries_in(
            temp_root.path(),
            STALE_JOB_ENTRY_AGE,
            &mut Unremoved::default(),
        )
        .await;
        for kept in [&mark, &processes, &workspace] {
            assert!(kept.exists(), "{} was removed", kept.display());
        }

        // Without the mark the rest is as old as anything else.
        std::fs::remove_file(&mark).expect("remove the mark");
        sweep_stale_job_entries_in(
            temp_root.path(),
            STALE_JOB_ENTRY_AGE,
            &mut Unremoved::default(),
        )
        .await;
        for swept in [&processes, &workspace] {
            assert!(!swept.exists(), "{} was not retired", swept.display());
        }
    }

    /// card_278a118aff5a: two runners of two accounts share `/tmp`. The one that
    /// may not work there says so before it takes a job.
    #[cfg(unix)]
    #[test]
    fn a_runner_does_not_start_in_a_directory_of_another_account() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tempfile::tempdir().unwrap();
        super::prepare_directories_in(temp.path(), Default::default()).unwrap();
        let jobs = super::jobs_root_in(temp.path());
        assert_eq!(std::fs::read_dir(&jobs).unwrap().count(), 0);

        let may_write = |mode| {
            std::fs::set_permissions(&jobs, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        may_write(0o555);
        if std::fs::write(jobs.join("probe"), "").is_ok() {
            eprintln!("skipped: this account may write anywhere");
            return;
        }
        let refused = super::prepare_directories_in(temp.path(), Default::default()).unwrap_err();
        may_write(0o755);
        let refused = format!("{refused:#}");
        assert!(refused.contains(&jobs.display().to_string()), "{refused}");
        assert!(refused.contains("TMPDIR"), "{refused}");
    }

    /// card_2db8bb951d6f: what is in the way of a directory goes away while the
    /// runner runs. Each one is said once.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_entry_that_could_not_be_removed_is_tried_again() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp_root = tempfile::tempdir().expect("temporary root");
        let workspace = job_workspace_path_in(temp_root.path(), 1);
        std::fs::create_dir_all(&workspace).expect("workspace");
        let jobs = workspace.parent().unwrap().to_path_buf();
        let may_write = |mode| {
            std::fs::set_permissions(&jobs, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        may_write(0o500);
        if std::fs::write(jobs.join("probe"), "").is_ok() {
            eprintln!("skipped: this account may write anywhere");
            return;
        }

        let mut unremoved = Unremoved::default();
        let mut failed = Vec::new();
        for _ in 0..2 {
            let report =
                sweep_stale_job_entries_in(temp_root.path(), Duration::ZERO, &mut unremoved).await;
            failed.push(report.failed);
        }
        may_write(0o700);
        assert_eq!(failed, [1, 0]);
        let report =
            sweep_stale_job_entries_in(temp_root.path(), Duration::ZERO, &mut unremoved).await;
        assert_eq!((report.removed, report.failed), (1, 0));
        assert!(!workspace.exists());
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
        assert!(commands_code.contains("sweep_stale_job_entries(STALE_JOB_ENTRY_AGE, "));
    }
}
