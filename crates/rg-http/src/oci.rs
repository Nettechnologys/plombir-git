//! OCI Distribution HTTP handlers.
//!
//! Implements OCI Distribution Spec v1.0 endpoints at `/v2/`.
//! Each handler follows the OCI error response format (RFC 7807).

use anyhow::Context as _;
use axum::{
    body::{Body, HttpBody as _},
    extract::{rejection::StringRejection, Path, Query, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Extension, Json,
};
use sea_orm::DatabaseConnection;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use rg_core::auth::issued_to::{IssuedTo, IssuingCredential};
use rg_core::auth::jwt;
use rg_core::auth::oci_token::{
    build_www_authenticate, generate_oci_token, validate_oci_token, OciTokenClaims, ParsedScope,
};
use rg_core::package_registry::oci::{
    acquire_publication_lease, error_codes, is_client_digest_fault, media_types, publish_blob,
    release_publication_lease, BlobSource, DigestMismatch, ErrorDetail, ErrorResponse,
    InvalidDigest, OciPublicationBusy, ParsedManifest, PublicationLease, Reference, ReferenceError,
    StoredManifest, TagListResponse, API_VERSION,
};

use crate::api::body_room;
use crate::api::repo_access;
use crate::error::AppError;
use crate::failure_words::{failure_in_words, refusal_in_words};
use crate::layer_room::{Meter, NoRoom};
use crate::rate_limit::PasswordBudget;
use crate::stored_file::{self, Asked, Packing, StoredFile};
use crate::AppState;

// Docker distribution custom headers
const DOCKER_CONTENT_DIGEST: HeaderName = HeaderName::from_static("docker-content-digest");
const DOCKER_UPLOAD_UUID: HeaderName = HeaderName::from_static("docker-upload-uuid");
const RANGE: HeaderName = HeaderName::from_static("range");
const DOCKER_API_VERSION: HeaderName = HeaderName::from_static("docker-distribution-api-version");

const OCI_UPLOAD_STORAGE_HINT: &str =
    "chunked OCI uploads are staged in `_oci_uploads/` under the `[server].repo_root` \
     directory; that directory must be writable by the user running plombir-git";

/// The `sub` an OCI token minted without credentials carries. An account may
/// have the same name, so it means "there is nobody behind this token" only
/// where the token does not say what it was issued for: see [`names_nobody`].
const ANONYMOUS_SUBJECT: &str = "anonymous";

/// Whether this token was issued to a caller who showed no credential.
fn names_nobody(claims: &OciTokenClaims) -> bool {
    claims.issued_to.is_none() && claims.sub == ANONYMOUS_SUBJECT
}

/// The `service` every challenge advertises and every token is minted for. It
/// is one value in three places (the version check, the refusal challenge, the
/// token's `aud`), so it is one constant.
const REGISTRY_SERVICE: &str = "plombir-git-registry";

/// How many scopes one token request may name. A client asks for the
/// repository it pushes to and for those it mounts layers from. Every scope is
/// a permission check, and the request needs no account.
const MAX_SCOPES_PER_TOKEN: usize = 64;

/// Largest manifest or image index this registry accepts, in bytes.
///
/// The distribution spec puts the ceiling at 4 MiB, and `put_manifest` buffers
/// the whole body before it parses anything — so the number has to be declared
/// rather than inherited. Without it the route silently ran on Axum's 2 MiB
/// `DefaultBodyLimit`: below what the spec allows, invisible in the route
/// table, and free to disappear the moment a layer above changed that default
/// (card_6cbde71c452d). [`crate::route_table::Wrap::body_limit`] raises the
/// extractor to this value and keeps it as the transport ceiling; a fat
/// manifest list that is legal by the spec must reach the handler.
pub(crate) const MANIFEST_MAX_BYTES: usize = 4 * 1024 * 1024;

// ── helpers ──────────────────────────────────────────────────

/// Build an OCI `{errors:[{code,message}]}` envelope.
///
/// `message` is the only diagnostic a `docker push` / `pull` ever prints. For a
/// request that failed on our side it comes from [`oci_failure`], which logs the
/// cause too: nothing else does, because this path does not go through `AppError`.
/// A `503` says when to come back.
fn oci_err(status: StatusCode, code: &str, message: &str) -> Response {
    let mut response = (status, oci_error_body(code, message)).into_response();
    if status == StatusCode::SERVICE_UNAVAILABLE {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, crate::error::TRY_AGAIN_AFTER_SECS);
    }
    response
}

/// Build an OCI-envelope refusal from a caller that lives outside `oci.rs` —
/// namely the session-standing gate ([`crate::api::auth::session_standing_middleware`]),
/// which runs *before* the router picks a route and therefore has to speak the
/// envelope of every subtree it can refuse into on its own. `docker pull` reads
/// `{errors:[{code,message}]}` and nothing else, so a text/plain refusal from
/// the gate leaves the client with no code to branch on and no message to print
/// (card_9a848c73f48d).
pub(crate) fn oci_refusal_response(status: StatusCode, code: &str, message: &str) -> Response {
    oci_err(status, code, message)
}

/// Answer a manifest body Axum refused to buffer, in the registry's envelope.
///
/// Two things can go wrong before `put_manifest` sees a `String`: the body
/// crossed [`MANIFEST_MAX_BYTES`], or it was not UTF-8. Both are the client's,
/// and both used to leave the route as bare Axum plain text — the one case
/// where an OCI endpoint answered outside the spec's error format.
fn manifest_body_rejection(rejection: &StringRejection) -> Response {
    if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
        return oci_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            error_codes::SIZE_INVALID,
            &format!("manifest exceeds the {MANIFEST_MAX_BYTES}-byte limit"),
        );
    }

    oci_err(
        StatusCode::BAD_REQUEST,
        error_codes::MANIFEST_INVALID,
        &format!("manifest body could not be read: {}", rejection.body_text()),
    )
}

/// Put the registry's envelope on a refusal no handler produced.
///
/// A body whose `Content-Length` is already past a route's declared ceiling is
/// refused by `RequestBodyLimitLayer` before any handler runs, and tower-http
/// answers it as `text/plain: length limit exceeded`. That is the one refusal
/// on `/v2` that leaves the spec's error format, and it is the one every real
/// client hits first — a manifest or blob push always declares its length. The
/// message a `docker push` prints is parsed out of the envelope, so without
/// this the operator is told nothing about which limit was crossed.
///
/// Only a `413` that is not already JSON is rewritten: every refusal
/// [`oci_err`] built keeps its own code and message.
pub(crate) async fn oci_transport_refusal_envelope(response: Response) -> Response {
    if response.status() != StatusCode::PAYLOAD_TOO_LARGE {
        return response;
    }

    let already_an_envelope = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"));
    if already_an_envelope {
        return response;
    }

    let message = match response
        .extensions()
        .get::<crate::route_table::DeclaredBodyLimit>()
    {
        Some(limit) => format!("request body exceeds this endpoint's limit of {limit}"),
        None => "request body exceeds the limit this registry endpoint declares".to_string(),
    };
    oci_err(
        StatusCode::PAYLOAD_TOO_LARGE,
        error_codes::SIZE_INVALID,
        &message,
    )
}

/// The answer to an upload there is no room for: see [`crate::layer_room`].
fn no_room_for_layer(error: &anyhow::Error) -> Option<Response> {
    let no_room = error.downcast_ref::<NoRoom>()?;
    let status = match no_room {
        NoRoom::Open(_) => StatusCode::SERVICE_UNAVAILABLE,
        NoRoom::Share(_) | NoRoom::Volume => StatusCode::TOO_MANY_REQUESTS,
    };
    let said = no_room.to_string();
    Some(oci_err(status, error_codes::TOO_MANY_REQUESTS, &said))
}

fn oci_body_error(error: anyhow::Error) -> Response {
    if let Some(refusal) = no_room_for_layer(&error) {
        refusal
    } else if crate::body_limit::is_idle_error(error.as_ref()) {
        oci_err(
            StatusCode::REQUEST_TIMEOUT,
            error_codes::BLOB_UPLOAD_INVALID,
            &format!("the upload was cut off: {error:#}"),
        )
    } else if let Some(too_large) = error.downcast_ref::<UploadSessionTooLarge>() {
        oci_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            error_codes::SIZE_INVALID,
            &too_large.to_string(),
        )
    } else if crate::body_limit::is_length_limit_error(error.as_ref()) {
        oci_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            error_codes::SIZE_INVALID,
            "OCI upload exceeds the configured request-body limit",
        )
    } else {
        oci_failure(error)
    }
}

/// One upload session reached `[limits].oci_blob_max_mb`.
///
/// Not the request-body limit: that one says this *request* was too large;
/// this says the bytes the session already accepted plus this chunk pass the
/// session's ceiling, so resuming will not help.
#[derive(Debug, thiserror::Error)]
#[error(
    "OCI blob upload session exceeds the {limit}-byte cumulative limit \
     ([limits].oci_blob_max_mb); {staged} byte(s) would be staged"
)]
struct UploadSessionTooLarge {
    limit: u64,
    staged: u64,
}

/// Answer a `{reference}` the registry will not address.
///
/// All three refusals are `400` — the request named something the registry
/// cannot serve — but they are three different codes because they are three
/// different client mistakes, and the code is the only part a tool reads
/// programmatically. `UNSUPPORTED` in particular says "this registry, not this
/// request": a `sha512` digest is a legal reference that a spec-conformant
/// registry may decline, and a mirroring client can act on that.
fn oci_reference_error(error: &ReferenceError) -> Response {
    let code = match error {
        ReferenceError::MalformedDigest { .. } => error_codes::DIGEST_INVALID,
        ReferenceError::UnsupportedAlgorithm { .. } => error_codes::UNSUPPORTED,
        ReferenceError::InvalidTag { .. } => error_codes::TAG_INVALID,
    };
    oci_err(StatusCode::BAD_REQUEST, code, &error.to_string())
}

/// Refuse a `{digest}` a blob endpoint cannot address, through the grammar the
/// manifest endpoints already answer by.
///
/// Blob addresses used to be handed to storage unchecked, and the key builder's
/// objection came back as an ordinary `anyhow::Error` — indistinguishable from
/// an unreachable blob store. `head_blob` and the `?mount=` branch called every
/// one of them `500 UNKNOWN`, including the ones whose own message read
/// `unsupported or invalid OCI digest`: the registry knew the request was at
/// fault and reported its own failure anyway. A `5xx` is the retryable class, so
/// a client re-sent a request that could never become valid while the operator
/// read the registry as refusing.
///
/// The check sits after the access gate rather than before it. Nothing here
/// depends on who is asking, but every refusal on these routes is one the gate
/// speaks first, and `Authorization as a Layer` is worth more than one saved
/// round-trip on a request that is already malformed.
///
/// An `Option` rather than the `Result<(), Response>` the access gate uses:
/// there is nothing to hand back on success, and `Some` reads as "here is the
/// refusal" at its three call sites.
fn blob_digest_refusal(digest: &str) -> Option<Response> {
    Reference::parse_blob_digest(digest)
        .err()
        .map(|error| oci_reference_error(&error))
}

/// Answer a failed blob-storage call with the side that is actually at fault.
///
/// The digest is validated up front by [`blob_digest_refusal`], so a storage
/// error reaching here should always be ours. Should always: `blob_exists` and
/// `blob_local_path` still build a key out of the namespace as well, and the
/// grammar for that one lives elsewhere. Asking the error which side it came
/// from keeps the two-sided answer even when the up-front check does not cover
/// the case — the alternative is `get_blob`'s old flat `400 DIGEST_INVALID`,
/// which told a `docker pull` its image was corrupt because the registry could
/// not build a key.
///
/// `is_client_digest_fault` is the predicate `complete_upload` classifies on, so
/// the four blob endpoints blame the same party for the same error.
fn oci_blob_storage_error(error: anyhow::Error) -> Response {
    if is_client_digest_fault(&error) {
        return oci_digest_fault(&error);
    }
    oci_failure(error)
}

/// The refusal of a digest [`is_client_digest_fault`] blames, in its own words and
/// without those of whoever handed it on.
fn oci_digest_fault(error: &anyhow::Error) -> Response {
    let mismatch = error.downcast_ref::<DigestMismatch>();
    let invalid = error.downcast_ref::<InvalidDigest>();
    let said = mismatch
        .map(ToString::to_string)
        .or_else(|| invalid.map(ToString::to_string));
    oci_err(
        StatusCode::BAD_REQUEST,
        error_codes::DIGEST_INVALID,
        said.as_deref().unwrap_or("invalid digest"),
    )
}

/// The envelope on its own, for the responses that carry a header of their own
/// alongside it (see [`oci_unauthorized`]).
fn oci_error_body(code: &str, message: &str) -> Json<ErrorResponse> {
    Json(ErrorResponse {
        errors: vec![ErrorDetail {
            code: code.to_string(),
            message: message.to_string(),
            detail: None,
        }],
    })
}

fn oci_not_found(code: &str, message: &str) -> Response {
    oci_err(StatusCode::NOT_FOUND, code, message)
}

/// The answer to a `/v2/...` path this registry mounts no route at.
///
/// It belongs here rather than in the router for the reason `oci_status_for`
/// gives: a container runtime reads `{errors:[{code,message}]}` and nothing
/// else, so a path the registry does not serve has to say so in that envelope —
/// the router's own fallback is the SPA shell, and `docker pull` handed a page
/// of HTML reports something else entirely. `UNSUPPORTED` is the spec's code
/// for an operation this registry does not implement, which is exactly what an
/// unmounted path is.
pub(crate) fn route_not_found() -> Response {
    oci_not_found(
        error_codes::UNSUPPORTED,
        "this registry has no endpoint at this path",
    )
}

/// One actionable line for a filesystem failure on a local OCI blob.
///
/// `OciStorage::blob_local_path` derives the file from the digest inside the
/// storage backend, so nothing but this names it — with a repo_root whose
/// bind-mount lost its permissions the log would hold a bare errno, and the
/// operator no file to go and look at.
fn blob_path_error(what: &str, path: &std::path::Path, error: &std::io::Error) -> anyhow::Error {
    let hint = rg_core::platform::fs::BLOB_STORAGE_HINT;
    rg_core::platform::fs::path_error(what, path, error, hint)
}

/// Classify a DB-layer error into the HTTP status for an OCI response, while
/// leaving the OCI error-envelope untouched.
///
/// The registry can't route errors through `AppError` the way the JSON API
/// does: docker/podman expect the OCI-conformant `{errors:[{code,message}]}`
/// body that `oci_err` emits, and swapping in the `AppError` JSON would break
/// the protocol. So instead of converting the error, we classify only the
/// *status*: a `sea_orm::DbErr` the caller should come back for — the database
/// was unreachable, or the transaction lost to a concurrent writer — is a
/// transient failure → 503; everything else stays 500. The predicate is shared
/// with the JSON API via `AppError::is_db_retryable`, so a database that is
/// down or contended classifies on `/v2/...` exactly as it does on the rest of
/// the API. `docker push` retries a 503 and gives up on a 500.
///
/// Implemented for both error shapes the DB sites surface: `check_access` /
/// `find_or_create_oci_repo` return `anyhow::Result` (a `DbErr` wrapped through
/// `.context()`), while `find_oci_repo` and the `rg_db::ops::oci_ops::*` helpers
/// return `Result<_, sea_orm::DbErr>` directly.
trait OciDbStatus {
    fn oci_status(&self) -> StatusCode;
}

