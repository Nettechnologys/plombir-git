//! Integration tests for Wiki endpoints + revision history.
//!
//! Guards:
//!   POST   /repos/:o/:r/wiki                   — create page
//!   GET    /repos/:o/:r/wiki                   — list pages
//!   DELETE /repos/:o/:r/wiki?title=             — delete a page no address names
//!   GET    /repos/:o/:r/wiki/:title            — get page
//!   PATCH  /repos/:o/:r/wiki/:title            — update page (saves revision)
//!   DELETE /repos/:o/:r/wiki/:title            — delete page
//!   GET    /repos/:o/:r/wiki/:title/history    — list revisions
//!   GET    /repos/:o/:r/wiki/:title/revisions/:id — get single revision

use crate::common::{create_repo, register_user, spawn_test_app};

const PW: &str = "Qz7$wRtm";

async fn setup(suffix: &str) -> (String, String, String, String) {
    let base = spawn_test_app().await;
    let owner = format!("wikiuser{suffix}");
    let token = register_user(&base, &owner, &format!("wikiuser{suffix}@example.com"), PW).await;
    let repo = format!("wikirepo{suffix}");
    create_repo(&base, &token, &repo).await;
    (base, token, owner, repo)
}

#[tokio::test]
async fn test_wiki_create_and_get() {
    let (base, token, owner, repo) = setup("1").await;
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("{}/api/v1/repos/{}/{}/wiki", base, owner, repo))
        .bearer_auth(&token)
        .json(&serde_json::json!({"title": "Home", "content": "# Welcome"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        201,
        "create wiki page failed: {}",
        resp.status()
    );
    let page: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(page["title"], "Home");
    assert_eq!(page["content"], "# Welcome");

    let resp = client
        .get(format!(
            "{}/api/v1/repos/{}/{}/wiki/Home",
            base, owner, repo
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let got: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(got["content"], "# Welcome");
}

#[tokio::test]
async fn test_wiki_list_pages() {
    let (base, token, owner, repo) = setup("2").await;
    let client = reqwest::Client::new();

    for title in &["Alpha", "Beta", "Gamma"] {
        client
            .post(format!("{}/api/v1/repos/{}/{}/wiki", base, owner, repo))
            .bearer_auth(&token)
            .json(&serde_json::json!({"title": title, "content": format!("# {}", title)}))
            .send()
            .await
            .unwrap();
    }

    let resp = client
        .get(format!("{}/api/v1/repos/{}/{}/wiki", base, owner, repo))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let pages: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(pages.as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn test_wiki_update_page() {
    let (base, token, owner, repo) = setup("3").await;
    let client = reqwest::Client::new();

    client
        .post(format!("{}/api/v1/repos/{}/{}/wiki", base, owner, repo))
        .bearer_auth(&token)
        .json(&serde_json::json!({"title": "Guide", "content": "v1"}))
        .send()
        .await
        .unwrap();

    let resp = client
        .patch(format!(
            "{}/api/v1/repos/{}/{}/wiki/Guide",
            base, owner, repo
        ))
        .bearer_auth(&token)
        .json(&serde_json::json!({"content": "v2", "message": "Updated guide"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "update failed: {}", resp.status());
    let page: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(page["content"], "v2");
}

#[tokio::test]
async fn test_wiki_revision_history() {
    let (base, token, owner, repo) = setup("4").await;
    let client = reqwest::Client::new();

    // Create page
    client
        .post(format!("{}/api/v1/repos/{}/{}/wiki", base, owner, repo))
        .bearer_auth(&token)
        .json(&serde_json::json!({"title": "Changelog", "content": "initial"}))
        .send()
        .await
        .unwrap();

    // History should be empty (no edits yet)
    let resp = client
        .get(format!(
            "{}/api/v1/repos/{}/{}/wiki/Changelog/history",
            base, owner, repo
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let revs: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        revs.as_array().unwrap().len(),
        0,
        "no revisions before first update"
    );

    // Update once → revision of the initial content is saved
    client
        .patch(format!(
            "{}/api/v1/repos/{}/{}/wiki/Changelog",
            base, owner, repo
        ))
        .bearer_auth(&token)
        .json(&serde_json::json!({"content": "v2 content", "message": "second"}))
        .send()
        .await
        .unwrap();

    let resp = client
        .get(format!(
            "{}/api/v1/repos/{}/{}/wiki/Changelog/history",
            base, owner, repo
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let revs: serde_json::Value = resp.json().await.unwrap();
    let arr = revs.as_array().unwrap();
    assert_eq!(arr.len(), 1, "expected 1 revision after first update");
    assert_eq!(arr[0]["version"], 1);
    assert_eq!(arr[0]["content"], "initial");

    // Update again → 2 revisions total
    client
        .patch(format!(
            "{}/api/v1/repos/{}/{}/wiki/Changelog",
            base, owner, repo
        ))
        .bearer_auth(&token)
        .json(&serde_json::json!({"content": "v3 content", "message": "third"}))
        .send()
        .await
        .unwrap();

    let resp = client
        .get(format!(
            "{}/api/v1/repos/{}/{}/wiki/Changelog/history",
            base, owner, repo
        ))
        .send()
        .await
        .unwrap();
    let revs2: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(revs2.as_array().unwrap().len(), 2, "expected 2 revisions");
}

#[tokio::test]
async fn test_wiki_get_specific_revision() {
    let (base, token, owner, repo) = setup("5").await;
    let client = reqwest::Client::new();

    client
        .post(format!("{}/api/v1/repos/{}/{}/wiki", base, owner, repo))
        .bearer_auth(&token)
        .json(&serde_json::json!({"title": "Notes", "content": "original text"}))
        .send()
        .await
        .unwrap();

    client
        .patch(format!(
            "{}/api/v1/repos/{}/{}/wiki/Notes",
            base, owner, repo
        ))
        .bearer_auth(&token)
        .json(&serde_json::json!({"content": "updated text"}))
        .send()
        .await
        .unwrap();

    // Fetch history to get revision id
    let revs: serde_json::Value = client
        .get(format!(
            "{}/api/v1/repos/{}/{}/wiki/Notes/history",
            base, owner, repo
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rev_id = revs[0]["id"].as_i64().unwrap();

    // Fetch that specific revision
    let resp = client
        .get(format!(
            "{}/api/v1/repos/{}/{}/wiki/Notes/revisions/{}",
            base, owner, repo, rev_id
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let rev: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(rev["content"], "original text");
    assert_eq!(rev["id"], rev_id);
}

#[tokio::test]
async fn test_wiki_delete_page() {
    let (base, token, owner, repo) = setup("6").await;
    let client = reqwest::Client::new();

    client
        .post(format!("{}/api/v1/repos/{}/{}/wiki", base, owner, repo))
        .bearer_auth(&token)
        .json(&serde_json::json!({"title": "Temp", "content": "delete me"}))
        .send()
        .await
        .unwrap();

    let resp = client
        .delete(format!(
            "{}/api/v1/repos/{}/{}/wiki/Temp",
            base, owner, repo
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "delete failed: {}",
        resp.status()
    );

    // Should be 404 now
    let resp = client
        .get(format!(
            "{}/api/v1/repos/{}/{}/wiki/Temp",
            base, owner, repo
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
}

/// A page is opened, edited and deleted at `/wiki/{title}`, one segment of an
/// address. A title that cannot be one makes a page nobody can reach.
#[tokio::test]
async fn a_page_nobody_could_open_is_not_created() {
    let (base, token, owner, repo) = setup("title").await;
    let client = reqwest::Client::new();
    let wiki = format!("{base}/api/v1/repos/{owner}/{repo}/wiki");

    for title in [
        "", "   ", "\u{200b}", ".", "..", "/", "a/b", "../x", "a\nb", "\u{1}",
    ] {
        let answer = client
            .post(&wiki)
            .bearer_auth(&token)
            .json(&serde_json::json!({"title": title, "content": "x"}))
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), 400, "{title:?}");
        let body: serde_json::Value = answer.json().await.unwrap();
        assert!(body.to_string().contains("title"), "{title:?}: {body}");
    }

    for (title, segment) in [
        ("1.0..2.0", "1.0..2.0"),
        (".profile", ".profile"),
        ("What is C++?", "What%20is%20C%2B%2B%3F"),
        (
            "Страница",
            "%D0%A1%D1%82%D1%80%D0%B0%D0%BD%D0%B8%D1%86%D0%B0",
        ),
    ] {
        let answer = client
            .post(&wiki)
            .bearer_auth(&token)
            .json(&serde_json::json!({"title": title, "content": "x"}))
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), 201, "{title:?}");
        let page = client
            .get(format!("{wiki}/{segment}"))
            .send()
            .await
            .unwrap();
        assert_eq!(page.status(), 200, "{title:?}");
    }
}

/// Who edits says which version they read. A page changed since is not
/// overwritten; without a version the edit is made as it always was.
#[tokio::test]
async fn an_edit_of_a_version_that_is_no_longer_there_is_refused() {
    let (base, token, owner, repo) = setup("stale").await;
    let client = reqwest::Client::new();
    let wiki = format!("{base}/api/v1/repos/{owner}/{repo}/wiki");
    let edit = |body: serde_json::Value| {
        client
            .patch(format!("{wiki}/Home"))
            .bearer_auth(&token)
            .json(&body)
            .send()
    };

    let created: serde_json::Value = client
        .post(&wiki)
        .bearer_auth(&token)
        .json(&serde_json::json!({"title": "Home", "content": "v0"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let read = created["version"].as_i64().expect("a page has a version");

    // Two people have the page open.
    let first = edit(serde_json::json!({"content": "the first", "version": read}))
        .await
        .unwrap();
    assert_eq!(first.status(), 200);
    let first: serde_json::Value = first.json().await.unwrap();
    let second = edit(serde_json::json!({"content": "the second", "version": read}))
        .await
        .unwrap();
    assert_eq!(second.status(), 409);

    let page: serde_json::Value = client
        .get(format!("{wiki}/Home"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page["content"], "the first");
    assert_eq!(page["version"], first["version"]);
    let history: serde_json::Value = client
        .get(format!("{wiki}/Home/history"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(history.as_array().unwrap().len(), 1, "{history}");

    let merged = edit(serde_json::json!({"content": "both", "version": page["version"]}))
        .await
        .unwrap();
    assert_eq!(merged.status(), 200);
    let unversioned = edit(serde_json::json!({"content": "a script"}))
        .await
        .unwrap();
    assert_eq!(unversioned.status(), 200);
}

/// The same when both edits are on their way at once.
#[tokio::test]
async fn of_two_edits_of_one_version_one_is_made() {
    let (base, token, owner, repo) = setup("race").await;
    let client = reqwest::Client::new();
    let wiki = format!("{base}/api/v1/repos/{owner}/{repo}/wiki");
    client
        .post(&wiki)
        .bearer_auth(&token)
        .json(&serde_json::json!({"title": "Home", "content": "v0"}))
        .send()
        .await
        .unwrap();

    let edit = |content: &'static str| {
        client
            .patch(format!("{wiki}/Home"))
            .bearer_auth(&token)
            .json(&serde_json::json!({"content": content, "version": 0}))
            .send()
    };
    let (first, second) = tokio::join!(edit("the first"), edit("the second"));
    let mut answers = [
        first.unwrap().status().as_u16(),
        second.unwrap().status().as_u16(),
    ];
    answers.sort_unstable();
    assert_eq!(answers, [200, 409]);
}

/// Pages with such titles were made before they were refused. A browser takes
/// `/wiki/..` for the address of the repository, so they are deleted by a query.
#[tokio::test]
async fn an_old_page_nobody_can_open_is_deleted_by_its_title() {
    use crate::common::spawn_test_app_with_db;
    use sea_orm::Set;

    let (base, db) = spawn_test_app_with_db().await;
    let token = register_user(&base, "wikiold", "wikiold@example.com", PW).await;
    let stranger = register_user(&base, "wikistranger", "wikistranger@example.com", PW).await;
    create_repo(&base, &token, "old").await;
    let client = reqwest::Client::new();
    let repo: serde_json::Value = client
        .get(format!("{base}/api/v1/repos/wikiold/old"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let now = chrono::Utc::now();
    let titles = ["", " ", ".", "..", "a/b", "a\nb", "\u{200b}"];
    for title in titles {
        rg_db::ops::wiki_page_ops::create(
            &db,
            rg_db::entities::wiki_page::ActiveModel {
                repo_id: Set(repo["id"].as_i64().expect("the id of the repository")),
                title: Set(title.to_string()),
                content: Set("old".to_string()),
                edit_version: Set(0),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .expect("a page from before");
    }

    let wiki = format!("{base}/api/v1/repos/wikiold/old/wiki");
    let home = client
        .post(&wiki)
        .bearer_auth(&token)
        .json(&serde_json::json!({"title": "Home", "content": "x"}))
        .send()
        .await
        .unwrap();
    assert_eq!(home.status(), 201);
    // The list tells them apart, by the rule a new page is held to.
    let listed: serde_json::Value = client
        .get(&wiki)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let listed = listed.as_array().unwrap();
    assert_eq!(listed.len(), titles.len() + 1);
    for page in listed {
        assert_eq!(page["addressable"], page["title"] == "Home", "{page}");
    }
    // Where nothing between here and the server minds, an address still opens them.
    for segment in ["a%2Fb", "a%0Ab", "%E2%80%8B"] {
        let page = client
            .get(format!("{wiki}/{segment}"))
            .send()
            .await
            .unwrap();
        assert_eq!(page.status(), 200, "{segment}");
    }

    let delete = |token: &str, query: &[(&str, &str)]| {
        client.delete(&wiki).bearer_auth(token).query(query).send()
    };
    assert_eq!(delete(&token, &[]).await.unwrap().status(), 400);
    assert_eq!(
        delete(&token, &[("title", "Nowhere")])
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        delete(&stranger, &[("title", "")]).await.unwrap().status(),
        403
    );
    for title in titles {
        let answer = delete(&token, &[("title", title)]).await.unwrap();
        assert_eq!(answer.status(), 200, "{title:?}");
    }
    let left: serde_json::Value = client
        .get(&wiki)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let left = left.as_array().unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0]["title"], "Home");
}
