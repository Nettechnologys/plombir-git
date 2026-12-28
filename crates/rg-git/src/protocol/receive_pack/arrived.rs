//! A push over SSH, up to where all of it is here.
//!
//! It comes as slowly as its client likes, and the directory it was opened on can be
//! another repository's by the end. So nothing of it goes there before: the pack waits
//! in a file of its own, and is indexed, checked and published once the caller keeps
//! the repository where it is. A push over HTTP has its body staged for the same reason.

use std::path::Path;

use anyhow::{Context, Result};
use tokio::io::{AsyncRead, AsyncSeek, AsyncSeekExt, AsyncWrite, AsyncWriteExt, BufReader};

use super::{
    build_ref_advertisement, build_ref_list, carry_out, copy_pack_with_limit, drain_pack,
    enforce_ref_rules_off_worker, read_update_commands, send_response, writes_an_object,
    AppliedRefUpdates, CommandList, PushPolicy, ReceivePackOutcome, ReceivedPush,
    MAX_DRAINED_BYTES, MAX_PACK_INPUT_BYTES,
};
use crate::pkt_line::{write_flush, write_pkt_line};
use crate::protocol::pack_end::OnePack;

/// A push all of which has been read, and none of which has happened.
pub struct ArrivedPush {
    commands: CommandList,
    /// Nothing if no command of it needs one.
    pack: Option<tokio::fs::File>,
}

impl ArrivedPush {
    /// Advertise the refs of the repository at `repo_path`, and read what the client
    /// sends then. Its pack waits in a file without a name in `staging`.
    ///
    /// `policy` is the one the push was let in with. A pack that none of its commands
    /// needs under that one is not kept.
    pub async fn receive<S>(
        repo_path: &Path,
        stream: &mut S,
        staging: &Path,
        policy: &PushPolicy,
    ) -> Result<Self>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let repo_path_for_refs = repo_path.to_path_buf();
        let ref_list = crate::ref_advertisement::run_blocking_ref_read(move || {
            build_ref_list(&repo_path_for_refs)
        })
        .await?;
        for pkt in &build_ref_advertisement(&ref_list, "git-receive-pack") {
            write_pkt_line(stream, pkt).await?;
        }
        write_flush(stream).await?;

        let mut reader = BufReader::new(stream);
        let mut commands = read_update_commands(&mut reader).await?;
        // A client that has nothing to push needs nothing.
        if let (None, Some(admission), false) = (
            &commands.refusal,
            &policy.admission,
            commands.updates.is_empty(),
        ) {
            commands.refusal = admission.admit().err();
        }
        let is_wanted = commands.pack_follows
            && commands.refusal.is_none()
            && is_pack_wanted(repo_path, &mut commands, policy).await?;

        let mut kept = None;
        if is_wanted {
            match keep_pack(&mut reader, file_in(staging).await).await? {
                Ok(pack) => kept = Some(pack),
                Err(refusal) => {
                    commands.refusal = Some(refusal);
                    commands.pack_follows = false;
                }
            }
        } else if commands.pack_follows {
            let drained = drain_pack(&mut reader).await;
            if commands.refusal.is_none() {
                drained?;
            } else if let Err(error) = drained {
                // The refusal is already decided, and a client that stops sending is no
                // reason to lose it.
                tracing::warn!(
                    error = %format!("{error:#}"),
                    "receive-pack stopped reading the pack of a refused push"
                );
            }
            commands.pack_follows = false;
        }
        Ok(Self {
            commands,
            pack: kept,
        })
    }

    /// Whether anything is left of it to be done: a client may have nothing to push, and
    /// a push may have been refused as a whole.
    pub fn is_pending(&self) -> bool {
        self.commands.refusal.is_none() && !self.commands.updates.is_empty()
    }

    /// Nothing of it is to happen, for a reason in words for the pusher.
    pub fn refuse(&mut self, reason: String) {
        self.commands.refusal = Some(reason);
        self.commands.pack_follows = false;
    }

    /// Do what is left of it in the repository at `repo_path`, which stays that
    /// repository until `applied` is settled: the caller sees to it.
    pub async fn publish(
        self,
        repo_path: &Path,
        policy: &PushPolicy,
        applied: &AppliedRefUpdates,
    ) -> Result<PublishedPush> {
        let pack: Box<dyn AsyncRead + Send + Unpin> = match self.pack {
            Some(pack) => Box::new(pack),
            None => Box::new(tokio::io::empty()),
        };
        let mut pack = BufReader::new(pack);
        carry_out(repo_path, &mut pack, self.commands, policy, applied)
            .await
            .map(PublishedPush)
    }
}

/// What the pusher hears when the disk of the server is full.
pub(super) const NO_ROOM: &str =
    "the server has no space left for this push; none of its refs moved";

pub(super) fn is_out_of_room(error: &anyhow::Error) -> bool {
    use std::io::ErrorKind::{QuotaExceeded, StorageFull};

    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| matches!(error.kind(), StorageFull | QuotaExceeded))
    }) || {
        // Git says it in words.
        let said = format!("{error:#}");
        ["No space left on device", "Disk quota exceeded"]
            .iter()
            .any(|full| said.contains(full))
    }
}

