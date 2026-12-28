//! Uploading LFS objects to another server — what a push mirror sends beside
//! its refs.
//!
//! `git push` moves pointer files and nothing they point at, so a push mirror
//! of a repository with LFS used to leave the remote with pointers whose
//! objects were nowhere there: `git lfs pull` from the mirror answered `404`
//! (card_c5bd09ee37e9). This module is the opposite of [`crate::lfs::fetch`]:
//! it asks the remote's batch API for `upload` actions, sends this server's
//! copy of every object the remote does not have yet, and confirms each one
//! through `verify` when the remote asks for it — what the git-lfs client's
//! pre-push hook does.
//!
//! ## Where requests go, and with what
//!
//! The rules of [`crate::lfs::fetch`], through the same
//! [`LfsBatchClient`]: the batch endpoint is derived from the mirror's URL, an
//! `href` the remote answers with goes through the caller's
//! [`LfsSourceGuard`] before anything connects to it, one on another origin
//! must be `https`, and the mirror's credential goes to an `href` only on the
//! endpoint's own origin when the action names no `Authorization` of its own.
//!
//! ## What a failure is
//!
//! An object that did not reach the remote — this server has no copy of it,
//! the remote refused it, the transfer broke off — is a [`LfsFetchFailure`]
//! with the oid, a path it is committed under and a reason written here, and
//! the remaining objects are still sent. An error returned from
//! [`LfsUploader::upload`] is this server's own: a blob store that could not be
//! read.

use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use futures::StreamExt as _;
use rg_git::credentials::GitCredentials;

use crate::blob_storage::BlobStorage;
use crate::lfs::fetch::{
    failure, BatchObject, LfsBatchClient, LfsFetchFailure, LfsSourceGuard, ATTEMPTS, BATCH_SIZE,
    LFS_MEDIA_TYPE, RETRY_BACKOFF,
};
use crate::lfs::pointer::PointerInHistory;
use crate::lfs::service::{LfsObjectSource, LfsRepository};
use tokio::sync::watch;
use tokio_util::io::ReaderStream;

/// How much of an object goes out at a time.
const CHUNK_BYTES: usize = 64 * 1024;

/// What one [`LfsUploader::upload`] did.
#[derive(Debug, Default)]
pub struct LfsUploadOutcome {
    /// Objects sent to the remote (and confirmed, when it asked for that).
    pub uploaded: usize,
    /// Objects the remote said it already had.
    pub already_present: usize,
    pub failed: Vec<LfsFetchFailure>,
}

/// Sends the LFS objects of one repository on this server to one remote.
pub struct LfsUploader<'a> {
    storage: &'a dyn BlobStorage,
    repo_root: &'a Path,
    source: LfsRepository<'a>,
    batch: LfsBatchClient<'a>,
    /// How many objects it has sent.
    sent: usize,
}

/// How one object ended up on the remote.
enum Sent {
    Uploaded,
    AlreadyThere,
}

impl<'a> LfsUploader<'a> {
    /// An uploader from `source` to the repository at `remote_url`.
    /// Network-free, like [`LfsBatchClient::new`].
    pub fn new(
        storage: &'a dyn BlobStorage,
        repo_root: &'a Path,
        source: LfsRepository<'a>,
        remote_url: &str,
        credentials: Option<GitCredentials>,
        guard: &'a dyn LfsSourceGuard,
    ) -> Result<Self> {
        Ok(Self {
            storage,
            repo_root,
            source,
            batch: LfsBatchClient::new("the push mirror", remote_url, credentials, guard)?,
            sent: 0,
        })
    }

    /// Wait no longer than `idle` for a remote that has stopped taking an object,
    /// if that is less than usual.
    pub(crate) fn wait_at_most(mut self, idle: Duration) -> Self {
        self.batch.wait_at_most(idle);
        self
    }

    /// Whether the remote ran into a time limit with anything asked of it.
    pub(crate) fn ran_out_of_time(&self) -> bool {
        self.batch.ran_out_of_time()
    }

    /// How many objects it has sent, also in an [`Self::upload`] that was dropped.
    pub(crate) fn sent(&self) -> usize {
        self.sent
    }

