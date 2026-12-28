//! Where the log of a job may be cut.
//!
//! A log that is too long loses its middle, and a secret cut there is whole on
//! neither side: whoever masks what is left finds none, and a part of the secret is
//! shown. A strip left out beside the cut does not help, it only moves the cut. So
//! the cut is made where it goes through no value the job has, in any of the forms
//! that are masked ([`crate::log_mask::masked_forms`]). An external runner does not
//! know which of the variables of its job are secrets, so there it is none of them.
//!
//! The forms are not looked for as a whole. Every form has at least four bytes, so
//! one that goes on over a place has four bytes in a row there, two of which stand
//! right before and right after it. Which fours the forms have is kept in a table of
//! bits ([`Fours`]), and a place where none of the three in question is in it goes
//! through no form. A table takes a few operations for a place, is of a fixed size,
//! and needs no list of the forms, which for a megabyte of variables are some fifty
//! megabytes. It may take a place for occupied that is not, never the other way
//! round: a cut then moves on by some bytes more.
//!
//! The place is looked for on the way from where the limit falls to as far as the
//! longest form goes. If there is none, nothing is shown on that side.

use std::sync::{Arc, OnceLock};

use base64::{engine::general_purpose::STANDARD, Engine as _};

use crate::log_mask::{MAX_SECRET_BYTES, MIN_FRAGMENT_BYTES};

/// The longest form is that of a longest secret with every byte written `%XX`.
const LONGEST_FORM: usize = 3 * MAX_SECRET_BYTES;

/// More than this in the variables of a job is not looked at: nothing is shown
/// beside a cut in its log.
const MAX_GIVEN_BYTES: usize = 2 * 1024 * 1024;

/// A table for more values than this is made on a thread that may block.
const AT_ONCE_BYTES: usize = 8 * 1024;

/// A step may ask for 32 KiB of values to be masked, and each may be there in the
/// spelling of its command as well.
const ASKED_BYTES: usize = 32 * 1024;

const FOUR: usize = MIN_FRAGMENT_BYTES;

/// Which rows of four bytes, or of two or three, are somewhere in some texts. It
/// may have one that is not.
#[derive(Clone)]
struct Fours {
    bits: Vec<u64>,
    shift: u32,
}

impl Fours {
    /// A table for the forms of `bytes` of values: 64 bits for each byte, of which
    /// the forms of it take less than forty.
    fn for_values_of(bytes: usize) -> Self {
        let bits = (bytes.max(1) * 64)
            .next_power_of_two()
            .clamp(1 << 20, 1 << 26);
        Self {
            bits: vec![0; bits / 64],
            shift: 64 - bits.trailing_zeros(),
        }
    }

    /// The two bits of `row`: what is not in the table seldom finds both set.
    fn places(&self, row: &[u8]) -> [(usize, u64); 2] {
        let mut key = row.len() as u64;
        for byte in row {
            key = key << 8 | u64::from(*byte);
        }
        [0x9E37_79B9_7F4A_7C15, 0xC2B2_AE3D_27D4_EB4F].map(|factor| {
            let bit = key.wrapping_mul(factor) >> self.shift;
            ((bit / 64) as usize, 1 << (bit % 64))
        })
    }

    fn insert(&mut self, row: &[u8]) {
        for (word, bit) in self.places(row) {
            self.bits[word] |= bit;
        }
    }

    fn has(&self, row: &[u8]) -> bool {
        self.places(row)
            .iter()
            .all(|(word, bit)| self.bits[*word] & bit != 0)
    }

    fn insert_all_of(&mut self, text: &[u8]) {
        text.windows(FOUR).for_each(|four| self.insert(four));
    }

    /// The same for base64, in both of its alphabets.
    fn insert_all_of_base64(&mut self, text: &[u8]) {
        for four in text.windows(FOUR) {
            self.insert(four);
            if four.iter().any(|byte| matches!(byte, b'+' | b'/')) {
                let mut four = [four[0], four[1], four[2], four[3]];
                for byte in &mut four {
                    match byte {
                        b'+' => *byte = b'-',
                        b'/' => *byte = b'_',
                        _ => {}
                    }
                }
                self.insert(&four);
            }
        }
    }