/// Read the pack into `file`, or say why it is refused.
async fn keep_pack<R, W>(
    reader: &mut BufReader<R>,
    file: Result<W>,
) -> Result<std::result::Result<W, String>>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + AsyncSeek + Unpin,
{
    let mut arriving = OnePack::new(reader);
    let kept = async {
        let mut file = file?;
        copy_pack_with_limit(&mut arriving, &mut file, MAX_PACK_INPUT_BYTES).await?;
        let written = "failed to write incoming pack stream";
        file.flush().await.context(written)?;
        file.rewind().await.context(written)?;
        anyhow::Ok(file)
    }
    .await;
    let error = match kept {
        Ok(file) => return Ok(Ok(file)),
        Err(error) => error,
    };
    if is_out_of_room(&error) {
        tracing::error!(error = %format!("{error:#}"), "no room for a push");
        // A client that is still sending does not listen. This much of the rest is read,
        // for it to hear why.
        let rest = &mut tokio::io::sink();
        copy_pack_with_limit(&mut arriving, rest, MAX_DRAINED_BYTES)
            .await
            .ok();
        return Ok(Err(NO_ROOM.to_string()));
    }
    // More than this server takes is the pusher's to hear about as well. What is left of
    // the pack stays unread, as in `drain_pack`.
    match crate::protocol::client_refusal(&error) {
        Some(refusal) => Ok(Err(refusal.reason().to_string())),
        None => Err(error),
    }
}

/// A file without a name in `directory`: nothing is left of it, however this ends.
async fn file_in(directory: &Path) -> Result<tokio::fs::File> {
    let wanted = directory.to_path_buf();
    let made = tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&wanted)?;
        tempfile::tempfile_in(&wanted)
    })
    .await
    .context("receive-pack staging did not complete")?;
    let file = made.with_context(|| {
        let directory = directory.display();
        format!("failed to create a file for the incoming pack in {directory}")
    })?;
    Ok(tokio::fs::File::from_std(file))
}

/// Whether a command that needs the pack is left once `policy` has judged them. If none
/// is, each has got its refusal. A deletion needs no pack, and what it asks of the
/// repository is asked when that is kept in place.
async fn is_pack_wanted(
    repo_path: &Path,
    commands: &mut CommandList,
    policy: &PushPolicy,
) -> Result<bool> {
    let updates = commands.updates.iter().filter(|it| writes_an_object(it));
    let judged = updates.cloned().collect();
    let judged = enforce_ref_rules_off_worker(repo_path, judged, policy).await?;
    if judged.iter().any(writes_an_object) {
        return Ok(true);
    }
    let updates = commands.updates.iter_mut();
    for (update, refused) in updates.filter(|it| writes_an_object(it)).zip(judged) {
        *update = refused;
    }
    Ok(false)
}

/// A push with whose repository all is done, and whose client has not heard of it.
pub struct PublishedPush(ReceivedPush);

impl PublishedPush {
    /// Tell the client. What became of the push does not depend on whether it hears.
    pub async fn report<W>(self, stream: &mut W) -> ReceivePackOutcome
    where
        W: AsyncWrite + Unpin,
    {
        let ReceivedPush {
            updates: ref_updates,
            report,
            refusal,
        } = self.0;
        let report_status = send_response(stream, &ref_updates, report, refusal.as_deref()).await;
        ReceivePackOutcome {
            ref_updates,
            report_status,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    /// The head of a pack of nothing, and its checksum.
    const PACK: &[u8] = b"PACK\0\0\0\x02\0\0\0\0\x02\x9d\x08\x82\x3b\xd8\xa8\xea\xb5\x10\xad\x6a\xc7\x5c\x82\x3c\xfd\x3e\xd3\x1e";

    /// A file on a disk that is full.
    struct Full;

    impl AsyncWrite for Full {
        fn poll_write(self: Pin<&mut Self>, _: &mut Context, _: &[u8]) -> Poll<io::Result<usize>> {
            Poll::Ready(Err(io::ErrorKind::StorageFull.into()))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncSeek for Full {
        fn start_seek(self: Pin<&mut Self>, _: io::SeekFrom) -> io::Result<()> {
            Ok(())
        }
        fn poll_complete(self: Pin<&mut Self>, _: &mut Context) -> Poll<io::Result<u64>> {
            Poll::Ready(Ok(0))
        }
    }

    #[tokio::test]
    async fn a_push_that_finds_the_disk_full_is_told_so() {
        for file in [
            Ok(Full),
            Err(io::Error::from(io::ErrorKind::StorageFull).into()),
        ] {
            let kept = keep_pack(&mut BufReader::new(PACK), file).await;
            assert_eq!(kept.unwrap().err().as_deref(), Some(NO_ROOM));
        }
        let git = "git index-pack failed: fatal: cannot store pack file: No space left on device";
        assert!(is_out_of_room(&anyhow::anyhow!(git)));
        assert!(!is_out_of_room(&anyhow::anyhow!(
            "git index-pack failed: fatal: bad object"
        )));
        let denied = Err(io::Error::from(io::ErrorKind::PermissionDenied).into());
        let kept = keep_pack::<_, Full>(&mut BufReader::new(PACK), denied).await;
        assert!(kept.is_err(), "any other failure is the server's");
    }
}
