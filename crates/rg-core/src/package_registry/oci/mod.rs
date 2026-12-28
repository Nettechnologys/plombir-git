//! OCI Container Registry module.
//!
//! Implements OCI Distribution Specification v1.0:
//! - Content-addressed blob storage
//! - Docker V2 Schema 2 and OCI Image Spec manifest handling
//! - Chunked upload support

pub mod manifest;
pub mod namespace;
pub mod publication;
pub mod storage;
pub mod types;
pub mod unfinished;

pub use manifest::{Manifest, ManifestDescriptor, ManifestLayer, ParsedManifest};
pub use publication::{
    acquire_publication_lease, publish_blob, release_publication_lease, renew_publication_lease,
    BlobSource, OciPublicationBusy, PublicationLease,
};
pub use storage::{
    is_client_digest_fault, DigestMismatch, FinalizedBlob, InvalidDigest, OciStorage,
    StoredManifest,
};
pub use types::{
    error_codes, media_types, ErrorDetail, ErrorResponse, Reference, ReferenceError,
    TagListResponse, API_VERSION, API_VERSION_HEADER,
};
