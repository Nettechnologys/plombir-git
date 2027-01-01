//! The one way a stored file with a recorded digest is sent: a package, a
//! release asset, a layer of an image, an LFS object (card_7f8ab4b604e2), a CI
//! artifact, a CI cache and an attachment (card_f89ce2864929).
//!
//! **The whole file** is hashed as it goes out, and its last piece is held back
//! until the digest is known (`http_stream::sha256_verified_stream`). Of a
//! damaged file the client gets a broken transfer. What fits into one piece is
//! checked before anything is said, so there the answer is an error.
//!
//! **A part of it** says nothing about the rest, so the file must have been
//! checked whole before the first byte of a part goes out. [`CheckedFiles`]
//! remembers which files were, so that this is done once and not for each part.
//! Such a check reads all of a file for a client that need not take any of it, so
//! only a few of them run at a time.
//!
//! Who may have the file is settled before this module is reached.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::FromRequestParts;
use axum::http::{header, request::Parts, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse as _, Response};
use futures::stream::BoxStream;
use futures::StreamExt as _;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
use tokio::sync::Semaphore;

use crate::error::AppError;
use crate::http_stream::{
    buffered_body_with_idle, outlet, reader_body_with_idle, sha256_verified_stream, Outlet,
    RESPONSE_CHUNK_BYTES,
};

/// How many files are remembered as checked.
const REMEMBERED_FILES: usize = 4096;

/// How many files are read whole at a time for a part of them.
const CHECKS_AT_ONCE: usize = 4;

/// How long a request for a part waits until its file can be checked.
const WAITS_FOR_CHECK: Duration = Duration::from_secs(30);

type Content = BoxStream<'static, io::Result<Bytes>>;

// ── What is asked for ────────────────────────────────────────────────────

/// Which part of a file a request wants. As an extractor it never refuses: what
/// cannot be understood is a request for the whole.
#[derive(Clone, Debug, Default)]
pub struct Asked {
    /// A `HEAD`: how the file would be sent, and nothing of it.
    head: bool,
    range: Option<String>,
    if_range: Option<String>,
}

impl Asked {
    pub(crate) fn of(method: &Method, headers: &HeaderMap) -> Self {
        let text = |name: HeaderName| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        };
        Self {
            head: method == Method::HEAD,
            range: text(header::RANGE),
            if_range: text(header::IF_RANGE),
        }
    }

    /// The range that counts for the content with this digest. "If it is still
    /// the same" is answered by the digest alone; a date proves nothing here.
    fn range_of(&self, digest: &str) -> Option<&str> {
        let same = self
            .if_range
            .as_deref()
            .is_none_or(|tag| tag.trim() == entity_tag(digest));
        self.range.as_deref().filter(|_| same && !self.head)
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Asked {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(Self::of(&parts.method, &parts.headers))
    }
}

/// The name of a content, as `ETag` and `If-Range` carry it.
pub(crate) fn entity_tag(digest: &str) -> String {
    format!("\"{digest}\"")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    /// Several ranges, or something that is none: the header is ignored.
    Whole,
    Slice {
        start: u64,
        len: u64,
    },
    /// It begins where the content has ended.
    Outside,
}

/// What `range` means for a content of `size` bytes. One range is served; a
/// server may answer several with the whole, and no client of ours sends them.
fn part_of(range: &str, size: u64) -> Part {
    let number = |text: &str| {
        (!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| text.parse::<u64>().ok())
            .flatten()
    };
    let Some((unit, range)) = range.split_once('=') else {
        return Part::Whole;
    };
    let Some((first, last)) = range.split_once('-') else {
        return Part::Whole;
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return Part::Whole;
    }
    let (first, last) = (first.trim(), last.trim());
    if first.is_empty() {
        // The last so many bytes.
        return match number(last) {
            None => Part::Whole,
            Some(count) if count == 0 || size == 0 => Part::Outside,
            Some(count) => Part::Slice {
                start: size.saturating_sub(count),
                len: count.min(size),
            },
        };
    }
    let Some(start) = number(first) else {
        return Part::Whole;
    };
    let end = match last {
        "" => u64::MAX,
        last => match number(last) {
            Some(end) if end >= start => end,
            _ => return Part::Whole,
        },
    };
    if start >= size {
        return Part::Outside;
    }
    Part::Slice {
        start,
        len: end.min(size - 1) - start + 1,
    }
}

// ── The file ─────────────────────────────────────────────────────────────

/// How the content lies in its file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Packing {
    None,
    Zstd,
}

