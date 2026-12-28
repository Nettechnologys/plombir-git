//! card_e12b7adf3c85: a clone, a fetch and an archive are of the repository the request
//! was let in to, whatever has its name by the time they are read.

use std::path::{Path, PathBuf};

use reqwest::RequestBuilder;
use tokio::io::AsyncWriteExt as _;

use crate::common::{
    create_initialised_repo,
    name_swap::{OURS, THEIRS},
    register_full, spawn_test_app_with_db_and_repo_root,
};
use crate::read_in_place_tests::{call_it, mark, opened};

struct Server {
    base: String,
    db: rg_db::DatabaseConnection,
    root: PathBuf,
    session: String,
    ours: i64,
    theirs: i64,
    work: tempfile::TempDir,
}

fn git(args: &[&str], cwd: &Path) -> String {
    let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let ran = gateway.run_with_env(
        args,
        Some(cwd),
        &[
            ("GIT_AUTHOR_NAME", "alice"),
            ("GIT_AUTHOR_EMAIL", "alice@example.com"),
            ("GIT_COMMITTER_NAME", "alice"),
            ("GIT_COMMITTER_EMAIL", "alice@example.com"),
        ],
    );
    let ran = ran.unwrap();
    assert!(ran.success(), "git {args:?}: {}", ran.stderr_str());
    ran.stdout_str().trim().to_string()
}

impl Server {
    async fn new() -> Self {
        let (base, db, root) = spawn_test_app_with_db_and_repo_root().await;
        let (session, _) = register_full(&base, "alice", "alice@example.com").await;
        let ours = create_initialised_repo(&base, &session, "app").await;
        let theirs = create_initialised_repo(&base, &session, "other").await;
        let work = tempfile::tempdir().unwrap();
        let it = Self {
            base,
            db,
            root,
            session,
            ours,
            theirs,
            work,
        };
        mark(&it.at("app"), &it.work.path().join("app"), OURS);
        mark(&it.at("other"), &it.work.path().join("other"), THEIRS);
        it
    }

    fn at(&self, name: &str) -> PathBuf {
        self.root.join(format!("alice/{name}.git"))
    }

    fn tip(&self, name: &str) -> String {
        git(&["rev-parse", "HEAD"], &self.at(name))
    }

    /// `app` goes, and `other` has its name.
    async fn swap(&self) {
        std::fs::rename(self.at("app"), self.at("gone")).unwrap();
        call_it(&self.db, self.ours, "gone").await;
        std::fs::rename(self.at("other"), self.at("app")).unwrap();
        call_it(&self.db, self.theirs, "app").await;
    }

    async fn swap_back(&self) {
        std::fs::rename(self.at("app"), self.at("other")).unwrap();
        call_it(&self.db, self.theirs, "other").await;
        std::fs::rename(self.at("gone"), self.at("app")).unwrap();
        call_it(&self.db, self.ours, "app").await;
    }

    /// The answer to `request`, whose repository loses its name as soon as somebody has
    /// opened it to answer: that one waits for its HEAD.
    async fn answered_while_swapped(&self, request: RequestBuilder) -> (u16, Vec<u8>) {
        self.answered(request, true).await
    }

    /// The same with the directories alone, unless the rows know of it.
    async fn answered(&self, request: RequestBuilder, rows_know: bool) -> (u16, Vec<u8>) {
        let head = std::fs::read(self.at("app").join("HEAD")).unwrap();
        std::fs::remove_file(self.at("app").join("HEAD")).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(self.at("app").join("HEAD"))
            .status();
        assert!(made.expect("run mkfifo").success());
        let asked = tokio::spawn(request.send());
        let mut pipe = opened(&self.at("app").join("HEAD")).await;

        if rows_know {
            self.swap().await;
        } else {
            std::fs::rename(self.at("app"), self.at("gone")).unwrap();
            std::fs::rename(self.at("other"), self.at("app")).unwrap();
        }
        // Whoever opens it next need not wait.
        std::fs::write(self.at("gone").join("head"), &head).unwrap();
        std::fs::rename(self.at("gone").join("head"), self.at("gone").join("HEAD")).unwrap();
        pipe.write_all(&head).await.unwrap();
        drop(pipe);
        let answer = asked.await.unwrap().unwrap();
        let status = answer.status().as_u16();
        let said = answer.bytes().await.unwrap().to_vec();
        if rows_know {
            self.swap_back().await;
        } else {
            std::fs::rename(self.at("app"), self.at("other")).unwrap();
            std::fs::rename(self.at("gone"), self.at("app")).unwrap();
        }
        (status, said)
    }

