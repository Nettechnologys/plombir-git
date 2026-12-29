//! Where the embedded runner works, and what an interrupted one leaves there.
//!
//! A pipeline is worked on in `_ci_workspaces/<repository>/<pipeline>` under the
//! storage root. Beside that directory, `<pipeline>.containers` names the
//! containers its jobs run in, from before the first one starts until all are
//! known to be gone. A run that ends in order removes both, so what is found
//! here belongs to a pipeline that is being executed or whose server is gone.
//! So does what a job keeps in directories beside its workspace
//! ([`rg_process::job_directory`]), which goes with the workspace.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use anyhow::Context as _;

use rg_git::tree_walk::TreeSize;

use rg_process::job_directory;

use crate::operation_lock::OperationLock;
use crate::platform::held_directory::HeldDirectory;
use crate::storage_quota::StorageLimits;

const DIRECTORY: &str = "_ci_workspaces";

/// What follows the pipeline in the name of the record of its containers.
const CONTAINERS: &str = ".containers";

/// Where the jobs of `pipeline_id` run.
pub fn workspace(storage_root: &Path, repo_id: i64, pipeline_id: i64) -> PathBuf {
    of_repository(storage_root, repo_id).join(pipeline_id.to_string())
}

/// Where the containers of `pipeline_id` are written down.
pub fn containers_record(storage_root: &Path, repo_id: i64, pipeline_id: i64) -> PathBuf {
    of_repository(storage_root, repo_id).join(format!("{pipeline_id}{CONTAINERS}"))
}

/// The directory that holds the workspaces of `repo_id`.
pub fn of_repository(storage_root: &Path, repo_id: i64) -> PathBuf {
    storage_root.join(DIRECTORY).join(repo_id.to_string())
}

/// The pipelines of `repo_id` that have a workspace, something beside it or
/// containers.
pub fn pipelines_at_work(storage_root: &Path, repo_id: i64) -> io::Result<BTreeSet<i64>> {
    let names = names_in(&of_repository(storage_root, repo_id))?;
    Ok(names
        .iter()
        .filter_map(|name| {
            let beside = job_directory::BESIDE_A_WORKSPACE
                .iter()
                .chain([&CONTAINERS]);
            let pipeline = beside.filter_map(|suffix| name.strip_suffix(suffix)).next();
            number(pipeline.unwrap_or(name))
        })
        .collect())
}

/// Every pipeline with containers written down, as `(repository, pipeline)`.
pub fn pipelines_with_containers(storage_root: &Path) -> io::Result<Vec<(i64, i64)>> {
    let mut found = Vec::new();
    for repo_id in names_in(&storage_root.join(DIRECTORY))?
        .iter()
        .filter_map(|name| number(name))
    {
        let names = names_in(&of_repository(storage_root, repo_id))?;
        found.extend(
            names
                .iter()
                .filter_map(|name| Some((repo_id, number(name.strip_suffix(CONTAINERS)?)?))),
        );
    }
    found.sort_unstable();
    Ok(found)
}

/// Every pipeline with a workspace and no containers written down, as
/// `(repository, pipeline)`.
pub fn pipelines_with_a_workspace_alone(storage_root: &Path) -> io::Result<Vec<(i64, i64)>> {
    let mut found = Vec::new();
    for repo_id in names_in(&storage_root.join(DIRECTORY))?
        .iter()
        .filter_map(|name| number(name))
    {
        let at_work = pipelines_at_work(storage_root, repo_id)?;
        found.extend(
            at_work
                .into_iter()
                .filter(|id| !containers_record(storage_root, repo_id, *id).exists())
                .map(|id| (repo_id, id)),
        );
    }
    found.sort_unstable();
    Ok(found)
}

/// The bytes of all paths of a workspace together, wherever the number of its
/// files has a limit: git holds every one in memory while it lays them out.
const MAX_PATH_BYTES: u64 = 512 * 1024 * 1024;

/// What is known of the size of a tree; its lock is held while it is measured.
type Measured = Arc<Mutex<Option<TreeSize>>>;

