//! Which file of a package archive describes the package.
//!
//! A client unpacks the whole archive. Of two members that land in one place it
//! keeps the last, or the one its own tar library prefers, so a registry that
//! stops at the first describes something else than what gets installed. The
//! archive is therefore read to its end, and it has to hold exactly one regular
//! file where its format keeps the manifest. The same file name deeper down
//! belongs to something the package carries — a fixture, a bundled dependency,
//! a subchart — and does not count, wherever in the archive it comes.

use std::io::{Read, Seek, SeekFrom};
use std::ops::ControlFlow;

use anyhow::Context as _;
use flate2::read::MultiGzDecoder;
use rg_process::tar_headers::{self, Limited};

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
    mut visit: impl FnMut(&str, &mut tar::Entry<'_, Limited<R>>) -> anyhow::Result<ControlFlow<()>>,
) -> anyhow::Result<()> {
    let (reader, headers) = tar_headers::limited(reader, MAX_MEMBER_HEADERS, budget);
    let mut archive = tar::Archive::new(reader);
    // Some clients read on past the marker that ends an archive.
    archive.set_ignore_zeros(true);
    for entry in archive.entries().context("the archive cannot be read")? {
        let mut entry = entry.context("the archive cannot be read")?;
        headers.allow(&mut entry)?;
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

/// The longest list of members a ZIP archive may have, in bytes.
///
/// The list is held in memory, at eight times its size, and may be all the
/// archive is. A hundred thousand files take some fifteen megabytes of it.
const MAX_MEMBER_LIST: u64 = 32 * 1024 * 1024;

/// The list of members of a ZIP archive.
#[derive(Debug)]
struct MemberList {
    /// Where in the file the archive begins; its own offsets count from there.
    beginning: u64,
    at: u64,
    size: u64,
    members: u64,
    /// Where the end of the archive begins. It may come later than the list ends.
    end: u64,
}

/// Find the list of members by the end of the archive, and hold it to what the
/// file has: [`zip::ZipArchive`] takes the word of the end for most of it.
fn member_list(reader: &mut (impl Read + Seek)) -> anyhow::Result<MemberList> {
    const LONGEST_COMMENT: u64 = u16::MAX as u64;
    let length = reader.seek(SeekFrom::End(0))?;
    let tail_at = length.saturating_sub(END as u64 + LONGEST_COMMENT);
    reader.seek(SeekFrom::Start(tail_at))?;
    let mut tail = Vec::new();
    reader
        .by_ref()
        .take(length - tail_at)
        .read_to_end(&mut tail)?;
    let mut empty = None;
    for at in (0..(tail.len() + 1).saturating_sub(END)).rev() {
        let end = &tail[at..];
        if end.starts_with(b"PK\x05\x06") && end.len() - END >= number(end, 20, 2) as usize {
            match list_by_end(reader, tail_at + at as u64, end)? {
                // This too may be a comment that quotes an end.
                Some(list) if list.size == 0 => empty = empty.or(Some(list)),
                Some(list) => return Ok(list),
                None => {}
            }
        }
    }
    empty.context("the archive has no end that leads to its list of members")
}

/// The length of what ends an archive, without the comment that may follow.
const END: usize = 22;
/// The length of the end of a ZIP64 archive, which comes before that, and of
/// the locator between them.
const END_64: usize = 56;
const LOCATOR: usize = 20;

/// The list that `end`, found at `end_at`, speaks of. `None` if there is no list
/// where it says, which is how a comment that quotes an end looks. An end that
/// does lead to a list and is wrong about it is an error: a client may go by it.
fn list_by_end(
    reader: &mut (impl Read + Seek),
    end_at: u64,
    end: &[u8],
) -> anyhow::Result<Option<MemberList>> {
    const MEMBER: u64 = 46;
    let mut disks = [number(end, 4, 2), number(end, 6, 2)];
    let mut members = [number(end, 8, 2), number(end, 10, 2)];
    let mut size = number(end, 12, 4);
    let mut offset = number(end, 16, 4);
    let mut list_end = end_at;
    let mut located = None;

    let extended = members[1] == u64::from(u16::MAX)
        || size == u64::from(u32::MAX)
        || offset == u64::from(u32::MAX);
    if let Some(at_64) = end_at.checked_sub((END_64 + LOCATOR) as u64) {
        let mut both = [0; END_64 + LOCATOR];
        reader.seek(SeekFrom::Start(at_64))?;
        reader.read_exact(&mut both)?;
        let (end_64, locator) = both.split_at(END_64);
        if locator.starts_with(b"PK\x06\x07") {
            // It can be longer, for uses nobody has made of it.
            let whole = end_64.starts_with(b"PK\x06\x06") && number(end_64, 4, 8) == 44;
            if extended {
                anyhow::ensure!(
                    whole && number(locator, 16, 4) <= 1,
                    "the end of the ZIP64 archive cannot be read"
                );
                disks = [number(end_64, 16, 4), number(end_64, 20, 4)];
                members = [number(end_64, 24, 8), number(end_64, 32, 8)];
                size = number(end_64, 40, 8);
                offset = number(end_64, 48, 8);
                located = Some((number(locator, 8, 8), at_64));
            }
            if whole {
                list_end = at_64;
            }
        }
    }
    if members == [0, 0] && size == 0 {
        return Ok(list_end.checked_sub(offset).map(|beginning| MemberList {
            beginning,
            at: list_end,
            size,
            members: 0,
            end: list_end,
        }));
    }
    let mut lists_at = |at: u64| {
        let mut signature = [0; 4];
        reader.seek(SeekFrom::Start(at))?;
        std::io::Result::Ok(
            reader.read_exact(&mut signature).is_ok() && signature == *b"PK\x01\x02",
        )
    };
    let mut list_at = |at: Option<u64>| match at.filter(|at| *at < list_end) {
        Some(at) => std::io::Result::Ok(lists_at(at)?.then_some(at)),
        None => Ok(None),
    };
    // Clients go by the one or by the other. They differ in an archive that
    // follows something else, or has something between the list and the end.
    let (beginning, at) = match (list_at(list_end.checked_sub(size))?, list_at(Some(offset))?) {
        (None, None) => return Ok(None),
        (Some(at), Some(other)) if at != other => {
            anyhow::bail!("the archive has two lists of members")
        }
        (Some(at), _) => (
            at.checked_sub(offset)
                .context("the list of members is not where the archive says")?,
            at,
        ),
        (None, Some(at)) => (0, at),
    };
    anyhow::ensure!(
        disks == [0, 0] && members[0] == members[1],
        "the archive is one of several"
    );
    let members = members[0];

    anyhow::ensure!(
        size <= MAX_MEMBER_LIST,
        "the archive lists more than the registry reads of it"
    );
    anyhow::ensure!(
        at + size <= list_end && members.saturating_mul(MEMBER) <= size,
        "the archive does not hold the list of members it claims"
    );
    anyhow::ensure!(
        located.is_none_or(|(said, is)| said.checked_add(beginning) == Some(is)),
        "the end of the ZIP64 archive is not where the archive says"
    );
    Ok(Some(MemberList {
        beginning,
        at,
        size,
        members,
        end: list_end,
    }))
}

/// A ZIP archive up to the end of its list, and then an end written here.
///
/// [`zip::ZipArchive`] looks for an end by itself, and goes back to an earlier
/// one when the last does not suit it. It finds only this one: before it come
/// zeros, for as far as an end is looked for.
struct WithOneEnd<R> {
    inner: R,
    /// How much of the file there is before `end`.
    held: u64,
    end: Vec<u8>,
    at: u64,
}

impl<R: Read + Seek> WithOneEnd<R> {
    fn new(inner: R, list: &MemberList) -> std::io::Result<Self> {
        const SEARCHED: usize = END + 4 + (1 << 16);
        let held = list.at + list.size;
        let end_64_at = held + SEARCHED as u64;
        let mut end = vec![0; SEARCHED];
        end.extend(b"PK\x06\x06");
        end.extend(44_u64.to_le_bytes());
        end.extend([45, 0, 45, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        for number in [
            list.members,
            list.members,
            list.size,
            list.at - list.beginning,
        ] {
            end.extend(number.to_le_bytes());
        }
        end.extend(b"PK\x06\x07\0\0\0\0");
        end.extend((end_64_at - list.beginning).to_le_bytes());
        end.extend(1_u32.to_le_bytes());
        end.extend(b"PK\x05\x06\0\0\0\0");
        end.extend([0xff; 12]);
        end.extend([0, 0]);
        let mut archive = Self {
            inner,
            held,
            end,
            at: 0,
        };
        archive.rewind()?;
        Ok(archive)
    }
}

impl<R: Read> Read for WithOneEnd<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = match self.held.checked_sub(self.at) {
            Some(left @ 1..) => self.inner.by_ref().take(left).read(buffer)?,
            _ => {
                let from = usize::try_from(self.at - self.held).unwrap_or(usize::MAX);
                self.end.get(from..).unwrap_or_default().read(buffer)?
            }
        };
        self.at += read as u64;
        Ok(read)
    }
}

impl<R: Seek> Seek for WithOneEnd<R> {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let (from, by) = match to {
            SeekFrom::Start(at) => (at, 0),
            SeekFrom::Current(by) => (self.at, by),
            SeekFrom::End(by) => (self.held + self.end.len() as u64, by),
        };
        let at = from
            .checked_add_signed(by)
            .ok_or(std::io::ErrorKind::InvalidInput)?;
        if at < self.held {
            self.inner.seek(SeekFrom::Start(at))?;
        }
        self.at = at;
        Ok(at)
    }
}

/// A little-endian number of `width` bytes.
fn number(bytes: &[u8], at: usize, width: usize) -> u64 {
    bytes[at..at + width]
        .iter()
        .rev()
        .fold(0, |number, byte| number << 8 | u64::from(*byte))
}

fn from_zip(artifact: &PackageArtifact, place: Place) -> anyhow::Result<Option<Vec<u8>>> {
    const FILE_TYPE: u32 = 0o170_000;
    const REGULAR: u32 = 0o100_000;
    let mut reader = artifact.reader()?;
    let list = member_list(&mut reader).context("not a valid ZIP archive")?;
    let mut archive = zip::ZipArchive::with_config(
        zip::read::Config {
            archive_offset: zip::read::ArchiveOffset::Known(list.beginning),
        },
        WithOneEnd::new(reader, &list)?,
    )
    .context("not a valid ZIP archive")?;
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
    let mut listed = artifact.reader()?;
    listed.seek(SeekFrom::Start(list.at))?;
    // Not only as far as the end says: a reader may go from member to member.
    let (members, namesakes) = count_listed(listed.take(list.end - list.at), &name, list.members)?;
    anyhow::ensure!(
        members == list.members,
        "the archive lists more than the {} files it says it has",
        list.members
    );
    if namesakes > 1 {
        return Err(AmbiguousManifest::Several(manifest.path.clone(), manifest.path).into());
    }
    let mut entry = archive
        .by_index(index)
        .with_context(|| format!("{} cannot be read", place.name()))?;
    read_manifest(&mut entry, place.name()).map(Some)
}

/// How many members the list of a ZIP archive has, and how many of this name.
///
/// [`zip::ZipArchive`] reads as many as the end of the archive says. Of two with
/// one name it keeps the last, and does not say there were more. No more are
/// counted than one above `said`, which is enough to know that it is wrong.
fn count_listed(
    mut list: std::io::Take<impl Read>,
    name: &[u8],
    said: u64,
) -> std::io::Result<(u64, u64)> {
    let (mut members, mut namesakes) = (0, 0);
    let mut header = [0_u8; 46];
    while members <= said && list.limit() >= header.len() as u64 {
        list.read_exact(&mut header)?;
        if !header.starts_with(b"PK\x01\x02") {
            break;
        }
        let mut listed = vec![0_u8; number(&header, 28, 2) as usize];
        list.read_exact(&mut listed)?;
        members += 1;
        namesakes += u64::from(listed == name);
        // The extra field and the comment.
        let rest = number(&header, 30, 2) + number(&header, 32, 2);
        std::io::copy(&mut list.by_ref().take(rest), &mut std::io::sink())?;
    }
    Ok((members, namesakes))
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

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

    #[test]
    fn a_zip_is_read_from_where_it_begins() {
        use std::io::Cursor;
        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        archive
            .start_file("metadata.gz", zip::write::SimpleFileOptions::default())
            .unwrap();
        archive.write_all(b"own").unwrap();
        // The second one is as long as an end is.
        archive
            .set_comment(format!(
                "PK\x05\x06 is how an archive ends: PK\x05\x06{}\0\0, PK\x05\x06{}.",
                "\x01".repeat(16),
                "\0".repeat(18)
            ))
            .unwrap();
        let archive = archive.finish().unwrap().into_inner();
        for stub in [
            &b""[..],
            b"#!/bin/sh\nexec unzip\n",
            b"PK\x01\x02PK\x05\x06",
        ] {
            let artifact = PackageArtifact::from_bytes([stub, &archive].concat());
            let manifest = from_zip(&artifact, PLACE).unwrap();
            assert_eq!(manifest.as_deref(), Some(&b"own"[..]), "{stub:?}");
        }
        for end in 1..archive.len() {
            let cut = PackageArtifact::from_bytes(&archive[..end]);
            // An error, or none: all that is left may be the empty end quoted.
            let read = from_zip(&cut, PLACE);
            assert!(!matches!(read, Ok(Some(_))), "cut at {end}: {read:?}");
        }
    }

    /// The end of an archive: its disk, and the list it speaks of.
    fn end(disk: u8, members: u16, size: u32, offset: u32) -> Vec<u8> {
        let mut end = b"PK\x05\x06".to_vec();
        end.extend([disk, 0, 0, 0]);
        end.extend(members.to_le_bytes());
        end.extend(members.to_le_bytes());
        end.extend(size.to_le_bytes());
        end.extend(offset.to_le_bytes());
        end.extend([0, 0]);
        end
    }

    /// The same of a ZIP64 archive, which says first how long it is itself.
    fn end_64(record: usize, members: u64, size: usize, offset: usize) -> Vec<u8> {
        let mut end = b"PK\x06\x06".to_vec();
        end.extend((record as u64).to_le_bytes());
        end.extend([45, 0, 45, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        for number in [members, members, size as u64, offset as u64] {
            end.extend(number.to_le_bytes());
        }
        end
    }

    /// Where the ZIP64 end is, and the old end that sends the reader there.
    fn locator(at: usize, disks: u32) -> Vec<u8> {
        let mut locator = b"PK\x06\x07\0\0\0\0".to_vec();
        locator.extend((at as u64).to_le_bytes());
        locator.extend(disks.to_le_bytes());
        locator.extend(end(0, u16::MAX, u32::MAX, u32::MAX));
        locator
    }

    /// An archive of one file without its end, and where its list begins.
    fn members_and_list(name: &str) -> (Vec<u8>, usize) {
        let mut archive = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        archive
            .start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        archive.write_all(b"own").unwrap();
        let mut archive = archive.finish().unwrap().into_inner();
        archive.truncate(archive.len() - 22);
        let list = archive
            .windows(4)
            .position(|bytes| bytes == b"PK\x01\x02")
            .unwrap();
        (archive, list)
    }

    /// Two ends in one file: what the one that counts says is wrong further on,
    /// and the other is in order. Nobody but this registry would read that one.
    #[test]
    fn a_zip_is_read_by_one_end_only() {
        let (hidden, list) = members_and_list("metadata.gz");
        let size = hidden.len() - list;
        let (_, other) = members_and_list("other");
        let other = members_and_list("other").0.split_off(other);

        // The locator names the first of two ZIP64 ends.
        let mut two_places = hidden.clone();
        let between = 56 + other.len() + 56;
        two_places.extend(end_64(between - 12, 1, size, list));
        let at = two_places.len();
        two_places.extend(&other);
        two_places.extend(end_64(44, 1, other.len(), at));
        two_places.extend(locator(hidden.len(), 1));

        // The last end has a list whose second member is none.
        let mut broken_list = hidden.clone();
        broken_list.extend(end(0, 1, size as u32, list as u32));
        let at = broken_list.len();
        broken_list.extend(&other);
        broken_list.extend([0; 46]);
        broken_list.extend(end(0, 2, other.len() as u32 + 46, at as u32));

        // The last end names its own list by the length and another, or none, by
        // the offset.
        let two_lists = |offset: usize| {
            let mut archive = hidden.clone();
            archive.extend(end(0, 1, size as u32, list as u32));
            archive.extend(&other);
            archive.extend(end(0, 1, other.len() as u32, offset as u32));
            archive
        };

        for (what, archive) in [
            ("two places", two_places),
            ("a broken list", broken_list),
            ("two lists", two_lists(list)),
            ("a list and none", two_lists(1 << 20)),
        ] {
            let read = from_zip(&PackageArtifact::from_bytes(archive), PLACE);
            assert!(read.is_err(), "{what}: {read:?}");
        }
    }

    /// A reader that goes from member to member may not stop where the end says.
    #[test]
    fn a_member_behind_the_end_of_the_list_counts() {
        let (archive, list) = members_and_list("metadata.gz");
        let (_, other) = members_and_list("other");
        let other = members_and_list("other").0.split_off(other);
        let size = (archive.len() - list) as u32;
        let with = |between: &[u8]| {
            let end = end(0, 1, size, list as u32);
            from_zip(
                &PackageArtifact::from_bytes([&archive, between, &end].concat()),
                PLACE,
            )
        };
        for between in [&b""[..], &[0; 100], b"PK\x05\x05\x02\0ab"] {
            assert_eq!(with(between).unwrap().as_deref(), Some(&b"own"[..]));
        }
        // One is enough: what comes after it, here a broken one, is not read.
        let broken = [&b"PK\x01\x02"[..], &[0xff; 100]].concat();
        for more in [&[0; 10][..], &broken] {
            let error = with(&[&other[..], more].concat()).unwrap_err();
            let says = "lists more than the 1 files";
            assert!(error.to_string().contains(says), "{error:#}");
        }
    }

    #[test]
    fn an_end_that_does_not_add_up_is_refused() {
        let (archive, list) = members_and_list("metadata.gz");
        let (length, size) = (archive.len(), archive.len() - list);
        let ended = |end: Vec<u8>| [archive.clone(), end].concat();
        let short = |disk, members, size: usize, offset: usize| {
            ended(end(disk, members, size as u32, offset as u32))
        };
        let long =
            |record, at, disks| ended([end_64(record, 1, size, list), locator(at, disks)].concat());
        let changed = |mut archive: Vec<u8>, at: usize| {
            archive[at] += 1;
            archive
        };
        let read = |archive: Vec<u8>| member_list(&mut std::io::Cursor::new(archive));
        for archive in [short(0, 1, size, list), long(44, length, 1)] {
            let found = read(archive).unwrap();
            assert_eq!(
                (found.beginning, found.at, found.size, found.members),
                (0, list as u64, size as u64, 1)
            );
        }
        for (what, archive) in [
            ("on another disk", short(1, 1, size, list)),
            (
                "members on another disk",
                changed(short(0, 1, size, list), length + 8),
            ),
            ("more members than fit", short(0, 9, size, list)),
            ("empty, from past its end", short(0, 0, 0, length + 1)),
            ("a ZIP64 end that goes on", long(1 << 40, length, 1)),
            ("a ZIP64 end somewhere else", long(44, 0, 1)),
            ("a ZIP64 archive of two disks", long(44, length, 2)),
            (
                "a ZIP64 end on another disk",
                changed(long(44, length, 1), length + 16),
            ),
            (
                "a ZIP64 list on another disk",
                changed(long(44, length, 1), length + 20),
            ),
        ] {
            let found = read(archive);
            assert!(found.is_err(), "{what}: {found:?}");
        }
    }
}
