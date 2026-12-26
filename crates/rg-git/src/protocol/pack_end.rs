//! Finding where a pushed pack ends.
//!
//! A pack says itself where it ends: a header with the number of objects, the
//! objects, a checksum. The protocol promises nothing after it — not even the
//! end of the stream. Stock git closes its side once the pack is out; JGit
//! keeps the channel open and waits for the report. A server that read to the
//! end of the stream left such a client waiting until the idle watchdog cut it
//! off, its branch unmoved (card_dde22bd0ba2f).
//!
//! An object gives its unpacked size, never its packed one, so the only way to
//! the next object is through its zlib stream. [`PackScanner`] unpacks each
//! object into a scratch buffer it overwrites, and keeps nothing.
//!
//! Every number in a pack is the client's word. The object count only counts
//! down and allocates nothing; a size is checked against what the stream really
//! holds, and before that against what is left of [`MAX_UNPACKED_BYTES`]: a
//! megabyte of input can unpack to a gigabyte, so a limit on the input alone
//! limits nothing. Whether the pack is *valid* — the checksum, the deltas, the bases of a
//! thin pack — stays the indexer's question: it is handed every byte up to the
//! end found here, and a pack this module cannot follow is handed over cut
//! short, which no indexer accepts.
//!
//! The object format is SHA-1, the only one this server speaks (it advertises
//! `object-format=sha1` and refuses any other object id).

use std::io;
use std::pin::Pin;
use std::task::{ready, Context, Poll};

use anyhow::{bail, Result};
use gix::zlib::{Decompress, FlushDecompress, Status};
use tokio::io::{AsyncBufRead, AsyncRead, ReadBuf};

use super::ClientRefusal;

/// `PACK`, the version, the object count.
const HEADER_LEN: usize = 12;
/// A SHA-1: the checksum at the end, and the base a reference delta names.
const HASH_LEN: usize = 20;
/// Bytes unpacked at a time.
const SCRATCH_LEN: usize = 16 * 1024;
/// How much may be unpacked before the worker is given back. A few kilobytes of
/// input can unpack to megabytes, a thousandfold.
const UNPACKED_PER_TURN: u64 = 4 * 1024 * 1024;
/// The most the objects of one push may unpack to, deltas counted as deltas:
/// sixteen times [`MAX_PACK_INPUT_BYTES`](super::receive_pack::MAX_PACK_INPUT_BYTES).
///
/// Whole histories of real projects unpack to two or three times their packed
/// size, plain text to four or five; only a gigabyte of something as regular as
/// logs comes near sixteen. Zeros unpack a thousandfold, and at some 500 MiB a
/// second this is half a minute of one core instead of the half hour that
/// 1 GiB of them would take.
const MAX_UNPACKED_BYTES: u64 = 16 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
enum State {
    Header {
        filled: usize,
    },
    /// An object's type and unpacked size; `shift` is zero before its first
    /// byte.
    ObjectHeader {
        kind: u8,
        size: u64,
        shift: u32,
    },
    /// The distance back to the base of an offset delta.
    BaseOffset {
        size: u64,
        read: usize,
    },
    /// The name of the base of a reference delta.
    BaseName {
        size: u64,
        left: usize,
    },
    Content {
        size: u64,
    },
    Checksum {
        left: usize,
    },
    Done,
}

/// Follows a pack through whatever pieces it arrives in.
struct PackScanner {
    state: State,
    header: [u8; HEADER_LEN],
    objects_left: u32,
    inflate: Decompress,
    scratch: Box<[u8]>,
    /// Unpacked since the reader last gave the worker back.
    unpacked: u64,
    /// What the whole pack may unpack to, and how much of that its objects have
    /// not claimed yet.
    max_unpacked: u64,
    unclaimed: u64,
}

impl PackScanner {
    fn new() -> Self {
        Self {
            state: State::Header { filled: 0 },
            header: [0; HEADER_LEN],
            objects_left: 0,
            inflate: Decompress::new(),
            scratch: vec![0; SCRATCH_LEN].into_boxed_slice(),
            unpacked: 0,
            max_unpacked: MAX_UNPACKED_BYTES,
            unclaimed: MAX_UNPACKED_BYTES,
        }
    }

    fn is_done(&self) -> bool {
        matches!(self.state, State::Done)
    }

