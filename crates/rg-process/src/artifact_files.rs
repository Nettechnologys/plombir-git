//! What a job's `actions/upload-artifact` and `actions/download-artifact` do with the
//! files, the same for both runners.
//!
//! The archive of an artifact has every file under its path from the workspace, which is
//! what somebody who downloads it gets. `actions/download-artifact` puts them where they
//! are on GitHub: from the directory the paths of the upload have in common. The archive
//! says which one that is, in a global PAX `comment` header written by the runner before
//! any workspace file, which any other `tar` ignores.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

use crate::kept_files::check_actions_artifact_name;
use crate::kept_paths::{check_artifact_pattern, fits_name};
use crate::packing::Stop;

/// What stands in the global PAX `comment` before the common directory.
const ROOT: &str = "plombir-git root=";

/// The most bytes read from the global PAX header.
const MOST_COMMENT: u64 = 16 * 1024;

/// Maximum length of the stored root prefix inside the global PAX comment.
const MAX_ROOT_BYTES: usize = 4096;

/// Maximum number of artifacts a single job may upload.
pub const MAX_ARTIFACTS_PER_JOB: usize = 128;

/// Maximum number of artifacts a single `actions/download-artifact` step may download.
pub const MAX_DOWNLOAD_ARTIFACTS: usize = 128;

/// Maximum number of tar entries allowed in a single downloaded artifact archive.
pub const MAX_ARCHIVE_ENTRIES: u64 = 100_000;

/// Maximum total tar entries unpacked across all archives in one `download-artifact` step.
pub const MAX_DOWNLOAD_STEP_ENTRIES: u64 = 200_000;

/// Fallback cap on unpacked bytes per `download-artifact` step when `[ci].archive_max_mb`
/// is disabled (`0`), protecting against sparse/tar bombs.
pub const DEFAULT_MAX_UNPACKED_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Metadata of one artifact belonging to the job's pipeline.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ListedArtifact {
    pub id: i64,
    pub name: String,
    pub size: i64,
    #[serde(default)]
    pub sha256: Option<String>,
}

/// Shared entry and byte budget across all archives unpacked by one
/// `actions/download-artifact` step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnpackBudget {
    pub entries_left: u64,
    pub bytes_left: u64,
    pub max_bytes: u64,
}

impl UnpackBudget {
    /// Budget for one `actions/download-artifact` step, bounded by the server's
    /// `[ci].archive_max_mb` (or [`DEFAULT_MAX_UNPACKED_BYTES`] when unlimited).
    pub fn for_step(archive_max_bytes: Option<u64>) -> Self {
        let max_bytes = archive_max_bytes.unwrap_or(DEFAULT_MAX_UNPACKED_BYTES);
        Self {
            entries_left: MAX_DOWNLOAD_STEP_ENTRIES,
            bytes_left: max_bytes,
            max_bytes,
        }
    }
}

/// What `actions/download-artifact` asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted {
    /// One artifact, by its name; `None` for all that `pattern` fits.
    pub name: Option<String>,
    /// `None` for every artifact of the pipeline.
    pub pattern: Option<String>,
    /// Where they go, from the workspace on.
    pub path: String,
    /// All of them into `path` itself, and not each into a directory of its name.
    pub merge: bool,
}

impl Wanted {
    /// Why nothing can be downloaded with these inputs.
    pub fn check(&self) -> Result<(), String> {
        if self.name.is_some() && self.pattern.is_some() {
            return Err("inputs 'name' and 'pattern' cannot be used together".to_owned());
        }
        if let Some(name) = &self.name {
            check_actions_artifact_name(name)?;
        }
        if let Some(pattern) = &self.pattern {
            check_artifact_pattern(pattern)?;
        }
        if self.path.contains('\0') {
            return Err("path must not contain NUL".to_owned());
        }
        let inside = |part| matches!(part, Component::Normal(_) | Component::CurDir);
        if !Path::new(&self.path).components().all(inside) || self.path.starts_with('~') {
            return Err(format!(
                "path must stay within the workspace: {}",
                self.path
            ));
        }
        Ok(())
    }

