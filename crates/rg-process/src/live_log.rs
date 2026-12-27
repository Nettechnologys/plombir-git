//! A job's output while it still runs (ADR-0001 D10, card_e925c7cedd46).
//!
//! The captured log ([`crate::CappedJobOutput`]) is still what a job leaves
//! behind: both runners upload or store it whole when the process ends, and it
//! replaces what arrived live. What this module adds is the view before that:
//!
//! 1. The pipe readers offer every read to a [`LiveOutput`]. Offering never
//!    waits: the channel is bounded, and a receiver that falls behind (a slow
//!    or unreachable server) switches the live view off for the rest of the
//!    job instead of holding the job or growing memory. The live log is then a
//!    prefix of the output, never a log with a hole in its middle — a hole is
//!    where a secret cut in two would show both halves.
//! 2. [`forward`] turns the reads into text a line at a time per stream (so
//!    stdout and stderr interleave by whole lines), masks it with a
//!    [`MaskStream`] — before anything leaves —
//!    and hands it on in batches, at most every [`FLUSH_INTERVAL`] or
//!    [`MAX_BATCH_BYTES`].
//!
//! A sink that answers "no more" ends the live view the same way.
//!
//! A job of steps shares one view: each step's output follows a heading of the
//! runner's own ([`LiveOutput::step_begins`]), and what a step asks to be masked
//! with `::add-mask::` is masked in the view from that line on, by the mask the
//! job's log is masked with ([`crate::job_masks`]).
//!
//! The view of one attempt shows at most [`MAX_LIVE_LOG_BYTES`]. When it ends
//! before the job does, its last line says why ([`LiveSink::end`]). It is cut there,
//! maybe in the middle of a secret, so what was held of it is not shown.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;

use crate::ci_steps::adds_a_mask;
use crate::job_masks::TOO_MUCH_TO_MASK;
use crate::log_mask::{LogMask, MaskStream, Utf8Stream};
use crate::printed::Printed;

/// How much may wait between the pipes and [`forward`].
///
/// In bytes and not in reads: a job that prints line by line makes a read of
/// every line, and thousands of them while one piece is on its way.
pub const MAX_WAITING_BYTES: usize = 2 * 1024 * 1024;

/// What a waiting piece counts for beside its text.
const PIECE_BYTES: usize = 64;

/// How long text may wait before it is handed on.
pub const FLUSH_INTERVAL: Duration = Duration::from_secs(1);

/// The most text handed on at once.
pub const MAX_BATCH_BYTES: usize = 64 * 1024;

/// A line longer than this is handed on unfinished rather than held.
pub const MAX_LINE_BYTES: usize = 16 * 1024;

/// The most one attempt of a job shows live, the line that says so included. The
/// server takes no more of it either.
pub const MAX_LIVE_LOG_BYTES: usize = 8 * 1024 * 1024;

/// What of it is kept for that line.
const ROOM_FOR_THE_REASON: usize = 1024;

/// What the live log of an attempt ends with when it reached its limit.
pub const LIVE_LOG_IS_FULL: &str =
    "the live log is at its limit of 8 MiB; the job goes on, and its log is here when it ends";

/// What it ends with when [`MAX_WAITING_BYTES`] were printed and not taken.
const LIVE_LOG_FELL_BEHIND: &str =
    "the job prints faster than the live log is taken; the job goes on, and its log is here when \
     it ends";

/// Which pipe a read came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

/// The next of what the live view shows.
#[derive(Debug, PartialEq, Eq)]
pub enum LivePiece {
    /// One read of one pipe.
    Read { stream: Stream, bytes: Vec<u8> },
    /// The runner's own text, on lines of its own, about the steps of the job.
    Runner(String),
}

impl LivePiece {
    fn weight(&self) -> usize {
        PIECE_BYTES
            + match self {
                Self::Read { bytes, .. } => bytes.len(),
                Self::Runner(text) => text.len(),
            }
    }
}

/// Whether the job may print more, for a sink that waits for somewhere to send
/// what it has printed: nobody waits for a live log once the job is over.
#[derive(Clone)]
pub struct JobPrints(mpsc::WeakUnboundedSender<LivePiece>);

