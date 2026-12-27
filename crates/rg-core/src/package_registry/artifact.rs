//! The bytes of one publishable artifact, wherever they happen to live.
//!
//! A publish route used to hand the rest of the registry a `Vec<u8>`, which
//! made the configured artifact ceiling — half a gigabyte by default — the
//! amount of heap one request could claim, on every protocol at once. The
//! ingress already spooled the body to a temporary file; materialising it again
//! for the adapter and for storage threw that away.
//!
//! [`PackageArtifact`] is the shape that keeps the spool: the adapters read it
//! through [`PackageArtifact::reader`], storage publishes it with a streaming
//! copy, and nothing on the path has to hold the whole artifact. The in-memory
//! variant is still there because some artifacts genuinely are small and
//! already decoded — an npm attachment out of a packument, a PyPI provenance
//! document, a fixture in a test — and spooling those would buy nothing.

use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use super::{ExtractedMetadata, PackageAdapter};

/// How much of an artifact a magic-number or preview check may look at.
///
/// Every adapter that sniffs a format reads a handful of leading bytes (`PK\x03\x04`,
/// the gzip `1f 8b`, the first line of a POM). Capping the sniff keeps that
/// check the same cheap operation on a spooled artifact that it was on a slice.
const MAX_HEAD_BYTES: usize = 8 * 1024;

/// One artifact's bytes: either already in memory, or spooled on disk.
///
/// The spooled variant owns its [`tempfile::TempPath`], so the temporary file
/// is retired when the artifact is dropped — including on every early return of
/// a publish that refuses the upload.
#[derive(Debug)]
pub enum PackageArtifact {
    /// Bytes the server already holds: a decoded attachment, a generated
    /// sidecar document, or a test fixture.
    Bytes(Vec<u8>),
    /// Bytes spooled to a request-private temporary file by the ingress.
    Spooled { path: tempfile::TempPath, len: u64 },
    /// A published file, read where it is stored and left there.
    Stored { path: PathBuf, len: u64 },
}

/// The two independent verdicts produced while inspecting a package artifact.
///
/// The outer result is validation, which gates metadata extraction. The inner
/// result is metadata extraction itself: multi-file formats may legitimately
/// fall back to coordinates supplied in the request after that step fails.
pub type PackageArtifactInspection = anyhow::Result<anyhow::Result<ExtractedMetadata>>;

/// Why an artifact was not inspected. It says nothing about the package, so it
/// is no reason to refuse one.
#[derive(Debug, thiserror::Error)]
pub enum InspectionFailed {
    #[error("the inspection did not finish: {0}")]
    Task(#[from] tokio::task::JoinError),
    #[error("the file of the package cannot be read: {0:#}")]
    Unreadable(anyhow::Error),
}

/// What the file of an artifact failed with. The readers of archives report a
/// damaged archive as an [`std::io::Error`] too, and this tells the two apart.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct FileUnreadable(#[source] std::io::Error);

fn file_unreadable(error: std::io::Error) -> std::io::Error {
    std::io::Error::new(error.kind(), FileUnreadable(error))
}

fn is_file_unreadable(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::get_ref)
            .is_some_and(|inner| inner.is::<FileUnreadable>())
    })
}

impl PackageArtifact {
    /// Wrap bytes the caller already holds.
    pub fn from_bytes(bytes: impl Into<Vec<u8>>) -> Self {
        Self::Bytes(bytes.into())
    }

    /// Adopt a spooled upload, taking ownership of its temporary file.
    ///
    /// `len` is the byte count the ingress counted as it wrote, and it is what
    /// [`len`](Self::len) answers — so a size the caller already enforced a
    /// limit against cannot be re-read as something else here.
    pub fn spooled(path: tempfile::TempPath, len: u64) -> Self {
        Self::Spooled { path, len }
    }

