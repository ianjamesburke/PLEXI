//! Host runtime model and deterministic harness.
//!
//! This module is intentionally egui-free so keyboard and pane orchestration
//! can be regression-tested without the GUI event loop.

/// Hard ceiling on a single plugin file read or write, enforced host-side in both
/// plugin runtimes (CPython bridge and WASM component). Keeps one runaway
/// `file_write`/`file_read` from ballooning the JSON bridge or host memory;
/// larger media transfers need a streaming seam, not a bigger cap.
pub const MAX_FILE_IO_BYTES: usize = 64 * 1024 * 1024;

pub mod anchor;
pub mod changes;
pub mod cli_ops;
pub mod command;
pub mod command_view;
pub mod context;
pub mod context_state;
pub mod editor_positions;
pub(crate) mod env;
#[cfg(test)]
mod env_guard_tests;
pub mod event_log;
pub mod event_subscriptions;
pub(crate) mod focus_stack;
pub mod flight_recorder;
pub(crate) mod guest_text;
pub mod hot_reload;
pub mod keys;
pub mod launch_failed;
pub mod mcp_client;
pub(crate) mod node_ref;
pub mod pane;
pub(crate) mod pane_lifecycle;
pub mod pane_liveness;
pub mod pane_result;
pub(crate) mod path_watch;
pub(crate) mod picker_sources;
pub(crate) mod plugin_admission;
pub(crate) mod plugin_ai_query;
pub(crate) mod plugin_failure;
pub(crate) mod plugin_state;
pub mod plugin_timeline;
pub(crate) mod resource_leases;
pub mod scheduler;
pub mod scope;
pub mod services;
pub mod shell;
pub mod state_scope;
pub mod state_watch;
pub mod typed_pipes;
pub(crate) mod update_status;
pub(crate) mod voice;
mod wasm_engine;
pub mod wasm_frame;
pub mod wasm_gpu;
pub mod wasm_pane;
pub mod wasm_python;
pub mod wasm_render;
pub mod wasm_state;
pub mod wasm_view;
pub mod worktree;

pub(crate) mod process_cleanup;