    /// Follow the pack through `input` and return how much of it was followed:
    /// all of it, unless the pack ends inside or [`UNPACKED_PER_TURN`] is
    /// reached — then the rest, which may be all of `input`, is for the next
    /// turn. An error means these bytes are not a pack, or, as a
    /// [`ClientRefusal`], that they are more of one than this server unpacks.
    fn feed(&mut self, input: &[u8]) -> Result<usize> {
        let mut at = 0;
        while at < input.len() && self.unpacked < UNPACKED_PER_TURN {
            match self.state {
                State::Header { filled } => {
                    let taken = (HEADER_LEN - filled).min(input.len() - at);
                    self.header[filled..filled + taken].copy_from_slice(&input[at..at + taken]);
                    at += taken;
                    self.state = if filled + taken < HEADER_LEN {
                        State::Header {
                            filled: filled + taken,
                        }
                    } else {
                        self.read_header()?
                    };
                }
                State::ObjectHeader { kind, size, shift } => {
                    let byte = input[at];
                    at += 1;
                    self.state = object_header(kind, size, shift, byte)?;
                    if let State::Content { size }
                    | State::BaseOffset { size, .. }
                    | State::BaseName { size, .. } = self.state
                    {
                        self.claim(size)?;
                    }
                }
                State::BaseOffset { size, read } => {
                    // Nine groups of seven bits reach past any pack's length.
                    if read == 9 {
                        bail!("a delta's distance to its base is too long");
                    }
                    let byte = input[at];
                    at += 1;
                    self.state = if byte & 0x80 == 0 {
                        State::Content { size }
                    } else {
                        State::BaseOffset {
                            size,
                            read: read + 1,
                        }
                    };
                }
                State::BaseName { size, left } => {
                    let taken = left.min(input.len() - at);
                    at += taken;
                    self.state = if taken == left {
                        State::Content { size }
                    } else {
                        State::BaseName {
                            size,
                            left: left - taken,
                        }
                    };
                }
                State::Content { size } => at += self.unpack(size, &input[at..])?,
                State::Checksum { left } => {
                    let taken = left.min(input.len() - at);
                    at += taken;
                    self.state = if taken == left {
                        State::Done
                    } else {
                        State::Checksum { left: left - taken }
                    };
                }
                State::Done => break,
            }
        }
        Ok(at)
    }

    fn read_header(&mut self) -> Result<State> {
        let word = |at: usize| {
            u32::from_be_bytes([
                self.header[at],
                self.header[at + 1],
                self.header[at + 2],
                self.header[at + 3],
            ])
        };
        if &self.header[..4] != b"PACK" {
            bail!("the stream does not start with a pack");
        }
        let version = word(4);
        if !matches!(version, 2 | 3) {
            bail!("pack version {version} is not supported");
        }
        self.objects_left = word(8);
        Ok(self.next_object())
    }

    fn next_object(&self) -> State {
        if self.objects_left == 0 {
            State::Checksum { left: HASH_LEN }
        } else {
            State::ObjectHeader {
                kind: 0,
                size: 0,
                shift: 0,
            }
        }
    }

    /// Take an object's announced size out of what the pack may unpack to,
    /// before any of it is unpacked. [`Self::unpack`] holds the object to it.
    fn claim(&mut self, size: u64) -> Result<()> {
        self.unclaimed = self.unclaimed.checked_sub(size).ok_or_else(|| {
            ClientRefusal::new(format!(
                "the pack unpacks to more than {} MiB, the most one push may; \
                 push the history in parts",
                self.max_unpacked / (1024 * 1024)
            ))
        })?;
        Ok(())
    }

