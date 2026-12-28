//! Masking secrets out of a job log, whole or while it streams
//! (card_dffba24313ed).
//!
//! A log used to be masked once, as one string, after the job ended. A log
//! that travels in pieces while the job runs cannot be masked piece by piece:
//! a secret cut by the border of two pieces is whole in neither, and both
//! halves would reach the database and every WebSocket subscriber. So the
//! masking is one rule with two drivers:
//!
//! - **What is masked.** Every byte that lies inside an occurrence of any form
//!   of any secret ([`masked_forms`]) is covered, overlapping occurrences
//!   included; each maximal run of covered bytes becomes one [`MASK`]. The
//!   rule speaks about bytes, not about an order of replacements, so it has
//!   no "which secret wins" question: two secrets that overlap in the output
//!   leave nothing of either.
//! - **When a byte is decided.** An occurrence covering a byte starts at most
//!   `longest - 1` bytes before it, where `longest` is the longest form, so a
//!   stream ([`MaskStream`]) keeps that much before the first byte it has yet
//!   to emit. What it holds back is only what an occurrence still to come
//!   could cover: the tail from the earliest position where the text so far
//!   is the beginning of some form and could yet grow into it. Every byte
//!   before that position is covered by occurrences already seen whole, or by
//!   none, and goes out at once — a log with no secret in it is not held at
//!   all. Whether the previous emitted byte was masked carries over, so a run
//!   of covered bytes cut by a border is still one [`MASK`].
//!
//!   It used to hold `longest - 1` bytes always. With a CI job token's base64
//!   among the forms that is about a kilobyte, and a job printing less than
//!   that showed nothing live until it ended (card_418559ac730d).
//!
//! [`LogMask::mask`] is the stream fed the whole text at once, which is why
//! the two give the same text for every way of cutting it — a property the
//! tests check at every cut position, not a hope.
//!
//! What a stream holds is bounded by the forms, not by the log: at most
//! `2 * (longest - 1)` bytes plus the piece being pushed.

use std::sync::Arc;

use base64::{
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD},
    Engine as _,
};

/// What a masked run of the log reads as.
pub const MASK: &str = "***";

/// Fragments of a secret shorter than this are not masked: replacing them
/// would corrupt ordinary output without keeping anything secret.
pub(crate) const MIN_FRAGMENT_BYTES: usize = 4;

/// The longest secret a repository may store. A longer value a job was given is
/// none, and a cut in its log does not have to keep off it ([`crate::log_cut`]).
pub const MAX_SECRET_BYTES: usize = 64 * 1024;

/// GNU `base64` wraps its output at 76 columns by default.
pub(crate) const BASE64_WRAP_COLUMNS: usize = 76;

/// Every form of `secrets` a job log might show: each secret, each line of a
/// multiline one, unless it is blank or short without the white space around it
/// (a bracket of a JSON document), the padded, unpadded and URL-safe base64 of each of those
/// (with and without the newline `echo` adds, and wrapped at 76 columns), what
/// each of them looks like inside the base64 of a longer value
/// ([`inside_base64`]), and their percent encodings in both hex cases. Forms
/// shorter than four bytes are left out.
pub fn masked_forms(secrets: &[String]) -> Vec<String> {
    let mut forms = std::collections::BTreeSet::new();
    for secret in secrets {
        let lines = secret
            .split(['\r', '\n'])
            .filter(|line| line.trim().len() >= MIN_FRAGMENT_BYTES);
        for value in std::iter::once(secret.as_str()).chain(lines) {
            if value.len() < MIN_FRAGMENT_BYTES {
                continue;
            }
            forms.insert(value.to_owned());
            for bytes in [value.as_bytes().to_vec(), format!("{value}\n").into_bytes()] {
                for encoded in [
                    STANDARD.encode(&bytes),
                    STANDARD_NO_PAD.encode(&bytes),
                    URL_SAFE.encode(&bytes),
                    URL_SAFE_NO_PAD.encode(&bytes),
                ] {
                    if encoded.len() > BASE64_WRAP_COLUMNS {
                        forms.insert(
                            encoded
                                .as_bytes()
                                .chunks(BASE64_WRAP_COLUMNS)
                                .map(|chunk| std::str::from_utf8(chunk).expect("base64 is ASCII"))
                                .collect::<Vec<_>>()
                                .join("\n"),
                        );
                    }
                    forms.insert(encoded);
                }
            }
            forms.extend(inside_base64(value.as_bytes()));
            let encoded = urlencoding::encode(value).into_owned();
            // Both `%2F` and `%2f` are valid percent encodings.
            let mut lower_hex = encoded.as_bytes().to_vec();
            for index in 0..lower_hex.len().saturating_sub(2) {
                if lower_hex[index] == b'%' {
                    lower_hex[index + 1] = lower_hex[index + 1].to_ascii_lowercase();
                    lower_hex[index + 2] = lower_hex[index + 2].to_ascii_lowercase();
                }
            }
            forms.insert(String::from_utf8(lower_hex).expect("percent encoding is ASCII"));
            forms.insert(encoded);
        }
    }
    forms.into_iter().collect()
}

