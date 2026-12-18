//! Discover Lua scripts and run each in a supervised worker process.
mod runtime;
mod sandbox;
mod terminal_api;
mod worker;

use std::path::PathBuf;

pub use runtime::ScriptRuntime;
pub use runtime::script_cleanup_pending;
pub use runtime::worker_executable;
use serde::Deserialize;
use serde::Serialize;
pub use worker::run_script_worker;
pub use worker::supervise as supervise_script_worker;

const MAX_SCRIPT_TEXT_BYTES: usize = 4096;
const MAX_SCRIPT_SOURCE_BYTES: usize = 1024 * 1024;

/// Wake the host when a script publishes output or discovery makes progress.
pub trait ScriptWake: Send + Sync {
    fn notify(&self);
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptInput {
    pub tab_id: u64,
    pub generation: u64,
    pub tab_title: Option<String>,
    pub cwd: Option<String>,
    pub tab_count: usize,
    /// One-based active tab index for Lua callers.
    pub active_tab_index: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptOutput {
    tab_id: u64,
    generation: u64,
    pub title: Option<String>,
    pub status_text: Option<StatusText>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StatusText {
    Replace(String),
    Append(String),
}

#[derive(Clone, Default)]
struct ScriptFile {
    name: String,
    path: PathBuf,
}