    fn upload_pack(&self, version: u8, body: &str) -> RequestBuilder {
        let url = format!("{}/git/alice/app.git/git-upload-pack", self.base);
        reqwest::Client::new()
            .post(url)
            .bearer_auth(&self.session)
            .header("Content-Type", "application/x-git-upload-pack-request")
            .header("Git-Protocol", format!("version={version}"))
            .body(body.to_string())
    }
}

fn has(said: &[u8], what: &str) -> bool {
    said.windows(what.len()).any(|it| it == what.as_bytes())
}

fn line(text: &str) -> String {
    format!("{:04x}{text}\n", text.len() + 5)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_clone_is_of_the_repository_the_request_was_let_in_to() {
    let server = Server::new().await;
    let (ours, theirs) = (server.tip("app"), server.tip("other"));
    let refs = format!(
        "{}/git/alice/app.git/info/refs?service=git-upload-pack",
        server.base
    );
    let refs = reqwest::Client::new()
        .get(refs)
        .bearer_auth(&server.session);
    let ls_refs = format!("{}00010000", line("command=ls-refs"));
    let fetch = |tip: &str| {
        let arguments = [
            line("no-progress"),
            line(&format!("want {tip}")),
            line("done"),
        ];
        format!("{}0001{}0000", line("command=fetch"), arguments.concat())
    };
    let old_fetch = |tip: &str| format!("{}0000{}", line(&format!("want {tip}")), line("done"));

    for (what, request) in [
        ("the refs of protocol 0", refs),
        ("ls-refs", server.upload_pack(2, &ls_refs)),
    ] {
        let (status, said) = server.answered_while_swapped(request).await;
        let text = String::from_utf8_lossy(&said);
        assert_eq!(status, 200, "{what}: {text}");
        assert!(has(&said, &ours) && !has(&said, &theirs), "{what}: {text}");
    }
    for (what, version, wanted) in [
        ("fetch", 2, &fetch as &dyn Fn(&str) -> String),
        ("fetch of protocol 0", 0, &old_fetch),
    ] {
        let request = server.upload_pack(version, &wanted(&ours));
        let (status, said) = server.answered_while_swapped(request).await;
        let text = String::from_utf8_lossy(&said);
        assert!(
            status == 200 && has(&said, "PACK"),
            "{what}: {status} {text}"
        );
        let request = server.upload_pack(version, &wanted(&theirs));
        let (status, said) = server.answered_while_swapped(request).await;
        let text = String::from_utf8_lossy(&said);
        assert!(
            !has(&said, "PACK"),
            "{what} of a foreign commit: {status} {text}"
        );
    }
}

/// A rename moves the directory first and says so in the row last. Between the two a read
/// finds nothing, and is asked to come again: nothing is wrong with the storage.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_waits_for_a_rename_under_way() {
    use rg_core::operation_lock::{take, Subject};

    let server = Server::new().await;
    let get = |path: &str| {
        reqwest::Client::new()
            .get(format!("{}{path}", server.base))
            .bearer_auth(&server.session)
    };
    let ls_refs = format!("{}00010000", line("command=ls-refs"));
    let requests = || {
        [
            get("/git/alice/app.git/info/refs?service=git-upload-pack"),
            server.upload_pack(2, &ls_refs),
            get("/api/v1/repos/alice/app/raw/file"),
            get("/api/v1/repos/alice/app/archive/HEAD.zip"),
            get("/api/v1/repos/alice/app/branches"),
        ]
        .map(|request| tokio::spawn(request.send()))
    };
    let rename = take(&server.root, Subject::Repository(server.ours));
    let rename = rename.await.unwrap();
    std::fs::rename(server.at("app"), server.at("gone")).unwrap();
    for asked in requests() {
        let answer = asked.await.unwrap().unwrap();
        let url = answer.url().clone();
        assert_eq!(answer.status(), 503, "{url}");
        assert!(answer.headers().contains_key("retry-after"), "{url}");
        let said = answer.text().await.unwrap();
        assert!(said.contains("try again"), "{url}: {said}");
    }

    let asked = requests();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    call_it(&server.db, server.ours, "gone").await;
    drop(rename);
    for asked in asked {
        let answer = asked.await.unwrap().unwrap();
        assert_eq!(answer.status(), 404, "{}", answer.url());
    }
}

