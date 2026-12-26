use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=PLOMBIR_GIT_VERSION");
    // A tag can be added without touching a crate source file. Cargo must
    // rerun this build script then, including when Git packs older refs.
    //
    // Only what exists is named: to Cargo a missing path has always changed, and
    // it would build this crate, and all that need it, again on every call. A
    // fresh clone may have no `packed-refs`; packing its tags later changes
    // `refs/tags`. A linked worktree has a `HEAD` of its own, and no refs.
    for (dir, names) in [
        ("--git-dir", &["HEAD"][..]),
        ("--git-common-dir", &["refs/tags", "packed-refs"][..]),
    ] {
        let Ok(output) = Command::new("git").args(["rev-parse", dir]).output() else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        let answer = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let Ok(git_dir) = std::fs::canonicalize(answer) else {
            continue;
        };
        for path in names.iter().map(|name| git_dir.join(name)) {
            if path.exists() {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }
    }

    let package_version = std::env::var("CARGO_PKG_VERSION").expect("Cargo package version");
    let release_tag = format!("v{package_version}");
    let version = match std::env::var("PLOMBIR_GIT_VERSION") {
        Ok(value) if !value.is_empty() => {
            assert_eq!(
                value, release_tag,
                "release tag must match the Cargo package version"
            );
            value
        }
        _ => {
            if let Ok(output) = Command::new("git")
                .args([
                    "describe", "--tags", "--match", "v[0-9]*", "--always", "--dirty",
                ])
                .output()
            {
                if output.status.success() {
                    let described = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                    if !described.is_empty() {
                        println!("cargo:rustc-env=PLOMBIR_GIT_VERSION={described}");
                        return;
                    }
                }
            }
            format!("{release_tag}-unreleased")
        }
    };
    println!("cargo:rustc-env=PLOMBIR_GIT_VERSION={version}");
}
