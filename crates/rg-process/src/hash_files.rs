//! `hashFiles(...)` expression function evaluated on the runner against the job's workspace.
//!
//! Parity target:
//! - `actions/runner`: `src/Runner.Worker/Expressions/HashFilesFunction.cs` and
//!   `src/Misc/expressionFunc/hashFiles/src/hashFiles.ts`
//! - `actions/toolkit`: `packages/glob/src/internal-globber.ts` and
//!   `packages/glob/src/internal-glob-options-helper.ts`
//!
//! Security model:
//! - The runner executes on the host while the workspace is written by an untrusted job.
//! - On Unix every directory is held open and walked via `openat` (`O_NOFOLLOW | O_DIRECTORY`)
//!   and every matched file is opened via `openat` (`O_RDONLY | O_NOFOLLOW | O_NONBLOCK |
//!   O_NOCTTY | O_CLOEXEC`) followed by `fstat` (`is_file()`). FIFOs, sockets, and device
//!   nodes are never opened blocking and are skipped safely.
//! - Symlinks are not followed by default (`followSymbolicLinks = false`); when the optional
//!   first argument `--follow-symbolic-links` is passed, symlinks are resolved strictly inside
//!   the workspace root (any link escaping the workspace is ignored, matching `hashFiles.ts`,
//!   and directory cycles are skipped).
//! - Hidden files and directories (leading `.`) are included, matching `@actions/glob`'s
//!   default `excludeHiddenFiles: false`.
//! - Directory entries are sorted lexicographically so traversal order and the resulting hash
//!   are deterministic across filesystems.
//! - Hard limits cap file count, total bytes hashed, visited entries, patterns, and job
//!   cancellation / deadline via [`Stop`].

use std::io::Read as _;
use std::path::{Component, Path};

use sha2::{Digest as _, Sha256};

use crate::kept_paths::{Selection, MAX_PATTERN_BYTES};
use crate::packing::Stop;

/// Maximum number of regular files hashed in one `hashFiles()` call.
pub const MAX_HASH_FILES: usize = 50_000;

/// Maximum total file bytes read in one `hashFiles()` call (1 GiB).
pub const MAX_HASH_BYTES: u64 = 1024 * 1024 * 1024;

/// Maximum directory entries visited in one `hashFiles()` call.
pub const MAX_HASH_VISITED: u64 = 500_000;

/// Maximum number of glob patterns accepted in one `hashFiles()` call.
pub const MAX_HASH_PATTERNS: usize = 64;

/// Maximum number of `hashFiles()` calls allowed in one step or built-in action.
pub const MAX_HASH_CALLS_PER_STEP: usize = 32;

/// Streaming read buffer size per file (64 KiB).
const READ_CHUNK_BYTES: usize = 64 * 1024;

