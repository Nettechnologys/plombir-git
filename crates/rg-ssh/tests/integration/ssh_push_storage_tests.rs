//! A push over SSH goes into the repository whose access was checked, and into no
//! other one that has its name by then (card_62f46b090e4b).
//!
//! It arrives in its client's time, and the repository can be renamed meanwhile. From
//! when it is all there until its refs are written the repository stays where it is.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use rg_core::operation_lock::{take, take_if_free, Subject};
use tokio::io::AsyncWriteExt;

use crate::ssh_push_policy_tests::{fixture_giving_git, git, Fixture, Outcome};
use crate::ssh_push_waits_for_lfs_tests::push_of_one_commit;

/// The repository of the fixture, and beside it one that takes its name.
struct Names {
    fixture: Fixture,
    root: PathBuf,
}

const BRANCHES: [&str; 3] = ["one", "two", "three"];

/// Both repositories have the same [`BRANCHES`].
async fn names(git_secs: u64) -> Names {
    let fixture = fixture_giving_git(git_secs).await;
    let root = fixture.bare.parent().unwrap().parent().unwrap();
    let root = root.to_path_buf();
    rg_core::repo::service::create_repo(
        &fixture.db,
        fixture.owner.id,
        "other",
        None,
        true,
        &root,
        None,
    )
    .await
    .unwrap();
    let names = Names { fixture, root };
    let main = git(&names.fixture.work, &["rev-parse", "main"], None);
    for repo in ["policy", "other"] {
        let bare = names.bare(repo);
        let source = names.fixture.work.to_str().unwrap();
        let fetched = git(&bare, &["fetch", "-q", source, "main"], None);
        assert!(fetched.success, "{}", fetched.output);
        for branch in BRANCHES {
            let to = format!("refs/heads/{branch}");
            let made = git(&bare, &["update-ref", &to, main.output.trim()], None);
            assert!(made.success, "{}", made.output);
        }
    }
    names
}

impl Names {
    fn bare(&self, name: &str) -> PathBuf {
        self.root.join(format!("owner/{name}.git"))
    }

    async fn rename(&self, from: &str, to: &str) -> anyhow::Result<()> {
        let store = Arc::new(rg_core::blob_storage::LocalBlobStorage::new(&self.root));
        let images = rg_core::package_registry::oci::storage::OciStorage::from_backend(
            store.clone(),
            self.root.join("../oci-uploads"),
            None,
        );
        let nobody = rg_core::audit::AuditActor::none();
        rg_core::repo::service::rename_repo(
            &self.fixture.db,
            "owner",
            from,
            to,
            Default::default(),
            &self.root,
            store.as_ref(),
            &images,
            &rg_core::audit::AuditEvent::new(&nobody, "test", None, None, None, None, None),
        )
        .await
        .map(drop)
    }

    /// The repository of the push gives its name to the other one, if it can.
    async fn swap(&self) -> bool {
        let moved = self.rename("policy", "moved").await.is_ok();
        if moved {
            self.rename("other", "policy").await.unwrap();
        }
        moved
    }

    fn branches(&self, name: &str) -> Vec<String> {
        let args = ["for-each-ref", "--format=%(refname:short)", "refs/heads"];
        let listed = git(&self.bare(name), &args, None);
        assert!(listed.success, "{}", listed.output);
        let mut branches: Vec<_> = listed.output.lines().map(str::to_owned).collect();
        branches.retain(|branch| branch != "main");
        branches
    }

    /// Whether a push has the repository for itself and others like it.
    async fn is_kept(&self) -> bool {
        let repository = Subject::Repository(self.fixture.repo_id);
        let free = take_if_free(&self.root, repository).await.unwrap();
        free.is_none()
    }

