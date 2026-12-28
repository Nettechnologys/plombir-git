//! Where a job says it deployed to: `environment.url` of an Actions job.
//!
//! The runner resolves it with the job's outputs, after the last step, and hands it
//! over as one of them ([`rg_process::ci_steps::ENVIRONMENT_URL`]). Whoever wrote the
//! workflow or a step chose the text, and it becomes a link on our pages: only an
//! ordinary web address is kept.

use std::collections::BTreeMap;

use rg_process::ci_steps::ENVIRONMENT_URL;

/// The most bytes such an address may have.
pub const MAX_ENVIRONMENT_URL_BYTES: usize = 2048;

/// What a job left as its `environment.url`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct EnvironmentUrl {
    /// The address, when it is one.
    pub address: Option<String>,
    /// What the job's log says when it is not. The job does not fail for it.
    pub notice: Option<String>,
}

/// Take the address out of what a job left, whose secrets are masked by now.
pub fn take(outputs: &mut BTreeMap<String, String>) -> EnvironmentUrl {
    let written = outputs.remove(ENVIRONMENT_URL).unwrap_or_default();
    let written = written.trim();
    if written.is_empty() {
        return EnvironmentUrl::default();
    }
    match web_address(written) {
        Ok(address) => EnvironmentUrl {
            address: Some(address),
            notice: None,
        },
        // The text stays out of the log: it may be a megabyte.
        Err(reason) => EnvironmentUrl {
            address: None,
            notice: Some(format!(
                "[plombir-git] environment.url was not kept: {reason}"
            )),
        },
    }
}

fn web_address(written: &str) -> Result<String, String> {
    let too_long = format!("an address may have at most {MAX_ENVIRONMENT_URL_BYTES} bytes");
    if written.len() > MAX_ENVIRONMENT_URL_BYTES {
        return Err(too_long);
    }
    // A URL parser leaves tabs and line breaks out, and what it then makes of the
    // text is not what was masked.
    if written.contains(char::is_control) {
        return Err("it holds a control character, such as a tab or a line break".into());
    }
    if written.contains(rg_process::log_mask::MASK) {
        return Err("it holds the value of a secret".into());
    }
    let url = reqwest::Url::parse(written)
        .map_err(|error| format!("it is no absolute address ({error})"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err("only http:// and https:// addresses are shown".into());
    }
    // `https://github.com@example.org/` is an address of example.org.
    if !url.username().is_empty() || url.password().is_some() {
        return Err("an address with a user name or a password is not shown".into());
    }
    let address = String::from(url);
    if address.len() > MAX_ENVIRONMENT_URL_BYTES {
        return Err(too_long);
    }
    Ok(address)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn left(url: &str) -> EnvironmentUrl {
        let mut outputs = BTreeMap::from([
            ("page".to_owned(), "kept".to_owned()),
            (ENVIRONMENT_URL.to_owned(), url.to_owned()),
        ]);
        let taken = take(&mut outputs);
        assert_eq!(
            outputs,
            BTreeMap::from([("page".to_owned(), "kept".to_owned())]),
            "the address is no output of the job"
        );
        taken
    }

    #[test]
    fn a_web_address_is_kept_as_a_browser_reads_it() {
        for (written, address) in [
            ("https://example.org", "https://example.org/"),
            (
                "  http://example.org:8080/a?b=c#d\n",
                "http://example.org:8080/a?b=c#d",
            ),
            (
                "HTTPS://Example.ORG/Путь",
                "https://example.org/%D0%9F%D1%83%D1%82%D1%8C",
            ),
            ("https://пример.рф/", "https://xn--e1afmkfd.xn--p1ai/"),
            (
                "https://example.org/\"><script>",
                "https://example.org/%22%3E%3Cscript%3E",
            ),
        ] {
            let taken = left(written);
            assert_eq!(taken.address.as_deref(), Some(address), "{written}");
            assert_eq!(taken.notice, None, "{written}");
        }
    }

    #[test]
    fn a_job_without_an_address_has_nothing_said_of_it() {
        for written in ["", " \n"] {
            assert_eq!(left(written), EnvironmentUrl::default());
        }
        assert_eq!(take(&mut BTreeMap::new()), EnvironmentUrl::default());
    }

    #[test]
    fn anything_else_is_dropped_and_the_log_says_why() {
        let long = format!(
            "https://example.org/{}",
            "a".repeat(MAX_ENVIRONMENT_URL_BYTES)
        );
        // Nine bytes for each once it is an address.
        let grows = format!("https://example.org/{}", "я".repeat(500));
        for (written, reason) in [
            ("javascript:alert(1)", "only http://"),
            (" JavaScript:alert(1)", "only http://"),
            ("java\nscript:alert(1)", "a control character"),
            ("https://exam\nple.org/", "a control character"),
            ("https://example.org/a\tb", "a control character"),
            ("https://example.org/a\rb", "a control character"),
            ("https://example.org/a\u{0}b", "a control character"),
            ("https://example.org/a\u{7f}b", "a control character"),
            ("https://example.org/a\u{85}b", "a control character"),
            ("data:text/html,<script>", "only http://"),
            ("ftp://example.org/", "only http://"),
            ("//example.org/", "no absolute address"),
            ("example.org", "no absolute address"),
            ("https://", "no absolute address"),
            ("https://github.com@example.org/", "a user name"),
            ("https://:secret@example.org/", "a user name"),
            ("https://example.org/?token=***", "the value of a secret"),
            (&long, "at most 2048 bytes"),
            (&grows, "at most 2048 bytes"),
        ] {
            let taken = left(written);
            assert_eq!(taken.address, None, "{written}");
            let notice = taken.notice.expect(written);
            assert!(notice.contains(reason), "{written}: {notice}");
            assert!(notice.len() < 200, "{notice}");
        }
    }

    /// No runner takes the name for an output a workflow declared.
    #[test]
    fn no_output_can_have_its_name() {
        assert!(!rg_process::ci_steps::valid_runtime_name(ENVIRONMENT_URL));
    }
}