/// Compute the GitHub Actions `hashFiles(...)` SHA-256 hex digest for `patterns`
/// inside `workspace`, bounded by `stop` (job deadline / cancellation) and the
/// safety limits above.
///
/// Returns `Ok(String::new())` when zero regular files match (matching GitHub).
pub fn hash_files(workspace: &Path, patterns: &[String], stop: &Stop) -> Result<String, String> {
    if patterns.is_empty() {
        return Err("hashFiles() requires at least one pattern".to_owned());
    }
    let mut follow_symlinks = false;
    let mut raw_patterns = Vec::new();
    for (index, arg) in patterns.iter().enumerate() {
        if index == 0 && arg.starts_with("--") {
            if arg.eq_ignore_ascii_case("--follow-symbolic-links") {
                follow_symlinks = true;
                continue;
            }
            return Err(format!(
                "invalid hashFiles() option '{arg}'; only '--follow-symbolic-links' is supported"
            ));
        }
        // Match HashFilesFunction.cs (joins args with newline) + DefaultGlobber.create
        // (splits on CR/LF, trims each line, skips empty lines and `#` comments).
        for line in arg.split(['\n', '\r']) {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if trimmed.contains('\0') {
                return Err("hashFiles() pattern must not contain NUL".to_owned());
            }
            if trimmed.len() > MAX_PATTERN_BYTES {
                return Err(format!(
                    "hashFiles() pattern exceeds {MAX_PATTERN_BYTES} bytes"
                ));
            }
            raw_patterns.push(trimmed.to_owned());
        }
    }
    if raw_patterns.len() > MAX_HASH_PATTERNS {
        return Err(format!(
            "hashFiles() accepts at most {MAX_HASH_PATTERNS} patterns, got {}",
            raw_patterns.len()
        ));
    }

    // Filter patterns to workspace-local ones. Patterns pointing outside the
    // workspace (absolute, `~`, or `..`) match nothing under GITHUB_WORKSPACE,
    // mirroring `hashFiles.ts`'s workspace prefix check without ever touching
    // paths outside `workspace`.
    let mut usable = Vec::new();
    let mut has_positive = false;
    for raw in raw_patterns {
        let (negated, body) = match raw.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, raw.as_str()),
        };
        if body.is_empty() {
            continue;
        }
        #[cfg(windows)]
        let normalized_body = body.replace('\\', "/");
        #[cfg(not(windows))]
        let normalized_body = body.to_owned();
        if normalized_body == "~" || normalized_body.starts_with("~/") {
            continue;
        }
        let path = Path::new(&normalized_body);
        let inside = path
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir));
        if !inside {
            continue;
        }
        let line = if negated {
            format!("!{normalized_body}")
        } else {
            has_positive = true;
            normalized_body
        };
        usable.push(line);
    }

    if !has_positive {
        return Ok(String::new());
    }

    let workspace_canonical = workspace.canonicalize().map_err(|error| {
        format!(
            "hashFiles() could not resolve workspace `{}`: {error}",
            workspace.display()
        )
    })?;

    let mut selection = Selection::read(&usable, |_| false)?;
    let mut state = HashState {
        outer: Sha256::new(),
        files: 0,
        bytes: 0,
        visited: 0,
        buf: vec![0u8; READ_CHUNK_BYTES],
        stop,
    };

    let top = selection.top();
    if selection.keeps(&top) || selection.leads_on(&top) {
        #[cfg(unix)]
        unix_walk::walk(
            &workspace_canonical,
            &mut selection,
            &top,
            follow_symlinks,
            &mut state,
        )?;
        #[cfg(not(unix))]
        fallback_walk::walk(
            &workspace_canonical,
            &mut selection,
            &top,
            follow_symlinks,
            &mut state,
        )?;
    }

    if state.files == 0 {
        return Ok(String::new());
    }
    let digest = state.outer.finalize();
    Ok(hex_lower(&digest))
}

struct HashState<'a> {
    outer: Sha256,
    files: usize,
    bytes: u64,
    visited: u64,
    buf: Vec<u8>,
    stop: &'a Stop,
}

impl HashState<'_> {
    fn check_stop(&self) -> Result<(), String> {
        self.stop
            .check()
            .map_err(|_| "hashFiles() stopped because the job ended or timed out".to_owned())
    }

    fn count_visit(&mut self) -> Result<(), String> {
        self.visited += 1;
        if self.visited > MAX_HASH_VISITED {
            return Err(format!(
                "hashFiles() inspected more than {MAX_HASH_VISITED} workspace entries"
            ));
        }
        self.check_stop()
    }

    fn hash_regular_file(&mut self, mut file: std::fs::File) -> Result<(), String> {
        self.check_stop()?;
        if self.files >= MAX_HASH_FILES {
            return Err(format!(
                "hashFiles() matched more than {MAX_HASH_FILES} files"
            ));
        }
        let mut inner = Sha256::new();
        loop {
            self.check_stop()?;
            let read = file
                .read(&mut self.buf)
                .map_err(|error| format!("hashFiles() failed to read file: {error}"))?;
            if read == 0 {
                break;
            }
            self.bytes = self
                .bytes
                .checked_add(read as u64)
                .filter(|total| *total <= MAX_HASH_BYTES)
                .ok_or_else(|| {
                    format!(
                        "hashFiles() exceeded the {} MiB read limit",
                        MAX_HASH_BYTES / (1024 * 1024)
                    )
                })?;
            inner.update(&self.buf[..read]);
        }
        self.outer.update(inner.finalize());
        self.files += 1;
        Ok(())
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        write!(&mut out, "{byte:02x}").expect("writing hex into String cannot fail");
    }
    out
}

#[cfg(unix)]
mod unix_walk {
    use std::os::unix::fs::MetadataExt as _;
    use std::path::Path;

    use rustix::fs::FileType;
    use rustix::io::Errno;

    use crate::ci_steps::CONTAINER_WORKSPACE;
    use crate::job_directory::unix::{self as held, Directory, Found, NotFound, MOST_LEVELS};
    use crate::kept_paths::{Place, Selection};

