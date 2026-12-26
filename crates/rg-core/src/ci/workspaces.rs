//! Where the embedded runner works, and what an interrupted one leaves there.
//!
//! A pipeline is worked on in `_ci_workspaces/<repository>/<pipeline>` under the
//! storage root. Beside that directory, `<pipeline>.containers` names the
//! containers its jobs run in, from before the first one starts until all are
//! known to be gone. A run that ends in order removes both, so what is found
//! here belongs to a pipeline that is being executed or whose server is gone.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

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

/// The pipelines of `repo_id` that have a workspace or containers.
pub fn pipelines_at_work(storage_root: &Path, repo_id: i64) -> io::Result<BTreeSet<i64>> {
    let names = names_in(&of_repository(storage_root, repo_id))?;
    Ok(names
        .iter()
        .filter_map(|name| number(name.strip_suffix(CONTAINERS).unwrap_or(name)))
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
    }
}
