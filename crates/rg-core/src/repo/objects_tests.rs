//! Who holds the lock on the objects of a repository, for how long, and what a
//! deletion beside them would do.

use std::path::PathBuf;

use rg_git::io_timeout::IdleTimeout;
use rg_git::protocol::receive_pack::{
    apply_server_ref_updates, AppliedRefUpdates, ArrivedPush, BeforePublish, HeldWhilePublishing,
    PushPolicy, ReceivePackOutcome, RefUpdate,
};
use sea_orm::DatabaseConnection;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::*;
use crate::blocking::change_repository;
use crate::test_support::{assert_task_stays_blocked, CapturedLogs};

const NULL: &str = "0000000000000000000000000000000000000000";

struct Fixture {
    db: DatabaseConnection,
    _directory: tempfile::TempDir,
    root: PathBuf,
    owner: rg_db::entities::user::Model,
    repository: rg_db::entities::repository::Model,
    bare: PathBuf,
}

async fn fixture(owner: &str) -> Fixture {
    let mut options = sea_orm::ConnectOptions::new("sqlite::memory:");
    options.max_connections(1);
    let db = sea_orm::Database::connect(options).await.unwrap();
    rg_db::run_migrations(&db).await.unwrap();
    let email = format!("{owner}@example.invalid");
    let owner = rg_db::ops::user_ops::create_user(&db, owner, &email, "unused", "Owner")
        .await
        .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("repos");
    let repository =
        crate::repo::service::create_repo(&db, owner.id, "proj", None, false, &root, None)
            .await
            .unwrap();
    let bare = root.join(format!("{}/proj.git", owner.username));
    let fixture = Fixture {
        db,
        _directory: directory,
        root,
        owner,
        repository,
        bare,
    };
    let main = fixture.commit("on main");
    fixture.git(&["update-ref", "refs/heads/main", &main]);
    fixture
}

fn git_in(repo: &Path, args: &[&str], env: &[(&str, &str)]) -> String {
    let who = [
        ("GIT_AUTHOR_NAME", "test"),
        ("GIT_AUTHOR_EMAIL", "test@example.invalid"),
        ("GIT_COMMITTER_NAME", "test"),
        ("GIT_COMMITTER_EMAIL", "test@example.invalid"),
    ];
    let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let env = [&who[..], env].concat();
    let output = git.run_with_env(args, Some(repo), &env).unwrap();
    assert!(output.success(), "git {args:?}: {}", output.stderr_str());
    output.stdout_str().trim().to_string()
}

impl Fixture {
    fn git(&self, args: &[&str]) -> String {
        git_in(&self.bare, args, &[])
    }

    /// A commit on no ref whose tree has `what` in the file `file`.
    fn commit(&self, what: &str) -> String {
        let scratch = tempfile::tempdir().unwrap();
        let source = scratch.path().join("source");
        std::fs::write(&source, what).unwrap();
        let blob = self.git(&["hash-object", "-w", source.to_str().unwrap()]);
        let index = scratch.path().join("index");
        let index = [("GIT_INDEX_FILE", index.to_str().unwrap())];
        let entry = format!("100644,{blob},file");
        let add = ["update-index", "--add", "--cacheinfo", &entry];
        git_in(&self.bare, &add, &index);
        let tree = git_in(&self.bare, &["write-tree"], &index);
        self.git(&["commit-tree", &tree, "-m", what])
    }

    fn objects(&self) -> Subject {
        Subject::Objects(self.repository.id)
    }

    async fn policy(&self) -> PushPolicy {
        crate::branch_protection::push_rules::load_receive_pack_policy(
            &self.db,
            self.repository.id,
            Some(self.owner.id),
            None,
            false,
            None,
            None,
        )
        .await
        .unwrap()
    }
}

/// Whether somebody could delete objects now.
async fn is_free(root: &Path, objects: Subject) -> bool {
    operation_lock::attempt(root, objects)
        .await
        .unwrap()
        .is_some()
}

async fn becomes_free(root: &Path, objects: Subject) {
    tokio::time::timeout(Duration::from_secs(60), async {
        while !is_free(root, objects).await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("somebody goes on holding the lock");
}

/// A push finds everything its commit needs in the repository, and somebody
/// comes to delete what no ref reaches before the ref is there.
#[tokio::test]
async fn a_deletion_in_the_middle_of_a_push_leaves_it_whole() {
    /// Between the look at the objects and the write of the ref.
    #[derive(Debug)]
    struct DeletionMeanwhile(PathBuf, Subject);
    impl BeforePublish for DeletionMeanwhile {
        fn before_publish<'a>(
            &'a self,
            repo: &'a Path,
            _: &'a mut [RefUpdate],
        ) -> std::pin::Pin<Box<dyn Future<Output = Result<HeldWhilePublishing>> + Send + 'a>>
        {
            Box::pin(async {
                if let Some(_alone) = operation_lock::attempt(&self.0, self.1).await? {
                    git_in(repo, &["prune", "--expire=now"], &[]);
                }
                Ok(None)
            })
        }
    }

    let f = fixture("deletion-mid-push").await;
    let old = f.commit("no ref has it");
    let mut policy = f.policy().await;
    policy.before_publish = Some(std::sync::Arc::new(DeletionMeanwhile(
        f.root.clone(),
        f.objects(),
    )));
    let command = (NULL.into(), old, "refs/heads/again".into());
    let pushed = apply_server_ref_updates(&f.bare, vec![command], &policy)
        .await
        .unwrap();

    assert_eq!(pushed[0].status, "ok", "{pushed:?}");
    f.git(&["rev-list", "--all", "--objects"]);
    assert!(is_free(&f.root, f.objects()).await);
}

/// A push over SSH, as its transport does it.
async fn push_over_ssh<S>(
    bare: &std::path::Path,
    stream: &mut S,
    policy: PushPolicy,
) -> anyhow::Result<ReceivePackOutcome>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let staging = tempfile::tempdir()?;
    let repo = rg_git::protocol::KeptInPlace(bare);
    let arrived =
        ArrivedPush::receive(&repo, stream, staging.path(), &policy, 0, || Ok(())).await?;
    let applied = AppliedRefUpdates::default();
    let published = arrived.publish(bare, &policy, &applied).await?;
    Ok(published.report(stream).await)
}