impl JobPrints {
    pub fn goes_on(&self) -> bool {
        self.0.strong_count() > 0
    }
}

/// The other end of a [`LiveOutput`].
pub struct LiveReceiver {
    receiver: mpsc::UnboundedReceiver<LivePiece>,
    job: JobPrints,
    waiting: Arc<AtomicUsize>,
    open: Arc<AtomicBool>,
    printed: Printed,
}

impl LiveReceiver {
    pub fn job(&self) -> JobPrints {
        self.job.clone()
    }

    /// The view was switched off, and what had been offered before is read. Its
    /// reason is said now: the job may go on for hours.
    fn fell_behind(&self) -> bool {
        !self.open.load(Ordering::Relaxed) && self.receiver.is_empty()
    }

    pub async fn recv(&mut self) -> Option<LivePiece> {
        let piece = self.receiver.recv().await;
        self.took(piece)
    }

    fn try_recv(&mut self) -> Option<LivePiece> {
        let piece = self.receiver.try_recv().ok();
        self.took(piece)
    }

    fn took(&self, piece: Option<LivePiece>) -> Option<LivePiece> {
        if let Some(piece) = &piece {
            self.waiting.fetch_sub(piece.weight(), Ordering::Relaxed);
        }
        piece
    }
}

/// Where the pipe readers offer what they read.
#[derive(Clone)]
pub struct LiveOutput {
    sender: mpsc::UnboundedSender<LivePiece>,
    waiting: Arc<AtomicUsize>,
    open: Arc<AtomicBool>,
    printed: Printed,
}

impl LiveOutput {
    /// A bounded live view and the receiver [`forward`] reads it from.
    pub fn channel() -> (Self, LiveReceiver) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let waiting = Arc::new(AtomicUsize::new(0));
        let open = Arc::new(AtomicBool::new(true));
        let printed = Printed::default();
        let job = JobPrints(sender.downgrade());
        (
            Self {
                sender,
                waiting: waiting.clone(),
                open: open.clone(),
                printed: printed.clone(),
            },
            LiveReceiver {
                receiver,
                job,
                waiting,
                open,
                printed,
            },
        )
    }

    /// All the job has printed, whatever became of the live view: for whoever
    /// stops the job.
    pub fn printed(&self) -> Printed {
        self.printed.clone()
    }

    /// Keep one read in [`Self::printed`], and offer it to the view. Never waits;
    /// a full or closed channel ends the live view for good, so what did arrive is
    /// a prefix of the output.
    pub fn offer(&self, stream: Stream, bytes: &[u8]) {
        if !bytes.is_empty() {
            // First: what it asks to be masked is known before it is shown.
            self.printed.push(stream, bytes);
            self.offer_piece(|| LivePiece::Read {
                stream,
                bytes: bytes.to_vec(),
            });
        }
    }

    fn offer_piece(&self, piece: impl FnOnce() -> LivePiece) {
        if !self.open.load(Ordering::Relaxed) {
            return;
        }
        let piece = piece();
        let weight = piece.weight();
        // Counted before it is sent: the receiver takes it off again.
        let waiting = self.waiting.fetch_add(weight, Ordering::Relaxed) + weight;
        if waiting > MAX_WAITING_BYTES || self.sender.send(piece).is_err() {
            self.open.store(false, Ordering::Relaxed);
        }
    }

    /// Text of the runner's own between what the steps print.
    pub(crate) fn say(&self, text: &str) {
        if !text.is_empty() {
            self.offer_piece(|| LivePiece::Runner(text.to_owned()));
        }
    }

    /// What the runner has to say ahead of the steps; masked.
    pub(crate) fn before_the_steps(&self, text: &str) {
        self.printed.before_the_steps(text);
        self.say(text);
    }

    pub(crate) fn step_begins(&self, number: usize, heading: String) {
        self.printed.step_begins(number, heading.clone());
        self.say(&heading);
    }

    /// Whether the live view is still being fed.
    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::Relaxed)
    }
}

