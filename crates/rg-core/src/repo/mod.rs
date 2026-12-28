//! Repository service — CRUD, access control, fork, transfer, star, watch, templates.
pub(crate) mod objects;
pub use objects::discard_unfinished_objects;
pub(crate) mod purge;
pub mod refs;
pub mod service;
pub mod templates;
