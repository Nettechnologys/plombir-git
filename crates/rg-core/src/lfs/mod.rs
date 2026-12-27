//! LFS service — Git Large File Storage: batch API, upload, download, compression.
pub mod activity;
pub mod fetch;
pub mod gc;
pub(crate) mod hold;
#[cfg(test)]
mod lock_limits_tests;
pub mod locks;
pub mod pointer;
pub mod receive;
pub mod service;
pub mod transfer;
pub mod upload;
