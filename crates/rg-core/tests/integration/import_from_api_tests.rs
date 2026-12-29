//! Whole imports from a source that is not there: a local server answers the
//! API calls and serves the source's Git repository as plain files, which `git
//! clone` reads over HTTP as well (card_60559aae16ba, card_e0da85bcaa76).

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter, Set,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use rg_core::import::service::{run_import, start_import, ImportStats, ImportTarget};
use rg_core::import::trust::{ImportTransportPolicy, TrustedImportOrigins};
use rg_db::entities::{
    import_task, issue, issue_comment, label, milestone, pr_review, pull_request, release,
    release_asset, repository,
};

fn git(cwd: &Path, args: &[&str]) -> String {
    let output = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .expect("git gateway")
        .run(args, Some(cwd))
        .expect("run git");
    output.ensure_success().expect("git command succeeds");
    output.stdout_str().trim().to_string()
}

/// One answer of the source's API: a status line, extra headers and a body.
type Answer = (&'static str, String, String);

/// The source an import is pointed at.
struct Source {
    origin: String,
    directory: tempfile::TempDir,
    answers: Arc<Mutex<HashMap<String, Answer>>>,
    /// What a path is answered first, one answer a time.
    refusals: Refusals,
    asked: Arc<Mutex<Vec<String>>>,
    disables: Arc<Mutex<Option<Disables>>>,
}

type Refusals = Arc<Mutex<HashMap<String, VecDeque<Answer>>>>;

/// An account that is disabled while the source answers for `path`: what the
/// import reads there, it reads for nobody.
#[derive(Clone)]
struct Disables {
    path: String,
    db: DatabaseConnection,
    account: i64,
}

impl Source {
    async fn start() -> Self {
        let directory = tempfile::tempdir().expect("source directory");
        let work = directory.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(directory.path().join("team")).unwrap();
        git(
            directory.path(),
            &["init", "-q", "--bare", "-b", "main", "team/widgets"],
        );
        git(&work, &["init", "-q", "-b", "main"]);
        git(&work, &["config", "user.name", "Source fixture"]);
        git(&work, &["config", "user.email", "source@example.invalid"]);
        git(&work, &["config", "commit.gpgsign", "false"]);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the source");
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let source = Self {
            origin,
            directory,
            answers: Arc::default(),
            refusals: Arc::default(),
            asked: Arc::default(),
            disables: Arc::default(),
        };
        let (answers, asked) = (source.answers.clone(), source.asked.clone());
        let (refusals, disables) = (source.refusals.clone(), source.disables.clone());
        let files = source.directory.path().to_path_buf();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(answer_one(
                    stream,
                    files.clone(),
                    answers.clone(),
                    refusals.clone(),
                    asked.clone(),
                    disables.clone(),
                ));
            }
        });
        source.commit("README.md", "the source\n", "refs/heads/main");
        source.is_repository(1);
        source
    }

    /// Commit `text` as `file` on top of `main` and push it to `refname` of the
    /// source's repository; `refs/heads/main` moves the branch itself.
    fn commit(&self, file: &str, text: &str, refname: &str) -> String {
        let work = self.directory.path().join("work");
        if refname != "refs/heads/main" {
            git(&work, &["checkout", "-q", "--detach", "main"]);
        }
        std::fs::write(work.join(file), text).unwrap();
        git(&work, &["add", "."]);
        git(&work, &["commit", "-qm", file]);
        git(
            &work,
            &["push", "-q", "../team/widgets", &format!("+HEAD:{refname}")],
        );
        let sha = git(&work, &["rev-parse", "HEAD"]);
        git(&work, &["checkout", "-q", "main"]);
        git(
            &self.directory.path().join("team/widgets"),
            &["update-server-info"],
        );
        sha
    }

    /// Have every API say that the repository at this address is number `id`.
    fn is_repository(&self, id: i64) {
        self.list(GITHUB, a_repository(id, "team"));
        self.list(GITEA, a_repository(id, "team"));
        self.list(
            GITLAB,
            serde_json::json!({
                "id": id, "name": "widgets", "path": "widgets",
                "path_with_namespace": "team/widgets", "description": null,
                "visibility": "public", "default_branch": "main", "web_url": "",
                "http_url_to_repo": format!("{}/team/widgets", self.origin),
                "owner": null,
                "namespace": {"id": 1, "name": "team", "path": "team", "kind": "group"}
            }),
        );
    }

    /// The tip of the source's `main`.
    fn main(&self) -> String {
        git(&self.directory.path().join("work"), &["rev-parse", "main"])
    }

    fn answer(&self, path: &str, answer: Answer) {
        self.answers
            .lock()
            .unwrap()
            .insert(path.to_string(), answer);
    }

    /// Answer `path` with `body`, all of it on one page.
    fn list(&self, path: &str, body: serde_json::Value) {
        self.answer(path, ("200 OK", String::new(), body.to_string()));
    }

    /// Refuse the next request for `path` for being one too many, with
    /// `headers`.
    fn refuse_once(&self, path: &str, status: &'static str, headers: &str) {
        let body = r#"{"message":"You have exceeded a secondary rate limit"}"#.to_string();
        self.refusals
            .lock()
            .unwrap()
            .entry(path.to_string())
            .or_default()
            .push_back((status, headers.to_string(), body));
    }

    /// Give `content` as an LFS object, and answer the pointer to it.
    fn serve_lfs(&self, content: &str) -> String {
        use sha2::Digest as _;
        let (oid, size) = (hex::encode(sha2::Sha256::digest(content)), content.len());
        std::fs::write(self.directory.path().join("texture"), content).unwrap();
        self.list(
            LFS_BATCH,
            serde_json::json!({"transfer": "basic", "objects": [{
                "oid": oid, "size": size,
                "actions": {"download": {"href": format!("{}/texture", self.origin)}}
            }]}),
        );
        format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {size}\n")
    }

    /// The paths asked for since the last call.
    fn take_asked(&self) -> Vec<String> {
        std::mem::take(&mut *self.asked.lock().unwrap())
    }
}

/// Answer what was set for the path, else the file of that name, else — for a
/// list of the API nobody set — an empty list.
async fn answer_one(
    mut stream: tokio::net::TcpStream,
    files: PathBuf,
    answers: Arc<Mutex<HashMap<String, Answer>>>,
    refusals: Refusals,
    asked: Arc<Mutex<Vec<String>>>,
    disables: Arc<Mutex<Option<Disables>>>,
) {
    let mut head = Vec::new();
    let mut buffer = [0_u8; 4096];
    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut buffer).await {
            Ok(read) if read > 0 => head.extend_from_slice(&buffer[..read]),
            _ => return,
        }
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let target = head.split_whitespace().nth(1).unwrap_or_default();
    let path = target.split('?').next().unwrap_or_default().to_string();
    asked.lock().unwrap().push(path.clone());
    let disabled = disables.lock().unwrap().clone();
    if let Some(Disables { db, account, .. }) = disabled.filter(|it| it.path == path) {
        rg_db::ops::user_ops::update_by_id(&db, account, None, None, None, Some(false))
            .await
            .expect("disable the importer");
    }

    let refusal = refusals
        .lock()
        .unwrap()
        .get_mut(&path)
        .and_then(VecDeque::pop_front);
    let set = refusal.or_else(|| answers.lock().unwrap().get(&path).cloned());
    let (status, headers, body) = match set {
        Some((status, headers, body)) => (status, headers, body.into_bytes()),
        None if path.starts_with("/api/") => ("200 OK", String::new(), b"[]".to_vec()),
        None => match std::fs::read(files.join(path.trim_start_matches('/'))) {
            Ok(bytes) => ("200 OK", String::new(), bytes),
            Err(_) => ("404 Not Found", String::new(), Vec::new()),
        },
    };
    let mut answer = format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    answer.extend_from_slice(&body);
    stream.write_all(&answer).await.ok();
    stream.shutdown().await.ok();
}

/// This server, as far as an import needs it.
struct Target {
    directory: tempfile::TempDir,
    db: DatabaseConnection,
    importer: i64,
}

impl Target {
    async fn new() -> Self {
        let directory = tempfile::tempdir().expect("target directory");
        let db = crate::common::migrated_sqlite(&directory.path().join("import.db"), 2).await;
        let importer = rg_db::ops::user_ops::create_user(
            &db,
            "importer",
            "importer@example.invalid",
            "",
            "Importer",
        )
        .await
        .expect("the account that runs the import");
        Self {
            directory,
            db,
            importer: importer.id,
        }
    }

    fn repo_root(&self) -> PathBuf {
        self.directory.path().join("repos")
    }

    fn bare(&self) -> PathBuf {
        self.repo_root().join("importer/widgets.git")
    }

    async fn repo_id(&self) -> i64 {
        repository::Entity::find()
            .filter(repository::Column::Name.eq("widgets"))
            .one(&self.db)
            .await
            .unwrap()
            .expect("the imported repository")
            .id
    }

    /// Run the import of everything `source` has, as the worker does.
    async fn import(&self, source: &Source, platform: &str) -> anyhow::Result<ImportStats> {
        self.import_into(None, source, platform).await
    }

    /// [`Self::import`] of a task accepted for the repository `repo_id`.
    async fn import_into(
        &self,
        repo_id: Option<i64>,
        source: &Source,
        platform: &str,
    ) -> anyhow::Result<ImportStats> {
        self.import_for("importer", repo_id, source, platform).await
    }

    /// [`Self::import_into`] a repository of `owner`.
    async fn import_for(
        &self,
        owner: &str,
        repo_id: Option<i64>,
        source: &Source,
        platform: &str,
    ) -> anyhow::Result<ImportStats> {
        let now = chrono::Utc::now();
        let task = rg_db::ops::import_task_ops::create(
            &self.db,
            rg_db::entities::import_task::ActiveModel {
                id: sea_orm::NotSet,
                user_id: Set(self.importer),
                repo_id: Set(repo_id),
                platform: Set(platform.to_string()),
                source_url: Set(format!("{}/team/widgets", source.origin)),
                target_owner: Set(owner.to_string()),
                target_name: Set("widgets".to_string()),
                status: Set("pending".to_string()),
                progress: Set(0),
                stage: Set(None),
                error: Set(None),
                import_repo: Set(true),
                import_issues: Set(true),
                import_pull_requests: Set(true),
                import_wiki: Set(false),
                import_releases: Set(true),
                import_labels: Set(true),
                import_milestones: Set(true),
                stats: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
            },
        )
        .await
        .expect("the import task row");
        let origin = std::slice::from_ref(&source.origin);
        run_import(
            &self.db,
            &task,
            self.importer.into(),
            &self.repo_root(),
            None,
            Default::default(),
            &TrustedImportOrigins::parse(origin).expect("trust the local source"),
            &ImportTransportPolicy::parse(origin).expect("allow its plain HTTP"),
            Default::default(),
        )
        .await
    }

