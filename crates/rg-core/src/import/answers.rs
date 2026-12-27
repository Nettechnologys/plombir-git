//! Reading what a source's API answers, within limits (card_7f29a61972e6).
//!
//! The source is a server that somebody other than the operator chose, and it
//! decides how long an answer is, how many pages a list has and whether the
//! list ends. So one answer, one list and everything an import reads each have
//! a ceiling, and passing one ends the import with a reason its owner is shown:
//! a list that was cut short would read as a whole one.
//!
//! A list is handed out page by page ([`Pages`]), so that what a page brought
//! is saved before the next one is asked for. Only a list the import needs
//! whole, because it orders or matches its items, is gathered ([`Pages::all`]).

use std::collections::HashSet;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use reqwest::header::HeaderMap;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

use super::patience::Patience;
use crate::clone_budget::CloneBudget;

const MIB: u64 = 1024 * 1024;

/// How much of a refusal is read: it is only looked at for a word about the
/// quota, and logged.
const MAX_REFUSAL_BYTES: usize = 64 * 1024;

/// What a source may make this server read.
#[derive(Debug, Clone, Copy)]
pub(super) struct Limits {
    /// One answer. A page has at most 100 objects, and the text of one may be a
    /// megabyte on GitLab.
    pub(super) answer_bytes: u64,
    /// One list that is held in memory whole, before it is parsed.
    pub(super) list_bytes: u64,
    /// The pages of one list, each of which may be small or empty.
    pub(super) list_pages: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            answer_bytes: 64 * MIB,
            list_bytes: 256 * MIB,
            list_pages: 10_000,
        }
    }
}

/// The answers one import reads from its source.
pub(super) struct Answers {
    platform: &'static str,
    pub(super) limits: Limits,
    /// All of them together may be as much text as the clone may be data: it
    /// ends up on the same disk.
    budget: CloneBudget,
    read: AtomicU64,
    /// How long a source that refuses for a while is waited for; without it,
    /// not at all.
    patience: Option<Patience>,
}

impl Answers {
    pub(super) fn new(platform: &'static str, budget: CloneBudget) -> Self {
        Self {
            platform,
            limits: Limits::default(),
            budget,
            read: AtomicU64::new(0),
            patience: None,
        }
    }

    pub(super) fn wait_with(&mut self, patience: Patience) {
        self.patience = Some(patience);
    }

    pub(super) fn patience(&self) -> Option<&Patience> {
        self.patience.as_ref()
    }

    /// What `url` answers: its headers, its JSON and how many bytes that was.
    /// An answer that is not a success is an error ([`super::refused_answer`]),
    /// unless the source only refuses for a while: then it is asked again.
    pub(super) async fn get<T: DeserializeOwned>(
        &self,
        http: &reqwest::Client,
        url: &str,
    ) -> Result<(HeaderMap, T, u64)> {
        let mut refused = 0;
        loop {
            let response = http
                .get(url)
                .send()
                .await
                .with_context(|| format!("ask {}", self.platform))?;
            if response.status().is_success() {
                let headers = response.headers().clone();
                let (value, bytes) = self.read(response).await?;
                return Ok((headers, value, bytes));
            }
            let refusal = super::refused_answer(self.platform, response).await;
            let waited = match &self.patience {
                Some(patience) => patience.wait_out(refusal.back, refused).await?,
                None => false,
            };
            if !waited {
                return Err(refusal.error);
            }
            refused += 1;
        }
    }

    /// The JSON of `response`, and how many bytes it was.
    ///
    /// The error of an answer that cannot be read says where and why, and
    /// leaves out the value it stopped at: that is the text of somebody's issue
    /// as often as not, and the error goes to the server's log.
    async fn read<T: DeserializeOwned>(&self, response: reqwest::Response) -> Result<(T, u64)> {
        let platform = self.platform;
        let body = self.body(response).await?;
        let value = serde_json::from_slice(&body).map_err(|error| {
            let error = error.to_string();
            let shown = match (error.find('"'), error.rfind('"')) {
                (Some(from), Some(to)) if from < to => {
                    format!("{}…{}", &error[..from], &error[to + 1..])
                }
                _ => error,
            };
            anyhow::anyhow!("{platform} sent an answer that is not what its API describes: {shown}")
        })?;
        Ok((value, body.len() as u64))
    }

