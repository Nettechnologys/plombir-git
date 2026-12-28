//! What is masked in the output of a job's steps: the job's own secrets, and what
//! the steps ask to be masked with `::add-mask::`.
//!
//! The orders are read from every byte the steps print, as it is read from the
//! pipe. What is kept of the output leaves out its middle ([`crate::CapturedStream`]),
//! and an order that stood there counts all the same. The live view, the log of
//! each step and what the runner says of the steps are all masked with the one
//! [`LogMask`] kept here.
//!
//! A command is one line, so `%0A`, `%0D` and `%25` in its value stand for a line
//! feed, a carriage return and a percent sign, as actions write them. Of a value
//! of several lines each line is masked, but not a blank or a very short one
//! ([`crate::log_mask::masked_forms`]): much of the log would be hidden with it.
//! So the value is masked in one more spelling, the one of the command, which is
//! in the log itself.
//!
//! How much may be asked is bounded, because a mask holds every form of a value.
//! Past the bound a value is not known to be masked, so nothing the steps print
//! is shown any more: [`JobMasks::mask_log`] gives the reason in its place.

use crate::ci_steps::ADD_MASK;
use crate::log_cut::Uncut;
use crate::log_mask::{LogMask, Utf8Stream, MASK};

/// How many values the steps of a job may ask to be masked.
pub(crate) const MAX_VALUES: usize = 1000;

/// How many bytes those values may have together. Beside a cut in the output as
/// much as the longest form of one may be left out ([`JobMasks::uncut`]), and
/// percent-encoded it is three times as long.
pub(crate) const MAX_VALUE_BYTES: usize = 32 * 1024;

/// What is said in place of the output of a job that asked for more.
pub(crate) const TOO_MUCH_TO_MASK: &str =
    "the job asked for more to be masked with ::add-mask:: than 1000 values of 32 KiB together; \
     what its steps print is not shown from here on";

/// Reads the orders out of one output stream, however it is cut.
#[derive(Default)]
pub(crate) struct OrderReader {
    decoder: Utf8Stream,
    line: Line,
}

/// What of the line being read has been seen.
enum Line {
    /// White space, and this many bytes of the command.
    Begins(usize),
    /// The command, and this much of its value.
    Order(String),
    /// It is no order.
    Other,
}

impl Default for Line {
    fn default() -> Self {
        Self::Begins(0)
    }
}

impl OrderReader {
    pub(crate) fn push(&mut self, bytes: &[u8], masks: &mut JobMasks) {
        let text = self.decoder.push(bytes);
        self.read(&text, masks);
    }

    /// The stream has ended, and its last line with it.
    pub(crate) fn finish(&mut self, masks: &mut JobMasks) {
        let text = self.decoder.finish();
        self.read(&text, masks);
        if let Line::Order(value) = std::mem::take(&mut self.line) {
            masks.add(&value);
        }
    }

    fn read(&mut self, mut text: &str, masks: &mut JobMasks) {
        while let Some(next) = text.chars().next() {
            match &mut self.line {
                Line::Other => match text.find('\n') {
                    Some(end) => {
                        self.line = Line::default();
                        text = &text[end + 1..];
                    }
                    None => return,
                },
                Line::Begins(seen) => {
                    text = &text[next.len_utf8()..];
                    if next == '\n' {
                        *seen = 0;
                    } else if ADD_MASK[*seen..].starts_with(next) {
                        *seen += 1;
                        if *seen == ADD_MASK.len() {
                            self.line = Line::Order(String::new());
                        }
                    } else if *seen > 0 || !next.is_whitespace() {
                        self.line = Line::Other;
                    }
                }
                Line::Order(value) => {
                    let end = text.find('\n');
                    value.push_str(&text[..end.unwrap_or(text.len())]);
                    if value.len() > MAX_VALUE_BYTES {
                        masks.give_up();
                        self.line = Line::Other;
                        continue;
                    }
                    let Some(end) = end else { return };
                    masks.add(value);
                    self.line = Line::default();
                    text = &text[end + 1..];
                }
            }
        }
    }
}

