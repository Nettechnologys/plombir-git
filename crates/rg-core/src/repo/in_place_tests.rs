//! Requests that write to a repository while it is renamed.

use std::path::Path;
use std::time::Duration;

use super::refs::{create_branch, create_tag, delete_branch};
use super::service::{create_or_update_file, delete_file, keep_storage_for_upload};
use crate::operation_lock::{self, Subject};
use crate::test_support::TwoRepositories;

fn git(args: &[&str], cwd: &Path) -> String {
    let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let identity = [
        ("GIT_AUTHOR_NAME", "test"),
        ("GIT_AUTHOR_EMAIL", "test@example.invalid"),
        ("GIT_COMMITTER_NAME", "test"),
        ("GIT_COMMITTER_EMAIL", "test@example.invalid"),
    ];
    let output = git.run_with_env(args, Some(cwd), &identity).unwrap();
    assert!(output.success(), "git {args:?}: {}", output.stderr_str());
    output.stdout_str().trim().to_string()
}

/// Both with the branches `main` and `old`, at the same commit of the file `whose`.
async fn repositories() -> (TwoRepositories, String) {
    let repos = TwoRepositories::new().await;
    let work = tempfile::tempdir().unwrap();
    git(&["init", "-q", "-b", "main"], work.path());
    std::fs::write(work.path().join("whose"), "anybody's").unwrap();
    git(&["add", "whose"], work.path());
    git(&["commit", "-q", "-m", "one"], work.path());
    git(&["branch", "old"], work.path());
    for name in ["app", "other"] {
        let bare = repos.at(name);
        std::fs::remove_dir_all(&bare).unwrap();
        let bare = bare.to_str().unwrap();
        git(&["clone", "-q", "--bare", ".", bare], work.path());
    }
    let file = git(&["rev-parse", "main:whose"], work.path());
    (repos, file)
}

#[tokio::test]
async fn a_write_to_an_address_that_was_given_up_is_not_found() {
    let (repos, file) = repositories().await;
    let (db, root) = (&repos.db, repos.root.path());
    let (id, alice) = (repos.app.id, repos.app.owner_id);
    let refs = |name: &str| git(&["for-each-ref"], &repos.at(name));
    repos.swap().await;
    let before = refs("app");
    let (who, email) = ("alice", "alice@example.com");

    let bare = repos.at("app");
    let refused = [
        create_branch(db, &bare, id, Some(alice), "new", "main")
            .await
            .err(),
        create_tag(db, &bare, id, Some(alice), "new", "main")
            .await
            .err(),
        delete_branch(db, &bare, id, Some(alice), "old").await.err(),
        create_or_update_file(
            db, id, alice, who, "app", "new", "text", "add", "main", None, None, who, email, root,
        )
        .await
        .err(),
        delete_file(
            db, id, alice, who, "app", "whose", "delete", "main", &file, who, email, root,
        )
        .await
        .err(),
    ];
    for (place, error) in refused.into_iter().enumerate() {
        let error = error.unwrap_or_else(|| panic!("{place} was done"));
        assert!(error.is::<crate::error::NotFound>(), "{place}: {error:#}");
    }
    assert_eq!(refs("app"), before);
    assert_eq!(refs("gone"), before);

    // At its new address, in any case of letters where that leads to it.
    let bare = repos.at("gone");
    create_branch(db, &bare, id, Some(alice), "new", "main")
        .await
        .unwrap();
    delete_branch(db, &bare, id, Some(alice), "old")
        .await
        .unwrap();
    create_or_update_file(
        db, id, alice, who, "gone", "new", "text", "add", "main", None, None, who, email, root,
    )
    .await
    .unwrap();
    assert_eq!(refs("app"), before);
    let after = refs("gone");
    assert!(after.contains("refs/heads/new") && !after.contains("refs/heads/old"));
}

/// Some who write hold the repository already, while a rename waits for them to end.
#[tokio::test]
async fn a_write_within_another_does_not_wait_for_the_rename_that_waits_for_both() {
    let (repos, _) = repositories().await;
    let (db, root) = (&repos.db, repos.root.path());
    let (id, alice) = (repos.app.id, repos.app.owner_id);

    let place = keep_storage_for_upload(db, root, id).await.unwrap();
    let (waits_at, subject) = (root.to_path_buf(), Subject::Repository(id));
    let rename = tokio::spawn(async move { operation_lock::wait(&waits_at, subject).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!rename.is_finished());

    let bare = repos.at("app");
    let write = create_branch(db, &bare, id, Some(alice), "new", "main");
    let written = tokio::time::timeout(Duration::from_secs(5), place.lock.scope(write));
    written.await.expect("the write goes on").unwrap();
    assert!(!rename.is_finished());
    drop(place);
    rename.await.unwrap().expect("and then the rename does");
}
