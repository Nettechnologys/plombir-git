//! Pull request service — create, diff, merge strategies, fork PR support.
pub mod ci;
mod closing_issues;
mod diff_limits;
pub mod external_head;
pub(crate) mod fork_source;
pub mod held_commits;
pub mod merge_queue;
mod replay;
mod scratch_ref;
pub mod service;

pub use ci::*;
pub use diff_limits::{DiffCompleteness, DiffTruncation};
pub use fork_source::{refresh_open_heads, HeadConsent};
pub use merge_queue::*;
pub use service::*;
