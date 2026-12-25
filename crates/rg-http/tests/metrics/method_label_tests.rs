//! `http_requests_total{method=…}` holds a fixed set of values.
//!
//! The label used to be the request's own method, and HTTP lets a client write
//! any token there.

use crate::common::spawn_test_app;

async fn method_labels(base: &str) -> std::collections::BTreeSet<String> {
    reqwest::get(format!("{base}/metrics"))
        .await
        .expect("scrape /metrics")
        .text()
        .await
        .expect("read the exposition body")
        .lines()
        .filter(|line| line.starts_with("http_requests_total{"))
        .filter_map(|line| {
            let (_, rest) = line.split_once("method=\"")?;
            Some(rest.split_once('"')?.0.to_string())
        })
        .collect()
}

#[tokio::test]
async fn methods_the_server_does_not_know_share_one_series() {
    let _serial = crate::METRIC_SERIAL.lock().await;
    rg_http::metrics::init_registry().expect("the metrics registry could not be built");
    let base = spawn_test_app().await;
    let client = reqwest::Client::new();

    for name in ["GET", "ALPHA", "BRAVO", "get"] {
        let method = reqwest::Method::from_bytes(name.as_bytes()).expect("an HTTP token");
        client
            .request(method, format!("{base}/health"))
            .send()
            .await
            .expect("the server answers");
    }

    let labels = method_labels(&base).await;
    assert!(labels.contains("GET"), "{labels:?}");
    assert!(labels.contains("other"), "{labels:?}");
    let known = [
        "GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS", "other",
    ];
    assert!(
        labels.iter().all(|label| known.contains(&label.as_str())),
        "a client chose a label value: {labels:?}"
    );
}
