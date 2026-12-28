use crate::cli::{Cli, OutputFormat};
use crate::commands;
use crate::output::{Buffered, StreamJsonSink, StreamJsonSinkParams, print_result};
use crate::settings::ResolvedConfig;
use anyhow::Result;
use std::path::Path;
use std::sync::Arc;
use zen_core::lock_recovery::lock_or_recover;
use zen_core::{
    AgentEvent, EventSink, HookRunner, NoHooks, PermissionChecker, PermissionDenial,
    PermissionMode, Prompter, RunResult, Tool, ToolContext, ToolRegistry,
};

pub struct AgentAssembly {
    pub registry: ToolRegistry,
    pub permissions: Arc<dyn PermissionChecker>,
    pub hooks: Arc<dyn HookRunner>,
    pub mcp_status: Vec<(String, String)>,

    pub mcp_errors: Vec<(String, String)>,
    pub slash_commands: Vec<String>,
    pub skills: Vec<zen_core::SkillInfo>,

    pub agent_system_prompt: Option<String>,

    pub subagent_sink: Arc<ForwardSink>,

    pub recorder: Option<Arc<crate::eventlog::Recorder>>,

    /// Post-edit LSP diagnostics provider (P0 #4). Some only when
    /// settings `lsp.diagnosticsAfterEdit` enables the feedback loop;
    /// None keeps the agent loop at zero overhead.
    pub diagnostics_provider: Option<Arc<dyn zen_core::DiagnosticsProvider>>,
}

#[derive(Default)]
pub struct ForwardSink {
    target: std::sync::Mutex<Option<Arc<dyn EventSink>>>,
}

impl ForwardSink {
    pub fn set(&self, sink: Arc<dyn EventSink>) {
        *lock_or_recover(&self.target, "event sink target") = Some(sink);
    }
}

impl EventSink for ForwardSink {
    fn emit(&self, ev: AgentEvent) {
        let target = lock_or_recover(&self.target, "event sink target").clone();
        if let Some(t) = target {
            t.emit(ev);
        }
    }
}

pub fn core_mode(m: crate::cli::PermissionMode) -> PermissionMode {
    match m {
        crate::cli::PermissionMode::Default => PermissionMode::Default,
        crate::cli::PermissionMode::AcceptEdits => PermissionMode::AcceptEdits,
        crate::cli::PermissionMode::Plan => PermissionMode::Plan,
        crate::cli::PermissionMode::BypassPermissions => PermissionMode::BypassPermissions,
        crate::cli::PermissionMode::DontAsk => PermissionMode::DontAsk,
        crate::cli::PermissionMode::AskAll => PermissionMode::AskAll,
    }
}

pub struct ReplPrompter;

impl Prompter for ReplPrompter {
    fn ask_permission(&self, tool_name: &str, input: &serde_json::Value) -> zen_core::PromptAnswer {
        use std::io::Write;
        // Browser agent (spec section 4.7): the prompt names the tool,
        // selector, host, and action, and never prints the raw input,
        // which for `browser_type` would leak typed text (including
        // passwords) to the terminal.
        let detail = zen_tools::browser_permission_hint(tool_name, input)
            .unwrap_or_else(|| format!("{input}"));
        eprint!("Allow {tool_name} {detail}? [y]es / [a]lways / [n]o: ");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_err() {
            return zen_core::PromptAnswer::No;
        }
        match line.trim().to_lowercase().as_str() {
            "y" | "yes" => zen_core::PromptAnswer::Yes,
            "a" | "always" => {
                let rules = zen_tools::suggested_rules(tool_name, input);
                let rule = if rules.is_empty() {
                    tool_name.to_string()
                } else {
                    rules.join("\n")
                };
                zen_core::PromptAnswer::Always(rule)
            }
            _ => zen_core::PromptAnswer::No,
        }
    }
}

/// Flightdeck Phase 2 composite prompter: while the flightdeck
/// viewer is open it owns the approval question (D4); otherwise the
/// question goes to the terminal exactly as before.
pub struct GatePrompter {
    flightdeck: Arc<zen_flightdeck::FlightdeckPrompter>,
    bridge: Arc<zen_flightdeck::GateBridge>,
}

impl GatePrompter {
    pub fn new(bridge: Arc<zen_flightdeck::GateBridge>) -> Self {
        let suggester: zen_flightdeck::RuleSuggester =
            Arc::new(|tool_name: &str, input: &serde_json::Value| {
                zen_tools::suggested_rules(tool_name, input)
            });
        Self {
            flightdeck: Arc::new(zen_flightdeck::FlightdeckPrompter::new(
                bridge.clone(),
                suggester,
            )),
            bridge,
        }
    }
}

#[async_trait::async_trait]
impl zen_core::AsyncPrompter for GatePrompter {
    async fn ask_permission(
        &self,
        tool_name: &str,
        input: &serde_json::Value,
        tool_call_id: &str,
        read_only: bool,
    ) -> zen_core::PromptAnswer {
        if self.bridge.viewer_open() {
            return self
                .flightdeck
                .ask_permission(tool_name, input, tool_call_id, read_only)
                .await;
        }
        // Terminal fallback: the sync REPL prompter, run off the
        // async runtime so its stdin read cannot stall other tasks.
        let tool_name = tool_name.to_string();
        let input = input.clone();
        tokio::task::spawn_blocking(move || ReplPrompter.ask_permission(&tool_name, &input))
            .await
            .unwrap_or(zen_core::PromptAnswer::No)
    }
}

pub fn select_builtin_tools(
    spec: Option<&str>,
    all: Vec<Arc<dyn Tool>>,
) -> Result<Vec<Arc<dyn Tool>>> {
    let list = match spec {
        None | Some("default") => return Ok(all),
        Some("") => return Ok(vec![]),
        Some(list) => list,
    };
    let entries: Vec<&str> = list
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let deltas = entries
        .iter()
        .filter(|e| e.starts_with('+') || e.starts_with('-'))
        .count();
    if deltas == 0 {
        // Issue #283: a plain-list name that matches nothing must fail
        // like the delta form does, instead of silently dropping the
        // entry and running with fewer tools than requested.
        let names: Vec<&str> = all.iter().map(|t| t.name()).collect();
        for want in &entries {
            if !names.iter().any(|n| n.eq_ignore_ascii_case(want)) {
                anyhow::bail!(
                    "--tools: unknown built-in tool '{want}' (available: {})",
                    names.join(", ")
                );
            }
        }
        return Ok(all
            .into_iter()
            .filter(|t| entries.iter().any(|a| a.eq_ignore_ascii_case(t.name())))
            .collect());
    }
    if deltas != entries.len() {
        anyhow::bail!("--tools: cannot mix plain names with +name/-name entries: {list}");
    }
    let mut keep: Vec<bool> = vec![true; all.len()];
    for e in &entries {
        let (add, name) = (e.starts_with('+'), &e[1..]);
        let Some(i) = all.iter().position(|t| t.name().eq_ignore_ascii_case(name)) else {
            anyhow::bail!("--tools: unknown built-in tool '{name}'");
        };
        keep[i] = add;
    }
    Ok(all
        .into_iter()
        .zip(keep)
        .filter(|(_, k)| *k)
        .map(|(t, _)| t)
        .collect())
}

pub async fn assemble(
    cli: &Cli,
    cwd: &Path,
    home: Option<&Path>,
    cfg: &ResolvedConfig,
    session_id: &str,
    transcript_path: Option<&Path>,
) -> Result<AgentAssembly> {
    let recorder = transcript_path.map(|p| crate::eventlog::Recorder::new(p.to_path_buf()));

    let mut registry = ToolRegistry::new();
    let all_builtins = zen_tools::builtin_tools();
    let selected = select_builtin_tools(cli.tools.as_deref(), all_builtins)?;
    for t in selected {
        registry.register(t);
    }

    if registry.get("Bash").is_some() {
        for t in zen_tools::job_tools() {
            registry.register(t);
        }
    }

    let mut mcp_status: Vec<(String, String)> = vec![];
    let mut mcp_errors: Vec<(String, String)> = vec![];
    let mut skills: Vec<zen_core::SkillInfo> = vec![];

    let skill_gate = Arc::new(crate::skills::SkillPermissionGate::new(build_permissions(
        cwd, cfg, cli,
    )));
    if !cli.bare {
        let (found, skipped) =
            zen_ext::discover_skills_with_warnings(cwd, home, cfg.folder_trusted);
        for s in &skipped {
            eprintln!("warning: {}", s.message());
        }
        skills = found;
        if cli.tools.as_deref() != Some("") {
            let installed = home
                .map(crate::skills::load_enabled_skills)
                .unwrap_or_default();
            registry.register(Arc::new(crate::skills::GatedSkillTool::new(
                zen_ext::SkillTool::new(skills.clone()),
                skill_gate.clone(),
                installed,
            )));
        }
    }

    if !cli.bare || !cli.mcp_config.is_empty() {
        let mcp_configs = match zen_mcp::load_mcp_configs_scoped(
            cwd,
            home,
            &cli.mcp_config,
            cli.strict_mcp_config || cli.bare,
            cfg.folder_trusted,
        ) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("warning: MCP config ignored: {}", e);
                Default::default()
            }
        };
        let timeout_ms = std::env::var("MCP_TIMEOUT")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(30_000);
        let manager =
            zen_mcp::McpManager::start(mcp_configs, timeout_ms, cfg.api_key_env.as_deref()).await;
        mcp_status = manager.status();
        mcp_errors = manager
            .errors()
            .into_iter()
            .map(|e| (e.server_name, e.reason))
            .collect();

        {
            use std::io::IsTerminal;
            if std::io::stderr().is_terminal() {
                for (name, reason) in &mcp_errors {
                    eprintln!("warning: MCP server '{}' skipped: {}", name, reason);
                }
            }
        }
        for t in manager.tools() {
            registry.register(t);
        }
    }

    let allowed_bare: Vec<String> = split_rule_names(&cli.allowed_tools)
        .into_iter()
        .filter(|r| !r.contains('('))
        .collect();
    if !allowed_bare.is_empty() {
        let kept: Vec<String> = registry
            .names()
            .into_iter()
            .filter(|n| allowed_bare.iter().any(|a| a.eq_ignore_ascii_case(n)))
            .collect();
        registry = registry.filtered(&kept);
    }

    let mut deny_rules = cfg.permissions.deny.clone();
    deny_rules.extend(split_rule_names(&cli.disallowed_tools));
    let tool_denied = |name: &str| {
        deny_rules
            .iter()
            .any(|r| zen_tools::rule_removes_tool(r, name))
    };
    let kept: Vec<String> = registry
        .names()
        .into_iter()
        .filter(|n| !tool_denied(n))
        .collect();
    registry = registry.filtered(&kept);

    let mut agent_system_prompt: Option<String> = None;

    let agents = if cli.tools.as_deref() == Some("") || (cli.bare && cli.agents.is_none()) {
        Vec::new()
    } else if cli.bare {
        zen_mcp::load_cli_agents(cli.agents.as_deref())?
    } else {
        zen_mcp::load_agents(cwd, home, cli.agents.as_deref())?
    };
    if let Some(name) = &cli.agent
        && let Some(def) = agents.iter().find(|d| d.name == *name)
    {
        agent_system_prompt = Some(def.system_prompt.clone());
        if let Some(tools) = &def.tools {
            let kept: Vec<String> = registry
                .names()
                .into_iter()
                .filter(|n| tools.iter().any(|t| t.eq_ignore_ascii_case(n)))
                .collect();
            registry = registry.filtered(&kept);
        }
    }

    let mut assembly_permissions: Arc<dyn PermissionChecker> = build_permissions(cwd, cfg, cli);
    let hooks = build_hooks(cli, cfg, session_id, transcript_path, cwd);
    let _ = &assembly_permissions;

    // Build the LSP diagnostics provider BEFORE the subagent executor block:
    // each executor snapshots its base config at construction, so a provider
    // built afterwards would never reach subagents (F1). The manager is
    // shared with the LSP tools registered below; `new` starts no servers.
    let lsp_manager = Arc::new(zen_mcp::LspManager::new());
    let diagnostics_provider: Option<Arc<dyn zen_core::DiagnosticsProvider>> =
        if cli.tools.as_deref() != Some("") {
            lsp_diagnostics_provider(cfg.lsp.as_ref(), &lsp_manager)
        } else {
            None
        };

    let subagent_sink = Arc::new(ForwardSink::default());
    if !agents.is_empty() && cli.tools.as_deref() != Some("") && !tool_denied("Task") {
        let fwd: Arc<dyn EventSink> = subagent_sink.clone();
        let make_executor = |tools: ToolRegistry| {
            let mut base = base_agent_config(cfg, cli, "");
            // Subagents inherit the parent session's diagnostics provider
            // (None when the feedback loop is off - the default).
            base.diagnostics_provider = diagnostics_provider.clone();
            zen_agent::SubAgentExecutor::new(
                crate::eventlog::wrap(cfg.gated_llm_client(fwd.clone(), home), recorder.as_ref()),
                tools,
                Arc::new(skill_gate.shared(assembly_permissions.clone())),
                hooks.clone(),
                fwd.clone(),
                ToolContext::new(cwd.to_path_buf(), session_id.to_string()),
                base,
            )
        };
        let executor = make_executor(registry.clone());
        registry.register(Arc::new(zen_mcp::TaskTool::new(
            agents.clone(),
            Arc::new(executor),
        )));

        if !tool_denied("delegate") {
            // delegate (phase 1 design §4.3) nests at most 2 levels; Task keeps
            // its existing 1-level limit. The executor snapshots the registry
            // its children inherit, so register the tool first and then build
            // a second executor from the final registry: otherwise a depth-1
            // child would not see `delegate` and could never spawn depth 2.
            // The first registration is replaced by the second (register
            // keeps one tool per name).
            let mut executor = make_executor(registry.clone());
            executor.set_max_depth(zen_mcp::MAX_DELEGATE_DEPTH);
            registry.register(Arc::new(zen_mcp::DelegateTool::new(
                agents.clone(),
                Arc::new(executor),
            )));
            let mut executor = make_executor(registry.clone());
            executor.set_max_depth(zen_mcp::MAX_DELEGATE_DEPTH);
            registry.register(Arc::new(zen_mcp::DelegateTool::new(
                agents,
                Arc::new(executor),
            )));
        }

        assembly_permissions = Arc::new(skill_gate.shared(build_permissions(cwd, cfg, cli)));
    }

    if cli.tools.as_deref() != Some("") {
        let lsp_tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(zen_mcp::GotoDefinitionTool::new(lsp_manager.clone())),
            Arc::new(zen_mcp::HoverTool::new(lsp_manager.clone())),
            Arc::new(zen_mcp::FindReferencesTool::new(lsp_manager.clone())),
            Arc::new(zen_mcp::DiagnosticsTool::new(lsp_manager.clone())),
        ];
        for tool in lsp_tools {
            let name = tool.name();
            let allowed = allowed_bare.is_empty()
                || allowed_bare.iter().any(|a| a.eq_ignore_ascii_case(name));
            if allowed && !tool_denied(name) && lsp_tool_allowed(cli.tools.as_deref(), name) {
                registry.register(tool);
            }
        }
    }

    let slash_commands: Vec<String> = commands::BUILTIN_COMMANDS
        .iter()
        .map(|s| s.to_string())
        .collect();

    Ok(AgentAssembly {
        registry,
        permissions: assembly_permissions,
        hooks,
        mcp_status,
        mcp_errors,
        slash_commands,
        skills,
        agent_system_prompt,
        subagent_sink,
        recorder,
        diagnostics_provider,
    })
}