/// The trees measured last, oldest first. Every job of a pipeline asks about the
/// same one, and a tree never changes.
static MEASURED: LazyLock<Mutex<Vec<(gix::ObjectId, Measured)>>> = LazyLock::new(Mutex::default);

const MEASURED_KEPT: usize = 256;

/// Refuse the commit `commit_sha` as a job's workspace when it is more than
/// `[ci]` allows. This blocks.
///
/// A few objects can be any number of files (card_8650ef30723b), so this is asked
/// before the first of them is written, here or by an external runner.
pub fn refuse_too_large(
    repo_path: &Path,
    commit_sha: &str,
    limits: &StorageLimits,
) -> anyhow::Result<()> {
    let (max_files, max_bytes) = (limits.ci_workspace_max_files, limits.ci_workspace_max_bytes);
    if max_files.is_none() && max_bytes.is_none() {
        return Ok(());
    }
    let size = size_of(repo_path, commit_sha)
        .with_context(|| format!("failed to measure the workspace of commit {commit_sha}"))?;
    let refuse = |has: String, allows: String, key: &str| {
        Err(crate::error::payload_too_large(format!(
            "commit {commit_sha} is too large for a CI workspace: it has {has}, and \
             `[ci].{key}` allows {allows}"
        )))
    };
    if let Some(max) = max_files.filter(|max| size.entries > *max) {
        let has = format!("{} files and directories", size.entries);
        return refuse(has, max.to_string(), "workspace_max_files");
    }
    if max_files.is_some() && size.path_bytes > MAX_PATH_BYTES {
        let has = format!("paths of {} bytes together", size.path_bytes);
        let allows = format!("{MAX_PATH_BYTES} (any number when it is 0)");
        return refuse(has, allows, "workspace_max_files");
    }
    if let Some(max) = max_bytes.filter(|max| size.bytes > *max) {
        let has = format!("{} bytes of files", size.bytes);
        let allows = format!("{} MiB ({max} bytes)", max / (1024 * 1024));
        return refuse(has, allows, "workspace_max_mb");
    }
    Ok(())
}

fn size_of(repo_path: &Path, commit_sha: &str) -> anyhow::Result<TreeSize> {
    let repo = rg_git::repository::open(repo_path)?;
    let tree = repo
        .find_object(gix::ObjectId::from_hex(commit_sha.as_bytes())?)?
        .peel_to_tree()?
        .id;
    let slot = {
        let mut kept = MEASURED.lock().unwrap_or_else(PoisonError::into_inner);
        match kept.iter().find(|(id, _)| *id == tree) {
            Some((_, slot)) => slot.clone(),
            None => {
                if kept.len() == MEASURED_KEPT {
                    kept.remove(0);
                }
                let slot = Measured::default();
                kept.push((tree, slot.clone()));
                slot
            }
        }
    };
    let mut known = slot.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(size) = *known {
        return Ok(size);
    }
    let size = rg_git::tree_walk::size_of_tree(&repo, tree)?;
    *known = Some(size);
    Ok(size)
}

/// Delete `workspace` with what its jobs had beside it, and take it off the list
/// of worktrees of its repository. Without one, as when it cannot be opened, the list is
/// left as it is: git goes past an entry whose workspace is gone. This blocks.
pub fn remove(repository: Option<&HeldDirectory>, workspace: &Path) -> anyhow::Result<()> {
    remove_by(job_directory::remove, repository, workspace)
}

fn remove_by(
    delete: impl Fn(&Path) -> io::Result<()>,
    repository: Option<&HeldDirectory>,
    workspace: &Path,
) -> anyhow::Result<()> {
    let deleted = delete(workspace)
        .with_context(|| format!("failed to remove CI workspace `{}`", workspace.display()));
    // A workspace that stays does not keep what is beside it.
    let beside = job_directory::remove_beside(workspace).with_context(|| {
        format!(
            "failed to remove what jobs had beside the CI workspace `{}`",
            workspace.display()
        )
    });
    deleted?;
    let Some(repository) = repository else {
        return beside;
    };
    // Git would go into what is mounted there. Of a workspace that is gone it only
    // takes the registration away, a locked one when it is told so twice; there may
    // be none when `worktree add` was cut off.
    let gateway = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let workspace_text = workspace.to_string_lossy();
    gateway.run(
        &["worktree", "remove", "--force", "--force", &workspace_text],
        Some(repository.path()),
    )?;
    beside
}