    /// Give the remote every object of `pointers` it does not have yet.
    pub async fn upload(&mut self, pointers: &[PointerInHistory]) -> Result<LfsUploadOutcome> {
        let mut outcome = LfsUploadOutcome::default();
        for chunk in pointers.chunks(BATCH_SIZE) {
            let entries = chunk.iter().collect::<Vec<_>>();
            let answer = match self.batch.request("upload", &entries, None).await? {
                Ok(answer) => answer,
                Err(reason) => {
                    outcome
                        .failed
                        .extend(chunk.iter().map(|entry| failure(entry, reason.clone())));
                    continue;
                }
            };
            for entry in chunk {
                match self
                    .upload_one(entry, answer.get(&entry.pointer.oid))
                    .await?
                {
                    Ok(Sent::Uploaded) => {
                        outcome.uploaded += 1;
                        self.sent += 1;
                    }
                    Ok(Sent::AlreadyThere) => outcome.already_present += 1,
                    Err(reason) => {
                        tracing::warn!(
                            oid = %entry.pointer.oid,
                            path = %entry.path,
                            repo_id = self.source.id,
                            reason,
                            "an LFS object could not be sent to a push mirror"
                        );
                        outcome.failed.push(failure(entry, reason));
                    }
                }
            }
        }
        Ok(outcome)
    }