    /// Ask for everything `source` has, as the import page does, and wait for
    /// the worker to finish.
    async fn ask_for(&self, source: &Source, platform: &str) -> import_task::Model {
        let task = self.start(&Default::default(), source, platform).await;
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            loop {
                let task = rg_db::ops::import_task_ops::find_by_id(&self.db, task.id)
                    .await
                    .unwrap()
                    .expect("the import task");
                if matches!(task.status.as_str(), "completed" | "failed") {
                    return task;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the import finishes")
    }

    /// Ask for everything `source` has and leave it to a worker of `workers`.
    async fn start(
        &self,
        workers: &rg_core::import::service::ImportWorkerRegistry,
        source: &Source,
        platform: &str,
    ) -> import_task::Model {
        let origin = std::slice::from_ref(&source.origin);
        start_import(
            &self.db,
            workers,
            self.importer,
            platform.to_string(),
            format!("{}/team/widgets", source.origin),
            ImportTarget::named(&self.db, "importer", "widgets")
                .await
                .unwrap(),
            None,
            Default::default(),
            true,
            true,
            true,
            false,
            true,
            true,
            true,
            &TrustedImportOrigins::parse(origin).expect("trust the local source"),
            &ImportTransportPolicy::parse(origin).expect("allow its plain HTTP"),
            &self.repo_root(),
            Default::default(),
        )
        .await
        .expect("the import is accepted")
    }

    async fn pull_request(&self, number: i64) -> pull_request::Model {
        pull_request::Entity::find()
            .filter(pull_request::Column::Number.eq(number))
            .one(&self.db)
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("pull request #{number} was not imported"))
    }

    fn branch(&self, name: &str) -> Option<String> {
        rg_core::repo::service::try_get_branch_sha(&self.bare(), name)
            .expect("a name is a branch or is not one")
    }

    /// The files pull request `number` changes, as its page shows them.
    async fn changed(&self, number: i64) -> anyhow::Result<Vec<String>> {
        let diff = rg_core::pull_request::service::compute_diff(
            &self.db,
            &self.repo_root(),
            self.repo_id().await,
            number,
        )
        .await?;
        Ok(diff
            .files_changed
            .into_iter()
            .map(|file| file.path)
            .collect())
    }
}

const GITHUB: &str = "/api/v3/repos/team/widgets";
const LFS_BATCH: &str = "/team/widgets.git/info/lfs/objects/batch";
const GITEA: &str = "/api/v1/repos/team/widgets";
const GITLAB: &str = "/api/v4/projects/team%2Fwidgets";

fn an_issue(number: i64, comments: i64) -> serde_json::Value {
    serde_json::json!({
        "id": 100 + number, "number": number, "title": format!("issue {number}"),
        "body": "text", "state": "open", "labels": [], "milestone": null, "user": null,
        "assignees": [], "comments": comments,
        "created_at": format!("2024-01-0{number}T00:00:00Z"),
        "updated_at": format!("2024-01-0{number}T00:00:00Z"), "closed_at": null
    })
}

fn a_comment(id: i64) -> serde_json::Value {
    serde_json::json!({
        "id": id, "body": format!("comment {id}"), "user": null,
        "created_at": "2024-02-01T00:00:00Z", "updated_at": "2024-02-01T00:00:00Z"
    })
}

fn a_repository(id: i64, owner: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id, "name": "widgets", "full_name": format!("{owner}/widgets"),
        "description": null, "private": false, "default_branch": "main", "html_url": "",
        "clone_url": "", "owner": {"id": id, "login": owner}
    })
}

/// A pull request onto `base` from `feature` of a fork, `mallory/widgets`, with
/// the head `head`.
fn a_fork_pull_request(number: i64, state: &str, base: &str, head: &str) -> serde_json::Value {
    let mut pull_request = a_merged_pull_request(number, head);
    pull_request["base"]["sha"] = base.into();
    pull_request["state"] = state.into();
    pull_request["merged_at"] = serde_json::Value::Null;
    pull_request["merge_commit_sha"] = serde_json::Value::Null;
    if state == "open" {
        pull_request["closed_at"] = serde_json::Value::Null;
    }
    pull_request["head"]["label"] = "mallory:feature".into();
    pull_request["head"]["repo"] = a_repository(2, "mallory");
    pull_request
}

/// A pull request from a branch of the same repository, merged and gone.
fn a_merged_pull_request(number: i64, head: &str) -> serde_json::Value {
    let repo = |id: i64| a_repository(id, "team");
    serde_json::json!({
        "id": 200 + number, "number": number, "title": format!("pull request {number}"),
        "body": null, "state": "closed", "draft": false, "user": null, "labels": [],
        "milestone": null, "assignees": [], "requested_reviewers": [],
        "created_at": "2024-01-05T00:00:00Z", "updated_at": "2024-01-06T00:00:00Z",
        "closed_at": "2024-01-06T00:00:00Z", "merged_at": "2024-01-06T00:00:00Z",
        "merge_commit_sha": head,
        "head": {"label": "team:feature", "ref": "feature", "sha": head, "repo": repo(1)},
        "base": {"label": "team:main", "ref": "main", "sha": head, "repo": repo(1)}
    })
}

/// Whoever started an import may be disabled while it is at work. It reads on
/// for minutes, and nothing it reads from then on is written in their name
/// (card_82e3cceb8c8e).
#[tokio::test]
async fn an_import_writes_nothing_more_once_its_importer_is_disabled() {
    let clone = "/team/widgets/info/refs".to_string();
    for (platform, path, unwritten) in [
        ("github", clone.clone(), "clone"),
        ("github", format!("{GITHUB}/labels"), "label"),
        ("github", format!("{GITHUB}/milestones"), "milestone"),
        ("github", format!("{GITHUB}/issues/1/comments"), "issue"),
        ("github", format!("{GITHUB}/pulls/3/reviews"), "pull"),
        ("github", format!("{GITHUB}/releases"), "release"),
        ("gitlab", clone, "clone"),
        ("gitlab", format!("{GITLAB}/labels"), "label"),
        ("gitlab", format!("{GITLAB}/milestones"), "milestone"),
        ("gitlab", format!("{GITLAB}/issues/1/notes"), "issue"),
        (
            "gitlab",
            format!("{GITLAB}/merge_requests/3/approvals"),
            "pull",
        ),
        ("gitlab", format!("{GITLAB}/releases"), "release"),
    ] {
        let source = Source::start().await;
        if platform == "github" {
            let head = source.commit("feature.txt", "merged\n", "refs/pull/3/head");
            let named = serde_json::json!([{
                "id": 1, "number": 1, "name": "bug", "color": "ee0701", "title": "1.0",
                "description": null, "state": "open", "due_on": null, "closed_at": null,
                "created_at": "2024-01-01T00:00:00Z", "updated_at": "2024-01-01T00:00:00Z"
            }]);
            source.list(&format!("{GITHUB}/labels"), named.clone());
            source.list(&format!("{GITHUB}/milestones"), named);
            source.list(
                &format!("{GITHUB}/issues"),
                serde_json::json!([an_issue(1, 0)]),
            );
            source.list(
                &format!("{GITHUB}/pulls"),
                serde_json::json!([a_merged_pull_request(3, &head)]),
            );
            source.list(
                &format!("{GITHUB}/releases"),
                serde_json::json!([{
                    "id": 1, "tag_name": "v1", "name": "First", "body": null,
                    "prerelease": false, "draft": false, "created_at": "2024-01-07T00:00:00Z",
                    "published_at": "2024-01-07T00:00:00Z", "assets": []
                }]),
            );
        } else {
            let head = source.commit("feature.txt", "merged\n", "refs/merge-requests/3/head");
            let named = serde_json::json!([{
                "id": 1, "iid": 1, "name": "bug", "color": "#ee0701", "text_color": null,
                "title": "1.0", "description": null, "state": "active", "due_date": null,
                "start_date": null, "created_at": "2024-01-01T00:00:00Z",
                "updated_at": "2024-01-01T00:00:00Z"
            }]);
            source.list(&format!("{GITLAB}/labels"), named.clone());
            source.list(&format!("{GITLAB}/milestones"), named);
            source.list(
                &format!("{GITLAB}/issues"),
                serde_json::json!([{
                    "id": 101, "iid": 1, "title": "issue 1", "description": null,
                    "state": "opened", "labels": [], "milestone": null, "author": null,
                    "assignees": [], "user_notes_count": 0, "closed_at": null,
                    "merge_request_count": null, "has_tasks": null,
                    "created_at": "2024-01-01T00:00:00Z", "updated_at": "2024-01-01T00:00:00Z"
                }]),
            );
            source.list(
                &format!("{GITLAB}/merge_requests"),
                serde_json::json!([{
                    "id": 30, "iid": 3, "title": "a change", "description": null,
                    "state": "opened", "merged_at": null, "author": null,
                    "source_branch": "feature", "target_branch": "main",
                    "source_project_id": 2, "target_project_id": 1, "labels": [],
                    "milestone": null, "created_at": "2024-01-05T00:00:00Z",
                    "updated_at": "2024-01-06T00:00:00Z", "closed_at": null, "sha": head
                }]),
            );
            source.list(
                &format!("{GITLAB}/merge_requests/3/approvals"),
                serde_json::json!({"approved_by": []}),
            );
            source.list(
                &format!("{GITLAB}/releases"),
                serde_json::json!([{
                    "tag_name": "v1", "name": "First", "description": null,
                    "created_at": "2024-01-05T00:00:00Z", "released_at": null, "author": null,
                    "assets": {"count": 0, "sources": [], "links": []}
                }]),
            );
        }
        let target = Target::new().await;
        *source.disables.lock().unwrap() = Some(Disables {
            path: path.clone(),
            db: target.db.clone(),
            account: target.importer,
        });

        let ended = target.import(&source, platform).await;

        assert!(
            source.take_asked().contains(&path),
            "{platform}: the import never asked for {path}"
        );
        // In the order an import writes them.
        let mut written = Vec::new();
        if target.branch("main").is_some() {
            written.push("clone");
        }
        for (what, count) in [
            ("label", label::Entity::find().count(&target.db).await),
            (
                "milestone",
                milestone::Entity::find().count(&target.db).await,
            ),
            ("issue", issue::Entity::find().count(&target.db).await),
            ("pull", pull_request::Entity::find().count(&target.db).await),
            ("release", release::Entity::find().count(&target.db).await),
        ] {
            if count.unwrap() > 0 {
                written.push(what);
            }
        }
        let all = ["clone", "label", "milestone", "issue", "pull", "release"];
        let before = all.iter().position(|what| *what == unwritten).unwrap();
        assert_eq!(
            written,
            all[..before],
            "{platform}: what was written of an import whose importer was disabled at {path}"
        );
        let error = ended.expect_err("an import cut off is not a finished one");
        assert!(
            rg_core::error::client_facing_message(&error)
                .unwrap_or_default()
                .contains("the account that started this import"),
            "{platform} {path}: {error:#}"
        );
    }
}

