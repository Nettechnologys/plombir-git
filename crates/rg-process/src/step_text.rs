//! The texts of a step that read `env.*`, kept in pieces until the step runs.
//!
//! An earlier step may write any variable to `$GITHUB_ENV`, and GitHub then has
//! `${{ env.NAME }}` read what it wrote. The translation puts what the workflow
//! says of the variable into the text, and hands the runner the pieces beside
//! it ([`EnvReads`]): a text whose variables nobody wrote is the one the
//! translation made, and any other is made again, the same way, with the
//! written values in the place of the workflow's.

use std::collections::BTreeMap;

use crate::shell_text::Piece;

/// A text of a step, in the pieces its expressions cut it into.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextPiece {
    Text(String),
    /// An expression whose value the variable `name` of the job holds.
    Variable {
        name: String,
        /// What stands between `${{` and `}}`.
        expression: String,
        /// The value itself, for a script it has to be written into.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<String>,
    },
    /// `steps.*` or `needs.*`, or whatever else has no variable.
    Runtime(String),
    /// `env.NAME`, and what the workflow says it is.
    Env {
        name: String,
        declared: Vec<TextPiece>,
    },
}

/// The fields of one step that read `env.*`, and a script that reads a variable of
/// the job a step may write; any other field is not here.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvReads {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub run: Vec<TextPiece>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, Vec<TextPiece>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub working_directory: Vec<TextPiece>,
}

impl EnvReads {
    pub fn is_empty(&self) -> bool {
        self.run.is_empty() && self.env.is_empty() && self.working_directory.is_empty()
    }
}

/// Whether one of `pieces` reads an `env.*` that `asked` is true of.
pub fn reads_env(pieces: &[TextPiece], asked: &impl Fn(&str) -> bool) -> bool {
    pieces.iter().any(|piece| match piece {
        TextPiece::Env { name, declared } => asked(name) || reads_env(declared, asked),
        _ => false,
    })
}

/// Whether one of `pieces` reads a variable of the job, other than as an `env.*`,
/// that `asked` is true of.
pub fn reads_variable(pieces: &[TextPiece], asked: &impl Fn(&str) -> bool) -> bool {
    pieces.iter().any(|piece| match piece {
        TextPiece::Variable { name, .. } => asked(name),
        TextPiece::Env { declared, .. } => reads_variable(declared, asked),
        TextPiece::Text(_) | TextPiece::Runtime(_) => false,
    })
}

/// Has a script read past what a step wrote: each variable of the job that `asked`
/// is true of is read from the one [`given_in`] names. Gives the names it was
/// true of.
pub fn read_past(pieces: &mut [TextPiece], asked: &impl Fn(&str) -> bool) -> Vec<String> {
    let mut read = Vec::new();
    edit_pieces(pieces, &mut |piece| {
        if let TextPiece::Variable { name, .. } = piece {
            if asked(name) {
                read.push(std::mem::replace(name, given_in(name)));
            }
        }
    });
    read
}

/// Give each piece that is no `env.*` to `edit`, those inside one included.
pub fn edit_pieces(pieces: &mut [TextPiece], edit: &mut impl FnMut(&mut TextPiece)) {
    for piece in pieces {
        match piece {
            TextPiece::Env { declared, .. } => edit_pieces(declared, edit),
            piece => edit(piece),
        }
    }
}

/// Where the expressions of a text get their values.
pub trait Values {
    /// What a step wrote to the variable `name`; `None` when none did.
    fn written(&self, name: &str) -> Option<String>;
    /// `steps.*` and `needs.*`; `None` leaves the expression as it is.
    fn runtime(&self, expression: &str) -> Option<String>;
    /// Whether the `bytes` that `expression` read may be written into the text:
    /// asked before each is, and whoever says no refuses the step.
    fn has_room(&self, expression: &str, bytes: usize) -> bool;
}

/// The values before any step has run: none.
pub struct NothingRan;

impl Values for NothingRan {
    fn written(&self, _name: &str) -> Option<String> {
        None
    }

    fn runtime(&self, _expression: &str) -> Option<String> {
        None
    }

    fn has_room(&self, _expression: &str, _bytes: usize) -> bool {
        true
    }
}

fn spelled(expression: &str) -> String {
    format!("${{{{ {expression} }}}}")
}

/// What steps wrote and a script reads by reference, by the name each wrote to.
pub type Held = BTreeMap<String, String>;