impl OciDbStatus for sea_orm::DbErr {
    fn oci_status(&self) -> StatusCode {
        if crate::error::AppError::is_db_retryable(self) {
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}

impl OciDbStatus for anyhow::Error {
    fn oci_status(&self) -> StatusCode {
        // A concurrent push of the same digest still holds its publication
        // lease. Nothing is wrong with this request and nothing is wrong with
        // the registry — the key is simply being written by somebody else right
        // now, and the client should come back. `docker push` retries a `503`
        // and gives up on the `500` this would otherwise be.
        if let Some(busy) = self.downcast_ref::<OciPublicationBusy>() {
            tracing::warn!(
                storage_key = %busy.key,
                waited_seconds = busy.waited_seconds,
                "OCI key is being published by a concurrent push, returning 503"
            );
            return StatusCode::SERVICE_UNAVAILABLE;
        }
        // The repository is being renamed, moved, deleted or imported into, and
        // the upload could not wait for the end of it. Or the collector is deleting
        // something in it.
        if self.is::<rg_core::operation_lock::RepositoryInUse>()
            || self.is::<rg_core::error::TryAgain>()
        {
            return StatusCode::SERVICE_UNAVAILABLE;
        }
        // `docker login` arrived while every password slot was taken. Nothing
        // was checked; the client should come back, which a `503` says and
        // the `500` below would not.
        if self
            .downcast_ref::<rg_core::auth::password::PasswordWorkSaturated>()
            .is_some()
        {
            return StatusCode::SERVICE_UNAVAILABLE;
        }
        // `downcast_ref` sees through any `.context()` layers to the original
        // `DbErr`, mirroring `From<anyhow::Error> for AppError`.
        match self.downcast_ref::<sea_orm::DbErr>() {
            Some(db_err) => db_err.oci_status(),
            None => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

/// Status for a DB-touching error, preserving the OCI envelope: connection-level
/// DB outages become 503, all else 500. See [`OciDbStatus`].
fn oci_status_for<E: OciDbStatus>(e: &E) -> StatusCode {
    e.oci_status()
}

/// A `401` that says where to go next.
///
/// Every OCI `401` except the one from `GET /v2/` used to leave without a
/// `WWW-Authenticate`, which RFC 7235 requires of any `401` and which the
/// distribution spec builds its whole auth flow on. Docker survives it by
/// caching the challenge from the version-check ping and deriving the scope
/// from the operation it is attempting; a client that instead reads the
/// challenge off the request that failed — which is what the spec describes —
/// has nowhere to read it from (card_87107a1e40bd).
///
/// The scope is the one the refused operation needs, not the catalog scope the
/// version check advertises: a client takes the scope out of the challenge and
/// asks the token endpoint for exactly that, so a wrong scope here buys a token
/// that is refused again.
fn oci_unauthorized(state: &AppState, headers: &HeaderMap, scope: &str, message: &str) -> Response {
    let Some(realm) = token_realm(state, headers) else {
        return missing_host_refusal();
    };
    let challenge = www_authenticate(&realm, REGISTRY_SERVICE, scope);
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, challenge.as_str())],
        oci_error_body(error_codes::UNAUTHORIZED, message),
    )
        .into_response()
}

/// The `Authorization: Bearer` token this request carries, whichever kind.
fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

/// The Plombir Git user behind a normal user JWT in `Authorization: Bearer`.
///
/// Deliberately *not* `api::auth::extract_user_id`: that one also accepts the
/// browser session cookie, and the registry is not a browser surface. An OCI
/// scoped token yields nothing here — it names a scope, not a user, and used to
/// be reported as the sentinel user `0`, a user id that exists in no database
/// and only ever reached a permission check by accident.
fn bearer_user_id(headers: &HeaderMap, jwt_secret: &str) -> Option<i64> {
    let claims = jwt::validate_token(bearer_token(headers)?, jwt_secret)?;
    claims.sub.parse::<i64>().ok().filter(|uid| *uid > 0)
}

/// Fold the shared repository gate's verdict into the boolean this protocol
/// needs, without losing the difference the gate draws: a denial is "not
/// allowed", a check that could not *run* stays an error. Collapsing the second
/// into the first is what makes a database outage look like a credentials
/// problem — the registry then answers 401, and docker comes straight back for
/// another token instead of backing off.
fn granted(decision: Result<(), AppError>) -> Result<bool, AppError> {
    match decision {
        Ok(()) => Ok(true),
        Err(error) if repo_access::is_access_denial(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Who an OCI scoped token was minted for, as far as the *present* is
/// concerned.
///
/// The revocation middleware does not read a scoped token
/// (`api::auth::session_standing_middleware` parses `sub` as a user id, and
/// here it is a username), so whether its account and the credential it was
/// issued for still stand is this file's question.
enum TokenSubject {
    /// The token names no account at all — issued to `anonymous`, so the gate
    /// answers it as it answers a caller with no credentials.
    Anonymous,
    /// A live account the gate can be asked about.
    User(i64),
    /// The account is gone or deactivated, or the credential the token was
    /// issued for was revoked. The token keeps its signature and its scope; it
    /// no longer has anybody behind it.
    Gone,
}

/// Resolve a scoped token into the actor the repository gate takes.
///
/// A token says what it was issued for, and [`crate::issued_to`] asks whether
/// that still stands. One that does not say was issued before the server
/// recorded it: it lives on for the rest of its five minutes, and only its
/// account is asked about.
///
/// Fails closed on a denial ([`TokenSubject::Gone`]) and keeps a *failed*
/// lookup an error, so a database outage stays a 503 instead of collapsing into
/// the 401 that sends docker straight back for another token.
async fn token_subject(
    db: &sea_orm::DatabaseConnection,
    agents_enabled: bool,
    claims: &OciTokenClaims,
) -> Result<TokenSubject, AppError> {
    if names_nobody(claims) {
        return Ok(TokenSubject::Anonymous);
    }
    if let Some(issued_to) = claims.issued_to {
        return Ok(
            if crate::issued_to::still_stands(db, agents_enabled, issued_to).await? {
                TokenSubject::User(issued_to.user_id)
            } else {
                TokenSubject::Gone
            },
        );
    }
    let sub = claims.sub.as_str();
    // One fresh read of the owner is the whole finalization: the token names
    // its subject by username, so this read both resolves the account and
    // decides whether it still stands. Retirement, deletion or a rename since
    // the token was minted all leave no usable row under that name.
    // A bot's row says nothing of the person it answers to, so that one is
    // asked about as well.
    let standing = async {
        let account = rg_db::ops::user_ops::find_by_username(db, sub)
            .await?
            .filter(|user| user.is_usable());
        anyhow::Ok(match account {
            Some(user) if rg_db::ops::user_ops::bot_owner_is_usable(db, &user).await? => {
                Some(user.id)
            }
            _ => None,
        })
    };
    match standing.await {
        Ok(Some(user_id)) => Ok(TokenSubject::User(user_id)),
        Ok(None) => {
            tracing::warn!(
                subject = sub,
                "rejecting an OCI scoped token: the account behind it, or the owner of that bot, \
                 is disabled, renamed or gone"
            );
            Ok(TokenSubject::Gone)
        }
        Err(error) => {
            tracing::error!(
                subject = sub,
                error = %format!("{error:#}"),
                "could not verify the account behind an OCI scoped token"
            );
            Err(AppError::service_unavailable(
                "could not verify the account behind the OCI scoped token",
            ))
        }
    }
}

/// A repository a request was let in to.
///
/// Whatever the request does next goes by this and not by the name it came with:
/// that can be another repository's by then.
struct Admitted {
    repository: rg_db::entities::repository::Model,
    /// The owner's name as its row spells it.
    owner: String,
    /// The account it was let in as, if it named one.
    user_id: Option<i64>,
}

impl Admitted {
    /// Where the repository stored things when the request was let in.
    fn storage(&self) -> StorageNamespace {
        StorageNamespace {
            repo_id: self.repository.id,
            owner: self.owner.clone(),
            repo: self.repository.name.clone(),
        }
    }
}

/// The repository at `owner/repo`, if the request may do `required_action` there.
async fn check_access(
    state: &AppState,
    headers: &HeaderMap,
    owner: &str,
    repo: &str,
    required_action: &str,
) -> Result<Option<Admitted>, AppError> {
    let found =
        rg_core::repo::service::find_repo_and_namespace_for_registry(&state.db, owner, repo)
            .await
            .map_err(AppError::from)?;
    let Some((repository, canonical_owner)) = found else {
        return Ok(None);
    };
    let (allowed, user_id) =
        check_access_to(state, headers, &repository, owner, repo, required_action).await?;
    Ok(allowed.then_some(Admitted {
        repository,
        owner: canonical_owner,
        user_id,
    }))
}

/// Whether the request may do `required_action` in `repo_model`, and as whom.
/// `owner` and `repo` are the name it asked by: a scoped token is for a name.
///
/// The registry decides *who* is calling — a Plombir Git user JWT, an OCI scoped
/// bearer token, or nobody — and the shared repository gate in
/// `api::repo_access` decides what that caller may do. That holds for the
/// scoped token too: whether what it was issued for still stands costs a lookup
/// ([`token_subject`]), and the permission decision is still the gate's and is
/// still taken now rather than read off a capability minted up to five minutes
/// ago.
async fn check_access_to(
    state: &AppState,
    headers: &HeaderMap,
    repo_model: &rg_db::entities::repository::Model,
    owner: &str,
    repo: &str,
    required_action: &str,
) -> Result<(bool, Option<i64>), AppError> {
    // A normal Plombir Git JWT is a user, so the answer is the same one the REST
    // API would give that user for this repository.
    if let Some(uid) = bearer_user_id(headers, &state.jwt_secret) {
        let allowed = match required_action {
            "pull" => granted(repo_access::check_read_for(state, repo_model, Some(uid)).await)?,
            "push" => granted(repo_access::check_write_for(state, repo_model, Some(uid)).await)?,
            _ => false,
        };
        return Ok((allowed, allowed.then_some(uid)));
    }

    // An OCI scoped token. Its scope is a *capability*: `get_token` ran this
    // same gate to mint it, and the scope string is that answer, frozen. What
    // it does not carry is the answer's shelf life — drop the collaborator or
    // revoke the credential and the token keeps saying `pull,push` for the
    // rest of its 300 seconds, which is time enough to push a tag into a
    // private registry. So the scope only decides whether this token is *about*
    // this repository and this action; whether that is still allowed is asked
    // again, of the gate, against the account the token names.
    //
    // A token with nobody behind it any more is refused before its scope is
    // read, a public repository included: git and LFS refuse a credential that
    // ended rather than serve its holder as nobody, and so does the registry.
    if let Some(claims) =
        bearer_token(headers).and_then(|token| validate_oci_token(token, &state.jwt_secret))
    {
        let actor = match token_subject(&state.db, state.agents_enabled, &claims).await? {
            TokenSubject::Anonymous => None,
            TokenSubject::User(uid) => Some(uid),
            TokenSubject::Gone => return Ok((false, None)),
        };
        let scoped_for_this = claims
            .scope
            .iter()
            .flat_map(|s| s.split_whitespace())
            .any(|s| {
                ParsedScope::parse(s).is_some_and(|parsed| {
                    parsed.matches_repo(owner, repo) && parsed.has_action(required_action)
                })
            });

        if scoped_for_this {
            let allowed = match required_action {
                "pull" => granted(repo_access::check_read_for(state, repo_model, actor).await)?,
                "push" => granted(repo_access::check_write_for(state, repo_model, actor).await)?,
                _ => false,
            };
            if allowed {
                return Ok((true, actor));
            }
            // Denied on this token's own terms; the public-pull fallback below
            // is the only thing that can still admit it.
        }
    }

    anonymous_pull(state, repo_model, required_action).await
}

/// What this repository owes a caller with no credentials: a public repository
/// answers a pull, everything else is a denial.
async fn anonymous_pull(
    state: &AppState,
    repo_model: &rg_db::entities::repository::Model,
    required_action: &str,
) -> Result<(bool, Option<i64>), AppError> {
    if required_action == "pull" {
        let allowed = granted(repo_access::check_read_for(state, repo_model, None).await)?;
        return Ok((allowed, None));
    }

    Ok((false, None))
}

async fn require_access(
    state: &AppState,
    headers: &HeaderMap,
    owner: &str,
    repo: &str,
    required_action: &str,
) -> Result<Admitted, Response> {
    match check_access(state, headers, owner, repo, required_action).await {
        Ok(Some(admitted)) => Ok(admitted),
        Ok(None) => {
            let caller = registry_caller(state, headers, owner, repo).await;
            if let Some(moved_to) = renamed_for_reader(state, owner, repo, caller).await {
                return Err(oci_not_found(
                    error_codes::NAME_UNKNOWN,
                    &format!(
                        "repository '{owner}/{repo}' was renamed to '{moved_to}'; use \
                         '{moved_to}' instead"
                    ),
                ));
            }
            Err(oci_unauthorized(
                state,
                headers,
                &format!("repository:{owner}/{repo}:{required_action}"),
                "authentication required",
            ))
        }
        // The gate's own status (503 on a database outage, 500 otherwise)
        // inside the OCI envelope docker expects.
        Err(e) => Err(oci_refused(&e)),
    }
}

/// The account behind a registry request about `owner/repo`, when it names one:
/// a Plombir Git JWT, or an OCI scoped token minted for this very name.
async fn registry_caller(
    state: &AppState,
    headers: &HeaderMap,
    owner: &str,
    repo: &str,
) -> Option<i64> {
    if let Some(uid) = bearer_user_id(headers, &state.jwt_secret) {
        return Some(uid);
    }
    let claims =
        bearer_token(headers).and_then(|token| validate_oci_token(token, &state.jwt_secret))?;
    let about_this_name = claims
        .scope
        .iter()
        .flat_map(|scope| scope.split_whitespace())
        .any(|scope| {
            ParsedScope::parse(scope).is_some_and(|parsed| parsed.matches_repo(owner, repo))
        });
    if !about_this_name {
        return None;
    }
    match token_subject(&state.db, state.agents_enabled, &claims).await {
        Ok(TokenSubject::User(uid)) => Some(uid),
        _ => None,
    }
}

/// Where a repository a rename or a transfer moved away from `owner/repo` lives
/// now, as `new_owner/new_name` — only for a caller who may read it there
/// (card_e0351e77eabd).
///
/// The registry cannot follow the move the way the REST API and `git` do: the
/// blobs of a repository are stored under its name, and the token a client
/// pulls with is scoped to the name it asked for, so a redirect would land on a
/// path that token does not open. What the old name can do is say where the
/// repository went, in the error a client prints, instead of a bare
/// `NAME_UNKNOWN` or `unauthorized`. Someone who could not read it there learns
/// nothing here.
async fn renamed_for_reader(
    state: &AppState,
    owner: &str,
    repo: &str,
    actor: Option<i64>,
) -> Option<String> {
    let (target, new_owner) = match rg_core::repo::service::find_renamed_repo(
        &state.db, owner, repo,
    )
    .await
    {
        Ok(found) => found?,
        Err(error) => {
            tracing::warn!(owner, repo, error = %format!("{error:#}"), "renamed-repository lookup failed");
            return None;
        }
    };
    repo_access::check_read_for(state, &target, actor)
        .await
        .is_ok()
        .then(|| format!("{new_owner}/{}", target.name))
}

/// Resolve owner/repo from OCI namespace string.
/// In Plombir Git, the OCI name is always "{owner}/{repo}".
fn parse_namespace(name: &str) -> Option<(&str, &str)> {
    let parts: Vec<&str> = name.splitn(2, '/').collect();
    if parts.len() == 2 {
        Some((parts[0], parts[1]))
    } else {
        None
    }
}

/// Build the WWW-Authenticate header for Docker auth challenge.
fn www_authenticate(realm: &str, service: &str, scope: &str) -> String {
    build_www_authenticate(realm, service, scope)
}

// ── API Version Check ────────────────────────────────────────

/// `GET /v2/` — API version check, and the only place a client can find out
/// that its credentials were accepted.
///
/// This endpoint answers two different questions depending on what the request
/// carries, and it used to answer only the first. Without credentials it is
/// "where do I get a token": `401` plus the challenge naming the realm. *With*
/// credentials it is "are these good": the distribution spec makes a `200` the
/// answer, and `docker login` is defined as exactly that round trip — ping,
/// read the challenge, fetch a token, ping again, and treat a `200` as success.
///
/// Answering `401` unconditionally therefore meant `docker login` could not
/// succeed against this registry at all, which in turn meant no client could
/// hold credentials for a private repository: every push was refused and every
/// private pull was anonymous. It was never noticed because the registry's
/// tests speak the wire protocol themselves and never had a login to perform;
/// the live-client test that found it is `oci_live_client_tests`.
pub async fn api_version_check(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if authenticated_caller(&state, &headers) {
        return (StatusCode::OK, [(DOCKER_API_VERSION, API_VERSION)]).into_response();
    }

    // The realm is not decoration: a client does not guess where to get its
    // token, it reads this path out of the challenge and goes there. It has to
    // be the path `build_v2_routes` registers for `oci::get_token`.
    let Some(realm) = token_realm(&state, &headers) else {
        return missing_host_refusal();
    };

    (
        StatusCode::UNAUTHORIZED,
        [
            (DOCKER_API_VERSION, API_VERSION),
            (
                header::WWW_AUTHENTICATE,
                www_authenticate(&realm, REGISTRY_SERVICE, "registry:catalog:*").as_str(),
            ),
        ],
    )
        .into_response()
}

/// Does this request carry a credential this registry issued or accepts?
///
/// Deliberately **not** an authorization decision, and deliberately not a
/// database read. The `200` it feeds grants nothing — it says "your credentials
/// were recognised", which is the one thing `docker login` needs and the only
/// thing it can act on. Whether the account behind them may still read or write
/// a given repository is asked per request, of the repository gate, by
/// `check_access`; putting a second, weaker copy of that question here would
/// only create somewhere for the two answers to drift apart.
///
/// So a signature is enough: an OCI token was minted by `get_token` *after*
/// `authenticate_basic` accepted a password or a PAT, and it expires in five
/// minutes. A deactivated account holding an unexpired one sees its `docker
/// login` succeed and then every pull and push refused — which is the correct
/// outcome, arrived at by the check that decides something.
///
/// An anonymous scoped token does not count: `get_token` mints one for a caller
/// who presented nothing, so honouring it would report a successful login for a
/// password the registry never accepted.
fn authenticated_caller(state: &AppState, headers: &HeaderMap) -> bool {
    if bearer_user_id(headers, &state.jwt_secret).is_some() {
        return true;
    }
    bearer_token(headers)
        .and_then(|token| validate_oci_token(token, &state.jwt_secret))
        .is_some_and(|claims| !names_nobody(&claims))
}

// ── Token Endpoint ─────────────────────────────────────
//
// `GET /v2/auth/token` — OCI Distribution token endpoint.
//
// Query parameters:
//   - `service`: The service name (must match `aud` in token)
//   - `scope`: Requested scope (e.g., `repository:alice/hello:pull,push`)
//   - `offline_token`: (optional) for refreshing
//   - `client_id`: (optional) client identifier
//
// Authentication:
//   - Anonymous: returns token with limited scope (public pull)
//   - Basic Auth: validates username/password, returns full scope token
//
/// Who the registry decided is behind a `/v2/auth/token` request.
enum BasicIdentity {
    /// The request carries no usable credentials — a missing header or a
    /// malformed Basic value. This is the public-pull path.
    Anonymous,
    /// The account, and which of its credentials was shown.
    Authenticated(Box<rg_db::entities::user::Model>, IssuingCredential),
    /// The request supplied a syntactically valid credential which was not
    /// accepted. Unknown users, wrong passwords, and PATs without `repo` all
    /// land here and receive the same OCI 401 response, so this state cannot
    /// enumerate accounts while also never posing as anonymous access.
    Rejected,
    /// The password was right and the account carries a second factor. Kept
    /// apart from `Anonymous` because it is the one refusal that may be
    /// explained: reaching it takes the correct password, so the answer tells a
    /// guesser nothing, while an owner who just switched MFA on would otherwise
    /// watch `docker login` degrade into anonymous pulls with no reason given.
    SecondFactorRequired,
    /// The password was right and an administrator chose it; it opens nothing
    /// until its holder has changed it in the web login. Explained for the
    /// same reason as [`Self::SecondFactorRequired`].
    PasswordChangeRequired,
    /// The credential is to be tried as a password, and this client has tried
    /// as many as it may for now: how long until it may again. Nothing was
    /// checked.
    TooManyPasswords(std::time::Duration),
}

/// Resolve Basic-auth credentials from the request headers.
///
/// Returns the authenticated account when valid Docker-login credentials are
/// present, or [`BasicIdentity::Anonymous`] when the request carries none that
/// are usable.
///
/// Two credentials are accepted, in this order: a personal access token in
/// either Basic field, then the account's password. The token goes first
/// because it is the credential an account with MFA has left here — and because
/// running it through the password path would file a valid token as a failed
/// password, so five `docker pull`s would lock the account out of the forge.
///
/// A credential check that *failed* is `Err`, never the anonymous default: an
/// unreachable database or a stored hash the verifier cannot parse says nothing
/// about who is calling, and answering "anonymous" mints a token whose scope was
/// narrowed for a reason the client can't see. Docker then bounces off the first
/// pull with a 401 — the one answer that sends it straight back to this endpoint
/// — and loops instead of surfacing the outage.
async fn authenticate_basic(
    db: &DatabaseConnection,
    db_write: &DatabaseConnection,
    agents_enabled: bool,
    headers: &HeaderMap,
    passwords: Option<&PasswordBudget>,
) -> anyhow::Result<BasicIdentity> {
    let anonymous = || Ok(BasicIdentity::Anonymous);

    let Some(auth_header) = headers.get(header::AUTHORIZATION) else {
        return anonymous();
    };
    let Ok(auth_str) = auth_header.to_str() else {
        return anonymous();
    };
    let Some(b64) = auth_str.strip_prefix("Basic ") else {
        return anonymous();
    };
    use base64::Engine as _;
    let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(b64) else {
        return anonymous();
    };
    let Ok(creds) = std::str::from_utf8(&decoded) else {
        return anonymous();
    };
    // RFC 7617 allows no control character here, and PostgreSQL cannot compare a
    // name with a NUL in it.
    if creds.contains('\0') {
        return anonymous();
    }
    let parts: Vec<&str> = creds.splitn(2, ':').collect();
    let [user, pass] = parts[..] else {
        return anonymous();
    };

    // A personal access token may arrive in either field: `docker login -u me
    // -p <token>` puts it in the password, and some clients carry it as the
    // username. Same two candidates, same order, as git-over-HTTP. So no error
    // below repeats `user`: it ends in the log.
    for candidate in [pass, user] {
        if candidate.is_empty() {
            continue;
        }
        let Some((token, owner)) =
            crate::pat_auth::resolve_pat(db, db_write, agents_enabled, candidate)
                .await
                .context("registry basic auth: resolving a token")?
        else {
            continue;
        };
        // A token that resolves is the answer either way. Falling through to
        // the password path on a scope refusal would hash the token, fail, and
        // record the failure as a brute-force strike against its owner.
        if !rg_core::auth::pat_scope::has_scope(&token.scopes, "repo") {
            tracing::warn!(
                user_id = owner.id,
                token_id = token.id,
                "registry basic auth: token lacks the 'repo' scope"
            );
            return Ok(BasicIdentity::Rejected);
        }
        // The registry token minted from here names repositories by scope
        // string, not by the allow-list a narrowed token carries, and is not an
        // MCP tool. A token confined to either is refused the registry rather
        // than trusted with a credential wider than itself (card_60a80311d512).
        if token.repo_restricted || token.mcp_tools.is_some() {
            crate::agent_scope::record_scope_denial(
                db,
                &owner,
                token.id,
                headers,
                serde_json::json!({ "reason": "registry", "transport": "oci" }),
            )
            .await;
            return Ok(BasicIdentity::Rejected);
        }
        let shown = IssuingCredential::Token { id: token.id };
        return Ok(BasicIdentity::Authenticated(Box::new(owner), shown));
    }

    if let Some(Err(wait)) = passwords.map(PasswordBudget::spend) {
        return Ok(BasicIdentity::TooManyPasswords(wait));
    }

    // Verify unconditionally — an unknown username must cost the same Argon2
    // work as a real one, or the response time enumerates accounts. (A failed
    // *lookup* returns early without that work, which leaks nothing: the
    // database is either up for every account or down for all of them.)
    let found = rg_db::ops::user_ops::find_by_username(db, user)
        .await
        .context("registry basic auth: looking up the account")?;
    //
    // The source is the address the server resolved against its trusted
    // proxies, so one client flooding `/v2/auth/token` with wrong passwords
    // fills its own share of the password limiter, not everyone's
    // (card_a0f0cc7aed3a). A full share or a full limiter comes back as
    // `PasswordWorkSaturated` — a `503`, never a strike.
    let password_ok = rg_core::auth::password::verify_password_or_dummy(
        pass,
        found.as_ref().map(|u| u.password_hash.as_str()),
        crate::client_ip::from_headers(headers),
    )
    .await
    .with_context(|| match &found {
        Some(user) => format!(
            "registry basic auth: verifying the password of user {}",
            user.id
        ),
        None => "registry basic auth: verifying the password of an unknown user".to_string(),
    })?;

    // Settled after the hash, so neither a deactivated nor a locked account is
    // distinguishable from a wrong password by how fast the registry says no.
    // The same helper runs on the SSH password door: without it `docker login`
    // was an unmetered, unlogged place to guess passwords the web login stops
    // after five tries.
    let (ip_address, user_agent) = crate::api::audit::extract_ip_and_ua(headers);
    let attempt = rg_core::auth::lockout::settle_password_attempt(
        db,
        found.as_ref(),
        password_ok,
        rg_core::auth::lockout::AttemptOrigin {
            login: user,
            channel: "registry",
            ip_address: ip_address.as_deref(),
            user_agent: user_agent.as_deref(),
        },
    )
    .await?;

    match attempt {
        rg_core::auth::lockout::PasswordAttempt::Accepted(account) => {
            // The generation the password was checked against, read before the
            // check: one that was changed meanwhile got nothing that lasts.
            let version = found.map_or(account.session_version, |proved| proved.session_version);
            let shown = IssuingCredential::Session { version };
            Ok(BasicIdentity::Authenticated(account, shown))
        }
        rg_core::auth::lockout::PasswordAttempt::SecondFactorRequired => {
            Ok(BasicIdentity::SecondFactorRequired)
        }
        rg_core::auth::lockout::PasswordAttempt::PasswordChangeRequired => {
            Ok(BasicIdentity::PasswordChangeRequired)
        }
        rg_core::auth::lockout::PasswordAttempt::Rejected { .. } => Ok(BasicIdentity::Rejected),
    }
}

/// Resolve a single `repository:...` scope request into the granted scope
/// string, or `Ok(None)` when the repo is missing or the caller has no access.
///
/// A permission query that *failed* is reported as `Err`, not folded into
/// "no access": silently narrowing the scope hands the client a token that
/// then bounces off every pull with a 401, so docker re-runs the auth flow in a
/// loop instead of seeing the outage and backing off.
async fn grant_repository_scope(
    state: &AppState,
    parsed: &ParsedScope,
    authenticated_user_id: Option<i64>,
) -> Result<Option<String>, AppError> {
    let Some((scope_owner, scope_repo)) = parse_namespace(&parsed.name) else {
        return Ok(None);
    };
    let repo_model = match rg_core::repo::service::find_repo_and_namespace_for_registry(
        &state.db,
        scope_owner,
        scope_repo,
    )
    .await
    .map_err(AppError::from)?
    {
        Some((repo, _)) => repo,
        // A name a rename left behind: a reader of the repository it led to
        // gets a pull scope on the old name, which opens nothing there, so
        // the client comes back with it and is told where the repository
        // went (`renamed_for_reader`) instead of bouncing off `401`.
        None if parsed.has_action("pull")
            && renamed_for_reader(state, scope_owner, scope_repo, authenticated_user_id)
                .await
                .is_some() =>
        {
            return Ok(Some(format!("repository:{}:pull", parsed.name)));
        }
        None => return Ok(None),
    };

    // Minting a scope *is* an access decision — it hands out a capability the
    // pull/push handlers then trust without re-deriving it — so it is taken by
    // the same gate, against the same user, as a request on the REST API.
    let mut allowed_actions = Vec::new();
    if parsed.has_action("pull")
        && granted(repo_access::check_read_for(state, &repo_model, authenticated_user_id).await)?
    {
        allowed_actions.push("pull");
    }
    if parsed.has_action("push")
        && authenticated_user_id.is_some()
        && granted(repo_access::check_write_for(state, &repo_model, authenticated_user_id).await)?
    {
        allowed_actions.push("push");
    }

    Ok(if allowed_actions.is_empty() {
        None
    } else {
        Some(format!(
            "repository:{}:{}",
            parsed.name,
            allowed_actions.join(",")
        ))
    })
}

/// Evaluate every requested scope against the caller's permissions and return
/// the subset of scope strings that are actually granted.
async fn resolve_granted_scopes(
    state: &AppState,
    scopes: &[&str],
    authenticated_user_id: Option<i64>,
) -> Result<Vec<String>, AppError> {
    let mut granted_scopes = Vec::new();
    for &scope_part in scopes {
        let Some(parsed) = ParsedScope::parse(scope_part) else {
            continue;
        };

        if parsed.scope_type == "repository" {
            if let Some(scope) =
                grant_repository_scope(state, &parsed, authenticated_user_id).await?
            {
                granted_scopes.push(scope);
            }
        } else if parsed.scope_type == "registry"
            && parsed.name == "catalog"
            && authenticated_user_id.is_some()
        {
            granted_scopes.push(scope_part.to_string());
        }
    }
    Ok(granted_scopes)
}

/// The scopes a token request names, each once: any number of `scope`
/// parameters, each with one scope or several with spaces between them.
///
/// The token specification has a client send a parameter for every scope, and
/// a push that mounts a layer from another repository needs two. `None` when
/// there are more than [`MAX_SCOPES_PER_TOKEN`].
fn requested_scopes(params: &[(String, String)]) -> Option<Vec<&str>> {
    let mut scopes = Vec::new();
    for scope in params
        .iter()
        .filter(|(name, _)| name == "scope")
        .flat_map(|(_, value)| value.split_whitespace())
    {
        if scopes.contains(&scope) {
            continue;
        }
        if scopes.len() == MAX_SCOPES_PER_TOKEN {
            return None;
        }
        scopes.push(scope);
    }
    Some(scopes)
}

/// `GET /v2/auth/token` — issue an OCI Bearer token.
///
/// `passwords` is set by [`crate::rate_limit::registry_token_rate_limit`].
pub async fn get_token(
    State(state): State<AppState>,
    headers: HeaderMap,
    passwords: Option<Extension<PasswordBudget>>,
    Query(params): Query<Vec<(String, String)>>,
) -> Response {
    let Some(scopes) = requested_scopes(&params) else {
        return oci_err(
            StatusCode::BAD_REQUEST,
            error_codes::UNSUPPORTED,
            &format!("one token request may name at most {MAX_SCOPES_PER_TOKEN} scopes"),
        );
    };

    let (username, issued_to) = match authenticate_basic(
        &state.db,
        &state.db_write,
        state.agents_enabled,
        &headers,
        passwords.as_ref().map(|Extension(budget)| budget),
    )
    .await
    {
        Ok(BasicIdentity::Anonymous) => (ANONYMOUS_SUBJECT.to_string(), None),
        Ok(BasicIdentity::Authenticated(account, credential)) => {
            if let Err(wait) = crate::pat_auth::spend_agent_request(&state, &account) {
                let refusal = oci_err(
                    StatusCode::TOO_MANY_REQUESTS,
                    error_codes::TOO_MANY_REQUESTS,
                    crate::pat_auth::AGENT_BUDGET_SPENT,
                );
                return crate::rate_limit::blocked(refusal, wait);
            }
            let issued_to = IssuedTo {
                user_id: account.id,
                credential,
            };
            (account.username, Some(issued_to))
        }
        Ok(BasicIdentity::Rejected) => {
            return oci_err(
                StatusCode::UNAUTHORIZED,
                error_codes::UNAUTHORIZED,
                "invalid credentials",
            );
        }
        Ok(BasicIdentity::TooManyPasswords(wait)) => {
            return crate::rate_limit::too_many_requests("/v2/auth/token", wait);
        }
        Ok(BasicIdentity::SecondFactorRequired) => {
            // The one refusal the registry states out loud, and the only place
            // the owner can be told: `docker login` prints this message, and
            // without it the password that still works in the browser would
            // simply stop granting scope here with no explanation.
            return oci_err(
                StatusCode::UNAUTHORIZED,
                error_codes::UNAUTHORIZED,
                "this account requires a second factor: authenticate with a personal \
                 access token instead of your password",
            );
        }
        Ok(BasicIdentity::PasswordChangeRequired) => {
            return oci_err(
                StatusCode::UNAUTHORIZED,
                error_codes::UNAUTHORIZED,
                "this password was set by an administrator: sign in to the web interface \
                 and choose your own before using it here",
            );
        }
        Err(e) => {
            // Nothing downstream logs this — `oci_err` only writes the client's
            // envelope — and the message is deliberately generic: the caller
            // gets a status it can back off on, the operator gets the account
            // and the cause.
            tracing::error!(error = %format!("{e:#}"), "registry basic auth could not be evaluated");
            return oci_err(
                oci_status_for(&e),
                "UNKNOWN",
                "authentication is temporarily unavailable",
            );
        }
    };

    // A token minted while the permission lookups were failing would carry a
    // silently narrowed scope, and the client would spend the next pull being
    // told 401 — the one answer that makes it come straight back here. Report
    // the outage instead so docker/podman can back off and retry.
    let user_id = issued_to.map(|issued_to| issued_to.user_id);
    let granted_scope = match resolve_granted_scopes(&state, &scopes, user_id).await {
        Ok(scopes) => scopes.join(" "),
        Err(e) => return oci_refused(&e),
    };

    // Generate token (TTL: 300s for normal, 60s for anonymous)
    let ttl = if issued_to.is_none() { 60 } else { 300 };
    let token =
        match generate_oci_token(&username, issued_to, &granted_scope, &state.jwt_secret, ttl) {
            Ok(t) => t,
            Err(e) => {
                tracing::error!("Failed to generate OCI token: {}", e);
                return oci_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "UNKNOWN",
                    "token generation failed",
                );
            }
        };

    // Return token response (OCI Distribution Spec format)
    Json(serde_json::json!({
        "token": token,
        "expires_in": ttl,
        "issued_at": chrono::Utc::now().to_rfc3339(),
    }))
    .into_response()
}

// ── Tags ─────────────────────────────────────────────────────

/// `GET /v2/{owner}/{repo}/tags/list` — list tags.
pub async fn list_tags(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo)): Path<(String, String)>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let admitted = match require_access(&state, &headers, &owner, &repo, "pull").await {
        Ok(admitted) => admitted,
        Err(resp) => return resp,
    };

    let oci_repo = match find_oci_repo(&state.db, &admitted).await {
        Ok(Some(found)) => found,
        Ok(None) => return oci_not_found(error_codes::NAME_UNKNOWN, "repository not found"),
        Err(e) => return oci_failure(e),
    };

    let limit = match params.get("n") {
        Some(raw) => match raw.parse::<usize>() {
            Ok(limit) => Some(limit),
            Err(_) => {
                return oci_err(
                    StatusCode::BAD_REQUEST,
                    error_codes::PAGINATION_NUMBER_INVALID,
                    "invalid number of results requested",
                );
            }
        },
        None => None,
    };
    let last = params.get("last").map(String::as_str);

    // One row beyond the page the client asked for: that surplus row is the
    // "there is a next page" signal, and it is the only thing this request
    // needs above its own page. Without the bound the read is the whole
    // repository — `?n=1` against 5000 tags meant 5000 rows — and a full walk
    // by `Link` was that read once per page.
    let fetch_limit = limit.map(|limit| (limit as u64).saturating_add(1));

    let tags = match rg_db::ops::oci_ops::list_tags(&state.db, oci_repo.id, last, fetch_limit).await
    {
        Ok(t) => t,
        Err(e) => return oci_failure(e),
    };

    // `n=0` asks for an empty page, and the surplus row read for it is not a
    // next-page signal: the walk it would advertise has no page to serve.
    let has_next = limit.is_some_and(|limit| limit > 0 && tags.len() > limit);
    let tags: Vec<_> = match limit {
        Some(limit) => tags.into_iter().take(limit).collect(),
        None => tags,
    };
    let next_marker = has_next.then(|| tags.last().cloned()).flatten();

    let mut response = (
        StatusCode::OK,
        Json(TagListResponse {
            name: format!("{owner}/{repo}"),
            tags,
        }),
    )
        .into_response();

    if let (Some(limit), Some(last)) = (limit, next_marker.as_deref()) {
        let link = format!(
            "</v2/{}/{}/tags/list?n={limit}&last={}>; rel=\"next\"",
            urlencoding::encode(&owner),
            urlencoding::encode(&repo),
            urlencoding::encode(last),
        );
        let link = match HeaderValue::try_from(link) {
            Ok(link) => link,
            Err(error) => {
                return oci_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "UNKNOWN",
                    &format!("failed to encode OCI pagination link: {error}"),
                );
            }
        };
        response.headers_mut().insert(header::LINK, link);
    }

    response
}

// ── Manifest ─────────────────────────────────────────────────

/// `HEAD /v2/{owner}/{repo}/manifests/{reference}` — check manifest existence.
pub async fn head_manifest(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo, reference)): Path<(String, String, String)>,
) -> Response {
    get_manifest_impl(State(state), headers, Path((owner, repo, reference)), true).await
}