    /// Unpack from `input` up to the end of the object's stream or of this
    /// turn's share, and return how much of it the stream took.
    fn unpack(&mut self, size: u64, input: &[u8]) -> Result<usize> {
        let mut at = 0;
        loop {
            let (read, written) = (self.inflate.total_in(), self.inflate.total_out());
            let status =
                self.inflate
                    .decompress(&input[at..], &mut self.scratch, FlushDecompress::None)?;
            let taken = self.inflate.total_in() - read;
            let made = self.inflate.total_out() - written;
            // Never more than `input` holds.
            at += taken as usize;
            self.unpacked = self.unpacked.saturating_add(made);
            if self.inflate.total_out() > size {
                bail!("an object unpacks to more than the {size} bytes it announced");
            }
            if status == Status::StreamEnd {
                if self.inflate.total_out() != size {
                    bail!("an object unpacks to less than the {size} bytes it announced");
                }
                self.inflate.reset();
                self.objects_left -= 1;
                self.state = self.next_object();
                return Ok(at);
            }
            if taken == 0 && made == 0 {
                if at < input.len() {
                    bail!("an object's stream does not go on");
                }
                return Ok(at);
            }
            // Output zlib still holds back comes out with the next input, and
            // there always is one: the checksum follows the last object.
            if self.unpacked >= UNPACKED_PER_TURN {
                return Ok(at);
            }
        }
    }
}

/// Take one more byte of an object's type and size.
fn object_header(kind: u8, size: u64, shift: u32, byte: u8) -> Result<State> {
    let (kind, size, shift) = if shift == 0 {
        ((byte >> 4) & 0x07, u64::from(byte & 0x0f), 4)
    } else {
        let part = u64::from(byte & 0x7f);
        let placed = part.checked_shl(shift).unwrap_or(0);
        if placed.checked_shr(shift).unwrap_or(0) != part {
            bail!("an object announces a size past 64 bits");
        }
        // Bounded: a run of empty groups would otherwise never end.
        if shift > u64::BITS {
            bail!("an object's size is too long");
        }
        (kind, size | placed, shift + 7)
    };
    if byte & 0x80 != 0 {
        return Ok(State::ObjectHeader { kind, size, shift });
    }
    match kind {
        // Commit, tree, blob, tag.
        1..=4 => Ok(State::Content { size }),
        6 => Ok(State::BaseOffset { size, read: 0 }),
        7 => Ok(State::BaseName {
            size,
            left: HASH_LEN,
        }),
        _ => bail!("object type {kind} does not exist"),
    }
}

/// Reads one pack from a stream and ends where the pack ends, leaving what
/// follows unread.
///
/// It also ends, short, where the stream does or where the bytes stop being a
/// pack. A pack that would unpack to more than it may is an error that carries a
/// [`ClientRefusal`].
pub(super) struct OnePack<'a, R> {
    reader: &'a mut R,
    scanner: PackScanner,
    ended: bool,
}

impl<'a, R: AsyncBufRead + Unpin> OnePack<'a, R> {
    pub(super) fn new(reader: &'a mut R) -> Self {
        Self {
            reader,
            scanner: PackScanner::new(),
            ended: false,
        }
    }

    /// Let the pack unpack to no more than `max_unpacked` bytes.
    pub(super) fn within(mut self, max_unpacked: u64) -> Self {
        self.scanner.max_unpacked = max_unpacked;
        self.scanner.unclaimed = max_unpacked;
        self
    }

    /// End the turn and ask for another.
    fn give_the_worker_back<T>(&mut self, cx: &Context<'_>) -> Poll<T> {
        self.scanner.unpacked = 0;
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

impl<R: AsyncBufRead + Unpin> AsyncRead for OnePack<'_, R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.ended || out.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if this.scanner.unpacked >= UNPACKED_PER_TURN {
            return this.give_the_worker_back(cx);
        }

        let available = ready!(Pin::new(&mut *this.reader).poll_fill_buf(cx))?;
        let offered = &available[..available.len().min(out.remaining())];
        if offered.is_empty() {
            this.ended = true;
            return Poll::Ready(Ok(()));
        }
        let taken = match this.scanner.feed(offered) {
            // The turn ended inside a stretch of output that needed no new
            // input. Reading nothing would mean the end of the pack.
            Ok(0) => return this.give_the_worker_back(cx),
            Ok(taken) => {
                this.ended = this.scanner.is_done();
                taken
            }
            Err(error) => {
                this.ended = true;
                match error.downcast::<ClientRefusal>() {
                    Ok(refusal) => return Poll::Ready(Err(io::Error::other(refusal))),
                    Err(error) => tracing::warn!(
                        error = %format!("{error:#}"),
                        "a pushed pack cannot be followed to its end; it is cut here"
                    ),
                }
                offered.len()
            }
        };
        out.put_slice(&offered[..taken]);
        Pin::new(&mut *this.reader).consume(taken);
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::path::Path;