/// An import that the source cut off half way — its quota was spent — is
/// started again. It goes on where it stopped: nothing is written twice, what
/// is here already is not asked for again, so the next quota is spent on what
/// is missing, and the finished import does not call the first half failed.
#[tokio::test]
async fn an_interrupted_import_goes_on_where_it_stopped() {
    let source = Source::start().await;
    let head = source.commit("feature.txt", "merged\n", "refs/pull/3/head");
    source.list(
        &format!("{GITHUB}/issues"),
        serde_json::json!([an_issue(1, 1), an_issue(2, 1)]),
    );
    source.list(
        &format!("{GITHUB}/issues/1/comments"),
        serde_json::json!([a_comment(11)]),
    );
    source.list(
        &format!("{GITHUB}/issues/2/comments"),
        serde_json::json!([a_comment(12)]),
    );
    source.list(
        &format!("{GITHUB}/pulls"),
        serde_json::json!([a_merged_pull_request(3, &head)]),
    );
    source.list(
        &format!("{GITHUB}/releases"),
        serde_json::json!([{
            "id": 1, "tag_name": "v1", "name": "First", "body": null, "prerelease": false,
            "draft": false, "created_at": "2024-01-07T00:00:00Z",
            "published_at": "2024-01-07T00:00:00Z", "assets": []
        }]),
    );
    let spent = (
        "429 Too Many Requests",
        String::new(),
        r#"{"message":"rate limited"}"#.to_string(),
    );
    let target = Target::new().await;

    // The first quota ends at the second issue.
    let second_issue = format!("{GITHUB}/issues/2/comments");
    source.answer(&second_issue, spent);
    let error = target
        .import(&source, "github")
        .await
        .expect_err("a cut-off import is not a finished one");
    assert!(
        rg_core::error::client_facing_message(&error)
            .unwrap_or_default()
            .contains("start it again"),
        "{error:#}"
    );

    // The second one brings the rest, and a third finds nothing to do.
    source.list(&second_issue, serde_json::json!([a_comment(12)]));
    source.take_asked();
    let resumed = target.import(&source, "github").await.expect("the rest");
    let asked = source.take_asked();
    assert!(
        !asked.contains(&format!("{GITHUB}/issues/1/comments")),
        "what is here already was asked for again: {asked:?}"
    );
    assert_eq!(resumed.completion_stage(), "Import completed");
    let again = target.import(&source, "github").await.expect("a repeat");
    let asked = source.take_asked();
    assert!(
        !asked
            .iter()
            .any(|path| path.ends_with("/comments") || path.ends_with("/reviews")),
        "{asked:?}"
    );
    assert_eq!(again.completion_stage(), "Import completed");

    let mut issues: Vec<i64> = issue::Entity::find()
        .all(&target.db)
        .await
        .unwrap()
        .into_iter()
        .map(|issue| issue.number)
        .collect();
    issues.sort();
    assert_eq!(issues, [1, 2]);
    assert_eq!(
        issue_comment::Entity::find()
            .all(&target.db)
            .await
            .unwrap()
            .len(),
        2
    );
    let pull_requests = pull_request::Entity::find().all(&target.db).await.unwrap();
    assert_eq!(pull_requests.len(), 1);
    assert_eq!(
        (pull_requests[0].number, pull_requests[0].state.as_str()),
        (3, "merged")
    );
    assert_eq!(
        release::Entity::find().all(&target.db).await.unwrap().len(),
        1
    );
}

/// A number the target gave to an issue of its own is still somebody else's,
/// also when both were filed at the same time.
#[tokio::test]
async fn a_number_taken_by_another_issue_is_named() {
    let source = Source::start().await;
    let target = Target::new().await;
    target.import(&source, "github").await.expect("the import");
    let filed = rg_core::issue::service::create_issue(
        &target.db,
        target.repo_id().await,
        target.importer,
        "one of our own".to_string(),
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .expect("an issue of the target's own");
    let mut same_moment = an_issue(filed.number, 0);
    same_moment["created_at"] = filed.created_at.to_rfc3339().into();
    source.list(
        &format!("{GITHUB}/issues"),
        serde_json::json!([same_moment]),
    );

    let stats = target.import(&source, "github").await.expect("the import");
    assert_eq!(stats.issues_already_here, 0, "{stats:?}");
    assert_eq!(stats.issues_failed.len(), 1, "{stats:?}");
    assert_eq!(stats.issues_failed[0].source, "issue #1");
    assert!(stats.completion_stage().contains("1 issue(s)"));
    let receipt = stats.receipt.expect("a receipt");
    let issues = receipt
        .objects
        .iter()
        .find(|row| row.kind == "issues")
        .expect("the row of the issues");
    assert_eq!(
        (issues.imported, issues.not_imported),
        (0, 1),
        "somebody else's issue is counted as the imported one"
    );
}

/// Pull requests go on at the source while an import waits to be started again.
/// The clone is not repeated, so the commits of those opened or pushed to since
/// come over by themselves: a pull request that is open there is open here and
/// shows its own change, and no branch that is here already moves
/// (card_e6384d980656).
#[tokio::test]
async fn an_import_started_again_brings_the_heads_that_are_new_since_the_clone() {
    for platform in ["github", "gitlab"] {
        let source = Source::start().await;
        let kept = |number: i64| match platform {
            "gitlab" => format!("refs/merge-requests/{number}/head"),
            _ => format!("refs/pull/{number}/head"),
        };
        source.commit("first.txt", "first\n", &kept(7));
        let old_tip = source.commit("old.txt", "old\n", "refs/heads/feature");
        let issues = match platform {
            "gitlab" => format!("{GITLAB}/issues"),
            _ => format!("{GITHUB}/issues"),
        };
        let spent = ("429 Too Many Requests", String::new(), "{}".to_string());
        source.answer(&issues, spent);
        let target = Target::new().await;
        target
            .import(&source, platform)
            .await
            .expect_err("cut off after the clone");

        // Pushed to since, opened since from a new branch, and opened since
        // from a branch the clone brought at an older commit.
        let updated = source.commit("theirs.txt", "theirs\n", &kept(7));
        let opened = source.commit("topic.txt", "topic\n", &kept(8));
        let moved = source.commit("moved.txt", "moved\n", &kept(9));
        source.list(&issues, serde_json::json!([]));
        if platform == "gitlab" {
            let merge_request = |iid: i64, project: i64, branch: &str, sha: &str| {
                serde_json::json!({
                    "id": 10 * iid, "iid": iid, "title": "a change", "description": null,
                    "state": "opened", "merged_at": null, "author": null,
                    "source_branch": branch, "target_branch": "main",
                    "source_project_id": project, "target_project_id": 1, "labels": [],
                    "milestone": null, "created_at": "2024-01-05T00:00:00Z",
                    "updated_at": "2024-01-06T00:00:00Z", "closed_at": null, "sha": sha
                })
            };
            for iid in [7, 8, 9] {
                source.list(
                    &format!("{GITLAB}/merge_requests/{iid}/approvals"),
                    serde_json::json!({"approved_by": []}),
                );
            }
            source.list(
                &format!("{GITLAB}/merge_requests"),
                serde_json::json!([
                    merge_request(7, 2, "feature", &updated),
                    merge_request(8, 1, "topic", &opened),
                    merge_request(9, 1, "feature", &moved)
                ]),
            );
        } else {
            let own = |number: i64, branch: &str, head: &str| {
                let mut pull_request = a_fork_pull_request(number, "open", &source.main(), head);
                pull_request["head"]["label"] = format!("team:{branch}").into();
                pull_request["head"]["ref"] = branch.into();
                pull_request["head"]["repo"] = a_repository(1, "team");
                pull_request
            };
            source.list(
                &format!("{GITHUB}/pulls"),
                serde_json::json!([
                    a_fork_pull_request(7, "open", &source.main(), &updated),
                    own(8, "topic", &opened),
                    own(9, "feature", &moved)
                ]),
            );
        }
        let stats = target.import(&source, platform).await.expect("the rest");

        assert_eq!(stats.completion_stage(), "Import completed", "{stats:?}");
        for (number, head, file) in [
            (7, &updated, "theirs.txt"),
            (8, &opened, "topic.txt"),
            (9, &moved, "moved.txt"),
        ] {
            let imported = target.pull_request(number).await;
            assert_eq!(imported.state, "open", "{platform} #{number}");
            assert_eq!(imported.head_sha.as_ref(), Some(head), "{platform}");
            assert_eq!(
                target.branch(&imported.head_branch).as_ref(),
                Some(head),
                "{platform} #{number} is open from `{}`",
                imported.head_branch
            );
            assert_eq!(
                target.changed(number).await.expect("its diff"),
                [file],
                "{platform} #{number}"
            );
        }
        assert_eq!(target.branch("feature"), Some(old_tip), "{platform}");
    }
}

/// Every source numbers its pull requests from one. The heads another source
/// brought stay what they were, and the pull request of this one gets its own
/// commit (card_e6384d980656).
#[tokio::test]
async fn heads_of_another_source_do_not_replace_the_ones_that_are_here() {
    let first = Source::start().await;
    first.commit("first.txt", "first\n", "refs/pull/7/head");
    let target = Target::new().await;
    target.import(&first, "github").await.expect("the clone");
    let kept = || {
        git(
            &target.bare(),
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                "refs/imported-pulls/",
            ],
        )
    };
    let before = kept();
    assert_eq!(before.lines().count(), 1, "{before}");

    let other = Source::start().await;
    let head = other.commit("other.txt", "other\n", "refs/pull/7/head");
    other.list(
        &format!("{GITHUB}/pulls"),
        serde_json::json!([a_fork_pull_request(7, "open", &other.main(), &head)]),
    );
    target.import(&other, "github").await.expect("the import");

    let after = kept();
    assert!(
        after.lines().any(|line| line == before),
        "the head of another source was replaced: {before} became {after}"
    );
    let imported = target.pull_request(7).await;
    assert_eq!(imported.state, "open");
    assert_eq!(imported.head_sha.as_ref(), Some(&head));
    assert_eq!(target.branch(&imported.head_branch), Some(head));
}

/// A head that is new since the clone can name LFS objects. They are stored in
/// the repository the import keeps to itself, which must not refuse them because
/// of the import (review of card_ba653ce89a35, R1).
#[tokio::test]
async fn a_head_that_is_new_since_the_clone_brings_its_lfs_objects() {
    use sha2::Digest as _;

    let source = Source::start().await;
    let target = Target::new().await;
    target.import(&source, "github").await.expect("the clone");

    let texture = b"a texture of the pull request";
    let oid = hex::encode(sha2::Sha256::digest(texture));
    std::fs::write(source.directory.path().join("texture"), texture).unwrap();
    let object = serde_json::json!({
        "oid": oid, "size": texture.len(),
        "actions": {"download": {"href": format!("{}/texture", source.origin)}}
    });
    source.answer(
        "/team/widgets.git/info/lfs/objects/batch",
        (
            "200 OK",
            "Content-Type: application/vnd.git-lfs+json\r\n".to_string(),
            serde_json::json!({"transfer": "basic", "objects": [object]}).to_string(),
        ),
    );
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {}\n",
        texture.len()
    );
    let head = source.commit("texture.bin", &pointer, "refs/pull/7/head");
    source.list(
        &format!("{GITHUB}/pulls"),
        serde_json::json!([a_fork_pull_request(7, "open", &source.main(), &head)]),
    );
    let stats = target.import(&source, "github").await.expect("the rest");

    assert!(stats.lfs_objects_failed.is_empty(), "{stats:?}");
    assert_eq!(stats.lfs_objects_imported, 1, "{stats:?}");
    assert_eq!(target.pull_request(7).await.head_sha, Some(head));
}

