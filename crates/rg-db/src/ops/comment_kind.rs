//! Which of the two kinds of comment an id belongs to.
//!
//! The ids are counted separately in `issue_comments` and `review_comments`,
//! so an id alone names two comments. What hangs on a comment — attachments,
//! reactions — has one column for each.

/// A comment of an issue, or one on a pull request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommentKind {
    /// A row of `issue_comments`.
    Issue,
    /// A row of `review_comments`, replies included.
    Review,
}

/// How many comments one query names. A page of comments has at most a hundred;
/// a list asked for without a page is read a thousand at a time, because the
/// databases limit the values of one statement.
pub(crate) const COMMENTS_PER_QUERY: usize = 1000;
