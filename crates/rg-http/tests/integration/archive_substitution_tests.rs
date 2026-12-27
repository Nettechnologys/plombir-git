//! What `git archive` writes into the files that a commit marks `export-subst`
//! (card_74f1177fd892). A placeholder of a few bytes stands for the whole message
//! of the commit, and git puts each file together in memory.

use std::io::Read as _;

use crate::common::{create_repo, register_full, spawn_test_app_with_db_and_repo_root};
use gix::objs::tree::{Entry, EntryKind};

fn git(repo: &std::path::Path, args: &[&str]) -> String {
    let output = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .unwrap()
        .run(args, Some(repo))
        .unwrap();
    output.ensure_success().unwrap();
    output.stdout_str().trim().to_string()
}

/// Commit `files` as they are, none of them checked out or converted.
fn commit(bare: &std::path::Path, files: &[(&str, String)], message: &str) -> String {
    let repo = rg_git::repository::open(bare).unwrap();
    let mut entries: Vec<Entry> = files
        .iter()
        .map(|(name, content)| Entry {
            mode: EntryKind::Blob.into(),
            filename: (*name).into(),
            oid: repo.write_blob(content.as_bytes()).unwrap().detach(),
        })
        .collect();
    entries.sort();
    let tree = repo.write_object(gix::objs::Tree { entries }).unwrap();
    let said = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(said.path(), message).unwrap();
    git(
        bare,
        &[
            "-c",
            "user.name=Archiver",
            "-c",
            "user.email=archiver@example.invalid",
            "commit-tree",
            "-F",
            said.path().to_str().unwrap(),
            &tree.to_string(),
        ],
    )
}

/// The file `name` of the archive `tar`.
fn file_of(tar: impl std::io::Read, name: &str) -> String {
    let mut archive = tar::Archive::new(tar);
    let mut entry = archive
        .entries()
        .unwrap()
        .map(Result::unwrap)
        .find(|entry| entry.path().unwrap().to_str() == Some(name))
        .unwrap_or_else(|| panic!("no {name} in the archive"));
    let mut content = String::new();
    entry.read_to_string(&mut content).unwrap();
    content
}

#[tokio::test]
async fn an_archive_whose_placeholders_make_too_much_text_is_refused_before_it_begins() {
    const OWNER: &str = "subst-owner";
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (token, _) = register_full(&base, OWNER, "subst@example.com").await;
    create_repo(&base, &token, "subst").await;
    let bare = repo_root.join(OWNER).join("subst.git");
    let url = format!("{base}/api/v1/repos/{OWNER}/subst/archive");
    let long = "x\n".repeat(512 * 1024);
    let marked = |content: &str| {
        vec![
            (
                ".gitattributes",
                "[attr]stamped export-subst\nv* stamped\n".to_string(),
            ),
            ("other", content.to_string()),
            ("version", content.to_string()),
        ]
    };

    // The message many times over, and a short one that is indented.
    let indented = "$Format:%w(80,16000,16000)%B$";
    for (n, (content, message)) in [
        ("$Format:%B$\n".repeat(200), long.as_str()),
        (indented.repeat(40), &long[..4000]),
    ]
    .into_iter()
    .enumerate()
    {
        let sha = commit(&bare, &marked(&content), &format!("many\n\n{message}"));
        git(&bare, &["update-ref", "refs/heads/main", &sha]);
        for ext in ["zip", "tar.gz"] {
            let response = reqwest::Client::new()
                .get(format!("{url}/main.{ext}"))
                .bearer_auth(&token)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 413, "commit {n}, {ext}");
            let said = response.text().await.unwrap();
            assert!(said.contains("export-subst"), "{said}");
        }
    }

    // The same file unmarked is only a file, and a marked one is filled in.
    let files = [
        (".gitattributes", "version export-subst\n".to_string()),
        ("other", "$Format:%B$\n".repeat(200)),
        (
            "version",
            "$Format:%H$ $Format:%an <%ae>$ $Format:%s$".to_string(),
        ),
    ];
    let sha = commit(&bare, &files, &format!("honest\n\n{long}"));
    git(&bare, &["update-ref", "refs/heads/main", &sha]);
    let response = reqwest::Client::new()
        .get(format!("{url}/main.tar.gz"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let archive = response.bytes().await.unwrap();
    assert_eq!(
        file_of(flate2::read::GzDecoder::new(&archive[..]), "version"),
        format!("{sha} Archiver <archiver@example.invalid> honest")
    );
}

/// The embedded runner checks the commit out, and a checkout fills nothing in.
#[tokio::test]
async fn an_external_runner_gets_the_files_as_they_are_committed() {
    const OWNER: &str = "subst-runner";
    let (base, db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (token, _) = register_full(&base, OWNER, "subst-runner@example.com").await;
    create_repo(&base, &token, "subst").await;
    let repo_id = reqwest::Client::new()
        .get(format!("{base}/api/v1/repos/{OWNER}/subst"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap()["id"]
        .as_i64()
        .unwrap();
    let content = "$Format:%H$ $Format:%B$\n";
    let sha = commit(
        &repo_root.join(OWNER).join("subst.git"),
        &[
            (".gitattributes", "version export-subst\n".to_string()),
            ("version", content.to_string()),
        ],
        "a message",
    );

    use rg_db::ops::{pipeline_ops, runner_ops};
    let (runner, runner_token) =
        runner_ops::register_runner(&db, repo_id, "outside", "[]", None, None, None)
            .await
            .unwrap();
    let pipeline =
        pipeline_ops::create_pipeline(&db, repo_id, &sha, "refs/heads/main", "manual", None)
            .await
            .unwrap();
    let stage = pipeline_ops::create_stage(&db, pipeline.id, "test", 0)
        .await
        .unwrap();
    let job = pipeline_ops::create_job(
        &db, stage.id, "job", "true", None, None, None, None, None, None, false, None, None, None,
    )
    .await
    .unwrap();
    pipeline_ops::assign_job(&db, job.id, runner.id)
        .await
        .unwrap();

    let response = reqwest::Client::new()
        .get(format!(
            "{base}/api/v1/runners/{}/jobs/{}/workspace",
            runner.id, job.id
        ))
        .bearer_auth(&runner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let archive = response.bytes().await.unwrap();
    assert_eq!(file_of(&archive[..], "version"), content);
}
