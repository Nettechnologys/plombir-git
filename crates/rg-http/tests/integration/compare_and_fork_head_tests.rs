//! A pull request's head before and after it exists.
//!
//! * `GET /compare?base=&head=` previews what a pull request would bring — the
//!   commits and the diff — for a branch of the repository and for a branch of
//!   a fork (card_87f9b1c97489).
//! * A fork is a repository of its own. Reading its parent is no licence to see
//!   a private fork: the fork list, the comparison and the creation of a pull
//!   request all ask the fork's own read gate (card_bb2ef2307588).
//! * A fork's branch may be called as the base is, `main` into `main`: the two
//!   are told apart by their repositories (card_b7989368eeee).
//! * "Delete head branch after merge" removes the merged branch, and keeps one
//!   another open pull request still reads (card_2060696224ff).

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

async fn create_initialised_repo(base: &str, session: &str, name: &str, private: bool) {
    let (status, body) = api(
        reqwest::Method::POST,
        format!("{base}/api/v1/repos"),
        session,
        Some(serde_json::json!({
            "name": name, "is_private": private, "auto_init": true, "readme": "default"
        })),
    )
    .await;
    assert_eq!(status, 201, "{body}");
}

fn git_ok(cwd: &Path, who: &str, args: &[&str]) -> String {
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
    assert!(
        output.success(),
        "{who} ran git {args:?}: {}{}",
        output.stdout_str(),
        output.stderr_str()
    );
    output.stdout_str().trim().to_string()
}

