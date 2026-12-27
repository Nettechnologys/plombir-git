//! The key of a job's cache, filled in the same way by both runners.

use crate::job_environment::valid_environment_name;

/// The longest key both runners and the server take.
const MAX_KEY_BYTES: usize = 512;

/// `template` with each `$NAME` and `${NAME}` that `variables` holds replaced
/// by its value.
///
/// `$NAME` reads as many characters as a name can have, as in a shell:
/// `$CI_COMMIT_SHA` is never `$CI` with text behind it. A key is filled in
/// once — a value is text, and names no variable of its own. A name no variable
/// has stays as written.
///
/// Of two variables with one name the last is read, the one the job itself sees.
///
/// Past the 512 bytes a key may have nothing more is filled in: the caller
/// refuses it whatever the rest is.
pub fn fill_cache_key(template: &str, variables: &[(String, String)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let braced = rest.starts_with("${");
        let start = if braced { 2 } else { 1 };
        let end = rest[start..]
            .find(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
            .map_or(rest.len(), |length| start + length);
        let name = &rest[start..end];
        let whole = valid_environment_name(name) && (!braced || rest[end..].starts_with('}'));
        let value = variables
            .iter()
            .rev()
            .find(|(variable, _)| whole && variable == name)
            .map(|(_, value)| value);
        let after = match value {
            Some(value) => {
                out.push_str(value);
                if out.len() > MAX_KEY_BYTES {
                    return out;
                }
                if braced {
                    end + 1
                } else {
                    end
                }
            }
            None => {
                out.push_str(&rest[..end]);
                end
            }
        };
        rest = &rest[after..];
    }
    out.push_str(rest);
    out
}
