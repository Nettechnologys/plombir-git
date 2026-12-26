//! Reads of git that take seconds in a large repository: how many run at once,
//! when one stops, and which answers are kept (card_3cd50483d20c).
//!
//! What a history says about a commit does not change, so an answer is kept by
//! the commit it is about. Who may ask is settled before this module is reached,
//! and the ref is resolved on every request, by the rules of who sees which
//! commit: a kept answer only saves the walk.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::Context;
use axum::body::Bytes;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use rg_core::repo::refs::resolve_client_ref;
use serde::Serialize;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

/// What all kept answers may take together.
const KEPT_BYTES: usize = 32 * 1024 * 1024;

/// What an answer takes besides its body and its path, roughly.
const ENTRY_OVERHEAD: usize = 256;

/// The slow reads of one server. A clone shares both the slots and the answers.
#[derive(Clone)]
pub struct HistoryReads {
    slots: Arc<Semaphore>,
    kept: Arc<Mutex<Kept>>,
}

impl Default for HistoryReads {
    /// Half of the processors: the rest serve everybody else.
    fn default() -> Self {
        let processors = std::thread::available_parallelism().map_or(2, |count| count.get());
        Self::with_limits((processors / 2).max(2), KEPT_BYTES)
    }
}

/// What is asked about a commit.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) enum Question {
    Log {
        path: String,
        skip: usize,
        limit: usize,
    },
    LastCommits {
        dir: String,
    },
    CommitCount,
    Languages,
    Files,
}

/// One request: `what` names it in an error, `repository` is the row's id.
pub(crate) struct Ask {
    pub what: &'static str,
    pub repository: i64,
    pub repo_path: PathBuf,
    pub git_ref: String,
    pub question: Question,
}

/// What a read works on. `git_ref` only labels errors: the read is about `tip`,
/// the commit it named when the request came.
pub(crate) struct Reading<'a> {
    pub repo: &'a gix::Repository,
    pub repo_path: &'a Path,
    pub git_ref: &'a str,
    pub tip: gix::ObjectId,
    pub stop: &'a CancellationToken,
}

impl Reading<'_> {
    /// Asked at every step of a walk: is anyone still waiting for it?
    pub(crate) fn go_on(&self) -> anyhow::Result<()> {
        go_on(self.stop)
    }
}

fn go_on(stop: &CancellationToken) -> anyhow::Result<()> {
    anyhow::ensure!(!stop.is_cancelled(), "the request ended before its answer");
    Ok(())
}

/// An answer, as JSON.
pub(crate) struct Answer(Bytes);

impl IntoResponse for Answer {
    fn into_response(self) -> Response {
        ([(header::CONTENT_TYPE, "application/json")], self.0).into_response()
    }
}

impl HistoryReads {
    fn with_limits(slots: usize, kept_bytes: usize) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(slots)),
            kept: Arc::new(Mutex::new(Kept::new(kept_bytes))),
        }
    }

    /// Run `read` when a slot is free. A blocking task cannot be aborted, so the
    /// slot is held until `read` returns, and `read` is told through its token
    /// when the request has gone.
    pub(crate) async fn run<T: Send + 'static>(
        &self,
        what: &'static str,
        read: impl FnOnce(&CancellationToken) -> anyhow::Result<T> + Send + 'static,
    ) -> anyhow::Result<T> {
        let slot = self
            .slots
            .clone()
            .acquire_owned()
            .await
            .context("waiting for a slot to read git")?;
        let stop = CancellationToken::new();
        let _request = stop.clone().drop_guard();
        rg_core::blocking::run_blocking_git(what, move || {
            let _slot = slot;
            go_on(&stop)?;
            read(&stop)
        })
        .await
    }

    /// The answer to `ask`: the one kept, or what `read` finds.
    pub(crate) async fn answer<T: Serialize>(
        &self,
        ask: Ask,
        read: impl FnOnce(&Reading<'_>) -> anyhow::Result<T> + Send + 'static,
    ) -> anyhow::Result<Answer> {
        let Ask {
            what,
            repository,
            repo_path,
            git_ref,
            question,
        } = ask;
        // Outside the slots: a kept answer does not wait for somebody's walk.
        let (tip, shallow) = rg_core::blocking::run_blocking_git(what, {
            let (repo_path, git_ref) = (repo_path.clone(), git_ref.clone());
            move || {
                let repo = open(&repo_path)?;
                let tip = resolve_client_ref(&repo, &git_ref, &repo_path)?.detach();
                let shallow = repo
                    .is_shallow()
                    .context("reading whether the history is cut")?;
                Ok((tip, shallow))
            }
        })
        .await?;
        let key = Key {
            repository,
            tip,
            question,
        };
        if let Some(body) = self.kept().get(&key) {
            return Ok(Answer(body));
        }

        let reads = self.clone();
        self.run(what, move |stop| {
            // Someone ahead in the queue may have asked the same.
            if let Some(body) = reads.kept().get(&key) {
                return Ok(Answer(body));
            }
            let found = read(&Reading {
                repo: &open(&repo_path)?,
                repo_path: &repo_path,
                git_ref: &git_ref,
                tip,
                stop,
            })?;
            let body = Bytes::from(serde_json::to_vec(&found).context("writing the answer")?);
            // A cut history can still be completed, and says something else then.
            if !shallow {
                reads.kept().put(key, body.clone());
            }
            Ok(Answer(body))
        })
        .await
    }

    fn kept(&self) -> MutexGuard<'_, Kept> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn open(repo_path: &Path) -> anyhow::Result<gix::Repository> {
    rg_git::repository::open(repo_path)
        .map_err(|e| crate::error::repository_storage_open_error(repo_path, e))
}

