//! A push over SSH, up to where all of it is here.
//!
//! It comes as slowly as its client likes, and the directory it was opened on can be
//! another repository's by the end. So nothing of it goes there before: the pack waits
//! in a file of its own, and is indexed, checked and published once the caller keeps
//! the repository where it is. A push over HTTP has its body staged for the same reason.

use std::future::Future;
use std::path::Path;

use anyhow::{Context, Result};
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncSeek, AsyncSeekExt, AsyncWrite, AsyncWriteExt,
    BufReader,
};

use super::{
    build_ref_advertisement, build_ref_list, carry_out, copy_pack_with_limit, drain_pack,
    enforce_ref_rules_off_worker, read_update_commands, send_response, writes_an_object,
    AppliedRefUpdates, CommandList, PushPolicy, ReceivePackOutcome, ReceivedPush,
    MAX_DRAINED_BYTES, MAX_PACK_INPUT_BYTES,
};
use crate::pkt_line::{write_flush, write_pkt_line};
use crate::protocol::pace::Paced;
use crate::protocol::pack_end::OnePack;
use crate::protocol::{tell_client_of_refusal, ServedRepository, KEPT_IN_MEMORY_BYTES};

/// A push all of which has been read, and none of which has happened. `P` is the place
/// its pack has on the disk.
pub struct ArrivedPush<P> {
    commands: CommandList,
    /// Nothing if no command of it needs one.
    pack: Option<KeptPack<P>>,
}

/// A pack, and its place if it is on the disk: that is given back with the file.
type KeptPack<P> = (Box<dyn AsyncRead + Send + Unpin>, Option<P>);

impl<P> ArrivedPush<P> {
    /// Advertise the refs of `repo`, if it is in place, and read what the client
    /// sends then. A pack that is not small waits in a file without a name in
    /// `staging`, for which `find_room` has a place, or a refusal in words for the pusher.
    ///
    /// `policy` is the one the push was let in with. A pack that none of its commands
    /// needs under that one is not kept.
    ///
    /// `idle_secs` is how long `stream` may be silent before it fails, 0 for as long as
    /// it likes: see [`crate::protocol::pace::Pace`].
    pub async fn receive<S>(
        repo: &impl ServedRepository,
        stream: &mut S,
        staging: &Path,
        policy: &PushPolicy,
        idle_secs: u64,
        find_room: impl FnOnce() -> std::result::Result<P, String>,
    ) -> Result<Self>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let repo_path_for_refs = repo.path().to_path_buf();
        let ref_list = crate::ref_advertisement::run_blocking_ref_read(move || {
            build_ref_list(&repo_path_for_refs)
        })
        .await;
        let in_place = repo.still_in_place().await;
        tell_client_of_refusal(stream, in_place).await?;
        for pkt in &build_ref_advertisement(&ref_list?, "git-receive-pack") {
            write_pkt_line(stream, pkt).await?;
        }
        write_flush(stream).await?;

        let mut reader = BufReader::new(stream);
        let mut commands = read_update_commands(&mut reader).await?;
        let is_wanted = commands.pack_follows
            && commands.refusal.is_none()
            && is_pack_wanted(repo.path(), &mut commands, policy).await?;

