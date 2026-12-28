//! One test binary for the `rg-cli` integration tests.
//!
//! Cargo builds a separate executable per `tests/*.rs`, and each of these links
//! the whole CLI — 69 MB apiece, three of them, relinked on every touch of the
//! crate. As modules of one harness it is one link and one executable, matching
//! `rg-db`, `rg-core`, `rg-http` and `rg-ssh`.
//!
//! A file added to this directory without a `mod` line here is silently not run.

#[cfg(unix)]
mod default_branch_killed;
#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod free_memory;
mod http_connections;
#[cfg(unix)]
mod install_guide_keys;
mod interrupted_operation_start;
mod package_key_start;
mod repo_root_presence;
#[cfg(unix)]
mod running_server;
mod serve_exit_status;
mod serve_visibility;
mod sqlite_backup_same_file;
#[cfg(unix)]
mod sqlite_clean_stop;
mod sqlite_db_presence;
mod sqlite_migration_killed;
mod sqlite_migration_offline;
mod sqlite_restore_offline;
mod sqlite_restore_validation;
mod ssh_listener;
mod startup_settings;
mod state_permissions;
mod trial_start;