/// Over SSH the pack comes as slowly as its sender likes. The lock is asked for once
/// all of it is there, so a push that never ends keeps nobody from deleting objects,
/// whichever way it ends after all.
#[tokio::test]
async fn a_push_that_never_ends_does_not_keep_the_lock() {
    let f = fixture("push-never-ends").await;
    let main = f.git(&["rev-parse", "refs/heads/main"]);
    let command = format!("{NULL} {main} refs/heads/again\0report-status\n");
    let mut request = format!("{:04x}{command}0000", command.len() + 4).into_bytes();
    // The head of a pack of one object, and nothing of the object.
    request.extend_from_slice(b"PACK\0\0\0\x02\0\0\0\x01");

    for end in [
        "the client goes",
        "the client falls silent",
        "the time is up",
    ] {
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let idle = (end == "the client falls silent").then(|| Duration::from_secs(3));
        let budget = match end {
            "the time is up" => Duration::from_secs(3),
            _ => Duration::from_secs(60),
        };
        let (bare, policy) = (f.bare.clone(), f.policy().await);
        let push = tokio::spawn(async move {
            let mut server = IdleTimeout::new(server, idle);
            tokio::time::timeout(budget, push_over_ssh(&bare, &mut server, policy))
                .await
                .map(|pushed| pushed.is_ok())
        });
        client.write_all(&request).await.unwrap();
        for _ in 0..50 {
            assert!(is_free(&f.root, f.objects()).await, "{end}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        if end == "the client goes" {
            drop(client);
        } else {
            // Take the advertisement, or the silence would be the server's own.
            tokio::spawn(async move {
                let mut heard = Vec::new();
                client.read_to_end(&mut heard).await.ok();
            });
        }
        let ended = tokio::time::timeout(Duration::from_secs(30), push).await;
        let ended = ended.expect(end).expect(end);
        assert_eq!(ended.is_err(), end == "the time is up", "{end}");
        assert_ne!(ended, Ok(true), "{end}");
        assert!(is_free(&f.root, f.objects()).await, "{end}");
    }
    assert_eq!(
        f.git(&["for-each-ref", "--format=%(refname)"]),
        "refs/heads/main"
    );
}

/// Whoever is to write a ref waits while objects are deleted, and nothing of
/// what they do is there before.
#[tokio::test]
async fn every_writer_waits_for_a_deletion() {
    use crate::pull_request::service::{create_pr, merge_pr, MergeStrategy};
    use crate::repo::{refs::create_branch, service};

    let f = fixture("writers-wait").await;
    let tree = f.commit("feature") + "^{tree}";
    let feature = f.git(&[
        "commit-tree",
        &tree,
        "-p",
        "refs/heads/main",
        "-m",
        "feature",
    ]);
    f.git(&["update-ref", "refs/heads/feature", &feature]);
    let file = f.git(&["rev-parse", "refs/heads/feature:file"]);
    let id = f.repository.id;

    for who in [
        "the editor",
        "a new branch",
        "a new pull request",
        "its merge",
        "the deletion of a file",
    ] {
        let (db, root, bare) = (f.db.clone(), f.root.clone(), f.bare.clone());
        let (owner, file) = (f.owner.clone(), file.clone());
        let write = async move {
            let (name, email) = ("Owner", "owner@example.invalid");
            let namespace = owner.username.as_str();
            match who {
                "the editor" => service::create_or_update_file(
                    &db, id, owner.id, namespace, "proj", "new", "edited", "edit", "main", None,
                    None, name, email, &root,
                )
                .await
                .map(drop),
                "a new branch" => create_branch(&db, &bare, id, Some(owner.id), "again", "main")
                    .await
                    .map(drop),
                "a new pull request" => create_pr(
                    &db,
                    &root,
                    id,
                    owner.id,
                    "title".into(),
                    None,
                    "feature".into(),
                    "main".into(),
                    None,
                    false,
                    None,
                    None,
                    None,
                )
                .await
                .map(drop),
                "its merge" => merge_pr(
                    &db,
                    &root,
                    id,
                    1,
                    owner.id,
                    MergeStrategy::Merge,
                    None,
                    None,
                    &Default::default(),
                )
                .await
                .map(drop),
                _ => service::delete_file(
                    &db, id, owner.id, namespace, "proj", "file", "delete", "main", &file, name,
                    email, &root,
                )
                .await
                .map(drop),
            }
        };

        let before = f.git(&["for-each-ref"]);
        let deletion = operation_lock::take(&f.root, f.objects()).await.unwrap();
        let mut writer = tokio::spawn(write);
        assert_task_stays_blocked(&mut writer, who).await;
        assert_eq!(f.git(&["for-each-ref"]), before, "{who}");
        drop(deletion);
        let done = tokio::time::timeout(Duration::from_secs(60), writer).await;
        let written = done.expect(who).expect(who);
        written.unwrap_or_else(|error| panic!("{who}: {error:#}"));
        assert_ne!(f.git(&["for-each-ref"]), before, "{who}");
    }
}

/// A comparison with a fork, and a fork itself, write no ref that stays, but
/// one brings objects into the repository and the other takes all of them.
#[tokio::test]
async fn a_fork_and_a_comparison_with_one_wait_for_a_deletion() {
    let f = fixture("fork-waits").await;
    let name = "fork-waits-forker";
    let forker = rg_db::ops::user_ops::create_user(&f.db, name, "f@example.invalid", "unused", "")
        .await
        .unwrap();

    let deletion = operation_lock::take(&f.root, f.objects()).await.unwrap();
    let mut forking = tokio::spawn({
        let (db, root, source) = (f.db.clone(), f.root.clone(), f.repository.clone());
        async move {
            crate::repo::service::fork_repo(
                &db,
                forker.id,
                None,
                None,
                "fork-waits",
                &source,
                &crate::blob_storage::LocalBlobStorage::new(&root),
                &root,
                &Default::default(),
            )
            .await
            .map(|forked| forked.repo)
        }
    });
    assert_task_stays_blocked(&mut forking, "a fork").await;
    drop(deletion);
    let fork = forking.await.unwrap().unwrap();
    let fork_id = fork.id;
    let fork_path = f.root.join(name).join("proj.git");
    let tree = "refs/heads/main^{tree}";
    let ahead = git_in(
        &fork_path,
        &["commit-tree", tree, "-p", "refs/heads/main", "-m", "x"],
        &[],
    );
    git_in(&fork_path, &["update-ref", "refs/heads/main", &ahead], &[]);

    let deletion = operation_lock::take(&f.root, f.objects()).await.unwrap();
    let mut comparing = tokio::spawn({
        let (db, root, base) = (f.db.clone(), f.root.clone(), f.repository.clone());
        async move {
            let compare = crate::pull_request::service::compare_branches;
            compare(&db, &root, &base, "main", Some(&fork), "main")
                .await
                .map(drop)
        }
    });
    assert_task_stays_blocked(&mut comparing, "a comparison").await;
    drop(deletion);
    comparing.await.unwrap().unwrap();

    // The diff of a pull request that is over needs nothing of the fork.
    use crate::pull_request::service::{compute_diff, create_pr};
    let (id, author) = (f.repository.id, f.owner.id);
    git_in(&fork_path, &["update-ref", "refs/heads/ahead", &ahead], &[]);
    let pr = create_pr(
        &f.db,
        &f.root,
        id,
        author,
        "title".into(),
        None,
        "ahead".into(),
        "main".into(),
        Some(fork_id),
        false,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let mut closed: rg_db::entities::pull_request::ActiveModel = pr.clone().into();
    closed.state = sea_orm::Set("closed".into());
    sea_orm::ActiveModelTrait::update(closed, &f.db)
        .await
        .unwrap();
    let deletion = operation_lock::take(&f.root, f.objects()).await.unwrap();
    let diff = compute_diff(&f.db, &f.root, id, pr.number);
    let diff = tokio::time::timeout(Duration::from_secs(20), diff).await;
    diff.expect("a settled diff waits for a deletion").unwrap();
    drop(deletion);
    assert!(is_free(&f.root, f.objects()).await);
}

/// A fork that waits has announced nothing yet: refused, it would leave the entry
/// of a repository that was never begun.
#[tokio::test]
async fn a_fork_that_waits_for_a_deletion_has_announced_nothing() {
    let f = fixture("fork-announces").await;
    let name = "fork-announces-forker";
    let forker = rg_db::ops::user_ops::create_user(&f.db, name, "f@example.invalid", "unused", "")
        .await
        .unwrap();
    let _deletion = operation_lock::take(&f.root, f.objects()).await.unwrap();
    let mut forking = tokio::spawn({
        let (db, root, source) = (f.db.clone(), f.root.clone(), f.repository.clone());
        async move {
            let blobs = crate::blob_storage::LocalBlobStorage::new(&root);
            crate::repo::service::fork_repo(
                &db,
                forker.id,
                None,
                None,
                "fork-announces",
                &source,
                &blobs,
                &root,
                &Default::default(),
            )
            .await
            .map(drop)
        }
    });
    assert_task_stays_blocked(&mut forking, "a fork").await;
    let journal = crate::deletion_recovery::journal_at(&f.root);
    let announced = crate::deletion_recovery::journalled_deletion_ids(&journal)
        .await
        .unwrap();
    assert!(announced.is_empty(), "{announced:?}");
    forking.abort();
}

/// Nobody is made to wait for ever, and nothing has been written by then.
#[tokio::test(start_paused = true)]
async fn who_waits_too_long_is_told_to_try_again() {
    let root = tempfile::tempdir().unwrap();
    let bare = root.path().join("owner/proj.git");
    let _deletion = operation_lock::take(root.path(), Subject::Objects(7))
        .await
        .unwrap();
    let error = ObjectsOf(7).keep_objects(&bare).await.err().unwrap();
    let refused = rg_git::protocol::client_refusal(&error).unwrap().reason();
    assert!(refused.contains("try again in a minute"), "{refused}");

    let error = while_kept(root.path(), 7, async { Ok(()) })
        .await
        .unwrap_err();
    assert!(operation_lock::is_busy(&error));
    assert!(error.downcast_ref::<crate::error::TryAgain>().is_some());
}

/// A deletion that takes too long is nothing the ref is in conflict with: the API
/// says to come back, and `git push` has it in words.
#[tokio::test]
async fn a_ref_nobody_could_wait_for_is_a_matter_of_time_and_no_conflict() {
    use crate::repo::refs::{create_branch, create_tag};

    let f = fixture("ref-too-late").await;
    let old = f.commit("no ref has it");
    let before = f.git(&["for-each-ref"]);
    let _deletion = operation_lock::take(&f.root, f.objects()).await.unwrap();
    for who in ["a branch", "a tag", "the tag of a release"] {
        let (db, bare) = (f.db.clone(), f.bare.clone());
        let (id, owner) = (f.repository.id, f.owner.id);
        let mut writer = tokio::spawn(async move {
            match who {
                "a branch" => create_branch(&db, &bare, id, Some(owner), "late", "main")
                    .await
                    .map(drop),
                "a tag" => create_tag(&db, &bare, id, Some(owner), "late", "main")
                    .await
                    .map(drop),
                _ => crate::release::service::ensure_release_tag(
                    &db, &bare, id, owner, "late", "main",
                )
                .await
                .map(drop),
            }
        });
        assert_task_stays_blocked(&mut writer, who).await;
        // Only now: a clock that jumps would run out on the database as well.
        tokio::time::pause();
        tokio::time::advance(PATIENCE + Duration::from_secs(1)).await;
        tokio::time::resume();
        let done = tokio::time::timeout(Duration::from_secs(60), writer).await;
        let error = done.expect(who).expect(who).expect_err(who);
        assert!(
            error.downcast_ref::<crate::error::TryAgain>().is_some(),
            "{who}: {error:#}"
        );
    }

    let mut push = tokio::spawn(push_what_is_there(f.bare.clone(), f.policy().await, old));
    assert_task_stays_blocked(&mut push, "a push").await;
    tokio::time::pause();
    tokio::time::advance(PATIENCE + Duration::from_secs(1)).await;
    tokio::time::resume();
    let heard = push.await.unwrap();
    assert!(
        heard.contains("ng refs/heads/again objects of this repository are being cleaned up"),
        "{heard}"
    );
    assert_eq!(f.git(&["for-each-ref"]), before);
}

/// card_033274aa098f: what a new ref is to start from can go while its author
/// waits for a deletion, and what only that needed goes with it.
#[tokio::test]
async fn a_new_ref_does_not_start_from_what_went_while_it_waited() {
    use crate::repo::refs::{create_branch, create_tag};

    let f = fixture("start-went").await;
    let start = f.commit("only the candidate has it");
    for who in ["a branch", "a tag", "the tag of a release"] {
        f.git(&["update-ref", "refs/heads/candidate", &start]);
        let (db, bare) = (f.db.clone(), f.bare.clone());
        let (id, owner) = (f.repository.id, f.owner.id);
        let deletion = operation_lock::take(&f.root, f.objects()).await.unwrap();
        let mut writer = tokio::spawn(async move {
            match who {
                "a branch" => create_branch(&db, &bare, id, Some(owner), "late", "candidate")
                    .await
                    .map(drop),
                "a tag" => create_tag(&db, &bare, id, Some(owner), "late", "candidate")
                    .await
                    .map(drop),
                _ => crate::release::service::ensure_release_tag(
                    &db,
                    &bare,
                    id,
                    owner,
                    "late",
                    "candidate",
                )
                .await
                .map(drop),
            }
        });
        assert_task_stays_blocked(&mut writer, who).await;
        f.git(&["update-ref", "-d", "refs/heads/candidate"]);
        drop(deletion);
        let done = tokio::time::timeout(Duration::from_secs(60), writer).await;
        let error = done.expect(who).expect(who).expect_err(who);
        assert!(
            error.is::<crate::error::InvalidRequest>(),
            "{who}: {error:#}"
        );
        assert!(!f.git(&["for-each-ref"]).contains("late"), "{who}");
    }
}

/// `git push` of a commit the repository has already, as `refs/heads/again`: git
/// sends a pack of nothing with it. What comes back is what the pusher hears.
async fn push_what_is_there(bare: PathBuf, policy: PushPolicy, sha: String) -> String {
    let command = format!("{NULL} {sha} refs/heads/again\0report-status\n");
    let mut request = format!("{:04x}{command}0000", command.len() + 4).into_bytes();
    request.extend_from_slice(b"PACK\0\0\0\x02\0\0\0\0");
    request.extend_from_slice(&[
        0x02, 0x9d, 0x08, 0x82, 0x3b, 0xd8, 0xa8, 0xea, 0xb5, 0x10, 0xad, 0x6a, 0xc7, 0x5c, 0x82,
        0x3c, 0xfd, 0x3e, 0xd3, 0x1e,
    ]);
    let (client, mut server) = tokio::io::duplex(64 * 1024);
    let (mut hear, mut say) = tokio::io::split(client);
    let push = async move { push_over_ssh(&bare, &mut server, policy).await.map(drop) };
    let client = async move {
        say.write_all(&request).await.unwrap();
        say.shutdown().await.unwrap();
        let mut heard = Vec::new();
        hear.read_to_end(&mut heard).await.unwrap();
        String::from_utf8_lossy(&heard).into_owned()
    };
    let (pushed, heard) = tokio::join!(push, client);
    pushed.unwrap_or_else(|error| panic!("{error:#}"));
    heard
}

/// A file system without locks stops nobody from writing: there is one server on
/// it, and what that one knows of itself counts.
#[cfg(unix)]
#[tokio::test]
async fn without_file_locks_writers_go_on_and_nobody_deletes() {
    use crate::operation_lock::faults;

    let root = tempfile::tempdir().unwrap();
    let objects = Subject::Objects(3);
    faults::refuse(root.path(), libc::EOPNOTSUPP);
    let (log, _guard) = CapturedLogs::capture();
    let writer = keep(root.path(), 3).await.unwrap();
    let another = keep(root.path(), 3).await.unwrap();
    assert_eq!(log.rendered(), "");
    let deletion = operation_lock::attempt(root.path(), objects).await;
    assert!(deletion.unwrap().is_none());
    drop((writer, another));
    assert!(operation_lock::attempt(root.path(), objects).await.is_err());
    faults::clear(root.path());
    assert!(is_free(root.path(), objects).await);
}

/// Set in the process of the test below that deletes.
#[cfg(unix)]
const CLEANER_ROOT: &str = "PLOMBIR_TEST_OBJECTS_CLEANER_ROOT";

/// card_033274aa098f: an NFS lock manager that has no answer for one server had
/// one for another. A writer that went on without the lock wrote beside the
/// deletion.
#[cfg(unix)]
#[tokio::test]
async fn a_writer_whose_lock_fails_does_not_write_beside_a_deletion() {
    use crate::operation_lock::faults;

    const OBJECTS: Subject = Subject::Objects(5);
    if let Some(root) = std::env::var_os(CLEANER_ROOT) {
        let root = PathBuf::from(root);
        let deletion = operation_lock::take_if_free(&root, OBJECTS).await.unwrap();
        let _deletion = deletion.expect("nobody else is there");
        std::fs::write(root.join("started"), "").unwrap();
        while root.exists() && !root.join("finish").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        return;
    }

    let root = tempfile::tempdir().unwrap();
    let mut cleaner = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "repo::objects::tests::a_writer_whose_lock_fails_does_not_write_beside_a_deletion",
        ])
        .env(CLEANER_ROOT, root.path())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    appears(root.path(), "started").await;
    let bare = root.path().join("owner/proj.git");
    let mut answers = Vec::new();
    for errno in [libc::ENOLCK, libc::EIO, libc::EACCES, libc::EMFILE] {
        faults::refuse(root.path(), errno);
        let written = while_kept(root.path(), 5, async { Ok(()) });
        let written = tokio::time::timeout(Duration::from_secs(20), written).await;
        let pushed = ObjectsOf(5).keep_objects(&bare);
        let pushed = tokio::time::timeout(Duration::from_secs(20), pushed).await;
        answers.push((errno, written, pushed));
    }
    faults::clear(root.path());
    std::fs::write(root.path().join("finish"), "").unwrap();
    assert!(cleaner.wait().unwrap().success());

    for (errno, written, pushed) in answers {
        let written = written.expect("nobody waits for a lock that fails");
        let error = written.expect_err("it wrote while another server deleted");
        assert!(error.is::<crate::error::TryAgain>(), "{errno}: {error:#}");
        // What works for the owner of the repository, as the merge queue does, comes
        // round again.
        assert!(operation_lock::is_busy(&error), "{errno}: {error:#}");
        let pushed = pushed.expect("nobody waits for a lock that fails");
        let error = pushed.err().expect("a push went on beside a deletion");
        let heard = rg_git::protocol::client_refusal(&error).unwrap().reason();
        assert!(heard.contains("try again"), "{errno}: {heard}");
    }
    assert!(while_kept(root.path(), 5, async { Ok(()) }).await.is_ok());
}