    /// The artifact's size in bytes.
    pub fn len(&self) -> u64 {
        match self {
            Self::Bytes(bytes) => bytes.len() as u64,
            Self::Spooled { len, .. } | Self::Stored { len, .. } => *len,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Run one synchronous whole-artifact operation on Tokio's blocking pool.
    ///
    /// Taking and returning `self` is deliberate: a spooled artifact owns the
    /// temporary file being read, while cloning the in-memory variant could
    /// double the upload-sized allocation just to meet `spawn_blocking`'s
    /// `'static` bound.
    pub async fn run_blocking<T, F>(self, operation: F) -> Result<(Self, T), tokio::task::JoinError>
    where
        T: Send + 'static,
        F: FnOnce(&Self) -> T + Send + 'static,
    {
        tokio::task::spawn_blocking(move || {
            let result = operation(&self);
            (self, result)
        })
        .await
    }

    /// Validate and inspect this artifact without occupying an async worker.
    ///
    /// Archive adapters use synchronous readers and may decompress the whole
    /// upload before finding a manifest. Moving the owned artifact into the
    /// blocking task keeps its temporary spool alive for the complete read and
    /// returns it for the later storage step.
    ///
    /// The verdict is about the package. A file that cannot be read has none, and
    /// is an [`InspectionFailed`].
    pub async fn inspect_with_adapter(
        self,
        adapter: Box<dyn PackageAdapter>,
        filename: String,
    ) -> Result<(Self, PackageArtifactInspection), InspectionFailed> {
        let (artifact, inspection) = self
            .run_blocking(move |artifact| {
                adapter.validate(artifact)?;
                Ok(adapter.extract_metadata(&filename, artifact))
            })
            .await?;
        match inspection {
            Err(error) | Ok(Err(error)) if is_file_unreadable(&error) => {
                Err(InspectionFailed::Unreadable(error))
            }
            inspection => Ok((artifact, inspection)),
        }
    }

    /// The file backing this artifact, if it has one.
    ///
    /// Storage uses it to publish the artifact with a file-to-file copy instead
    /// of reading it into the process first.
    pub fn spool_path(&self) -> Option<&Path> {
        match self {
            Self::Bytes(_) => None,
            Self::Spooled { path, .. } => Some(path),
            Self::Stored { path, .. } => Some(path),
        }
    }

    /// The first `n` bytes, or the whole artifact when it is shorter.
    ///
    /// Capped at [`MAX_HEAD_BYTES`]: this is the format-sniffing path, and a
    /// caller that wants more than a header wants [`reader`](Self::reader).
    pub fn head(&self, n: usize) -> std::io::Result<Vec<u8>> {
        let n = n.min(MAX_HEAD_BYTES);
        let mut head = Vec::with_capacity(n);
        self.reader()?.take(n as u64).read_to_end(&mut head)?;
        Ok(head)
    }

    /// Whether the artifact opens with `magic`.
    ///
    /// A short artifact answers `false` rather than erroring: "this is not a
    /// zip" is the same verdict whether the file is truncated or is something
    /// else entirely, and every caller reports it that way.
    pub fn starts_with(&self, magic: &[u8]) -> std::io::Result<bool> {
        Ok(self.head(magic.len())? == magic)
    }

    /// A fresh reader positioned at the start of the artifact.
    ///
    /// It is `Seek` as well as `Read` because the zip-based formats need to
    /// find a central directory at the end of the file; the tar-based ones only
    /// ever read forward.
    pub fn reader(&self) -> std::io::Result<ArtifactReader<'_>> {
        let path: &Path = match self {
            Self::Bytes(bytes) => {
                return Ok(ArtifactReader::Bytes(Cursor::new(bytes.as_slice())));
            }
            Self::Spooled { path, .. } => path,
            Self::Stored { path, .. } => path,
        };
        let file = std::fs::File::open(path).map_err(file_unreadable)?;
        Ok(ArtifactReader::File(std::io::BufReader::with_capacity(
            64 * 1024,
            file,
        )))
    }

    /// The whole artifact in memory.
    ///
    /// Deliberately explicit, and deliberately rare: every call is a decision
    /// to hold the artifact ceiling in heap. Only formats whose *entire*
    /// payload is a manifest — a Maven POM, a checksum sidecar — may use it.
    pub fn to_bytes(&self) -> std::io::Result<Vec<u8>> {
        match self {
            Self::Bytes(bytes) => Ok(bytes.clone()),
            Self::Spooled { path, .. } => std::fs::read(path).map_err(file_unreadable),
            Self::Stored { path, .. } => std::fs::read(path).map_err(file_unreadable),
        }
    }
}

/// The largest archive member an adapter will read as a manifest.
///
/// Streaming the artifact off disk is only half a memory bound: every adapter
/// then pulls one member out of the archive — `package.json`, `Cargo.toml`, a
/// `.nuspec`, `METADATA`, `metadata.gz` — and a `read_to_string` on a tar or
/// zip entry is bounded by nothing but the entry's declared size. A crafted
/// artifact whose "manifest" is the whole upload would put the artifact ceiling
/// back in heap through that door. Real manifests are kilobytes; this is three
/// orders of magnitude above them.
pub const MAX_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;

/// Read one archive member that is supposed to be a manifest, refusing an
/// oversized one instead of allocating it.
///
/// `what` names the member in the refusal, because by this point the caller is
/// deep inside an archive and the operator has no other way to tell which file
/// was the problem.
pub fn read_manifest(reader: &mut impl Read, what: &str) -> anyhow::Result<Vec<u8>> {
    let mut manifest = Vec::new();
    // One byte past the limit: enough to tell "exactly at the limit" from
    // "over it" without reading the rest of an oversized member.
    reader
        .take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut manifest)?;
    if manifest.len() as u64 > MAX_MANIFEST_BYTES {
        anyhow::bail!("{what} is larger than the {MAX_MANIFEST_BYTES}-byte manifest limit");
    }
    Ok(manifest)
}