/// A file that is too large to hold is read by a git of its own, once it is known which
/// one it is. Both read the same repository.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_large_file_is_of_the_repository_it_was_found_in() {
    let server = Server::new().await;
    let work = server.work.path().join("app");
    let large: Vec<u8> = (0..6_u32 << 20).map(|i| (i % 251) as u8).collect();
    std::fs::write(work.join("large"), &large).unwrap();
    git(&["add", "."], &work);
    git(&["commit", "-q", "-m", "large"], &work);
    git(&["push", "-q", "origin", "HEAD"], &work);

    let request = reqwest::Client::new()
        .get(format!("{}/api/v1/repos/alice/app/raw/large", server.base))
        .bearer_auth(&server.session);
    let (status, said) = server.answered(request, false).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&said));
    assert!(said == large, "{} bytes of {}", said.len(), large.len());
}

/// What a runner is sent is the commit of its job, whatever has the name of the
/// repository by the time it is packed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_gets_its_workspace_from_the_repository_of_its_pipeline() {
    use rg_db::ops::{pipeline_ops, runner_ops};

    let server = Server::new().await;
    let db = &server.db;
    let runner = runner_ops::register_runner(db, None, server.ours, "one", "[]", None, None, None);
    let (runner, token) = runner.await.unwrap();
    let tip = server.tip("app");
    let pipeline =
        pipeline_ops::create_pipeline(db, server.ours, &tip, "refs/heads/main", "manual", None);
    let pipeline = pipeline.await.unwrap();
    let stage = pipeline_ops::create_stage(db, pipeline.id, "test", 0);
    let stage = stage.await.unwrap();
    let job = pipeline_ops::create_job(
        db, stage.id, "test", "true", None, None, None, None, None, None, false, None, None, None,
    );
    let job = job.await.unwrap();
    assert!(pipeline_ops::assign_job(db, job.id, runner.id)
        .await
        .unwrap());

    let request = reqwest::Client::new()
        .get(format!(
            "{}/api/v1/runners/{}/jobs/{}/workspace",
            server.base, runner.id, job.id
        ))
        .bearer_auth(token);
    let (status, said) = server.answered_while_swapped(request).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&said));
    assert!(has(&said, OURS) && !has(&said, THEIRS));
}

