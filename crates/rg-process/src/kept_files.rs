//! What a job may ask to be kept: the name of an artifact, the key of a cache,
//! and the paths of either. One rule for the server, which reads the workflow,
//! and for both runners, which may only learn a name between two steps.

/// The longest name a native `.plombir-git-ci.yml` artifact is stored under whole.
const MAX_NAME_BYTES: usize = 100;
/// The longest name an Actions artifact may have (GitHub's limit, and the
/// column ceiling of `artifacts.name`).
pub const MAX_ACTIONS_ARTIFACT_NAME_BYTES: usize = 255;
/// The longest key a cache is found by.
const MAX_KEY_BYTES: usize = 512;
/// The most paths of one artifact or of one cache.
const MAX_PATHS: usize = 64;
/// The most `restore-keys` prefixes allowed on one `actions/cache` step.
pub const MAX_RESTORE_KEYS: usize = 16;
/// The most `actions/cache` / `actions/cache/restore` / `actions/cache/save`
/// steps allowed in one job.
pub const MAX_CACHE_ACTIONS_PER_JOB: usize = 16;

/// Why a native `.plombir-git-ci.yml` artifact cannot be published under `name`
/// from `paths`.
///
/// Native jobs keep the stricter ASCII name set documented in `docs/ci.md`, and
/// runners below protocol 11 accept only these names.
pub fn check_artifact(name: &str, paths: &[String]) -> Result<(), String> {
    check_legacy_artifact_name(name)?;
    check_paths("artifact", paths)
}

/// Whether `name` satisfies the pre-protocol-11 ASCII artifact name rule.
pub fn is_legacy_artifact_name(name: &str) -> bool {
    check_legacy_artifact_name(name).is_ok()
}

fn check_legacy_artifact_name(name: &str) -> Result<(), String> {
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
    Ok(())
}

/// Why an Actions artifact cannot be named `name` (GitHub's rule: 1–255 bytes,
/// no leading or trailing whitespace, not `.` or `..`, and none of
/// `" : < > | * ? \ /`, CR, LF or control characters).
pub fn check_actions_artifact_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > MAX_ACTIONS_ARTIFACT_NAME_BYTES {
        return Err(format!(
            "artifact name must contain 1-{MAX_ACTIONS_ARTIFACT_NAME_BYTES} bytes"
        ));
    }
    if name.trim() != name {
        return Err(format!(
            "artifact name '{name}' must not start or end with whitespace"
        ));
    }
    if matches!(name, "." | "..") {
        return Err(format!("artifact name '{name}' is not allowed"));
    }
    if let Some(bad) = name.chars().find(|ch| {
        matches!(
            ch,
            '"' | ':' | '<' | '>' | '|' | '*' | '?' | '\\' | '/' | '\r' | '\n'
        ) || ch.is_control()
    }) {
        return Err(format!(
            "artifact name '{name}' contains forbidden character {:?}",
            bad
        ));
    }
    Ok(())
}

/// Why an Actions artifact cannot be published under `name` from `paths`.
pub fn check_actions_artifact(name: &str, paths: &[String]) -> Result<(), String> {
    check_actions_artifact_name(name)?;
    check_paths("artifact", paths)
}

/// Why `name` cannot be used as a directory or file name on Windows: a trailing
/// dot or space, or a DOS device name (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`,
/// `LPT1`–`LPT9`, with or without an extension).
pub fn check_windows_artifact_dir_name(name: &str) -> Result<(), String> {
    check_windows_component_name("artifact name", name)
}

/// Same Windows path-component check with a caller-supplied label (e.g.
/// `"download path component"` for `actions/download-artifact` `path:`).
pub fn check_windows_component_name(what: &str, name: &str) -> Result<(), String> {
    if name.ends_with('.') || name.ends_with(' ') {
        return Err(format!(
            "{what} '{name}' cannot be used as a directory name on Windows (ends with '.' or \
             space)"
        ));
    }
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    let upper = stem.to_ascii_uppercase();
    let reserved = matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if reserved {
        return Err(format!(
            "{what} '{name}' is a reserved device name on Windows"
        ));
    }
    Ok(())
}