/// `git fetch` and the like leave a `git gc` behind that goes on by itself, in a
/// session of its own and with every file open that they had. It keeps the lock
/// no longer than they did.
#[cfg(unix)]
#[tokio::test]
async fn what_git_leaves_running_does_not_keep_the_lock() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().to_path_buf();
    let write = change_repository("writing", move || {
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        let script = "alias.leave=!setsid sh -c 'touch left; \
                      while [ -e left ] && [ ! -e finish ]; do sleep 0.05; done; \
                      touch finished' </dev/null >/dev/null 2>&1 & \
                      while [ ! -e left ]; do sleep 0.05; done; \
                      ls -l /proc/self/fd >inherited 2>/dev/null; true";
        git.run_or_bail(&["-c", script, "leave"], Some(&work))
    });
    while_kept(root.path(), 5, write).await.unwrap();

    let free = is_free(root.path(), Subject::Objects(5)).await;
    #[cfg(target_os = "linux")]
    let inherited = std::fs::read_to_string(root.path().join("inherited")).unwrap();
    std::fs::write(root.path().join("finish"), "").unwrap();
    // It was there all the time, or it could not say so now.
    appears(root.path(), "finished").await;
    assert!(free);
    #[cfg(target_os = "linux")]
    assert!(inherited.contains("objects-5.lock"), "{inherited}");
}