/// A long list is not gathered whole before the first object of it is saved: a
/// quota that ends between two pages costs the pages that were not read and no
/// more (card_7f29a61972e6).
#[tokio::test]
async fn what_a_page_of_a_list_brought_is_kept_when_the_next_one_is_refused() {
    let source = Source::start().await;
    let first = source.commit("first.txt", "first\n", "refs/pull/3/head");
    let second = source.commit("second.txt", "second\n", "refs/pull/4/head");
    let page = |list: &str, body: serde_json::Value| {
        let next = format!("Link: <{}{list}-2>; rel=\"next\"\r\n", source.origin);
        source.answer(list, ("200 OK", next, body.to_string()));
    };
    let spent = (
        "429 Too Many Requests",
        String::new(),
        r#"{"message":"rate limited"}"#.to_string(),
    );
    let (issues, pulls) = (format!("{GITHUB}/issues"), format!("{GITHUB}/pulls"));
    page(&issues, serde_json::json!([an_issue(1, 0)]));
    source.answer(&format!("{issues}-2"), spent.clone());
    page(
        &pulls,
        serde_json::json!([a_merged_pull_request(3, &first)]),
    );
    source.answer(&format!("{pulls}-2"), spent);
    let target = Target::new().await;
    let numbers = || async {
        let issues = issue::Entity::find().all(&target.db).await.unwrap();
        let pulls = pull_request::Entity::find().all(&target.db).await.unwrap();
        let mut numbers: Vec<i64> = issues.iter().map(|issue| issue.number).collect();
        numbers.extend(pulls.iter().map(|pull_request| pull_request.number));
        numbers.sort();
        numbers
    };

    target
        .import(&source, "github")
        .await
        .expect_err("half of the issues are not here");
    assert_eq!(numbers().await, [1], "the first page of issues is lost");

    source.list(&format!("{issues}-2"), serde_json::json!([an_issue(2, 0)]));
    target
        .import(&source, "github")
        .await
        .expect_err("half of the pull requests are not here");
    assert_eq!(numbers().await, [1, 2, 3]);

    source.list(
        &format!("{pulls}-2"),
        serde_json::json!([a_merged_pull_request(4, &second)]),
    );
    let stats = target.import(&source, "github").await.expect("the rest");
    assert_eq!(stats.completion_stage(), "Import completed", "{stats:?}");
    assert_eq!((stats.issues_already_here, stats.prs_already_here), (2, 1));
    assert_eq!(numbers().await, [1, 2, 3, 4]);
}

/// A source may list pull requests whose commits it does not give. It is asked
/// for all of its heads, and a fetch that brings none of the missing ones is
/// not repeated for every page of the list.
#[tokio::test]
async fn a_source_without_the_heads_is_not_asked_on_every_page() {
    let source = Source::start().await;
    let brought = source.commit("theirs.txt", "theirs\n", "refs/pull/7/head");
    let target = Target::new().await;
    target.import(&source, "github").await.expect("the clone");

    let later = source.commit("later.txt", "later\n", "refs/pull/8/head");
    let pulls = format!("{GITHUB}/pulls");
    let missing = "9".repeat(40);
    let pages = [
        vec![(7, &brought)],
        vec![(8, &later), (20, &missing)],
        vec![(21, &missing)],
        vec![(22, &missing)],
        vec![(23, &missing)],
    ];
    for (index, page) in pages.iter().enumerate() {
        let address = |index: usize| match index {
            0 => pulls.clone(),
            _ => format!("{pulls}-{index}"),
        };
        let next = match index + 1 {
            last if last == pages.len() => String::new(),
            next => format!(
                "Link: <{}{}>; rel=\"next\"\r\n",
                source.origin,
                address(next)
            ),
        };
        let body: Vec<_> = page
            .iter()
            .map(|(number, head)| a_fork_pull_request(*number, "open", &source.main(), head))
            .collect();
        source.answer(
            &address(index),
            ("200 OK", next, serde_json::json!(body).to_string()),
        );
    }
    source.take_asked();
    let stats = target.import(&source, "github").await.expect("the import");

    assert_eq!(target.pull_request(8).await.state, "open");
    assert_eq!(stats.prs_without_head.len(), 4, "{stats:?}");
    let asked = source.take_asked();
    let fetches = asked.iter().filter(|path| path.ends_with("/info/refs"));
    // One brought the head of number 8, and one brought nothing.
    assert_eq!(fetches.count(), 2, "{asked:?}");
}

/// How much one answer holds is the source's to say, and it is not this
/// server's memory to give. The import stops, and its owner is told why
/// (card_7f29a61972e6).
#[tokio::test]
async fn an_answer_without_end_does_not_fill_the_memory() {
    let source = Source::start().await;
    let endless = format!("[{}]", " ".repeat(65 * 1024 * 1024));
    source.answer(
        &format!("{GITHUB}/labels"),
        ("200 OK", String::new(), endless),
    );
    let target = Target::new().await;
    let error = target
        .import(&source, "github")
        .await
        .expect_err("65 MiB in one answer");
    let shown = rg_core::error::client_facing_message(&error).unwrap_or_default();
    assert!(shown.contains("64 MiB"), "{shown:?}: {error:#}");
}

/// Another repository can hold an object of the same number, tag and date: a
/// fork, a mirror, or a copy on another server. It is not what was imported
/// before, and its files do not belong on that release (card_e0da85bcaa76).
#[tokio::test]
async fn another_source_is_not_taken_for_the_one_imported_before() {
    for other_server in [true, false] {
        let first = Source::start().await;
        let copy = Source::start().await;
        let target = Target::new().await;
        let fill = |source: &Source, files: serde_json::Value| {
            let head = source.commit("feature.txt", "merged\n", "refs/pull/3/head");
            source.list(
                &format!("{GITHUB}/issues"),
                serde_json::json!([an_issue(1, 0)]),
            );
            source.list(
                &format!("{GITHUB}/pulls"),
                serde_json::json!([a_merged_pull_request(3, &head)]),
            );
            source.list(
                &format!("{GITHUB}/releases"),
                serde_json::json!([{
                    "id": 1, "tag_name": "v1", "name": "First", "body": null,
                    "prerelease": false, "draft": false, "created_at": "2024-01-07T00:00:00Z",
                    "published_at": "2024-01-07T00:00:00Z", "assets": files
                }]),
            );
        };
        fill(&first, serde_json::json!([]));
        target.import(&first, "github").await.expect("the import");

        let other = if other_server { &copy } else { &first };
        fill(
            other,
            serde_json::json!([{
                "id": 5, "name": "README.md", "content_type": "text/plain", "size": 11,
                "download_count": 0, "created_at": "2024-01-07T00:00:00Z",
                "browser_download_url": format!("{}/api/file", other.origin)
            }]),
        );
        if !other_server {
            // The address was given to another repository.
            other.is_repository(2);
        }
        let stats = target.import(other, "github").await.expect("the import");

        let case = format!("another server: {other_server}; {stats:?}");
        assert_eq!(
            (
                stats.issues_already_here,
                stats.prs_already_here,
                stats.releases_already_here
            ),
            (0, 0, 0),
            "{case}"
        );
        assert_eq!(
            (
                stats.issues_failed.len(),
                stats.prs_failed.len(),
                stats.releases_failed.len()
            ),
            (1, 1, 1),
            "{case}"
        );
        assert!(
            stats.release_assets_failed.is_empty(),
            "the files of another release were asked for; {case}"
        );
        let files = release_asset::Entity::find().all(&target.db).await.unwrap();
        assert!(files.is_empty(), "{files:?}");
    }
}

/// An issue or a pull request is written with everything on it or not at all.
/// Were it left without a comment, the next import would find it here and the
/// comment would never come (card_ec3b6261d072).
#[tokio::test]
async fn an_object_that_lost_a_part_is_brought_whole_by_the_next_import() {
    let source = Source::start().await;
    let head = source.commit("feature.txt", "merged\n", "refs/pull/3/head");
    source.list(
        &format!("{GITHUB}/issues"),
        serde_json::json!([an_issue(1, 2)]),
    );
    source.list(
        &format!("{GITHUB}/issues/1/comments"),
        serde_json::json!([a_comment(11), a_comment(12)]),
    );
    source.list(
        &format!("{GITHUB}/pulls"),
        serde_json::json!([a_merged_pull_request(3, &head)]),
    );
    source.list(
        &format!("{GITHUB}/issues/3/comments"),
        serde_json::json!([a_comment(31), a_comment(32)]),
    );
    let target = Target::new().await;
    for (table, comment) in [("issue_comments", 12), ("pr_reviews", 32)] {
        target
            .db
            .execute_unprepared(&format!(
                "CREATE TRIGGER refuse_{table} BEFORE INSERT ON {table} \
                 WHEN NEW.body = 'comment {comment}' \
                 BEGIN SELECT RAISE(ABORT, 'the disk said no'); END"
            ))
            .await
            .unwrap();
    }

    let stats = target.import(&source, "github").await.expect("the import");
    assert_eq!(stats.issues_failed.len(), 1, "{stats:?}");
    assert_eq!(stats.prs_failed.len(), 1, "{stats:?}");
    assert_eq!((stats.issues_imported, stats.prs_imported), (0, 0));
    assert!(issue::Entity::find()
        .all(&target.db)
        .await
        .unwrap()
        .is_empty());

    for table in ["issue_comments", "pr_reviews"] {
        target
            .db
            .execute_unprepared(&format!("DROP TRIGGER refuse_{table}"))
            .await
            .unwrap();
    }
    for repeat in ["the rest", "nothing"] {
        let stats = target.import(&source, "github").await.expect(repeat);
        assert_eq!(stats.completion_stage(), "Import completed", "{repeat}");
        let mut comments: Vec<String> = issue_comment::Entity::find()
            .all(&target.db)
            .await
            .unwrap()
            .into_iter()
            .map(|comment| comment.body)
            .collect();
        comments.sort();
        assert_eq!(comments, ["comment 11", "comment 12"], "{repeat}");
        let mut conversation: Vec<Option<String>> = pr_review::Entity::find()
            .all(&target.db)
            .await
            .unwrap()
            .into_iter()
            .map(|review| review.body)
            .collect();
        conversation.sort();
        assert_eq!(
            conversation,
            [
                Some("comment 31".to_string()),
                Some("comment 32".to_string())
            ],
            "{repeat}"
        );
    }
}