/// Why nothing can be kept under `key` from `paths`.
pub fn check_cache(key: &str, paths: &[String]) -> Result<(), String> {
    if key.is_empty() || key.len() > MAX_KEY_BYTES {
        return Err(format!("cache key must contain 1-{MAX_KEY_BYTES} bytes"));
    }
    check_paths("cache", paths)
}

/// Why `key` cannot be used as an Actions cache key or restore-key prefix:
/// 1–512 bytes UTF-8, no commas (GitHub reserves `,` as a key separator) and
/// no control characters (`\0`, `\r`, `\n`, etc.).
pub fn check_actions_cache_key(key: &str) -> Result<(), String> {
    if key.is_empty() || key.len() > MAX_KEY_BYTES {
        return Err(format!("cache key must contain 1-{MAX_KEY_BYTES} bytes"));
    }
    if key.contains(',') {
        return Err(format!("cache key '{key}' must not contain commas"));
    }
    if let Some(bad) = key.chars().find(|ch| ch.is_control()) {
        return Err(format!(
            "cache key '{key}' contains forbidden control character {:?}",
            bad
        ));
    }
    Ok(())
}

/// Why `restore_keys` cannot be used on an `actions/cache` step.
pub fn check_actions_cache_restore_keys(restore_keys: &[String]) -> Result<(), String> {
    if restore_keys.len() > MAX_RESTORE_KEYS {
        return Err(format!(
            "cache accepts at most {MAX_RESTORE_KEYS} restore-keys, got {}",
            restore_keys.len()
        ));
    }
    for key in restore_keys {
        check_actions_cache_key(key)?;
    }
    Ok(())
}

/// Why `key`, `restore_keys` and `paths` cannot be used on a protocol-12
/// `actions/cache` step.
pub fn check_actions_cache(
    key: &str,
    restore_keys: &[String],
    paths: &[String],
) -> Result<(), String> {
    check_actions_cache_key(key)?;
    check_actions_cache_restore_keys(restore_keys)?;
    check_paths("cache", paths)
}

/// Deterministic SHA-256 fingerprint of a normalized cache `paths` list
/// (GitHub Actions cache `version` analogue).
///
/// Two cache steps using the same `key` with different `path:` sets produce
/// distinct version hashes and never collide on exact or prefix restores.
/// Positive-only path lists are sorted and deduplicated so reordering two
/// cached directories still hits; lists containing `!` negations preserve
/// declaration order because negation order is semantically significant.
pub fn cache_paths_version(paths: &[String]) -> String {
    use sha2::{Digest as _, Sha256};

    let mut normalized = Vec::new();
    let mut has_negation = false;
    for raw in paths {
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let (negated, body) = match trimmed.strip_prefix('!') {
                Some(rest) => {
                    has_negation = true;
                    (true, rest.trim())
                }
                None => (false, trimmed),
            };
            if body.is_empty() {
                continue;
            }
            let mut canonical = body;
            while let Some(rest) = canonical.strip_prefix("./") {
                canonical = rest;
            }
            let canonical = canonical.trim_end_matches('/');
            let canonical = if canonical.is_empty() {
                if body.starts_with('~') {
                    "~"
                } else {
                    "."
                }
            } else {
                canonical
            };
            if negated {
                normalized.push(format!("!{canonical}"));
            } else {
                normalized.push(canonical.to_owned());
            }
        }
    }
    if !has_negation {
        normalized.sort();
        normalized.dedup();
    }
    let mut hasher = Sha256::new();
    hasher.update(b"plombir-git-cache-paths-v1\0");
    for item in &normalized {
        hasher.update(item.as_bytes());
        hasher.update([0]);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        write!(&mut out, "{byte:02x}").expect("writing hex into String cannot fail");
    }
    out
}

