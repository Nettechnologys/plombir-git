//! What a push over HTTP is held to beyond branch and tag protection, driven by
//! the stock `git` client against the clone URL the UI shows.
//!
//! * The server's own namespaces refuse a client's write, ref by ref
//!   (card_e62ac71c4768).
//! * A pull mirror is read-only while it is enabled — for a push, a web edit
//!   and a merge alike — and writable again once it is switched off
//!   (card_97a2c0209056).
//! * A path someone else has locked with `git lfs lock` cannot be changed by a
//!   push, whether or not the client checks locks itself; the lock holder's
//!   own push goes through (card_4a40b70a6796). The same lock holds a web
//!   edit and the merge of a fork pull request (card_e486e8e09406).
//!
//! The SSH twin of each lives in `rg-ssh`'s `ssh_push_policy_tests`.

use std::path::{Path, PathBuf};

use crate::common::{register_full, spawn_test_app_with_db_and_repo_root};

async fn pat_for(base: &str, session: &str) -> String {
    let response = reqwest::Client::new()
        .post(format!("{base}/api/v1/users/tokens"))
        .bearer_auth(session)
        .json(&serde_json::json!({ "name": "git", "scopes": "repo" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    response.json::<serde_json::Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn create_initialised_repo(base: &str, session: &str, name: &str) -> i64 {
    let created = reqwest::Client::new()
        .post(format!("{base}/api/v1/repos"))
        .bearer_auth(session)
        .json(&serde_json::json!({ "name": name, "is_private": true, "auto_init": true, "readme": "default" }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    created.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap()
}

struct Outcome {
    success: bool,
    output: String,
}

/// git through the same gateway the server uses, as one named person.
fn git(cwd: &Path, who: &str, args: &[&str]) -> Outcome {
    let email = format!("{who}@example.com");
    let output = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .expect("git gateway")
        .run_with_env(
            args,
            Some(cwd),
            &[
                ("GIT_AUTHOR_NAME", who),
                ("GIT_AUTHOR_EMAIL", &email),
                ("GIT_COMMITTER_NAME", who),
                ("GIT_COMMITTER_EMAIL", &email),
            ],
        )
        .expect("run git");
    Outcome {
        success: output.success(),
        output: format!("{}{}", output.stdout_str(), output.stderr_str()),
    }
}

fn git_ok(cwd: &Path, who: &str, args: &[&str]) -> String {
    let outcome = git(cwd, who, args);
    assert!(
        outcome.success,
        "{who} ran git {args:?} and it failed:\n{}",
        outcome.output
    );
    outcome.output.trim().to_string()
}

/// A working copy of `owner/repo` for `who`, cloned over HTTP with a PAT.
fn checkout(root: &Path, base: &str, who: &str, pat: &str, owner: &str, repo: &str) -> PathBuf {
    let address = base.trim_start_matches("http://");
    let url = format!("http://{who}:{pat}@{address}/git/{owner}/{repo}");
    let dir = format!("{who}-{repo}");
    git_ok(root, who, &["clone", "-q", &url, &dir]);
    root.join(dir)
}

fn commit(work: &Path, who: &str, file: &str, contents: &str) -> String {
    std::fs::write(work.join(file), contents).unwrap();
    git_ok(work, who, &["add", file]);
    git_ok(work, who, &["commit", "-q", "-m", file]);
    git_ok(work, who, &["rev-parse", "HEAD"])
}

/// Run blocking git on the blocking pool: the server under test shares this
/// runtime.
async fn on_machine<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(work).await.expect("git task")
}

fn refs_in(bare: &Path, prefixes: &[&str]) -> String {
    let mut args = vec!["for-each-ref", "--format=%(refname)"];
    args.extend_from_slice(prefixes);
    git_ok(bare, "server", &args)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_push_into_a_server_namespace_is_refused_ref_by_ref() {
    const OWNER: &str = "ns_push_owner";
    const REPO: &str = "namespaces";
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (session, _) = register_full(&base, OWNER, "ns_push_owner@example.com").await;
    let pat = pat_for(&base, &session).await;
    create_initialised_repo(&base, &session, REPO).await;
    let root = tempfile::tempdir().unwrap();
    let root_path = root.path().to_path_buf();
    let base_for_git = base.clone();

    let (pushed, head) = on_machine(move || {
        let work = checkout(&root_path, &base_for_git, OWNER, &pat, OWNER, REPO);
        let head = commit(&work, OWNER, "next.txt", "next\n");
        let pushed = git(
            &work,
            OWNER,
            &[
                "push",
                "origin",
                "HEAD:refs/heads/main",
                "HEAD:refs/merge-queue/1",
                "HEAD:refs/forks/x",
                "HEAD:refs/imported-pulls/1/head",
                "HEAD:refs/plombir/pr/1/head",
            ],
        );
        (pushed, head)
    })
    .await;

    assert!(
        !pushed.success,
        "a push into the server's namespaces was reported as a success:\n{}",
        pushed.output
    );
    for refname in [
        "refs/merge-queue/1",
        "refs/forks/x",
        "refs/imported-pulls/1/head",
        "refs/plombir/pr/1/head",
    ] {
        assert!(
            pushed
                .output
                .lines()
                .any(|line| line.contains(refname) && line.contains("server-owned namespace")),
            "{refname} was not refused as a server namespace:\n{}",
            pushed.output
        );
    }
    let bare = repo_root.join(format!("{OWNER}/{REPO}.git"));
    assert_eq!(
        git_ok(&bare, "server", &["rev-parse", "refs/heads/main"]),
        head,
        "the allowed half of the push did not land"
    );
    assert_eq!(
        refs_in(
            &bare,
            &[
                "refs/merge-queue/",
                "refs/forks/",
                "refs/imported-pulls/",
                "refs/plombir/"
            ]
        ),
        "",
        "a refused ref was written anyway"
    );
    drop(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pull_mirror_refuses_pushes_edits_and_merges_until_it_is_switched_off() {
    const OWNER: &str = "mirror_ro_owner";
    const REPO: &str = "mirrored";
    let (base, db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (session, _) = register_full(&base, OWNER, "mirror_ro_owner@example.com").await;
    let pat = pat_for(&base, &session).await;
    let repo_id = create_initialised_repo(&base, &session, REPO).await;
    let root = tempfile::tempdir().unwrap();
    let client = reqwest::Client::new();

    // A pull request between two branches, opened before the mirror existed.
    let work = {
        let (root_path, base, pat) = (root.path().to_path_buf(), base.clone(), pat.clone());
        on_machine(move || {
            let work = checkout(&root_path, &base, OWNER, &pat, OWNER, REPO);
            git_ok(&work, OWNER, &["checkout", "-q", "-b", "feature"]);
            commit(&work, OWNER, "feature.txt", "feature\n");
            git_ok(&work, OWNER, &["push", "-q", "origin", "feature"]);
            work
        })
        .await
    };
    let pr = client
        .post(format!("{base}/api/v1/repos/{OWNER}/{REPO}/pulls"))
        .bearer_auth(&session)
        .json(&serde_json::json!({ "title": "feature", "head": "feature", "base": "main" }))
        .send()
        .await
        .unwrap();
    assert_eq!(pr.status(), 201, "{}", pr.text().await.unwrap());

    let now = chrono::Utc::now();
    let mirror = rg_db::ops::mirror_ops::create(
        &db,
        rg_db::entities::mirror::ActiveModel {
            id: sea_orm::NotSet,
            repo_id: sea_orm::Set(repo_id),
            url: sea_orm::Set("https://example.com/upstream.git".to_string()),
            username: sea_orm::Set(None),
            password_encrypted: sea_orm::Set(None),
            sync_interval_seconds: sea_orm::Set(3600),
            next_sync_at: sea_orm::Set(None),
            last_sync_at: sea_orm::Set(None),
            last_sync_error: sea_orm::Set(None),
            timed_out_passes: sea_orm::Set(0),
            status: sea_orm::Set(rg_db::entities::mirror::STATUS_ACTIVE.to_string()),
            created_by_id: sea_orm::Set(None),
            created_at: sea_orm::Set(now),
            updated_at: sea_orm::Set(now),
        },
    )
    .await
    .unwrap();
    let bare = repo_root.join(format!("{OWNER}/{REPO}.git"));
    let main_before = git_ok(&bare, "server", &["rev-parse", "refs/heads/main"]);

    // A push: refused, and the branch stays where the upstream put it.
    let refused = {
        let work = work.clone();
        on_machine(move || {
            commit(&work, OWNER, "local.txt", "a local change\n");
            git(&work, OWNER, &["push", "origin", "feature"])
        })
        .await
    };
    assert!(
        !refused.success,
        "a push into an enabled pull mirror went through:\n{}",
        refused.output
    );
    assert!(
        refused.output.contains("pull mirror"),
        "the refusal does not say why:\n{}",
        refused.output
    );

    // A web edit and a merge: `409` each, and `main` does not move.
    let edit = client
        .post(format!(
            "{base}/api/v1/repos/{OWNER}/{REPO}/contents/edited.txt"
        ))
        .bearer_auth(&session)
        .json(&serde_json::json!({ "content": "edited\n", "message": "edit in the browser" }))
        .send()
        .await
        .unwrap();
    assert_eq!(edit.status(), 409, "{}", edit.text().await.unwrap());
    let pull = format!("{base}/api/v1/repos/{OWNER}/{REPO}/pulls/1");
    let head = crate::common::head_of(&pull, &session).await;
    let merge = client
        .post(format!("{pull}/merge"))
        .bearer_auth(&session)
        .json(&serde_json::json!({ "strategy": "merge", "head_sha": head }))
        .send()
        .await
        .unwrap();
    let merge_status = merge.status();
    let merge_body = merge.text().await.unwrap();
    assert_eq!(merge_status, 409, "{merge_body}");
    assert!(merge_body.contains("pull mirror"), "{merge_body}");
    assert_eq!(
        git_ok(&bare, "server", &["rev-parse", "refs/heads/main"]),
        main_before
    );

    // Switched off, the repository is an ordinary one again.
    let mut switched_off: rg_db::entities::mirror::ActiveModel = mirror.into();
    switched_off.status = sea_orm::Set(rg_db::entities::mirror::STATUS_INACTIVE.to_string());
    sea_orm::ActiveModelTrait::update(switched_off, &db)
        .await
        .unwrap();
    let accepted = {
        let work = work.clone();
        on_machine(move || git(&work, OWNER, &["push", "origin", "feature"])).await
    };
    assert!(
        accepted.success,
        "a switched-off mirror still refused the push:\n{}",
        accepted.output
    );
    drop(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_path_someone_else_has_locked_cannot_be_changed_by_a_push() {
    const ALICE: &str = "lock_push_alice";
    const BOB: &str = "lock_push_bob";
    const REPO: &str = "levels";
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (alice_session, _) = register_full(&base, ALICE, "lock_push_alice@example.com").await;
    let (bob_session, _) = register_full(&base, BOB, "lock_push_bob@example.com").await;
    let alice_pat = pat_for(&base, &alice_session).await;
    let bob_pat = pat_for(&base, &bob_session).await;
    create_initialised_repo(&base, &alice_session, REPO).await;
    let added = reqwest::Client::new()
        .post(format!("{base}/api/v1/repos/{ALICE}/{REPO}/collaborators"))
        .bearer_auth(&alice_session)
        .json(&serde_json::json!({"username": BOB, "permission": "write"}))
        .send()
        .await
        .unwrap();
    assert_eq!(added.status(), 201);
    let root = tempfile::tempdir().unwrap();

    let alice_work = {
        let (root_path, base, pat) = (root.path().to_path_buf(), base.clone(), alice_pat.clone());
        on_machine(move || {
            let work = checkout(&root_path, &base, ALICE, &pat, ALICE, REPO);
            commit(&work, ALICE, "castle.level", "castle v1\n");
            git_ok(&work, ALICE, &["push", "-q", "origin", "HEAD"]);
            work
        })
        .await
    };
    // Alice locks the file. Bob's client is never asked to check locks: no
    // `git lfs`, no `lfs.locksverify`.
    let locked = reqwest::Client::new()
        .post(format!("{base}/git/{ALICE}/{REPO}.git/info/lfs/locks"))
        .header("Accept", "application/vnd.git-lfs+json")
        .header("Content-Type", "application/vnd.git-lfs+json")
        .basic_auth(ALICE, Some(&alice_pat))
        .body(serde_json::json!({ "path": "castle.level" }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(locked.status(), 201, "{}", locked.text().await.unwrap());

    let bare = repo_root.join(format!("{ALICE}/{REPO}.git"));
    let main_before = git_ok(&bare, "server", &["rev-parse", "refs/heads/main"]);
    let refused = {
        let (root_path, base) = (root.path().to_path_buf(), base.clone());
        on_machine(move || {
            let work = checkout(&root_path, &base, BOB, &bob_pat, ALICE, REPO);
            commit(&work, BOB, "castle.level", "castle v2 by bob\n");
            git(&work, BOB, &["push", "origin", "HEAD"])
        })
        .await
    };
    assert!(
        !refused.success,
        "bob's push of alice's locked file went through:\n{}",
        refused.output
    );
    assert!(
        refused
            .output
            .contains(&format!("path 'castle.level' is locked by {ALICE}")),
        "the refusal does not name the path and its holder:\n{}",
        refused.output
    );
    assert_eq!(
        git_ok(&bare, "server", &["rev-parse", "refs/heads/main"]),
        main_before
    );

    // The lock holder's own change is hers to push.
    let pushed = on_machine(move || {
        commit(&alice_work, ALICE, "castle.level", "castle v2 by alice\n");
        git(&alice_work, ALICE, &["push", "origin", "HEAD"])
    })
    .await;
    assert!(
        pushed.success,
        "the lock holder's push was refused:\n{}",
        pushed.output
    );
    drop(root);
}

/// The lock holds every way into a branch, not only `git push`: a web edit
/// and the merge of a fork pull request are refused with the path and its
/// holder, and the lock holder does both (card_e486e8e09406).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_path_someone_else_has_locked_cannot_be_changed_by_a_web_edit_or_a_fork_merge() {
    const ALICE: &str = "lock_edit_alice";
    const BOB: &str = "lock_edit_bob";
    const REPO: &str = "levels";
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (alice_session, _) = register_full(&base, ALICE, "lock_edit_alice@example.com").await;
    let (bob_session, _) = register_full(&base, BOB, "lock_edit_bob@example.com").await;
    let alice_pat = pat_for(&base, &alice_session).await;
    let bob_pat = pat_for(&base, &bob_session).await;
    create_initialised_repo(&base, &alice_session, REPO).await;
    let client = reqwest::Client::new();
    let added = client
        .post(format!("{base}/api/v1/repos/{ALICE}/{REPO}/collaborators"))
        .bearer_auth(&alice_session)
        .json(&serde_json::json!({"username": BOB, "permission": "write"}))
        .send()
        .await
        .unwrap();
    assert_eq!(added.status(), 201);
    let root = tempfile::tempdir().unwrap();

    {
        let (root_path, base, pat) = (root.path().to_path_buf(), base.clone(), alice_pat.clone());
        on_machine(move || {
            let work = checkout(&root_path, &base, ALICE, &pat, ALICE, REPO);
            commit(&work, ALICE, "castle.level", "castle v1\n");
            git_ok(&work, ALICE, &["push", "-q", "origin", "HEAD"]);
        })
        .await;
    }
    let locked = client
        .post(format!("{base}/git/{ALICE}/{REPO}.git/info/lfs/locks"))
        .header("Accept", "application/vnd.git-lfs+json")
        .header("Content-Type", "application/vnd.git-lfs+json")
        .basic_auth(ALICE, Some(&alice_pat))
        .body(serde_json::json!({ "path": "castle.level" }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(locked.status(), 201, "{}", locked.text().await.unwrap());

    let bare = repo_root.join(format!("{ALICE}/{REPO}.git"));
    let main = |bare: &Path| git_ok(bare, "server", &["rev-parse", "refs/heads/main"]);
    let refusal = format!("path 'castle.level' is locked by {ALICE}");
    let edit = |session: &str, content: &str| {
        let blob = git_ok(&bare, "server", &["rev-parse", "main:castle.level"]);
        client
            .post(format!(
                "{base}/api/v1/repos/{ALICE}/{REPO}/contents/castle.level"
            ))
            .bearer_auth(session)
            .json(&serde_json::json!({
                "content": content,
                "message": "edit in the browser",
                "sha": blob,
            }))
            .send()
    };

    // A web edit by someone else: refused, naming the path and the holder.
    let main_before = main(&bare);
    let refused = edit(&bob_session, "castle v2 by bob in the browser\n")
        .await
        .unwrap();
    let status = refused.status();
    let body = refused.text().await.unwrap();
    assert_eq!(status, 409, "{body}");
    assert!(body.contains(&refusal), "{body}");
    assert_eq!(main(&bare), main_before);

    // The holder edits her own locked file.
    let accepted = edit(&alice_session, "castle v2 by alice in the browser\n")
        .await
        .unwrap();
    let status = accepted.status();
    assert!(
        status.is_success(),
        "the lock holder's web edit was refused: {status} {}",
        accepted.text().await.unwrap()
    );

    // Bob's fork has no locks of its own, so the push into it lands; the merge
    // into Alice's repository is where her lock applies.
    let fork = client
        .post(format!("{base}/api/v1/repos/{ALICE}/{REPO}/fork"))
        .bearer_auth(&bob_session)
        .send()
        .await
        .unwrap();
    assert_eq!(fork.status(), 201, "{}", fork.text().await.unwrap());
    {
        let (root_path, base) = (root.path().to_path_buf(), base.clone());
        on_machine(move || {
            let work = checkout(&root_path, &base, BOB, &bob_pat, BOB, REPO);
            git_ok(&work, BOB, &["checkout", "-q", "-b", "bob-castle"]);
            commit(&work, BOB, "castle.level", "castle v3 by bob\n");
            git_ok(&work, BOB, &["push", "-q", "origin", "bob-castle"]);
        })
        .await;
    }
    let pr = client
        .post(format!("{base}/api/v1/repos/{ALICE}/{REPO}/pulls"))
        .bearer_auth(&bob_session)
        .json(&serde_json::json!({
            "title": "bob's castle",
            "head": format!("{BOB}:bob-castle"),
            "base": "main",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(pr.status(), 201, "{}", pr.text().await.unwrap());
    let number = pr.json::<serde_json::Value>().await.unwrap()["number"]
        .as_i64()
        .unwrap();
    let pull = format!("{base}/api/v1/repos/{ALICE}/{REPO}/pulls/{number}");
    let head = crate::common::head_of(&pull, &alice_session).await;
    let merge = |session: &str| {
        client
            .post(format!("{pull}/merge"))
            .bearer_auth(session)
            .json(&serde_json::json!({ "strategy": "squash", "head_sha": head }))
            .send()
    };

    let main_before = main(&bare);
    let refused = merge(&bob_session).await.unwrap();
    let status = refused.status();
    let body = refused.text().await.unwrap();
    assert_eq!(status, 409, "{body}");
    assert!(body.contains(&refusal), "{body}");
    assert_eq!(main(&bare), main_before);
    assert_eq!(
        refs_in(&bare, &["refs/forks/"]),
        "",
        "the refused merge left its scratch fork ref behind"
    );

    let merged = merge(&alice_session).await.unwrap();
    let status = merged.status();
    assert!(
        status.is_success(),
        "the lock holder's merge was refused: {status} {}",
        merged.text().await.unwrap()
    );
    assert_ne!(main(&bare), main_before);
    drop(root);
}

/// Protect `main` of `owner/repo` through the API, as the settings form does.
async fn protect_main(
    base: &str,
    session: &str,
    owner: &str,
    repo: &str,
    require_pr: bool,
    allow_force_push: bool,
    allowed_push_users: &[&str],
) {
    let response = reqwest::Client::new()
        .post(format!(
            "{base}/api/v1/repos/{owner}/{repo}/branches/protection"
        ))
        .bearer_auth(session)
        .json(&serde_json::json!({
            "branch_name": "main",
            "require_pr": require_pr,
            "allow_force_push": allow_force_push,
            "allowed_push_users": allowed_push_users,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201, "{}", response.text().await.unwrap());
}

/// card_a5c343996db3: "push directly, never rewrite" refused *every* push —
/// the rule refused the whole ref without asking whether the update rewrote
/// anything — while the direct-push allow-list skipped the rule and could
/// rewrite freely. The matrix: fast-forward and rewrite, under a rule that
/// forbids force push, one that allows it, and an allow-listed pusher on a
/// pull-request-only branch. The SSH twin is in `ssh_push_policy_tests`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn force_push_protection_refuses_rewrites_and_admits_fast_forwards() {
    const OWNER: &str = "ffp_owner";
    const BOB: &str = "ffp_bob";
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (owner_session, _) = register_full(&base, OWNER, "ffp_owner@example.com").await;
    let (bob_session, _) = register_full(&base, BOB, "ffp_bob@example.com").await;
    let bob_pat = pat_for(&base, &bob_session).await;
    let root = tempfile::tempdir().unwrap();

    // (repo, require_pr, allow_force_push, allow-list, rewrite admitted?)
    let cases: [(&str, bool, bool, &[&str], bool); 3] = [
        ("ff-only", false, false, &[], false),
        ("force-ok", false, true, &[], true),
        ("listed", true, false, &[BOB], false),
    ];
    for (repo, require_pr, allow_force_push, listed, rewrite_admitted) in cases {
        create_initialised_repo(&base, &owner_session, repo).await;
        let added = reqwest::Client::new()
            .post(format!("{base}/api/v1/repos/{OWNER}/{repo}/collaborators"))
            .bearer_auth(&owner_session)
            .json(&serde_json::json!({"username": BOB, "permission": "write"}))
            .send()
            .await
            .unwrap();
        assert_eq!(added.status(), 201);
        protect_main(
            &base,
            &owner_session,
            OWNER,
            repo,
            require_pr,
            allow_force_push,
            listed,
        )
        .await;
        let bare = repo_root.join(format!("{OWNER}/{repo}.git"));

        let (root_path, base_url, pat) = (root.path().to_path_buf(), base.clone(), bob_pat.clone());
        let (fast_forward, ff_head, rewrite, rewritten) = on_machine(move || {
            let work = checkout(&root_path, &base_url, BOB, &pat, OWNER, repo);
            let ff_head = commit(&work, BOB, "next.txt", "next\n");
            let fast_forward = git(&work, BOB, &["push", "origin", "HEAD:main"]);
            git_ok(&work, BOB, &["reset", "-q", "--hard", "HEAD~1"]);
            let rewritten = commit(&work, BOB, "other.txt", "rewritten history\n");
            let rewrite = git(&work, BOB, &["push", "--force", "origin", "HEAD:main"]);
            (fast_forward, ff_head, rewrite, rewritten)
        })
        .await;

        assert!(
            fast_forward.success,
            "{repo}: a fast-forward was refused:\n{}",
            fast_forward.output
        );
        let tip = git_ok(&bare, "server", &["rev-parse", "refs/heads/main"]);
        if rewrite_admitted {
            assert!(
                rewrite.success,
                "{repo}: a rewrite the rule allows was refused:\n{}",
                rewrite.output
            );
            assert_eq!(tip, rewritten, "{repo}");
        } else {
            assert!(
                !rewrite.success,
                "{repo}: a rewrite of a branch that forbids force push went through:\n{}",
                rewrite.output
            );
            assert!(
                rewrite
                    .output
                    .contains("force push to protected branch 'main' is not allowed"),
                "{repo}: the refusal does not say why:\n{}",
                rewrite.output
            );
            assert_eq!(tip, ff_head, "{repo}: the refused rewrite moved main");
        }
    }
    drop(root);
}

async fn api(
    method: reqwest::Method,
    url: String,
    token: &str,
    body: Option<serde_json::Value>,
) -> (u16, serde_json::Value) {
    let mut request = reqwest::Client::new()
        .request(method, url)
        .bearer_auth(token);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    let text = response.text().await.unwrap();
    (
        status,
        serde_json::from_str(&text).unwrap_or(serde_json::json!(text)),
    )
}

fn ref_value(bare: &Path, refname: &str) -> Option<String> {
    let outcome = git(bare, "server", &["rev-parse", "--verify", "-q", refname]);
    outcome.success.then(|| outcome.output.trim().to_string())
}

/// card_2060696224ff: a branch is deleted by `git push origin :<branch>` and
/// by `DELETE /branches/<branch>` under one set of rules — the default branch
/// and a protected branch are refused by both doors, an ordinary branch goes
/// through both — and the API creates branches and deletes tags the same way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn branches_and_tags_are_deleted_under_the_same_rules_over_git_and_the_api() {
    const OWNER: &str = "refdel_owner";
    const REPO: &str = "refdel";
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (session, _) = register_full(&base, OWNER, "refdel_owner@example.com").await;
    let pat = pat_for(&base, &session).await;
    create_initialised_repo(&base, &session, REPO).await;
    let bare = repo_root.join(format!("{OWNER}/{REPO}.git"));
    let root = tempfile::tempdir().unwrap();
    let root_path = root.path().to_path_buf();
    let base_for_git = base.clone();
    let pat_for_git = pat.clone();
    let work = on_machine(move || {
        let work = checkout(&root_path, &base_for_git, OWNER, &pat_for_git, OWNER, REPO);
        commit(&work, OWNER, "topic.txt", "topic\n");
        git_ok(
            &work,
            OWNER,
            &[
                "push",
                "-q",
                "origin",
                "HEAD:refs/heads/over-git",
                "HEAD:refs/heads/release",
                "HEAD:refs/heads/over-api",
                "HEAD:refs/tags/v1",
                "HEAD:refs/tags/old",
            ],
        );
        work
    })
    .await;
    let repo_api = format!("{base}/api/v1/repos/{OWNER}/{REPO}");
    let (status, body) = api(
        reqwest::Method::POST,
        format!("{repo_api}/branches/protection"),
        &session,
        Some(serde_json::json!({ "branch_name": "release" })),
    )
    .await;
    assert_eq!(status, 201, "{body}");

    // Over git: the default branch and the protected one are refused, the
    // ordinary branch is deleted — with no pack sent, as git sends none.
    let pushed = {
        let work = work.clone();
        on_machine(move || {
            git(
                &work,
                OWNER,
                &["push", "origin", ":main", ":release", ":over-git"],
            )
        })
        .await
    };
    assert!(!pushed.success, "{}", pushed.output);
    assert!(
        pushed
            .output
            .contains("refusing to delete the current branch"),
        "{}",
        pushed.output
    );
    assert!(
        pushed
            .output
            .contains("protected branch 'release' cannot be deleted"),
        "{}",
        pushed.output
    );
    assert_eq!(
        ref_value(&bare, "refs/heads/over-git"),
        None,
        "{}",
        pushed.output
    );
    assert!(ref_value(&bare, "refs/heads/main").is_some());
    assert!(ref_value(&bare, "refs/heads/release").is_some());

    // Over the API: the same answers.
    for (branch, expected) in [("main", 409), ("release", 409), ("missing", 404)] {
        let (status, body) = api(
            reqwest::Method::DELETE,
            format!("{repo_api}/branches/{branch}"),
            &session,
            None,
        )
        .await;
        assert_eq!(status, expected, "{branch}: {body}");
    }
    let (status, body) = api(
        reqwest::Method::DELETE,
        format!("{repo_api}/branches/over-api"),
        &session,
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ref"], "refs/heads/over-api");
    assert_eq!(ref_value(&bare, "refs/heads/over-api"), None);

    // Creation: from a branch, a name that exists, a start that does not.
    let main_sha = ref_value(&bare, "refs/heads/main").unwrap();
    let (status, body) = api(
        reqwest::Method::POST,
        format!("{repo_api}/branches"),
        &session,
        Some(serde_json::json!({ "name": "feature/new", "from": "main" })),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(body["sha"], main_sha.as_str());
    assert_eq!(ref_value(&bare, "refs/heads/feature/new"), Some(main_sha));
    let (status, body) = api(
        reqwest::Method::POST,
        format!("{repo_api}/branches"),
        &session,
        Some(serde_json::json!({ "name": "feature/new" })),
    )
    .await;
    assert_eq!(status, 409, "{body}");
    let (status, body) = api(
        reqwest::Method::POST,
        format!("{repo_api}/branches"),
        &session,
        Some(serde_json::json!({ "name": "elsewhere", "from": "no-such-ref" })),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    // A creation the push rules refuse: a branch that may only be reached
    // through a pull request, which the owner is not exempt from.
    let (status, body) = api(
        reqwest::Method::POST,
        format!("{repo_api}/branches/protection"),
        &session,
        Some(serde_json::json!({ "branch_name": "guarded", "require_pr": true })),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let (status, body) = api(
        reqwest::Method::POST,
        format!("{repo_api}/branches"),
        &session,
        Some(serde_json::json!({ "name": "guarded" })),
    )
    .await;
    assert_eq!(status, 409, "{body}");
    assert!(
        body.to_string().contains("open a pull request instead"),
        "{body}"
    );
    assert_eq!(ref_value(&bare, "refs/heads/guarded"), None);

    // A slash-bearing name travels as one percent-encoded segment.
    let (status, body) = api(
        reqwest::Method::DELETE,
        format!("{repo_api}/branches/feature%2Fnew"),
        &session,
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(ref_value(&bare, "refs/heads/feature/new"), None);

    // Tags: deleted by the API, refused once a protection rule covers them.
    let (status, body) = api(
        reqwest::Method::DELETE,
        format!("{repo_api}/tags/old"),
        &session,
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(ref_value(&bare, "refs/tags/old"), None);
    let (status, body) = api(
        reqwest::Method::POST,
        format!("{repo_api}/tags/protection"),
        &session,
        Some(serde_json::json!({ "pattern": "v*" })),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let (status, body) = api(
        reqwest::Method::DELETE,
        format!("{repo_api}/tags/v1"),
        &session,
        None,
    )
    .await;
    assert_eq!(status, 409, "{body}");
    assert!(ref_value(&bare, "refs/tags/v1").is_some());
}

/// card_c9749ef51139: `protection` is a legal branch and tag name, but the
/// rule collections live at the literal `/branches/protection` and
/// `/tags/protection`, and a static segment wins over `{branch}` / `{tag}`.
/// The ref by that name must still be created and deleted through the API —
/// under the same rules as any other ref — while the rule collections keep
/// answering at those paths.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_ref_named_protection_is_deleted_through_the_api_like_any_other() {
    const OWNER: &str = "protname_owner";
    const REPO: &str = "protname";
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (session, _) = register_full(&base, OWNER, "protname_owner@example.com").await;
    let pat = pat_for(&base, &session).await;
    create_initialised_repo(&base, &session, REPO).await;
    let bare = repo_root.join(format!("{OWNER}/{REPO}.git"));
    let repo_api = format!("{base}/api/v1/repos/{OWNER}/{REPO}");

    // Created through the API, like any other branch, and before the tag: a new
    // branch may not take the name of one.
    let (status, body) = api(
        reqwest::Method::POST,
        format!("{repo_api}/branches"),
        &session,
        Some(serde_json::json!({ "name": "protection", "from": "main" })),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    assert!(ref_value(&bare, "refs/heads/protection").is_some());

    let root = tempfile::tempdir().unwrap();
    let root_path = root.path().to_path_buf();
    let base_for_git = base.clone();
    let pat_for_git = pat.clone();
    on_machine(move || {
        let work = checkout(&root_path, &base_for_git, OWNER, &pat_for_git, OWNER, REPO);
        commit(&work, OWNER, "topic.txt", "topic\n");
        git_ok(
            &work,
            OWNER,
            &["push", "-q", "origin", "HEAD:refs/tags/protection"],
        );
    })
    .await;

    // A rule covering it is honoured by the deletion, as for any branch …
    let (status, rule) = api(
        reqwest::Method::POST,
        format!("{repo_api}/branches/protection"),
        &session,
        Some(serde_json::json!({ "branch_name": "protection" })),
    )
    .await;
    assert_eq!(status, 201, "{rule}");
    let (status, body) = api(
        reqwest::Method::DELETE,
        format!("{repo_api}/branches/protection"),
        &session,
        None,
    )
    .await;
    assert_eq!(status, 409, "{body}");
    assert!(ref_value(&bare, "refs/heads/protection").is_some());

    // … and the rule collection still lists and deletes rules by id.
    let (status, rules) = api(
        reqwest::Method::GET,
        format!("{repo_api}/branches/protection"),
        &session,
        None,
    )
    .await;
    assert_eq!(status, 200, "{rules}");
    assert_eq!(rules.as_array().map(Vec::len), Some(1), "{rules}");
    let (status, body) = api(
        reqwest::Method::DELETE,
        format!("{repo_api}/branches/protection/{}", rule["id"]),
        &session,
        None,
    )
    .await;
    assert!(status == 200 || status == 204, "{status}: {body}");

    // Unprotected, the branch goes — through the path the router used to
    // answer with 405.
    let (status, body) = api(
        reqwest::Method::DELETE,
        format!("{repo_api}/branches/protection"),
        &session,
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ref"], "refs/heads/protection");
    assert_eq!(ref_value(&bare, "refs/heads/protection"), None);

    // The tag by that name: listed rules untouched, the tag deleted.
    let (status, body) = api(
        reqwest::Method::DELETE,
        format!("{repo_api}/tags/protection"),
        &session,
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ref"], "refs/tags/protection");
    assert_eq!(ref_value(&bare, "refs/tags/protection"), None);
    let (status, rules) = api(
        reqwest::Method::GET,
        format!("{repo_api}/tags/protection"),
        &session,
        None,
    )
    .await;
    assert_eq!(status, 200, "{rules}");
}

/// card_5364c569f431: a branch that open pull requests go into is deleted by no
/// door — neither the API, nor a push, nor the deleting half of a rename — and
/// a pull request is not opened again into a branch that is gone. What a fork
/// calls its own branches is the fork's business.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_branch_open_pull_requests_go_into_is_deleted_by_no_door() {
    const OWNER: &str = "basedel_owner";
    const FORKER: &str = "basedel_forker";
    const REPO: &str = "basedel";
    const REFUSAL: &str = "branch 'next' is the base of 1 open pull request(s)";
    let (base, db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (session, _) = register_full(&base, OWNER, "basedel_owner@example.com").await;
    let (forker, _) = register_full(&base, FORKER, "basedel_forker@example.com").await;
    let pat = pat_for(&base, &session).await;
    let repo_id = create_initialised_repo(&base, &session, REPO).await;
    // Anybody may fork it.
    let made_public = rg_db::ops::repo_ops::SettingsUpdate {
        is_private: Some(false),
        ..Default::default()
    };
    rg_db::ops::repo_ops::update_settings(&db, repo_id, &made_public)
        .await
        .unwrap();
    let bare = repo_root.join(format!("{OWNER}/{REPO}.git"));
    let root = tempfile::tempdir().unwrap();
    let root_path = root.path().to_path_buf();
    let base_for_git = base.clone();
    let work = on_machine(move || {
        let work = checkout(&root_path, &base_for_git, OWNER, &pat, OWNER, REPO);
        git_ok(
            &work,
            OWNER,
            &["push", "-q", "origin", "HEAD:refs/heads/next"],
        );
        commit(&work, OWNER, "topic.txt", "topic\n");
        git_ok(
            &work,
            OWNER,
            &["push", "-q", "origin", "HEAD:refs/heads/topic"],
        );
        work
    })
    .await;
    let repo_api = format!("{base}/api/v1/repos/{OWNER}/{REPO}");
    let fork_api = format!("{base}/api/v1/repos/{FORKER}/{REPO}");
    let (status, body) = api(
        reqwest::Method::POST,
        format!("{repo_api}/fork"),
        &forker,
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let (status, body) = api(
        reqwest::Method::POST,
        format!("{repo_api}/pulls"),
        &session,
        Some(serde_json::json!({ "title": "Topic", "head": "topic", "base": "next" })),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let pull = format!("{repo_api}/pulls/{}", body["number"]);

    let delete_next = |repo: &str, token: &str| {
        let (url, token) = (format!("{repo}/branches/next"), token.to_string());
        async move { api(reqwest::Method::DELETE, url, &token, None).await }
    };
    let (status, body) = delete_next(&repo_api, &session).await;
    assert_eq!(status, 409, "{body}");
    assert!(body.to_string().contains(REFUSAL), "{body}");
    // One command each: the branch renamed on the client, and nothing of the
    // push but the deletion refused.
    let pushed = on_machine(move || {
        git(
            &work,
            OWNER,
            &["push", "origin", "origin/next:refs/heads/renamed", ":next"],
        )
    })
    .await;
    assert!(!pushed.success, "{}", pushed.output);
    assert!(pushed.output.contains(REFUSAL), "{}", pushed.output);
    assert!(ref_value(&bare, "refs/heads/next").is_some());
    assert!(ref_value(&bare, "refs/heads/renamed").is_some());
    let (status, body) = delete_next(&fork_api, &forker).await;
    assert_eq!(status, 200, "a fork's branch of the same name: {body}");

    let state = |state: &str| {
        let (pull, session) = (pull.clone(), session.clone());
        let change = serde_json::json!({ "state": state });
        async move { api(reqwest::Method::PATCH, pull, &session, Some(change)).await }
    };
    let (status, body) = state("closed").await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = delete_next(&repo_api, &session).await;
    assert_eq!(status, 200, "nothing open goes into it: {body}");
    let (status, body) = state("open").await;
    assert_eq!(status, 409, "{body}");
    assert!(
        body.to_string().contains("base branch 'next' not found"),
        "{body}"
    );
    let (_, body) = api(reqwest::Method::GET, pull.clone(), &session, None).await;
    assert_eq!(body["state"], "closed", "{body}");
    let (status, body) = api(
        reqwest::Method::POST,
        format!("{repo_api}/branches"),
        &session,
        Some(serde_json::json!({ "name": "next", "from": "main" })),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let (status, body) = state("open").await;
    assert_eq!(status, 200, "{body}");
}