/// `GET /v2/{owner}/{repo}/manifests/{reference}` — pull manifest.
pub async fn get_manifest(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo, reference)): Path<(String, String, String)>,
) -> Response {
    get_manifest_impl(State(state), headers, Path((owner, repo, reference)), false).await
}

/// Remove a tag or digest-addressed manifest. A tag removal keeps the digest
/// available to another tag; a digest removal retires every tag naming it.
pub async fn delete_manifest(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo, reference)): Path<(String, String, String)>,
) -> Response {
    let admitted = match require_access(&state, &headers, &owner, &repo, "push").await {
        Ok(admitted) => admitted,
        Err(response) => return response,
    };
    let oci_repo = match find_oci_repo(&state.db, &admitted).await {
        Ok(Some(found)) => found,
        Ok(None) => return oci_not_found(error_codes::NAME_UNKNOWN, "repository not found"),
        Err(error) => return oci_failure(error),
    };
    let reference = match Reference::parse(&reference) {
        Ok(reference) => reference,
        Err(error) => return oci_reference_error(&error),
    };
    match retire_manifest(
        &state,
        oci_repo.id,
        &admitted.owner,
        &admitted.repository.name,
        &reference,
        admitted.user_id,
        &headers,
    )
    .await
    {
        Ok(rg_db::ops::oci_ops::ManifestDeleteOutcome::Deleted) => {
            StatusCode::ACCEPTED.into_response()
        }
        Ok(rg_db::ops::oci_ops::ManifestDeleteOutcome::Missing) => {
            oci_not_found(error_codes::MANIFEST_UNKNOWN, "manifest not found")
        }
        Ok(rg_db::ops::oci_ops::ManifestDeleteOutcome::ReferencedByIndex) => oci_err(
            StatusCode::CONFLICT,
            error_codes::DENIED,
            "manifest is referenced by an image index",
        ),
        Err(ManifestRetireError::Lease(error)) => oci_failure(error),
        Err(ManifestRetireError::LeaseRecovered) => oci_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "UNKNOWN",
            "OCI metadata lease was recovered; retry deletion",
        ),
        Err(ManifestRetireError::Store(error)) => oci_failure(error),
    }
}

/// Why [`retire_manifest`] did not reach a deletion outcome.
pub(crate) enum ManifestRetireError {
    /// The repository metadata lease could not be taken.
    Lease(anyhow::Error),
    /// The lease was taken over from a publisher that never released it, so
    /// this request cannot prove the metadata is quiescent.
    LeaseRecovered,
    /// The deletion itself failed.
    Store(anyhow::Error),
}

/// The one manifest retirement both doors use: the Docker `/v2` endpoint and
/// the browser's `DELETE /repos/{owner}/{name}/packages/oci/images/{digest}`.
///
/// Lease, deletion and the `oci.manifest.delete` audit row live here so the
/// two handlers differ only in their error envelopes. They used to carry their
/// own copies, and the copy behind the browser button never wrote the audit
/// row (card_e1e06a8e8dc3). The row is written with the deletion or not at all,
/// and so is the deletion (card_0bdc0ab0f757).
pub(crate) async fn retire_manifest(
    state: &AppState,
    oci_repo_id: i64,
    owner: &str,
    repo: &str,
    reference: &Reference,
    actor_id: Option<i64>,
    headers: &HeaderMap,
) -> Result<rg_db::ops::oci_ops::ManifestDeleteOutcome, ManifestRetireError> {
    let actor = match actor_id {
        Some(actor_id) => rg_core::audit::AuditActor::resolve(&state.db, actor_id)
            .await
            .map_err(ManifestRetireError::Store)?,
        None => rg_core::audit::AuditActor::none(),
    };
    let audit = rg_core::audit::AuditEvent::new(
        &actor,
        "oci.manifest.delete",
        Some("oci_manifest"),
        None,
        Some(&match reference {
            Reference::Tag(tag) => format!("{owner}/{repo}:{tag}"),
            Reference::Digest(digest) => format!("{owner}/{repo}@{digest}"),
        }),
        Some(headers),
        Some(serde_json::json!({"reference": reference.as_str()})),
    )
    .entry();
    let metadata_key = format!("oci/metadata/{oci_repo_id}");
    let lease = acquire_publication_lease(&state.db, &metadata_key)
        .await
        .map_err(ManifestRetireError::Lease)?;
    if !lease.exclusive() {
        release_publication_lease(&state.db, &lease).await;
        return Err(ManifestRetireError::LeaseRecovered);
    }
    let result = match reference {
        Reference::Tag(tag) => {
            rg_db::ops::oci_ops::delete_tag(&state.db, oci_repo_id, tag, Some(&audit))
                .await
                .map(|deleted| {
                    if deleted {
                        rg_db::ops::oci_ops::ManifestDeleteOutcome::Deleted
                    } else {
                        rg_db::ops::oci_ops::ManifestDeleteOutcome::Missing
                    }
                })
        }
        Reference::Digest(digest) => {
            rg_db::ops::oci_ops::delete_manifest_by_digest(
                &state.db,
                oci_repo_id,
                digest,
                Some(&audit),
            )
            .await
        }
    };
    release_publication_lease(&state.db, &lease).await;
    result.map_err(ManifestRetireError::Store)
}

async fn get_manifest_impl(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo, reference)): Path<(String, String, String)>,
    head_only: bool,
) -> Response {
    let admitted = match require_access(&state, &headers, &owner, &repo, "pull").await {
        Ok(admitted) => admitted,
        Err(resp) => return resp,
    };

    let oci_repo = match find_oci_repo(&state.db, &admitted).await {
        Ok(Some(found)) => found,
        Ok(None) => return oci_not_found(error_codes::NAME_UNKNOWN, "repository not found"),
        Err(e) => return oci_failure(e),
    };

    let rf = match Reference::parse(&reference) {
        Ok(rf) => rf,
        Err(error) => return oci_reference_error(&error),
    };

    // Look up manifest
    let manifest = match &rf {
        Reference::Digest(d) => {
            rg_db::ops::oci_ops::find_manifest_by_digest(&state.db, oci_repo.id, d).await
        }
        Reference::Tag(t) => {
            rg_db::ops::oci_ops::find_manifest_by_tag(&state.db, oci_repo.id, t).await
        }
    };

    let manifest = match manifest {
        Ok(Some(m)) => m,
        Ok(None) => return oci_not_found(error_codes::MANIFEST_UNKNOWN, "manifest not found"),
        Err(e) => return oci_failure(e),
    };

    // Compute digest in Docker format
    let docker_digest = format!(
        "{}:{}",
        manifest.digest.split(':').next().unwrap_or("sha256"),
        manifest
            .digest
            .split(':')
            .nth(1)
            .unwrap_or(&manifest.digest)
    );

    // The media type is one of `media_types::MANIFEST_TYPES`, checked on push;
    // a row that says otherwise is the registry's own inconsistency, and the
    // header array this replaced answered it with a `500` too.
    let Ok(media_type) = HeaderValue::from_str(&manifest.media_type) else {
        return oci_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "UNKNOWN",
            &format!(
                "stored manifest media type {:?} is not a valid header value",
                manifest.media_type
            ),
        );
    };
    let mut response = if head_only {
        (
            StatusCode::OK,
            [
                (header::CONTENT_LENGTH, manifest.size.to_string().as_str()),
                (DOCKER_CONTENT_DIGEST, docker_digest.as_str()),
            ],
            String::new(),
        )
            .into_response()
    } else {
        (
            StatusCode::OK,
            [(DOCKER_CONTENT_DIGEST, docker_digest.as_str())],
            manifest.manifest_json,
        )
            .into_response()
    };
    oci_content_headers(&mut response, media_type);
    response
}

