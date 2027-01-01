//! Host runtime model and deterministic harness.
//!
//! This module is intentionally egui-free so keyboard and pane orchestration
//! can be regression-tested without the GUI event loop.

pub mod context;
pub(crate) mod env;
#[cfg(test)]
mod env_guard_tests;
pub(crate) mod focus_stack;
pub mod keys;
pub mod pane;
pub(crate) mod reported_cwd;
pub mod shell;
pub(crate) mod update_status;

pub(crate) mod process_cleanup;