/// Puts the two pipes' reads together a line at a time.
#[derive(Default)]
pub struct LiveLines {
    stdout: StreamLines,
    stderr: StreamLines,
    /// Whether the last text given out ended in the middle of a line.
    mid_line: bool,
    /// The output is that of steps: `::add-mask::` in it is an order.
    of_steps: bool,
}

#[derive(Default)]
struct StreamLines {
    decoder: Utf8Stream,
    partial: String,
}

impl StreamLines {
    fn push(&mut self, bytes: &[u8], of_steps: bool, out: &mut String) {
        self.partial.push_str(&self.decoder.push(bytes));
        if let Some(end) = self.partial.rfind('\n') {
            out.push_str(&self.partial[..=end]);
            self.partial.drain(..=end);
        }
        // What is to be masked is not shown in halves.
        if self.partial.len() > MAX_LINE_BYTES && !(of_steps && adds_a_mask(&self.partial)) {
            out.push_str(&self.partial);
            self.partial.clear();
        }
    }

    fn finish(&mut self, out: &mut String) {
        self.partial.push_str(&self.decoder.finish());
        out.push_str(&self.partial);
        self.partial.clear();
    }
}

impl LiveLines {
    /// The whole lines this piece completes.
    pub fn push(&mut self, piece: &LivePiece) -> String {
        let mut out = String::new();
        match piece {
            LivePiece::Read { stream, bytes } => {
                let lines = match stream {
                    Stream::Stdout => &mut self.stdout,
                    Stream::Stderr => &mut self.stderr,
                };
                lines.push(bytes, self.of_steps, &mut out);
            }
            LivePiece::Runner(text) => {
                self.of_steps = true;
                out = self.finish();
                if self.mid_line {
                    out.push('\n');
                }
                out.push_str(text);
                if !out.ends_with('\n') {
                    out.push('\n');
                }
            }
        }
        self.gave(&out);
        out
    }

    fn gave(&mut self, out: &str) {
        if !out.is_empty() {
            self.mid_line = !out.ends_with('\n');
        }
    }

    /// Whether a line that says what to mask goes on for longer than it may.
    fn hold_too_much(&self) -> bool {
        self.stdout.partial.len().max(self.stderr.partial.len()) > MAX_BATCH_BYTES
    }

    /// What is left of both streams' last lines.
    pub fn finish(&mut self) -> String {
        let mut out = String::new();
        self.stdout.finish(&mut out);
        self.stderr.finish(&mut out);
        self.gave(&out);
        out
    }
}

/// Where [`forward`] hands masked text.
#[allow(async_fn_in_trait)]
pub trait LiveSink {
    /// Take the next masked batch; `false` ends the live view (the receiver
    /// is gone, or refused it for good).
    async fn send(&mut self, text: String) -> bool;

    /// The view ends here, before the output does, and `why` says so. A sink that
    /// hands the text on to be masked says that it was cut: what it had sent may
    /// end with a part of a secret.
    async fn end(&mut self, why: String);
}

/// Why the live view ends before the job does.
enum Ends {
    /// The sink takes nothing more.
    Refused,
    /// To be said in its last line.
    Because(&'static str),
}

/// What of the view was handed on.
struct Shown<'a, S> {
    sink: &'a mut S,
    bytes: usize,
    mid_line: bool,
}

impl<S: LiveSink> Shown<'_, S> {
    async fn add(&mut self, text: String) -> Result<(), Ends> {
        if text.is_empty() {
            return Ok(());
        }
        if self.bytes + text.len() > MAX_LIVE_LOG_BYTES - ROOM_FOR_THE_REASON {
            return Err(Ends::Because(LIVE_LOG_IS_FULL));
        }
        self.bytes += text.len();
        self.mid_line = !text.ends_with('\n');
        if self.sink.send(text).await {
            Ok(())
        } else {
            Err(Ends::Refused)
        }
    }
}