/// The headers a pulled manifest or blob is served under.
///
/// A registry client reads `Content-Type`, `Content-Length` and
/// `Docker-Content-Digest` and ignores the rest. The rest is for a browser
/// pointed at the same URL: `/v2/` is served from the application's origin,
/// and a config blob or a manifest is JSON a user chose, so it goes out under
/// the sandbox every other download of user content carries (security audit
/// finding #8). No `Content-Disposition`: the spec does not name one and a
/// client has no use for it.
fn oci_content_headers(response: &mut Response, content_type: HeaderValue) {
    crate::content_disposition::apply_download_headers(response.headers_mut(), content_type, None);
}

/// `PUT /v2/{owner}/{repo}/manifests/{reference}` — push manifest.
pub async fn put_manifest(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo, reference)): Path<(String, String, String)>,
    request: axum::extract::Request,
) -> Response {
    let admitted = match require_access(&state, &headers, &owner, &repo, "push").await {
        Ok(admitted) => admitted,
        Err(resp) => return resp,
    };
    let user_id = admitted.user_id;

    // Read only now that the caller may push, and within what such bodies may take
    // together. A refusal leaves the registry's own envelope on the wire: Axum
    // answers its own rejection with plain text, and a `docker push` prints that as
    // an unknown error.
    let (body, _room) =
        match body_room::read_as::<String>(request, user_id, MANIFEST_MAX_BYTES).await {
            Ok(read) => read,
            Err(not_read) => {
                return match not_read.told("large manifests") {
                    Ok(error) => oci_refused(&error),
                    Err(rejection) => manifest_body_rejection(&rejection),
                }
            }
        };

    // Of the repository the request was let in to: while the body was arriving the
    // name can have gone to another one.
    let oci_repo = match find_oci_repo(&state.db, &admitted).await {
        Ok(Some(found)) => found,
        Ok(None) => return oci_not_found(error_codes::NAME_UNKNOWN, "repository not found"),
        Err(e) => return oci_failure(e),
    };

    // The address the push is claiming, decided before anything is stored: a
    // reference that is neither a servable tag nor a verifiable digest has no
    // publication that could be correct.
    let rf = match Reference::parse(&reference) {
        Ok(rf) => rf,
        Err(error) => return oci_reference_error(&error),
    };

    // Validate media type
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    if !media_types::MANIFEST_TYPES.contains(&content_type) {
        // Try OCI types too
        if content_type != media_types::OCI_MANIFEST_V1
            && content_type != media_types::OCI_INDEX_V1
            && content_type != media_types::MANIFEST_V2
            && content_type != media_types::MANIFEST_LIST_V2
        {
            return oci_err(
                StatusCode::BAD_REQUEST,
                error_codes::MANIFEST_INVALID,
                "unsupported manifest media type",
            );
        }
    }

    // Parse manifest
    let parsed = match ParsedManifest::parse(body.as_bytes()) {
        Ok(p) => p,
        Err(e) => {
            return oci_err(
                StatusCode::BAD_REQUEST,
                error_codes::MANIFEST_INVALID,
                &format!("invalid manifest: {e}"),
            );
        }
    };

    // A push addressed by digest is a claim about the bytes, and the bytes
    // answer it themselves.
    //
    // The reference used to be dropped on this path: the manifest was stored
    // under the digest computed from the body, the request's digest was never
    // compared to it, and the 201 named an address that did not exist. A push
    // of a valid manifest to `sha256:0000…0000` answered `201 Created` with
    // `Docker-Content-Digest: sha256:39adf831…`, and the `GET` a client makes
    // next answered `404` (card_11ea5daf5c07).
    //
    // Push-by-digest is not an exotic path. `crane copy`, `oras cp` and any
    // mirroring tool address every manifest that way, and it is how the child
    // manifests of a multi-arch index are published *before* the index names
    // them — so an index assembled from these 201s would reference digests the
    // registry does not hold. The spec is explicit for the same reason: a
    // registry MUST verify a manifest pushed by digest and answer
    // `MANIFEST_INVALID` otherwise.
    if let Reference::Digest(claimed) = &rf {
        if claimed != &parsed.digest {
            return oci_err(
                StatusCode::BAD_REQUEST,
                error_codes::MANIFEST_INVALID,
                &format!(
                    "manifest pushed to {claimed} but its content digest is {} — the request and \
                     the body name different manifests",
                    parsed.digest
                ),
            );
        }
    }

    if let Some(refusal) = manifest_media_type_refusal(content_type, &parsed) {
        return refusal;
    }

    // Everything below goes by the name the repository has, which stays its name
    // until the manifest and its row are written.
    let (lock, storage_namespace) = match keep_for_upload(&state, admitted.repository.id).await {
        Ok(kept) => kept,
        Err(error) => return oci_not_kept(error),
    };
    let stored = async {
        let referenced_blobs = parsed.referenced_blobs();

        // Verify all referenced blobs exist
        for blob_digest in &referenced_blobs {
            let exists = match state
                .oci_storage
                .blob_exists(
                    &storage_namespace.owner,
                    &storage_namespace.repo,
                    blob_digest,
                )
                .await
            {
                Ok(exists) => exists,
                Err(error) => {
                    return oci_blob_storage_error(error);
                }
            };
            if !exists {
                return manifest_blob_unknown(blob_digest);
            }
        }

        // The repository's budget, before the manifest is stored. The same digest
        // pushed again (a re-tag) stores nothing new and is not charged.
        if state.storage_limits.repo_quota_bytes.is_some() {
            let refusal = match rg_db::ops::oci_ops::find_manifest_by_digest(
                &state.db,
                oci_repo.id,
                &parsed.digest,
            )
            .await
            {
                Ok(Some(_)) => None,
                Ok(None) => budget_refusal(&state, oci_repo.repo_id, body.len() as i64).await,
                Err(error) => Some(oci_failure(
                    anyhow::Error::new(error)
                        .context("failed to look the manifest up before the storage budget check"),
                )),
            };
            if let Some(refusal) = refusal {
                return refusal;
            }
        }

        // Store manifest on disk, under a lease on the key it is stored at.
        //
        // `store_manifest` deduplicates the same way `finalize_upload` does, and
        // `published` is decided the same non-atomic way — so two concurrent first
        // pushes of one manifest digest can hand the loser's rollback a key the
        // winner's row already points at. The lease is what makes `published` mean
        // what the rollback below reads it as.
        let manifest_key = match state.oci_storage.manifest_storage_key(
            &storage_namespace.owner,
            &storage_namespace.repo,
            &parsed.digest,
        ) {
            Ok(key) => key,
            Err(e) => {
                return oci_failure(e);
            }
        };
        // Serialize metadata publication with DELETE and the repository collector.
        // The earlier storage probe is advisory; claim_referenced_blobs checks the
        // rows again while this lease is held.
        let metadata_key = format!("oci/metadata/{}", oci_repo.id);
        let metadata_lease = match acquire_publication_lease(&state.db, &metadata_key).await {
            Ok(lease) => lease,
            Err(e) => return oci_failure(e),
        };
        if !metadata_lease.exclusive() {
            release_publication_lease(&state.db, &metadata_lease).await;
            return oci_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "UNKNOWN",
                "OCI metadata lease was recovered; retry publication",
            );
        }
        // Under the metadata lease, because DELETE and the collector retire
        // manifests under the same one: a child checked before it could be gone by
        // the time the index naming it is published.
        let checked =
            check_manifest_descriptors(&state, oci_repo.id, &storage_namespace, &parsed).await;
        if let Err(refusal) = checked {
            release_publication_lease(&state.db, &metadata_lease).await;
            return refusal;
        }
        let kept = async {
            // Last, so that a collection that stands still over one object does not
            // hold off the push that takes its lease over.
            let (objects, _) = keep_for_publication(&state, storage_namespace.repo_id).await?;
            let lease = acquire_publication_lease(&state.db, &manifest_key).await?;
            anyhow::Ok((objects, lease))
        };
        let (objects, lease) = match kept.await {
            Ok(kept) => kept,
            Err(e) => {
                release_publication_lease(&state.db, &metadata_lease).await;
                return oci_failure(e);
            }
        };
        let work = lease.scope(put_manifest_under_lease(
            &state,
            &headers,
            &owner,
            &repo,
            &storage_namespace,
            &rf,
            &parsed,
            content_type,
            &body,
            oci_repo.id,
            user_id,
            &referenced_blobs,
            &lease,
        ));
        let response = objects.scope(work).await;
        release_publication_lease(&state.db, &lease).await;
        release_publication_lease(&state.db, &metadata_lease).await;
        response
    };
    lock.scope(stored).await
}

/// The manifest names a layer the repository does not have.
fn manifest_blob_unknown(digest: &str) -> Response {
    oci_err(
        StatusCode::BAD_REQUEST,
        error_codes::MANIFEST_BLOB_UNKNOWN,
        &format!("blob {digest} not found"),
    )
}

/// The `Content-Type` a manifest is pushed under has to be the type its body
/// is.
///
/// The header is what gets stored and what every later pull is served, and a
/// puller dispatches its parser on it. Nothing compared it to the body, so a
/// document declaring `mediaType: …oci.image.manifest…` could be published as a
/// Docker manifest, or an image index as an image. When the body names its
/// type, the two must be equal; a body without `mediaType` (older clients omit
/// it) still has to have the shape of the type the header names.
///
/// An `Option` for the reason [`blob_digest_refusal`] gives.
fn manifest_media_type_refusal(content_type: &str, parsed: &ParsedManifest) -> Option<Response> {
    if let Some(body_type) = parsed.manifest.media_type.as_deref() {
        if body_type != content_type {
            return Some(oci_err(
                StatusCode::BAD_REQUEST,
                error_codes::MANIFEST_INVALID,
                &format!(
                    "manifest Content-Type {content_type} does not match the mediaType \
                     {body_type} in its body"
                ),
            ));
        }
    }
    let header_is_index = matches!(
        content_type,
        media_types::OCI_INDEX_V1 | media_types::MANIFEST_LIST_V2
    );
    let body_is_index = parsed.manifest.config.is_none() && parsed.manifest.layers.is_empty();
    let body_has_children = !parsed.manifest.manifests.is_empty();
    (header_is_index && !body_is_index || !header_is_index && body_has_children).then(|| {
        oci_err(
            StatusCode::BAD_REQUEST,
            error_codes::MANIFEST_INVALID,
            &format!("manifest body does not have the shape of its Content-Type {content_type}"),
        )
    })
}

/// What a manifest says about the objects it names has to be what the
/// repository holds.
///
/// * A config or layer descriptor's `size` is what a pre-allocating puller
///   reserves and what a mirror measures progress against. Only the digest was
///   checked, so a 2 KiB layer could be published as 2 GiB. The `oci_blob` row
///   was written from the bytes at upload time; a blob with bytes and no row is
///   refused later, by the reference claim in the manifest write. One without
///   either was cleaned up since it was looked for, and is to be sent again.
/// * An image index names child manifests, and a pull follows each one. A
///   child the repository does not hold published cleanly and surfaced as a
///   `404` halfway through someone's pull — after the push, the only place the
///   mistake could still be retried.
async fn check_manifest_descriptors(
    state: &AppState,
    oci_repo_id: i64,
    at: &StorageNamespace,
    parsed: &ParsedManifest,
) -> Result<(), Response> {
    let lookup_failed = |error: sea_orm::DbErr| oci_failure(error);
    let blob_descriptors = parsed.manifest.config.iter().chain(&parsed.manifest.layers);
    for descriptor in blob_descriptors {
        let stored = rg_db::ops::oci_ops::find_blob(&state.db, oci_repo_id, &descriptor.digest)
            .await
            .map_err(lookup_failed)?;
        if let Some(stored) = stored {
            if u64::try_from(stored.size).ok() != Some(descriptor.size) {
                return Err(oci_err(
                    StatusCode::BAD_REQUEST,
                    error_codes::MANIFEST_INVALID,
                    &format!(
                        "descriptor for blob {} declares {} byte(s), but the stored blob is {} \
                         byte(s)",
                        descriptor.digest, descriptor.size, stored.size
                    ),
                ));
            }
        } else if !state
            .oci_storage
            .blob_exists(&at.owner, &at.repo, &descriptor.digest)
            .await
            .map_err(oci_blob_storage_error)?
        {
            return Err(manifest_blob_unknown(&descriptor.digest));
        }
    }
    for child in &parsed.manifest.manifests {
        let stored =
            rg_db::ops::oci_ops::find_manifest_by_digest(&state.db, oci_repo_id, &child.digest)
                .await
                .map_err(lookup_failed)?;
        let Some(stored) = stored else {
            return Err(oci_err(
                StatusCode::BAD_REQUEST,
                error_codes::MANIFEST_BLOB_UNKNOWN,
                &format!(
                    "image index names child manifest {} which this repository does not hold",
                    child.digest
                ),
            ));
        };
        if u64::try_from(stored.size).ok() != Some(child.size) {
            return Err(oci_err(
                StatusCode::BAD_REQUEST,
                error_codes::MANIFEST_INVALID,
                &format!(
                    "descriptor for child manifest {} declares {} byte(s), but the stored \
                     manifest is {} byte(s)",
                    child.digest, child.size, stored.size
                ),
            ));
        }
    }
    Ok(())
}

/// Store the manifest object and record the row that publishes it, with this
/// request holding the lease on the manifest's content-addressed key.
#[allow(clippy::too_many_arguments)]
async fn put_manifest_under_lease(
    state: &AppState,
    headers: &HeaderMap,
    owner: &str,
    repo: &str,
    storage_namespace: &StorageNamespace,
    reference: &Reference,
    parsed: &ParsedManifest,
    content_type: &str,
    body: &str,
    oci_repo_id: i64,
    user_id: Option<i64>,
    referenced_blobs: &[String],
    lease: &PublicationLease,
) -> Response {
    let stored_manifest = match state
        .oci_storage
        .store_manifest(
            &storage_namespace.owner,
            &storage_namespace.repo,
            &parsed.digest,
            body.as_bytes(),
        )
        .await
    {
        Ok(stored) => stored,
        Err(e) => {
            return oci_failure(e);
        }
    };

    let tag = match reference {
        Reference::Tag(tag) => Some(tag.as_str()),
        Reference::Digest(_) => None,
    };

    // Insert or update manifest in DB. Digest references are content-addressed;
    // tag writes keep lookup, replacement and blob-reference claims in the same
    // transaction, so no database failure can turn into an INSERT or leave a
    // tag deleted after a failed move.
    let manifest_write = if let Some(tag) = tag {
        rg_db::ops::oci_ops::upsert_tag_manifest(
            &state.db,
            oci_repo_id,
            tag,
            &parsed.digest,
            content_type,
            parsed.size as i64,
            body,
            parsed.manifest.schema_version as i32,
            referenced_blobs,
        )
        .await
        .map(|_| ())
    } else {
        rg_db::ops::oci_ops::insert_digest_manifest(
            &state.db,
            oci_repo_id,
            &parsed.digest,
            content_type,
            parsed.size as i64,
            body,
            parsed.manifest.schema_version as i32,
            referenced_blobs,
        )
        .await
        .map(|_| ())
    };

    match manifest_write {
        Ok(_) => {}
        Err(e) => {
            tracing::error!(
                owner,
                repo,
                reference = reference.as_str(),
                digest = %parsed.digest,
                error = %format!("{e:#}"),
                "failed to record OCI manifest"
            );
            // After a COMMIT nobody confirmed the row may be there and name the
            // object. If it is not, the collector of unused objects finds it.
            if !e.is::<rg_db::CommitOutcomeUnknown>() {
                rollback_unrecorded_manifest(
                    state,
                    owner,
                    repo,
                    oci_repo_id,
                    &parsed.digest,
                    &stored_manifest,
                    lease,
                )
                .await;
            }
            return oci_err(oci_status_for(&e), "UNKNOWN", "failed to record manifest");
        }
    }

    record_manifest_push(
        state,
        headers,
        &storage_namespace.owner,
        &storage_namespace.repo,
        reference,
        parsed,
        content_type,
        oci_repo_id,
        user_id,
    )
    .await;

    let docker_digest = format!(
        "{}:{}",
        parsed.digest.split(':').next().unwrap_or("sha256"),
        parsed.digest.split(':').nth(1).unwrap_or(&parsed.digest),
    );

    (
        StatusCode::CREATED,
        [
            (DOCKER_CONTENT_DIGEST, docker_digest.as_str()),
            (
                header::LOCATION,
                format!(
                    "/v2/{owner}/{repo}/manifests/{digest}",
                    digest = parsed.digest
                )
                .as_str(),
            ),
        ],
        String::new(),
    )
        .into_response()
}

/// Record who published a manifest, in the journal an operator actually reads.
///
/// The registry used to answer "who pushed this image?" with
/// `oci_manifest.push_by` — a column written on every publication and read by
/// nothing, not by an endpoint, not by the admin audit view, not by a CLI
/// command (card_b70de2169bd6). Worse, it could only ever answer for the *first*
/// publication of a set of bytes: a manifest is content-addressed, so
/// re-tagging an existing image keeps the original row and the original pusher,
/// and the person who actually ran `docker push` the second time left no trace
/// at all.
///
/// `audit_log` is where the rest of Plombir Git records mutations, it holds the
/// address of the repository that has the image, and every publication gets its own row —
/// including the ones the column could not represent. Fire-and-forget, like
/// every other audit write: the image is already stored and the client is owed
/// its `201`.
#[allow(clippy::too_many_arguments)]
async fn record_manifest_push(
    state: &AppState,
    headers: &HeaderMap,
    owner: &str,
    repo: &str,
    reference: &Reference,
    parsed: &ParsedManifest,
    content_type: &str,
    oci_repo_id: i64,
    user_id: Option<i64>,
) {
    let actor = match user_id {
        Some(user_id) => {
            rg_core::audit::AuditActor::resolve_after_the_fact(&state.db, user_id).await
        }
        None => rg_core::audit::AuditActor::none(),
    };

    // The row is looked up rather than threaded out of the write above, because
    // the two write paths report different things and a re-tag reports no row at
    // all. A failed lookup costs the event its `resource_id`, never the event.
    let manifest_id = match rg_db::ops::oci_ops::find_manifest_by_digest(
        &state.db,
        oci_repo_id,
        &parsed.digest,
    )
    .await
    {
        Ok(found) => found.map(|manifest| manifest.id),
        Err(error) => {
            tracing::warn!(
                owner,
                repo,
                digest = %parsed.digest,
                error = %format!("{error:#}"),
                "the manifest row could not be read back for the audit event; the publication is \
                 recorded without its row id"
            );
            None
        }
    };

    rg_core::audit::record(
        &state.db,
        &actor,
        "oci.manifest.push",
        Some("oci_manifest"),
        manifest_id,
        Some(&match reference {
            // The address of the image, spelled the way a client would put it
            // back: `owner/repo:tag` or `owner/repo@sha256:…`.
            Reference::Tag(tag) => format!("{owner}/{repo}:{tag}"),
            Reference::Digest(digest) => format!("{owner}/{repo}@{digest}"),
        }),
        Some(headers),
        Some(serde_json::json!({
            "digest": parsed.digest,
            "media_type": content_type,
            "size": parsed.size,
            "reference": reference.as_str(),
        })),
    )
    .await;
}

/// Remove a manifest object published by a request whose database transaction failed.
///
/// Three things have to hold before the delete is safe, and each is a way this
/// could destroy a live manifest:
///
/// * the object was published by *this* request — a content-addressed retry may
///   find bytes from an earlier successful push, and those are never ours;
/// * the lease on the key was granted, not taken over from a holder that may
///   still be running;
/// * no manifest row currently claims the digest, which covers the request that
///   committed the same digest while this one was failing.
///
/// Anything short of all three keeps the object. An orphan costs disk; deleting
/// a manifest a live row points at makes an image unpullable with its metadata
/// intact.
async fn rollback_unrecorded_manifest(
    state: &AppState,
    owner: &str,
    repo: &str,
    oci_repo_id: i64,
    digest: &str,
    stored: &StoredManifest,
    lease: &PublicationLease,
) {
    if !stored.published {
        return;
    }
    if !lease.exclusive() {
        tracing::warn!(
            %owner,
            %repo,
            %digest,
            storage_path = %stored.storage_path,
            "orphaned OCI manifest: this request published under a taken-over lease and cannot prove the stored object is its own — it stays in storage rather than risk deleting a live manifest"
        );
        return;
    }

    match rg_db::ops::oci_ops::find_manifest_by_digest(&state.db, oci_repo_id, digest).await {
        Ok(Some(_)) => return,
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(
                %owner,
                %repo,
                %digest,
                storage_path = %stored.storage_path,
                error = %error,
                "possibly orphaned OCI manifest: the database recheck failed, so rollback kept the object"
            );
            return;
        }
    }

    let cleanup = state
        .oci_storage
        .discard_published_object(&stored.storage_path)
        .await
        .err()
        .map(|error| format!("{error:#}"));
    if let Some(reason) = cleanup {
        tracing::warn!(
            %owner,
            %repo,
            %digest,
            storage_path = %stored.storage_path,
            error = %reason,
            "orphaned OCI manifest: the oci_manifests row was not created and the rollback delete failed too"
        );
    }
}