/// What `value` looks like in the base64 of any longer text it is part of —
/// `<user>:<value>` of an HTTP Basic header, a JSON document — in both
/// alphabets.
///
/// Base64 turns three bytes into four characters, so the characters depend on
/// where in its group of three `value` begins: three spellings, none of which
/// contains another. In each, the characters that `value` shares a group with
/// its neighbours for are left out — they cannot be known, and carry at most
/// six bits of its first and last byte each. The rest is `value`'s alone,
/// whatever stands around it.
///
/// Base64 that is also wrapped into lines at an unknown column is not found
/// this way; a caller that knows the longer value adds it to the secrets.
fn inside_base64(value: &[u8]) -> Vec<String> {
    let mut forms = Vec::new();
    for before in 0..3 {
        let mut shifted = vec![0; before];
        shifted.extend_from_slice(value);
        // The first character made of `value`'s bits only, and the end of the
        // last one.
        let first = (before * 8).div_ceil(6);
        let end = shifted.len() * 8 / 6;
        for encoded in [
            STANDARD_NO_PAD.encode(&shifted),
            URL_SAFE_NO_PAD.encode(&shifted),
        ] {
            if end >= first + MIN_FRAGMENT_BYTES {
                forms.push(encoded[first..end].to_owned());
            }
        }
    }
    forms
}

/// Finds every occurrence of every form, overlapping ones included.
enum Matcher {
    Automaton(aho_corasick::AhoCorasick),
    /// The automaton could not be built (more forms than its state ids
    /// address): slower, and the same answer.
    Naive(Vec<String>),
}

impl Matcher {
    fn occurrences(&self, haystack: &[u8], mut found: impl FnMut(usize, usize)) {
        match self {
            Matcher::Automaton(automaton) => {
                for occurrence in automaton.find_overlapping_iter(haystack) {
                    found(occurrence.start(), occurrence.end());
                }
            }
            Matcher::Naive(forms) => {
                for form in forms.iter().map(String::as_bytes) {
                    for (start, text) in haystack.windows(form.len()).enumerate() {
                        if text == form {
                            found(start, start + form.len());
                        }
                    }
                }
            }
        }
    }
}

/// The secrets of one job, ready to mask its log with.
///
/// Cheap to clone: the matcher is shared.
#[derive(Clone)]
pub struct LogMask {
    matcher: Option<Arc<Matcher>>,
    /// Every form, sorted: what a held tail is checked against.
    forms: Arc<[String]>,
    longest: usize,
}

impl LogMask {
    /// The mask for `secrets`, in every form [`masked_forms`] lists.
    pub fn new(secrets: &[String]) -> Self {
        Self::of_forms(masked_forms(secrets))
    }

