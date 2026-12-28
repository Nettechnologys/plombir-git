//! How the server changes refs: with git, and not with gix.
//!
//! What a ref is at stands in its own file, or in `packed-refs` once `git pack-refs`
//! has moved it there, which `git gc` runs. gix reads `packed-refs` and takes its lock
//! after that, so what was packed in between it does not know:
//!
//! * To delete a packed ref it writes the file anew, without the refs that came into it
//!   meanwhile, whose own files are gone by then: branches nobody touched
//!   (card_a91643041f41).
//! * To compare a ref with what it should be at it finds the value from before, takes
//!   the change for a good one, and somebody else's push is overwritten.
//!
//! git locks the ref first and reads then. A write that expects nothing of the ref may
//! be left to gix: it does not touch `packed-refs`.

use std::ops::ControlFlow;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{ensure, Context, Result};
use gix::actor::SignatureRef;

/// What a ref has to be at for its change to be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Was<'a> {
    /// Whatever it is at, or nothing.
    Anything,
    /// The ref is not there.
    Missing,
    /// It is at this object.
    At(&'a str),
}

/// One ref to point at the object `to`, or to delete for `None`.
#[derive(Debug, Clone, Copy)]
pub struct RefChange<'a> {
    pub name: &'a str,
    pub to: Option<&'a str>,
    pub was: Was<'a>,
}

/// Marks the error of a change that git looked at and did not make: a ref is not at
/// what it was to be, or its lock was not to be had. None of the refs is changed.
#[derive(Debug, thiserror::Error)]
#[error("git did not change the refs")]
pub struct Refused;

/// Marks the error of a change that git had begun to make: it had the locks of all the
/// refs, and each was at what it was to be. Some may be changed, the first ones first.
#[derive(Debug, thiserror::Error)]
#[error("git did not get to change all of the refs")]
pub struct Unfinished;

