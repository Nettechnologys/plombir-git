//! Agents a person can hand an issue to (ADR-0001, `report_8ff3aa928be0`).
//!
//! A bot account becomes an agent through its [`profile`]: what it runs, on
//! which runner labels, with whose model key, in which repositories and under
//! which limits. An assignment to it starts a [`run`]: the checks of D6, the
//! run's record and its synthetic pipeline. A mention of the bot in the review
//! of its pull request starts the next round on that branch: an
//! [`iteration`]. An agent that cannot go on without a person asks on its issue,
//! and the answer starts its next run: a [`question`]. What it pushed gets its CI once a person approves the head,
//! the branch's own included: [`branch_ci`].

pub mod branch_ci;
pub mod egress;
pub mod iteration;
pub mod job;
pub mod mask;
pub mod profile;
pub mod question;
pub mod run;
pub mod trust;
