//! Reactions to the comments of issues and pull requests (card_17593f7f902c).
//!
//! Whoever may comment may react, and whoever may read a comment may read who
//! reacted to it. That is the HTTP gate's decision; this module makes sure that
//! the comment is one of the repository the gate let the caller into.
//!
//! A person gives a comment each reaction once. Only they take it back, a
//! repository administrator included: a reaction holds no text that would have
//! to be taken down, and it goes with its comment.

use std::collections::HashMap;

use anyhow::Result;
use sea_orm::DatabaseConnection;

use crate::error::{invalid_request, not_found};
use rg_db::entities::comment_reaction::Model as Reaction;
use rg_db::ops::comment_kind::CommentKind;
use rg_db::ops::comment_reaction_ops::{self, Added, Summary};

/// The reactions there are, by the names GitHub's API has for them, in the
/// order a page shows them: 👍 👎 😄 🎉 😕 ❤️ 🚀 👀.
pub const CONTENTS: [&str; 8] = [
    "+1", "-1", "laugh", "hooray", "confused", "heart", "rocket", "eyes",
];

/// `content`, if it is one of [`CONTENTS`].
fn known(content: &str) -> Result<&str> {
    if CONTENTS.contains(&content) {
        return Ok(content);
    }
    Err(invalid_request(format!(
        "content must be one of {}",
        CONTENTS.join(", ")
    )))
}

/// Whether the comment `comment_id` is one of `repo_id`, or a refusal.
///
/// A comment names no repository. The issue or the pull request it is on does.
async fn comment_in(
    db: &DatabaseConnection,
    repo_id: i64,
    kind: CommentKind,
    comment_id: i64,
) -> Result<()> {
    let home = match kind {
        CommentKind::Issue => {
            match rg_db::ops::issue_comment_ops::find_by_id(db, comment_id).await? {
                Some(comment) => rg_db::ops::issue_ops::find_by_id(db, comment.issue_id)
                    .await?
                    .map(|issue| issue.repo_id),
                None => None,
            }
        }
        CommentKind::Review => {
            match rg_db::ops::review_comment_ops::find_by_id(db, comment_id).await? {
                Some(comment) => rg_db::ops::pull_request_ops::find_by_id(db, comment.pr_id)
                    .await?
                    .map(|pull| pull.repo_id),
                None => None,
            }
        }
    };
    if home != Some(repo_id) {
        return Err(not_found("comment"));
    }
    Ok(())
}

/// The reactions to a comment, oldest first: all of them or those with
/// `content`, a page of `(offset, limit)`. An agent run is shown none, as in
/// [`of_comments`].
pub async fn list(
    db: &DatabaseConnection,
    repo_id: i64,
    kind: CommentKind,
    comment_id: i64,
    content: Option<&str>,
    page: (u64, u64),
) -> Result<Vec<Reaction>> {
    let content = content.map(known).transpose()?;
    comment_in(db, repo_id, kind, comment_id).await?;
    if crate::agent::trust::reading_for_a_run() {
        return Ok(Vec::new());
    }
    comment_reaction_ops::list(db, kind, comment_id, content, page).await
}

/// React to a comment as `user_id`. The answer says whether the reaction is
/// new; one that was there is as it was.
pub async fn add(
    db: &DatabaseConnection,
    repo_id: i64,
    kind: CommentKind,
    comment_id: i64,
    user_id: i64,
    content: &str,
) -> Result<(Reaction, bool)> {
    let content = known(content)?;
    comment_in(db, repo_id, kind, comment_id).await?;
    match comment_reaction_ops::add(db, kind, comment_id, user_id, content).await? {
        Added::New(reaction) => Ok((reaction, true)),
        Added::Before(reaction) => Ok((reaction, false)),
        // Deleted since it was looked up.
        Added::NothingToReactTo => Err(not_found("comment")),
    }
}

/// Take back the reaction `reaction_id`, which `user_id` gave this comment.
/// Anybody else's is not found.
pub async fn remove(
    db: &DatabaseConnection,
    repo_id: i64,
    kind: CommentKind,
    comment_id: i64,
    user_id: i64,
    reaction_id: i64,
) -> Result<()> {
    comment_in(db, repo_id, kind, comment_id).await?;
    if comment_reaction_ops::remove(db, kind, comment_id, user_id, reaction_id).await? {
        return Ok(());
    }
    Err(not_found("reaction"))
}

/// The reactions to the comments `comment_ids`, by comment and in the order of
/// [`CONTENTS`]: one query for a page of comments. `reader` is told which of
/// them is their own.
///
/// An agent run is given none: it reads what people with write access wrote,
/// and anybody who can read the repository can react.
pub async fn of_comments(
    db: &DatabaseConnection,
    kind: CommentKind,
    comment_ids: &[i64],
    reader: Option<i64>,
) -> Result<HashMap<i64, Vec<Summary>>> {
    if crate::agent::trust::reading_for_a_run() {
        return Ok(HashMap::new());
    }
    let mut found = comment_reaction_ops::summaries(db, kind, comment_ids, reader).await?;
    for summaries in found.values_mut() {
        summaries.sort_by_key(|summary| {
            CONTENTS
                .iter()
                .position(|content| *content == summary.content)
        });
    }
    Ok(found)
}