    /// This mask, and `asked` with it: what a job asked to be masked is, however
    /// short.
    pub(crate) fn with(&self, asked: &[String]) -> Self {
        let mut forms: std::collections::BTreeSet<String> = self.forms.iter().cloned().collect();
        forms.extend(masked_forms(asked));
        forms.extend(asked.iter().filter(|value| !value.is_empty()).cloned());
        Self::of_forms(forms.into_iter().collect())
    }

    /// `forms` are sorted.
    fn of_forms(forms: Vec<String>) -> Self {
        let longest = forms.iter().map(String::len).max().unwrap_or(0);
        if forms.is_empty() {
            return Self {
                matcher: None,
                forms: Arc::from(Vec::new()),
                longest,
            };
        }
        let matcher = match aho_corasick::AhoCorasick::builder()
            .match_kind(aho_corasick::MatchKind::Standard)
            // The forms of a few long secrets are few, for which the default is a
            // table of some hundred bytes for every byte of them.
            .kind(Some(aho_corasick::AhoCorasickKind::ContiguousNFA))
            .build(&forms)
        {
            Ok(automaton) => Matcher::Automaton(automaton),
            Err(error) => {
                tracing::warn!(
                    forms = forms.len(),
                    %error,
                    "the log mask automaton could not be built; masking form by form"
                );
                Matcher::Naive(forms.clone())
            }
        };
        Self {
            matcher: Some(Arc::new(matcher)),
            forms: Arc::from(forms),
            longest,
        }
    }

    /// Whether `text` is the beginning of some form that is longer than it:
    /// an occurrence that may still be completed by what arrives next.
    fn may_grow_into_a_form(&self, text: &[u8]) -> bool {
        // The forms that begin with `text` sort right after everything below
        // it, together.
        let first = self.forms.partition_point(|form| form.as_bytes() < text);
        self.forms[first..]
            .iter()
            .take_while(|form| form.as_bytes().starts_with(text))
            .any(|form| form.len() > text.len())
    }

    /// The first byte of `text` at or after `from` that an occurrence still
    /// to come could cover: where the earliest tail that may grow into a form
    /// begins, or the end of `text` when no tail may. No form begins inside a
    /// character, so neither does that tail.
    fn undecided_from(&self, text: &[u8], from: usize) -> usize {
        if self.forms.is_empty() {
            return text.len();
        }
        // A tail longer than the longest form is no form's beginning.
        let earliest = text.len().saturating_sub(self.longest).max(from);
        (earliest..text.len())
            .find(|start| self.may_grow_into_a_form(&text[*start..]))
            .unwrap_or(text.len())
    }

    /// The length in bytes of the longest form masked: how far a stream has
    /// to look ahead before it may emit a byte.
    pub fn longest_form(&self) -> usize {
        self.longest
    }

    /// `input` masked as a whole.
    pub fn mask(&self, input: &str) -> String {
        let mut stream = self.stream();
        let mut masked = stream.push(input);
        masked.push_str(&stream.finish());
        masked
    }

    /// A stream that masks a log arriving in pieces, with the same result as
    /// [`Self::mask`] over their concatenation.
    pub fn stream(&self) -> MaskStream {
        MaskStream {
            mask: self.clone(),
            buffer: String::new(),
            unemitted: 0,
            masking: false,
        }
    }
}

/// A log being masked while it arrives (see the module docs).
///
/// Cloning one forks it: a caller that may have to retry a piece keeps the
/// stream as it was and takes the clone only once the piece is written.
#[derive(Clone)]
pub struct MaskStream {
    mask: LogMask,
    /// Already emitted context, then the bytes not yet emitted.
    buffer: String,
    /// Where in `buffer` the bytes not yet emitted begin.
    unemitted: usize,
    /// Whether the last byte emitted was masked.
    masking: bool,
}