    use super::HashState;

    pub(super) fn walk(
        workspace: &Path,
        selection: &mut Selection,
        top: &Place,
        follow_symlinks: bool,
        state: &mut HashState<'_>,
    ) -> Result<(), String> {
        let root = Directory::open(workspace).map_err(|error| {
            format!(
                "hashFiles() could not open workspace `{}`: {error}",
                workspace.display()
            )
        })?;
        let root_meta = root
            .metadata()
            .map_err(|error| format!("hashFiles() could not stat workspace: {error}"))?;
        let mut ancestors = vec![(root_meta.dev(), root_meta.ino())];
        let names = [workspace, Path::new(CONTAINER_WORKSPACE)];
        walk_dir(
            &root,
            &names,
            Path::new(""),
            &root,
            top,
            0,
            follow_symlinks,
            &mut ancestors,
            selection,
            state,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_dir(
        root: &Directory,
        root_names: &[&Path],
        relative: &Path,
        dir: &Directory,
        place: &Place,
        depth: usize,
        follow_symlinks: bool,
        ancestors: &mut Vec<(u64, u64)>,
        selection: &mut Selection,
        state: &mut HashState<'_>,
    ) -> Result<(), String> {
        state.check_stop()?;
        if depth >= MOST_LEVELS {
            return Err(format!(
                "hashFiles() exceeded maximum directory depth ({MOST_LEVELS})"
            ));
        }
        let _deep = held::wait_to_go_deep(depth);
        let mut entries = dir.names().map_err(|error| {
            format!(
                "hashFiles() could not list directory `{}`: {error}",
                relative.display()
            )
        })?;
        // Sort directory entries lexicographically for deterministic hashing across filesystems.
        entries.sort();

        for name in entries {
            state.count_visit()?;
            let child_place = selection.enter(place, &name)?;
            let keep = selection.keeps(&child_place);
            let descend = keep || selection.leads_on(&child_place);
            if !descend {
                continue;
            }
            let child_rel = relative.join(&name);
            let stat = match dir.stat(&name) {
                Ok(stat) => stat,
                Err(Errno::NOENT) => continue,
                Err(error) => {
                    return Err(format!(
                        "hashFiles() could not stat entry at `{}`: {error}",
                        child_rel.display()
                    ));
                }
            };
            let kind = FileType::from_raw_mode(stat.st_mode);
            match kind {
                FileType::Directory => {
                    let child_dir = match dir.directory(&name) {
                        Ok(child_dir) => child_dir,
                        Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP | Errno::MLINK) => continue,
                        Err(error) => {
                            return Err(format!(
                                "hashFiles() could not open directory at `{}`: {error}",
                                child_rel.display()
                            ));
                        }
                    };
                    let meta = child_dir.metadata().map_err(|error| {
                        format!(
                            "hashFiles() could not stat directory at `{}`: {error}",
                            child_rel.display()
                        )
                    })?;
                    let id = (meta.dev(), meta.ino());
                    if ancestors.contains(&id) {
                        continue;
                    }
                    ancestors.push(id);

                    let res = walk_dir(
                        root,
                        root_names,
                        &child_rel,
                        &child_dir,
                        &child_place,
                        depth + 1,
                        follow_symlinks,
                        ancestors,
                        selection,
                        state,
                    );
                    ancestors.pop();
                    res?;
                }
                FileType::RegularFile => {
                    if !keep {
                        continue;
                    }
                    match dir.file(&name) {
                        Ok(Some(file)) => state
                            .hash_regular_file(file)
                            .map_err(|why| format!("{}: {why}", child_rel.display()))?,
                        Ok(None) => continue,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(error) => {
                            return Err(format!(
                                "hashFiles() could not open file at `{}`: {error}",
                                child_rel.display()
                            ));
                        }
                    }
                }
                FileType::Symlink if follow_symlinks => {
                    match root.find(&child_rel, root_names) {
                        Ok(Found::File(file)) if keep => state
                            .hash_regular_file(file)
                            .map_err(|why| format!("{}: {why}", child_rel.display()))?,
                        Ok(Found::Directory(child_dir)) => {
                            let meta = child_dir.metadata().map_err(|error| {
                                format!("hashFiles() could not stat symlinked directory at `{}`: {error}",child_rel.display())
                            })?;
                            let id = (meta.dev(), meta.ino());
                            if ancestors.contains(&id) {
                                continue;
                            }
                            ancestors.push(id);
                            let res = walk_dir(
                                root,
                                root_names,
                                &child_rel,
                                &child_dir,
                                &child_place,
                                depth + 1,
                                follow_symlinks,
                                ancestors,
                                selection,
                                state,
                            );
                            ancestors.pop();
                            res?;
                        }
                        // Broken link, non-regular target, or target outside workspace:
                        // ignored safely, matching `hashFiles.ts`.
                        Ok(Found::File(_) | Found::Other)
                        | Err(NotFound::Absent | NotFound::Outside(_)) => continue,
                        Err(NotFound::Error(error)) => {
                            return Err(format!(
                                "hashFiles() could not follow symlink at `{}`: {error}",
                                child_rel.display()
                            ));
                        }
                    }
                }
                // Symlink when follow_symlinks == false, FIFO, socket, device: skip safely.
                _ => continue,
            }
        }
        Ok(())
    }
}

#[cfg(any(not(unix), test))]
mod fallback_walk {
    use std::path::{Path, PathBuf};

