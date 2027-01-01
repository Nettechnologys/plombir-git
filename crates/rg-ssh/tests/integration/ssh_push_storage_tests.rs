//! A push over SSH goes into the repository whose access was checked, and into no
//! other one that has its name by then (card_62f46b090e4b).
//!
//! It arrives in its client's time, and the repository can be renamed meanwhile. From
//! when it is all there until its refs are written the repository stays where it is.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use rg_core::operation_lock::{take, take_if_free, Subject};
use tokio::io::AsyncWriteExt;

use crate::ssh_push_policy_tests::{fixture_giving_git, git, person, Fixture, Outcome};
use crate::ssh_push_waits_for_lfs_tests::{push_of_one_commit, push_of_one_commit_with};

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
        let db = &self.fixture.db;
        let repository = rg_core::repo::service::find_repo_by_owner_name(db, "owner", from).await?;
        let repository = repository.context("nothing has this name")?;
        rg_core::repo::service::rename_repo(
            db,
            repository.id,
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

    /// `git-receive-pack` over the system's ssh, for a push said by hand.
    fn open_push(&self) -> tokio::process::Child {
        self.open("git-receive-pack")
    }

    fn open(&self, service: &str) -> tokio::process::Child {
        self.open_speaking("version=0", service)
    }

    fn open_speaking(&self, protocol: &str, service: &str) -> tokio::process::Child {
        let (host, port) = self.fixture.server.addr().rsplit_once(':').unwrap();
        let mut ssh = self.fixture.owner.ssh_command.split(' ');
        tokio::process::Command::new(ssh.next().unwrap())
            .args(ssh)
            .args(["-o", "SendEnv=GIT_PROTOCOL"])
            .args(["-p", port, &format!("git@{host}")])
            .arg(format!("{service} '/owner/policy.git'"))
            .env("GIT_PROTOCOL", protocol)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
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
    let mut client = names.open_push();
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
    keeps_the_repository_until_its_refs_are_deleted("refs/heads").await;
}

/// The same where no other lock is on the way: a tag is the base of no pull request,
/// and to delete one takes no objects.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deletion_of_tags_that_ran_out_of_time_keeps_the_repository_too() {
    keeps_the_repository_until_its_refs_are_deleted("refs/tags").await;
}

