//! Whoever waits for a merge may go away while a thread of it still writes refs.
//! Until that thread is done the pull request belongs to the merge, and nobody
//! merges, closes or settles it.

#![cfg(unix)]

use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rg_core::pull_request::{begin_state_change, MergeStrategy, StateChange};

use crate::auto_merge_head_pinning_tests::fork_auto_merge_approval_tests::fork;
use crate::auto_merge_head_pinning_tests::{fixture, Fixture};
use crate::common::git;

/// A file that git's next reader or writer of it waits at.
struct Gate {
    path: PathBuf,
    /// What a reader is given, and what is left in the place of the gate.
    content: Option<Vec<u8>>,
    opened: Option<std::fs::File>,
}

impl Gate {
    /// In the place of a file that is written.
    fn before_writing(path: PathBuf) -> Self {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        Self::at(path, None)
    }

    /// In the place of a file that is read.
    fn before_reading(path: PathBuf) -> Self {
        let content = std::fs::read(&path).unwrap_or_default();
        drop(std::fs::remove_file(&path));
        Self::at(path, Some(content))
    }

    fn at(path: PathBuf, content: Option<Vec<u8>>) -> Self {
        let made = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .expect("run mkfifo");
        assert!(made.success(), "mkfifo {}", path.display());
        Self {
            path,
            content,
            opened: None,
        }
    }

    /// Whether a reader stands at the gate. It stays there until
    /// [`Self::open`]: there is nothing to read and no end of it.
    fn has_a_reader(&mut self) -> bool {
        self.opened = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&self.path)
            .ok();
        self.opened.is_some()
    }

    fn open(&mut self) {
        let mut end = self.opened.take().unwrap_or_else(|| {
            // Read *and* write: either alone would wait for the other side.
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&self.path)
                .unwrap()
        });
        match self.content.take() {
            // The next one to open the path finds the file itself.
            Some(content) => {
                let file = self.path.with_extension("whole");
                std::fs::write(&file, &content).unwrap();
                std::fs::rename(&file, &self.path).unwrap();
                end.write_all(&content).unwrap();
            }
            // Kept, or the write that waited would have nobody to read it.
            None => {
                std::fs::remove_file(&self.path).unwrap();
                self.opened = Some(end);
            }
        }
    }
}

impl Drop for Gate {
    /// A failed test must not leave a thread waiting: the runtime would wait for
    /// it, and the failure would read as a hang.
    fn drop(&mut self) {
        if std::thread::panicking() && self.path.exists() {
            self.open();
        }
    }
}

async fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what} did not come about"));
}

async fn pull_request(f: &Fixture) -> rg_db::entities::pull_request::Model {
    rg_db::ops::pull_request_ops::find_by_repo_and_number(&f.db, f.repo.id, 1)
        .await
        .unwrap()
        .unwrap()
}

fn bare(f: &Fixture) -> PathBuf {
    f.repo_root
        .join(format!("{}/{}.git", f.owner.username, f.repo.name))
}

/// Begin to merge the pull request, and go away as soon as `reached` says that
/// the merge stands at `gate`. Nobody else may have the pull request before the
/// gate opens, and somebody may afterwards. `alone` looks at what is there when
/// the thread at the gate is all that is left of the merge.
async fn go_away_at(
    f: &Fixture,
    mut gate: Gate,
    mut reached: impl FnMut(&mut Gate) -> bool,
    alone: impl FnOnce(),
) {
    let merge = tokio::spawn({
        let (db, repo_root) = (f.db.clone(), f.repo_root.clone());
        let (repo, actor) = (f.repo.id, f.owner.id);
        async move {
            rg_core::pull_request::merge_pr(
                &db,
                &repo_root,
                repo,
                1,
                actor,
                MergeStrategy::Merge,
                None,
                None,
                &Default::default(),
            )
            .await
            .map(|merged| merged.merge_commit_sha)
        }
    });
    eventually("the merge at its gate", || {
        assert!(!merge.is_finished(), "the merge passed by the gate");
        reached(&mut gate)
    })
    .await;
    let pr = pull_request(f).await;
    assert_eq!(pr.state, "merging");

    merge.abort();
    assert!(merge.await.unwrap_err().is_cancelled());

    let Err(refused) = begin_state_change(&f.db, &f.repo_root, pr.id, None).await else {
        panic!("somebody else got the pull request while a ref was still to be written");
    };
    assert!(
        refused
            .downcast_ref::<rg_core::error::Conflict>()
            .is_some_and(|conflict| conflict.to_string().contains("already in progress")),
        "{refused:#}"
    );
    assert_eq!(pull_request(f).await.state, "merging");
    alone();

    gate.open();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match begin_state_change(&f.db, &f.repo_root, pr.id, None).await {
                Ok(StateChange::Allowed(_)) => break,
                Ok(StateChange::Merged(_)) => panic!("the merge had not come to the branch"),
                Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
            }
        }
    })
    .await
    .expect("nobody is left to hold the pull request");
    assert_eq!(pull_request(f).await.state, "open");
}