/// Wait until somebody has made the file `name` in `root`.
#[cfg(unix)]
async fn appears(root: &Path, name: &str) {
    let file = root.join(name);
    tokio::time::timeout(Duration::from_secs(60), async {
        while !file.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{name} never appeared"));
}

/// Set in the process that the test below kills.
const VICTIM_ROOT: &str = "PLOMBIR_TEST_OBJECTS_VICTIM_ROOT";

/// The git of a killed server goes on writing. Until it is done, nobody may
/// delete anything.
#[cfg(unix)]
#[tokio::test]
async fn the_git_of_a_killed_server_still_keeps_the_objects() {
    const REPOSITORY: i64 = 5;
    if let Some(root) = std::env::var_os(VICTIM_ROOT) {
        let root = PathBuf::from(root);
        let work = root.clone();
        let write = change_repository("writing", move || {
            let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
            let script = "alias.wait=!touch started; while [ ! -e finish ]; do sleep 0.05; done; \
                          touch finished";
            git.run(&["-c", script, "wait"], Some(&work))?;
            Ok(())
        });
        while_kept(&root, REPOSITORY, write).await.unwrap();
        return;
    }

    let root = tempfile::tempdir().unwrap();
    let at = |name: &str| root.path().join(name);
    let mut victim = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "repo::objects::tests::the_git_of_a_killed_server_still_keeps_the_objects",
        ])
        .env(VICTIM_ROOT, root.path())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    appears(root.path(), "started").await;
    let while_it_lives = is_free(root.path(), Subject::Objects(REPOSITORY)).await;
    victim.kill().unwrap();
    victim.wait().unwrap();
    let after_its_death = is_free(root.path(), Subject::Objects(REPOSITORY)).await;
    std::fs::write(at("finish"), "").unwrap();
    appears(root.path(), "finished").await;

    assert!(!while_it_lives);
    assert!(!after_its_death, "its git is still at work");
    becomes_free(root.path(), Subject::Objects(REPOSITORY)).await;
}

