//! Package Registry core service.
//!
//! Provides generic package publish/download/list/delete operations,
//! coordinating the DB ops and the storage layer.

use std::collections::HashMap;
use std::path::Path;

use anyhow::Context as _;
use rg_db::entities::package_version;
use rg_db::package_version_key::{
    cargo_version_key, composer_version_key, helm_version_key, npm_version_key,
    rubygems_platform_from_metadata, rubygems_version_key, NuGetVersion, Pep440Version,
};
use sea_orm::{ConnectionTrait, DatabaseConnection, DatabaseTransaction, SqlErr, TransactionTrait};
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncReadExt as _;

use crate::audit::AuditEvent;
use crate::deletion_recovery::{row_deletion, RowDeletion};
use crate::error::not_found;
use crate::package_registry::artifact::PackageArtifact;
use crate::package_registry::storage::{PackageFileSource, PackageStorage, StoredFile};
use crate::repo::service::keep_storage_in_place;

/// Package type constants for known package managers.
pub mod package_types {
    pub const CARGO: &str = "cargo";
    pub const NPM: &str = "npm";
    pub const MAVEN: &str = "maven";
    pub const PYPI: &str = "pypi";
    pub const DOCKER: &str = "docker";
    pub const NUGET: &str = "nuget";
    pub const RUBYGEMS: &str = "rubygems";
    pub const GO: &str = "go";
    pub const HELM: &str = "helm";
    pub const COMPOSER: &str = "composer";
    pub const CONAN: &str = "conan";
    pub const CONDA: &str = "conda";
    pub const ALPINE: &str = "alpine";
    pub const DEBIAN: &str = "debian";
    pub const RPM: &str = "rpm";
    pub const SWIFT: &str = "swift";
    pub const GENERIC: &str = "generic";

    /// All supported package types.
    pub const ALL: &[&str] = &[
        CARGO, NPM, MAVEN, PYPI, DOCKER, NUGET, RUBYGEMS, GO, HELM, COMPOSER, CONAN, CONDA, ALPINE,
        DEBIAN, RPM, SWIFT, GENERIC,
    ];

    /// Validate a package type string.
    pub fn is_valid(t: &str) -> bool {
        ALL.contains(&t)
    }
}

/// Info needed to publish a package.
pub struct PublishInfo {
    /// Not by its name: an upload takes as long as it takes, and the repository
    /// can have another one by the time it is here.
    pub repo_id: i64,
    pub package_type: String,
    pub name: String,
    pub version: String,
    pub semver: Option<String>,
    pub metadata: Option<String>,
    pub description: Option<String>,
    pub homepage: Option<String>,
    pub repository_url: Option<String>,
    /// The mutable npm selector carried by a real publish packument. `None`
    /// for every other package protocol and for Plombir Git's generic uploader.
    pub npm_dist_tag: Option<String>,
    pub author_id: i64,
    /// File name → the artifact's bytes.
    ///
    /// A [`PackageArtifact`] rather than a `Vec<u8>` because a publish route
    /// spools its upload: the artifact ceiling is a disk number here, not the
    /// amount of heap one request may claim.
    pub files: Vec<(String, PackageArtifact)>,
}

/// Result of publishing a package.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PublishResult {
    pub package_id: i64,
    pub version_id: i64,
    pub existing: bool,
    /// The `<owner>/<name>` the repository had when the files were stored.
    #[serde(default)]
    pub repository: String,
    /// The files this request put into a version that was already published;
    /// empty when it created the version. The version row's `author_id` names
    /// whoever published first, so these are the files nobody else answers
    /// for — the caller journals them.
    #[serde(default)]
    pub added_files: Vec<AddedFile>,
}

/// A file a publish added to an already-published version.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AddedFile {
    pub filename: String,
    /// Lowercase hex — what the client that resolves this file will verify.
    pub sha256: String,
}

/// Summary of a package for listing.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PackageSummary {
    pub id: i64,
    pub name: String,
    pub description: Option<String>,
    pub homepage: Option<String>,
    pub version_count: i64,
    pub latest_version: Option<String>,
    pub download_count: i64,
    pub keywords: Option<String>,
}

/// Package metadata and the complete version set visible to NuGet Search.
#[derive(Debug, Clone)]
pub struct NuGetSearchPackage {
    pub summary: PackageSummary,
    pub versions: Vec<crate::package_registry::adapters::nuget::NuGetSearchVersion>,
}

struct PackageSelection {
    summary: PackageSummary,
    nuget_versions: Vec<crate::package_registry::adapters::nuget::NuGetSearchVersion>,
}

/// Details of a specific package version.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct VersionDetail {
    pub id: i64,
    pub version: String,
    /// What names this version in a URL. The number for everything but a native
    /// gem, which shares its number with its siblings: that one is
    /// `1.0.0-x86_64-linux`, the way RubyGems spells it.
    pub version_ref: String,
    /// Present where `version_ref` names another build as well: the id to send
    /// with it, `?version_id=`. See [`shared_ref_ids`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_id: Option<i64>,
    pub semver: Option<String>,
    pub metadata: Option<String>,
    pub size: i64,
    pub sha256: Option<String>,
    pub is_yanked: bool,
    pub download_count: i64,
    pub files: Vec<FileDetail>,
    pub created_at: String,
}

/// Whether a stored version may participate in a fresh dependency resolution.
///
/// Protocols differ in how they express the answer: Cargo, PyPI and NuGet keep
/// an exact pin addressable and attach a marker, while protocols without such a
/// marker omit the version. The underlying decision is nevertheless the same
/// for every registry and belongs here, next to the persisted yank state.
pub const fn is_install_candidate(is_yanked: bool) -> bool {
    !is_yanked
}

/// The way a stored version is written.
///
/// A version row is identified by its number *and* its protocol variant, and
/// RubyGems is the protocol that uses the second half: `1.0.0` for `ruby`,
/// `java` and `x86_64-linux` are three releases with three files. The number
/// alone cannot say which of them a download or a deletion is about, so a
/// native build is addressed the way its file name and the compact index spell
/// it. The pure-Ruby build, and every version of every other protocol, keeps
/// its plain number.
fn short_ref(version: &rg_db::entities::package_version::Model) -> String {
    match version.protocol_variant_key.as_str() {
        "" | RUBY_PLATFORM => version.version.clone(),
        platform => format!("{}-{platform}", version.version),
    }
}

/// The id a request has to name each version by beside its [`short_ref`], given
/// all versions of the package. `None` where the written form is enough.
///
/// It takes all of them because the written form may belong to two:
/// `1.0.0-java` is a number, and it is `1.0.0` built for `java`. Where it does,
/// it is refused without an id until only one of them is left. The id is a
/// parameter of its own and not a spelling, because a stored number can be any
/// text and would be taken for the spelling.
fn shared_ref_ids(versions: &[rg_db::entities::package_version::Model]) -> Vec<Option<i64>> {
    let mut answering: HashMap<String, usize> = HashMap::new();
    for version in versions {
        let (short, explicit) = (short_ref(version), explicit_ref(version));
        if explicit != short {
            *answering.entry(explicit).or_default() += 1;
        }
        *answering.entry(short).or_default() += 1;
    }
    versions
        .iter()
        .map(|version| (answering[&short_ref(version)] > 1).then_some(version.id))
        .collect()
}

/// How a request names a version: in writing, and by its id where the writing
/// names several.
#[derive(Debug, Clone, Copy)]
pub struct VersionAddress<'a> {
    pub written: &'a str,
    pub id: Option<i64>,
}

impl<'a> From<&'a str> for VersionAddress<'a> {
    fn from(written: &'a str) -> Self {
        Self { written, id: None }
    }
}

impl std::fmt::Display for VersionAddress<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.written)?;
        match self.id {
            Some(id) => write!(f, " (id {id})"),
            None => Ok(()),
        }
    }
}

/// The platform of a gem with no native code.
const RUBY_PLATFORM: &str = "ruby";

impl VersionDetail {
    fn from_rows(
        version: rg_db::entities::package_version::Model,
        version_id: Option<i64>,
        files: Vec<rg_db::entities::package_file::Model>,
    ) -> Self {
        Self {
            id: version.id,
            version_ref: short_ref(&version),
            version_id,
            version: version.version,
            semver: version.semver,
            metadata: version.metadata,
            size: version.size,
            sha256: version.sha256,
            is_yanked: version.is_yanked,
            download_count: version.download_count,
            files: files
                .into_iter()
                .map(|file| FileDetail {
                    id: file.id,
                    filename: file.filename,
                    size: file.size,
                    sha256: file.sha256,
                    sha1: file.sha1,
                    sha512: file.sha512,
                })
                .collect(),
            created_at: version.created_at.to_rfc3339(),
        }
    }

