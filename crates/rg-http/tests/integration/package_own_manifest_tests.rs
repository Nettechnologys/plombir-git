//! An archive has to say which manifest is the package's own
//! (card_01faee5afcc5).
//!
//! A client unpacks the whole archive, so of two files that land in one place
//! it keeps the last, and the registry used to describe the package by the
//! first. Such an archive is refused, and `package check` names the stored ones.

use std::io::Write as _;

use flate2::write::GzEncoder;
use reqwest::{Client, StatusCode};

use crate::common::{create_repo, register_full, spawn_test_app_with_db_and_repo_root};
use crate::package_client_protocol_tests::{access_token, registry};
use crate::package_format_e2e_tests::zip_archive;

/// What a member of a tar archive is.
enum Member<'a> {
    File(&'a [u8]),
    Symlink,
    HardLink,
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

/// The members without the marker that ends an archive.
fn tar_members(members: &[(&str, Member<'_>)]) -> Vec<u8> {
    let mut archive = Vec::new();
    for (path, member) in members {
        let mut header = tar::Header::new_gnu();
        // Written as it is: `set_path` would tidy `./` up.
        header.as_old_mut().name[..path.len()].copy_from_slice(path.as_bytes());
        header.set_mode(0o644);
        let (kind, content) = match member {
            Member::File(content) => (tar::EntryType::Regular, *content),
            Member::Symlink => (tar::EntryType::Symlink, &b""[..]),
            Member::HardLink => (tar::EntryType::Link, &b""[..]),
        };
        header.set_entry_type(kind);
        if !matches!(member, Member::File(_)) {
            header.set_link_name("own/elsewhere").unwrap();
        }
        header.set_size(content.len() as u64);
        header.set_cksum();
        archive.extend_from_slice(header.as_bytes());
        archive.extend_from_slice(content);
        archive.resize(archive.len().next_multiple_of(512), 0);
    }
    archive
}

fn tar(members: &[(&str, Member<'_>)]) -> Vec<u8> {
    let mut archive = tar_members(members);
    archive.resize(archive.len() + 1024, 0);
    archive
}

/// A ZIP archive with `path` in it twice, which no writer makes on purpose.
fn zip_with_a_repeat(path: &str, first: &[u8], second: &[u8]) -> Vec<u8> {
    let mut twin = path.as_bytes().to_vec();
    *twin.last_mut().unwrap() = b'~';
    let twin = String::from_utf8(twin).unwrap();
    let mut archive = zip_archive(&[(path, first), (&twin, second)]);
    let twin = twin.as_bytes();
    for at in 0..archive.len() - twin.len() {
        if archive[at..].starts_with(twin) {
            archive[at..at + twin.len()].copy_from_slice(path.as_bytes());
        }
    }
    archive
}

fn zip_with_a_symlink(path: &str) -> Vec<u8> {
    let mut output = std::io::Cursor::new(Vec::new());
    let mut archive = zip::ZipWriter::new(&mut output);
    archive
        .add_symlink(
            path,
            "elsewhere.json",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
    archive.finish().unwrap();
    output.into_inner()
}

/// `archive` with `more` bytes of members listed and nothing in them.
///
/// Each is a long comment, so that it takes few to fill the space.
fn zip_with_a_directory_of(archive: &[u8], more: usize) -> Vec<u8> {
    const COMMENT: usize = u16::MAX as usize;
    let end = archive.len() - 22;
    assert!(
        archive[end..].starts_with(b"PK\x05\x06"),
        "no archive comment"
    );
    let number = |at: usize| u32::from_le_bytes(archive[at..at + 4].try_into().unwrap());
    let (size, listed) = (number(end + 12), number(end + 8) >> 16);
    let mut padded = archive[..end].to_vec();
    let added = more / COMMENT;
    for nth in 0..added {
        let name = format!("filler-{nth}");
        let mut record = [0_u8; 46];
        record[..4].copy_from_slice(b"PK\x01\x02");
        record[28..30].copy_from_slice(&(name.len() as u16).to_le_bytes());
        record[32..34].copy_from_slice(&u16::MAX.to_le_bytes());
        padded.extend_from_slice(&record);
        padded.extend_from_slice(name.as_bytes());
        padded.resize(padded.len() + COMMENT, b' ');
    }
    let size = size + (padded.len() - end) as u32;
    let listed = u16::try_from(listed as usize + added)
        .unwrap()
        .to_le_bytes();
    let mut tail = archive[end..].to_vec();
    tail[8..10].copy_from_slice(&listed);
    tail[10..12].copy_from_slice(&listed);
    tail[12..16].copy_from_slice(&size.to_le_bytes());
    padded.extend(tail);
    padded
}

/// What the end of a ZIP64 archive says about its list of members.
struct Claims {
    /// The length the record gives itself.
    record: u64,
    members: u64,
    size: u64,
    offset: u64,
}

/// `archive` with its end written the ZIP64 way, and `lie` applied to it.
fn zip64(archive: &[u8], lie: impl Fn(&mut Claims)) -> Vec<u8> {
    let end = archive.len() - 22;
    let number = |at: usize| u32::from_le_bytes(archive[at..at + 4].try_into().unwrap());
    let mut claims = Claims {
        record: 44,
        members: u64::from(number(end + 8) >> 16),
        size: u64::from(number(end + 12)),
        offset: u64::from(number(end + 16)),
    };
    lie(&mut claims);
    let mut out = archive[..end].to_vec();
    out.extend(b"PK\x06\x06");
    out.extend(claims.record.to_le_bytes());
    out.extend([45, 0, 45, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    for claim in [claims.members, claims.members, claims.size, claims.offset] {
        out.extend(claim.to_le_bytes());
    }
    out.extend(b"PK\x06\x07\0\0\0\0");
    out.extend((end as u64).to_le_bytes());
    out.extend(1_u32.to_le_bytes());
    out.extend(b"PK\x05\x06\0\0\0\0");
    out.extend([0xff; 12]);
    out.extend([0, 0]);
    out
}

struct Format {
    name: &'static str,
    package: &'static str,
    filename: &'static str,
    /// Where the package's own manifest is.
    manifest: &'static str,
    /// The same file name somewhere the format does not look.
    carried: &'static str,
    own: &'static [u8],
    foreign: &'static [u8],
}

const TARBALLS: [Format; 4] = [
    Format {
        name: "npm",
        package: "own",
        filename: "own-1.0.0.tgz",
        manifest: "own/package.json",
        carried: "own/node_modules/x/package.json",
        own: br#"{"name":"own","version":"1.0.0"}"#,
        foreign: br#"{"name":"own","version":"1.0.0","dependencies":{"foreign":"*"}}"#,
    },
    Format {
        name: "cargo",
        package: "own",
        filename: "own-1.0.0.crate",
        manifest: "own-1.0.0/Cargo.toml",
        carried: "own-1.0.0/fixtures/x/Cargo.toml",
        own: b"[package]\nname = \"own\"\nversion = \"1.0.0\"\n",
        foreign:
            b"[package]\nname = \"own\"\nversion = \"1.0.0\"\n[dependencies]\nforeign = \"9\"\n",
    },
    Format {
        name: "helm",
        package: "own",
        filename: "own-1.0.0.tgz",
        manifest: "own/Chart.yaml",
        carried: "own/charts/x/Chart.yaml",
        own: b"apiVersion: v2\nname: own\nversion: 1.0.0\n",
        foreign: b"apiVersion: v2\nname: own\nversion: 1.0.0\ndescription: foreign\n",
    },
    Format {
        name: "pypi",
        package: "own",
        filename: "own-1.0.0.tar.gz",
        manifest: "own-1.0.0/PKG-INFO",
        carried: "own-1.0.0/src/own.egg-info/PKG-INFO",
        own: b"Metadata-Version: 2.1\nName: own\nVersion: 1.0.0\n",
        foreign: b"Metadata-Version: 2.1\nName: own\nVersion: 1.0.0\nRequires-Python: >=9\n",
    },
];

const ZIPS: [Format; 3] = [
    Format {
        name: "composer",
        package: "own/own",
        filename: "own.zip",
        manifest: "composer.json",
        carried: "tools/composer.json",
        own: br#"{"name":"own/own","version":"1.0.0"}"#,
        foreign: br#"{"name":"own/own","version":"1.0.0","require":{"foreign/x":"*"}}"#,
    },
    Format {
        name: "nuget",
        package: "Own",
        filename: "Own.1.0.0.nupkg",
        manifest: "Own.nuspec",
        carried: "content/Foreign.nuspec",
        own: b"<package><metadata><id>Own</id><version>1.0.0</version></metadata></package>",
        foreign:
            b"<package><metadata><id>Foreign</id><version>9.9.9</version></metadata></package>",
    },
    // `setuptools` carries its own dependencies this way.
    Format {
        name: "pypi",
        package: "own",
        filename: "own-1.0.0-py3-none-any.whl",
        manifest: "own-1.0.0.dist-info/METADATA",
        carried: "own/_vendor/foreign-9.9.9.dist-info/METADATA",
        own: b"Metadata-Version: 2.1\nName: own\nVersion: 1.0.0\n",
        foreign: b"Metadata-Version: 2.1\nName: foreign\nVersion: 9.9.9\n",
    },
];

struct Registry {
    base: String,
    token: String,
}

impl Registry {
    async fn publish(&self, format: &Format, archive: Vec<u8>) -> (StatusCode, String) {
        let answer = Client::new()
            .post(format!(
                "{}/api/v1/repos/client-owner/registry/packages/{}/publish?name={}&version=1.0.0",
                self.base, format.name, format.package
            ))
            .bearer_auth(&self.token)
            .header(
                "Content-Disposition",
                format!("attachment; filename=\"{}\"", format.filename),
            )
            .body(archive)
            .send()
            .await
            .unwrap();
        (answer.status(), answer.text().await.unwrap())
    }

    async fn refuses(&self, format: &Format, what: &str, archive: Vec<u8>, says: &str) {
        let (status, answer) = self.publish(format, archive).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{}, {what}: {answer}",
            format.filename
        );
        assert!(
            answer.contains(says),
            "{}, {what}: {answer}",
            format.filename
        );
    }
}

#[tokio::test]
async fn a_tarball_with_two_manifests_of_its_own_is_refused() {
    let (base, token) = registry().await;
    let registry = Registry { base, token };
    for format in &TARBALLS {
        let own = || (format.manifest, Member::File(format.own));
        let name = format.manifest.rsplit('/').next().unwrap();
        let sibling = format!("other/{name}");
        let dotted = format!("./{}", format.manifest);
        let bare = format!("./{name}");
        for (what, path) in [
            ("the same path again", format.manifest),
            ("the same path spelled otherwise", dotted.as_str()),
            ("a second top directory", sibling.as_str()),
            ("beside the top directory", bare.as_str()),
        ] {
            let archive = tar(&[own(), (path, Member::File(format.foreign))]);
            registry
                .refuses(format, what, gzip(&archive), "more than one")
                .await;
        }

        // Every client reads on past both of these.
        let second = [(format.manifest, Member::File(format.foreign))];
        let mut appended = tar(&[own()]);
        appended.extend(tar(&second));
        registry
            .refuses(
                format,
                "after the end marker",
                gzip(&appended),
                "more than one",
            )
            .await;
        let mut two_streams = gzip(&tar_members(&[own()]));
        two_streams.extend(gzip(&tar(&second)));
        registry
            .refuses(
                format,
                "in a second gzip stream",
                two_streams,
                "more than one",
            )
            .await;
    }
}

#[tokio::test]
async fn a_link_is_not_read_as_a_manifest() {
    let (base, token) = registry().await;
    let registry = Registry { base, token };
    for format in &TARBALLS {
        for link in [Member::Symlink, Member::HardLink] {
            let archive = tar(&[
                (format.manifest, link),
                ("own/elsewhere", Member::File(format.own)),
            ]);
            registry
                .refuses(
                    format,
                    "a link in its place",
                    gzip(&archive),
                    "not a regular file",
                )
                .await;
        }
    }
    for format in &ZIPS {
        registry
            .refuses(
                format,
                "a link in its place",
                zip_with_a_symlink(format.manifest),
                "not a regular file",
            )
            .await;
    }
}

#[tokio::test]
async fn a_zip_with_two_manifests_of_its_own_is_refused() {
    let (base, token) = registry().await;
    let registry = Registry { base, token };
    for format in &ZIPS {
        registry
            .refuses(
                format,
                "the same path again",
                zip_with_a_repeat(format.manifest, format.own, format.foreign),
                "more than one",
            )
            .await;
    }
    let [composer, nuget, wheel] = &ZIPS;
    for (format, first, second) in [
        (composer, "one/composer.json", "two/composer.json"),
        (nuget, "Own.nuspec", "Other.nuspec"),
        (
            wheel,
            "own-1.0.0.dist-info/METADATA",
            "other-1.0.0.dist-info/METADATA",
        ),
    ] {
        let archive = zip_archive(&[(first, format.own), (second, format.foreign)]);
        registry
            .refuses(format, "two candidates", archive, "more than one")
            .await;
    }
}

/// The end of an archive says how many members it lists. Some clients go by
/// that, and others read the list for as long as it is.
#[tokio::test]
async fn a_zip_lists_as_many_members_as_it_says() {
    let (base, token) = registry().await;
    let registry = Registry { base, token };
    for (format, second) in ZIPS.iter().zip([
        "two/composer.json",
        "Other.nuspec",
        "other-1.0.0.dist-info/METADATA",
    ]) {
        let mut archive = zip_archive(&[(format.manifest, format.own), (second, format.foreign)]);
        let end = archive.len() - 22;
        for count in [end + 8, end + 10] {
            assert_eq!(archive[count..count + 2], [2, 0]);
            archive[count] = 1;
        }
        registry
            .refuses(format, "one of two members", archive, "lists more than")
            .await;
    }
}

/// The list of members is held in memory whole, and it can be all there is to
/// an archive.
#[tokio::test]
async fn a_zip_lists_only_so_much() {
    const MIB: usize = 1024 * 1024;
    let (base, token) = registry().await;
    let registry = Registry { base, token };
    for format in &ZIPS {
        let archive = zip_archive(&[(format.manifest, format.own)]);
        registry
            .refuses(
                format,
                "a list of 48 MiB",
                zip_with_a_directory_of(&archive, 48 * MIB),
                "lists more",
            )
            .await;
        // Many times the list of any package there is.
        let (status, answer) = registry
            .publish(format, zip_with_a_directory_of(&archive, 12 * MIB))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{}: {answer}", format.filename);
    }
}

/// It is the list that is bounded, not the package.
#[tokio::test]
async fn a_large_zip_with_a_short_list_is_published() {
    let (base, token) = registry().await;
    let registry = Registry { base, token };
    let library = vec![0x5a_u8; 40 * 1024 * 1024];
    for format in &ZIPS {
        let archive = zip_archive(&[("lib/native.so", &library), (format.manifest, format.own)]);
        let (status, answer) = registry.publish(format, archive).await;
        assert_eq!(status, StatusCode::CREATED, "{}: {answer}", format.filename);
    }
}

#[tokio::test]
async fn a_zip64_archive_is_held_to_what_it_says() {
    let (base, token) = registry().await;
    let registry = Registry { base, token };
    type Lie = fn(&mut Claims);
    let lies: [(&str, Lie); 6] = [
        ("a record that goes on", |claims| claims.record = 1 << 40),
        ("members without number", |claims| claims.members = u64::MAX),
        ("more members than fit", |claims| claims.members = 1000),
        ("a list without end", |claims| claims.size = u64::MAX),
        ("a list longer than the archive", |claims| {
            claims.size = 1 << 20
        }),
        ("a list past the end", |claims| claims.offset = 1 << 40),
    ];
    for format in &ZIPS {
        let archive = zip_archive(&[(format.manifest, format.own)]);
        for (what, lie) in lies {
            registry
                .refuses(format, what, zip64(&archive, lie), "ZIP archive")
                .await;
        }
        let (status, answer) = registry.publish(format, zip64(&archive, |_| ())).await;
        assert_eq!(status, StatusCode::CREATED, "{}: {answer}", format.filename);
    }
}

/// Offsets in an archive count from its own beginning, which need not be the
/// file's. A package has to open as a ZIP archive all the same.
#[tokio::test]
async fn a_zip_may_begin_after_something_else() {
    let (base, token) = registry().await;
    let registry = Registry { base, token };
    for format in &ZIPS {
        let archive = zip_archive(&[(format.manifest, format.own)]);
        let after = |stub: &[u8]| [stub, &[0; 1000], &archive].concat();
        registry
            .refuses(
                format,
                "a script in front",
                after(b"#!/bin/sh\n"),
                "invalid",
            )
            .await;
        let (status, answer) = registry.publish(format, after(b"PK\x03\x04")).await;
        assert_eq!(status, StatusCode::CREATED, "{}: {answer}", format.filename);
    }
}

/// What a package carries for its own use is not a second manifest, wherever in
/// the archive it comes.
#[tokio::test]
async fn a_manifest_the_package_carries_changes_nothing() {
    let (base, token) = registry().await;
    let registry = Registry { base, token };
    for format in &TARBALLS {
        let archive = tar(&[
            (format.carried, Member::File(format.foreign)),
            (format.manifest, Member::File(format.own)),
            (format.carried, Member::Symlink),
        ]);
        let (status, answer) = registry.publish(format, gzip(&archive)).await;
        assert_eq!(status, StatusCode::CREATED, "{}: {answer}", format.filename);
    }
    // The wheel is a second file of the version the sdist made.
    for (format, expected) in
        ZIPS.iter()
            .zip([StatusCode::CREATED, StatusCode::CREATED, StatusCode::OK])
    {
        let archive = zip_archive(&[
            (format.carried, format.foreign),
            (format.manifest, format.own),
        ]);
        let (status, answer) = registry.publish(format, archive).await;
        assert_eq!(status, expected, "{}: {answer}", format.filename);
    }
}

/// `package check` reads archives stored before this was refused, and must not
/// confirm its own old choice.
#[tokio::test]
async fn package_check_names_an_ambiguous_archive() {
    let (base, db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (session, _) = register_full(&base, "client-owner", "client-owner@example.com").await;
    create_repo(&base, &session, "registry").await;
    let token = access_token(&base, &session).await;
    let registry = Registry { base, token };
    let storage = rg_core::package_registry::PackageStorage::new(&repo_root);
    let [npm, ..] = &TARBALLS;
    let [composer, ..] = &ZIPS;
    let repo = rg_core::repo::service::find_repo_by_owner_name(&db, "client-owner", "registry")
        .await
        .unwrap()
        .unwrap();
    for (format, good, ambiguous) in [
        (
            npm,
            gzip(&tar(&[(npm.manifest, Member::File(npm.own))])),
            gzip(&tar(&[
                (npm.manifest, Member::File(npm.own)),
                (npm.manifest, Member::File(npm.foreign)),
            ])),
        ),
        (
            composer,
            zip_archive(&[(composer.manifest, composer.own)]),
            zip_with_a_repeat(composer.manifest, composer.foreign, composer.own),
        ),
    ] {
        let (status, answer) = registry.publish(format, good).await;
        assert_eq!(status, StatusCode::CREATED, "{answer}");
        let row =
            rg_db::ops::package_registry_ops::find_by_repo_and_type(&db, repo.id, format.name)
                .await
                .unwrap()
                .unwrap();
        let package =
            rg_db::ops::package_ops::find_by_registry_and_name(&db, row.id, format.package)
                .await
                .unwrap()
                .unwrap();
        let version =
            rg_db::ops::package_version_ops::find_by_package_and_version(&db, package.id, "1.0.0")
                .await
                .unwrap()
                .unwrap();
        let files = rg_db::ops::package_file_ops::list_by_version(&db, version.id)
            .await
            .unwrap();
        let stored = storage.file_path(&files[0].storage_path).unwrap();
        std::fs::remove_file(&stored).unwrap();
        std::fs::write(&stored, ambiguous).unwrap();
    }

    let found = rg_core::package_registry::manifest_check::check_manifests(&db, &storage)
        .await
        .unwrap();
    assert_eq!(found.checked, 2);
    let mut problems: Vec<_> = found
        .mismatched
        .iter()
        .map(|found| format!("{}: {}", found.package_type, found.problem))
        .collect();
    problems.sort();
    assert_eq!(problems.len(), 2, "{problems:?}");
    for (problem, format) in problems.iter().zip([composer, npm]) {
        let expected = format!("{}: ambiguous archive {}: ", format.name, format.filename);
        assert!(problem.starts_with(&expected), "{problem}");
        assert!(problem.contains("more than one"), "{problem}");
    }
}
