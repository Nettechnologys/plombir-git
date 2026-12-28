//! How the server deletes refs: with git, and never with gix.
//!
//! A ref that is packed goes by writing `packed-refs` anew without it. Whoever does
//! that has to read the file after taking its lock. gix reads it before, and what
//! `git pack-refs` has put into it meanwhile, which `git gc` runs, is not in what gix
//! writes: branches nobody touched are gone, as their own files are by then. Or the
//! ref that was to go is among them, and stays (card_a91643041f41).
//!
//! To write a ref is another matter: that does not touch `packed-refs`.

use std::path::Path;

use anyhow::{Context, Result};

/// Delete every ref of `refs`, all or none. One with an object id beside it goes only
/// if that is what it is at; without, one that is not there is no error. Blocking, and
/// waits for the locks of others ([`crate::kept_refs::REF_LOCK_WAIT`]).
pub(crate) fn delete_refs(repo_path: &Path, refs: &[(&str, Option<&str>)]) -> Result<()> {
    let wait = crate::kept_refs::REF_LOCK_WAIT.as_millis().to_string();
    let settings = [
        ("GIT_CONFIG_COUNT", "3"),
        ("GIT_CONFIG_KEY_0", "core.filesRefLockTimeout"),
        ("GIT_CONFIG_VALUE_0", &wait),
        ("GIT_CONFIG_KEY_1", "core.packedRefsTimeout"),
        ("GIT_CONFIG_VALUE_1", &wait),
        // No script of the host's or the repository's is asked.
        ("GIT_CONFIG_KEY_2", "core.hooksPath"),
        ("GIT_CONFIG_VALUE_2", "/dev/null"),
    ];
    let instructions: String = refs
        .iter()
        .map(|(name, at)| format!("delete {name}\0{}\0", at.unwrap_or_default()))
        .collect();
    crate::cli_gateway::global_gateway()
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error}"))?
        .run_with_input(
            &["update-ref", "--no-deref", "--stdin", "-z"],
            Some(repo_path),
            &settings,
            instructions.as_bytes(),
        )?
        .ensure_success()
        .context("failed to delete refs")
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use super::*;

    fn git(bare: &Path, args: &[&str]) -> String {
        let output = crate::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(args, Some(bare))
            .unwrap();
        output.ensure_success().unwrap();
        output.stdout_str().trim().to_string()
    }

    fn repository(root: &Path) -> (std::path::PathBuf, String) {
        let bare = root.join("repo.git");
        git(root, &["init", "--bare", "-q", bare.to_str().unwrap()]);
        let tree = git(&bare, &["hash-object", "-w", "-t", "tree", "/dev/null"]);
        let identity = ["-c", "user.name=test", "-c", "user.email=test@example.com"];
        let commit = [&identity[..], &["commit-tree", &tree, "-m", "first"]].concat();
        let commit = git(&bare, &commit);
        (bare, commit)
    }

    /// card_a91643041f41: branches are made and one ref comes and goes while git packs
    /// all of them. Every branch is still there in the end, and that ref never is.
    /// Deleted with gix, some twenty branches of these three seconds were gone.
    #[test]
    fn a_deletion_takes_no_other_ref_along_while_git_packs_them() {
        const GOES: &str = "refs/plombir/pr/1/publishing";
        let temp = tempfile::tempdir().unwrap();
        let (bare, commit) = repository(temp.path());
        let id = gix::ObjectId::from_hex(commit.as_bytes()).unwrap();
        let done = AtomicBool::new(false);
        let mut made = Vec::new();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::SeqCst) {
                    // The lock may be taken, and then it is the next one's turn.
                    crate::cli_gateway::global_gateway()
                        .as_ref()
                        .unwrap()
                        .run(&["pack-refs", "--all"], Some(&bare))
                        .ok();
                }
            });
            let end = Instant::now() + Duration::from_secs(3);
            let mut stays = 0;
            while Instant::now() < end {
                let any = gix::refs::transaction::PreviousValue::Any;
                let repo = crate::repository::open(&bare).unwrap();
                let branch = format!("refs/heads/b{}", made.len());
                // A lock that git has for a moment is no matter here.
                let write = |name: &str| {
                    while repo.reference(name, id, any.clone(), "").is_err() {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                };
                write(GOES);
                std::thread::sleep(Duration::from_millis(made.len() as u64 % 7));
                write(&branch);
                made.push(branch);
                delete_refs(&bare, &[(GOES, None)]).unwrap();
                stays += git(&bare, &["for-each-ref", GOES]).lines().count();
            }
            done.store(true, Ordering::SeqCst);
            assert_eq!(stays, 0, "a deleted ref is still there");
        });
        let left = git(&bare, &["for-each-ref", "--format=%(refname)"]);
        let left: std::collections::HashSet<&str> = left.lines().collect();
        let lost: Vec<_> = made
            .iter()
            .filter(|name| !left.contains(name.as_str()))
            .collect();
        assert!(
            lost.is_empty(),
            "of {}, these are lost: {lost:?}",
            made.len()
        );
    }

    /// All or none, and only what is where it is said to be.
    #[test]
    fn a_ref_that_has_moved_keeps_all_of_them() {
        let temp = tempfile::tempdir().unwrap();
        let (bare, commit) = repository(temp.path());
        let [one, two] = ["refs/heads/one", "refs/heads/two"];
        for name in [one, two] {
            git(&bare, &["update-ref", name, &commit]);
        }
        let other = "1".repeat(40);
        let count = || git(&bare, &["for-each-ref"]).lines().count();

        for refused in [other.as_str(), &"0".repeat(40)] {
            delete_refs(&bare, &[(one, None), (two, Some(refused))]).unwrap_err();
            assert_eq!(count(), 2, "{refused}");
        }
        delete_refs(&bare, &[(one, None), (two, Some(&commit))]).unwrap();
        assert_eq!(count(), 0);
        delete_refs(&bare, &[(one, None)]).expect("it is gone already");
        delete_refs(&bare, &[(two, Some(&commit))]).expect_err("it is not there");
    }
}
