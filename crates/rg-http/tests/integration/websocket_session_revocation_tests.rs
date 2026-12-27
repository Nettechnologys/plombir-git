//! Ending a session has to reach the sockets that session opened.
//!
//! `card_fcab45f42a02` gave the stateless JWT a revocation channel: a password
//! reset and a `POST /users/logout` bump `users.session_version`, and the shared
//! standing middleware turns away any request carrying an older generation. A
//! WebSocket makes exactly one request, though — the handshake — so a socket
//! already open is past the middleware for good, and the sampled re-check that
//! covers it asked only whether the *account* still stood (card_7898025803a6).
//!
//! Both revocations leave the account standing, on purpose: they are what a user
//! does to end a session, not to end an account. So the one window not bounded
//! by any interval was the one deliberately opened by the user who pressed
//! "log out" on a machine that is not theirs — the stream kept running for as
//! long as the tab stayed open.
//!
//! The job-log half of the same socket pair is asserted in
//! `job_websocket_tests`, where the pipeline fixture lives; the SSH half of the
//! same class is in `rg-ssh/tests/deactivated_ssh_tests.rs`.

use futures::StreamExt;
use tokio_tungstenite::tungstenite::Message;

use crate::common::ws::{handshake_request, stays_open_and_silent, Socket};
use crate::common::{register_full, spawn_test_app_with_overrides, StateOverrides};

const PASSWORD: &str = "Qz7$wRtm";
const NEW_PASSWORD: &str = "Nw9#pLqz";

/// A notification socket that has greeted its client — so a close afterwards is
/// the re-check and not a handshake that never worked.
async fn open_greeted_socket(base: &str, token: &str) -> Socket {
    let (mut socket, response) = tokio_tungstenite::connect_async(handshake_request(
        base,
        "/api/v1/ws/notifications",
        Some(token),
    ))
    .await
    .expect("a live session must reach the notification socket");
    assert_eq!(response.status(), 101);

    let welcome = tokio::time::timeout(std::time::Duration::from_secs(5), socket.next())
        .await
        .expect("the socket must greet a live session")
        .expect("the socket closed before the welcome frame")
        .expect("the welcome frame must be readable");
    assert!(
        matches!(&welcome, Message::Text(text) if text.contains("\"connected\"")),
        "unexpected welcome frame: {welcome:?}"
    );
    socket
}

/// Sit through several re-check intervals and require silence. This is the
/// baseline every assertion below leans on: without it, a socket that closes
/// after the revocation is equally good evidence that the re-check hangs up on
/// everyone.
async fn stays_open(socket: &mut Socket) -> bool {
    stays_open_and_silent(socket, std::time::Duration::from_secs(4)).await
}

/// Wait for the server to end the socket.
async fn closed_by_server(socket: &mut Socket) -> bool {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while let Some(frame) = socket.next().await {
            match frame {
                Ok(Message::Close(_)) | Err(_) => return true,
                Ok(_) => continue,
            }
        }
        true
    })
    .await
    .unwrap_or(false)
}

