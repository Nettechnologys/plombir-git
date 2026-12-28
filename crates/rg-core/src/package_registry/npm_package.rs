//! An npm package as one state that a client reads, changes and sends back.
//!
//! npm changes a published package by the document it has read: `npm deprecate`
//! and `npm unpublish` send it back edited, with the `_rev` it came with. The
//! comparison of that revision and everything the document changes are one
//! transaction here, so a change somebody else makes in between is a conflict
//! and a change that fails halfway is none at all.

use std::collections::BTreeMap;

use sea_orm::{ConnectionTrait, DatabaseConnection, TransactionTrait};
use sha2::{Digest as _, Sha256};

use super::service::{self, Error, Result, VersionDetail};
use super::{build_npm_metadata_with_dist_tags, NpmVersionInfo};
use crate::error::{conflict, not_found};

/// The versions of an npm package a client can install, and its tags.
pub struct NpmPackage {
    pub versions: Vec<VersionDetail>,
    pub dist_tags: BTreeMap<String, String>,
}

impl NpmPackage {
    pub async fn load(
        db: &DatabaseConnection,
        owner: &str,
        repo: &str,
        name: &str,
    ) -> Result<Self> {
        let packages =
            service::packages_named(db, owner, repo, service::package_types::NPM, name).await?;
        // npm has no two spellings of one name.
        Self::read(db, packages[0].id).await
    }

    async fn read(db: &impl ConnectionTrait, package_id: i64) -> Result<Self> {
        let versions = rg_db::ops::package_version_ops::list_by_package(db, package_id).await?;
        let mut versions = service::futures_for_versions(db, versions).await?;
        // npm has no version-level yank marker. Leaving the object in the
        // packument makes an exact request install it as if it were live.
        versions.retain(VersionDetail::is_install_candidate);
        Ok(Self {
            versions,
            dist_tags: service::npm_dist_tags(db, package_id).await?,
        })
    }

    /// The packument.
    pub fn document(
        &self,
        base_url: &str,
        owner: &str,
        repo: &str,
        name: &str,
    ) -> Result<serde_json::Value> {
        let versions: Vec<NpmVersionInfo> = self
            .versions
            .iter()
            .map(|v| {
                // Find the tgz file
                let tgz_file = v
                    .files
                    .iter()
                    .find(|f| f.filename.ends_with(".tgz") || f.filename.ends_with(".tar.gz"));

                NpmVersionInfo {
                    version: v.version.clone(),
                    description: None, // Version-level descriptions come from package detail
                    // Digests of the tarball itself — the file the `dist` block
                    // makes its promises about. The version-level `sha256` is only
                    // the first file's and is used as a fallback for a version
                    // stored before the per-file digests existed.
                    sha256: tgz_file.and_then(|f| v.sha256_of(f)),
                    sha1: tgz_file.and_then(|f| f.sha1.clone()),
                    sha512: tgz_file.and_then(|f| f.sha512.clone()),
                    filename: tgz_file.map(|f| f.filename.clone()),
                    yanked: !v.is_install_candidate(),
                    // Dependency tables live only in the `package.json` inside the
                    // `.tgz`; the adapter lifted them here at publish, and this is
                    // where npm's resolver reads them back.
                    metadata: v.metadata.clone(),
                }
            })
            .collect();
        // Same as the cargo index: an unreadable row must not be served as a
        // packument saying the version depends on nothing.
        build_npm_metadata_with_dist_tags(name, &versions, &self.dist_tags, base_url, owner, repo)
    }

    /// Names this state of the package as it is read under `owner`/`repo`, by the
    /// links in it.
    pub fn revision(&self, owner: &str, repo: &str, name: &str) -> Result<String> {
        let document = self.document("", owner, repo, name)?;
        Ok(hex::encode(Sha256::digest(document.to_string())))
    }

    pub fn version(&self, number: &str) -> Option<&VersionDetail> {
        self.versions.iter().find(|v| v.version == number)
    }
}

/// A new deprecation message of a version, or an empty one to take it back.
pub struct NpmDeprecation {
    pub version_id: i64,
    pub version: String,
    pub message: String,
    /// The protocol metadata of the version with the message in it.
    pub metadata: String,
}

/// What one request changes about a package.
#[derive(Default)]
pub struct NpmPackageChanges {
    pub deprecations: Vec<NpmDeprecation>,
    /// Tags and the versions they are moved to.
    pub dist_tags: Vec<(String, String)>,
    pub withdrawn: Vec<VersionDetail>,
}

/// Change a package of repository `repo_id` that a client has read, if it is still
/// in the state named by `revision`, and answer with what was changed.
///
/// `owner` and `repo` are the address the client read it under. The repository may
/// have another by now, and the address another repository.
///
/// `plan` is given the package as it is and says what to change. It is asked
/// again if the database has the transaction repeated, so it must not do
/// anything else.
pub async fn change_npm_package(
    db: &DatabaseConnection,
    repo_id: i64,
    (owner, repo, name): (&str, &str, &str),
    revision: Option<&str>,
    plan: impl Fn(&NpmPackage) -> Result<NpmPackageChanges> + Send + Sync,
) -> Result<NpmPackageChanges> {
    let packages =
        service::packages_of_repository(db, repo_id, service::package_types::NPM, name).await?;
    let package_id = packages[0].id;
    let plan = &plan;
    rg_db::contention::retry_transaction("change npm package", || async move {
        let transaction = db.begin().await?;
        rg_db::ops::package_ops::lock(&transaction, package_id).await?;
        let package = NpmPackage::read(&transaction, package_id).await?;
        if let Some(revision) = revision {
            if revision != package.revision(owner, repo, name)? {
                return Err(conflict(
                    "the package has changed since npm read it; run the command again",
                ));
            }
        }
        let changes = plan(&package)?;
        for deprecation in &changes.deprecations {
            let changed = rg_db::ops::package_version_ops::set_metadata(
                &transaction,
                deprecation.version_id,
                &deprecation.metadata,
            )
            .await?;
            if !changed {
                return Err(not_found("package version"));
            }
        }
        // The tags first: `latest` never names a version that is gone.
        for (tag, version) in &changes.dist_tags {
            service::validate_npm_dist_tag(tag)?;
            service::move_npm_dist_tag(&transaction, package_id, tag, version).await?;
        }
        for version in &changes.withdrawn {
            rg_db::ops::package_version_ops::set_yanked(&transaction, version.id, true)
                .await?
                .ok_or_else(|| not_found("package version"))?;
        }
        transaction.commit().await?;
        Ok::<_, Error>(changes)
    })
    .await
}