/// `pieces` with every `env.*` read, in the order they stand in.
fn settled(pieces: &[TextPiece], values: &impl Values, held: &mut Held) -> Vec<TextPiece> {
    let mut out = Vec::new();
    for piece in pieces {
        let TextPiece::Env { name, declared } = piece else {
            out.push(piece.clone());
            continue;
        };
        match values.written(name) {
            None => out.extend(settled(declared, values, held)),
            // Whoever fills in a form or names a branch may have a hand in it,
            // and the runner cannot know: it is a value, and never a command.
            Some(written) => {
                out.push(TextPiece::Variable {
                    name: held_in(name),
                    expression: format!("env.{name}"),
                    value: None,
                });
                held.insert(name.clone(), written);
            }
        }
    }
    out
}

/// What the names of the variables of [`held_in`] start with.
pub const HELD: &str = "PLOMBIR_GIT_WRITTEN_";

/// The variable a script reads a [`Held`] value from: the step's own `env:` may
/// cover `name` itself.
pub fn held_in(name: &str) -> String {
    format!("{HELD}{name}")
}

/// What the names of the variables of [`given_in`] start with.
pub const GIVEN: &str = "PLOMBIR_GIT_GIVEN_";

/// The variable a script reads the job's `name` from where another value has that
/// name: the step's own `env:` covers it, or a step wrote it to `$GITHUB_ENV`.
pub fn given_in(name: &str) -> String {
    format!("{GIVEN}{name}")
}

/// Has every expression of `pieces` that has no value yet [`left_out`] where it
/// would have to be written into the script. Gives the expressions of `pieces`,
/// those with a value too, by what stands in the script for one left out of it: a
/// value is as well, where it would end the here-document it stands in.
pub fn leave_out_unknown(pieces: &mut [TextPiece]) -> BTreeMap<String, String> {
    let mut expressions = BTreeMap::new();
    edit_pieces(pieces, &mut |piece| {
        if let TextPiece::Variable {
            name,
            expression,
            value,
        } = piece
        {
            let mark = left_out(name);
            expressions.insert(mark.clone(), expression.clone());
            value.get_or_insert(mark);
        }
    });
    expressions
}

/// What stands in a script for the value of the variable `variable` that could
/// be code there, where no variable is read. No script has a NUL of its own, and
/// one that has any is not run.
pub fn left_out(variable: &str) -> String {
    format!("\0{variable}\0")
}

/// Whether `value` can be written into a program of any language: letters and
/// digits of every alphabet, a space and `_ - . / : @ + ,`. None of them ends a
/// string or a line, or starts a reference or a command.
pub fn is_no_code(value: &str) -> bool {
    value.chars().all(|ch| {
        ch.is_alphanumeric() || matches!(ch, ' ' | '_' | '-' | '.' | '/' | ':' | '@' | '+' | ',')
    })
}

/// The `run:` that `pieces` make. For a shell, the values of the job's
/// variables are references where it reads them ([`crate::shell_text`]); any
/// other program, and a shell where it reads none, is given the values
/// themselves, or the expressions until they are known. With it are the values
/// its [`held_in`] variables are to have.
pub fn script(pieces: &[TextPiece], reads_variables: bool, values: &impl Values) -> (String, Held) {
    let mut held = Held::new();
    let pieces_read = settled(pieces, values, &mut held);
    let runtime = |expression: &str| match values.runtime(expression) {
        Some(value) if values.has_room(expression, value.len()) => value,
        Some(_) => String::new(),
        None => spelled(expression),
    };
    let pieces = pieces_read
        .iter()
        .map(|piece| match piece {
            TextPiece::Text(text) => Piece::Text(text),
            TextPiece::Variable {
                name,
                expression,
                value,
            } => {
                let written = name.strip_prefix(HELD).and_then(|name| held.get(name));
                Piece::Variable {
                    name: name.clone(),
                    expression: match written.or(value.as_ref()) {
                        // Where a shell would run it, it is left out there.
                        Some(value) if reads_variables => value.into(),
                        Some(value) if !is_no_code(value) => left_out(name).into(),
                        Some(value) if values.has_room(expression, value.len()) => value.into(),
                        Some(_) => "".into(),
                        None => spelled(expression).into(),
                    },
                }
            }
            TextPiece::Runtime(expression) => Piece::FilledIn(runtime(expression)),
            TextPiece::Env { .. } => Piece::Text(""),
        })
        .collect::<Vec<_>>();
    if reads_variables {
        let script = crate::shell_text::write(&pieces, &|name, bytes| values.has_room(name, bytes));
        return (script, held);
    }
    let text = pieces
        .into_iter()
        .map(|piece| match piece {
            Piece::Text(text) => text.to_owned(),
            Piece::Variable { expression, .. } => expression.into_owned(),
            Piece::FilledIn(value) => value,
        })
        .collect();
    (text, held)
}