async fn logout(base: &str, token: &str) {
    let response = reqwest::Client::new()
        .post(format!("{base}/api/v1/users/logout"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "logout failed");
}

async fn login(base: &str, username: &str, password: &str) -> String {
    let response = reqwest::Client::new()
        .post(format!("{base}/api/v1/users/login"))
        .json(&serde_json::json!({ "login": username, "password": password }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "login failed");
    response.json::<serde_json::Value>().await.unwrap()["token"]
        .as_str()
        .expect("a login without MFA returns its session token")
        .to_string()
}

/// Plant a reset token straight into the database — the raw value only ever
/// leaves the server by email, which the test harness cannot read.
async fn issue_reset_token(db: &rg_db::DatabaseConnection, user_id: i64, raw: &str) -> String {
    use sha2::Digest;
    let hash = hex::encode(sha2::Sha256::digest(raw.as_bytes()));
    rg_db::ops::password_reset_token_ops::create(
        db,
        user_id,
        &hash,
        chrono::Utc::now() + chrono::Duration::minutes(15),
    )
    .await
    .expect("create reset token");
    raw.to_string()
}

/// Logging out is the act of a user on a machine they are leaving, and the tab
/// they are leaving behind is exactly the thing it has to reach. The socket
/// opened *after* the logout is asserted in the same run: a re-check that closed
/// every socket would satisfy the first half and make the feature useless.
#[tokio::test]
async fn a_logout_closes_the_notification_socket_it_ended_and_spares_the_next_one() {
    let (base, _db) = spawn_test_app_with_overrides(StateOverrides {
        ws_session_recheck_secs: Some(1),
        ..Default::default()
    })
    .await;
    let (jwt, _user_id) = register_full(&base, "ws_logout", "ws_logout@example.com").await;

    let mut socket = open_greeted_socket(&base, &jwt).await;
    assert!(
        stays_open(&mut socket).await,
        "the re-check closed a socket whose session is in good standing"
    );

    logout(&base, &jwt).await;

    assert!(
        closed_by_server(&mut socket).await,
        "the notification socket outlived the logout that revoked its session"
    );

    // The generation is a comparison, not a kill switch: a session minted after
    // the bump has to survive the very same re-check.
    let fresh = login(&base, "ws_logout", PASSWORD).await;
    let mut next = open_greeted_socket(&base, &fresh).await;
    assert!(
        stays_open(&mut next).await,
        "the re-check closed a socket opened after the logout, on a session newer than the bump"
    );
}

/// A password reset is the recovery path for a compromised session, so the
/// stream the compromised session is holding open is the point of it.
#[tokio::test]
async fn a_password_reset_closes_the_notification_socket_of_the_session_it_replaced() {
    let (base, db) = spawn_test_app_with_overrides(StateOverrides {
        ws_session_recheck_secs: Some(1),
        ..Default::default()
    })
    .await;
    let (jwt, user_id) = register_full(&base, "ws_reset", "ws_reset@example.com").await;

    let mut socket = open_greeted_socket(&base, &jwt).await;
    assert!(
        stays_open(&mut socket).await,
        "the re-check closed a socket whose session is in good standing"
    );

    let raw = issue_reset_token(&db, user_id, "raw-token-ws-reset").await;
    let response = reqwest::Client::new()
        .post(format!("{base}/api/v1/users/reset-password"))
        .json(&serde_json::json!({ "token": raw, "new_password": NEW_PASSWORD }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "password reset failed");

    assert!(
        closed_by_server(&mut socket).await,
        "the notification socket outlived the password reset that revoked its session"
    );
}

// ── At once, and not at the next look ──────────────────────────────────────
//
// The tests above let the server look every second. Here it looks once an
// hour, so a socket that closes was told to.

/// A server that looks at its open sockets once an hour, and three accounts:
/// the administrator, who also owns what the others read, and two readers.
struct Hourly {
    base: String,
    db: rg_db::DatabaseConnection,
    admin: String,
    admin_id: i64,
    reader: String,
    reader_id: i64,
    other: String,
}

impl Hourly {
    async fn start() -> Self {
        let (base, db) = spawn_test_app_with_overrides(StateOverrides {
            ws_session_recheck_secs: Some(3600),
            ..Default::default()
        })
        .await;
        let (admin, admin_id) = register_full(&base, "wsadmin", "wsadmin@example.com").await;
        rg_db::ops::user_ops::update_by_id(&db, admin_id, None, None, Some(true), None)
            .await
            .unwrap()
            .expect("the administrator exists");
        let (reader, reader_id) = register_full(&base, "wsreader", "wsreader@example.com").await;
        let (other, _) = register_full(&base, "wsother", "wsother@example.com").await;
        Self {
            base,
            db,
            admin,
            admin_id,
            reader,
            reader_id,
            other,
        }
    }

    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        session: Option<&str>,
        body: serde_json::Value,
    ) -> serde_json::Value {
        let mut request = reqwest::Client::new()
            .request(method.clone(), format!("{}/api/v1{path}", self.base))
            .json(&body);
        if let Some(session) = session {
            request = request.bearer_auth(session);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let answer = response.json().await.unwrap_or_default();
        assert!(status.is_success(), "{method} {path}: {status} {answer}");
        answer
    }

    /// A job in `repo_id`, for its log to be read. Its pipeline is over: a
    /// repository with an active one is not deleted.
    async fn job_in(&self, repo_id: i64) -> i64 {
        use rg_db::ops::pipeline_ops;
        let commit = "abcdefabcdefabcdefabcdefabcdefabcdefabcd";
        let pipeline = pipeline_ops::create_pipeline(
            &self.db,
            repo_id,
            commit,
            "refs/heads/main",
            "push",
            Some(self.admin_id),
        )
        .await
        .unwrap();
        pipeline_ops::update_pipeline_status(&self.db, pipeline.id, "success", None, None)
            .await
            .unwrap();
        let stage = pipeline_ops::create_stage(&self.db, pipeline.id, "test", 0)
            .await
            .unwrap();
        pipeline_ops::create_job(
            &self.db, stage.id, "test", "true", None, None, None, None, None, None, false, None,
            None, None,
        )
        .await
        .unwrap()
        .id
    }

    async fn job_log(&self, job_id: i64, session: &str) -> Socket {
        let path = format!("/api/v1/ws/job/{job_id}");
        let request = handshake_request(&self.base, &path, Some(session));
        let (mut socket, _) = tokio_tungstenite::connect_async(request)
            .await
            .expect("a reader opens the job log");
        let welcome = tokio::time::timeout(std::time::Duration::from_secs(5), socket.next())
            .await
            .expect("a greeting")
            .expect("an open socket")
            .expect("a readable frame");
        assert!(matches!(&welcome, Message::Text(text) if text.contains("connected")));
        socket
    }
}

/// Whether the socket is still open after two seconds. What it says meanwhile
/// is not the question: somebody taken off a team is told so.
async fn still_open(socket: &mut Socket) -> bool {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while let Some(frame) = socket.next().await {
            if matches!(frame, Ok(Message::Close(_)) | Err(_)) {
                return;
            }
        }
    })
    .await
    .is_err()
}

/// Whatever ends the sessions of an account closes both of its sockets, and
/// nobody else's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_ends_a_session_closes_its_sockets_at_once() {
    let acts = [
        "signs out",
        "changes the password",
        "resets the password by link",
        "has the password reset by an administrator",
        "has the second factor reset by an administrator",
        "is disabled",
        "is deleted by an administrator",
        "deletes the account",
    ];
    futures::future::join_all(acts.map(ends_with_the_session)).await;
}

