//! The files of the web app, as the browser keeps them (card_788017c8dceb).
//!
//! `ServeDir` finds the file and, beside it, the `.br` and `.gz` the build has
//! left. It says nothing of how long an answer holds or that it depends on
//! `Accept-Encoding`, and it counts a range in whichever form it picked. Those
//! three are decided here.
//!
//! The page shell is no such file, though one lies beside them: see
//! [`names_the_shell`].

use axum::{
    extract::Request,
    http::{header, HeaderValue, StatusCode},
    middleware::Next,
    response::Response,
};

/// The directory SvelteKit names every file of by its content.
const IMMUTABLE: &str = "/_app/immutable/";

/// Finish the answer of `ServeDir`. The page shell passes untouched: it states
/// its own `Cache-Control`.
pub(crate) async fn static_file_headers(mut request: Request, next: Next) -> Response {
    let path = urlencoding::decode(request.uri().path())
        .map(|path| path.into_owned())
        .unwrap_or_default();
    if names_the_shell(&path) {
        // `/` has no file, so it goes to the handler that makes the page.
        *request.uri_mut() = axum::http::Uri::from_static("/");
    }
    let headers = request.headers_mut();
    // `If-Range` asks for the rest of a copy, if it is a copy of this. The date,
    // all a file has here, is no proof of that, so the whole is sent.
    if headers.remove(header::IF_RANGE).is_some() {
        headers.remove(header::RANGE);
    }
    // A range is of the file, not of a compressed form of it.
    if headers.contains_key(header::RANGE) {
        headers.remove(header::ACCEPT_ENCODING);
    }

    let mut response = next.run(request).await;
    let is_file = matches!(
        response.status(),
        StatusCode::OK | StatusCode::PARTIAL_CONTENT | StatusCode::NOT_MODIFIED
    ) && !response.headers().contains_key(header::CACHE_CONTROL);
    if is_file {
        let headers = response.headers_mut();
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(cache_control(&path)),
        );
        headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        if headers.contains_key(header::CONTENT_ENCODING) {
            headers.remove(header::ACCEPT_RANGES);
        }
    }
    response
}

/// Whether `path` is `index.html` of the build, the way `ServeDir` would find it.
///
/// The page has inline scripts, which run only with the nonce of the answer they
/// come in. In the file on disk there is none, so a browser that got it showed an
/// empty page (card_db04037cb6ab).
fn names_the_shell(path: &str) -> bool {
    use std::path::{Component, Path};

    Path::new(path.trim_start_matches('/'))
        .components()
        .filter(|component| *component != Component::CurDir)
        .eq([Component::Normal("index.html".as_ref())])
}

/// How long a browser may keep the file at `path` without asking.
fn cache_control(path: &str) -> &'static str {
    if path.starts_with(IMMUTABLE) {
        // Another content is another name.
        "public, max-age=31536000, immutable"
    } else if path.starts_with("/_app/")
        || path.ends_with(".html")
        || path.ends_with("/service-worker.js")
    {
        // What tells an open page that there is a new version.
        "no-cache"
    } else {
        // Icons, the manifest, `theme.js`: they rarely change, and an hour of
        // the old one does no harm.
        "public, max-age=3600"
    }
}