/// Set in the process that the test below kills, next to [`VICTIM_ROOT`].
const VICTIM_CASE: &str = "PLOMBIR_TEST_OBJECTS_VICTIM_CASE";

/// A merge has its own lock when it asks for the one on the objects, and an
/// import that of its repository. Its git keeps them all: another server would
/// take up the merge, or the repository, while the git of the first one is still
/// about to move the branch.
#[cfg(unix)]
#[tokio::test]
async fn the_git_of_a_killed_server_keeps_every_lock_it_worked_under() {
    const OBJECTS: Subject = Subject::Objects(5);
    const CASES: [(&str, Subject, bool); 3] = [
        ("a merge", Subject::Merge(9), true),
        ("an import", Subject::Repository(5), true),
        // The lock on the objects can go without a file, the others have theirs.
        ("no lock on the objects", Subject::Merge(9), false),
    ];
    if let Some(root) = std::env::var_os(VICTIM_ROOT) {
        let root = PathBuf::from(root);
        let case = std::env::var(VICTIM_CASE).unwrap();
        let (_, outer, has_file) = CASES.into_iter().find(|(name, ..)| *name == case).unwrap();
        let work = root.clone();
        let write = change_repository("writing", move || {
            let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
            let script = "alias.wait=!touch started; while [ ! -e finish ]; do sleep 0.05; done; \
                          touch finished";
            git.run(&["-c", script, "wait"], Some(&work))?;
            Ok(())
        });
        let lock = operation_lock::take(&root, outer).await.unwrap();
        let inside = async {
            if !has_file {
                operation_lock::faults::refuse(&root, libc::EOPNOTSUPP);
            }
            while_kept(&root, 5, write).await
        };
        lock.scope(inside).await.unwrap();
        return;
    }

    for (name, outer, has_file) in CASES {
        let root = tempfile::tempdir().unwrap();
        let mut victim = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "repo::objects::tests::the_git_of_a_killed_server_keeps_every_lock_it_worked_under",
            ])
            .env(VICTIM_ROOT, root.path())
            .env(VICTIM_CASE, name)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        appears(root.path(), "started").await;
        victim.kill().unwrap();
        victim.wait().unwrap();
        let outer_is_free = is_free(root.path(), outer).await;
        let objects_are_free = is_free(root.path(), OBJECTS).await;
        std::fs::write(root.path().join("finish"), "").unwrap();
        appears(root.path(), "finished").await;

        assert!(!outer_is_free, "{name}: its git is still at work");
        assert_eq!(objects_are_free, !has_file, "{name}");
        becomes_free(root.path(), outer).await;
        becomes_free(root.path(), OBJECTS).await;
    }
}

/// The same for a git that streams, for a blocking step of a push, and for work
/// that went on in a task of its own. An inner lock that is given back takes
/// none of the others along.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_git_has_every_lock_of_its_operation() {
    use rg_process::work_lock::{run_blocking, WorkLock};

    let root = tempfile::tempdir().unwrap();
    let list = ["-c", "alias.list=!ls -l /proc/self/fd", "list"];
    let streams = async || {
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        let git = git.spawn_async(&list, Some(root.path())).await.unwrap();
        let output = git.wait_with_output().await.unwrap();
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let blocks = async || {
        let work = root.path().to_path_buf();
        let list = move || {
            let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
            git.run(&list, Some(&work))
                .unwrap()
                .stdout_str()
                .to_string()
        };
        run_blocking(list).await.unwrap()
    };
    let names = |listed: &str| ["merge-9.lock", "objects-5.lock"].map(|name| listed.contains(name));

    let merge = operation_lock::take(root.path(), Subject::Merge(9))
        .await
        .unwrap();
    let inside = async {
        let objects = keep(root.path(), 5).await.unwrap();
        let streamed = objects.scope(streams()).await;
        assert_eq!(names(&streamed), [true, true], "{streamed}");
        let push = WorkLock::new(objects.file(), objects.clone());
        let blocked = push.scope_with_processes(blocks()).await;
        assert_eq!(names(&blocked), [true, true], "{blocked}");
        let changed = change_repository("listing", {
            let work = root.path().to_path_buf();
            move || {
                let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
                Ok(git.run(&list, Some(&work))?.stdout_str().to_string())
            }
        });
        let detached = tokio::spawn({
            let objects = objects.clone();
            async move { objects.scope(changed).await.unwrap() }
        });
        let detached = detached.await.unwrap();
        assert_eq!(names(&detached), [true, true], "{detached}");
        drop(objects);
        let after = streams().await;
        assert_eq!(names(&after), [true, false], "{after}");
    };
    merge.scope(inside).await;
}