async fn ends_with_the_session(act: &str) {
    use reqwest::Method;
    use serde_json::json;

    let hourly = Hourly::start().await;
    let repo = hourly
        .send(
            Method::POST,
            "/repos",
            Some(&hourly.admin),
            json!({ "name": "vault", "is_private": true }),
        )
        .await;
    for reader in ["wsreader", "wsother"] {
        hourly
            .send(
                Method::POST,
                "/repos/wsadmin/vault/collaborators",
                Some(&hourly.admin),
                json!({ "username": reader, "permission": "read" }),
            )
            .await;
    }
    let job = hourly.job_in(repo["id"].as_i64().unwrap()).await;
    if act.contains("second factor") {
        rg_db::ops::user_ops::enable_mfa(&hourly.db, hourly.reader_id)
            .await
            .expect("enable the second factor");
    }

    let mut ends = [
        open_greeted_socket(&hourly.base, &hourly.reader).await,
        hourly.job_log(job, &hourly.reader).await,
    ];
    let mut stays = [
        open_greeted_socket(&hourly.base, &hourly.other).await,
        hourly.job_log(job, &hourly.other).await,
    ];
    for socket in &mut ends {
        assert!(still_open(socket).await, "closed before this: {act}");
    }

    let reader = Some(hourly.reader.as_str());
    let admin = Some(hourly.admin.as_str());
    let account = format!("/admin/users/{}", hourly.reader_id);
    let (method, path, session, body) = match act {
        "signs out" => (Method::POST, "/users/logout".to_string(), reader, json!({})),
        "changes the password" => (
            Method::PUT,
            "/users/me/password".to_string(),
            reader,
            json!({ "current_password": PASSWORD, "new_password": NEW_PASSWORD }),
        ),
        "resets the password by link" => {
            let link = issue_reset_token(&hourly.db, hourly.reader_id, "ws-at-once").await;
            (
                Method::POST,
                "/users/reset-password".to_string(),
                None,
                json!({ "token": link, "new_password": NEW_PASSWORD }),
            )
        }
        "has the password reset by an administrator" => (
            Method::POST,
            format!("{account}/password-reset"),
            admin,
            json!({}),
        ),
        "has the second factor reset by an administrator" => (
            Method::POST,
            format!("{account}/mfa/reset"),
            admin,
            json!({}),
        ),
        "is disabled" => (Method::PATCH, account, admin, json!({ "is_active": false })),
        "is deleted by an administrator" => (Method::DELETE, account, admin, json!({})),
        "deletes the account" => (
            Method::DELETE,
            "/users/me".to_string(),
            reader,
            json!({ "password": PASSWORD }),
        ),
        _ => unreachable!("{act}"),
    };
    hourly.send(method, &path, session, body).await;

    for (socket, which) in ends.iter_mut().zip(["notification", "job-log"]) {
        assert!(
            closed_by_server(socket).await,
            "the {which} socket stayed open after this: {act}"
        );
    }
    for (socket, which) in stays.iter_mut().zip(["notification", "job-log"]) {
        assert!(
            still_open(socket).await,
            "somebody else's {which} socket closed after this: {act}"
        );
    }
}