    async fn body(&self, mut response: reqwest::Response) -> Result<Vec<u8>> {
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .with_context(|| format!("read the answer of {}", self.platform))?
        {
            if (body.len() + chunk.len()) as u64 > self.limits.answer_bytes {
                return Err(crate::error::invalid_request(format!(
                    "the source platform sent more than {} MiB in one answer, which is more than \
                     an import reads",
                    self.limits.answer_bytes / MIB
                )));
            }
            body.extend_from_slice(&chunk);
        }
        let size = body.len() as u64;
        let read = self
            .read
            .fetch_add(size, Ordering::Relaxed)
            .saturating_add(size);
        if let Some(max_bytes) = self.budget.max_bytes().filter(|max| read > *max) {
            return Err(crate::error::invalid_request(format!(
                "the source platform sent more than {} MiB of issues, pull requests and other \
                 records, which is as much as one import may bring; if the repository is \
                 legitimately that large, ask the instance operator to raise `{}`. What arrived \
                 is kept, and the import can be started again",
                max_bytes / MIB,
                self.budget.config_key(),
            )));
        }
        Ok(body)
    }
}

/// The beginning of the body of a refusal.
pub(super) async fn beginning_of(mut response: reqwest::Response) -> String {
    let mut body = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        let room = MAX_REFUSAL_BYTES - body.len();
        body.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if body.len() == MAX_REFUSAL_BYTES {
            break;
        }
    }
    String::from_utf8_lossy(&body).into_owned()
}

/// Where in a list the page that was just read is.
pub(super) struct Place<'a> {
    /// The address of the first page.
    pub(super) first: &'a str,
    /// The address of this one.
    pub(super) url: &'a str,
    /// How many pages were read, this one included.
    pub(super) pages: usize,
    /// How many items were read, those of this page included.
    pub(super) items: usize,
    /// This page has no items.
    pub(super) empty: bool,
}

/// An API whose lists come in pages.
pub(super) trait PagedApi {
    fn http(&self) -> &reqwest::Client;
    fn answers(&self) -> &Answers;
    /// The address of the page after this one, or `None` when it is the last.
    fn next_page(&self, headers: &HeaderMap, place: &Place<'_>) -> Result<Option<String>>;
    /// The most items the list can have, where the source says it. It is only
    /// shown, so one that cannot be read is none.
    fn at_most(&self, headers: &HeaderMap) -> Option<usize>;
}

/// A list of `T`, read page by page.
pub struct Pages<'a, T> {
    api: &'a (dyn PagedApi + Sync),
    first: String,
    next: Option<String>,
    /// Digests of the addresses read: the addresses are the source's, and as
    /// long as it likes.
    seen: HashSet<[u8; 32]>,
    items: usize,
    bytes: u64,
    at_most: Option<usize>,
    item: PhantomData<fn() -> T>,
}

impl<'a, T: DeserializeOwned> Pages<'a, T> {
    pub(super) fn new(api: &'a (dyn PagedApi + Sync), first: String) -> Self {
        Self {
            api,
            next: Some(first.clone()),
            first,
            seen: HashSet::new(),
            items: 0,
            bytes: 0,
            at_most: None,
            item: PhantomData,
        }
    }

    /// The next page, or `None` after the last one.
    pub(super) async fn read_next(&mut self) -> Result<Option<Vec<T>>> {
        let Some(url) = self.next.take() else {
            return Ok(None);
        };
        let answers = self.api.answers();
        if !self.seen.insert(Sha256::digest(&url).into()) {
            anyhow::bail!(
                "{} named {url} as the next page, and it was already read",
                answers.platform
            );
        }
        if self.seen.len() > answers.limits.list_pages {
            return Err(crate::error::invalid_request(format!(
                "the source platform sent a list of more than {} pages, which is more than an \
                 import reads",
                answers.limits.list_pages
            )));
        }
        let (headers, page, bytes): (_, Vec<T>, _) = answers.get(self.api.http(), &url).await?;
        self.items += page.len();
        self.bytes = self.bytes.saturating_add(bytes);
        if self.at_most.is_none() {
            self.at_most = self.api.at_most(&headers);
        }
        self.next = self.api.next_page(
            &headers,
            &Place {
                first: &self.first,
                url: &url,
                pages: self.seen.len(),
                items: self.items,
                empty: page.is_empty(),
            },
        )?;
        Ok(Some(page))
    }

    /// The most items the list can have, once a page was read and if the source
    /// said it.
    pub(super) fn at_most(&self) -> Option<usize> {
        self.at_most
    }

    /// The whole list.
    pub(super) async fn all(mut self) -> Result<Vec<T>> {
        let mut items = Vec::new();
        while let Some(page) = self.read_next().await? {
            let limit = self.api.answers().limits.list_bytes;
            if self.bytes > limit {
                return Err(crate::error::invalid_request(format!(
                    "the source platform sent a list of more than {} MiB, which is more than an \
                     import holds in memory",
                    limit / MIB
                )));
            }
            items.extend(page);
        }
        Ok(items)
    }
}
