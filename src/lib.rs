pub mod agent;
pub mod config;
pub mod core;
pub mod db;
pub mod exe;
pub mod git;
pub mod join;
pub mod mcp;
pub mod skills;
pub mod tmux;
pub mod tui;
pub mod update;
pub mod voice;
pub mod workspace;

/// Helpers shared by the unit tests of several modules.
#[cfg(test)]
pub(crate) mod test_support {
    /// Point `AGTX_DATA_DIR` at one scratch directory for the whole test run.
    ///
    /// The redirect is a process-global env var, so every unit test that opens
    /// a database through `Database::data_root` must hold this one lock — two
    /// locks would let two tests race on the variable. Hold the returned guard
    /// for the duration of the test.
    pub(crate) fn redirect_data_dir() -> std::sync::MutexGuard<'static, ()> {
        static DATA_DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        // A panicking test poisons the lock; the data is unit, so recover and carry on.
        let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = DATA_DIR.get_or_init(|| tempfile::tempdir().unwrap());
        std::env::set_var("AGTX_DATA_DIR", dir.path());
        guard
    }
}

/// The HTTP + WebSocket server behind `agtx serve`.
#[cfg(feature = "serve")]
pub mod web;

use std::path::PathBuf;

#[derive(Debug, Clone)]
pub enum AppMode {
    Dashboard,
    Project(PathBuf),
}

/// Feature flags parsed from CLI arguments
#[derive(Debug, Clone, Default)]
pub struct FeatureFlags {
    /// Enable experimental features (orchestrator agent, etc.)
    pub experimental: bool,
    /// When true, init_script fields in project and plugin configs are not executed.
    pub no_init_scripts: bool,
    /// This is the user's first launch: no config file existed and nothing was
    /// migrated. The TUI opens the config editor on the default-agent field
    /// instead of running a separate first-run menu of its own.
    pub first_run: bool,
}