// ── Blob ─────────────────────────────────────────────────────

/// `HEAD /v2/{owner}/{repo}/blobs/{digest}` — check blob existence.
pub async fn head_blob(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo, digest)): Path<(String, String, String)>,
) -> Response {
    let admitted = match require_access(&state, &headers, &owner, &repo, "pull").await {
        Ok(admitted) => admitted,
        Err(resp) => return resp,
    };
    if let Some(resp) = blob_digest_refusal(&digest) {
        return resp;
    }

    // The row first: it is the source of truth for the size, and it records
    // the key the bytes were written under — which, for a blob pushed under
    // another spelling of this namespace, is not the one the row's spelling
    // builds (card_7e82c1b1f642).
    let storage_namespace = admitted.storage();
    let blob = match recorded_blob(&state, &admitted, &digest).await {
        Ok(blob) => blob,
        Err(resp) => return resp,
    };
    let exists = match state
        .oci_storage
        .blob_exists_or_recorded(
            &storage_namespace.owner,
            &storage_namespace.repo,
            &digest,
            Some(blob.storage_path.as_str()),
        )
        .await
    {
        Ok(exists) => exists,
        Err(error) => return oci_blob_storage_error(error),
    };
    if !exists {
        return oci_not_found(error_codes::BLOB_UNKNOWN, "blob not found");
    }
    match keep_for_a_push(&state, &headers, &admitted, &owner, &repo, &blob).await {
        Ok(true) => {}
        Ok(false) => return oci_not_found(error_codes::BLOB_UNKNOWN, "blob not found"),
        Err(error) => return oci_failure(error),
    }
    let size_hdr = blob.size.to_string();
    let mut response = (
        StatusCode::OK,
        [
            (header::CONTENT_LENGTH, size_hdr.as_str()),
            (DOCKER_CONTENT_DIGEST, digest.as_str()),
        ],
        String::new(),
    )
        .into_response();
    if let Some(digest) = digest_hex(&digest) {
        stored_file::describe(response.headers_mut(), &digest);
    }
    response
}

/// How old a layer may be for a push to rely on it without a word: half of what the
/// collector of unused layers gives it.
const LAYER_IS_FRESH_FOR: chrono::Duration = chrono::Duration::hours(12);

/// A client that pushes an image asks first which layers are there, and does not
/// send those. No image may use them yet, so they are to stay until its manifest
/// comes: `blob` is made as new as if it had been sent.
///
/// Only for who may push. A reader's question writes nothing. `false` when the
/// layer has been collected meanwhile, and is to be sent after all.
async fn keep_for_a_push(
    state: &AppState,
    headers: &HeaderMap,
    admitted: &Admitted,
    owner: &str,
    repo: &str,
    blob: &rg_db::entities::oci_blob::Model,
) -> anyhow::Result<bool> {
    if blob.created_at > chrono::Utc::now() - LAYER_IS_FRESH_FOR {
        return Ok(true);
    }
    match check_access_to(state, headers, &admitted.repository, owner, repo, "push").await {
        Ok((true, _)) => Ok(rg_db::ops::oci_ops::renew_blob(&state.db, blob.id).await?),
        Ok((false, _)) => Ok(true),
        Err(error) => {
            tracing::warn!(
                blob_id = blob.id,
                status = %error.status(),
                "a layer was not kept for longer: it cannot be told whether the request may push"
            );
            Ok(true)
        }
    }
}

/// `GET /v2/{owner}/{repo}/blobs/{digest}` — pull blob (download layer).
/// Streams the blob file directly — never loads the entire blob into memory —
/// and checks it against its digest on the way. A part of it can be asked for;
/// see [`crate::stored_file`].
pub async fn get_blob(
    State(state): State<AppState>,
    headers: HeaderMap,
    asked: Asked,
    Path((owner, repo, digest)): Path<(String, String, String)>,
) -> Response {
    let admitted = match require_access(&state, &headers, &owner, &repo, "pull").await {
        Ok(admitted) => admitted,
        Err(resp) => return resp,
    };
    if let Some(resp) = blob_digest_refusal(&digest) {
        return resp;
    }

    // Same resolution as `head_blob`: the row's spelling, then the key the
    // blob's row recorded.
    let storage_namespace = admitted.storage();
    let recorded = match recorded_blob(&state, &admitted, &digest).await {
        Ok(blob) => blob.storage_path,
        Err(resp) => return resp,
    };
    let (storage_owner, storage_repo) = (&storage_namespace.owner, &storage_namespace.repo);
    match state.oci_storage.blob_local_path_or_recorded(
        storage_owner,
        storage_repo,
        &digest,
        Some(recorded.as_str()),
    ) {
        Ok(Some(path)) => {
            let file = StoredFile {
                path: path.clone(),
                sha256: digest_hex(&digest),
                packing: Packing::None,
                what: format!("OCI blob {digest}"),
            };
            let sent = state
                .checked_files
                .send(file, &asked, state.http_idle_timeout_secs)
                .await;
            match sent {
                Ok(response) => blob_download(response, &digest),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    oci_not_found(error_codes::BLOB_UNKNOWN, "blob not found")
                }
                Err(error) => oci_failure(blob_path_error("OCI blob", &path, &error)),
            }
        }
        Ok(None) => match state
            .oci_storage
            .read_blob_or_recorded(
                storage_owner,
                storage_repo,
                &digest,
                Some(recorded.as_str()),
            )
            .await
        {
            Ok(data) => {
                // Remote (non-local) OCI storage returns the whole blob as a
                // `Vec`; the local-path branch above already streams from disk.
                let sent = stored_file::send_bytes(
                    data,
                    digest_hex(&digest).as_deref(),
                    &format!("OCI blob {digest}"),
                    &asked,
                    state.http_idle_timeout_secs,
                );
                match sent {
                    Ok(response) => blob_download(response, &digest),
                    Err(error) => oci_failure(error),
                }
            }
            // Only a blob the registry genuinely does not have is BLOB_UNKNOWN.
            // Discarding the error made a blob store that is present but
            // unreachable indistinguishable from a missing layer, and `docker
            // pull` reports that as a broken image — sending the operator to
            // inspect the manifest while the storage is what is down.
            Err(error) if error.downcast_ref::<rg_core::error::NotFound>().is_some() => {
                oci_not_found(error_codes::BLOB_UNKNOWN, "blob not found")
            }
            Err(error) => oci_failure(error),
        },
        Err(error) => oci_blob_storage_error(error),
    }
}

/// The digest of a blob as the hash alone. The registry stores blobs under
/// `sha256` and no other algorithm.
fn digest_hex(digest: &str) -> Option<String> {
    digest.strip_prefix("sha256:").map(str::to_owned)
}

/// Finish the answer with what every blob carries.
fn blob_download(mut response: Response, digest: &str) -> Response {
    if let Ok(digest) = HeaderValue::from_str(digest) {
        response.headers_mut().insert(DOCKER_CONTENT_DIGEST, digest);
    }
    oci_content_headers(
        &mut response,
        HeaderValue::from_static("application/octet-stream"),
    );
    response
}

// ── Upload ───────────────────────────────────────────────────

/// `POST /v2/{owner}/{repo}/blobs/uploads/` — start a blob upload session.
///
/// With `mount` and `from` the blob is taken over from another repository, and
/// where that cannot be done the session is what the client gets instead: the
/// distribution spec has it upload the layer then (card_e5ccf9ab3c21).
pub async fn start_upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo)): Path<(String, String)>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let mount = params.get("mount").zip(params.get("from"));
    let admitted = require_access(&state, &headers, &owner, &repo, "push").await;
    let admitted = match admitted {
        Ok(admitted) => admitted,
        Err(refusal) => {
            // The source has no challenge of its own, so a client without a token
            // hears of both here. A name goes into the header only as one.
            let source = mount.map(|(_, from)| from).filter(|from| {
                from.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))
            });
            return match source {
                Some(from) if refusal.status() == StatusCode::UNAUTHORIZED => oci_unauthorized(
                    &state,
                    &headers,
                    &format!("repository:{owner}/{repo}:push repository:{from}:pull"),
                    "authentication required",
                ),
                _ => refusal,
            };
        }
    };

    if let Some((digest, from)) = mount {
        if let Some(answer) =
            handle_mount(&state, &headers, &admitted, &owner, &repo, digest, from).await
        {
            return answer;
        }
    }

    let account = admitted.user_id;
    let started = async {
        if let Some(account) = account {
            state.layer_room.tidy(&state, account).await?;
        }
        let (lock, namespace) = keep_for_upload(&state, admitted.repository.id).await?;
        let started = async {
            let oci_repo = find_or_create_oci_repo(&state.db, &admitted).await?;
            let (uuid, upload_path) = state
                .oci_storage
                .create_upload(&namespace.owner, &namespace.repo)
                .await?;
            // Record upload in DB
            let (db, image) = (&state.db, oci_repo.id);
            rg_db::ops::oci_ops::create_upload(db, image, account, &uuid, &upload_path).await?;
            anyhow::Ok(uuid)
        };
        let started = state.layer_room.begin(&state, account, started);
        lock.scope(started).await
    };
    match started.await {
        Ok(uuid) => {
            let location = format!("/v2/{owner}/{repo}/blobs/uploads/{uuid}");
            (
                StatusCode::ACCEPTED,
                [
                    (header::LOCATION, location.as_str()),
                    (RANGE, "0-0"),
                    (DOCKER_UPLOAD_UUID, uuid.as_str()),
                ],
                String::new(),
            )
                .into_response()
        }
        Err(error) => no_room_for_layer(&error).unwrap_or_else(|| oci_not_kept(error)),
    }
}

/// Mount a blob of another repository in `destination`, which the request calls
/// `owner/repo`. `None` when there is none to mount for
/// this caller: the source does not have it, is not there, or is closed to
/// them, and which of these it is stays unsaid. A request that makes no sense
/// and a failure to find out are answered here.
async fn handle_mount(
    state: &AppState,
    headers: &HeaderMap,
    destination: &Admitted,
    owner: &str,
    repo: &str,
    mount_digest: &str,
    from: &str,
) -> Option<Response> {
    let (from_owner, from_repo) = match parse_namespace(from) {
        Some(p) => p,
        None => {
            return Some(oci_err(
                StatusCode::BAD_REQUEST,
                error_codes::NAME_INVALID,
                "invalid mount source",
            ));
        }
    };
    if let Some(resp) = blob_digest_refusal(mount_digest) {
        return Some(resp);
    }

    let source = match check_access(state, headers, from_owner, from_repo, "pull").await {
        Ok(Some(source)) => source,
        Ok(None) => return None,
        Err(e) => return Some(oci_refused(&e)),
    };

    // Check source blob exists. A backend that cannot answer is not the same as
    // an answer of "no": `unwrap_or(false)` turned an unreachable blob store
    // into a missing layer, and the client would upload one the registry cannot
    // store. `head_blob` and `put_manifest` already keep the two apart.
    // The source's own spelling; a source repository without an OCI row is
    // still probed, so an unreachable store is not mistaken for a missing blob.
    let source_blob = match find_blob_of(&state.db, &source, mount_digest).await {
        Ok(blob) => blob,
        Err(error) => return Some(oci_failure(error)),
    };
    let source_namespace = source.storage();
    match state
        .oci_storage
        .blob_exists_or_recorded(
            &source_namespace.owner,
            &source_namespace.repo,
            mount_digest,
            source_blob.as_ref().map(|blob| blob.storage_path.as_str()),
        )
        .await
    {
        Ok(true) => {}
        Ok(false) => return None,
        Err(error) => return Some(oci_blob_storage_error(error)),
    }
    // Its own row says that the blob is the source's. Bytes without one are served
    // to nobody, and those under the source's name can be of who has it now.
    let source_blob = source_blob?;

    // A mount is a write to the destination like an upload is: the blob gets
    // a row of its own there, and on a backend without links its own bytes.
    if let Some(refusal) = mount_budget_refusal(state, destination, &source_blob).await {
        return Some(refusal);
    }

    // Copy blob file via hardlink (or fallback to streaming copy) — avoids
    // memory copy. Same publication protocol as a finalized upload: a mount
    // publishes into the destination repository's content-addressed key, so a
    // concurrent push of that digest is racing for the same bytes.
    let mounted = async {
        let (lock, namespace) = keep_for_publication(state, destination.repository.id).await?;
        let mounted = async {
            let (lock, place) = match keep_for_upload(state, source.repository.id).await {
                Ok(kept) => kept,
                Err(error) if is_gone(&error) => return Ok(None),
                Err(error) => return Err(error),
            };
            // Read again: a rename that came first has changed the key in the row.
            let Some(blob) = find_blob_of(&state.db, &source, mount_digest).await? else {
                return Ok(None);
            };
            // The row that owns the mounted blob must exist before bytes are copied.
            // Otherwise a repository-row failure leaves an object behind that no OCI
            // read or reclamation path can discover.
            let oci_repo = find_or_create_oci_repo(&state.db, destination).await?;
            let from = BlobSource::Mount {
                from_owner: &place.owner,
                from_repo: &place.repo,
                recorded: &blob.storage_path,
            };
            let mounted = publish_blob(
                &state.db,
                &state.oci_storage,
                oci_repo.id,
                &namespace.owner,
                &namespace.repo,
                mount_digest,
                from,
            );
            lock.scope(mounted).await.map(Some)
        };
        lock.scope(mounted).await
    };
    Some(match mounted.await {
        // The source was deleted since it was looked at.
        Ok(None) => return None,
        Ok(Some(blob)) => {
            let digest = blob.digest;
            let location = format!("/v2/{owner}/{repo}/blobs/{digest}");
            (
                StatusCode::CREATED,
                [
                    (header::LOCATION, location.as_str()),
                    (DOCKER_CONTENT_DIGEST, digest.as_str()),
                ],
                String::new(),
            )
                .into_response()
        }
        // A copy that could not run and a row that could not be written are
        // both the registry's fault, but a database outage and a key another
        // push is still holding are retryable and a flat `500` says they are
        // not — ask the error which.
        Err(error) => oci_not_kept(error),
    })
}

/// Why the repository `destination` has no room for `source`, the blob a mount
/// would give it. A digest it stores already adds nothing.
async fn mount_budget_refusal(
    state: &AppState,
    destination: &Admitted,
    source: &rg_db::entities::oci_blob::Model,
) -> Option<Response> {
    state.storage_limits.repo_quota_bytes?;
    match find_blob_of(&state.db, destination, &source.digest).await {
        Ok(Some(_)) => None,
        Ok(None) => budget_refusal(state, destination.repository.id, source.size).await,
        Err(error) => Some(oci_failure(
            anyhow::Error::new(error)
                .context("failed to look the mounted blob up in its destination"),
        )),
    }
}

/// Fetch an upload session and re-anchor it to the repository the caller was
/// authorized for.
///
/// `{uuid}` is an instance-wide key: `oci_upload` rows are found by it alone,
/// while `require_access` only ever proves something about the repository that
/// `{owner}/{repo}` in the path led to. Resolving the session without tying the two together let a
/// caller with `push` on *any* repository name somebody else's active session
/// and drive the writes that follow — the progress row and, on finalize, the
/// row's deletion. The bytes never crossed over (the staging path is built from
/// `{owner}/{repo}`), so what leaked was not content but control: the victim's
/// client was handed a `Range` for a session it no longer owned.
///
/// A session in another repository answers exactly like one that never existed
/// — `404 BLOB_UPLOAD_UNKNOWN` — because the alternative confirms the uuid to
/// whoever guessed it, and OCI clients already know that code.
///
/// It is a named helper rather than an inline comparison because
/// `global_id_anchor_guard` can read a call and cannot read an `if`.
async fn upload_in_repo(
    state: &AppState,
    admitted: &Admitted,
    uuid: &str,
) -> Result<(rg_db::entities::oci_upload::Model, StorageNamespace), Response> {
    let unknown = || oci_not_found(error_codes::BLOB_UPLOAD_UNKNOWN, "upload session not found");

    // No `oci_repository` row means no session can belong here — including the
    // case where the repository itself is gone. `find_oci_repo` never creates.
    let oci_repo = match find_oci_repo(&state.db, admitted).await {
        Ok(Some(found)) => found,
        Ok(None) => return Err(unknown()),
        Err(e) => return Err(oci_failure(e)),
    };

    match rg_db::ops::oci_ops::find_upload(&state.db, uuid).await {
        Ok(Some(upload))
            if upload.oci_repository_id == oci_repo.id
                && upload.expires_at > chrono::Utc::now() =>
        {
            Ok((upload, admitted.storage()))
        }
        Ok(_) => Err(unknown()),
        Err(e) => Err(oci_failure(e)),
    }
}

/// `upload` read again, once its staging file is this request's: the request that
/// had the file before may have acknowledged more, or ended the session.
///
/// Not looked up by the name in the request. Who may push was decided for the
/// repository of the session, which can have been renamed meanwhile.
async fn upload_as_it_is_now(
    state: &AppState,
    upload: &rg_db::entities::oci_upload::Model,
) -> Result<rg_db::entities::oci_upload::Model, Response> {
    match rg_db::ops::oci_ops::find_upload(&state.db, &upload.uuid).await {
        Ok(Some(now))
            if now.oci_repository_id == upload.oci_repository_id
                && now.expires_at > chrono::Utc::now() =>
        {
            Ok(now)
        }
        Ok(_) => Err(oci_not_found(
            error_codes::BLOB_UPLOAD_UNKNOWN,
            "upload session not found",
        )),
        Err(error) => Err(oci_failure(error)),
    }
}

/// `GET /v2/{owner}/{repo}/blobs/uploads/{uuid}` — report resumable-upload state.
///
/// Distribution clients use this endpoint after a `416` to recover the
/// registry's acknowledged offset. The row is re-read under the same staging
/// lock as `PATCH`, so a status response cannot observe an append before its
/// progress write or a progress write after a concurrent session removal.
pub async fn get_upload_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo, uuid)): Path<(String, String, String)>,
) -> Response {
    let admitted = match require_access(&state, &headers, &owner, &repo, "push").await {
        Ok(admitted) => admitted,
        Err(resp) => return resp,
    };

    // Refuse an unknown, expired or differently-anchored session before
    // deriving and opening a path from the caller-supplied uuid.
    let (upload, storage_namespace) = match upload_in_repo(&state, &admitted, &uuid).await {
        Ok(found) => found,
        Err(resp) => return resp,
    };

    let staging = match lock_staging(&state, &storage_namespace, &uuid).await {
        Ok(staging) => staging,
        Err(error) => return staging_not_had(&state, &upload, error).await,
    };
    let upload = match upload_as_it_is_now(&state, &upload).await {
        Ok(upload) => upload,
        Err(resp) => return resp,
    };
    let staged_size = match staged_upload_size(&staging).await {
        Ok(size) => size,
        Err(error) => {
            return oci_failure(error);
        }
    };
    if staged_size != upload.bytes_uploaded {
        return staging_out_of_step(&staging.path, upload.bytes_uploaded, staged_size);
    }

    upload_progress_response(
        StatusCode::NO_CONTENT,
        &owner,
        &repo,
        &uuid,
        upload.bytes_uploaded,
    )
}