    /// Choose which of `there` to download and where each goes inside the workspace,
    /// sorted by artifact name.
    ///
    /// When several rows share a name, the latest upload (highest `id`) wins,
    /// matching GitHub's `latest: true` behavior. A single matched artifact lands
    /// directly in `path` (matching `actions/download-artifact` v8.0.2,
    /// `src/download-artifact.ts`: `isSingleArtifactDownload || inputs.mergeMultiple
    /// || artifacts.length === 1`).
    pub fn select(
        &self,
        there: &[ListedArtifact],
    ) -> Result<Vec<(ListedArtifact, PathBuf)>, String> {
        self.check()?;
        let mut found: BTreeMap<String, ListedArtifact> = BTreeMap::new();
        for artifact in there {
            let fits = match (&self.name, &self.pattern) {
                (Some(wanted), _) => wanted == &artifact.name,
                (None, Some(pattern)) => fits_name(pattern, &artifact.name),
                (None, None) => true,
            };
            if !fits {
                continue;
            }
            check_actions_artifact_name(&artifact.name)?;
            match found.get_mut(&artifact.name) {
                Some(existing) if existing.id >= artifact.id => {}
                Some(existing) => *existing = artifact.clone(),
                None => {
                    found.insert(artifact.name.clone(), artifact.clone());
                }
            }
        }
        if let (Some(name), true) = (&self.name, found.is_empty()) {
            return Err(format!("this pipeline has no artifact '{name}'"));
        }
        if found.len() > MAX_DOWNLOAD_ARTIFACTS {
            return Err(format!(
                "download matched {} artifacts, exceeding the limit of {MAX_DOWNLOAD_ARTIFACTS}",
                found.len()
            ));
        }
        let path = plain(Path::new(&self.path));
        // Matches `actions/download-artifact` v8.0.2 (`src/download-artifact.ts`):
        // `isSingleArtifactDownload || inputs.mergeMultiple || artifacts.length === 1`.
        let together = self.merge || found.len() == 1;
        let mut selected = Vec::with_capacity(found.len());
        for (name, artifact) in found {
            let into = if together {
                path.clone()
            } else {
                #[cfg(windows)]
                crate::kept_files::check_windows_artifact_dir_name(&name)?;
                path.join(&name)
            };
            selected.push((artifact, into));
        }
        Ok(selected)
    }
}

/// `path` without its `.` and trailing `/`.
pub(crate) fn plain(path: &Path) -> PathBuf {
    path.components()
        .filter(|part| matches!(part, Component::Normal(_)))
        .collect()
}

/// The directory that `paths` have in common, as `actions/upload-artifact` finds it: of a
/// single file the one it is in, of a pattern the one before its first special name.
fn root_of(paths: &[String], is_file: impl Fn(&Path) -> bool) -> PathBuf {
    let mut searched = crate::kept_paths::searched(paths);
    let Some(first) = searched.next() else {
        return PathBuf::new();
    };
    let rest = searched.collect::<Vec<_>>();
    if rest.is_empty() {
        let parent = first.parent().map(Path::to_path_buf);
        return if is_file(&first) {
            parent.unwrap_or_default()
        } else {
            first
        };
    }
    let common = rest.iter().fold(first, |common, path| {
        let both = common.components().zip(path.components());
        both.take_while(|(a, b)| a == b).map(|(a, _)| a).collect()
    });
    // Two lines naming the same file.
    if is_file(&common) {
        return common.parent().map(Path::to_path_buf).unwrap_or_default();
    }
    common
}

/// Have the archive say where its `paths` begin, in a global PAX header written
/// before any workspace file.
pub(crate) fn write_root<W: Write>(
    builder: &mut tar::Builder<W>,
    paths: &[String],
    is_file: impl Fn(&Path) -> bool,
) -> io::Result<()> {
    let root = root_of(paths, is_file);
    let Some(root) = root
        .to_str()
        .filter(|root| root.len() <= MAX_ROOT_BYTES && !root.contains(['\0', '\r', '\n']))
    else {
        return Ok(());
    };
    let said = record("comment", &format!("{ROOT}{root}"));
    let mut header = tar::Header::new_ustar();
    header.set_path("pax_global_header")?;
    header.set_entry_type(tar::EntryType::XGlobalHeader);
    header.set_mode(0o644);
    header.set_size(said.len() as u64);
    header.set_cksum();
    builder.append(&header, said.as_bytes())
}

/// A single PAX extended header record (`<len> <key>=<value>\n`).
fn record(key: &str, value: &str) -> String {
    let rest = key.len() + value.len() + 3;
    let mut length = rest;
    while length != rest + length.to_string().len() {
        length = rest + length.to_string().len();
    }
    format!("{length} {key}={value}\n")
}

