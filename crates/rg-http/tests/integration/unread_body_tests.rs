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

/// Whether `fact` answers a request of `token` that says it has a large body, of
/// which nothing arrives.
async fn answers(
    base: &str,
    fact: &RouteFact,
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
        fact.method,
        path_of(fact),
    );
    socket.write_all(head.as_bytes()).await.unwrap();
    let mut line = [0; 12];
    tokio::time::timeout(PATIENCE, socket.read_exact(&mut line))
        .await
        .ok()?
        .expect("an answer");
    Some(String::from_utf8_lossy(&line).into_owned())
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
        let asked = some
            .iter()
            .map(|fact| answers(base, fact, token, content_type));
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
