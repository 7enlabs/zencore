pub mod atomic;
pub mod browser;
pub mod builtin;
pub mod checkpoint;
pub mod classifier;
pub mod computer;
pub mod edit_match;
pub mod jobs;
pub mod permissions;
pub use zen_core::sandbox;
pub mod syntax_guard;
pub mod tool_docs;

/// Serialises every zen-tools unit test that mutates process-global env
/// (PATH, CHROMIUM_BIN, DISPLAY). All unit tests of this crate share one
/// test binary, so a per-file lock is not enough: browser.rs and
/// computer.rs both write PATH, and a test reading PATH while another
/// restores it fails at random (#749).
#[cfg(test)]
pub(crate) mod test_env_lock {
    pub(crate) static ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    pub(crate) fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests_atomic;
#[cfg(test)]
mod tests_checkpoint;
#[cfg(test)]
mod tests_p0;
#[cfg(test)]
mod tests_p0b;

pub use builtin::{
    BashTool, DuckDuckGoHtml, EditTool, GlobTool, GrepTool, MultiEditTool, ReadTool,
    SearchProvider, SearchResult, TodoWriteTool, WebFetchTool, WebSearchTool, WriteTool,
    builtin_tools, expand_tilde, html_to_text, render_todos, resolve_path, search_builtin,
    spill_output, truncate_middle,
};
pub use jobs::{JobKillTool, JobOutputTool};
pub use tool_docs::tool_long_docs;
pub use zen_core::fs::canonicalize_lenient;

pub fn job_tools() -> Vec<std::sync::Arc<dyn zen_core::Tool>> {
    vec![
        std::sync::Arc::new(JobOutputTool),
        std::sync::Arc::new(JobKillTool),
    ]
}

pub use browser::{
    BrowserClickTool, BrowserContentTool, BrowserNavigateTool, BrowserScreenshotTool,
    BrowserTypeTool, BrowserWaitTool, browser_permission_hint, browser_permission_title,
};
pub use permissions::{
    RulePermissions, dedup, persist_allow_rule, rule_matches, rule_removes_tool, split_compound,
    suggested_rule, suggested_rules, tool_is_read_only,
};