/// [`remove`] for what a killed server left of the finished `pipeline_id`. An
/// error when somebody may be at work in it. This blocks.
///
/// The pipeline's `lock` is held until the workspace is gone. Whoever executes
/// the pipeline has it, and so has every process of its jobs that did not close
/// the file; one that did is looked for by where it works.
pub fn remove_left_over(
    lock: OperationLock,
    storage_root: &Path,
    repository: Option<&HeldDirectory>,
    repo_id: i64,
    pipeline_id: i64,
) -> anyhow::Result<()> {
    let _lock = lock;
    let workspace = workspace(storage_root, repo_id, pipeline_id);
    // A container is written down under the lock, so none can come from here on.
    if containers_record(storage_root, repo_id, pipeline_id).exists() {
        anyhow::bail!("a container may be at work in `{}`", workspace.display());
    }
    let worked_in = rg_process::leftover::is_worked_in(&workspace)
        .with_context(|| format!("failed to ask who works in `{}`", workspace.display()))?;
    if worked_in {
        anyhow::bail!("a process is at work in `{}`", workspace.display());
    }
    remove(repository, &workspace)
}

/// The number `name` is, spelled as this module spells it.
fn number(name: &str) -> Option<i64> {
    name.parse::<i64>()
        .ok()
        .filter(|number| number.to_string() == name)
}