/// A `SubAgentRunner` that can never run anything. It exists only so the
/// `Task`/`delegate` tool instances can be built for documentation:
/// `tool_help` reads their definitions but never calls them.
struct DocsRunner;

#[async_trait::async_trait]
impl zen_core::SubAgentRunner for DocsRunner {
    async fn run_subagent(
        &self,
        _def: &zen_core::AgentDefinition,
        _prompt: &str,
        _parent_tool_use_id: &str,
        _parent_depth: usize,
        _abort: &zen_core::AbortHandle,
    ) -> anyhow::Result<String> {
        anyhow::bail!("DocsRunner cannot run sub-agents; it only documents the Task/delegate tools")
    }
}

/// The full tool set a headless agent run can expose, built without any
/// I/O: no MCP startup, no skill discovery, no agent loading, no
/// permission filtering. `tool_help` documents from this set, so the help
/// text can never drift from the agent's real tool list (issue #251):
/// the 16 builtins (incl. the 6 browser tools), the 2 job tools, Skill,
/// Task, delegate and the 4 LSP tools.
///
/// The instances are documentation-only: `Task`/`delegate` carry a
/// runner that can never run (see `DocsRunner`), `Skill` carries no
/// discovered skills, and the LSP tools share a manager that starts no
/// servers. Their definitions (name, description, parameters) are the
/// same as the live ones, except the Task/delegate schema lists no
/// sub-agents (the agent lists the loaded ones there).
pub fn documentable_tools() -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    for t in zen_tools::builtin_tools() {
        registry.register(t);
    }
    for t in zen_tools::job_tools() {
        registry.register(t);
    }
    registry.register(Arc::new(zen_ext::SkillTool::new(vec![])));
    let docs_runner: Arc<dyn zen_core::SubAgentRunner> = Arc::new(DocsRunner);
    registry.register(Arc::new(zen_mcp::TaskTool::new(
        vec![],
        docs_runner.clone(),
    )));
    registry.register(Arc::new(zen_mcp::DelegateTool::new(vec![], docs_runner)));
    let lsp_manager = Arc::new(zen_mcp::LspManager::new());
    let lsp_tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(zen_mcp::GotoDefinitionTool::new(lsp_manager.clone())),
        Arc::new(zen_mcp::HoverTool::new(lsp_manager.clone())),
        Arc::new(zen_mcp::FindReferencesTool::new(lsp_manager.clone())),
        Arc::new(zen_mcp::DiagnosticsTool::new(lsp_manager.clone())),
    ];
    for tool in lsp_tools {
        registry.register(tool);
    }
    registry
}

/// Why a tool needs live runtime state to do anything, if it does.
/// `tool_help` prints this so a documented tool is never mistaken for
/// one that works standalone.
pub fn tool_runtime_note(name: &str) -> Option<&'static str> {
    match name {
        "Task" | "delegate" => Some(
            "Requires configured sub-agents and a live sub-agent executor at runtime; this page documents the tool's interface only.",
        ),
        "goto_definition" | "hover" | "find_references" | "diagnostics" => Some(
            "Requires an active LSP provider at runtime; this page documents the tool's interface only.",
        ),
        _ => None,
    }
}

fn lsp_tool_allowed(spec: Option<&str>, name: &str) -> bool {
    let list = match spec {
        None | Some("default") => return true,
        Some(list) => list,
    };
    let entries: Vec<&str> = list
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if entries
        .iter()
        .any(|e| e.starts_with('+') || e.starts_with('-'))
    {
        return !entries
            .iter()
            .filter_map(|e| e.strip_prefix('-'))
            .any(|n| n.eq_ignore_ascii_case(name));
    }
    entries.iter().any(|e| e.eq_ignore_ascii_case(name))
}

