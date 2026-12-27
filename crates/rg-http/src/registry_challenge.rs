//! What a package client is told when it has not signed in (audit findings F79
//! and F88).
//!
//! `mvn`, `dotnet` and `cargo` read a registry anonymously first and send their
//! credentials only after a `401`. A private repository answers everybody who
//! may not read it with a `404`, so they never sent any: the package was
//! published and could not be installed. On the addresses a package client
//! reads, a caller without an account is therefore asked to sign in — for a
//! private repository and for a name nobody has taken alike, so the question
//! confirms nothing. A caller *with* an account that may not read the
//! repository keeps getting the `404`.
//!
//! The decision itself is made by the extractors in `api::repo_access`, the one
//! place that knows a repository was refused rather than a package missing;
//! this module says which addresses it applies to and puts the challenge on
//! every `401` that leaves them, whichever layer produced it.

use std::sync::Arc;

use axum::extract::{OriginalUri, Request, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::Response;

use crate::AppState;

const BASIC: &str = "Basic realm=\"Plombir Git\"";

/// The authentication scheme a client of one registry understands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scheme {
    Basic,
    /// Cargo's own scheme, whose parameter is the page its user is sent to for
    /// a token.
    Cargo,
}

/// The scheme of the registry `path` belongs to; `None` when a package client
/// does not read that address.
///
/// The rest of `…/packages/…` is the JSON API behind the web interface, which
/// answers an unreadable repository like the rest of the API does. The two are
/// told apart by the shapes `routes.rs` registers;
/// `registries_ask_for_credentials_without_confirming_hidden_repositories`
/// holds this function to the whole route table.
fn scheme_of(path: &str) -> Option<Scheme> {
    let tail = path.strip_prefix("/api/v1/repos/")?;
    let segments = tail.split('/').collect::<Vec<_>>();
    let [_owner, _name, "packages", format, rest @ ..] = segments.as_slice() else {
        return None;
    };
    let is_registry = match (*format, rest) {
        ("cargo", ["index" | "api", _, ..])
        | ("npm", ["-", _, ..])
        | ("pypi", ["legacy" | "simple", ..])
        | ("maven", [_, _, .., "maven-metadata.xml"])
        | ("nuget", ["index.json" | "query" | "autocomplete" | "publish", ..])
        | ("nuget", ["registration" | "package", _, ..])
        | ("rubygems", ["" | "versions" | "names"])
        | ("rubygems", ["specs.4.8.gz" | "latest_specs.4.8.gz" | "prerelease_specs.4.8.gz"])
        | ("rubygems", ["info" | "gems" | "api", _, ..])
        | ("helm", ["index.yaml"])
        | ("composer", ["packages.json"]) => true,
        ("npm", [package]) => !matches!(*package, "list" | "publish"),
        (_, [_, _, "yank"]) => false,
        // `{package}/{version}/{file…}`: where every index above sends its
        // client for the bytes, and a Maven client for everything.
        (_, [_, _, _, ..]) => true,
        _ => false,
    };
    is_registry.then_some(match *format {
        "cargo" => Scheme::Cargo,
        _ => Scheme::Basic,
    })
}

/// Whether a package client reads this address.
pub(crate) fn is_registry_path(path: &str) -> bool {
    scheme_of(path).is_some()
}

/// Whether the npm client reads or writes at this address.
fn is_npm_registry_path(path: &str) -> bool {
    is_registry_path(path) && path.split('/').nth(7) == Some("npm")
}

/// [`is_registry_path`] from inside a handler's extractors, where the nested
/// router has already cut `/api/v1` off the request's own URI.
pub(crate) fn addresses_a_registry(parts: &Parts) -> bool {
    let uri = parts
        .extensions
        .get::<OriginalUri>()
        .map_or(&parts.uri, |original| &original.0);
    is_registry_path(uri.path())
}

/// Everything a package client needs beyond the rest of the API, in one layer
/// around the session gate and the token bridge, because a revoked session and a
/// dead token are refused there, before any handler. One layer and not three:
/// every request of the server pays for it, and few come from a package client.
///
/// The order is part of it. The key of a NuGet client is put where the gate looks
/// for a credential before the gate runs. The challenge goes on what comes back,
/// and npm's words are chosen last, for whatever is refused by then.
///
/// Neither of the last two is for a browser, which says so in `Sec-Fetch-Site`. A
/// `Basic` challenge makes it open a password window of its own over the page,
/// and the web interface reads some of these addresses with its session and takes
/// refusals apart like the rest of the API.
pub(crate) async fn serve_package_clients(
    State(state): State<Arc<AppState>>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    let Some(scheme) = scheme_of(path) else {
        return next.run(request).await;
    };
    let by_browser = request.headers().contains_key("sec-fetch-site");
    let for_npm = !by_browser && is_npm_registry_path(path);
    let challenge = (!by_browser).then(|| challenge(scheme, &state, request.headers()));
    if publishes_to_nuget(path) {
        accept_nuget_api_key(request.headers_mut());
    }

    let mut response = next.run(request).await;

    if let Some(challenge) = challenge.filter(|_| response.status() == StatusCode::UNAUTHORIZED) {
        response
            .headers_mut()
            .entry(header::WWW_AUTHENTICATE)
            .or_insert(challenge);
    }
    if for_npm {
        response = crate::npm_errors::explain_refusal_to_npm(response).await;
    }
    response
}