/// `PATCH /v2/{owner}/{repo}/blobs/uploads/{uuid}` — chunked upload.
/// Streams the request body directly to the upload file—never buffers
/// the entire chunk in memory.
pub async fn chunk_upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo, uuid)): Path<(String, String, String)>,
    body: Body,
) -> Response {
    let admitted = match require_access(&state, &headers, &owner, &repo, "push").await {
        Ok(admitted) => admitted,
        Err(resp) => return resp,
    };

    // Verify the upload session exists *in the gated repository*.
    let (upload, storage_namespace) = match upload_in_repo(&state, &admitted, &uuid).await {
        Ok(found) => found,
        Err(resp) => return resp,
    };

    let staging = match lock_staging(&state, &storage_namespace, &uuid).await {
        Ok(staging) => staging,
        Err(error) => return staging_not_had(&state, &upload, error).await,
    };
    let body = crate::upload_room::paced(body, state.http_idle_timeout_secs);
    // A retry may have waited behind the request whose response it lost. The
    // model fetched before the lock is then stale, so refresh the acknowledged
    // offset while the staging file is exclusively ours.
    let upload = match upload_as_it_is_now(&state, &upload).await {
        Ok(upload) => upload,
        Err(resp) => return resp,
    };
    let requested_range = match parse_upload_content_range(&headers) {
        Ok(range) => range,
        Err(message) => {
            return oci_err(
                StatusCode::BAD_REQUEST,
                error_codes::BLOB_UPLOAD_INVALID,
                message,
            );
        }
    };

    if let Some(range) = requested_range {
        if content_length(&headers) != Some(range.len()) {
            return oci_err(
                StatusCode::BAD_REQUEST,
                error_codes::SIZE_INVALID,
                "Content-Length must match the inclusive Content-Range",
            );
        }
    }

    // The row is the acknowledged offset; the file is what finalization will
    // hash. Refuse to resume from either one when they disagree. Otherwise a
    // request that is correct for the row can silently append to bytes the row
    // never acknowledged, recreating the very doubled staging file this range
    // check is meant to prevent.
    let staged_size = match staged_upload_size(&staging).await {
        Ok(size) => size,
        Err(error) => {
            return oci_failure(error);
        }
    };
    let recorded_size = upload.bytes_uploaded;
    if staged_size != recorded_size {
        return staging_out_of_step(&staging.path, recorded_size, staged_size);
    }

    match requested_range {
        // A range wholly inside acknowledged bytes is a retry. Compare the
        // body to those bytes rather than trusting coordinates alone: a
        // different payload under an old range is out of order, not an
        // idempotent request.
        Some(range) if range.end < recorded_size => {
            return match body_matches_staged_range(body, &staging, range).await {
                Ok(true) => upload_progress_response(
                    StatusCode::ACCEPTED,
                    &owner,
                    &repo,
                    &uuid,
                    recorded_size,
                ),
                Ok(false) => upload_progress_response(
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    &owner,
                    &repo,
                    &uuid,
                    recorded_size,
                ),
                Err(error) => oci_body_error(error),
            };
        }
        // New bytes must start at the first byte the session has not accepted.
        // This catches both a gap and a partial overlap before the body can
        // touch staging.
        Some(range) if range.start != recorded_size => {
            return upload_progress_response(
                StatusCode::RANGE_NOT_SATISFIABLE,
                &owner,
                &repo,
                &uuid,
                recorded_size,
            );
        }
        // Legacy streaming PATCHes omit Content-Range. Keep the one-shot form
        // real clients use, but only for an empty upload: without coordinates
        // a later request cannot distinguish a new chunk from a retry.
        None if recorded_size != 0 => {
            return upload_progress_response(
                StatusCode::RANGE_NOT_SATISFIABLE,
                &owner,
                &repo,
                &uuid,
                recorded_size,
            );
        }
        Some(_) | None => {}
    }

    // The request is the next chunk. Stream only after every offset check, so
    // a refusal cannot change the staging file.
    let mut meter = Meter::new(&state, upload.account_id, body.size_hint().exact());
    let limit = state.storage_limits.oci_blob_max_bytes;
    match stream_body_to_file(body, &staging, limit, Some(&mut meter)).await {
        Ok(staged) => {
            let total_size = staged.total;
            // Every refusal from here on is answered after the append, so each
            // one cuts staging back to the offset the row acknowledges first.
            // Left longer than the row says, the file fails the next PATCH's
            // accountability check with a 500 and the session is wedged for
            // good — which is what an uncut append used to do.
            if let Some(range) = requested_range {
                if staged.written != range.len() || total_size != range.end + 1 {
                    let refusal = oci_err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "UNKNOWN",
                        &format!(
                            "the accepted OCI chunk did not land at its declared range: \
                             Content-Range {}-{}, appended {} byte(s), staging now holds \
                             {total_size} byte(s)",
                            range.start, range.end, staged.written
                        ),
                    );
                    return refuse_after_append(&staging, recorded_size, refusal).await;
                }
            }

            // Until the row knows of what was added, a request that is given up takes it
            // back.
            let mut appending = match staging.file() {
                Ok(file) => Appending {
                    file: Some(file),
                    original_len: u64::try_from(recorded_size).unwrap_or(0),
                },
                Err(error) => {
                    return refuse_after_append(&staging, recorded_size, oci_failure(error)).await
                }
            };
            // The repository's shared budget, once the session's total is
            // known. Every answer but "fits" cuts staging back to the offset
            // the row acknowledges: a file holding more than the row records
            // fails the next request's accountability check and the digest at
            // finalize, which would read as the client's corruption.
            if let Some(refusal) =
                session_budget_refusal(&state, upload.oci_repository_id, total_size - recorded_size)
                    .await
            {
                let refusal = refuse_after_append(&staging, recorded_size, refusal).await;
                appending.file = None;
                return refusal;
            }
            appending.file = None;

            // The `Range` below tells the client where to resume from. Reporting
            // it while the session row still holds the old offset hands the
            // client a position the server does not agree with, so a failed
            // progress write has to fail the chunk rather than be swallowed.
            match rg_db::ops::oci_ops::update_upload_progress(
                &state.db,
                upload.oci_repository_id,
                &uuid,
                total_size,
            )
            .await
            {
                Ok(0) => {
                    // The row was there a moment ago and matched this
                    // repository, so nothing was written because the session
                    // has since gone (expiry sweep, a concurrent finalize).
                    // Reporting a `Range` off a row that no longer exists is
                    // the same lie as reporting one off a stale row.
                    return oci_not_found(
                        error_codes::BLOB_UPLOAD_UNKNOWN,
                        "upload session not found",
                    );
                }
                Ok(_) => {}
                Err(e) => {
                    let refusal = oci_failure(
                        anyhow::Error::from(e)
                            .context(format!("record the progress of upload session {uuid}")),
                    );
                    return refuse_after_append(&staging, recorded_size, refusal).await;
                }
            }

            upload_progress_response(StatusCode::ACCEPTED, &owner, &repo, &uuid, total_size)
        }
        Err(error) => oci_body_error(error),
    }
}

#[derive(Clone, Copy)]
struct UploadContentRange {
    start: i64,
    end: i64,
}

impl UploadContentRange {
    fn len(self) -> i64 {
        self.end - self.start + 1
    }
}

/// OCI chunk ranges are inclusive and deliberately do not carry HTTP's
/// `bytes ` prefix: the wire grammar is exactly `<decimal>-<decimal>`.
fn parse_upload_content_range(
    headers: &HeaderMap,
) -> Result<Option<UploadContentRange>, &'static str> {
    let Some(value) = headers.get(header::CONTENT_RANGE) else {
        return Ok(None);
    };
    let value = value
        .to_str()
        .map_err(|_| "Content-Range must contain ASCII decimal offsets")?;
    let Some((start, end)) = value.split_once('-') else {
        return Err("Content-Range must have the form <start>-<end>");
    };
    if start.is_empty()
        || end.is_empty()
        || !start.bytes().all(|byte| byte.is_ascii_digit())
        || !end.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err("Content-Range must have the form <start>-<end>");
    }
    let start = start
        .parse::<i64>()
        .map_err(|_| "Content-Range start is too large")?;
    let end = end
        .parse::<i64>()
        .map_err(|_| "Content-Range end is too large")?;
    if end < start {
        return Err("Content-Range end must not precede its start");
    }
    end.checked_sub(start)
        .and_then(|width| width.checked_add(1))
        .ok_or("Content-Range is too large")?;
    Ok(Some(UploadContentRange { start, end }))
}

fn content_length(headers: &HeaderMap) -> Option<i64> {
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<i64>().ok())
}

fn upload_progress_response(
    status: StatusCode,
    owner: &str,
    repo: &str,
    uuid: &str,
    total_size: i64,
) -> Response {
    let range_end = total_size.saturating_sub(1).max(0);
    let location = format!("/v2/{owner}/{repo}/blobs/uploads/{uuid}");
    (
        status,
        [
            (header::LOCATION, location.as_str()),
            (RANGE, format!("0-{range_end}").as_str()),
            (DOCKER_UPLOAD_UUID, uuid),
        ],
        String::new(),
    )
        .into_response()
}

fn upload_file_error(file_path: &std::path::Path, error: &std::io::Error) -> anyhow::Error {
    rg_core::platform::fs::path_error("OCI upload file", file_path, error, OCI_UPLOAD_STORAGE_HINT)
}

/// Cross-task/process exclusion for one live staging file.
///
/// The range check, append and progress update are one protocol operation. If
/// two handlers check the same old offset before either writes, append mode
/// faithfully serializes their individual `write_all` calls but still stores
/// both bodies. An advisory lock on the data file makes the second handler
/// refresh the session only after the first has acknowledged its bytes.
///
/// A rename of the repository moves the file and leaves this open, so it goes on
/// being the session's when `path`, which is for messages, no longer is.
struct UploadFileLock {
    file: std::fs::File,
    path: std::path::PathBuf,
}

/// The staging file of session `uuid`, for this request alone. `namespace` is where
/// the request found its repository. If the file is not there, the repository may
/// have been renamed since, and the file with it.
async fn lock_staging(
    state: &AppState,
    namespace: &StorageNamespace,
    uuid: &str,
) -> anyhow::Result<UploadFileLock> {
    let file_in = |at: &StorageNamespace| state.oci_storage.upload_file(&at.owner, &at.repo, uuid);
    let path = file_in(namespace);
    match open_staging(&path).await {
        Ok(file) => return UploadFileLock::of(file, path).await,
        Err(error) if is_missing(&error) => {}
        Err(error) => return Err(error),
    }
    // Also if that is the same place: it can have been renamed back.
    let (kept, now) = keep_for_upload(state, namespace.repo_id).await?;
    let path = file_in(&now);
    let file = open_staging(&path).await?;
    drop(kept);
    UploadFileLock::of(file, path).await
}

/// The answer to a request that did not get the staging file of `upload`.
///
/// Whoever finishes a session takes the file first and ends the session a moment
/// later. A request that comes in between is told that there is no such session,
/// once there is none; a file that is missing from one that goes on is a failure
/// of ours.
async fn staging_not_had(
    state: &AppState,
    upload: &rg_db::entities::oci_upload::Model,
    error: anyhow::Error,
) -> Response {
    let missing = is_missing(&error);
    let began = std::time::Instant::now();
    while missing && began.elapsed() < SESSION_ENDS_WITHIN {
        if let Err(ended) = upload_as_it_is_now(state, upload).await {
            return ended;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    oci_not_kept(error.context(format!(
        "upload session recorded {} byte(s), but its staging file could not be locked",
        upload.bytes_uploaded
    )))
}

/// How long after its staging file was taken a session is waited for to end.
const SESSION_ENDS_WITHIN: std::time::Duration = std::time::Duration::from_secs(2);

async fn open_staging(path: &std::path::Path) -> anyhow::Result<std::fs::File> {
    let file = tokio::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .await
        .map_err(|error| upload_file_error(path, &error))?;
    Ok(file.into_std().await)
}

fn is_missing(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<rg_core::platform::fs::PathError>()
        .is_some_and(|error| error.kind == std::io::ErrorKind::NotFound)
}

impl UploadFileLock {
    /// Wait for the requests that have `file` already.
    async fn of(file: std::fs::File, path: std::path::PathBuf) -> anyhow::Result<Self> {
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { file, path }),
                Err(std::fs::TryLockError::WouldBlock) => {
                    // An async wait keeps a slow first upload from occupying a
                    // Tokio blocking-pool thread per retry.
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                Err(std::fs::TryLockError::Error(error)) => {
                    return Err(anyhow::Error::new(error).context(format!(
                        "failed to lock OCI upload file {} for an upload operation",
                        path.display()
                    )));
                }
            }
        }
    }

    /// The file to work on. Never opened by its path again: that can be gone, or
    /// the file of another repository.
    fn file(&self) -> anyhow::Result<tokio::fs::File> {
        let file = self.file.try_clone();
        Ok(tokio::fs::File::from_std(
            file.map_err(|error| self.error(&error))?,
        ))
    }

    fn error(&self, error: &std::io::Error) -> anyhow::Error {
        upload_file_error(&self.path, error)
    }
}

/// The answer to a request whose staging file is not what its session recorded.
fn staging_out_of_step(path: &std::path::Path, recorded: i64, staged: i64) -> Response {
    tracing::error!(
        path = %path.display(),
        recorded,
        staged,
        "an OCI staging file does not match its upload session"
    );
    oci_err(
        StatusCode::INTERNAL_SERVER_ERROR,
        "UNKNOWN",
        &format!(
            "the staged upload does not match this session: it recorded {recorded} byte(s), but \
             {staged} byte(s) are staged"
        ),
    )
}

async fn staged_upload_size(staging: &UploadFileLock) -> anyhow::Result<i64> {
    let metadata = staging.file()?.metadata().await;
    Ok(metadata.map_err(|error| staging.error(&error))?.len() as i64)
}

/// Compare a retried request with an already-staged inclusive range without
/// buffering the chunk. A byte-identical retry is safe to acknowledge; a
/// different or differently-sized body is an out-of-order request.
async fn body_matches_staged_range(
    body: Body,
    staging: &UploadFileLock,
    range: UploadContentRange,
) -> anyhow::Result<bool> {
    let mut file = staging.file()?;
    file.seek(std::io::SeekFrom::Start(range.start as u64))
        .await
        .map_err(|error| staging.error(&error))?;

    use futures::StreamExt;
    let mut stream = body.into_data_stream();
    let mut remaining = range.len();
    while let Some(chunk) = stream.next().await {
        let data = chunk
            .map_err(anyhow::Error::new)
            .context("body stream error")?;
        if data.len() as i64 > remaining {
            return Ok(false);
        }
        let mut staged = vec![0_u8; data.len()];
        file.read_exact(&mut staged)
            .await
            .map_err(|error| staging.error(&error))?;
        if staged.as_slice() != data.as_ref() {
            return Ok(false);
        }
        remaining -= data.len() as i64;
    }
    Ok(remaining == 0)
}