/// See the module's documentation.
pub(crate) struct JobMasks {
    /// The job's own secrets, as far as this runner knows them.
    own: LogMask,
    /// The values asked for, in that order, each once, and after one that was
    /// written in another spelling the spelling.
    values: Vec<String>,
    known: std::collections::HashSet<String>,
    bytes: usize,
    too_much: bool,
    /// `own` and `values`; `None` when it is to be made again.
    all: Option<LogMask>,
    /// What a cut in the log may not go through: `values`, and what the server
    /// masks in what is left of it.
    uncut: Uncut,
}

impl Default for JobMasks {
    fn default() -> Self {
        Self::of(LogMask::new(&[]), Uncut::of_secrets(&[]))
    }
}

impl JobMasks {
    pub(crate) fn of(own: LogMask, uncut: Uncut) -> Self {
        Self {
            all: Some(own.clone()),
            uncut,
            own,
            values: Vec::new(),
            known: Default::default(),
            bytes: 0,
            too_much: false,
        }
    }

    /// `written` is what the command has for a value.
    fn add(&mut self, written: &str) {
        let written = written.trim_end_matches('\r');
        let meant = unescaped(written);
        let meant = meant.trim_matches(['\r', '\n']);
        if self.too_much || meant.trim().is_empty() || self.known.contains(written) {
            return;
        }
        // The spelling is never the shorter one, so the bound holds for both.
        if self.known.len() == MAX_VALUES || self.bytes + written.len() > MAX_VALUE_BYTES {
            self.give_up();
            return;
        }
        self.bytes += written.len();
        self.known.insert(written.to_owned());
        self.values.push(meant.to_owned());
        self.uncut.also(meant);
        if meant != written {
            self.uncut.also(written);
            self.values.push(written.to_owned());
        }
        self.all = None;
    }

    fn give_up(&mut self) {
        self.too_much = true;
    }

    /// Whether more was asked for than is masked.
    pub(crate) fn too_much(&self) -> bool {
        self.too_much
    }

    /// The values asked for after the first `known` ones.
    pub(crate) fn after(&self, known: usize) -> &[String] {
        &self.values[known..]
    }

    /// The mask for all of it; `None` when it would not cover all of it.
    pub(crate) fn mask(&mut self) -> Option<LogMask> {
        if self.too_much {
            return None;
        }
        let (own, values) = (&self.own, &self.values);
        Some(self.all.get_or_insert_with(|| own.with(values)).clone())
    }

    pub(crate) fn uncut(&self) -> Uncut {
        self.uncut.clone()
    }

    /// The log is going to be cut.
    pub(crate) fn prepare_a_cut(&self) {
        self.uncut.prepare();
    }
}

/// The value that is `written` in a command.
fn unescaped(written: &str) -> String {
    written
        .replace("%0D", "\r")
        .replace("%0A", "\n")
        .replace("%25", "%")
}

/// `log` as it may be shown: masked with `mask`, or the reason why it is not.
pub(crate) fn mask_log(mask: Option<&LogMask>, log: &str) -> String {
    match mask {
        Some(mask) => mask.mask(log),
        None if log.is_empty() => String::new(),
        None => format!("[plombir-git-runner] {TOO_MUCH_TO_MASK}\n"),
    }
}