/// What takes a repository away from its readers closes the job logs they have
/// open. Their sessions stand, and so do their notification sockets.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_takes_a_repository_away_closes_its_job_logs_at_once() {
    let acts = [
        "the repository is deleted",
        "the repository is given to somebody",
        "the organization is deleted",
        "the reader is taken off a team",
        "the team is deleted",
    ];
    futures::future::join_all(acts.map(ends_with_the_repository)).await;
}

async fn ends_with_the_repository(act: &str) {
    use reqwest::Method;
    use serde_json::json;

    let hourly = Hourly::start().await;
    let admin = Some(hourly.admin.as_str());
    hourly
        .send(Method::POST, "/orgs", admin, json!({ "name": "guild" }))
        .await;
    hourly
        .send(
            Method::POST,
            "/orgs/guild/members",
            admin,
            json!({ "username": "wsreader", "role": "member" }),
        )
        .await;
    let team = hourly
        .send(
            Method::POST,
            "/orgs/guild/teams",
            admin,
            json!({ "name": "crew", "permission": "write" }),
        )
        .await["id"]
        .as_i64()
        .expect("the team");
    hourly
        .send(
            Method::POST,
            &format!("/orgs/guild/teams/{team}/members"),
            admin,
            json!({ "username": "wsreader" }),
        )
        .await;
    let repo = hourly
        .send(
            Method::POST,
            "/repos",
            admin,
            json!({ "name": "vault", "is_private": true, "org": "guild" }),
        )
        .await;
    let job = hourly.job_in(repo["id"].as_i64().unwrap()).await;
    let mut notifications = open_greeted_socket(&hourly.base, &hourly.reader).await;
    let mut log = hourly.job_log(job, &hourly.reader).await;
    assert!(still_open(&mut log).await, "closed before this: {act}");

    let (method, path, body) = match act {
        "the repository is deleted" => {
            (Method::DELETE, "/repos/guild/vault".to_string(), json!({}))
        }
        "the repository is given to somebody" => (
            Method::POST,
            "/repos/guild/vault/transfer".to_string(),
            json!({ "new_owner": "wsadmin" }),
        ),
        "the organization is deleted" => (Method::DELETE, "/orgs/guild".to_string(), json!({})),
        "the reader is taken off a team" => (
            Method::DELETE,
            format!("/orgs/guild/teams/{team}/members/{}", hourly.reader_id),
            json!({}),
        ),
        "the team is deleted" => (
            Method::DELETE,
            format!("/orgs/guild/teams/{team}"),
            json!({}),
        ),
        _ => unreachable!("{act}"),
    };
    hourly.send(method, &path, admin, body).await;

    if act.contains("team") {
        // A team gives the right to write. Reading comes with the membership
        // in the organization, which the reader still has.
        assert!(
            still_open(&mut log).await,
            "somebody who may still read lost the log: {act}"
        );
    } else {
        assert!(
            closed_by_server(&mut log).await,
            "the job log stayed open after this: {act}"
        );
    }
    assert!(
        still_open(&mut notifications).await,
        "a notification socket closed although its session stands: {act}"
    );
}
