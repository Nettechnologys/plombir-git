//! Which file of a package archive describes the package.
//!
//! A client unpacks the whole archive. Of two members that land in one place it
//! keeps the last, or the one its own tar library prefers, so a registry that
//! stops at the first describes something else than what gets installed. The
//! archive is therefore read to its end, and it has to hold exactly one regular
//! file where its format keeps the manifest. The same file name deeper down
//! belongs to something the package carries — a fixture, a bundled dependency,
//! a subchart — and does not count, wherever in the archive it comes.

use std::cell::Cell;
use std::io::{Read, Seek, SeekFrom};
use std::ops::ControlFlow;
use std::rc::Rc;

use anyhow::Context as _;
use flate2::read::MultiGzDecoder;

use super::artifact::{read_manifest, PackageArtifact};

/// Where a format keeps the manifest of the package itself.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Place {
    /// `{directory}/{name}`: npm, Cargo, Helm and Python source archives hold
    /// one directory, whatever it is called, with everything else in it.
    TopDirectory(&'static str),
    /// At the root, where `composer archive` puts it, or else in the one
    /// directory an archive of a repository has there.
    RootOrTopDirectory(&'static str),
    /// At the root.
    Root(&'static str),
    /// Any name with this extension, at the root.
    RootExtension(&'static str),
    /// `{name}-{version}.dist-info/METADATA` of a wheel. The same directory
    /// deeper down is a vendored package's: `setuptools` has a dozen.
    DistInfo,
}

/// How an archive holds its members.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Container {
    Tar,
    TarGz,
    Zip,
}

/// The archive does not say which manifest is its own.
#[derive(Debug, thiserror::Error)]
pub(crate) enum AmbiguousManifest {
    #[error("the archive has more than one manifest of its own: {0:?} and {1:?}")]
    Several(String, String),
    #[error("{0:?} in the archive is not a regular file")]
    NotAFile(String),
}

/// What a member is to a [`Place`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fit {
    /// Where the manifest belongs.
    Own,
    /// Where it belongs if nothing is [`Fit::Own`].
    Fallback,
    /// Not where a sound archive has it, but some client unpacks it over the
    /// manifest.
    Rival,
}

impl Place {
    /// The manifest as messages call it.
    fn name(self) -> &'static str {
        match self {
            Self::TopDirectory(name) | Self::RootOrTopDirectory(name) | Self::Root(name) => name,
            Self::RootExtension(extension) => extension,
            Self::DistInfo => ".dist-info/METADATA",
        }
    }

    fn fit(self, path: &str) -> Option<Fit> {
        // An absolute path and one with `..` are unpacked by some clients,
        // tidied up, and skipped by others.
        let mut sound = !path.starts_with('/');
        let mut parts = Vec::new();
        for part in path.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    sound = false;
                    parts.pop()?;
                }
                part => parts.push(part),
            }
        }
        let fit = match (self, parts.as_slice()) {
            (Self::TopDirectory(name), [_, file]) if *file == name => Fit::Own,
            // Clients drop the first component, and to some of them that is
            // the `.` of `./{name}`.
            (Self::TopDirectory(name), [file]) if *file == name => Fit::Rival,
            (Self::RootOrTopDirectory(name) | Self::Root(name), [file]) if *file == name => {
                Fit::Own
            }
            (Self::RootOrTopDirectory(name), [_, file]) if *file == name => Fit::Fallback,
            (Self::RootExtension(extension), [file])
                if file.to_ascii_lowercase().ends_with(extension) =>
            {
                Fit::Own
            }
            (Self::DistInfo, [directory, file])
                if directory.to_ascii_lowercase().ends_with(".dist-info")
                    && file.eq_ignore_ascii_case("METADATA") =>
            {
                Fit::Own
            }
            _ => return None,
        };
        Some(if sound { fit } else { Fit::Rival })
    }
}

/// A member in a place the manifest could be.
struct Candidate<T> {
    path: String,
    regular: bool,
    /// Its content, or how to get at it.
    content: T,
}

/// The candidates of one archive, as few of them as the verdict needs.
struct Candidates<T> {
    own: Option<Candidate<T>>,
    fallback: Option<Candidate<T>>,
    second_fallback: Option<String>,
    rival: Option<String>,
}

impl<T> Candidates<T> {
    fn new() -> Self {
        Self {
            own: None,
            fallback: None,
            second_fallback: None,
            rival: None,
        }
    }

