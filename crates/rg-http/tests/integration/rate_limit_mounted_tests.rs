//! Both rate limiters have to be on the router, not just on a router
//! (card_971ab86e0eaf).
//!
//! `rate_limit_middleware` is covered in `rate_limit.rs`, but on a
//! `Router::new()` the test builds its own subject: the behaviour of the layer
//! is proven, the fact that the server carries it is not. Deleting `auth_rl`
//! from `/users/login` — the layer standing between a password and a dictionary
//! — left every test in the suite green, and so did deleting the global limiter
//! from `apply_middleware`.
//!
//! The gap was structural. `apply_middleware` takes the limiter as an argument
//! precisely so the test router can pass `None`: the middleware extracts
//! `ConnectInfo`, and the ordinary harness serves with plain
//! `axum::serve(listener, app)`, which supplies none. So these tests build the
//! *production* router and serve it the way production does, with
//! `into_make_service_with_connect_info`. The budgets are tiny and local to each
//! test, so the shared harness stays limiter-free and no test elsewhere can go
//! flaky under load.

use std::net::SocketAddr;

use crate::common::{build_test_app_state, setup_test_db, wait_for_listener};
use crate::security_headers_tests::assert_security_headers;
use reqwest::header;

const PASSWORD: &str = "Qz7$wRtm";

/// Spawn the production router with the two limiters set to the given budgets.
///
/// `0` disables a limiter while leaving its layer mounted, which is how each
/// test isolates the half it is about: whatever answers 429 can only have come
/// from the other one.
async fn spawn_prod_app_with_rate_limits(global_max: u32, auth_max: u32) -> String {
    spawn_prod_app_with_all_rate_limits(global_max, auth_max, 0, 0).await
}

/// [`spawn_prod_app_with_rate_limits`] with a budget for anonymous search and
/// one for registry tokens.
async fn spawn_prod_app_with_all_rate_limits(
    global_max: u32,
    auth_max: u32,
    search_max: u32,
    registry_token_max: u32,
) -> String {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).expect("create test repo root");
    let state = build_test_app_state(db, repo_root);
    let limiter = |max| rg_http::rate_limit::RateLimiter::new(max, 60);
    let app = rg_http::create_router_for_test_with_all_rate_limits(
        state,
        limiter(global_max),
        limiter(auth_max),
        limiter(search_max),
        limiter(registry_token_max),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _dir = dir;
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    wait_for_listener(&addr.to_string()).await;
    format!("http://{addr}")
}

/// One `POST /users/login` with credentials that cannot be right.
async fn failed_login(client: &reqwest::Client, base: &str) -> reqwest::StatusCode {
    client
        .post(format!("{base}/api/v1/users/login"))
        .json(&serde_json::json!({
            "login": "rate_limit_nobody",
            "password": "definitely-not-the-password",
        }))
        .send()
        .await
        .unwrap()
        .status()
}

/// The global per-IP limiter is on the whole router, so a plain `GET /health`
/// is enough to spend its budget.
#[tokio::test]
async fn the_router_carries_the_global_rate_limiter() {
    let base = spawn_prod_app_with_rate_limits(2, 0).await;
    let client = reqwest::Client::new();

    for attempt in 1..=2 {
        let resp = client.get(format!("{base}/health")).send().await.unwrap();
        assert_eq!(
            resp.status(),
            200,
            "request {attempt} of 2 is inside the per-IP budget"
        );
    }

    let resp = client.get(format!("{base}/health")).send().await.unwrap();
    assert_eq!(
        resp.status(),
        429,
        "the third request is over budget — the global rate limiter is not mounted in the \
         production router"
    );
    assert_security_headers(resp.headers(), "global rate-limit 429");

    let api = client
        .post(format!("{base}/api/v1/there-is-no-such-route"))
        .send()
        .await
        .unwrap();
    assert_eq!(api.status(), 429);
    let body: serde_json::Value = api.json().await.expect("REST rate-limit JSON");
    assert_eq!(body["error"]["code"], "RATE_LIMITED");

    let oci = client
        .put(format!("{base}/v2/rate/limited/manifests/latest"))
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(oci.status(), 429);
    assert!(
        oci.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("application/json")),
        "OCI rate-limit refusal must be JSON"
    );
    let body: serde_json::Value = oci.json().await.expect("OCI rate-limit JSON");
    assert_eq!(body["errors"][0]["code"], "TOOMANYREQUESTS");
    assert!(body["errors"][0]["message"]
        .as_str()
        .is_some_and(|message| !message.is_empty()));

    let git = client
        .post(format!("{base}/rate/limited/git-receive-pack"))
        .send()
        .await
        .unwrap();
    assert_eq!(git.status(), 429);
    assert!(
        git.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/plain")),
        "git rate-limit refusal must stay text/plain"
    );
    let body = git.text().await.expect("git rate-limit text");
    assert!(!body.trim_start().starts_with('{'));
}