impl MaskStream {
    /// Take the next piece of the log; returns what of the log can now be
    /// emitted, masked. The rest waits for the next piece or [`Self::finish`].
    pub fn push(&mut self, piece: &str) -> String {
        self.buffer.push_str(piece);
        let cut = self
            .mask
            .undecided_from(self.buffer.as_bytes(), self.unemitted);
        self.emit_until(cut)
    }

    /// Mask `values` too, in everything not emitted yet.
    pub fn also_mask(&mut self, values: &[String]) {
        if !values.is_empty() {
            self.mask = self.mask.with(values);
        }
    }

    /// The end of the log: emit everything still held.
    pub fn finish(&mut self) -> String {
        let masked = self.emit_until(self.buffer.len());
        self.buffer.clear();
        self.unemitted = 0;
        self.masking = false;
        masked
    }

    /// The log goes on with something else than what followed what it was fed:
    /// what is still held may be a part of a secret, and is never emitted.
    pub fn cut(&mut self) {
        self.buffer.clear();
        self.unemitted = 0;
        self.masking = false;
    }

    /// A new stream with this one's mask, holding nothing: for text that does
    /// not follow what this one was fed.
    pub fn restarted(&self) -> MaskStream {
        self.mask.stream()
    }

    /// Bytes held between calls: the context and what is not emitted yet.
    pub fn held_bytes(&self) -> usize {
        self.buffer.len()
    }

    fn emit_until(&mut self, cut: usize) -> String {
        let start = self.unemitted;
        let mut masked = String::with_capacity(cut - start);
        let mut covered = Vec::new();
        if let Some(matcher) = &self.mask.matcher {
            matcher.occurrences(self.buffer.as_bytes(), |from, to| {
                if to > start && from < cut {
                    covered.push((from.max(start), to.min(cut)));
                }
            });
        }
        covered.sort_unstable();
        let mut position = start;
        for (from, to) in covered {
            if to <= position {
                continue;
            }
            if from > position {
                masked.push_str(&self.buffer[position..from]);
                self.masking = false;
            }
            if !self.masking {
                masked.push_str(MASK);
                self.masking = true;
            }
            position = to;
        }
        if position < cut {
            masked.push_str(&self.buffer[position..cut]);
            self.masking = false;
        }
        // Keep what an occurrence covering the next byte to emit could start
        // in, and nothing before it.
        let keep_from = floor_char_boundary(
            &self.buffer,
            cut.saturating_sub(self.mask.longest.saturating_sub(1)),
        );
        // A string of its own: `drain` would keep the room of the longest piece there
        // was, for as long as the job runs.
        self.buffer = self.buffer[keep_from..].to_owned();
        self.unemitted = cut - keep_from;
        masked
    }
}

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// Turns the bytes of a pipe, read in arbitrary pieces, into text: the same
/// text `String::from_utf8_lossy` makes of all of them at once. A character
/// whose bytes are split between two reads waits for the rest.
#[derive(Default)]
pub struct Utf8Stream {
    pending: Vec<u8>,
}

impl Utf8Stream {
    /// Longest valid prefix of an incomplete character held between reads.
    const MAX_PENDING: usize = 3;

    pub fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut text = String::with_capacity(self.pending.len());
        let mut rest: &[u8] = &self.pending;
        loop {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    text.push_str(valid);
                    rest = &[];
                    break;
                }
                Err(error) => {
                    let (valid, after) = rest.split_at(error.valid_up_to());
                    text.push_str(std::str::from_utf8(valid).expect("checked valid"));
                    match error.error_len() {
                        Some(invalid) => {
                            text.push(char::REPLACEMENT_CHARACTER);
                            rest = &after[invalid..];
                        }
                        // An incomplete character at the end: wait for more.
                        None => {
                            rest = after;
                            break;
                        }
                    }
                }
            }
        }
        debug_assert!(rest.len() <= Self::MAX_PENDING);
        self.pending = rest.to_vec();
        text
    }

    /// The end of the pipe: an incomplete character left over is invalid.
    pub fn finish(&mut self) -> String {
        let text = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        text
    }
}

