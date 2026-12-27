//! The refs that `git archive` may name in a file it fills in.
//!
//! `$Format:%D$` lists every ref at the commit, the server's own ones too, and no
//! setting of git holds that back: `log.excludeDecoration` is for `git log` alone.
//! So an archive that git fills in is made in another git directory, with the
//! objects and the configuration of the repository and only its branches and tags.

use std::path::Path;

use anyhow::{Context, Result};

/// A git directory for one `git archive`. Git reads the refs when it first needs
/// them, so this is to be kept until it has ended. Dropping it deletes the directory.
#[derive(Debug)]
pub struct ClientRefs {
    git_dir: tempfile::TempDir,
    /// The value of each variable of [`Self::env`].
    values: [String; 2],
}

impl ClientRefs {
    /// The directory is made in `scratch`, whose owner is to delete what a server that
    /// was killed has left there.
    pub fn of(repo: &gix::Repository, scratch: &Path) -> Result<Self> {
        std::fs::create_dir_all(scratch)
            .and_then(|()| tempfile::tempdir_in(scratch))
            .map(|git_dir| Self::filled(repo, git_dir))
            .context("failed to make a directory for an archive")?
    }

    fn filled(repo: &gix::Repository, git_dir: tempfile::TempDir) -> Result<Self> {
        let (from, to) = (repo.git_dir(), git_dir.path());
        for dir in ["objects", "refs"] {
            std::fs::create_dir(to.join(dir)).context("failed to lay out a git directory")?;
        }
        for file in ["HEAD", "config"] {
            std::fs::copy(from.join(file), to.join(file))
                .with_context(|| format!("failed to copy the {file} of a repository"))?;
        }
        if from.join("info").is_dir() {
            std::os::unix::fs::symlink(absolute(&from.join("info"))?, to.join("info"))
                .context("failed to link the info of a repository")?;
        }
        std::fs::write(to.join("packed-refs"), packed(repo)?)
            .context("failed to write the refs for an archive")?;
        let values = [absolute(to)?, absolute(&from.join("objects"))?];
        Ok(Self { git_dir, values })
    }

    /// What git is to be started with to work in it.
    pub fn env(&self) -> [(&str, &str); 2] {
        let [git_dir, objects] = &self.values;
        [("GIT_DIR", git_dir), ("GIT_OBJECT_DIRECTORY", objects)]
    }

    /// Where it is, for as long as it is kept.
    pub fn path(&self) -> &Path {
        self.git_dir.path()
    }
}

fn absolute(path: &Path) -> Result<String> {
    let path = std::path::absolute(path).context("failed to find the path of a repository")?;
    let path = path
        .to_str()
        .context("the path of a repository is not UTF-8")?;
    Ok(path.to_string())
}

/// The branches and tags, as git reads them from `packed-refs`.
fn packed(repo: &gix::Repository) -> Result<Vec<u8>> {
    let mut packed = Vec::new();
    let refs = repo.references().context("failed to read the refs")?;
    for reference in refs.all().context("failed to read the refs")? {
        // Git passes over a ref it cannot read.
        let Ok(mut reference) = reference else {
            continue;
        };
        let name = reference.name().as_bstr().to_owned();
        if !(name.starts_with(b"refs/heads/") || name.starts_with(b"refs/tags/")) {
            continue;
        }
        let id = match reference.try_id() {
            Some(id) => id.detach(),
            None => match reference.peel_to_id() {
                Ok(id) => id.detach(),
                Err(_) => continue,
            },
        };
        packed.extend_from_slice(id.to_string().as_bytes());
        packed.push(b' ');
        packed.extend_from_slice(&name);
        packed.push(b'\n');
    }
    Ok(packed)
}
