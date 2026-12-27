//! Data migration import — GitHub / GitLab → Plombir Git.
//!
//! Supports importing repositories and their metadata (issues, PRs,
//! labels, milestones, releases, wiki) from external platforms.

pub mod abandoned;
mod answers;
pub mod github_client;
pub mod gitlab_client;
mod importer;
mod names;
mod objects;
pub(crate) mod patience;
mod pull_heads;
pub mod reattribution;
pub mod receipt;
pub mod release_assets;
pub mod service;
mod source_refs;
pub mod trust;

/// Turn a source platform's non-success response into an error the person who
/// started the import can be told about.
///
/// The body a platform sends back with a refusal is *its* text quoting *our*
/// request — a URL it echoes, an endpoint it names, whatever it felt like
/// including — so it stays where operator detail belongs: inside the `anyhow`
/// chain, which reaches the log and not the task's `error` column
/// ([`service`]'s `failure_reason`, H-05). What the person who started the
/// import can actually act on is the *class* of the refusal, so the three
/// classes worth acting on carry a typed frame whose message is written here
/// rather than by the source.
///
/// Both clients are internal to this module, so the typed frames never reach
/// `rg-http`'s status-code funnel; here they mean exactly one thing — this half
/// of the failure may be shown to the task's owner.
pub(crate) fn source_api_refusal(
    platform: &str,
    status: reqwest::StatusCode,
    body: &str,
) -> anyhow::Error {
    let detail = anyhow::anyhow!("{platform} API error ({status}): {body}");
    match status {
        reqwest::StatusCode::NOT_FOUND => detail.context(crate::error::InvalidRequest::new(
            "the source platform has no repository at that address, \
             or the token supplied for this import cannot see it",
        )),
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => detail.context(
            crate::error::InvalidRequest::new("the source platform refused the import token"),
        ),
        reqwest::StatusCode::TOO_MANY_REQUESTS => rate_limited(detail, None),
        _ => detail,
    }
}

fn rate_limited(
    detail: anyhow::Error,
    until: Option<chrono::DateTime<chrono::Utc>>,
) -> anyhow::Error {
    let when = match until {
        Some(until) => format!("after {} UTC", until.format("%Y-%m-%d %H:%M")),
        None => "later".to_owned(),
    };
    detail.context(crate::error::Conflict::new(format!(
        "the source platform is rate-limiting this import; start it again {when}"
    )))
}

/// Whether `response` refuses a request for being one too many and says when to
/// ask again, so that asking sooner is of no use.
pub(crate) fn names_its_time(response: &reqwest::Response) -> bool {
    response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
        && ["retry-after", "x-ratelimit-reset"]
            .iter()
            .any(|header| response.headers().contains_key(*header))
}

/// An answer that is not a success.
pub(crate) struct Refusal {
    pub(crate) error: anyhow::Error,
    /// For a spent quota, when the source says that it answers again: any time
    /// at all, one that has passed included.
    pub(crate) back: Option<chrono::DateTime<chrono::Utc>>,
}

/// What `response`, which is not a success, says: [`source_api_refusal`],
/// except that a spent quota is told apart from a refused token. GitHub answers
/// `403` to both, and says which one it is in the headers or in the message.
pub(crate) async fn refused_answer(platform: &str, response: reqwest::Response) -> Refusal {
    let status = response.status();
    let now = chrono::Utc::now();
    let text = |name: &str| {
        let value = response.headers().get(name)?.to_str().ok()?;
        Some(value.trim())
    };
    let number = |name: &str| text(name)?.parse::<i64>().ok();
    let spent = number("x-ratelimit-remaining") == Some(0);
    // Seconds from now, which cannot be fewer than none, or a date.
    let delay = number("retry-after")
        .filter(|seconds| *seconds >= 0)
        .map(|seconds| now.timestamp().saturating_add(seconds))
        .or_else(|| {
            let date = chrono::DateTime::parse_from_rfc2822(text("retry-after")?);
            Some(date.ok()?.timestamp())
        });
    let reset = number("x-ratelimit-reset").filter(|_| spent);
    let body = answers::beginning_of(response).await;

    let over_quota = status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || (status == reqwest::StatusCode::FORBIDDEN
            && (spent || delay.is_some() || body.to_ascii_lowercase().contains("rate limit")));
    if !over_quota {
        return Refusal {
            error: source_api_refusal(platform, status, &body),
            back: None,
        };
    }
    let back = delay
        .max(reset)
        .and_then(|at| chrono::DateTime::from_timestamp(at, 0));
    // A time the source names is repeated only when it can be a quota's.
    let until = back
        .filter(|at| *at > now && *at < now + chrono::Duration::days(1))
        // Shown to the minute, so rounded up to be true.
        .map(|at| at + chrono::Duration::minutes(1));
    let detail = anyhow::anyhow!("{platform} API error ({status}): {body}");
    Refusal {
        error: rate_limited(detail, until),
        back,
    }
}

