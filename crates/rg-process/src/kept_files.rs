//! What a job may ask to be kept: the name of an artifact, the key of a cache,
//! and the paths of either. One rule for the server, which reads the workflow,
//! and for both runners, which may only learn a name between two steps.

use std::path::{Component, Path};

/// The longest name an artifact is stored under whole.
const MAX_NAME_BYTES: usize = 100;
/// The longest key a cache is found by.
const MAX_KEY_BYTES: usize = 512;
/// The most paths of one artifact or of one cache.
const MAX_PATHS: usize = 64;

/// Why no artifact can be published under `name` from `paths`.
///
/// The store strips any other character out of a name, so one written with a
/// space or a slash would be published under a name nobody wrote.
pub fn check_artifact(name: &str, paths: &[String]) -> Result<(), String> {
    if name.is_empty() || name.len() > MAX_NAME_BYTES {
        return Err(format!(
            "artifact name must contain 1-{MAX_NAME_BYTES} characters"
        ));
    }
    let allowed = |ch: char| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_');
    if !name.chars().all(allowed) || name.chars().all(|ch| ch == '.') {
        return Err(format!(
            "artifact name '{name}' must use only ASCII letters, digits, '.', '-' and '_'"
        ));
    }
    check_paths("artifact", paths)
}

/// Why nothing can be kept under `key` from `paths`.
pub fn check_cache(key: &str, paths: &[String]) -> Result<(), String> {
    if key.is_empty() || key.len() > MAX_KEY_BYTES {
        return Err(format!("cache key must contain 1-{MAX_KEY_BYTES} bytes"));
    }
    check_paths("cache", paths)
}

fn check_paths(what: &str, paths: &[String]) -> Result<(), String> {
    if paths.is_empty() || paths.len() > MAX_PATHS {
        return Err(format!("{what} requires 1-{MAX_PATHS} paths"));
    }
    for path in paths {
        if path.is_empty() {
            return Err(format!("{what} path must not be empty"));
        }
        let leaves = |component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        };
        let path_value = Path::new(path);
        if path_value.is_absolute() || path_value.components().any(leaves) {
            return Err(format!(
                "{what} path must stay within the workspace: {path}"
            ));
        }
    }
    Ok(())
}