/// Who may not read a private repository hears nothing of its rename: they are answered as
/// they are about a repository that is not there, and as soon.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rename_of_a_private_repository_is_not_told_to_a_stranger() {
    use rg_core::operation_lock::{take, Subject};
    use sea_orm::{ActiveModelTrait as _, Set};
    use std::time::{Duration, Instant};

    let server = Server::new().await;
    rg_db::entities::repository::ActiveModel {
        id: Set(server.ours),
        is_private: Set(true),
        ..Default::default()
    }
    .update(&server.db)
    .await
    .unwrap();
    let (bob, _) = register_full(&server.base, "bob", "bob@example.com").await;
    let ls_refs = format!("{}00010000", line("command=ls-refs"));
    let http = reqwest::Client::new();
    let ask = |who: Option<&str>, repo: &str, path: &str| {
        let url = format!("{}{}", server.base, path.replace("REPO", repo));
        let request = if path.ends_with("git-upload-pack") && !path.contains('?') {
            http.post(url)
                .header("Content-Type", "application/x-git-upload-pack-request")
                .header("Git-Protocol", "version=2")
                .body(ls_refs.clone())
        } else {
            http.get(url)
        };
        let request = match who {
            Some(session) => request.bearer_auth(session),
            None => request,
        };
        let repo = repo.to_string();
        async move {
            let begun = Instant::now();
            let answer = request.send().await.unwrap();
            let status = answer.status().as_u16();
            let again = answer.headers().contains_key("retry-after");
            let mut said = answer.text().await.unwrap();
            let took = begun.elapsed();
            if let Ok(mut json) = serde_json::from_str::<serde_json::Value>(&said) {
                if let Some(error) = json["error"].as_object_mut() {
                    error.remove("request_id");
                }
                said = json.to_string();
            }
            ((status, again, said.replace(&repo, "REPO")), took)
        }
    };

    let rename = take(&server.root, Subject::Repository(server.ours));
    let _rename = rename.await.unwrap();
    std::fs::rename(server.at("app"), server.at("gone")).unwrap();
    for path in [
        "/api/v1/repos/alice/REPO/raw/mark.txt",
        "/api/v1/repos/alice/REPO/archive/HEAD.zip",
        "/api/v1/repos/alice/REPO/branches",
        "/api/v1/repos/alice/REPO/pulls/1/diff",
        "/api/v1/repos/alice/REPO/lfs/orphans",
        "/git/alice/REPO.git/info/refs?service=git-upload-pack",
        "/git/alice/REPO.git/info/refs?service=git-receive-pack",
        "/git/alice/REPO.git/git-upload-pack",
    ] {
        for who in [Some(bob.as_str()), None] {
            let (absent, _) = ask(who, "none", path).await;
            // A machine at work can be slow once. A wait is there each time.
            let mut soonest = Duration::MAX;
            for _ in 0..3 {
                let (told, took) = ask(who, "app", path).await;
                assert_eq!(told, absent, "{path}, signed in: {}", who.is_some());
                soonest = soonest.min(took);
            }
            assert!(soonest < Duration::from_secs(1), "{path}: {soonest:?}");
            let refused = if who.is_some() {
                &[404][..]
            } else {
                &[404, 401]
            };
            assert!(refused.contains(&absent.0), "{path}: {absent:?}");
        }
        let (told, _) = ask(Some(&server.session), "app", path).await;
        assert_eq!(told.0, 503, "{path}: {told:?}");
    }
}

/// What is left to read of an archive is read from where its beginning was.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_archive_goes_on_when_its_repository_is_renamed() {
    const FILES: usize = 60;
    let server = Server::new().await;
    let work = server.work.path().join("app");
    // Filled in, so that git is told where the objects are.
    std::fs::write(work.join(".gitattributes"), "version export-subst\n").unwrap();
    std::fs::write(work.join("version"), "$Format:%H$\n").unwrap();
    let mut noise = 1_u64;
    for i in 0..FILES {
        let file: Vec<u8> = std::iter::repeat_with(|| {
            noise ^= noise << 13;
            noise ^= noise >> 7;
            noise ^= noise << 17;
            noise as u8
        })
        .take(1 << 20)
        .collect();
        std::fs::write(work.join(format!("file-{i:02}")), file).unwrap();
    }
    git(&["add", "."], &work);
    git(&["commit", "-q", "-m", "large"], &work);
    git(&["push", "-q", "origin", "HEAD"], &work);

    let archive = format!("{}/api/v1/repos/alice/app/archive/HEAD.tar.gz", server.base);
    let request = reqwest::Client::new()
        .get(archive)
        .bearer_auth(&server.session);
    let mut answer = request.send().await.unwrap();
    assert_eq!(answer.status(), 200);
    let mut got = answer.chunk().await.unwrap().expect("a beginning").to_vec();
    server.swap().await;
    while let Some(part) = answer.chunk().await.expect("the archive goes on") {
        got.extend_from_slice(&part);
    }
    let into = tempfile::tempdir().unwrap();
    let path = into.path().join("got.tar.gz");
    std::fs::write(&path, got).unwrap();
    let listed = std::process::Command::new("tar")
        .args(["-tzf", path.to_str().unwrap()])
        .output()
        .unwrap();
    let listed = String::from_utf8(listed.stdout).unwrap();
    let files = listed.lines().filter(|line| line.contains("file-"));
    assert_eq!(files.count(), FILES, "{listed}");
    assert!(!listed.contains(THEIRS));
}
