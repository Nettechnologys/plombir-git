//! Repository service — CRUD, access control, fork, transfer, star, watch, templates.
pub(crate) mod default_branch;
#[cfg(all(test, unix))]
mod in_place_tests;
pub(crate) mod objects;
pub use default_branch::settle_default_branches;
pub use objects::discard_unfinished_objects;
pub(crate) mod purge;
pub mod reading;
pub mod refs;
pub mod service;
pub mod templates;