    use tokio::io::{AsyncReadExt, BufReader};

    use super::*;

    fn git(dir: &Path, args: &[&str]) -> Vec<u8> {
        let output = crate::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(args, Some(dir))
            .unwrap();
        output.ensure_success().unwrap();
        output.stdout
    }

    /// Packs as git writes them: whole objects, offset deltas and reference
    /// deltas, an empty blob, and a blob many times the scratch buffer.
    fn packs() -> Vec<(&'static str, Vec<u8>)> {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path();
        git(work, &["init", "-q"]);
        git(work, &["config", "user.name", "fixture"]);
        git(work, &["config", "user.email", "fixture@example.invalid"]);
        let mut text = (0..20_000_u32)
            .map(|n| format!("{:08x}\n", n.wrapping_mul(2_654_435_761)))
            .collect::<String>();
        std::fs::write(work.join("empty.txt"), "").unwrap();
        for round in 0..4 {
            text.push_str(&format!("round {round}\n"));
            std::fs::write(work.join("big.txt"), &text).unwrap();
            git(work, &["add", "-A"]);
            git(work, &["commit", "-q", "-m", "round"]);
        }
        git(work, &["tag", "-a", "-m", "release", "v1"]);
        vec![
            (
                "whole objects",
                git(
                    work,
                    &["pack-objects", "--all", "--stdout", "--window=0", "-q"],
                ),
            ),
            (
                "offset deltas",
                git(
                    work,
                    &[
                        "pack-objects",
                        "--all",
                        "--stdout",
                        "--delta-base-offset",
                        "-q",
                    ],
                ),
            ),
            (
                "reference deltas",
                git(work, &["pack-objects", "--all", "--stdout", "-q"]),
            ),
        ]
    }

    #[test]
    fn a_pack_ends_where_git_ended_it_in_whatever_pieces_it_arrives() {
        for (what, pack) in packs() {
            let mut stream = pack.clone();
            stream.extend_from_slice(b"PACK and whatever else follows");
            for piece in [1, 7, 4096, stream.len()] {
                let mut scanner = PackScanner::new();
                let mut taken = 0;
                for chunk in stream.chunks(piece) {
                    let of_chunk = scanner.feed(chunk).unwrap();
                    taken += of_chunk;
                    if of_chunk < chunk.len() {
                        break;
                    }
                }
                assert!(scanner.is_done(), "{what} in pieces of {piece}");
                assert_eq!(taken, pack.len(), "{what} in pieces of {piece}");
            }
        }
    }

    #[test]
    fn a_pack_cut_short_is_not_done() {
        for (what, pack) in packs() {
            for length in [
                0,
                4,
                12,
                13,
                pack.len() / 2,
                pack.len() - 20,
                pack.len() - 1,
            ] {
                let mut scanner = PackScanner::new();
                assert_eq!(scanner.feed(&pack[..length]).unwrap(), length);
                assert!(!scanner.is_done(), "{what} cut to {length}");
            }
        }
    }

    /// `PACK`, version 2 and one object, whose header is `object`.
    fn pack_of(object: &[u8]) -> Vec<u8> {
        let mut pack = b"PACK\0\0\0\x02\0\0\0\x01".to_vec();
        pack.extend_from_slice(object);
        pack
    }

    /// "hello" as a zlib stream of one stored block.
    const HELLO: &[u8] = b"\x78\x01\x01\x05\x00\xfa\xffhello\x06\x2c\x02\x15";

    #[test]
    fn numbers_a_pack_cannot_mean_are_refused() {
        let blob = |size: u8| [&[0x30 | size][..], HELLO].concat();
        let mut scanner = PackScanner::new();
        let whole = [pack_of(&blob(5)), vec![0; HASH_LEN]].concat();
        assert_eq!(scanner.feed(&whole).unwrap(), whole.len());
        assert!(scanner.is_done());

        for (what, bytes) in [
            ("no pack", b"GET / HTTP/1.1".to_vec()),
            ("version 4", b"PACK\0\0\0\x04\0\0\0\0".to_vec()),
            ("object type 0", pack_of(&[0x05])),
            ("object type 5", pack_of(&[0x55])),
            ("a size smaller than the content", pack_of(&blob(4))),
            ("a size larger than the content", pack_of(&blob(6))),
            ("a size past 64 bits", pack_of(&[0xff; 12])),
            ("a size that never ends", pack_of(&[0x80; 64])),
            (
                "an endless base offset",
                pack_of(&[&[0x65][..], &[0x80; 64]].concat()),
            ),
            (
                "content that is no zlib stream",
                pack_of(&[&[0x35][..], &[0xaa; 64]].concat()),
            ),
        ] {
            assert!(PackScanner::new().feed(&bytes).is_err(), "{what}");
        }
    }