/// Let gix write the reflogs of a bare repository.
fn keep_reflogs(bare: &Path) {
    for (key, value) in [
        ("core.logAllRefUpdates", "true"),
        ("user.name", "Merge lock test"),
        ("user.email", "lock@example.invalid"),
    ] {
        git(&["config", key, value], Some(bare));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_merge_nobody_waits_for_keeps_its_lock_while_it_holds_the_head() {
    let f = fixture("lockhead").await;
    let bare = bare(&f);
    keep_reflogs(&bare);
    let head = format!("refs/plombir/pr/{}/head", pull_request(&f).await.id);
    let lock = bare.join(format!("{head}.lock"));

    // The reflog is written with the ref locked, right before the ref.
    let gate = Gate::before_writing(bare.join("logs").join(&head));
    go_away_at(&f, gate, |_| lock.exists(), || ()).await;

    let held = std::fs::read_to_string(bare.join(&head)).unwrap();
    assert_eq!(
        Some(held.trim()),
        pull_request(&f).await.head_sha.as_deref()
    );
}

/// card_1e8e51a9cbe8: a merge goes by the path of the repository, which another one
/// may have after a rename. So neither begins while the other is under way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repository_stays_where_it_is_while_a_merge_is_made() {
    use rg_core::operation_lock::{take, Subject};

    let f = fixture("stayshere").await;
    let bare = bare(&f);
    keep_reflogs(&bare);
    let merge = || {
        let (db, repo_root) = (f.db.clone(), f.repo_root.clone());
        let (repo, actor) = (f.repo.id, f.owner.id);
        tokio::spawn(async move {
            let limits = Default::default();
            let strategy = MergeStrategy::Merge;
            rg_core::pull_request::merge_pr(
                &db, &repo_root, repo, 1, actor, strategy, None, None, &limits,
            )
            .await
        })
    };
    let alone = || take(&f.repo_root, Subject::Repository(f.repo.id));

    let moving = alone().await.unwrap();
    let refused = merge().await.unwrap().unwrap_err();
    assert!(
        refused
            .downcast_ref::<rg_core::error::Conflict>()
            .is_some_and(|conflict| conflict.to_string().contains("being moved")),
        "{refused:#}"
    );
    assert_eq!(pull_request(&f).await.state, "open");
    drop(moving);

    let head = format!("refs/plombir/pr/{}/head", pull_request(&f).await.id);
    let lock = bare.join(format!("{head}.lock"));
    let mut gate = Gate::before_writing(bare.join("logs").join(&head));
    let merging = merge();
    eventually("the merge at its gate", || {
        assert!(!merging.is_finished(), "the merge passed by the gate");
        lock.exists()
    })
    .await;
    assert!(alone().await.is_err(), "it can be moved during a merge");
    gate.open();
    merging.await.unwrap().expect("the merge is made");
    alone().await.expect("and is in nobody's way after it");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_merge_nobody_waits_for_keeps_its_lock_while_it_fetches_the_fork() {
    let f = fixture("lockfork").await;
    let fork = fork(&f).await;
    let fork = f.repo_root.join(format!("forkauthor/{}.git", fork.name));

    // Everything that reads the fork's refs reads this.
    let gate = Gate::before_reading(fork.join("packed-refs"));
    go_away_at(&f, gate, Gate::has_a_reader, || ()).await;
}

/// card_0840d1882993: the ref that a fork's head is fetched to is gone with the
/// merge, wherever the merge was when nobody waited for it any more: not before
/// another ref keeps the head, and not after the lock of the merge.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_merge_nobody_waits_for_leaves_no_scratch_ref() {
    let scratch = |bare: &Path| {
        rg_git::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(&["for-each-ref", "refs/forks/"], Some(bare))
            .unwrap()
            .stdout_str()
            .to_string()
    };

    let f = fixture("scratchhead").await;
    fork(&f).await;
    let base = bare(&f);
    keep_reflogs(&base);
    let head = format!("refs/plombir/pr/{}/head", pull_request(&f).await.id);
    let lock = base.join(format!("{head}.lock"));
    let gate = Gate::before_writing(base.join("logs").join(&head));
    go_away_at(
        &f,
        gate,
        |_| lock.exists(),
        || assert_ne!(scratch(&base), "", "no ref keeps the head of the fork"),
    )
    .await;
    assert_eq!(scratch(&base), "", "the lock was given back before");

    let f = fixture("scratchfetch").await;
    let fork = fork(&f).await;
    let fork = f.repo_root.join(format!("forkauthor/{}.git", fork.name));
    let gate = Gate::before_reading(fork.join("packed-refs"));
    go_away_at(&f, gate, Gate::has_a_reader, || ()).await;
    assert_eq!(scratch(&bare(&f)), "", "the lock was given back before");
}

/// card_c4eb76051e44: a server that dies in the middle of an auto-merge leaves it
/// on, and the next one makes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_auto_merge_that_was_cut_short_is_made_after_all() {
    let f = fixture("cutshort").await;
    let bare = bare(&f);
    keep_reflogs(&bare);
    let pr = pull_request(&f).await;
    rg_core::pull_request::enable_auto_merge(
        &f.db,
        &f.repo_root,
        f.repo.id,
        1,
        MergeStrategy::Merge,
        f.owner.id,
        pr.head_sha.as_deref(),
    )
    .await
    .expect("enable auto-merge");
    let attempt = || {
        let (db, repo_root) = (f.db.clone(), f.repo_root.clone());
        async move {
            rg_core::pull_request::try_waiting_auto_merge(
                &db,
                &repo_root,
                pr.id,
                &Default::default(),
            )
            .await
        }
    };

    let head = format!("refs/plombir/pr/{}/head", pr.id);
    let lock = bare.join(format!("{head}.lock"));
    let mut gate = Gate::before_writing(bare.join("logs").join(&head));
    let cut = tokio::spawn(attempt());
    eventually("the merge at its gate", || {
        assert!(!cut.is_finished(), "the merge passed by the gate");
        lock.exists()
    })
    .await;
    // Beside the one under way, another one waits for its turn.
    let beside = attempt().await.expect("an attempt beside another one");
    assert_eq!(beside.status, "pending");
    cut.abort();
    assert!(cut.await.unwrap_err().is_cancelled());
    gate.open();

    // What a server does regularly, and first of all when it starts.
    tokio::time::timeout(Duration::from_secs(30), async {
        while pull_request(&f).await.state == "merging" {
            let moved = rg_core::pull_request::settle_stale_merges(&f.db, &f.repo_root, None)
                .await
                .expect("settle what the server left");
            assert!(moved.is_empty(), "nothing had come to the branch");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the merge is nobody's any more");
    let waiting = rg_db::ops::pull_request_ops::list_waiting_auto_merges(&f.db)
        .await
        .unwrap();
    assert_eq!(waiting.len(), 1, "the auto-merge is off for good");
    let made = attempt().await.expect("the attempt after that");
    assert_eq!(made.status, "merged", "{:?}", made.reason);
    let merged = pull_request(&f).await;
    assert_eq!(merged.state, "merged");
    assert!(!merged.auto_merge_enabled);
}

/// An attempt reads the rules and then waits for the objects of the repository.
/// Whoever calls the auto-merge off by then has called it off.
#[tokio::test]
async fn an_auto_merge_called_off_before_its_merge_is_claimed_does_not_take_place() {
    use rg_core::operation_lock::{self, Subject};

    let f = fixture("calledoff").await;
    let pr = pull_request(&f).await;
    rg_core::pull_request::enable_auto_merge(
        &f.db,
        &f.repo_root,
        f.repo.id,
        1,
        MergeStrategy::Merge,
        f.owner.id,
        pr.head_sha.as_deref(),
    )
    .await
    .expect("enable auto-merge");

    let objects = operation_lock::take(&f.repo_root, Subject::Objects(f.repo.id))
        .await
        .unwrap();
    let attempt = tokio::spawn({
        let (db, repo_root) = (f.db.clone(), f.repo_root.clone());
        async move {
            rg_core::pull_request::try_waiting_auto_merge(
                &db,
                &repo_root,
                pr.id,
                &Default::default(),
            )
            .await
        }
    });
    // It asks again and again for the objects, with everything read by then.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!attempt.is_finished(), "nothing was waited for");
    rg_core::pull_request::disable_auto_merge(&f.db, f.repo.id, 1, f.owner.id)
        .await
        .expect("call the auto-merge off");
    drop(objects);

    if let Ok(outcome) = attempt.await.unwrap() {
        assert_ne!(outcome.status, "merged", "it was called off");
    }
    assert_eq!(pull_request(&f).await.state, "open");
}