/// Consume an unpositioned final body without letting it touch staging.
///
/// Empty PUT is the normal finalize-after-PATCH shape. If HTTP framing does not
/// provide `Content-Length: 0`, inspect the stream itself so an HTTP/2 client is
/// still accepted while a body whose offset cannot be proven is rejected.
async fn upload_body_is_empty(body: Body) -> anyhow::Result<bool> {
    use futures::StreamExt;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let data = chunk
            .map_err(anyhow::Error::new)
            .context("body stream error")?;
        if !data.is_empty() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `PUT /v2/{owner}/{repo}/blobs/uploads/{uuid}?digest=sha256:...` — finalize upload.
/// If the body contains data (single-chunk upload), streams it to the upload file first.
pub async fn complete_upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo, uuid)): Path<(String, String, String)>,
    Query(params): Query<std::collections::HashMap<String, String>>,
    body: Body,
) -> Response {
    let admitted = match require_access(&state, &headers, &owner, &repo, "push").await {
        Ok(admitted) => admitted,
        Err(resp) => return resp,
    };
    let expected_digest = match params.get("digest") {
        Some(d) => d.clone(),
        None => {
            return oci_err(
                StatusCode::BAD_REQUEST,
                error_codes::DIGEST_INVALID,
                "digest parameter required",
            );
        }
    };

    // The session this finalizes must belong to the gated repository. The
    // staging file below is keyed by `{owner}/{repo}` and so was never anybody
    // else's, but the row is not: finalizing ends by deleting the session, and
    // keyed on the uuid alone that delete landed on whichever repository held
    // it — a stranger's `docker push` cancelled from outside.
    let (upload, storage_namespace) = match upload_in_repo(&state, &admitted, &uuid).await {
        Ok(found) => found,
        Err(resp) => return resp,
    };

    let staging = match lock_staging(&state, &storage_namespace, &uuid).await {
        Ok(staging) => staging,
        Err(error) => {
            return staging_not_had(&state, &upload, error).await;
        }
    };
    let body = crate::upload_room::paced(body, state.http_idle_timeout_secs);
    // A PATCH may have completed while this PUT waited for the staging file.
    // Refresh the row under the same lock before using its acknowledged offset.
    let upload = match upload_as_it_is_now(&state, &upload).await {
        Ok(upload) => upload,
        Err(resp) => return resp,
    };
    let requested_range = match parse_upload_content_range(&headers) {
        Ok(range) => range,
        Err(message) => {
            return oci_err(
                StatusCode::BAD_REQUEST,
                error_codes::BLOB_UPLOAD_INVALID,
                message,
            );
        }
    };
    if let Some(range) = requested_range {
        if content_length(&headers) != Some(range.len()) {
            return oci_err(
                StatusCode::BAD_REQUEST,
                error_codes::SIZE_INVALID,
                "Content-Length must match the inclusive Content-Range",
            );
        }
    }

    // The row is the acknowledged offset; the file is what finalization hashes.
    // Check both before the final body can touch staging, while PATCH and PUT are
    // serialized by the same lock.
    let recorded = upload.bytes_uploaded;
    let staged_size = match staged_upload_size(&staging).await {
        Ok(size) => size,
        Err(error) => {
            return oci_failure(error);
        }
    };
    if staged_size != recorded {
        return staging_out_of_step(&staging.path, recorded, staged_size);
    }

    let mut meter = Meter::new(&state, upload.account_id, body.size_hint().exact());
    let limit = state.storage_limits.oci_blob_max_bytes;
    let staged = match requested_range {
        // A final PUT may repeat bytes that PATCH already acknowledged. Only a
        // byte-identical replay is safe; finalize those bytes without appending
        // a second copy.
        Some(range) if range.end < recorded => {
            match body_matches_staged_range(body, &staging, range).await {
                Ok(true) => StagedWrite {
                    written: 0,
                    total: staged_size,
                },
                Ok(false) => {
                    return upload_progress_response(
                        StatusCode::RANGE_NOT_SATISFIABLE,
                        &owner,
                        &repo,
                        &uuid,
                        recorded,
                    );
                }
                Err(error) => return oci_body_error(error),
            }
        }
        // A gap or a partial overlap is out of order. Refuse it before reading
        // the body into the staging file and report the offset the client can
        // resume from.
        Some(range) if range.start != recorded => {
            return upload_progress_response(
                StatusCode::RANGE_NOT_SATISFIABLE,
                &owner,
                &repo,
                &uuid,
                recorded,
            );
        }
        // The normal PATCH -> empty PUT flow carries no final chunk. When the
        // framing does not declare an empty body, consume it without writing so
        // an unpositioned final chunk cannot silently append after acknowledged
        // bytes. A monolithic PUT remains unambiguous at offset zero below.
        None if recorded != 0 => {
            let is_empty = match content_length(&headers) {
                Some(0) => true,
                Some(_) => false,
                None => match upload_body_is_empty(body).await {
                    Ok(is_empty) => is_empty,
                    Err(error) => return oci_body_error(error),
                },
            };
            if !is_empty {
                return upload_progress_response(
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    &owner,
                    &repo,
                    &uuid,
                    recorded,
                );
            }
            StagedWrite {
                written: 0,
                total: staged_size,
            }
        }
        Some(range) => match stream_body_to_file(body, &staging, limit, Some(&mut meter)).await {
            Ok(staged) if staged.written == range.len() && staged.total == range.end + 1 => staged,
            Ok(staged) => {
                let refusal = oci_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "UNKNOWN",
                    &format!(
                        "the accepted OCI final chunk did not land at its declared range: \
                         Content-Range {}-{}, appended {} byte(s), staging now holds {} byte(s)",
                        range.start, range.end, staged.written, staged.total
                    ),
                );
                return refuse_after_append(&staging, recorded, refusal).await;
            }
            Err(error) => return oci_body_error(error),
        },
        None => match stream_body_to_file(body, &staging, limit, Some(&mut meter)).await {
            Ok(staged) => staged,
            Err(error) => return oci_body_error(error),
        },
    };

    // The repository can have another name since the body began to arrive. The
    // staging went along, and the blob is stored where both are now.
    let (lock, storage_namespace) =
        match keep_for_publication(&state, storage_namespace.repo_id).await {
            Ok(kept) => kept,
            Err(error) => {
                return refuse_after_append(&staging, recorded, oci_not_kept(error)).await;
            }
        };
    let file_path =
        state
            .oci_storage
            .upload_file(&storage_namespace.owner, &storage_namespace.repo, &uuid);

    // The session's own ceiling, against what the file holds rather than what
    // this request appended: a replay PUT writes nothing and must still not
    // finalize a session that is over the limit.
    if let Some(limit) = state.storage_limits.oci_blob_max_bytes {
        let held = u64::try_from(staged.total).unwrap_or(0);
        if held > limit {
            let refusal = oci_err(
                StatusCode::PAYLOAD_TOO_LARGE,
                error_codes::SIZE_INVALID,
                &UploadSessionTooLarge {
                    limit,
                    staged: held,
                }
                .to_string(),
            );
            return refuse_after_append(&staging, recorded, refusal).await;
        }
    }
    // The repository's budget, before the row that makes the blob reachable
    // exists. A digest the repository already stores adds no bytes, so a
    // re-push at the limit is not refused for data it already has.
    if state.storage_limits.repo_quota_bytes.is_some() {
        let refusal = match rg_db::ops::oci_ops::find_blob(
            &state.db,
            upload.oci_repository_id,
            &expected_digest,
        )
        .await
        {
            Ok(Some(_)) => None,
            Ok(None) => {
                session_budget_refusal(&state, upload.oci_repository_id, staged.total - recorded)
                    .await
            }
            Err(error) => Some(oci_failure(
                anyhow::Error::from(error)
                    .context("failed to look the blob up before the storage budget check"),
            )),
        };
        if let Some(refusal) = refusal {
            return refuse_after_append(&staging, recorded, refusal).await;
        }
    }

    // What the session says should be on disk, against what is. Every byte that
    // reached the staging file came through a `PATCH` that recorded its new
    // offset before answering, or through the append just above, so the two
    // numbers are the same number on every push that works.
    //
    // They are not merely a sanity check. Finalizing hashes whatever the file
    // holds, and a file holding something other than what the session received
    // hashes to something other than the digest — which is indistinguishable,
    // at the point where the error is classified, from a client that named the
    // wrong digest for its layer. So the registry answered `400 digest invalid`
    // for a staging file that had gone missing or been written twice: a failure
    // of ours, reported as corrupt input, to a client that does not retry a
    // `4xx`. Measured here rather than inferred later, because after the hash
    // the evidence is gone.
    let staged_is_accountable = staged.total == recorded + staged.written;

    // The repository the session was anchored to, not a second lookup that
    // could resolve — or create — a different one.
    let oci_repo_id = upload.oci_repository_id;

    // Finalize and publish: hash the staged file, move it to its
    // content-addressed key, and record the row that makes it reachable — all
    // under a lease on that key, so a failure here can tell its own bytes from
    // bytes a concurrent push of the same digest is entitled to. Answering
    // `201 Created` without the row is how a push "succeeds" into a repository
    // whose very next `HEAD .../blobs/` returns 404, so the failure has to
    // reach the client either way.
    let published = publish_blob(
        &state.db,
        &state.oci_storage,
        oci_repo_id,
        &storage_namespace.owner,
        &storage_namespace.repo,
        &expected_digest,
        BlobSource::Upload { uuid: &uuid },
    );
    match lock.scope(published).await {
        Ok(blob) => {
            let digest = blob.digest;
            // Clean up upload session. The blob is committed at this point, so a
            // failure here leaks a session row rather than losing data — worth a
            // warning, not a failed push.
            if let Err(e) = rg_db::ops::oci_ops::delete_upload(&state.db, oci_repo_id, &uuid).await
            {
                tracing::warn!(
                    upload_uuid = %uuid,
                    error = %format!("{e:#}"),
                    "failed to delete the OCI upload session after committing its blob; \
                     the session row is orphaned"
                );
            }

            let location = format!("/v2/{owner}/{repo}/blobs/{digest}");
            (
                StatusCode::CREATED,
                [
                    (header::LOCATION, location.as_str()),
                    (DOCKER_CONTENT_DIGEST, digest.as_str()),
                ],
                String::new(),
            )
                .into_response()
        }
        // A digest fault over bytes the session cannot account for is not the
        // client's fault, whatever the error says. The client sent `recorded +
        // written` bytes and the registry hashed something else, so the layer
        // it named was never what got hashed — blaming the digest here is
        // blaming the one party that did nothing wrong.
        //
        // Loud on both channels on purpose. The client gets a 5xx it will
        // retry, and the operator gets the three numbers, because the reason
        // the staging file diverged is not visible from inside this handler and
        // the next occurrence is the only place it can be read off.
        Err(e) if is_client_digest_fault(&e) && !staged_is_accountable => {
            tracing::error!(
                upload_uuid = %uuid,
                staging_file = %file_path.display(),
                recorded_bytes = recorded,
                appended_bytes = staged.written,
                staged_bytes = staged.total,
                error = %format!("{e:#}"),
                "OCI blob finalize hashed a staging file that does not match its upload session; \
                 answering 500 rather than blaming the client's digest"
            );
            oci_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "UNKNOWN",
                &format!(
                    "the staged upload does not match this session: it recorded {recorded} \
                     byte(s), this request appended {}, and the staging file held {} byte(s). \
                     The digest cannot be blamed for bytes that changed behind the session",
                    staged.written, staged.total,
                ),
            )
        }
        // Finalizing fails for three unrelated reasons and only one of them is
        // the client's: a digest that does not match the bytes. An unreadable
        // staging file (`_oci_uploads/` gone or not writable) and a blob store
        // that refuses the publish are both ours. `docker push` does not retry
        // a 400 — it prints `digest invalid` and stops — so answering one for a
        // broken `repo_root` tells the operator to go inspect an image that was
        // never the problem. Ask the error which side is at fault.
        //
        // A digest that does not match leaves the staging file intact, and
        // with this request's final chunk appended to it. Cut back to the
        // acknowledged offset like every other refusal after an append, or a
        // client retrying with the right digest meets a session that no
        // longer matches its row.
        Err(e) if is_client_digest_fault(&e) => {
            let refusal = oci_digest_fault(&e);
            if staged.written > 0 {
                refuse_after_append(&staging, recorded, refusal).await
            } else {
                refusal
            }
        }
        // The same goes for a failure of ours, and more so: this is the one the
        // client tries again.
        Err(e) => {
            let refusal = oci_failure(e);
            if staged.written > 0 {
                refuse_after_append(&staging, recorded, refusal).await
            } else {
                refusal
            }
        }
    }
}

// ── stream helper ──────────────────────────────────────────────

/// What one append to a staging file did.
///
/// `total` alone was the whole return value, and it is the one number that
/// cannot answer the question the caller has to ask: whether the bytes on disk
/// are the bytes this session accounts for. A staging file that was written
/// twice comes back with a `total` that reads perfectly well on its own — see
/// the invariant in [`complete_upload`].
#[derive(Debug)]
struct StagedWrite {
    /// Bytes this request appended.
    written: i64,
    /// Size of the staging file after the append.
    total: i64,
}

/// Restore exactly the staging state that existed before one failed append.
/// A successful rollback returns the original typed body/I/O error. A failed
/// rollback deliberately becomes a new internal error: answering 413 while
/// staging no longer matches the acknowledged offset would hide server damage
/// behind the client's oversized request.
async fn rollback_staged_append(
    file: &mut tokio::fs::File,
    staging: &UploadFileLock,
    original_len: u64,
    error: anyhow::Error,
) -> anyhow::Error {
    let mut failures = Vec::new();
    if let Err(rollback_error) = file.flush().await {
        failures.push(format!("flush before rollback failed: {rollback_error}"));
    }
    if let Err(rollback_error) = file.set_len(original_len).await {
        failures.push(format!(
            "truncate back to {original_len} byte(s) failed: {rollback_error}"
        ));
    }

    if failures.is_empty() {
        error
    } else {
        anyhow::anyhow!(
            "failed to roll back OCI staging file {}: {}; original upload failure: {error:#}",
            staging.path.display(),
            failures.join("; ")
        )
    }
}

/// Stream an Axum `Body` to a file, appending to any existing content.
/// Never buffers the entire body in memory—each frame is written directly.
/// Returns what the append did — see [`StagedWrite`].
///
/// This is the write path of every `docker push`: the staging path is derived
/// from `repo_root` plus a generated upload UUID, so a bare `?` on the io error
/// hands the client an errno and nothing else. Every failure names the file.
///
/// `POST .../blobs/uploads/` made the file, so it is there to be appended to. One
/// that went away under an open session is not made anew: what is lost would then
/// look like an empty layer with the wrong digest.
///
/// `max_total` is the session's cumulative ceiling: what the *file* may hold
/// once the append finishes, checked before each write, so a sequence of
/// PATCHes each within the HTTP body limit cannot add up past it. An append
/// that would cross it is rolled back like any other failed append. `meter` does the
/// same for all the uploads of an account and the space on the volume.
async fn stream_body_to_file(
    body: Body,
    staging: &UploadFileLock,
    max_total: Option<u64>,
    mut meter: Option<&mut Meter<'_>>,
) -> anyhow::Result<StagedWrite> {
    use futures::StreamExt;

    let mut file = staging.file()?;
    let original_len = file
        .seek(std::io::SeekFrom::End(0))
        .await
        .map_err(|error| staging.error(&error))?;
    let mut appending = Appending {
        file: None,
        original_len,
    };
    let file = appending.file.insert(file);
    let appended: anyhow::Result<StagedWrite> = async {
        let staged = |error: std::io::Error| staging.error(&error);
        let mut stream = body.into_data_stream();
        let mut written = 0_i64;
        while let Some(chunk) = stream.next().await {
            let data =
                chunk.map_err(|error| anyhow::Error::new(error).context("body stream error"))?;
            if let Some(limit) = max_total {
                let after = original_len
                    .saturating_add(u64::try_from(written).unwrap_or(0))
                    .saturating_add(data.len() as u64);
                if after > limit {
                    return Err(anyhow::Error::new(UploadSessionTooLarge {
                        limit,
                        staged: after,
                    }));
                }
            }
            if let Some(meter) = &mut meter {
                meter.admit(data.len() as u64).await?;
            }
            file.write_all(&data).await.map_err(staged)?;
            written += data.len() as i64;
        }

        // `tokio::fs::File` buffers, and `write_all` returns once the bytes are
        // queued for the blocking pool — not once they are in the file. `metadata`
        // asks the *file*, so without this flush the size below is whatever had
        // landed by then: under load a chunk reads back as the offset before it,
        // and that number is both the `Range` the client resumes from and the
        // `bytes_uploaded` recorded for the session. The client then re-sends bytes
        // it already sent, and the push dies at the digest — as the client's fault.
        file.flush().await.map_err(staged)?;

        let total = file.metadata().await.map_err(staged)?.len() as i64;
        Ok(StagedWrite { written, total })
    }
    .await;
    let answer = match appended {
        Ok(written) => Ok(written),
        Err(error) => Err(rollback_staged_append(file, staging, original_len, error).await),
    };
    appending.file = None;
    answer
}

/// A staging file while something is added to it. A request that is given up in the
/// middle, as with a stream that HTTP/2 resets, leaves nothing in it that its session does
/// not know of, and nothing that counts for nobody.
struct Appending {
    file: Option<tokio::fs::File>,
    original_len: u64,
}

impl Drop for Appending {
    fn drop(&mut self) {
        let Some(mut file) = self.file.take() else {
            return;
        };
        let original_len = self.original_len;
        // What was being written is waited for. The lock is on this file too, so the next
        // request has it only after that.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        runtime.spawn(async move {
            file.flush().await.ok();
            // Cutting off nothing would still say that the upload goes on.
            let len = file.metadata().await.map(|it| it.len());
            if len.is_ok_and(|len| len <= original_len) {
                return;
            }
            if let Err(error) = file.set_len(original_len).await {
                tracing::warn!(
                    %error,
                    original_len,
                    "what a request that was given up had added to an image upload stays"
                );
            }
        });
    }
}

/// Whether a session may add `incoming` bytes under its repository's budget:
/// `None` when they fit (or no budget is set, which asks nothing), else the
/// response to give. A database that cannot answer is a 500, never a 413.
///
/// `incoming` is what the session holds beyond the offset its row
/// acknowledges. The acknowledged bytes are already in the budget — every open
/// session's staging is — so charging the session's whole total again would
/// count them twice, and charging nothing for staging at all let K sessions
/// side by side each pass alone.
async fn session_budget_refusal(
    state: &AppState,
    oci_repository_id: i64,
    incoming: i64,
) -> Option<Response> {
    state.storage_limits.repo_quota_bytes?;
    let repo_id = match rg_db::ops::oci_ops::find_repo_row_by_id(&state.db, oci_repository_id).await
    {
        Ok(Some(row)) => row.repo_id,
        Ok(None) => {
            return Some(oci_failure(anyhow::anyhow!(
                "OCI repository {oci_repository_id} of an upload session is missing"
            )))
        }
        Err(error) => {
            return Some(oci_failure(anyhow::Error::new(error).context(
                "failed to resolve the repository of an OCI upload session",
            )))
        }
    };
    budget_refusal(state, repo_id, incoming).await
}

/// Whether `repo_id`'s budget has room for `incoming` more bytes, answered
/// the way the registry answers: `None`, a 413 `SIZE_INVALID` that names the
/// numbers, or a 500 for a database that could not say.
async fn budget_refusal(state: &AppState, repo_id: i64, incoming: i64) -> Option<Response> {
    match rg_core::storage_quota::check_room(
        &state.db,
        repo_id,
        u64::try_from(incoming).unwrap_or(0),
        &state.storage_limits,
    )
    .await
    {
        Ok(()) => None,
        Err(rg_core::storage_quota::QuotaError::Exceeded(exceeded)) => Some(oci_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            error_codes::SIZE_INVALID,
            &exceeded.message,
        )),
        Err(rg_core::storage_quota::QuotaError::Db(error)) => Some(oci_failure(error)),
    }
}

/// Answer `refusal` for a request whose bytes are already in staging, after
/// cutting the file back to the `acknowledged` offset the session row holds.
///
/// Not a delete: the session stays resumable from where the client last saw
/// it. A truncation that fails is the server's damage and answers 500 rather
/// than the refusal, which would describe a staging file that no longer
/// exists.
async fn refuse_after_append(
    staging: &UploadFileLock,
    acknowledged: i64,
    refusal: Response,
) -> Response {
    let truncated = async {
        let file = tokio::fs::File::from_std(staging.file.try_clone()?);
        file.set_len(u64::try_from(acknowledged).unwrap_or(0)).await
    }
    .await;
    match truncated {
        Ok(()) => refusal,
        Err(error) => oci_failure(staging.error(&error).context(format!(
            "refused an OCI upload but could not cut its staging back to {acknowledged} byte(s)"
        ))),
    }
}

// ── DB helpers ────────────────────────────────────────────────

/// The spelling every storage key and staging path of a registry repository is
/// built from: the repository row's, never the request's.
///
/// A database decides which spellings of `owner/repo` reach a repository, and
/// on MySQL's default collation `alice/myrepo` reaches `Alice/MyRepo` — which
/// is all `docker` ever sends. Keys built from the request's spelling put one
/// repository's layers under several prefixes, while deletion and transfer walk
/// only the row's (card_7e82c1b1f642). Only storage takes this spelling: a
/// `Location` keeps the request's, because the scoped token a client pushes
/// with is matched against the path it was issued for.
#[derive(Clone, Debug)]
struct StorageNamespace {
    repo_id: i64,
    owner: String,
    repo: String,
}

/// Keep repository `repo_id` where it is while something is stored in it. The
/// [`StorageNamespace`] a request began with can be another repository's by now.
async fn keep_for_upload(
    state: &AppState,
    repo_id: i64,
) -> anyhow::Result<(rg_core::operation_lock::OperationLock, StorageNamespace)> {
    let place =
        rg_core::repo::service::keep_storage_for_upload(&state.db, &state.repo_root, repo_id);
    Ok(kept_at(repo_id, place.await?))
}

/// [`keep_for_upload`] for what is about to be published. The collector may find
/// that it was there already and nobody needed it: it deletes nothing meanwhile.
async fn keep_for_publication(
    state: &AppState,
    repo_id: i64,
) -> anyhow::Result<(rg_core::operation_lock::OperationLock, StorageNamespace)> {
    let place =
        rg_core::repo::service::keep_objects_for_upload(&state.db, &state.repo_root, repo_id);
    Ok(kept_at(repo_id, place.await?))
}

fn kept_at(
    repo_id: i64,
    place: rg_core::repo::service::StorageInPlace,
) -> (rg_core::operation_lock::OperationLock, StorageNamespace) {
    let namespace = StorageNamespace {
        repo_id,
        owner: place.owner,
        repo: place.name,
    };
    (place.lock, namespace)
}

/// Whether [`keep_for_upload`] found the repository deleted.
fn is_gone(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<rg_core::error::NotFound>()
        .is_some_and(|missing| missing.resource == "repository")
}

/// The answer to an upload that [`keep_for_upload`] or what came after it
/// refused. A repository that was deleted since the request began is no failure
/// of the registry.
fn oci_not_kept(error: anyhow::Error) -> Response {
    if is_gone(&error) {
        return oci_not_found(error_codes::NAME_UNKNOWN, "repository not found");
    }
    oci_failure(error)
}

/// The answer to a request that failed on our side. It says what failed, and where
/// goes to the log.
fn oci_failure(error: impl Into<anyhow::Error>) -> Response {
    let error = error.into();
    let chain = format!("{error:#}");
    let status = oci_status_for(&error);
    let refusal = rg_core::error::client_facing_message(&error)
        .filter(|_| status == StatusCode::SERVICE_UNAVAILABLE);
    let message = match refusal {
        Some(message) => {
            tracing::warn!(error = %chain, "a request to the registry was refused");
            message
        }
        None => {
            tracing::error!(error = %chain, "a request to the registry failed");
            failure_in_words(&error).to_string()
        }
    };
    oci_err(status, "UNKNOWN", &message)
}

/// The status of a gate shared with the API, in the registry's envelope.
fn oci_refused(error: &AppError) -> Response {
    let status = error.status();
    if status.is_server_error() {
        tracing::error!(%status, %error, "a request to the registry could not be checked");
    }
    let mut refusal = oci_err(status, "UNKNOWN", &refusal_in_words(error));
    match error {
        AppError::Maintenance(_) => crate::middleware::with_maintenance_retry_after(refusal),
        AppError::Busy(_) => {
            refusal.headers_mut().insert(
                header::RETRY_AFTER,
                HeaderValue::from_static(crate::git_http::GIT_SESSION_RETRY_AFTER_SECS),
            );
            refusal
        }
        _ => refusal,
    }
}

/// The OCI repository row of the repository the request was let in to, if it has
/// one. Never creates.
async fn find_oci_repo(
    db: &DatabaseConnection,
    admitted: &Admitted,
) -> Result<Option<rg_db::entities::oci_repository::Model>, sea_orm::DbErr> {
    rg_db::ops::oci_ops::find_repo_by_id(db, admitted.repository.id).await
}

/// The row of the blob `digest` in the repository the request was let in to.
async fn find_blob_of(
    db: &DatabaseConnection,
    admitted: &Admitted,
    digest: &str,
) -> Result<Option<rg_db::entities::oci_blob::Model>, sea_orm::DbErr> {
    match find_oci_repo(db, admitted).await? {
        Some(oci_repo) => rg_db::ops::oci_ops::find_blob(db, oci_repo.id, digest).await,
        None => Ok(None),
    }
}

