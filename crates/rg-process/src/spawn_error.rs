//! Why a program of a job could not be started, for the log of the job.

use std::io;

/// The most Linux takes of one argument or one variable, its name and the byte
/// that ends it included: `MAX_ARG_STRLEN`, 32 pages of 4 KiB.
const LONGEST: usize = 128 * 1024;

/// `error` of starting `command`. The system says of variables that are too long
/// only `Argument list too long`; this names the one to look at.
pub fn describe(error: &io::Error, command: &std::process::Command) -> String {
    if error.kind() != io::ErrorKind::ArgumentListTooLong {
        return error.to_string();
    }
    // A client of Docker is given `PATH` among its arguments.
    let path = command.get_args().filter_map(|argument| {
        let value = argument.to_str()?.strip_prefix("PATH=")?;
        Some(("PATH".into(), value.len()))
    });
    let variables: Vec<(std::borrow::Cow<'_, str>, usize)> = command
        .get_envs()
        .filter_map(|(name, value)| Some((name.to_string_lossy(), value?.len())))
        .chain(path)
        .collect();
    let size = |(name, length): &(std::borrow::Cow<'_, str>, usize)| name.len() + length + 2;
    match variables.iter().max_by_key(|variable| size(variable)) {
        Some(longest) if size(longest) > LONGEST => format!(
            "the variable `{}` is {} bytes long, and the system starts no program with one of \
             more than {} KiB ({error}); keep such a text in a file",
            longest.0,
            longest.1,
            LONGEST / 1024
        ),
        _ => format!(
            "its {} variables are {} bytes together, more than the system starts a program \
             with ({error}); keep long texts in files",
            variables.len(),
            variables.iter().map(size).sum::<usize>()
        ),
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// The system's own refusal of what `variables` and `arguments` make.
    fn said(variables: &[(String, usize)], arguments: &[String]) -> String {
        let mut command = std::process::Command::new("true");
        command.args(arguments).env_clear();
        for (name, length) in variables {
            command.env(name, "x".repeat(*length));
        }
        let error = command.spawn().expect_err("it cannot be started");
        describe(&error, &command)
    }

    #[test]
    fn a_variable_that_is_too_long_is_named() {
        let long = |name: &str, length: usize| (name.to_string(), length);
        // `NOTES=`, the value and the byte at the end are one too many.
        let text = said(&[long("A", 9), long("NOTES", LONGEST - 6)], &[]);
        assert!(text.contains("`NOTES` is 131066 bytes long"), "{text}");
        let path = format!("PATH={}", "x".repeat(LONGEST));
        let text = said(&[long("A", 9)], &["-e".into(), path]);
        assert!(text.contains("`PATH` is 131072 bytes long"), "{text}");
        let many: Vec<_> = (0..100).map(|n| long(&format!("V{n}"), 100_000)).collect();
        let text = said(&many, &[]);
        assert!(text.contains("its 100 variables are"), "{text}");
    }

    #[test]
    fn any_other_error_is_what_the_system_says() {
        let mut command = std::process::Command::new("/nowhere/to/be/found");
        let error = command.spawn().unwrap_err();
        assert_eq!(describe(&error, &command), error.to_string());
    }
}