/// Somebody made the branch an import would give to a fork's pull request, at
/// the very commit. It is theirs: the next push to it is not the pull request's
/// head, and the import does not delete it (card_e0da85bcaa76).
#[tokio::test]
async fn a_branch_somebody_made_is_not_the_imports() {
    let source = Source::start().await;
    let head = source.commit("theirs.txt", "theirs\n", "refs/pull/7/head");
    let target = Target::new().await;
    target
        .import(&source, "github")
        .await
        .expect("the repository, with the head and without the pull request");
    git(
        &target.bare(),
        &["update-ref", "refs/heads/pr-7/feature", &head],
    );

    source.list(
        &format!("{GITHUB}/pulls"),
        serde_json::json!([a_fork_pull_request(7, "open", &source.main(), &head)]),
    );
    target.import(&source, "github").await.expect("the import");
    let imported = target.pull_request(7).await;
    assert_ne!(imported.head_branch, "pr-7/feature");
    assert_eq!(target.branch(&imported.head_branch), Some(head.clone()));

    // Another source has a number 7 too. It is refused, and takes back the
    // branch it made and no other.
    let branches = git(&target.bare(), &["for-each-ref", "refs/heads/"]);
    source.is_repository(2);
    let stats = target.import(&source, "github").await.expect("the import");
    assert_eq!(stats.prs_failed.len(), 1, "{stats:?}");
    assert_eq!(
        git(&target.bare(), &["for-each-ref", "refs/heads/"]),
        branches
    );
}

/// A tag and a branch are kept in 255 characters, and git lets a source have
/// longer ones. What is named by such a one is left out by name, with the
/// reason, and the rest comes.
#[tokio::test]
async fn a_name_too_long_to_keep_is_said_to_be_too_long() {
    let long = ["part"; 60].join("/");
    let release = |tag: &str| {
        serde_json::json!({
            "tag_name": tag, "name": "a release", "description": null,
            "created_at": "2024-01-05T00:00:00Z", "released_at": null, "author": null,
            "assets": {"count": 0, "sources": [], "links": []}
        })
    };
    let source = Source::start().await;
    source.list(
        &format!("{GITLAB}/releases"),
        serde_json::json!([release(&long), release("v1")]),
    );
    let target = Target::new().await;
    let stats = target.import(&source, "gitlab").await.expect("the import");
    assert_eq!(stats.releases_imported, 1, "{stats:?}");
    let refused = &stats.releases_failed;
    assert_eq!(refused.len(), 1, "{stats:?}");
    assert_eq!(refused[0].tag_name, long);
    assert!(
        refused[0].reason.contains("255 characters"),
        "{}",
        refused[0].reason
    );

    let source = Source::start().await;
    let head = source.commit("theirs.txt", "theirs\n", "refs/pull/7/head");
    source.commit("more.txt", "more\n", "refs/pull/8/head");
    let mut onto_it = a_fork_pull_request(7, "open", &source.main(), &head);
    onto_it["base"]["ref"] = long.clone().into();
    let mut from_it = a_fork_pull_request(8, "open", &source.main(), &head);
    from_it["head"]["ref"] = long.into();
    source.list(
        &format!("{GITHUB}/pulls"),
        serde_json::json!([onto_it, from_it]),
    );
    let target = Target::new().await;
    let stats = target.import(&source, "github").await.expect("the import");
    assert_eq!(target.pull_request(8).await.head_branch, "pr-8/head");
    let refused = &stats.prs_failed;
    assert_eq!(refused.len(), 1, "{stats:?}");
    assert!(
        refused[0].reason.contains("255 characters"),
        "{}",
        refused[0].reason
    );
}

/// GitHub and Gitea give a release nobody named an empty name, and GitLab
/// none. It is called by its tag there, and here.
#[tokio::test]
async fn a_release_without_a_name_is_called_by_its_tag() {
    let source = Source::start().await;
    source.list(
        &format!("{GITHUB}/releases"),
        serde_json::json!([{
            "id": 10, "tag_name": "v1", "name": "", "body": null, "draft": false,
            "prerelease": false, "created_at": "2024-01-05T00:00:00Z",
            "published_at": null, "assets": [], "author": null
        }]),
    );
    let target = Target::new().await;
    let stats = target.import(&source, "github").await.expect("the import");
    assert_eq!(stats.releases_imported, 1, "{stats:?}");
    let release =
        rg_db::ops::release_ops::find_by_repo_and_tag(&target.db, target.repo_id().await, "v1")
            .await
            .unwrap()
            .expect("the release");
    assert_eq!(release.title, "v1");
}

/// A title that is too long is cut, and the notes begin with the whole of it,
/// unless that makes them longer than notes may be.
#[tokio::test]
async fn a_release_with_a_title_too_long_is_not_lost() {
    let source = Source::start().await;
    let long = "t".repeat(300);
    let release = |id: i64, notes: String| {
        serde_json::json!({
            "id": id, "tag_name": format!("v{id}"), "name": long, "body": notes, "draft": false,
            "prerelease": false, "created_at": "2024-01-05T00:00:00Z",
            "published_at": null, "assets": [], "author": null
        })
    };
    let full = "n".repeat(65_536);
    source.list(
        &format!("{GITHUB}/releases"),
        serde_json::json!([release(1, "notes".into()), release(2, full.clone())]),
    );
    let target = Target::new().await;
    let stats = target.import(&source, "github").await.expect("the import");
    assert_eq!(stats.releases_imported, 2, "{stats:?}");
    let repo_id = target.repo_id().await;
    for (tag, notes) in [("v1", format!("{long}\n\nnotes")), ("v2", full)] {
        let release = rg_db::ops::release_ops::find_by_repo_and_tag(&target.db, repo_id, tag)
            .await
            .unwrap()
            .expect("the release");
        assert_eq!(release.title, format!("{}…", "t".repeat(254)));
        assert_eq!(release.body, Some(notes), "{tag}");
    }
}

/// A source that refuses for a second — a page, a single object, a release's
/// file — is asked again after it, and the import brings everything
/// (card_88c9369d31bd).
#[tokio::test]
async fn a_short_limit_of_the_source_is_waited_out() {
    for (platform, api, object) in [
        ("github", GITHUB, GITHUB.to_string()),
        ("gitea", GITEA, GITEA.to_string()),
        ("gitlab", GITLAB, GITLAB.to_string()),
    ] {
        let source = Source::start().await;
        let file = format!("{api}/releases/assets/5");
        let issues = if platform == "gitlab" {
            source.list(
                &format!("{api}/issues"),
                serde_json::json!([{
                    "id": 101, "iid": 1, "title": "issue 1", "description": "text",
                    "state": "opened", "labels": [], "milestone": null, "author": null,
                    "assignees": [], "created_at": "2024-01-01T00:00:00Z",
                    "updated_at": "2024-01-01T00:00:00Z", "closed_at": null,
                    "user_notes_count": 0
                }]),
            );
            format!("{api}/issues")
        } else {
            source.list(
                &format!("{api}/issues"),
                serde_json::json!([an_issue(1, 0)]),
            );
            source.list(
                &format!("{api}/releases"),
                serde_json::json!([{
                    "id": 1, "tag_name": "v1", "name": "First", "body": null, "prerelease": false,
                    "draft": false, "created_at": "2024-01-07T00:00:00Z",
                    "published_at": "2024-01-07T00:00:00Z", "assets": [{
                        "id": 5, "name": "tool.bin", "content_type": "application/octet-stream",
                        "size": 4, "download_count": 0,
                        "browser_download_url": format!("{}{file}", source.origin),
                        "created_at": "2024-01-07T00:00:00Z"
                    }]
                }]),
            );
            source.answer(&file, ("200 OK", String::new(), "tool".to_string()));
            source.refuse_once(&file, "429 Too Many Requests", "Retry-After: 1\r\n");
            format!("{api}/issues")
        };
        source.refuse_once(&object, "429 Too Many Requests", "Retry-After: 1\r\n");
        let reset = chrono::Utc::now().timestamp() + 1;
        source.refuse_once(
            &issues,
            "403 Forbidden",
            &format!("X-RateLimit-Remaining: 0\r\nX-RateLimit-Reset: {reset}\r\n"),
        );

        let target = Target::new().await;
        let stats = target
            .import(&source, platform)
            .await
            .unwrap_or_else(|error| panic!("{platform}: {error:#}"));
        assert_eq!(stats.issues_imported, 1, "{platform}: {stats:?}");
        assert!(
            stats.release_assets_failed.is_empty(),
            "{platform}: {stats:?}"
        );
        let files = usize::from(platform != "gitlab");
        assert_eq!(
            release_asset::Entity::find()
                .all(&target.db)
                .await
                .unwrap()
                .len(),
            files,
            "{platform}"
        );
    }
}

