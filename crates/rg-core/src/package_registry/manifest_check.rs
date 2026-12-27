//! Published versions whose stored metadata is not what their archive says
//! (card_01faee5afcc5).
//!
//! What npm and Composer resolve by is read out of the archive once, at
//! publish. Until this check existed an npm package could be given the
//! dependencies of another `package.json` inside it, and a Composer package
//! whose manifest left the version to the tag lost its `require` and
//! `autoload`. Neither shows: the client installs such a package and leaves the
//! dependencies out. The archives are still here, so reading them again finds
//! every such version.

use std::collections::BTreeSet;

use anyhow::{Context as _, Result};
use sea_orm::DatabaseConnection;
use serde_json::{Map, Value};

use super::adapters::npm::REGISTRY_OWNED_FIELDS;
use super::own_manifest::AmbiguousManifest;
use super::service::package_types;
use super::storage::PackageFileSource;
use super::{get_adapter, ExtractedMetadata, PackageArtifact, PackageStorage};

/// One version a client is told something else about than its archive says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MismatchedVersion {
    /// `owner/name` of the repository.
    pub repository: String,
    pub package_type: String,
    pub package: String,
    pub version: String,
    /// What differs, or why the archive could not be compared.
    pub problem: String,
}

/// What a pass over the registries found.
#[derive(Debug, Default)]
pub struct ManifestCheck {
    pub checked: u64,
    pub mismatched: Vec<MismatchedVersion>,
}

/// Compare every npm and Composer version with its archive. Changes nothing.
pub async fn check_manifests(
    db: &DatabaseConnection,
    storage: &PackageStorage,
) -> Result<ManifestCheck> {
    let mut result = ManifestCheck::default();
    for repo_id in rg_db::ops::package_registry_ops::list_repo_ids(db).await? {
        let registries = rg_db::ops::package_registry_ops::list_by_repo(db, repo_id).await?;
        for registry in registries {
            let extensions: &[&str] = match registry.package_type.as_str() {
                package_types::NPM => &[".tgz", ".tar.gz"],
                package_types::COMPOSER => &[".zip"],
                _ => continue,
            };
            let (owner, name) = crate::repo::service::repository_identity(db, repo_id).await?;
            for package in rg_db::ops::package_ops::list_by_registry(db, registry.id).await? {
                let versions =
                    rg_db::ops::package_version_ops::list_by_package(db, package.id).await?;
                for version in versions {
                    let files =
                        rg_db::ops::package_file_ops::list_by_version(db, version.id).await?;
                    let Some(archive) = files.iter().find(|file| {
                        extensions
                            .iter()
                            .any(|extension| file.filename.ends_with(extension))
                    }) else {
                        continue;
                    };
                    result.checked += 1;
                    let problem = match read_again(
                        storage,
                        &registry.package_type,
                        &archive.filename,
                        &archive.storage_path,
                    )
                    .await
                    {
                        Ok(read) => difference(
                            &package.name,
                            &version.version,
                            version.metadata.as_deref(),
                            &read,
                        ),
                        Err(error) if error.is::<AmbiguousManifest>() => {
                            Some(format!("ambiguous archive {}: {error}", archive.filename))
                        }
                        Err(error) => Some(format!("{}: {error:#}", archive.filename)),
                    };
                    if let Some(problem) = problem {
                        result.mismatched.push(MismatchedVersion {
                            repository: format!("{owner}/{name}"),
                            package_type: registry.package_type.clone(),
                            package: package.name.clone(),
                            version: version.version,
                            problem,
                        });
                    }
                }
            }
        }
    }
    Ok(result)
}

/// Read a stored archive the way a publish of it would be read now.
async fn read_again(
    storage: &PackageStorage,
    package_type: &str,
    filename: &str,
    storage_path: &str,
) -> Result<ExtractedMetadata> {
    let artifact = stored_archive(storage, storage_path).await?;
    let adapter = get_adapter(package_type).context("no reader for this format")?;
    let (_, read) = artifact
        .inspect_with_adapter(adapter, filename.to_owned())
        .await
        .context("the reader did not finish")?;
    read?
}

async fn stored_archive(storage: &PackageStorage, storage_path: &str) -> Result<PackageArtifact> {
    Ok(match storage.resolve_file_source(storage_path).await? {
        PackageFileSource::Buffered(bytes) => PackageArtifact::from_bytes(bytes),
        PackageFileSource::LocalFile { path, size } => PackageArtifact::Stored { path, len: size },
    })
}