    /// Send one object. The outer `Err` is this server's; the inner one is
    /// the object's reason for not arriving.
    async fn upload_one(
        &mut self,
        entry: &PointerInHistory,
        answer: Option<&BatchObject>,
    ) -> Result<std::result::Result<Sent, String>> {
        let Some(answer) = answer else {
            return Ok(Err(
                "the push mirror's batch answer did not mention this object".to_string(),
            ));
        };
        if let Some(error) = &answer.error {
            return Ok(Err(match error.code {
                413 => "the push mirror refused this object as too large (413)".to_string(),
                422 => "the push mirror considers this object's pointer invalid (422)".to_string(),
                code => format!("the push mirror refused to take this object ({code})"),
            }));
        }
        let actions = answer.actions.as_ref();
        // No `upload` action is how the batch API says "I have it".
        let Some(upload) = actions.and_then(|actions| actions.upload.as_ref()) else {
            return Ok(Ok(Sent::AlreadyThere));
        };
        let request = match self.batch.prepare(upload, "upload") {
            Ok(request) => request,
            Err(reason) => return Ok(Err(reason)),
        };

        let mut backoff = RETRY_BACKOFF;
        let mut attempt = 1;
        let response = loop {
            // Built again for every try: a body is a stream, and a stream that
            // went out once is spent.
            let (moved, moves) = watch::channel(());
            let body = match self.object_body(entry, moved).await? {
                Ok(body) => body,
                Err(reason) => return Ok(Err(reason)),
            };
            let request = request
                .build(reqwest::Method::PUT, self.batch.credentials())
                .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                // A length rather than a chunked body: object stores behind a
                // signed `href` refuse an upload that does not announce one.
                .header(reqwest::header::CONTENT_LENGTH, entry.pointer.size)
                .body(body);
            let result = send_while_it_moves(request, moves, self.batch.idle()).await;
            let transient = match &result {
                Ok(response) => {
                    let status = response.status();
                    status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
                }
                Err(NotSent::Quiet(_)) => true,
                Err(NotSent::Http(error)) => error.is_connect() || error.is_timeout(),
            };
            if !transient || attempt >= ATTEMPTS {
                break result;
            }
            tokio::time::sleep(backoff).await;
            backoff *= 2;
            attempt += 1;
        };
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                match &error {
                    NotSent::Quiet(_) => self.batch.note_out_of_time(),
                    NotSent::Http(error) => self.batch.note(error),
                }
                let error = anyhow::Error::from(error);
                tracing::warn!(
                    oid = %entry.pointer.oid,
                    error = %format!("{error:#}"),
                    "an LFS upload to a push mirror did not complete"
                );
                return Ok(Err(
                    "the upload to the push mirror did not complete".to_string()
                ));
            }
        };
        if !response.status().is_success() {
            return Ok(Err(format!(
                "the push mirror answered {} to the upload",
                response.status()
            )));
        }

        let Some(verify) = actions.and_then(|actions| actions.verify.as_ref()) else {
            return Ok(Ok(Sent::Uploaded));
        };
        let request = match self.batch.prepare(verify, "verify") {
            Ok(request) => request,
            Err(reason) => return Ok(Err(reason)),
        };
        let body = serde_json::json!({
            "oid": entry.pointer.oid,
            "size": entry.pointer.size,
        })
        .to_string();
        let response = crate::lfs::fetch::send_with_retry(|| {
            request
                .build(reqwest::Method::POST, self.batch.credentials())
                .header(reqwest::header::ACCEPT, LFS_MEDIA_TYPE)
                .header(reqwest::header::CONTENT_TYPE, LFS_MEDIA_TYPE)
                .body(body.clone())
        })
        .await;
        match response {
            Ok(response) if response.status().is_success() => Ok(Ok(Sent::Uploaded)),
            Ok(response) => Ok(Err(format!(
                "the push mirror did not confirm the upload ({})",
                response.status()
            ))),
            Err(error) => {
                self.batch.note(&error);
                tracing::warn!(
                    oid = %entry.pointer.oid,
                    error = %format!("{error:#}"),
                    "a push mirror's LFS verify address could not be reached"
                );
                Ok(Err(
                    "the push mirror's verify address could not be reached".to_string()
                ))
            }
        }
    }

    /// This server's copy of `entry`, as a request body that streams it and tells
    /// `moved` of every piece that is taken. The outer `Err` is the blob store's;
    /// the inner one says this server has no usable copy.
    async fn object_body(
        &self,
        entry: &PointerInHistory,
        moved: watch::Sender<()>,
    ) -> Result<std::result::Result<reqwest::Body, String>> {
        let oid = &entry.pointer.oid;
        let expected = entry.pointer.size;
        let legacy =
            crate::lfs::service::lfs_root(self.repo_root, self.source.owner, self.source.name);
        let source = match crate::lfs::service::read_object_source(
            self.storage,
            &legacy,
            self.source.owner,
            self.source.name,
            oid,
        )
        .await
        {
            Ok(source) => source,
            Err(error) if is_absent(&error) => {
                return Ok(Err("this server does not have this object".to_string()))
            }
            Err(error) => return Err(error),
        };
        let mismatch = |found: u64| {
            format!("this server's copy is {found} bytes; the pointer declares {expected}")
        };
        match source {
            LfsObjectSource::Local {
                path,
                compressed: false,
            } => {
                let file = tokio::fs::File::open(&path).await.map_err(|error| {
                    crate::platform::fs::path_error(
                        "LFS object file",
                        &path,
                        &error,
                        crate::platform::fs::LFS_STORAGE_HINT,
                    )
                })?;
                let length = file
                    .metadata()
                    .await
                    .map_err(|error| {
                        crate::platform::fs::path_error(
                            "LFS object file",
                            &path,
                            &error,
                            crate::platform::fs::LFS_STORAGE_HINT,
                        )
                    })?
                    .len();
                if length != expected {
                    return Ok(Err(mismatch(length)));
                }
                Ok(Ok(streamed(file, moved)))
            }
            LfsObjectSource::Local {
                path,
                compressed: true,
            } => {
                // Opened here, so that a file that cannot be read is reported
                // as this server's failure rather than as a broken transfer.
                let file = tokio::fs::File::open(&path)
                    .await
                    .map_err(|error| {
                        crate::platform::fs::path_error(
                            "LFS object file",
                            &path,
                            &error,
                            crate::platform::fs::LFS_STORAGE_HINT,
                        )
                    })?
                    .into_std()
                    .await;
                Ok(Ok(decompressing_body(file, path, moved)))
            }
            LfsObjectSource::Bytes { data, compressed } => {
                let data = if compressed {
                    tokio::task::spawn_blocking(move || zstd::decode_all(data.as_slice()))
                        .await
                        .map_err(|error| anyhow::anyhow!("LFS object decompression task: {error}"))?
                        .map_err(|error| {
                            anyhow::anyhow!("failed to decompress LFS object {oid}: {error}")
                        })?
                } else {
                    data
                };
                if data.len() as u64 != expected {
                    return Ok(Err(mismatch(data.len() as u64)));
                }
                Ok(Ok(streamed(std::io::Cursor::new(data), moved)))
            }
        }
    }
}