/// What the tests of the cuts look for in a log: whether, masked as the
/// server does it, it still has a part of `secret`.
#[cfg(test)]
pub(crate) fn shows_a_part_of(secret: &str, log: &str) -> bool {
    const PART: usize = 12;
    let parts: std::collections::HashSet<&[u8]> = secret.as_bytes().windows(PART).collect();
    let masked = LogMask::new(&[secret.to_owned()]).mask(log);
    assert!(masked.contains(MASK), "the secret is nowhere in the log");
    let shows = masked
        .as_bytes()
        .windows(PART)
        .any(|part| parts.contains(part));
    shows
}

/// A value without a repetition in it.
#[cfg(test)]
pub(crate) fn long_secret(length: usize) -> String {
    let mut secret: String = (0..length).map(|n| format!("{n:x}/")).collect();
    secret.truncate(length);
    secret
}

#[cfg(test)]
mod tests {
    use super::*;

    fn streamed(mask: &LogMask, pieces: &[&str]) -> String {
        let mut stream = mask.stream();
        let mut out = String::new();
        for piece in pieces {
            out.push_str(&stream.push(piece));
        }
        out.push_str(&stream.finish());
        out
    }

    fn every_form(secret: &str) -> Vec<String> {
        let mut forms = vec![
            secret.to_string(),
            STANDARD.encode(secret),
            STANDARD_NO_PAD.encode(secret),
            URL_SAFE.encode(secret),
            URL_SAFE_NO_PAD.encode(format!("{secret}\n")),
            urlencoding::encode(secret).into_owned(),
        ];
        forms.dedup();
        forms
    }

    /// A server follows thousands of live logs, each for as long as its job runs.
    #[test]
    fn a_stream_does_not_keep_the_room_of_a_long_piece() {
        let mut stream = LogMask::new(&["secret-value-123".to_string()]).stream();
        let piece = "a line of a log\n".repeat(100_000);
        let emitted = stream.push(&piece);
        assert!(emitted.len() > piece.len() - 100);
        assert!(stream.buffer.capacity() < 100);
        assert_eq!(emitted + &stream.finish(), piece);
    }

    #[test]
    fn a_secret_cut_at_every_position_never_survives_the_stream() {
        let secret = "s3cr3t/with+chars=and ünïcödé";
        let mask = LogMask::new(&[secret.to_string()]);
        for form in every_form(secret) {
            let log = format!("before {form} after\n");
            let whole = mask.mask(&log);
            assert!(!whole.contains(&form), "{whole}");
            for cut in (0..=log.len()).filter(|cut| log.is_char_boundary(*cut)) {
                let (head, tail) = log.split_at(cut);
                let out = streamed(&mask, &[head, tail]);
                assert_eq!(out, whole, "cut at {cut} of {log:?}");
                assert!(!out.contains(&form), "cut at {cut}: {out}");
            }
        }
    }

    #[test]
    fn a_secret_fed_one_character_at_a_time_is_masked_like_the_whole_text() {
        let secrets = vec![
            "-----BEGIN KEY-----\nlong-private-material\n-----END KEY-----".to_string(),
            "token?".to_string(),
        ];
        let mask = LogMask::new(&secrets);
        let log = format!(
            "a {} b {} c long-private-material d token?token? e {}",
            secrets[0],
            STANDARD.encode(&secrets[0]),
            urlencoding::encode(&secrets[1]),
        );
        let pieces: Vec<String> = log.chars().map(String::from).collect();
        let pieces: Vec<&str> = pieces.iter().map(String::as_str).collect();
        let out = streamed(&mask, &pieces);
        assert_eq!(out, mask.mask(&log));
        assert!(!out.contains("private-material"), "{out}");
        assert!(!out.contains("token?"), "{out}");
    }

