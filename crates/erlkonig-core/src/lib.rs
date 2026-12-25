//! Native services owned by the one Erlkonig application process.

/// The target triple this binary was compiled for, e.g. `aarch64-apple-darwin`.
///
/// A loaded faculty's compiled artifact names its target in the same words, so
/// the loader can refuse one built for another machine or C library.
pub const HOST_TARGET: &str = env!("ERLKONIG_HOST_TARGET");

mod active_work;
pub mod code_analyze;
pub mod config;
pub mod config_projection;
mod config_mcp;
pub mod credentials;
pub mod faculty_artifact;
pub(crate) mod faculty_mcp;
mod fd_diagnostics;
mod immune_mcp;
pub mod init;
pub mod install;
pub mod lean_faculty;
pub mod loaded_faculty;
mod local_files;
pub mod local_import;
pub mod logging;
pub mod migration;
pub mod node_cli;
pub mod node_keys;
pub mod node_metrics;
pub mod node_schema;
pub mod node_store;
pub mod paths;
pub mod pile_upgrade;
pub mod protected_access;
mod resource_guard;
mod rule_evaluation;
pub mod runtime;
pub mod rust_faculty;
pub mod secret_entry;
pub mod status;
mod swarm_health;
mod sync_telemetry;
pub mod tool_gate;
pub mod transport;
pub mod words;
pub mod workspace;
pub mod workspace_dispatch;
mod workspace_grants;
mod workspace_sharing;

pub mod faculties_browser;

pub mod self_update;
pub mod update_catalog;