/// Read the live view until the pipes close, and hand it to `sink` masked
/// with `mask`, in batches. Returns once the last batch was handed on — a
/// caller that stores the whole log afterwards waits for this first, so no
/// live text lands after it.
pub async fn forward(mut receiver: LiveReceiver, mask: &LogMask, sink: &mut impl LiveSink) {
    let mut shown = Shown {
        sink,
        bytes: 0,
        mid_line: false,
    };
    let end = forward_to_the_end(&mut receiver, mask, &mut shown).await;
    // Closing the receiver makes the next offer fail, which switches the
    // readers' side off too.
    receiver.receiver.close();
    if let Err(Ends::Because(why)) = end {
        let before = if shown.mid_line { "\n" } else { "" };
        shown
            .sink
            .end(format!("{before}[plombir-git-runner] {why}\n"))
            .await;
    }
}

async fn forward_to_the_end(
    receiver: &mut LiveReceiver,
    mask: &LogMask,
    shown: &mut Shown<'_, impl LiveSink>,
) -> Result<(), Ends> {
    let mut lines = LiveLines::default();
    let mut masking = mask.stream();
    let mut added = 0;
    // Not masked yet: a line that says what to mask is read before that.
    let mut batch = String::new();
    let mut ticker = tokio::time::interval(FLUSH_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;
    loop {
        let flush = tokio::select! {
            piece = receiver.recv() => match piece {
                Some(piece) => {
                    batch.push_str(&lines.push(&piece));
                    batch.len() >= MAX_BATCH_BYTES || lines.hold_too_much()
                }
                None => break,
            },
            _ = ticker.tick() => true,
        };
        if !flush {
            continue;
        }
        // The two pipes are read side by side: what one of them said to mask may
        // stand right behind what the other one printed.
        while batch.len() < 2 * MAX_BATCH_BYTES {
            match receiver.try_recv() {
                Some(piece) => batch.push_str(&lines.push(&piece)),
                None => break,
            }
        }
        added += mask_what_was_asked(&receiver.printed, added, &mut masking)?;
        if lines.hold_too_much() {
            return Err(Ends::Because(
                "a line that may ask for something to be masked does not end; the job goes on, \
                 and its log is here when it ends",
            ));
        }
        shown.add(masking.push(&std::mem::take(&mut batch))).await?;
        if receiver.fell_behind() {
            break;
        }
    }
    if !receiver.open.load(Ordering::Relaxed) {
        return Err(Ends::Because(LIVE_LOG_FELL_BEHIND));
    }
    batch.push_str(&lines.finish());
    // The last line of the output may be such an order, and end with it.
    receiver.printed.mask();
    mask_what_was_asked(&receiver.printed, added, &mut masking)?;
    let mut masked = masking.push(&batch);
    masked.push_str(&masking.finish());
    shown.add(masked).await
}

/// Mask what the steps asked for beside the first `added` values: how many those
/// are. All that is to be shown yet was printed before this.
fn mask_what_was_asked(
    printed: &Printed,
    added: usize,
    masking: &mut MaskStream,
) -> Result<usize, Ends> {
    let values = printed
        .masks_after(added)
        .ok_or(Ends::Because(TOO_MUCH_TO_MASK))?;
    masking.also_mask(&values);
    Ok(values.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Collect(Vec<String>, usize);

    impl LiveSink for Collect {
        async fn send(&mut self, text: String) -> bool {
            self.0.push(text);
            self.0.len() < self.1
        }

        async fn end(&mut self, why: String) {
            self.0.push(why);
        }
    }

    fn piece(stream: Stream, text: &str) -> LivePiece {
        LivePiece::Read {
            stream,
            bytes: text.as_bytes().to_vec(),
        }
    }

    #[test]
    fn lines_of_two_streams_interleave_whole() {
        let mut lines = LiveLines::default();
        assert_eq!(lines.push(&piece(Stream::Stdout, "out-1\nout-")), "out-1\n");
        assert_eq!(lines.push(&piece(Stream::Stderr, "err-1\n")), "err-1\n");
        assert_eq!(lines.push(&piece(Stream::Stdout, "2\n")), "out-2\n");
        assert_eq!(lines.push(&piece(Stream::Stdout, "tail")), "");
        assert_eq!(lines.finish(), "tail");
    }

    #[test]
    fn a_character_split_between_reads_is_not_broken() {
        let mut lines = LiveLines::default();
        let bytes = "ü\n".as_bytes();
        let first = LivePiece::Read {
            stream: Stream::Stdout,
            bytes: bytes[..1].to_vec(),
        };
        let second = LivePiece::Read {
            stream: Stream::Stdout,
            bytes: bytes[1..].to_vec(),
        };
        assert_eq!(lines.push(&first), "");
        assert_eq!(lines.push(&second), "ü\n");
    }

    #[tokio::test]
    async fn a_secret_split_between_reads_is_masked_before_it_leaves() {
        let secret = "secret-value-123";
        let mask = LogMask::new(&[secret.to_string()]);
        let (live, receiver) = LiveOutput::channel();
        live.offer(Stream::Stdout, b"key=secret-");
        live.offer(Stream::Stdout, b"value-123 done\n");
        drop(live);
        let mut sink = Collect(Vec::new(), usize::MAX);
        forward(receiver, &mask, &mut sink).await;
        let text = sink.0.concat();
        assert_eq!(text, "key=*** done\n");
    }

    /// card_55ccc94b2628: the steps of a job share one view. A step's last line
    /// is ended by the heading of the next, and what one of them asks to be
    /// masked stays masked in those after it, on either stream.
    #[tokio::test]
    async fn steps_follow_their_headings_and_mask_what_they_ask_to() {
        let mask = LogMask::new(&["job-secret".to_string()]);
        let (live, receiver) = LiveOutput::channel();
        live.step_begins(1, "▶ step 1/2: First".into());
        live.offer(Stream::Stderr, b"on the other pipe: flamingo\n");
        live.offer(Stream::Stdout, b"::add-mask::flam");
        live.offer(Stream::Stdout, b"ingo\nno newline");
        live.step_begins(2, "▶ step 2/2: Second".into());
        live.offer(Stream::Stderr, b"flamingo and job-");
        live.offer(Stream::Stderr, b"secret\n");
        drop(live);
        let mut sink = Collect(Vec::new(), usize::MAX);
        forward(receiver, &mask, &mut sink).await;
        assert_eq!(
            sink.0.concat(),
            "▶ step 1/2: First\non the other pipe: ***\n::add-mask::***\nno newline\n\
             ▶ step 2/2: Second\n*** and ***\n"
        );
    }

    /// The final log masks a value however short it is, and so does the view.
    /// The script of a job without steps gives no orders.
    #[tokio::test]
    async fn a_short_value_is_masked_and_only_for_steps() {
        for (steps, expected) in [
            (true, "▶\n::add-mask::***\nid ***\n"),
            (false, "::add-mask::x7\nid x7\n"),
        ] {
            let (live, receiver) = LiveOutput::channel();
            if steps {
                live.step_begins(1, "▶".into());
            }
            live.offer(Stream::Stdout, b"::add-mask::x7\nid x7\n");
            drop(live);
            let mut sink = Collect(Vec::new(), usize::MAX);
            forward(receiver, &LogMask::new(&[]), &mut sink).await;
            assert_eq!(sink.0.concat(), expected);
        }
    }

    /// A value too long to be read whole is never shown in part: the view ends
    /// before it.
    #[tokio::test]
    async fn a_mask_that_does_not_end_ends_the_view() {
        let (live, receiver) = LiveOutput::channel();
        live.step_begins(1, "▶ step".into());
        let mut long = b"::add-mask::".to_vec();
        long.resize(2 * MAX_BATCH_BYTES, b'k');
        for piece in long.chunks(8192) {
            live.offer(Stream::Stdout, piece);
        }
        let mut sink = Collect(Vec::new(), usize::MAX);
        // Returns although `live` still holds the channel open.
        forward(receiver, &LogMask::new(&[]), &mut sink).await;
        let shown = sink.0.concat();
        assert!(!shown.contains("kkkk"), "{} bytes shown", shown.len());
        assert!(shown.ends_with(&format!("{TOO_MUCH_TO_MASK}\n")), "{shown}");
        live.offer(Stream::Stdout, b"after\n");
        assert!(!live.is_open());
    }

    /// W18L-N4: the command may be cut after more white space than a line is held
    /// for, and is an order all the same.
    #[tokio::test]
    async fn an_order_after_much_white_space_is_not_cut() {
        let (live, receiver) = LiveOutput::channel();
        live.step_begins(1, "▶".into());
        let mut begun = vec![b' '; MAX_LINE_BYTES + 1];
        begun.extend_from_slice(b"::add-m");
        live.offer(Stream::Stdout, &begun);
        live.offer(Stream::Stdout, b"ask::flamingo\nflamingo\n");
        drop(live);
        let mut sink = Collect(Vec::new(), usize::MAX);
        forward(receiver, &LogMask::new(&[]), &mut sink).await;
        let shown = sink.0.concat();
        assert!(shown.ends_with("::add-mask::***\n***\n"), "{shown}");
        assert!(!shown.contains("flamingo"), "{shown}");
    }

    /// W18L-R1: however long a job prints, its live log ends at the limit, and
    /// says so on a line of its own.
    #[tokio::test]
    async fn the_live_log_of_an_attempt_has_a_limit() {
        let (live, receiver) = LiveOutput::channel();
        let mut sink = Collect(Vec::new(), usize::MAX);
        let printing = async move {
            // On until the view ends, and no further than twice its limit.
            for _ in 0..2 * MAX_LIVE_LOG_BYTES / 8192 {
                live.offer(Stream::Stdout, &[b'x'; 8192]);
                tokio::task::yield_now().await;
            }
            live.is_open()
        };
        let mask = LogMask::new(&[]);
        let (open, ()) = tokio::join!(printing, forward(receiver, &mask, &mut sink));
        assert!(!open, "the readers go on offering");
        let shown = sink.0.concat();
        assert!(shown.len() <= MAX_LIVE_LOG_BYTES, "{}", shown.len());
        assert!(shown.len() > MAX_LIVE_LOG_BYTES / 2, "{}", shown.len());
        assert!(
            shown.ends_with(&format!("x\n[plombir-git-runner] {LIVE_LOG_IS_FULL}\n")),
            "{}",
            &shown[shown.len() - 200..]
        );
    }

    /// W18L-R6: a live log that ends early ends wherever it is, maybe in the middle
    /// of a secret. The half that was held is shown neither here, where the secret
    /// is known, nor on a server that masks what it is sent.
    #[tokio::test]
    async fn half_a_secret_is_not_shown_where_the_view_ends_early() {
        struct Server(MaskStream, String);
        impl LiveSink for Server {
            async fn send(&mut self, text: String) -> bool {
                self.1.push_str(&self.0.push(&text));
                true
            }
            async fn end(&mut self, why: String) {
                self.0.cut();
                self.send(why).await;
            }
        }
        // One after another on one line, and read in other pieces.
        let secret = crate::log_mask::long_secret(3001);
        let output = secret.repeat(1000);
        let known = LogMask::new(std::slice::from_ref(&secret));
        let unknown = LogMask::new(&[]);
        for (own, taken) in [(&known, false), (&unknown, true), (&unknown, false)] {
            let (live, receiver) = LiveOutput::channel();
            let printing = async {
                // On until the view ends, and no further than twice its limit.
                let pieces = output.as_bytes().chunks(1000).cycle();
                for piece in pieces.take(2 * MAX_LIVE_LOG_BYTES / 1000) {
                    if !live.is_open() {
                        break;
                    }
                    live.offer(Stream::Stdout, piece);
                    if taken {
                        tokio::task::yield_now().await;
                    }
                }
                drop(live);
            };
            let mut server = Server(known.stream(), String::new());
            tokio::join!(printing, forward(receiver, own, &mut server));
            let shown = server.1;
            let why = if taken {
                LIVE_LOG_IS_FULL
            } else {
                LIVE_LOG_FELL_BEHIND
            };
            assert!(
                shown.ends_with(&format!("\n[plombir-git-runner] {why}\n")),
                "{shown}"
            );
            assert!(
                !crate::log_mask::shows_a_part_of(&secret, &shown),
                "{shown}"
            );
        }
    }

    /// card_418559ac730d: a job that prints a line now and then, with a long
    /// secret in its mask (a CI job token's base64 is about a kilobyte), is
    /// shown while it runs — within a flush of each line, not when it ends.
    #[tokio::test]
    async fn a_quiet_job_is_shown_within_a_flush_while_it_runs() {
        struct Shown(Arc<std::sync::Mutex<String>>);
        impl LiveSink for Shown {
            async fn send(&mut self, text: String) -> bool {
                self.0.lock().unwrap().push_str(&text);
                true
            }
            async fn end(&mut self, why: String) {
                self.send(why).await;
            }
        }
        let mask = LogMask::new(&["k".repeat(900)]);
        let (live, receiver) = LiveOutput::channel();
        let shown = Arc::new(std::sync::Mutex::new(String::new()));
        let forwarding = tokio::spawn({
            let mut sink = Shown(shown.clone());
            async move { forward(receiver, &mask, &mut sink).await }
        });
        live.offer(Stream::Stdout, b"step 1: reading the task\n");
        tokio::time::sleep(FLUSH_INTERVAL * 2).await;
        assert_eq!(*shown.lock().unwrap(), "step 1: reading the task\n");
        live.offer(Stream::Stdout, b"step 2: pushing\n");
        tokio::time::sleep(FLUSH_INTERVAL * 2).await;
        assert_eq!(
            *shown.lock().unwrap(),
            "step 1: reading the task\nstep 2: pushing\n"
        );
        drop(live);
        forwarding.await.unwrap();
    }

    #[tokio::test]
    async fn a_full_channel_switches_the_live_view_off_instead_of_waiting() {
        let (live, mut receiver) = LiveOutput::channel();
        let fit = MAX_WAITING_BYTES / (PIECE_BYTES + 5);
        // A job may print this many lines while one piece is sent.
        assert!(fit > 20_000);
        for _ in 0..fit {
            live.offer(Stream::Stdout, b"line\n");
        }
        assert!(live.is_open());
        live.offer(Stream::Stdout, &[b'x'; PIECE_BYTES]);
        assert!(!live.is_open());
        live.offer(Stream::Stdout, b"after\n");
        drop(live);
        let mut received = 0;
        while let Some(received_piece) = receiver.recv().await {
            assert_eq!(received_piece, piece(Stream::Stdout, "line\n"));
            received += 1;
        }
        assert_eq!(received, fit);
    }

    /// card_c9fba9c95ece: a view that fell behind says so while the job goes on, and
    /// not when it ends.
    #[tokio::test]
    async fn a_view_that_fell_behind_says_so_at_once() {
        let (live, receiver) = LiveOutput::channel();
        while live.is_open() {
            live.offer(Stream::Stdout, &[b'x'; 1024]);
        }
        let mut sink = Collect(Vec::new(), usize::MAX);
        let mask = LogMask::new(&[]);
        let shown = forward(receiver, &mask, &mut sink);
        tokio::time::timeout(FLUSH_INTERVAL * 10, shown)
            .await
            .expect("the view waits for the job to end");
        let last = sink.0.last().unwrap();
        assert!(last.contains(LIVE_LOG_FELL_BEHIND), "{last}");
        // The job goes on until here.
        drop(live);
    }

    /// What was taken no longer counts: only what waits is bounded, not what a
    /// job prints altogether.
    #[tokio::test]
    async fn what_was_taken_makes_room_for_more() {
        let (live, mut receiver) = LiveOutput::channel();
        for _ in 0..8 {
            live.offer(Stream::Stdout, &vec![b'x'; MAX_WAITING_BYTES / 2]);
            assert!(receiver.recv().await.is_some());
        }
        assert!(live.is_open());
    }

    #[tokio::test]
    async fn a_sink_that_refuses_ends_the_live_view() {
        let mask = LogMask::new(&[]);
        let (live, receiver) = LiveOutput::channel();
        // One read past a batch: handed on at once, and refused.
        live.offer(Stream::Stdout, &vec![b'x'; MAX_BATCH_BYTES + 1024]);
        let mut sink = Collect(Vec::new(), 1);
        // Returns although `live` still holds the channel open.
        forward(receiver, &mask, &mut sink).await;
        assert_eq!(sink.0.len(), 1);
        assert!(live.is_open());
        live.offer(Stream::Stdout, b"after\n");
        assert!(
            !live.is_open(),
            "an offer after the refusal switches the view off"
        );
    }
}
