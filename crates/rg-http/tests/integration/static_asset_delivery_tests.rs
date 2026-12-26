//! How the files of the web app are handed out (card_788017c8dceb): compressed
//! when the browser takes that, and kept by it for as long as they stay true.

use std::sync::Arc;

use reqwest::header::{
    HeaderMap, ACCEPT_ENCODING, ACCEPT_RANGES, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_RANGE,
    CONTENT_SECURITY_POLICY, IF_MODIFIED_SINCE, IF_RANGE, LAST_MODIFIED, RANGE, VARY,
};

use crate::common::{build_test_app_state, setup_test_db, wait_for_listener};

const CHUNK: &str = "/_app/immutable/chunks/app.a1b2c3.js";
const FOREVER: &str = "public, max-age=31536000, immutable";

async fn app() -> String {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).expect("repo root");
    let build = dir.path().join("spa-build");
    for (path, content) in [
        (
            "index.html",
            "<!doctype html><title>shell</title><script>boot()</script>",
        ),
        ("index.html.br", "br shell"),
        ("_app/immutable/chunks/app.a1b2c3.js", "plain chunk"),
        ("_app/immutable/chunks/app.a1b2c3.js.br", "br chunk"),
        ("_app/immutable/chunks/app.a1b2c3.js.gz", "gz chunk"),
        ("_app/immutable/chunks/bare.js", "never compressed"),
        ("_app/version.json", "{\"version\":\"1\"}"),
        ("service-worker.js", "worker"),
        ("theme.js", "theme"),
    ] {
        let file = build.join(path);
        std::fs::create_dir_all(file.parent().expect("a parent")).expect("folder");
        std::fs::write(file, content).expect("write");
    }
    let mut state = build_test_app_state(db, repo_root);
    state.spa_build_dir = Arc::new(build);
    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _dir = dir;
        axum::serve(listener, app).await.unwrap();
    });
    wait_for_listener(&addr.to_string()).await;
    format!("http://{addr}")
}

async fn get(
    base: &str,
    path: &str,
    headers: &[(reqwest::header::HeaderName, &str)],
) -> (u16, HeaderMap, String) {
    let mut request = reqwest::Client::new().get(format!("{base}{path}"));
    for (name, value) in headers {
        request = request.header(name, *value);
    }
    let response = request.send().await.expect("request");
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    (status, headers, response.text().await.expect("a body"))
}

fn header(headers: &HeaderMap, name: reqwest::header::HeaderName) -> Option<&str> {
    headers.get(name).map(|value| value.to_str().expect("text"))
}

#[tokio::test]
async fn a_file_is_sent_in_the_form_the_browser_takes() {
    let base = app().await;
    for (accepts, encoding, body) in [
        ("gzip, deflate, br", Some("br"), "br chunk"),
        ("gzip", Some("gzip"), "gz chunk"),
        ("br;q=0, gzip", Some("gzip"), "gz chunk"),
        ("identity", None, "plain chunk"),
    ] {
        let (status, headers, got) = get(&base, CHUNK, &[(ACCEPT_ENCODING, accepts)]).await;
        assert_eq!(status, 200);
        assert_eq!(got, body, "{accepts}");
        assert_eq!(header(&headers, CONTENT_ENCODING), encoding, "{accepts}");
        // Said of the plain form too: a shared cache that kept it without this
        // would answer everybody with whichever form came first.
        assert_eq!(header(&headers, VARY), Some("Accept-Encoding"), "{accepts}");
    }
    let (_, headers, got) = get(
        &base,
        "/_app/immutable/chunks/bare.js",
        &[(ACCEPT_ENCODING, "br")],
    )
    .await;
    assert_eq!(got, "never compressed");
    assert_eq!(header(&headers, CONTENT_ENCODING), None);
}

#[tokio::test]
async fn only_what_its_name_pins_is_kept_forever() {
    let base = app().await;
    for (path, expected) in [
        (CHUNK, FOREVER),
        ("/theme.js", "public, max-age=3600"),
        ("/_app/version.json", "no-cache"),
        ("/service-worker.js", "no-cache"),
        ("/", "private, no-store"),
        ("/dashboard", "private, no-store"),
    ] {
        let (status, headers, _) = get(&base, path, &[]).await;
        assert_eq!(status, 200, "{path}");
        assert_eq!(header(&headers, CACHE_CONTROL), Some(expected), "{path}");
    }

    // A chunk of the version before: whoever asks must not keep the page that
    // answers in its place.
    let (status, headers, _) = get(&base, "/_app/immutable/chunks/old.js", &[]).await;
    assert_eq!(status, 404);
    assert_eq!(header(&headers, CACHE_CONTROL), Some("private, no-store"));
}