    /// Every four bytes of every form of `value` in `masked_forms`.
    fn insert_forms_of(&mut self, value: &str, room: &mut Room) {
        let lines = value
            .split(['\r', '\n'])
            .filter(|line| line.trim().len() >= MIN_FRAGMENT_BYTES);
        for text in std::iter::once(value).chain(lines) {
            if text.len() < MIN_FRAGMENT_BYTES {
                continue;
            }
            self.insert_all_of(text.as_bytes());
            for hex in [b"0123456789ABCDEF", b"0123456789abcdef"] {
                if room.percent_encode(text, hex) {
                    self.insert_all_of(&room.percent);
                }
            }
            // Zeros before it shift its base64 as an unknown text before it does.
            room.shifted.clear();
            room.shifted.extend_from_slice(&[0, 0]);
            room.shifted.extend_from_slice(text.as_bytes());
            room.shifted.push(b'\n');
            let end = room.shifted.len() - 1;
            for bytes in [2..end, 2..end + 1] {
                room.base64.clear();
                STANDARD.encode_string(&room.shifted[bytes], &mut room.base64);
                self.insert_all_of_base64(room.base64.as_bytes());
                self.insert_the_wraps_of(room.base64.as_bytes());
            }
            for before in 1..3 {
                room.base64.clear();
                STANDARD.encode_string(&room.shifted[2 - before..end], &mut room.base64);
                let first = (before * 8).div_ceil(6);
                let last = (end - 2 + before) * 8 / 6;
                self.insert_all_of_base64(&room.base64.as_bytes()[first..last]);
            }
        }
    }

    /// The fours with the line feed that `base64` puts after 76 columns.
    fn insert_the_wraps_of(&mut self, base64: &[u8]) {
        let columns = crate::log_mask::BASE64_WRAP_COLUMNS;
        for wrap in (columns..base64.len()).step_by(columns) {
            let mut around = [0; 2 * FOUR - 1];
            let after = &base64[wrap..base64.len().min(wrap + FOUR - 1)];
            around[..FOUR - 1].copy_from_slice(&base64[wrap + 1 - FOUR..wrap]);
            around[FOUR - 1] = b'\n';
            around[FOUR..FOUR + after.len()].copy_from_slice(after);
            self.insert_all_of_base64(&around[..FOUR + after.len()]);
        }
    }
}

/// What the forms of a value are written to, one after the other.
#[derive(Default)]
struct Room {
    percent: Vec<u8>,
    shifted: Vec<u8>,
    base64: String,
}

impl Room {
    /// `false` when the encoding of `text` is `text`.
    fn percent_encode(&mut self, text: &str, hex: &[u8; 16]) -> bool {
        self.percent.clear();
        for byte in text.bytes() {
            if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
                self.percent.push(byte);
            } else {
                let digits = [hex[usize::from(byte >> 4)], hex[usize::from(byte & 15)]];
                self.percent
                    .extend_from_slice(&[b'%', digits[0], digits[1]]);
            }
        }
        self.percent.len() > text.len()
    }
}

/// What no cut in the log of a job may go through. A clone is cheap.
#[derive(Clone)]
pub struct Uncut {
    /// `None` when there is more of it than is looked at.
    values: Option<Arc<Values>>,
    /// What the steps asked to be masked.
    asked: Option<Arc<Fours>>,
}

struct Values {
    list: Vec<String>,
    /// Made once the log is to be cut: most logs never are.
    fours: OnceLock<Fours>,
}

impl Values {
    fn fours(&self) -> &Fours {
        self.fours.get_or_init(|| {
            let mut fours = Fours::for_values_of(self.list.iter().map(String::len).sum());
            let mut room = Room::default();
            for value in &self.list {
                fours.insert_forms_of(value, &mut room);
            }
            fours
        })
    }
}

impl Uncut {
    /// Of a job some of whose `variables` are secrets, and it is not known which.
    /// Those that the runner sets itself are none, but for the job's token.
    pub fn of_variables(variables: &[(String, String)]) -> Self {
        let values: Vec<String> = variables
            .iter()
            .filter(|(name, _)| {
                name == "CI_JOB_TOKEN"
                    || !(crate::job_environment::RUNNER_OWNED_VARIABLES.contains(&name.as_str())
                        || matches!(name.as_str(), "HOME" | "PATH"))
            })
            .map(|(_, value)| value)
            // A longer one cannot be a secret of the repository.
            .filter(|value| value.len() <= MAX_SECRET_BYTES)
            .cloned()
            .collect();
        if values.iter().map(String::len).sum::<usize>() > MAX_GIVEN_BYTES {
            return Self::of_unknown();
        }
        Self::of_secrets(&values)
    }

    /// Of a job of which it is not known what may be secret: nothing is shown
    /// beside a cut.
    pub(crate) fn of_unknown() -> Self {
        Self {
            values: None,
            asked: None,
        }
    }