/// Parse strict PAX extended header records and return the `plombir-git root=`
/// value from the `comment` key, if present.
fn parse_pax_root(payload: &[u8]) -> Option<&str> {
    let mut rest = payload;
    while !rest.is_empty() {
        let space = rest.iter().position(|&b| b == b' ')?;
        let len: usize = std::str::from_utf8(&rest[..space]).ok()?.parse().ok()?;
        if len <= space + 1 || len > rest.len() {
            return None;
        }
        let line = &rest[space + 1..len];
        rest = &rest[len..];
        let line = line.strip_suffix(b"\n")?;
        let text = std::str::from_utf8(line).ok()?;
        let (key, value) = text.split_once('=')?;
        if key == "comment" {
            if let Some(root) = value.strip_prefix(ROOT) {
                return Some(root);
            }
        }
    }
    None
}

/// The directory `archive` says its files begin in; empty for an archive from
/// an older runner or without a global PAX header.
///
/// Only the very first tar entry is inspected, and only if it is a global PAX
/// header (`EntryType::XGlobalHeader`), which the runner writes before any job
/// file. Per-file PAX headers or later entries are never trusted.
pub(crate) fn read_root(archive: impl Read) -> io::Result<PathBuf> {
    let mut archive = tar::Archive::new(archive);
    let Some(first) = archive.entries()?.raw(true).next() else {
        return Ok(PathBuf::new());
    };
    let first = first?;
    if !first.header().entry_type().is_pax_global_extensions() {
        return Ok(PathBuf::new());
    }
    if first.size() > MOST_COMMENT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("artifact global PAX header exceeds {MOST_COMMENT} bytes"),
        ));
    }
    let mut bytes = Vec::new();
    first.take(MOST_COMMENT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MOST_COMMENT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("artifact global PAX header exceeds {MOST_COMMENT} bytes"),
        ));
    }
    let Some(root) = parse_pax_root(&bytes) else {
        return Ok(PathBuf::new());
    };
    if root.len() > MAX_ROOT_BYTES || root.contains(['\0', '\r', '\n']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("artifact root path is invalid: `{root}`"),
        ));
    }
    let inside = |part| matches!(part, Component::Normal(_));
    if !Path::new(root).components().all(inside) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the archive begins outside of itself, at `{root}`"),
        ));
    }
    Ok(PathBuf::from(root))
}

