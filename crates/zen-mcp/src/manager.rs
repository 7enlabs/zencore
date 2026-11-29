use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::sync::Arc;

use zen_core::{Tool, ToolContext, ToolOutput};

use crate::config::McpServerConfig;
use crate::transport::{RemoteTool, Transport, handshake};

pub const MCP_MAX_CHARS: usize = zen_tools::builtin::BASH_MAX_CHARS;

pub(crate) struct McpTool {
    #[allow(dead_code)] // floor-guard: item kept intentionally, unused for now
    pub server: String,
    pub remote_name: String,
    pub full_name: String,
    pub description: String,
    pub schema: Value,
    pub transport: Arc<Transport>,
}

pub(crate) fn sanitize_component(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub(crate) fn mcp_tool_name(server: &str, tool: &str) -> String {
    format!(
        "mcp__{}__{}",
        sanitize_component(server),
        sanitize_component(tool)
    )
}

#[async_trait]
impl Tool for McpTool {
    fn name(&self) -> &str {
        &self.full_name
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn parameters_schema(&self) -> Value {
        self.schema.clone()
    }
    fn is_read_only(&self) -> bool {
        false
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let params = json!({"name": self.remote_name, "arguments": args});
        match self.transport.request("tools/call", params).await {
            Ok(result) => render_result(result, ctx),
            Err(e) => ToolOutput::err(format!("MCP call '{}' failed: {}", self.remote_name, e)),
        }
    }
}

pub(crate) fn render_result(result: Value, ctx: &ToolContext) -> ToolOutput {
    let is_error = result
        .get("isError")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let mut parts: Vec<String> = Vec::new();
    if let Some(arr) = result.get("content").and_then(|v| v.as_array()) {
        for item in arr {
            let ty = item
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            match ty {
                "text" => {
                    if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                        parts.push(t.to_string());
                    }
                }
                other => {
                    parts.push(format!("[{} content]", other));
                }
            }
        }
    }
    if parts.is_empty()
        && let Some(v) = result.get("structuredContent")
    {
        parts.push(v.to_string());
    }
    let content = zen_tools::spill_output(&parts.join("\n"), MCP_MAX_CHARS, ctx);
    if is_error {
        ToolOutput::err(content)
    } else {
        ToolOutput::ok(content)
    }
}

/// Register one MCP tool, guarding against sanitised-name collisions
/// (#372). The first tool to claim an exposed name wins; a later tool
/// with the same name is skipped and reported with both sources, so the
/// model never sees one tool that routes to another server.
fn register_tool(
    tools: &mut Vec<Arc<dyn Tool>>,
    seen: &mut BTreeMap<String, (String, String)>,
    skipped: &mut Vec<SkipReason>,
    tool: McpTool,
) {
    match seen.entry(tool.full_name.clone()) {
        Entry::Vacant(entry) => {
            entry.insert((tool.server.clone(), tool.remote_name.clone()));
            tools.push(Arc::new(tool));
        }
        Entry::Occupied(entry) => {
            let (first_server, first_remote) = entry.get();
            skipped.push(SkipReason {
                server_name: tool.server.clone(),
                reason: format!(
                    "tool_name_collision: '{}' already provided by server '{}' tool '{}'; \
                     tool '{}' from server '{}' was skipped",
                    tool.full_name, first_server, first_remote, tool.remote_name, tool.server
                ),
            });
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkipReason {
    pub server_name: String,
    pub reason: String,
}

/// Outcome of one per-server start task: (server name, start result).
pub(crate) type StartOutcome = (String, anyhow::Result<(Arc<Transport>, Vec<RemoteTool>)>);

pub struct McpManager {
    statuses: Vec<(String, String)>,
    tools: Vec<Arc<dyn Tool>>,
    transports: Vec<Arc<Transport>>,
    skipped: Vec<SkipReason>,
    failed: Vec<(String, String)>,
}

impl McpManager {
    pub async fn start(
        configs: BTreeMap<String, McpServerConfig>,
        timeout_ms: u64,
        api_key_env: Option<&str>,
    ) -> Self {
        let timeout_ms = if timeout_ms == 0 { 30_000 } else { timeout_ms };

        let mut join = Vec::new();
        let mut skipped = Vec::new();

        let mut valid_configs = BTreeMap::new();
        for (name, cfg) in configs {
            let expanded_cfg = match cfg.expand_env() {
                Some(cfg) => cfg,
                None => {
                    skipped.push(SkipReason {
                        server_name: name.clone(),
                        reason: "environment_variable_expansion_failed".to_string(),
                    });
                    continue;
                }
            };

            if let Some(reason) = validate(&expanded_cfg) {
                skipped.push(SkipReason {
                    server_name: name.clone(),
                    reason: reason.to_string(),
                });
                continue;
            }

            valid_configs.insert(name, expanded_cfg);
        }

        for (name, cfg) in valid_configs {
            // Owned per task: tokio::spawn needs 'static, and the borrow
            // cannot be shared across the spawned tasks.
            let api_key_env = api_key_env.map(str::to_string);
            // Keep the name beside the handle: on panic the task's return
            // value (which carries the name) is lost, so without this the
            // panicked server could not be recorded anywhere (#399).
            join.push((
                name.clone(),
                tokio::spawn(async move {
                    let result = start_one(&name, &cfg, timeout_ms, api_key_env.as_deref()).await;
                    (name, result)
                }),
            ));
        }

        let (statuses, tools, transports, failed, skipped) =
            Self::collect_starts(join, skipped).await;

        Self {
            statuses,
            tools,
            transports,
            skipped,
            failed,
        }
    }

    /// Await every per-server start task and record connected / failed outcomes.
    /// A task that panics is recorded as a failed server (same as a start error),
    /// so it still shows up in `status()` / `failures()` instead of disappearing
    /// from every report (#399).
    pub(crate) async fn collect_starts(
        join: Vec<(String, tokio::task::JoinHandle<StartOutcome>)>,
        mut skipped: Vec<SkipReason>,
    ) -> (
        Vec<(String, String)>,
        Vec<Arc<dyn Tool>>,
        Vec<Arc<Transport>>,
        Vec<(String, String)>,
        Vec<SkipReason>,
    ) {
        let mut statuses = Vec::new();
        let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
        let mut transports: Vec<Arc<Transport>> = Vec::new();
        let mut failed = Vec::new();
        // Exposed names are sanitised (#372): distinct servers/tools can
        // map to the same `mcp__...` name. Keep the first tool per name
        // and report the rest as skips so a call is never silently
        // routed to the wrong server.
        let mut seen: BTreeMap<String, (String, String)> = BTreeMap::new();

        for (name, handle) in join {
            match handle.await {
                Ok((_, Ok((transport, remote_tools)))) => {
                    for rt in remote_tools {
                        register_tool(
                            &mut tools,
                            &mut seen,
                            &mut skipped,
                            McpTool {
                                server: name.clone(),
                                remote_name: rt.name.clone(),
                                full_name: mcp_tool_name(&name, &rt.name),
                                description: rt.description.clone(),
                                schema: rt.schema.clone(),
                                transport: transport.clone(),
                            },
                        );
                    }
                    transports.push(transport);
                    statuses.push((name, "connected".to_string()));
                }
                Ok((_, Err(e))) => {
                    eprintln!("zen: MCP server '{}' failed: {}", name, e);
                    statuses.push((name.clone(), "failed".to_string()));
                    failed.push((name.clone(), e.to_string()));
                }
                Err(e) => {
                    let message = Self::panic_message(e);
                    eprintln!("zen: MCP server '{name}' task panicked: {message}");
                    statuses.push((name.clone(), "failed".to_string()));
                    failed.push((name, format!("task panicked: {message}")));
                }
            }
        }

        (statuses, tools, transports, failed, skipped)
    }

    /// Best-effort message from a panicked join handle's payload.
    fn panic_message(e: tokio::task::JoinError) -> String {
        if e.is_panic() {
            let payload = e.into_panic();
            if let Some(s) = payload.downcast_ref::<&str>() {
                return (*s).to_string();
            }
            if let Some(s) = payload.downcast_ref::<String>() {
                return s.clone();
            }
            return "unknown panic payload".to_string();
        }
        "task cancelled".to_string()
    }

    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.tools.clone()
    }

    pub fn status(&self) -> Vec<(String, String)> {
        self.statuses.clone()
    }

    pub fn errors(&self) -> Vec<SkipReason> {
        self.skipped.clone()
    }

    pub fn failures(&self) -> Vec<(String, String)> {
        self.failed.clone()
    }

    pub async fn shutdown(&self) {
        for t in &self.transports {
            t.kill();
        }
    }
}

pub(crate) fn validate(cfg: &McpServerConfig) -> Option<&'static str> {
    match cfg.kind.as_deref() {
        None if cfg.url.is_some() => Some("url_missing_type"),
        None if cfg.command.is_none() => Some("missing_command"),
        None => None,
        Some(k) if k.eq_ignore_ascii_case("stdio") => {
            cfg.command.is_none().then_some("missing_command")
        }
        Some(k) if k.eq_ignore_ascii_case("http") => cfg.url.is_none().then_some("missing_url"),
        Some(_) => Some("unknown_type"),
    }
}

async fn start_one(
    name: &str,
    cfg: &McpServerConfig,
    timeout_ms: u64,
    api_key_env: Option<&str>,
) -> anyhow::Result<(Arc<Transport>, Vec<RemoteTool>)> {
    let transport = Arc::new(Transport::from_config(name, cfg, timeout_ms, api_key_env)?);
    let handshake_transport = transport.clone();
    let result = tokio::time::timeout(
        std::time::Duration::from_millis(timeout_ms),
        handshake(&handshake_transport),
    )
    .await;
    match result {
        Ok(Ok(tools)) => Ok((transport, tools)),
        Ok(Err(e)) => {
            transport.kill();
            Err(e)
        }
        Err(_) => {
            transport.kill();
            Err(anyhow::anyhow!("timed out after {} ms", timeout_ms))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server_config(
        kind: Option<&str>,
        command: Option<&str>,
        url: Option<&str>,
    ) -> McpServerConfig {
        McpServerConfig {
            kind: kind.map(str::to_string),
            command: command.map(str::to_string),
            args: Vec::new(),
            env: BTreeMap::new(),
            url: url.map(str::to_string),
            headers: BTreeMap::new(),
        }
    }

    #[test]
    fn validate_typeless_server_without_command_is_missing_command() {
        // #399: pins the `None if cfg.command.is_none()` guard — without
        // it a typeless, command-less server would silently pass validation.
        assert_eq!(
            validate(&server_config(None, None, None)),
            Some("missing_command")
        );
    }

    #[test]
    fn validate_stdio_server_without_command_is_missing_command() {
        // #399: pins the `stdio` match guard — without it a stdio server
        // without a command would be reported as `unknown_type` instead.
        assert_eq!(
            validate(&server_config(Some("stdio"), None, None)),
            Some("missing_command")
        );
    }

    #[test]
    fn validate_stdio_match_is_case_insensitive() {
        assert_eq!(
            validate(&server_config(Some("STDIO"), None, None)),
            Some("missing_command")
        );
    }

    #[tokio::test]
    async fn shutdown_kills_transports() {
        // #399: `shutdown` must kill every transport — a later request
        // has to fail with the killed-transport error, not attempt a
        // fresh connect to the (already dead) `true` command.
        let cfg = server_config(Some("stdio"), Some("true"), None);
        let transport = Arc::new(Transport::from_config("fake", &cfg, 5_000, None).unwrap());
        let manager = McpManager {
            statuses: Vec::new(),
            tools: Vec::new(),
            transports: vec![transport.clone()],
            skipped: Vec::new(),
            failed: Vec::new(),
        };
        manager.shutdown().await;
        let err = transport
            .request("tools/list", json!({}))
            .await
            .expect_err("request after shutdown must fail");
        assert!(
            err.to_string().contains("was killed"),
            "request after shutdown should report the kill, got: {err}"
        );
        assert!(
            err.to_string().contains("fake"),
            "killed error should name the server, got: {err}"
        );
    }
}
