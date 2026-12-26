//! card_3b980c1e2d47: the id a refusal carries finds the request in the server
//! log, and a client cannot write that log's lines or fields for it.

use crate::common::{register_user, spawn_test_app, spawn_test_app_with_overrides, StateOverrides};
use crate::transport_access_log_tests::CapturedLogs;

/// What the server writes at its default level, `info`.
fn capture(logs: &CapturedLogs) -> tracing::subscriber::DefaultGuard {
    tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .finish(),
    )
}

/// The id of an answer, the same in its header and in its body.
async fn request_id(response: reqwest::Response) -> String {
    let header = response.headers()["x-request-id"]
        .to_str()
        .expect("a readable id")
        .to_string();
    let body: serde_json::Value = response.json().await.expect("a JSON error");
    assert_eq!(body["error"]["request_id"], header.as_str(), "{body}");
    header
}

#[tokio::test]
async fn the_id_of_a_refused_request_is_in_the_log() {
    let logs = CapturedLogs::default();
    let _guard = capture(&logs);
    let base = spawn_test_app().await;

    for (path, status) in [("users/me", 401), ("repos/nobody/nothing", 404)] {
        let response = reqwest::get(format!("{base}/api/v1/{path}")).await.unwrap();
        assert_eq!(response.status(), status, "{path}");
        let id = request_id(response).await;
        let lines = logs.lines();
        assert!(
            lines.iter().any(|line| {
                line.contains(&format!("request_id={id}"))
                    && line.contains(&format!("path=/api/v1/{path}"))
                    && line.contains(&format!("status={status}"))
            }),
            "no line for {path} with id {id}: {lines:#?}"
        );
    }
}

#[tokio::test]
async fn a_client_names_its_request_with_a_plain_id_only() {
    let logs = CapturedLogs::default();
    let _guard = capture(&logs);
    let base = spawn_test_app().await;
    let client = reqwest::Client::new();
    let ask = |id: String| {
        client
            .get(format!("{base}/api/v1/users/me"))
            .header("x-request-id", id)
            .send()
    };

    for id in [
        "4bf92f3577b34da6a3ce929d0e0e4736",
        "7c0c9d4e-3f55-4c1e-9d6b-0a4d7a0f2b11",
    ] {
        assert_eq!(request_id(ask(id.into()).await.unwrap()).await, id);
        let lines = logs.lines();
        assert!(
            lines
                .iter()
                .any(|line| line.contains(&format!("request_id={id}"))),
            "{id} is not in the log: {lines:#?}"
        );
    }

    for forged in [
        "1 status=200 user=forged".to_string(),
        "id=forged".to_string(),
        "forged".to_string(),
        "f".repeat(4000),
    ] {
        let id = request_id(ask(forged.clone()).await.unwrap()).await;
        assert_ne!(id, forged);
        assert!(uuid::Uuid::parse_str(&id).is_ok(), "{id}");
    }
    let lines = logs.lines();
    assert!(
        !lines
            .iter()
            .any(|line| line.contains("forged") || line.contains(&"f".repeat(4000))),
        "a header wrote into the log: {lines:#?}"
    );
}

#[tokio::test]
async fn a_username_stays_inside_its_field() {
    let logs = CapturedLogs::default();
    let _guard = capture(&logs);
    let (base, _db) = spawn_test_app_with_overrides(StateOverrides {
        registration: Some(rg_core::user::registration::RegistrationMode::Closed),
        ..Default::default()
    })
    .await;
    // The first account is the administrator's; registration is closed after it.
    register_user(&base, "owner", "owner@example.com", "Qz7$wRtm").await;

    let response = reqwest::Client::new()
        .post(format!("{base}/api/v1/users/register"))
        .json(&serde_json::json!({
            "username": "mallory status=200\nINFO forged line",
            "email": "mallory@example.com",
            "password": "Qz7$wRtm",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);

    let lines = logs.lines();
    let refusal = lines
        .iter()
        .find(|line| line.contains("registration refused"))
        .unwrap_or_else(|| panic!("the refusal left no line: {lines:#?}"));
    assert!(
        refusal.contains(r#"username="mallory status=200\nINFO forged line""#),
        "{lines:#?}"
    );
}
