//! A pull request that changes more paths than the server looks at
//! (card_a0ecc78d44d1). A few objects are enough for it: a directory may be in a
//! tree under many names.

use crate::common::{create_repo, register_full, spawn_test_app_with_db_and_repo_root};

#[allow(dead_code)]
mod repeated_tree {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/support/repeated_tree.rs"
    ));
}

const OWNER: &str = "many-paths";
const REPO: &str = "tree";

fn git(repo: &std::path::Path, args: &[&str]) -> String {
    let output = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .unwrap()
        .run(args, Some(repo))
        .unwrap();
    output.ensure_success().unwrap();
    output.stdout_str().trim().to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pull_request_of_too_many_paths_says_so_and_asks_every_code_owner() {
    let (base, db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (token, _) = register_full(&base, OWNER, "many-paths@example.com").await;
    register_full(&base, "elsewhere-owner", "elsewhere@example.com").await;
    create_repo(&base, &token, REPO).await;
    let client = reqwest::Client::new();
    let api = format!("{base}/api/v1/repos/{OWNER}/{REPO}");
    let shared = client
        .post(format!("{api}/collaborators"))
        .bearer_auth(&token)
        .json(&serde_json::json!({"username": "elsewhere-owner", "permission": "write"}))
        .send()
        .await
        .unwrap();
    assert!(shared.status().is_success(), "{}", shared.status());

    let bare = repo_root.join(OWNER).join(format!("{REPO}.git"));
    let repo = rg_git::repository::open(&bare).unwrap();
    let policy = repo
        .write_blob(b"elsewhere/** @elsewhere-owner\n")
        .unwrap()
        .detach();
    let file = |name: &str, kind: gix::objs::tree::EntryKind, oid| gix::objs::Tree {
        entries: vec![gix::objs::tree::Entry {
            mode: kind.into(),
            filename: name.into(),
            oid,
        }],
    };
    let docs = file("CODEOWNERS", gix::objs::tree::EntryKind::Blob, policy);
    let docs = repo.write_object(docs).unwrap().detach();
    let root = file(".github", gix::objs::tree::EntryKind::Tree, docs);
    let root = repo.write_object(root).unwrap().to_string();
    let main = git(
        &bare,
        &[
            "-c",
            "user.name=Tree test",
            "-c",
            "user.email=tree@example.invalid",
            "commit-tree",
            "-m",
            "policy",
            &root,
        ],
    );
    git(&bare, &["update-ref", "refs/heads/main", &main]);
    let main = gix::ObjectId::from_hex(main.as_bytes()).unwrap();
    let blob = repo.write_blob(b"x\n").unwrap().detach();
    let kind = gix::objs::tree::EntryKind::Blob;
    for (branch, more) in [
        ("large", repeated_tree::large_tree(&repo, blob)),
        ("endless", repeated_tree::repeated_tree(&repo, kind, blob)),
    ] {
        let head = repeated_tree::commit_with(&repo, main, more, false);
        git(
            &bare,
            &["update-ref", &format!("refs/heads/{branch}"), &head],
        );
    }

    // What the server knows about the changes, and whom it asked to review them.
    let open = |branch: &'static str| {
        let (client, api, token, db) = (&client, &api, &token, &db);
        async move {
            let opened = client
                .post(format!("{api}/pulls"))
                .bearer_auth(token)
                .json(&serde_json::json!({"title": branch, "head": branch, "base": "main"}))
                .send()
                .await
                .unwrap();
            assert_eq!(opened.status(), 201, "{branch}");
            let opened = opened.json::<serde_json::Value>().await.unwrap();
            let asked =
                rg_db::ops::pr_reviewer_request_ops::list_by_pr(db, opened["id"].as_i64().unwrap())
                    .await
                    .unwrap();
            let diff = client
                .get(format!("{api}/pulls/{}/diff", opened["number"]))
                .bearer_auth(token)
                .send()
                .await
                .unwrap();
            assert_eq!(diff.status(), 200, "{branch}");
            let diff = diff.json::<serde_json::Value>().await.unwrap();
            (asked.len(), diff)
        }
    };

    let (asked, diff) = open("large").await;
    assert_eq!(asked, 0, "none of the changed files has an owner");
    assert_eq!(diff["stats"]["files_changed"], 100_000);
    assert_eq!(diff["files_changed"][0]["additions"], 1);
    assert!(diff["files_changed"][0]["patch"].is_string());

    let (asked, diff) = open("endless").await;
    let counted = diff["stats"]["files_changed"].as_i64().unwrap();
    assert!(counted <= 200_000, "{counted} files were counted");
    assert_eq!(diff["stats"]["at_least"], true);
    assert_eq!(diff["files_complete"], false);
    assert_eq!(asked, 1, "a file nobody looked at may have an owner");
}