/// Why there is no answer to an upload.
#[derive(Debug, thiserror::Error)]
enum NotSent {
    /// Without its address: that of an object store is signed.
    #[error(transparent)]
    Http(reqwest::Error),
    #[error("the remote took nothing of it, and gave no answer, for {0:?}")]
    Quiet(Duration),
}

/// Send `request` for as long as something of its body `moves`, or it is answered,
/// within `idle` each time.
async fn send_while_it_moves(
    request: reqwest::RequestBuilder,
    mut moves: watch::Receiver<()>,
    idle: Duration,
) -> std::result::Result<reqwest::Response, NotSent> {
    let answer = request.send();
    tokio::pin!(answer);
    let mut all_taken = false;
    loop {
        tokio::select! {
            answer = &mut answer => {
                return answer.map_err(|error| NotSent::Http(error.without_url()));
            }
            // The other end goes with the body.
            moved = moves.changed(), if !all_taken => all_taken = moved.is_err(),
            () = tokio::time::sleep(idle) => return Err(NotSent::Quiet(idle)),
        }
    }
}

/// A body of what `source` holds, telling `moved` of every piece that is taken.
fn streamed(
    source: impl tokio::io::AsyncRead + Send + 'static,
    moved: watch::Sender<()>,
) -> reqwest::Body {
    reqwest::Body::wrap_stream(
        ReaderStream::with_capacity(source, CHUNK_BYTES).inspect(move |_| moved.send_replace(())),
    )
}

/// Whether `error` says the object is not in the store — as opposed to a
/// store that could not be asked.
fn is_absent(error: &anyhow::Error) -> bool {
    error.downcast_ref::<crate::error::NotFound>().is_some()
        || matches!(
            error.downcast_ref::<crate::blob_storage::BlobStorageError>(),
            Some(crate::blob_storage::BlobStorageError::NotFound(_))
        )
}