/// Make every one of `changes`, or none, in the order given: a crash leaves the first
/// ones made. `why` and `by` are for the reflog, where there is one; without `by` it is
/// the server. An error that is neither [`Refused`] nor [`Unfinished`] is one of
/// something else than the refs, and changed none of them.
///
/// The names are taken as they are, a symbolic ref is not followed. Blocking, and waits
/// for the locks of others ([`crate::kept_refs::REF_LOCK_WAIT`]).
pub fn change_refs(
    repo_path: &Path,
    changes: &[RefChange<'_>],
    why: &str,
    by: Option<SignatureRef<'_>>,
) -> Result<()> {
    if changes.is_empty() {
        return Ok(());
    }
    let mut instructions = "start\0".to_string();
    for change in changes {
        instructions.push_str(&instruction(change)?);
    }
    instructions.push_str("prepare\0commit\0");
    let (name, email) = by.map_or_else(
        || ("Plombir Git".into(), "noreply@plombir-git.local".into()),
        |by| (by.name.to_string(), by.email.to_string()),
    );
    let mut who: Vec<(&str, &str)> = vec![
        ("GIT_COMMITTER_NAME", &name),
        ("GIT_COMMITTER_EMAIL", &email),
    ];
    if let Some(by) = by {
        who.push(("GIT_COMMITTER_DATE", by.time));
    }
    let gateway = crate::cli_gateway::global_gateway();
    let git = gateway
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    // It says so before it writes the first one, and is heard also if it is stopped.
    let said = Arc::new(Mutex::new(Vec::new()));
    let hears = Arc::clone(&said);
    let output = crate::invocation::local(git).run_with_input_into(
        &["update-ref", "-m", why, "--no-deref", "--stdin", "-z"],
        Some(repo_path),
        &who,
        instructions.as_bytes(),
        Box::new(move |bytes| {
            lock(&hears).extend_from_slice(bytes);
            ControlFlow::Continue(())
        }),
    );
    let exited = matches!(&output, Ok(Some(output)) if output.status.code().is_some());
    let made = output.and_then(|output| {
        output
            .context("nobody stops git from here")?
            .ensure_success()
    });
    let begun = lock(&said)
        .split(|byte| *byte == b'\n')
        .any(|line| line == b"prepare: ok");
    if begun {
        made.context(Unfinished)
    } else if exited {
        made.context(Refused)
    } else {
        made
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `change` for `git update-ref --stdin -z`, where a NUL ends every field and an empty
/// one means that nothing is expected.
fn instruction(change: &RefChange<'_>) -> Result<String> {
    let RefChange { name, to, was } = *change;
    ensure!(
        !name.is_empty() && !name.contains('\0'),
        "{name:?} is not the name of a ref"
    );
    let id = |object: &str| -> Result<gix::ObjectId> {
        let id = gix::ObjectId::from_hex(object.as_bytes())
            .with_context(|| format!("{object:?} is not an object id"))?;
        ensure!(!id.is_null(), "{name} cannot be at no object");
        Ok(id)
    };
    let kind = to.map(id).transpose()?.map(|id| id.kind());
    let was = match was {
        Was::Anything => String::new(),
        Was::Missing => {
            let kind = kind.with_context(|| format!("{name} is to be deleted though missing"))?;
            gix::ObjectId::null(kind).to_string()
        }
        Was::At(at) => id(at)?.to_string(),
    };
    Ok(match to {
        Some(to) => format!("update {name}\0{to}\0{was}\0"),
        None => format!("delete {name}\0{was}\0"),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use super::*;

    fn delete<'a>(name: &'a str, was: Was<'a>) -> RefChange<'a> {
        RefChange {
            name,
            to: None,
            was,
        }
    }

    fn change(bare: &Path, changes: &[RefChange<'_>]) -> Result<()> {
        change_refs(bare, changes, "test", None)
    }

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
        let commit = commit(&bare, &tree, "first");
        (bare, commit)
    }

    fn commit(bare: &Path, tree: &str, message: &str) -> String {
        let identity = ["-c", "user.name=test", "-c", "user.email=test@example.com"];
        git(
            bare,
            &[&identity[..], &["commit-tree", tree, "-m", message]].concat(),
        )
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
                change(&bare, &[delete(GOES, Was::Anything)]).unwrap();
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

    /// Three writers move one ref on from what each has read, while git packs it. An
    /// object that two of them have moved it on from was overwritten: whoever came
    /// second was told that nobody had come before. With gix that was so for one in a
    /// hundred.
    #[test]
    fn no_change_is_overwritten_while_git_packs_the_refs() {
        const REF: &str = "refs/heads/main";
        let temp = tempfile::tempdir().unwrap();
        let (bare, first) = repository(temp.path());
        git(&bare, &["update-ref", REF, &first]);
        let tree = git(&bare, &["rev-parse", &format!("{first}^{{tree}}")]);
        let made = std::sync::Mutex::new(Vec::new());
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let (bare, tree, made, done) = (&bare, &tree, &made, &done);
            for writer in 0..3 {
                scope.spawn(move || {
                    for n in 0.. {
                        if done.load(Ordering::SeqCst) {
                            return;
                        }
                        let commit = commit(bare, tree, &format!("{writer} {n}"));
                        let was = git(bare, &["rev-parse", REF]);
                        let moved = RefChange {
                            name: REF,
                            to: Some(&commit),
                            was: Was::At(&was),
                        };
                        match change(bare, &[moved]) {
                            Ok(()) => made.lock().unwrap().push(was),
                            Err(error) => assert!(error.is::<Refused>(), "{error:#}"),
                        }
                    }
                });
            }
            let end = Instant::now() + Duration::from_secs(4);
            while Instant::now() < end {
                git(bare, &["pack-refs", "--all"]);
            }
            done.store(true, Ordering::SeqCst);
        });
        let mut made = made.into_inner().unwrap();
        let count = made.len();
        assert!(count > 20, "only {count} changes were made");
        made.sort();
        made.dedup();
        assert_eq!(
            count - made.len(),
            0,
            "of {count} changes, so many are lost"
        );
    }

    /// All or none, and only what is where it is said to be.
    #[test]
    fn a_ref_that_has_moved_keeps_all_of_them() {
        let temp = tempfile::tempdir().unwrap();
        let (bare, first) = repository(temp.path());
        let tree = git(&bare, &["rev-parse", &format!("{first}^{{tree}}")]);
        let second = commit(&bare, &tree, "second");
        let [one, two] = ["refs/heads/one", "refs/heads/two"];
        let set = |name, to, was| RefChange {
            name,
            to: Some(to),
            was,
        };
        let refs = || {
            git(
                &bare,
                &["for-each-ref", "--format=%(refname) %(objectname)"],
            )
        };

        let both = [
            set(one, &first, Was::Missing),
            set(two, &first, Was::Missing),
        ];
        change(&bare, &both).unwrap();
        let before = refs();
        assert_eq!(before, format!("{one} {first}\n{two} {first}"));
        for refused in [
            set(two, &second, Was::Missing),
            set(two, &second, Was::At(&second)),
            delete(two, Was::At(&second)),
            delete("refs/heads/none", Was::At(&first)),
        ] {
            let error = change(&bare, &[delete(one, Was::Anything), refused]).unwrap_err();
            assert!(error.is::<Refused>(), "{refused:?}: {error:#}");
            assert!(!error.is::<Unfinished>(), "{refused:?}: {error:#}");
            assert_eq!(refs(), before, "{refused:?}");
        }
        change(
            &bare,
            &[
                set(one, &second, Was::At(&first)),
                delete(two, Was::At(&first)),
            ],
        )
        .unwrap();
        assert_eq!(refs(), format!("{one} {second}"));
        change(&bare, &[delete(two, Was::Anything)]).expect("it is gone already");
    }

    /// The fields of an instruction end with a NUL, and an empty one has a meaning.
    #[test]
    fn what_is_no_name_and_no_object_is_not_said_to_git() {
        let temp = tempfile::tempdir().unwrap();
        let (bare, first) = repository(temp.path());
        git(&bare, &["update-ref", "refs/heads/main", &first]);
        let two = format!("refs/heads/none\0\0delete refs/heads/main\0{first}");
        let null = "0".repeat(40);
        let to = |to| RefChange {
            name: "refs/heads/main",
            to: Some(to),
            was: Was::Anything,
        };
        for refused in [
            delete(&two, Was::Anything),
            delete("", Was::Anything),
            delete("refs/heads/main", Was::At("")),
            delete("refs/heads/main", Was::At(&null)),
            delete("refs/heads/main", Was::Missing),
            to(""),
            to(&null),
            to("main"),
        ] {
            let error = change(&bare, &[refused]).unwrap_err();
            assert!(!error.is::<Refused>(), "git was asked: {refused:?}");
        }
        assert_eq!(git(&bare, &["rev-parse", "refs/heads/main"]), first);
        change(Path::new("/nowhere"), &[]).expect("nothing to do, and git not started");
    }

    /// The refs of a merge are written in this order, which a crash in between is
    /// judged by.
    #[test]
    fn the_first_ref_is_written_first() {
        let temp = tempfile::tempdir().unwrap();
        let (bare, first) = repository(temp.path());
        // The last one cannot be put in place: a directory that is not empty is there.
        let names = ["refs/z/1", "refs/heads/main", "refs/a/2"];
        std::fs::create_dir_all(bare.join("logs/refs/a/2/in-the-way")).unwrap();
        std::fs::write(bare.join("logs/refs/a/2/in-the-way/file"), "").unwrap();
        git(&bare, &["config", "core.logAllRefUpdates", "always"]);
        let changes = names.map(|name| RefChange {
            name,
            to: Some(&first),
            was: Was::Missing,
        });
        let error = change(&bare, &changes).unwrap_err();
        assert!(
            error.is::<Unfinished>() && !error.is::<Refused>(),
            "{error:#}"
        );
        let written = git(&bare, &["for-each-ref", "--format=%(refname)"]);
        assert_eq!(written, "refs/heads/main\nrefs/z/1");
    }
}
