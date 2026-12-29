//! card_1e8e51a9cbe8: what a service of `rg-core` reads or writes is in the
//! repository the request was let in to, whoever has its name by then.

use sea_orm::{ActiveModelTrait as _, EntityTrait as _, Set};

use crate::common::{
    create_initialised_repo, insert_pull_request,
    name_swap::{assert_never_theirs, swap_names, OURS, PATIENCE, THEIRS},
    register_full, spawn_test_app_with_db, spawn_test_app_with_db_and_repo_root,
};

/// The repositories `app` and `other` of one person, and a token for `app` alone.
struct Fixture {
    base: String,
    db: rg_db::DatabaseConnection,
    session: String,
    token: String,
    alice_id: i64,
    ids: [i64; 2],
}

impl Fixture {
    async fn new() -> Self {
        let (base, db) = spawn_test_app_with_db().await;
        let (session, alice_id) = register_full(&base, "alice", "alice@example.com").await;
        let app = create_initialised_repo(&base, &session, "app").await;
        let other = create_initialised_repo(&base, &session, "other").await;
        let mut fixture = Self {
            base,
            db,
            session,
            token: String::new(),
            alice_id,
            ids: [app, other],
        };
        let token = fixture
            .make(
                "users/tokens",
                serde_json::json!({
                    "name": "confined", "scopes": "repo", "repositories": ["alice/app"],
                }),
            )
            .await;
        fixture.token = token["token"].as_str().unwrap().to_string();
        fixture
    }

    /// Each repository with what its answers have in them.
    fn marked() -> [(&'static str, &'static str); 2] {
        [("app", OURS), ("other", THEIRS)]
    }

    /// Create something as the owner of both.
    async fn make(&self, path: &str, body: serde_json::Value) -> serde_json::Value {
        let made = reqwest::Client::new()
            .post(format!("{}/api/v1/{path}", self.base))
            .bearer_auth(&self.session)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = made.status();
        let made = made.json().await.unwrap();
        assert_eq!(status, 201, "{path}: {made}");
        made
    }

    /// A request with the token, to a path under the name `app`.
    fn ask(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        reqwest::Client::new()
            .request(
                method,
                format!("{}/api/v1/repos/alice/app/{path}", self.base),
            )
            .bearer_auth(&self.token)
    }

    fn get(&self, path: &str) -> reqwest::RequestBuilder {
        self.ask(reqwest::Method::GET, path)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_issue_is_one_of_the_repository_the_request_was_let_in_to() {
    let f = Fixture::new().await;
    let mut issues = Vec::new();
    for (repo, mark) in Fixture::marked() {
        for label in ["bug", mark] {
            f.make(
                &format!("repos/alice/{repo}/labels"),
                serde_json::json!({ "name": label, "color": "#ff0000" }),
            )
            .await;
        }
        let issue = f
            .make(
                &format!("repos/alice/{repo}/issues"),
                serde_json::json!({ "title": mark, "labels": ["bug", mark] }),
            )
            .await;
        assert_eq!(issue["number"], 1);
        issues.push(issue["id"].as_i64().unwrap());
        f.make(
            &format!("repos/alice/{repo}/issues/1/comments"),
            serde_json::json!({ "body": mark }),
        )
        .await;
    }

    let mcp = reqwest::Client::new()
        .post(format!("{}/api/v1/mcp", f.base))
        .bearer_auth(&f.token)
        .json(&serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {
                "name": "get_issue",
                "arguments": { "owner": "alice", "repo": "app", "number": 1 },
            },
        }));
    let for_an_agent = reqwest::Client::new()
        .get(format!("{}/api/v1/ai/repos/alice/app/issues", f.base))
        .bearer_auth(&f.token);
    let own = vec![
        ("the issues", f.get("issues")),
        ("the issues of a label", f.get("issues?labels=bug")),
        ("the issues for an agent", for_an_agent),
        ("an issue", f.get("issues/1")),
        ("an issue over MCP", mcp),
        ("its labels", f.get("issues/1/labels")),
        ("its comments", f.get("issues/1/comments")),
        (
            "an edit",
            f.ask(reqwest::Method::PATCH, "issues/1")
                .json(&serde_json::json!({ "body": "edited" })),
        ),
        (
            "a comment",
            f.ask(reqwest::Method::POST, "issues/1/comments")
                .json(&serde_json::json!({ "body": OURS })),
        ),
    ];
    assert_never_theirs(&f.db, f.ids, own, Vec::new()).await;

