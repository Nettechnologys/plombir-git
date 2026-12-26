//! Package registry — OCI, npm, PyPI, Maven, Cargo, NuGet, Helm, RubyGems, Go, Composer, Generic.
pub mod adapter;
pub mod adapters;
pub mod artifact;
pub mod manifest_check;
pub mod namespace;
pub mod npm_package;
pub mod oci;
mod own_manifest;
pub mod rubygems_marshal;
pub mod service;
pub mod storage;
pub mod url_path;

pub use adapter::{get_adapter, ExtractedMetadata, PackageAdapter};
pub use adapters::cargo::{
    build_cargo_index_config, build_sparse_index, build_sparse_index_entry, cargo_index_prefix,
    cargo_index_url, remember_own_index, CargoIndexVersion,
};
pub use adapters::helm::{build_helm_index, HelmIndexEntry};
pub use adapters::maven::{
    build_maven_metadata_xml, build_maven_snapshot_metadata_xml, MavenChecksum, MavenFileName,
    MavenVersionEntry,
};
pub use adapters::npm::{
    build_npm_metadata, build_npm_metadata_with_dist_tags, record_npm_provenance,
    with_npm_deprecation, NpmVersionInfo,
};
pub use adapters::nuget::{
    build_autocomplete_results, build_flat_container_index, build_registration_index,
    build_registration_leaf, build_search_results, build_service_index, normalize_package_id,
    nuget_page, nuget_versions_match, stored_dependency_groups, NuGetDependency,
    NuGetDependencyGroup, NuGetRegistrationEntry, NuGetSearchResult, NuGetSearchVersion,
    NUGET_DEFAULT_TAKE, NUGET_MAX_TAKE,
};
pub use adapters::pypi::{
    build_pypi_provenance, build_simple_repository_html, build_simple_root_html,
    normalize_project_name, pypi_provenance_filename, pypi_upload_token_publisher,
    PyPIProjectEntry, PyPIVersionEntry,
};
pub use adapters::rubygems::{
    build_compact_index_info, build_compact_index_names, build_compact_index_versions,
    build_dependencies_json, build_gem_info_json, compact_index_info_checksum, CompactIndexGem,
    CompactIndexVersion, RubyGemsDep, RubyGemsDependencyEntry, RubyGemsVersionEntry,
};
pub use artifact::{ArtifactReader, PackageArtifact, PackageArtifactInspection};
pub use npm_package::{change_npm_package, NpmDeprecation, NpmPackage, NpmPackageChanges};
pub use rubygems_marshal::{
    build_gem_list, build_quick_gemspec, GemList, GemListEntry, GemSpecification,
};
pub use service::{
    package_types, FileDetail, NuGetSearchPackage, PackageDetail, PackageSummary, PublishInfo,
    PublishResult, VersionAddress, VersionDetail,
};
pub use storage::PackageStorage;
pub use url_path::encode_path_segment;