/// What `directory` holds; nothing where there is no such directory.
fn names_in(directory: &Path) -> io::Result<Vec<String>> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(Vec::new())
        }
        Err(error) => return Err(error),
    };
    let mut names = Vec::new();
    for entry in entries {
        names.extend(entry?.file_name().into_string().ok());
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_left_is_found_by_the_names_it_is_given() {
        let root = tempfile::tempdir().unwrap();
        assert!(pipelines_at_work(root.path(), 1).unwrap().is_empty());
        assert!(pipelines_with_containers(root.path()).unwrap().is_empty());

        std::fs::create_dir_all(workspace(root.path(), 1, 10)).unwrap();
        std::fs::create_dir_all(workspace(root.path(), 1, 12)).unwrap();
        std::fs::create_dir_all(workspace(root.path(), 2, 13)).unwrap();
        for (repo_id, pipeline_id) in [(1, 10), (1, 11), (2, 9)] {
            let record = containers_record(root.path(), repo_id, pipeline_id);
            std::fs::write(record, "{}").unwrap();
        }
        // Not a record yet, nor anything this module names.
        let first = of_repository(root.path(), 1);
        for name in ["14.containers.new", "+15.containers", "notes", "containers"] {
            std::fs::write(first.join(name), "").unwrap();
        }
        std::fs::write(root.path().join("_ci_workspaces/README"), "").unwrap();

        let at_work = pipelines_at_work(root.path(), 1).unwrap();
        assert_eq!(at_work, BTreeSet::from([10, 11, 12]));
        assert_eq!(
            pipelines_with_containers(root.path()).unwrap(),
            [(1, 10), (1, 11), (2, 9)]
        );
        assert_eq!(
            pipelines_with_a_workspace_alone(root.path()).unwrap(),
            [(1, 12), (2, 13)]
        );
    }

    /// The files of a job's steps, and a cache that was being restored, are
    /// beside the workspace: a pipeline that left only those is found by them,
    /// and they go with the workspace, whatever the job did to its directories.
    #[cfg(unix)]
    #[test]
    fn what_a_job_has_beside_its_workspace_is_found_and_removed_with_it() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().unwrap();
        for (pipeline_id, suffix) in [(10, ".steps"), (11, ".unpacked"), (12, "")] {
            let left = of_repository(root.path(), 1).join(format!("{pipeline_id}{suffix}"));
            let closed = left.join("temp/closed");
            std::fs::create_dir_all(&closed).unwrap();
            std::fs::write(closed.join("file"), "left").unwrap();
            std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        assert_eq!(
            pipelines_with_a_workspace_alone(root.path()).unwrap(),
            [(1, 10), (1, 11), (1, 12)]
        );
        for pipeline_id in [10, 11, 12] {
            remove(None, &workspace(root.path(), 1, pipeline_id)).unwrap();
        }
        let left = names_in(&of_repository(root.path(), 1)).unwrap();
        assert!(left.is_empty(), "{left:?}");
    }

    /// Git goes into what is mounted in a worktree it removes, and deletes all of
    /// it: a workspace that [`job_directory::remove`] leaves is not left to git.
    #[test]
    fn a_workspace_is_deleted_by_the_runner_and_not_by_git() {
        let root = tempfile::tempdir().unwrap();
        let repository = root.path().join("repository");
        std::fs::create_dir(&repository).unwrap();
        let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        let git = |args: &[&str]| {
            let output = gateway.run(args, Some(&repository)).unwrap();
            assert!(output.success(), "git {args:?}: {}", output.stderr_str());
            output.stdout_str().trim().to_string()
        };
        git(&["init", "--quiet"]);
        let tree = git(&["hash-object", "-t", "tree", "-w", "--stdin"]);
        let author = ["-c", "user.name=Test", "-c", "user.email=test@example.test"];
        let commit = git(&[&author[..], &["commit-tree", "-m", "seed", &tree]].concat());
        let workspace = workspace(root.path(), 1, 10);
        std::fs::create_dir_all(workspace.parent().unwrap()).unwrap();
        let path = workspace.to_string_lossy();
        git(&["worktree", "add", "--quiet", "--detach", &path, &commit]);
        std::fs::write(workspace.join("mounted"), "").unwrap();
        // As a server that was killed in the middle of `worktree add` leaves it.
        git(&["worktree", "lock", &path]);
        let steps = of_repository(root.path(), 1).join("10.steps");
        let held = HeldDirectory::open(&repository).unwrap();
        std::fs::create_dir(&steps).unwrap();

        let refused = remove_by(
            |_| Err(io::Error::other("a mount point")),
            Some(&held),
            &workspace,
        );
        assert!(workspace.join("mounted").exists());
        let error = format!("{:#}", refused.unwrap_err());
        assert!(error.contains("a mount point"), "{error}");
        assert!(!steps.exists());

        remove(Some(&held), &workspace).unwrap();
        assert!(!workspace.exists());
        let left = git(&["worktree", "list", "--porcelain"]);
        assert_eq!(left.matches("worktree ").count(), 1, "{left}");
    }

    /// One panic must not leave every job after it without a workspace.
    #[test]
    fn a_panic_under_a_lock_does_not_stop_the_measuring_after_it() {
        let repo = tempfile::tempdir().unwrap();
        let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        let git = |args: &[&str]| {
            let output = gateway.run(args, Some(repo.path())).unwrap();
            assert!(output.success(), "git {args:?}: {}", output.stderr_str());
            output.stdout_str().trim().to_string()
        };
        git(&["init", "--quiet"]);
        std::fs::write(repo.path().join("README.md"), "text\n").unwrap();
        git(&["add", "."]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "commit",
            "--quiet",
            "-m",
            "seed",
        ]);
        let commit = git(&["rev-parse", "HEAD"]);
        assert_eq!(size_of(repo.path(), &commit).unwrap().bytes, 5);
        let slot = MEASURED.lock().unwrap().last().unwrap().1.clone();
        crate::test_support::poison(&slot);
        crate::test_support::poison(&MEASURED);
        assert_eq!(size_of(repo.path(), &commit).unwrap().bytes, 5);
    }
}