pub(crate) struct StoredFile {
    pub path: PathBuf,
    /// SHA-256 of the content in hex. A row from before digests were recorded
    /// has none: its file is sent whole and unchecked, and no part of it is.
    pub sha256: Option<String>,
    pub packing: Packing,
    /// What the file is, for the log.
    pub what: String,
}

/// An opened file. Every reading of it goes through this one handle, so what is
/// checked and what is sent cannot be two different files.
struct Opened {
    handle: tokio::fs::File,
    id: Option<FileId>,
    file: StoredFile,
}

impl Opened {
    /// The content from `start` on, `len` bytes of it.
    ///
    /// Readings share the position in the file, so one has to be over before the
    /// next begins.
    async fn read(&self, start: u64, len: u64) -> io::Result<Content> {
        let mut handle = self.handle.try_clone().await?;
        let content: Content = match self.file.packing {
            Packing::None => {
                handle.seek(io::SeekFrom::Start(start)).await?;
                tokio_util::io::ReaderStream::with_capacity(handle.take(len), RESPONSE_CHUNK_BYTES)
                    .boxed()
            }
            Packing::Zstd => {
                let handle = handle.into_std().await;
                let (outlet, outflow) = outlet(4);
                tokio::task::spawn_blocking(move || match unpack(handle, start, len, &outlet) {
                    Ok(()) => outlet.finish(),
                    Err(error) => outlet.fail(error),
                });
                outflow.boxed()
            }
        };
        // Once the answer has begun, the log is the only one to be told why it
        // breaks off.
        let what = self.file.what.clone();
        let path = self.file.path.clone();
        Ok(content
            .map(move |piece| {
                piece.inspect_err(|error| {
                    tracing::error!(
                        %what,
                        path = %path.display(),
                        %error,
                        "a stored file could not be read to its end"
                    );
                })
            })
            .boxed())
    }
}

/// Send `len` bytes of the content packed in `file`, from `start` on. A packed
/// content can only be read from its beginning.
fn unpack(mut file: std::fs::File, start: u64, len: u64, outlet: &Outlet) -> io::Result<()> {
    use std::io::{Read as _, Seek as _};

    file.seek(io::SeekFrom::Start(0))?;
    let mut content = zstd::stream::Decoder::new(file)?;
    let mut buffer = vec![0u8; RESPONSE_CHUNK_BYTES];
    let (mut skip, mut left) = (start, len);
    while left > 0 && !outlet.is_closed() {
        let read = content.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        let from = skip.min(read as u64);
        let to = (read as u64).min(from.saturating_add(left));
        skip -= from;
        left -= to - from;
        if to > from {
            let piece = Bytes::copy_from_slice(&buffer[from as usize..to as usize]);
            outlet.blocking_send(piece)?;
        }
    }
    Ok(())
}

// ── Which files are good ─────────────────────────────────────────────────