/// [`find_blob_of`] for a request that wants the blob, or what to tell it.
///
/// Without a row the storage is asked still, under the repository's own spelling:
/// one that cannot answer is reported as such rather than as a missing layer, and
/// bytes that nothing records are a fault of ours, not a blob of no size.
async fn recorded_blob(
    state: &AppState,
    admitted: &Admitted,
    digest: &str,
) -> Result<rg_db::entities::oci_blob::Model, Response> {
    let unknown = || oci_not_found(error_codes::BLOB_UNKNOWN, "blob not found");
    if let Some(blob) = find_blob_of(&state.db, admitted, digest)
        .await
        .map_err(oci_failure)?
    {
        return Ok(blob);
    }
    let place = admitted.storage();
    let stored = state
        .oci_storage
        .blob_exists(&place.owner, &place.repo, digest)
        .await
        .map_err(oci_blob_storage_error)?;
    if !stored {
        return Err(unknown());
    }
    // Of this repository, that is, and not of one that has its name since.
    let now = rg_core::repo::service::current_address(&state.db, place.repo_id)
        .await
        .map_err(oci_failure)?;
    if now != Some((place.owner.clone(), place.repo.clone())) {
        return Err(unknown());
    }
    Err(oci_err(
        StatusCode::INTERNAL_SERVER_ERROR,
        "UNKNOWN",
        &format!(
            "OCI blob metadata is missing for {}/{}@{digest}, but the blob exists in storage",
            place.owner, place.repo
        ),
    ))
}

/// The `oci_repository` row of the repository the request was let in to, created
/// on the first push, under the address the repository has then. Whoever asks holds
/// the lock of the repository: a transfer rewrites the row it finds, and would find
/// none.
///
/// `owner_id` on the row means the namespace's owner, so it comes off the
/// repository, not off whoever happens to be pushing.
async fn find_or_create_oci_repo(
    db: &DatabaseConnection,
    admitted: &Admitted,
) -> anyhow::Result<rg_db::entities::oci_repository::Model> {
    if let Some(found) = find_oci_repo(db, admitted).await? {
        return Ok(found);
    }
    // The repository as it is now: it may have been given to somebody else since
    // the request was let in, and its owner and its address change together.
    let repository = rg_db::ops::repo_ops::find_by_id(db, admitted.repository.id)
        .await?
        .filter(|repository| repository.deleted_at.is_none())
        .ok_or_else(|| rg_core::error::not_found("repository"))?;
    let owner = rg_core::repo::service::repository_namespace_name(
        db,
        repository.owner_id,
        repository.org_id,
    )
    .await?;
    let address = format!("{owner}/{}", repository.name);
    let created =
        rg_db::ops::oci_ops::find_or_create_repo(db, repository.id, &address, repository.owner_id)
            .await?;
    Ok(created)
}

/// The token endpoint a challenge sends the client to, on this instance's
/// public address — `external_url` behind a proxy, the listener's own scheme
/// otherwise, never a scheme guessed from the host name (card_f78054e9e98f).
///
fn token_realm(state: &AppState, headers: &HeaderMap) -> Option<String> {
    crate::public_url::public_base_url(state, headers).map(|base| format!("{base}/v2/auth/token"))
}

/// What a challenge answers when [`token_realm`] has no address to name.
fn missing_host_refusal() -> Response {
    let refusal = crate::public_url::missing_host();
    oci_err(
        refusal.status(),
        error_codes::UNSUPPORTED,
        &refusal.to_string(),
    )
}

#[cfg(test)]
mod upload_body_error_tests {
    use super::*;
    use axum::body::Bytes;

    async fn staging_at(path: &std::path::Path) -> UploadFileLock {
        let file = open_staging(path).await.unwrap();
        UploadFileLock::of(file, path.to_path_buf()).await.unwrap()
    }

    fn limited_body(chunks: &'static [&'static [u8]], max: usize) -> Body {
        let chunks = chunks
            .iter()
            .map(|chunk| Ok::<_, std::convert::Infallible>(Bytes::from_static(chunk)));
        let body = Body::from_stream(futures::stream::iter(chunks));
        Body::new(http_body_util::Limited::new(body, max))
    }

    #[tokio::test]
    async fn chunked_overflow_is_413_and_restores_the_acknowledged_prefix() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("upload");
        tokio::fs::write(&path, b"acknowledged").await.unwrap();

        let staging = staging_at(&path).await;
        let error = stream_body_to_file(limited_body(&[b"12", b"34"], 3), &staging, None, None)
            .await
            .unwrap_err();
        let response = oci_body_error(error);

        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"acknowledged");
    }

    /// card_cd66e248dc01: a rename moves the file of a session that a request has
    /// open. It was opened by its path again for every step, and that was a 500.
    #[tokio::test]
    async fn a_staging_file_that_moves_away_is_still_the_one_of_its_session() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("upload");
        tokio::fs::write(&path, b"acknowledged").await.unwrap();
        let staging = staging_at(&path).await;
        let moved = root.path().join("moved");
        tokio::fs::rename(&path, &moved).await.unwrap();

        assert_eq!(staged_upload_size(&staging).await.unwrap(), 12);
        let range = UploadContentRange { start: 2, end: 4 };
        let same = body_matches_staged_range(Body::from("kno"), &staging, range).await;
        assert!(same.unwrap());
        let more = stream_body_to_file(Body::from("+more"), &staging, None, None).await;
        let more = more.unwrap();
        assert_eq!((more.written, more.total), (5, 17));
        let overflow = limited_body(&[b"12", b"34"], 3);
        let refused = stream_body_to_file(overflow, &staging, None, None).await;
        assert_eq!(
            oci_body_error(refused.unwrap_err()).status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );

        assert_eq!(tokio::fs::read(&moved).await.unwrap(), b"acknowledged+more");
        assert!(!path.exists(), "made again where the file no longer is");
    }

    /// 12 acknowledged + 4 incoming = 16 > 14, although the chunk is far below
    /// any request-body limit: the cap counts the session, not the request,
    /// and the refusal leaves staging where the client last saw it.
    #[tokio::test]
    async fn a_session_past_its_cumulative_cap_is_413_and_restores_staging() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("upload");
        tokio::fs::write(&path, b"acknowledged").await.unwrap();

        let body = Body::from_stream(futures::stream::iter([Ok::<_, std::convert::Infallible>(
            Bytes::from_static(b"more"),
        )]));
        let staging = staging_at(&path).await;
        let error = stream_body_to_file(body, &staging, Some(14), None)
            .await
            .unwrap_err();
        let response = oci_body_error(error);

        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"acknowledged");

        // Up to the cap is fine.
        let body = Body::from_stream(futures::stream::iter([Ok::<_, std::convert::Infallible>(
            Bytes::from_static(b"!!"),
        )]));
        let staged = stream_body_to_file(body, &staging, Some(14), None)
            .await
            .unwrap();
        assert_eq!(staged.total, 14);
    }

    #[tokio::test]
    async fn refusing_after_an_append_cuts_staging_back_to_the_acknowledged_offset() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("upload");
        tokio::fs::write(&path, b"acknowledged+appended")
            .await
            .unwrap();

        let refusal = oci_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            error_codes::SIZE_INVALID,
            "no",
        );
        let staging = staging_at(&path).await;
        let response = refuse_after_append(&staging, 12, refusal).await;
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"acknowledged");

        let read_only = UploadFileLock {
            file: std::fs::File::open(&path).unwrap(),
            path,
        };
        let refusal = oci_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            error_codes::SIZE_INVALID,
            "no",
        );
        assert_eq!(
            refuse_after_append(&read_only, 0, refusal).await.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "a staging file that cannot be restored is the server's damage, not a 413"
        );
    }

    #[tokio::test]
    async fn ordinary_body_failure_stays_500_and_restores_staging() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("upload");
        tokio::fs::write(&path, b"acknowledged").await.unwrap();
        let body = Body::from_stream(futures::stream::iter([
            Ok(Bytes::from_static(b"partial")),
            Err(std::io::Error::other("connection reset")),
        ]));

        let staging = staging_at(&path).await;
        let error = stream_body_to_file(body, &staging, None, None)
            .await
            .unwrap_err();
        let response = oci_body_error(error);

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"acknowledged");
    }

    /// A stream that is reset takes its request with it, wherever that is.
    #[tokio::test]
    async fn a_request_that_is_given_up_leaves_nothing_in_the_staging_file() {
        use futures::StreamExt as _;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("upload");
        tokio::fs::write(&path, b"acknowledged").await.unwrap();
        let sent = futures::stream::iter([Ok::<_, std::io::Error>(Bytes::from(vec![7; 1 << 20]))]);
        let body = Body::from_stream(sent.chain(futures::stream::pending()));

        let staging = staging_at(&path).await;
        let request = tokio::spawn(async move {
            let written = stream_body_to_file(body, &staging, None, None).await;
            written.map(drop)
        });
        let began = std::time::Instant::now();
        while std::fs::metadata(&path).unwrap().len() < 1 << 20 {
            assert!(began.elapsed() < std::time::Duration::from_secs(10));
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());

        // The next request finds the file as it was.
        let _next = staging_at(&path).await;
        assert_eq!(std::fs::read(&path).unwrap(), b"acknowledged");
    }

    #[tokio::test]
    async fn read_only_body_probes_preserve_the_length_limit_type() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("upload");
        tokio::fs::write(&path, b"abcdef").await.unwrap();

        let range_error = body_matches_staged_range(
            limited_body(&[b"a", b"b"], 1),
            &staging_at(&path).await,
            UploadContentRange { start: 0, end: 5 },
        )
        .await
        .unwrap_err();
        assert_eq!(
            oci_body_error(range_error).status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );

        let empty_error = upload_body_is_empty(limited_body(&[b"x"], 0))
            .await
            .unwrap_err();
        assert_eq!(
            oci_body_error(empty_error).status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"abcdef");
    }
}

#[cfg(test)]
mod blob_path_error_tests {
    use super::*;

    /// The operator reads this in the log. It used to say `failed to stat blob` —
    /// no path, no errno — or an errno with the path stripped off.
    #[test]
    fn blob_failure_names_the_file_and_the_remedy() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("blobs").join("sha256").join("deadbeef");
        let error = std::fs::File::open(&missing).unwrap_err();

        let rendered = blob_path_error("OCI blob", &missing, &error).to_string();

        assert!(
            rendered.contains(&missing.display().to_string()),
            "{rendered}"
        );
        assert!(rendered.contains("OCI blob"), "{rendered}");
        assert!(rendered.contains("[server].repo_root"), "{rendered}");
    }
}

#[cfg(test)]
mod manifest_body_rejection_tests {
    use super::*;
    use axum::extract::FromRequest;
    use axum::http::Request;

    /// Produce the rejection Axum itself would hand `put_manifest`, rather than
    /// a hand-built one: the mapping is only worth anything if it matches the
    /// error the extractor really raises.
    async fn rejection(body: Body) -> StringRejection {
        String::from_request(Request::builder().body(body).unwrap(), &())
            .await
            .expect_err("the body must be refused")
    }

    async fn body_text(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn an_oversized_manifest_answers_in_the_registry_envelope() {
        let over_the_limit = Body::new(http_body_util::Limited::new(Body::from(vec![b'x'; 8]), 4));

        let response = manifest_body_rejection(&rejection(over_the_limit).await);

        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(
            body_text(response)
                .await
                .contains(error_codes::SIZE_INVALID),
            "a refused manifest must carry the registry's own error code"
        );
    }

    #[tokio::test]
    async fn a_non_utf8_manifest_is_a_client_manifest_error() {
        let response = manifest_body_rejection(&rejection(Body::from(vec![0xff, 0xfe])).await);

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(
            body_text(response)
                .await
                .contains(error_codes::MANIFEST_INVALID),
            "a body that is not a manifest at all must not read as a size failure"
        );
    }
}

#[cfg(test)]
mod repository_in_use_tests {
    use super::*;

    /// The API says when to come back, and so does the registry.
    #[test]
    fn a_push_into_a_repository_in_use_is_told_when_to_come_back() {
        let in_use = anyhow::Error::new(rg_core::operation_lock::RepositoryInUse)
            .context("keep the repository in place");
        let refused = oci_not_kept(in_use);
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(refused.headers()[header::RETRY_AFTER], "60");

        let collecting = rg_core::error::try_again("objects are being cleaned up");
        let refused = oci_not_kept(collecting.context("keep the objects"));
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(refused.headers()[header::RETRY_AFTER], "60");

        // Somebody else is publishing the same content.
        let busy = anyhow::Error::new(OciPublicationBusy {
            key: "blob".to_string(),
            waited_seconds: 30,
        })
        .context("publish the blob");
        let refused = oci_not_kept(busy);
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(refused.headers()[header::RETRY_AFTER], "60");

        let broken = oci_not_kept(anyhow::anyhow!("the disk is gone"));
        assert_eq!(broken.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!broken.headers().contains_key(header::RETRY_AFTER));
    }

    /// Every `503` of the registry says when to come back, as the API does.
    #[test]
    fn a_gate_that_is_shut_for_now_says_when_to_come_back() {
        for (error, seconds) in [
            (AppError::TryAgain("later".to_string()), "60"),
            (AppError::ServiceUnavailable("db".to_string()), "60"),
            (AppError::Busy("full".to_string()), "5"),
            (AppError::Maintenance("closed".to_string()), "120"),
        ] {
            let refused = oci_refused(&error);
            assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE, "{error}");
            assert_eq!(
                refused.headers().get(header::RETRY_AFTER).unwrap(),
                seconds,
                "{error}"
            );
        }
        let refused = oci_refused(&AppError::Forbidden("no".to_string()));
        assert!(!refused.headers().contains_key(header::RETRY_AFTER));
    }

    /// The words of a refusal go with its status, not with a `500`.
    #[tokio::test]
    async fn a_failure_does_not_borrow_the_words_of_a_refusal() {
        let body = oci_failure(rg_core::error::conflict("the tag is taken")).into_body();
        let body = axum::body::to_bytes(body, 4096).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            body["errors"][0]["message"],
            "the server could not do this; its log says why"
        );
    }

    /// card_033274aa098f: where the server keeps its locks is for its log.
    #[tokio::test]
    async fn who_is_told_to_come_back_does_not_hear_where_the_lock_is() {
        let message = "the objects could not be locked right now";
        let failed = anyhow::Error::new(std::io::Error::other("no locks available"))
            .context("failed to lock /srv/repos/.locks/objects-7.lock")
            .context(rg_core::error::TryAgain {
                message: message.to_string(),
            })
            .context("keep the objects");
        let body = oci_not_kept(failed).into_body();
        let body = axum::body::to_bytes(body, 4096).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["errors"][0]["message"], message);
    }

    /// card_9a9460eaaa32: a failure of the server says what failed, and where is
    /// for the log.
    #[tokio::test]
    async fn a_failure_names_its_cause_and_no_place_on_the_server() {
        use rg_core::blob_storage::BlobStorageError;
        use std::io::{Error, ErrorKind};

        let place = std::path::Path::new("/srv/repos/oci/alice/demo/blobs/1");
        let on_disk = |kind: ErrorKind| {
            rg_core::platform::fs::path_error("OCI upload file", place, &Error::from(kind), "")
        };
        let not_ours = BlobStorageError::io("blob", place, ErrorKind::PermissionDenied.into());
        let database = sea_orm::DbErr::Custom("no such table in /srv/repos/git.db".to_string());
        let failures = [
            (on_disk(ErrorKind::StorageFull), "is full"),
            (on_disk(ErrorKind::ReadOnlyFilesystem), "read-only"),
            (on_disk(ErrorKind::NotFound), "is missing"),
            (anyhow::Error::new(not_ours), "not allowed"),
            (anyhow::Error::new(database), "database"),
            (
                anyhow::Error::new(Error::other("no locks available"))
                    .context("failed to lock /srv/repos/.locks/repository-7.lock"),
                "storage",
            ),
            (anyhow::anyhow!("/srv/repos/oci is not itself"), "log"),
        ];
        for (error, cause) in failures {
            let error = error.context("publish /srv/repos/oci/alice/demo");
            let chain = format!("{error:#}");
            let response = oci_not_kept(error);
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            let body = axum::body::to_bytes(response.into_body(), 4096).await;
            let body = String::from_utf8(body.unwrap().to_vec()).unwrap();
            assert!(body.contains(cause), "{chain}: {body}");
            assert!(!body.contains("/srv"), "{body}");
        }
    }
}

#[cfg(test)]
mod password_shed_status_tests {
    use super::*;

    /// `docker login` shed by the password limiter checked nothing. A `500`
    /// would make docker give up on a login that succeeds once the flood thins
    /// out; `401` would tell its owner a possibly-right password was wrong.
    #[test]
    fn a_shed_registry_login_is_a_503() {
        let shed = anyhow::Error::new(rg_core::auth::password::PasswordWorkSaturated {
            reason: "every slot and queue place is taken",
        })
        .context("registry basic auth: verifying the password of 'alice'");
        assert_eq!(oci_status_for(&shed), StatusCode::SERVICE_UNAVAILABLE);
    }
}

/// The scoped-token owner check's two refusals, kept apart
/// (card_b83b9bc36e3a). An integration test cannot fail this read alone —
/// resolving the repository reads `users` first — so the branches are pinned
/// here, on the function.
#[cfg(test)]
mod token_subject_tests {
    use super::*;
    use axum::http::StatusCode;

    async fn owner_db() -> (sea_orm::DatabaseConnection, rg_db::entities::user::Model) {
        use sea_orm::{ActiveModelTrait, ConnectOptions, Database, Set};

        let mut options = ConnectOptions::new("sqlite::memory:");
        options.max_connections(1);
        let db = Database::connect(options)
            .await
            .expect("connect to in-memory db");
        rg_db::run_migrations(&db).await.expect("run migrations");
        let now = chrono::Utc::now();
        let owner = rg_db::entities::user::ActiveModel {
            username: Set("capability-owner".to_string()),
            email: Set("capability-owner@example.test".to_string()),
            password_hash: Set("x".to_string()),
            is_admin: Set(false),
            is_active: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert capability owner");
        (db, owner)
    }

    /// A token for `owner`'s password, or — with `recorded` off — one from
    /// before the server recorded what a token was issued for.
    fn token_of(owner: &rg_db::entities::user::Model, recorded: bool) -> OciTokenClaims {
        OciTokenClaims {
            iss: String::new(),
            sub: owner.username.clone(),
            aud: String::new(),
            exp: 0,
            iat: 0,
            nbf: None,
            jti: None,
            scope: None,
            issued_to: recorded.then_some(IssuedTo {
                user_id: owner.id,
                credential: IssuingCredential::Session {
                    version: owner.session_version,
                },
            }),
        }
    }

    /// The fault: a column the owner read selects. Nothing on this path reads
    /// `users` before the finalizer, so the failure lands there and only there.
    async fn break_owner_reads(db: &sea_orm::DatabaseConnection) {
        use sea_orm::ConnectionTrait;
        db.execute_unprepared(
            "ALTER TABLE users RENAME COLUMN deleted_at TO deleted_at_unreadable",
        )
        .await
        .expect("break owner reads");
    }

    async fn retire(db: &sea_orm::DatabaseConnection, user_id: i64) {
        use sea_orm::ConnectionTrait;
        db.execute_unprepared(&format!(
            "UPDATE users SET deleted_at = CURRENT_TIMESTAMP WHERE id = {user_id}"
        ))
        .await
        .expect("retire owner");
    }

    /// A failed owner read is a retryable registry failure, not an anonymous
    /// request and not an invalid scoped token.
    #[tokio::test]
    async fn a_failed_owner_read_is_503_not_anonymous() {
        for recorded in [true, false] {
            let (db, owner) = owner_db().await;
            let token = token_of(&owner, recorded);
            assert!(matches!(
                token_subject(&db, true, &token).await,
                Ok(TokenSubject::User(id)) if id == owner.id
            ));

            break_owner_reads(&db).await;
            match token_subject(&db, true, &token).await {
                Err(error) => assert_eq!(error.status(), StatusCode::SERVICE_UNAVAILABLE),
                Ok(_) => panic!("an owner that could not be read was resolved"),
            }
        }
    }

    #[tokio::test]
    async fn a_retired_owner_is_gone() {
        for recorded in [true, false] {
            let (db, owner) = owner_db().await;
            retire(&db, owner.id).await;
            assert!(matches!(
                token_subject(&db, true, &token_of(&owner, recorded)).await,
                Ok(TokenSubject::Gone)
            ));
        }
    }
}