fn check_paths(what: &str, paths: &[String]) -> Result<(), String> {
    if paths.is_empty() || paths.len() > MAX_PATHS {
        return Err(format!("{what} requires 1-{MAX_PATHS} paths"));
    }
    let mut keeps = false;
    for path in paths {
        keeps |= crate::kept_paths::check_line(path).map_err(|why| format!("{what} {why}"))?;
    }
    if !keeps {
        return Err(format!(
            "{what} requires a path that is not left out with `!`"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actions_artifact_names_follow_github_rules() {
        for ok in [
            "artifact",
            "SARIF file",
            "MSIX Package (x64)",
            "dist-linux_x86_64.tar",
            "сборка 1.0",
            &"a".repeat(255),
        ] {
            assert_eq!(check_actions_artifact_name(ok), Ok(()), "{ok:?}");
        }
        assert!(is_legacy_artifact_name("dist-1.0_a"));
        assert!(!is_legacy_artifact_name("SARIF file"));

        let too_long = "a".repeat(256);
        for bad in [
            "",
            " ",
            " leading",
            "trailing ",
            ".",
            "..",
            "a/b",
            "a\\b",
            "a:b",
            "a\"b",
            "a<b",
            "a>b",
            "a|b",
            "a*b",
            "a?b",
            "a\rb",
            "a\nb",
            "a\0b",
            "a\x1fb",
            "a\x7fb",
            &too_long,
        ] {
            assert!(
                check_actions_artifact_name(bad).is_err(),
                "{bad:?} should be refused"
            );
        }
    }

    #[test]
    fn windows_reserved_and_trailing_dot_names_are_caught() {
        for bad in [
            "CON",
            "con",
            "Con.txt",
            "PRN",
            "AUX",
            "NUL",
            "com1",
            "COM9.tar",
            "LPT1",
            "lpt9.log",
            "trailing.",
            "ends..",
        ] {
            assert!(
                check_windows_artifact_dir_name(bad).is_err(),
                "{bad:?} should be refused on Windows"
            );
        }
        for ok in ["SARIF file", "console", "com10", "lpt0", "a.b"] {
            assert_eq!(check_windows_artifact_dir_name(ok), Ok(()), "{ok:?}");
        }
    }

    #[test]
    fn actions_cache_keys_and_path_versions_follow_rules() {
        for ok in [
            "Linux-cargo-abcdef",
            "Linux-cargo-",
            "my key with spaces",
            "я/ключ_1-2",
            &"k".repeat(512),
        ] {
            assert_eq!(check_actions_cache_key(ok), Ok(()), "{ok:?}");
        }
        let too_long = "k".repeat(513);
        for bad in ["", "a,b", "a\nb", "a\rb", "a\0b", "a\tb", &too_long] {
            assert!(check_actions_cache_key(bad).is_err(), "{bad:?}");
        }
        let too_many: Vec<String> = (0..=MAX_RESTORE_KEYS).map(|i| format!("k-{i}")).collect();
        assert!(check_actions_cache_restore_keys(&too_many).is_err());

        // Path version normalization: trailing slashes, leading `./`, comments, and
        // order of positive paths produce the same version; different paths or
        // negation order produce distinct versions.
        let v1 = cache_paths_version(&["target/".into(), "~/.cargo/bin".into()]);
        let v2 = cache_paths_version(&[
            "# comment".into(),
            "~/.cargo/bin/".into(),
            "./target".into(),
        ]);
        let v3 = cache_paths_version(&["node_modules".into()]);
        assert_eq!(v1, v2);
        assert_eq!(v1.len(), 64);
        assert_ne!(v1, v3);

        let neg1 = cache_paths_version(&["dist/**".into(), "!dist/tmp".into()]);
        let neg2 = cache_paths_version(&["!dist/tmp".into(), "dist/**".into()]);
        assert_ne!(neg1, neg2);
    }
}

#[test]
fn cache_versions_retain_negation_whitespace_and_normalize_components() {
    let v = |p: &str| cache_paths_version(&["dir".into(), p.into()]);
    assert_ne!(v("! target"), v("!target"));
    assert_eq!(v("a//b"), v("a/./b"));
    assert_eq!(v("~//.npm"), v("~/.npm"));
}