    fn add(&mut self, fit: Fit, mut candidate: Candidate<T>) -> Result<(), AmbiguousManifest> {
        // For a message; the archive may make it as long as it likes.
        let end = candidate.path.char_indices().nth(200).map(|(end, _)| end);
        candidate.path.truncate(end.unwrap_or(candidate.path.len()));
        match fit {
            Fit::Own => match &self.own {
                Some(first) => {
                    return Err(AmbiguousManifest::Several(
                        first.path.clone(),
                        candidate.path,
                    ))
                }
                None => self.own = Some(candidate),
            },
            Fit::Fallback if self.fallback.is_none() => self.fallback = Some(candidate),
            Fit::Fallback => {
                self.second_fallback.get_or_insert(candidate.path);
            }
            Fit::Rival => {
                self.rival.get_or_insert(candidate.path);
            }
        }
        Ok(())
    }

    fn only(self) -> Result<Option<Candidate<T>>, AmbiguousManifest> {
        let (chosen, second) = match self.own {
            Some(own) => (own, self.rival),
            None => match self.fallback {
                Some(fallback) => (fallback, self.second_fallback.or(self.rival)),
                None => return Ok(None),
            },
        };
        if let Some(second) = second {
            return Err(AmbiguousManifest::Several(chosen.path, second));
        }
        if !chosen.regular {
            return Err(AmbiguousManifest::NotAFile(chosen.path));
        }
        Ok(Some(chosen))
    }
}

/// The package's own manifest, or `None` if the archive has none.
///
/// An [`AmbiguousManifest`] is the error of an archive that has several, or
/// something else than a file in its place.
pub(crate) fn read_own_manifest(
    artifact: &PackageArtifact,
    container: Container,
    place: Place,
) -> anyhow::Result<Option<Vec<u8>>> {
    match container {
        Container::Tar => from_tar(artifact.reader()?, unpacked_budget(artifact), place),
        // An archive may be several gzip streams in a row, and gzip readers
        // take them for one.
        Container::TarGz => from_tar(
            MultiGzDecoder::new(artifact.reader()?),
            unpacked_budget(artifact),
            place,
        ),
        Container::Zip => from_zip(artifact, place),
    }
}

/// [`read_own_manifest`], for the manifests that are text.
pub(crate) fn read_own_manifest_text(
    artifact: &PackageArtifact,
    container: Container,
    place: Place,
) -> anyhow::Result<Option<String>> {
    read_own_manifest(artifact, container, place)?
        .map(|manifest| {
            String::from_utf8(manifest)
                .map_err(|error| anyhow::anyhow!("{} is not valid UTF-8: {error}", place.name()))
        })
        .transpose()
}

/// How far a tarball is unpacked in search of its manifest.
///
/// Reading to the end takes time in proportion to the unpacked size, which a
/// small upload can make enormous. Packages unpack to a few times their size,
/// and small ones of repetitive text to some twenty times.
pub(crate) fn unpacked_budget(artifact: &PackageArtifact) -> u64 {
    const ALWAYS: u64 = 2 * 1024 * 1024 * 1024;
    artifact.len().saturating_mul(8).max(ALWAYS)
}

/// The most a tarball may say about one member before its content: a long name,
/// a long link target and the extended attributes, each held in memory.
const MAX_MEMBER_HEADERS: u64 = 1024 * 1024;

/// A reader that stops at a position its owner moves.
struct UpTo<R> {
    inner: R,
    at: u64,
    end: Rc<Cell<u64>>,
}

impl<R: Read> Read for UpTo<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let left = self.end.get().saturating_sub(self.at);
        if left == 0 && !buffer.is_empty() {
            return Err(std::io::Error::other(
                "the archive unpacks to more than the registry reads of a package its size",
            ));
        }
        let most = usize::try_from(left).map_or(buffer.len(), |left| left.min(buffer.len()));
        let read = self.inner.read(&mut buffer[..most])?;
        self.at += read as u64;
        Ok(read)
    }
}

/// Show `visit` the members of a gzipped tarball in turn, with their paths,
/// until it has seen enough or `budget` bytes are unpacked.
///
/// For an archive that is not one package with one manifest; a member's headers
/// are bound as in [`read_own_manifest`], and `budget` is [`unpacked_budget`].
pub(crate) fn visit_tar_gz(
    artifact: &PackageArtifact,
    budget: u64,
    mut visit: impl FnMut(&str, &mut dyn Read) -> anyhow::Result<ControlFlow<()>>,
) -> anyhow::Result<()> {
    visit_tar(
        MultiGzDecoder::new(artifact.reader()?),
        budget,
        |path, entry| visit(path, entry),
    )
}

