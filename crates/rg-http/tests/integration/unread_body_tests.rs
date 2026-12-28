//! Nobody has a large body read before it is known that they may send it.
//!
//! A handler that takes its body as `Json`, `Bytes` or `String` has all of it in
//! memory before its first line runs. Where the caller is judged in the handler,
//! that is before anything is known about them: up to 2 MiB for each connection of
//! somebody without an account. So the caller is judged first, or the route says
//! how little it reads.

use std::time::Duration;

use rg_http::route_table::{Access, RouteFact};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

use crate::common::{register_full, spawn_test_app_with_routes_and_db};

/// How long the body is said to be; none of it is sent. It is less than what Axum
/// reads where a route says nothing, and more than any form or small message needs.
const SAID: usize = 1024 * 1024;

/// An answer that needs no body is there much sooner.
const PATIENCE: Duration = Duration::from_secs(10);

/// As many requests are open at a time.
const TOGETHER: usize = 24;

/// The path of `fact` in the private repository `editor/files`.
fn path_of(fact: &RouteFact) -> String {
    let mut path = String::new();
    let mut rest = fact.path.as_str();
    while let Some(open) = rest.find('{') {
        let close = open + rest[open..].find('}').expect("a placeholder ends");
        path.push_str(&rest[..open]);
        path.push_str(match rest[open + 1..close].trim_start_matches('*') {
            "owner" => "editor",
            "name" | "repo" => "files",
            _ => "1",
        });
        rest = &rest[close + 1..];
    }
    path + rest
}

/// The status that answers a request which says it has a large body, of which nothing
/// arrives; `None` if the body is waited for.
async fn status_without_body(
    base: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    content_type: &str,
) -> Option<String> {
    let authority = base.strip_prefix("http://").unwrap();
    let mut socket = TcpStream::connect(authority).await.unwrap();
    let who = token.map_or_else(String::new, |token| {
        format!("Authorization: Bearer {token}\r\n")
    });
    let head = format!(
        "{} {} HTTP/1.1\r\nHost: {authority}\r\n{who}Content-Type: {content_type}\r\n\
         Content-Length: {SAID}\r\nConnection: close\r\n\r\n",
        method, path,
    );
    socket.write_all(head.as_bytes()).await.unwrap();
    let mut line = [0; "HTTP/1.1 200".len()];
    tokio::time::timeout(PATIENCE, socket.read_exact(&mut line))
        .await
        .ok()?
        .expect("an answer");
    Some(String::from_utf8_lossy(&line[9..]).into_owned())
}

/// The routes among `facts` that wait for the body of `token`.
async fn waiting(
    base: &str,
    facts: &[&RouteFact],
    token: Option<&str>,
    content_type: &str,
) -> Vec<String> {
    let mut waiting = Vec::new();
    for some in facts.chunks(TOGETHER) {
        let asked = some.iter().map(|fact| async move {
            status_without_body(base, fact.method, &path_of(fact), token, content_type).await
        });
        let answered = futures::future::join_all(asked).await;
        for (fact, answer) in some.iter().zip(answered) {
            if answer.is_none() {
                waiting.push(format!("{} ({})", fact.label(), fact.handler));
            }
        }
    }
    waiting
}

#[tokio::test(flavor = "multi_thread")]
async fn no_route_waits_for_a_large_body_of_somebody_who_may_not_send_it() {
    let (base, facts, _db) = spawn_test_app_with_routes_and_db().await;
    let (token, _) = register_full(&base, "editor", "editor@example.com").await;
    let (outsider, _) = register_full(&base, "outsider", "outsider@example.com").await;
    let created = reqwest::Client::new()
        .post(format!("{base}/api/v1/repos"))
        .bearer_auth(&token)
        .json(&serde_json::json!({ "name": "files", "is_private": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);

    let sent: Vec<&RouteFact> = facts
        .iter()
        .filter(|fact| matches!(fact.method, "POST" | "PUT" | "PATCH" | "DELETE"))
        .collect();
    assert!(sent.len() > 200, "only {} routes take a body", sent.len());
    // What an account may do anywhere it may send a body for.
    let not_theirs: Vec<&RouteFact> = sent
        .iter()
        .copied()
        .filter(|fact| {
            !matches!(
                fact.access,
                Access::Public | Access::PublicFiltered | Access::User
            )
        })
        .collect();

    let json = "application/json";
    let form = "multipart/form-data; boundary=x";
    let mut found = Vec::new();
    for (who, token, facts) in [
        ("nobody", None, &sent),
        ("an outsider", Some(outsider.as_str()), &not_theirs),
    ] {
        for content_type in [json, form] {
            for route in waiting(&base, facts, token, content_type).await {
                found.push(format!("{who}, {content_type}: {route}"));
            }
        }
    }
    assert!(
        found.is_empty(),
        "{} wait for a body first:\n{}",
        found.len(),
        found.join("\n")
    );
}

/// A running job, and two runners with their tokens: the one that has it, and another
/// of the same repository.
pub(crate) async fn a_job_and_another_runner(
    base: &str,
    db: &sea_orm::DatabaseConnection,
) -> (i64, [(i64, String); 2]) {
    use rg_db::ops::{pipeline_ops, runner_ops};

    let (token, _) = register_full(base, "editor", "editor@example.com").await;
    let repo = crate::common::create_repo(base, &token, "files").await;
    let register = |name: &'static str| {
        runner_ops::register_runner(db, None, repo, name, "", None, None, None)
    };
    let (holder, holder_token) = register("holder").await.unwrap();
    let (other, other_token) = register("other").await.unwrap();
    let commit = "1".repeat(40);
    let pipeline =
        pipeline_ops::create_pipeline(db, repo, &commit, "refs/heads/main", "manual", None)
            .await
            .unwrap();
    let stage = pipeline_ops::create_stage(db, pipeline.id, "build", 0)
        .await
        .unwrap();
    let job = pipeline_ops::create_job(
        db, stage.id, "job", "true", None, None, None, None, None, None, false, None, None, None,
    )
    .await
    .unwrap();
    let key = rg_core::auth::encryption::derive_key(crate::common::TEST_ENCRYPTION_KEY);
    let mask = rg_core::auth::encryption::encrypt("[]", &key).unwrap();
    runner_ops::mark_polling_runner_online(db, holder.id)
        .await
        .unwrap();
    pipeline_ops::assign_job_with_mask_snapshot(db, job.id, holder.id, &mask, None)
        .await
        .unwrap();
    (job.id, [(holder.id, holder_token), (other.id, other_token)])
}

/// A runner's credential is for its own jobs. One that counts no attempts names the
/// job in the path alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_runner_is_not_waited_for_about_the_job_of_another() {
    let (base, _facts, db) = spawn_test_app_with_routes_and_db().await;
    let (job, [(holder, holder_token), (other, other_token)]) =
        a_job_and_another_runner(&base, &db).await;

    for (what, kind) in [
        ("log", "text/plain"),
        ("steps/1", "application/json"),
        ("finish", "application/json"),
    ] {
        let status = |runner: i64, token: &str| {
            let path = format!("/api/v1/runners/{runner}/jobs/{job}/{what}");
            let (base, token) = (base.clone(), token.to_string());
            async move { status_without_body(&base, "POST", &path, Some(&token), kind).await }
        };
        let (others, own) =
            tokio::join!(status(other, &other_token), status(holder, &holder_token));
        assert_eq!(others.as_deref(), Some("404"), "{what} of another's job");
        assert_eq!(own, None, "{what} of its own job is waited for");
    }
}
