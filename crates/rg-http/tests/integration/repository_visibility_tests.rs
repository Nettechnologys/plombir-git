//! A repository name supplied by the caller is still a guess. Hidden and
//! absent repositories must have the same answer, including the HTML document.

use crate::common::{
    build_test_app_state, register_full, setup_test_db, spawn_test_app_with_db,
    spawn_test_app_with_routes, wait_for_listener,
};
use reqwest::{Client, Method, RequestBuilder};
use rg_db::entities::repository;
use sea_orm::{ActiveModelTrait, Set};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

async fn fixture() -> (String, String, String) {
    let (db, dir) = setup_test_db().await;
    let root = dir.path().join("repos");
    std::fs::create_dir_all(&root).unwrap();
    let web = dir.path().join("web");
    std::fs::create_dir_all(&web).unwrap();
    std::fs::write(
        web.join("index.html"),
        "<!doctype html><html><head><title>Plombir Git</title></head><body>SPA</body></html>",
    )
    .unwrap();
    let mut state = build_test_app_state(db, root);
    state.spa_build_dir = Arc::new(web);
    let app = rg_http::create_router_for_test_with_static_files(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _dir = dir;
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    wait_for_listener(&addr.to_string()).await;
    let base = format!("http://{addr}");
    let (owner, outsider) = populate(&base).await;
    (base, owner, outsider)
}

/// The two accounts, and the owner's private `secret` and public `open`.
async fn populate(base: &str) -> (String, String) {
    let (owner, _) = register_full(base, "visible-owner", "visible-owner@example.com").await;
    let (outsider, _) =
        register_full(base, "visible-outsider", "visible-outsider@example.com").await;
    for (name, private) in [("secret", true), ("open", false)] {
        let response = Client::new().post(format!("{base}/api/v1/repos"))
            .bearer_auth(&owner)
            .json(&json!({"name": name, "is_private": private, "auto_init": true, "readme": "default"}))
            .send().await.unwrap();
        assert_eq!(response.status(), 201, "{}", response.text().await.unwrap());
    }
    (owner, outsider)
}

/// A personal access token of `session`'s account, as package clients hold one.
async fn access_token(base: &str, session: &str) -> String {
    let response = Client::new()
        .post(format!("{base}/api/v1/users/tokens"))
        .bearer_auth(session)
        .json(&json!({"name": "packages", "scopes": "repo"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    response.json::<Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn answer(base: &str, path: &str, method: Method, credential: Option<&str>) -> (u16, Value) {
    let mut request = Client::new().request(method, format!("{base}{path}"));
    if let Some(credential) = credential {
        request = request.bearer_auth(credential);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    let mut body: Value = response.json().await.unwrap();
    if let Some(error) = body.get_mut("error").and_then(Value::as_object_mut) {
        error.remove("request_id");
    }
    (status, body)
}

#[tokio::test]
async fn hidden_and_absent_repository_rest_reads_are_identical_for_sessions_and_pats() {
    let (base, owner, outsider) = fixture().await;
    let token = Client::new()
        .post(format!("{base}/api/v1/users/tokens"))
        .bearer_auth(&outsider)
        .json(&json!({"name": "visibility", "scopes": "repo"}))
        .send()
        .await
        .unwrap();
    assert_eq!(token.status(), 201);
    let token = token.json::<Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned();
    for credential in [None, Some(outsider.as_str()), Some(token.as_str())] {
        for suffix in [
            "",
            "/tree",
            "/tree/commits",
            "/commit-count",
            "/languages",
            "/files",
            "/branches",
            "/tags",
            "/log",
            "/stargazers",
            "/forks",
            "/issues",
            "/pulls",
            "/milestones",
            "/releases",
            "/wiki",
            "/collaborators",
            "/mirror",
        ] {
            let private = answer(
                &base,
                &format!("/api/v1/repos/visible-owner/secret{suffix}"),
                Method::GET,
                credential,
            )
            .await;
            let missing = answer(
                &base,
                &format!("/api/v1/repos/visible-owner/absent{suffix}"),
                Method::GET,
                credential,
            )
            .await;
            assert_eq!(private.0, 404, "{suffix}: {private:?}");
            assert_eq!(private, missing, "{suffix}: hidden and absent differ");
            assert_eq!(private.1["error"]["code"], "NOT_FOUND");
            assert_eq!(private.1["error"]["message"], "repository not found");
        }
    }
    assert_eq!(
        answer(
            &base,
            "/api/v1/repos/visible-owner/secret",
            Method::GET,
            Some(&owner)
        )
        .await
        .0,
        200
    );
    assert_eq!(
        answer(&base, "/api/v1/repos/visible-owner/open", Method::GET, None)
            .await
            .0,
        200
    );
}

#[tokio::test]
async fn token_confinement_and_repository_mutations_do_not_confirm_hidden_names() {
    let (base, owner, outsider) = fixture().await;
    let token = Client::new()
        .post(format!("{base}/api/v1/users/tokens"))
        .bearer_auth(&owner)
        .json(&json!({"name": "only-open", "repositories": ["visible-owner/open"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(token.status(), 201);
    let token = token.json::<Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned();
    for method in [Method::GET, Method::DELETE] {
        for credential in [&outsider, &token] {
            let private = answer(
                &base,
                "/api/v1/repos/visible-owner/secret",
                method.clone(),
                Some(credential),
            )
            .await;
            let missing = answer(
                &base,
                "/api/v1/repos/visible-owner/absent",
                method.clone(),
                Some(credential),
            )
            .await;
            assert_eq!(private.0, 404, "{method}: {private:?}");
            assert_eq!(private, missing, "{method}");
        }
    }
    assert_eq!(
        answer(
            &base,
            "/api/v1/repos/visible-owner/open",
            Method::GET,
            Some(&token)
        )
        .await
        .0,
        200
    );
    assert_eq!(
        answer(
            &base,
            "/api/v1/repos/visible-owner/secret",
            Method::GET,
            Some(&owner)
        )
        .await
        .0,
        200
    );
}

#[tokio::test]
async fn html_uses_a_real_404_without_private_metadata_and_never_caches_it() {
    let (base, owner, outsider) = fixture().await;
    for credential in [None, Some(outsider.as_str())] {
        for suffix in ["", "/network", "/blob/README.md", "/settings"] {
            let mut bodies = Vec::new();
            for name in ["secret", "absent"] {
                let mut request = Client::new().get(format!("{base}/visible-owner/{name}{suffix}"));
                if let Some(credential) = credential {
                    request = request.bearer_auth(credential);
                }
                let response = request.send().await.unwrap();
                assert_eq!(response.status(), 404, "{name}{suffix}");
                assert!(response.headers()["content-type"]
                    .to_str()
                    .unwrap()
                    .starts_with("text/html"));
                assert_eq!(response.headers()["cache-control"], "private, no-store");
                assert_eq!(response.headers()["vary"], "Cookie, Authorization");
                let body = response.text().await.unwrap();
                assert!(!body.contains("secret") && !body.contains("visible-owner"));
                bodies.push(body);
            }
            assert_eq!(bodies[0], bodies[1]);
        }
    }
    for (path, credential) in [
        ("/visible-owner/secret", Some(owner.as_str())),
        ("/visible-owner/open", None),
        ("/settings/profile", None),
    ] {
        let mut request = Client::new().get(format!("{base}{path}"));
        if let Some(credential) = credential {
            request = request.bearer_auth(credential);
        }
        assert_eq!(request.send().await.unwrap().status(), 200, "{path}");
    }
}

#[tokio::test]
async fn git_challenges_guesses_equally_and_authenticated_outsiders_get_not_found() {
    let (base, owner, outsider) = fixture().await;
    for (credential, expected) in [(None, 401), (Some(outsider.as_str()), 404)] {
        let mut replies = Vec::new();
        for name in ["secret", "absent"] {
            let mut request = Client::new().get(format!(
                "{base}/git/visible-owner/{name}/info/refs?service=git-upload-pack"
            ));
            if let Some(credential) = credential {
                request = request.bearer_auth(credential);
            }
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), expected);
            let challenge = response.headers().get("www-authenticate").cloned();
            assert_eq!(challenge.is_some(), credential.is_none());
            replies.push((challenge, response.text().await.unwrap()));
        }
        assert_eq!(replies[0], replies[1]);
    }
    let response = Client::new()
        .get(format!(
            "{base}/git/visible-owner/secret/info/refs?service=git-upload-pack"
        ))
        .bearer_auth(&owner)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn lfs_guesses_and_forged_capabilities_do_not_disclose_repositories() {
    let (base, owner, outsider) = fixture().await;
    let client = Client::new();
    let oid = "a".repeat(64);
    let secret = answer(
        &base,
        "/api/v1/repos/visible-owner/secret",
        Method::GET,
        Some(&owner),
    )
    .await
    .1;
    let revoked = rg_core::lfs::service::sign_ssh_grant(
        b"test-secret-key",
        rg_core::lfs::service::LfsActionKind::Download,
        secret["id"].as_i64().unwrap(),
        chrono::Utc::now().timestamp() + 600,
        rg_core::lfs::service::LfsActor::DeployKey { key_id: i64::MAX },
    )
    .unwrap();
    for (authorization, expected) in [
        (None, 401),
        (Some(format!("Bearer {outsider}")), 404),
        (Some("SSH-LFS forged".to_string()), 401),
        (Some(format!("SSH-LFS {revoked}")), 401),
    ] {
        for locks in [false, true] {
            let mut replies = Vec::new();
            for name in ["secret", "absent"] {
                let path = if locks { "locks" } else { "objects/batch" };
                let url = format!("{base}/api/v1/repos/visible-owner/{name}/lfs/{path}");
                let mut request = if locks {
                    client.get(url)
                } else {
                    client
                        .post(url)
                        .json(&json!({"operation":"download","objects":[{"oid":oid,"size":1}]}))
                };
                if let Some(header) = &authorization {
                    request = request.header("Authorization", header);
                }
                let response = request.send().await.unwrap();
                assert_eq!(response.status(), expected, "{name}/{path}");
                let mut body: Value = response.json().await.unwrap();
                body["error"].as_object_mut().unwrap().remove("request_id");
                replies.push(body);
            }
            assert_eq!(replies[0], replies[1]);
        }
    }
    // A forged (including forged-expired) signed URL gets the same 404 as a
    // missing repository. An authenticated, genuinely expired capability still
    // retains its actionable 410, covered by lfs_signed_url_tests.
    for expires in [1, chrono::Utc::now().timestamp() + 600] {
        let mut replies = Vec::new();
        for name in ["secret", "absent"] {
            let response = client.get(format!("{base}/api/v1/repos/visible-owner/{name}/lfs/objects/{oid}?expires={expires}&signature=bad"))
                .send().await.unwrap();
            assert_eq!(response.status(), 404);
            let mut body: Value = response.json().await.unwrap();
            body["error"].as_object_mut().unwrap().remove("request_id");
            replies.push(body);
        }
        assert_eq!(replies[0], replies[1]);
    }
    let response = client
        .post(format!(
            "{base}/api/v1/repos/visible-owner/secret/lfs/objects/batch"
        ))
        .bearer_auth(owner)
        .json(&json!({"operation":"download","objects":[]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
}

/// The package addresses that are the web interface's JSON API and no client
/// protocol: an anonymous caller is told a hidden repository is not there, as
/// everywhere else in the API. Every other package route is a registry's.
const PACKAGE_JSON_API: &[&str] = &[
    "/packages",
    "/packages/oci/images",
    "/packages/oci/images/{digest}",
    "/packages/{pkg_type}/publish",
    "/packages/{pkg_type}/list",
    "/packages/npm/publish",
    "/packages/npm/list",
    "/packages/{pkg_type}/{pkg_name}",
    "/packages/{pkg_type}/{pkg_name}/versions",
    "/packages/{pkg_type}/{pkg_name}/{version}",
    "/packages/{pkg_type}/{pkg_name}/{version}/yank",
];

/// Everything a caller can compare: the status, the headers and the body,
/// without the three values that differ between any two requests.
async fn whole_reply(request: RequestBuilder) -> (u16, BTreeMap<String, String>, String) {
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .filter(|(name, _)| {
            !matches!(
                name.as_str(),
                "date" | "x-request-id" | "content-security-policy"
            )
        })
        .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_owned()))
        .collect();
    let body = response.text().await.unwrap();
    let body = match serde_json::from_str::<Value>(&body) {
        Ok(mut json) => {
            if let Some(error) = json.get_mut("error").and_then(Value::as_object_mut) {
                error.remove("request_id");
            }
            json.to_string()
        }
        Err(_) => body,
    };
    (status, headers, body)
}

/// Walks the route table, so a registry route added later is asked the same
/// question: without an account, "sign in" in the client's own scheme; with
/// one that may not read the repository, "not found"; and in both cases the
/// same reply for a hidden repository and for a name nobody has taken.
#[tokio::test]
async fn registries_ask_for_credentials_without_confirming_hidden_repositories() {
    const REPO: &str = "/api/v1/repos/{owner}/{name}";
    let (base, facts) = spawn_test_app_with_routes().await;
    let (_, outsider) = populate(&base).await;
    let outsider_token = access_token(&base, &outsider).await;
    let client = Client::new();
    let mut json_api = BTreeSet::new();
    let mut registries = BTreeSet::new();

    for fact in &facts {
        let Some(route) = fact
            .path
            .strip_prefix(REPO)
            .filter(|route| *route == "/packages" || route.starts_with("/packages/"))
        else {
            continue;
        };
        let is_json_api = PACKAGE_JSON_API.contains(&route);
        if is_json_api {
            json_api.insert(route);
        }
        // The generic file route is every format's download address.
        let formats: &[&str] = if route.contains("{pkg_type}") {
            &["generic", "cargo", "npm"]
        } else {
            &[""]
        };
        for format in formats {
            let tail = route
                .replace("{pkg_type}", format)
                .split('/')
                .map(|segment| {
                    if segment.starts_with('{') {
                        "x"
                    } else {
                        segment
                    }
                })
                .collect::<Vec<_>>()
                .join("/");
            // `npm/x` is the npm client's metadata address, whichever route
            // the segments were taken from.
            if is_json_api && *format == "npm" && tail.split('/').count() == 4 {
                continue;
            }
            let method = Method::from_bytes(fact.method.as_bytes()).unwrap();
            let scheme = if tail.starts_with("/packages/cargo/") {
                "Cargo login_url=\""
            } else {
                "Basic realm=\""
            };
            for (who, credential, status) in [
                ("anonymous", None, 401),
                ("wrong password", Some(("visible-owner", "wrong")), 401),
                ("revoked token", Some(("visible-owner", "ifp_revoked")), 401),
                (
                    "outsider",
                    Some(("visible-outsider", outsider_token.as_str())),
                    404,
                ),
            ] {
                let label = format!("{who}: {method} {tail}");
                let mut replies = Vec::new();
                for repo in [
                    "visible-owner/secret",
                    "visible-owner/absent",
                    "nobody/absent",
                ] {
                    let mut request =
                        client.request(method.clone(), format!("{base}/api/v1/repos/{repo}{tail}"));
                    if let Some((user, password)) = credential {
                        request = request.basic_auth(user, Some(password));
                    }
                    replies.push(whole_reply(request).await);
                }
                assert_eq!(replies[0], replies[1], "{label}");
                assert_eq!(replies[0], replies[2], "{label}");
                let challenge = replies[0].1.get("www-authenticate");
                if is_json_api {
                    // A dead token is refused as such everywhere.
                    let expected = if who == "revoked token" { 401 } else { 404 };
                    assert_eq!(replies[0].0, expected, "{label}: {:?}", replies[0]);
                    assert_eq!(challenge, None, "{label}");
                    continue;
                }
                registries.insert(route);
                assert_eq!(replies[0].0, status, "{label}: {:?}", replies[0]);
                assert_eq!(
                    challenge.is_some_and(|challenge| challenge.starts_with(scheme)),
                    status == 401,
                    "{label}: {challenge:?}"
                );
            }
        }
    }
    assert_eq!(
        json_api,
        PACKAGE_JSON_API.iter().copied().collect(),
        "the list names a route that is gone"
    );
    for protocol in [
        "cargo", "npm", "pypi", "maven", "nuget", "rubygems", "helm", "composer",
    ] {
        assert!(
            registries
                .iter()
                .any(|route| route.starts_with(&format!("/packages/{protocol}/"))),
            "no {protocol} route was asked"
        );
    }
}

/// `mvn`, `dotnet` and `cargo` send nothing until they are asked to, so a
/// private registry that answered `404` could be published to and never
/// installed from (audit findings F79 and F88).
#[tokio::test]
async fn a_client_that_waits_for_the_challenge_installs_from_a_private_repository() {
    let (base, owner, _) = fixture().await;
    let token = access_token(&base, &owner).await;
    let client = Client::new();
    let registry = |repo: &str| format!("{base}/api/v1/repos/visible-owner/{repo}/packages");
    let pom = "<project><modelVersion>4.0.0</modelVersion><groupId>com.example</groupId>\
               <artifactId>lib</artifactId><version>1.0.0</version></project>";
    let pom_path = "/maven/com/example/lib/1.0.0/lib-1.0.0.pom";
    for repo in ["secret", "open"] {
        // Maven signs its uploads in without being asked, and only those.
        let published = client
            .put(format!("{}{pom_path}", registry(repo)))
            .basic_auth("visible-owner", Some(&token))
            .body(pom)
            .send()
            .await
            .unwrap();
        assert_eq!(published.status(), 201, "{repo}");
    }

    for path in [
        pom_path,
        "/maven/com/example/lib/maven-metadata.xml",
        "/maven/com.example%3Alib/1.0.0/lib-1.0.0.pom",
        "/nuget/index.json",
        "/pypi/simple/",
        "/rubygems/versions",
        "/helm/index.yaml",
        "/composer/packages.json",
    ] {
        let url = format!("{}{path}", registry("secret"));
        let asked = client.get(&url).send().await.unwrap();
        assert_eq!(asked.status(), 401, "{path}");
        assert_eq!(
            asked.headers()["www-authenticate"],
            "Basic realm=\"Plombir Git\"",
            "{path}"
        );
        let served = client
            .get(&url)
            .basic_auth("visible-owner", Some(&token))
            .send()
            .await
            .unwrap();
        assert_eq!(served.status(), 200, "{path}");
    }

    // cargo: the token goes bare, and only `auth-required` makes it follow the
    // index entries and the downloads as well.
    let config = "/cargo/index/config.json";
    let asked = client
        .get(format!("{}{config}", registry("secret")))
        .send()
        .await
        .unwrap();
    assert_eq!(asked.status(), 401);
    assert_eq!(
        asked.headers()["www-authenticate"],
        format!("Cargo login_url=\"{base}/settings/tokens\"")
    );
    let served = client
        .get(format!("{}{config}", registry("secret")))
        .header("Authorization", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(served.status(), 200);
    assert_eq!(served.json::<Value>().await.unwrap()["auth-required"], true);

    // A public repository asks readers for nothing, and what it does not hold
    // is missing rather than guarded.
    let public = client
        .get(format!("{}{config}", registry("open")))
        .send()
        .await
        .unwrap();
    assert_eq!(public.status(), 200);
    assert_eq!(
        public.json::<Value>().await.unwrap().get("auth-required"),
        None
    );
    for (path, status) in [
        (pom_path, 200),
        ("/maven/com/example/lib/9.9.9/lib-9.9.9.pom", 404),
        ("/npm/nothing-here", 404),
    ] {
        let response = client
            .get(format!("{}{path}", registry("open")))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{path}");
        assert!(!response.headers().contains_key("www-authenticate"));
    }
    let refused = client
        .put(format!("{}{pom_path}", registry("open")))
        .body(pom)
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 401);
    assert_eq!(
        refused.headers()["www-authenticate"],
        "Basic realm=\"Plombir Git\""
    );
}

/// A `Basic` challenge makes a browser open its own password window over the
/// page. The web interface has its own sign-in, and reads two of the registry
/// addresses.
#[tokio::test]
async fn a_page_reading_a_registry_address_is_refused_without_a_password_window() {
    let (base, _, _) = fixture().await;
    let mut replies = Vec::new();
    for repo in ["secret", "absent"] {
        let (status, headers, body) = whole_reply(
            Client::new()
                .get(format!(
                    "{base}/api/v1/repos/visible-owner/{repo}/packages/npm/left-pad"
                ))
                .header("Sec-Fetch-Site", "same-origin"),
        )
        .await;
        assert_eq!(status, 401, "{repo}: {body}");
        assert!(!headers.contains_key("www-authenticate"), "{repo}");
        replies.push((headers, body));
    }
    assert_eq!(replies[0], replies[1]);
}

/// The challenge must not get in front of a renamed repository's old address,
/// nor say where a hidden one went.
#[tokio::test]
async fn a_registry_moved_by_a_rename_is_followed_only_by_who_may_read_it() {
    let (base, owner, _) = fixture().await;
    let token = access_token(&base, &owner).await;
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    for name in ["secret", "open"] {
        let renamed = client
            .patch(format!("{base}/api/v1/repos/visible-owner/{name}"))
            .bearer_auth(&owner)
            .json(&json!({"name": format!("{name}-moved")}))
            .send()
            .await
            .unwrap();
        assert_eq!(renamed.status(), 200, "{name}");
    }
    let get = |name: &str| {
        client.get(format!(
            "{base}/api/v1/repos/visible-owner/{name}/packages/nuget/index.json"
        ))
    };

    // The public one leads on, also for a client whose credentials are not ours.
    for request in [
        get("open"),
        get("open").basic_auth("visible-owner", Some("wrong")),
    ] {
        let (status, headers, body) = whole_reply(request).await;
        assert_eq!(status, 308, "{body}");
        assert!(headers["location"].contains("/open-moved/packages/nuget/index.json"));
    }
    for password in [None, Some("wrong")] {
        let mut replies = Vec::new();
        for name in ["secret", "absent"] {
            let mut request = get(name);
            if let Some(password) = password {
                request = request.basic_auth("visible-owner", Some(password));
            }
            replies.push(whole_reply(request).await);
        }
        assert_eq!(replies[0].0, 401, "{:?}", replies[0]);
        assert_eq!(replies[0], replies[1]);
    }
    let (status, headers, _) =
        whole_reply(get("secret").basic_auth("visible-owner", Some(&token))).await;
    assert_eq!(status, 308);
    assert!(headers["location"].contains("/secret-moved/"));
}

/// The container registry refuses in its own protocol: a `401` naming the
/// token a client should come back with. The one difference a caller may see
/// between a hidden image and an absent one is the name it asked about itself.
#[tokio::test]
async fn the_container_registry_does_not_confirm_a_hidden_repository() {
    let (base, _, outsider) = fixture().await;
    let outsider_token = access_token(&base, &outsider).await;
    let client = Client::new();
    let digest = format!("sha256:{}", "a".repeat(64));

    for credential in [None, Some(outsider_token.as_str())] {
        let mut grants = Vec::new();
        let mut tokens = Vec::new();
        for name in ["secret", "absent"] {
            let mut request = client.get(format!("{base}/v2/auth/token")).query(&[(
                "scope",
                format!("repository:visible-owner/{name}:pull,push"),
            )]);
            if let Some(password) = credential {
                request = request.basic_auth("visible-outsider", Some(password));
            }
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), 200);
            let mut reply: Value = response.json().await.unwrap();
            let token = reply["token"].as_str().unwrap().to_owned();
            let claims = rg_core::auth::oci_token::validate_oci_token(&token, "test-secret-key")
                .expect("a token of this registry");
            assert!(
                !claims.scope.iter().any(|scope| scope.contains(name)),
                "{name}: {:?}",
                claims.scope
            );
            for unique in ["token", "issued_at"] {
                reply.as_object_mut().unwrap().remove(unique);
            }
            grants.push(reply);
            tokens.push(token);
        }
        assert_eq!(grants[0], grants[1]);

        let mut bearers = vec![Some(tokens)];
        bearers.push(credential.map(|_| vec![outsider.clone(), outsider.clone()]));
        for bearer in bearers {
            for (method, path) in [
                (Method::GET, "manifests/latest".to_owned()),
                (Method::HEAD, "manifests/latest".to_owned()),
                (Method::PUT, "manifests/latest".to_owned()),
                (Method::DELETE, format!("manifests/{digest}")),
                (Method::GET, "tags/list".to_owned()),
                (Method::GET, format!("blobs/{digest}")),
                (Method::HEAD, format!("blobs/{digest}")),
                (Method::POST, "blobs/uploads/".to_owned()),
            ] {
                let mut replies = Vec::new();
                for (index, name) in ["secret", "absent"].into_iter().enumerate() {
                    let mut request = client.request(
                        method.clone(),
                        format!("{base}/v2/visible-owner/{name}/{path}"),
                    );
                    if let Some(tokens) = &bearer {
                        request = request.bearer_auth(&tokens[index]);
                    }
                    let (status, mut headers, body) = whole_reply(request).await;
                    let challenge = headers
                        .remove("www-authenticate")
                        .unwrap_or_else(|| panic!("{method} {name}/{path}: no challenge"));
                    replies.push((
                        status,
                        headers,
                        body.replace(name, "<asked>"),
                        challenge.replace(name, "<asked>"),
                    ));
                }
                assert_eq!(replies[0].0, 401, "{method} {path}: {:?}", replies[0]);
                assert_eq!(replies[0], replies[1], "{method} {path}");
            }
        }
    }
}

async fn create_repository(base: &str, session: &str, body: Value) -> i64 {
    let response = Client::new()
        .post(format!("{base}/api/v1/repos"))
        .bearer_auth(session)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201, "{}", response.text().await.unwrap());
    response.json::<Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap()
}

/// `hidden-org`, the owner's private organization, with a private repository
/// `secret` in it.
async fn private_organization(base: &str, owner: &str) {
    let response = Client::new()
        .post(format!("{base}/api/v1/orgs"))
        .bearer_auth(owner)
        .json(&json!({"name": "hidden-org", "visibility": "private"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201, "{}", response.text().await.unwrap());
    create_repository(
        base,
        owner,
        json!({"name": "secret", "is_private": true, "auto_init": true, "org": "hidden-org"}),
    )
    .await;
}

/// The reply with every name the caller put into the request taken out of it.
/// `content-length` goes with them: it counts those very letters.
async fn reply_without(
    request: RequestBuilder,
    asked: &[&str],
) -> (u16, BTreeMap<String, String>, String) {
    let (status, mut headers, mut body) = whole_reply(request).await;
    headers.remove("content-length");
    for name in asked {
        body = body.replace(name, "<asked>");
    }
    (status, headers, body)
}

/// `head=<owner>:<branch>` names a second repository — the one of that owner
/// called like the repository in the path. Anybody can have a repository of any
/// name, so the refusal must not say whether the owner has one too (F9).
#[tokio::test]
async fn a_pull_request_head_does_not_confirm_a_hidden_repository() {
    let (base, db) = spawn_test_app_with_db().await;
    let (owner, outsider) = populate(&base).await;
    private_organization(&base, &owner).await;
    for name in ["secret", "absent"] {
        create_repository(
            &base,
            &outsider,
            json!({"name": name, "is_private": false, "auto_init": true}),
        )
        .await;
    }
    let client = Client::new();

    for head_owner in ["visible-owner", "hidden-org"] {
        for credential in [None, Some(&outsider)] {
            let mut replies = Vec::new();
            for name in ["secret", "absent"] {
                let mut request = client.get(format!(
                    "{base}/api/v1/repos/visible-outsider/{name}/compare?base=main&head={head_owner}:main"
                ));
                if let Some(credential) = credential {
                    request = request.bearer_auth(credential);
                }
                replies.push(reply_without(request, &[name]).await);
            }
            assert_eq!(replies[0].0, 400, "compare {head_owner}: {:?}", replies[0]);
            assert_eq!(replies[0], replies[1], "compare {head_owner}");
        }
        let mut replies = Vec::new();
        for name in ["secret", "absent"] {
            let request = client
                .post(format!("{base}/api/v1/repos/visible-outsider/{name}/pulls"))
                .bearer_auth(&outsider)
                .json(&json!({"title": "x", "head": format!("{head_owner}:main"), "base": "main"}));
            replies.push(reply_without(request, &[name]).await);
        }
        assert_eq!(replies[0].0, 400, "pulls {head_owner}: {:?}", replies[0]);
        assert_eq!(replies[0], replies[1], "pulls {head_owner}");
    }

    // A private fork of the very repository in the path, against no fork.
    let open = stored_repository(&db, "visible-owner", "open").await;
    let fork = create_repository(
        &base,
        &owner,
        json!({"name": "open", "is_private": true, "auto_init": true, "org": "hidden-org"}),
    )
    .await;
    let mut fork: repository::ActiveModel = rg_db::ops::repo_ops::find_by_id(&db, fork)
        .await
        .unwrap()
        .unwrap()
        .into();
    fork.origin_repo_id = Set(Some(open.id));
    fork.update(&db).await.unwrap();
    let mut replies = Vec::new();
    for head_owner in ["hidden-org", "nobody"] {
        let request = client.get(format!(
            "{base}/api/v1/repos/visible-owner/open/compare?base=main&head={head_owner}:main"
        ));
        replies.push(reply_without(request, &[head_owner]).await);
    }
    assert_eq!(replies[0].0, 400, "fork: {:?}", replies[0]);
    assert_eq!(replies[0], replies[1], "fork");

    // Whoever may read the fork is past this refusal.
    let (_, _, body) = whole_reply(
        client
            .get(format!(
                "{base}/api/v1/repos/visible-owner/open/compare?base=main&head=hidden-org:main"
            ))
            .bearer_auth(&owner),
    )
    .await;
    assert!(!body.contains("found for head owner"), "{body}");
}

async fn stored_repository(
    db: &rg_db::DatabaseConnection,
    owner: &str,
    name: &str,
) -> repository::Model {
    rg_core::repo::service::find_repo_by_owner_name(db, owner, name)
        .await
        .unwrap()
        .expect("the repository exists")
}

/// `POST /imports` names its target in the body (F9).
#[tokio::test]
async fn an_import_target_does_not_confirm_a_hidden_repository() {
    let (base, _) = spawn_test_app_with_db().await;
    let (owner, outsider) = populate(&base).await;
    private_organization(&base, &owner).await;
    let mut replies = Vec::new();
    for (target_owner, target_name) in [
        ("visible-owner", "secret"),
        ("visible-owner", "absent"),
        ("hidden-org", "secret"),
        ("hidden-org", "absent"),
        ("nobody", "absent"),
    ] {
        let request = Client::new()
            .post(format!("{base}/api/v1/imports"))
            .bearer_auth(&outsider)
            .json(&json!({
                "platform": "git",
                "source_url": "https://example.invalid/x/y.git",
                "target_owner": target_owner,
                "target_name": target_name,
            }));
        replies.push((
            format!("{target_owner}/{target_name}"),
            whole_reply(request).await,
        ));
    }
    let (_, unknown) = replies.pop().unwrap();
    assert_eq!(unknown.0, 403, "{unknown:?}");
    for (target, reply) in replies {
        assert_eq!(reply, unknown, "{target}");
    }
}

/// `GET /repos/{owner}` for a private organization (F9): `GET /orgs/{name}`
/// already answers an outsider as if there were none.
#[tokio::test]
async fn the_repositories_of_a_private_organization_do_not_confirm_it() {
    let (base, _) = spawn_test_app_with_db().await;
    let (owner, outsider) = populate(&base).await;
    private_organization(&base, &owner).await;
    let list = |name: &str, credential: Option<&str>| {
        let request = Client::new().get(format!("{base}/api/v1/repos/{name}"));
        match credential {
            Some(credential) => request.bearer_auth(credential),
            None => request,
        }
    };
    for credential in [None, Some(outsider.as_str())] {
        let hidden = whole_reply(list("hidden-org", credential)).await;
        let absent = whole_reply(list("nobody", credential)).await;
        assert_eq!(hidden.0, 404, "{hidden:?}");
        assert_eq!(hidden, absent);
    }
    let (status, _, body) = whole_reply(list("hidden-org", Some(&owner))).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"secret\""), "{body}");

    // Somebody let into one repository of it is shown that one.
    let added = Client::new()
        .post(format!(
            "{base}/api/v1/repos/hidden-org/secret/collaborators"
        ))
        .bearer_auth(&owner)
        .json(&json!({"username": "visible-outsider", "permission": "read"}))
        .send()
        .await
        .unwrap();
    assert_eq!(added.status(), 201);
    let (status, _, body) = whole_reply(list("hidden-org", Some(&outsider))).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"secret\""), "{body}");
}

/// A token, an agent profile and an agent run keep the id of a repository; the
/// name it goes by today is only for whoever may still read it (F10).
#[tokio::test]
async fn own_listings_do_not_follow_a_repository_the_reader_lost() {
    let (base, db) = spawn_test_app_with_db().await;
    let (owner, outsider) = populate(&base).await;
    let client = Client::new();
    let added = client
        .post(format!(
            "{base}/api/v1/repos/visible-owner/secret/collaborators"
        ))
        .bearer_auth(&owner)
        .json(&json!({"username": "visible-outsider", "permission": "read"}))
        .send()
        .await
        .unwrap();
    assert_eq!(added.status(), 201);
    let outsider_id = added.json::<Value>().await.unwrap()["user_id"]
        .as_i64()
        .unwrap();

    let confined = json!({"name": "confined", "repositories": ["visible-owner/secret"]});
    for (method, path, body, expected) in [
        (Method::POST, "/users/tokens", confined.clone(), 201),
        (
            Method::POST,
            "/users/bots",
            json!({"username": "outsider-bot"}),
            201,
        ),
        (
            Method::POST,
            "/users/bots/outsider-bot/tokens",
            confined,
            201,
        ),
        (
            Method::PUT,
            "/users/bots/outsider-bot/agent",
            json!({"preset": "claude_code", "repositories": ["visible-owner/secret"]}),
            200,
        ),
    ] {
        let response = client
            .request(method, format!("{base}/api/v1{path}"))
            .bearer_auth(&outsider)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status();
        assert_eq!(
            status,
            expected,
            "{path}: {}",
            response.text().await.unwrap()
        );
    }
    let bot = rg_db::ops::user_ops::find_by_username(&db, "outsider-bot")
        .await
        .unwrap()
        .unwrap();
    let secret = stored_repository(&db, "visible-owner", "secret").await;
    rg_db::entities::agent_run::ActiveModel {
        bot_id: Set(bot.id),
        repository_id: Set(secret.id),
        iteration: Set(1),
        triggered_by: Set(outsider_id),
        trigger_key: Set("visibility-test".to_owned()),
        status: Set("succeeded".to_owned()),
        created_at: Set(chrono::Utc::now()),
        finished_at: Set(Some(chrono::Utc::now())),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();

    let listings = [
        "/users/tokens",
        "/users/bots/outsider-bot/tokens",
        "/users/bots/outsider-bot/agent",
        "/users/bots/outsider-bot/agent-runs",
    ];
    let read = |path: &'static str| {
        whole_reply(
            client
                .get(format!("{base}/api/v1{path}"))
                .bearer_auth(&outsider),
        )
    };
    for path in listings {
        let (status, _, body) = read(path).await;
        assert_eq!(status, 200, "{path}: {body}");
        assert!(body.contains("visible-owner/secret"), "{path}: {body}");
    }

    let removed = client
        .delete(format!(
            "{base}/api/v1/repos/visible-owner/secret/collaborators/{outsider_id}"
        ))
        .bearer_auth(&owner)
        .send()
        .await
        .unwrap();
    assert!(removed.status().is_success(), "{}", removed.status());
    let renamed = client
        .patch(format!("{base}/api/v1/repos/visible-owner/secret"))
        .bearer_auth(&owner)
        .json(&json!({"name": "project-nightfall"}))
        .send()
        .await
        .unwrap();
    assert_eq!(renamed.status(), 200);

    for path in listings {
        let (status, _, body) = read(path).await;
        assert_eq!(status, 200, "{path}: {body}");
        assert!(!body.contains("project-nightfall"), "{path}: {body}");
        assert!(!body.contains("visible-owner/"), "{path}: {body}");
    }
}

/// A token confined to repositories is not told where one outside its list
/// went, though its account may read it there (F13).
#[tokio::test]
async fn a_confined_token_does_not_follow_a_rename_outside_its_list() {
    let (base, _) = spawn_test_app_with_db().await;
    let (owner, _) = populate(&base).await;
    let client = Client::new();
    let minted = client
        .post(format!("{base}/api/v1/users/tokens"))
        .bearer_auth(&owner)
        .json(&json!({"name": "only-open", "repositories": ["visible-owner/open"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(minted.status(), 201);
    let token = minted.json::<Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned();
    for (name, new_name) in [("secret", "hidden-roadmap"), ("open", "opened")] {
        let renamed = client
            .patch(format!("{base}/api/v1/repos/visible-owner/{name}"))
            .bearer_auth(&owner)
            .json(&json!({ "name": new_name }))
            .send()
            .await
            .unwrap();
        assert_eq!(renamed.status(), 200, "{name}");
    }
    let still = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    for (method, suffix) in [
        (Method::GET, ""),
        (Method::GET, "/issues"),
        // An address no route answers is refused outside the token's own gate.
        (Method::GET, "/no-such-page"),
        (Method::GET, "/packages/npm/left-pad"),
        (Method::DELETE, ""),
    ] {
        let mut replies = Vec::new();
        for name in ["secret", "absent"] {
            let request = still
                .request(
                    method.clone(),
                    format!("{base}/api/v1/repos/visible-owner/{name}{suffix}"),
                )
                .bearer_auth(&token);
            replies.push(reply_without(request, &[name]).await);
        }
        assert_eq!(replies[0].0, 404, "{method} {suffix}: {:?}", replies[0]);
        assert_eq!(replies[0], replies[1], "{method} {suffix}");
    }

    // The one on its list it still follows, and so does the whole account.
    for (credential, name, target) in [
        (&token, "open", "opened"),
        (&owner, "secret", "hidden-roadmap"),
    ] {
        let response = still
            .get(format!("{base}/api/v1/repos/visible-owner/{name}"))
            .bearer_auth(credential)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 308, "{name}");
        assert_eq!(
            response.headers()["location"],
            format!("/api/v1/repos/visible-owner/{target}")
        );
    }
}

/// Who may write to a public repository, and who may pass its protection
/// rules, is said to those who write to it (F14). The rules themselves stay
/// public: the branch list marks the protected ones for every reader.
#[tokio::test]
async fn a_public_repository_keeps_its_access_lists_to_its_writers() {
    let (base, _) = spawn_test_app_with_db().await;
    let (owner, outsider) = populate(&base).await;
    let (writer, writer_id) =
        register_full(&base, "visible-writer", "visible-writer@example.com").await;
    let repo = format!("{base}/api/v1/repos/visible-owner/open");
    let client = Client::new();
    for (path, body) in [
        (
            "collaborators",
            json!({"username": "visible-writer", "permission": "write"}),
        ),
        (
            "branches/protection",
            json!({"branch_name": "main", "require_pr": true, "allowed_push_user_ids": [writer_id]}),
        ),
        (
            "tags/protection",
            json!({"pattern": "v*", "allowed_user_ids": [writer_id]}),
        ),
        // Who releases to production (card_88574a9c3cd1).
        (
            "actions/environments",
            json!({
                "name": "production", "protected": true, "required_approvals": 1,
                "allowed_approver_ids": [writer_id],
            }),
        ),
    ] {
        let response = client
            .post(format!("{repo}/{path}"))
            .bearer_auth(&owner)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status();
        assert_eq!(status, 201, "{path}: {}", response.text().await.unwrap());
    }
    let read = |path: &str, credential: Option<&str>| {
        let request = client.get(format!("{repo}/{path}"));
        whole_reply(match credential {
            Some(credential) => request.bearer_auth(credential),
            None => request,
        })
    };
    let (_, _, rules) = read("branches/protection", Some(&owner)).await;
    let rules: Value = serde_json::from_str(&rules).unwrap();
    let rule = format!("branches/protection/{}", rules[0]["id"]);

    for (credential, refusal) in [(None, 401), (Some(outsider.as_str()), 403)] {
        let (status, _, body) = read("collaborators", credential).await;
        assert_eq!(status, refusal, "{body}");
        assert!(!body.contains("visible-writer"), "{body}");
        for (path, pattern) in [
            ("branches/protection", "\"main\""),
            (rule.as_str(), "\"main\""),
            ("tags/protection", "\"v*\""),
            ("actions/environments", "\"production\""),
        ] {
            let (status, _, body) = read(path, credential).await;
            assert_eq!(status, 200, "{path}: {body}");
            assert!(body.contains(pattern), "{path}: {body}");
            assert!(!body.contains("visible-writer"), "{path}: {body}");
            assert!(!body.contains(&format!("[{writer_id}]")), "{path}: {body}");
        }
    }
    for credential in [&owner, &writer] {
        for path in [
            "collaborators",
            "branches/protection",
            rule.as_str(),
            "tags/protection",
            "actions/environments",
        ] {
            let (status, _, body) = read(path, Some(credential)).await;
            assert_eq!(status, 200, "{path}: {body}");
            assert!(body.contains("visible-writer"), "{path}: {body}");
        }
    }
}

/// An artifact is addressed by its own id, so nothing in the path says its
/// repository is gone (F15).
#[tokio::test]
async fn an_artifact_of_a_deleted_repository_is_absent() {
    let (base, db) = spawn_test_app_with_db().await;
    let (owner, _) = populate(&base).await;
    let open = stored_repository(&db, "visible-owner", "open").await;
    let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
        &db,
        open.id,
        "1234567890123456789012345678901234567890",
        "refs/heads/main",
        "manual",
        None,
    )
    .await
    .unwrap();
    let stage = rg_db::ops::pipeline_ops::create_stage(&db, pipeline.id, "test", 0)
        .await
        .unwrap();
    let job = rg_db::ops::pipeline_ops::create_job(
        &db, stage.id, "unit", "echo ok", None, None, None, None, None, None, false, None, None,
        None,
    )
    .await
    .unwrap();
    let artifact = rg_db::entities::artifact::ActiveModel {
        job_id: Set(job.id),
        name: Set("report.txt".to_owned()),
        file_path: Set("artifacts/jobs/1/report.txt".to_owned()),
        size: Set(4),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();
    let client = Client::new();
    let ask = |method: Method, id: i64, suffix: &str, credential: Option<&str>| {
        let request = client.request(method, format!("{base}/api/v1/artifacts/{id}{suffix}"));
        whole_reply(match credential {
            Some(credential) => request.bearer_auth(credential),
            None => request,
        })
    };

    let (status, _, body) = ask(Method::GET, artifact.id, "", None).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("report.txt"), "{body}");
    assert!(
        !body.contains("artifacts/jobs"),
        "where the server keeps the file is nobody's business: {body}"
    );

    let mut gone: repository::ActiveModel = open.into();
    gone.deleted_at = Set(Some(chrono::Utc::now()));
    gone.update(&db).await.unwrap();
    for credential in [None, Some(owner.as_str())] {
        for (method, suffix) in [
            (Method::GET, ""),
            (Method::GET, "/download"),
            (Method::DELETE, ""),
        ] {
            let deleted = ask(method.clone(), artifact.id, suffix, credential).await;
            let absent = ask(method.clone(), artifact.id + 1000, suffix, credential).await;
            assert!(
                deleted.0 == 404 || (credential.is_none() && method == Method::DELETE),
                "{method} {suffix}: {deleted:?}"
            );
            assert_eq!(deleted, absent, "{method} {suffix}");
        }
    }
}