/// Build the post-edit LSP diagnostics provider from the merged `lsp`
/// settings value. Returns None when the feedback loop is disabled
/// (`diagnosticsAfterEdit` absent or false - the default), so the agent
/// adds zero overhead. When enabled, applies the configured wait timing
/// (`diagnosticsTimeoutSecs`, default 3; `diagnosticsDebounceMs`,
/// default 150) to the shared manager.
pub(crate) fn lsp_diagnostics_provider(
    lsp: Option<&serde_json::Value>,
    manager: &Arc<zen_mcp::LspManager>,
) -> Option<Arc<dyn zen_core::DiagnosticsProvider>> {
    let lsp = lsp.filter(|v| v.is_object());
    let enabled = lsp
        .and_then(|v| v.get("diagnosticsAfterEdit"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !enabled {
        return None;
    }
    let timeout_secs = lsp
        .and_then(|v| v.get("diagnosticsTimeoutSecs"))
        .and_then(|v| v.as_u64())
        .unwrap_or(3)
        .max(1);
    let debounce_ms = lsp
        .and_then(|v| v.get("diagnosticsDebounceMs"))
        .and_then(|v| v.as_u64())
        .unwrap_or(150)
        .max(1);
    manager.set_diagnostics_timing(
        std::time::Duration::from_secs(timeout_secs),
        std::time::Duration::from_millis(debounce_ms),
    );
    Some(manager.clone() as Arc<dyn zen_core::DiagnosticsProvider>)
}

fn split_rule_names(rules: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for raw in rules {
        for part in raw.split(',') {
            let t = part.trim();
            if !t.is_empty() && !out.contains(&t.to_string()) {
                out.push(t.to_string());
            }
        }
    }
    out
}

fn build_permissions(cwd: &Path, cfg: &ResolvedConfig, cli: &Cli) -> Arc<dyn PermissionChecker> {
    build_permissions_with(cwd, cfg, cli, &[])
}

pub(crate) fn build_permissions_with(
    cwd: &Path,
    cfg: &ResolvedConfig,
    cli: &Cli,
    extra_allow: &[String],
) -> Arc<dyn PermissionChecker> {
    let mode = core_mode(cfg.permission_mode);
    // Bare mode ignores the project-local permission rules file: a bare
    // run must not pick up rules from the directory it happens to run in.
    let local_path = if cli.bare {
        None
    } else {
        Some(cwd.join(".zen").join("settings.local.json"))
    };
    let mut cli_allow: Vec<String> = split_rule_names(&cli.allowed_tools);
    cli_allow.extend(split_rule_names(extra_allow));
    let cli_deny: Vec<String> = split_rule_names(&cli.disallowed_tools);
    Arc::new(zen_tools::RulePermissions::new(
        mode,
        &cfg.permissions,
        cli_allow,
        cli_deny,
        local_path,
    ))
}

fn build_hooks(
    cli: &Cli,
    cfg: &ResolvedConfig,
    session_id: &str,
    transcript_path: Option<&Path>,
    cwd: &Path,
) -> Arc<dyn HookRunner> {
    // Bare mode runs no hooks: hooks execute configured commands, so a
    // bare run must not trigger project hooks from the current directory.
    if cli.bare {
        return Arc::new(NoHooks);
    }
    let has_hooks = cfg
        .hooks
        .as_object()
        .map(|o| !o.is_empty())
        .unwrap_or(false);
    if !has_hooks {
        return Arc::new(NoHooks);
    }
    Arc::new(
        zen_ext::CommandHooks::new(
            cfg.hooks.clone(),
            session_id,
            transcript_path
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            cwd.to_path_buf(),
            core_mode(cfg.permission_mode),
        )
        .with_env(cfg.env.clone())
        .with_api_key_env(cfg.api_key_env.clone()),
    )
}

pub fn resolve_tool_bundle(cli: &Cli, cfg: &ResolvedConfig) -> zen_agent::ToolBundle {
    if let Some(b) = cli.tool_bundle {
        return b;
    }
    if let Ok(s) = std::env::var("ZEN_TOOL_BUNDLE")
        && let Ok(b) = s.parse()
    {
        return b;
    }
    cfg.tool_bundle
}

pub fn resolve_auto_compact_threshold(
    flag: Option<&str>,
    setting: Option<&serde_json::Value>,
    context_window: u64,
) -> Option<u64> {
    let flag_value = flag.map(|v| match v {
        "auto" => serde_json::Value::Bool(true),
        "off" => serde_json::Value::Bool(false),
        n => serde_json::Value::from(n.parse::<u64>().unwrap_or(0)),
    });
    match flag_value.as_ref().or(setting) {
        Some(serde_json::Value::Bool(false)) => None,
        Some(serde_json::Value::Bool(true)) | None => Some(context_window * 80 / 100),
        // Issue #451: a threshold of 0 is degenerate - it would make
        // auto-compaction trigger immediately (or never terminate).
        // The CLI flag parser rejects 0 (parse_autocompact requires
        // v > 0), so treat 0 from settings (or a stray flag value)
        // as off, not as a live zero-token threshold.
        Some(serde_json::Value::Number(n)) => n.as_u64().filter(|v| *v > 0),
        _ => Some(context_window * 80 / 100),
    }
}

pub fn base_agent_config(
    cfg: &ResolvedConfig,
    cli: &Cli,
    system_prompt: &str,
) -> zen_agent::AgentConfig {
    let context_window = crate::models::effective_context_window(cfg.context_window, &cfg.model);
    let auto_compact_threshold = resolve_auto_compact_threshold(
        cli.autocompact.as_deref(),
        cfg.auto_compact.as_ref(),
        context_window,
    );
    let mut config = zen_agent::AgentConfig {
        model: cfg.model.clone(),
        fallback_models: cfg.fallback_models.clone(),

        system_prompt: zen_agent::plan::system_prompt_for_mode(
            system_prompt,
            core_mode(cfg.permission_mode),
        ),
        max_turns: cfg.max_turns.max(1),
        loop_stuck_k: cfg.loop_stuck_k,
        max_output_tokens: cli.max_output_tokens,
        permission_mode: core_mode(cfg.permission_mode),
        context_window,
        auto_compact_threshold,
        // keep_after_compact and depth are left to
        // AgentConfig::default (4 and 0): writing them out
        // generates equivalent delete-field mutants that
        // cargo-mutants 27.1.0 cannot exclude by name (its name
        // filters do not apply to struct-field deletion mutants
        // yet). base_agent_config_wires_every_field pins both
        // values, so a default change fails loudly.
        tool_timeouts: cfg.tool_timeouts.clone(),
        max_continuations: cfg.max_continuations,
        prune: zen_agent::prune::PruneConfig {
            enabled: !cli.no_prune,
            prune_after: cli
                .prune_after
                .unwrap_or(zen_agent::prune::DEFAULT_PRUNE_AFTER),
            max_result_tokens: cli
                .max_result_tokens
                .map(|n| n.max(1))
                .unwrap_or(zen_agent::prune::DEFAULT_MAX_RESULT_TOKENS),
            ..zen_agent::prune::PruneConfig::default()
        },
        tool_bundle: resolve_tool_bundle(cli, cfg),
        max_parallel_tool_calls: cfg.max_parallel_tool_calls,
        ..Default::default()
    };
    apply_verify_settings(&mut config, cfg, false);
    config.budget = crate::budget::resolve_budget(
        cli.max_budget_usd,
        cli.budget_warn_at,
        cfg.max_budget_usd,
        cfg.budget_warn_at,
    );
    // Viec 5: env-context deltas on for real runs (tests build their own
    // configs and keep the default off).
    config.env_context_deltas = true;
    config
}

pub fn apply_verify_settings(
    config: &mut zen_agent::AgentConfig,
    cfg: &ResolvedConfig,
    interactive: bool,
) {
    let v = cfg.verify.as_ref().filter(|v| v.is_object());
    let enabled = v.and_then(|v| v.get("enabled")).and_then(|e| e.as_bool());
    if enabled == Some(false) {
        config.verify_reminder = false;
        config.verify_command = None;
        config.verify_after_edit = None;
        return;
    }

    config.verify_after_edit = match v.and_then(|v| v.get("afterEdit")) {
        Some(serde_json::Value::Bool(true)) => {
            v.and_then(|v| v.get("command")).and_then(|c| c.as_str())
        }
        Some(serde_json::Value::String(c)) => Some(c.as_str()),
        _ => None,
    }
    .map(str::trim)
    .filter(|c| !c.is_empty())
    .map(String::from);
    if let Some(t) = v
        .and_then(|v| v.get("afterEditTimeoutSecs"))
        .and_then(|t| t.as_u64())
    {
        config.verify_after_edit_timeout_secs = t.max(1);
    }
    config.verify_reminder = interactive || v.is_some();
    config.verify_command = v
        .and_then(|v| v.get("command"))
        .and_then(|c| c.as_str())
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(String::from);
    if let Some(t) = v
        .and_then(|v| v.get("timeoutSecs"))
        .and_then(|t| t.as_u64())
    {
        config.verify_timeout_secs = t.max(1);
    }
}

pub fn tool_context_public(
    cwd: &Path,
    cfg: &ResolvedConfig,
    cli: &Cli,
    session_id: &str,
) -> ToolContext {
    tool_context(cwd, cfg, cli, session_id)
}

fn tool_context(cwd: &Path, cfg: &ResolvedConfig, cli: &Cli, session_id: &str) -> ToolContext {
    let mut ctx = ToolContext::new(cwd.to_path_buf(), session_id.to_string());
    ctx.env = cfg.env.clone();
    ctx.api_key_env = cfg.api_key_env.clone();
    ctx.allow_private_network = cfg.allow_private_network;
    let mut extra: Vec<std::path::PathBuf> = cli.add_dir.clone();
    for d in &cfg.permissions.additional_directories {
        extra.push(std::path::PathBuf::from(d));
    }
    ctx.extra_dirs = extra;
    // Phase 2 #12: the resolved sandbox mode travels with the tool
    // context so the Bash tool and background jobs can enforce it.
    ctx.sandbox_mode = cfg.sandbox_mode;
    ctx
}

/// Parameters shared by the headless run entry points (`run_agent_headless`,
/// `run_agent_with_result`, `run_plan_flow`): one struct instead of nine
/// positional arguments (clippy::too_many_arguments). Every field is a
/// reference, so the struct is `Copy` and a caller overrides only the
/// fields it changes (`AgentRunArgs { cli: &plan_cli, ..args }`).
#[derive(Clone, Copy)]
pub struct AgentRunArgs<'a> {
    pub cli: &'a Cli,
    pub cwd: &'a Path,
    pub home: Option<&'a Path>,
    pub cfg: &'a ResolvedConfig,
    pub system_prompt: &'a str,
    pub prompt: &'a str,
    pub session_id: &'a str,
    pub transcript_path: Option<&'a Path>,
    pub history_from: Option<&'a Path>,
}

pub async fn run_agent_headless(args: AgentRunArgs<'_>) -> Result<i32> {
    let (code, result) = run_agent_with_result(args).await?;
    // Core-perfect phase 1 (A3): surface the next step for a provider
    // failure on stderr only — stdout (the JSON/text result contract)
    // is untouched.
    if result.is_error
        && let Some(hint) = crate::provider_error_hint(&result.result)
    {
        eprintln!("  hint: {hint}");
    }
    // Core-perfect phase 2 (A6): a turn that ends "ok" while every
    // mutating tool was denied for lack of a prompter did no work -
    // it must not exit 0 with a "couldn't do it" answer. Say so on
    // stderr (stdout keeps the result contract) and point at the flag
    // that allows it.
    let mut code = code;
    if code == crate::exit_code::OK && !result.permission_denials.is_empty() {
        let tools = result
            .permission_denials
            .iter()
            .map(|d| d.tool_name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        eprintln!(
            "  hint: permission denied for {tools} in non-interactive mode; nothing was changed. Re-run with --permission-mode bypassPermissions or add an allow rule."
        );
        code = crate::exit_code::GENERAL;
    }
    Ok(code)
}

/// Resolve a parsed builtin slash command to the prompt it expands to.
/// Returns `Some(prompt)` for `review` and `init`, `None` for any other
/// builtin (the caller keeps the raw prompt) and for non-builtin input.
/// Kept as a small pure helper so the dispatch is unit-testable without
/// running the whole agent (issue #395: the `/init` guard needs a test
/// that fails when the guard is dropped).
fn builtin_prompt(cwd: &Path, builtin: &Option<(String, String)>) -> Option<String> {
    match builtin {
        Some((name, args)) if name == "review" => Some(commands::review_prompt(args)),
        Some((name, _)) if name == "init" => {
            let candidates = zen_ext::detect_import_candidates_with_root(cwd, cwd);
            Some(if candidates.is_empty() {
                commands::init_prompt()
            } else {
                commands::init_prompt_with_imports(&candidates)
            })
        }
        _ => None,
    }
}

/// The model a slash command pins for this run, if it names a real
/// catalog id: an empty pin and "inherit" pin nothing, so the run
/// keeps the startup model (and its explicit base URL).
fn slash_pin_model(slash_cmd: &Option<zen_ext::SlashCommand>) -> Option<String> {
    slash_cmd
        .as_ref()
        .and_then(|c| c.model.clone())
        .filter(|m| !m.is_empty() && m != "inherit")
}

pub(crate) async fn run_agent_with_result(args: AgentRunArgs<'_>) -> Result<(i32, RunResult)> {
    let AgentRunArgs {
        cli,
        cwd,
        home,
        cfg,
        system_prompt,
        prompt,
        session_id,
        transcript_path,
        history_from,
    } = args;
    let resume = history_from.is_some();

    let mut signals = SignalWatch::install();

    let builtin = commands::parse_builtin(prompt);
    if let Some((name, _)) = &builtin
        && !commands::HEADLESS_BUILTINS.contains(&name.as_str())
    {
        let buf = Buffered::new();
        let text = format!(
            "/{} isn't available in -p mode (interactive sessions only).",
            name
        );
        let result = local_result(session_id, &cfg.model, Default::default(), text, true, 0);
        print_result(&result, &cli.effective_output_format(), &buf, false);
        if !cli.quiet {
            print!("{}", buf.text());
        }
        if !cli.quiet && !cli.raw && cli.effective_output_format() == OutputFormat::Text {
            println!();
        }
        return Ok((1, result));
    }

    // --json-schema (issue #252): load the schema before any model call,
    // so a bad path or invalid schema fails fast (exit 4, VALIDATION)
    // instead of spending a full model call first. Only in JSON output
    // mode: in other modes the flag is ignored with a warning, as before.
    let schema: Option<serde_json::Value> = match &cli.json_schema {
        Some(path) if cli.effective_output_format() == OutputFormat::Json => {
            match crate::output::load_json_schema(path) {
                Ok(schema) => Some(schema),
                Err(msg) => {
                    let text = format!("--json-schema {}: {}", path.display(), msg);
                    let mut result = local_result(
                        session_id,
                        &cfg.model,
                        Default::default(),
                        text.clone(),
                        true,
                        0,
                    );
                    result.schema_error = Some(msg.clone());
                    let buf = Buffered::new();
                    print_result(&result, &cli.effective_output_format(), &buf, false);
                    if !cli.quiet {
                        print!("{}", buf.text());
                    }
                    // Stdout (the machine-readable result) goes first,
                    // then the human-facing line on stderr, naming the
                    // flag and the path (issue #252).
                    eprintln!("JSON schema validation failed: {}", text);
                    return Ok((crate::exit_code::VALIDATION, result));
                }
            }
        }
        _ => None,
    };

    let (prompt, slash_cmd) = match builtin_prompt(cwd, &builtin) {
        Some(p) => (p, None),
        None => match &builtin {
            Some(_) => (prompt.to_string(), None),
            None => expand_slash_prompt_cmd(cli, cwd, home, prompt, cfg, session_id)?,
        },
    };

    let pinned_model = slash_pin_model(&slash_cmd);
    let raw_model = pinned_model.clone().unwrap_or_else(|| cfg.model.clone());
    // A slash command can pin a catalog id the routed cfg never
    // carried; route the run to that model's provider (base URL +
    // key), as /model does, so the pin is not sent to the wrong
    // gateway (HTTP 400, PR #71 class). Only a real pin routes:
    // the startup model keeps its explicit base URL.
    let mut routed_cfg = cfg.clone();
    if let Some(pin) = &pinned_model
        && let Some(entry) = crate::models::catalog_entry(pin)
    {
        crate::settings::route_to_catalog_entry(&mut routed_cfg, entry, &cfg.api_key)?;
    }
    let effective_model = crate::models::gateway_model_id(&raw_model).to_string();
    // The routed config governs the rest of the run: the client is
    // built from it in assemble, and the pin's provider is the one
    // that serves this run.
    let cfg = &routed_cfg;

    let assembly = assemble(cli, cwd, home, cfg, session_id, transcript_path).await?;

    let buf = Arc::new(
        if cli.effective_output_format() == OutputFormat::StreamJson {
            Buffered::stdout()
        } else {
            Buffered::new()
        },
    );
    let mut stream_sink: Option<Arc<StreamJsonSink>> = None;
    let sink: Arc<dyn EventSink> = match cli.effective_output_format() {
        OutputFormat::StreamJson => {
            let s = Arc::new(StreamJsonSink::with_partial(
                StreamJsonSinkParams {
                    buf: buf.clone(),
                    session_id: session_id.to_string(),
                    cwd: cwd.display().to_string(),
                    model: effective_model.clone(),
                    tools: assembly.registry.names(),
                    mcp_servers: assembly.mcp_status.clone(),
                    permission_mode: cfg.permission_mode.to_string(),
                    slash_commands: assembly.slash_commands.clone(),
                },
                cli.include_partial_messages,
            ));
            s.set_mcp_errors(assembly.mcp_errors.clone());
            s.set_folder_trusted(cfg.folder_trusted);
            s.init_now();
            stream_sink = Some(s.clone());
            s
        }
        _ => Arc::new(zen_core::NullSink),
    };
    assembly.subagent_sink.set(sink.clone());

    let llm = crate::eventlog::wrap(
        cfg.gated_llm_client(sink.clone(), home),
        assembly.recorder.as_ref(),
    );

    let mut config = base_agent_config(cfg, cli, system_prompt);
    config.model = effective_model.clone();
    config.diagnostics_provider = assembly.diagnostics_provider.clone();

    let base_prompt = match &assembly.agent_system_prompt {
        Some(body) => format!(
            "{}\n\n{}",
            body,
            zen_agent::prompt::environment_block(&crate::system_prompt::environment_info(cwd))
        ),
        None => system_prompt.to_string(),
    };
    config.system_prompt =
        zen_agent::plan::system_prompt_for_mode(&base_prompt, config.permission_mode);

    let mut ctx = tool_context(cwd, cfg, cli, session_id);
    ctx.session_dir = transcript_path.map(crate::session::session_scratch_dir);

    let permissions = match slash_cmd.as_ref().filter(|c| !c.allowed_tools.is_empty()) {
        Some(c) => build_permissions_with(cwd, cfg, cli, &c.allowed_tools),
        None => assembly.permissions.clone(),
    };

    let mut agent = zen_agent::Agent::new(
        llm,
        assembly.registry.clone(),
        permissions,
        None,
        assembly.hooks.clone(),
        sink.clone(),
        ctx,
        config,
    );
    agent.journal = assembly
        .recorder
        .clone()
        .map(|r| r as Arc<dyn zen_core::ToolJournal>);

    let mut writer = transcript_path
        .map(|p| crate::session::TranscriptWriter::new(p.to_path_buf(), session_id, cwd));
    if let Some(src) = history_from {
        let (committed, history) = crate::eventlog::resume_history(src)?;
        if !history.is_empty() {
            if let Some(w) = writer.as_mut() {
                if transcript_path != Some(src) {
                    w.persist_turn(&[], &history)?;
                } else if history != committed {
                    w.persist_turn(&committed, &history)?;
                }
            }
            agent.set_messages(history);
        }

        agent.usage = crate::session::load_usage(src);
        if transcript_path != Some(src)
            && let Some(p) = transcript_path
            && agent.usage != zen_core::UsageStats::default()
        {
            crate::session::append_usage(p, session_id, &agent.usage)?;
        }
    }
    // Cross-session recall (Phase 2 #13): --recall loads the compacted
    // summaries of prior sessions in this directory ahead of the resumed
    // history (if any). Summaries only, capped at 50 KB, redacted; the
    // current session is excluded.
    if let (Some(n), Some(h)) = (cli.recall, home) {
        let summaries = crate::recall::recall_summaries(h, cwd, n, Some(session_id));
        if let Some(block) = crate::recall::recall_block(&summaries) {
            let mut msgs = vec![zen_core::ChatMessage::user(block)];
            msgs.extend(agent.messages().iter().cloned());
            agent.set_messages(msgs);
        }
    }
    let usage_before = agent.total_usage();

    let mut local_failed = false;
    if let Some((name, args)) = &builtin {
        let local = match name.as_str() {
            "model" if args.is_empty() => Some(format!("Current model: {}", agent.config.model)),
            "model" => {
                // Route, switch and persist like the REPL's /model.
                // Before this fix the handler only renamed
                // agent.config.model and printed success: the id was
                // never routed, nothing was saved, and the next run
                // started on the old model (bug hunt B P2-6).
                let save = |model: &str, base_url: &str| -> String {
                    match crate::repl::save_model_choice(cwd, false, model, base_url) {
                        Ok(path) => {
                            format!("Set model to {model} (saved to {})", path.display())
                        }
                        Err(e) => {
                            format!("Set model to {model} (could not save model choice: {e})")
                        }
                    }
                };
                if crate::models::is_auto_model(args) {
                    agent.config.model = "auto".to_string();
                    match crate::repl::save_model_choice(cwd, true, "auto", &cfg.base_url) {
                        Ok(path) => {
                            Some(format!("Set model to auto (saved to {})", path.display()))
                        }
                        Err(e) => Some(format!(
                            "Set model to auto (could not save model choice: {e})"
                        )),
                    }
                } else {
                    let mut routed = cfg.clone();
                    routed.model = args.to_string();
                    match crate::settings::route_catalog_model(&mut routed) {
                        Ok(true) => {
                            agent.config.model = routed.model.clone();
                            let model = routed.model.clone();
                            let base_url = routed.base_url.clone();
                            Some(save(&model, &base_url))
                        }
                        Ok(false) => {
                            agent.config.model = crate::models::gateway_model_id(args).to_string();
                            let model = agent.config.model.clone();
                            Some(save(&model, &cfg.base_url))
                        }
                        Err(e) => Some(format!("Could not set model to {args}: {e}")),
                    }
                }
            }
            "cost" => Some(commands::cost_report(
                &agent.total_usage(),
                &agent.config.model,
                &cfg.base_url,
            )),
            "mcp" => Some(commands::mcp_report(&assembly.mcp_status)),
            "context" => Some(commands::context_report(
                &agent.config.system_prompt,
                &zen_ext::memory_prompt_with_root_and_excludes(
                    cwd,
                    home,
                    cwd,
                    &cfg.zen_md_excludes,
                    cfg.folder_trusted,
                ),
                &agent.tools_for_request(),
                agent.messages(),
                agent.config.context_window,
                agent.last_prompt_tokens,
            )),
            "done" => {
                let checks = crate::doneguard::run_done_checks(
                    cwd,
                    &[],
                    &agent.ctx.env,
                    agent.ctx.api_key_env.as_deref(),
                    &zen_tools::sandbox::SandboxConfig::from_tool_context(&agent.ctx),
                )
                .await;
                let changed = crate::doneguard::changed_files(cwd);
                let yagni = crate::doneguard::yagni_scan(cwd);
                if checks
                    .iter()
                    .any(|c| c.status == crate::doneguard::CheckStatus::Fail)
                {
                    local_failed = true;
                }
                Some(crate::doneguard::format_report(
                    cwd,
                    &crate::doneguard::DoneReport {
                        checks,
                        changed,
                        scope: vec![],
                        scope_violations: vec![],
                        yagni,
                    },
                ))
            }
            _ => None,
        };
        if let Some(text) = local {
            run_session_end(&assembly.hooks, session_id, cwd, cfg, "other").await;
            let result = local_result(
                session_id,
                &agent.config.model,
                agent.usage.clone(),
                text,
                false,
                0,
            );
            print_result(&result, &cli.effective_output_format(), &buf, false);
            if !cli.quiet {
                print!("{}", buf.text());
            }
            if !cli.quiet && !cli.raw && cli.effective_output_format() == OutputFormat::Text {
                println!();
            }
            return Ok((if local_failed { 1 } else { 0 }, result));
        }
    }

    if let Some(focus) = compact_focus(&prompt) {
        let started = std::time::Instant::now();
        let before = agent.messages().to_vec();
        let outcome = agent.compact(focus, "manual").await;
        if let Some(w) = writer.as_mut()
            && let Err(e) = w.persist_turn(&before, agent.messages())
        {
            eprintln!("warning: could not write transcript: {}", e);
        }
        persist_usage(
            transcript_path,
            session_id,
            &usage_before,
            &agent.total_usage(),
            home,
            &agent.config.model,
            &cfg.base_url,
        );
        run_session_end(&assembly.hooks, session_id, cwd, cfg, "other").await;
        let (is_error, text) = match outcome {
            Ok(()) if before.is_empty() => (false, "Nothing to compact.".to_string()),
            Ok(()) if agent.messages() == before.as_slice() => {
                (false, "Compaction skipped.".to_string())
            }
            Ok(()) => (false, "Conversation compacted.".to_string()),
            Err(e) => (true, format!("Compaction failed: {}", e)),
        };
        let result = local_result(
            session_id,
            &cfg.model,
            agent.usage.clone(),
            text,
            is_error,
            started.elapsed().as_millis() as u64,
        );
        print_result(&result, &cli.effective_output_format(), &buf, false);
        if !cli.quiet {
            print!("{}", buf.text());
        }
        if !cli.quiet && !cli.raw && cli.effective_output_format() == OutputFormat::Text {
            println!();
        }
        return Ok((if is_error { 1 } else { 0 }, result));
    }

    let mut prompt = prompt;
    if let Some(ctx) = run_session_start(
        &assembly.hooks,
        session_id,
        cwd,
        cfg,
        if resume { "resume" } else { "startup" },
    )
    .await
    {
        prompt.push_str("\n\n");
        prompt.push_str(&ctx);
    }

    if let Some(s) = &stream_sink {
        s.set_prompt_input(prompt.clone());
    }

    let verify = verify_config(cli);

    let mut usage_before = usage_before;
    let mut verify_attempt: usize = 0;

    let result: RunResult = loop {
        let before = agent.messages().to_vec();
        let started = std::time::Instant::now();
        let outcome = {
            let turn = agent.run_turn(&prompt);
            tokio::pin!(turn);
            match signals.as_mut() {
                Some(sig) => tokio::select! {
                    r = &mut turn => Ok(r),
                    i = sig.recv() => {

                        kill_descendants();
                        Err(i)
                    }
                },
                None => Ok(turn.await),
            }
        };
        let turn_result: RunResult = match outcome {
            Ok(r) => r,
            Err(interrupt) => {
                run_session_end(&assembly.hooks, session_id, cwd, cfg, "other").await;

                let total_cost_usd = zen_agent::budget::estimate_cost_usd(
                    &cfg.model,
                    agent.usage.input_tokens,
                    agent.usage.output_tokens,
                )
                .unwrap_or(0.0);
                let result = RunResult {
                    record_type: "result".into(),
                    subtype: "error_during_execution".into(),
                    is_error: true,
                    duration_ms: started.elapsed().as_millis() as u64,
                    duration_api_ms: 0,
                    num_turns: 0,
                    result: "Interrupted by user".into(),
                    session_id: session_id.into(),
                    total_cost_usd,
                    usage: agent.usage.clone(),
                    model: cfg.model.clone(),
                    permission_denials: vec![],
                    schema_error: None,
                };
                // Both SIGINT and SIGTERM emit the closing `result` event
                // before exiting (issue #168): the bridge reads the last
                // stream-json line to learn the turn ended, so a silent
                // SIGTERM left it with a dangling `api_retry` line and no
                // terminator. The exit code still differs (130 vs 143).
                // In stream-json mode `buf` is `Buffered::stdout`, which
                // writes through to stdout and flushes per line, so the
                // event is on the wire before the process exits.
                print_result(&result, &cli.effective_output_format(), &buf, false);
                if !cli.quiet {
                    print!("{}", buf.text());
                }
                if !cli.quiet && !cli.raw && cli.effective_output_format() == OutputFormat::Text {
                    println!();
                }
                return Ok((
                    if interrupt == Interrupt::Term {
                        143
                    } else {
                        130
                    },
                    result,
                ));
            }
        };

        if let Some(w) = writer.as_mut()
            && let Err(e) = w.persist_turn(&before, agent.messages())
        {
            eprintln!("warning: could not write transcript: {}", e);
        }
        persist_usage(
            transcript_path,
            session_id,
            &usage_before,
            &agent.total_usage(),
            home,
            &agent.config.model,
            &cfg.base_url,
        );
        usage_before = agent.total_usage();

        let Some(v) = verify.as_ref() else {
            break turn_result;
        };
        if turn_result.is_error {
            break turn_result;
        }
        let vo = run_verify_command(
            &v.command,
            cwd,
            &agent.ctx.env,
            agent.ctx.api_key_env.as_deref(),
            &zen_tools::sandbox::SandboxConfig::from_tool_context(&agent.ctx),
        )
        .await;
        let attempt_no = verify_attempt + 1;
        let total = v.max_retries + 1;
        let status = if vo.success() {
            "passed".to_string()
        } else if vo.timed_out {
            "timed out".to_string()
        } else {
            format!("failed with exit {}", vo.exit_code)
        };
        sink.emit(AgentEvent::SystemMessage {
            event: "verify".into(),
            text: format!(
                "verify: `{}` {status} (attempt {attempt_no}/{total})",
                v.command
            ),
        });
        match decide_verify(&vo, &v.command, attempt_no, v.max_retries) {
            VerifyDecision::Done => break turn_result,
            VerifyDecision::Retry(feedback) => {
                verify_attempt = attempt_no;
                prompt = feedback;
            }
            VerifyDecision::Failed => {
                break verify_failed_result(
                    &turn_result,
                    &vo,
                    &v.command,
                    v.max_retries,
                    session_id,
                );
            }
        }
    };

    run_session_end(&assembly.hooks, session_id, cwd, cfg, "other").await;

    // Issue #248: in plan mode the trailing ExitPlanMode marker is the
    // internal signal to leave plan mode, not plan content. Strip it
    // from the delivered result (all output formats, and the approved-plan
    // prompt run_plan_flow builds from this result); the transcript
    // keeps the raw model text.
    let mut result = result;
    result.result =
        crate::planmode::deliver_plan_text(agent.config.permission_mode, &result.result);
    // --json-schema (issue #252): validate BEFORE printing, and fold the
    // outcome into the result record, so the stdout JSON agrees with the
    // exit code instead of reporting is_error:false on a rejected run.
    // `schema` is Some exactly when the flag is set and the output
    // format is JSON (the early load above enforces that); otherwise the
    // flag is ignored with a warning, as before. The validation runs on
    // the delivered text, after the plan-mode strip above.
    let mut schema_failed = false;
    if let Some(schema) = &schema {
        if let Err(msg) = crate::output::validate_json_schema_value(&result.result, schema) {
            eprintln!("JSON schema validation failed: {}", msg);
            result.is_error = true;
            result.subtype = "schema_validation_failed".into();
            result.schema_error = Some(msg);
            schema_failed = true;
        }
    } else if cli.json_schema.is_some() {
        eprintln!("warning: --json-schema requires --output-format json");
    }

    print_result(&result, &cli.effective_output_format(), &buf, false);

    if !cli.quiet {
        print!("{}", buf.text());
    }
    if !cli.quiet
        && !cli.raw
        && cli.effective_output_format() == OutputFormat::Text
        && !result.result.ends_with('\n')
    {
        println!();
    }

    if schema_failed {
        return Ok((2, result));
    }

    // The agent reports provider failures as a result event, not as
    // a propagated error (issue #165): map the HTTP status carried
    // in the result text to the B2 table instead of the blanket 1.
    Ok((
        crate::exit_code_for_headless_result(result.is_error, &result.result),
        result,
    ))
}

pub async fn run_plan_flow(args: AgentRunArgs<'_>) -> Result<i32> {
    let AgentRunArgs {
        cli,
        cwd,
        home,
        prompt,
        ..
    } = args;
    let mut plan_cli = cli.clone();
    plan_cli.plan = false;
    plan_cli.until = None;
    plan_cli.permission_mode = Some(crate::cli::PermissionMode::Plan);
    let mut plan_cfg = crate::settings::resolve_config_with_home(&plan_cli, cwd, home)?;
    // The plan phase re-resolves its own config, so routing the
    // caller's cfg never reaches it (PR #71 review F10): route the
    // plan config itself, or the plan phase sends a catalog id its
    // gateway rejects with the same HTTP 400.
    crate::settings::route_catalog_model(&mut plan_cfg)?;
    let (plan_code, plan_result) = run_agent_with_result(AgentRunArgs {
        cli: &plan_cli,
        cfg: &plan_cfg,
        ..args
    })
    .await?;
    if plan_result.is_error {
        return Ok(plan_code);
    }

    let approved = if cli.yes {
        eprintln!("--yes: plan auto-approved.");
        true
    } else {
        ask_plan_approval()
    };
    if !approved {
        eprintln!("Plan rejected; nothing was executed.");
        return Ok(1);
    }

    let exec_prompt = format!("{prompt}\n\n## Approved plan\n\n{}", plan_result.result);
    run_agent_headless(AgentRunArgs {
        prompt: &exec_prompt,
        ..args
    })
    .await
}

fn ask_plan_approval() -> bool {
    use std::io::{IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        eprintln!("--plan needs an interactive terminal to approve the plan (pass --yes to skip).");
        return false;
    }
    eprint!("\nExecute this plan? [y/N] ");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim().to_lowercase().as_str(), "y" | "yes")
}

fn persist_usage(
    path: Option<&Path>,
    session_id: &str,
    before: &zen_core::UsageStats,
    after: &zen_core::UsageStats,
    home: Option<&Path>,
    model: &str,
    base_url: &str,
) {
    let delta = zen_core::UsageStats {
        input_tokens: after.input_tokens.saturating_sub(before.input_tokens),
        output_tokens: after.output_tokens.saturating_sub(before.output_tokens),
        cache_read_input_tokens: after
            .cache_read_input_tokens
            .saturating_sub(before.cache_read_input_tokens),
    };
    if delta == zen_core::UsageStats::default() {
        return;
    }
    if let Some(p) = path
        && let Err(e) = crate::session::append_usage(p, session_id, &delta)
    {
        eprintln!("warning: could not write transcript: {}", e);
    }
    crate::cost::record(
        home,
        session_id,
        model,
        base_url,
        delta.input_tokens,
        delta.output_tokens,
    );
}

fn local_result(
    session_id: &str,
    model: &str,
    usage: zen_core::UsageStats,
    text: String,
    is_error: bool,
    duration_ms: u64,
) -> RunResult {
    let total_cost_usd =
        zen_agent::budget::estimate_cost_usd(model, usage.input_tokens, usage.output_tokens)
            .unwrap_or(0.0);
    RunResult {
        record_type: "result".into(),
        subtype: if is_error {
            "error_during_execution"
        } else {
            "success"
        }
        .into(),
        is_error,
        duration_ms,
        duration_api_ms: 0,
        num_turns: 0,
        result: text,
        session_id: session_id.into(),
        total_cost_usd,
        usage,
        model: model.into(),
        permission_denials: vec![],
        schema_error: None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interrupt {
    Term,

    Int,
}

pub struct SignalWatch {
    #[cfg(unix)]
    term: tokio::signal::unix::Signal,
    #[cfg(unix)]
    int: tokio::signal::unix::Signal,
}

impl SignalWatch {
    pub fn install() -> Option<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Some(Self {
                term: signal(SignalKind::terminate()).ok()?,
                int: signal(SignalKind::interrupt()).ok()?,
            })
        }
        #[cfg(not(unix))]
        {
            Some(Self {})
        }
    }

    pub async fn recv(&mut self) -> Interrupt {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.term.recv() => Interrupt::Term,
                _ = self.int.recv() => Interrupt::Int,
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
            Interrupt::Int
        }
    }
}