/// An import that waits for its source says so and until when, is not taken for
/// an abandoned one, and ends at once when it is cancelled or its server stops
/// (card_88c9369d31bd).
#[tokio::test]
async fn an_import_that_waits_for_its_source_says_so_and_can_be_stopped() {
    const SOON: std::time::Duration = std::time::Duration::from_secs(20);
    for stopped_with_the_server in [false, true] {
        let source = Source::start().await;
        let issues = format!("{GITHUB}/issues");
        source.refuse_once(&issues, "429 Too Many Requests", "Retry-After: 900\r\n");
        let target = Target::new().await;
        let workers = rg_core::import::service::ImportWorkerRegistry::default();
        let before = chrono::Utc::now();
        let task = target.start(&workers, &source, "github").await;
        let find = || async {
            rg_db::ops::import_task_ops::find_by_id(&target.db, task.id)
                .await
                .unwrap()
                .expect("the import task")
        };
        let waiting = tokio::time::timeout(SOON, async {
            loop {
                let task = find().await;
                assert_ne!(task.status, "failed", "{task:?}");
                if task
                    .stage
                    .as_deref()
                    .is_some_and(|stage| stage.contains("limit"))
                {
                    return task;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the import says that it waits");
        let stage = waiting.stage.clone().unwrap();
        let until = [15, 16, 17].map(|minutes| {
            (before + chrono::Duration::minutes(minutes))
                .format("%Y-%m-%d %H:%M UTC")
                .to_string()
        });
        assert!(until.iter().any(|at| stage.contains(at)), "{stage:?}");

        rg_core::import::abandoned::fail_abandoned(&target.db, &target.repo_root())
            .await
            .expect("the pass over the abandoned imports");
        assert_eq!(find().await.status, waiting.status, "it is at work");

        if stopped_with_the_server {
            tokio::time::timeout(SOON, workers.stop())
                .await
                .expect("the server does not wait for the source");
            // The next server ends it, and then it does not wait any more.
            target
                .db
                .execute_unprepared("UPDATE import_tasks SET updated_at = '2024-01-01 00:00:00'")
                .await
                .unwrap();
            rg_core::import::abandoned::fail_abandoned(&target.db, &target.repo_root())
                .await
                .expect("the pass over the abandoned imports");
            let ended = find().await;
            assert_eq!(ended.status, "failed");
            let stage = ended.stage.unwrap_or_default();
            assert!(!stage.contains("limit"), "{stage:?}");
        } else {
            let cancelled = tokio::time::timeout(SOON, workers.cancel_and_wait(task.id))
                .await
                .expect("a cancellation does not wait for the source");
            assert!(cancelled.expect("it is cancelled"));
        }
        let asked = source.take_asked();
        assert_eq!(asked.iter().filter(|path| **path == issues).count(), 1);
    }
}

/// A source that says when it answers again is not asked for a file before that
/// (card_88c9369d31bd).
#[tokio::test]
async fn a_file_is_not_asked_for_again_before_the_time_the_source_names() {
    for (headers, asked) in [("Retry-After: 7200\r\n", 1), ("", 2)] {
        let source = Source::start().await;
        let file = format!("{GITHUB}/releases/assets/5");
        source.list(
            &format!("{GITHUB}/releases"),
            serde_json::json!([{
                "id": 1, "tag_name": "v1", "name": "First", "body": null, "prerelease": false,
                "draft": false, "created_at": "2024-01-07T00:00:00Z",
                "published_at": "2024-01-07T00:00:00Z", "assets": [{
                    "id": 5, "name": "tool.bin", "content_type": "application/octet-stream",
                    "size": 4, "download_count": 0,
                    "browser_download_url": format!("{}{file}", source.origin),
                    "created_at": "2024-01-07T00:00:00Z"
                }]
            }]),
        );
        source.answer(&file, ("200 OK", String::new(), "tool".to_string()));
        source.refuse_once(&file, "429 Too Many Requests", headers);
        let target = Target::new().await;
        let stats = target.import(&source, "github").await.expect("the import");
        let requests = source.take_asked();
        assert_eq!(
            requests.iter().filter(|path| **path == file).count(),
            asked,
            "{headers:?}: {stats:?}"
        );
        assert_eq!(stats.release_assets_imported, asked - 1, "{headers:?}");
    }
}

/// A source that refuses LFS requests for a while is waited for as it is on
/// every other request: the list of a batch and the object itself. What it names
/// too long a time for is asked for once and named as missing
/// (card_5f2b3cbff5f9).
#[tokio::test]
async fn an_import_waits_for_its_source_on_lfs_objects_too() {
    for refused in [LFS_BATCH, "/texture"] {
        for (status, wait, brought) in [
            ("429 Too Many Requests", "Retry-After: 1\r\n", 1),
            ("403 Forbidden", "Retry-After: 1\r\n", 1),
            ("429 Too Many Requests", "Retry-After: 7200\r\n", 0),
        ] {
            let source = Source::start().await;
            let pointer = source.serve_lfs("a texture");
            source.commit("texture.bin", &pointer, "refs/heads/main");
            source.refuse_once(refused, status, wait);
            // The quick tries of a transfer do not outlast a limit.
            for _ in 0..2 * brought {
                source.refuse_once(refused, status, wait);
            }
            let target = Target::new().await;
            let shown = async {
                loop {
                    let task = rg_db::ops::import_task_ops::find_by_id(&target.db, 1).await;
                    let stage = task
                        .unwrap()
                        .and_then(|task| task.stage)
                        .unwrap_or_default();
                    if stage.contains("LFS") && stage.contains("request limit until") {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            };
            let (mut waited, import) = (false, target.import(&source, "github"));
            tokio::pin!(import, shown);
            let stats = loop {
                tokio::select! {
                    stats = &mut import => break stats.expect("the import"),
                    () = &mut shown, if !waited => waited = true,
                }
            };

            let case = format!("{refused} {status} {wait:?}: {stats:?}");
            assert_eq!(stats.lfs_objects_imported, brought, "{case}");
            assert_eq!(stats.lfs_objects_failed.len(), 1 - brought, "{case}");
            assert_eq!(waited, brought == 1, "{case}");
            let asked = source.take_asked();
            let asked = asked.iter().filter(|path| **path == refused).count();
            assert_eq!(asked, if brought == 1 { 4 } else { 1 }, "{case}");
        }
    }
}

/// The right to create a repository admits an import into one it creates. One
/// that somebody else created under the name since the import was asked for is
/// theirs (card_88c9369d31bd, review W16I-N4).
#[tokio::test]
async fn the_right_to_create_a_repository_opens_none_that_is_there() {
    let source = Source::start().await;
    let target = Target::new().await;
    let boss =
        rg_db::ops::user_ops::create_user(&target.db, "boss", "boss@example.invalid", "", "Boss")
            .await
            .expect("the owner of the organization");
    let crew = rg_db::ops::org_ops::create_org(&target.db, "crew", None, None, boss.id, "public")
        .await
        .expect("the organization");
    rg_db::ops::org_ops::add_org_member(&target.db, crew.id, target.importer, "member")
        .await
        .expect("its member");
    rg_db::ops::org_ops::update_org(&target.db, None, crew.id, None, None, None, Some(true))
        .await
        .expect("members may create repositories");
    let made = rg_core::repo::service::create_repo(
        &target.db,
        boss.id,
        "widgets",
        None,
        true,
        &target.repo_root(),
        Some(crew.id),
    )
    .await
    .expect("a repository the member may not write to");

    let refused = target
        .import_for("crew", None, &source, "git")
        .await
        .expect_err("the member may not write to it");
    assert!(refused.to_string().contains("write"), "{refused:#}");
    let bare = target.repo_root().join("crew/widgets.git");
    assert_eq!(git(&bare, &["for-each-ref"]), "", "it was filled");
    assert_eq!(source.take_asked(), [""; 0], "the source was asked");

    rg_db::ops::repo_ops::delete_by_id(&target.db, made.id)
        .await
        .expect("the name is free again");
    std::fs::remove_dir_all(&bare).unwrap();
    target
        .import_for("crew", None, &source, "git")
        .await
        .expect("a repository of its own");
    assert_ne!(git(&bare, &["for-each-ref"]), "");
}

/// LFS objects the source did not give are asked for again by the next import of
/// it, which finds the repository cloned. A repository that came from somewhere
/// else does not tell a source what it lacks (card_5f2b3cbff5f9).
#[tokio::test]
async fn the_next_import_brings_the_lfs_objects_that_are_missing() {
    let source = Source::start().await;
    let pointer = source.serve_lfs("a texture");
    source.commit("texture.bin", &pointer, "refs/heads/main");
    source.refuse_once(LFS_BATCH, "403 Forbidden", "");
    let target = Target::new().await;
    let first = target.import(&source, "github").await.expect("the clone");
    assert_eq!(first.lfs_objects_failed.len(), 1, "{first:?}");

    let other = Source::start().await;
    other.serve_lfs("a texture");
    target.import(&other, "github").await.expect("another one");
    let asked = other.take_asked();
    assert!(!asked.iter().any(|path| path == LFS_BATCH), "{asked:?}");

    let second = target.import(&source, "github").await.expect("the rest");
    assert!(!second.repo_cloned, "{second:?}");
    assert_eq!(second.lfs_objects_imported, 1, "{second:?}");
    assert!(second.lfs_objects_failed.is_empty(), "{second:?}");

    source.take_asked();
    let third = target.import(&source, "github").await.expect("nothing new");
    assert_eq!(third.lfs_objects_imported, 0, "{third:?}");
    let asked = source.take_asked();
    assert!(!asked.iter().any(|path| path == LFS_BATCH), "{asked:?}");
}

/// A limit that ends too late to wait for ends the import with the time, as it
/// did before anything was waited for (card_88c9369d31bd).
#[tokio::test]
async fn a_long_limit_of_the_source_ends_the_import_with_its_time() {
    let source = Source::start().await;
    source.refuse_once(
        &format!("{GITHUB}/issues"),
        "429 Too Many Requests",
        "Retry-After: 7200\r\n",
    );
    let target = Target::new().await;
    let task = target.ask_for(&source, "github").await;
    assert_eq!(task.status, "failed", "{task:?}");
    let error = task.error.unwrap_or_default();
    assert!(error.contains("start it again after 2"), "{error:?}");
}

/// Two imports into one repository take turns, so the second one finds what the
/// first brought.
#[tokio::test]
async fn two_imports_into_one_repository_take_turns() {
    let source = Source::start().await;
    let head = source.commit("theirs.txt", "theirs\n", "refs/pull/7/head");
    let target = Target::new().await;
    target
        .import(&source, "github")
        .await
        .expect("the repository");
    source.list(
        &format!("{GITHUB}/issues"),
        serde_json::json!([an_issue(1, 1), an_issue(2, 0), an_issue(3, 0)]),
    );
    source.list(
        &format!("{GITHUB}/issues/1/comments"),
        serde_json::json!([a_comment(11)]),
    );
    source.list(
        &format!("{GITHUB}/pulls"),
        serde_json::json!([a_fork_pull_request(7, "open", &source.main(), &head)]),
    );

    let (one, other) = tokio::join!(
        target.import(&source, "github"),
        target.import(&source, "github")
    );
    let (one, other) = (one.expect("one import"), other.expect("the other"));
    for stats in [&one, &other] {
        assert_eq!(stats.completion_stage(), "Import completed", "{stats:?}");
    }
    assert_eq!(one.issues_imported + other.issues_imported, 3);
    assert_eq!(one.issues_already_here + other.issues_already_here, 3);
    assert_eq!(one.prs_imported + other.prs_imported, 1);
    // A `*` in a pattern of git does not cross a `/`.
    let own = git(&target.bare(), &["for-each-ref", "refs/heads/pr-*/**"]);
    assert_eq!(own.lines().count(), 1, "{own}");
    assert_eq!(target.pull_request(7).await.head_branch, "pr-7/feature");
}

/// A repository that goes to another address before the import has it to itself
/// is not the one at the address the import writes to, whether or not the
/// import had to wait for it.
#[tokio::test]
async fn an_import_does_not_write_to_a_repository_that_moved_before_its_turn() {
    let source = Source::start().await;
    let head = source.commit("theirs.txt", "theirs\n", "refs/pull/7/head");
    let target = Target::new().await;
    target
        .import(&source, "github")
        .await
        .expect("the repository");
    let repo_id = target.repo_id().await;
    source.list(
        &format!("{GITHUB}/issues"),
        serde_json::json!([an_issue(1, 0)]),
    );
    source.list(
        &format!("{GITHUB}/pulls"),
        serde_json::json!([a_fork_pull_request(7, "open", &source.main(), &head)]),
    );
    let refs = git(&target.bare(), &["for-each-ref"]);
    let refused = async |import: anyhow::Result<ImportStats>, when: &str| {
        let error = format!("{:#}", import.expect_err(when));
        assert!(error.contains("moved or deleted"), "{when}: {error}");
        assert!(error.contains("importer/widgets"), "{when}: {error}");
        assert_eq!(git(&target.bare(), &["for-each-ref"]), refs, "{when}");
        let issues = issue::Entity::find().all(&target.db).await.unwrap();
        assert!(issues.is_empty(), "{when}: {issues:?}");
    };

    // The task names its repository right before it asks for its turn.
    target
        .db
        .execute_unprepared(
            "CREATE TRIGGER moved AFTER UPDATE OF repo_id ON import_tasks \
             BEGIN UPDATE repositories SET name = 'elsewhere' WHERE id = NEW.repo_id; END",
        )
        .await
        .unwrap();
    let import = target.import(&source, "github").await;
    refused(import, "moved right before its turn").await;

    target
        .db
        .execute_unprepared("DROP TRIGGER moved")
        .await
        .unwrap();
    let import = target.import_into(Some(repo_id), &source, "github").await;
    refused(import, "moved since the import was accepted").await;
}

/// Cancelling an import does not stop git on a thread of its own. While it may
/// still write, the repository is not free for a move or a deletion, and the
/// cancellation has not happened yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_import_keeps_its_repository_until_git_is_done() {
    use rg_core::operation_lock::{take, Subject};

    let source = Source::start().await;
    let head = source.commit("theirs.txt", "theirs\n", "refs/pull/7/head");
    let target = Target::new().await;
    target
        .import(&source, "github")
        .await
        .expect("the repository");
    let repository = Subject::Repository(target.repo_id().await);
    let root = target.repo_root();
    source.list(
        &format!("{GITHUB}/pulls"),
        serde_json::json!([a_fork_pull_request(7, "open", &source.main(), &head)]),
    );

    // Git waits five seconds for whoever holds this file before it makes the branch.
    let held = target.bare().join("refs/heads/pr-7/feature.lock");
    std::fs::create_dir_all(held.parent().unwrap()).unwrap();
    std::fs::write(&held, "").unwrap();

    let origin = std::slice::from_ref(&source.origin);
    let workers = rg_core::import::service::ImportWorkerRegistry::default();
    let task = start_import(
        &target.db,
        &workers,
        target.importer,
        "github".to_string(),
        format!("{}/team/widgets", source.origin),
        ImportTarget::named(&target.db, "importer", "widgets")
            .await
            .unwrap(),
        None,
        Default::default(),
        false,
        false,
        true,
        false,
        false,
        false,
        false,
        &TrustedImportOrigins::parse(origin).expect("trust the local source"),
        &ImportTransportPolicy::parse(origin).expect("allow its plain HTTP"),
        &root,
        Default::default(),
    )
    .await
    .expect("the import is accepted");
    let repo_id = target.repo_id().await;
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        while !rg_db::ops::imported_object_ops::is_claimed_branch(
            &target.db,
            repo_id,
            "pr-7/feature",
        )
        .await
        .unwrap()
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the import gets to the branch");
    // From the claim to git there is only a queue.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    let cancelled = tokio::spawn({
        let workers = workers.clone();
        async move { workers.cancel_and_wait(task.id).await }
    });
    for _ in 0..20 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            take(&root, repository).await.is_err(),
            "the repository was given away with git still writing to it"
        );
        assert!(!cancelled.is_finished(), "git may still write");
    }

    std::fs::remove_file(&held).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(60), cancelled)
        .await
        .expect("the import ends with git")
        .unwrap()
        .expect("it is cancelled");
    assert_eq!(target.branch("pr-7/feature"), Some(head));
    take(&root, repository)
        .await
        .expect("nobody writes to it any more");
}