/// One state of one file. Whoever writes to it, or puts another in its place,
/// makes it another one: the time of change cannot be set by hand.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct FileId {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl FileId {
    #[cfg(unix)]
    fn of(metadata: &std::fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt as _;
        Some(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.size(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }

    /// Nothing here tells two states of a file apart, so none is remembered.
    #[cfg(not(unix))]
    fn of(_: &std::fs::Metadata) -> Option<Self> {
        None
    }
}

/// The files whose content was found to be what its digest says, and how long
/// that content is. Of every server its own; a clone shares it.
#[derive(Clone)]
pub struct CheckedFiles {
    known: Arc<Mutex<Known>>,
    /// Who is checking a file right now, so that several parts asked for at once
    /// do not each read the whole of it.
    turns: Arc<Mutex<HashMap<FileId, Weak<tokio::sync::Mutex<()>>>>>,
    /// The places of those that read one.
    places: Arc<Semaphore>,
}

impl Default for CheckedFiles {
    fn default() -> Self {
        Self {
            known: Arc::default(),
            turns: Arc::default(),
            places: Arc::new(Semaphore::new(CHECKS_AT_ONCE)),
        }
    }
}

/// Why it is not known that a file holds its content.
#[derive(Debug)]
enum Unchecked {
    /// As many others are being checked as may be.
    Busy,
    Failed(io::Error),
}

impl From<io::Error> for Unchecked {
    fn from(error: io::Error) -> Self {
        Self::Failed(error)
    }
}

#[derive(Default)]
struct Known {
    files: HashMap<FileId, (String, u64)>,
    /// Oldest first.
    order: VecDeque<FileId>,
}

impl CheckedFiles {
    fn known(&self) -> MutexGuard<'_, Known> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The length of the content, if this file is known to hold the content with
    /// this digest.
    fn size_of(&self, id: Option<FileId>, digest: &str) -> Option<u64> {
        let known = self.known();
        let (checked, size) = known.files.get(&id?)?;
        (checked == digest).then_some(*size)
    }

    /// Write down how a check has ended: with the length of a good content, or
    /// with nothing.
    fn note(&self, id: Option<FileId>, digest: &str, size: Option<u64>) {
        let Some(id) = id else { return };
        let mut known = self.known();
        match size {
            Some(size) => {
                if known.files.insert(id, (digest.to_owned(), size)).is_none() {
                    known.order.push_back(id);
                }
                if known.files.len() > REMEMBERED_FILES {
                    if let Some(oldest) = known.order.pop_front() {
                        known.files.remove(&oldest);
                    }
                }
            }
            None => {
                if known.files.remove(&id).is_some() {
                    known.order.retain(|kept| *kept != id);
                }
            }
        }
    }

    fn turn(&self, id: Option<FileId>) -> Arc<tokio::sync::Mutex<()>> {
        let Some(id) = id else {
            return Arc::default();
        };
        let mut turns = self.turns.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(turn) = turns.get(&id).and_then(Weak::upgrade) {
            return turn;
        }
        turns.retain(|_, turn| turn.strong_count() > 0);
        let turn = Arc::default();
        turns.insert(id, Arc::downgrade(&turn));
        turn
    }

    /// Make sure that the file holds the content with this digest, reading it
    /// whole unless that is known, and return the length of the content.
    async fn check(&self, opened: &Opened, digest: &str) -> Result<u64, Unchecked> {
        if let Some(size) = self.size_of(opened.id, digest) {
            return Ok(size);
        }
        // From here on, so that those who wait for one file do not wait one after
        // another. A place that is free is taken after that as well.
        let until = tokio::time::Instant::now() + WAITS_FOR_CHECK;
        let turn = self.turn(opened.id);
        let _turn = turn.lock().await;
        if let Some(size) = self.size_of(opened.id, digest) {
            return Ok(size);
        }
        let place = tokio::time::timeout_at(until, self.places.acquire()).await;
        // Only a closed semaphore refuses, and nothing closes this one.
        let Ok(Ok(_place)) = place else {
            return Err(Unchecked::Busy);
        };
        let mut hasher = Sha256::new();
        let mut size = 0;
        let mut content = opened.read(0, u64::MAX).await?;
        while let Some(piece) = content.next().await {
            let piece = piece?;
            hasher.update(&piece);
            size += piece.len() as u64;
        }
        let verdict = matches(&hex::encode(hasher.finalize()), digest, &opened.file.what);
        self.note(opened.id, digest, verdict.is_ok().then_some(size));
        verdict?;
        Ok(size)
    }

    /// Answer a request for `file`. An error means that nothing was said yet: the
    /// file is not there, cannot be read, or is not what its digest says. While too
    /// many others are being checked, the answer is a `503`.
    pub(crate) async fn send(
        &self,
        file: StoredFile,
        asked: &Asked,
        idle_secs: u64,
    ) -> io::Result<Response> {
        let handle = tokio::fs::File::open(&file.path).await?;
        let measured = handle.metadata().await;
        self.send_opened(handle, measured, file, asked, idle_secs)
            .await
    }

    /// [`Self::send`], of a file that was opened and `measured`. If measuring
    /// failed, so does the answer: it would have to state a length nobody knows.
    pub(crate) async fn send_opened(
        &self,
        handle: tokio::fs::File,
        measured: io::Result<std::fs::Metadata>,
        file: StoredFile,
        asked: &Asked,
        idle_secs: u64,
    ) -> io::Result<Response> {
        let metadata = measured?;
        let digest = file.sha256.clone();
        let digest = digest.as_deref();
        let id = FileId::of(&metadata);
        let opened = Opened { handle, id, file };
        // The length of a packed content is known once it was unpacked.
        let size = match opened.file.packing {
            Packing::None => Some(metadata.len()),
            Packing::Zstd => digest.and_then(|digest| self.size_of(id, digest)),
        };
        if asked.head {
            return Ok(whole(size, digest, unread()));
        }

        if let Some((digest, range)) =
            digest.and_then(|digest| Some((digest, asked.range_of(digest)?)))
        {
            // All of it, asked for as a part, is checked on its way like the whole.
            let all_of_it = size.is_some_and(|size| {
                part_of(range, size)
                    == Part::Slice {
                        start: 0,
                        len: size,
                    }
            });
            if let (Some(size), true) = (size, all_of_it) {
                let (_, body) = self.checked_on_its_way(opened, idle_secs).await?;
                return Ok(slice(0, size, size, digest, body));
            }
            // "There is nothing after that" ends a download as well: of a file cut
            // short on disk it would confirm a piece as the whole.
            if size.is_none_or(|size| part_of(range, size) != Part::Whole) {
                let size = match self.check(&opened, digest).await {
                    Ok(size) => size,
                    Err(Unchecked::Failed(error)) => return Err(error),
                    Err(Unchecked::Busy) => {
                        let said = "the server is checking as many files as it can before it \
                                    sends a part of them; try again shortly, or ask for the \
                                    whole file";
                        return Ok(AppError::Busy(said.to_string()).into_response());
                    }
                };
                match part_of(range, size) {
                    Part::Whole => {}
                    Part::Outside => return Ok(outside(size)),
                    Part::Slice { start, len } => {
                        let content = opened.read(start, len).await?;
                        let body = body_of(content, idle_secs);
                        return Ok(slice(start, len, size, digest, body));
                    }
                }
            }
        }

        let (known, body) = self.checked_on_its_way(opened, idle_secs).await?;
        Ok(whole(known.or(size), digest, body))
    }

    /// The whole content as a body that breaks off if the digest does not match,
    /// and the length of a content that was read before this returns.
    async fn checked_on_its_way(
        &self,
        opened: Opened,
        idle_secs: u64,
    ) -> io::Result<(Option<u64>, Body)> {
        let mut content = opened.read(0, u64::MAX).await?;
        let Opened { id, file, .. } = opened;

        let mut beginning = Vec::new();
        let mut ended = false;
        while beginning.len() <= RESPONSE_CHUNK_BYTES && !ended {
            match content.next().await {
                Some(piece) => beginning.extend_from_slice(&piece?),
                None => ended = true,
            }
        }
        let beginning = Bytes::from(beginning);
        if ended {
            // All of it would be held back until the digest is known, so the
            // digest can as well decide the status.
            let size = beginning.len() as u64;
            if let Some(digest) = file.sha256.as_deref() {
                let verdict = matches(&digest_of(&beginning), digest, &file.what);
                self.note(id, digest, verdict.is_ok().then_some(size));
                verdict?;
            }
            return Ok((Some(size), Body::from(beginning)));
        }

        let content = futures::stream::iter([Ok(beginning)])
            .chain(content)
            .boxed();
        let body = match file.sha256 {
            None => body_of(content, idle_secs),
            Some(digest) => {
                let checked = self.clone();
                let noted = digest.clone();
                let content = sha256_verified_stream(content, digest, file.what, move |size| {
                    checked.note(id, &noted, size);
                });
                body_of(content.boxed(), idle_secs)
            }
        };
        Ok((None, body))
    }
}

/// Answer a request for a content that is in memory already, because the storage
/// has no path to give. It is checked before anything is said.
pub(crate) fn send_bytes(
    content: Vec<u8>,
    sha256: Option<&str>,
    what: &str,
    asked: &Asked,
    idle_secs: u64,
) -> io::Result<Response> {
    let content = Bytes::from(content);
    let size = content.len() as u64;
    if let Some(digest) = sha256 {
        matches(&digest_of(&content), digest, what)?;
        if let Some(range) = asked.range_of(digest) {
            match part_of(range, size) {
                Part::Whole => {}
                Part::Outside => return Ok(outside(size)),
                Part::Slice { start, len } => {
                    let part = content.slice(start as usize..(start + len) as usize);
                    let body = buffered_body_with_idle(part, idle_secs);
                    return Ok(slice(start, len, size, digest, body));
                }
            }
        }
    }
    let body = if asked.head {
        unread()
    } else {
        buffered_body_with_idle(content, idle_secs)
    };
    Ok(whole(Some(size), sha256, body))
}

fn digest_of(content: &[u8]) -> String {
    hex::encode(Sha256::digest(content))
}

/// Refuse a content that is not what was stored.
fn matches(actual: &str, expected: &str, what: &str) -> io::Result<()> {
    if actual == expected {
        return Ok(());
    }
    tracing::error!(
        %what,
        %expected,
        %actual,
        "integrity check failed — stored bytes do not match the digest recorded at upload; refusing to serve them"
    );
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{what} integrity check failed: expected sha256 {expected}, got {actual}"),
    ))
}