    async fn is_kept_soon(&self) -> bool {
        for _ in 0..60 {
            if self.is_kept().await {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }
}

fn delete(names: &Names, branches: &[&str]) -> tokio::task::JoinHandle<Outcome> {
    let (work, ssh) = (
        names.fixture.work.clone(),
        names.fixture.owner.ssh_command.clone(),
    );
    let mut args = vec!["push".to_owned(), "origin".to_owned()];
    args.extend(branches.iter().map(|branch| format!(":{branch}")));
    tokio::task::spawn_blocking(move || {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        git(&work, &args, Some(&ssh))
    })
}

/// Everything below `directory` that is not a finished part of a repository.
fn unfinished(directory: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut open = vec![directory.to_path_buf()];
    while let Some(next) = open.pop() {
        for entry in std::fs::read_dir(next).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(".receive-quarantine-") || name.starts_with("tmp_") {
                found.push(entry.path().display().to_string());
            }
            if entry.file_type().unwrap().is_dir() {
                open.push(entry.path());
            }
        }
    }
    found
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_push_is_written_to_the_repository_whose_access_was_checked() {
    let names = names(300).await;
    // A push that deletes a branch asks for this one last, when all else is checked.
    let bases = Subject::Bases(names.fixture.repo_id);
    let ahead = take(&names.root, bases).await.unwrap();
    let push = delete(&names, &["one"]);
    names.is_kept_soon().await;

    let moved = names.swap().await;
    drop(ahead);
    let pushed = push.await.unwrap();
    assert!(pushed.success, "{}", pushed.output);
    let (ours, others) = if moved {
        ("moved", "policy")
    } else {
        ("policy", "other")
    };
    assert_eq!(
        names.branches(others),
        ["one", "three", "two"],
        "the push is in another repository"
    );
    assert_eq!(names.branches(ours), ["three", "two"]);

    // And it is in nobody's way once it is done.
    if !moved {
        assert!(names.swap().await);
    }
}

/// While a push arrives it is in no repository, not with a temporary file either: the
/// directory it was opened on can be another's before it is all there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_push_that_arrives_leaves_nothing_in_a_repository_that_takes_the_name() {
    let names = names(300).await;
    let (request, _) = push_of_one_commit();
    let (host, port) = names.fixture.server.addr().rsplit_once(':').unwrap();
    let mut ssh = names.fixture.owner.ssh_command.split(' ');
    let mut client = tokio::process::Command::new(ssh.next().unwrap())
        .args(ssh)
        .args(["-p", port, &format!("git@{host}")])
        .arg("git-receive-pack '/owner/policy.git'")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut say = client.stdin.take().unwrap();
    let (begun, rest) = request.split_at(request.len() - 10);
    say.write_all(begun).await.unwrap();
    say.flush().await.unwrap();
    // Time for what has arrived to be read.
    tokio::time::sleep(Duration::from_secs(1)).await;

    let meanwhile = unfinished(&names.root.join("owner"));
    assert!(names.swap().await, "a push that arrives keeps the name");
    say.write_all(rest).await.unwrap();
    drop(say);
    let answer = tokio::time::timeout(Duration::from_secs(60), client.wait_with_output());
    let answer = answer.await.expect("the push is answered").unwrap();
    let answer = String::from_utf8_lossy(&answer.stdout).into_owned();

    let left = unfinished(&names.root.join("owner"));
    assert_eq!((meanwhile, left), (Vec::new(), Vec::new()), "{answer}");
    assert!(
        answer.contains("ng refs/heads/main The repository was renamed or moved"),
        "{answer}"
    );
    for name in ["policy", "moved"] {
        assert_eq!(names.branches(name), ["one", "three", "two"], "{name}");
    }
}

/// A push that meets a rename waits for it a while, and is told to come again when that
/// was not enough.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_push_waits_for_a_rename_under_way() {
    let names = names(300).await;
    let repository = Subject::Repository(names.fixture.repo_id);
    let renaming = take(&names.root, repository).await.unwrap();
    let refused = delete(&names, &["one"]).await.unwrap();
    assert!(!refused.success, "{}", refused.output);
    assert!(
        refused
            .output
            .contains("renamed, moved, deleted or imported into right now"),
        "{}",
        refused.output
    );
    assert_eq!(names.branches("policy"), ["one", "three", "two"]);

    let push = delete(&names, &["one"]);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!push.is_finished(), "the push did not wait");
    drop(renaming);
    let pushed = push.await.unwrap();
    assert!(pushed.success, "{}", pushed.output);
    assert_eq!(names.branches("policy"), ["three", "two"]);
}

/// The refs of a push that has run out of time may still be on their way, and the
/// repository stays until they are written.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_push_that_ran_out_of_time_keeps_the_repository_until_it_is_done() {
    const BUDGET: u64 = 1;
    let names = names(BUDGET).await;
    // Git waits a second for this file, once for all branches and then for ever fewer.
    let in_the_way = names.bare("policy").join("packed-refs.lock");
    std::fs::write(&in_the_way, "").unwrap();
    let push = delete(&names, &BRANCHES);
    assert!(names.is_kept_soon().await, "the push does not keep it");
    let until = tokio::time::Instant::now() + Duration::from_secs(BUDGET * 3);
    while tokio::time::Instant::now() < until {
        assert!(names.is_kept().await, "the refs are still being written");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let pushed = push.await.unwrap();
    assert!(!pushed.success, "{}", pushed.output);
    std::fs::remove_file(in_the_way).unwrap();
    assert!(names.swap().await, "the push still has the repository");
}
