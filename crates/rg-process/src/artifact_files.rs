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
        #[cfg(windows)]
        check_windows_download_path(Path::new(&self.path))?;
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

/// Validate every normal component of a download `path:` against Windows
/// reserved device names and trailing dots/spaces so failures produce a clear
/// message instead of a raw OS error.
pub fn check_windows_download_path(path: &Path) -> Result<(), String> {
    for component in path.components() {
        if let Component::Normal(part) = component {
            if let Some(name) = part.to_str() {
                crate::kept_files::check_windows_component_name("download path component", name)?;
            }
        }
    }
    Ok(())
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
/// Check entry and byte budgets, link targets within the archive and allowed
/// file types. Links already in the workspace may redirect writes outside `into`
/// within the workspace.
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

        // Round 3 M2: when ONLY hidden files match, Kept::SkippedHidden names
        // hidden files and hints `include-hidden-files: true`.
        let only_hidden_dir = temp.path().join("only_hidden_ws");
        std::fs::create_dir_all(only_hidden_dir.join("dist")).unwrap();
        std::fs::create_dir_all(only_hidden_dir.join(".git")).unwrap();
        std::fs::write(only_hidden_dir.join("dist/.env"), b"secret").unwrap();
        std::fs::write(only_hidden_dir.join(".git/config"), b"cfg").unwrap();

        for (paths, expect_hidden_hint) in [
            (vec!["dist/.env".to_owned()], true),
            (vec!["dist".to_owned()], true),
            (vec![".missing".to_owned()], false),
            (vec!["dist/*.txt".to_owned()], false),
        ] {
            let mut ar = WorkspaceArchive::new(&only_hidden_dir, Vec::new())
                .unwrap()
                .include_hidden_files(false);
            let kept = ar.append_declared(&paths).unwrap();
            let msg = kept.is_no_artifact(&paths).expect("must report empty");
            assert_eq!(
                msg.contains("include-hidden-files: true"),
                expect_hidden_hint,
                "paths={paths:?}, kept={kept:?}, msg={msg}"
            );
        }
    }

    #[test]
    fn windows_download_path_rejects_reserved_names_with_clear_error() {
        for bad in [
            "CON",
            "out/NUL",
            "a/COM1.txt",
            "sub/trailing.",
            "out/space ",
        ] {
            let err = check_windows_download_path(Path::new(bad)).unwrap_err();
            assert!(
                err.contains("download path component") && err.contains("Windows"),
                "{bad}: {err}"
            );
        }
        for ok in [".", "out", "dist/linux-x64", "SARIF file/sub"] {
            assert_eq!(check_windows_download_path(Path::new(ok)), Ok(()), "{ok}");
        }
    }

    /// Round 2 #1: non-Unix portable unpacker preserves hard links without
    /// expanding them into full copies, enforces `UnpackBudget` and `Stop`,
    /// and cleans `<workspace>.unpacked` on exit.
    #[cfg(unix)]
    #[test]
    fn portable_unpack_preserves_hard_links_enforces_budget_and_stop_and_cleans_unpacked_dir() {
        use std::os::unix::fs::MetadataExt as _;

        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        let dst = temp.path().join("dst");
        std::fs::create_dir_all(src.join("dist")).unwrap();
        std::fs::create_dir_all(&dst).unwrap();

        // 1 file of 256 KiB + 64 hard links = 16 MiB if expanded, 256 KiB if preserved.
        let payload = vec![b'X'; 256 * 1024];
        std::fs::write(src.join("dist/blob.bin"), &payload).unwrap();
        for i in 0..64 {
            std::fs::hard_link(
                src.join("dist/blob.bin"),
                src.join(format!("dist/link-{i:02}.bin")),
            )
            .unwrap();
        }

        let archive_path = temp.path().join("hardlinks.tar");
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

        // Budget is 1 MiB — far smaller than 65 * 256 KiB = 16.25 MiB if hard links were expanded.
        let mut budget = UnpackBudget::for_step(Some(1024 * 1024));
        let open = || std::fs::File::open(&archive_path).map(io::BufReader::new);
        let root = read_root(open().unwrap()).unwrap();
        crate::workspace_archive::unpack_artifact_part_portable(
            open().unwrap(),
            &root,
            &dst,
            Path::new("out"),
            &mut budget,
            &Stop::default(),
        )
        .unwrap();

        let base_meta = std::fs::metadata(dst.join("out/blob.bin")).unwrap();
        assert_eq!(base_meta.len(), payload.len() as u64);
        for i in 0..64 {
            let link_meta = std::fs::metadata(dst.join(format!("out/link-{i:02}.bin"))).unwrap();
            assert_eq!(
                (link_meta.dev(), link_meta.ino()),
                (base_meta.dev(), base_meta.ino()),
                "hard link {i} was expanded into a separate file"
            );
        }
        // Only the single 256 KiB file was charged against the 1 MiB budget.
        assert_eq!(budget.bytes_left, 1024 * 1024 - payload.len() as u64);
        // Temporary staging directory uses `.unpacked` (BESIDE_A_WORKSPACE) and is removed.
        assert!(!crate::job_directory::unpacked_beside(&dst).exists());

        // Budget smaller than the single file fails cleanly.
        let mut too_small = UnpackBudget::for_step(Some(64 * 1024));
        let err = crate::workspace_archive::unpack_artifact_part_portable(
            open().unwrap(),
            &root,
            &dst,
            Path::new("over"),
            &mut too_small,
            &Stop::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("byte"), "{err}");
        assert!(!crate::job_directory::unpacked_beside(&dst).exists());

        // Triggered Stop aborts unpacking immediately.
        let guard = crate::packing::StopOnDrop::default();
        let stop = guard.stop();
        drop(guard);
        let mut budget = UnpackBudget::for_step(Some(2 * 1024 * 1024));
        let err = crate::workspace_archive::unpack_artifact_part_portable(
            open().unwrap(),
            &root,
            &dst,
            Path::new("stopped"),
            &mut budget,
            &stop,
        )
        .unwrap_err();
        assert!(err.to_string().contains("stopped"), "{err}");
        assert!(!crate::job_directory::unpacked_beside(&dst).exists());
    }

    /// Round 2 #2: artifacts containing read-only (`0o555`) or closed
    /// (`0o444`/`0o111`/`0o000`) directories unpack into both non-empty and
    /// empty `into` paths and preserve their original permissions.
    #[cfg(unix)]
    #[test]
    fn lay_within_unpacks_read_only_and_closed_directories_and_restores_modes() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tempfile::tempdir().unwrap();
        let dst = temp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();

        let archive_path = temp.path().join("readonly.tar");
        {
            let file = std::fs::File::create(&archive_path).unwrap();
            let mut builder = tar::Builder::new(file);
            write_root(&mut builder, &["dist".to_owned()], |_| false).unwrap();

            let dir_hdr = |builder: &mut tar::Builder<std::fs::File>, path: &str, mode: u32| {
                let mut h = tar::Header::new_gnu();
                h.set_entry_type(tar::EntryType::Directory);
                h.set_size(0);
                h.set_mode(mode);
                h.set_cksum();
                builder.append_data(&mut h, path, io::empty()).unwrap();
            };
            let file_hdr = |builder: &mut tar::Builder<std::fs::File>, path: &str, body: &[u8]| {
                let mut h = tar::Header::new_gnu();
                h.set_entry_type(tar::EntryType::Regular);
                h.set_size(body.len() as u64);
                h.set_mode(0o444);
                h.set_cksum();
                builder.append_data(&mut h, path, body).unwrap();
            };

            dir_hdr(&mut builder, "dist", 0o555);
            file_hdr(&mut builder, "dist/file.txt", b"readonly-ok");
            dir_hdr(&mut builder, "dist/sub444", 0o444);
            dir_hdr(&mut builder, "dist/sub111", 0o111);
            dir_hdr(&mut builder, "dist/sub000", 0o000);
            builder.finish().unwrap();
        }

        // Unpack into non-empty `into` (`out`).
        let mut budget = UnpackBudget::for_step(Some(1024 * 1024));
        lay_within(
            &archive_path,
            &dst,
            Path::new("out"),
            &mut budget,
            &Stop::default(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read(dst.join("out/file.txt")).unwrap(),
            b"readonly-ok"
        );
        assert_eq!(
            std::fs::symlink_metadata(dst.join("out"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o555
        );
        assert_eq!(
            std::fs::symlink_metadata(dst.join("out/sub444"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o444
        );
        assert_eq!(
            std::fs::symlink_metadata(dst.join("out/sub111"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o111
        );
        assert_eq!(
            std::fs::symlink_metadata(dst.join("out/sub000"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o000
        );

        // Also unpack into empty `into` (`.`) on a fresh workspace.
        let dst2 = temp.path().join("dst2");
        std::fs::create_dir_all(&dst2).unwrap();
        let mut budget = UnpackBudget::for_step(Some(1024 * 1024));
        lay_within(
            &archive_path,
            &dst2,
            Path::new("."),
            &mut budget,
            &Stop::default(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read(dst2.join("file.txt")).unwrap(),
            b"readonly-ok"
        );
        assert_eq!(
            std::fs::symlink_metadata(dst2.join("sub000"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o000
        );

        // Clean up read-only/0o000 directories cleanly via `job_directory::remove`.
        crate::job_directory::remove(&dst).unwrap();
        crate::job_directory::remove(&dst2).unwrap();
    }

    /// Round 3 H1 + M1 + M5:
    /// - H1: untrusted tar with a symlink + closed directory (`0o555`) through
    ///   that symlink cannot create directories outside `destination` or through
    ///   an intra-archive symlink.
    /// - M1: `..` after any normal segment (`d/../../..`, `pivot/../../../..`)
    ///   is refused immediately so neither symlink replacement nor file-to-symlink
    ///   replacement across multiple artifacts can escape; normal relative links
    ///   (`node_modules/.bin`, `libfoo.so`, macOS frameworks `Versions/Current/X`)
    ///   remain permitted.
    /// - M5: closed ancestor directories above `root` (`a/` at `0o555`/`0o000`
    ///   when `root = "a/dist"`) do not break `rename_directory`, and portable
    ///   unpack preserves root mode and reports `NotADirectory` on dangling links.
    #[cfg(unix)]
    #[test]
    fn lay_within_enforces_h1_m1_and_m5_unpack_invariants() {
        use std::os::unix::fs::{symlink, PermissionsExt as _};

        let make_link_tar = |path: &Path, entries: &[(&str, &str)]| {
            let file = std::fs::File::create(path).unwrap();
            let mut builder = tar::Builder::new(file);
            for (link_path, target) in entries {
                let mut h = tar::Header::new_gnu();
                h.set_entry_type(tar::EntryType::Symlink);
                h.set_size(0);
                h.set_mode(0o777);
                builder.append_link(&mut h, link_path, target).unwrap();
            }
            builder.finish().unwrap();
        };

        let temp = tempfile::tempdir().unwrap();
        let ws = temp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        // M1: multi-artifact pivot + escape (`pivot/../../../..`) refused.
        let art1 = temp.path().join("art1.tar");
        make_link_tar(&art1, &[("a/b/c/pivot", "../../..")]);
        let art2 = temp.path().join("art2.tar");
        make_link_tar(&art2, &[("a/b/c/escape", "pivot/../../../..")]);
        let mut budget = UnpackBudget::for_step(Some(1024 * 1024));
        lay_within(&art1, &ws, Path::new("."), &mut budget, &Stop::default()).unwrap();
        let err =
            lay_within(&art2, &ws, Path::new("."), &mut budget, &Stop::default()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
        assert!(err.to_string().contains("leading `..`"), "{err}");
        assert!(std::fs::symlink_metadata(ws.join("a/b/c/escape")).is_err());

        // M1 Variant 1 & Variant 2: `d/../../..` refused even if `d` exists in
        // the same archive as a symlink (`d -> .`) or regular file.
        let repl_attack = temp.path().join("repl.tar");
        make_link_tar(
            &repl_attack,
            &[("a/b/c/d", "."), ("a/b/c/escape", "d/../../..")],
        );
        let err = lay_within(
            &repl_attack,
            &ws,
            Path::new("."),
            &mut budget,
            &Stop::default(),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
        assert!(err.to_string().contains("leading `..`"), "{err}");

        // M1: ordinary relative symlinks pass (node_modules/.bin, .so, macOS framework).
        let ok_links = temp.path().join("ok_links.tar");
        make_link_tar(
            &ok_links,
            &[
                ("node_modules/.bin/cli", "../pkg/cli.js"),
                ("lib/libfoo.so", "libfoo.so.1"),
                ("Foo.framework/Versions/Current", "A"),
                ("Foo.framework/Foo", "Versions/Current/Foo"),
                ("a/b/c/rel", "../../lib/libfoo.so"),
            ],
        );
        lay_within(
            &ok_links,
            &ws,
            Path::new("."),
            &mut budget,
            &Stop::default(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_link(ws.join("Foo.framework/Foo")).unwrap(),
            PathBuf::from("Versions/Current/Foo")
        );

        // H1: tar with symlink `s -> real` followed by closed dir `s/sub` (0o555)
        // must NOT create `real/sub` by following symlink `s`.
        let h1_tar = temp.path().join("h1.tar");
        {
            let file = std::fs::File::create(&h1_tar).unwrap();
            let mut builder = tar::Builder::new(file);
            let mut d = tar::Header::new_gnu();
            d.set_entry_type(tar::EntryType::Directory);
            d.set_size(0);
            d.set_mode(0o755);
            d.set_cksum();
            builder.append_data(&mut d, "real", io::empty()).unwrap();
            let mut l = tar::Header::new_gnu();
            l.set_entry_type(tar::EntryType::Symlink);
            l.set_size(0);
            l.set_mode(0o777);
            builder.append_link(&mut l, "s", "real").unwrap();
            let mut closed = tar::Header::new_gnu();
            closed.set_entry_type(tar::EntryType::Directory);
            closed.set_size(0);
            closed.set_mode(0o555);
            closed.set_cksum();
            builder
                .append_data(&mut closed, "s/sub", io::empty())
                .unwrap();
            builder.finish().unwrap();
        }
        let h1_ws = temp.path().join("h1_ws");
        std::fs::create_dir_all(&h1_ws).unwrap();
        let err = lay_within(
            &h1_tar,
            &h1_ws,
            Path::new("."),
            &mut budget,
            &Stop::default(),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
        assert!(!h1_ws.join("real/sub").exists());

        // M5: closed ancestor above `root` (`a/` at 0o555 or 0o000 when root="a/dist")
        // does not cause EACCES on rename, and portable unpack preserves `0o555` on
        // newly created `target_dir` and returns NotADirectory on dangling symlinks.
        let m5_tar = temp.path().join("m5.tar");
        {
            let file = std::fs::File::create(&m5_tar).unwrap();
            let mut builder = tar::Builder::new(file);
            write_root(&mut builder, &["a/dist".to_owned()], |_| false).unwrap();
            for (dir, mode) in [("a", 0o000), ("a/dist", 0o555)] {
                let mut h = tar::Header::new_gnu();
                h.set_entry_type(tar::EntryType::Directory);
                h.set_size(0);
                h.set_mode(mode);
                h.set_cksum();
                builder.append_data(&mut h, dir, io::empty()).unwrap();
            }
            let mut f = tar::Header::new_gnu();
            f.set_entry_type(tar::EntryType::Regular);
            f.set_size(2);
            f.set_mode(0o444);
            f.set_cksum();
            builder
                .append_data(&mut f, "a/dist/x", b"ok".as_slice())
                .unwrap();
            builder.finish().unwrap();
        }
        let m5_ws = temp.path().join("m5_ws");
        std::fs::create_dir_all(&m5_ws).unwrap();
        lay_within(
            &m5_tar,
            &m5_ws,
            Path::new("out"),
            &mut budget,
            &Stop::default(),
        )
        .unwrap();
        assert_eq!(std::fs::read(m5_ws.join("out/x")).unwrap(), b"ok");
        assert_eq!(
            std::fs::symlink_metadata(m5_ws.join("out"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o555
        );

        let m5_port = temp.path().join("m5_port");
        std::fs::create_dir_all(&m5_port).unwrap();
        let open = || std::fs::File::open(&m5_tar).map(io::BufReader::new);
        let root = read_root(open().unwrap()).unwrap();
        crate::workspace_archive::unpack_artifact_part_portable(
            open().unwrap(),
            &root,
            &m5_port,
            Path::new("out"),
            &mut budget,
            &Stop::default(),
        )
        .unwrap();
        assert_eq!(
            std::fs::symlink_metadata(m5_port.join("out"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o555
        );

        // Dangling symlink in workspace collides with directory `into` -> NotADirectory.
        let m5_dang = temp.path().join("m5_dang");
        std::fs::create_dir_all(&m5_dang).unwrap();
        symlink("missing_target", m5_dang.join("out")).unwrap();
        let err = crate::workspace_archive::unpack_artifact_part_portable(
            open().unwrap(),
            &root,
            &m5_dang,
            Path::new("out"),
            &mut budget,
            &Stop::default(),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotADirectory, "{err}");

        crate::job_directory::remove(&m5_ws).unwrap();
        crate::job_directory::remove(&m5_port).unwrap();
    }

    /// Round 2 6e: FIFO special files and GNU sparse bombs exceeding
    /// `UnpackBudget` are rejected before writing bytes past the limit.
    #[cfg(unix)]
    #[test]
    fn lay_within_rejects_fifo_and_gnu_sparse_bomb() {
        let temp = tempfile::tempdir().unwrap();
        let dst = temp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();

        // 1. FIFO entry is refused.
        let fifo_tar = temp.path().join("fifo.tar");
        {
            let file = std::fs::File::create(&fifo_tar).unwrap();
            let mut builder = tar::Builder::new(file);
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Fifo);
            h.set_size(0);
            h.set_mode(0o644);
            h.set_cksum();
            builder.append_data(&mut h, "pipe", io::empty()).unwrap();
            builder.finish().unwrap();
        }
        let mut budget = UnpackBudget::for_step(Some(1024 * 1024));
        let err = lay_within(
            &fifo_tar,
            &dst,
            Path::new("."),
            &mut budget,
            &Stop::default(),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
        assert!(err.to_string().contains("unsupported file type"), "{err}");

        // 2. GNU sparse bomb: valid ~2 KiB GNU sparse tar declaring a 1 GiB
        // real size (1 real byte at offset 1 GiB - 1).
        let sparse_tar = temp.path().join("sparse.tar");
        {
            let mut raw = vec![0u8; 512 * 4]; // header + 1 data block + 2 zero EOF blocks
            let hdr = &mut raw[..512];
            hdr[..10].copy_from_slice(b"bomb.bin\0\0");
            hdr[100..108].copy_from_slice(b"0000644\0");
            hdr[108..116].copy_from_slice(b"0000000\0");
            hdr[116..124].copy_from_slice(b"0000000\0");
            hdr[124..136].copy_from_slice(b"00000000001\0"); // 1 data byte in tar
            hdr[136..148].copy_from_slice(b"00000000000\0");
            hdr[156] = b'S'; // GNU sparse entry type
            hdr[257..263].copy_from_slice(b"ustar ");
            hdr[263..265].copy_from_slice(b" \0");
            // First GNU sparse descriptor at offset 386: offset (12 bytes) + numbytes (12 bytes).
            // Offset = 1 GiB - 1 = 0o7777777777, numbytes = 1.
            hdr[386..398].copy_from_slice(b"07777777777\0");
            hdr[398..410].copy_from_slice(b"00000000001\0");
            // GNU sparse `realsize` at offset 483..495: 1 GiB = 010000000000 octal.
            hdr[483..495].copy_from_slice(b"10000000000\0");
            hdr[148..156].fill(b' ');
            let sum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
            let chk = format!("{sum:06o}\0 ");
            hdr[148..156].copy_from_slice(chk.as_bytes());
            raw[512] = b'Z'; // the single real byte
            std::fs::write(&sparse_tar, &raw).unwrap();
        }
        let mut budget = UnpackBudget::for_step(Some(1024 * 1024));
        let err = lay_within(
            &sparse_tar,
            &dst,
            Path::new("."),
            &mut budget,
            &Stop::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("byte"), "{err}");
        assert!(!dst.join("bomb.bin").exists());
    }
}