/// A body that decompresses a zstd object on a blocking thread as the request
/// reads it, a chunk at a time: an object may be gigabytes.
fn decompressing_body(
    file: std::fs::File,
    path: std::path::PathBuf,
    moved: watch::Sender<()>,
) -> reqwest::Body {
    let (sender, receiver) = tokio::sync::mpsc::channel::<std::io::Result<Vec<u8>>>(8);
    tokio::task::spawn_blocking(move || {
        use std::io::Read;
        // A body error reaches the uploader only as a broken transfer, so
        // this is the one place the file can still be named.
        let aborted = |error: &std::io::Error| {
            let message = crate::platform::fs::describe_path_error(
                "LFS object file",
                &path,
                error,
                crate::platform::fs::LFS_STORAGE_HINT,
            );
            tracing::error!(error = %message, "an LFS object could not be read for a push mirror");
            std::io::Error::other(message)
        };
        let mut decoder = match zstd::stream::Decoder::new(file) {
            Ok(decoder) => decoder,
            Err(error) => {
                // A receiver that is gone is an upload that already ended.
                drop(sender.blocking_send(Err(aborted(&error))));
                return;
            }
        };
        let mut buffer = vec![0_u8; CHUNK_BYTES];
        loop {
            match decoder.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    if sender.blocking_send(Ok(buffer[..read].to_vec())).is_err() {
                        break;
                    }
                }
                Err(error) => {
                    drop(sender.blocking_send(Err(aborted(&error))));
                    break;
                }
            }
        }
    });
    let pieces = futures::stream::unfold(receiver, |mut receiver| async move {
        receiver.recv().await.map(|item| (item, receiver))
    });
    reqwest::Body::wrap_stream(pieces.inspect(move |_| moved.send_replace(())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

    struct Loopback;

    impl LfsSourceGuard for Loopback {
        fn client_for(&self, _url: &str) -> Result<reqwest::ClientBuilder> {
            Ok(crate::net::outbound_client_builder())
        }
    }

    const PIECE: usize = 1024 * 1024;
    const SIZE: usize = 32 * PIECE;

    /// An LFS server that takes an object in pieces, with a pause of `pause` before
    /// each; without one it takes nothing at all.
    async fn serve(oid: String, pause: Option<Duration>) -> std::net::SocketAddr {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        // What waits in here is out of sight of whoever sends.
        socket.set_recv_buffer_size(64 * 1024).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(16).unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let oid = oid.clone();
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let (mut head, mut length) = (String::new(), 0);
                    while stream.read_line(&mut head).await.unwrap() > 2 {
                        let line = head.lines().last().unwrap().to_ascii_lowercase();
                        if let Some(value) = line.strip_prefix("content-length:") {
                            length = value.trim().parse().unwrap();
                        }
                    }
                    let mut answer = String::new();
                    if head.starts_with("POST ") {
                        let mut body = vec![0; length];
                        stream.read_exact(&mut body).await.unwrap();
                        let href = format!("http://{address}/object");
                        answer = serde_json::json!({"objects": [{
                            "oid": oid,
                            "actions": {"upload": {"href": href}},
                        }]})
                        .to_string();
                    } else {
                        let Some(pause) = pause else {
                            return std::future::pending().await;
                        };
                        assert_eq!(length, SIZE);
                        let mut piece = vec![0; PIECE];
                        for _ in 0..SIZE / PIECE {
                            tokio::time::sleep(pause).await;
                            stream.read_exact(&mut piece).await.unwrap();
                        }
                    }
                    let answer = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                        answer.len()
                    );
                    stream.write_all(answer.as_bytes()).await.unwrap();
                });
            }
        });
        address
    }

    /// What came of sending an object of [`SIZE`] to a server like [`serve`].
    async fn upload(
        compressed: bool,
        pause: Option<Duration>,
        idle: Duration,
    ) -> (LfsUploadOutcome, bool) {
        let directory = tempfile::tempdir().unwrap();
        let storage = crate::blob_storage::instance_blob_storage(directory.path());
        let oid = "ab".repeat(32);
        let mut data = vec![7; SIZE];
        if compressed {
            data = zstd::encode_all(data.as_slice(), 1).unwrap();
        }
        let key = crate::lfs::service::lfs_object_key("owner", "name", &oid, compressed).unwrap();
        storage.put(&key, &data).await.unwrap();
        let address = serve(oid.clone(), pause).await;
        let source = LfsRepository {
            id: 1,
            owner: "owner",
            name: "name",
        };
        let remote = format!("http://{address}/a.git");
        let mut uploader =
            LfsUploader::new(&storage, directory.path(), source, &remote, None, &Loopback)
                .unwrap()
                .wait_at_most(idle);
        let object = PointerInHistory {
            pointer: crate::lfs::pointer::LfsPointer {
                oid,
                size: SIZE as u64,
            },
            path: "large.bin".to_string(),
        };
        let outcome = uploader.upload(&[object]).await.unwrap();
        assert_eq!(uploader.sent(), outcome.uploaded);
        (outcome, uploader.ran_out_of_time())
    }

    /// card_a0a359279084: an object may take longer than a remote may be silent, as long
    /// as the remote goes on taking it.
    #[tokio::test]
    async fn an_object_may_take_as_long_as_it_moves() {
        for compressed in [false, true] {
            let began = std::time::Instant::now();
            let idle = Duration::from_millis(1500);
            let pause = Some(Duration::from_millis(100));
            let (outcome, out_of_time) = upload(compressed, pause, idle).await;
            assert_eq!(outcome.uploaded, 1, "{:?}", outcome.failed);
            assert!(!out_of_time);
            assert!(began.elapsed() > 2 * idle, "it was over too soon to tell");
        }
    }

    #[tokio::test]
    async fn a_remote_that_takes_nothing_has_run_out_of_time() {
        let (outcome, out_of_time) = upload(false, None, Duration::from_millis(300)).await;
        assert_eq!(outcome.failed.len(), 1);
        assert!(out_of_time);
    }
}