    /// Of a job all of whose secrets are known.
    pub fn of_secrets(secrets: &[String]) -> Self {
        Self {
            values: Some(Arc::new(Values {
                list: secrets
                    .iter()
                    .filter(|value| value.len() >= MIN_FRAGMENT_BYTES)
                    .cloned()
                    .collect(),
                fours: OnceLock::new(),
            })),
            asked: None,
        }
    }

    /// A cut is certain now, and comes when the process has ended. The table for
    /// many values is begun meanwhile; a cut that comes before it is done waits.
    pub(crate) fn prepare(&self) {
        let Some(values) = &self.values else { return };
        if values.fours.get().is_some()
            || values.list.iter().map(String::len).sum::<usize>() <= AT_ONCE_BYTES
        {
            return;
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let values = values.clone();
            runtime.spawn_blocking(move || {
                values.fours();
            });
        }
    }

    /// Whether the table of the job's own values has been made.
    #[cfg(test)]
    pub(crate) fn has_table(&self) -> bool {
        self.values
            .as_ref()
            .is_some_and(|values| values.fours.get().is_some())
    }

    /// Nor through `value`, which is masked however short it is.
    pub(crate) fn also(&mut self, value: &str) {
        // Every place is taken already, or a cut goes beside a single byte.
        if self.values.is_none() || value.len() < 2 {
            return;
        }
        let asked = self
            .asked
            .get_or_insert_with(|| Arc::new(Fours::for_values_of(ASKED_BYTES)));
        let asked = Arc::make_mut(asked);
        if value.len() < FOUR {
            asked.insert(value.as_bytes());
        }
        asked.insert_forms_of(value, &mut Room::default());
    }

    /// Where to end what is shown of `text`, at `at` or before it.
    pub(crate) fn end_at(&self, text: &[u8], at: usize) -> usize {
        (at.saturating_sub(LONGEST_FORM)..=at)
            .rev()
            .find(|at| self.goes_through_nothing(text, *at))
            .unwrap_or(0)
    }

    /// Where to go on showing `text`, at `at` or after it.
    pub fn start_at(&self, text: &[u8], at: usize) -> usize {
        (at..=text.len().min(at + LONGEST_FORM))
            .find(|at| self.goes_through_nothing(text, *at))
            .unwrap_or(text.len())
    }

    /// Where to end what is shown of `head`, the beginning of a text: what came
    /// next is not known.
    pub(crate) fn end_of_head(&self, head: &[u8]) -> usize {
        if self.is_empty() {
            return head.len();
        }
        // A form that goes on after `head` has the four that begin right before
        // the cut, and those are there to be seen.
        self.end_at(head, head.len().saturating_sub(FOUR - 1))
    }

    /// Where to begin what is shown of `tail`, the end of a text: what came before
    /// it is not known.
    pub(crate) fn start_of_tail(&self, tail: &[u8]) -> usize {
        if self.is_empty() {
            return 0;
        }
        self.start_at(tail, tail.len().min(FOUR - 1))
    }

    fn is_empty(&self) -> bool {
        self.asked.is_none()
            && self
                .values
                .as_ref()
                .is_some_and(|values| values.list.is_empty())
    }