        let mut kept = None;
        if is_wanted {
            match keep_pack(&mut reader, idle_secs, find_room, file_in(staging)).await? {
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
        let (pack, _place) = match self.pack {
            Some(kept) => kept,
            None => (Box::new(tokio::io::empty()) as _, None),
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

/// Whether `error` says that the disk is full, or the share of the server on it.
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

/// The answer over HTTP to a push that found the disk full ([`NO_ROOM`]) before all of
/// it was there: git shows its user that, and nothing of an answer that has an error for
/// its status. `begun` is what the push begins with; an error if that is not all of its
/// commands.
pub async fn report_no_room(begun: &[u8]) -> Result<Vec<u8>> {
    let mut begun = BufReader::new(begun);
    let commands = read_update_commands(&mut begun).await?;
    // The end of what there is reads like the end of the list. The list has ended if
    // something follows it.
    anyhow::ensure!(!begun.fill_buf().await?.is_empty(), "commands are missing");
    let refused = super::refused_push(commands.updates, commands.report, NO_ROOM.to_string());
    let mut answer = Vec::new();
    PublishedPush(refused)
        .report(&mut answer)
        .await
        .report_status?;
    Ok(answer)
}

/// Read the pack into memory, or into `file` if it is not small and `find_room` has a
/// place for it, which it keeps only as long as it arrives at [`Paced`]'s rate. Otherwise
/// say why it is refused.
async fn keep_pack<R, W, P>(
    reader: &mut BufReader<R>,
    idle_secs: u64,
    find_room: impl FnOnce() -> std::result::Result<P, String>,
    file: impl Future<Output = Result<W>>,
) -> Result<std::result::Result<KeptPack<P>, String>>
where
    R: AsyncRead + Unpin,
    W: AsyncRead + AsyncWrite + AsyncSeek + Send + Unpin + 'static,
{
    let mut arriving = OnePack::new(reader);
    let kept = async {
        let mut head = Vec::new();
        // One byte more says that there is more.
        let most = KEPT_IN_MEMORY_BYTES + 1;
        let mut first = (&mut arriving).take(most as u64);
        copy_pack_with_limit(&mut first, &mut head, most).await?;
        if head.len() <= KEPT_IN_MEMORY_BYTES {
            let pack: KeptPack<P> = (Box::new(std::io::Cursor::new(head)), None);
            return anyhow::Ok(Ok(pack));
        }
        let place = match find_room() {
            Ok(place) => place,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let mut file = file.await?;
        let mut pack = head.chain(Paced::new(&mut arriving, idle_secs));
        copy_pack_with_limit(&mut pack, &mut file, MAX_PACK_INPUT_BYTES).await?;
        let written = "failed to write incoming pack stream";
        file.flush().await.context(written)?;
        file.rewind().await.context(written)?;
        let pack: KeptPack<P> = (Box::new(file), Some(place));
        Ok(Ok(pack))
    }
    .await;
    let refusal = match kept {
        Ok(Ok(pack)) => return Ok(Ok(pack)),
        Ok(Err(refusal)) => refusal,
        Err(error) if is_out_of_room(&error) => {
            tracing::error!(error = %format!("{error:#}"), "no room for a push");
            NO_ROOM.to_string()
        }
        // More than this server takes is the pusher's to hear about as well. What is
        // left of the pack stays unread, as in `drain_pack`.
        Err(error) => {
            return match crate::protocol::client_refusal(&error) {
                Some(refusal) => Ok(Err(refusal.reason().to_string())),
                None => Err(error),
            }
        }
    };
    // A client that is still sending does not listen. This much of the rest is read, for
    // it to hear why.
    let rest = &mut tokio::io::sink();
    copy_pack_with_limit(&mut arriving, rest, MAX_DRAINED_BYTES)
        .await
        .ok();
    Ok(Err(refusal))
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

    /// One object, stored as it is, and more than is kept in memory.
    fn large_pack() -> Vec<u8> {
        let zeros = vec![0; 2 * KEPT_IN_MEMORY_BYTES];
        let mut pack = b"PACK\0\0\0\x02\0\0\0\x01".to_vec();
        // A blob, and its size: four bits of it, then seven at a time.
        let mut size = zeros.len() >> 4;
        pack.push(0xb0 | (zeros.len() & 0xf) as u8);
        while size > 0x7f {
            pack.push(0x80 | (size & 0x7f) as u8);
            size >>= 7;
        }
        pack.push(size as u8);
        // A zlib stream of blocks that are not compressed, and the Adler-32 of the zeros.
        pack.extend_from_slice(&[0x78, 0x01]);
        for block in zeros.chunks(0xffff) {
            let length = block.len() as u16;
            pack.push(0);
            pack.extend_from_slice(&length.to_le_bytes());
            pack.extend_from_slice(&(!length).to_le_bytes());
            pack.extend_from_slice(block);
        }
        pack.extend_from_slice(&[1, 0, 0, 0xff, 0xff]);
        let sum = ((zeros.len() % 65521) as u32) << 16 | 1;
        pack.extend_from_slice(&sum.to_be_bytes());
        let mut hasher = gix::hash::hasher(gix::hash::Kind::Sha1);
        hasher.update(&pack);
        let sum = hasher.try_finalize().unwrap();
        pack.extend_from_slice(sum.as_slice());
        pack
    }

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

    impl AsyncRead for Full {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context,
            _: &mut tokio::io::ReadBuf,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    async fn refusal(file: Result<Full>) -> Result<Option<String>> {
        let pack = large_pack();
        let mut reader = BufReader::new(pack.as_slice());
        let kept = keep_pack(&mut reader, 0, || Ok(()), std::future::ready(file)).await;
        kept.map(|kept| kept.err())
    }

    #[tokio::test]
    async fn a_push_that_finds_the_disk_full_is_told_so() {
        for file in [
            Ok(Full),
            Err(io::Error::from(io::ErrorKind::StorageFull).into()),
        ] {
            assert_eq!(refusal(file).await.unwrap().as_deref(), Some(NO_ROOM));
        }
        let git = "git index-pack failed: fatal: cannot store pack file: No space left on device";
        assert!(is_out_of_room(&anyhow::anyhow!(git)));
        assert!(!is_out_of_room(&anyhow::anyhow!(
            "git index-pack failed: fatal: bad object"
        )));
        let denied = Err(io::Error::from(io::ErrorKind::PermissionDenied).into());
        let refused = refusal(denied).await;
        assert!(refused.is_err(), "any other failure is the server's");
    }

    /// Only a pack that does not fit in memory needs a place, and it has it for as long
    /// as its file.
    #[tokio::test]
    async fn a_small_pack_needs_no_room() {
        let no_room = || Err::<(), _>("no room".to_string());
        let directory = tempfile::tempdir().unwrap();
        let mut small = BufReader::new(PACK);
        let kept = keep_pack(&mut small, 0, no_room, file_in(directory.path())).await;
        let (mut pack, place) = kept.unwrap().unwrap();
        let mut bytes = Vec::new();
        pack.read_to_end(&mut bytes).await.unwrap();
        assert!(bytes == PACK && place.is_none());

        let large = large_pack();
        let mut reader = BufReader::new(large.as_slice());
        let refused = keep_pack(&mut reader, 0, no_room, file_in(directory.path())).await;
        assert_eq!(refused.unwrap().err().as_deref(), Some("no room"));

        let mut reader = BufReader::new(large.as_slice());
        let kept = keep_pack(&mut reader, 0, || Ok(()), file_in(directory.path())).await;
        let (mut pack, place) = kept.unwrap().unwrap();
        let mut bytes = Vec::new();
        pack.read_to_end(&mut bytes).await.unwrap();
        assert!(bytes == large && place.is_some());
    }

    #[tokio::test]
    async fn a_push_over_http_hears_that_there_is_no_room() {
        let (old, new) = ("0".repeat(40), "1".repeat(40));
        let line = format!("{old} {new} refs/heads/main\0report-status\n");
        let begun = format!("{:04x}{line}0000PACK", line.len() + 4);
        let said = report_no_room(begun.as_bytes()).await.unwrap();
        let said = String::from_utf8(said).unwrap();
        assert!(said.contains(&format!("unpack {NO_ROOM}")), "{said}");
        assert!(
            said.contains(&format!("ng refs/heads/main {NO_ROOM}")),
            "{said}"
        );
        for cut in [line.len() + 4, line.len() + 6, line.len()] {
            let cut = &begun.as_bytes()[..cut];
            assert!(report_no_room(cut).await.is_err());
        }
    }
}