/// Let a NuGet client sign in with the key it was given.
///
/// `dotnet nuget push --api-key` and `dotnet nuget delete` send the key in a
/// header of their own and nothing in `Authorization`. On the publish addresses
/// it is the same access token under another name, so it goes where the rest of
/// the server looks for one, and is checked there. An `Authorization` that is
/// already present is kept: a source with a stored password needs no key, and
/// its users are told to put any word there.
fn accept_nuget_api_key(headers: &mut HeaderMap) {
    if headers.contains_key(header::AUTHORIZATION) {
        return;
    }
    let bearer = headers
        .get("x-nuget-apikey")
        .and_then(|key| key.to_str().ok())
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .and_then(|key| HeaderValue::from_str(&format!("Bearer {key}")).ok());
    if let Some(mut bearer) = bearer {
        bearer.set_sensitive(true);
        headers.insert(header::AUTHORIZATION, bearer);
    }
}

/// Every such address is one of [`is_registry_path`] too.
fn publishes_to_nuget(path: &str) -> bool {
    let Some(tail) = path.strip_prefix("/api/v1/repos/") else {
        return false;
    };
    let segments = tail.split('/').collect::<Vec<_>>();
    matches!(
        segments.as_slice(),
        [_owner, _name, "packages", "nuget", "publish", ..]
    )
}

fn challenge(scheme: Scheme, state: &AppState, headers: &HeaderMap) -> HeaderValue {
    match scheme {
        Scheme::Basic => HeaderValue::from_static(BASIC),
        // Without an address of its own to name, the server still says which
        // scheme it wants.
        Scheme::Cargo => crate::public_url::require_public_base_url(state, headers)
            .ok()
            .and_then(|base| {
                let base = base.trim_end_matches('/');
                HeaderValue::from_str(&format!("Cargo login_url=\"{base}/settings/tokens\"")).ok()
            })
            .unwrap_or_else(|| HeaderValue::from_static("Cargo")),
    }
}

#[cfg(test)]
mod tests {
    use super::{scheme_of, Scheme};

    #[test]
    fn client_protocols_are_told_from_the_json_api() {
        let of = |tail: &str| scheme_of(&format!("/api/v1/repos/alice/app/packages{tail}"));
        for tail in [
            "/cargo/index/config.json",
            "/cargo/index/se/rd/serde",
            "/cargo/api/v1/crates/new",
            "/cargo/serde/1.0.0/serde-1.0.0.crate",
        ] {
            assert_eq!(of(tail), Some(Scheme::Cargo), "{tail}");
        }
        for tail in [
            "/npm/@scope%2Fname",
            "/npm/-/package/left-pad/dist-tags",
            "/pypi/simple",
            "/pypi/simple/",
            "/pypi/legacy/",
            "/maven/com.example/lib/maven-metadata.xml",
            "/maven/com/example/lib/1.0.0/lib-1.0.0.pom",
            "/nuget/index.json",
            "/nuget/publish/",
            "/rubygems/versions",
            "/rubygems/",
            "/rubygems/quick/Marshal.4.8/rack-3.0.0.gemspec.rz",
            "/rubygems/latest_specs.4.8.gz",
            "/generic/tool/1.0.0/bin/tool",
        ] {
            assert_eq!(of(tail), Some(Scheme::Basic), "{tail}");
        }
        for tail in [
            "",
            "/npm/list",
            "/npm/publish",
            "/generic/list",
            "/cargo/serde",
            "/cargo/serde/versions",
            "/cargo/serde/1.0.0",
            "/generic/tool/1.0.0/yank",
            "/oci/images/sha256:00",
        ] {
            assert_eq!(of(tail), None, "{tail}");
        }
        for path in [
            "/alice/app/packages/npm/left-pad",
            "/api/v1/repos/alice/packages/npm/left-pad",
            "/api/v1/repos/alice/app/contents/packages/npm/x/y",
        ] {
            assert_eq!(scheme_of(path), None, "{path}");
        }
    }
}
