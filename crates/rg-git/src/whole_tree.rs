//! A tree packed with every file it has.
//!
//! `git archive` leaves out what `.gitattributes` marks `export-ignore`: that is
//! meant for a release, and a checkout has those files. What a job works on is a
//! checkout, also where it travels as an archive (card_34b64025151b).
//!
//! The marks are in the tree itself. Only the `info/attributes` of a repository
//! goes before them, and no option of git names another file in its place; one
//! that reads the attributes from elsewhere came with git 2.41, and takes the
//! line endings away too. So the archive is made in a repository of its own, which
//! has nothing but that file and a reference to the objects of the first.

use std::path::Path;

use anyhow::{bail, Context, Result};

/// A repository to run `git archive` in instead of the one it is made
/// [`of`](Self::of), with the name of a tree or of a commit: it has no refs. Gone
/// when it is dropped, so it is kept until git has ended.
pub struct WholeTree(tempfile::TempDir);

impl WholeTree {
    /// This blocks.
    pub fn of(repository: &Path) -> Result<Self> {
        let common = crate::repository::open(repository)
            .with_context(|| format!("failed to open {}", repository.display()))?
            .common_dir()
            .to_path_buf();
        let objects = std::fs::canonicalize(common.join("objects"))
            .with_context(|| format!("no objects in {}", common.display()))?;
        let mut alternates = objects.as_os_str().as_encoded_bytes().to_vec();
        if alternates.contains(&b'\n') {
            bail!("the path {} has a line break", objects.display());
        }
        alternates.push(b'\n');

        // The last line that names a mark is the one that counts.
        let mut attributes = match std::fs::read(common.join("info/attributes")) {
            Ok(attributes) => attributes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to read the attributes of {}", common.display())
                })
            }
        };
        attributes.extend_from_slice(b"\n* -export-ignore\n");

        let made = tempfile::tempdir().context("failed to make a directory for an archive")?;
        let write = |file: &str, content: &[u8]| {
            let path = made.path().join(file);
            path.parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| std::fs::write(&path, content))
                .with_context(|| format!("failed to write {}", path.display()))
        };
        write("HEAD", b"ref: refs/heads/none\n")?;
        write("objects/info/alternates", &alternates)?;
        write("info/attributes", &attributes)?;
        std::fs::create_dir(made.path().join("refs"))
            .context("failed to make a directory for an archive")?;
        Ok(Self(made))
    }

    pub fn path(&self) -> &Path {
        self.0.path()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The marks and the settings of a repository are read as before, but for the
    /// one mark; and whatever its path is called.
    #[test]
    fn a_tree_is_packed_with_what_is_marked_and_with_its_line_endings() {
        let git = crate::cli_gateway::global_gateway().as_ref().unwrap();
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("\"a repository\" # it's");
        std::fs::create_dir(&work).unwrap();
        let run = |args: &[&str], at: &Path| {
            let output = git.run(args, Some(at)).unwrap();
            output.ensure_success().unwrap();
            output.stdout
        };
        run(&["init", "-q"], &work);
        std::fs::create_dir(work.join("tests")).unwrap();
        for (file, content) in [
            (".gitattributes", "/tests export-ignore\n*.win eol=crlf\n"),
            ("tests/data", "a test\n"),
            ("one.win", "one line\n"),
            ("one.other", "other line\n"),
            ("kept", "kept\n"),
        ] {
            std::fs::write(work.join(file), content).unwrap();
        }
        std::fs::write(
            work.join(".git/info/attributes"),
            "*.other eol=crlf\nkept export-ignore",
        )
        .unwrap();
        run(&["add", "-A"], &work);
        let tree = String::from_utf8(run(&["write-tree"], &work)).unwrap();

        let whole = WholeTree::of(&work).unwrap();
        let tar = run(&["archive", "--format=tar", tree.trim()], whole.path());
        for text in [
            "tests/data",
            "a test\n",
            "one line\r\n",
            "other line\r\n",
            "kept\n",
        ] {
            let found = tar
                .windows(text.len())
                .any(|bytes| bytes == text.as_bytes());
            assert!(found, "no {text:?} in the archive");
        }
        let path = whole.path().to_path_buf();
        drop(whole);
        assert!(!path.exists());
    }
}
