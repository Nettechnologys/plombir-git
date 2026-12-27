//! What a client is told when the server fails.
//!
//! A `docker push` prints the message of the answer and nothing else, so it has to
//! say what broke. The chain of an error says it too, but also where: paths of
//! this server and what its database driver had to say. That is for the log.

use std::io;

use rg_core::package_registry::oci::OciPublicationBusy;
use rg_core::platform::fs::PathError;

const SERVER: &str = "the server could not do this; its log says why";
const NOT_NOW: &str = "the server cannot do this right now; try again later";

/// What failed, without a path or any other text the error brought along.
pub(crate) fn failure_in_words(error: &anyhow::Error) -> &'static str {
    if error.is::<OciPublicationBusy>() {
        return "another push is still publishing the same content; try again later";
    }
    if error.is::<rg_core::auth::password::PasswordWorkSaturated>() {
        return NOT_NOW;
    }
    // An `io::Error` below this one is about the connection.
    if error.chain().any(|cause| cause.is::<axum::Error>()) {
        return "the body of the request could not be read to its end";
    }
    for cause in error.chain() {
        if let Some(database) = cause.downcast_ref::<sea_orm::DbErr>() {
            return if crate::error::AppError::is_db_retryable(database) {
                "the database of the server cannot be reached or is busy; try again later"
            } else {
                "the database of the server failed; its log says why"
            };
        }
        let on_disk = cause.downcast_ref::<io::Error>().map(io::Error::kind);
        if let Some(kind) = on_disk.or_else(|| Some(cause.downcast_ref::<PathError>()?.kind)) {
            return storage_in_words(kind);
        }
    }
    SERVER
}

fn storage_in_words(kind: io::ErrorKind) -> &'static str {
    match kind {
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => {
            "the storage of the server is full"
        }
        io::ErrorKind::ReadOnlyFilesystem => "the storage of the server is read-only",
        io::ErrorKind::PermissionDenied => {
            "the server is not allowed to use its own storage; its log says where"
        }
        io::ErrorKind::NotFound => {
            "a file is missing from the storage of the server; its log says which"
        }
        _ => "the storage of the server failed; its log says why",
    }
}

/// [`failure_in_words`] for an error that has a status already.
pub(crate) fn refusal_in_words(error: &crate::error::AppError) -> String {
    use crate::error::AppError;
    match error {
        AppError::InternalError(_) | AppError::BadGateway(_) => SERVER.to_string(),
        AppError::ServiceUnavailable(_) | AppError::Timeout(_) => NOT_NOW.to_string(),
        said => said.to_string(),
    }
}