    use crate::kept_paths::{Place, Selection};

    use super::HashState;

    const MAX_DEPTH: usize = 256;

    pub(super) fn walk(
        workspace: &Path,
        selection: &mut Selection,
        top: &Place,
        follow_symlinks: bool,
        state: &mut HashState<'_>,
    ) -> Result<(), String> {
        let mut ancestors = vec![workspace.to_path_buf()];
        walk_dir(
            workspace,
            workspace,
            top,
            0,
            follow_symlinks,
            &mut ancestors,
            selection,
            state,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_dir(
        workspace: &Path,
        dir: &Path,
        place: &Place,
        depth: usize,
        follow_symlinks: bool,
        ancestors: &mut Vec<PathBuf>,
        selection: &mut Selection,
        state: &mut HashState<'_>,
    ) -> Result<(), String> {
        state.check_stop()?;
        if depth >= MAX_DEPTH {
            return Err(format!(
                "hashFiles() exceeded maximum directory depth ({MAX_DEPTH})"
            ));
        }
        let read_dir = std::fs::read_dir(dir).map_err(|error| {
            format!(
                "hashFiles() could not list directory {}: {error}",
                dir.strip_prefix(workspace).unwrap_or(dir).display()
            )
        })?;
        let mut names = Vec::new();
        for entry in read_dir {
            let entry = entry
                .map_err(|error| format!("hashFiles() could not read directory entry: {error}"))?;
            names.push(entry.file_name());
        }
        names.sort();

        for name in names {
            state.count_visit()?;
            let child_place = selection.enter(place, &name)?;
            let keep = selection.keeps(&child_place);
            let descend = keep || selection.leads_on(&child_place);
            if !descend {
                continue;
            }
            let child_path = dir.join(&name);
            let relative = child_path
                .strip_prefix(workspace)
                .unwrap_or(&child_path)
                .to_path_buf();
            let sym_meta = match std::fs::symlink_metadata(&child_path) {
                Ok(meta) => meta,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(format!(
                        "hashFiles() could not stat entry at {}: {error}",
                        relative.display()
                    ))
                }
            };
            #[cfg(windows)]
            let is_symlink = {
                use std::os::windows::fs::MetadataExt;
                const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
                sym_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            };
            #[cfg(not(windows))]
            let is_symlink = sym_meta.file_type().is_symlink();
            if is_symlink && !follow_symlinks {
                continue;
            }
            let (target_path, meta) = if is_symlink {
                let canonical = match child_path.canonicalize() {
                    Ok(path) if path.starts_with(workspace) => path,
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        return Err(format!(
                            "hashFiles() could not resolve {}: {error}",
                            relative.display()
                        ))
                    }
                    _ => continue,
                };
                let meta = match std::fs::metadata(&canonical) {
                    Ok(meta) => meta,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => {
                        return Err(format!(
                            "hashFiles() could not stat {}: {error}",
                            relative.display()
                        ))
                    }
                };
                (canonical, meta)
            } else {
                (child_path, sym_meta)
            };
            if meta.is_dir() {
                let canonical = if is_symlink {
                    target_path.clone()
                } else {
                    match target_path.canonicalize() {
                        Ok(path) if path.starts_with(workspace) => path,
                        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                            return Err(format!(
                                "hashFiles() could not resolve {}: {error}",
                                relative.display()
                            ))
                        }
                        _ => continue,
                    }
                };
                if ancestors.contains(&canonical) {
                    continue;
                }
                ancestors.push(canonical);
                let res = walk_dir(
                    workspace,
                    &target_path,
                    &child_place,
                    depth + 1,
                    follow_symlinks,
                    ancestors,
                    selection,
                    state,
                );
                ancestors.pop();
                res?;
            } else if meta.is_file() && keep {
                let file = match std::fs::File::open(&target_path) {
                    Ok(file) => file,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => {
                        return Err(format!(
                            "hashFiles() could not open file at {}: {error}",
                            relative.display()
                        ))
                    }
                };
                if file
                    .metadata()
                    .map_err(|error| {
                        format!(
                            "hashFiles() could not stat file at {}: {error}",
                            relative.display()
                        )
                    })?
                    .is_file()
                {
                    state
                        .hash_regular_file(file)
                        .map_err(|why| format!("{}: {why}", relative.display()))?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expected_hash(chunks: &[&[u8]]) -> String {
        let mut outer = Sha256::new();
        for chunk in chunks {
            outer.update(Sha256::digest(chunk));
        }
        hex_lower(&outer.finalize())
    }

    #[test]
    fn hashes_matching_files_deterministically_including_hidden_and_negations() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(root.join("Cargo.lock"), b"root-lock").unwrap();
        std::fs::create_dir_all(root.join("crates/a")).unwrap();
        std::fs::write(root.join("crates/a/Cargo.lock"), b"a-lock").unwrap();
        std::fs::create_dir_all(root.join(".hidden")).unwrap();
        std::fs::write(root.join(".hidden/Cargo.lock"), b"hidden-lock").unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::write(root.join("target/Cargo.lock"), b"ignored-lock").unwrap();

        let stop = Stop::default();
        // Sorted directory entries at root: `.hidden`, `Cargo.lock`, `crates`, `target`.
        let got = hash_files(
            root,
            &["**/Cargo.lock".to_owned(), "!**/target/**".to_owned()],
            &stop,
        )
        .unwrap();
        assert_eq!(
            got,
            expected_hash(&[b"hidden-lock", b"root-lock", b"a-lock"])
        );

        // No match -> empty string (not an error).
        let empty = hash_files(root, &["**/nonexistent.lock".to_owned()], &stop).unwrap();
        assert_eq!(empty, "");

        // Patterns outside workspace match nothing.
        let outside = hash_files(
            root,
            &["../Cargo.lock".to_owned(), "/etc/passwd".to_owned()],
            &stop,
        )
        .unwrap();
        assert_eq!(outside, "");

        // Unknown `--` flag is refused.
        let err =
            hash_files(root, &["--bogus".to_owned(), "*.lock".to_owned()], &stop).unwrap_err();
        assert!(err.contains("--bogus"), "{err}");
    }

    #[test]
    fn stops_immediately_when_job_is_cancelled() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("Cargo.lock"), b"data").unwrap();
        let stopper = crate::packing::StopOnDrop::default();
        let stop = stopper.stop();
        drop(stopper);
        let err = hash_files(temp.path(), &["**/Cargo.lock".to_owned()], &stop).unwrap_err();
        assert!(err.contains("stopped"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn skips_fifos_and_refuses_symlinks_outside_workspace() {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.lock"), b"secret").unwrap();

        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("real.lock"), b"real").unwrap();
        symlink(
            outside.path().join("secret.lock"),
            ws.path().join("escape.lock"),
        )
        .unwrap();
        symlink(ws.path().join("real.lock"), ws.path().join("internal.lock")).unwrap();
        // Self-referencing directory symlink cycle.
        symlink(ws.path(), ws.path().join("loopdir")).unwrap();
        // Create a FIFO matching `*.lock` — must NOT block the runner!
        let fifo = ws.path().join("hang.lock");
        let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: valid NUL-terminated path with standard mode.
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

        let stop = Stop::default();
        // Default: symlinks not followed, FIFO skipped -> only real.lock.
        let default_hash = hash_files(ws.path(), &["**/*.lock".to_owned()], &stop).unwrap();
        assert_eq!(default_hash, expected_hash(&[b"real"]));

        // With --follow-symbolic-links: internal.lock is followed, escape.lock and
        // loopdir cycle and FIFO are safely skipped.
        let follow_hash = hash_files(
            ws.path(),
            &["--follow-symbolic-links".to_owned(), "**/*.lock".to_owned()],
            &stop,
        )
        .unwrap();
        assert_eq!(follow_hash, expected_hash(&[b"real", b"real"]));
    }
}

#[cfg(test)]
mod cache_walk_tests {
    use super::*;
    #[test]
    fn cache_hash_walk_does_not_depend_on_pattern_order() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["~backup", "src"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
            std::fs::write(dir.path().join(name).join("lock"), name).unwrap();
        }
        let hash = |patterns: &[&str]| {
            hash_files(
                dir.path(),
                &patterns.iter().map(|p| p.to_string()).collect::<Vec<_>>(),
                &Stop::default(),
            )
            .unwrap()
        };
        assert!(!hash(&["~backup/lock"]).is_empty());
        assert_eq!(
            hash(&["~backup/**", "src/**"]),
            hash(&["src/**", "~backup/**"])
        );
        assert_ne!(hash(&["src/**"]), hash(&["~backup/**", "src/**"]));
    }
    #[cfg(unix)]
    #[test]
    fn cache_hash_walk_reports_relative_path_and_revisits_dag() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let hash = |p: &str| {
            hash_files(
                root,
                &["--follow-symbolic-links".into(), p.into()],
                &Stop::default(),
            )
        };
        std::fs::create_dir(root.join("src")).unwrap();
        let file = root.join("src/lock");
        std::fs::write(&file, b"x").unwrap();
        symlink("src", root.join("alt")).unwrap();
        assert_ne!(hash("**/lock").unwrap(), hash("src/lock").unwrap());
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&file).is_err() {
            assert!(hash("src/lock").unwrap_err().contains("src/lock"));
        }
        symlink("cycle", root.join("cycle")).unwrap();
        assert!(hash("cycle").unwrap_err().contains("cycle"));
    }
    #[test]
    fn cache_hash_walk_portable_only_follows_links_when_requested() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/lock"), b"x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("src", root.join("alias")).unwrap();
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd")
            .current_dir(dir.path())
            .args(["/d", "/c", "mklink", "/J", "alias", "src"])
            .status()
            .unwrap()
            .success());
        let stop = Stop::default();
        for follow in [false, true] {
            let mut state = HashState {
                outer: Sha256::new(),
                files: 0,
                bytes: 0,
                visited: 0,
                buf: vec![0; 4],
                stop: &stop,
            };
            let mut selection = Selection::read(&["alias/lock".into()], |_| false).unwrap();
            let top = selection.top();
            fallback_walk::walk(&root, &mut selection, &top, follow, &mut state).unwrap();
            assert_eq!(state.files, usize::from(follow));
        }
    }

    #[test]
    fn cache_hash_walk_limits() {
        let stop = Stop::default();
        let dir = tempfile::tempdir().unwrap();
        let mut state = HashState {
            outer: Sha256::new(),
            files: MAX_HASH_FILES,
            bytes: MAX_HASH_BYTES,
            visited: MAX_HASH_VISITED,
            buf: vec![0; 4],
            stop: &stop,
        };
        let path = dir.path().join("lock");
        std::fs::write(&path, "x").unwrap();
        let file = || std::fs::File::open(&path).unwrap();
        assert!(state.count_visit().unwrap_err().contains("entries"));
        assert!(state
            .hash_regular_file(file())
            .unwrap_err()
            .contains("files"));
        state.files = 0;
        assert!(state
            .hash_regular_file(file())
            .unwrap_err()
            .contains("read limit"));
        assert!(
            hash_files(dir.path(), &vec!["*".into(); MAX_HASH_PATTERNS + 1], &stop)
                .unwrap_err()
                .contains("patterns")
        );
        let mut left = MAX_HASH_CALLS_PER_STEP;
        for _ in 0..MAX_HASH_CALLS_PER_STEP {
            crate::ci_condition::evaluate_step_text_with_workspace(
                "hashFiles('x')",
                &std::collections::HashMap::new(),
                dir.path(),
                &stop,
                &mut left,
            )
            .unwrap();
        }
        assert!(crate::ci_condition::evaluate_step_text_with_workspace(
            "hashFiles('x')",
            &std::collections::HashMap::new(),
            dir.path(),
            &stop,
            &mut left
        )
        .is_err());
    }
}