    #[test]
    fn three_way_cuts_agree_with_the_whole_text() {
        let secret = "abcdefgh";
        let mask = LogMask::new(&[secret.to_string(), "ghijklmn".to_string()]);
        let log = "xxabcdefghijklmnyy abcdefgh abcdefghabcdefgh zz";
        let whole = mask.mask(log);
        assert_eq!(whole, "xx***yy *** *** zz");
        for first in 0..=log.len() {
            for second in first..=log.len() {
                let out = streamed(&mask, &[&log[..first], &log[first..second], &log[second..]]);
                assert_eq!(out, whole, "cuts at {first} and {second}");
            }
        }
    }

    #[test]
    fn overlapping_secrets_leave_nothing_of_either() {
        let mask = LogMask::new(&["abcd".to_string(), "cdefghij".to_string()]);
        assert_eq!(mask.mask("abcdefghij!"), "***!");
    }

    #[test]
    fn what_a_stream_holds_is_bounded_by_the_longest_form_not_by_the_log() {
        let secret = "x".repeat(300);
        let mask = LogMask::new(&[secret]);
        let longest = mask.longest_form();
        let mut stream = mask.stream();
        let piece = "y".repeat(1000);
        let mut emitted = 0;
        for _ in 0..1000 {
            emitted += stream.push(&piece).len();
            assert!(
                stream.held_bytes() <= 2 * longest,
                "held {} bytes, longest form {longest}",
                stream.held_bytes()
            );
        }
        emitted += stream.finish().len();
        assert_eq!(emitted, 1000 * 1000);
    }

    /// card_418559ac730d: a CI job token's base64 is a form of about a
    /// kilobyte, and the stream used to hold that much always — a quiet job
    /// showed nothing until it ended.
    #[test]
    fn text_no_secret_can_begin_in_is_emitted_at_once_whatever_the_longest_form() {
        let mask = LogMask::new(&["k".repeat(900), "supersecret-token".to_string()]);
        assert!(mask.longest_form() > 900);
        let mut stream = mask.stream();
        assert_eq!(
            stream.push("step 1: reading the task\n"),
            "step 1: reading the task\n"
        );
        assert_eq!(stream.push("step 2: done\n"), "step 2: done\n");
        // Only a tail that may still become a secret waits.
        assert_eq!(stream.push("calling super"), "calling ");
        assert_eq!(stream.push("man\n"), "superman\n");
        assert_eq!(stream.push("key=supersecret-"), "key=");
        let rest = format!("{}{}", stream.push("token ok\n"), stream.finish());
        assert_eq!(rest, "*** ok\n");
    }

    #[test]
    fn a_tail_that_is_a_whole_form_and_the_start_of_a_longer_one_waits() {
        // `abcd` is complete, but `abcdefgh` may still follow.
        let mask = LogMask::new(&["abcd".to_string(), "abcdefgh".to_string()]);
        let mut stream = mask.stream();
        assert_eq!(stream.push("x abcd"), "x ");
        let out = format!("{}{}", stream.push("efgh y"), stream.finish());
        assert_eq!(out, "*** y");
    }

    #[test]
    fn a_log_with_no_secrets_passes_through_as_it_arrives() {
        let mask = LogMask::new(&[]);
        let mut stream = mask.stream();
        assert_eq!(stream.push("abc"), "abc");
        assert_eq!(stream.held_bytes(), 0);
        assert_eq!(stream.finish(), "");
    }

    #[test]
    fn the_naive_matcher_finds_what_the_automaton_finds() {
        let forms = masked_forms(&["abcd".to_string(), "aaaa".to_string()]);
        let automaton = Matcher::Automaton(
            aho_corasick::AhoCorasick::builder()
                .match_kind(aho_corasick::MatchKind::Standard)
                .build(&forms)
                .unwrap(),
        );
        let naive = Matcher::Naive(forms);
        let haystack = "aaaaaabcdabcd ü aaaa";
        let collect = |matcher: &Matcher| {
            let mut found = Vec::new();
            matcher.occurrences(haystack.as_bytes(), |from, to| found.push((from, to)));
            found.sort_unstable();
            found
        };
        assert_eq!(collect(&automaton), collect(&naive));
    }

