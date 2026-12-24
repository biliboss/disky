//! disky core — typed query + render + scan layers shared by the CLI, the TUI
//! and the `disky-mcp` server.
//!
//! Stability: the JSON record shapes exposed by [`query`] are part of the
//! agent-facing contract; bump [`query::SCHEMA_VERSION`] on any breaking
//! change.

pub mod apply_plan;
pub mod cleanup;
pub mod cleanup_paths;
pub mod config;
pub mod db;
pub mod disk_use;
pub mod duration;
pub mod envelope;
pub mod exit;
pub mod filter;
pub mod find_targets;
pub mod free_plan;
pub mod git_check;
pub mod guard;
pub mod home;
pub mod ignore;
pub mod in_use;
pub mod keep;
pub mod pattern;

pub mod plan;
pub mod policy;
pub mod predict;
pub mod query;
pub mod rebuild;
pub mod receipt;
pub mod render;
pub mod scan;
pub mod schema;
pub mod snapshots;
pub mod verify;
pub mod volume;