/// The id of the repository is not its name: a rename keeps the answers, and a
/// repository made anew under the name starts with none.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    repository: i64,
    tip: gix::ObjectId,
    question: Question,
}

impl Key {
    fn weight(&self) -> usize {
        // The key is stored twice.
        let path = match &self.question {
            Question::Log { path, .. } | Question::LastCommits { dir: path } => path.len(),
            Question::CommitCount | Question::Languages | Question::Files => 0,
        };
        2 * path + ENTRY_OVERHEAD
    }
}

/// The answers used last, up to a number of bytes.
struct Kept {
    limit: usize,
    bytes: usize,
    turn: u64,
    /// Each answer with the turn it was last used in.
    answers: HashMap<Key, (u64, Bytes)>,
    by_turn: BTreeMap<u64, Key>,
}

impl Kept {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            bytes: 0,
            turn: 0,
            answers: HashMap::new(),
            by_turn: BTreeMap::new(),
        }
    }

    fn get(&mut self, key: &Key) -> Option<Bytes> {
        let (turn, body) = self.answers.get_mut(key)?;
        if let Some(key) = self.by_turn.remove(&*turn) {
            self.turn += 1;
            *turn = self.turn;
            self.by_turn.insert(self.turn, key);
        }
        Some(body.clone())
    }

    fn put(&mut self, key: Key, body: Bytes) {
        let weight = key.weight() + body.len();
        // One huge answer is not worth all the others.
        if weight > self.limit / 8 || self.answers.contains_key(&key) {
            return;
        }
        self.turn += 1;
        self.bytes += weight;
        self.by_turn.insert(self.turn, key.clone());
        self.answers.insert(key, (self.turn, body));
        while self.bytes > self.limit {
            let Some((_, oldest)) = self.by_turn.pop_first() else {
                break;
            };
            if let Some((_, body)) = self.answers.remove(&oldest) {
                self.bytes -= oldest.weight() + body.len();
            }
        }
    }
}

/// `read` on what `git_ref` names now, without slots and without keeping it.
#[cfg(test)]
pub(crate) fn read_ref<T>(
    repo_path: &Path,
    git_ref: &str,
    read: impl FnOnce(&Reading<'_>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let repo = open(repo_path)?;
    let tip = resolve_client_ref(&repo, git_ref, repo_path)?.detach();
    read(&Reading {
        repo: &repo,
        repo_path,
        git_ref,
        tip,
        stop: &CancellationToken::new(),
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::sync::oneshot;
    use tokio::time::timeout;

    use super::*;

    const SOON: Duration = Duration::from_secs(10);

    fn count_of(tip: u8) -> Key {
        Key {
            repository: 1,
            tip: gix::ObjectId::from_bytes_or_panic(&[tip; 20]),
            question: Question::CommitCount,
        }
    }

    #[tokio::test]
    async fn a_read_nobody_waits_for_stops_and_frees_its_slot() {
        let reads = HistoryReads::with_limits(1, KEPT_BYTES);
        let (started, has_started) = oneshot::channel();
        let (stopped, has_stopped) = oneshot::channel();
        let request = tokio::spawn({
            let reads = reads.clone();
            async move {
                reads
                    .run("walk", move |stop| {
                        started.send(()).ok();
                        while go_on(stop).is_ok() {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        stopped.send(()).ok();
                        Ok(())
                    })
                    .await
            }
        });
        has_started.await.expect("the walk starts");

        // One more waits for the only slot and leaves: it must never start.
        let (ran, has_run) = oneshot::channel::<()>();
        let waiting = tokio::spawn({
            let reads = reads.clone();
            async move {
                reads
                    .run("wait", move |_| {
                        ran.send(()).ok();
                        Ok(())
                    })
                    .await
            }
        });
        tokio::task::yield_now().await;
        waiting.abort();
        assert!(has_run.await.is_err(), "the abandoned read has run");

        request.abort();
        timeout(SOON, has_stopped)
            .await
            .expect("the walk goes on for nobody")
            .expect("the walk says it stopped");
        timeout(SOON, reads.run("next", |_| Ok(())))
            .await
            .expect("the slot is still taken")
            .expect("the next read");
    }

    #[test]
    fn the_answers_used_last_are_kept_within_the_limit() {
        let body = Bytes::from(vec![b'x'; 744]);
        // Ten answers of 1000 bytes.
        let mut kept = Kept::new(10_000);
        for tip in 0..10 {
            kept.put(count_of(tip), body.clone());
        }
        assert_eq!(kept.bytes, 10_000);
        assert!(kept.get(&count_of(0)).is_some());
        kept.put(count_of(10), body.clone());
        assert_eq!(kept.bytes, 10_000);
        assert!(kept.get(&count_of(0)).is_some(), "it was used a moment ago");
        assert!(kept.get(&count_of(1)).is_none(), "the oldest goes first");

        kept.put(count_of(11), Bytes::from(vec![b'x'; 5_000]));
        assert!(kept.get(&count_of(11)).is_none(), "half of all there is");
        assert_eq!(kept.answers.len(), 10);
        assert_eq!(kept.by_turn.len(), 10);
    }

    #[test]
    fn another_repository_with_the_same_commit_has_its_own_answer() {
        let mut kept = Kept::new(KEPT_BYTES);
        kept.put(count_of(1), Bytes::from_static(b"{}"));
        let elsewhere = Key {
            repository: 2,
            ..count_of(1)
        };
        assert!(kept.get(&elsewhere).is_none());
    }
}