async fn keeps_the_repository_until_its_refs_are_deleted(namespace: &str) {
    const BUDGET: u64 = 1;
    let names = names(BUDGET).await;
    let refs = BRANCHES.map(|name| format!("{namespace}/{name}"));
    for to_delete in &refs {
        let made = git(
            &names.bare("policy"),
            &["update-ref", to_delete, "main"],
            None,
        );
        assert!(made.success, "{}", made.output);
    }
    // Git waits a second for this file, once for all branches and then for ever fewer.
    let in_the_way = names.bare("policy").join("packed-refs.lock");
    std::fs::write(&in_the_way, "").unwrap();
    let push = delete(&names, &refs.each_ref().map(String::as_str));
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

/// The sizes of the files without a name in which pushes to the server of this test
/// wait to be all there.
#[cfg(target_os = "linux")]
fn arriving(root: &Path) -> Vec<u64> {
    let staging = rg_core::staging::StagingArea::GitRequests.path_in(root);
    let open = std::fs::read_dir("/proc/self/fd").unwrap();
    open.filter_map(|file| {
        let file = file.unwrap().path();
        let is_ours = std::fs::read_link(&file).is_ok_and(|to| to.starts_with(&staging));
        is_ours.then(|| std::fs::metadata(&file).ok()).flatten()
    })
    .map(|file| file.len())
    .collect()
}

/// What has arrived of a push goes with it at once. Nothing of it has a name, so a
/// server that is killed leaves nothing either.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_push_that_does_not_end_leaves_nothing_on_the_disk() {
    const BUDGET: u64 = 4;
    let request = large_push();
    let names = names(BUDGET).await;
    for end in ["the client goes", "the time is up"] {
        let mut client = names.open_push();
        let mut say = client.stdin.take().unwrap();
        say.write_all(&request[..request.len() - 10]).await.unwrap();
        say.flush().await.unwrap();
        let until = tokio::time::Instant::now() + Duration::from_secs(3);
        while !arriving(&names.root).iter().any(|size| *size > 0) {
            assert!(
                tokio::time::Instant::now() < until,
                "{end}: nothing arrives"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let staging = rg_core::staging::StagingArea::GitRequests.path_in(&names.root);
        assert_eq!(std::fs::read_dir(staging).unwrap().count(), 0, "{end}");

        let mut most = Duration::from_secs(BUDGET + 3);
        if end == "the client goes" {
            client.kill().await.unwrap();
            most = Duration::from_secs(BUDGET / 2);
        }
        let ended = tokio::time::Instant::now();
        while !arriving(&names.root).is_empty() {
            assert!(ended.elapsed() < most, "{end}: the file is still there");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// A push that is not small is kept on the disk only while it has a place there, of
/// which there are so many for both transports. A small one needs none.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_push_that_finds_no_place_is_not_kept() {
    let names = names(300).await;
    let room = &rg_core::git_sessions::GitBodyRoom::global().pushes;
    let taken: Vec<_> = std::iter::from_fn(|| room.try_acquire(None).ok()).collect();
    assert!(!taken.is_empty());

    for (request, said) in [
        (large_push(), "as many git operations"),
        (push_of_one_commit().0, "unpack ok"),
    ] {
        let mut client = names.open_push();
        let mut say = client.stdin.take().unwrap();
        say.write_all(&request[..request.len() - 10]).await.unwrap();
        say.flush().await.unwrap();
        for _ in 0..50 {
            assert_eq!(arriving(&names.root), Vec::<u64>::new());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        say.write_all(&request[request.len() - 10..]).await.unwrap();
        drop(say);
        let answer = client.wait_with_output().await.unwrap();
        let answer = String::from_utf8_lossy(&answer.stdout).into_owned();
        assert!(answer.contains(said), "{answer}");
    }
}

/// While a push arrives it has none of the places a clone or a fetch needs.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_push_that_arrives_slowly_is_no_git_session() {
    let sessions = rg_core::git_sessions::global();
    let free = || std::iter::from_fn(|| sessions.try_acquire(None).ok()).collect::<Vec<_>>();
    let all = free().len();
    let names = names(300).await;
    let request = large_push();
    let mut client = names.open_push();
    let mut say = client.stdin.take().unwrap();
    say.write_all(&request[..request.len() - 10]).await.unwrap();
    say.flush().await.unwrap();
    let until = tokio::time::Instant::now() + Duration::from_secs(5);
    while arriving(&names.root).is_empty() {
        assert!(tokio::time::Instant::now() < until, "nothing arrives");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(free().len(), all);
}

/// A push of a commit with a file that is more than is kept in memory.
#[cfg(target_os = "linux")]
fn large_push() -> Vec<u8> {
    let mut noise = vec![0; 300 * 1024];
    let mut state = 1_u64;
    for byte in &mut noise {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *byte = state as u8;
    }
    push_of_one_commit_with(&noise).0
}

/// card_e12b7adf3c85: a fetch goes on in the repository it was let in to. Its client has
/// the refs, and takes its time to say what it wants.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fetch_is_of_the_repository_it_was_let_in_to() {
    for wants_its_own in [true, false] {
        let names = names(300).await;
        let commit_of = |name: &str| {
            let bare = names.bare(name);
            let as_somebody = [
                "-c",
                "user.name=somebody",
                "-c",
                "user.email=somebody@example.com",
            ];
            let commit = [&as_somebody[..], &["commit-tree", "one^{tree}", "-m", name]].concat();
            let made = git(&bare, &commit, None);
            assert!(made.success, "{}", made.output);
            let commit = made.output.trim().to_string();
            let set = git(&bare, &["update-ref", "refs/heads/own", &commit], None);
            assert!(set.success, "{}", set.output);
            commit
        };
        let (own, foreign) = (commit_of("policy"), commit_of("other"));

        let mut client = names.open("git-upload-pack");
        let mut say = client.stdin.take().unwrap();
        let mut heard = client.stdout.take().unwrap();
        let mut refs = Vec::new();
        // The last of them and the end.
        while !refs.ends_with(b"refs/heads/two0000") {
            let read = tokio::io::AsyncReadExt::read_buf(&mut heard, &mut refs);
            let read = tokio::time::timeout(Duration::from_secs(60), read).await;
            assert_ne!(read.expect("the refs come").unwrap(), 0);
        }
        let refs = String::from_utf8_lossy(&refs);
        assert!(refs.contains(&own) && !refs.contains(&foreign), "{refs}");

        assert!(names.swap().await, "a fetch keeps the name");
        let wanted = if wants_its_own { &own } else { &foreign };
        let request = format!("0032want {wanted}\n00000009done\n");
        say.write_all(request.as_bytes()).await.unwrap();
        drop(say);
        let mut answer = Vec::new();
        let read = tokio::io::AsyncReadExt::read_to_end(&mut heard, &mut answer);
        let read = tokio::time::timeout(Duration::from_secs(60), read).await;
        read.expect("the fetch is answered").unwrap();
        let sent = answer.windows(4).any(|it| it == b"PACK");
        let answer = String::from_utf8_lossy(&answer);
        if HOLDS_DIRECTORIES {
            assert_eq!(sent, wants_its_own, "{answer}");
        } else {
            assert!(!sent && answer.contains("being renamed"), "{answer}");
        }
    }
}

/// A repository is renamed during a session of protocol v2 that lists its refs twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_lists_refs_while_a_repository_is_renamed() {
    let names = names(300).await;
    for name in ["policy", "other"] {
        let made = git(
            &names.bare(name),
            &["branch", &format!("of-{name}"), "one"],
            None,
        );
        assert!(made.success, "{}", made.output);
    }
    let mut client = names.open_speaking("version=2", "git-upload-pack");
    let mut say = client.stdin.take().unwrap();
    let mut heard = client.stdout.take().unwrap();
    let offered = answer_of(&mut heard).await;
    assert!(offered.contains("ls-refs"), "{offered}");

    let ask = b"0014command=ls-refs\n00010000";
    say.write_all(ask).await.unwrap();
    let refs = answer_of(&mut heard).await;
    assert!(
        refs.contains("refs/heads/of-policy") && !refs.contains("of-other"),
        "{refs}"
    );

    assert!(names.swap().await, "a session keeps the name");
    say.write_all(ask).await.unwrap();
    let refs = answer_of(&mut heard).await;
    let expected = if HOLDS_DIRECTORIES {
        refs.contains("refs/heads/of-policy")
    } else {
        refs.contains("being renamed") && refs.contains("try again")
    };
    assert!(expected && !refs.contains("of-other"), "{refs}");
}

/// Whether a directory can be held open here, and read wherever it is by then.
const HOLDS_DIRECTORIES: bool = cfg!(target_os = "linux");

/// What comes up to the end of an answer, or of the session.
async fn answer_of(heard: &mut tokio::process::ChildStdout) -> String {
    let mut answer = Vec::new();
    while !answer.ends_with(b"0000") {
        let read = tokio::io::AsyncReadExt::read_buf(heard, &mut answer);
        let read = tokio::time::timeout(Duration::from_secs(60), read).await;
        if read.expect("an answer comes").unwrap() == 0 {
            break;
        }
    }
    String::from_utf8_lossy(&answer).into_owned()
}

/// Between the directory and the row of a rename there is nothing to read, and the
/// client is told to come again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fetch_during_a_rename_is_asked_to_try_again() {
    let names = names(300).await;
    let subject = Subject::Repository(names.fixture.repo_id);
    let rename = take(&names.root, subject).await.unwrap();
    std::fs::rename(names.bare("policy"), names.bare("moved")).unwrap();
    let refused = names.open("git-upload-pack").wait_with_output();
    let refused = tokio::time::timeout(Duration::from_secs(60), refused).await;
    let refused = refused.expect("the fetch is answered").unwrap();
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success(), "{said}");
    assert!(
        said.contains("being renamed") && said.contains("try again"),
        "{said}"
    );
    drop(rename);
}

/// Who may not read a private repository hears nothing of its rename.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rename_is_not_told_to_a_stranger() {
    let names = names(300).await;
    let stranger = person(&names.fixture.db, &names.root, "stranger").await;
    let ask = |repo: &str| {
        let url = format!("ssh://git@{}/owner/{repo}.git", names.fixture.server.addr());
        let (work, command) = (names.fixture.work.clone(), stranger.ssh_command.clone());
        let repo = repo.to_string();
        tokio::task::spawn_blocking(move || {
            let begun = std::time::Instant::now();
            let asked = git(&work, &["ls-remote", &url], Some(&command));
            assert!(!asked.success, "{}", asked.output);
            (asked.output.replace(&repo, "REPO"), begun.elapsed())
        })
    };
    // The first one also learns the key of the server.
    ask("none").await.unwrap();
    let (absent, _) = ask("none").await.unwrap();
    let subject = Subject::Repository(names.fixture.repo_id);
    let _rename = take(&names.root, subject).await.unwrap();
    std::fs::rename(names.bare("policy"), names.bare("moved")).unwrap();
    let mut soonest = Duration::MAX;
    for _ in 0..3 {
        let (told, took) = ask("policy").await.unwrap();
        assert_eq!(told, absent);
        soonest = soonest.min(took);
    }
    assert!(soonest < Duration::from_secs(2), "{soonest:?}");
}