    /// What names this version, and no other, in a request.
    pub fn address(&self) -> VersionAddress<'_> {
        VersionAddress {
            written: &self.version_ref,
            id: self.version_id,
        }
    }

    pub const fn is_install_candidate(&self) -> bool {
        is_install_candidate(self.is_yanked)
    }

    /// The SHA-256 of one of this version's files, as far as the registry can
    /// honestly state it.
    ///
    /// Every index that puts a checksum next to a download link has to answer
    /// "the digest of *what*", and the two candidates are not interchangeable.
    /// `FileDetail::sha256` is the file's own. `VersionDetail::sha256` is the
    /// digest of the **first file of the first publish request** (see
    /// `combined_sha256` below), which is all that was recorded before the
    /// per-file digests existed — and a version is routinely built up over
    /// several requests (`twine upload dist/*` sends a wheel and an sdist,
    /// `mvn deploy` a POM then a JAR).
    ///
    /// So the version-level digest is only used as a fallback when this version
    /// holds exactly one file, where it provably *is* that file's digest. With
    /// more than one, the answer is `None` and the caller leaves the field out:
    /// a client that gets no checksum skips the check, while one that gets the
    /// wrong checksum fails the install outright with `THESE PACKAGES DO NOT
    /// MATCH THE HASHES`.
    pub fn sha256_of(&self, file: &FileDetail) -> Option<String> {
        file.sha256.clone().or_else(|| {
            (self.files.len() == 1)
                .then(|| self.sha256.clone())
                .flatten()
        })
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FileDetail {
    pub id: i64,
    pub filename: String,
    pub size: i64,
    pub sha256: Option<String>,
    /// SHA-1 of the file, for the protocols whose checksum field is defined as
    /// SHA-1 (`dist.shasum` in npm and Composer). `None` for files published
    /// before the registry recorded it, and the field is then left out of the
    /// metadata rather than filled with a different algorithm's digest.
    pub sha1: Option<String>,
    /// SHA-512 of the file, published as npm's `dist.integrity`. `None` for
    /// files published before the registry recorded it.
    pub sha512: Option<String>,
}

/// The protocol identity of `version`, when its protocol defines one.
///
/// The version row stores the spelling the publisher supplied; this key stores
/// what the protocol considers that spelling to *be*. NuGet reads `1`, `1.0.0`,
/// a zero `Revision`, case-only prerelease changes and build metadata as one
/// version; PEP 440 does the same for a leading `v`, letter case, leading
/// zeroes, the separators and alternate spellings around its pre/post/dev
/// segments and trailing `.0` release components. Cargo requires strict SemVer
/// but excludes build metadata from precedence and requirement matching.
/// Helm accepts Masterminds/semver's coerced core spellings and likewise
/// excludes build metadata from comparison.
/// npm cleans loose historical spellings and omits build metadata from the
/// `.version` its resolver consumes.
/// Composer uses its own four-component `VersionParser::normalize` grammar,
/// which also accepts a leading `v`, named stability suffixes and dev branches.
/// RubyGems compares canonical numeric/text segments and scopes that identity
/// to the gem's platform.
///
/// `None` — for a protocol with no separate identity contract, and for a
/// spelling its parser rejects — leaves the version on its exact-text
/// behavior, which is what keeps unparsable historical rows addressable.
/// `protocol_variant_key` is ignored except for composite-identity protocols;
/// today it is the RubyGems platform (`ruby`, `java`, `x86_64-linux`, ...).
pub fn protocol_version_key(
    package_type: &str,
    version: &str,
    protocol_variant_key: &str,
) -> Option<String> {
    match package_type {
        package_types::CARGO => cargo_version_key(version),
        package_types::COMPOSER => composer_version_key(version),
        package_types::HELM => helm_version_key(version),
        package_types::NPM => npm_version_key(version),
        package_types::NUGET => NuGetVersion::parse(version).map(|parsed| parsed.normalized()),
        package_types::PYPI => Pep440Version::parse(version).map(|parsed| parsed.canonical()),
        package_types::RUBYGEMS => rubygems_version_key(version, protocol_variant_key),
        _ => None,
    }
}

/// Package names the registry's own routes already spell.
///
/// `GET …/packages/{type}/list` lists a registry and `POST
/// …/packages/{type}/publish` uploads into it; npm repeats both under
/// `…/packages/npm/`. The router prefers a literal segment to `{pkg_name}`, so a
/// package published under either name could never be addressed again: its page
/// answered with the registry listing, `npm install list` received that listing
/// in place of a packument, and `npm publish` of either name was turned away
/// `405` by a route that has no `PUT` (card_1d11a4357cee). The name is refused
/// where the package would be created, with the reason, rather than accepted
/// into a row nothing can reach.
pub const RESERVED_PACKAGE_NAMES: &[&str] = &["list", "publish"];

fn refuse_reserved_package_name(package_type: &str, name: &str) -> Result<()> {
    if RESERVED_PACKAGE_NAMES.contains(&name) {
        return Err(crate::error::invalid_request(format!(
            "the package name '{name}' is reserved: `/packages/{package_type}/{name}` is the \
             registry's own endpoint, so a package of that name could not be addressed"
        )));
    }
    Ok(())
}

/// The bytes of `info`'s files that the version it names does not hold yet:
/// what publishing it would add to the repository.
///
/// A file the version already has is refused further down as a conflict, so it
/// is not charged here: near the budget, re-sending a published file answered
/// 413 for room it never needed instead of saying it was already published.
/// Read-only on purpose — a request refused by the budget must not leave a
/// registry or a package row behind.
async fn bytes_the_publish_adds(
    db: &DatabaseConnection,
    repo_id: i64,
    info: &PublishInfo,
    protocol_version_key: Option<&str>,
) -> Result<u64> {
    let held = async {
        let Some(registry) = rg_db::ops::package_registry_ops::find_by_repo_and_type(
            db,
            repo_id,
            &info.package_type,
        )
        .await?
        else {
            return Ok(Vec::new());
        };
        let packages =
            rg_db::ops::package_ops::find_every_spelling(db, &registry, &info.name).await?;
        let version = published_version(db, &packages, info, protocol_version_key).await?;
        match version {
            Some(version) => rg_db::ops::package_file_ops::list_by_version(db, version.id).await,
            None => Ok(Vec::new()),
        }
    }
    .await?;
    Ok(info
        .files
        .iter()
        .filter(|(filename, _)| {
            !held
                .iter()
                .any(|file| is_same_file(&info.package_type, &file.filename, filename))
        })
        .fold(0_u64, |total, (_, file)| total.saturating_add(file.len())))
}

/// The version `info` names, if one of `packages` has it.
///
/// A version whose protocol defines an identity is looked up by that identity,
/// not by its raw spelling.
async fn published_version(
    db: &impl ConnectionTrait,
    packages: &[rg_db::entities::package::Model],
    info: &PublishInfo,
    protocol_version_key: Option<&str>,
) -> std::result::Result<Option<rg_db::entities::package_version::Model>, sea_orm::DbErr> {
    use rg_db::ops::package_version_ops as versions;
    for package in packages {
        let found = match protocol_version_key {
            Some(key) => {
                versions::find_by_package_and_protocol_version_key(db, package.id, key).await?
            }
            None => versions::find_by_package_and_version(db, package.id, &info.version).await?,
        };
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}

/// Take every spelling of the package for the rest of `transaction`, and refuse
/// the new version if another one of them got it in the meantime.
///
/// The versions of one package are unique in the database. A package that was
/// there under several spellings before names had keys is several packages to it,
/// and one to a client.
async fn lock_every_spelling(
    transaction: &DatabaseTransaction,
    packages: &[rg_db::entities::package::Model],
    info: &PublishInfo,
    protocol_version_key: Option<&str>,
) -> Result<()> {
    // In one order, or two publications wait for each other.
    let mut ids: Vec<i64> = packages.iter().map(|package| package.id).collect();
    ids.sort_unstable();
    for id in ids {
        rg_db::ops::package_ops::lock(transaction, id).await?;
    }
    match published_version(transaction, packages, info, protocol_version_key).await? {
        Some(_) => Err(published_concurrently(info)),
        None => Ok(()),
    }
}

fn published_concurrently(info: &PublishInfo) -> anyhow::Error {
    crate::error::conflict(format!(
        "version {} of package '{}' was published concurrently",
        info.version, info.name
    ))
}

/// Whether two files of one version are the same file to the protocol. The name
/// of a crate's or a NuGet package's file carries the package's name, which
/// neither tells apart by case.
fn is_same_file(package_type: &str, one: &str, other: &str) -> bool {
    match package_type {
        package_types::CARGO | package_types::NUGET => one.to_lowercase() == other.to_lowercase(),
        _ => one == other,
    }
}

/// Publish a package version to the registry.
///
/// `limits` is the repository budget, checked once the repository is known
/// and before anything is written: the request's files share one budget, so a
/// POM, a JAR and a sources JAR are refused together rather than accepted until
/// the last one crosses the line.
///
/// The files are stored where the repository is now, and it stays there until
/// their rows are written ([`keep_storage_for_upload`]): a rename in between
/// would leave them under a name the next repository can take.
///
/// [`keep_storage_for_upload`]: crate::repo::service::keep_storage_for_upload
pub async fn publish(
    db: &DatabaseConnection,
    storage: &PackageStorage,
    repo_root: &std::path::Path,
    info: PublishInfo,
    limits: &crate::storage_quota::StorageLimits,
) -> Result<PublishResult> {
    refuse_reserved_package_name(&info.package_type, &info.name)?;
    {
        use crate::text_limits::{check, check_optional, refuse_nul, MAX_LINE_CHARS};
        check("package name", &info.name, MAX_LINE_CHARS)?;
        check("package version", &info.version, MAX_LINE_CHARS)?;
        check_optional(
            "package semantic version",
            info.semver.as_deref(),
            MAX_LINE_CHARS,
        )?;
        for (filename, _) in &info.files {
            check("package file name", filename, MAX_LINE_CHARS)?;
            refuse_nul("package file name", filename)?;
        }
        // Most of it comes out of a manifest inside the upload.
        for (field, text) in [
            ("package name", Some(&info.name)),
            ("package version", Some(&info.version)),
            ("package semantic version", info.semver.as_ref()),
            ("package metadata", info.metadata.as_ref()),
            ("package description", info.description.as_ref()),
            ("package homepage", info.homepage.as_ref()),
            ("package repository URL", info.repository_url.as_ref()),
        ] {
            refuse_nul(field, text.map_or("", String::as_str))?;
        }
    }
    if let Some(tag) = info.npm_dist_tag.as_deref() {
        if info.package_type != package_types::NPM {
            return Err(crate::error::invalid_request(
                "an npm dist-tag cannot be attached to a non-npm package",
            ));
        }
        validate_npm_dist_tag(tag)?;
    }

    // The original raw `(package_id, version)` uniqueness could not represent
    // two RubyGems builds with the same number on different platforms. The
    // replacement raw key includes this non-null variant for every row; an
    // empty variant preserves exact-text uniqueness for every other protocol.
    let protocol_variant_key = if info.package_type == package_types::RUBYGEMS {
        let metadata = info.metadata.as_deref().ok_or_else(|| {
            crate::error::invalid_request(
                "RubyGems package metadata is required to determine its platform identity",
            )
        })?;
        let platform = rubygems_platform_from_metadata(metadata).ok_or_else(|| {
            crate::error::invalid_request(
                "RubyGems package metadata does not contain a readable platform identity",
            )
        })?;
        // JSON spells a NUL `\u0000`, so the metadata passed for clean above.
        crate::text_limits::refuse_nul("gem platform", &platform)?;
        crate::text_limits::check(
            "gem platform",
            &platform,
            crate::text_limits::MAX_LINE_CHARS,
        )?;
        platform
    } else {
        String::new()
    };
    let protocol_version_key =
        protocol_version_key(&info.package_type, &info.version, &protocol_variant_key);

    // The files go where a transfer or a deletion of the repository looks for
    // them: under the name its row has.
    let place = crate::repo::service::keep_storage_for_upload(db, repo_root, info.repo_id).await?;
    let published = publish_in_place(
        db,
        storage,
        info,
        limits,
        (&place.owner, &place.name),
        protocol_version_key,
        protocol_variant_key,
    );
    place.lock.scope(published).await
}

/// The rest of [`publish`], while the repository stays at `owner` and `repo`.
async fn publish_in_place(
    db: &DatabaseConnection,
    storage: &PackageStorage,
    mut info: PublishInfo,
    limits: &crate::storage_quota::StorageLimits,
    (owner, repo): (&str, &str),
    protocol_version_key: Option<String>,
    protocol_variant_key: String,
) -> Result<PublishResult> {
    let repo_id = info.repo_id;
    if limits.repo_quota_bytes.is_some() {
        let incoming =
            bytes_the_publish_adds(db, repo_id, &info, protocol_version_key.as_deref()).await?;
        crate::storage_quota::check_room(db, repo_id, incoming, limits)
            .await
            .map_err(crate::storage_quota::QuotaError::into_service_error)?;
    }

    // 1. Find or create the package registry for this repo+type
    let registry =
        rg_db::ops::package_registry_ops::find_or_create(db, repo_id, &info.package_type).await?;

    // 2. Find or create the package. Get-or-create, not read-then-insert: two
    //    CI jobs publishing different versions of the same new package race
    //    here, and the loser must adopt the winner's row rather than fail a
    //    request that contradicts nothing.
    let pkg = rg_db::ops::package_ops::find_or_create(
        db,
        registry.id,
        info.author_id,
        &info.name,
        info.description.as_deref(),
        info.homepage.as_deref(),
        info.repository_url.as_deref(),
    )
    .await?;

    // Cargo takes the name from the index entry, so a crate cannot go on under
    // another spelling the way a NuGet or a PyPI package does.
    if info.package_type == package_types::CARGO && pkg.name != info.name {
        return Err(crate::error::conflict(format!(
            "this registry already has a crate `{}`, and cargo cannot tell `{}` from it: \
             the names differ in case only",
            pkg.name, info.name
        )));
    }

    // 3. Check if version already exists, under any spelling of the package:
    //    clients are offered the versions of all of them as one list.
    let packages = rg_db::ops::package_ops::find_every_spelling(db, &registry, &info.name).await?;
    let existing = published_version(db, &packages, &info, protocol_version_key.as_deref()).await?;
    // From here on the package has the name it was first published under.
    info.name.clone_from(&pkg.name);
    let existing_version = existing.is_some();
    let mut added_files = Vec::new();

    let version = if let Some(v) = existing {
        if protocol_version_key.is_some() && v.version != info.version {
            return Err(crate::error::conflict(format!(
                "version {} normalizes to the already-published version {} of package '{}'",
                info.version, v.version, info.name
            )));
        }
        // The version is already there, so this request is adding a file to it —
        // and the files it carries are the whole point of the request. They used
        // to be dropped on the floor here, under a `200 OK` that said nothing:
        // a version is routinely uploaded in several requests (`mvn deploy`
        // sends the POM, then the JAR, then the sources; PyPI puts an sdist
        // beside a wheel; NuGet pushes a symbols package next to the main one),
        // and every request after the first left no trace in storage or the
        // database.
        added_files =
            add_files_to_version(db, storage, &registry, &mut info, (owner, repo), &v).await?;
        v
    } else {
        // 4. Store files
        let total_size: i64 = info.files.iter().map(|(_, file)| file.len() as i64).sum();
        let mut stored_files: Vec<StoredFile> = Vec::new();

        for (filename, artifact) in std::mem::take(&mut info.files) {
            let sf = match storage
                .store_file(
                    owner,
                    repo,
                    &info.package_type,
                    &info.name,
                    &info.version,
                    &filename,
                    artifact,
                )
                .await
            {
                Ok(sf) => sf,
                Err(error) => {
                    // A publish of several files (`mvn deploy` sends the POM
                    // then the JAR, PyPI an sdist beside a wheel) that fails
                    // half-way has already written the files before this one.
                    // Nothing points at them: the version row is created below,
                    // at step 5, so retention and every listing walk past them
                    // and only `df` ever sees them again. The caller must still
                    // see the storage failure, so a failed rollback can only be
                    // reported here.
                    discard_stored_files(
                        storage,
                        &stored_files,
                        &info,
                        "storing a file failed part-way through a publish",
                    )
                    .await;
                    return Err(error);
                }
            };
            stored_files.push(sf);
        }

        // Use first file's sha256 or combine
        let combined_sha256 = stored_files
            .first()
            .map(|stored| stored.digests.sha256.clone());

        // The version row and every file row are one visibility boundary. In
        // particular, another publish must not observe the version between
        // those writes and start adding files that our rollback could remove.
        let transaction = match db.begin().await {
            Ok(transaction) => transaction,
            Err(error) => {
                discard_stored_files(
                    storage,
                    &stored_files,
                    &info,
                    "starting the package publish transaction failed",
                )
                .await;
                return Err(error.into());
            }
        };

        let taken = async {
            lock_every_spelling(
                &transaction,
                &packages,
                &info,
                protocol_version_key.as_deref(),
            )
            .await?;
            lock_for_files(&transaction, &registry, pkg.id, None, &stored_files).await
        };
        if let Err(error) = taken.await {
            rollback_publish_transaction(
                transaction,
                &info,
                "taking the package for the new files failed",
            )
            .await;
            discard_stored_files(
                storage,
                &stored_files,
                &info,
                "taking the package for the new files failed",
            )
            .await;
            return Err(error);
        }

        // 5. Create version record
        let v = match rg_db::ops::package_version_ops::create_with_protocol_identity(
            &transaction,
            pkg.id,
            &info.version,
            protocol_version_key.as_deref(),
            &protocol_variant_key,
            info.semver.as_deref(),
            info.metadata.as_deref(),
            total_size,
            combined_sha256.as_deref(),
            Some(info.author_id),
        )
        .await
        {
            Ok(version) => version,
            Err(error) => {
                let concurrent_publish =
                    matches!(error.sql_err(), Some(SqlErr::UniqueConstraintViolation(_)));
                rollback_publish_transaction(
                    transaction,
                    &info,
                    "creating the package version row failed",
                )
                .await;
                discard_stored_files(
                    storage,
                    &stored_files,
                    &info,
                    "creating the package version row failed",
                )
                .await;
                if concurrent_publish {
                    return Err(published_concurrently(&info));
                }
                return Err(error.into());
            }
        };

        // 6. Create file records
        for sf in &stored_files {
            if let Err(error) = rg_db::ops::package_file_ops::create(
                &transaction,
                v.id,
                &sf.filename,
                sf.size,
                file_digests(sf),
                &sf.storage_path,
            )
            .await
            {
                rollback_publish_transaction(
                    transaction,
                    &info,
                    "creating a package file row failed",
                )
                .await;
                discard_stored_files(
                    storage,
                    &stored_files,
                    &info,
                    "creating a package file row failed",
                )
                .await;
                return Err(error.into());
            }
        }

        // The version, its file row and the selector the client supplied are
        // one promise.  Writing the tag after commit would let a DB failure
        // return an error for a version that is nevertheless published; the
        // retry would then conflict and the requested selector would remain
        // lost.  Keep all three inside the visibility transaction.
        if let Some(tag) = info.npm_dist_tag.as_deref() {
            if let Err(error) = persist_npm_publish_dist_tag(&transaction, pkg.id, v.id, tag).await
            {
                rollback_publish_transaction(
                    transaction,
                    &info,
                    "persisting the npm dist-tag failed",
                )
                .await;
                discard_stored_files(
                    storage,
                    &stored_files,
                    &info,
                    "persisting the npm dist-tag failed",
                )
                .await;
                return Err(error);
            }
        }

        rg_db::commit_transaction(transaction, "db: commit package publish")
            .await
            .inspect_err(|error| leave_for_recovery(error, &stored_files))?;

        storage.finish_publication(&stored_files).await;

        v
    };

    // Package metadata describes the latest release, not the package's first
    // release forever. A newly created version is the latest by the registry's
    // creation-time ordering, so refresh only the fields its manifest carries.
    // Additional files uploaded into an older existing version must not roll
    // newer metadata back, and absent fields must not erase prior values.
    if !existing_version {
        rg_db::ops::package_ops::update_metadata(
            db,
            pkg.id,
            info.description.as_deref(),
            info.homepage.as_deref(),
            info.repository_url.as_deref(),
        )
        .await?;
    }

    Ok(PublishResult {
        package_id: version.package_id,
        version_id: version.id,
        existing: existing_version,
        repository: format!("{owner}/{repo}"),
        added_files,
    })
}

/// The digests of a freshly stored file, in the shape the DB layer records.
///
/// Every one of them is written at publish: a metadata route can then answer
/// with the digest its protocol names instead of passing off the one column
/// that happened to exist.
fn file_digests(stored: &StoredFile) -> rg_db::ops::package_file_ops::FileDigests<'_> {
    rg_db::ops::package_file_ops::FileDigests {
        sha256: Some(&stored.digests.sha256),
        sha1: Some(&stored.digests.sha1),
        sha512: Some(&stored.digests.sha512),
    }
}

/// Reject only selector spellings the protocol cannot address safely. npm's
/// own CLI performs the richer npm-semver validation before sending a request;
/// this server-side boundary still prevents empty/path-like/control names and
/// the SemVer ranges Rust can recognize from entering the shared namespace.
pub fn validate_npm_dist_tag(tag: &str) -> Result<()> {
    if tag.is_empty()
        || tag.len() > 255
        || tag.trim() != tag
        || tag == "_etag"
        || matches!(tag, "." | "..")
        || tag.contains(['/', '\\'])
        || tag.chars().any(char::is_control)
    {
        return Err(crate::error::invalid_request("invalid npm dist-tag name"));
    }
    if semver::VersionReq::parse(tag).is_ok() {
        return Err(crate::error::invalid_request(
            "npm dist-tag name must not be a valid SemVer range",
        ));
    }
    Ok(())
}

/// Turn a legacy package's derived `latest` into an explicit tag exactly once.
///
/// `skip_version_id` is the version being published in the same transaction.
/// A first `--tag beta` publish must preserve the `latest` the client could read
/// immediately before this request, not manufacture `latest=beta` from the new
/// row that has not crossed the transaction boundary yet.
async fn initialize_npm_dist_tags(
    db: &impl ConnectionTrait,
    package_id: i64,
    skip_version_id: Option<i64>,
) -> Result<()> {
    let token = uuid::Uuid::new_v4().to_string();
    if !rg_db::ops::npm_dist_tag_ops::ensure_initialized(db, package_id, &token).await? {
        return Ok(());
    }

    let versions = rg_db::ops::package_version_ops::list_by_package(db, package_id).await?;
    let legacy_latest = crate::package_registry::adapters::npm::latest_live_semver(
        versions
            .iter()
            .filter(|version| Some(version.id) != skip_version_id)
            .map(|version| (version.version.as_str(), version.is_yanked)),
    );
    if let Some(legacy_latest) = legacy_latest {
        let version_id = versions
            .iter()
            .find(|version| version.version == legacy_latest)
            .map(|version| version.id)
            .ok_or_else(|| anyhow::anyhow!("selected legacy npm latest version disappeared"))?;
        rg_db::ops::npm_dist_tag_ops::upsert(db, package_id, "latest", version_id).await?;
    }
    Ok(())
}

async fn persist_npm_publish_dist_tag(
    db: &impl ConnectionTrait,
    package_id: i64,
    version_id: i64,
    tag: &str,
) -> Result<()> {
    initialize_npm_dist_tags(db, package_id, Some(version_id)).await?;
    rg_db::ops::npm_dist_tag_ops::upsert(db, package_id, tag, version_id).await?;
    Ok(())
}

/// Roll back DB work that has not crossed the transaction boundary yet.
async fn rollback_publish_transaction(
    transaction: DatabaseTransaction,
    info: &PublishInfo,
    reason: &'static str,
) {
    if let Err(cleanup_error) = transaction.rollback().await {
        tracing::warn!(
            repo_id = info.repo_id,
            package_type = %info.package_type,
            name = %info.name,
            version = %info.version,
            reason,
            error = %format!("{cleanup_error:#}"),
            "package publish DB transaction could not be rolled back"
        );
    }
}

/// The files of a publish whose `COMMIT` failed stay, each with the journal entry
/// that finds out whether a row names it: they may be all that a version which
/// was published after all has.
fn leave_for_recovery(error: &anyhow::Error, files: &[StoredFile]) {
    for file in files {
        crate::deletion_recovery::left_for_recovery(error, "package file", &file.publication_id);
    }
}

/// Delete only the request-private objects returned by `store_file`.
async fn discard_stored_files(
    storage: &PackageStorage,
    stored_files: &[StoredFile],
    info: &PublishInfo,
    reason: &'static str,
) {
    for file in stored_files {
        if let Err(cleanup_error) = storage.discard_uncommitted_file(file).await {
            tracing::warn!(
                repo_id = info.repo_id,
                package_type = %info.package_type,
                name = %info.name,
                version = %info.version,
                filename = %file.filename,
                storage_path = %file.storage_path,
                reason,
                error = %format!("{cleanup_error:#}"),
                "orphaned package file: publish failed and deleting this request's stored object failed too"
            );
        }
    }
}

/// Add the files of a publish request to a version that already exists.
///
/// A filename the version already holds is refused with a [`conflict`] rather
/// than overwritten: a published artifact is what everyone who resolved that
/// name already got, and swapping its bytes underneath them is the one thing a
/// registry must not do. The check is on the filename alone, so re-sending a
/// byte-identical file is refused too — the request is still asking to replace
/// something, and answering "already published" is honest where a silent 200
/// was not.
///
/// The read below is only a cheap early answer. The database's
/// `UNIQUE(version_id, filename)` index is the concurrency boundary: file rows
/// and the corresponding size increase commit together, while the losing
/// request deletes only its request-private blobs.
///
/// Answers with the files it committed, so the caller can journal who put
/// them there: nothing in the version or file rows says.
async fn add_files_to_version(
    db: &DatabaseConnection,
    storage: &PackageStorage,
    registry: &rg_db::entities::package_registry::Model,
    info: &mut PublishInfo,
    (owner, repo): (&str, &str),
    version: &rg_db::entities::package_version::Model,
) -> Result<Vec<AddedFile>> {
    let published = rg_db::ops::package_file_ops::list_by_version(db, version.id).await?;
    for (filename, _) in &info.files {
        if published
            .iter()
            .any(|f| is_same_file(&info.package_type, &f.filename, filename))
        {
            return Err(crate::error::conflict(format!(
                "file '{}' is already published in version {} of package '{}'",
                filename, info.version, info.name
            )));
        }
    }

    let mut stored_files: Vec<StoredFile> = Vec::new();

    for (filename, artifact) in std::mem::take(&mut info.files) {
        let stored = match storage
            .store_file(
                owner,
                repo,
                &info.package_type,
                &info.name,
                &info.version,
                &filename,
                artifact,
            )
            .await
        {
            Ok(stored) => stored,
            Err(error) => {
                discard_stored_files(
                    storage,
                    &stored_files,
                    info,
                    "storing a file failed while adding to an existing package version",
                )
                .await;
                return Err(error);
            }
        };
        stored_files.push(stored);
    }

    let transaction = match db.begin().await {
        Ok(transaction) => transaction,
        Err(error) => {
            discard_stored_files(
                storage,
                &stored_files,
                info,
                "starting the existing-version publish transaction failed",
            )
            .await;
            return Err(error.into());
        }
    };

    let locked = lock_for_files(
        &transaction,
        registry,
        version.package_id,
        Some(version.id),
        &stored_files,
    )
    .await;
    if let Err(error) = locked {
        let stage = "taking the package for the new files failed";
        rollback_publish_transaction(transaction, info, stage).await;
        discard_stored_files(storage, &stored_files, info, stage).await;
        return Err(error);
    }

    for stored in &stored_files {
        if let Err(error) = rg_db::ops::package_file_ops::create(
            &transaction,
            version.id,
            &stored.filename,
            stored.size,
            file_digests(stored),
            &stored.storage_path,
        )
        .await
        {
            let filename_conflict =
                matches!(error.sql_err(), Some(SqlErr::UniqueConstraintViolation(_)));
            rollback_publish_transaction(
                transaction,
                info,
                "creating a package file row for an existing version failed",
            )
            .await;
            discard_stored_files(
                storage,
                &stored_files,
                info,
                "creating a package file row for an existing version failed",
            )
            .await;
            if filename_conflict {
                return Err(crate::error::conflict(format!(
                    "file '{}' was published concurrently in version {} of package '{}'",
                    stored.filename, info.version, info.name
                )));
            }
            return Err(error.into());
        }
    }

    let added_size: i64 = stored_files.iter().map(|file| file.size).sum();
    if let Err(error) =
        rg_db::ops::package_version_ops::add_size(&transaction, version.id, added_size).await
    {
        rollback_publish_transaction(
            transaction,
            info,
            "updating package version size after adding files failed",
        )
        .await;
        discard_stored_files(
            storage,
            &stored_files,
            info,
            "updating package version size after adding files failed",
        )
        .await;
        return Err(error.into());
    }

    rg_db::commit_transaction(transaction, "db: commit files of a published version")
        .await
        .inspect_err(|error| leave_for_recovery(error, &stored_files))?;

    storage.finish_publication(&stored_files).await;

    Ok(stored_files
        .into_iter()
        .map(|stored| AddedFile {
            filename: stored.filename,
            sha256: stored.digests.sha256,
        })
        .collect())
}

/// Take the package row for a publish, and refuse a gem whose file name
/// another build of the registry has.
///
/// `gem` makes the name out of the gem's, the number and the platform and asks
/// for nothing else, so of two builds that come out as `foo-1.0.0-java.gem` one
/// could not be had at all. `version` is the one the files are for, when it is
/// published already.
///
/// The row keeps out a second publish of the same package only. Two packages
/// can share a file name as well (`a-1` in `2`, and `a` in `1-2`), and if both
/// come at once the download refuses the name instead.
async fn lock_for_files(
    transaction: &sea_orm::DatabaseTransaction,
    registry: &rg_db::entities::package_registry::Model,
    package_id: i64,
    version: Option<i64>,
    files: &[StoredFile],
) -> Result<()> {
    rg_db::ops::package_ops::lock(transaction, package_id).await?;
    if registry.package_type != package_types::RUBYGEMS {
        return Ok(());
    }
    for StoredFile { filename, .. } in files {
        if !filename.ends_with(".gem") {
            continue;
        }
        let holders =
            rg_db::ops::package_file_ops::versions_holding(transaction, registry.id, filename)
                .await?;
        if let Some(other) = holders.iter().find(|other| Some(other.id) != version) {
            return Err(crate::error::conflict(format!(
                "file '{filename}' is already published, by version {} for {}: gem finds a file \
                 by its name alone, so no other version can have one of the same name",
                other.version, other.protocol_variant_key
            )));
        }
    }
    Ok(())
}

/// List all packages for a repository and package type.
pub async fn list_packages(
    db: &DatabaseConnection,
    owner: &str,
    repo: &str,
    package_type: &str,
) -> Result<Vec<PackageSummary>> {
    Ok(list_package_selections(
        db,
        owner,
        repo,
        package_type,
        crate::package_registry::adapters::nuget::NuGetVersionFilter::PACKAGE_SUMMARY,
        false,
    )
    .await?
    .into_iter()
    .map(|selection| selection.summary)
    .collect())
}

/// List packages discoverable through NuGet SearchQueryService and
/// SearchAutocompleteService capability filters.
pub async fn list_nuget_search_packages(
    db: &DatabaseConnection,
    owner: &str,
    repo: &str,
    include_prerelease: bool,
    semver_level: Option<&str>,
) -> Result<Vec<NuGetSearchPackage>> {
    let packages = list_package_selections(
        db,
        owner,
        repo,
        package_types::NUGET,
        crate::package_registry::adapters::nuget::NuGetVersionFilter::search(
            include_prerelease,
            semver_level,
        ),
        true,
    )
    .await?;
    Ok(packages
        .into_iter()
        .filter(|selection| selection.summary.latest_version.is_some())
        .map(|selection| NuGetSearchPackage {
            summary: selection.summary,
            versions: selection.nuget_versions,
        })
        .collect())
}

async fn list_package_selections(
    db: &DatabaseConnection,
    owner: &str,
    repo: &str,
    package_type: &str,
    nuget_filter: crate::package_registry::adapters::nuget::NuGetVersionFilter,
    collect_nuget_versions: bool,
) -> Result<Vec<PackageSelection>> {
    let repo_model = crate::repo::service::find_repo_by_owner_name(db, owner, repo)
        .await?
        .ok_or_else(|| not_found("repository"))?;

    let registry =
        rg_db::ops::package_registry_ops::find_by_repo_and_type(db, repo_model.id, package_type)
            .await?
            .ok_or_else(|| not_found("package registry"))?;

    let packages = rg_db::ops::package_ops::list_by_registry(db, registry.id).await?;
    let mut selections = Vec::new();

    // A search is about packages as clients tell them apart; the package list
    // shows every row there is.
    let groups = if collect_nuget_versions {
        by_identity(package_type, packages)
    } else {
        packages.into_iter().map(|package| vec![package]).collect()
    };
    for group in groups {
        let pkg = group[0].clone();
        let download_count: i64 = group.iter().map(|package| package.download_count).sum();
        let versions = newest_first(versions_of_each(db, package_type, group).await?);
        let nuget_rows = if package_type == package_types::NUGET {
            nuget_version_rows(&pkg.name, &versions, nuget_filter)?
        } else {
            Vec::new()
        };
        let latest = match package_type {
            package_types::NPM => crate::package_registry::adapters::npm::latest_live_semver(
                versions
                    .iter()
                    .map(|version| (version.version.as_str(), version.is_yanked)),
            ),
            package_types::NUGET => crate::package_registry::adapters::nuget::latest_live_nuget(
                nuget_rows.iter().copied(),
                nuget_filter,
            ),
            _ => versions
                .iter()
                .find(|version| is_install_candidate(version.is_yanked))
                .map(|version| version.version.as_str()),
        }
        .map(str::to_string);
        let mut nuget_versions = if collect_nuget_versions {
            versions
                .iter()
                .zip(&nuget_rows)
                .filter_map(|(version, row)| {
                    nuget_filter.candidate(*row).map(|parsed| {
                        (
                            parsed,
                            crate::package_registry::adapters::nuget::NuGetSearchVersion {
                                version: version.version.clone(),
                                downloads: version.download_count,
                            },
                        )
                    })
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        nuget_versions.sort_by(|(left, _), (right, _)| left.cmp(right));
        let nuget_versions = nuget_versions
            .into_iter()
            .map(|(_, version)| version)
            .collect();
        let count = versions.len() as i64;

        selections.push(PackageSelection {
            summary: PackageSummary {
                id: pkg.id,
                name: pkg.name.clone(),
                description: pkg.description.clone(),
                homepage: pkg.homepage.clone(),
                version_count: count,
                latest_version: latest,
                download_count,
                keywords: None, // package DB table doesn't store keywords; extracted from versions
            },
            nuget_versions,
        });
    }

    Ok(selections)
}

/// One package's stored versions, in the terms the NuGet capability filter
/// decides on.
///
/// The dependency graph is read back out of the stored protocol metadata only
/// when the requesting client's SemVer level can actually turn on it — a client
/// that already opted into SemVer 2 sees every version regardless, so its
/// request neither pays for the decode nor fails on a row it did not need.
///
/// The read is fail-loud where it happens: a version whose stored metadata
/// cannot be parsed must not be silently classified as SemVer 1 and then
/// advertised to the one client that cannot resolve it.
///
/// Returns exactly one row per input version, in the input order — the caller
/// zips the two together to pair a row with its download count.
fn nuget_version_rows<'a>(
    package_name: &str,
    versions: &'a [rg_db::entities::package_version::Model],
    filter: crate::package_registry::adapters::nuget::NuGetVersionFilter,
) -> Result<Vec<crate::package_registry::adapters::nuget::NuGetVersionRow<'a>>> {
    use crate::package_registry::adapters::nuget;

    if !filter.negotiates_semver_level() {
        return Ok(versions
            .iter()
            .map(|version| {
                nuget::NuGetVersionRow::spelling_only(&version.version, version.is_yanked)
            })
            .collect());
    }

    versions
        .iter()
        .map(|version| {
            Ok(nuget::NuGetVersionRow {
                version: &version.version,
                is_yanked: version.is_yanked,
                dependencies_require_semver2: nuget::stored_dependencies_require_semver2(
                    package_name,
                    &version.version,
                    version.metadata.as_deref(),
                )?,
            })
        })
        .collect()
}

/// The packages that are `name` to the clients of a registry, the one a request
/// for `name` is about first. Never empty.
///
/// More than one only for a name a registry has had in several spellings since
/// before the database refused the second; see
/// [`find_every_spelling`](rg_db::ops::package_ops::find_every_spelling).
pub(super) async fn packages_named(
    db: &DatabaseConnection,
    owner: &str,
    repo: &str,
    package_type: &str,
    name: &str,
) -> Result<Vec<rg_db::entities::package::Model>> {
    let repo_id = repository_id(db, owner, repo).await?;
    packages_of_repository(db, repo_id, package_type, name).await
}

/// [`packages_named`], for a repository that is found already.
pub(super) async fn packages_of_repository(
    db: &DatabaseConnection,
    repo_id: i64,
    package_type: &str,
    name: &str,
) -> Result<Vec<rg_db::entities::package::Model>> {
    let registry =
        rg_db::ops::package_registry_ops::find_by_repo_and_type(db, repo_id, package_type)
            .await?
            .ok_or_else(|| not_found("package registry"))?;

    let packages = rg_db::ops::package_ops::find_every_spelling(db, &registry, name).await?;
    if packages.is_empty() {
        return Err(not_found("package"));
    }
    Ok(packages)
}

/// `packages` with the spellings of one name put together, the one that takes
/// new releases first.
fn by_identity(
    package_type: &str,
    packages: Vec<rg_db::entities::package::Model>,
) -> Vec<Vec<rg_db::entities::package::Model>> {
    let mut group_of: HashMap<String, usize> = HashMap::new();
    let mut groups: Vec<Vec<rg_db::entities::package::Model>> = Vec::new();
    for package in packages {
        let key = rg_db::package_name_key::package_name_key(package_type, &package.name);
        let group = *group_of.entry(key).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[group].push(package);
    }
    for group in &mut groups {
        group.sort_by_key(|package| (package.protocol_name_key.is_none(), package.id));
    }
    groups
}

/// A package and versions published into it.
type Published = (
    rg_db::entities::package::Model,
    Vec<rg_db::entities::package_version::Model>,
);

/// The versions each of `packages`, spellings of one name, has to offer.
///
/// Two of them may have published the same version. A client can be given one,
/// and it is the one of the earlier package.
async fn versions_of_each(
    db: &DatabaseConnection,
    package_type: &str,
    packages: Vec<rg_db::entities::package::Model>,
) -> Result<Vec<Published>> {
    let identity = |version: &rg_db::entities::package_version::Model| {
        protocol_version_key(
            package_type,
            &version.version,
            &version.protocol_variant_key,
        )
        .unwrap_or_else(|| version.version.clone())
    };
    let mut offered = std::collections::HashSet::new();
    let mut found = Vec::new();
    for package in packages {
        let mut versions = rg_db::ops::package_version_ops::list_by_package(db, package.id).await?;
        versions.retain(|version| !offered.contains(&identity(version)));
        offered.extend(versions.iter().map(identity));
        found.push((package, versions));
    }
    Ok(found)
}

/// The versions of several packages in the order one package lists its own.
fn newest_first(packages: Vec<Published>) -> Vec<rg_db::entities::package_version::Model> {
    let mut versions: Vec<_> = packages
        .into_iter()
        .flat_map(|(_, versions)| versions)
        .collect();
    versions.sort_by_key(|version| std::cmp::Reverse((version.created_at, version.id)));
    versions
}

/// Get a package by name: the package itself with the versions published into
/// it, each of which can be deleted under this name.
pub async fn get_package(
    db: &DatabaseConnection,
    owner: &str,
    repo: &str,
    package_type: &str,
    name: &str,
) -> Result<crate::package_registry::PackageDetail> {
    let pkg = packages_named(db, owner, repo, package_type, name)
        .await?
        .swap_remove(0);

    let versions = rg_db::ops::package_version_ops::list_by_package(db, pkg.id).await?;
    let version_details: Vec<VersionDetail> = futures_for_versions(db, versions).await?;

    Ok(crate::package_registry::PackageDetail {
        id: pkg.id,
        name: pkg.name,
        description: pkg.description,
        homepage: pkg.homepage,
        repository_url: pkg.repository_url,
        download_count: pkg.download_count,
        versions: version_details,
    })
}

/// The versions a client asking for `name` is offered.
pub async fn list_versions(
    db: &DatabaseConnection,
    owner: &str,
    repo: &str,
    package_type: &str,
    name: &str,
) -> Result<Vec<VersionDetail>> {
    Ok(list_versions_with_name(db, owner, repo, package_type, name)
        .await?
        .1)
}

/// [`list_versions`], and the name the package was published under.
pub async fn list_versions_with_name(
    db: &DatabaseConnection,
    owner: &str,
    repo: &str,
    package_type: &str,
    name: &str,
) -> Result<(String, Vec<VersionDetail>)> {
    let repo_id = repository_id(db, owner, repo).await?;
    list_versions_of_repository(db, repo_id, package_type, name).await
}

/// [`list_versions_with_name`], for a repository that is found already.
pub async fn list_versions_of_repository(
    db: &DatabaseConnection,
    repo_id: i64,
    package_type: &str,
    name: &str,
) -> Result<(String, Vec<VersionDetail>)> {
    let packages = packages_of_repository(db, repo_id, package_type, name).await?;
    let published_as = packages[0].name.clone();
    let versions = newest_first(versions_of_each(db, package_type, packages).await?);
    Ok((published_as, futures_for_versions(db, versions).await?))
}

/// The crates at an index path, each with its versions.
///
/// Cargo spells the path in lower case and learns the crate's real name from
/// the entry, so the name it asks for is not always the one it means. Crates
/// that differ in case only have been refused since they were found to share a
/// path; those from before share it still, each entry under its crate's name.
pub async fn list_crate_versions(
    db: &DatabaseConnection,
    owner: &str,
    repo: &str,
    name: &str,
) -> Result<Vec<(String, Vec<VersionDetail>)>> {
    let packages = packages_named(db, owner, repo, package_types::CARGO, name).await?;
    let mut crates = Vec::new();
    for (package, versions) in versions_of_each(db, package_types::CARGO, packages).await? {
        crates.push((package.name, futures_for_versions(db, versions).await?));
    }
    Ok(crates)
}

/// The repository a request that only reads names, which is whichever has the
/// name now. A request that changes something was let in to one repository, and
/// passes its id: a name can be another repository's by the time it is looked up.
async fn repository_id(db: &DatabaseConnection, owner: &str, repo: &str) -> Result<i64> {
    Ok(
        crate::repo::service::find_repo_by_owner_name(db, owner, repo)
            .await?
            .ok_or_else(|| not_found("repository"))?
            .id,
    )
}

async fn resolve_npm_package(
    db: &DatabaseConnection,
    repo_id: i64,
    name: &str,
) -> Result<rg_db::entities::package::Model> {
    let registry =
        rg_db::ops::package_registry_ops::find_by_repo_and_type(db, repo_id, package_types::NPM)
            .await?
            .ok_or_else(|| not_found("package registry"))?;
    rg_db::ops::package_ops::find_by_registry_and_name(db, registry.id, name)
        .await?
        .ok_or_else(|| not_found("package"))
}

/// Read the package's canonical npm tag map. Packages that predate persisted
/// tags retain their historical derived `latest` until the first tag mutation
/// atomically materializes it.
pub async fn list_npm_dist_tags(
    db: &DatabaseConnection,
    owner: &str,
    repo: &str,
    name: &str,
) -> Result<std::collections::BTreeMap<String, String>> {
    let repo_id = repository_id(db, owner, repo).await?;
    let package = resolve_npm_package(db, repo_id, name).await?;
    npm_dist_tags(db, package.id).await
}

pub(super) async fn npm_dist_tags(
    db: &impl ConnectionTrait,
    package_id: i64,
) -> Result<std::collections::BTreeMap<String, String>> {
    if !rg_db::ops::npm_dist_tag_ops::is_initialized(db, package_id).await? {
        let versions = rg_db::ops::package_version_ops::list_by_package(db, package_id).await?;
        let latest = crate::package_registry::adapters::npm::latest_live_semver(
            versions
                .iter()
                .map(|version| (version.version.as_str(), version.is_yanked)),
        );
        return Ok(latest
            .map(|version| [("latest".to_string(), version.to_string())].into())
            .unwrap_or_default());
    }

    let mut tags = std::collections::BTreeMap::new();
    for (tag, version) in rg_db::ops::npm_dist_tag_ops::list_by_package(db, package_id).await? {
        // npm has no yanked marker in either the tag listing or the packument.
        // Advertising a tag to a version we omit from `versions` makes the
        // selector resolve to a document entry that does not exist.
        if is_install_candidate(version.is_yanked) {
            tags.insert(tag, version.version);
        }
    }
    Ok(tags)
}

/// Set or move a dist-tag of a package of repository `repo_id` to an existing
/// live npm version.
pub async fn set_npm_dist_tag(
    db: &DatabaseConnection,
    repo_id: i64,
    name: &str,
    tag: &str,
    version: &str,
) -> Result<()> {
    validate_npm_dist_tag(tag)?;
    let package = resolve_npm_package(db, repo_id, name).await?;
    rg_db::contention::retry_transaction("set npm dist-tag", || async {
        let transaction = db.begin().await?;
        rg_db::ops::package_ops::lock(&transaction, package.id).await?;
        move_npm_dist_tag(&transaction, package.id, tag, version).await?;
        transaction.commit().await?;
        Ok(())
    })
    .await
}

/// [`set_npm_dist_tag`] in the transaction of a caller that has locked the
/// package and checked the tag.
pub(super) async fn move_npm_dist_tag(
    transaction: &DatabaseTransaction,
    package_id: i64,
    tag: &str,
    version: &str,
) -> Result<()> {
    let version = rg_db::ops::package_version_ops::find_by_package_and_version(
        transaction,
        package_id,
        version,
    )
    .await?
    .filter(|version| is_install_candidate(version.is_yanked))
    .ok_or_else(|| not_found("package version"))?;

    initialize_npm_dist_tags(transaction, package_id, None).await?;
    rg_db::ops::npm_dist_tag_ops::upsert(transaction, package_id, tag, version.id).await?;
    Ok(())
}

/// Remove a dist-tag while keeping the initialized empty set distinguishable
/// from a legacy package whose `latest` still needs compatibility derivation.
pub async fn remove_npm_dist_tag(
    db: &DatabaseConnection,
    repo_id: i64,
    name: &str,
    tag: &str,
) -> Result<()> {
    validate_npm_dist_tag(tag)?;
    let package = resolve_npm_package(db, repo_id, name).await?;
    rg_db::contention::retry_transaction("remove npm dist-tag", || async {
        let transaction = db.begin().await?;
        rg_db::ops::package_ops::lock(&transaction, package.id).await?;
        initialize_npm_dist_tags(&transaction, package.id, None).await?;
        if !rg_db::ops::npm_dist_tag_ops::delete(&transaction, package.id, tag).await? {
            return Err(not_found("npm dist-tag"));
        }
        transaction.commit().await?;
        Ok(())
    })
    .await
}

/// Get a specific version.
pub async fn get_version(
    db: &DatabaseConnection,
    owner: &str,
    repo: &str,
    package_type: &str,
    name: &str,
    address: VersionAddress<'_>,
) -> Result<VersionDetail> {
    let repo_id = repository_id(db, owner, repo).await?;
    let version = addressed_version(db, repo_id, package_type, name, address).await?;
    let files = rg_db::ops::package_file_ops::list_by_version(db, version.id).await?;
    let version_id = if package_type == package_types::RUBYGEMS {
        let builds =
            rg_db::ops::package_version_ops::list_by_package(db, version.package_id).await?;
        builds
            .iter()
            .zip(shared_ref_ids(&builds))
            .find(|(build, _)| build.id == version.id)
            .and_then(|(_, id)| id)
    } else {
        None
    };
    Ok(VersionDetail::from_rows(version, version_id, files))
}

/// The row of the version a request that does not destroy it means.
async fn addressed_version(
    db: &DatabaseConnection,
    repo_id: i64,
    package_type: &str,
    name: &str,
    address: VersionAddress<'_>,
) -> Result<rg_db::entities::package_version::Model> {
    let packages = packages_of_repository(db, repo_id, package_type, name).await?;
    let mut rows = version_rows(db, package_type, &packages, address).await?;
    // Of two spellings of the package that both have the version, the first.
    if let Some(first) = rows.first().map(|row| row.package_id) {
        rows.retain(|row| row.package_id == first);
    }
    // Reading a number that only one native build carries shows that build:
    // nothing is lost by it, and that is how such a gem was always addressed.
    match pick_version(rows, address)? {
        Picked::Addressed(version) | Picked::OnlyBuild(version) => Ok(version),
    }
}

/// Every stored version of `packages` that `address` could mean.
///
/// One row in a package whose protocol has unique version text. For a gem, the
/// builds of the number itself and the build of every `{number}-{platform}`
/// split of the address: both halves may contain a dash, so all splits are
/// candidates and [`pick_version`] keeps the one that spells the address back.
async fn version_rows(
    db: &DatabaseConnection,
    package_type: &str,
    packages: &[rg_db::entities::package::Model],
    address: VersionAddress<'_>,
) -> Result<Vec<rg_db::entities::package_version::Model>> {
    use rg_db::ops::package_version_ops as versions;
    let written = address.written;
    let mut rows = Vec::new();
    for package in packages {
        if package_type != package_types::RUBYGEMS {
            rows.extend(versions::find_by_package_and_version(db, package.id, written).await?);
            continue;
        }
        let numbers = std::iter::once(written)
            .chain(written.match_indices('-').map(|(dash, _)| &written[..dash]))
            .filter(|number| !number.is_empty() && number.len() <= MAX_VERSION_LEN)
            .map(str::to_string)
            .collect();
        rows.extend(versions::list_by_package_and_versions(db, package.id, numbers).await?);
    }
    if address.id.is_some() {
        rows.retain(|row| is_addressed(row, address));
    }
    Ok(rows)
}

/// The longest version text the schema can hold.
const MAX_VERSION_LEN: usize = 255;

/// How an address found its version.
#[derive(Debug)]
enum Picked {
    /// The address is this version's own.
    Addressed(rg_db::entities::package_version::Model),
    /// The address is a bare number no pure-Ruby build carries, and exactly one
    /// native build does. Good enough to read; never to destroy.
    OnlyBuild(rg_db::entities::package_version::Model),
}

/// The one version `address` means, or a refusal that says how to name one.
fn pick_version(
    rows: Vec<rg_db::entities::package_version::Model>,
    address: VersionAddress<'_>,
) -> Result<Picked> {
    let (mut addressed, rest): (Vec<_>, Vec<_>) =
        rows.into_iter().partition(|row| is_addressed(row, address));
    if addressed.len() > 1 {
        return Err(shared_address(address.written, &addressed));
    }
    if let Some(version) = addressed.pop() {
        return Ok(Picked::Addressed(version));
    }

    let mut builds: Vec<_> = rest
        .into_iter()
        .filter(|row| has_the_number(row, address))
        .collect();
    if builds.len() > 1 {
        return Err(ambiguous_version(address.written, &builds));
    }
    builds
        .pop()
        .map(Picked::OnlyBuild)
        .ok_or_else(|| not_found("package version"))
}

/// Whether `address` is one of this version's.
///
/// With an id the bare number of a native build is as good as its full
/// spelling: there is nothing left to guess.
fn is_addressed(
    version: &rg_db::entities::package_version::Model,
    address: VersionAddress<'_>,
) -> bool {
    let written = short_ref(version) == address.written || explicit_ref(version) == address.written;
    match address.id {
        Some(id) => id == version.id && (written || version.version == address.written),
        None => written,
    }
}

/// Whether `address` is this version's number and says nothing else.
fn has_the_number(
    version: &rg_db::entities::package_version::Model,
    address: VersionAddress<'_>,
) -> bool {
    address.id.is_none() && version.version == address.written
}

/// The address that names a build's platform even when it is `ruby`.
///
/// Accepted beside [`short_ref`], so that `1.0.0-ruby` works like the address of
/// every other platform.
fn explicit_ref(version: &rg_db::entities::package_version::Model) -> String {
    match version.protocol_variant_key.as_str() {
        "" => version.version.clone(),
        platform => format!("{}-{platform}", version.version),
    }
}

fn ambiguous_version(
    address: &str,
    builds: &[rg_db::entities::package_version::Model],
) -> anyhow::Error {
    let mut addresses: Vec<String> = builds.iter().map(explicit_ref).collect();
    addresses.sort_unstable();
    crate::error::conflict(format!(
        "version {address} is published for several platforms or only for a native one; name \
         the build: {}",
        addresses.join(", ")
    ))
}

/// The refusal of an address that is several builds' own.
fn shared_address(
    address: &str,
    builds: &[rg_db::entities::package_version::Model],
) -> anyhow::Error {
    let addresses: Vec<String> = builds
        .iter()
        .map(|build| {
            format!(
                "{} ({} for {})",
                build.id, build.version, build.protocol_variant_key
            )
        })
        .collect();
    crate::error::conflict(format!(
        "{address} is the address of several builds; add ?version_id= with the id of the \
         one you mean: {}",
        addresses.join(", ")
    ))
}

/// One stored package file.
pub struct DownloadedFile {
    pub source: PackageFileSource,
    pub content_type: String,
    pub size: i64,
    /// The digest recorded at publish, or `None` for a legacy row that carries
    /// no recorded hash. Served on to the client as
    /// `X-Checksum-Sha256`.
    pub sha256: Option<String>,
}

async fn hash_package_file(path: &std::path::Path) -> std::io::Result<String> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 128 * 1024];
    loop {
        let read = file.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Find a file of a version for a download, and count the download. Its bytes are
/// not compared with [`DownloadedFile::sha256`]: whoever sends them does that on
/// the way, without reading the file twice.
#[allow(clippy::too_many_arguments)]
pub async fn find_file(
    db: &DatabaseConnection,
    storage: &PackageStorage,
    owner: &str,
    repo: &str,
    package_type: &str,
    name: &str,
    address: VersionAddress<'_>,
    filename: &str,
) -> Result<DownloadedFile> {
    let (file, version) = locate_file(
        db,
        storage,
        owner,
        repo,
        package_type,
        name,
        address,
        filename,
    )
    .await?;
    count_download(db, &version, name, address).await;
    Ok(file)
}

/// [`find_file`], with the bytes checked before they are handed over: for a
/// caller that reads them itself.
#[allow(clippy::too_many_arguments)]
pub async fn download_file(
    db: &DatabaseConnection,
    storage: &PackageStorage,
    owner: &str,
    repo: &str,
    package_type: &str,
    name: &str,
    address: VersionAddress<'_>,
    filename: &str,
) -> Result<DownloadedFile> {
    let (file, version) = locate_file(
        db,
        storage,
        owner,
        repo,
        package_type,
        name,
        address,
        filename,
    )
    .await?;

    // Integrity check: the stored bytes must still hash to the digest recorded
    // at publish. This is the same digest the server hands clients as the
    // install checksum in the npm / PyPI / RubyGems / Helm indexes, so a package
    // served without checking it is a package the server vouches for and has not
    // looked at. Skipping the check does not make the mismatch go away — it moves
    // it to the client, where storage rot surfaces as `npm ERR! EINTEGRITY` and
    // reads as a broken registry or a broken client, with nothing on this side to
    // say otherwise (card_51c3ddd4c3e0).
    //
    // Legacy rows written before digest tracking carry no hash and are served
    // without this guard, exactly as `release::service::download_asset` does.
    if let Some(expected) = file.sha256.as_deref() {
        let actual = match &file.source {
            PackageFileSource::LocalFile { path, .. } => hash_package_file(path)
                .await
                .with_context(|| format!("failed to hash package file {}", path.display()))?,
            PackageFileSource::Buffered(data) => hex::encode(Sha256::digest(data)),
        };
        if actual != expected {
            // Logged as well as returned: the client learns its download failed,
            // but only the operator can act on "the bytes under this key are not
            // the bytes that were published".
            tracing::error!(
                owner = %owner,
                repo = %repo,
                name = %name,
                version = %address,
                filename = %filename,
                expected_sha256 = %expected,
                actual_sha256 = %actual,
                "stored package file does not match its recorded digest — refusing to serve it"
            );
            anyhow::bail!(
                "package file integrity check failed: expected sha256 {expected}, got {actual}"
            );
        }
    }

    count_download(db, &version, name, address).await;
    Ok(file)
}

/// Where a file of a version lies, and the version.
#[allow(clippy::too_many_arguments)]
async fn locate_file(
    db: &DatabaseConnection,
    storage: &PackageStorage,
    owner: &str,
    repo: &str,
    package_type: &str,
    name: &str,
    address: VersionAddress<'_>,
    filename: &str,
) -> Result<(DownloadedFile, rg_db::entities::package_version::Model)> {
    // The file name settles which build of a gem is meant where the version
    // cannot: links handed out before builds had addresses of their own say
    // `1.0.0/foo-1.0.0-x86_64-linux.gem`, and they are still right.
    let packages = packages_named(db, owner, repo, package_type, name).await?;
    let rows = version_rows(db, package_type, &packages, address).await?;
    let (mut named, rest): (Vec<_>, Vec<_>) =
        rows.into_iter().partition(|row| is_addressed(row, address));
    named.extend(rest.into_iter().filter(|row| has_the_number(row, address)));
    if named.is_empty() {
        return Err(not_found("package version"));
    }
    let mut found = None;
    for row in named {
        let files = rg_db::ops::package_file_ops::list_by_version(db, row.id).await?;
        if let Some(file) = files.into_iter().find(|file| file.filename == filename) {
            found = Some((row, file));
            break;
        }
    }
    let (version, file_model) = found.ok_or_else(|| not_found("package file"))?;

    let source = storage
        .resolve_file_source(&file_model.storage_path)
        .await?;

    Ok((
        DownloadedFile {
            source,
            content_type: mime_guess_for_filename(filename),
            size: file_model.size,
            sha256: file_model.sha256,
        },
        version,
    ))
}

/// Add a download to the counters of the version and of its package.
async fn count_download(
    db: &DatabaseConnection,
    version: &rg_db::entities::package_version::Model,
    name: &str,
    address: VersionAddress<'_>,
) {
    // Increment download counts. A failure here must not fail the download the
    // client already got — but it does mean the published statistics undercount
    // from now on, so it cannot pass unnoticed either.
    if let Err(error) =
        rg_db::ops::package_version_ops::increment_download_count(db, version.id).await
    {
        tracing::warn!(
            version_id = version.id,
            name = %name,
            version = %address,
            error = %format!("{error:#}"),
            "package version download counter not incremented — the version's download count now undercounts this download"
        );
    }
    if let Err(error) =
        rg_db::ops::package_ops::increment_download_count(db, version.package_id).await
    {
        tracing::warn!(
            package_id = version.package_id,
            name = %name,
            version = %address,
            error = %format!("{error:#}"),
            "package download counter not incremented — the package's download count now undercounts this download"
        );
    }
}

/// Delete a package version of repository `repo_id`.
///
/// The repository stays where it is meanwhile, and a move or deletion of it under
/// way refuses this one as a conflict ([`keep_storage_in_place`]).
///
/// `audit` is the line about it in the audit log. It is written with the end of
/// the row, so it is there also when removing the bytes fails after that.
#[allow(clippy::too_many_arguments)]
pub async fn delete_version(
    db: &DatabaseConnection,
    storage: &PackageStorage,
    repo_root: &Path,
    repo_id: i64,
    package_type: &str,
    name: &str,
    address: VersionAddress<'_>,
    audit: &AuditEvent,
) -> Result<()> {
    // Before the paths of the files are read: a rename writes them anew.
    let place = keep_storage_in_place(db, repo_root, repo_id).await?;
    // Only the package a request for this name is about: once its version is
    // gone, a repeated request must not move on to another spelling's.
    let packages = packages_of_repository(db, repo_id, package_type, name).await?;
    let rows = version_rows(db, package_type, &packages[..1], address).await?;
    // Reading may guess which build a bare number means; destroying may not. A
    // repeated `DELETE …/1.0.0` finds the pure-Ruby build gone, and must not
    // move on to the native one.
    let v = match pick_version(rows, address)? {
        Picked::Addressed(version) => version,
        Picked::OnlyBuild(version) => {
            return Err(ambiguous_version(
                address.written,
                std::slice::from_ref(&version),
            ))
        }
    };

    // What goes is exactly what this version's rows name. The directory the
    // files sit in is not the version's own: every platform build of a gem
    // number shares it, and a name the request spells differently from the
    // publish would point at another one altogether.
    let storage_paths: Vec<String> = rg_db::ops::package_file_ops::list_by_version(db, v.id)
        .await?
        .into_iter()
        .map(|file| file.storage_path)
        .collect();

    // Bytes leave the live namespace reversibly and *before* the metadata: the
    // storage half is the one that cannot be undone once it has run, so it is
    // the half that must be undoable while the metadata write can still fail.
    let deletion = crate::storage_work::recorded(async {
        let deletion_id = uuid::Uuid::new_v4().simple().to_string();
        let staging = storage
            .stage_version_deletion(
                &place.owner,
                &place.name,
                package_type,
                name,
                &v.version,
                &storage_paths,
                &deletion_id,
                db,
                repo_id,
                v.id,
            )
            .await?;

        // Both metadata deletes are one statement pair. The file rows are a bulk
        // cascade — a version carrying no files legitimately matches zero of them —
        // but a failure between the two used to leave a live version whose files
        // had already been removed, which no rollback of the bytes could repair.
        let audit = audit
            .about(v.id)
            .with_details([("version_id", v.id.into())]);
        let deleted =
            delete_version_metadata(db, v.package_id, v.id, storage_paths.len(), &audit).await;
        match row_deletion::<package_version::Entity>(db, v.id, deleted).await {
            // `get_version` above ran as a separate statement, so a concurrent
            // delete can take the row in between. That request owns the deletion, so
            // this one must not answer 204 for it — the staged bytes are still
            // retired rather than restored, since the metadata is gone either way.
            RowDeletion::Deleted(false) => {
                staging.retire(storage).await?;
                return Err(not_found("package version"));
            }
            RowDeletion::Deleted(true) => {}
            RowDeletion::Refused(error) => {
                staging.restore(storage).await;
                return Err(error).context("failed to delete package version metadata");
            }
            RowDeletion::Undecided(error) => return Err(error),
        }

        staging.retire(storage).await
    });
    place.lock.scope(deletion).await
}

/// Remove a version's file rows and the version row, and write `audit`, as one
/// transaction.
///
/// Returns whether the version row itself was still there. A zero-row version
/// delete rolls the whole thing back: the concurrent request that took the row
/// owns its file rows too, and committing a partial delete on top of it would
/// destroy rows this call was never entitled to.
///
/// `staged_files` is how many file rows the caller read the storage paths of. A
/// file published into the version since then was not staged, and dropping its
/// row here would leave bytes nothing names, so the whole deletion backs off.
async fn delete_version_metadata(
    db: &DatabaseConnection,
    package_id: i64,
    version_id: i64,
    staged_files: usize,
    audit: &AuditEvent,
) -> Result<bool> {
    let transaction = db
        .begin()
        .await
        .context("db: begin package version delete")?;
    rg_db::ops::package_ops::lock(&transaction, package_id).await?;
    let files = rg_db::ops::package_file_ops::delete_by_version(&transaction, version_id).await?;
    let deleted = rg_db::ops::package_version_ops::delete_by_id(&transaction, version_id).await?;
    if deleted == 0 {
        transaction
            .rollback()
            .await
            .context("db: roll back package version delete")?;
        return Ok(false);
    }
    if files != staged_files as u64 {
        transaction
            .rollback()
            .await
            .context("db: roll back package version delete")?;
        return Err(crate::error::conflict(
            "the files of this version changed while it was being deleted; nothing was deleted, \
             try again",
        ));
    }
    rg_db::ops::audit_log_ops::insert_with(&transaction, Some(&audit.entry())).await?;
    rg_db::commit_transaction(transaction, "db: commit package version delete").await?;
    Ok(true)
}

/// Yank a version of repository `repo_id` (soft delete — mark as pulled).
pub async fn yank_version(
    db: &DatabaseConnection,
    repo_id: i64,
    package_type: &str,
    name: &str,
    address: VersionAddress<'_>,
    yank: bool,
) -> Result<()> {
    let version = addressed_version(db, repo_id, package_type, name, address).await?;
    rg_db::contention::retry_transaction("yank package version", || async {
        let transaction = db.begin().await?;
        rg_db::ops::package_ops::lock(&transaction, version.package_id).await?;
        rg_db::ops::package_version_ops::set_yanked(&transaction, version.id, yank)
            .await?
            .ok_or_else(|| not_found("package version"))?;
        transaction.commit().await?;
        Ok(())
    })
    .await
}

/// Package detail for API responses.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PackageDetail {
    pub id: i64,
    pub name: String,
    pub description: Option<String>,
    pub homepage: Option<String>,
    pub repository_url: Option<String>,
    pub download_count: i64,
    pub versions: Vec<VersionDetail>,
}

// ── helpers ────────────────────────────────────────────────

/// The details of `versions`, all that the package has.
pub(super) async fn futures_for_versions(
    db: &impl ConnectionTrait,
    versions: Vec<rg_db::entities::package_version::Model>,
) -> Result<Vec<VersionDetail>> {
    let row_ids: Vec<i64> = versions.iter().map(|version| version.id).collect();
    let mut files: HashMap<i64, Vec<rg_db::entities::package_file::Model>> = HashMap::new();
    for file in rg_db::ops::package_file_ops::list_by_versions(db, &row_ids).await? {
        files.entry(file.version_id).or_default().push(file);
    }
    let ids = shared_ref_ids(&versions);
    Ok(versions
        .into_iter()
        .zip(ids)
        .map(|(version, version_id)| {
            let files = files.remove(&version.id).unwrap_or_default();
            VersionDetail::from_rows(version, version_id, files)
        })
        .collect())
}

fn mime_guess_for_filename(filename: &str) -> String {
    let ext = std::path::Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    match ext {
        "gz" | "tgz" => "application/gzip".into(),
        _ => "application/octet-stream".into(),
    }
}

pub type Error = anyhow::Error;
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::{pick_version, shared_ref_ids, short_ref, Picked, VersionAddress};
    use rg_db::entities::package_version::Model;

    fn build(id: i64, number: &str, platform: &str) -> Model {
        Model {
            id,
            package_id: 1,
            version: number.into(),
            protocol_version_key: None,
            protocol_variant_key: platform.into(),
            semver: None,
            metadata: None,
            size: 0,
            sha256: None,
            is_yanked: false,
            download_count: 0,
            author_id: None,
            created_at: chrono::Utc::now(),
        }
    }

    /// What `address` finds: the row id, and whether it was named outright.
    fn pick<'a>(
        rows: &[Model],
        address: impl Into<VersionAddress<'a>>,
    ) -> Result<(i64, bool), String> {
        match pick_version(rows.to_vec(), address.into()) {
            Ok(Picked::Addressed(version)) => Ok((version.id, true)),
            Ok(Picked::OnlyBuild(version)) => Ok((version.id, false)),
            Err(error) => Err(error.to_string()),
        }
    }

    #[test]
    fn every_build_answers_to_its_own_address_only() {
        let builds = [
            build(1, "1.0.0", "ruby"),
            build(2, "1.0.0", "java"),
            build(3, "1.0.0", "x86_64-linux"),
        ];

        assert_eq!(pick(&builds, "1.0.0"), Ok((1, true)));
        assert_eq!(pick(&builds, "1.0.0-ruby"), Ok((1, true)));
        assert_eq!(pick(&builds, "1.0.0-java"), Ok((2, true)));
        assert_eq!(pick(&builds, "1.0.0-x86_64-linux"), Ok((3, true)));
        assert!(pick(&builds, "1.0.0-x86_64")
            .unwrap_err()
            .contains("not found"));
        assert!(pick(&builds, "1.0").unwrap_err().contains("not found"));

        // No pure-Ruby build: the number is nobody's address any more.
        assert_eq!(pick(&builds[1..2], "1.0.0"), Ok((2, false)));
        let refusal = pick(&builds[1..], "1.0.0").unwrap_err();
        assert!(
            refusal.contains("1.0.0-java, 1.0.0-x86_64-linux"),
            "{refusal}"
        );
    }

    /// `1.0.0-java` can be a number as well as a number and a platform. Neither
    /// reading wins while both releases are there, and both stay reachable. A
    /// number that reads like a way to name another build is still a number.
    #[test]
    fn every_build_has_an_address_of_its_own_beside_all_the_others() {
        let builds = [
            build(1, "1.0.0-java", "ruby"),
            build(2, "1.0.0", "java"),
            build(3, "1.0.0", "ruby"),
            build(4, "1.0.0-ruby", "ruby"),
            build(5, "id:2", "ruby"),
            build(6, "1.0.0-java?version_id=2", "ruby"),
        ];
        let ids = shared_ref_ids(&builds);
        assert_eq!(ids, [Some(1), Some(2), None, Some(4), None, None]);
        for (build, id) in builds.iter().zip(ids) {
            let written = &short_ref(build);
            let address = VersionAddress { written, id };
            assert_eq!(pick(&builds, address), Ok((build.id, true)), "{address}");
        }

        let refusal = pick(&builds, "1.0.0-java").unwrap_err();
        assert!(
            refusal.contains("the one you mean: 1 (1.0.0-java for ruby), 2 (1.0.0 for java)"),
            "{refusal}"
        );
        assert_eq!(shared_ref_ids(&builds[1..3]), [None, None]);
        assert_eq!(pick(&builds[1..], "1.0.0-java"), Ok((2, true)));

        // An id settles which of the builds a text means, and nothing more.
        let by_id = |written, id| {
            pick(
                &builds,
                VersionAddress {
                    written,
                    id: Some(id),
                },
            )
        };
        assert_eq!(by_id("1.0.0", 2), Ok((2, true)));
        for (written, id) in [("1.0.0-java", 3), ("1.0.0", 1), ("1.0.0", 9), ("2.0.0", 2)] {
            let refusal = by_id(written, id).unwrap_err();
            assert!(
                refusal.contains("not found"),
                "{written} by {id}: {refusal}"
            );
        }
    }

    /// Other protocols have no variant, so their text is the whole address.
    #[test]
    fn a_version_without_a_platform_is_its_own_text() {
        let version = build(1, "1.0.0-beta.1", "");
        assert_eq!(short_ref(&version), "1.0.0-beta.1");
        assert_eq!(shared_ref_ids(std::slice::from_ref(&version)), [None]);
        assert_eq!(pick(&[version], "1.0.0-beta.1"), Ok((1, true)));
    }
}
