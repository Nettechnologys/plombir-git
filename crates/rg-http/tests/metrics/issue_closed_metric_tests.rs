//! card_e89af83e7919: an issue is counted as closed by whoever wrote that it is,
//! once: a request, or the merge of a pull request, which has no handler.

use serde_json::json;

use crate::common::{create_initialised_repo, head_of, register_full, spawn_test_app_with_db};

#[tokio::test]
async fn an_issue_is_counted_as_closed_once() {
    let _serial = crate::METRIC_SERIAL.lock().await;
    rg_http::metrics::init_registry().expect("the metrics registry could not be built");
    rg_core::metrics_hook::set_issue_closed_observer(rg_http::metrics::recorder::issue_closed);
    let (base, _db) = spawn_test_app_with_db().await;
    let (token, _) = register_full(&base, "counted", "counted@example.invalid").await;
    create_initialised_repo(&base, &token, "app").await;
    let http = reqwest::Client::new();
    let repo = format!("{base}/api/v1/repos/counted/app");
    let send = |method: reqwest::Method, path: &str, body: serde_json::Value| {
        let request = http
            .request(method, format!("{repo}{path}"))
            .bearer_auth(&token)
            .json(&body);
        async move {
            let response = request.send().await.expect("an answer");
            assert!(response.status().is_success(), "{}", response.status());
            response.json::<serde_json::Value>().await.expect("JSON")
        }
    };
    let closed = || async {
        let text = reqwest::get(format!("{base}/metrics")).await.unwrap();
        let text = text.text().await.unwrap();
        text.lines()
            .find_map(|line| line.strip_prefix("plombir_git_issues_closed_total "))
            .map_or(0, |count| count.trim().parse::<f64>().unwrap() as u64)
    };
    use reqwest::Method;
    for _ in 0..2 {
        send(Method::POST, "/issues", json!({ "title": "one" })).await;
    }
    let before = closed().await;

    // By hand, and once more: it is closed already.
    for _ in 0..2 {
        send(Method::PATCH, "/issues/1", json!({ "state": "closed" })).await;
    }
    assert_eq!(closed().await - before, 1);

    send(
        Method::POST,
        "/contents/topic.txt",
        json!({ "content": "x\n", "message": "x", "branch": "topic", "from": "main" }),
    )
    .await;
    let pull = json!({
        "title": "topic", "head": "topic", "base": "main", "body": "Closes #1, closes #2",
    });
    let pull = format!(
        "/pulls/{}",
        send(Method::POST, "/pulls", pull).await["number"]
    );
    let head = head_of(&format!("{repo}{pull}"), &token).await;
    let merge = json!({ "strategy": "merge", "head_sha": head });
    send(Method::POST, &format!("{pull}/merge"), merge).await;
    assert_eq!(closed().await - before, 2);
}
