//! What a repository of many paths, or of many locks, costs the lock check
//! (card_a4db13fd644c).

use rg_git::protocol::receive_pack::{
    first_foreign_lock_changed, foreign_lock_changed_by_commit, ForeignLock,
};
use sea_orm::{EntityTrait, Set};

#[allow(dead_code)]
mod repeated_tree {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/support/repeated_tree.rs"
    ));
}

/// The most memory a git this process waited for has had.
#[cfg(target_os = "linux")]
fn largest_git() -> i64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `usage` is the size `getrusage` writes, and zeroes are a value of it.
    let usage = unsafe {
        assert_eq!(
            libc::getrusage(libc::RUSAGE_CHILDREN, usage.as_mut_ptr()),
            0
        );
        usage.assume_init()
    };
    usage.ru_maxrss * 1024
}

/// Three hundred thousand paths are a few objects, and only those on the way to
/// the locked path are looked at: not even a lock that has the name of a
/// directory brings in what is under it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_commit_of_many_paths_costs_the_lock_check_no_memory() {
    const ENOUGH_FOR_GIT: i64 = 48 * 1024 * 1024;

    let dir = tempfile::tempdir().unwrap();
    let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    git.run_or_bail(&["init", "-q", "--bare"], Some(dir.path()))
        .unwrap();
    let repo = rg_git::repository::open(dir.path()).unwrap();
    let blob = repo.write_blob("the same everywhere").unwrap().detach();
    let empty = repo
        .write_object(gix::objs::Tree::empty())
        .unwrap()
        .detach();
    let base = repo
        .write_object(gix::objs::Commit {
            tree: empty,
            parents: Default::default(),
            author: Default::default(),
            committer: Default::default(),
            encoding: None,
            message: "base".into(),
            extra_headers: Vec::new(),
        })
        .unwrap()
        .detach();
    let many = repeated_tree::repeated_tree(&repo, gix::objs::tree::EntryKind::Blob, blob);
    let commit = repeated_tree::commit_with(&repo, base, many, false);

    let locks = |paths: &[&str]| -> Vec<ForeignLock> {
        paths
            .iter()
            .map(|path| ForeignLock {
                path: path.to_string(),
                owner: "alice".to_string(),
            })
            .collect()
    };
    let beside = locks(&["~more", "~more/0001", "~more/0001/0003/none", "elsewhere"]);
    let file = "~more/0002/0009/0009/0009/0009/0009";
    let inside = locks(&["~more/0001", file]);
    for (held, found) in [(&beside, None), (&inside, Some(file))] {
        let brought = first_foreign_lock_changed(dir.path(), &commit, held)
            .await
            .unwrap();
        assert_eq!(brought.map(|lock| lock.path).as_deref(), found);
        let made = foreign_lock_changed_by_commit(dir.path(), &commit, held).unwrap();
        assert_eq!(made.map(|lock| lock.path).as_deref(), found);
    }
    let most = largest_git();
    assert!(most < ENOUGH_FOR_GIT, "a git process took {most} bytes");
}

/// Every push reads all the locks of others, so there is an end to how many a
/// repository has, and nobody takes all of them. A path that is locked already is
/// still told from a refusal.
#[tokio::test]
async fn a_repository_and_a_person_have_an_end_of_locks() {
    const EACH: usize = 10_000;

    let db = crate::test_support::migrated_memory_database().await;
    let mut users = Vec::new();
    for name in ["alice", "bob", "carol"] {
        let email = format!("{name}@example.test");
        let user = rg_db::ops::user_ops::create_user(&db, name, &email, "", name)
            .await
            .unwrap();
        users.push(user.id);
    }
    let [alice, bob, carol] = users[..] else {
        unreachable!()
    };
    let now = chrono::Utc::now();
    let mut repos = Vec::new();
    for name in ["full", "other"] {
        let repo = rg_db::entities::repository::ActiveModel {
            owner_id: Set(alice),
            name: Set(name.to_string()),
            is_private: Set(false),
            default_branch: Set("main".to_string()),
            stars_count: Set(0),
            forks_count: Set(0),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };
        repos.push(rg_db::ops::repo_ops::create(&db, repo).await.unwrap().id);
    }
    let (full, other) = (repos[0], repos[1]);
    let fill = |owner: i64| {
        let rows: Vec<_> = (1..EACH)
            .map(|n| rg_db::entities::lfs_lock::ActiveModel {
                repo_id: Set(full),
                path: Set(format!("asset-{owner}-{n}")),
                owner_id: Set(owner),
                locked_at: Set(now),
                ..Default::default()
            })
            .collect();
        let db = &db;
        async move {
            for some in rows.chunks(1_000) {
                rg_db::entities::lfs_lock::Entity::insert_many(some.to_vec())
                    .exec(db)
                    .await
                    .unwrap();
            }
        }
    };
    let lock = |repo, owner, path| super::locks::create_lock(&db, repo, owner, path, None);
    let refusal = |outcome: anyhow::Result<super::locks::CreateOutcome>| {
        let Err(refused) = outcome else {
            panic!("a lock past the last one was given");
        };
        let refused = refused
            .downcast::<crate::error::InvalidRequest>()
            .expect("the person can do something about it");
        refused.to_string()
    };
    use super::locks::CreateOutcome::{AlreadyLocked, Created};

    fill(alice).await;
    assert!(matches!(lock(full, alice, "last").await, Ok(Created(_))));
    let refused = refusal(lock(full, alice, "one more").await);
    assert!(refused.starts_with("you have 10000 LFS locks"), "{refused}");
    assert!(matches!(
        lock(other, alice, "one more").await,
        Ok(Created(_))
    ));

    // What one person has leaves room for others, until the repository is full.
    fill(bob).await;
    assert!(matches!(
        lock(full, carol, "last of all").await,
        Ok(Created(_))
    ));
    for person in [bob, carol] {
        let refused = refusal(lock(full, person, "one more").await);
        assert!(refused.contains("20000"), "{refused}");
        let holders = "alice (10000), bob (9999), carol (1)";
        assert!(refused.contains(holders), "{refused}");
    }
    let taken = format!("asset-{alice}-7");
    assert!(matches!(
        lock(full, carol, &taken).await,
        Ok(AlreadyLocked(_))
    ));
}