// ── The answer ───────────────────────────────────────────────────────────

fn body_of(content: Content, idle_secs: u64) -> Body {
    reader_body_with_idle(
        Bytes::new(),
        tokio_util::io::StreamReader::new(content),
        std::future::ready(Ok(())),
        idle_secs,
    )
}

/// The body of an answer to `HEAD`. Not an empty one: axum would state its
/// length, and that is not the length of the file.
fn unread() -> Body {
    Body::from_stream(futures::stream::empty::<io::Result<Bytes>>())
}

fn whole(size: Option<u64>, digest: Option<&str>, body: Body) -> Response {
    let mut response = Response::new(body);
    let headers = response.headers_mut();
    if let Some(size) = size {
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    }
    if let Some(digest) = digest {
        describe(headers, digest);
    }
    response
}

fn slice(start: u64, len: u64, size: u64, digest: &str, body: Body) -> Response {
    let mut response = whole(Some(len), Some(digest), body);
    *response.status_mut() = StatusCode::PARTIAL_CONTENT;
    let range = format!("bytes {start}-{}/{size}", start + len - 1);
    insert(response.headers_mut(), header::CONTENT_RANGE, &range);
    response
}

fn outside(size: u64) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
    let range = format!("bytes */{size}");
    insert(response.headers_mut(), header::CONTENT_RANGE, &range);
    response
}