#[cfg(test)]
mod refused_answer_tests {
    use super::refused_answer;

    /// A refused token is not a spent quota because of a number of seconds
    /// nobody can wait.
    #[tokio::test]
    async fn a_refusal_that_names_fewer_seconds_than_none_is_not_waited_for() {
        for (seconds, quota) in [("-10", false), ("0", true), ("10", true)] {
            let response = http::Response::builder()
                .status(403)
                .header("Retry-After", seconds)
                .body("Bad credentials")
                .unwrap();
            let refusal = refused_answer("the source", response.into()).await;
            assert_eq!(refusal.back.is_some(), quota, "Retry-After: {seconds}");
            let error = format!("{:#}", refusal.error);
            assert_eq!(error.contains("import token"), !quota, "{error}");
        }
    }
}

/// A raw-socket HTTP server for the pagination tests of both clients.
///
/// Raw rather than a mock-HTTP crate on purpose: the state under test is a
/// header value that is present and *undecodable*, and no typed builder will
/// let you construct one — `HeaderValue` accepts obs-text and `to_str` is what
/// refuses it, so the bytes have to go onto the wire by hand.
#[cfg(test)]
pub(crate) mod pagination_test_server {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    /// One `200 OK` with `headers` spliced in verbatim and `body` as JSON.
    pub(crate) fn respond(headers: &[u8], body: &str) -> Vec<u8> {
        let mut out = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n".to_vec();
        out.extend_from_slice(headers);
        out.extend_from_slice(
            format!(
                "Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        );
        out.extend_from_slice(body.as_bytes());
        out
    }

    /// Answer one connection per entry of `responses`, in order, and return the
    /// request head each one carried — so a test can assert not just what came
    /// back but how many pages were actually asked for, and for which URLs.
    pub(crate) async fn serve(listener: TcpListener, responses: Vec<Vec<u8>>) -> Vec<String> {
        let mut requests = Vec::new();
        for response in responses {
            let accepted =
                tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept()).await;
            let Ok(Ok((mut stream, _))) = accepted else {
                break;
            };
            requests.push(read_head(&mut stream).await);
            stream.write_all(&response).await.expect("write response");
            // Half-close so the client sees the body end without waiting on a
            // keep-alive it was told (`Connection: close`) not to expect.
            stream.shutdown().await.expect("close connection");
        }
        requests
    }

    async fn read_head(stream: &mut TcpStream) -> String {
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 1024];
        loop {
            let read = stream.read(&mut buffer).await.expect("read request");
            if read == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..read]);
            if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// Deterministic DNS answers shared by the GitHub/GitLab connector tests.
#[cfg(test)]
pub(crate) mod api_client_test_support {
    use std::collections::VecDeque;
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    pub(crate) struct SequencedResolver {
        answers: Mutex<VecDeque<Vec<SocketAddr>>>,
        calls: Arc<AtomicUsize>,
    }

    impl SequencedResolver {
        pub(crate) fn new(answers: Vec<Vec<SocketAddr>>, calls: Arc<AtomicUsize>) -> Self {
            Self {
                answers: Mutex::new(answers.into()),
                calls,
            }
        }
    }

    impl reqwest::dns::Resolve for SequencedResolver {
        fn resolve(&self, _name: reqwest::dns::Name) -> reqwest::dns::Resolving {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let answer = self
                .answers
                .lock()
                .expect("resolver answers lock")
                .pop_front()
                .unwrap_or_default();
            Box::pin(async move { Ok(Box::new(answer.into_iter()) as reqwest::dns::Addrs) })
        }
    }
}