/// The stricter limiter is layered onto `/users/register` and `/users/login`
/// only, and both routes draw on the one budget.
///
/// The order — login, register, login — is what makes this test notice the
/// layer going missing from *either* route: with a budget of 2, a route that
/// stops counting leaves the third request inside the budget.
#[tokio::test]
async fn the_credential_endpoints_carry_the_strict_auth_rate_limiter() {
    // Global limiter off: whatever answers 429 below came from the per-route one.
    let base = spawn_prod_app_with_rate_limits(0, 2).await;
    let client = reqwest::Client::new();

    let first = failed_login(&client, &base).await;
    assert_eq!(
        first, 401,
        "the first login is inside the budget and should be answered on its merits"
    );

    let second = client
        .post(format!("{base}/api/v1/users/register"))
        .json(&serde_json::json!({
            "username": "rate_limited",
            "email": "rate_limited@example.com",
            "password": PASSWORD,
        }))
        .send()
        .await
        .unwrap();
    assert!(
        second.status().is_success(),
        "the second credential request is still inside the budget: {}",
        second.status()
    );

    let third = failed_login(&client, &base).await;
    assert_eq!(
        third, 429,
        "the credential endpoints must share one strict budget — the auth rate limiter is \
         missing from /users/login or /users/register"
    );

    // It is a per-route limiter, not a second global one: everything else the
    // server serves is untouched by the spent credential budget.
    let health = client.get(format!("{base}/health")).send().await.unwrap();
    assert_eq!(
        health.status(),
        200,
        "the credential limiter must not gate the rest of the server"
    );
}

/// card_0beff149adbd: every door that takes a credential or mails one out
/// without a session carries the same strict budget — not just register and
/// login. With a budget of one, the second request to each route is refused,
/// whatever the first one was answered.
#[tokio::test]
async fn every_unauthenticated_credential_door_carries_the_auth_rate_limiter() {
    let doors: [(&str, serde_json::Value); 5] = [
        (
            "/api/v1/users/forgot-password",
            serde_json::json!({"email": "nobody@example.com"}),
        ),
        (
            "/api/v1/users/reset-password",
            serde_json::json!({"token": "not-a-token", "new_password": PASSWORD}),
        ),
        (
            "/api/v1/users/mfa/verify",
            serde_json::json!({"mfa_token": "not-a-token", "code": "000000"}),
        ),
        ("/api/v1/users/passkeys/login/start", serde_json::json!({})),
        (
            "/api/v1/users/passkeys/login/finish",
            serde_json::json!({"state": "not-a-state", "credential": {}}),
        ),
    ];
    for (path, body) in doors {
        let base = spawn_prod_app_with_rate_limits(0, 1).await;
        let client = reqwest::Client::new();
        let first = client
            .post(format!("{base}{path}"))
            .json(&body)
            .send()
            .await
            .unwrap()
            .status();
        assert_ne!(first, 429, "{path}: the first request is inside the budget");
        let second = client
            .post(format!("{base}{path}"))
            .json(&body)
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(second, 429, "{path} does not carry the auth rate limiter");
    }
}