/// The git that a step does not wait for on a blocking thread has the file too.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_git_that_streams_has_the_lock_of_its_operation() {
    let root = tempfile::tempdir().unwrap();
    let list = async || {
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        let list = ["-c", "alias.list=!ls -l /proc/self/fd", "list"];
        let git = git.spawn_async(&list, Some(root.path())).await.unwrap();
        let output = git.wait_with_output().await.unwrap();
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let lock = keep(root.path(), 5).await.unwrap();
    let inside = lock.scope(list()).await;
    assert!(inside.contains("objects-5.lock"), "{inside}");
    let outside = list().await;
    assert!(!outside.contains("objects-5.lock"), "{outside}");
}

/// What the push of the test below is to be left in, in the process it runs in.
const LEFT_IN: &str = "PLOMBIR_TEST_PUSH_LEFT_IN";

/// The `PATH` with a git that says it has `started` a command with `step` among
/// its arguments, and which files it has open, and does it when it is told to
/// `finish`. It goes with `root`, should the test fail before that.
#[cfg(unix)]
fn path_with_a_slow_git(root: &Path, step: &str) -> String {
    use std::os::unix::fs::PermissionsExt as _;

    let path = std::env::var("PATH").unwrap();
    let git = std::env::split_paths(&path)
        .map(|directory| directory.join("git"))
        .find(|git| git.is_file())
        .unwrap();
    let bin = root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let slow = format!(
        "#!/bin/sh\ncase \" $* \" in *\" {step} \"*)\n  \
         ls -l /proc/$$/fd >'{root}/open' 2>/dev/null\n  touch '{root}/started'\n  \
         while [ -e '{root}/started' ] && [ ! -e '{root}/finish' ]; do sleep 0.05; done;;\n\
         esac\nexec '{git}' \"$@\"\n",
        root = root.display(),
        git = git.display(),
    );
    std::fs::write(bin.join("git"), slow).unwrap();
    std::fs::set_permissions(bin.join("git"), std::fs::Permissions::from_mode(0o755)).unwrap();
    format!("{}:{path}", bin.display())
}

/// A git with nothing to read has the lock as its standard input, which costs the
/// server no copy of its page tables. It keeps the lock like any other: a killed
/// server leaves it held for as long as its git is at work, and no longer. Under
/// two locks, or with a git of its own to write, it has them beside that.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_git_with_nothing_to_read_holds_the_lock_by_its_standard_input() {
    const OBJECTS: Subject = Subject::Objects(5);
    const MERGE: Subject = Subject::Merge(9);
    const CASES: [(&str, &[&str], bool, bool); 5] = [
        ("one lock", &["commit", "-m", "x"], false, true),
        ("a push", &["push", "--", "nowhere", "main"], false, false),
        ("two locks", &["commit", "-m", "x"], true, false),
        ("another git writes", &["fetch", "nowhere"], false, false),
        ("a collection", &["repack", "-ad"], false, false),
    ];
    if let Some(root) = std::env::var_os(VICTIM_ROOT) {
        let root = PathBuf::from(root);
        let case = std::env::var(VICTIM_CASE).unwrap();
        let (_, args, merges, _) = CASES.into_iter().find(|(name, ..)| *name == case).unwrap();
        let work = root.clone();
        let write = change_repository("writing", move || {
            let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
            git.run(args, Some(&work)).map(drop)
        });
        let inside = while_kept(&root, 5, write);
        if merges {
            let merge = operation_lock::take(&root, MERGE).await.unwrap();
            merge.scope(inside).await.unwrap();
        } else {
            inside.await.unwrap();
        }
        return;
    }

    let killed = CASES.map(|(name, args, merges, by_its_input)| async move {
        let root = tempfile::tempdir().unwrap();
        let mut victim = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "repo::objects::tests::a_git_with_nothing_to_read_holds_the_lock_by_its_standard_input",
            ])
            .env(VICTIM_ROOT, root.path())
            .env(VICTIM_CASE, name)
            .env("PATH", path_with_a_slow_git(root.path(), args[0]))
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        appears(root.path(), "started").await;
        victim.kill().unwrap();
        victim.wait().unwrap();
        let objects_are_free = is_free(root.path(), OBJECTS).await;
        let merge_is_free = is_free(root.path(), MERGE).await;
        let open = std::fs::read_to_string(root.path().join("open")).unwrap();
        std::fs::write(root.path().join("finish"), "").unwrap();

        assert!(!objects_are_free, "{name}: its git is still at work");
        assert_eq!(merge_is_free, !merges, "{name}");
        // Whoever runs the tests may have a lock file of its own open here.
        let is_ours = |line: &&str| line.contains("/.locks/");
        let locks: Vec<_> = open.lines().filter(is_ours).collect();
        let inputs = locks.iter().filter(|line| line.contains(" 0 -> "));
        assert_eq!(inputs.count(), usize::from(by_its_input), "{name}: {open}");
        assert_eq!(locks.len(), 1 + usize::from(merges), "{name}: {open}");
        becomes_free(root.path(), OBJECTS).await;
        becomes_free(root.path(), MERGE).await;
    });
    futures::future::join_all(killed).await;
}