/// The shell is made for each request, with its own nonce: the compressed copy
/// the build leaves beside it is never what a page gets.
#[tokio::test]
async fn the_shell_is_never_the_compressed_file() {
    let base = app().await;
    let (_, headers, body) = get(&base, "/dashboard", &[(ACCEPT_ENCODING, "br")]).await;
    assert!(body.contains("<title>shell</title>"), "{body}");
    assert_eq!(header(&headers, CONTENT_ENCODING), None);
    assert_eq!(header(&headers, VARY), Some("Cookie, Authorization"));
}

/// By the name of its file too: the page that names the script it may run is made
/// here, and the file on disk is a page whose script the browser refuses
/// (card_db04037cb6ab).
#[tokio::test]
async fn the_shell_is_the_same_page_under_the_name_of_its_file() {
    let base = app().await;
    for path in [
        "/",
        "/index.html",
        "/index%2Ehtml",
        "//index.html",
        "/index.html?from=bookmark",
    ] {
        let (status, headers, body) = get(&base, path, &[(ACCEPT_ENCODING, "br")]).await;
        assert_eq!(status, 200, "{path}");
        assert_eq!(header(&headers, CONTENT_ENCODING), None, "{path}");
        assert_eq!(
            header(&headers, CACHE_CONTROL),
            Some("private, no-store"),
            "{path}"
        );
        let policy = header(&headers, CONTENT_SECURITY_POLICY).expect("a policy");
        let nonce = policy
            .split_once("'nonce-")
            .and_then(|(_, rest)| rest.split_once('\''))
            .map(|(nonce, _)| nonce)
            .expect("a nonce in the policy");
        assert!(
            body.contains(&format!("<script nonce=\"{nonce}\">boot()")),
            "{path}: {body}"
        );
    }

    // A part of the file is no page either.
    let (status, _, body) = get(&base, "/index.html", &[(RANGE, "bytes=0-3")]).await;
    assert_eq!(status, 200);
    assert!(body.contains("nonce="), "{body}");
}

#[tokio::test]
async fn a_range_is_counted_in_the_file_itself() {
    let base = app().await;
    let (status, headers, body) = get(
        &base,
        CHUNK,
        &[(ACCEPT_ENCODING, "br"), (RANGE, "bytes=6-10")],
    )
    .await;
    assert_eq!((status, body.as_str()), (206, "chunk"));
    assert_eq!(header(&headers, CONTENT_ENCODING), None);
    assert_eq!(header(&headers, CONTENT_RANGE), Some("bytes 6-10/11"));

    // A part of the compressed form is not offered, so it is not advertised.
    let (_, headers, _) = get(&base, CHUNK, &[(ACCEPT_ENCODING, "br")]).await;
    assert_eq!(header(&headers, ACCEPT_RANGES), None);

    // "The rest, if it is still the same": the date does not tell one form from
    // the other, so the answer is the whole.
    let modified = header(&headers, LAST_MODIFIED).expect("a date").to_string();
    let (status, _, body) = get(
        &base,
        CHUNK,
        &[(RANGE, "bytes=6-10"), (IF_RANGE, &modified)],
    )
    .await;
    assert_eq!((status, body.as_str()), (200, "plain chunk"));
}

#[tokio::test]
async fn an_unchanged_file_is_confirmed_with_the_same_headers() {
    let base = app().await;
    let (_, headers, _) = get(&base, "/theme.js", &[]).await;
    let modified = header(&headers, LAST_MODIFIED).expect("a date").to_string();
    let (status, headers, body) = get(&base, "/theme.js", &[(IF_MODIFIED_SINCE, &modified)]).await;
    assert_eq!((status, body.as_str()), (304, ""));
    assert_eq!(
        header(&headers, CACHE_CONTROL),
        Some("public, max-age=3600")
    );
    assert_eq!(header(&headers, VARY), Some("Accept-Encoding"));
}