/// The `env:` value or the `working-directory` that `pieces` make: a field whose
/// `${NAME}` references are filled in afterwards. What a step left is text, and
/// a `${NAME}` it spells is not one of them.
pub fn field(pieces: &[TextPiece], values: &impl Values) -> String {
    let mut out = String::new();
    let sealed = |expression: &str, value: String| {
        // Counted as long as it is, and not as what stands for a `$` in it.
        if values.has_room(expression, value.len()) {
            crate::ci_steps::seal_placeholders(&value)
        } else {
            String::new()
        }
    };
    for piece in pieces {
        match piece {
            TextPiece::Text(text) => out.push_str(text),
            TextPiece::Variable { name, .. } => out.push_str(&format!("${{{name}}}")),
            TextPiece::Runtime(expression) => out.push_str(&match values.runtime(expression) {
                Some(value) => sealed(expression, value),
                None => spelled(expression),
            }),
            TextPiece::Env { name, declared } => match values.written(name) {
                Some(written) => out.push_str(&sealed(name, written)),
                None => out.push_str(&field(declared, values)),
            },
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Ran;

    impl Values for Ran {
        fn written(&self, name: &str) -> Option<String> {
            match name {
                "WRITTEN" => Some("it's ${{ steps.a.outputs.b }} ${HOME}".to_owned()),
                "GIVEN" => Some("given".to_owned()),
                _ => None,
            }
        }

        fn runtime(&self, expression: &str) -> Option<String> {
            (expression == "steps.a.outputs.b").then(|| "$out".to_owned())
        }

        fn has_room(&self, _expression: &str, _bytes: usize) -> bool {
            true
        }
    }

    fn text(text: &str) -> TextPiece {
        TextPiece::Text(text.to_owned())
    }

    fn variable(name: &str, expression: &str) -> TextPiece {
        TextPiece::Variable {
            name: name.to_owned(),
            expression: expression.to_owned(),
            value: None,
        }
    }

    fn env(name: &str, declared: &[TextPiece]) -> TextPiece {
        TextPiece::Env {
            name: name.to_owned(),
            declared: declared.to_vec(),
        }
    }

    /// A shell reads what a step wrote from a variable of its own, and nothing in
    /// it is read as an expression, a reference or a command; an unwritten variable is what the
    /// workflow says, in the same quotes as before.
    #[test]
    fn a_written_variable_takes_the_place_of_the_declared_one() {
        let of_the_branch = variable("CI_REF_NAME", "github.ref_name");
        let pieces = [
            text("cat <<'E'\n$1 "),
            env("WRITTEN", &[text("before")]),
            text("\nE\necho '"),
            env("OTHER", &[text("on "), of_the_branch.clone()]),
            text("' '"),
            TextPiece::Runtime("steps.a.outputs.b".to_owned()),
            text("' '"),
            env("GIVEN", &[variable("GIVEN", "env.GIVEN")]),
            text("'"),
        ];
        assert_eq!(
            script(&pieces, true, &Ran).0,
            "cat <<E\n\\$1 ${PLOMBIR_GIT_WRITTEN_WRITTEN}\nE\n\
             echo 'on '\"${CI_REF_NAME}\"'' '$out' ''\"${PLOMBIR_GIT_WRITTEN_GIVEN}\"''"
        );
        assert_eq!(
            script(&pieces, true, &Ran).1,
            Held::from([
                ("GIVEN".into(), "given".into()),
                ("WRITTEN".into(), Ran.written("WRITTEN").unwrap()),
            ])
        );
        assert_eq!(
            script(&pieces, true, &NothingRan).0,
            "cat <<'E'\n$1 before\nE\necho 'on '\"${CI_REF_NAME}\"'' \
             '${{ steps.a.outputs.b }}' ''\"${GIVEN}\"''"
        );
        assert_eq!(
            script(&pieces[3..], false, &Ran).0,
            "on ${{ github.ref_name }}' '$out' 'given'"
        );
        let dollar = crate::ci_steps::seal_placeholders("$");
        assert_eq!(
            field(&pieces[1..4], &Ran),
            format!(
                "it's {dollar}{{{{ steps.a.outputs.b }}}} {dollar}{{HOME}}\nE\necho 'on \
                 ${{CI_REF_NAME}}"
            )
        );
    }

    /// Where no variable is read, a value that could be code is not written in,
    /// and the script is known not to have it.
    /// W14G-N6: a value is counted as long as it is, not as what stands for a `$`
    /// in it until the field is filled in.
    #[test]
    fn a_value_in_a_field_is_counted_as_it_is() {
        struct Counted(std::cell::Cell<usize>);
        impl Values for Counted {
            fn written(&self, _name: &str) -> Option<String> {
                Some("$$".to_owned())
            }
            fn runtime(&self, _expression: &str) -> Option<String> {
                Some("$out".to_owned())
            }
            fn has_room(&self, _expression: &str, bytes: usize) -> bool {
                self.0.set(self.0.get() + bytes);
                true
            }
        }
        let counted = Counted(Default::default());
        let pieces = [
            env("WRITTEN", &[]),
            TextPiece::Runtime("steps.a.outputs.b".to_owned()),
        ];
        let written = crate::ci_steps::open_placeholders(&field(&pieces, &counted));
        assert_eq!((written.as_str(), counted.0.get()), ("$$$out", 6));
    }

    #[test]
    fn a_written_value_that_could_be_code_has_no_place_where_no_variable_is_read() {
        let pieces = [text("print('"), env("WRITTEN", &[]), text("')")];
        let left_out = left_out(&held_in("WRITTEN"));
        assert_eq!(
            script(&pieces, false, &Ran).0,
            format!("print('{left_out}')")
        );

        struct Wrote(&'static str);
        impl Values for Wrote {
            fn written(&self, name: &str) -> Option<String> {
                (name == "WRITTEN").then(|| self.0.to_owned())
            }
            fn runtime(&self, _expression: &str) -> Option<String> {
                Some("out".to_owned())
            }
            fn has_room(&self, _expression: &str, _bytes: usize) -> bool {
                true
            }
        }
        let document = |before: &str, line: &str, after: &str| {
            [
                text(&format!("{before}cat <<'END'\n{line}")),
                env("WRITTEN", &[]),
                text("\n"),
                TextPiece::Runtime("steps.a.outputs.b".to_owned()),
                text(&format!("\nEND\n{after}")),
            ]
        };
        for (before, line, after, value, written) in [
            ("", "", "", "v1.2-rc", true),
            ("", "", "", "it's", false),
            ("", "", "", "a\nb", false),
            ("", "", "", "END", false),
            ("", "E", "", "ND", false),
            ("", "", "", "a\nEND\nid", false),
            ("", "", "", "a\n\tEND\nid", false),
            ("x=`", "", "`", "plain", true),
            ("x=`", "", "`", "a`id`", false),
        ] {
            let made = script(&document(before, line, after), true, &Wrote(value)).0;
            assert_eq!(!made.contains(&left_out), written, "{value:?}: {made:?}");
            // `END` is in the script without the value.
            assert!(!written || made.contains(value), "{value:?}: {made:?}");
        }
    }

    /// A document that takes a reference is opened, and the rest of it escaped.
    #[test]
    fn a_written_value_is_read_in_an_opened_document() {
        let pieces = [
            text("cat <<'E'\n$1 "),
            env("WRITTEN", &[]),
            text(" "),
            variable("CI_REF_NAME", "github.ref_name"),
            text("\nE\n"),
        ];
        assert_eq!(
            script(&pieces, true, &Ran).0,
            "cat <<E\n\\$1 ${PLOMBIR_GIT_WRITTEN_WRITTEN} ${CI_REF_NAME}\nE\n"
        );
    }

    #[test]
    fn pieces_inside_a_variable_are_found_and_edited() {
        let mut pieces = [env("OUTER", &[env("INNER", &[text("a")]), text("b")])];
        assert!(reads_env(&pieces, &|name| name == "INNER"));
        assert!(!reads_env(&pieces, &|name| name == "MISSING"));
        edit_pieces(&mut pieces, &mut |piece| {
            if let TextPiece::Text(text) = piece {
                text.push('!');
            }
        });
        assert_eq!(field(&pieces, &NothingRan), "a!b!");
    }
}