/// A push between two directories leaves the writing to a `git receive-pack` that
/// reads from a pipe. It is not stopped by the death of the `git push` it answers,
/// so it has to hold the lock itself.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_objects_are_kept_for_a_receive_pack_that_outlives_its_push() {
    use std::os::unix::fs::OpenOptionsExt as _;
    const OBJECTS: Subject = Subject::Objects(5);

    if let Some(root) = std::env::var_os(VICTIM_ROOT) {
        let root = PathBuf::from(root);
        let work = root.join("work");
        let served = format!("file://{}", root.join("served.git").display());
        let write = change_repository("publishing", move || {
            let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
            let push = ["push", &served, "--", "HEAD:refs/heads/main"];
            git.run(&push, Some(&work)).map(drop)
        });
        while_kept(&root, 5, write).await.unwrap();
        return;
    }

    let root = tempfile::tempdir().unwrap();
    let served = root.path().join("served.git");
    let work = root.path().join("work");
    for directory in [&served, &work] {
        std::fs::create_dir(directory).unwrap();
    }
    git_in(&served, &["init", "--bare", "-q"], &[]);
    git_in(&work, &["init", "-q"], &[]);
    git_in(&work, &["commit", "-q", "--allow-empty", "-m", "one"], &[]);
    // It runs before the branch is written. The push leads the group of processes
    // that the hook is in.
    let hook = served.join("hooks/update");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    let waits = format!(
        "#!/bin/sh\ncut -d ' ' -f 5 /proc/$$/stat >'{root}/push'\ntouch '{root}/started'\n\
         while [ -e '{root}/started' ] && [ ! -e '{root}/finish' ]; do sleep 0.05; done\n",
        root = root.path().display(),
    );
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o755)
        .open(&hook)
        .and_then(|mut file| std::io::Write::write_all(&mut file, waits.as_bytes()))
        .unwrap();

    let mut victim = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "repo::objects::tests::the_objects_are_kept_for_a_receive_pack_that_outlives_its_push",
        ])
        .env(VICTIM_ROOT, root.path())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    appears(root.path(), "started").await;
    victim.kill().unwrap();
    victim.wait().unwrap();
    let push = std::fs::read_to_string(root.path().join("push")).unwrap();
    let push: i32 = push.trim().parse().unwrap();
    let command = std::fs::read(format!("/proc/{push}/cmdline")).unwrap();
    // SAFETY: a signal to one process, which is the push by its command line.
    let killed = unsafe { libc::kill(push, libc::SIGKILL) } == 0;
    // Dead is not enough: the last of its threads to go closes its files, and is
    // then gone, or a zombie if it is the first one.
    let is_alive = || {
        let threads = std::fs::read_dir(format!("/proc/{push}/task"));
        threads.into_iter().flatten().flatten().any(|thread| {
            let stat = std::fs::read_to_string(thread.path().join("stat"));
            stat.is_ok_and(|stat| !stat.contains(") Z "))
        })
    };
    tokio::time::timeout(Duration::from_secs(60), async {
        while is_alive() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the push goes on");
    let objects_are_free = is_free(root.path(), OBJECTS).await;
    std::fs::write(root.path().join("finish"), "").unwrap();

    let command = String::from_utf8_lossy(&command).replace('\0', " ");
    assert!(killed && command.contains(" push "), "{command}");
    assert!(!objects_are_free, "receive-pack is still at work");
    becomes_free(root.path(), OBJECTS).await;
    // It was: the branch is there, with nobody left who asked for it.
    git_in(&served, &["rev-parse", "--verify", "refs/heads/main"], &[]);
}

/// A push is over for the server when the server dies, or when its time is up.
/// The git it was waiting for goes on reading the objects, and they stay for as
/// long as it does.
#[cfg(unix)]
#[tokio::test]
async fn the_git_of_an_abandoned_push_still_keeps_the_objects() {
    const REPOSITORY: i64 = 5;

    if let Some(root) = std::env::var_os(VICTIM_ROOT) {
        let root = PathBuf::from(root);
        let lock = rg_git::protocol::receive_pack::ForeignLock {
            path: "locked".into(),
            owner: "somebody".into(),
        };
        let policy = PushPolicy {
            keep_objects: Some(std::sync::Arc::new(ObjectsOf(REPOSITORY))),
            foreign_locks: vec![lock],
            ..Default::default()
        };
        let sha = std::fs::read_to_string(root.join("sha")).unwrap();
        let bare = root.join("owner/proj.git");
        let push = tokio::spawn(push_what_is_there(bare, policy, sha));
        if std::env::var_os(LEFT_IN).is_none() {
            push.await.unwrap();
            return;
        }
        appears(&root, "started").await;
        push.abort();
        assert!(push.await.unwrap_err().is_cancelled());
        let free = is_free(&root, Subject::Objects(REPOSITORY)).await;
        std::fs::write(root.join("finish"), "").unwrap();
        assert!(!free, "its git is still at work");
        becomes_free(&root, Subject::Objects(REPOSITORY)).await;
        return;
    }

    for (step, dies) in [
        ("index-pack", true),
        ("rev-list", true),
        // The lock check is the `rev-list` that is asked about the branches.
        ("--branches", true),
        ("rev-list", false),
    ] {
        let root = tempfile::tempdir().unwrap();
        let bare = root.path().join("owner/proj.git");
        std::fs::create_dir_all(&bare).unwrap();
        git_in(&bare, &["init", "--bare", "-q"], &[]);
        let tree = git_in(
            &bare,
            &["hash-object", "-w", "-t", "tree", "/dev/null"],
            &[],
        );
        let sha = git_in(&bare, &["commit-tree", &tree, "-m", "no ref has it"], &[]);
        std::fs::write(root.path().join("sha"), sha).unwrap();

        let path = path_with_a_slow_git(root.path(), step);
        let mut victim = std::process::Command::new(std::env::current_exe().unwrap());
        victim
            .args([
                "--exact",
                "repo::objects::tests::the_git_of_an_abandoned_push_still_keeps_the_objects",
            ])
            .env(VICTIM_ROOT, root.path())
            .env("PATH", path);
        if !dies {
            victim.env(LEFT_IN, step);
            let done = tokio::task::spawn_blocking(move || victim.output());
            let done = done.await.unwrap().unwrap();
            assert!(
                done.status.success(),
                "{step}: {}",
                String::from_utf8_lossy(&done.stdout)
            );
            continue;
        }
        let mut victim = victim.stdout(std::process::Stdio::null()).spawn().unwrap();
        appears(root.path(), "started").await;
        let while_it_lives = is_free(root.path(), Subject::Objects(REPOSITORY)).await;
        victim.kill().unwrap();
        victim.wait().unwrap();
        let after_its_death = is_free(root.path(), Subject::Objects(REPOSITORY)).await;
        std::fs::write(root.path().join("finish"), "").unwrap();
        assert!(!while_it_lives, "{step}");
        assert!(!after_its_death, "{step}: its git is still at work");
        becomes_free(root.path(), Subject::Objects(REPOSITORY)).await;
    }
}

/// A fetch or a push that was killed leaves the pack it was receiving, and no
/// `git gc` of ours clears it away. Whole objects stay whatever their age, and so
/// does what somebody may still be writing.
#[tokio::test]
async fn what_a_killed_git_left_goes_after_a_day() {
    let f = fixture("killed-git").await;
    let unreachable = f.commit("no ref has it");
    let objects = f.bare.join("objects");
    let stranger = f.root.join(&f.owner.username).join("no-row.git");
    std::fs::create_dir_all(stranger.join("objects/pack")).unwrap();
    std::fs::write(stranger.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let elsewhere = f.root.join("elsewhere");
    std::fs::write(&elsewhere, "not git's").unwrap();

    let a_day_ago = std::time::SystemTime::now() - UNFINISHED_FOR - Duration::from_secs(60);
    let age = |path: &Path| {
        let times = std::fs::FileTimes::new().set_modified(a_day_ago);
        std::fs::File::open(path).unwrap().set_times(times).unwrap();
    };
    let written = |path: PathBuf| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "half an object").unwrap();
        path
    };
    let loose = objects.join(&unreachable[..2]);
    let old = [
        written(objects.join("tmp_obj_old")),
        written(objects.join("pack/tmp_pack_old")),
        written(objects.join("pack/tmp_idx_old")),
        written(loose.join("tmp_obj_old")),
        written(objects.join("tmp_objdir-incoming-old/pack/tmp_pack_old")),
    ];
    let mut kept = vec![
        written(objects.join("pack/tmp_pack_fresh")),
        written(objects.join("tmp_objdir-incoming-slow/pack/tmp_pack_fresh")),
    ];
    for path in &old {
        age(path);
    }
    for directory in ["tmp_objdir-incoming-old", "tmp_objdir-incoming-slow"] {
        age(&objects.join(directory).join("pack"));
        age(&objects.join(directory));
    }
    // Of a repack that may be the one that writes the fresh pack.
    let of_a_repack = format!("pack/.tmp-7-pack-{}.pack", "a".repeat(40));
    for name in ["pack/keep-me.pack", "info/tmp_not_gits", &of_a_repack] {
        kept.push(written(objects.join(name)));
        age(kept.last().unwrap());
    }
    kept.push(written(stranger.join("objects/pack/tmp_pack_old")));
    age(kept.last().unwrap());
    kept.push(loose.join(&unreachable[2..]));
    age(kept.last().unwrap());
    #[cfg(unix)]
    {
        kept.push(objects.join("tmp_link"));
        std::os::unix::fs::symlink(&elsewhere, kept.last().unwrap()).unwrap();
        age(&elsewhere);
    }

    let push = keep(&f.root, f.repository.id).await.unwrap();
    discard_unfinished_objects(&f.db, &f.root).await;
    for path in old.iter().chain(&kept) {
        assert!(path.exists(), "{path:?} went in the middle of a push");
    }
    drop(push);
    // Whoever moves the repository, or puts another in its place, has it alone.
    let subject = Subject::Repository(f.repository.id);
    let moved = operation_lock::take(&f.root, subject).await.unwrap();
    discard_unfinished_objects(&f.db, &f.root).await;
    for path in &old {
        assert!(
            path.exists(),
            "{path:?} went while the repository was moved"
        );
    }
    drop(moved);
    // The name it had when it was looked up is another's by now.
    let another = &stranger;
    let of = discard_unfinished_of(&f.db, &f.root, f.repository.id, another).await;
    assert_eq!(of.unwrap(), 0);
    assert!(stranger.join("objects/pack/tmp_pack_old").exists());

    discard_unfinished_objects(&f.db, &f.root).await;
    for path in &old {
        assert!(!path.exists(), "{path:?} is still there");
    }
    assert!(!objects.join("tmp_objdir-incoming-old").exists());
    for path in &kept {
        assert!(path.exists(), "{path:?} is gone");
    }
    std::fs::remove_file(&kept[0]).unwrap();
    discard_unfinished_objects(&f.db, &f.root).await;
    assert!(!objects.join(&of_a_repack).exists());
    f.git(&["cat-file", "-e", &unreachable]);
    assert!(is_free(&f.root, f.objects()).await);
}

