//! End-to-end smoke of the MCP stdio path: spawn a server, initialize,
//! list tools, then call one twice (ok + error path).
//!
//! The fake server is written to a temp dir and needs `python3` on PATH, so
//! this is a manual smoke check, not a CI gate:
//!
//! ```text
//! cargo run -p zen-mcp --example smoke_stdio
//! ```

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::json;
use zen_core::{Tool, ToolContext};
use zen_mcp::{McpManager, McpServerConfig};

const FAKE_SERVER: &str = r#"
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method, mid = msg.get("method"), msg.get("id")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "serverInfo": {"name": "smoke", "version": "1"}}})
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": [
            {"name": "echo", "description": "echoes input",
             "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}},
            {"name": "boom", "description": "always fails",
             "inputSchema": {"type": "object"}}]}})
    elif method == "tools/call":
        name = msg.get("params", {}).get("name")
        args = msg.get("params", {}).get("arguments", {})
        if name == "echo":
            send({"jsonrpc": "2.0", "id": mid, "result": {"content": [
                {"type": "text", "text": "echo: " + str(args.get("text"))}]}})
        elif name == "boom":
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "isError": True, "content": [{"type": "text", "text": "boom happened"}]}})
        else:
            send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "no such tool"}})
"#;

fn find_tool(tools: &[Arc<dyn Tool>], name: &str) -> Arc<dyn Tool> {
    tools
        .iter()
        .find(|t| t.name() == name)
        .unwrap_or_else(|| panic!("tool {name} missing"))
        .clone()
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join("zen-mcp-smoke");
    std::fs::create_dir_all(&dir)?;
    let script = dir.join("fake_mcp.py");
    std::fs::write(&script, FAKE_SERVER)?;

    let config = McpServerConfig {
        kind: None,
        command: Some("python3".to_string()),
        args: vec![script.to_string_lossy().into_owned()],
        env: BTreeMap::new(),
        url: None,
        headers: BTreeMap::new(),
    };
    let mut configs = BTreeMap::new();
    configs.insert("smoke".to_string(), config);

    let manager = McpManager::start(configs, 10_000, None).await;
    println!("status = {:?}", manager.status());
    let tools = manager.tools();
    let mut names: Vec<String> = tools.iter().map(|t| t.name().to_string()).collect();
    names.sort();
    println!("tools  = {names:?}");

    let ctx = ToolContext::new(dir.clone(), "smoke-session");
    let echo = find_tool(&tools, "mcp__smoke__echo");
    let out = echo.call(json!({"text": "hi"}), &ctx).await;
    println!(
        "echo   = is_error={} content={:?}",
        out.is_error, out.content
    );

    let boom = find_tool(&tools, "mcp__smoke__boom");
    let out = boom.call(json!({}), &ctx).await;
    println!(
        "boom   = is_error={} content={:?}",
        out.is_error, out.content
    );

    manager.shutdown().await;
    println!("shutdown ok");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