/// Put the files of the artifact in `archive` into the directory `into` of `workspace`,
/// which is made when it is not there. Existing files under the same names are replaced.
///
/// Enforces entry count and unpacked byte budgets, rejects symlinks escaping the
/// destination, hard links outside the archive, special files, and path traversal.
pub fn lay_within(
    archive: &Path,
    workspace: &Path,
    into: &Path,
    budget: &mut UnpackBudget,
    stop: &Stop,
) -> io::Result<()> {
    stop.check()?;
    let open = || std::fs::File::open(archive).map(io::BufReader::new);
    let root = read_root(open()?)?;
    crate::workspace_archive::unpack_artifact_part(
        open()?,
        &root,
        workspace,
        &plain(into),
        budget,
        stop,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace_archive::WorkspaceArchive;

    fn listed(id: i64, name: &str) -> ListedArtifact {
        ListedArtifact {
            id,
            name: name.to_owned(),
            size: 10,
            sha256: None,
        }
    }

    #[test]
    fn wanted_selects_latest_by_id_and_follows_v8_layout() {
        // Order intentionally reversed (newest first, as DB returns) and mixed.
        let list = vec![
            listed(5, "dist-linux"),
            listed(2, "dist-linux"),
            listed(4, "dist-mac"),
            listed(3, "SARIF file"),
        ];

        // Exact name → latest id, directly in `path`.
        let by_name = Wanted {
            name: Some("dist-linux".into()),
            pattern: None,
            path: "out".into(),
            merge: false,
        };
        let picked = by_name.select(&list).unwrap();
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].0.id, 5);
        assert_eq!(picked[0].1, PathBuf::from("out"));

        // Missing exact name → error.
        let missing = Wanted {
            name: Some("nope".into()),
            pattern: None,
            path: ".".into(),
            merge: false,
        };
        assert!(missing.select(&list).unwrap_err().contains("nope"));

        // Pattern matching 0 → Ok([]).
        let zero = Wanted {
            name: None,
            pattern: Some("win-*".into()),
            path: "out".into(),
            merge: false,
        };
        assert!(zero.select(&list).unwrap().is_empty());

        // Pattern matching 1 → directly in `path` (actions/download-artifact v8.0.2).
        let one = Wanted {
            name: None,
            pattern: Some("SARIF *".into()),
            path: "out".into(),
            merge: false,
        };
        let picked = one.select(&list).unwrap();
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].0.name, "SARIF file");
        assert_eq!(picked[0].1, PathBuf::from("out"));

        // Pattern matching >1, merge=false → `path/<name>`.
        let many = Wanted {
            name: None,
            pattern: Some("dist-*".into()),
            path: "out".into(),
            merge: false,
        };
        let picked = many.select(&list).unwrap();
        assert_eq!(picked.len(), 2);
        assert_eq!(picked[0].0.name, "dist-linux");
        assert_eq!(picked[0].1, PathBuf::from("out/dist-linux"));
        assert_eq!(picked[1].0.name, "dist-mac");
        assert_eq!(picked[1].1, PathBuf::from("out/dist-mac"));

        // Pattern matching >1, merge=true → directly in `path`.
        let merged = Wanted {
            merge: true,
            ..many
        };
        let picked = merged.select(&list).unwrap();
        assert_eq!(picked[0].1, PathBuf::from("out"));
        assert_eq!(picked[1].1, PathBuf::from("out"));

        // Both name and pattern → refused.
        let both = Wanted {
            name: Some("a".into()),
            pattern: Some("a*".into()),
            path: ".".into(),
            merge: false,
        };
        assert!(both.check().is_err());

        // Path escaping workspace → refused.
        for bad_path in ["../out", "/tmp/out", "~/out", "a/../b"] {
            let bad = Wanted {
                name: None,
                pattern: None,
                path: bad_path.into(),
                merge: false,
            };
            assert!(bad.check().is_err(), "{bad_path}");
        }
    }

    #[test]
    fn pax_root_roundtrips_and_ignores_per_file_comments() {
        let temp = tempfile::tempdir().unwrap();
        let ws = temp.path().join("ws");
        std::fs::create_dir_all(ws.join("dist")).unwrap();
        std::fs::write(ws.join("dist/app.whl"), b"wheel").unwrap();

        let paths = vec!["dist/*.whl".to_owned()];
        let mut archive = WorkspaceArchive::new(&ws, Vec::new())
            .unwrap()
            .of_an_artifact(&paths)
            .unwrap();
        archive.append_declared(&paths).unwrap();
        let bytes = archive.finish().unwrap();

        assert_eq!(read_root(bytes.as_slice()).unwrap(), PathBuf::from("dist"));

        // Per-file PAX comment (not global header) is ignored.
        let mut per_file = tar::Builder::new(Vec::new());
        per_file
            .append_pax_extensions([("comment", b"plombir-git root=evil".as_slice())])
            .unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_size(2);
        header.set_mode(0o644);
        header.set_cksum();
        per_file
            .append_data(&mut header, "a.txt", b"hi".as_slice())
            .unwrap();
        let bytes = per_file.into_inner().unwrap();
        assert_eq!(read_root(bytes.as_slice()).unwrap(), PathBuf::new());

        // Traversal inside global PAX root is refused.
        let mut evil = tar::Builder::new(Vec::new());
        let said = record("comment", &format!("{ROOT}../etc"));
        let mut header = tar::Header::new_ustar();
        header.set_path("pax_global_header").unwrap();
        header.set_entry_type(tar::EntryType::XGlobalHeader);
        header.set_mode(0o644);
        header.set_size(said.len() as u64);
        header.set_cksum();
        evil.append(&header, said.as_bytes()).unwrap();
        let bytes = evil.into_inner().unwrap();
        assert!(read_root(bytes.as_slice()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn lay_within_strips_root_and_enforces_symlink_and_budget_rules() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        let dst = temp.path().join("dst");
        std::fs::create_dir_all(src.join("dist/node_modules/.bin")).unwrap();
        std::fs::create_dir_all(src.join("dist/node_modules/pkg")).unwrap();
        std::fs::create_dir_all(src.join("dist/lib")).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("dist/node_modules/pkg/cli.js"), b"console.log(1)").unwrap();
        symlink("../pkg/cli.js", src.join("dist/node_modules/.bin/cli")).unwrap();
        std::fs::write(src.join("dist/lib/libfoo.so.1"), b"elf").unwrap();
        symlink("libfoo.so.1", src.join("dist/lib/libfoo.so")).unwrap();

        let archive_path = temp.path().join("ok.tar");
        let paths = vec!["dist".to_owned()];
        {
            let file = std::fs::File::create(&archive_path).unwrap();
            let mut ar = WorkspaceArchive::new(&src, file)
                .unwrap()
                .of_an_artifact(&paths)
                .unwrap();
            ar.append_declared(&paths).unwrap();
            ar.finish().unwrap();
        }

        let mut budget = UnpackBudget::for_step(Some(1024 * 1024));
        lay_within(
            &archive_path,
            &dst,
            Path::new("dist"),
            &mut budget,
            &Stop::default(),
        )
        .unwrap();
        // Stripped root: lands at dst/dist/lib/libfoo.so, NOT dst/dist/dist/lib/libfoo.so.
        assert!(!dst.join("dist/dist").exists());
        assert_eq!(
            std::fs::read(dst.join("dist/lib/libfoo.so")).unwrap(),
            b"elf"
        );
        assert_eq!(
            std::fs::read_link(dst.join("dist/node_modules/.bin/cli")).unwrap(),
            PathBuf::from("../pkg/cli.js")
        );

        // Escaping relative symlink (above `dist` root) must fail naming the symlink.
        symlink("../secret", src.join("dist/escape")).unwrap();
        let bad_rel = temp.path().join("bad_rel.tar");
        {
            let file = std::fs::File::create(&bad_rel).unwrap();
            let mut ar = WorkspaceArchive::new(&src, file)
                .unwrap()
                .of_an_artifact(&paths)
                .unwrap();
            ar.append_declared(&paths).unwrap();
            ar.finish().unwrap();
        }
        let mut budget = UnpackBudget::for_step(Some(1024 * 1024));
        let err = lay_within(
            &bad_rel,
            &dst,
            Path::new("out"),
            &mut budget,
            &Stop::default(),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("escape") && msg.contains("../secret"), "{msg}");
        std::fs::remove_file(src.join("dist/escape")).unwrap();

        // Absolute symlink must fail naming the symlink.
        symlink("/etc/passwd", src.join("dist/abslink")).unwrap();
        let bad_abs = temp.path().join("bad_abs.tar");
        {
            let file = std::fs::File::create(&bad_abs).unwrap();
            let mut ar = WorkspaceArchive::new(&src, file)
                .unwrap()
                .of_an_artifact(&paths)
                .unwrap();
            ar.append_declared(&paths).unwrap();
            ar.finish().unwrap();
        }
        let mut budget = UnpackBudget::for_step(Some(1024 * 1024));
        let err = lay_within(
            &bad_abs,
            &dst,
            Path::new("out"),
            &mut budget,
            &Stop::default(),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("abslink") && msg.contains("/etc/passwd"),
            "{msg}"
        );
        std::fs::remove_file(src.join("dist/abslink")).unwrap();

        // Entry count budget enforced.
        let mut tiny_entries = UnpackBudget {
            entries_left: 2,
            bytes_left: 1024 * 1024,
            max_bytes: 1024 * 1024,
        };
        let err = lay_within(
            &archive_path,
            &dst,
            Path::new("tiny"),
            &mut tiny_entries,
            &Stop::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("entries"), "{err}");

        // Byte budget enforced.
        let mut tiny_bytes = UnpackBudget {
            entries_left: 1000,
            bytes_left: 4,
            max_bytes: 4,
        };
        let err = lay_within(
            &archive_path,
            &dst,
            Path::new("tiny2"),
            &mut tiny_bytes,
            &Stop::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("byte"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn include_hidden_files_false_skips_dotfiles() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        let dst = temp.path().join("dst");
        std::fs::create_dir_all(src.join("out/.secret")).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("out/visible.txt"), b"ok").unwrap();
        std::fs::write(src.join("out/.env"), b"hidden").unwrap();
        std::fs::write(src.join("out/.secret/key"), b"hidden2").unwrap();

        let archive_path = temp.path().join("no_hidden.tar");
        let paths = vec!["out".to_owned()];
        {
            let file = std::fs::File::create(&archive_path).unwrap();
            let mut ar = WorkspaceArchive::new(&src, file)
                .unwrap()
                .include_hidden_files(false)
                .of_an_artifact(&paths)
                .unwrap();
            ar.append_declared(&paths).unwrap();
            ar.finish().unwrap();
        }
        let mut budget = UnpackBudget::for_step(Some(1024 * 1024));
        lay_within(
            &archive_path,
            &dst,
            Path::new("."),
            &mut budget,
            &Stop::default(),
        )
        .unwrap();
        assert_eq!(std::fs::read(dst.join("visible.txt")).unwrap(), b"ok");
        assert!(!dst.join(".env").exists());
        assert!(!dst.join(".secret").exists());
    }
}
