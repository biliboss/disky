//! disky — a fast disk analyzer and cleanup tool.
//!
//! # Using disky from Rust: [`sdk`]
//!
//! [`sdk`] is the small, designed front of the crate: make a plan to free
//! space, apply it with a receipt, verify a copy, measure what a delete would
//! free. The `disky` command-line program calls the same functions. Its
//! functions, options and results, and the JSON formats of plans, receipts and
//! verify reports, are the stable part of this crate (semver).
//!
//! # Everything else is the engine
//!
//! The other modules (`query`, `render`, `scan`, `db`, `cleanup`, ...) are what
//! the CLI and the TUI are built from. Those that already existed in 0.11.0
//! keep working in this release (see `CHANGELOG.md`), but they have no stability
//! promise: the JSON record shapes of [`query`] are part of the agent-facing
//! contract (bump [`query::SCHEMA_VERSION`] on a breaking change), the Rust
//! signatures are not. The modules added since 0.11.0 are `#[doc(hidden)]`:
//! the command-line program and the tests use them, a program of yours should
//! use [`sdk`].

pub mod sdk;

#[doc(hidden)]
pub mod apply_plan;
pub mod cleanup;
#[doc(hidden)]
pub mod cleanup_paths;
pub mod config;
pub mod db;
#[doc(hidden)]
pub mod disk_use;
pub mod duration;
pub mod envelope;
pub mod exit;
pub mod filter;
#[doc(hidden)]
pub mod find_targets;
#[doc(hidden)]
pub mod free_plan;
#[doc(hidden)]
pub mod git_check;
#[doc(hidden)]
pub mod guard;
#[doc(hidden)]
pub mod home;
pub mod ignore;
#[doc(hidden)]
pub mod in_use;
#[doc(hidden)]
pub mod keep;
pub mod pattern;

#[doc(hidden)]
pub mod plan;
pub mod policy;
pub mod predict;
pub mod query;
#[doc(hidden)]
pub mod rebuild;
#[doc(hidden)]
pub mod receipt;
pub mod render;
pub mod scan;
pub mod schema;
pub mod snapshots;
#[doc(hidden)]
pub mod verify;
#[doc(hidden)]
pub mod volume;