    /// Whether a cut of `text` at `at` is in no character and in no form.
    fn goes_through_nothing(&self, text: &[u8], at: usize) -> bool {
        if at == 0 || at == text.len() {
            return true;
        }
        let Some(values) = &self.values else {
            return false;
        };
        if text[at] & 0b1100_0000 == 0b1000_0000 {
            return false;
        }
        let over_it = |length: usize| {
            (at.saturating_sub(length - 1)..at)
                .filter_map(move |from| text.get(from..from + length))
        };
        !over_it(FOUR).any(|four| values.fours().has(four))
            && self
                .asked
                .as_ref()
                .is_none_or(|asked| !(2..=FOUR).flat_map(over_it).any(|row| asked.has(row)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_mask::{long_secret, masked_forms};

    fn asked(values: &[&str]) -> Uncut {
        let mut uncut = Uncut::of_secrets(&[]);
        values.iter().for_each(|value| uncut.also(value));
        uncut
    }

    fn variable(value: impl Into<String>) -> [(String, String); 1] {
        [("VALUE".to_string(), value.into())]
    }

    fn values_of_all_kinds() -> Vec<String> {
        vec![
            "abcd".into(),
            "a b/c+d?e=\u{f6}\u{20ac}".into(),
            "-----BEGIN KEY-----\r\nMIIE+/ab~\r\n\r\n  }\n x yz\nlast line %".into(),
            long_secret(57),
            long_secret(58),
            long_secret(200),
            format!("{}\n{}", long_secret(117), "\u{f6}".repeat(90)),
        ]
    }

    /// The table is made without the list of the forms, so this is what keeps the
    /// two together.
    #[test]
    fn every_four_bytes_of_every_form_are_known() {
        for value in values_of_all_kinds() {
            let mut fours = Fours::for_values_of(1 << 16);
            fours.insert_forms_of(&value, &mut Room::default());
            for form in masked_forms(std::slice::from_ref(&value)) {
                for four in form.as_bytes().windows(FOUR) {
                    let four_text = String::from_utf8_lossy(four);
                    assert!(fours.has(four), "{four_text:?} of {form:?}");
                }
            }
        }
    }

    /// W18L-R6: wherever the limit falls, the cut is outside of the value in the
    /// form it is shown in, with the rest of the text there or gone.
    #[test]
    fn a_cut_goes_through_no_form_of_a_value() {
        for value in values_of_all_kinds() {
            let of_variables = Uncut::of_variables(&variable(value.clone()));
            for form in masked_forms(std::slice::from_ref(&value)) {
                let text = format!("before: {form}\n{form} :after");
                let text = text.as_bytes();
                let shown = [8..8 + form.len(), 9 + form.len()..9 + 2 * form.len()];
                for uncut in [&of_variables, &asked(&[&value])] {
                    for at in (0..=text.len()).step_by(1 + form.len() / 50) {
                        for (cut, stays) in all_cuts(uncut, text, at) {
                            assert!(stays, "{form:?}: {at} to {cut}");
                            let through = shown.iter().any(|run| run.start < cut && cut < run.end);
                            assert!(!through, "{form:?}: {at} to {cut}");
                        }
                    }
                }
            }
        }
    }

    /// A place may be taken for occupied that is not, and a log of nothing but lines
    /// of a secret has two places in each to be cut at. The token of a job is another
    /// one each time, and must not happen to occupy both.
    #[test]
    fn a_log_of_nothing_but_a_secret_is_cut_between_its_lines() {
        let line = "super-secret-value\n";
        let text = line.repeat(20);
        let mut state = 0_u64;
        let mut hidden = 0;
        for _ in 0..500 {
            let token: Vec<u8> = (0..24)
                .flat_map(|_| {
                    // SplitMix64: the same tokens in every run.
                    state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
                    let mut word = state;
                    word = (word ^ word >> 30).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                    word = (word ^ word >> 27).wrapping_mul(0x94D0_49BB_1331_11EB);
                    (word ^ word >> 31).to_le_bytes()
                })
                .collect();
            let uncut = Uncut::of_secrets(&[line.trim().to_string(), STANDARD.encode(token)]);
            let start = uncut.start_of_tail(text.as_bytes());
            hidden += usize::from(start > 2 * line.len());
        }
        assert_eq!(hidden, 0, "of 500 logs");
    }

    /// Each place a cut at `at` is moved to, and whether it is on its side.
    fn all_cuts(uncut: &Uncut, text: &[u8], at: usize) -> [(usize, bool); 4] {
        let (end, start) = (uncut.end_at(text, at), uncut.start_at(text, at));
        let head = uncut.end_of_head(&text[..at]);
        let tail = at + uncut.start_of_tail(&text[at..]);
        [
            (end, end <= at),
            (start, (at..=text.len()).contains(&start)),
            (head, head <= at),
            (tail, (at..=text.len()).contains(&tail)),
        ]
    }

    /// Values that overlap: a cut that leaves one does not end in another. The
    /// short ones were asked for.
    #[test]
    fn a_cut_leaves_no_value_for_another() {
        for values in [
            &["abcab", "cabbc", "bca"][..],
            &["aaaa", "ab"],
            &["bcb", "cbbbbbbbba", "a"],
            &["b\u{f6}c", "\u{f6}ca"],
            &[],
        ] {
            let uncut = asked(values);
            let mut seed = 7_u32;
            for _ in 0..60 {
                let text: String = (0..40)
                    .map(|_| {
                        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                        ['a', 'b', 'c', '\u{f6}', 'b', 'c'][(seed >> 16) as usize % 6]
                    })
                    .collect();
                let bytes = text.as_bytes();
                for at in 0..=bytes.len() {
                    for (cut, stays) in all_cuts(&uncut, bytes, at) {
                        assert!(stays, "{values:?}: {at} to {cut}");
                        let through = values.iter().any(|value| {
                            (0..bytes.len())
                                .filter(|start| bytes[*start..].starts_with(value.as_bytes()))
                                .any(|start| start < cut && cut < start + value.len())
                        });
                        assert!(!through, "{values:?} in {text}: {at} to {cut}");
                    }
                }
            }
        }
    }

    /// A job is given `true` and `1` too, and may ask for them to be masked. A log
    /// full of them keeps all but a few bytes on either side.
    #[test]
    fn short_values_cost_a_cut_next_to_nothing() {
        let mut uncut =
            Uncut::of_variables(&["1", "", "true", "0"].map(|v| variable(v)[0].clone()));
        ["1", "on"].into_iter().for_each(|value| uncut.also(value));
        for word in ["1", "true", "on", "true 1\n", "\n"] {
            let text = word.repeat(1000);
            let text = text.as_bytes();
            for at in 500..510 {
                assert!(uncut.end_at(text, at) + 4 > at, "{word:?}");
                assert!(uncut.start_at(text, at) < at + 4, "{word:?}");
            }
            assert!(uncut.end_of_head(text) + 8 > text.len(), "{word:?}");
            assert!(uncut.start_of_tail(text) < 8, "{word:?}");
        }
    }

    /// A value that decides nothing takes no table: one of a single byte, or any
    /// where no place is free.
    #[test]
    fn what_moves_no_cut_takes_no_table() {
        assert!(asked(&["a", ""]).asked.is_none());
        assert!(asked(&["a", "ab"]).asked.is_some());
        let mut unknown = Uncut::of_unknown();
        unknown.also("a value of some length");
        assert!(unknown.asked.is_none());
    }

    /// Where there is no place to cut, that side is not shown at all.
    #[test]
    fn without_a_place_for_a_cut_nothing_is_shown() {
        let text = "a".repeat(5000);
        let text = text.as_bytes();
        for uncut in [
            Uncut::of_variables(&variable("aaaaa")),
            asked(&["aa"]),
            // More than is looked at.
            Uncut::of_variables(&vec![
                variable("b".repeat(MAX_SECRET_BYTES))[0].clone();
                MAX_GIVEN_BYTES / MAX_SECRET_BYTES + 1
            ]),
        ] {
            assert_eq!(
                (uncut.end_at(text, 1000), uncut.start_at(text, 1000)),
                (0, 5000)
            );
            assert_eq!(
                (uncut.end_of_head(text), uncut.start_of_tail(text)),
                (0, 5000)
            );
        }
    }

    /// A cut keeps off no value that cannot be a secret: one that is too long, or
    /// one the runner sets itself. The job's token is a secret.
    #[test]
    fn what_cannot_be_a_secret_does_not_move_a_cut() {
        let own = ["CI", "CI_REF_NAME", "HOME", "PATH"];
        let own = own.map(|name| (name.to_string(), "aaaaa".to_string()));
        let long = variable("a".repeat(MAX_SECRET_BYTES + 1));
        let text = "a".repeat(5000);
        for variables in [&own[..], &long] {
            let uncut = Uncut::of_variables(variables);
            assert!(uncut.is_empty());
            assert_eq!(uncut.end_at(text.as_bytes(), 1000), 1000);
            assert_eq!(uncut.end_of_head(text.as_bytes()), 5000);
        }
        let token = [("CI_JOB_TOKEN".to_string(), "aaaaa".to_string())];
        assert_eq!(Uncut::of_variables(&token).end_at(text.as_bytes(), 1000), 0);
    }

    /// The longest form of the longest secret fits into the way a cut is moved.
    #[test]
    fn the_longest_secret_is_kept_whole_in_every_form() {
        let secret = "/+".repeat(MAX_SECRET_BYTES / 2);
        let uncut = Uncut::of_variables(&variable(secret.clone()));
        let percent = urlencoding::encode(&secret).into_owned();
        assert_eq!(percent.len(), LONGEST_FORM);
        for shown in [&secret, &STANDARD.encode(&secret), &percent] {
            let text = format!("before {shown} after");
            let text = text.as_bytes();
            for cut in [8, 7 + shown.len() / 2, 6 + shown.len()] {
                assert_eq!(uncut.end_at(text, cut), 7);
                assert_eq!(uncut.start_at(text, cut), 7 + shown.len());
                assert_eq!(uncut.end_of_head(&text[..cut.max(12)]), 7);
            }
        }
    }
}