/// What the stored version says otherwise than the archive.
fn difference(
    package: &str,
    version: &str,
    stored: Option<&str>,
    read: &ExtractedMetadata,
) -> Option<String> {
    let mut fields = BTreeSet::new();
    // A Composer manifest may leave both to the request.
    if !read.name.is_empty() && read.name != package {
        fields.insert("name".to_owned());
    }
    if !read.version.is_empty() && read.version != version {
        fields.insert("version".to_owned());
    }
    let stored = match object(stored) {
        Ok(stored) => stored,
        Err(error) => return Some(format!("the stored metadata cannot be read: {error}")),
    };
    let read = match object(read.protocol_metadata.as_deref()) {
        Ok(read) => read,
        Err(error) => return Some(format!("the metadata cannot be read: {error}")),
    };
    for field in stored.keys().chain(read.keys()) {
        if REGISTRY_OWNED_FIELDS.contains(&field.as_str()) {
            continue;
        }
        // To a client an empty table and an absent one are the same.
        let says_something =
            |value: &&Value| !matches!(value, Value::Object(map) if map.is_empty());
        if stored.get(field).filter(says_something) != read.get(field).filter(says_something) {
            fields.insert(field.clone());
        }
    }
    if fields.is_empty() {
        return None;
    }
    Some(format!(
        "not as in the archive: {}",
        fields.into_iter().collect::<Vec<_>>().join(", ")
    ))
}

fn object(raw: Option<&str>) -> Result<Map<String, Value>> {
    match raw.filter(|raw| !raw.trim().is_empty()) {
        Some(raw) => Ok(serde_json::from_str(raw)?),
        None => Ok(Map::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A copy of a package is as big as the package, and one in the system's
    /// temporary directory is nobody's to clear away after a `SIGKILL`.
    #[tokio::test]
    async fn an_archive_is_read_where_it_is_stored() {
        let root = tempfile::tempdir().unwrap();
        let storage = PackageStorage::new(root.path());
        let stored = root.path().join("packages/stored.tgz");
        std::fs::create_dir_all(stored.parent().unwrap()).unwrap();
        std::fs::write(&stored, b"an archive").unwrap();

        let archive = stored_archive(&storage, "packages/stored.tgz")
            .await
            .unwrap();
        assert_eq!(archive.spool_path(), Some(stored.as_path()));
        assert_eq!(archive.len(), 10);
        assert_eq!(archive.to_bytes().unwrap(), b"an archive");
        drop(archive);
        assert_eq!(std::fs::read(&stored).unwrap(), b"an archive");
    }

    fn read(metadata: &str) -> ExtractedMetadata {
        ExtractedMetadata {
            name: "lib".into(),
            version: "1.0.0".into(),
            description: None,
            homepage: None,
            repository_url: None,
            keywords: None,
            license: None,
            semver: None,
            protocol_metadata: Some(metadata.into()),
            coordinates_from_manifest: true,
        }
    }

    #[test]
    fn a_version_is_compared_field_by_field() {
        let own = read(r#"{"dependencies":{"wanted":"^1"},"bin":"x.js"}"#);
        let of = |stored| difference("lib", "1.0.0", stored, &own);
        assert_eq!(
            of(Some(r#"{"bin":"x.js","dependencies":{"wanted":"^1"}}"#)),
            None
        );
        assert_eq!(
            of(Some(r#"{"dependencies":{"foreign":"^9"},"os":["linux"]}"#)).as_deref(),
            Some("not as in the archive: bin, dependencies, os")
        );
        assert_eq!(
            of(None).as_deref(),
            Some("not as in the archive: bin, dependencies")
        );
        assert!(of(Some("[]")).unwrap().contains("cannot be read"));
        assert_eq!(
            difference("other", "2.0.0", Some("{}"), &read(r#"{"require":{}}"#)).as_deref(),
            Some("not as in the archive: name, version")
        );
    }

    /// `npm deprecate` and a published provenance change a version on purpose.
    #[test]
    fn what_the_registry_added_is_no_difference() {
        let stored = r#"{"deprecated":"use 2","_plombirGitNpmProvenance":{"predicateType":"x"}}"#;
        assert_eq!(difference("lib", "1.0.0", Some(stored), &read("{}")), None);
        let mut unnamed = read("{}");
        unnamed.name.clear();
        unnamed.version.clear();
        assert_eq!(difference("lib", "1.0.0", None, &unnamed), None);
    }
}
