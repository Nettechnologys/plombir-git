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
//! is right wherever the shell reads a variable.

/// What a script is made of.
#[derive(Debug)]
pub(crate) enum Piece<'a> {
    Text(&'a str),
    /// A variable of the job, and the expression it holds the value of.
    Variable {
        name: String,
        expression: String,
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
        })
    }

    fn end_word(&mut self) {
        match self.word.as_str() {
            "case" => self.cases += 1,
            "esac" => self.cases = self.cases.saturating_sub(1),
            _ => {}
        }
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
    at: usize,
    out: String,
    frames: Vec<Frame>,
    documents: Vec<HereDocument>,
    /// Delimiters to write unquoted, once the rest is written.
    opened: Vec<(std::ops::Range<usize>, String)>,
}

/// The script `pieces` make, every variable written so that the shell reads it
/// where it stands.
pub(crate) fn write(pieces: &[Piece<'_>]) -> String {
    let mut units = Vec::new();
    for piece in pieces {
        match piece {
            Piece::Text(text) => units.extend(text.chars().map(Unit::Char)),
            Piece::Variable { name, expression } => units.push(Unit::Variable { name, expression }),
            Piece::FilledIn(expression) => units.push(Unit::FilledIn(expression)),
        }
    }
    follow(&units, Commands::until(End::Script)).unwrap_or_else(|Lost| {
        let mut script = String::new();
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

fn follow<'a>(units: &'a [Unit<'a>], first: Frame) -> Result<String, Lost> {
    let mut writer = Writer {
        units,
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
                    commands.end_word();
                } else if ch == '#' && commands.word.is_empty() {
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

    fn command(&mut self, ch: char) -> Result<(), Lost> {
        let Some(Frame::Commands(commands)) = self.frames.last_mut() else {
            return Err(Lost);
        };
        match ch {
            '(' => commands.parentheses += 1,
            ')' if commands.parentheses > 0 => commands.parentheses -= 1,
            ')' if commands.cases > 0 => {}
            ')' if commands.end == End::Parenthesis => {
                self.frames.pop();
            }
            ')' => return Err(Lost),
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
                        self.copy();
                        self.frames.push(Commands::until(End::Parenthesis));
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
            let Unit::Char(ch) = *unit else {
                return Err(Lost);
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
                self.out.push_str(&follow(body, Frame::Document)?);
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
                match unit {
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
        write(&pieces)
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
            ("cat <<< '@'", "cat <<< ''\"${X}\"''"),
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

    /// A script the writer cannot follow keeps the reference it always had.
    #[test]
    fn a_script_that_cannot_be_followed_keeps_plain_references() {
        for script in [
            "echo 'open @",
            "echo $((1<<2)) '@'",
            "echo ) '@'",
            "cat <<'EOF'\n@",
        ] {
            assert_eq!(written(script), script.replace('@', "${X}"), "{script}");
        }
    }
}