/// Whoever stores an object works under the locks it had, and none of them is
/// taken a second time. The git it starts has the files of all of them.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_upload_takes_no_lock_that_its_operation_has() {
    use crate::repo::service::keep_objects_for_upload;

    let f = fixture("stores-inside").await;
    let id = f.repository.id;
    let (repository, objects, merge) = (Subject::Repository(id), f.objects(), Subject::Merge(9));
    for held in [
        &[][..],
        &[merge],
        &[repository],
        &[merge, objects],
        &[repository, merge],
        &[repository, merge, objects],
    ] {
        let mut outer: Option<OperationLock> = None;
        for subject in held {
            let take = operation_lock::share(&f.root, *subject);
            outer = Some(match &outer {
                Some(lock) => lock.scope(take).await.unwrap(),
                None => take.await.unwrap(),
            });
        }
        let store = async {
            let place = keep_objects_for_upload(&f.db, &f.root, id).await.unwrap();
            let list = async {
                for subject in [repository, objects].iter().chain(held) {
                    assert!(operation_lock::is_held(*subject), "{held:?}: {subject:?}");
                    let times = operation_lock::times_shared(&f.root, *subject);
                    assert_eq!(times, 1, "{held:?}: {subject:?}");
                }
                let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
                let list = ["-c", "alias.list=!ls -l /proc/self/fd", "list"];
                let git = git.spawn_async(&list, Some(&f.root)).await.unwrap();
                let output = git.wait_with_output().await.unwrap();
                String::from_utf8_lossy(&output.stdout).into_owned()
            };
            place.lock.scope(list).await
        };
        let open = match &outer {
            Some(lock) => lock.scope(store).await,
            None => store.await,
        };
        for subject in [repository, objects].iter().chain(held) {
            let file = subject.path(&f.root);
            let name = file.file_name().unwrap().to_str().unwrap();
            assert!(open.contains(name), "{held:?}: no {name} in {open}");
        }
        drop(outer);
        for subject in [repository, objects, merge] {
            assert_eq!(operation_lock::times_shared(&f.root, subject), 0);
        }
    }
}

/// Two merges that take over each other's LFS objects at the same time: each has
/// the objects of its own repository and asks for those of the other.
#[tokio::test]
async fn two_repositories_take_over_each_other_s_objects() {
    use crate::lfs::service::{adopt_objects, LfsRepository};

    let f = fixture("crossing").await;
    let other =
        crate::repo::service::create_repo(&f.db, f.owner.id, "other", None, false, &f.root, None);
    let other = other.await.unwrap();
    let store = crate::blob_storage::LocalBlobStorage::new(&f.root);
    let named =
        |repository: &rg_db::entities::repository::Model| (repository.id, repository.name.clone());
    let (one, other) = (named(&f.repository), named(&other));
    let owner = f.owner.username.as_str();
    let both_have_theirs = tokio::sync::Barrier::new(2);
    let merge = async |base: &(i64, String), fork: &(i64, String)| {
        let [source, destination] = [fork, base].map(|(id, name)| LfsRepository {
            id: *id,
            owner,
            name,
        });
        while_kept(&f.root, base.0, async {
            both_have_theirs.wait().await;
            let oids = ["ab".repeat(32)];
            let adopted = adopt_objects(&f.db, &store, &f.root, source, destination, &oids).await?;
            assert_eq!(adopted.missing, oids);
            Ok(())
        })
        .await
    };
    let both = async { tokio::join!(merge(&one, &other), merge(&other, &one)) };
    let (a, b) = tokio::time::timeout(Duration::from_secs(20), both)
        .await
        .expect("they wait for each other");
    a.unwrap();
    b.unwrap();
}
