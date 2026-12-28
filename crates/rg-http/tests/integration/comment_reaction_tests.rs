//! card_17593f7f902c: reactions to the comments of issues and pull requests,
//! as a client of the API gives, reads and takes them back.

use reqwest::Method;
use rg_core::auth::credential_context::CredentialContext;
use rg_db::ops::comment_kind::CommentKind;
use serde_json::{json, Value};

use crate::common::{create_issue, insert_pull_request, register_full, spawn_test_app_with_db};

/// One request; without a token it is an anonymous one.
async fn api(method: Method, url: &str, token: Option<&str>, body: Option<Value>) -> (u16, Value) {
    let mut request = reqwest::Client::new().request(method, url);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    let text = response.text().await.unwrap();
    (status, serde_json::from_str(&text).unwrap_or(json!(text)))
}

async fn react(comment: &str, token: Option<&str>, content: &str) -> (u16, Value) {
    api(
        Method::POST,
        &format!("{comment}/reactions"),
        token,
        Some(json!({ "content": content })),
    )
    .await
}

/// A repository of `owner` with an issue and a pull request, both number 1, and
/// a comment on each. `(where the comments are listed, where the comment is)`
/// for the issue and for the pull request.
async fn two_comments(
    base: &str,
    db: &rg_db::DatabaseConnection,
    owner: &str,
    token: &str,
    owner_id: i64,
    private: bool,
) -> [(String, String); 2] {
    let (status, repo) = api(
        Method::POST,
        &format!("{base}/api/v1/repos"),
        Some(token),
        Some(json!({ "name": "reacted", "is_private": private })),
    )
    .await;
    assert_eq!(status, 201, "{repo}");
    let (_, issue) = create_issue(base, token, owner, "reacted", "Reactions").await;
    insert_pull_request(db, repo["id"].as_i64().unwrap(), owner_id, 1).await;
    let repo = format!("{base}/api/v1/repos/{owner}/reacted");
    let mut comments = Vec::new();
    for (thread, kind, body) in [
        (
            format!("{repo}/issues/{issue}"),
            "issues",
            json!({ "body": "words" }),
        ),
        (
            format!("{repo}/pulls/1"),
            "pulls",
            json!({ "body": "words", "path": "a.rs", "line": 1, "side": "RIGHT" }),
        ),
    ] {
        let list = format!("{thread}/comments");
        let (status, comment) = api(Method::POST, &list, Some(token), Some(body)).await;
        assert_eq!(status, 201, "{comment}");
        assert_eq!(comment["reactions"], json!([]), "{comment}");
        let comment = format!("{repo}/{kind}/comments/{}", comment["id"]);
        comments.push((list, comment));
    }
    comments.try_into().unwrap()
}