    let theirs = rg_db::entities::issue::Entity::find_by_id(issues[1])
        .one(&f.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(theirs.body, None, "the issue of the other was edited");
    let comments = rg_db::ops::issue_comment_ops::list_page_by_issue(&f.db, theirs.id, None, None)
        .await
        .unwrap();
    assert_eq!(comments.len(), 1, "a comment went to the other");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_label_is_one_of_the_repository_the_request_was_let_in_to() {
    let f = Fixture::new().await;
    let mut labels = Vec::new();
    for (repo, mark) in Fixture::marked() {
        let label = f
            .make(
                &format!("repos/alice/{repo}/labels"),
                serde_json::json!({ "name": mark, "color": "#ff0000" }),
            )
            .await;
        labels.push(label["id"].as_i64().unwrap());
    }

    // The second time its name is taken, and the refusal says which.
    let another = serde_json::json!({ "name": format!("{OURS}-too"), "color": "#00ff00" });
    let own = vec![
        ("the labels", f.get("labels")),
        ("a label", f.get(&format!("labels/{}", labels[0]))),
        (
            "a new label",
            f.ask(reqwest::Method::POST, "labels").json(&another),
        ),
    ];
    let theirs = format!("labels/{}", labels[1]);
    let foreign = vec![
        ("their label", f.get(&theirs)),
        (
            "an edit of their label",
            f.ask(reqwest::Method::PATCH, &theirs)
                .json(&serde_json::json!({ "color": "#0000ff" })),
        ),
    ];
    assert_never_theirs(&f.db, f.ids, own, foreign).await;

    let theirs = rg_db::ops::label_ops::list_by_repo(&f.db, f.ids[1])
        .await
        .unwrap();
    let theirs: Vec<_> = theirs
        .iter()
        .map(|label| (label.name.as_str(), label.color.as_str()))
        .collect();
    assert_eq!(theirs, [(THEIRS, "#ff0000")], "the labels of the other");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_review_is_one_of_the_repository_the_request_was_let_in_to() {
    use rg_db::entities::{pr_review, review_comment};

    let f = Fixture::new().await;
    let now = chrono::Utc::now();
    for (repo_id, (_, mark)) in f.ids.into_iter().zip(Fixture::marked()) {
        let pr_id = insert_pull_request(&f.db, repo_id, f.alice_id, 1).await;
        let review = pr_review::ActiveModel {
            pr_id: Set(pr_id),
            repo_id: Set(repo_id),
            reviewer_id: Set(f.alice_id),
            action: Set("comment".to_string()),
            body: Set(Some(mark.to_string())),
            created_at: Set(now),
            ..Default::default()
        }
        .insert(&f.db)
        .await
        .unwrap();
        review_comment::ActiveModel {
            review_id: Set(review.id),
            pr_id: Set(pr_id),
            author_id: Set(f.alice_id),
            path: Set("README.md".to_string()),
            line: Set(Some(1)),
            body: Set(mark.to_string()),
            commit_named: Set(false),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&f.db)
        .await
        .unwrap();
    }

    let own = vec![
        ("the reviews", f.get("pulls/1/reviews")),
        ("the comments on lines", f.get("pulls/1/comments")),
    ];
    assert_never_theirs(&f.db, f.ids, own, Vec::new()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_protection_rule_is_one_of_the_repository_the_request_was_let_in_to() {
    let f = Fixture::new().await;
    let mut rules = Vec::new();
    for (repo, mark) in Fixture::marked() {
        let rule = f
            .make(
                &format!("repos/alice/{repo}/branches/protection"),
                serde_json::json!({ "branch_name": mark }),
            )
            .await;
        rules.push(rule["id"].as_i64().unwrap());
    }

    let rule = |id: i64| f.get(&format!("branches/protection/{id}"));
    let own = vec![
        ("the rules", f.get("branches/protection")),
        ("a rule", rule(rules[0])),
    ];
    let foreign = vec![("their rule", rule(rules[1]))];
    assert_never_theirs(&f.db, f.ids, own, foreign).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_collaborator_is_one_of_the_repository_the_request_was_let_in_to() {
    let f = Fixture::new().await;
    for (repo, mark) in Fixture::marked() {
        register_full(&f.base, mark, &format!("{mark}@example.com")).await;
        f.make(
            &format!("repos/alice/{repo}/collaborators"),
            serde_json::json!({ "username": mark, "permission": "read" }),
        )
        .await;
    }

    let own = vec![("the collaborators", f.get("collaborators"))];
    assert_never_theirs(&f.db, f.ids, own, Vec::new()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pull_request_is_one_of_the_repository_the_request_was_let_in_to() {
    use rg_db::entities::{pr_review, pull_request};

    let f = Fixture::new().await;
    let (_, bob_id) = register_full(&f.base, "bob", "bob@example.com").await;
    let mut pulls = Vec::new();
    for ((repo_id, author_id), (_, mark)) in f
        .ids
        .into_iter()
        .zip([f.alice_id, bob_id])
        .zip(Fixture::marked())
    {
        let id = insert_pull_request(&f.db, repo_id, author_id, 1).await;
        let titled = pull_request::ActiveModel {
            id: Set(id),
            title: Set(mark.to_string()),
            ..Default::default()
        };
        titled.update(&f.db).await.unwrap();
        pulls.push(id);
    }

    let for_an_agent = reqwest::Client::new()
        .get(format!("{}/api/v1/ai/repos/alice/app/prs", f.base))
        .bearer_auth(&f.token);
    let own = vec![
        ("the pull requests", f.get("pulls")),
        ("the pull requests for an agent", for_an_agent),
        ("a pull request", f.get("pulls/1")),
        (
            "an edit",
            f.ask(reqwest::Method::PATCH, "pulls/1")
                .json(&serde_json::json!({ "body": "edited" })),
        ),
    ];
    assert_never_theirs(&f.db, f.ids, own, Vec::new()).await;
    let theirs = pull_request::Entity::find_by_id(pulls[1])
        .one(&f.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        theirs.body, None,
        "the pull request of the other was edited"
    );

    // Nobody approves their own pull request. That of the other is not Alice's.
    let swapping = tokio::spawn(swap_names(f.db.clone(), f.ids[0], f.ids[1]));
    let approve = f
        .ask(reqwest::Method::POST, "pulls/1/reviews")
        .json(&serde_json::json!({ "action": "approve" }));
    let mut answers = std::collections::BTreeMap::<u16, usize>::new();
    let until = std::time::Instant::now() + PATIENCE;
    while answers.values().sum::<usize>() < 80
        || answers.len() < 2 && std::time::Instant::now() < until
    {
        let answer = approve.try_clone().unwrap().send().await.unwrap();
        *answers.entry(answer.status().as_u16()).or_default() += 1;
    }
    swapping.abort();
    let reviews = pr_review::Entity::find().all(&f.db).await.unwrap();
    assert!(reviews.is_empty(), "{answers:?}: {reviews:?}");
    assert_eq!(answers.into_keys().collect::<Vec<_>>(), [400, 404]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_status_is_one_of_the_repository_the_request_was_let_in_to() {
    let f = Fixture::new().await;
    let sha = "a".repeat(40);
    let now = chrono::Utc::now();
    for (repo_id, (_, mark)) in f.ids.into_iter().zip(Fixture::marked()) {
        rg_db::entities::commit_status::ActiveModel {
            repo_id: Set(repo_id),
            sha: Set(sha.clone()),
            state: Set("success".to_string()),
            context: Set(mark.to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&f.db)
        .await
        .unwrap();
    }

    let own = vec![
        ("the statuses", f.get(&format!("commits/{sha}/statuses"))),
        ("their sum", f.get(&format!("commits/{sha}/status"))),
    ];
    assert_never_theirs(&f.db, f.ids, own, Vec::new()).await;
}

/// The repository is renamed when the pull request is written, and another one
/// takes its name.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_owners_of_the_code_are_those_of_the_repository_of_the_pull_request() {
    use sea_orm::ConnectionTrait as _;

    let (base, db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (session, _) = register_full(&base, "alice", "alice@example.com").await;
    let (_, ours) = register_full(&base, OURS, "ours@example.com").await;
    register_full(&base, THEIRS, "theirs@example.com").await;
    let app = create_initialised_repo(&base, &session, "app").await;

    let of = |name: &str| repo_root.join(format!("alice/{name}.git"));
    let copied = std::process::Command::new("cp")
        .args([
            "-r".as_ref(),
            of("app").as_os_str(),
            of("moved").as_os_str(),
        ])
        .status();
    assert!(copied.expect("cp runs").success());
    for (name, owner) in [("moved", OURS), ("app", THEIRS)] {
        let work = tempfile::tempdir().unwrap();
        let bare = of(name);
        let git = |args: &[&str]| {
            let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
            let done = gateway.run(args, Some(work.path())).unwrap();
            assert!(done.success(), "git {args:?}: {}", done.stderr_str());
        };
        let commit = |file: &str, says: &str| {
            std::fs::write(work.path().join(file), says).unwrap();
            git(&["add", file]);
            let by = ["-c", "user.name=A", "-c", "user.email=a@example.com"];
            git(&[&by[..], &["commit", "-q", "-m", file]].concat());
        };
        git(&["clone", "-q", bare.to_str().unwrap(), "."]);
        commit("CODEOWNERS", &format!("* @{owner}\n"));
        git(&["push", "-q", "origin", "HEAD"]);
        git(&["checkout", "-q", "-b", "feature"]);
        commit("new.txt", "new\n");
        git(&["push", "-q", "origin", "HEAD"]);
    }
    db.execute_unprepared(&format!(
        "CREATE TRIGGER renamed AFTER INSERT ON pull_requests
         BEGIN UPDATE repositories SET name = 'moved' WHERE id = {app}; END"
    ))
    .await
    .unwrap();

    let made = reqwest::Client::new()
        .post(format!("{base}/api/v1/repos/alice/app/pulls"))
        .bearer_auth(&session)
        .json(&serde_json::json!({ "title": "t", "head": "feature", "base": "main" }))
        .send()
        .await
        .unwrap();
    let status = made.status();
    let made = made.json::<serde_json::Value>().await.unwrap();
    assert_eq!(status, 201, "{made}");
    let asked = rg_db::ops::pr_reviewer_request_ops::list_by_pr(&db, made["id"].as_i64().unwrap())
        .await
        .unwrap();
    let asked: Vec<_> = asked.iter().map(|request| request.reviewer_id).collect();
    assert_eq!(asked, [ours]);
}
