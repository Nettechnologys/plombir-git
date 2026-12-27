//! A step's `run:` with the values of its expressions in it, for a shell.
//!
//! GitHub writes the value of `${{ github.ref_name }}` into the script. Here a
//! script reads it from the job's environment, as `${CI_REF_NAME}`: a branch
//! named `$(id)` is then a name and not a command, and a secret is not stored
//! with the script. A shell does not read a variable everywhere, though — not
//! in single quotes, and not in a here-document whose delimiter is quoted — so
//! what the reference looks like depends on where in the script it stands:
//!
//! | Where | Written |
//! |---|---|
//! | bare, in double quotes, in an open here-document | `${NAME}` |
//! | `'…'` | `'"${NAME}"'`: the quotes are closed around it |
//! | `$'…'` | `'"${NAME}"$'` |
//! | `<<'EOF'` | the document is opened, its own `$`, `` ` `` and `\` escaped |
//! | `<<'EOF'` that cannot be opened | `${{ … }}`, for the value to be written in |
//!
//! [`write`] follows the shell's quoting far enough to tell these apart. It is
//! no parser: a script it loses its way in keeps `${NAME}` everywhere, which
//! is right wherever the shell reads a variable, and says so when it runs
//! ([`NOT_FOLLOWED`]).

use crate::step_text::{is_no_code, left_out, HELD};

/// What a script prints first when an expression in it may stand where the
/// shell reads no variable. Without a line of its own, the lines an error
/// names stay the author's.
const NOT_FOLLOWED: &str = "echo 'Plombir Git could not follow the quoting of this script: an \
     expression in single quotes, or in a here-document with a quoted delimiter, is printed as the \
     name of its variable. Hand its value over in the env: of the step.' >&2; ";

/// What a script is made of.
#[derive(Debug)]
pub(crate) enum Piece<'a> {
    Text(&'a str),
    /// A variable of the job, and the expression it holds the value of.
    Variable {
        name: String,
        expression: std::borrow::Cow<'a, str>,
    },
    /// `${{ steps.… }}`: the runner writes a value here, as text, before the
    /// shell sees the script.
    FilledIn(String),
}

#[derive(Clone, Copy)]
enum Unit<'a> {
    Char(char),
    Variable { name: &'a str, expression: &'a str },
    FilledIn(&'a str),
}

/// The writer does not know where in the script it is.
struct Lost;

/// What encloses the place the writer is at.
enum Frame {
    Commands(Commands),
    /// `'…'`
    Single,
    /// `$'…'`
    Ansi,
    /// `"…"`
    Double,
    /// `${…}`, where a `'` quotes only outside double quotes.
    Parameter {
        in_double: bool,
    },
    /// The body of an open here-document.
    Document,
}

struct Commands {
    end: End,
    parentheses: usize,
    /// `case` words not yet closed by `esac`: a `)` may end a pattern there.
    cases: usize,
    /// The word being written, to know `case`, `esac` and the `#` of a comment.
    word: String,
    /// Whether that word stands where a command does: elsewhere `case` is a word
    /// like any other.
    first: bool,
    /// Inside `((…))`: how many parentheses are open around it. `<<` is a
    /// shift there, and `#` a base.
    arithmetic: Option<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    Script,
    Parenthesis,
    Backtick,
}

impl Commands {
    fn until(end: End) -> Frame {
        Frame::Commands(Self {
            end,
            parentheses: 0,
            cases: 0,
            word: String::new(),
            first: true,
            arithmetic: None,
        })
    }

    /// The word ends before `ch`.
    fn end_word(&mut self, ch: char) {
        match self.word.as_str() {
            _ if self.arithmetic.is_some() => {}
            "case" if self.first => self.cases += 1,
            "esac" => self.cases = self.cases.saturating_sub(1),
            _ => {}
        }
        if !self.word.is_empty() {
            self.first = matches!(
                self.word.as_str(),
                "if" | "then" | "elif" | "else" | "while" | "until" | "do" | "{" | "!" | "time"
            );
        }
        self.first |= matches!(ch, ';' | '&' | '|' | '(' | ')' | '\n');
        self.word.clear();
    }
}