/// A CI engine that is asked whether a workflow wants the event and says no:
/// the question comes only once the gate let the head through.
#[derive(Default)]
struct AskedForCi(Mutex<Vec<String>>);

impl rg_core::ci::CiTrigger for AskedForCi {
    fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
        true
    }

    fn has_workflow_for_event(&self, query: rg_core::ci::WorkflowEventQuery<'_>) -> bool {
        self.0.lock().unwrap().push(query.commit_sha.to_string());
        false
    }

    fn trigger_pipeline<'a>(
        &'a self,
        _params: rg_core::ci::TriggerPipelineParams<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<i64>> + Send + 'a>> {
        Box::pin(async { anyhow::bail!("no workflow asked for this event") })
    }

    fn resume_pipeline<'a>(
        &'a self,
        _params: rg_core::ci::ResumePipelineParams<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
}

/// An imported fork's branch is in this repository, and its code is still what
/// somebody without write access sent. Its CI waits for a person to approve the
/// exact commit, as a fork's does (card_e0da85bcaa76).
#[tokio::test]
async fn ci_of_an_imported_fork_waits_for_an_approval_of_the_commit() {
    let source = Source::start().await;
    let head = source.commit("theirs.txt", "theirs\n", "refs/pull/7/head");
    source.list(
        &format!("{GITHUB}/pulls"),
        serde_json::json!([a_fork_pull_request(7, "open", &source.main(), &head)]),
    );
    let target = Target::new().await;
    target.import(&source, "github").await.expect("the import");

    let engine = AskedForCi::default();
    let asked = async || {
        let ci = rg_core::pull_request::PipelineCi {
            trigger: &engine,
            write_pool: None,
            notifier: None,
            docker_enabled: false,
            external_runners: false,
            allow_host_runner: false,
            jwt_secret: None,
            encryption_key: None,
            external_url: None,
            storage_limits: Default::default(),
        };
        let pr = target.pull_request(7).await;
        rg_core::pull_request::trigger_pull_request_ci_for_action(
            &target.db,
            &target.repo_root(),
            &pr,
            None,
            None,
            &ci,
            None,
        )
        .await
        .expect("it runs or it waits");
        std::mem::take(&mut *engine.0.lock().unwrap())
    };
    assert!(asked().await.is_empty(), "nobody approved this code");

    let pr = target.pull_request(7).await;
    rg_core::pull_request::approve_pull_request_ci(&target.db, &pr, target.importer, Some(&head))
        .await
        .expect("the owner approves the commit");
    assert_eq!(asked().await, [head]);

    let next = target.branch("main").expect("a commit nobody approved");
    rg_core::pull_request::refresh_open_heads(
        &target.db,
        target.repo_id().await,
        &pr.head_branch,
        Some(&next),
        |_| std::future::ready(Ok(rg_core::pull_request::HeadConsent::Stands)),
    )
    .await
    .expect("a push to the branch");
    assert!(asked().await.is_empty(), "the approval was for one commit");
}

/// Gitea and Forgejo answer GitHub's calls, so an import from one brings what
/// was asked for and not the repository alone (card_e0da85bcaa76).
#[tokio::test]
async fn a_gitea_import_brings_the_issues_and_pull_requests_asked_for() {
    let source = Source::start().await;
    let head = source.commit("feature.txt", "merged\n", "refs/pull/3/head");
    let milestone = serde_json::json!({
        "id": 5, "title": "v1", "description": "", "state": "open", "due_on": null,
        "created_at": "2024-01-01T00:00:00Z", "updated_at": null, "closed_at": null
    });
    let bug = serde_json::json!({"id": 1, "name": "bug", "color": "ee0701", "description": ""});
    source.list(&format!("{GITEA}/labels"), serde_json::json!([bug]));
    source.list(
        &format!("{GITEA}/milestones"),
        serde_json::json!([milestone]),
    );
    let mut issue = an_issue(1, 1);
    issue["labels"] = serde_json::json!([bug]);
    issue["milestone"] = milestone;
    source.list(&format!("{GITEA}/issues"), serde_json::json!([issue]));
    source.list(
        &format!("{GITEA}/issues/1/comments"),
        serde_json::json!([a_comment(11)]),
    );
    let mut merged = a_merged_pull_request(3, &head);
    merged["merge_base"] = source.main().into();
    source.list(&format!("{GITEA}/pulls"), serde_json::json!([merged]));
    let target = Target::new().await;

    let task = target.ask_for(&source, "gitea").await;
    assert_eq!(
        (task.status.as_str(), task.stage.as_deref()),
        ("completed", Some("Import completed")),
        "{task:?}"
    );
    let issues = issue::Entity::find().all(&target.db).await.unwrap();
    assert_eq!(issues.len(), 1, "{task:?}");
    let milestones = milestone::Entity::find().all(&target.db).await.unwrap();
    assert_eq!(milestones.len(), 1);
    assert_eq!(issues[0].milestone_id, Some(milestones[0].id));
    let labels = label::Entity::find().all(&target.db).await.unwrap();
    assert_eq!(labels.len(), 1);
    assert_eq!(target.pull_request(3).await.state, "merged");
    assert_eq!(target.changed(3).await.unwrap(), ["feature.txt"]);
}

/// A branch of a fork is not the branch of the same name here. The pull request
/// shows and keeps the fork's commit, whatever is pushed to that branch, and a
/// second import adds nothing (card_e0da85bcaa76).
#[tokio::test]
async fn a_fork_pull_request_is_not_taken_for_the_branch_of_its_name() {
    for (platform, pulls) in [
        ("github", format!("{GITHUB}/pulls")),
        ("gitea", format!("{GITEA}/pulls")),
        ("gitlab", format!("{GITLAB}/merge_requests")),
    ] {
        let source = Source::start().await;
        source.commit("ours.txt", "ours\n", "refs/heads/feature");
        let kept = match platform {
            "gitlab" => "refs/merge-requests/7/head",
            _ => "refs/pull/7/head",
        };
        let head = source.commit("theirs.txt", "theirs\n", kept);
        if platform == "gitlab" {
            source.list(
                &format!("{GITLAB}/merge_requests/7/approvals"),
                serde_json::json!({"approved_by": []}),
            );
            source.list(
                &pulls,
                serde_json::json!([{
                    "id": 70, "iid": 7, "title": "from a fork", "description": null,
                    "state": "opened", "merged_at": null, "author": null,
                    "source_branch": "feature", "target_branch": "main",
                    "source_project_id": 2, "target_project_id": 1, "labels": [],
                    "milestone": null, "created_at": "2024-01-05T00:00:00Z",
                    "updated_at": "2024-01-06T00:00:00Z", "closed_at": null, "sha": head
                }]),
            );
        } else {
            source.list(
                &pulls,
                serde_json::json!([a_fork_pull_request(7, "open", &source.main(), &head)]),
            );
        }
        let target = Target::new().await;
        target.import(&source, platform).await.expect("the import");

        let imported = target.pull_request(7).await;
        assert_eq!(imported.state, "open", "{platform}");
        assert_ne!(imported.head_branch, "feature", "{platform}");
        assert_eq!(imported.head_sha.as_deref(), Some(head.as_str()));
        assert_eq!(target.branch(&imported.head_branch), Some(head.clone()));
        assert_eq!(
            target.changed(7).await.expect("its diff"),
            ["theirs.txt"],
            "{platform}"
        );

        // What a push to `feature` does to the pull requests opened from it.
        let ours = target.branch("feature").expect("the source's own branch");
        rg_core::pull_request::refresh_open_heads(
            &target.db,
            target.repo_id().await,
            "feature",
            Some(&ours),
            |_| std::future::ready(Ok(rg_core::pull_request::HeadConsent::Stands)),
        )
        .await
        .expect("a push to `feature`");
        let after = target.pull_request(7).await;
        assert_eq!(after.head_sha.as_deref(), Some(head.as_str()), "{platform}");

        let branches = git(&target.bare(), &["for-each-ref", "refs/heads/"]);
        target.import(&source, platform).await.expect("a repeat");
        assert_eq!(
            pull_request::Entity::find()
                .all(&target.db)
                .await
                .unwrap()
                .len(),
            1,
            "{platform}"
        );
        assert_eq!(
            git(&target.bare(), &["for-each-ref", "refs/heads/"]),
            branches,
            "{platform}"
        );
    }
}