    /// Every base64 text in `log`, decoded at each of its four alignments:
    /// what a reader who does not know where a value begins gets out of it.
    fn decoded(log: &str) -> Vec<u8> {
        let in_alphabet = |c: char| c.is_ascii_alphanumeric() || "+/-_".contains(c);
        let mut out = Vec::new();
        for run in log.split(|c: char| !in_alphabet(c)) {
            let run = run.replace('-', "+").replace('_', "/");
            for start in 0..run.len().min(4) {
                let whole = (run.len() - start) / 4 * 4;
                let tail = (run.len() - start) % 4;
                let end = start + whole + if tail == 1 { 0 } else { tail };
                // A cut leaves loose bits in the last character; they are not
                // what is looked for.
                let lenient = base64::engine::GeneralPurpose::new(
                    &base64::alphabet::STANDARD,
                    base64::engine::GeneralPurposeConfig::new()
                        .with_decode_allow_trailing_bits(true)
                        .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
                );
                out.extend(lenient.decode(&run[start..end]).unwrap_or_default());
                out.push(b' ');
            }
        }
        out
    }

    /// F40 (card_569b140e762a): base64 of `<user>:<secret>` is not the base64
    /// of the secret — it is the secret's bits shifted by the length of what
    /// stands before it. Masked only when that length is a multiple of three,
    /// an HTTP Basic header gave its token to whoever read the log.
    #[test]
    fn a_secret_inside_a_longer_base64_value_is_masked_at_every_alignment() {
        let secret = "ifp_0fde30c2b1a94785a6e7f8091a2b3c4d5e6f7081";
        let mask = LogMask::new(&[secret.to_string()]);
        for user in [
            "",
            "a",
            "ab",
            "abc",
            "you-agent",
            "alice-agent",
            "alice-agent2",
        ] {
            for after in ["", "\n", "@host", "\"}"] {
                let plain = format!("{user}:{secret}{after}");
                for encoded in [
                    STANDARD.encode(&plain),
                    STANDARD_NO_PAD.encode(&plain),
                    URL_SAFE.encode(&plain),
                    URL_SAFE_NO_PAD.encode(&plain),
                ] {
                    let log = format!("GIT_CONFIG_VALUE_0=Authorization: Basic {encoded}\n");
                    // The stand itself: unmasked, the reader does find it.
                    let find = |text: &str| {
                        decoded(text)
                            .windows(secret.len())
                            .any(|window| window == secret.as_bytes())
                    };
                    assert!(find(&log), "the test cannot see the secret in {log}");
                    let masked = mask.mask(&log);
                    assert!(!find(&masked), "{user:?} {after:?}: {masked}");
                    // Not just cut in two: none of its middle is left either.
                    let middle = &secret.as_bytes()[2..secret.len() - 2];
                    assert!(
                        !decoded(&masked)
                            .windows(6)
                            .any(|part| { middle.windows(6).any(|window| window == part) }),
                        "{user:?} {after:?}: {masked}"
                    );
                    for cut in 0..=log.len() {
                        let (head, tail) = log.split_at(cut);
                        assert_eq!(streamed(&mask, &[head, tail]), masked, "cut at {cut}");
                    }
                }
            }
        }
    }

    #[test]
    fn split_utf8_reads_decode_like_the_whole_pipe() {
        let bytes: Vec<u8> = "añb€c😀d".bytes().chain([0xff, b'e', 0xe2, 0x82]).collect();
        let whole = String::from_utf8_lossy(&bytes).into_owned();
        for cut in 0..=bytes.len() {
            let mut stream = Utf8Stream::default();
            let mut text = stream.push(&bytes[..cut]);
            text.push_str(&stream.push(&bytes[cut..]));
            text.push_str(&stream.finish());
            assert_eq!(text, whole, "cut at {cut}");
        }
    }
}