/// [`read_manifest`], for the manifests that are text.
pub fn read_manifest_to_string(reader: &mut impl Read, what: &str) -> anyhow::Result<String> {
    String::from_utf8(read_manifest(reader, what)?)
        .map_err(|error| anyhow::anyhow!("{what} is not valid UTF-8: {error}"))
}

impl From<Vec<u8>> for PackageArtifact {
    fn from(bytes: Vec<u8>) -> Self {
        Self::Bytes(bytes)
    }
}

impl From<&[u8]> for PackageArtifact {
    fn from(bytes: &[u8]) -> Self {
        Self::Bytes(bytes.to_vec())
    }
}

/// A `Read + Seek` view over a [`PackageArtifact`].
pub enum ArtifactReader<'a> {
    Bytes(Cursor<&'a [u8]>),
    File(std::io::BufReader<std::fs::File>),
}

impl Read for ArtifactReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Bytes(cursor) => cursor.read(buf),
            Self::File(file) => file.read(buf).map_err(|error| match error.kind() {
                // Callers read again after this one.
                std::io::ErrorKind::Interrupted => error,
                _ => file_unreadable(error),
            }),
        }
    }
}

impl Seek for ArtifactReader<'_> {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        match self {
            Self::Bytes(cursor) => cursor.seek(position),
            Self::File(file) => file.seek(position).map_err(|error| match error.kind() {
                // Before the beginning, where only a damaged archive sends one.
                std::io::ErrorKind::InvalidInput => error,
                _ => file_unreadable(error),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn spooled(bytes: &[u8]) -> PackageArtifact {
        let mut file = tempfile::NamedTempFile::new().expect("create spool");
        file.write_all(bytes).expect("write spool");
        file.flush().expect("flush spool");
        PackageArtifact::spooled(file.into_temp_path(), bytes.len() as u64)
    }

    #[test]
    fn both_variants_answer_the_same_questions() {
        let payload = b"PK\x03\x04rest of the archive".to_vec();
        for artifact in [
            PackageArtifact::from_bytes(payload.clone()),
            spooled(&payload),
        ] {
            assert_eq!(artifact.len(), payload.len() as u64);
            assert!(!artifact.is_empty());
            assert!(artifact.starts_with(b"PK\x03\x04").unwrap());
            assert!(!artifact.starts_with(b"\x1f\x8b").unwrap());
            assert_eq!(artifact.head(4).unwrap(), b"PK\x03\x04");
            assert_eq!(artifact.to_bytes().unwrap(), payload);

            let mut read_back = Vec::new();
            artifact
                .reader()
                .unwrap()
                .read_to_end(&mut read_back)
                .unwrap();
            assert_eq!(read_back, payload);
        }
    }

    /// A magic check against an artifact shorter than the magic is a verdict,
    /// not an error — the short-read loop must not report a truncated file as
    /// a match either.
    #[test]
    fn a_short_artifact_does_not_match_a_longer_magic() {
        for artifact in [PackageArtifact::from_bytes(b"PK".to_vec()), spooled(b"PK")] {
            assert!(!artifact.starts_with(b"PK\x03\x04").unwrap());
            assert_eq!(artifact.head(64).unwrap(), b"PK");
        }
    }

    #[test]
    fn an_empty_artifact_reads_as_empty() {
        for artifact in [PackageArtifact::from_bytes(Vec::new()), spooled(b"")] {
            assert!(artifact.is_empty());
            assert_eq!(artifact.len(), 0);
            assert!(artifact.head(4).unwrap().is_empty());
            assert!(!artifact.starts_with(b"PK\x03\x04").unwrap());
        }
    }

    /// The reader has to be usable twice: an adapter validates the artifact and
    /// then reads its manifest out of it, and a reader left at EOF by the first
    /// pass would make the second one see an empty archive.
    #[test]
    fn every_reader_starts_at_the_beginning() {
        let artifact = spooled(b"abcdefgh");
        for _ in 0..2 {
            let mut first = [0_u8; 3];
            artifact.reader().unwrap().read_exact(&mut first).unwrap();
            assert_eq!(&first, b"abc");
        }
    }

    /// card_ad13e1fcf60c: a file the server cannot open or read is not a package
    /// that is refused, whatever its format.
    #[tokio::test]
    async fn a_file_that_cannot_be_read_is_no_verdict_on_the_package() {
        use crate::package_registry::{adapter::REGISTERED_ADAPTER_TYPES, get_adapter};

        let directory = tempfile::tempdir().unwrap();
        let gone = directory.path().join("gone");
        for package_type in REGISTERED_ADAPTER_TYPES {
            if matches!(*package_type, "docker" | "generic") {
                continue; // Neither looks into the file.
            }
            let filename = match *package_type {
                "nuget" => "a.1.0.0.nupkg",
                "pypi" => "a-1.0.0.tar.gz",
                "maven" => "a-1.0.0.pom",
                _ => "a-1.0.0.tgz",
            };
            let inspect = async |artifact: PackageArtifact| {
                let adapter = get_adapter(package_type).unwrap();
                artifact
                    .inspect_with_adapter(adapter, filename.to_string())
                    .await
            };
            // One cannot be opened, and the other opens and cannot be read.
            for path in [gone.as_path(), directory.path()] {
                let stored = PackageArtifact::Stored {
                    path: path.to_path_buf(),
                    len: 4096,
                };
                match inspect(stored).await {
                    Err(InspectionFailed::Unreadable(_)) => {}
                    other => panic!("{package_type}, {}: {other:?}", path.display()),
                }
            }
            for damaged in [
                b"\x1f\x8b\x08\0\0\0\0\0\0\x03 and no more".as_slice(),
                b"PK\x03\x04 and no more",
                b"PK\x05\x06\0\0\0\0\x01\0\x01\0\xff\xff\0\0\xff\xff\0\0\0\0",
                b"nothing known",
            ] {
                match inspect(spooled(damaged)).await {
                    Ok((_, Err(_) | Ok(Err(_)))) => {}
                    // A JAR has nothing in it that has to be there.
                    Ok(_) if *package_type == "maven" => {}
                    other => panic!("{package_type}, {damaged:?}: {other:?}"),
                }
            }
        }
    }

    /// Zip-based formats seek to the central directory at the end of the file.
    #[test]
    fn a_spooled_artifact_seeks() {
        let artifact = spooled(b"0123456789");
        let mut reader = artifact.reader().unwrap();
        reader.seek(SeekFrom::End(-3)).unwrap();
        let mut tail = String::new();
        reader.read_to_string(&mut tail).unwrap();
        assert_eq!(tail, "789");
    }

    /// The spool belongs to the artifact: dropping it must retire the file, or
    /// a refused publish leaves the upload on disk for good.
    #[test]
    fn dropping_a_spooled_artifact_retires_its_file() {
        let artifact = spooled(b"transient");
        let path = artifact.spool_path().expect("spooled").to_path_buf();
        assert!(path.exists());
        drop(artifact);
        assert!(!path.exists(), "the spool outlived the artifact");
    }

    /// A manifest read is bounded too, or an archive whose "manifest" is the
    /// whole upload puts the artifact ceiling back in heap.
    #[test]
    fn an_oversized_manifest_is_refused_rather_than_allocated() {
        let oversized = vec![b'x'; MAX_MANIFEST_BYTES as usize + 1];
        let error = read_manifest(&mut oversized.as_slice(), "Cargo.toml")
            .expect_err("an oversized manifest must be refused");
        assert!(
            error.to_string().contains("Cargo.toml"),
            "the refusal must name the member: {error}"
        );

        let at_limit = vec![b'x'; MAX_MANIFEST_BYTES as usize];
        assert_eq!(
            read_manifest(&mut at_limit.as_slice(), "Cargo.toml")
                .unwrap()
                .len(),
            MAX_MANIFEST_BYTES as usize,
            "a manifest exactly at the limit is still a manifest"
        );
    }

    /// `head` is a sniff, not a way to smuggle the whole artifact into heap.
    #[test]
    fn head_is_capped() {
        let artifact = spooled(&vec![7_u8; MAX_HEAD_BYTES * 2]);
        assert_eq!(artifact.head(usize::MAX).unwrap().len(), MAX_HEAD_BYTES);
    }

    /// Saturating every async worker with an artifact operation must still
    /// leave a worker available for a cheap request. A mutation that executes
    /// `operation` directly in [`PackageArtifact::run_blocking`] delays the
    /// cheap task until the release thread wakes the two operations.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn whole_artifact_work_does_not_occupy_async_workers() {
        use std::sync::{Arc, Barrier};
        use std::time::{Duration, Instant};

        const PARALLEL_ARTIFACTS: usize = 2;
        let release = Arc::new(Barrier::new(PARALLEL_ARTIFACTS + 1));

        let release_thread = {
            let release = Arc::clone(&release);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(250));
                release.wait();
            })
        };

        let started_at = Instant::now();
        let (operations, entered): (Vec<_>, Vec<_>) = (0..PARALLEL_ARTIFACTS)
            .map(|marker| {
                let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
                let release = Arc::clone(&release);
                let operation = tokio::spawn(async move {
                    PackageArtifact::from_bytes(vec![marker as u8])
                        .run_blocking(move |_| {
                            entered_tx.send(()).expect("test still awaits start signal");
                            release.wait();
                            marker
                        })
                        .await
                        .expect("blocking artifact task completes")
                });
                (operation, entered_rx)
            })
            .unzip();

        for entered in entered {
            entered.await.expect("artifact operation starts");
        }
        let cheap_task = tokio::spawn(async { tokio::task::yield_now().await });
        tokio::time::timeout(Duration::from_millis(100), cheap_task)
            .await
            .expect("a cheap async task was delayed by whole-artifact work")
            .expect("cheap async task joins");
        assert!(
            started_at.elapsed() < Duration::from_millis(200),
            "whole-artifact work occupied every async worker"
        );

        for (expected, operation) in operations.into_iter().enumerate() {
            let (artifact, marker) = operation.await.expect("artifact operation task joins");
            assert_eq!(marker, expected);
            assert_eq!(artifact.to_bytes().unwrap(), [expected as u8]);
        }
        release_thread.join().expect("release thread joins");
    }
}