fn visit_tar<R: Read>(
    reader: R,
    budget: u64,
    mut visit: impl FnMut(&str, &mut tar::Entry<'_, UpTo<R>>) -> anyhow::Result<ControlFlow<()>>,
) -> anyhow::Result<()> {
    let end = Rc::new(Cell::new(budget.min(MAX_MEMBER_HEADERS)));
    let mut archive = tar::Archive::new(UpTo {
        inner: reader,
        at: 0,
        end: end.clone(),
    });
    // Some clients read on past the marker that ends an archive.
    archive.set_ignore_zeros(true);
    for entry in archive.entries().context("the archive cannot be read")? {
        let mut entry = entry.context("the archive cannot be read")?;
        // A sparse file is larger than what the archive holds of it.
        let held = if entry.header().entry_type().is_gnu_sparse() {
            entry.header().entry_size()?
        } else {
            entry.size()
        };
        end.set(
            entry
                .raw_file_position()
                .saturating_add(held)
                .saturating_add(MAX_MEMBER_HEADERS)
                .min(budget),
        );
        let path = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
        if visit(&path, &mut entry)?.is_break() {
            break;
        }
    }
    Ok(())
}

fn from_tar(reader: impl Read, budget: u64, place: Place) -> anyhow::Result<Option<Vec<u8>>> {
    let mut candidates = Candidates::new();
    visit_tar(reader, budget, |path, entry| {
        let Some(fit) = place.fit(path) else {
            return Ok(ControlFlow::Continue(()));
        };
        let regular = entry.header().entry_type().is_file();
        let is_first = match fit {
            Fit::Own => candidates.own.is_none(),
            Fit::Fallback => candidates.fallback.is_none(),
            Fit::Rival => false,
        };
        let content = if regular && is_first {
            read_manifest(entry, place.name())?
        } else {
            Vec::new()
        };
        candidates.add(
            fit,
            Candidate {
                path: path.to_owned(),
                regular,
                content,
            },
        )?;
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(candidates.only()?.map(|manifest| manifest.content))
}

fn from_zip(artifact: &PackageArtifact, place: Place) -> anyhow::Result<Option<Vec<u8>>> {
    const FILE_TYPE: u32 = 0o170_000;
    const REGULAR: u32 = 0o100_000;
    let mut archive =
        zip::ZipArchive::new(artifact.reader()?).context("not a valid ZIP archive")?;
    let mut candidates = Candidates::new();
    for index in 0..archive.len() {
        let entry = archive
            .by_index_data(index)
            .context("the archive cannot be read")?;
        // A name the archive cannot decode is not the manifest's.
        let Ok(path) = entry.name().map(|name| name.replace('\\', "/")) else {
            continue;
        };
        let Some(fit) = place.fit(&path) else {
            continue;
        };
        let kind = entry.unix_mode().unwrap_or(REGULAR) & FILE_TYPE;
        candidates.add(
            fit,
            Candidate {
                path,
                // Zero is an archive that records permissions and no type.
                regular: !entry.is_dir() && matches!(kind, 0 | REGULAR),
                content: (index, entry.name_raw().to_vec()),
            },
        )?;
    }
    let Some(manifest) = candidates.only()? else {
        return Ok(None);
    };
    let (index, name) = manifest.content;
    if times_listed(
        &mut artifact.reader()?,
        archive.central_directory_start(),
        &name,
    )? > 1
    {
        return Err(AmbiguousManifest::Several(manifest.path.clone(), manifest.path).into());
    }
    let mut entry = archive
        .by_index(index)
        .with_context(|| format!("{} cannot be read", place.name()))?;
    read_manifest(&mut entry, place.name()).map(Some)
}

/// How many members of a ZIP archive have this very name.
///
/// [`zip::ZipArchive`] keeps the last of them and does not say there were more.
fn times_listed(
    reader: &mut (impl Read + Seek),
    directory: u64,
    name: &[u8],
) -> std::io::Result<usize> {
    reader.seek(SeekFrom::Start(directory))?;
    let mut times = 0;
    loop {
        let mut signature = [0_u8; 4];
        reader.read_exact(&mut signature)?;
        if signature != *b"PK\x01\x02" {
            return Ok(times);
        }
        let mut header = [0_u8; 42];
        reader.read_exact(&mut header)?;
        // The lengths of the name, the extra field and the comment.
        let length = |at: usize| u16::from_le_bytes([header[at], header[at + 1]]);
        let mut listed = vec![0_u8; usize::from(length(24))];
        reader.read_exact(&mut listed)?;
        times += usize::from(listed == name);
        reader.seek(SeekFrom::Current(
            i64::from(length(26)) + i64::from(length(28)),
        ))?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_knows_its_manifest_from_a_carried_one() {
        const NPM: Place = Place::TopDirectory("package.json");
        const COMPOSER: Place = Place::RootOrTopDirectory("composer.json");
        const NUGET: Place = Place::RootExtension(".nuspec");
        for (place, path, fit) in [
            (NPM, "package/package.json", Some(Fit::Own)),
            (NPM, "./node/package.json", Some(Fit::Own)),
            (NPM, "node//./package.json", Some(Fit::Own)),
            (NPM, "package.json", Some(Fit::Rival)),
            (NPM, "./package.json", Some(Fit::Rival)),
            (NPM, "/package/package.json", Some(Fit::Rival)),
            (NPM, "package/lib/../package.json", Some(Fit::Rival)),
            (NPM, "../package.json", None),
            (NPM, "package/package/package.json", None),
            (NPM, "package/node_modules/x/package.json", None),
            (NPM, "package/package.json5", None),
            (COMPOSER, "composer.json", Some(Fit::Own)),
            (COMPOSER, "lib-2/composer.json", Some(Fit::Fallback)),
            (COMPOSER, "lib-2/fixtures/composer.json", None),
            (NUGET, "Own.NuSpec", Some(Fit::Own)),
            (NUGET, "content/Own.nuspec", None),
            (
                Place::DistInfo,
                "own-1.0.dist-info/METADATA",
                Some(Fit::Own),
            ),
            (
                Place::DistInfo,
                "own/_vendor/x-1.0.dist-info/METADATA",
                None,
            ),
            (Place::Root("metadata.gz"), "metadata.gz", Some(Fit::Own)),
            (Place::Root("metadata.gz"), "data/metadata.gz", None),
        ] {
            assert_eq!(place.fit(path), fit, "{place:?} {path}");
        }
    }

    fn member(path: &str, kind: tar::EntryType, content: &[u8]) -> Vec<u8> {
        let mut header = tar::Header::new_gnu();
        header.set_path(path).unwrap();
        header.set_entry_type(kind);
        header.set_mode(0o644);
        header.set_size(content.len() as u64);
        header.set_cksum();
        let mut member = header.as_bytes().to_vec();
        member.extend_from_slice(content);
        member.resize(member.len().next_multiple_of(512), 0);
        member
    }

    const PLACE: Place = Place::Root("metadata.gz");

    fn read(archive: &[u8], budget: u64) -> anyhow::Result<Option<Vec<u8>>> {
        from_tar(archive, budget, PLACE)
    }

    #[test]
    fn the_archive_is_read_to_its_end_within_a_budget() {
        let mut archive = member("metadata.gz", tar::EntryType::Regular, b"own");
        archive.extend(member(
            "data.tar.gz",
            tar::EntryType::Regular,
            &vec![7; 3 * MAX_MEMBER_HEADERS as usize],
        ));
        archive.resize(archive.len() + 1024, 0);
        let whole = archive.len() as u64 + 1;
        assert_eq!(read(&archive, whole).unwrap().unwrap(), b"own");
        let refused = read(&archive, whole / 2).unwrap_err();
        assert!(format!("{refused:#}").contains("unpacks to more"));

        archive.extend(member("metadata.gz", tar::EntryType::Regular, b"other"));
        let refused = read(&archive, u64::MAX).unwrap_err();
        assert!(
            matches!(
                refused.downcast_ref::<AmbiguousManifest>(),
                Some(AmbiguousManifest::Several(..))
            ),
            "{refused:#}"
        );
    }

    /// The tar reader holds a member's long name in memory, whatever its size.
    #[test]
    fn a_member_cannot_have_a_name_of_megabytes() {
        let name = |length| {
            let mut archive = member("LongLink", tar::EntryType::GNULongName, &vec![b'a'; length]);
            archive.extend(member("metadata.gz", tar::EntryType::Regular, b"foreign"));
            archive.extend(member("metadata.gz", tar::EntryType::Regular, b"own"));
            archive
        };
        assert_eq!(read(&name(300), u64::MAX).unwrap().unwrap(), b"own");
        assert!(read(&name(2 * MAX_MEMBER_HEADERS as usize), u64::MAX).is_err());
    }
}