/// `<<EOF`, seen and not yet read.
struct HereDocument {
    delimiter: String,
    /// The delimiter as written, in the writer's output.
    written: std::ops::Range<usize>,
    quoted: bool,
    /// `<<-`: tabs in front of a line do not count.
    tabs: bool,
}

struct Writer<'a> {
    units: &'a [Unit<'a>],
    has_room: &'a dyn Fn(&str, usize) -> bool,
    at: usize,
    out: String,
    frames: Vec<Frame>,
    documents: Vec<HereDocument>,
    /// Delimiters to write unquoted, once the rest is written.
    opened: Vec<(std::ops::Range<usize>, String)>,
}

/// The script `pieces` make, every variable written so that the shell reads it
/// where it stands. `has_room` is asked before the value of a variable, named
/// beside its length, is written in the place of a reference; whoever says no
/// refuses the script.
pub(crate) fn write(pieces: &[Piece<'_>], has_room: &dyn Fn(&str, usize) -> bool) -> String {
    let mut units = Vec::new();
    for piece in pieces {
        match piece {
            Piece::Text(text) => units.extend(text.chars().map(Unit::Char)),
            Piece::Variable { name, expression } => units.push(Unit::Variable { name, expression }),
            Piece::FilledIn(expression) => units.push(Unit::FilledIn(expression)),
        }
    }
    follow(&units, Commands::until(End::Script), has_room).unwrap_or_else(|Lost| {
        let quotes = units
            .iter()
            .any(|unit| matches!(unit, Unit::Char('\'' | '<')));
        let reads = units
            .iter()
            .any(|unit| matches!(unit, Unit::Variable { .. }));
        let mut script = String::new();
        if quotes && reads {
            script.push_str(NOT_FOLLOWED);
        }
        for unit in &units {
            push(&mut script, unit);
        }
        script
    })
}

fn push(out: &mut String, unit: &Unit<'_>) {
    match unit {
        Unit::Char(ch) => out.push(*ch),
        Unit::Variable { name, .. } => {
            out.push_str("${");
            out.push_str(name);
            out.push('}');
        }
        Unit::FilledIn(expression) => out.push_str(expression),
    }
}

fn follow<'a>(
    units: &'a [Unit<'a>],
    first: Frame,
    has_room: &'a dyn Fn(&str, usize) -> bool,
) -> Result<String, Lost> {
    let mut writer = Writer {
        units,
        has_room,
        at: 0,
        out: String::new(),
        frames: vec![first],
        documents: Vec::new(),
        opened: Vec::new(),
    };
    while let Some(unit) = writer.units.get(writer.at) {
        writer.at += 1;
        match unit {
            Unit::Char(ch) => writer.character(*ch)?,
            Unit::Variable { .. } => writer.variable(unit),
            Unit::FilledIn(_) => {
                writer.mark_word();
                push(&mut writer.out, unit);
            }
        }
    }
    if writer.frames.len() != 1 || !writer.documents.is_empty() {
        return Err(Lost);
    }
    let mut out = writer.out;
    for (written, delimiter) in writer.opened.into_iter().rev() {
        out.replace_range(written, &delimiter);
    }
    Ok(out)
}