/// The registry's token endpoint is a password door too — `docker login`
/// presents the account password there as Basic credentials — and it is
/// anonymous by necessity, being the realm of the registry's challenge. It
/// carries the same strict budget as `/users/login`.
#[tokio::test]
async fn the_registry_token_endpoint_carries_the_auth_rate_limiter() {
    use base64::Engine as _;

    let base = spawn_prod_app_with_rate_limits(0, 1).await;
    let client = reqwest::Client::new();
    let basic = base64::engine::general_purpose::STANDARD.encode("nobody:not-the-password");
    let attempt = || {
        client
            .get(format!("{base}/v2/auth/token?service=plombir-git"))
            .header("authorization", format!("Basic {basic}"))
            .send()
    };
    let first = attempt().await.unwrap().status();
    assert_ne!(first, 429, "the first guess is inside the budget");
    let second = attempt().await.unwrap().status();
    assert_eq!(
        second, 429,
        "/v2/auth/token does not carry the auth rate limiter"
    );
}

/// Every image of a `docker pull` asks this endpoint for a token, with no
/// credential or with an access token. Neither is a guess at a password, so
/// neither spends the budget that stops one: ten pulls a minute used to lock
/// the address out of the registry and of the web login too
/// (card_f6487c4558ac).
#[tokio::test]
async fn registry_tokens_do_not_spend_the_password_budget() {
    use base64::Engine as _;

    let base = spawn_prod_app_with_rate_limits(0, 10).await;
    let client = reqwest::Client::new();
    let (session, _) = crate::common::register_full(&base, "puller", "puller@example.com").await;
    let created = client
        .post(format!("{base}/api/v1/users/tokens"))
        .bearer_auth(&session)
        .json(&serde_json::json!({ "name": "docker-cli", "scopes": "repo" }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    let created: serde_json::Value = created.json().await.unwrap();
    let access_token = created["token"].as_str().unwrap();

    let ask = |credentials: Option<String>| {
        let mut request = client.get(format!("{base}/v2/auth/token?service=plombir-git"));
        if let Some(credentials) = credentials {
            let basic = base64::engine::general_purpose::STANDARD.encode(credentials);
            request = request.header("authorization", format!("Basic {basic}"));
        }
        async move { request.send().await.unwrap() }
    };
    for attempt in 1..=50 {
        let status = ask(None).await.status();
        assert_eq!(status, 200, "anonymous token {attempt} of 50");
        let status = ask(Some(format!("puller:{access_token}"))).await.status();
        assert_eq!(status, 200, "token {attempt} of 50 for an access token");
    }
    assert_eq!(
        failed_login(&client, &base).await,
        401,
        "the pulls locked this address out of the web login"
    );

    // A password is still a guess, whatever it is made to look like: one that
    // is no live access token spends the budget it shares with the web login.
    let mut refused = None;
    for attempt in 1..=10 {
        let answer = ask(Some(format!("{access_token}x:guess-{attempt}"))).await;
        if answer.status() == 429 {
            refused = Some(answer);
            break;
        }
        assert_eq!(answer.status(), 401, "guess {attempt}");
    }
    let refused = refused.expect("ten guesses, a login and a registration fit into a budget of 10");
    let body: serde_json::Value = refused.json().await.expect("the registry's envelope");
    assert_eq!(body["errors"][0]["code"], "TOOMANYREQUESTS");
    assert_eq!(failed_login(&client, &base).await, 429);

    // And who is not guessing goes on pulling.
    assert_eq!(ask(None).await.status(), 200);
    let status = ask(Some(format!("puller:{access_token}"))).await.status();
    assert_eq!(status, 200);
}

/// The endpoint needs no account and every scope is a permission check, so
/// asking for tokens is bounded as well, apart from the web login.
#[tokio::test]
async fn registry_tokens_have_a_budget_of_their_own() {
    let base = spawn_prod_app_with_all_rate_limits(0, 10, 0, 2).await;
    let client = reqwest::Client::new();
    let token = || {
        client
            .get(format!("{base}/v2/auth/token?service=plombir-git"))
            .send()
    };
    assert_eq!(token().await.unwrap().status(), 200);
    assert_eq!(token().await.unwrap().status(), 200);
    assert_eq!(token().await.unwrap().status(), 429);
    assert_eq!(failed_login(&client, &base).await, 401);
}

/// The acceptance of card_0beff149adbd in the shipped numbers: ten reset
/// requests a minute from one client are answered, the eleventh is not.
#[tokio::test]
async fn the_eleventh_reset_request_in_a_window_is_refused() {
    let base = spawn_prod_app_with_rate_limits(0, 10).await;
    let client = reqwest::Client::new();
    for attempt in 1..=10 {
        let status = client
            .post(format!("{base}/api/v1/users/forgot-password"))
            .json(&serde_json::json!({"email": format!("victim{attempt}@example.com")}))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, 200, "reset request {attempt} of 10");
    }
    let eleventh = client
        .post(format!("{base}/api/v1/users/forgot-password"))
        .json(&serde_json::json!({"email": "victim11@example.com"}))
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(eleventh, 429);
}

/// Anonymous global search has a budget of its own, and a signed-in caller
/// never spends it (card_6a490a48d411, from the PR #14 audit). The global and
/// credential limiters are off here, so a 429 can only come from this one.
#[tokio::test]
async fn anonymous_search_carries_its_own_rate_limiter() {
    let base = spawn_prod_app_with_all_rate_limits(0, 0, 2, 0).await;
    let client = reqwest::Client::new();
    let search = format!("{base}/api/v1/search?q=anything");

    for attempt in 1..=2 {
        let status = client.get(&search).send().await.unwrap().status();
        assert_eq!(
            status, 200,
            "anonymous search {attempt} is inside the budget"
        );
    }
    let refused = client.get(&search).send().await.unwrap();
    assert_eq!(
        refused.status(),
        429,
        "the third anonymous search is over it"
    );

    let (token, _) = crate::common::register_full(&base, "searcher", "searcher@example.com").await;
    for attempt in 1..=3 {
        let status = client
            .get(&search)
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(
            status, 200,
            "signed-in search {attempt} spends no anonymous budget"
        );
    }
}

/// The seconds a refusal tells its caller to wait.
fn retry_after(headers: &header::HeaderMap) -> u64 {
    headers
        .get(header::RETRY_AFTER)
        .expect("a rate-limit refusal says when to come back")
        .to_str()
        .expect("Retry-After is text")
        .parse()
        .expect("Retry-After is a number of seconds")
}

/// A refused sign-in arrives in the envelope the sign-in page reads, with the
/// time left in the window; so does every other refusal of a limiter.
#[tokio::test]
async fn a_rate_limit_refusal_says_when_to_come_back() {
    let base = spawn_prod_app_with_rate_limits(0, 1).await;
    let client = reqwest::Client::new();
    failed_login(&client, &base).await;
    let refused = client
        .post(format!("{base}/api/v1/users/login"))
        .json(&serde_json::json!({ "login": "nobody", "password": "wrong" }))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 429);
    assert!((1..=60).contains(&retry_after(refused.headers())));
    let body: serde_json::Value = refused.json().await.expect("a JSON envelope");
    assert_eq!(body["error"]["code"], "RATE_LIMITED");
    assert!(body["error"]["message"]
        .as_str()
        .is_some_and(|message| message.contains("Too many requests")));

    let base = spawn_prod_app_with_rate_limits(1, 0).await;
    client.get(format!("{base}/health")).send().await.unwrap();
    for path in ["health", "api/v1/repos", "v2/", "a/b/info/refs"] {
        let refused = client.get(format!("{base}/{path}")).send().await.unwrap();
        assert_eq!(refused.status(), 429, "{path}");
        assert!(
            (1..=60).contains(&retry_after(refused.headers())),
            "{path}: {:?}",
            refused.headers()
        );
    }
}