/// Clone `owner/repo` as `who`, commit `files` on `branch`, new or not, and push it.
#[allow(clippy::too_many_arguments)]
async fn push_branch(
    root: PathBuf,
    base: String,
    who: &'static str,
    pat: String,
    owner: &'static str,
    repo: &'static str,
    branch: &'static str,
    files: &'static [&'static str],
) {
    tokio::task::spawn_blocking(move || {
        let address = base.trim_start_matches("http://");
        let url = format!("http://{who}:{pat}@{address}/git/{owner}/{repo}");
        let dir = format!("{who}-{owner}-{repo}-{}", branch.replace('/', "-"));
        git_ok(&root, who, &["clone", "-q", &url, &dir]);
        let work = root.join(dir);
        git_ok(&work, who, &["checkout", "-q", "-B", branch]);
        for file in files {
            std::fs::write(work.join(file), format!("{file}\n")).unwrap();
            git_ok(&work, who, &["add", file]);
            git_ok(&work, who, &["commit", "-q", "-m", file]);
        }
        git_ok(&work, who, &["push", "-q", "origin", branch]);
    })
    .await
    .expect("git task");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compare_previews_a_branch_and_a_fork_branch() {
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (alice, _) = register_full(&base, "cmp_alice", "cmp_alice@example.com").await;
    let (bob, _) = register_full(&base, "cmp_bob", "cmp_bob@example.com").await;
    let alice_pat = pat_for(&base, &alice).await;
    let bob_pat = pat_for(&base, &bob).await;
    create_initialised_repo(&base, &alice, "proj", false).await;
    let root = tempfile::tempdir().unwrap();
    push_branch(
        root.path().to_path_buf(),
        base.clone(),
        "cmp_alice",
        alice_pat,
        "cmp_alice",
        "proj",
        "feature",
        &["a.txt", "b.txt"],
    )
    .await;

    let compare =
        |head: &str| format!("{base}/api/v1/repos/cmp_alice/proj/compare?base=main&head={head}");
    let (status, body) = api(reqwest::Method::GET, compare("feature"), &bob, None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["total_commits"], 2, "{body}");
    assert_eq!(
        body["commits"][0]["message"], "a.txt",
        "oldest first: {body}"
    );
    assert_eq!(body["stats"]["files_changed"], 2, "{body}");
    assert!(body["merge_base_sha"]
        .as_str()
        .is_some_and(|sha| sha.len() == 40));

    // Two commits, by full and by abbreviated id, and a tag against a branch
    // (card_d2812a16f34e). The caller's spelling is echoed back.
    let first = body["commits"][0]["sha"].as_str().unwrap().to_string();
    let second = body["commits"][1]["sha"].as_str().unwrap().to_string();
    let by_ids = |base_rev: &str, head_rev: &str| {
        format!("{base}/api/v1/repos/cmp_alice/proj/compare?base={base_rev}&head={head_rev}")
    };
    for (base_rev, head_rev) in [
        (first.as_str(), second.as_str()),
        (&first[..7], &second[..9]),
    ] {
        let (status, body) =
            api(reqwest::Method::GET, by_ids(base_rev, head_rev), &bob, None).await;
        assert_eq!(status, 200, "{base_rev}...{head_rev}: {body}");
        assert_eq!(body["total_commits"], 1, "{body}");
        assert_eq!(body["commits"][0]["sha"], second.as_str(), "{body}");
        assert_eq!(body["files_changed"][0]["path"], "b.txt", "{body}");
        assert_eq!(body["merge_base_sha"], first.as_str(), "{body}");
        assert_eq!(body["base_branch"], base_rev, "{body}");
        assert_eq!(body["head_branch"], head_rev, "{body}");
    }
    let work = root.path().join("cmp_alice-cmp_alice-proj-feature");
    git_ok(&work, "cmp_alice", &["tag", "v1", &first]);
    git_ok(&work, "cmp_alice", &["push", "-q", "origin", "v1"]);
    let (status, body) = api(reqwest::Method::GET, by_ids("v1", "feature"), &bob, None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["total_commits"], 1, "{body}");
    assert_eq!(body["commits"][0]["sha"], second.as_str(), "{body}");
    for (base_rev, head_rev) in [("deadbeef", "feature"), ("main", "0000000000")] {
        let (status, body) =
            api(reqwest::Method::GET, by_ids(base_rev, head_rev), &bob, None).await;
        assert_eq!(status, 400, "{base_rev}...{head_rev}: {body}");
        assert!(
            body.to_string().contains("does not exist"),
            "{base_rev}...{head_rev}: {body}"
        );
    }

    let (status, body) = api(
        reqwest::Method::POST,
        format!("{base}/api/v1/repos/cmp_alice/proj/fork"),
        &bob,
        Some(serde_json::json!({})),
    )
    .await;
    assert!(status == 201 || status == 200, "{status}: {body}");
    push_branch(
        root.path().to_path_buf(),
        base.clone(),
        "cmp_bob",
        bob_pat.clone(),
        "cmp_bob",
        "proj",
        "fork-feature",
        &["c.txt"],
    )
    .await;
    let fork_compare = compare("cmp_bob:fork-feature");
    let cold_start = std::time::Instant::now();
    let (status, body) = api(reqwest::Method::GET, fork_compare.clone(), &alice, None).await;
    let cold_elapsed = cold_start.elapsed();
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["total_commits"], 1, "{body}");
    assert_eq!(body["files_changed"][0]["path"], "c.txt", "{body}");

    // Fetch writes FETCH_HEAD. Replacing it with a marker after the cold
    // request makes a repeated fetch observable without timing assumptions.
    let fetch_head = repo_root.join("cmp_alice/proj.git/FETCH_HEAD");
    assert!(fetch_head.exists(), "the cold fork comparison must fetch");
    std::fs::write(&fetch_head, "warm-cache-marker\n").unwrap();
    let warm_start = std::time::Instant::now();
    let (status, warm_body) = api(reqwest::Method::GET, fork_compare.clone(), &alice, None).await;
    let warm_elapsed = warm_start.elapsed();
    assert_eq!(status, 200, "{warm_body}");
    assert_eq!(warm_body, body);
    assert_eq!(
        std::fs::read_to_string(&fetch_head).unwrap(),
        "warm-cache-marker\n"
    );
    eprintln!("fork compare cold={cold_elapsed:?} warm={warm_elapsed:?}; fetches=1/0");

    // A fast-forward push changes the head SHA, so the next GET must fetch
    // again and return the new commit. Deletion must keep the existing 400.
    let work = root.path().join("cmp_bob-cmp_bob-proj-fork-feature");
    std::fs::write(work.join("d.txt"), "d.txt\n").unwrap();
    git_ok(&work, "cmp_bob", &["add", "d.txt"]);
    git_ok(&work, "cmp_bob", &["commit", "-q", "-m", "d.txt"]);
    git_ok(&work, "cmp_bob", &["push", "-q", "origin", "fork-feature"]);
    let (status, updated) = api(reqwest::Method::GET, fork_compare.clone(), &alice, None).await;
    assert_eq!(status, 200, "{updated}");
    assert_eq!(updated["total_commits"], 2, "{updated}");
    assert_ne!(updated, body);
    assert_ne!(
        std::fs::read_to_string(&fetch_head).unwrap(),
        "warm-cache-marker\n"
    );
    git_ok(
        &work,
        "cmp_bob",
        &["push", "-q", "origin", "--delete", "fork-feature"],
    );
    let (status, missing) = api(reqwest::Method::GET, fork_compare, &alice, None).await;
    assert_eq!(status, 400, "{missing}");

    for head in ["no-such-branch", "cmp_bob:no-such-branch", "nobody:feature"] {
        let (status, body) = api(reqwest::Method::GET, compare(head), &alice, None).await;
        assert_eq!(status, 400, "{head}: {body}");
    }
}