/// What is said of a file whose content is known by its digest: parts of it can
/// be asked for, and the client can check what it has put together.
pub(crate) fn describe(headers: &mut HeaderMap, digest: &str) {
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    insert(headers, header::ETAG, &entity_tag(digest));
    insert(
        headers,
        HeaderName::from_static("x-checksum-sha256"),
        digest,
    );
}

fn insert(headers: &mut HeaderMap, name: HeaderName, value: &str) {
    if let Ok(value) = HeaderValue::from_str(value) {
        headers.insert(name, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_range_is_understood_and_everything_else_is_the_whole() {
        let slice = |start, len| Part::Slice { start, len };
        for (range, size, expected) in [
            ("bytes=0-9", 100, slice(0, 10)),
            ("bytes=90-", 100, slice(90, 10)),
            ("bytes=90-1000", 100, slice(90, 10)),
            ("bytes=-10", 100, slice(90, 10)),
            ("bytes=-1000", 100, slice(0, 100)),
            ("Bytes= 5 - 6 ", 100, slice(5, 2)),
            ("bytes=99-99", 100, slice(99, 1)),
            ("bytes=100-", 100, Part::Outside),
            ("bytes=-0", 100, Part::Outside),
            ("bytes=0-", 0, Part::Outside),
            ("bytes=-5", 0, Part::Outside),
            ("bytes=9-5", 100, Part::Whole),
            ("bytes=0-1,5-6", 100, Part::Whole),
            ("bytes=-", 100, Part::Whole),
            ("bytes=+5-9", 100, Part::Whole),
            ("bytes=5", 100, Part::Whole),
            ("lines=0-9", 100, Part::Whole),
            ("bytes=99999999999999999999-", 100, Part::Whole),
        ] {
            assert_eq!(part_of(range, size), expected, "{range} of {size}");
        }
    }

    fn stored(path: &std::path::Path, content: &[u8]) -> StoredFile {
        StoredFile {
            path: path.to_path_buf(),
            sha256: Some(digest_of(content)),
            packing: Packing::None,
            what: "test file".to_string(),
        }
    }

    /// The file of that name and content, which is there already.
    #[cfg(unix)]
    fn file_again(dir: &tempfile::TempDir, name: &str) -> StoredFile {
        stored(&dir.path().join(name), name.as_bytes())
    }

    async fn opened(path: &std::path::Path, content: &[u8]) -> Opened {
        let handle = tokio::fs::File::open(path).await.unwrap();
        let id = FileId::of(&handle.metadata().await.unwrap());
        Opened {
            handle,
            id,
            file: stored(path, content),
        }
    }

    /// One check, however many parts are asked for, and a new one for a file that
    /// was written to since.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_checked_file_is_not_read_again_until_it_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        std::fs::write(&path, b"content").unwrap();
        let checked = CheckedFiles::default();
        let digest = digest_of(b"content");

        let first = opened(&path, b"content").await;
        assert_eq!(checked.size_of(first.id, &digest), None);
        assert_eq!(checked.check(&first, &digest).await.unwrap(), 7);
        assert_eq!(checked.size_of(first.id, &digest), Some(7));
        // Another digest is another question.
        assert!(checked.check(&first, &digest_of(b"other")).await.is_err());
        assert_eq!(
            checked.size_of(first.id, &digest),
            None,
            "a file that failed a check is not remembered as good"
        );

        assert_eq!(checked.check(&first, &digest).await.unwrap(), 7);
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(&path, b"CONTENT").unwrap();
        let second = opened(&path, b"content").await;
        assert_ne!(first.id, second.id, "a rewritten file is another one");
        assert!(checked.check(&second, &digest).await.is_err());
    }

    /// The clock of the test goes on by itself while everybody waits.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn only_so_many_files_are_checked_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, name).unwrap();
            stored(&path, name.as_bytes())
        };
        let part = Asked {
            head: false,
            range: Some("bytes=1-2".to_string()),
            if_range: None,
        };
        let whole = Asked::default();
        let checked = CheckedFiles::default();
        let warm = checked.send(file("warm"), &part, 5).await.unwrap();
        assert_eq!(warm.status(), StatusCode::PARTIAL_CONTENT);

        let taken = checked.places.clone();
        let taken = taken.acquire_many_owned(CHECKS_AT_ONCE as u32).await;
        let begun = tokio::time::Instant::now();
        // Neither a file that was checked nor a whole one needs a place.
        let warm = checked.send(file_again(&dir, "warm"), &part, 5).await;
        assert_eq!(warm.unwrap().status(), StatusCode::PARTIAL_CONTENT);
        let sent = checked.send(file("whole"), &whole, 5).await.unwrap();
        assert_eq!(sent.status(), StatusCode::OK);
        assert!(begun.elapsed() < WAITS_FOR_CHECK);

        // Two that want the same file wait no longer than one.
        let cold = file("cold");
        let (one, other) = tokio::join!(
            checked.send(file_again(&dir, "cold"), &part, 5),
            checked.send(cold, &part, 5),
        );
        for refused in [one.unwrap(), other.unwrap()] {
            assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert!(refused.headers().contains_key(header::RETRY_AFTER));
        }
        let waited = begun.elapsed();
        assert!(waited >= WAITS_FOR_CHECK && waited < WAITS_FOR_CHECK * 2);
        let digest = digest_of(b"cold");
        let id = FileId::of(&std::fs::metadata(dir.path().join("cold")).unwrap());
        assert_eq!(checked.size_of(id, &digest), None);

        // One that gives up leaves its turn, and a place that is free is enough.
        let left = checked.send(file_again(&dir, "cold"), &part, 5);
        assert!(tokio::time::timeout(WAITS_FOR_CHECK / 2, left)
            .await
            .is_err());
        drop(taken);
        let sent = checked.send(file_again(&dir, "cold"), &part, 5).await;
        assert_eq!(sent.unwrap().status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(checked.size_of(id, &digest), Some(4));
        assert_eq!(checked.places.available_permits(), CHECKS_AT_ONCE);
    }

    #[test]
    fn the_oldest_files_are_forgotten_first() {
        let checked = CheckedFiles::default();
        let id = |inode| {
            Some(FileId {
                device: 1,
                inode,
                size: 1,
                modified: (0, 0),
                changed: (0, 0),
            })
        };
        for inode in 0..=REMEMBERED_FILES as u64 {
            checked.note(id(inode), "digest", Some(1));
        }
        assert_eq!(checked.size_of(id(0), "digest"), None);
        assert_eq!(checked.size_of(id(1), "digest"), Some(1));
        assert_eq!(checked.known().files.len(), REMEMBERED_FILES);
        assert_eq!(checked.known().order.len(), REMEMBERED_FILES);
    }

    /// A row from before digests: nothing to check it against, so nothing is
    /// promised about a part of it.
    #[tokio::test]
    async fn a_file_without_a_digest_is_sent_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        std::fs::write(&path, b"content").unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(header::RANGE, HeaderValue::from_static("bytes=1-2"));
        let asked = Asked::of(&Method::GET, &headers);
        let file = StoredFile {
            sha256: None,
            ..stored(&path, b"content")
        };
        let response = CheckedFiles::default().send(file, &asked, 5).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key(header::ACCEPT_RANGES));
        assert!(!response.headers().contains_key(header::ETAG));
        let body = axum::body::to_bytes(response.into_body(), 100)
            .await
            .unwrap();
        assert_eq!(&body[..], b"content");
    }
}
