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
}