/// card_bb2ef2307588: a collaborator of a private parent is not a reader of
/// somebody else's private fork of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_private_fork_stays_private_to_readers_of_its_parent() {
    let (base, _db, _repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (carol, _) = register_full(&base, "pf_carol", "pf_carol@example.com").await;
    let (dave, _) = register_full(&base, "pf_dave", "pf_dave@example.com").await;
    let (erin, _) = register_full(&base, "pf_erin", "pf_erin@example.com").await;
    let erin_pat = pat_for(&base, &erin).await;
    create_initialised_repo(&base, &carol, "secret", true).await;
    for (who, permission) in [("pf_dave", "read"), ("pf_erin", "write")] {
        let (status, body) = api(
            reqwest::Method::POST,
            format!("{base}/api/v1/repos/pf_carol/secret/collaborators"),
            &carol,
            Some(serde_json::json!({ "username": who, "permission": permission })),
        )
        .await;
        assert!(status == 201 || status == 200, "{who}: {status} {body}");
    }
    let (status, body) = api(
        reqwest::Method::POST,
        format!("{base}/api/v1/repos/pf_carol/secret/fork"),
        &erin,
        Some(serde_json::json!({})),
    )
    .await;
    assert!(status == 201 || status == 200, "{status}: {body}");
    let root = tempfile::tempdir().unwrap();
    push_branch(
        root.path().to_path_buf(),
        base.clone(),
        "pf_erin",
        erin_pat,
        "pf_erin",
        "secret",
        "hidden",
        &["private.txt"],
    )
    .await;

    // The fork's owner sees it; the parent's reader does not.
    let forks = format!("{base}/api/v1/repos/pf_carol/secret/forks");
    let (status, body) = api(reqwest::Method::GET, forks.clone(), &erin, None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["pagination"]["total"], 1, "{body}");
    let (status, body) = api(reqwest::Method::GET, forks, &dave, None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["pagination"]["total"], 0,
        "the parent's reader was shown a private fork: {body}"
    );

    let (status, body) = api(
        reqwest::Method::GET,
        format!("{base}/api/v1/repos/pf_carol/secret/compare?base=main&head=pf_erin:hidden"),
        &dave,
        None,
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert!(!body.to_string().contains("private.txt"), "{body}");

    let (status, body) = api(
        reqwest::Method::POST,
        format!("{base}/api/v1/repos/pf_carol/secret/pulls"),
        &dave,
        Some(serde_json::json!({ "title": "t", "head": "pf_erin:hidden", "base": "main" })),
    )
    .await;
    assert_eq!(
        status, 400,
        "a pull request was opened off an unreadable fork: {body}"
    );

    // The fork's owner may still compare and open the pull request.
    let (status, body) = api(
        reqwest::Method::GET,
        format!("{base}/api/v1/repos/pf_carol/secret/compare?base=main&head=pf_erin:hidden"),
        &erin,
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    // Who reads the pull request is told what fork it is from only if they may
    // read the fork.
    let pulls = format!("{base}/api/v1/repos/pf_carol/secret/pulls");
    let (status, body) = api(
        reqwest::Method::POST,
        pulls.clone(),
        &erin,
        Some(serde_json::json!({ "title": "t", "head": "pf_erin:hidden", "base": "main" })),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(body["head_repository"], "pf_erin/secret", "{body}");
    for (who, named) in [(&erin, Some("pf_erin/secret")), (&dave, None)] {
        for url in [format!("{pulls}/1"), pulls.clone()] {
            let (status, body) = api(reqwest::Method::GET, url, who, None).await;
            assert_eq!(status, 200, "{body}");
            let shown = body.get("data").map_or(&body, |list| &list[0]);
            assert_eq!(shown["head_branch"], "hidden", "{body}");
            assert_eq!(shown["head_repository"].as_str(), named, "{body}");
        }
    }
    // The owner's successful comparison now warms the cache. It must not
    // let a reader of the parent see a private fork through that cache.
    let (status, body) = api(
        reqwest::Method::GET,
        format!("{base}/api/v1/repos/pf_carol/secret/compare?base=main&head=pf_erin:hidden"),
        &dave,
        None,
    )
    .await;
    assert_eq!(status, 400, "{body}");
}

/// card_2060696224ff: the merge form's "delete head branch" removes the merged
/// branch — and keeps one another open pull request still reads.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_deletes_its_head_branch_only_when_nothing_else_reads_it() {
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (owner, _) = register_full(&base, "dh_owner", "dh_owner@example.com").await;
    let pat = pat_for(&base, &owner).await;
    create_initialised_repo(&base, &owner, "proj", false).await;
    let root = tempfile::tempdir().unwrap();
    push_branch(
        root.path().to_path_buf(),
        base.clone(),
        "dh_owner",
        pat.clone(),
        "dh_owner",
        "proj",
        "solo",
        &["solo.txt"],
    )
    .await;
    push_branch(
        root.path().to_path_buf(),
        base.clone(),
        "dh_owner",
        pat,
        "dh_owner",
        "proj",
        "shared",
        &["shared.txt"],
    )
    .await;
    let pulls = format!("{base}/api/v1/repos/dh_owner/proj/pulls");
    for (head, base_branch) in [("solo", "main"), ("shared", "main"), ("shared", "solo")] {
        let (status, body) = api(
            reqwest::Method::POST,
            pulls.clone(),
            &owner,
            Some(serde_json::json!({ "title": head, "head": head, "base": base_branch })),
        )
        .await;
        assert_eq!(status, 201, "{body}");
    }
    let bare = repo_root.join("dh_owner/proj.git");
    let exists = |branch: &str| {
        rg_git::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(
                &[
                    "rev-parse",
                    "--verify",
                    "-q",
                    &format!("refs/heads/{branch}"),
                ],
                Some(&bare),
            )
            .unwrap()
            .success()
    };

    let head = crate::common::head_of(&format!("{pulls}/1"), &owner).await;
    let (status, body) = api(
        reqwest::Method::POST,
        format!("{pulls}/1/merge"),
        &owner,
        Some(serde_json::json!({
            "strategy": "merge", "head_sha": head, "delete_head_branch": false,
        })),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.get("head_branch_deleted").is_none(), "{body}");
    assert!(exists("solo"), "the branch went without being asked");

    let head = crate::common::head_of(&format!("{pulls}/2"), &owner).await;
    let (status, body) = api(
        reqwest::Method::POST,
        format!("{pulls}/2/merge"),
        &owner,
        Some(serde_json::json!({
            "strategy": "merge", "head_sha": head, "delete_head_branch": true,
        })),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["head_branch_deleted"], false, "{body}");
    assert!(
        body["head_branch_kept"]
            .as_str()
            .is_some_and(|reason| reason.contains("other open pull request")),
        "{body}"
    );
    assert!(exists("shared"));

    let head = crate::common::head_of(&format!("{pulls}/3"), &owner).await;
    let (status, body) = api(
        reqwest::Method::POST,
        format!("{pulls}/3/merge"),
        &owner,
        Some(serde_json::json!({
            "strategy": "merge", "head_sha": head, "delete_head_branch": true,
        })),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["head_branch_deleted"], true, "{body}");
    assert!(!exists("shared"), "the merged head branch is still there");
}

/// card_4b11c1e21c94: of two pull requests on top of each other the lower one is
/// merged first, and its branch is what the upper one goes into.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_keeps_a_head_branch_that_another_pull_request_goes_into() {
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (owner, _) = register_full(&base, "st_owner", "st_owner@example.com").await;
    let pat = pat_for(&base, &owner).await;
    create_initialised_repo(&base, &owner, "proj", false).await;
    let root = tempfile::tempdir().unwrap();
    for (branch, files) in [("lower", &["lower.txt"][..]), ("upper", &["upper.txt"][..])] {
        push_branch(
            root.path().to_path_buf(),
            base.clone(),
            "st_owner",
            pat.clone(),
            "st_owner",
            "proj",
            branch,
            files,
        )
        .await;
    }
    let pulls = format!("{base}/api/v1/repos/st_owner/proj/pulls");
    for (head, base_branch) in [("lower", "main"), ("upper", "lower")] {
        let (status, body) = api(
            reqwest::Method::POST,
            pulls.clone(),
            &owner,
            Some(serde_json::json!({ "title": head, "head": head, "base": base_branch })),
        )
        .await;
        assert_eq!(status, 201, "{body}");
    }
    let merge = |number: i64| {
        let (pull, owner) = (format!("{pulls}/{number}"), owner.clone());
        async move {
            let head = crate::common::head_of(&pull, &owner).await;
            api(
                reqwest::Method::POST,
                format!("{pull}/merge"),
                &owner,
                Some(serde_json::json!({
                    "strategy": "merge", "head_sha": head, "delete_head_branch": true,
                })),
            )
            .await
        }
    };

    let (status, body) = merge(1).await;

    assert_eq!(status, 200, "{body}");
    assert_eq!(body["head_branch_deleted"], false, "{body}");
    assert!(
        body["head_branch_kept"]
            .as_str()
            .is_some_and(|reason| reason.contains("base of 1 open pull request")),
        "{body}"
    );
    assert!(repo_root
        .join("st_owner/proj.git/refs/heads/lower")
        .exists());
    let (status, body) = api(
        reqwest::Method::GET,
        format!("{pulls}/2/diff"),
        &owner,
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = merge(2).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["head_branch_deleted"], true, "the control: {body}");
}

/// card_b7989368eeee: `main` of a fork goes into `main` of what it was forked
/// from, and each of the two stays what it is: a push to the base does not move
/// the head, and what is deleted after the merge is the branch of the fork.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fork_proposes_its_main_for_the_main_it_was_forked_from() {
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (alice, _) = register_full(&base, "mm_alice", "mm_alice@example.com").await;
    let (bob, _) = register_full(&base, "mm_bob", "mm_bob@example.com").await;
    let alice_pat = pat_for(&base, &alice).await;
    let bob_pat = pat_for(&base, &bob).await;
    create_initialised_repo(&base, &alice, "proj", false).await;
    let root = tempfile::tempdir().unwrap();
    let repo = format!("{base}/api/v1/repos/mm_alice/proj");
    let fork = format!("{base}/api/v1/repos/mm_bob/proj");
    let post = |url: String, token: &str, body: serde_json::Value| {
        let token = token.to_string();
        async move { api(reqwest::Method::POST, url, &token, Some(body)).await }
    };
    let get = |url: String| {
        let alice = alice.clone();
        async move { api(reqwest::Method::GET, url, &alice, None).await.1 }
    };
    let tip = |repo: &str, branch: &str| {
        let output = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(
                &[
                    "rev-parse",
                    "-q",
                    "--verify",
                    &format!("refs/heads/{branch}"),
                ],
                Some(&repo_root.join(repo)),
            )
            .unwrap();
        output
            .success()
            .then(|| output.stdout_str().trim().to_string())
    };

    let (status, body) = post(
        format!("{repo}/collaborators"),
        &alice,
        serde_json::json!({ "username": "mm_bob", "permission": "write" }),
    )
    .await;
    assert!(status == 201 || status == 200, "{status}: {body}");
    let (status, body) = post(format!("{repo}/fork"), &bob, serde_json::json!({})).await;
    assert!(status == 201 || status == 200, "{status}: {body}");
    let push = |who: &'static str, branch: &'static str, files: &'static [&'static str]| {
        let pat = if who == "mm_bob" {
            &bob_pat
        } else {
            &alice_pat
        };
        push_branch(
            root.path().to_path_buf(),
            base.clone(),
            who,
            pat.clone(),
            who,
            "proj",
            branch,
            files,
        )
    };
    push("mm_bob", "main", &["fork.txt"]).await;
    push("mm_alice", "watched", &["watched.txt"]).await;

    // Within one repository the two are the same branch, however it is spelt.
    let pulls = format!("{repo}/pulls");
    for head in ["main", "mm_alice:main"] {
        let body = serde_json::json!({ "title": "t", "head": head, "base": "main" });
        let (status, body) = post(pulls.clone(), &alice, body).await;
        assert_eq!(status, 400, "{head}: {body}");
    }
    for head in ["mm_bob:main", "watched"] {
        let body = serde_json::json!({ "title": head, "head": head, "base": "main" });
        let (status, body) = post(pulls.clone(), &bob, body).await;
        assert_eq!(status, 201, "{head}: {body}");
    }
    let opened = get(format!("{pulls}/1")).await;
    assert_eq!(opened["head_branch"], "main", "{opened}");
    assert_eq!(opened["head_repository"], "mm_bob/proj", "{opened}");
    // A token for the base alone does not reach the fork, public as it is.
    let (status, issued) = post(
        format!("{base}/api/v1/users/tokens"),
        &alice,
        serde_json::json!({
            "name": "base only", "scopes": "repo", "repositories": ["mm_alice/proj"],
        }),
    )
    .await;
    assert_eq!(status, 201, "{issued}");
    let confined = issued["token"].as_str().unwrap();
    let (status, shown) = api(reqwest::Method::GET, format!("{pulls}/1"), confined, None).await;
    assert_eq!(status, 200, "{shown}");
    assert_eq!(shown["head_branch"], "main", "{shown}");
    assert_eq!(shown["head_repository"].as_str(), None, "{shown}");
    let head = tip("mm_bob/proj.git", "main").unwrap();
    assert_eq!(opened["head_sha"], head.as_str(), "{opened}");
    let diff = get(format!("{pulls}/1/diff")).await;
    assert_eq!(diff["stats"]["files_changed"], 1, "{diff}");
    assert_eq!(diff["files_changed"][0]["path"], "fork.txt", "{diff}");

    let head_becomes = |number: i64, wanted: String| {
        let url = format!("{pulls}/{number}");
        let get = &get;
        async move {
            for _ in 0..600 {
                if get(url.clone()).await["head_sha"] == wanted.as_str() {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            panic!("the head of #{number} never became {wanted}");
        }
    };
    // One push of both: what follows it goes through its branches in turn, so
    // that once #2 has its new head, `main` has been seen to.
    let work = root.path().join("mm_alice-mm_alice-proj-watched");
    git_ok(&work, "mm_alice", &["checkout", "-q", "main"]);
    std::fs::write(work.join("base.txt"), "base\n").unwrap();
    git_ok(&work, "mm_alice", &["add", "base.txt"]);
    git_ok(&work, "mm_alice", &["commit", "-q", "-m", "base"]);
    git_ok(&work, "mm_alice", &["checkout", "-q", "watched"]);
    git_ok(
        &work,
        "mm_alice",
        &["commit", "-q", "--allow-empty", "-m", "more"],
    );
    git_ok(
        &work,
        "mm_alice",
        &["push", "-q", "origin", "main", "watched"],
    );
    head_becomes(2, tip("mm_alice/proj.git", "watched").unwrap()).await;
    let after_push = get(format!("{pulls}/1")).await;
    assert_eq!(after_push["head_sha"], head.as_str(), "{after_push}");
    assert_eq!(after_push["state"], "open", "{after_push}");
    let diff = get(format!("{pulls}/1/diff")).await;
    assert_eq!(diff["files_changed"][0]["path"], "fork.txt", "{diff}");
    assert_eq!(diff["stats"]["files_changed"], 1, "{diff}");

    // The fork's own `main` is what moves it.
    let fork_work = root.path().join("mm_bob-mm_bob-proj-main");
    std::fs::write(fork_work.join("more.txt"), "more\n").unwrap();
    git_ok(&fork_work, "mm_bob", &["add", "more.txt"]);
    git_ok(&fork_work, "mm_bob", &["commit", "-q", "-m", "more"]);
    git_ok(
        &fork_work,
        "mm_bob",
        &["push", "-q", "origin", "main", "main:refs/heads/dev"],
    );
    let head = tip("mm_bob/proj.git", "main").unwrap();
    head_becomes(1, head.clone()).await;

    // Another branch is what the fork opens with, so that its `main` may go.
    let (status, body) = api(
        reqwest::Method::PATCH,
        fork,
        &bob,
        Some(serde_json::json!({ "default_branch": "dev" })),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let base_tip = tip("mm_alice/proj.git", "main").unwrap();
    let (status, merged) = post(
        format!("{pulls}/1/merge"),
        &bob,
        serde_json::json!({ "strategy": "merge", "head_sha": head, "delete_head_branch": true }),
    )
    .await;
    assert_eq!(status, 200, "{merged}");
    assert_eq!(merged["head_branch_deleted"], true, "{merged}");
    assert_eq!(tip("mm_bob/proj.git", "main"), None);
    assert_eq!(tip("mm_bob/proj.git", "dev"), Some(head.clone()));
    let merge_commit = tip("mm_alice/proj.git", "main").expect("the base keeps its main");
    let parents = git_ok(
        &repo_root.join("mm_alice/proj.git"),
        "mm_alice",
        &["show", "-s", "--format=%P", &merge_commit],
    );
    assert_eq!(parents, format!("{base_tip} {head}"));
}