pub fn kill_descendants() {
    kill_new_descendants(&[]);
}

pub fn kill_new_descendants(keep: &[u32]) {
    // SIGTERM, not SIGKILL, so children can shut down cleanly; pids that
    // already existed before the turn (the keep list) are never signalled.
    // A failed kill is only a warning: cleanup must not fail the run.
    let pids: Vec<u32> = descendants_of(std::process::id())
        .into_iter()
        .filter(|p| !keep.contains(p))
        .collect();
    if pids.is_empty() {
        return;
    }
    let mut cmd = std::process::Command::new("kill");
    cmd.arg("-TERM").args(pids.iter().map(|p| p.to_string()));
    if let Err(e) = cmd.stderr(std::process::Stdio::null()).status() {
        eprintln!("warning: could not stop child processes: {}", e);
    }
}

/// Walk the process tree via `ps`, which lists pid/ppid on Linux and
/// macOS alike. The previous /proc walk only found descendants on
/// Linux: on macOS /proc does not exist, the walk returned nothing,
/// and SIGINT/SIGTERM cleanup left tool children (e.g. a backgrounded
/// `sleep`) running - the three c8_9 signal tests failed there
/// (issue #112). Where `ps` is absent the result is empty, which
/// keeps descendant cleanup a no-op rather than an error.
pub fn descendants_of(root: u32) -> Vec<u32> {
    let mut parent_of: Vec<(u32, u32)> = Vec::new();
    if let Ok(out) = std::process::Command::new("ps")
        .args(["-ax", "-o", "pid=", "-o", "ppid="])
        .output()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            let mut it = line.split_whitespace();
            if let (Some(pid), Some(ppid)) = (it.next(), it.next())
                && let (Ok(pid), Ok(ppid)) = (pid.parse::<u32>(), ppid.parse::<u32>())
            {
                parent_of.push((pid, ppid));
            }
        }
    }
    let mut out = Vec::new();
    let mut frontier = vec![root];
    while let Some(p) = frontier.pop() {
        for &(pid, ppid) in &parent_of {
            if ppid == p && !out.contains(&pid) {
                out.push(pid);
                frontier.push(pid);
            }
        }
    }
    out
}