/// The whole life of a reaction, on whichever database `db` is.
pub(crate) async fn reactions_are_given_read_and_taken_back(
    base: &str,
    db: &rg_db::DatabaseConnection,
    suffix: &str,
) {
    let owner = format!("reown{suffix}");
    let reader = format!("reread{suffix}");
    let (owner_token, owner_id) =
        register_full(base, &owner, &format!("{owner}@example.com")).await;
    let (reader_token, reader_id) =
        register_full(base, &reader, &format!("{reader}@example.com")).await;
    let (owns, reads) = (Some(owner_token.as_str()), Some(reader_token.as_str()));
    let comments = two_comments(base, db, &owner, &owner_token, owner_id, false).await;

    // Commenting takes no more than reading the repository, and so does this.
    for (list, comment) in &comments {
        let reactions = format!("{comment}/reactions");
        let (status, given) = react(comment, reads, "eyes").await;
        assert_eq!(status, 201, "{given}");
        assert_eq!(given["content"], "eyes");
        assert_eq!(given["author_id"], reader_id);
        assert_eq!(given["author"], reader);
        assert!(given["created_at"].is_string(), "{given}");
        let eyes = given["id"].as_i64().unwrap();

        // The same again is the same reaction, also when all of them come at once.
        let (status, again) = react(comment, reads, "eyes").await;
        assert_eq!(status, 200, "{again}");
        assert_eq!(again, given);
        let at_once: Vec<_> = (0..6)
            .map(|_| {
                let (comment, token) = (comment.clone(), owner_token.clone());
                tokio::spawn(async move { react(&comment, Some(&token), "heart").await })
            })
            .collect();
        let mut statuses = Vec::new();
        let mut ids = std::collections::BTreeSet::new();
        for answer in at_once {
            let (status, reaction) = answer.await.unwrap();
            statuses.push(status);
            ids.insert(reaction["id"].as_i64());
        }
        statuses.sort_unstable();
        assert_eq!(statuses, [200, 200, 200, 200, 200, 201]);
        assert_eq!(ids.len(), 1, "{ids:?}");
        let heart = ids.first().unwrap().unwrap();

        for content in ["+1", "-1", "laugh", "hooray", "confused", "rocket", "eyes"] {
            let (status, body) = react(comment, owns, content).await;
            assert_eq!(status, 201, "{content}: {body}");
        }
        for unknown in ["thumbsup", "EYES", "", "\u{1f440}"] {
            let (status, body) = react(comment, owns, unknown).await;
            assert_eq!(status, 400, "{unknown}: {body}");
        }

        // Who and what, for anybody who may read the comment.
        let (status, all) = api(Method::GET, &reactions, None, None).await;
        assert_eq!(status, 200, "{all}");
        assert_eq!(all.as_array().unwrap().len(), 9);
        assert_eq!(all[0], given);
        let (_, watched) = api(
            Method::GET,
            &format!("{reactions}?content=eyes"),
            None,
            None,
        )
        .await;
        let watchers: Vec<_> = watched
            .as_array()
            .unwrap()
            .iter()
            .map(|reaction| reaction["author"].clone())
            .collect();
        assert_eq!(watchers, [json!(reader), json!(owner)]);
        let (_, page) = api(
            Method::GET,
            &format!("{reactions}?page=5&per_page=2"),
            None,
            None,
        )
        .await;
        assert_eq!(page.as_array().unwrap().len(), 1);
        assert_eq!(page[0], all[8]);
        let (status, body) = api(
            Method::GET,
            &format!("{reactions}?content=smile"),
            None,
            None,
        )
        .await;
        assert_eq!(status, 400, "{body}");

        // The comment carries the sum, in the order of the picker, and tells
        // everybody which reaction is their own.
        for (who, own) in [(reads, json!(eyes)), (None, Value::Null)] {
            let (status, listed) = api(Method::GET, list, who, None).await;
            assert_eq!(status, 200, "{listed}");
            let summary = listed[0]["reactions"].as_array().unwrap().clone();
            let contents: Vec<_> = summary
                .iter()
                .map(|each| each["content"].as_str().unwrap())
                .collect();
            assert_eq!(
                contents,
                ["+1", "-1", "laugh", "hooray", "confused", "heart", "rocket", "eyes"]
            );
            assert_eq!(
                summary[7],
                json!({
                    "content": "eyes",
                    "count": 2,
                    "users": [reader, owner],
                    "viewer_reaction_id": own,
                })
            );
            assert_eq!(summary[5]["count"], 1);
            assert_eq!(summary[5]["viewer_reaction_id"], Value::Null);
        }

        // One takes back one's own, and nobody else's.
        for (who, reaction) in [(reads, heart), (owns, eyes)] {
            let (status, body) = api(
                Method::DELETE,
                &format!("{reactions}/{reaction}"),
                who,
                None,
            )
            .await;
            assert_eq!(status, 404, "{body}");
        }
        let own = format!("{reactions}/{eyes}");
        assert_eq!(api(Method::DELETE, &own, reads, None).await.0, 204);
        assert_eq!(api(Method::DELETE, &own, reads, None).await.0, 404);
        let (_, listed) = api(Method::GET, list, reads, None).await;
        assert_eq!(listed[0]["reactions"][7]["count"], 1);
        assert_eq!(listed[0]["reactions"][7]["viewer_reaction_id"], Value::Null);
    }

    // The two kinds of comment count their ids apart: a reaction is not found
    // at a comment it was not given to.
    let (_, on_issue) = react(&comments[0].1, reads, "rocket").await;
    let elsewhere = format!("{}/reactions/{}", comments[1].1, on_issue["id"]);
    assert_eq!(api(Method::DELETE, &elsewhere, reads, None).await.0, 404);

    // An edit answers with the reactions, and leaves them.
    let (status, edited) = api(
        Method::PATCH,
        &comments[0].1,
        owns,
        Some(json!({ "body": "other words" })),
    )
    .await;
    assert_eq!(status, 200, "{edited}");
    assert_eq!(edited["reactions"].as_array().unwrap().len(), 8);
    assert!(edited["reactions"][0]["viewer_reaction_id"].is_i64());

    // They go with the comment.
    assert_eq!(api(Method::DELETE, &comments[0].1, owns, None).await.0, 204);
    let gone = format!("{}/reactions", comments[0].1);
    assert_eq!(api(Method::GET, &gone, owns, None).await.0, 404);
    assert_eq!(react(&comments[0].1, reads, "eyes").await.0, 404);

    // A deleted repository keeps its rows, and shows none of them.
    let left = format!("{}/reactions", comments[1].1);
    assert_eq!(api(Method::GET, &left, owns, None).await.0, 200);
    let repo = format!("{base}/api/v1/repos/{owner}/reacted");
    assert_eq!(api(Method::DELETE, &repo, owns, None).await.0, 200);
    assert_eq!(api(Method::GET, &left, owns, None).await.0, 404);
    assert_eq!(react(&comments[1].1, reads, "heart").await.0, 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reactions_live_through_the_api() {
    let (base, db) = spawn_test_app_with_db().await;
    reactions_are_given_read_and_taken_back(&base, &db, "one").await;
}

/// The list is a page whether one is asked for or not: how many react to a
/// comment is not up to the server. An agent run reads the words of the people
/// it was told to trust, and is shown no reactions, which anybody gives.
#[tokio::test]
async fn reactions_are_listed_by_the_page_and_not_to_an_agent_run() {
    let (base, db) = spawn_test_app_with_db().await;
    let mut tokens = Vec::new();
    for name in ["reactsa", "reactsb", "reactsc"] {
        let (token, id) = register_full(&base, name, &format!("{name}@example.com")).await;
        tokens.push((token, id));
    }
    let (token, owner_id) = &tokens[0];
    let comments = two_comments(&base, &db, "reactsa", token, *owner_id, false).await;
    for (_, comment) in &comments {
        for (token, _) in &tokens {
            for content in rg_core::reaction::CONTENTS {
                assert_eq!(react(comment, Some(token), content).await.0, 201);
            }
        }
        let mut lengths = Vec::new();
        for query in ["", "?page=2", "?per_page=1000"] {
            let url = format!("{comment}/reactions{query}");
            let (status, page) = api(Method::GET, &url, None, None).await;
            assert_eq!(status, 200, "{page}");
            lengths.push(page.as_array().unwrap().len());
        }
        assert_eq!(lengths, [20, 4, 24]);
    }

    let id: i64 = comments[0].1.rsplit('/').next().unwrap().parse().unwrap();
    let repo = format!("{base}/api/v1/repos/reactsa/reacted");
    let (_, repo) = api(Method::GET, &repo, None, None).await;
    let repo_id = repo["id"].as_i64().unwrap();
    let read = || async {
        let listed = rg_core::reaction::list(&db, repo_id, CommentKind::Issue, id, None, (0, 100))
            .await
            .unwrap();
        let sums = rg_core::reaction::of_comments(&db, CommentKind::Issue, &[id], None)
            .await
            .unwrap();
        (listed.len(), sums.len())
    };
    assert_eq!(read().await, (24, 1));
    let run = CredentialContext {
        user_id: *owner_id,
        agent_run_attempt_id: Some(1),
        ..CredentialContext::default()
    };
    assert_eq!(
        rg_core::auth::credential_context::scope(run, read()).await,
        (0, 0)
    );
}

/// Who may not comment may not react, and is told the same about it: nothing of
/// a private repository, and nothing of a comment that is in another one.
#[tokio::test]
async fn reactions_are_behind_the_gate_of_the_comment() {
    let (base, db) = spawn_test_app_with_db().await;
    let (owner, owner_id) = register_full(&base, "gateowner", "gateowner@example.com").await;
    let (stranger, stranger_id) =
        register_full(&base, "gatestranger", "gatestranger@example.com").await;
    let comments = two_comments(&base, &db, "gateowner", &owner, owner_id, true).await;
    let own = two_comments(&base, &db, "gatestranger", &stranger, stranger_id, false).await;

    for (index, (list, comment)) in comments.iter().enumerate() {
        let (status, given) = react(comment, Some(&owner), "eyes").await;
        assert_eq!(status, 201, "{given}");
        let reactions = format!("{comment}/reactions");
        let reaction = format!("{reactions}/{}", given["id"]);
        for who in [Some(stranger.as_str()), None] {
            let read = api(Method::GET, list, who, None).await.0;
            let write = api(Method::POST, list, who, Some(json!({ "body": "x" })))
                .await
                .0;
            assert!(matches!((read, write), (401 | 404, 401 | 404)));
            assert_eq!(api(Method::GET, &reactions, who, None).await.0, read);
            assert_eq!(react(comment, who, "eyes").await.0, write);
            assert_eq!(api(Method::DELETE, &reaction, who, None).await.0, write);
        }

        // Named through a repository the stranger may read, it is not there.
        let kind = ["issues", "pulls"][index];
        let id = comment.rsplit('/').next().unwrap();
        let through = format!("{base}/api/v1/repos/gatestranger/reacted/{kind}/comments/{id}");
        let theirs = Some(stranger.as_str());
        let foreign = format!("{through}/reactions");
        assert_eq!(api(Method::GET, &foreign, theirs, None).await.0, 404);
        assert_eq!(react(&through, theirs, "eyes").await.0, 404);

        // A public repository is read by everybody; to react one signs in.
        assert_eq!(react(&own[index].1, None, "eyes").await.0, 401);
    }
}

/// The six routes by the addresses the documentation gives them, written out:
/// the inventory of routes looks for them here.
#[tokio::test]
async fn reactions_have_their_documented_addresses() {
    let (base, db) = spawn_test_app_with_db().await;
    let (token, id) = register_full(&base, "addressed", "addressed@example.com").await;
    let who = Some(token.as_str());
    let [issue, pull] = two_comments(&base, &db, "addressed", &token, id, false)
        .await
        .map(|(_, comment)| comment.rsplit('/').next().unwrap().to_owned());

    let (status, given) = api(
        Method::POST,
        &format!("{base}/api/v1/repos/addressed/reacted/issues/comments/{issue}/reactions"),
        who,
        Some(json!({ "content": "+1" })),
    )
    .await;
    assert_eq!(status, 201, "{given}");
    let id = &given["id"];
    let (status, listed) = api(
        Method::GET,
        &format!("{base}/api/v1/repos/addressed/reacted/issues/comments/{issue}/reactions"),
        who,
        None,
    )
    .await;
    assert_eq!((status, &listed), (200, &json!([given])));
    let (status, _) = api(
        Method::DELETE,
        &format!("{base}/api/v1/repos/addressed/reacted/issues/comments/{issue}/reactions/{id}"),
        who,
        None,
    )
    .await;
    assert_eq!(status, 204);

    let (status, given) = api(
        Method::POST,
        &format!("{base}/api/v1/repos/addressed/reacted/pulls/comments/{pull}/reactions"),
        who,
        Some(json!({ "content": "+1" })),
    )
    .await;
    assert_eq!(status, 201, "{given}");
    let id = &given["id"];
    let (status, listed) = api(
        Method::GET,
        &format!("{base}/api/v1/repos/addressed/reacted/pulls/comments/{pull}/reactions"),
        who,
        None,
    )
    .await;
    assert_eq!((status, &listed), (200, &json!([given])));
    let (status, _) = api(
        Method::DELETE,
        &format!("{base}/api/v1/repos/addressed/reacted/pulls/comments/{pull}/reactions/{id}"),
        who,
        None,
    )
    .await;
    assert_eq!(status, 204);
}