/// A fork's pull request that is over names the fork's branch, which is no
/// branch here, and is read from its commits. One that is open and whose commit
/// the source did not give cannot be merged, so it is not shown as if it could.
#[tokio::test]
async fn a_fork_pull_request_without_a_branch_here_does_not_borrow_one() {
    let source = Source::start().await;
    source.commit("ours.txt", "ours\n", "refs/heads/feature");
    let closed = source.commit("theirs.txt", "theirs\n", "refs/pull/8/head");
    let missing = "9".repeat(40);
    source.list(
        &format!("{GITHUB}/pulls"),
        serde_json::json!([
            a_fork_pull_request(8, "closed", &source.main(), &closed),
            a_fork_pull_request(9, "open", &source.main(), &missing)
        ]),
    );
    let target = Target::new().await;
    let stats = target.import(&source, "github").await.expect("the import");

    let imported = target.pull_request(8).await;
    assert_eq!(imported.head_branch, "mallory:feature");
    assert_eq!(target.changed(8).await.unwrap(), ["theirs.txt"]);

    let imported = target.pull_request(9).await;
    assert_eq!(imported.state, "closed");
    assert_eq!(imported.head_branch, "mallory:feature");
    let error = target.changed(9).await.expect_err("nothing to show");
    assert!(
        rg_core::error::client_facing_message(&error).is_some(),
        "a missing branch is not this server's failure: {error:#}"
    );
    assert!(
        stats.completion_stage().contains("1 open pull request(s)"),
        "{}",
        stats.completion_stage()
    );
}

/// Gitea refuses the list of a feature the repository has turned off, and lets
/// an issue carry a label of its organization that the repository's own list
/// leaves out. Neither ends the import; a refusal of a list the source does
/// have still does.
#[tokio::test]
async fn a_gitea_repository_with_features_turned_off_is_imported() {
    let source = Source::start().await;
    let mut issue = an_issue(1, 0);
    issue["labels"] = serde_json::json!([
        {"id": 9, "name": "org/urgent", "color": "ee0701", "description": ""}
    ]);
    source.list(&format!("{GITEA}/issues"), serde_json::json!([issue]));
    let refused = (
        "404 Not Found",
        String::new(),
        r#"{"message":"not found"}"#.to_string(),
    );
    source.answer(&format!("{GITEA}/pulls"), refused.clone());
    source.answer(&format!("{GITEA}/releases"), refused);
    let mut repository = a_repository(1, "team");
    repository["has_issues"] = true.into();
    repository["has_pull_requests"] = false.into();
    repository["has_releases"] = true.into();
    source.list(GITEA, repository.clone());
    let target = Target::new().await;

    target
        .import(&source, "gitea")
        .await
        .expect_err("the source has releases and did not list them");

    repository["has_releases"] = false.into();
    source.list(GITEA, repository);
    let target = Target::new().await;
    target.import(&source, "gitea").await.expect("the import");
    let labels = label::Entity::find().all(&target.db).await.unwrap();
    assert_eq!(
        labels
            .iter()
            .map(|label| label.name.as_str())
            .collect::<Vec<_>>(),
        ["org/urgent"]
    );
    assert_eq!(
        issue::Entity::find().all(&target.db).await.unwrap().len(),
        1
    );
}

/// Finding 8: an unknown label on a GitLab merge request or issue refreshes
/// the source label catalog once. If the label is present on refresh, it is
/// imported and attached; if it is still absent, the failure is recorded for
/// that single MR/issue and the remaining MRs/issues continue importing.
#[tokio::test]
async fn gitlab_unknown_mr_and_issue_labels_refresh_catalog_once_and_continue_import() {
    let gl_issue = |iid: i64, labels: &[&str]| {
        serde_json::json!({
            "id": 100 + iid, "iid": iid, "title": format!("issue {iid}"), "description": null,
            "state": "opened", "labels": labels, "milestone": null, "author": null,
            "assignees": [], "user_notes_count": 0, "closed_at": null,
            "merge_request_count": null, "has_tasks": null,
            "created_at": format!("2024-01-0{iid}T00:00:00Z"),
            "updated_at": format!("2024-01-0{iid}T00:00:00Z")
        })
    };
    let gl_mr = |iid: i64, head: &str, labels: &[&str]| {
        serde_json::json!({
            "id": 200 + iid, "iid": iid, "title": format!("mr {iid}"), "description": null,
            "state": "opened", "merged_at": null, "author": null,
            "source_branch": format!("feat-{iid}"), "target_branch": "main",
            "source_project_id": 1, "target_project_id": 1, "labels": labels,
            "milestone": null,
            "created_at": format!("2024-01-0{iid}T00:00:00Z"),
            "updated_at": format!("2024-01-0{iid}T00:00:00Z"),
            "closed_at": null, "sha": head
        })
    };
    let gl_label = |id: i64, name: &str, color: &str| {
        serde_json::json!({
            "id": id, "name": name, "color": color, "text_color": null, "description": null
        })
    };

    // Part 1: label stays absent even after refreshing the catalog once.
    // MR !1 (and issue #1) fail individually; MR !2 (and issue #2) import cleanly.
    {
        let source = Source::start().await;
        let head1 = source.commit("f1.txt", "1\n", "refs/merge-requests/1/head");
        let head2 = source.commit("f2.txt", "2\n", "refs/merge-requests/2/head");
        source.list(
            &format!("{GITLAB}/labels"),
            serde_json::json!([gl_label(1, "bug", "#ee0701")]),
        );
        source.list(
            &format!("{GITLAB}/issues"),
            serde_json::json!([gl_issue(1, &["ghost-issue-label"]), gl_issue(2, &["bug"]),]),
        );
        source.list(
            &format!("{GITLAB}/merge_requests"),
            serde_json::json!([
                gl_mr(1, &head1, &["ghost-mr-label"]),
                gl_mr(2, &head2, &["bug"]),
            ]),
        );
        for iid in [1, 2] {
            source.list(
                &format!("{GITLAB}/merge_requests/{iid}/approvals"),
                serde_json::json!({"approved_by": []}),
            );
        }

        let target = Target::new().await;
        let stats = target
            .import(&source, "gitlab")
            .await
            .expect("unknown GitLab label must not abort the import");

        assert_eq!(stats.issues_imported, 1);
        assert_eq!(stats.prs_imported, 1);
        assert_eq!(
            stats
                .issues_failed
                .iter()
                .map(|f| f.source.as_str())
                .collect::<Vec<_>>(),
            ["issue #1"]
        );
        assert_eq!(
            stats
                .prs_failed
                .iter()
                .map(|f| f.source.as_str())
                .collect::<Vec<_>>(),
            ["merge request !1"]
        );
        let stage = stats.completion_stage();
        assert!(
            stage.contains("1 issue(s)") && stage.contains("1 pull request(s)"),
            "completion stage must report both refused objects: {stage}"
        );

        let prs = pull_request::Entity::find().all(&target.db).await.unwrap();
        assert_eq!(prs.len(), 1);
        assert_eq!(prs[0].number, 2);
        let pr_labels =
            rg_db::ops::pr_label_ops::get_label_names_by_pr_ids(&target.db, &[prs[0].id])
                .await
                .unwrap();
        assert_eq!(pr_labels.get(&prs[0].id).unwrap(), &vec!["bug".to_string()]);

        let issues = issue::Entity::find().all(&target.db).await.unwrap();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].number, 2);

        // Catalog was fetched in Step 2, refreshed once in issues, and once in MRs.
        let labels_path = format!("{GITLAB}/labels");
        let label_fetches = source
            .take_asked()
            .into_iter()
            .filter(|p| p == &labels_path)
            .count();
        assert_eq!(
            label_fetches, 3,
            "expected Step 2 + 1 issue refresh + 1 MR refresh"
        );
    }

    // Part 2: a label created on GitLab after Step 2 appears when the catalog
    // is refreshed once during MR import — both MR !1 and MR !2 succeed.
    {
        let source = Source::start().await;
        let head1 = source.commit("f1.txt", "1\n", "refs/merge-requests/1/head");
        let head2 = source.commit("f2.txt", "2\n", "refs/merge-requests/2/head");
        let labels_path = format!("{GITLAB}/labels");
        // First response (Step 2): only `bug`.
        source
            .refusals
            .lock()
            .unwrap()
            .entry(labels_path.clone())
            .or_default()
            .push_back((
                "200 OK",
                String::new(),
                serde_json::json!([gl_label(1, "bug", "#ee0701")]).to_string(),
            ));
        // Second response (catalog refresh): `bug` + newly created `late-mr`.
        source.list(
            &labels_path,
            serde_json::json!([
                gl_label(1, "bug", "#ee0701"),
                gl_label(2, "late-mr", "#0075ca"),
            ]),
        );
        source.list(
            &format!("{GITLAB}/issues"),
            serde_json::json!([gl_issue(1, &["bug"])]),
        );
        source.list(
            &format!("{GITLAB}/merge_requests"),
            serde_json::json!([gl_mr(1, &head1, &["late-mr"]), gl_mr(2, &head2, &["bug"]),]),
        );
        for iid in [1, 2] {
            source.list(
                &format!("{GITLAB}/merge_requests/{iid}/approvals"),
                serde_json::json!({"approved_by": []}),
            );
        }

        let target = Target::new().await;
        let stats = target
            .import(&source, "gitlab")
            .await
            .expect("late GitLab label must be discovered on single catalog refresh");

        assert!(stats.prs_failed.is_empty(), "{:?}", stats.prs_failed);
        assert!(stats.issues_failed.is_empty(), "{:?}", stats.issues_failed);
        assert_eq!(stats.prs_imported, 2);
        assert_eq!(stats.labels_imported, 2);

        let prs = pull_request::Entity::find().all(&target.db).await.unwrap();
        let pr1 = prs.iter().find(|p| p.number == 1).expect("MR !1 imported");
        let pr2 = prs.iter().find(|p| p.number == 2).expect("MR !2 imported");
        let pr_labels =
            rg_db::ops::pr_label_ops::get_label_names_by_pr_ids(&target.db, &[pr1.id, pr2.id])
                .await
                .unwrap();
        assert_eq!(
            pr_labels.get(&pr1.id).unwrap(),
            &vec!["late-mr".to_string()]
        );
        assert_eq!(pr_labels.get(&pr2.id).unwrap(), &vec!["bug".to_string()]);

        let label_fetches = source
            .take_asked()
            .into_iter()
            .filter(|p| p == &labels_path)
            .count();
        assert_eq!(label_fetches, 2, "expected Step 2 + exactly one refresh");
    }
}