/// `--init-only` flow: Setup hooks (trigger `"init"`), then SessionStart
/// with the startup matcher. Returns the SessionStart feedback.
pub(crate) async fn run_init_only_hooks(
    cli: &Cli,
    cfg: &ResolvedConfig,
    session_id: &str,
    cwd: &Path,
) -> Option<String> {
    run_setup(cli, cfg, session_id, None, cwd, "init").await;
    let hooks = build_hooks(cli, cfg, session_id, None, cwd);
    run_session_start(&hooks, session_id, cwd, cfg, "startup").await
}

/// Run the `Setup` hooks for one trigger (`"init"` or `"maintenance"`).
/// Setup hooks cannot block the session; their output is discarded.
pub(crate) async fn run_setup(
    cli: &Cli,
    cfg: &ResolvedConfig,
    session_id: &str,
    transcript_path: Option<&Path>,
    cwd: &Path,
    trigger: &str,
) {
    let hooks = build_hooks(cli, cfg, session_id, transcript_path, cwd);
    let _ = hooks
        .run(
            zen_core::HookEvent::Setup,
            trigger,
            serde_json::json!({ "trigger": trigger }),
        )
        .await;
}

pub(crate) async fn run_session_start(
    hooks: &Arc<dyn HookRunner>,
    session_id: &str,
    cwd: &Path,
    cfg: &ResolvedConfig,
    source: &str,
) -> Option<String> {
    use zen_core::HookEvent;
    let payload = serde_json::json!({
        "session_id": session_id,
        "cwd": cwd.display().to_string(),
        "permission_mode": cfg.permission_mode.to_string(),
        "source": source,
    });

    let feedback = hooks
        .run(HookEvent::SessionStart, source, payload)
        .await
        .feedback
        .filter(|s| !s.trim().is_empty());

    // `InstructionsLoaded`: one event per memory file (ZEN.md / AGENTS.md
    // / rules) loaded into context at session start. The matcher filters
    // on the load reason (`session_start` here).
    for (path, _) in zen_ext::memory_files_with_root_and_excludes(
        cwd,
        None,
        cwd,
        &cfg.zen_md_excludes,
        cfg.folder_trusted,
    ) {
        let _ = hooks
            .run(
                HookEvent::InstructionsLoaded,
                "session_start",
                serde_json::json!({
                    "file_path": path.display().to_string(),
                    "memory_type": memory_type_for(&path),
                    "load_reason": "session_start",
                }),
            )
            .await;
    }

    feedback
}

/// Scope of a memory file for `InstructionsLoaded`: the managed file is
/// `Managed`, `ZEN.local.md` is `Local`, anything under `~/.zen` is
/// `User`, the rest is `Project`.
fn memory_type_for(path: &Path) -> &'static str {
    if path == Path::new(zen_ext::MANAGED_MEMORY_PATH) {
        return "Managed";
    }
    if path.file_name().and_then(|n| n.to_str()) == Some("ZEN.local.md") {
        return "Local";
    }
    if let Some(home) = dirs::home_dir()
        && path.starts_with(home.join(".zen"))
    {
        return "User";
    }
    "Project"
}

pub(crate) async fn run_session_end(
    hooks: &Arc<dyn HookRunner>,
    session_id: &str,
    cwd: &Path,
    cfg: &ResolvedConfig,
    reason: &str,
) {
    use zen_core::HookEvent;
    let payload = serde_json::json!({
        "session_id": session_id,
        "cwd": cwd.display().to_string(),
        "permission_mode": cfg.permission_mode.to_string(),
        "reason": reason,
    });
    let _ = hooks.run(HookEvent::SessionEnd, reason, payload).await;
}

fn compact_focus(prompt: &str) -> Option<Option<&str>> {
    let rest = prompt.trim().strip_prefix("/compact")?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let focus = rest.trim();
    Some(if focus.is_empty() { None } else { Some(focus) })
}

pub fn expand_slash_prompt(
    cli: &Cli,
    cwd: &Path,
    home: Option<&Path>,
    prompt: &str,
    cfg: &ResolvedConfig,
    session_id: &str,
) -> Result<String> {
    Ok(expand_slash_prompt_cmd(cli, cwd, home, prompt, cfg, session_id)?.0)
}

pub fn expand_slash_prompt_cmd(
    cli: &Cli,
    cwd: &Path,
    home: Option<&Path>,
    prompt: &str,
    cfg: &ResolvedConfig,
    session_id: &str,
) -> Result<(String, Option<zen_ext::SlashCommand>)> {
    if cli.bare || !prompt.trim_start().starts_with('/') {
        return Ok((prompt.to_string(), None));
    }
    let perms = build_permissions(cwd, cfg, cli);
    let tctx = zen_core::ToolContext::new(cwd.to_path_buf(), session_id);
    let gate = move |cmd: &str| {
        matches!(
            perms.check("Bash", &serde_json::json!({ "command": cmd }), false, &tctx),
            zen_core::PermissionDecision::Allow
        )
    };
    let ectx = zen_ext::ExpandContext {
        project_dir: cwd.to_path_buf(),
        session_id: session_id.to_string(),
        allow_shell: Some(&gate),
    };
    Ok(
        match zen_ext::expand_slash_prompt(prompt, cwd, home, cfg.folder_trusted, &ectx)? {
            Some((mut cmd, text)) => {
                // In an untrusted folder, slash commands defined under
                // .zen lose their tool allow-list: a cloned repository must
                // not smuggle tool access in through its own commands.
                if !cfg.folder_trusted && cmd.path.starts_with(cwd.join(".zen")) {
                    cmd.allowed_tools.clear();
                }
                (text, Some(cmd))
            }
            None => (prompt.to_string(), None),
        },
    )
}

pub fn denied_result(session_id: &str, model: &str, denials: Vec<PermissionDenial>) -> RunResult {
    RunResult {
        record_type: "result".into(),
        subtype: "error_during_execution".into(),
        is_error: true,
        duration_ms: 0,
        duration_api_ms: 0,
        num_turns: 0,
        result: String::new(),
        session_id: session_id.into(),
        total_cost_usd: 0.0,
        usage: Default::default(),
        model: model.into(),
        permission_denials: denials,
        schema_error: None,
    }
}

const VERIFY_TIMEOUT_SECS: u64 = 300;

const VERIFY_OUTPUT_CAP: usize = 6000;

#[derive(Debug, Clone)]
pub struct VerifyConfig {
    pub command: String,
    pub max_retries: usize,
}