    /// The budget is the whole pack's, and is claimed by the announcement: not
    /// a byte of the object that does not fit is unpacked.
    #[tokio::test]
    async fn the_objects_of_a_pack_share_one_budget() {
        let mut pack = b"PACK\0\0\0\x02\0\0\0\x03".to_vec();
        for _ in 0..3 {
            pack.push(0x35);
            pack.extend_from_slice(HELLO);
        }
        pack.extend_from_slice(&[0; HASH_LEN]);

        for (budget, unpacked) in [(15, 15), (14, 10), (5, 5), (4, 0)] {
            let mut reader = Cursor::new(pack.clone());
            let mut one = OnePack::new(&mut reader).within(budget);
            let mut read = Vec::new();
            let outcome = one.read_to_end(&mut read).await;
            assert_eq!(one.scanner.unpacked, unpacked, "budget {budget}");
            if budget == 15 {
                outcome.unwrap();
                assert!(read == pack);
                continue;
            }
            let error = outcome.unwrap_err();
            assert!(
                error
                    .get_ref()
                    .is_some_and(|error| error.is::<ClientRefusal>()),
                "budget {budget}: {error}"
            );
        }
    }

    /// However much the caller takes at a time, one turn unpacks no more than
    /// its share, and a turn cut short is not the end of the pack.
    #[tokio::test]
    async fn one_turn_unpacks_no_more_than_its_share() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path();
        git(work, &["init", "-q"]);
        git(work, &["config", "user.name", "fixture"]);
        git(work, &["config", "user.email", "fixture@example.invalid"]);
        std::fs::write(
            work.join("zeros.bin"),
            vec![0; 5 * UNPACKED_PER_TURN as usize],
        )
        .unwrap();
        git(work, &["add", "-A"]);
        git(work, &["commit", "-q", "-m", "zeros"]);
        let pack = git(work, &["pack-objects", "--all", "--stdout", "-q"]);
        assert!(pack.len() < 64 * 1024, "{} bytes", pack.len());

        let mut reader = BufReader::with_capacity(64 * 1024, Cursor::new(pack.clone()));
        let mut one = OnePack::new(&mut reader);
        let mut read = Vec::new();
        let mut buffer = vec![0; 64 * 1024];
        loop {
            let mut out = ReadBuf::new(&mut buffer);
            let turn =
                std::future::poll_fn(|cx| Poll::Ready(Pin::new(&mut one).poll_read(cx, &mut out)))
                    .await;
            assert!(
                one.scanner.unpacked < UNPACKED_PER_TURN + SCRATCH_LEN as u64,
                "{} bytes in one turn",
                one.scanner.unpacked
            );
            match turn {
                Poll::Ready(done) => {
                    done.unwrap();
                    if out.filled().is_empty() {
                        break;
                    }
                    read.extend_from_slice(out.filled());
                }
                Poll::Pending => tokio::task::yield_now().await,
            }
        }
        assert!(read == pack, "{} of {} bytes", read.len(), pack.len());
    }

    /// The reader hands over the pack and leaves the rest where it was.
    #[tokio::test]
    async fn a_reader_of_one_pack_leaves_what_follows_unread() {
        for (what, pack) in packs() {
            let mut stream = pack.clone();
            stream.extend_from_slice(b"the rest");
            let mut reader = BufReader::with_capacity(100, Cursor::new(stream));
            let mut read = Vec::new();
            OnePack::new(&mut reader)
                .read_to_end(&mut read)
                .await
                .unwrap();
            assert!(read == pack, "{what}: {} of {}", read.len(), pack.len());
            let mut rest = String::new();
            reader.read_to_string(&mut rest).await.unwrap();
            assert_eq!(rest, "the rest", "{what}");
        }
    }
}