/// The same for a value: hidden altogether when it cannot be masked.
pub(crate) fn mask_value(mask: Option<&LogMask>, value: &str) -> String {
    match mask {
        Some(mask) => mask.mask(value),
        None if value.is_empty() => String::new(),
        None => MASK.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(pieces: &[&[u8]]) -> JobMasks {
        let mut masks = JobMasks::default();
        let mut reader = OrderReader::default();
        for piece in pieces {
            reader.push(piece, &mut masks);
        }
        reader.finish(&mut masks);
        masks
    }

    #[test]
    fn an_order_is_read_however_its_stream_is_cut() {
        let text = "::add-mask::one\r\nsay ::add-mask::none\n \u{3000}::add-mask::tw\u{f6}\n\
                    ::add-mask::\n::add-mas::x\n::add-mask::one\n::add-mask::last"
            .as_bytes();
        for cut in 0..=text.len() {
            let masks = read(&[&text[..cut], &text[cut..]]);
            assert_eq!(masks.after(0), ["one", "tw\u{f6}", "last"], "cut at {cut}");
        }
    }

    #[test]
    fn white_space_before_an_order_costs_nothing() {
        let masks = read(&[&b" ".repeat(1 << 20), b"::add-m", b"ask::hidden\n"]);
        assert_eq!(masks.after(0), ["hidden"]);
    }

    /// card_41cbe5002618: a value of several lines comes in one line, as actions
    /// write it, and was masked in that spelling only.
    #[test]
    fn each_line_of_a_value_is_masked() {
        let key = "-----BEGIN KEY-----%0D%0AMIIEabcd%0A%0A    %0A  }%0Aab%0A100%25sure%0A";
        let mut masks = read(&[format!("::add-mask::{key}\n").as_bytes()]);
        let mask = masks.mask().unwrap();
        for (shown, masked) in [
            ("-----BEGIN KEY-----", "***"),
            ("x MIIEabcd y", "x *** y"),
            ("100%sure", "***"),
            // The base64 of a line, which is of use too.
            ("TUlJRWFiY2Q=", "***"),
            ("  }\n    \n\nab 100", "  }\n    \n\nab 100"),
        ] {
            assert_eq!(mask.mask(shown), masked, "{shown:?}");
        }
        assert_eq!(
            mask.mask(&format!("::add-mask::{key}\n")),
            "::add-mask::***\n"
        );
    }

    /// `%250A` is a percent sign and `0A`, and only what is written in capitals
    /// is an escape. One line is masked however short it is; no line is not.
    #[test]
    fn a_value_is_read_as_actions_write_it() {
        for (written, values) in [
            ("p%25ss", vec!["p%ss", "p%25ss"]),
            ("a%250Ab", vec!["a%0Ab", "a%250Ab"]),
            ("a%0ab", vec!["a%0ab"]),
            ("50%", vec!["50%"]),
            ("x7", vec!["x7"]),
            ("x7%0A", vec!["x7", "x7%0A"]),
            ("", vec![]),
            ("   ", vec![]),
            ("%0A", vec![]),
            (" %0D%0A ", vec![]),
        ] {
            let masks = read(&[format!("::add-mask::{written}\n").as_bytes()]);
            assert_eq!(masks.after(0), values, "{written:?}");
        }
    }

    /// W18L-R5: a mask holds every form of a value, so their number and their
    /// size are bounded, and past the bound nothing is shown instead of too much.
    #[test]
    fn more_than_can_be_masked_shows_nothing() {
        let many = |count: usize, length: usize| {
            (0..count)
                .map(|n| format!("::add-mask::{n:0length$}\n"))
                .collect::<String>()
        };
        for (fits, orders) in [
            (true, many(MAX_VALUES, 5)),
            (false, many(MAX_VALUES + 1, 5)),
            (true, many(4, MAX_VALUE_BYTES / 4)),
            (false, many(5, MAX_VALUE_BYTES / 4)),
            (true, many(1, MAX_VALUE_BYTES)),
            (false, many(1, MAX_VALUE_BYTES + 1)),
            // The same one again is no other one.
            (true, "::add-mask::again\n".repeat(MAX_VALUES * 10)),
        ] {
            let mut masks = read(&[orders.as_bytes()]);
            assert_eq!(!masks.too_much(), fits);
            assert_eq!(masks.mask().is_some(), fits);
            assert!(masks.bytes <= MAX_VALUE_BYTES);
        }
        assert_eq!(mask_value(None, "secret"), MASK);
        assert!(!mask_log(None, "secret").contains("secret"));
    }
}