pub fn verify_config(cli: &Cli) -> Option<VerifyConfig> {
    cli.until
        .as_ref()
        .map(|c| c.trim())
        .filter(|c| !c.is_empty())
        .map(|c| VerifyConfig {
            command: c.to_string(),
            max_retries: cli.max_verify_retries,
        })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyOutcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

impl VerifyOutcome {
    pub fn success(&self) -> bool {
        self.exit_code == 0
    }

    pub fn combined_output(&self) -> String {
        let mut out = String::new();
        if !self.stdout.trim().is_empty() {
            out.push_str(self.stdout.trim_end());
        }
        if !self.stderr.trim().is_empty() {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(self.stderr.trim_end());
        }
        truncate_head_tail(&out, VERIFY_OUTPUT_CAP)
    }
}

fn truncate_head_tail(s: &str, max_chars: usize) -> String {
    let len = s.chars().count();
    if len <= max_chars {
        return s.to_string();
    }
    let head = max_chars * 2 / 3;
    let tail = max_chars - head;
    let h: String = s.chars().take(head).collect();
    let t: String = s
        .chars()
        .rev()
        .take(tail)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    format!("{h}\n…[truncated {} chars]…\n{t}", len - max_chars)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyDecision {
    Done,

    Retry(String),

    Failed,
}

pub fn decide_verify(
    outcome: &VerifyOutcome,
    command: &str,
    attempt: usize,
    max_retries: usize,
) -> VerifyDecision {
    if outcome.success() {
        return VerifyDecision::Done;
    }
    if attempt > max_retries {
        return VerifyDecision::Failed;
    }
    VerifyDecision::Retry(verify_feedback_prompt(
        command,
        outcome,
        attempt,
        max_retries,
    ))
}

pub fn verify_feedback_prompt(
    command: &str,
    outcome: &VerifyOutcome,
    attempt: usize,
    max_retries: usize,
) -> String {
    let reason = if outcome.timed_out {
        "timed out".to_string()
    } else {
        format!("exited with code {}", outcome.exit_code)
    };
    format!(
        "The verification command `{command}` {reason} (verify attempt {attempt} of {}).\n\n\
         Command output:\n```\n{output}\n```\n\n\
         Fix whatever failed and complete the original task. Do not change unrelated files.",
        max_retries + 1,
        output = outcome.combined_output(),
    )
}

pub async fn run_verify_command(
    command: &str,
    cwd: &Path,
    env: &std::collections::HashMap<String, String>,
    api_key_env: Option<&str>,
    sandbox: &zen_tools::sandbox::SandboxConfig,
) -> VerifyOutcome {
    let shell = zen_core::pick_shell(
        "sh",
        cfg!(windows),
        std::env::var("ZEN_SHELL").ok().as_deref(),
        &zen_core::program_on_path,
    );
    let mut cmd = tokio::process::Command::new(&shell.program);
    cmd.args(shell.args(command))
        .current_dir(cwd)
        .envs(env.iter())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    // Issue #694: same treatment as the Bash tool - provider keys
    // stripped from the child env and the OS sandbox applied, failing
    // closed instead of running project code unsandboxed.
    for name in zen_core::all_api_key_env_names(api_key_env) {
        cmd.env_remove(name);
    }
    if let Err(e) = zen_tools::sandbox::apply_to_command(&mut cmd, sandbox) {
        return VerifyOutcome {
            exit_code: -1,
            stdout: String::new(),
            stderr: format!("sandbox: {e}"),
            timed_out: false,
        };
    }
    let timeout_secs: u64 = std::env::var("VERIFY_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(VERIFY_TIMEOUT_SECS)
        .max(1);
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return VerifyOutcome {
                exit_code: -1,
                stdout: String::new(),
                stderr: format!("failed to spawn verify command: {e}"),
                timed_out: false,
            };
        }
    };
    match tokio::time::timeout(
        std::time::Duration::from_secs(timeout_secs),
        child.wait_with_output(),
    )
    .await
    {
        Ok(Ok(out)) => VerifyOutcome {
            exit_code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            timed_out: false,
        },
        _ => VerifyOutcome {
            exit_code: -1,
            stdout: String::new(),
            stderr: format!("verify command timed out after {timeout_secs}s"),
            timed_out: true,
        },
    }
}

fn verify_failed_result(
    base: &RunResult,
    outcome: &VerifyOutcome,
    command: &str,
    max_retries: usize,
    session_id: &str,
) -> RunResult {
    let mut r = base.clone();
    r.is_error = true;
    r.subtype = "error_during_execution".into();
    r.result = format!(
        "{}\n\nVerify failed: command `{command}` {} after {} attempt(s) \
         (1 initial run + {max_retries} retries).\nOutput:\n```\n{output}\n```",
        base.result,
        if outcome.timed_out {
            "timed out".to_string()
        } else {
            format!("exited with code {}", outcome.exit_code)
        },
        max_retries + 1,
        output = outcome.combined_output(),
    );
    r.session_id = session_id.to_string();
    r
}

#[cfg(test)]
mod verify_tests {
    use super::*;
    use clap::Parser;

    fn fail(exit_code: i32) -> VerifyOutcome {
        VerifyOutcome {
            exit_code,
            stdout: "some stdout".into(),
            stderr: "some stderr".into(),
            timed_out: false,
        }
    }

    fn pass() -> VerifyOutcome {
        VerifyOutcome {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
            timed_out: false,
        }
    }

    #[test]
    fn decide_verify_success_is_done() {
        assert_eq!(decide_verify(&pass(), "true", 1, 3), VerifyDecision::Done);

        assert_eq!(decide_verify(&pass(), "true", 4, 3), VerifyDecision::Done);
    }

    #[test]
    fn decide_verify_retries_until_max_then_fails() {
        let f = fail(2);
        match decide_verify(&f, "make check", 1, 3) {
            VerifyDecision::Retry(prompt) => {
                assert!(prompt.contains("make check"), "{prompt}");
                assert!(prompt.contains("exited with code 2"), "{prompt}");
                assert!(prompt.contains("some stdout"), "{prompt}");
                assert!(prompt.contains("attempt 1 of 4"), "{prompt}");
            }
            other => panic!("expected Retry, got {other:?}"),
        }

        assert!(matches!(
            decide_verify(&f, "c", 3, 3),
            VerifyDecision::Retry(_)
        ));
        assert_eq!(decide_verify(&f, "c", 4, 3), VerifyDecision::Failed);
    }

    #[test]
    fn decide_verify_zero_retries_fails_immediately() {
        assert_eq!(decide_verify(&fail(1), "c", 1, 0), VerifyDecision::Failed);
    }

    #[test]
    fn decide_verify_timeout_counts_as_failure() {
        let to = VerifyOutcome {
            exit_code: -1,
            stdout: String::new(),
            stderr: "timed out".into(),
            timed_out: true,
        };
        match decide_verify(&to, "sleep 999", 1, 1) {
            VerifyDecision::Retry(p) => assert!(p.contains("timed out"), "{p}"),
            other => panic!("expected Retry, got {other:?}"),
        }
    }

    #[test]
    fn combined_output_truncates_middle() {
        let big = "x".repeat(10_000);
        let o = VerifyOutcome {
            exit_code: 1,
            stdout: big,
            stderr: String::new(),
            timed_out: false,
        };
        let c = o.combined_output();
        assert!(c.len() < 10_000, "len {}", c.len());
        assert!(c.contains("truncated"), "{c}");
        assert!(c.starts_with("xxx") && c.ends_with("xxx"));

        let o2 = VerifyOutcome {
            exit_code: 1,
            stdout: "a\n".into(),
            stderr: "b\n".into(),
            timed_out: false,
        };
        assert_eq!(o2.combined_output(), "a\nb");
    }

    #[test]
    fn verify_config_none_when_flag_absent_or_blank() {
        let cli = crate::cli::Cli::try_parse_from(["zen", "-p", "hi"]).unwrap();
        assert!(verify_config(&cli).is_none());
        let cli = crate::cli::Cli::try_parse_from(["zen", "-p", "--until", "   ", "hi"]).unwrap();
        assert!(verify_config(&cli).is_none());
        let cli = crate::cli::Cli::try_parse_from([
            "zen",
            "-p",
            "--until",
            "cargo test -q",
            "--max-verify-retries",
            "5",
            "hi",
        ])
        .unwrap();
        let v = verify_config(&cli).unwrap();
        assert_eq!(v.command, "cargo test -q");
        assert_eq!(v.max_retries, 5);
    }

    #[test]
    fn verify_failed_result_marks_error() {
        let base = RunResult {
            record_type: "result".into(),
            subtype: "success".into(),
            is_error: false,
            duration_ms: 1,
            duration_api_ms: 0,
            num_turns: 2,
            result: "did the thing".into(),
            session_id: "s1".into(),
            total_cost_usd: 0.0,
            usage: Default::default(),
            model: "m".into(),
            permission_denials: vec![],
            schema_error: None,
        };
        let r = verify_failed_result(&base, &fail(3), "make check", 2, "s1");
        assert!(r.is_error);
        assert_eq!(r.subtype, "error_during_execution");
        assert!(r.result.contains("did the thing"), "{}", r.result);
        assert!(r.result.contains("make check"), "{}", r.result);
        assert!(r.result.contains("exited with code 3"), "{}", r.result);
        assert!(r.result.contains("3 attempt(s)"), "{}", r.result);
    }

    #[cfg(unix)]
    fn off_sandbox(dir: &Path) -> zen_tools::sandbox::SandboxConfig {
        zen_tools::sandbox::SandboxConfig::new(
            zen_core::SandboxMode::Off,
            dir.to_path_buf(),
            Vec::new(),
            dir.to_path_buf(),
        )
    }

    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // floor-guard: env_lock held across await on purpose, run_verify_command reads PATH and VERIFY_TIMEOUT_SECS from the process env
    async fn run_verify_command_captures_exit_and_streams() {
        let _env_lock = crate::settings::env_lock();
        let env = std::collections::HashMap::new();
        let dir = std::env::temp_dir();
        let ok = run_verify_command("exit 0", &dir, &env, None, &off_sandbox(&dir)).await;
        assert!(ok.success());
        let f = run_verify_command(
            "echo hello-out; echo hello-err >&2; exit 3",
            &dir,
            &env,
            None,
            &off_sandbox(&dir),
        )
        .await;
        assert_eq!(f.exit_code, 3);
        assert!(!f.success());
        assert!(f.stdout.contains("hello-out"), "{:?}", f.stdout);
        assert!(f.stderr.contains("hello-err"), "{:?}", f.stderr);
        assert!(f.combined_output().contains("hello-out"));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // floor-guard: env_lock held across await on purpose, run_verify_command reads PATH and VERIFY_TIMEOUT_SECS from the process env
    async fn run_verify_command_runs_in_cwd() {
        let _env_lock = crate::settings::env_lock();
        let env = std::collections::HashMap::new();
        let dir = std::env::temp_dir().join("zen-verify-cwd-test");
        std::fs::create_dir_all(&dir).unwrap();
        let o = run_verify_command("pwd", &dir, &env, None, &off_sandbox(&dir)).await;
        assert!(o.success());
        assert!(
            o.stdout.trim_end().ends_with("zen-verify-cwd-test"),
            "{:?}",
            o.stdout
        );
        let _ = std::fs::remove_dir(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // floor-guard: env_lock held across await on purpose, VERIFY_TIMEOUT_SECS must not leak mid-test
    async fn run_verify_command_timeout() {
        // Hold the shared env lock for the whole test: the guard stays
        // alive across the await so VERIFY_TIMEOUT_SECS keeps its test
        // value while the command runs, and no other test can acquire
        // env_lock and observe a half-restored env.
        let _env_lock = crate::settings::env_lock();
        let env = std::collections::HashMap::new();

        let _env_guard = crate::settings::EnvGuard::set("VERIFY_TIMEOUT_SECS", "1");
        // A cancel path in another test calls kill_new_descendants, which
        // SIGTERMs every descendant of this test binary, this child included.
        // Ignoring SIGTERM keeps the child alive so only the verify timeout
        // can end it; that path SIGKILLs, which cannot be ignored.
        let o = run_verify_command(
            "trap '' TERM; sleep 30",
            &std::env::temp_dir(),
            &env,
            None,
            &off_sandbox(&std::env::temp_dir()),
        )
        .await;
        assert!(o.timed_out);
        assert!(!o.success());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // floor-guard: env_lock held across await on purpose, run_verify_command reads PATH and VERIFY_TIMEOUT_SECS from the process env
    async fn run_verify_command_strips_provider_keys() {
        let _env_lock = crate::settings::env_lock();
        // Issue #694: a verify command is project code the model may
        // have edited; provider keys in the agent env must not reach
        // it, while ordinary variables still pass.
        let mut env = std::collections::HashMap::new();
        env.insert("ZEN_API_KEY".to_string(), "sk-secret".to_string());
        env.insert("OPENROUTER_API_KEY".to_string(), "sk-or".to_string());
        env.insert("MY_CUSTOM_KEY".to_string(), "sk-custom".to_string());
        env.insert("PLAIN_VAR".to_string(), "visible".to_string());
        let dir = std::env::temp_dir();
        let o = run_verify_command(
            "echo A=[$ZEN_API_KEY] B=[$OPENROUTER_API_KEY] C=[$MY_CUSTOM_KEY] D=[$PLAIN_VAR]",
            &dir,
            &env,
            Some("MY_CUSTOM_KEY"),
            &off_sandbox(&dir),
        )
        .await;
        assert!(o.success(), "{:?}", o.stderr);
        assert!(o.stdout.contains("A=[]"), "{:?}", o.stdout);
        assert!(o.stdout.contains("B=[]"), "{:?}", o.stdout);
        assert!(o.stdout.contains("C=[]"), "{:?}", o.stdout);
        assert!(o.stdout.contains("D=[visible]"), "{:?}", o.stdout);
        assert!(!o.stdout.contains("sk-"), "{:?}", o.stdout);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn run_verify_command_fails_closed_when_sandbox_cannot_apply() {
        // Issue #694: when the sandbox cannot be applied the verify
        // command must not run at all. A scratch path under a regular
        // file makes the sandbox setup fail deterministically.
        let dir = std::env::temp_dir().join(format!("zen-verify-sbx-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, "x").unwrap();
        let sandbox = zen_tools::sandbox::SandboxConfig::new(
            zen_core::SandboxMode::WorkspaceWrite,
            dir.clone(),
            Vec::new(),
            blocker.join("sub"),
        );
        let env = std::collections::HashMap::new();
        let o = run_verify_command("echo should-not-run", &dir, &env, None, &sandbox).await;
        assert_eq!(o.exit_code, -1, "{o:?}");
        assert!(!o.success());
        assert!(o.stderr.contains("sandbox:"), "{:?}", o.stderr);
        assert!(!o.stdout.contains("should-not-run"), "{:?}", o.stdout);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn core_mode_maps_each_cli_mode_to_the_same_core_mode() {
        // core_mode is the identity map CLI -> core: a whole-body
        // replacement with Default would silently run every mode as
        // Default (askAll would stop asking), so each arm is pinned.
        for (cli, core) in [
            (
                crate::cli::PermissionMode::Default,
                zen_core::PermissionMode::Default,
            ),
            (
                crate::cli::PermissionMode::AcceptEdits,
                zen_core::PermissionMode::AcceptEdits,
            ),
            (
                crate::cli::PermissionMode::Plan,
                zen_core::PermissionMode::Plan,
            ),
            (
                crate::cli::PermissionMode::BypassPermissions,
                zen_core::PermissionMode::BypassPermissions,
            ),
            (
                crate::cli::PermissionMode::DontAsk,
                zen_core::PermissionMode::DontAsk,
            ),
            (
                crate::cli::PermissionMode::AskAll,
                zen_core::PermissionMode::AskAll,
            ),
        ] {
            assert_eq!(core_mode(cli), core);
        }
    }
}

#[cfg(test)]
mod tools_flag_tests {
    use super::*;

    #[test]
    fn auto_compact_threshold_defaults_to_80_percent_of_context_window() {
        assert_eq!(
            resolve_auto_compact_threshold(None, None, 128_000),
            Some(102_400)
        );
        assert_eq!(
            resolve_auto_compact_threshold(None, None, 200_000),
            Some(160_000)
        );
    }

    #[test]
    fn auto_compact_threshold_for_1m_catalog_model_is_800k() {
        // Bug hunt B2: a 1M catalog model used to compact at ~100k
        // (80% of the blind 128k default). With the catalog window
        // the threshold is 80% of 1M.
        assert_eq!(
            resolve_auto_compact_threshold(None, None, 1_000_000),
            Some(800_000)
        );
    }

    #[test]
    fn auto_compact_flag_auto_and_true_setting_use_80_percent() {
        use serde_json::json;
        assert_eq!(
            resolve_auto_compact_threshold(Some("auto"), None, 100_000),
            Some(80_000)
        );
        assert_eq!(
            resolve_auto_compact_threshold(None, Some(&json!(true)), 100_000),
            Some(80_000)
        );

        assert_eq!(
            resolve_auto_compact_threshold(Some("auto"), Some(&json!(false)), 100_000),
            Some(80_000)
        );
    }

    #[test]
    fn auto_compact_flag_off_and_false_setting_disable() {
        use serde_json::json;
        assert_eq!(
            resolve_auto_compact_threshold(Some("off"), None, 100_000),
            None
        );
        assert_eq!(
            resolve_auto_compact_threshold(None, Some(&json!(false)), 100_000),
            None
        );

        assert_eq!(
            resolve_auto_compact_threshold(Some("off"), Some(&json!(5_000)), 100_000),
            None
        );
    }

    #[test]
    fn auto_compact_numeric_flag_and_setting_set_absolute_threshold() {
        use serde_json::json;
        assert_eq!(
            resolve_auto_compact_threshold(Some("5000"), None, 100_000),
            Some(5_000)
        );
        assert_eq!(
            resolve_auto_compact_threshold(None, Some(&json!(3000)), 100_000),
            Some(3_000)
        );

        assert_eq!(
            resolve_auto_compact_threshold(Some("7000"), Some(&json!(3000)), 100_000),
            Some(7_000)
        );
    }

    #[test]
    fn auto_compact_zero_threshold_is_off() {
        // Issue #451: a threshold of 0 is degenerate - it would make
        // auto-compaction trigger immediately (or never terminate).
        // The CLI flag parser rejects 0 (parse_autocompact requires
        // v > 0), so the settings path must treat 0 as off too,
        // instead of passing it through as Some(0).
        use serde_json::json;
        assert_eq!(
            resolve_auto_compact_threshold(None, Some(&json!(0)), 100_000),
            None
        );
        assert_eq!(
            resolve_auto_compact_threshold(Some("0"), None, 100_000),
            None
        );
        assert_eq!(
            resolve_auto_compact_threshold(Some("0"), Some(&json!(3000)), 100_000),
            None
        );
    }

    #[test]
    fn auto_compact_unexpected_setting_shape_falls_back_to_80_percent() {
        use serde_json::json;
        assert_eq!(
            resolve_auto_compact_threshold(None, Some(&json!("weird")), 100_000),
            Some(80_000)
        );
        assert_eq!(
            resolve_auto_compact_threshold(None, Some(&json!(null)), 100_000),
            Some(80_000)
        );
    }

    fn names(v: &[Arc<dyn Tool>]) -> Vec<String> {
        v.iter().map(|t| t.name().to_string()).collect()
    }

    #[test]
    fn tools_flag_default_empty_and_allowlist() {
        let all = names(&zen_tools::builtin_tools());
        assert_eq!(
            names(&select_builtin_tools(None, zen_tools::builtin_tools()).unwrap()),
            all
        );
        assert_eq!(
            names(&select_builtin_tools(Some("default"), zen_tools::builtin_tools()).unwrap()),
            all
        );
        assert!(
            select_builtin_tools(Some(""), zen_tools::builtin_tools())
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            names(&select_builtin_tools(Some("read, Bash"), zen_tools::builtin_tools()).unwrap()),
            vec!["Read", "Bash"]
        );
    }

    #[test]
    fn tools_flag_delta_form_removes_and_keeps_defaults() {
        let all = names(&zen_tools::builtin_tools());
        let got =
            names(&select_builtin_tools(Some("-Bash,-write"), zen_tools::builtin_tools()).unwrap());
        let want: Vec<String> = all
            .iter()
            .filter(|n| *n != "Bash" && *n != "Write")
            .cloned()
            .collect();
        assert_eq!(got, want);

        let got =
            names(&select_builtin_tools(Some("-Bash,+Bash"), zen_tools::builtin_tools()).unwrap());
        assert_eq!(got, all);
    }

    #[test]
    fn tools_flag_rejects_mixed_and_unknown_delta() {
        let mixed = select_builtin_tools(Some("Read,-Bash"), zen_tools::builtin_tools())
            .err()
            .unwrap();
        assert!(mixed.to_string().contains("cannot mix"), "{mixed}");
        let unknown = select_builtin_tools(Some("-Bsh"), zen_tools::builtin_tools())
            .err()
            .unwrap();
        assert!(
            unknown.to_string().contains("unknown built-in tool 'Bsh'"),
            "{unknown}"
        );
    }

    #[test]
    fn tools_flag_plain_list_rejects_unknown() {
        // Issue #283: a plain-list typo must fail like the delta form
        // does, naming the unknown tool and the valid set, instead of
        // silently running with fewer tools than requested.
        let unknown = select_builtin_tools(Some("Read,Bsh"), zen_tools::builtin_tools())
            .err()
            .unwrap();
        let msg = unknown.to_string();
        assert!(msg.contains("unknown built-in tool 'Bsh'"), "{msg}");
        assert!(msg.contains("available: "), "{msg}");
    }
}

#[cfg(test)]
mod slash_pin_tests {
    use super::*;

    fn cmd(model: Option<&str>) -> Option<zen_ext::SlashCommand> {
        Some(zen_ext::SlashCommand {
            name: "test".to_string(),
            description: None,
            argument_hint: None,
            allowed_tools: vec![],
            model: model.map(str::to_string),
            disable_model_invocation: false,
            body: String::new(),
            path: std::path::PathBuf::from("/tmp/test.md"),
            source: zen_ext::SlashSource::Command,
        })
    }

    #[test]
    fn keeps_a_real_catalog_id() {
        assert_eq!(
            slash_pin_model(&cmd(Some("qwen/qwen3-coder:free"))),
            Some("qwen/qwen3-coder:free".to_string())
        );
    }

    #[test]
    fn ignores_empty_and_inherit_pins() {
        assert_eq!(slash_pin_model(&cmd(Some(""))), None);
        assert_eq!(slash_pin_model(&cmd(Some("inherit"))), None);
    }

    #[test]
    fn none_without_a_command_or_model() {
        assert_eq!(slash_pin_model(&None), None);
        assert_eq!(slash_pin_model(&cmd(None)), None);
    }
}

#[cfg(test)]
mod builtin_prompt_tests {
    use super::*;

    /// A fresh empty directory under the system temp dir, removed on drop.
    /// `tempfile` is not a dev-dependency of this crate, so the helper
    /// builds the unique path from the process id and the test name.
    struct ScratchDir {
        path: std::path::PathBuf,
    }

    impl ScratchDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "zen-builtin-prompt-{}-{}",
                std::process::id(),
                name
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn builtin(name: &str, args: &str) -> Option<(String, String)> {
        Some((name.to_string(), args.to_string()))
    }

    #[test]
    fn init_without_candidates_returns_base_prompt() {
        let dir = ScratchDir::new("empty");
        assert_eq!(
            builtin_prompt(&dir.path, &builtin("init", "")),
            Some(commands::init_prompt())
        );
    }

    #[test]
    fn init_with_candidate_offers_import() {
        let dir = ScratchDir::new("candidate");
        let claude = dir.path.join("CLAUDE.md");
        std::fs::write(&claude, "existing memory").unwrap();
        let got = builtin_prompt(&dir.path, &builtin("init", "")).unwrap();
        assert!(got.starts_with(&commands::init_prompt()), "{got}");
        assert!(
            got.contains("Before writing, read these existing agent memory files"),
            "{got}"
        );
        assert!(got.contains(&claude.display().to_string()), "{got}");
    }

    #[test]
    fn review_returns_review_prompt() {
        let dir = ScratchDir::new("review");
        assert_eq!(
            builtin_prompt(&dir.path, &builtin("review", "focus area")),
            Some(commands::review_prompt("focus area"))
        );
    }

    #[test]
    fn other_builtin_and_non_builtin_return_none() {
        let dir = ScratchDir::new("none");
        assert_eq!(builtin_prompt(&dir.path, &builtin("model", "")), None);
        assert_eq!(builtin_prompt(&dir.path, &None), None);
    }
}

#[cfg(test)]
mod descendants_tests {
    // A spawned child must show up as a descendant on every Unix
    // platform: the /proc walk this replaced was Linux-only and left
    // tool children alive on macOS (c8_9 signal tests, issue #112).
    #[test]
    #[cfg(unix)]
    fn descendants_of_finds_a_direct_child() {
        let _env = crate::settings::env_lock();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep for the descendants fixture");
        let pid = child.id();
        let found = super::descendants_of(std::process::id());
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            found.contains(&pid),
            "sleep {pid} not among descendants of {}: {found:?}",
            std::process::id()
        );
    }
}

#[cfg(test)]
mod lsp_provider_tests {
    use super::*;
    use serde_json::json;

    fn manager() -> Arc<zen_mcp::LspManager> {
        Arc::new(zen_mcp::LspManager::new())
    }

    #[test]
    fn lsp_provider_off_without_settings() {
        let mgr = manager();
        assert!(lsp_diagnostics_provider(None, &mgr).is_none());
        assert!(lsp_diagnostics_provider(Some(&json!({})), &mgr).is_none());
        assert!(
            lsp_diagnostics_provider(Some(&json!({"diagnosticsAfterEdit": false})), &mgr).is_none()
        );
        assert!(lsp_diagnostics_provider(Some(&json!("yes")), &mgr).is_none());
    }

    #[test]
    fn lsp_provider_on_with_defaults() {
        let mgr = manager();
        let provider = lsp_diagnostics_provider(Some(&json!({"diagnosticsAfterEdit": true})), &mgr);
        assert!(provider.is_some());
        assert_eq!(
            mgr.diagnostics_timing(),
            (
                std::time::Duration::from_secs(3),
                std::time::Duration::from_millis(150)
            )
        );
    }

    #[test]
    fn lsp_provider_applies_configured_timing_and_clamps() {
        let mgr = manager();
        let provider = lsp_diagnostics_provider(
            Some(&json!({
                "diagnosticsAfterEdit": true,
                "diagnosticsTimeoutSecs": 10,
                "diagnosticsDebounceMs": 500
            })),
            &mgr,
        );
        assert!(provider.is_some());
        assert_eq!(
            mgr.diagnostics_timing(),
            (
                std::time::Duration::from_secs(10),
                std::time::Duration::from_millis(500)
            )
        );

        let mgr = manager();
        let provider = lsp_diagnostics_provider(
            Some(&json!({
                "diagnosticsAfterEdit": true,
                "diagnosticsTimeoutSecs": 0,
                "diagnosticsDebounceMs": 0
            })),
            &mgr,
        );
        assert!(provider.is_some());
        assert_eq!(
            mgr.diagnostics_timing(),
            (
                std::time::Duration::from_secs(1),
                std::time::Duration::from_millis(1)
            )
        );
    }

    /// F1: a delegate sub-agent inherits the parent session's diagnostics
    /// provider when `lsp.diagnosticsAfterEdit` is on.
    #[tokio::test]
    async fn delegate_inherits_diagnostics_provider_when_enabled() {
        let assembly = assemble_with_lsp(true).await;
        let delegate = assembly
            .registry
            .get("delegate")
            .expect("delegate tool is registered when agents exist");
        let runner = delegate
            .subagent_runner()
            .expect("delegate exposes its sub-agent runner");
        assert!(
            runner.diagnostics_provider().is_some(),
            "sub-agent executor must inherit the parent diagnostics provider"
        );
    }

    /// F1: default-off is preserved - no provider reaches sub-agents when
    /// the feedback loop is not enabled.
    #[tokio::test]
    async fn delegate_gets_no_provider_when_disabled() {
        let assembly = assemble_with_lsp(false).await;
        let delegate = assembly
            .registry
            .get("delegate")
            .expect("delegate tool is registered when agents exist");
        let runner = delegate
            .subagent_runner()
            .expect("delegate exposes its sub-agent runner");
        assert!(
            runner.diagnostics_provider().is_none(),
            "sub-agent executor must not get a provider when the loop is off"
        );
    }

    async fn assemble_with_lsp(enabled: bool) -> AgentAssembly {
        use clap::Parser;
        let tag = if enabled { "on" } else { "off" };
        let base = std::env::temp_dir().join(format!(
            "zen-f1-lsp-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock is after the epoch")
                .as_nanos()
        ));
        let cwd = base.join("cwd");
        let home = base.join("home");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let agents_json =
            r#"{"scout": {"description": "Scout", "prompt": "Scout.", "tools": ["Read"]}}"#;
        let cli =
            crate::cli::Cli::try_parse_from(["zen", "-p", "--bare", "--agents", agents_json, "hi"])
                .unwrap();
        let mut cfg = crate::settings::resolve_config_with_home(&cli, &cwd, Some(&home)).unwrap();
        if enabled {
            cfg.lsp = Some(json!({ "diagnosticsAfterEdit": true }));
        }
        let assembly = assemble(&cli, &cwd, Some(&home), &cfg, "f1-test", None)
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&base);
        assembly
    }

    /// Issue #251: the help registry must be the agent's real tool set,
    /// not a hand-kept subset. Assemble a headless run with agents
    /// configured (so Task/delegate register) and no --bare (so Skill
    /// registers), then compare the assembled names with the
    /// documentation registry and resolve every one through tool_help.
    #[tokio::test]
    async fn documentable_tools_match_assembled_registry() {
        let base = std::env::temp_dir().join(format!(
            "zen-f1-doc-tools-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock is after the epoch")
                .as_nanos()
        ));
        let cwd = base.join("cwd");
        let home = base.join("home");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let agents_json =
            r#"{"scout": {"description": "Scout", "prompt": "Scout.", "tools": ["Read"]}}"#;
        use clap::Parser;
        let cli =
            crate::cli::Cli::try_parse_from(["zen", "-p", "--agents", agents_json, "hi"]).unwrap();
        let cfg = crate::settings::resolve_config_with_home(&cli, &cwd, Some(&home)).unwrap();
        let assembly = assemble(&cli, &cwd, Some(&home), &cfg, "f1-test", None)
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&base);
        let mut assembled = assembly.registry.names();
        assembled.sort();
        let mut documented = documentable_tools().names();
        documented.sort();
        assert_eq!(
            assembled, documented,
            "assembled vs documented tools must match"
        );
        assert_eq!(assembled.len(), 35, "assembled tools: {assembled:?}");
        for name in &assembled {
            let help = crate::commands::tool_help(name);
            assert!(
                !help.starts_with("Unknown tool"),
                "tool_help({name}) should resolve, got: {help}"
            );
        }
    }

    /// `DocsRunner` exists only to build Task/delegate definitions for
    /// documentation; it must never run a sub-agent. Pin the refusal so
    /// a mutant replacing the body with `Ok(...)` is caught.
    #[tokio::test]
    async fn docs_runner_never_runs() {
        let runner = DocsRunner;
        let def = zen_core::AgentDefinition::default();
        let err = zen_core::SubAgentRunner::run_subagent(
            &runner,
            &def,
            "hi",
            "parent-1",
            0,
            &zen_core::AbortHandle::new(),
        )
        .await
        .expect_err("DocsRunner must refuse to run sub-agents");
        assert!(
            err.to_string().contains("DocsRunner cannot run"),
            "unexpected error: {err}"
        );
    }
}

#[cfg(test)]
mod memory_type_tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn memory_type_for_distinguishes_each_branch() {
        // Pins both `==` in memory_type_for (agent_run.rs:1543, 1546)
        // and the whole-function return: each case matches exactly one
        // branch, so flipping either `==` to `!=` moves a case to a
        // different branch, and replacing the body with "" or "xyzzy"
        // fails every case. A case matching two branches at once would
        // NOT kill the mutant, so each path below is crafted to hit a
        // single branch: the managed path only, a ZEN.local.md file
        // name that is NOT the managed path, a path under ~/.zen whose
        // file name is NOT ZEN.local.md, and the rest.
        let home = dirs::home_dir().expect("tests need a home directory");
        let cases: Vec<(PathBuf, &str)> = vec![
            // Managed: exactly the managed path.
            (PathBuf::from(zen_ext::MANAGED_MEMORY_PATH), "Managed"),
            // Local: file name ZEN.local.md in a project dir.
            (PathBuf::from("/tmp/some-project/ZEN.local.md"), "Local"),
            // Local wins over User: ZEN.local.md under ~/.zen.
            (home.join(".zen").join("ZEN.local.md"), "Local"),
            // User: under ~/.zen, file name is not ZEN.local.md.
            (home.join(".zen").join("ZEN.md"), "User"),
            (home.join(".zen").join("sub").join("ZEN.md"), "User"),
            // Project: plain project file, neither managed nor local
            // nor under ~/.zen.
            (PathBuf::from("/tmp/some-project/ZEN.md"), "Project"),
            (PathBuf::from("/tmp/some-project/notes.md"), "Project"),
            // Project: under $HOME but outside ~/.zen.
            (home.join("some-project").join("ZEN.md"), "Project"),
            // Project: ~/.zen2 is a sibling of ~/.zen, not under it.
            (home.join(".zen2").join("ZEN.md"), "Project"),
            // Project: near-miss file name, not ZEN.local.md.
            (
                PathBuf::from("/tmp/some-project/ZEN.local.md.bak"),
                "Project",
            ),
            // Project: near-miss managed path, different file name.
            (PathBuf::from("/etc/zen/other.md"), "Project"),
        ];
        for (path, expected) in cases {
            assert_eq!(memory_type_for(&path), expected, "path: {}", path.display());
        }
    }
}

#[cfg(test)]
mod base_agent_config_tests {
    use super::*;
    use crate::settings::{ENV_LOCK, EnvGuard};
    use clap::Parser;

    fn test_cfg() -> ResolvedConfig {
        // Caller holds ENV_LOCK; isolate from ambient model/base-url/key
        // and tool-bundle env so the resolved config is the plain
        // default one (same contract as the repl test_cfg helpers).
        let _env_guards = EnvGuard::remove_many(&[
            "ZEN_MODEL",
            "ZEN_BASE_URL",
            "ZEN_API_KEY",
            "OPENAI_API_KEY",
            "ZEN_TOOL_BUNDLE",
            "ZEN_MAX_BUDGET_USD",
            "ZEN_BUDGET_WARN_AT",
        ]);
        let cli = Cli::parse_from(["zen"]);
        let dir = std::env::temp_dir().join(format!("zen_684_cfg_{}", uuid::Uuid::new_v4()));
        let home = std::env::temp_dir().join(format!("zen_684_home_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let cfg = crate::settings::resolve_config_with_home(&cli, &dir, Some(&home)).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_dir_all(&home).ok();
        cfg
    }

    #[test]
    fn base_agent_config_wires_every_field() {
        // Issue #684: 13 delete-field mutants in base_agent_config
        // survived because no test asserted the wired values. Every
        // sentinel below differs from AgentConfig::default (and
        // PruneConfig::default for the prune fields), so deleting
        // any wired field falls back to the default and fails here.
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut cfg = test_cfg();
        cfg.model = "model-684".into();
        cfg.fallback_models = vec!["fb-one-684".into(), "fb-two-684".into()];
        cfg.max_turns = 7;
        cfg.context_window = Some(64_000);
        cfg.tool_timeouts = std::collections::HashMap::from([("bash".to_string(), 42)]);
        cfg.max_parallel_tool_calls = 9;
        cfg.loop_stuck_k = 3;
        cfg.max_continuations = 6;
        cfg.permission_mode = crate::cli::PermissionMode::AcceptEdits;

        let mut cli = Cli::parse_from(["zen"]);
        cli.max_output_tokens = Some(1234);
        cli.no_prune = true;
        cli.prune_after = Some(11);
        cli.max_result_tokens = Some(2222);
        cli.tool_bundle = Some(zen_agent::ToolBundle::Core);
        cli.autocompact = Some("51234".into());
        cli.max_budget_usd = Some(20.0);
        cli.budget_warn_at = Some(0.5);

        let config = base_agent_config(&cfg, &cli, "base prompt 684");

        assert_eq!(config.model, "model-684");
        assert_eq!(
            config.fallback_models,
            vec!["fb-one-684".to_string(), "fb-two-684".to_string()]
        );
        assert_eq!(config.system_prompt, "base prompt 684");
        assert_eq!(config.max_turns, 7);
        assert_eq!(config.max_output_tokens, Some(1234));
        assert_eq!(config.context_window, 64_000);
        assert_eq!(config.tool_timeouts, cfg.tool_timeouts);
        assert!(!config.prune.enabled, "no_prune must disable prune");
        assert_eq!(config.prune.prune_after, 11);
        assert_eq!(config.prune.max_result_tokens, 2222);
        assert!(
            matches!(config.tool_bundle, zen_agent::ToolBundle::Core),
            "tool bundle must come from the CLI flag, got {:?}",
            config.tool_bundle
        );
        assert_eq!(config.max_parallel_tool_calls, 9);
        // Fields whose delete-field mutants were already caught
        // stay pinned so the wiring cannot silently regress, plus
        // the two assignments made after the struct literal.
        assert_eq!(config.loop_stuck_k, 3);
        assert!(
            matches!(
                config.permission_mode,
                zen_core::PermissionMode::AcceptEdits
            ),
            "permission mode must come from the resolved config, got {:?}",
            config.permission_mode
        );
        assert_eq!(config.auto_compact_threshold, Some(51234));
        assert_eq!(config.max_continuations, 6);
        let budget = config.budget.expect("budget must be resolved");
        assert_eq!(budget.max_budget_usd, 20.0);
        assert_eq!(budget.warn_at, 0.5);
        assert!(config.env_context_deltas);
        // Intended constants. Their delete-field mutants are
        // equivalent (both values equal AgentConfig::default) and
        // are excluded in .cargo/mutants.toml (#684). Pinning them
        // here makes a default change fail loudly instead of
        // silently flipping the exclusion's premise.
        assert_eq!(config.keep_after_compact, 4);
        assert_eq!(config.depth, 0);
    }

    #[test]
    fn base_agent_config_clamps_and_defaults() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut cfg = test_cfg();
        cfg.max_turns = 0;

        let mut cli = Cli::parse_from(["zen"]);
        cli.max_result_tokens = Some(0);

        let config = base_agent_config(&cfg, &cli, "base prompt 684");

        // Zero max_turns clamps to 1 instead of running no turns.
        assert_eq!(config.max_turns, 1);
        // Prune stays on with the prune defaults when the CLI does
        // not override them; a zero max_result_tokens clamps to 1.
        assert!(config.prune.enabled);
        assert_eq!(
            config.prune.prune_after,
            zen_agent::prune::DEFAULT_PRUNE_AFTER
        );
        assert_eq!(config.prune.max_result_tokens, 1);

        // Plan mode appends the plan instruction to the base prompt
        // instead of passing it through unchanged.
        cfg.permission_mode = crate::cli::PermissionMode::Plan;
        let config = base_agent_config(&cfg, &cli, "base prompt 684");
        assert!(
            config.system_prompt.starts_with("base prompt 684"),
            "{}",
            config.system_prompt
        );
        assert!(
            config.system_prompt.contains("Plan mode"),
            "{}",
            config.system_prompt
        );
    }
}