impl Writer<'_> {
    fn peek(&self) -> Option<char> {
        match self.units.get(self.at) {
            Some(Unit::Char(ch)) => Some(*ch),
            _ => None,
        }
    }

    /// Write the next unit as it is.
    fn copy(&mut self) {
        if let Some(unit) = self.units.get(self.at) {
            self.at += 1;
            push(&mut self.out, unit);
        }
    }

    /// Something other than a letter is part of the current word.
    fn mark_word(&mut self) {
        if let Some(Frame::Commands(commands)) = self.frames.last_mut() {
            commands.word.push('$');
        }
    }

    /// Whether a `'` is an ordinary character here.
    fn in_double(&self) -> bool {
        matches!(
            self.frames.last(),
            Some(Frame::Double | Frame::Document | Frame::Parameter { in_double: true })
        )
    }

    fn variable(&mut self, unit: &Unit<'_>) {
        self.mark_word();
        let (before, after) = match self.frames.last() {
            Some(Frame::Single) => ("'\"", "\"'"),
            Some(Frame::Ansi) => ("'\"", "\"$'"),
            _ => ("", ""),
        };
        self.out.push_str(before);
        push(&mut self.out, unit);
        self.out.push_str(after);
    }

    fn character(&mut self, ch: char) -> Result<(), Lost> {
        match self.frames.last_mut() {
            Some(Frame::Single) => {
                self.out.push(ch);
                if ch == '\'' {
                    self.frames.pop();
                }
            }
            Some(Frame::Ansi) => {
                self.out.push(ch);
                match ch {
                    '\\' => self.copy(),
                    '\'' => {
                        self.frames.pop();
                    }
                    _ => {}
                }
            }
            Some(Frame::Commands(commands)) => {
                let blank = ch.is_whitespace() || matches!(ch, ';' | '&' | '|' | '(' | ')' | '<');
                if blank || ch == '>' {
                    commands.end_word(ch);
                } else if ch == '#' && commands.word.is_empty() && commands.arithmetic.is_none() {
                    let in_backticks = commands.end == End::Backtick;
                    self.out.push(ch);
                    while self.at < self.units.len()
                        && self.peek() != Some('\n')
                        && !(in_backticks && self.peek() == Some('`'))
                    {
                        self.copy();
                    }
                    return Ok(());
                } else {
                    commands.word.push(ch);
                }
                self.command(ch)?;
            }
            Some(Frame::Double) if ch == '"' => {
                self.out.push(ch);
                self.frames.pop();
            }
            Some(Frame::Parameter { .. }) if ch == '}' => {
                self.out.push(ch);
                self.frames.pop();
            }
            Some(Frame::Document) if ch == '"' => self.out.push(ch),
            _ => self.quoting(ch)?,
        }
        Ok(())
    }

    /// Whether the `(` at `open` and the one after it open arithmetic. As in
    /// bash, they do when the two that close them stand side by side, too:
    /// `((a) && (b))` is a subshell in a subshell.
    fn opens_arithmetic(&self, open: usize) -> bool {
        let mut units = self.units[open.min(self.units.len())..].iter();
        let mut char_after = || match units.next() {
            Some(Unit::Char(ch)) => Some(Some(*ch)),
            Some(_) => Some(None),
            None => None,
        };
        if char_after() != Some(Some('(')) || char_after() != Some(Some('(')) {
            return false;
        }
        let mut parentheses = 1;
        let mut quote = None;
        while let Some(ch) = char_after() {
            if ch == Some('\\') && quote != Some('\'') {
                char_after();
                continue;
            }
            if quote.is_some() {
                if ch == quote {
                    quote = None;
                }
                continue;
            }
            match ch {
                Some('\'' | '"') => quote = ch,
                Some('(') => parentheses += 1,
                Some(')') if parentheses == 1 => return char_after() == Some(Some(')')),
                Some(')') => parentheses -= 1,
                _ => {}
            }
        }
        false
    }

    /// Whether the `<` just read is in a subscript, `a[1 << 2]=x`: between a
    /// `[` right after a name, or after `$`, and a `]` of the same line.
    fn in_subscript(&self) -> bool {
        let on_the_line = |unit: &&Unit<'_>| !matches!(unit, Unit::Char('\n'));
        let mut before = self.units[..self.at - 1]
            .iter()
            .rev()
            .take_while(on_the_line)
            .skip_while(|unit| {
                !matches!(unit, Unit::Char('[' | ']' | ';' | '&' | '|' | '\'' | '"'))
            });
        matches!(before.next(), Some(Unit::Char('[')))
            && matches!(before.next(), Some(Unit::Char(ch)) if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '$'))
            && self.units[self.at..]
                .iter()
                .take_while(on_the_line)
                .any(|unit| matches!(unit, Unit::Char(']')))
    }

    fn command(&mut self, ch: char) -> Result<(), Lost> {
        let arithmetic = ch == '(' && self.opens_arithmetic(self.at - 1);
        let shift = ch == '<' && self.peek() == Some('<') && self.in_subscript();
        let Some(Frame::Commands(commands)) = self.frames.last_mut() else {
            return Err(Lost);
        };
        match ch {
            '(' => {
                if arithmetic && commands.arithmetic.is_none() {
                    commands.arithmetic = Some(commands.parentheses);
                }
                commands.parentheses += 1;
            }
            ')' if commands.parentheses > 0 => {
                commands.parentheses -= 1;
                if commands.arithmetic == Some(commands.parentheses) {
                    commands.arithmetic = None;
                }
            }
            ')' if commands.cases > 0 => {}
            ')' if commands.end == End::Parenthesis => {
                self.frames.pop();
            }
            ')' => return Err(Lost),
            '<' if shift || commands.arithmetic.is_some() => {}
            '<' if self.peek() == Some('<') => {
                self.out.push(ch);
                self.copy();
                if self.peek() == Some('<') {
                    self.copy();
                    return Ok(());
                }
                return self.document();
            }
            '\n' => {
                self.out.push(ch);
                return self.bodies();
            }
            _ => return self.quoting(ch),
        }
        self.out.push(ch);
        Ok(())
    }

    /// What opens a quotation or an expansion, wherever one may be opened.
    fn quoting(&mut self, ch: char) -> Result<(), Lost> {
        let in_double = self.in_double();
        match ch {
            '\\' => {
                // The value's first character is what the `\` stands before.
                if let Some(Unit::Variable { .. }) = self.units.get(self.at) {
                    if in_double {
                        self.out.push_str("\\\\");
                    }
                    return Ok(());
                }
                self.out.push(ch);
                self.copy();
            }
            '\'' if !in_double => {
                self.out.push(ch);
                self.frames.push(Frame::Single);
            }
            '"' => {
                self.out.push(ch);
                self.frames.push(Frame::Double);
            }
            '`' => {
                let open = self.frames.iter().rposition(
                    |frame| matches!(frame, Frame::Commands(commands) if commands.end == End::Backtick),
                );
                self.out.push(ch);
                match open {
                    None => self.frames.push(Commands::until(End::Backtick)),
                    Some(at) if at + 1 == self.frames.len() => {
                        self.frames.pop();
                    }
                    Some(_) => return Err(Lost),
                }
            }
            '$' => {
                self.out.push(ch);
                match self.peek() {
                    Some('(') => {
                        let arithmetic = self.opens_arithmetic(self.at);
                        self.copy();
                        let mut frame = Commands::until(End::Parenthesis);
                        if let Frame::Commands(commands) = &mut frame {
                            commands.arithmetic = arithmetic.then_some(0);
                        }
                        self.frames.push(frame);
                    }
                    Some('{') => {
                        self.copy();
                        self.frames.push(Frame::Parameter { in_double });
                    }
                    Some('\'') if !in_double => {
                        self.copy();
                        self.frames.push(Frame::Ansi);
                    }
                    Some('$' | '#' | '?' | '!' | '*' | '@' | '-') => self.copy(),
                    _ => {}
                }
            }
            _ => self.out.push(ch),
        }
        Ok(())
    }

    /// The delimiter after `<<`.
    fn document(&mut self) -> Result<(), Lost> {
        let tabs = self.peek() == Some('-');
        if tabs {
            self.copy();
        }
        while matches!(self.peek(), Some(' ' | '\t')) {
            self.copy();
        }
        let start = self.out.len();
        let mut delimiter = String::new();
        let mut quoted = false;
        let mut quote = None;
        while let Some(unit) = self.units.get(self.at) {
            let ch = match *unit {
                Unit::Char(ch) => ch,
                // A delimiter that a step wrote. The shell reads no variable in
                // one: the reference itself is the word that ends the document.
                Unit::Variable { name, .. } if name.starts_with(HELD) => {
                    push(&mut delimiter, unit);
                    self.copy();
                    continue;
                }
                _ => return Err(Lost),
            };
            match quote {
                Some(open) if ch == open => quote = None,
                Some(_) => delimiter.push(ch),
                None if ch.is_whitespace()
                    || matches!(ch, ';' | '&' | '|' | '<' | '>' | '(' | ')') =>
                {
                    break
                }
                None if matches!(ch, '\'' | '"') => {
                    quoted = true;
                    quote = Some(ch);
                }
                None if ch == '\\' => quoted = true,
                None => delimiter.push(ch),
            }
            self.copy();
        }
        if delimiter.is_empty() || quote.is_some() {
            return Err(Lost);
        }
        self.mark_word();
        self.documents.push(HereDocument {
            delimiter,
            written: start..self.out.len(),
            quoted,
            tabs,
        });
        Ok(())
    }

    /// The bodies of the here-documents the line that just ended announced.
    fn bodies(&mut self) -> Result<(), Lost> {
        for document in std::mem::take(&mut self.documents) {
            let units = self.units;
            let start = self.at;
            let (body, end) = loop {
                if self.at >= units.len() {
                    return Err(Lost);
                }
                let line = self.at;
                let length = units[line..]
                    .iter()
                    .position(|unit| matches!(unit, Unit::Char('\n')))
                    .unwrap_or(units.len() - line);
                self.at = (line + length + 1).min(units.len());
                let mut text = String::new();
                for unit in &units[line..line + length] {
                    push(&mut text, unit);
                }
                let text = if document.tabs {
                    text.trim_start_matches('\t')
                } else {
                    text.as_str()
                };
                if text == document.delimiter {
                    break (&units[start..line], &units[line..self.at]);
                }
            };
            let takes_a_variable = body
                .iter()
                .any(|unit| matches!(unit, Unit::Variable { .. }));
            if !document.quoted {
                self.out
                    .push_str(&follow(body, Frame::Document, self.has_room)?);
            } else if takes_a_variable {
                self.open(document, body);
            } else {
                for unit in body {
                    push(&mut self.out, unit);
                }
            }
            for unit in end {
                push(&mut self.out, unit);
            }
        }
        Ok(())
    }

    /// Write a document whose delimiter is quoted as one whose delimiter is
    /// not, saying the same.
    fn open(&mut self, document: HereDocument, body: &[Unit<'_>]) {
        // Opened, it would have the shell run a `$(…)` of what the runner
        // fills in.
        let filled_in = body.iter().any(|unit| matches!(unit, Unit::FilledIn(_)));
        // A backtick reads a `\` of its own before the document does.
        let in_backticks = self.frames.iter().any(
            |frame| matches!(frame, Frame::Commands(commands) if commands.end == End::Backtick),
        );
        let plain = document
            .delimiter
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'));
        if filled_in || in_backticks || !plain {
            for unit in body {
                if let Unit::Variable { name, expression } = unit {
                    if !(self.has_room)(name.strip_prefix(HELD).unwrap_or(name), expression.len()) {
                        return;
                    }
                }
            }
            let mut whole = String::new();
            for unit in body {
                match unit {
                    Unit::Variable { expression, .. } => whole.push_str(expression),
                    unit => push(&mut whole, unit),
                }
            }
            // With a value in it a line may end the document, and what follows
            // would be commands.
            let ended = whole
                .lines()
                .any(|line| line.trim_start_matches('\t') == document.delimiter);
            for unit in body {
                match unit {
                    // Whatever reads the document may run it: another language, or
                    // the backticks it stands in.
                    Unit::Variable { name, expression }
                        if ended || name.starts_with(HELD) && !is_no_code(expression) =>
                    {
                        self.out.push_str(&left_out(name));
                    }
                    Unit::Variable { expression, .. } => self.out.push_str(expression),
                    unit => push(&mut self.out, unit),
                }
            }
            return;
        }
        for unit in body {
            if matches!(unit, Unit::Char('\\' | '$' | '`')) {
                self.out.push('\\');
            }
            push(&mut self.out, unit);
        }
        self.opened.push((document.written, document.delimiter));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `script` with each `@` a variable `X` and each `%` a value the runner
    /// fills in.
    fn written(script: &str) -> String {
        let mut pieces = Vec::new();
        let mut rest = script;
        while let Some(at) = rest.find(['@', '%']) {
            pieces.push(Piece::Text(&rest[..at]));
            pieces.push(if rest[at..].starts_with('@') {
                Piece::Variable {
                    name: "X".into(),
                    expression: "${{ env.X }}".into(),
                }
            } else {
                Piece::FilledIn("${{ steps.a.outputs.b }}".into())
            });
            rest = &rest[at + 1..];
        }
        pieces.push(Piece::Text(rest));
        write(&pieces, &|_, _| true)
    }

    #[test]
    fn a_variable_is_written_for_the_quotes_it_stands_in() {
        for (script, expected) in [
            ("echo @", "echo ${X}"),
            ("echo \"it's @\"", "echo \"it's ${X}\""),
            ("echo 'a @ b'", "echo 'a '\"${X}\"' b'"),
            ("echo $'\\'@'", "echo $'\\''\"${X}\"$''"),
            ("# don't\necho '@'", "# don't\necho ''\"${X}\"''"),
            ("echo it\\'s @", "echo it\\'s ${X}"),
            ("echo a#'@'", "echo a#''\"${X}\"''"),
            (
                "echo \"$(echo '@' \")\") '@'\"",
                "echo \"$(echo ''\"${X}\"'' \")\") '${X}'\"",
            ),
            ("echo \"${a:-'@'}\"", "echo \"${a:-'${X}'}\""),
            ("echo ${a:-'@'}", "echo ${a:-''\"${X}\"''}"),
            ("echo $# '@' $$", "echo $# ''\"${X}\"'' $$"),
            ("echo `echo '@'`", "echo `echo ''\"${X}\"''`"),
            (
                "x=$(case a in a) echo '@';; esac)",
                "x=$(case a in a) echo ''\"${X}\"'';; esac)",
            ),
            (
                "x=$(echo case) y=$(ls esac) '@'",
                "x=$(echo case) y=$(ls esac) ''\"${X}\"''",
            ),
            (
                "f() { case a in a) if ! case b in b) ;; esac; then echo '@'; fi ;; esac; }",
                "f() { case a in a) if ! case b in b) ;; esac; then echo ''\"${X}\"''; fi ;; esac; }",
            ),
            (
                "echo $(( $(echo case | wc -l) << 2 )) '@'",
                "echo $(( $(echo case | wc -l) << 2 )) ''\"${X}\"''",
            ),
            ("cat <<< '@'", "cat <<< ''\"${X}\"''"),
            ("echo $((1<<2)) '@'", "echo $((1<<2)) ''\"${X}\"''"),
            ("((a = (1) << 2)) # '@", "((a = (1) << 2)) # '${X}"),
            (
                "echo $((2#1 << @)) '@'",
                "echo $((2#1 << ${X})) ''\"${X}\"''",
            ),
            (
                "((cat <<E\n@ '\nE\n) | cat) && echo '@'",
                "((cat <<E\n${X} '\nE\n) | cat) && echo ''\"${X}\"''",
            ),
            (
                "$((cat <<E\n@ '\nE\n) | cat) '@'",
                "$((cat <<E\n${X} '\nE\n) | cat) ''\"${X}\"''",
            ),
            ("a[1 << 2]='@'", "a[1 << 2]=''\"${X}\"''"),
            ("echo $[1<<2] '@'", "echo $[1<<2] ''\"${X}\"''"),
            (
                "[ -t 0 ] || cat <<E [a]\n'\nE\necho '@'",
                "[ -t 0 ] || cat <<E [a]\n'\nE\necho ''\"${X}\"''",
            ),
            ("echo \"\\@\"", "echo \"\\\\${X}\""),
            (
                "echo '%' '@'",
                "echo '${{ steps.a.outputs.b }}' ''\"${X}\"''",
            ),
        ] {
            assert_eq!(written(script), expected, "{script}");
        }
    }

    #[test]
    fn a_quoted_document_is_opened_only_for_a_variable() {
        for (script, expected) in [
            (
                "cat <<'EOF' | tr a b\n$HOME `id` \\ @\nEOF\necho '@'\n",
                "cat <<EOF | tr a b\n\\$HOME \\`id\\` \\\\ ${X}\nEOF\necho ''\"${X}\"''\n",
            ),
            (
                "cat <<-\\END\n\t$a @\n\tEND\n",
                "cat <<-END\n\t\\$a ${X}\n\tEND\n",
            ),
            (
                "cat <<'A' - <<\"B\"\n@\nA\n$b @\nB\n",
                "cat <<A - <<B\n${X}\nA\n\\$b ${X}\nB\n",
            ),
            (
                "cat <<'EOF'\n$HOME\nEOF\necho @",
                "cat <<'EOF'\n$HOME\nEOF\necho ${X}",
            ),
            (
                "cat <<EOF\nit's @ $(echo '@')\nEOF\n",
                "cat <<EOF\nit's ${X} $(echo ''\"${X}\"'')\nEOF\n",
            ),
            (
                "cat <<'EOF'\n% it's\nEOF\necho '@'",
                "cat <<'EOF'\n${{ steps.a.outputs.b }} it's\nEOF\necho ''\"${X}\"''",
            ),
        ] {
            assert_eq!(written(script), expected, "{script}");
        }
    }

    /// Where a document cannot be opened without changing what it says, the
    /// value itself is to be written in.
    #[test]
    fn a_document_that_stays_quoted_keeps_the_expression() {
        for (script, expected) in [
            (
                "cat <<'EOF'\n$a @ %\nEOF\necho '@'",
                "cat <<'EOF'\n$a ${{ env.X }} ${{ steps.a.outputs.b }}\nEOF\necho ''\"${X}\"''",
            ),
            (
                "x=`cat <<'EOF'\n\\ @\nEOF\n`",
                "x=`cat <<'EOF'\n\\ ${{ env.X }}\nEOF\n`",
            ),
            ("cat <<'a b'\n@\na b\n", "cat <<'a b'\n${{ env.X }}\na b\n"),
        ] {
            assert_eq!(written(script), expected, "{script}");
        }
    }

    /// A delimiter that a step wrote is a word like any other, and the document
    /// it ends has the values in it.
    #[test]
    fn a_written_delimiter_ends_its_document() {
        let delimiter = || Piece::Variable {
            name: format!("{HELD}END"),
            expression: "TEXT+".into(),
        };
        let value = |value: &str| Piece::Variable {
            name: "X".into(),
            expression: value.to_owned().into(),
        };
        for (quote, given, expected) in [
            ("'", "linux", "linux"),
            ("'", "TEXT+", "TEXT+"),
            ("", "it's", "${X}"),
        ] {
            let script = write(
                &[
                    Piece::Text("cat <<"),
                    Piece::Text(quote),
                    delimiter(),
                    Piece::Text(quote),
                    Piece::Text("\n"),
                    value(given),
                    Piece::Text("\n"),
                    delimiter(),
                    Piece::Text("\necho '"),
                    value(given),
                    Piece::Text("'"),
                ],
                &|_, _| true,
            );
            let end = format!("${{{HELD}END}}");
            assert_eq!(
                script,
                format!("cat <<{quote}{end}{quote}\n{expected}\n{end}\necho ''\"${{X}}\"''")
            );
        }
    }

    /// A script the writer cannot follow keeps the reference it always had, and
    /// says so where it could be read as text.
    #[test]
    fn a_script_that_cannot_be_followed_keeps_plain_references() {
        for script in ["echo 'open @", "echo ) '@'", "cat <<'EOF'\n@"] {
            let kept = script.replace('@', "${X}");
            assert_eq!(written(script), format!("{NOT_FOLLOWED}{kept}"), "{script}");
        }
        assert_eq!(written("echo ) @"), "echo ) ${X}");
        assert_eq!(written("echo ) 'a'"), "echo ) 'a'");
    }
}
