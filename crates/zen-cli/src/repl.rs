use crate::cli::Cli;
use crate::commands;
use crate::repl_polish;
use anyhow::Result;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use zen_core::lock_recovery::lock_or_recover;
use zen_core::{EventSink, RunResult, UsageStats};

enum LineAction {
    Continue,
    Exit,
}

fn status_line(theme: repl_polish::Theme, cfg_model: &str, cwd: &Path) -> String {
    let (branch, _) = crate::git::git_info(cwd);
    let cwd_str = cwd.display().to_string();

    let cwd_short = if let Some(home) = dirs::home_dir() {
        let h = home.display().to_string();
        if cwd_str.starts_with(&h) {
            cwd_str.replacen(&h, "~", 1)
        } else {
            cwd_str
        }
    } else {
        cwd_str
    };
    // v2: provider in dim, short model name in accent — the eye lands on
    // the model, the provider is still there for disambiguation.
    let (provider, short) = split_model_id(cfg_model);
    let model = if provider.is_empty() {
        theme.paint(repl_polish::ColorRole::Accent, cfg_model)
    } else {
        format!(
            "{}{}",
            theme.paint(repl_polish::ColorRole::Dim, &format!("{provider}/")),
            theme.paint(repl_polish::ColorRole::Accent, short)
        )
    };
    // Middle-truncate the cwd when the whole line would exceed ~80 cols.
    let cwd_short = truncate_middle(&cwd_short, 40);
    let rest = match branch {
        Some(b) => format!(" · {} · {}", cwd_short, b.trim()),
        None => format!(" · {}", cwd_short),
    };
    format!(
        "{}{}",
        model,
        theme.paint(repl_polish::ColorRole::Dim, &rest)
    )
}

/// Split a model id into (provider, short name). "google/gemini-4-argon:free"
/// -> ("google", "gemini-4-argon:free"); an id without "/" has no provider.
fn split_model_id(id: &str) -> (&str, &str) {
    match id.split_once('/') {
        Some((provider, short)) => (provider, short),
        None => ("", id),
    }
}

/// Middle-truncate a path to at most `max` visible chars, keeping the
/// first segment and the last two, joined by "…". Short paths pass through.
/// The result is always at most `max` chars.
fn truncate_middle(path: &str, max: usize) -> String {
    if path.chars().count() <= max {
        return path.to_string();
    }
    if max < 4 {
        return "…".to_string();
    }
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() < 4 {
        // Too few segments to truncate meaningfully; cut the tail.
        let mut s: String = path.chars().take(max.saturating_sub(1)).collect();
        s.push('…');
        return s;
    }
    let head = parts[..2].join("/");
    let tail = parts[parts.len() - 2..].join("/");
    let mut out = format!("{head}/…/{tail}");
    if out.chars().count() > max {
        // Still too long: drop the head, keep the tail, cut if needed.
        out = format!("…/{tail}");
    }
    if out.chars().count() > max {
        let mut s: String = out.chars().take(max.saturating_sub(1)).collect();
        s.push('…');
        out = s;
    }
    out
}

/// One line of the welcome box: segments of (text, optional colour role).
/// The visible width is the sum of the text char counts (ANSI codes from
/// `paint` do not count). A `None` role means plain text.
type BoxLine = Vec<(String, Option<repl_polish::ColorRole>)>;

fn box_line_width(line: &BoxLine) -> usize {
    line.iter().map(|(t, _)| t.chars().count()).sum()
}

fn render_box_line(theme: repl_polish::Theme, line: &BoxLine, width: usize) -> String {
    let mut out = String::new();
    for (text, role) in line {
        match role {
            Some(r) => out.push_str(&theme.paint(*r, text)),
            None => out.push_str(text),
        }
    }
    let pad = width.saturating_sub(box_line_width(line));
    out.push_str(&" ".repeat(pad));
    out
}

/// Bordered welcome box v2 (design doc `docs/design/repl-visual-redesign-v2.md`).
/// Rounded corners, width capped at 60 inner columns, brand line `✓ zen`,
/// theme colours, greeting only for returning users. Pure formatting
/// (unit-testable). `sessions` is the list from `list_sessions_for_cwd`
/// (empty on first run); `branch` is the git branch or `None`.
fn welcome_box(
    theme: repl_polish::Theme,
    version: &str,
    model: &str,
    cwd: &str,
    branch: Option<&str>,
    sessions: &[(String, std::path::PathBuf)],
    ephemeral: bool,
) -> String {
    use repl_polish::ColorRole::{Accent, Dim, Error};
    let mut content: Vec<BoxLine> = Vec::new();
    // Brand line: ✓ zen 0.1.0 (check is the essence of the Z-Check logo).
    content.push(vec![
        ("✓ ".to_string(), Some(Accent)),
        ("zen".to_string(), Some(Accent)),
        (format!(" {version}"), Some(Dim)),
    ]);
    content.push(vec![]);
    // Greeting only when there is a previous session for this cwd.
    if !sessions.is_empty() {
        content.push(vec![("Welcome back!".to_string(), None)]);
    }
    let (provider, short) = split_model_id(model);
    let mut model_line: BoxLine = vec![("model  ".to_string(), Some(Dim))];
    model_line.push((short.to_string(), Some(Accent)));
    if !provider.is_empty() {
        model_line.push((format!("  ·  {provider}"), Some(Dim)));
    }
    content.push(model_line);
    content.push(vec![
        ("cwd    ".to_string(), Some(Dim)),
        (cwd.to_string(), None),
    ]);
    if let Some(b) = branch {
        content.push(vec![
            ("branch ".to_string(), Some(Dim)),
            (b.trim().to_string(), None),
        ]);
    }
    if ephemeral {
        content.push(vec![(
            "EPHEMERAL MODE - nothing will be saved".to_string(),
            Some(Error),
        )]);
    }
    // Recent activity, one dim line when a previous session exists.
    if let Some((_, path)) = sessions.first()
        && let Ok(mtime) = path.metadata().and_then(|m| m.modified())
    {
        let local: chrono::DateTime<chrono::Local> = mtime.into();
        content.push(vec![]);
        content.push(vec![(
            format!("Last session {}", local.format("%H:%M")),
            Some(Dim),
        )]);
    }
    content.push(vec![]);
    content.push(vec![(
        "/model to switch · /help for commands".to_string(),
        Some(Dim),
    )]);
    // Width: longest visible line, capped at 60, min 40. The cwd is
    // middle-truncated to fit instead of setting the width.
    let raw_width = content.iter().map(box_line_width).max().unwrap_or(0);
    let width = raw_width.clamp(40, 60);
    // Truncate the cwd line if it still overflows the cap.
    for line in content.iter_mut() {
        let mut over = box_line_width(line).saturating_sub(width);
        while over > 0 {
            // Only the cwd line can overflow (it is the longest value);
            // truncate its plain (unlabelled) segment.
            let mut truncated = false;
            for (text, role) in line.iter_mut() {
                if role.is_none() {
                    let keep = text.chars().count().saturating_sub(over);
                    *text = truncate_middle(text, keep);
                    truncated = true;
                }
            }
            if !truncated {
                break;
            }
            over = box_line_width(line).saturating_sub(width);
        }
    }
    let mut out = String::new();
    out.push_str(&format!("╭{}╮\n", "─".repeat(width + 2)));
    for line in &content {
        out.push_str(&format!("│ {} │\n", render_box_line(theme, line, width)));
    }
    out.push_str(&format!("╰{}╯", "─".repeat(width + 2)));
    out
}

pub async fn run_repl(cli: &Cli, cwd: &Path, home: Option<&Path>) -> Result<()> {
    let mut cfg = crate::settings::resolve_config_with_home(cli, cwd, home)?;
    crate::telemetry::maybe_ping(home, cfg.telemetry.as_deref());
    // The key resolved for the configured route, kept verbatim: a
    // /model round trip through another provider restores this key
    // instead of leaking that provider's key (PR #71 review F1).
    let home_api_key = cfg.api_key.clone();
    // A catalog id is a picker label, not a wire id: route the model
    // to its serving provider (gateway id, base URL, key) so the very
    // first prompt does not fail with the same HTTP 400.
    crate::settings::route_catalog_model(&mut cfg)?;
    // Fail fast before the first prompt when the route needs a key
    // and none is configured (core-perfect phase 1, A1).
    crate::settings::require_api_key_for_route(&cfg)?;
    if cfg.ollama {
        crate::ollama::ensure_ollama_ready(&cfg.base_url, &cfg.model).await?;
    }
    let mut session_id = cli
        .session_id
        .clone()
        .unwrap_or_else(crate::session::new_session_id);

    let transcript_path: Option<std::path::PathBuf> = if cli.ephemeral {
        None
    } else {
        let proj_dir = crate::session::ensure_session_dir(
            home.unwrap_or(&std::env::temp_dir()),
            cwd,
            &session_id,
        )?;
        Some(crate::session::session_path(&proj_dir, &session_id))
    };

    let mut writer = match &transcript_path {
        Some(p) => crate::session::TranscriptWriter::new(p.clone(), &session_id, cwd),
        None => crate::session::TranscriptWriter::ephemeral(&session_id, cwd),
    };

    // v2 welcome box: theme, branch and previous sessions for the
    // greeting / Recent line. The long hint line is first-run-only
    // (returning users already know !cmd / @file / #note).
    // Startup fast path: only the branch is shown, so run just
    // rev-parse. git_info also runs `git status --porcelain` (a second
    // process spawn, slow on Windows) and this caller discards it.
    let branch = crate::git::current_branch(cwd);
    let sessions = home
        .map(|h| crate::session::list_sessions_for_cwd(h, cwd))
        .unwrap_or_default();
    let first_run = sessions.is_empty();
    println!(
        "{}",
        welcome_box(
            repl_polish::Theme::default(),
            env!("CARGO_PKG_VERSION"),
            &cfg.model,
            &cwd.display().to_string(),
            branch.as_deref(),
            &sessions,
            cli.ephemeral
        )
    );
    if first_run {
        println!(
            "Type /help for commands, !cmd for shell, @file to attach files, #note to remember, Ctrl-D to exit. While typing a /command, Tab lists the matches and Esc cancels."
        );
    }

    let assembly = crate::agent_run::assemble(
        cli,
        cwd,
        home,
        &cfg,
        &session_id,
        transcript_path.as_deref(),
    )
    .await?;

    let progress_sink = Arc::new(crate::repl_progress::ReplProgressSink::new());
    let progress: Arc<dyn EventSink> = progress_sink.clone();

    let mut config = build_repl_config(cli, &cfg, cwd);
    let _ = &mut config;
    config.diagnostics_provider = assembly.diagnostics_provider.clone();

    // Flightdeck (Phase 1): the dashboard state, fed by a second sink
    // alongside the existing progress sink. The fan-out delivers every
    // event to both, so the REPL output does not change; subagent
    // events, dropped in the REPL until now (the forward target was
    // never set here), now reach the dashboard.
    let flightdeck_state =
        std::sync::Arc::new(std::sync::Mutex::new(zen_flightdeck::FlightdeckState::new(
            session_id.clone(),
            config.model.clone(),
            config.context_window,
            config.permission_mode,
            flightdeck_autocompact_label(&config),
        )));
    // Flightdeck (Phase 2): the approval bridge. The agent's gate
    // prompter waits on it; the viewer answers through it while open.
    let flightdeck_gate = std::sync::Arc::new(zen_flightdeck::GateBridge::new());
    let flightdeck_sink = zen_flightdeck::FlightdeckSink::new(flightdeck_state.clone());
    let flightdeck_agent_sink: Arc<dyn EventSink> =
        std::sync::Arc::new(zen_flightdeck::FanoutSink::new(vec![
            progress.clone(),
            flightdeck_sink.clone() as Arc<dyn EventSink>,
        ]));
    assembly
        .subagent_sink
        .set(flightdeck_sink.clone() as Arc<dyn EventSink>);
    let llm = crate::eventlog::wrap(
        cfg.gated_llm_client(flightdeck_agent_sink.clone(), home),
        assembly.recorder.as_ref(),
    );

    let base_system_prompt = config.system_prompt.clone();
    if config.permission_mode == zen_core::PermissionMode::Plan {
        config.system_prompt =
            zen_agent::plan::system_prompt_for_mode(&base_system_prompt, config.permission_mode);
    }

    let checkpoints = Arc::new(zen_tools::checkpoint::Checkpoints::new(
        match &transcript_path {
            Some(q) => crate::session::session_scratch_dir(q),
            None => zen_core::ToolContext::new(cwd.to_path_buf(), session_id.clone()).scratch_dir(),
        }
        .join("checkpoints"),
    ));
    let mut agent = zen_agent::Agent::new(
        llm,
        assembly.registry.clone(),
        assembly.permissions.clone(),
        Some(Arc::new(crate::agent_run::ReplPrompter)),
        assembly.hooks.clone(),
        flightdeck_agent_sink.clone(),
        {
            let mut ctx = crate::agent_run::tool_context_public(cwd, &cfg, cli, &session_id);

            ctx.session_dir = transcript_path
                .as_ref()
                .map(|q| crate::session::session_scratch_dir(q));

            ctx.checkpoints = Some(checkpoints.clone());
            ctx
        },
        config,
    );
    agent.journal = assembly
        .recorder
        .clone()
        .map(|r| r as Arc<dyn zen_core::ToolJournal>);
    // Flightdeck (Phase 2): approval questions route to the viewer
    // while it is open, to the terminal otherwise (D4).
    agent.set_async_prompter(Arc::new(crate::agent_run::GatePrompter::new(
        flightdeck_gate.clone(),
    )));

    if agent.config.permission_mode == zen_core::PermissionMode::Plan {
        println!("Plan mode is ON (read-only). Research, then present a plan. /plan toggles it.");
    }

    repl_session_start(&mut agent, &session_id, cwd, &cfg, "startup").await;

    // `ConfigChange` / `FileChanged` hooks are driven by polling: the
    // watchers snapshot mtimes at session start and report each change
    // once per prompt iteration (see hook_watch.rs).
    let mut config_watcher = crate::hook_watch::ConfigWatcher::new(cwd, home, cfg.folder_trusted);
    let mut file_watcher = crate::hook_watch::FileWatcher::new(cwd, &cfg.hooks);

    let mut interrupts = ReplInterrupts::install();
    let mut repl = ReplState {
        session_id: &mut session_id,
        writer: &mut writer,
        mcp_status: assembly.mcp_status.clone(),
        interrupts: interrupts.as_mut(),
        recorder: assembly.recorder.clone(),
        home_api_key,
        // Auto state comes from config resolution, not from model
        // equality: pinning the provider's default model is a pin,
        // not auto (PR #72 review follow-up).
        auto_model: cfg.model_auto,
        goal: None,
        personality: repl_polish::Personality::default(),
        theme: repl_polish::Theme::default(),
        vim_mode: false,
        base_system_prompt,
        pre_plan_mode: zen_core::PermissionMode::Default,
        pending_plan: None,
        scope: crate::doneguard::ScopeGuard::default(),
        scope_seeded: false,
        checkpoints,
        progress: progress_sink.clone(),
        flightdeck: flightdeck_state.clone(),
        flightdeck_gate: flightdeck_gate.clone(),
        model_rows: Vec::new(),
    };

    // Honour -c/-r and a positional prompt: resume first, then run the
    // prompt as the first turn and stay in the session.
    if !cli.ephemeral || cli.resume.is_some() || cli.continue_session {
        match crate::resolve_session_for_repl(cli, cwd, home) {
            Ok(Some(path)) if !cli.fork_session => {
                if let Err(e) = resume_into(path, cwd, &mut agent, &mut repl) {
                    eprintln!("error: {e:#}");
                }
            }
            Ok(Some(path)) => {
                // --fork-session: replay history into a fresh session id
                let keep_id = repl.session_id.clone();
                match crate::eventlog::resume_history(&path) {
                    Ok((_, history)) => {
                        let history = with_hook_context(agent.messages(), history);
                        agent.set_messages(history);
                        println!("forked from {} as {}", path.display(), keep_id);
                    }
                    Err(e) => eprintln!("error: {e:#}"),
                }
            }
            Ok(None) => {}
            Err(e) => return Err(e),
        }
    }
    // Cross-session recall (Phase 2 #13): --recall loads the compacted
    // summaries of prior sessions in this directory ahead of any resumed
    // history. Summaries only, capped at 50 KB, redacted.
    if let (Some(n), Some(h)) = (cli.recall, home) {
        let current = repl.session_id.clone();
        let summaries = crate::recall::recall_summaries(h, cwd, n, Some(current.as_str()));
        if let Some(block) = crate::recall::recall_block(&summaries) {
            let mut msgs = vec![zen_core::ChatMessage::user(block)];
            msgs.extend(agent.messages().iter().cloned());
            agent.set_messages(msgs);
            println!(
                "recalled summaries of {} previous session(s)",
                summaries.len()
            );
        }
    }
    let first_prompt = cli.prompt.join(" ").trim().to_string();
    if !first_prompt.is_empty() {
        match handle_line(
            &first_prompt,
            cli,
            cwd,
            home,
            &mut cfg,
            &mut repl,
            &mut agent,
        )
        .await
        {
            Ok(LineAction::Exit) => {
                crate::agent_run::run_session_end(
                    &agent.hooks,
                    &repl.session_id.clone(),
                    cwd,
                    &cfg,
                    "prompt_input_exit",
                )
                .await;
                println!("bye");
                return Ok(());
            }
            Ok(LineAction::Continue) => {}
            Err(e) => eprintln!("error: {e:#}"),
        }
    }

    let mut reader = crate::repl_input::LineReader::new(home);
    let mut last_interrupt: Option<std::time::Instant> = None;
    loop {
        println!("{}", status_line(repl.theme, &agent.config.model, cwd));
        let prompt = {
            let mut p = repl_polish::prompt_text(repl.theme, &repl.goal);

            let badge =
                crate::planmode::prompt_for(agent.config.permission_mode).trim_end_matches("> ");
            let at = p.rfind('\n').map_or(0, |i| i + 1);
            p.insert_str(at, badge);
            p
        };
        reader.set_vi(repl.vim_mode);
        reader.set_prompt_style(repl.theme);
        reader.set_model_rows(&repl.model_rows);

        // Poll the `ConfigChange` / `FileChanged` watchers before
        // blocking on input, so changes made during the last turn
        // surface before the next prompt.
        poll_hook_watchers(&mut config_watcher, &mut file_watcher, &mut agent).await;

        let line = match reader.read(&prompt) {
            crate::repl_input::ReadOutcome::Line(l) => {
                last_interrupt = None;
                l
            }
            crate::repl_input::ReadOutcome::Eof => break,
            crate::repl_input::ReadOutcome::Interrupted => {
                if last_interrupt
                    .map(|t| t.elapsed() < std::time::Duration::from_secs(2))
                    .unwrap_or(false)
                {
                    eprintln!();
                    std::process::exit(130);
                }
                last_interrupt = Some(std::time::Instant::now());
                eprintln!("(press Ctrl-C again to exit, or Ctrl-D)");
                continue;
            }
        };
        let joined = read_multiline(line, || match reader.read("... ") {
            crate::repl_input::ReadOutcome::Line(next) => Some(next),
            _ => None,
        });
        reader.remember(joined.trim_end_matches(['\n', '\r']));
        let trimmed = joined.trim();
        if trimmed.is_empty() {
            continue;
        }

        match handle_line(trimmed, cli, cwd, home, &mut cfg, &mut repl, &mut agent).await {
            Ok(LineAction::Exit) => break,
            Ok(LineAction::Continue) => {}
            Err(e) => eprintln!("error: {e:#}"),
        }
    }

    let session_id = repl.session_id.clone();
    crate::agent_run::run_session_end(&agent.hooks, &session_id, cwd, &cfg, "prompt_input_exit")
        .await;
    println!("bye");
    Ok(())
}

async fn repl_session_start(
    agent: &mut zen_agent::Agent,
    session_id: &str,
    cwd: &Path,
    cfg: &crate::settings::ResolvedConfig,
    source: &str,
) {
    let hooks = agent.hooks.clone();
    if let Some(ctx) =
        crate::agent_run::run_session_start(&hooks, session_id, cwd, cfg, source).await
    {
        agent.messages.push(zen_core::ChatMessage::user(format!(
            "[SessionStart hook context]\n{}",
            ctx
        )));
    }
}

/// Poll the `ConfigChange` / `FileChanged` watchers once per prompt
/// iteration and fire any hooks whose files changed.
async fn poll_hook_watchers(
    config_watcher: &mut crate::hook_watch::ConfigWatcher,
    file_watcher: &mut crate::hook_watch::FileWatcher,
    agent: &mut zen_agent::Agent,
) {
    use zen_core::HookEvent;
    for (path, source) in config_watcher.poll() {
        // A blocked change is not applied. Zen loads settings once
        // at startup and never hot-reloads, so there is nothing to
        // withhold; the event fires for audit/logging either way.
        let _ = agent
            .hooks
            .run(
                HookEvent::ConfigChange,
                source,
                serde_json::json!({
                    "source": source,
                    "file_path": path.display().to_string(),
                }),
            )
            .await;
    }
    file_watcher.set_dynamic_paths(&agent.dynamic_watch_paths);
    for (path, event) in file_watcher.poll() {
        let target = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let out = agent
            .hooks
            .run(
                HookEvent::FileChanged,
                &target,
                serde_json::json!({
                    "file_path": path.display().to_string(),
                    "event": event,
                }),
            )
            .await;
        if let Some(paths) = out.watch_paths {
            agent.dynamic_watch_paths = paths.iter().map(std::path::PathBuf::from).collect();
            file_watcher.set_dynamic_paths(&agent.dynamic_watch_paths);
        }
        if let Some(text) = out.system_message.filter(|s| !s.trim().is_empty()) {
            eprintln!("[FileChanged] {text}");
        }
    }
}

struct ReplState<'a> {
    session_id: &'a mut String,
    writer: &'a mut crate::session::TranscriptWriter,
    mcp_status: Vec<(String, String)>,
    interrupts: Option<&'a mut ReplInterrupts>,

    recorder: Option<Arc<crate::eventlog::Recorder>>,

    // API key resolved at startup for the configured route; a /model
    // round trip restores it (see apply_model_switch, review F1).
    home_api_key: Option<String>,

    // Auto mode (Leader tin 7962): on by default. A pinned /model
    // switch turns it off; /model auto and /provider turn it back on.
    auto_model: bool,

    goal: Option<String>,

    personality: repl_polish::Personality,

    theme: repl_polish::Theme,

    vim_mode: bool,

    base_system_prompt: String,

    pre_plan_mode: zen_core::PermissionMode,

    pending_plan: Option<String>,

    scope: crate::doneguard::ScopeGuard,

    scope_seeded: bool,

    checkpoints: Arc<zen_tools::checkpoint::Checkpoints>,

    progress: Arc<crate::repl_progress::ReplProgressSink>,

    // Flightdeck (Phase 1): dashboard state shared with the viewer
    // (`/flightdeck`) and fed by the fan-out sink below.
    flightdeck: std::sync::Arc<std::sync::Mutex<zen_flightdeck::FlightdeckState>>,

    // Flightdeck (Phase 2): approval bridge shared by the viewer
    // (which answers with y/a/n while open) and the agent's gate
    // prompter (which waits for the answer).
    flightdeck_gate: std::sync::Arc<zen_flightdeck::GateBridge>,

    // Model rows for /model Tab completion (B2): (short, provider,
    // id), refreshed whenever /model lists them.
    model_rows: Vec<(String, String, String)>,
}

struct ReplInterrupts {
    rx: tokio::sync::mpsc::UnboundedReceiver<()>,
    in_turn: Arc<AtomicBool>,
}

impl ReplInterrupts {
    /// Unix-only interrupt handling; on other platforms this returns None
    /// and turns run uninterrupted. While a turn is running, Ctrl-C
    /// cancels the turn; outside a turn, two presses within 2 seconds exit
    /// with code 130, so a single stray press never kills the session.
    fn install() -> Option<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut sig = signal(SignalKind::interrupt()).ok()?;
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let in_turn = Arc::new(AtomicBool::new(false));
            let flag = in_turn.clone();
            tokio::spawn(async move {
                let mut last: Option<std::time::Instant> = None;
                while sig.recv().await.is_some() {
                    if flag.load(Ordering::SeqCst) {
                        let _ = tx.send(());
                        last = None;
                        continue;
                    }
                    if last
                        .map(|t| t.elapsed() < std::time::Duration::from_secs(2))
                        .unwrap_or(false)
                    {
                        eprintln!();
                        std::process::exit(130);
                    }
                    last = Some(std::time::Instant::now());
                    eprintln!("\n(press Ctrl-C again to exit, or Ctrl-D)");
                }
            });
            Some(Self { rx, in_turn })
        }
        #[cfg(not(unix))]
        {
            None
        }
    }
}

async fn run_turn_interruptible(
    agent: &mut zen_agent::Agent,
    prompt: &str,
    interrupts: Option<&mut ReplInterrupts>,
) -> Option<RunResult> {
    // S9 pattern 3: a friendly thinking status on stderr the moment a turn
    // starts; stderr keeps the stdout answer channel clean.
    eprintln!("Thinking...");
    if let Some(c) = &agent.ctx.checkpoints {
        c.begin_turn(prompt);
    }
    let Some(intr) = interrupts else {
        return Some(agent.run_turn(prompt).await);
    };
    while intr.rx.try_recv().is_ok() {}
    let before = agent.messages().to_vec();
    let pre = crate::agent_run::descendants_of(std::process::id());
    intr.in_turn.store(true, Ordering::SeqCst);
    let abort = agent.abort_handle();
    let out = {
        let turn = agent.run_turn(prompt);
        tokio::pin!(turn);
        tokio::select! {
            r = &mut turn => Some(r),
            _ = intr.rx.recv() => {
                // Embed-seam step 4: end the turn through the abort
                // handle so tools kill their process trees and
                // sub-agents stop cleanly. A second Ctrl-C (or a 5 s
                // overrun) drops the future as before.
                abort.abort();
                tokio::select! {
                    _ = &mut turn => {}
                    _ = intr.rx.recv() => {}
                    _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {}
                }
                crate::agent_run::kill_new_descendants(&pre);
                None
            }
        }
    };

    intr.in_turn.store(false, Ordering::SeqCst);
    if out.is_none() {
        agent.set_messages(before);
        eprintln!("Interrupted.");
    }
    out
}

/// The session-start hook context lives in the message list, and
/// resume replaces that list wholesale with the stored history -
/// silently dropping the context the hook just contributed (bug
/// hunt A B4). Carry any hook-context messages the agent already
/// holds into the resumed list, skipping ones the stored history
/// already contains (the previous session persisted its own).
fn with_hook_context(
    current: &[zen_core::ChatMessage],
    history: Vec<zen_core::ChatMessage>,
) -> Vec<zen_core::ChatMessage> {
    let mut out: Vec<zen_core::ChatMessage> = current
        .iter()
        .filter(|m| {
            m.text_ref()
                .is_some_and(|c| c.starts_with("[SessionStart hook context]"))
        })
        .filter(|m| !history.contains(m))
        .cloned()
        .collect();
    out.extend(history);
    out
}

/// Load a saved transcript into the running REPL (shared by /resume and -c/-r).
fn resume_into(
    path: std::path::PathBuf,
    cwd: &Path,
    agent: &mut zen_agent::Agent,
    repl: &mut ReplState<'_>,
) -> Result<()> {
    let id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();
    let (committed, history) = crate::eventlog::resume_history(&path)?;
    agent.ctx.session_dir = Some(crate::session::session_scratch_dir(&path));
    if let Some(r) = &repl.recorder {
        r.set_path(path.clone());
    }
    *repl.writer = crate::session::TranscriptWriter::new(path, &id, cwd);
    if history != committed
        && let Err(e) = repl.writer.persist_turn(&committed, &history)
    {
        eprintln!("warning: could not write transcript: {}", e);
    }
    agent.set_messages(with_hook_context(agent.messages(), history));
    *repl.session_id = id.clone();
    agent.ctx.session_id = id.clone();
    println!(
        "resumed session {} ({} messages)",
        id,
        agent.messages().len()
    );
    Ok(())
}

/// Join continuation lines into one turn: a trailing `\\` continues on the
/// next line, and a line starting with `"""` opens a block that runs until a
/// line ending with `"""` (or end of input).
fn read_multiline(first: String, mut next: impl FnMut() -> Option<String>) -> String {
    let head = first.trim_end_matches(['\n', '\r']).to_string();
    if let Some(rest) = head.trim_start().strip_prefix("\"\"\"") {
        let mut out = String::new();
        let mut cur = rest.to_string();
        loop {
            if let Some(body) = cur.trim_end().strip_suffix("\"\"\"") {
                out.push_str(body);
                return out;
            }
            out.push_str(&cur);
            out.push('\n');
            match next() {
                Some(l) => cur = l.trim_end_matches(['\n', '\r']).to_string(),
                None => return out,
            }
        }
    }
    let mut out = head;
    while out.trim_end().ends_with('\\') {
        let t = out.trim_end().len() - 1;
        out.truncate(t);
        out.push('\n');
        match next() {
            Some(l) => out.push_str(l.trim_end_matches(['\n', '\r'])),
            None => break,
        }
    }
    out
}

/// One-line close of a REPL turn. `input_tokens` already includes the
/// prompt-cache reads (they are a subset of the prompt tokens the
/// provider reports), so the total counts them; name the cached part
/// instead of silently folding it in.
fn format_turn_summary(duration_ms: u64, usage: &UsageStats) -> String {
    let total = usage.input_tokens + usage.output_tokens;
    if usage.cache_read_input_tokens > 0 {
        format!(
            "Done in {:.1}s - {} tokens used ({} from cache)",
            duration_ms as f64 / 1000.0,
            total,
            usage.cache_read_input_tokens
        )
    } else {
        format!(
            "Done in {:.1}s - {} tokens used",
            duration_ms as f64 / 1000.0,
            total
        )
    }
}

fn print_turn(result: Option<RunResult>) {
    if let Some(r) = result {
        if r.is_error {
            eprintln!("error: {}", r.result);
            // Core-perfect phase 1 (A3): a raw provider error gets its
            // next step right under it instead of leaving the user to
            // guess what a 401 or a 429 means.
            if let Some(hint) = crate::provider_error_hint(&r.result) {
                eprintln!("  hint: {hint}");
            }
        } else if !r.result.is_empty() {
            // Reference-agent-style marker: assistant text is prefixed with ●.
            println!("● {}", r.result);
        }
        // S9 pattern 3: close the turn with the real elapsed time and
        // token total from the run result, on stderr like the rest of
        // the live progress so stdout readers are unaffected.
        eprintln!("{}", format_turn_summary(r.duration_ms, &r.usage));
    }
}

fn init_prompt_with_import_offer(cwd: &std::path::Path) -> String {
    let candidates = zen_ext::detect_import_candidates_with_root(cwd, cwd);
    if candidates.is_empty() {
        return commands::init_prompt();
    }
    println!("Found existing agent memory files:");
    for c in &candidates {
        println!("  {}", c.display());
    }
    print!("Import their content into the new ZEN.md? [y/N] ");
    std::io::Write::flush(&mut std::io::stdout()).ok();
    let mut answer = String::new();
    let yes = std::io::stdin().read_line(&mut answer).is_ok()
        && matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes");
    if yes {
        commands::init_prompt_with_imports(&candidates)
    } else {
        commands::init_prompt()
    }
}

fn prompt_yes_no(question: &str) -> bool {
    use std::io::Write;
    print!("{} [y/N] ", question);
    let _ = std::io::stdout().flush();
    let mut line = String::new();

    match std::io::stdin().read_line(&mut line) {
        Ok(_) => matches!(line.trim().to_lowercase().as_str(), "y" | "yes"),
        Err(_) => false,
    }
}

fn maybe_auto_commit(cwd: &Path, cfg: &crate::settings::ResolvedConfig) {
    if !cfg.auto_commit {
        return;
    }
    // #435: `None` means git status could not be probed (timeout or
    // failure), not a clean tree. Skip the auto-commit rather than
    // silently acting as if nothing changed.
    let Some(files) = crate::git::changed_files(cwd) else {
        eprintln!(
            "warning: could not determine changed files (git status timed out or failed); auto-commit skipped"
        );
        return;
    };
    if files.is_empty() {
        return;
    }
    println!("Changed files:");
    for (status, path) in &files {
        println!("  {} {}", status, path);
    }
    let message = crate::git::suggest_commit_message(&files);
    println!("Suggested message: {}", message);
    if prompt_yes_no("Commit these changes?") {
        match crate::git::stage_and_commit(cwd, &message) {
            Ok(summary) => println!("{}", summary),
            Err(e) => eprintln!("commit failed: {}", e),
        }
    } else {
        println!("commit skipped (use /commit to commit later)");
    }
}

async fn handle_line(
    line: &str,
    cli: &Cli,
    cwd: &Path,
    home: Option<&Path>,
    cfg: &mut crate::settings::ResolvedConfig,
    repl: &mut ReplState<'_>,
    agent: &mut zen_agent::Agent,
) -> Result<LineAction> {
    let clearing = line == "/clear" || line.starts_with("/clear ");
    let before = if clearing {
        vec![]
    } else {
        agent.messages().to_vec()
    };
    if let Some(rest) = line.strip_prefix('!') {
        run_shell_passthrough(rest, cwd, cfg, agent);
        persist(repl.writer, &before, agent);
        return Ok(LineAction::Continue);
    }
    if let Some(note) = line.strip_prefix('#') {
        match zen_ext::append_memory_note(cwd, note) {
            Ok(p) => println!("remembered in {}", p.display()),
            Err(e) => eprintln!("could not append note: {}", e),
        }
        return Ok(LineAction::Continue);
    }
    if line.starts_with('/') {
        let action = handle_slash(line, cli, cwd, home, cfg, repl, agent).await;
        persist(repl.writer, &before, agent);
        return action;
    }

    if repl.pending_plan.is_some() && crate::planmode::is_approve_word(line) {
        let plan = repl.pending_plan.take().unwrap_or_default();
        if let Err(e) = repl.writer.record_plan_approved(&plan) {
            eprintln!("warning: could not record approved plan: {}", e);
        }
        crate::planmode::set_permission_mode(
            &mut agent.config,
            zen_core::PermissionMode::AcceptEdits,
            &repl.base_system_prompt,
        );
        println!("plan approved and recorded - permission mode is now acceptEdits.");
        return Ok(LineAction::Continue);
    }

    if repl.pending_plan.is_some() {
        repl.pending_plan = None;
    }

    if !repl.scope_seeded {
        repl.scope.seed_from_prompt(line, cwd);
        repl.scope_seeded = true;
        agent.config.done_scope = repl.scope.declared.clone();
    }
    let scope_active = !repl.scope.declared.is_empty();
    let turn_start_files = if scope_active {
        crate::doneguard::changed_files(cwd)
    } else {
        Vec::new()
    };
    let usage_before = agent.usage.clone();
    let prompt = match crate::mentions::expand_mentions(line, cwd, cfg.mention_token_budget) {
        Ok(exp) => {
            for f in &exp.files {
                println!("@{} ({} tokens)", f.path, f.tokens);
            }
            for w in &exp.warnings {
                eprintln!("warning: {}", w);
            }
            exp.prompt
        }
        Err(e) => {
            eprintln!("error: {}", e);
            return Ok(LineAction::Continue);
        }
    };
    let result = run_turn_interruptible(agent, &prompt, repl.interrupts.as_deref_mut()).await;
    persist(repl.writer, &before, agent);
    record_turn_cost(home, repl.session_id.as_str(), cfg, agent, &usage_before);
    refresh_flightdeck_after_turn(
        home,
        repl.session_id.as_str(),
        &agent.usage,
        &repl.flightdeck,
    );

    if agent.config.permission_mode == zen_core::PermissionMode::Plan
        && let Some(r) = &result
        && zen_agent::plan::looks_like_plan_exit(&r.result)
    {
        repl.pending_plan = Some(crate::planmode::strip_plan_exit_markers(&r.result));
        println!(
            "Plan ready. Reply `approve` to accept it (exits plan mode → acceptEdits), \
                     or keep chatting to refine."
        );
    }
    if scope_active {
        let after = crate::doneguard::changed_files(cwd);
        let fresh: Vec<String> = after
            .into_iter()
            .filter(|f| !turn_start_files.contains(f))
            .collect();
        let violations = repl.scope.violations(&fresh);
        if !violations.is_empty() {
            eprintln!(
                "[scope guard] {} file(s) changed outside the declared scope ({}): {}.                  Run /scope to adjust the scope.",
                violations.len(),
                repl.scope.declared.join(", "),
                violations.join(", ")
            );
        }
    }
    let finished = result.is_some();
    // Issue #248: the exit marker is an instruction, not plan content.
    // The stripped plan is already stored for approval above; print
    // the same stripped text instead of leaking the marker.
    let mut result = result;
    if let Some(r) = result.as_mut() {
        r.result = crate::planmode::deliver_plan_text(agent.config.permission_mode, &r.result);
    }
    print_turn(result);

    if finished {
        maybe_auto_commit(cwd, cfg);
    }
    Ok(LineAction::Continue)
}

async fn offer_fix_turn(
    prompt: &str,
    what: &str,
    cfg: &crate::settings::ResolvedConfig,
    repl: &mut ReplState<'_>,
    agent: &mut zen_agent::Agent,
) {
    match crate::github::fix_offer_for_mode(cfg.permission_mode) {
        crate::github::FixOffer::Never => {
            println!("(plan mode is read-only: not offering to apply fixes)");
        }
        crate::github::FixOffer::Auto => {
            print_turn(run_turn_interruptible(agent, prompt, repl.interrupts.as_deref_mut()).await);
        }
        crate::github::FixOffer::Ask => {
            eprint!("Address {} with the agent? [y/N] ", what);
            let _ = std::io::stderr().flush();
            let mut answer = String::new();
            if std::io::stdin().read_line(&mut answer).is_ok()
                && matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
            {
                print_turn(
                    run_turn_interruptible(agent, prompt, repl.interrupts.as_deref_mut()).await,
                );
            }
        }
    }
}

/// One row of the `/model` picker: the id plus the facts a person uses
/// to choose (provider, context window, probe latency). `latency_ms` is
/// `None` for rows from the static catalog (never probed).
struct ModelRow {
    id: String,
    provider: String,
    short: String,
    context_window: Option<u32>,
    latency_ms: Option<u64>,
}

impl ModelRow {
    fn from_probe(p: &crate::models::ModelProbe) -> Self {
        let (provider, short) = split_model_id(&p.model);
        ModelRow {
            id: p.model.clone(),
            provider: provider.to_string(),
            short: short.to_string(),
            context_window: p.context_window,
            latency_ms: Some(p.latency_ms),
        }
    }

    fn from_catalog(m: &crate::models::CatalogModel) -> Self {
        let (provider, short) = split_model_id(m.id);
        ModelRow {
            id: m.id.to_string(),
            provider: provider.to_string(),
            short: short.to_string(),
            context_window: Some(m.context_window),
            latency_ms: None,
        }
    }
}

/// Humanise a context window: 1_000_000 -> "1M", 262_144 -> "262K".
fn humanise_context(ctx: Option<u32>) -> String {
    match ctx {
        None => "—".to_string(),
        Some(n) if n >= 1_000_000 => format!("{}M", n / 1_000_000),
        Some(n) if n >= 1_000 => format!("{}K", n / 1_000),
        Some(n) => n.to_string(),
    }
}

/// Model rows the user can pick from in the REPL: the probed pool cache
/// when it matches the current provider, otherwise the static free catalog.
/// The probe data (context window, latency) is threaded through instead of
/// being discarded — the picker shows it.
fn available_model_rows(home: Option<&Path>, base_url: &str) -> (Vec<ModelRow>, Option<String>) {
    if let Some(cache) = crate::models::load_cache(home)
        && cache.base_url == base_url
    {
        let rows: Vec<ModelRow> = cache
            .results
            .iter()
            .filter(|p| p.success)
            .map(ModelRow::from_probe)
            .collect();
        if !rows.is_empty() {
            // `zen models` warns when the probe cache is stale;
            // the picker - the path users actually switch with -
            // used it silently, offering models that may have
            // left the free tier or been renamed (bug hunt A B5).
            let stale = crate::models::cache_is_stale(&cache).then(|| {
                    let age = crate::models::cache_age_secs(&cache).unwrap_or(-1);
                    format!(
                        "warning: models cache is {} old (>24h); run `zen models --refresh` to re-probe",
                        crate::models::human_age(age)
                    )
                });
            return (rows, stale);
        }
    }
    // The catalog fallback shows only what the current provider
    // really serves (catalog by real provider): on the default
    // base the free-pool entries must not appear as pickable
    // models. A custom base has no known provider, so the whole
    // catalog stays rather than excluding models that might serve it.
    let rows = match crate::models::provider_for_base_url(base_url) {
        Some(provider) => crate::models::models_for_provider(provider)
            .into_iter()
            .map(ModelRow::from_catalog)
            .collect(),
        None => crate::models::FREE_MODEL_CATALOG
            .iter()
            .map(ModelRow::from_catalog)
            .collect(),
    };
    (rows, None)
}

/// Whether a picker row is the current model: the stored id, or the gateway
/// id the provider accepts for it. Same rule as format_model_list, so the
/// list marker and the picker default never disagree.
fn is_current_model(current: &str, row: &ModelRow) -> bool {
    row.id == current || crate::models::gateway_model_id(&row.id) == current
}

/// Display labels for the /model picker: short name, provider, context
/// window and probe latency, with the current model marked by a leading
/// marker. Pure formatting so it is unit-testable without a terminal.
fn model_picker_labels(current: &str, rows: &[ModelRow]) -> Vec<String> {
    rows.iter()
        .map(|row| {
            let marker = if is_current_model(current, row) {
                "▸ "
            } else {
                "  "
            };
            let latency = match row.latency_ms {
                Some(ms) => format!("{ms}ms"),
                None => "—".to_string(),
            };
            format!(
                "{marker}{}  {:<10}  {} ctx  {}",
                row.short,
                row.provider,
                humanise_context(row.context_window),
                latency
            )
        })
        .collect()
}

/// Index the picker opens on: the current model, or the first row when the
/// current model is not in the list (unknown id, empty list).
fn model_picker_default_index(current: &str, rows: &[ModelRow]) -> usize {
    rows.iter()
        .position(|row| is_current_model(current, row))
        .unwrap_or(0)
}

/// Map a picker result to a model id: Some(i) picks row i, None
/// (Esc / q) and an out-of-range index pick nothing, so a cancel never
/// changes the model.
fn resolve_picker_selection(selection: Option<usize>, rows: &[ModelRow]) -> Option<String> {
    selection
        .and_then(|i| rows.get(i))
        .map(|row| row.id.clone())
}

/// Whether bare /model opens the arrow-key picker: only on a terminal
/// with at least one row to pick from. Piped input keeps the numbered
/// list so a scripted /model never blocks, and an empty list has
/// nothing to pick. Pure predicate so the four combinations are
/// unit-testable without a terminal.
fn should_open_model_picker(is_terminal: bool, rows: &[ModelRow]) -> bool {
    is_terminal && !rows.is_empty()
}

/// Open the arrow-key /model picker on a terminal: FuzzySelect with the
/// current model pre-selected, substring filtering while typing, arrow keys
/// to move, Enter to pick, Esc to cancel. Returns the picked id, or None
/// on cancel. The caller keeps the numbered list for piped input and as a
/// fallback when the terminal interaction fails.
fn run_model_picker(current: &str, rows: &[ModelRow]) -> Result<Option<String>, dialoguer::Error> {
    let labels = model_picker_labels(current, rows);
    let selection = dialoguer::FuzzySelect::new()
        .with_prompt("Model — ↑↓ move, type to filter, Enter select, Esc cancel")
        .items(&labels)
        .default(model_picker_default_index(current, rows))
        .interact_opt()?;
    Ok(resolve_picker_selection(selection, rows))
}

/// Switch to a model the picker returned, on the same path as /model <name>.
async fn apply_picked_model(
    id: &str,
    cfg: &mut crate::settings::ResolvedConfig,
    agent: &mut zen_agent::Agent,
    repl: &mut ReplState<'_>,
    home: Option<&Path>,
    cwd: &Path,
) {
    match switch_model_with_hooks(ModelSwitchRequest {
        requested: id,
        source: "picker",
        cfg,
        agent,
        repl,
        home,
    })
    .await
    {
        Ok(msg) => {
            // A pinned model turns auto off.
            repl.auto_model = false;
            report_model_switch(cwd, false, &cfg.model, &cfg.base_url, &msg);
        }
        Err(e) => eprintln!("{e}"),
    }
}

/// Everything a model switch with hooks needs: what was requested and
/// where the switch came from, plus the mutable session state the switch
/// touches. One argument so the hook runner needs no
/// `#[allow(clippy::too_many_arguments)]`.
struct ModelSwitchRequest<'a, 'b> {
    requested: &'a str,
    source: &'a str,
    cfg: &'a mut crate::settings::ResolvedConfig,
    agent: &'a mut zen_agent::Agent,
    repl: &'a mut ReplState<'b>,
    home: Option<&'a Path>,
}

/// Run `PreModelSwitch` hooks before a model switch and `PostModelSwitch`
/// after it. A Pre hook may block the switch (exit 2 / decision block /
/// `permissionDecision: "deny"`) or ask the user to confirm it; the Post
/// hook's `additionalContext` is stashed for the next turn. Returns the
/// switch message, or the reason the switch did not happen.
async fn switch_model_with_hooks(req: ModelSwitchRequest<'_, '_>) -> Result<String, String> {
    let ModelSwitchRequest {
        requested,
        source,
        cfg,
        agent,
        repl,
        home,
    } = req;
    use zen_core::HookEvent;
    let from = agent.config.model.clone();
    let context_tokens = zen_core::estimate_tokens(agent.messages());
    let payload = serde_json::json!({
        "from_model": from,
        "to_model": requested,
        "requested_model": requested,
        "source": source,
        "context_tokens": context_tokens,
    });
    let pre = agent
        .hooks
        .run(HookEvent::PreModelSwitch, requested, payload.clone())
        .await;
    if let Some(text) = &pre.system_message {
        agent.sink.emit(zen_core::AgentEvent::SystemMessage {
            event: "PreModelSwitch".into(),
            text: text.clone(),
        });
    }
    if pre.blocked {
        return Err(pre
            .feedback
            .unwrap_or_else(|| format!("model switch to {requested} blocked by hook")));
    }
    match pre.permission_override {
        Some(zen_core::PermissionDecision::Deny(reason)) => return Err(reason),
        Some(zen_core::PermissionDecision::Ask)
            if !prompt_yes_no(&format!("Switch model to {requested}?")) =>
        {
            return Err(format!("model switch to {requested} declined"));
        }
        _ => {}
    }
    let msg = apply_model_switch(
        cfg,
        agent,
        repl.recorder.as_ref(),
        home,
        &repl.home_api_key,
        requested,
    )?;
    let to = agent.config.model.clone();
    fire_post_model_switch(agent, &from, &to, source).await;
    Ok(msg)
}

/// Fire `PostModelSwitch` after the session model changed. The hook's
/// `additionalContext` is stashed for the next turn; `systemMessage` is
/// shown to the user. Used for user-requested switches and for automatic
/// changes (source `"auto"`), which never run `PreModelSwitch`.
async fn fire_post_model_switch(agent: &mut zen_agent::Agent, from: &str, to: &str, source: &str) {
    use zen_core::HookEvent;
    let post = agent
        .hooks
        .run(
            HookEvent::PostModelSwitch,
            to,
            serde_json::json!({
                "from_model": from,
                "to_model": to,
                "requested_model": null,
                "source": source,
                "context_tokens": zen_core::estimate_tokens(agent.messages()),
            }),
        )
        .await;
    if let Some(text) = &post.system_message {
        agent.sink.emit(zen_core::AgentEvent::SystemMessage {
            event: "PostModelSwitch".into(),
            text: text.clone(),
        });
    }
    if let Some(fb) = post.feedback.filter(|s| !s.trim().is_empty()) {
        agent.pending_hook_context.push(fb);
    }
}

/// Numbered model table for `/model`: short name, provider, context
/// window and probe latency, with the current model marked by a leading
/// `▸`. Pure formatting so it is unit-testable without a provider.
fn format_model_list(current: &str, rows: &[ModelRow], auto: bool) -> String {
    let mut out = String::new();
    let (_, current_short) = split_model_id(current);
    let auto_mark = if auto { " (auto)" } else { "" };
    out.push_str(&format!("Models — current: {current_short}{auto_mark}\n"));
    // Drop columns on narrow output: latency first, then context.
    let name_width = rows
        .iter()
        .map(|r| r.short.chars().count())
        .max()
        .unwrap_or(0)
        .clamp(10, 32);
    let row_width = rows
        .iter()
        .map(|r| r.short.chars().count() + r.provider.chars().count())
        .max()
        .unwrap_or(0);
    let show_latency = row_width < 56;
    let show_ctx = row_width < 64;
    for (i, row) in rows.iter().enumerate() {
        // The current model is stored as the gateway id the
        // provider accepts, so a catalog row also matches when its
        // gateway id is the current one.
        let marker = if is_current_model(current, row) {
            "▸ "
        } else {
            "  "
        };
        let latency = match row.latency_ms {
            Some(ms) => format!("{ms}ms"),
            None => "—".to_string(),
        };
        let short = if row.short.chars().count() > name_width {
            let mut s: String = row.short.chars().take(name_width - 1).collect();
            s.push('…');
            s
        } else {
            row.short.clone()
        };
        let mut line = format!(
            "{}{}. {:<name_width$} {:<10}",
            marker,
            i + 1,
            short,
            row.provider,
            name_width = name_width
        );
        if show_ctx {
            line.push_str(&format!(" {:>7} ctx", humanise_context(row.context_window)));
        }
        if show_latency {
            line.push_str(&format!("  {latency:>6}"));
        }
        out.push_str(&line);
        out.push('\n');
    }
    out.push_str("Enter a number, name, or unique part - /model 2, /model nemotron - or press Tab to complete a name\n");
    out
}

/// Resolve a `/model` argument to a model id: a 1-based number picks from
/// the list, otherwise an exact id wins, else a unique substring match.
/// Id matching is case-insensitive: catalog ids are user-facing
/// (`/model DEEPSEEK-V4.1-FLASH`), so casing must not change the meaning.
/// The canonical catalog id is returned, never the user's casing, so the
/// id still matches the catalog downstream.
fn pick_model(arg: &str, rows: &[ModelRow]) -> Result<String, String> {
    if let Ok(n) = arg.parse::<usize>() {
        return match rows.get(n.wrapping_sub(1)) {
            Some(row) => Ok(row.id.clone()),
            None => Err(format!("no model #{} (1-{})", n, rows.len())),
        };
    }
    if let Some(row) = rows.iter().find(|r| r.id.eq_ignore_ascii_case(arg)) {
        return Ok(row.id.clone());
    }
    let needle = arg.to_ascii_lowercase();
    let matches: Vec<&ModelRow> = rows
        .iter()
        .filter(|r| r.id.to_ascii_lowercase().contains(&needle))
        .collect();
    match matches.len() {
        1 => Ok(matches[0].id.clone()),
        0 => Err(format!("no model matches '{arg}'")),
        _ => Err(format!(
            "'{arg}' matches {} models; be more specific",
            matches.len()
        )),
    }
}

/// Switch the REPL to a picked model, routing the request to the
/// provider that actually serves it. A catalog entry carries both its
/// provider and the gateway id the provider accepts; picking one must
/// change the model string, the base URL, the API key and the live
/// backend together - changing only the string is the HTTP 400
/// "Invalid Model Name" bug (the old code sent prefixed ids to
/// the default gateway, and default ids with the wrong shape).
/// Returns the line to print, or an error to print; on error the switch
/// is refused and the previous model and backend stay untouched.
fn apply_model_switch(
    cfg: &mut crate::settings::ResolvedConfig,
    agent: &mut zen_agent::Agent,
    recorder: Option<&Arc<crate::eventlog::Recorder>>,
    home: Option<&Path>,
    home_api_key: &Option<String>,
    id: &str,
) -> Result<String, String> {
    let Some(entry) = crate::models::catalog_entry(id) else {
        // Not a catalog entry (e.g. a probed pool id, already a gateway
        // id for the current provider): only the string changes.
        agent.config.model = id.to_string();
        cfg.model = id.to_string();
        return Ok(format!("model set to {id}"));
    };
    let Some(base_url) = crate::models::provider_base_url(entry.provider) else {
        agent.config.model = entry.gateway_id.to_string();
        cfg.model = entry.gateway_id.to_string();
        return Ok(format!(
            "model set to {} (sending {})",
            id, entry.gateway_id
        ));
    };
    let old_base_url = cfg.base_url.clone();
    let old_key = cfg.api_key.clone();
    // Route model + base URL + key together (shared with the slash
    // `model:` pin and the headless pin path). A refused route (the
    // provider key is unset) leaves everything untouched.
    if let Err(e) = crate::settings::route_to_catalog_entry(cfg, entry, home_api_key) {
        return Err(format!(
            "cannot switch to {id}: {e}; keeping {}",
            agent.config.model
        ));
    }
    if cfg.base_url != old_base_url || cfg.api_key != old_key {
        agent.llm = crate::eventlog::wrap(cfg.gated_llm_client(agent.sink.clone(), home), recorder);
    }
    agent.config.model = entry.gateway_id.to_string();
    // Keep cfg.model in step with what is actually sent, so anything
    // that re-reads it later sees the effective model (review F7).
    cfg.model = entry.gateway_id.to_string();
    Ok(format!(
        "model set to {} (sending {} to {})",
        id, entry.gateway_id, base_url
    ))
}

/// True when the merged hook config defines at least one entry for the
/// event. The worktree handlers use this to decide between the hook path
/// (a configured hook replaces the default git behavior) and the git
/// default; running the hooks cannot tell the two apart because an
/// empty config and `NoHooks` both return a default outcome.
fn worktree_hooks_configured(cfg: &crate::settings::ResolvedConfig, event: &str) -> bool {
    cfg.hooks
        .get(event)
        .and_then(|v| v.as_array())
        .map(|a| !a.is_empty())
        .unwrap_or(false)
}

async fn handle_slash(
    line: &str,
    cli: &Cli,
    cwd: &Path,
    home: Option<&Path>,
    cfg: &mut crate::settings::ResolvedConfig,
    repl: &mut ReplState<'_>,
    agent: &mut zen_agent::Agent,
) -> Result<LineAction> {
    let session_id = repl.session_id.clone();
    let session_id = session_id.as_str();
    let mut it = line.splitn(2, char::is_whitespace);
    let cmd = it.next().unwrap_or("").to_string();
    let arg = it.next().unwrap_or("").trim().to_string();
    match cmd.as_str() {
        "/exit" | "/quit" => Ok(LineAction::Exit),
        "/help" => slash_help(cwd, home, cfg, repl).await,
        "/clear" => slash_clear(cli, cwd, cfg, repl, agent, session_id).await,
        "/compact" => slash_compact(cwd, cfg, agent, session_id, &arg).await,
        "/model" => slash_model(cwd, home, cfg, repl, agent, &arg).await,
        "/provider" => slash_provider(cwd, home, cfg, repl, agent, &arg).await,
        "/btw" => slash_btw(cfg, agent, &arg).await,
        "/cost" => slash_cost(cfg, agent).await,
        "/flightdeck" => slash_flightdeck(repl).await,
        "/quota" => slash_quota(home, cfg).await,
        "/commit" => slash_commit(cwd, &arg).await,
        "/worktree" => slash_worktree(cwd, cfg, agent, session_id, &arg).await,
        "/context" => slash_context(cwd, home, cfg, agent).await,
        "/expand" => slash_expand(repl, &arg).await,
        "/undo" => slash_undo(repl, agent, &arg).await,
        "/diff" => slash_diff(cwd, repl, &arg).await,
        "/terse" => slash_terse(agent).await,
        "/add-dir" => slash_add_dir(cwd, agent, &arg).await,
        "/done" => slash_done(cwd, repl, agent).await,
        "/scope" => slash_scope(cwd, repl, agent, &arg).await,
        "/export" => slash_export(cwd, agent, session_id, &arg).await,
        "/rename" => slash_rename(repl, session_id, &arg).await,
        "/loop" => slash_loop(repl, agent, &arg).await,
        "/goal" => slash_goal(repl, &arg).await,
        "/personality" => slash_personality(repl, agent, &arg).await,
        "/vim" => slash_vim(repl).await,
        "/theme" => slash_theme(repl, &arg).await,
        "/review" | "/init" => {
            slash_review_init(
                SlashCtx {
                    cli,
                    cwd,
                    home,
                    cfg,
                    repl,
                    agent,
                },
                &arg,
                &cmd,
                line,
            )
            .await
        }
        "/map" => slash_map(cli, cwd).await,
        "/map-refresh" => slash_map_refresh(cli, cwd).await,
        "/deep-research" => slash_deep_research(repl, agent, &arg).await,
        "/pr_comments" => slash_pr_comments(cwd, cfg, repl, agent, &arg).await,
        "/ci-fix" => slash_ci_fix(cwd, cfg, repl, agent).await,
        "/status" => slash_status(cli, cfg, repl, agent, session_id).await,
        "/plan" => slash_plan(repl, agent).await,
        "/permissions" => slash_permissions(cfg).await,
        "/config" => slash_config(cwd, cfg, agent, &arg).await,
        "/memory" => slash_memory(cwd, home, cfg).await,
        "/memories" => slash_memories(cwd, home, cfg).await,
        "/todos" => slash_todos(agent).await,
        "/agents" => slash_agents(cli, cwd, home).await,
        "/mcp" => slash_mcp(repl).await,
        "/hooks" => slash_hooks(cfg).await,
        "/skills" => slash_skills(cwd, home, cfg).await,
        "/resume" | "/continue" => slash_resume_continue(cli, cwd, home, repl, agent, &arg).await,
        "/recall" => slash_recall(cli, cwd, home, agent, session_id, &arg).await,
        other => {
            slash_custom_command(
                SlashCtx {
                    cli,
                    cwd,
                    home,
                    cfg,
                    repl,
                    agent,
                },
                session_id,
                line,
                other,
            )
            .await
        }
    }
}

/// The REPL state shared by slash handlers that need most of it.
/// Issue #593: bundling keeps `slash_review_init` and
/// `slash_custom_command` under clippy's seven-argument limit without
/// changing what they receive; handlers that need less keep explicit
/// parameters.
struct SlashCtx<'a, 'r> {
    cli: &'a Cli,
    cwd: &'a Path,
    home: Option<&'a Path>,
    cfg: &'a mut crate::settings::ResolvedConfig,
    repl: &'a mut ReplState<'r>,
    agent: &'a mut zen_agent::Agent,
}

async fn slash_help(
    cwd: &Path,
    home: Option<&Path>,
    cfg: &mut crate::settings::ResolvedConfig,
    repl: &mut ReplState<'_>,
) -> Result<LineAction> {
    println!("Built-in commands:");
    let catalog = commands::slash_command_catalog();
    for group in commands::HELP_GROUP_ORDER {
        println!("{}", repl.theme.paint(repl_polish::ColorRole::Dim, group));
        for (name, desc) in &catalog {
            if commands::help_group(name) == *group {
                println!("  {:<16} {}", name, desc);
            }
        }
    }

    let custom = zen_ext::discover_slash_commands(cwd, home, cfg.folder_trusted);
    if !custom.is_empty() {
        println!("Custom commands and skills:");
        for c in &custom {
            match &c.description {
                Some(d) => println!("  /{}  {}", c.name, d),
                None => println!("  /{}", c.name),
            }
        }
    }
    Ok(LineAction::Continue)
}

async fn slash_clear(
    cli: &Cli,
    cwd: &Path,
    cfg: &mut crate::settings::ResolvedConfig,
    repl: &mut ReplState<'_>,
    agent: &mut zen_agent::Agent,
    session_id: &str,
) -> Result<LineAction> {
    // Core-perfect phase 2 (B6): clearing drops the in-memory
    // conversation. Ask first on a terminal; piped input keeps
    // the old behaviour (a scripted /clear must not eat the
    // next scripted line as its answer).
    if !agent.messages().is_empty()
        && std::io::IsTerminal::is_terminal(&std::io::stdin())
        && !prompt_yes_no(
            "Clear the conversation and start a new session? The transcript stays on disk and can be resumed with /resume.",
        )
    {
        println!("Kept the current conversation.");
        return Ok(LineAction::Continue);
    }
    crate::agent_run::run_session_end(&agent.hooks, session_id, cwd, cfg, "clear").await;
    agent.set_messages(vec![]);

    let new_id = crate::session::new_session_id();
    if cli.ephemeral {
        agent.ctx.session_dir = None;
        *repl.writer = crate::session::TranscriptWriter::ephemeral(&new_id, cwd);
    } else {
        let path = repl
            .writer
            .path
            .as_ref()
            .expect("non-ephemeral writer always has a path")
            .with_file_name(format!("{}.jsonl", new_id));
        agent.ctx.session_dir = Some(crate::session::session_scratch_dir(&path));
        if let Some(r) = &repl.recorder {
            r.set_path(path.clone());
        }
        *repl.writer = crate::session::TranscriptWriter::new(path, &new_id, cwd);
    }
    *repl.session_id = new_id.clone();
    agent.ctx.session_id = new_id.clone();
    repl.goal = None;
    repl_session_start(agent, &new_id, cwd, cfg, "clear").await;
    println!("context cleared, new session: {}", new_id);
    Ok(LineAction::Continue)
}

async fn slash_compact(
    cwd: &Path,
    cfg: &mut crate::settings::ResolvedConfig,
    agent: &mut zen_agent::Agent,
    session_id: &str,
    arg: &str,
) -> Result<LineAction> {
    let focus = if arg.is_empty() { None } else { Some(arg) };
    match agent.compact(focus, "manual").await {
        Ok(()) => {
            println!("context compacted");
            repl_session_start(agent, session_id, cwd, cfg, "compact").await;
        }
        Err(e) => eprintln!("compact failed: {}", e),
    }
    Ok(LineAction::Continue)
}

async fn slash_model(
    cwd: &Path,
    home: Option<&Path>,
    cfg: &mut crate::settings::ResolvedConfig,
    repl: &mut ReplState<'_>,
    agent: &mut zen_agent::Agent,
    arg: &str,
) -> Result<LineAction> {
    let (rows, stale_warning) = available_model_rows(home, &cfg.base_url);
    // Core-perfect phase 2 (B2): keep the listed rows for
    // Tab completion of the /model argument.
    repl.model_rows = rows
        .iter()
        .map(|r| (r.short.clone(), r.provider.clone(), r.id.clone()))
        .collect();
    if let Some(w) = &stale_warning {
        eprintln!("{w}");
    }
    if arg.is_empty() {
        // Bare `/model` on a terminal opens the arrow-key
        // picker (B2); piped input keeps the numbered list
        // so a scripted `/model` never blocks on a prompt.
        if should_open_model_picker(std::io::IsTerminal::is_terminal(&std::io::stdin()), &rows) {
            match run_model_picker(&agent.config.model, &rows) {
                Ok(Some(id)) => {
                    apply_picked_model(&id, cfg, agent, repl, home, cwd).await;
                }
                Ok(None) => {
                    println!("model unchanged (still {})", agent.config.model);
                }
                Err(e) => {
                    eprintln!("model picker failed ({e}); showing the list instead");
                    print!(
                        "{}",
                        format_model_list(&agent.config.model, &rows, repl.auto_model)
                    );
                }
            }
        } else {
            print!(
                "{}",
                format_model_list(&agent.config.model, &rows, repl.auto_model)
            );
        }
    } else if crate::models::is_auto_model(arg) {
        // Auto mode back on (Leader tin 7962): the current
        // provider's best free model.
        match crate::models::provider_for_base_url(&cfg.base_url)
            .and_then(crate::models::provider_default_model)
        {
            Some(entry) => {
                let id = entry.id.to_string();
                match switch_model_with_hooks(ModelSwitchRequest {
                    requested: &id,
                    source: "command",
                    cfg,
                    agent,
                    repl,
                    home,
                })
                .await
                {
                    Ok(msg) => {
                        repl.auto_model = true;
                        report_model_switch(
                            cwd,
                            true,
                            &cfg.model,
                            &cfg.base_url,
                            &format!("{msg} (auto)"),
                        );
                    }
                    Err(e) => eprintln!("{e}"),
                }
            }
            None => {
                eprintln!("auto needs a known provider; the current base URL is custom")
            }
        }
    } else {
        match pick_model(arg, &rows) {
            Ok(id) => {
                match switch_model_with_hooks(ModelSwitchRequest {
                    requested: &id,
                    source: "command",
                    cfg,
                    agent,
                    repl,
                    home,
                })
                .await
                {
                    Ok(msg) => {
                        // A pinned model turns auto off.
                        repl.auto_model = false;
                        report_model_switch(cwd, false, &cfg.model, &cfg.base_url, &msg);
                    }
                    Err(e) => eprintln!("{e}"),
                }
            }
            Err(e) => eprintln!("{e}"),
        }
    }
    Ok(LineAction::Continue)
}

async fn slash_provider(
    cwd: &Path,
    home: Option<&Path>,
    cfg: &mut crate::settings::ResolvedConfig,
    repl: &mut ReplState<'_>,
    agent: &mut zen_agent::Agent,
    arg: &str,
) -> Result<LineAction> {
    // Switch provider (Leader tin 7962): the model resets to
    // the new provider's best free model, and auto turns on.
    // apply_model_switch moves base URL, key and backend
    // together, so the switch cannot strand a model on the
    // wrong gateway (the PR #71 HTTP 400 bug).
    if arg.is_empty() {
        println!(
            "usage: /provider <openrouter> — switch provider; model resets to that provider's best free model"
        );
    } else {
        match crate::models::provider_default_model(arg) {
            Some(entry) => {
                let id = entry.id.to_string();
                match switch_model_with_hooks(ModelSwitchRequest {
                    requested: &id,
                    source: "command",
                    cfg,
                    agent,
                    repl,
                    home,
                })
                .await
                {
                    Ok(msg) => {
                        repl.auto_model = true;
                        // The provider switch also moves the
                        // base URL; persist it alongside `auto`
                        // so a restart lands on the same
                        // provider and its best model.
                        report_model_switch(
                            cwd,
                            true,
                            &cfg.model,
                            &cfg.base_url,
                            &format!("{msg} (auto)"),
                        );
                    }
                    Err(e) => eprintln!("{e}"),
                }
            }
            None => eprintln!("unknown provider '{arg}' (openrouter)"),
        }
    }
    Ok(LineAction::Continue)
}

async fn slash_btw(
    cfg: &mut crate::settings::ResolvedConfig,
    agent: &mut zen_agent::Agent,
    arg: &str,
) -> Result<LineAction> {
    if arg.is_empty() {
        println!(
            "usage: /btw <question> \u{2014} ask a quick side question; the main conversation is untouched"
        );
    } else {
        let model = cfg
            .btw_model
            .clone()
            .unwrap_or_else(|| agent.config.model.clone());
        match crate::btw::run_btw(&agent.llm, &model, arg).await {
            Ok(answer) => {
                if answer.trim().is_empty() {
                    println!("(no answer)");
                } else {
                    println!("{}", answer.trim_end());
                }
            }
            Err(e) => eprintln!("btw failed: {:#}", e),
        }
    }
    Ok(LineAction::Continue)
}

async fn slash_cost(
    cfg: &mut crate::settings::ResolvedConfig,
    agent: &mut zen_agent::Agent,
) -> Result<LineAction> {
    println!(
        "{}",
        commands::cost_report(&agent.usage, &agent.config.model, &cfg.base_url)
    );
    Ok(LineAction::Continue)
}

async fn slash_flightdeck(repl: &mut ReplState<'_>) -> Result<LineAction> {
    // The viewer owns the terminal while it runs; run it on a
    // blocking thread so the REPL's runtime keeps working.
    let state = repl.flightdeck.clone();
    let gate = repl.flightdeck_gate.clone();
    match tokio::task::spawn_blocking(move || zen_flightdeck::run_viewer(state, Some(gate), None))
        .await
    {
        Ok(Ok(())) => {}
        Ok(Err(e)) => eprintln!("flightdeck error: {e:#}"),
        Err(e) => eprintln!("flightdeck error: {e:#}"),
    }
    Ok(LineAction::Continue)
}

async fn slash_quota(
    home: Option<&Path>,
    cfg: &mut crate::settings::ResolvedConfig,
) -> Result<LineAction> {
    let store = home.map(zen_agent::RateGate::default_store_path);
    let key_url = zen_agent::rategate::key_info_url(&cfg.base_url);
    let key = cfg.api_key();
    println!(
        "{}",
        zen_agent::rategate::quota_command_report(
            key_url.as_deref(),
            key,
            store.as_deref(),
            &cfg.rate_gate
        )
        .await
    );
    Ok(LineAction::Continue)
}

async fn slash_commit(cwd: &Path, arg: &str) -> Result<LineAction> {
    // #435: `None` means git status could not be probed (timeout or
    // failure). Refuse to report a clean tree we cannot verify.
    let Some(files) = crate::git::changed_files(cwd) else {
        println!(
            "could not determine changed files (git status timed out or failed); refusing to report a clean tree"
        );
        return Ok(LineAction::Continue);
    };
    if files.is_empty() {
        println!("nothing to commit (working tree clean)");
    } else {
        println!("Changed files:");
        for (status, path) in &files {
            println!("  {} {}", status, path);
        }
        let (message, confirm) = if let Some(m) = arg.strip_prefix("-m ") {
            (m.trim().trim_matches('"').to_string(), false)
        } else if arg.trim() == "-y" {
            (crate::git::suggest_commit_message(&files), false)
        } else {
            (crate::git::suggest_commit_message(&files), true)
        };
        if message.trim().is_empty() {
            eprintln!("usage: /commit [-y | -m \"message\"]");
        } else {
            println!("Message: {}", message);
            let do_commit = !confirm || prompt_yes_no("Commit these changes?");
            if do_commit {
                match crate::git::stage_and_commit(cwd, &message) {
                    Ok(summary) => println!("{}", summary),
                    Err(e) => eprintln!("commit failed: {}", e),
                }
            } else {
                println!("commit cancelled");
            }
        }
    }
    Ok(LineAction::Continue)
}

async fn slash_worktree(
    cwd: &Path,
    cfg: &mut crate::settings::ResolvedConfig,
    agent: &mut zen_agent::Agent,
    session_id: &str,
    arg: &str,
) -> Result<LineAction> {
    let parts: Vec<&str> = arg.split_whitespace().collect();
    match parts.as_slice() {
        [] => {
            let wts = crate::git::list_worktrees(cwd);
            if wts.is_empty() {
                println!("no worktrees (or not a git repo)");
            } else {
                for (p, b, c) in wts {
                    let label = crate::git::read_isolation_record(std::path::Path::new(&p))
                        .map(|r| format!("isolated:{}", r.task))
                        .unwrap_or_else(|| "legacy".to_string());
                    println!("{} [{}] {} {}", p, b, &c[..7.min(c.len())], label);
                }
            }
        }
        ["rm", name] if crate::git::valid_worktree_name(name) => {
            let wt_path = cwd.join(format!(
                "../{}-{}",
                cwd.file_name().and_then(|n| n.to_str()).unwrap_or("repo"),
                name
            ));
            if worktree_hooks_configured(cfg, "WorktreeRemove") {
                // A WorktreeRemove hook owns the cleanup: exit 0
                // counts as removed; a non-zero exit fails the
                // removal when the directory still exists.
                let removed = agent
                    .hooks
                    .run(
                        zen_core::HookEvent::WorktreeRemove,
                        "",
                        serde_json::json!({
                            "worktree_path": wt_path.display().to_string(),
                        }),
                    )
                    .await;
                if !removed.failed || !wt_path.exists() {
                    println!("removed worktree {}", wt_path.display());
                } else {
                    eprintln!("worktree removal failed, kept: {}", wt_path.display());
                }
            } else {
                match crate::git::remove_isolated_worktree(cwd, &wt_path, name) {
                    Ok(()) => println!("removed worktree {}", wt_path.display()),
                    Err(e) => eprintln!("failed: {}", e),
                }
            }
        }
        [name] if crate::git::valid_worktree_name(name) && *name != "rm" => {
            let repo = cwd.file_name().and_then(|n| n.to_str()).unwrap_or("repo");
            let wt_path = cwd.join(format!("../{}-{}", repo, name));
            if worktree_hooks_configured(cfg, "WorktreeCreate") {
                // A WorktreeCreate hook replaces the default git
                // behavior entirely: the hook creates the worktree
                // and returns its path; a failure means no
                // worktree is created.
                let created = agent
                    .hooks
                    .run(
                        zen_core::HookEvent::WorktreeCreate,
                        "",
                        serde_json::json!({ "name": name }),
                    )
                    .await;
                match created.worktree_path {
                    Some(p) if !created.blocked && !created.failed => {
                        let wt = std::path::PathBuf::from(&p);
                        if !crate::git::is_registered_worktree(cwd, &wt) {
                            eprintln!(
                                "failed: WorktreeCreate hook returned {p}, which is not a registered worktree of this repo; not marked isolated"
                            );
                        } else if let Some(record) = crate::git::read_isolation_record(&wt) {
                            if record.task == *name {
                                println!(
                                    "created worktree {p} on branch {name}\ncd to it and run zen there for an isolated session"
                                );
                            } else {
                                eprintln!(
                                    "failed: WorktreeCreate hook returned {p}, isolated for task \"{}\", not \"{name}\"",
                                    record.task
                                );
                            }
                        } else {
                            match crate::git::create_isolation_record(&wt, name, name, session_id) {
                                Ok(_) => println!(
                                    "created worktree {p} on branch {name}\ncd to it and run zen there for an isolated session"
                                ),
                                Err(e) => eprintln!("failed: {e}"),
                            }
                        }
                    }
                    _ => {
                        let reason = created
                            .feedback
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or_else(|| "WorktreeCreate hook did not return a path".into());
                        eprintln!("failed: {reason}");
                    }
                }
            } else {
                match crate::git::create_isolated_worktree(cwd, &wt_path, name, name, session_id) {
                    Ok(p) => println!(
                        "created worktree {} on branch {}\ncd to it and run zen there for an isolated session",
                        p.display(),
                        name
                    ),
                    Err(e) => eprintln!("failed: {}", e),
                }
            }
        }
        _ => eprintln!(
            "usage: /worktree [name] | /worktree rm <name>  (name: letters, digits, - _ .)"
        ),
    }
    Ok(LineAction::Continue)
}

async fn slash_context(
    cwd: &Path,
    home: Option<&Path>,
    cfg: &mut crate::settings::ResolvedConfig,
    agent: &mut zen_agent::Agent,
) -> Result<LineAction> {
    println!(
        "{}",
        commands::context_report(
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
        )
    );
    Ok(LineAction::Continue)
}

async fn slash_expand(repl: &mut ReplState<'_>, arg: &str) -> Result<LineAction> {
    let parsed = if arg.is_empty() {
        Ok(None)
    } else {
        arg.parse::<usize>()
            .map(Some)
            .map_err(|_| "usage: /expand [card-number]")
    };
    match parsed {
        Ok(n) => println!("{}", repl.progress.toggle_expand(n)),
        Err(msg) => println!("{msg}"),
    }
    Ok(LineAction::Continue)
}

async fn slash_undo(
    repl: &mut ReplState<'_>,
    agent: &mut zen_agent::Agent,
    arg: &str,
) -> Result<LineAction> {
    match arg {
        "" | "--force" => undo_last_turn(repl, agent, arg == "--force"),
        _ => eprintln!("usage: /undo [--force]"),
    };
    Ok(LineAction::Continue)
}

async fn slash_diff(cwd: &Path, repl: &mut ReplState<'_>, arg: &str) -> Result<LineAction> {
    let mut staged = false;
    let mut stat = false;
    let mut turn = false;
    let mut unknown: Option<&str> = None;
    for tok in arg.split_whitespace() {
        match tok {
            "--staged" => staged = true,
            "--stat" => stat = true,
            "--turn" | "--last" => turn = true,
            _ => unknown = Some(tok),
        }
    }
    if let Some(flag) = unknown {
        eprintln!("unknown flag '{flag}'; usage: /diff [--staged] [--stat] [--turn]");
    } else if turn {
        match repl
            .checkpoints
            .diff_last_turn(&zen_tools::canonicalize_lenient(cwd))
        {
            None => println!("(no turn has changed files with Write/Edit/MultiEdit yet)"),
            Some((t, diff)) => {
                println!("Turn {} ({}): {} file(s)", t.id, t.label, t.entries.len());
                print!("{diff}");
            }
        }
    } else if !crate::git::is_git_repo(cwd) {
        eprintln!(
            "not a git repository: {}\n/diff needs a git repo; read files directly or run `!git ...` instead.",
            cwd.display()
        );
    } else {
        let mode = if stat {
            crate::git::DiffMode::Stat
        } else if staged {
            crate::git::DiffMode::Staged
        } else {
            crate::git::DiffMode::WorkingTree
        };
        let color = std::io::IsTerminal::is_terminal(&std::io::stdout())
            && !crate::repl_polish::Theme::colors_disabled();
        match crate::git::git_diff(cwd, mode, color) {
            Some(out) if !out.trim().is_empty() => print!("{out}"),
            _ => println!("(no changes)"),
        }

        if !staged && !stat {
            match crate::git::untracked_files(cwd) {
                Some(u) if !u.is_empty() => {
                    println!("\nUntracked files ({}):", u.len());
                    for f in u {
                        println!("  {f}");
                    }
                }
                _ => {}
            }
        }
    }
    Ok(LineAction::Continue)
}

async fn slash_terse(agent: &mut zen_agent::Agent) -> Result<LineAction> {
    let sp = std::mem::take(&mut agent.config.system_prompt);
    if zen_agent::prompt::has_terse_style(&sp) {
        agent.config.system_prompt = zen_agent::prompt::without_terse_style(&sp);
        println!("terse mode off");
    } else {
        agent.config.system_prompt = zen_agent::prompt::with_terse_style(&sp);
        println!("terse mode on");
    }
    Ok(LineAction::Continue)
}

async fn slash_add_dir(cwd: &Path, agent: &mut zen_agent::Agent, arg: &str) -> Result<LineAction> {
    if arg.is_empty() {
        eprintln!("usage: /add-dir <path>");
    } else {
        let p = cwd.join(arg);
        match p.canonicalize() {
            Ok(dir) if dir.is_dir() => {
                if !agent.ctx.extra_dirs.contains(&dir) {
                    agent.ctx.extra_dirs.push(dir.clone());
                    println!("added working directory {}", dir.display());
                    // `DirectoryAdded`: the add already completed;
                    // the hook cannot block it. Its systemMessage
                    // becomes context for the next turn.
                    let added = agent
                        .hooks
                        .run(
                            zen_core::HookEvent::DirectoryAdded,
                            "slash_command",
                            serde_json::json!({
                                "directory": dir.display().to_string(),
                                "source": "slash_command",
                            }),
                        )
                        .await;
                    if let Some(text) = added.system_message.filter(|s| !s.trim().is_empty()) {
                        agent.pending_hook_context.push(text);
                    }
                } else {
                    println!("added working directory {}", dir.display());
                }
            }
            _ => eprintln!("not a directory: {}", p.display()),
        }
    }
    Ok(LineAction::Continue)
}

async fn slash_done(
    cwd: &Path,
    repl: &mut ReplState<'_>,
    agent: &mut zen_agent::Agent,
) -> Result<LineAction> {
    let todos = lock_or_recover(&agent.ctx.todos, "todos").clone();
    let checks = crate::doneguard::run_done_checks(
        cwd,
        &todos,
        &agent.ctx.env,
        agent.ctx.api_key_env.as_deref(),
        &zen_tools::sandbox::SandboxConfig::from_tool_context(&agent.ctx),
    )
    .await;
    let changed = crate::doneguard::changed_files(cwd);
    let violations = repl.scope.violations(&changed);
    let yagni = crate::doneguard::yagni_scan(cwd);
    println!(
        "{}",
        crate::doneguard::format_report(
            cwd,
            &crate::doneguard::DoneReport {
                checks,
                changed,
                scope: repl.scope.declared.clone(),
                scope_violations: violations,
                yagni,
            }
        )
    );
    Ok(LineAction::Continue)
}

async fn slash_scope(
    cwd: &Path,
    repl: &mut ReplState<'_>,
    agent: &mut zen_agent::Agent,
    arg: &str,
) -> Result<LineAction> {
    if arg == "clear" {
        repl.scope.clear();
        agent.config.done_scope.clear();
        println!("scope cleared");
    } else if arg.is_empty() {
        if repl.scope.declared.is_empty() {
            println!("(no declared scope - /scope <glob>... to set one, e.g. /scope src/**)");
        } else {
            println!("scope: {}", repl.scope.declared.join(" "));
            let changed = crate::doneguard::changed_files(cwd);
            let violations = repl.scope.violations(&changed);
            if violations.is_empty() {
                println!("all {} changed file(s) within scope", changed.len());
            } else {
                println!("outside scope: {}", violations.join(", "));
            }
        }
    } else {
        repl.scope
            .set(arg.split_whitespace().map(|s| s.to_string()).collect());
        repl.scope_seeded = true;
        agent.config.done_scope = repl.scope.declared.clone();
        println!("scope set: {}", repl.scope.declared.join(" "));
    }
    Ok(LineAction::Continue)
}

async fn slash_export(
    cwd: &Path,
    agent: &mut zen_agent::Agent,
    session_id: &str,
    arg: &str,
) -> Result<LineAction> {
    let file = if arg.is_empty() {
        format!("zen-session-{}.md", session_id)
    } else {
        arg.to_string()
    };
    let path = cwd.join(&file);
    match std::fs::write(
        &path,
        commands::transcript_markdown(session_id, agent.messages()),
    ) {
        Ok(()) => println!("conversation exported to {}", path.display()),
        Err(e) => eprintln!("export failed: {}", e),
    }
    Ok(LineAction::Continue)
}

async fn slash_rename(repl: &mut ReplState<'_>, session_id: &str, arg: &str) -> Result<LineAction> {
    if arg.is_empty() {
        eprintln!("usage: /rename <name>");
    } else {
        match repl.writer.path.as_ref() {
            Some(p) => match crate::session::append_title(p, session_id, arg) {
                Ok(()) => println!("session renamed to {}", arg),
                Err(e) => eprintln!("rename failed: {}", e),
            },
            None => println!("session rename is unavailable in ephemeral mode"),
        }
    }
    Ok(LineAction::Continue)
}

async fn slash_loop(
    repl: &mut ReplState<'_>,
    agent: &mut zen_agent::Agent,
    arg: &str,
) -> Result<LineAction> {
    match repl_polish::parse_loop_args(arg) {
        Ok((n, prompt)) => {
            for i in 1..=n {
                println!(
                    "{}",
                    repl.theme
                        .paint(repl_polish::ColorRole::Accent, &format!("[loop {i}/{n}]"))
                );
                let result =
                    run_turn_interruptible(agent, &prompt, repl.interrupts.as_deref_mut()).await;
                let failed = result.as_ref().map(|r| r.is_error).unwrap_or(true);
                print_turn(result);
                if failed {
                    eprintln!("loop stopped: iteration {i} failed");
                    break;
                }
            }
        }
        Err(e) => eprintln!("{e}"),
    };
    Ok(LineAction::Continue)
}

async fn slash_goal(repl: &mut ReplState<'_>, arg: &str) -> Result<LineAction> {
    if arg.is_empty() {
        match &repl.goal {
            Some(g) => println!("session goal: {g}"),
            None => println!("(no session goal; set one with /goal <text>)"),
        }
    } else if arg == "clear" {
        repl.goal = None;
        println!("session goal cleared");
    } else {
        repl.goal = Some(arg.to_string());
        println!("session goal set: {arg}");
    }
    Ok(LineAction::Continue)
}

async fn slash_personality(
    repl: &mut ReplState<'_>,
    agent: &mut zen_agent::Agent,
    arg: &str,
) -> Result<LineAction> {
    if arg.is_empty() {
        println!("personality: {}", repl.personality.name());
    } else {
        match repl_polish::Personality::parse(arg) {
            Some(p) => {
                repl.personality = p;
                agent.config.system_prompt =
                    format!("{}{}", repl.base_system_prompt, p.system_suffix());
                println!("personality set to {}", p.name());
            }
            None => eprintln!("unknown personality {arg:?} (concise | normal | detailed)"),
        }
    }
    Ok(LineAction::Continue)
}

async fn slash_vim(repl: &mut ReplState<'_>) -> Result<LineAction> {
    repl.vim_mode = !repl.vim_mode;
    if repl.vim_mode {
        println!("vim keybindings: on (vi editing at the prompt on a terminal)");
    } else {
        println!("vim keybindings: off");
    }
    Ok(LineAction::Continue)
}

async fn slash_theme(repl: &mut ReplState<'_>, arg: &str) -> Result<LineAction> {
    if arg.is_empty() {
        let note = if repl_polish::Theme::colors_disabled() {
            " (NO_COLOR is set: colors disabled)"
        } else {
            ""
        };
        println!("theme: {}{}", repl.theme.name(), note);
    } else {
        match repl_polish::Theme::parse(arg) {
            Some(t) => {
                repl.theme = t;
                if repl_polish::Theme::colors_disabled() && t != repl_polish::Theme::None {
                    println!(
                        "theme set to {}; note: NO_COLOR is set, colors stay disabled",
                        t.name()
                    );
                } else {
                    println!("theme set to {}", t.name());
                }
            }
            None => eprintln!("unknown theme {arg:?} (dark | light | none)"),
        }
    }
    Ok(LineAction::Continue)
}

async fn slash_review_init(
    ctx: SlashCtx<'_, '_>,
    arg: &str,
    cmd: &str,
    line: &str,
) -> Result<LineAction> {
    let SlashCtx {
        cwd,
        home,
        cfg,
        repl,
        agent,
        ..
    } = ctx;
    // `UserPromptExpansion`: a typed slash command expands into a
    // prompt before it reaches the model. A hook may block the
    // expansion or inject context for it.
    let command_name = cmd.trim_start_matches('/');
    let expansion = agent
        .hooks
        .run(
            zen_core::HookEvent::UserPromptExpansion,
            command_name,
            serde_json::json!({
                "expansion_type": "slash_command",
                "command_name": command_name,
                "command_args": arg,
                "prompt": line,
            }),
        )
        .await;
    if expansion.blocked {
        eprintln!(
            "{}",
            expansion
                .feedback
                .unwrap_or_else(|| format!("/{command_name} blocked by hook"))
        );
        return Ok(LineAction::Continue);
    }
    let prompt = if cmd == "/review" {
        commands::review_prompt(arg)
    } else {
        init_prompt_with_import_offer(cwd)
    };
    let mut prompt = prompt;
    if let Some(extra) = expansion.feedback.filter(|s| !s.trim().is_empty()) {
        prompt.push_str("\n\n");
        prompt.push_str(&extra);
    }
    let usage_before = agent.usage.clone();
    let result = run_turn_interruptible(agent, &prompt, repl.interrupts.as_deref_mut()).await;
    record_turn_cost(home, repl.session_id.as_str(), cfg, agent, &usage_before);
    refresh_flightdeck_after_turn(
        home,
        repl.session_id.as_str(),
        &agent.usage,
        &repl.flightdeck,
    );
    print_turn(result);
    Ok(LineAction::Continue)
}

async fn slash_map(cli: &Cli, cwd: &Path) -> Result<LineAction> {
    match crate::repomap::repo_map(cwd, cli.map_tokens) {
        Some(map) => println!("{}", map.text()),
        None => println!("no repo map (no Rust files found, or --repomap-budget 0)"),
    };
    Ok(LineAction::Continue)
}

async fn slash_map_refresh(cli: &Cli, cwd: &Path) -> Result<LineAction> {
    match crate::repomap::repo_map(cwd, cli.map_tokens) {
        Some(map) => {
            println!("{}", map.text());
            if map.truncated {
                println!("[increase --repomap-budget to see more]");
            }
        }
        None => println!("no repo map (no Rust files found, or --repomap-budget 0)"),
    };
    Ok(LineAction::Continue)
}

async fn slash_deep_research(
    repl: &mut ReplState<'_>,
    agent: &mut zen_agent::Agent,
    arg: &str,
) -> Result<LineAction> {
    use crate::deep_research as dr;
    match dr::parse_deep_research_args(arg) {
        Err(e) => eprintln!("{e}"),
        Ok(mut opts) => {
            if opts.max_budget_usd.is_none() {
                opts.max_budget_usd = dr::resolve_budget_usd(None);
            }
            if let Err(e) = dr::check_budget_usd(opts.max_budget_usd, opts.max_subagents) {
                eprintln!("deep-research: {e}");
                return Ok(LineAction::Continue);
            }
            let Some(task) = agent.tools.get("Task") else {
                eprintln!(
                    "deep-research needs the Task tool (sub-agents are disabled in this session)"
                );
                return Ok(LineAction::Continue);
            };
            let angles = dr::research_angles(opts.max_subagents);
            println!(
                "deep-research: spawning {} researcher(s) on \"{}\"",
                angles.len(),
                opts.topic
            );
            let ctx = agent.ctx.clone();
            let model = agent.config.model.clone();
            let findings = dr::fan_out_research(
                &task,
                &ctx,
                &opts.topic,
                &opts,
                &(|s: String| println!("deep-research {s}")),
            )
            .await;
            let ok_count = findings.iter().filter(|f| f.ok).count();
            println!(
                "deep-research: {ok_count}/{} researchers finished ok; synthesizing…",
                findings.len()
            );
            let synth_prompt = dr::synthesis_prompt(&opts.topic, &findings);
            let turn =
                run_turn_interruptible(agent, &synth_prompt, repl.interrupts.as_deref_mut()).await;
            let report = match turn {
                Some(r) if !r.is_error && !r.result.trim().is_empty() => {
                    dr::render_report(&opts.topic, &model, &opts, &findings, &r.result)
                }
                Some(r) => dr::render_fallback_report(
                    &opts.topic,
                    &model,
                    &opts,
                    &findings,
                    &format!(
                        "synthesis turn failed: {}",
                        r.result.chars().take(160).collect::<String>()
                    ),
                ),
                None => {
                    dr::render_fallback_report(&opts.topic, &model, &opts, &findings, "interrupted")
                }
            };
            println!("\n{report}");
        }
    }
    Ok(LineAction::Continue)
}

async fn slash_pr_comments(
    cwd: &Path,
    cfg: &mut crate::settings::ResolvedConfig,
    repl: &mut ReplState<'_>,
    agent: &mut zen_agent::Agent,
    arg: &str,
) -> Result<LineAction> {
    let pr_arg = if arg.is_empty() { None } else { Some(arg) };
    match crate::github::fetch_pr_comments(cwd, pr_arg) {
        Ok(fetched) => {
            println!("{}", crate::github::format_comments_text(&fetched));
            if fetched.total() > 0 {
                offer_fix_turn(
                    &crate::github::pr_fix_prompt(&fetched),
                    "these comments",
                    cfg,
                    repl,
                    agent,
                )
                .await;
            }
        }
        Err(e) => eprintln!("pr_comments failed: {:#}", e),
    }
    Ok(LineAction::Continue)
}

async fn slash_ci_fix(
    cwd: &Path,
    cfg: &mut crate::settings::ResolvedConfig,
    repl: &mut ReplState<'_>,
    agent: &mut zen_agent::Agent,
) -> Result<LineAction> {
    match crate::github::fetch_ci_status(cwd) {
        Ok(status) => {
            if status.failing.is_empty() {
                println!("all CI checks passing on branch {}", status.branch);
            } else {
                println!("{}", crate::github::format_ci_text(&status));
                offer_fix_turn(
                    &crate::github::ci_fix_prompt(&status),
                    "these failures",
                    cfg,
                    repl,
                    agent,
                )
                .await;
            }
        }
        Err(e) => eprintln!("ci-fix failed: {:#}", e),
    };
    Ok(LineAction::Continue)
}

async fn slash_status(
    cli: &Cli,
    cfg: &mut crate::settings::ResolvedConfig,
    repl: &mut ReplState<'_>,
    agent: &mut zen_agent::Agent,
    session_id: &str,
) -> Result<LineAction> {
    println!("model: {}", agent.config.model);
    println!("base_url: {}", cfg.base_url);
    println!("permission_mode: {}", cfg.permission_mode);
    println!("session_id: {}", session_id);
    println!("goal: {}", repl.goal.as_deref().unwrap_or("(none)"));
    println!("personality: {}", repl.personality.name());
    println!("theme: {}", repl.theme.name());
    println!("vim_mode: {}", repl.vim_mode);
    println!("ephemeral: {}", cli.ephemeral);
    if cfg.loaded_sources.is_empty() {
        println!("settings: (none)");
    } else {
        for s in &cfg.loaded_sources {
            println!("settings: {}", s);
        }
    }
    Ok(LineAction::Continue)
}

async fn slash_plan(repl: &mut ReplState<'_>, agent: &mut zen_agent::Agent) -> Result<LineAction> {
    if agent.config.permission_mode == zen_core::PermissionMode::Plan {
        let restore = repl.pre_plan_mode;
        crate::planmode::set_permission_mode(&mut agent.config, restore, &repl.base_system_prompt);
        repl.pending_plan = None;
        println!("plan mode OFF - permission mode: {}", restore.as_str());
    } else {
        repl.pre_plan_mode = agent.config.permission_mode;
        crate::planmode::set_permission_mode(
            &mut agent.config,
            zen_core::PermissionMode::Plan,
            &repl.base_system_prompt,
        );
        repl.pending_plan = None;
        println!(
            "plan mode ON - read-only. Research with the available tools, then present \
             a plan ending with `ExitPlanMode`. /plan again to exit without approving."
        );
    }
    Ok(LineAction::Continue)
}

async fn slash_permissions(cfg: &mut crate::settings::ResolvedConfig) -> Result<LineAction> {
    println!("allow: {:?}", cfg.permissions.allow);
    println!("ask:   {:?}", cfg.permissions.ask);
    println!("deny:  {:?}", cfg.permissions.deny);
    println!("mode:  {}", cfg.permission_mode);
    Ok(LineAction::Continue)
}

async fn slash_config(
    cwd: &Path,
    cfg: &mut crate::settings::ResolvedConfig,
    agent: &mut zen_agent::Agent,
    arg: &str,
) -> Result<LineAction> {
    if arg.is_empty() {
        println!("model: {}", agent.config.model);
        println!("permission_mode: {}", cfg.permission_mode);
        println!("base_url: {}", cfg.base_url);
        println!(
            "autoCompact: {}",
            cfg.auto_compact
                .as_ref()
                .map(|v| v.to_string())
                .unwrap_or_else(|| "true".into())
        );
        println!("set a value with /config key=value (saved to .zen/settings.local.json)");
    } else if let Some((k, v)) = arg.split_once('=') {
        match save_local_setting(cwd, k.trim(), v.trim()) {
            Ok(p) => println!(
                "saved {} = {} to {} (applies to new sessions)",
                k.trim(),
                v.trim(),
                p.display()
            ),
            Err(e) => eprintln!("could not save setting: {}", e),
        }
    } else {
        eprintln!("usage: /config key=value");
    }
    Ok(LineAction::Continue)
}

async fn slash_memory(
    cwd: &Path,
    home: Option<&Path>,
    cfg: &mut crate::settings::ResolvedConfig,
) -> Result<LineAction> {
    for (p, _) in zen_ext::memory_files_with_root_and_excludes(
        cwd,
        home,
        cwd,
        &cfg.zen_md_excludes,
        cfg.folder_trusted,
    ) {
        println!("{}", p.display());
    }
    Ok(LineAction::Continue)
}

async fn slash_memories(
    cwd: &Path,
    home: Option<&Path>,
    cfg: &mut crate::settings::ResolvedConfig,
) -> Result<LineAction> {
    println!(
        "{}",
        zen_ext::memories_report_with_root_and_excludes(
            cwd,
            home,
            cwd,
            &cfg.zen_md_excludes,
            cfg.folder_trusted,
        )
    );
    Ok(LineAction::Continue)
}

async fn slash_todos(agent: &mut zen_agent::Agent) -> Result<LineAction> {
    let todos = lock_or_recover(&agent.ctx.todos, "todos").clone();
    if todos.is_empty() {
        println!("(no todos)");
    } else {
        println!("● Todos");
        for t in todos {
            let box_char = if t.status == "completed" {
                "☑"
            } else {
                "□"
            };
            println!("└ {box_char} {}", t.content);
        }
    }
    Ok(LineAction::Continue)
}

async fn slash_agents(cli: &Cli, cwd: &Path, home: Option<&Path>) -> Result<LineAction> {
    let agents = zen_mcp::load_agents(cwd, home, cli.agents.as_deref())?;
    for a in agents {
        println!("{}: {}", a.name, a.description);
    }
    Ok(LineAction::Continue)
}

async fn slash_mcp(repl: &mut ReplState<'_>) -> Result<LineAction> {
    println!("{}", commands::mcp_report(&repl.mcp_status));
    Ok(LineAction::Continue)
}

async fn slash_hooks(cfg: &mut crate::settings::ResolvedConfig) -> Result<LineAction> {
    if cfg.hooks.as_object().map(|o| o.is_empty()).unwrap_or(true) {
        println!("(no hooks)");
    } else {
        println!("{}", serde_json::to_string_pretty(&cfg.hooks)?);
    }
    Ok(LineAction::Continue)
}

async fn slash_skills(
    cwd: &Path,
    home: Option<&Path>,
    cfg: &mut crate::settings::ResolvedConfig,
) -> Result<LineAction> {
    let skills = zen_ext::discover_skills(cwd, home, cfg.folder_trusted);
    if skills.is_empty() {
        println!("(no skills)");
    } else {
        for s in skills {
            println!("{}: {}", s.name, s.description);
        }
    }
    Ok(LineAction::Continue)
}

async fn slash_resume_continue(
    cli: &Cli,
    cwd: &Path,
    home: Option<&Path>,
    repl: &mut ReplState<'_>,
    agent: &mut zen_agent::Agent,
    arg: &str,
) -> Result<LineAction> {
    if cli.ephemeral {
        println!("cannot resume sessions in ephemeral mode (nothing is persisted)");
        return Ok(LineAction::Continue);
    }
    let home_dir = home
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    let sessions = crate::session::list_sessions_for_cwd(&home_dir, cwd);
    if arg.is_empty() {
        if sessions.is_empty() {
            println!("(no previous sessions)");
        } else {
            println!("Available sessions (/resume <id|name>):");
            for (id, path) in sessions {
                match crate::session::session_title(&path) {
                    Some(t) => println!("  {}  {}", id, t),
                    None => println!("  {}", id),
                }
            }
        }
    } else {
        let found = crate::session::find_session_path(&home_dir, arg).or_else(|| {
            sessions
                .into_iter()
                .find(|(_, p)| crate::session::session_title(p).as_deref() == Some(arg))
                .map(|(_, p)| p)
        });
        match found {
            Some(path) => {
                resume_into(path, cwd, agent, repl)?;
            }
            None => eprintln!("no session found: {}", arg),
        }
    }
    Ok(LineAction::Continue)
}

async fn slash_recall(
    cli: &Cli,
    cwd: &Path,
    home: Option<&Path>,
    agent: &mut zen_agent::Agent,
    session_id: &str,
    arg: &str,
) -> Result<LineAction> {
    if cli.ephemeral {
        println!("cannot recall sessions in ephemeral mode (nothing is persisted)");
        return Ok(LineAction::Continue);
    }
    let n = match crate::recall::parse_recall_count(arg) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("{e}");
            return Ok(LineAction::Continue);
        }
    };
    let home_dir = home
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    let summaries = crate::recall::recall_summaries(&home_dir, cwd, n, Some(session_id));
    if let Some(block) = crate::recall::recall_block(&summaries) {
        let mut msgs = vec![zen_core::ChatMessage::user(block)];
        msgs.extend(agent.messages().iter().cloned());
        agent.set_messages(msgs);
        println!(
            "recalled summaries of {} previous session(s)",
            summaries.len()
        );
    } else {
        println!("(no previous session summaries to recall)");
    }
    Ok(LineAction::Continue)
}

async fn slash_custom_command(
    ctx: SlashCtx<'_, '_>,
    session_id: &str,
    line: &str,
    other: &str,
) -> Result<LineAction> {
    let SlashCtx {
        cli,
        cwd,
        home,
        cfg,
        repl,
        agent,
    } = ctx;
    let name = other.trim_start_matches('/');

    if zen_ext::find_slash_command(cwd, home, cfg.folder_trusted, name).is_some() {
        let (expanded, slash_cmd) =
            crate::agent_run::expand_slash_prompt_cmd(cli, cwd, home, line, cfg, session_id)?;

        let saved_model = agent.config.model.clone();
        let saved_perms = agent.permissions.clone();
        // A slash `model:` pin routes for this turn only; the
        // startup route is restored after the turn (below).
        let saved_base_url = cfg.base_url.clone();
        let saved_api_key = cfg.api_key.clone();
        let saved_cfg_model = cfg.model.clone();
        let saved_llm = agent.llm.clone();
        if let Some(c) = &slash_cmd {
            if let Some(m) = c
                .model
                .as_ref()
                .filter(|m| !m.is_empty() && *m != "inherit")
            {
                // Route the pin like /model for this turn only:
                // model + base URL + key + live backend together.
                // A refused route (the provider key is unset)
                // prints the reason and skips the turn instead
                // of sending the id to the wrong gateway.
                if let Err(e) = switch_model_with_hooks(ModelSwitchRequest {
                    requested: m,
                    source: "command",
                    cfg,
                    agent,
                    repl,
                    home,
                })
                .await
                {
                    eprintln!("{e}");
                    return Ok(LineAction::Continue);
                }
            }
            if !c.allowed_tools.is_empty() {
                agent.permissions =
                    crate::agent_run::build_permissions_with(cwd, cfg, cli, &c.allowed_tools);
            }
        }
        let usage_before = agent.usage.clone();
        let result = run_turn_interruptible(agent, &expanded, repl.interrupts.as_deref_mut()).await;
        record_turn_cost(home, repl.session_id.as_str(), cfg, agent, &usage_before);
        refresh_flightdeck_after_turn(
            home,
            repl.session_id.as_str(),
            &agent.usage,
            &repl.flightdeck,
        );
        let pinned = agent.config.model.clone();
        cfg.base_url = saved_base_url;
        cfg.api_key = saved_api_key;
        cfg.model = saved_cfg_model;
        agent.llm = saved_llm;
        agent.config.model = saved_model.clone();
        agent.permissions = saved_perms;
        // Restoring the startup route is an automatic model
        // change: PostModelSwitch only, no Pre hook.
        if pinned != saved_model {
            fire_post_model_switch(agent, &pinned, &saved_model, "auto").await;
        }
        print_turn(result);
    } else {
        eprintln!("unknown command: {}", other);
    }
    Ok(LineAction::Continue)
}

/// Exclusive lock for the `.zen/settings.local.json` read-modify-write
/// (issue #469). The lock is an `flock` on a dedicated file that is never
/// renamed or read as data, so it stays valid across settings rewrites -
/// the same pattern `zen_core::secret` uses for its store lock (issue
/// #319). It is held across the whole read-modify-write, so two sessions
/// (or threads) saving at the same moment serialize instead of racing:
/// without it the last rename won the whole document and silently
/// dropped the other writer's keys. Released when the guard drops; a
/// crashed holder releases it with the process, so it can never stick.
struct SettingsLock {
    _file: std::fs::File,
}

/// Whether a failed `try_lock_exclusive` means the lock is held by
/// another process (retry until the deadline) rather than a hard error
/// (fail at once). Unix reports contention as WouldBlock; Windows
/// reports it as ERROR_LOCK_VIOLATION (raw OS error 33), which std
/// maps to ErrorKind::Other instead of WouldBlock (issue #319).
/// A pure function so the classification itself is unit-testable with
/// synthetic errors (PR #574): the two mutants on this guard are
/// killed by the `is_lock_contention_*` tests, not by an exclusion
/// in .cargo/mutants.toml.
fn is_lock_contention(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::WouldBlock || e.raw_os_error() == Some(33)
}

/// Acquire the settings lock, retrying contention until the deadline
/// and failing at once on a hard error. The lock attempt is a closure
/// so the retry decision itself is unit-testable with synthetic errors
/// (PR #574): the `lock_with_retry_*` tests inject a hard error and a
/// contended-then-free sequence, which pins the call-site guard
/// `is_lock_contention(&e)` - a mutant replacing that guard with
/// `true` survives the `is_lock_contention_*` tests, because those
/// only classify the error and never reach the call site.
fn lock_with_retry(
    mut attempt: impl FnMut() -> std::io::Result<()>,
    lock_path: &Path,
) -> Result<()> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match attempt() {
            Ok(()) => return Ok(()),
            // Contention means retry until the deadline; anything else
            // is a hard error (see is_lock_contention).
            Err(e) if is_lock_contention(&e) => {
                if std::time::Instant::now() >= deadline {
                    anyhow::bail!("settings.local.json is locked by another process; try again");
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(e) => {
                return Err(anyhow::anyhow!("cannot lock {}: {e}", lock_path.display()));
            }
        }
    }
}

/// Acquire the settings lock, waiting a bounded time.
fn lock_local_settings(parent: &Path) -> Result<SettingsLock> {
    use fs2::FileExt;
    let lock_path = parent.join("settings.local.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        // The file only carries the flock; its content is never read
        // or written, so it must not be truncated on open.
        .truncate(false)
        .open(&lock_path)?;
    lock_with_retry(|| file.try_lock_exclusive(), &lock_path)?;
    Ok(SettingsLock { _file: file })
}

fn save_local_setting(cwd: &Path, key: &str, value: &str) -> Result<std::path::PathBuf> {
    save_local_settings(cwd, &[(key, value)])
}

/// Write several keys to `.zen/settings.local.json` in a single
/// read-modify-write, so a `/model` switch records the model and its
/// base URL together (neither lands without the other).
fn save_local_settings(cwd: &Path, entries: &[(&str, &str)]) -> Result<std::path::PathBuf> {
    for (key, _) in entries {
        if key.is_empty() {
            anyhow::bail!("empty key");
        }
    }
    let path = cwd.join(".zen").join("settings.local.json");
    // `path` is `cwd/.zen/settings.local.json`, so its parent (`.zen`) always exists.
    let parent = cwd.join(".zen");
    std::fs::create_dir_all(&parent)?;
    // Issue #469: hold the lock across the whole read-modify-write.
    // Reading first and locking only for the write would still lose
    // the other writer's keys - the read itself must be inside the
    // critical section, so every writer sees the previous writer's
    // keys before adding its own.
    let _lock = lock_local_settings(&parent)?;
    let mut obj = match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str::<serde_json::Value>(&text)
            .map_err(|e| anyhow::anyhow!("{} is not valid JSON: {}", path.display(), e))?,
        Err(_) => serde_json::json!({}),
    };
    let map = obj
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("{} is not a JSON object", path.display()))?;
    for &(key, value) in entries {
        let parsed =
            serde_json::from_str(value).unwrap_or_else(|_| serde_json::Value::String(value.into()));
        map.insert(key.to_string(), parsed);
    }
    // Write a sibling temp file and rename it over the live path -
    // the atomic pattern models::save_cache already uses. A crash
    // mid-write or a second session saving at the same moment can no
    // longer leave settings.local.json torn or interleaved, which
    // used to disable the whole local settings layer until the user
    // repaired the file by hand (bug hunt C F7). The temp name is
    // unique per write (pid + sequence) so concurrent writers -
    // threads or processes - never share one temp file.
    static SAVE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SAVE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = parent.join(format!(
        "settings.local.json.{}-{}.tmp",
        std::process::id(),
        seq
    ));
    std::fs::write(&tmp, serde_json::to_string_pretty(&obj)? + "\n")?;
    std::fs::rename(&tmp, &path)?;
    // The ConfigChange watcher must not fire for a save this session
    // just made itself (see hook_watch.rs).
    crate::hook_watch::note_self_write(&path);
    Ok(path)
}
/// Record a successful `/model` or `/provider` switch in
/// `.zen/settings.local.json`, so the next `zen` run starts on it.
/// `auto` saves the literal `auto` (auto mode stays on); otherwise the
/// gateway id in `model` is saved. The base URL is saved alongside the
/// model: without it a cross-provider switch breaks after restart (the
/// saved model reaches the wrong gateway), and `auto` silently loses
/// its provider. A write failure is reported but never refuses the
/// in-memory switch.
pub(crate) fn save_model_choice(
    cwd: &Path,
    auto: bool,
    model: &str,
    base_url: &str,
) -> Result<std::path::PathBuf> {
    save_local_settings(
        cwd,
        &[
            ("model", if auto { "auto" } else { model }),
            ("baseUrl", base_url),
        ],
    )
}

/// Env vars outrank the settings file on the next run, so a saved
/// /model choice is shadowed while one of them is set - the
/// confirmation must say so instead of promising persistence the
/// next run will not honor (bug hunt A B6).
pub(crate) fn env_shadow_note() -> Option<String> {
    let shadowed: Vec<&str> = ["ZEN_MODEL", "ZEN_BASE_URL"]
        .into_iter()
        .filter(|k| std::env::var(k).is_ok_and(|v| !v.trim().is_empty()))
        .collect();
    if shadowed.is_empty() {
        None
    } else {
        Some(format!(
            "; note: {} will override this on the next run",
            shadowed.join(" and ")
        ))
    }
}

fn report_model_switch(cwd: &Path, auto: bool, model: &str, base_url: &str, msg: &str) {
    match save_model_choice(cwd, auto, model, base_url) {
        Ok(path) => {
            let note = env_shadow_note().unwrap_or_default();
            println!("{msg} (saved to {}{note})", path.display())
        }
        Err(e) => eprintln!("{msg} (could not save model choice: {e})"),
    }
}

fn build_repl_config(
    cli: &Cli,
    cfg: &crate::settings::ResolvedConfig,
    cwd: &Path,
) -> zen_agent::AgentConfig {
    let mut config = zen_agent::AgentConfig {
        model: cfg.model.clone(),
        fallback_models: cfg.fallback_models.clone(),
        system_prompt: crate::build_system_prompt(cli, cwd, None, &cfg.zen_md_excludes)
            .unwrap_or_default(),
        max_turns: cfg.max_turns.max(1),
        loop_stuck_k: cfg.loop_stuck_k,
        permission_mode: crate::agent_run::core_mode(cfg.permission_mode),
        tool_timeouts: cfg.tool_timeouts.clone(),
        max_continuations: cfg.max_continuations,
        tool_bundle: crate::agent_run::resolve_tool_bundle(cli, cfg),
        max_parallel_tool_calls: cfg.max_parallel_tool_calls,
        ..Default::default()
    };
    // Bug hunt B2, direction (a): the window tracks the catalog model
    // and the threshold tracks the window (80%), instead of the
    // `AgentConfig::default` 128k / 100k pair.
    let context_window = crate::models::effective_context_window(cfg.context_window, &cfg.model);
    config.context_window = context_window;
    config.auto_compact_threshold = crate::agent_run::resolve_auto_compact_threshold(
        cli.autocompact.as_deref(),
        cfg.auto_compact.as_ref(),
        context_window,
    );
    crate::agent_run::apply_verify_settings(&mut config, cfg, true);
    config.budget = crate::budget::resolve_budget(
        cli.max_budget_usd,
        cli.budget_warn_at,
        cfg.max_budget_usd,
        cfg.budget_warn_at,
    );
    config
}

fn run_shell_passthrough(
    cmd: &str,
    cwd: &Path,
    cfg: &crate::settings::ResolvedConfig,
    agent: &mut zen_agent::Agent,
) {
    let cmd = cmd.trim();
    if cmd.is_empty() {
        eprintln!("usage: !<shell command>");
        return;
    }
    match crate::mentions::decide_shell(
        &agent.permissions,
        agent.prompter.as_ref(),
        &agent.ctx,
        cmd,
    ) {
        crate::mentions::ShellDecision::Denied(reason) => {
            eprintln!("!{}: {}", cmd, reason);
        }
        crate::mentions::ShellDecision::Run => {
            let out = crate::mentions::run_shell_command(cmd, cwd, &cfg.env);
            print!("{}", out.combined);
            if !out.success {
                eprintln!("(exit {})", out.exit_code);
            }
            agent.messages.push(zen_core::ChatMessage::user(
                crate::mentions::shell_passthrough_record(cmd, &out),
            ));
        }
    }
}

fn undo_last_turn(repl: &mut ReplState<'_>, agent: &mut zen_agent::Agent, force: bool) {
    use zen_tools::checkpoint::UndoError;
    // Core-perfect phase 2 (B7): /undo deletes files the turn created,
    // so show what it is about to do and ask first on a terminal.
    // Piped input keeps the old behaviour (a scripted /undo must not
    // eat the next scripted line as its answer).
    if std::io::IsTerminal::is_terminal(&std::io::stdin())
        && let Some(preview) = repl.checkpoints.preview_last_turn()
        && (!preview.restored.is_empty()
            || !preview.removed.is_empty()
            || !preview.skipped.is_empty())
    {
        let head = if preview.label.is_empty() {
            format!("Undo turn {}", preview.turn_id)
        } else {
            format!("Undo turn {} \"{}\"", preview.turn_id, preview.label)
        };
        println!("{head} will:");
        for p in &preview.restored {
            println!("  restore {}", p.display());
        }
        for p in &preview.removed {
            println!("  delete {} (created in that turn)", p.display());
        }
        for (p, why) in &preview.skipped {
            println!("  NOT restore {} ({})", p.display(), why);
        }
        if !prompt_yes_no("Undo this turn?") {
            println!("Kept the files as they are.");
            return;
        }
    }
    match repl.checkpoints.undo(force) {
        Ok(r) => {
            let mut lines = Vec::new();
            for p in &r.restored {
                lines.push(format!("restored {}", p.display()));
            }
            for p in &r.removed {
                lines.push(format!("deleted {} (created in that turn)", p.display()));
            }
            for (p, why) in &r.skipped {
                lines.push(format!("NOT restored {} ({})", p.display(), why));
            }
            let head = if r.label.is_empty() {
                format!("Undid turn {}", r.turn_id)
            } else {
                format!("Undid turn {} \"{}\"", r.turn_id, r.label)
            };
            println!("{head}:");
            for l in &lines {
                println!("  {l}");
            }
            println!("(changes made through Bash are not undone)");
            agent.messages.push(zen_core::ChatMessage::user(format!(
                "[/undo] The user undid the file changes of an earlier turn ({}). Files are back \
                 to their content before that turn; read them again before editing:\n{}",
                if r.label.is_empty() {
                    format!("turn {}", r.turn_id)
                } else {
                    format!("\"{}\"", r.label)
                },
                lines.join("\n")
            )));
        }
        Err(e @ UndoError::Nothing) => println!("{e}"),
        Err(e) => eprintln!("{e}"),
    }
}

fn persist(
    writer: &mut crate::session::TranscriptWriter,
    before: &[zen_core::ChatMessage],
    agent: &zen_agent::Agent,
) {
    if let Err(e) = writer.persist_turn(before, agent.messages()) {
        eprintln!("warning: could not write transcript: {}", e);
    }
    // A poisoned lock anywhere in the process marks the session
    // degraded; flush the transcript explicitly so nothing written so
    // far is left buffered when the user saves and restarts.
    if zen_core::lock_recovery::is_degraded() {
        writer.flush();
    }
}

pub type ReplSink = Arc<dyn EventSink>;

fn record_turn_cost(
    home: Option<&Path>,
    session_id: &str,
    cfg: &crate::settings::ResolvedConfig,
    agent: &zen_agent::Agent,
    before: &zen_core::UsageStats,
) {
    let delta_in = agent.usage.input_tokens.saturating_sub(before.input_tokens);
    let delta_out = agent
        .usage
        .output_tokens
        .saturating_sub(before.output_tokens);
    crate::cost::record(
        home,
        session_id,
        &agent.config.model,
        &cfg.base_url,
        delta_in,
        delta_out,
    );
}

/// Dashboard label for the autocompact setting: "auto" when the
/// resolved threshold is the 80%-of-window default, "off" when
/// compaction is disabled, else the numeric threshold.
fn flightdeck_autocompact_label(config: &zen_agent::AgentConfig) -> String {
    match config.auto_compact_threshold {
        None => "off".to_string(),
        Some(t) if t == config.context_window * 80 / 100 => "auto".to_string(),
        Some(t) => t.to_string(),
    }
}

/// Refresh the dashboard's exact numbers after a turn: cumulative
/// usage from the agent plus the session cost from the ledger.
/// Called after `record_turn_cost` at every turn site that records
/// cost; turns that do not record cost (github fix offer, /loop)
/// still feed the dashboard live events, so only the exact-cost
/// refresh lags there until the next recorded turn.
fn refresh_flightdeck_after_turn(
    home: Option<&Path>,
    session_id: &str,
    usage: &zen_core::UsageStats,
    flightdeck: &std::sync::Arc<std::sync::Mutex<zen_flightdeck::FlightdeckState>>,
) {
    let cost_usd = home
        .and_then(|h| crate::cost::load(h, session_id))
        .map(|ledger| {
            let summary = crate::cost::summarize(session_id, &ledger.entries);
            if summary.unknown_pricing.is_empty() {
                Some(summary.total_cost_usd)
            } else {
                None
            }
        })
        .unwrap_or(None);
    flightdeck
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .note_turn_result(usage, cost_usd);
}

#[cfg(test)]
mod flightdeck_label_tests {
    use super::*;

    /// The autocompact label is the only place the resolved threshold
    /// becomes display text: without this test, a mutant replacing
    /// the whole function with an empty or garbage string, or
    /// flipping the 80% guard, goes uncaught.
    #[test]
    fn autocompact_label_off_auto_and_number() {
        let mut cfg = zen_agent::AgentConfig {
            context_window: 128_000,
            auto_compact_threshold: None,
            ..Default::default()
        };
        assert_eq!(flightdeck_autocompact_label(&cfg), "off");
        cfg.auto_compact_threshold = Some(128_000 * 80 / 100);
        assert_eq!(flightdeck_autocompact_label(&cfg), "auto");
        cfg.auto_compact_threshold = Some(50_000);
        assert_eq!(flightdeck_autocompact_label(&cfg), "50000");
    }

    /// The refresh must copy the agent's cumulative usage into the
    /// dashboard's exact numbers. Without this test, a mutant
    /// replacing the whole function with a no-op goes uncaught.
    #[test]
    fn refresh_after_turn_sets_exact_tokens() {
        let state =
            std::sync::Arc::new(std::sync::Mutex::new(zen_flightdeck::FlightdeckState::new(
                "test-session",
                "mock-model",
                128_000,
                zen_core::PermissionMode::Default,
                "auto",
            )));
        let usage = zen_core::UsageStats {
            input_tokens: 1234,
            output_tokens: 56,
            cache_read_input_tokens: 0,
        };
        refresh_flightdeck_after_turn(None, "test-session", &usage, &state);
        let s = state.lock().unwrap();
        assert_eq!(s.used_tokens_exact, Some(1234));
        // No home directory: no ledger, so the cost stays unknown
        // rather than a made-up $0.
        assert_eq!(s.cost_usd, None);
    }
}

#[cfg(test)]
mod hook_context_tests {
    use super::with_hook_context;
    use zen_core::ChatMessage;

    fn hook(text: &str) -> ChatMessage {
        ChatMessage::user(format!("[SessionStart hook context]\n{text}"))
    }

    #[test]
    fn hook_context_survives_resume() {
        let current = vec![hook("fresh context")];
        let history = vec![ChatMessage::user("old question")];
        let out = with_hook_context(&current, history);
        assert_eq!(out.len(), 2);
        assert_eq!(
            out[0].text_ref(),
            Some("[SessionStart hook context]\nfresh context")
        );
        assert_eq!(out[1].text_ref(), Some("old question"));
    }

    #[test]
    fn hook_context_already_in_history_is_not_duplicated() {
        let current = vec![hook("same context")];
        let history = vec![hook("same context"), ChatMessage::user("q")];
        let out = with_hook_context(&current, history);
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn no_hook_context_leaves_history_untouched() {
        let current = vec![ChatMessage::user("unrelated")];
        let history = vec![ChatMessage::user("q")];
        let out = with_hook_context(&current, history);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].text_ref(), Some("q"));
    }
}

#[cfg(test)]
mod multiline_tests {
    use super::read_multiline;

    fn run(first: &str, rest: &[&str]) -> String {
        let mut it = rest.iter().map(|s| format!("{s}\n"));
        read_multiline(format!("{first}\n"), || it.next())
    }

    #[test]
    fn single_line_unchanged() {
        assert_eq!(run("hello", &[]), "hello");
    }

    #[test]
    fn backslash_continues() {
        assert_eq!(run("a \\", &["b \\", "c"]), "a \nb \nc");
    }

    #[test]
    fn triple_quote_block() {
        assert_eq!(
            run("\"\"\"line1", &["line2", "line3\"\"\""]),
            "line1\nline2\nline3"
        );
    }

    #[test]
    fn unterminated_block_ends_at_eof() {
        assert_eq!(run("\"\"\"x", &["y"]), "x\ny\n");
    }

    #[test]
    fn one_line_triple_quotes() {
        assert_eq!(run("\"\"\"hi\"\"\"", &[]), "hi");
    }
}

#[cfg(test)]
mod turn_summary_tests {
    use super::*;

    fn usage(input: u64, output: u64, cache_read: u64) -> UsageStats {
        UsageStats {
            input_tokens: input,
            output_tokens: output,
            cache_read_input_tokens: cache_read,
        }
    }

    #[test]
    fn done_line_names_cached_tokens_when_cache_reads_exist() {
        assert_eq!(
            format_turn_summary(1234, &usage(1000, 50, 800)),
            "Done in 1.2s - 1050 tokens used (800 from cache)"
        );
    }

    #[test]
    fn done_line_omits_cache_note_without_cache_reads() {
        assert_eq!(
            format_turn_summary(500, &usage(100, 50, 0)),
            "Done in 0.5s - 150 tokens used"
        );
    }

    #[test]
    fn cache_reads_are_part_of_the_total_not_added_twice() {
        // input_tokens already includes the 800 cached tokens, so the
        // total is 1000 + 50, not 1000 + 800 + 50.
        assert_eq!(
            format_turn_summary(100, &usage(1000, 50, 800)),
            "Done in 0.1s - 1050 tokens used (800 from cache)"
        );
    }
}

#[cfg(test)]
mod model_picker_tests {
    use super::*;

    fn rows() -> Vec<ModelRow> {
        vec![
            ModelRow {
                id: "deepseek-v4.1-flash".to_string(),
                provider: "experientiallabs".to_string(),
                short: "deepseek-v4.1-flash".to_string(),
                context_window: Some(1_000_000),
                latency_ms: Some(210),
            },
            ModelRow {
                id: "cohere/north-mini-code:free".to_string(),
                provider: "cohere".to_string(),
                short: "north-mini-code:free".to_string(),
                context_window: Some(131_072),
                latency_ms: Some(180),
            },
            ModelRow {
                id: "nvidia/nemotron-3-nano:free".to_string(),
                provider: "nvidia".to_string(),
                short: "nemotron-3-nano:free".to_string(),
                context_window: Some(131_072),
                latency_ms: None,
            },
        ]
    }

    #[test]
    fn model_list_marks_the_current_model() {
        let out = format_model_list("cohere/north-mini-code:free", &rows(), false);
        assert!(out.contains("Models — current: north-mini-code:free"));
        // Short name + provider + context + latency columns.
        assert!(out.contains("1. deepseek-v4.1-flash"));
        assert!(out.contains("experientiallabs"));
        assert!(out.contains("1M ctx"));
        assert!(out.contains("210ms"));
        // Current row gets the leading ▸ marker.
        assert!(out.contains("▸ 2. north-mini-code:free"));
        assert!(out.contains("3. nemotron-3-nano:free"));
        // Catalog rows (never probed) show — for latency.
        assert!(out.contains("—"));
        assert!(out.contains("/model 2, /model nemotron"));
    }

    #[test]
    fn picker_default_index_points_at_the_current_model() {
        assert_eq!(
            model_picker_default_index("deepseek-v4.1-flash", &rows()),
            0
        );
        assert_eq!(
            model_picker_default_index("cohere/north-mini-code:free", &rows()),
            1
        );
        assert_eq!(
            model_picker_default_index("nvidia/nemotron-3-nano:free", &rows()),
            2
        );
        // An unknown current model falls back to the first row.
        assert_eq!(model_picker_default_index("unknown/model", &rows()), 0);
        assert_eq!(model_picker_default_index("deepseek-v4.1-flash", &[]), 0);
    }

    #[test]
    fn picker_selection_maps_index_to_id_and_cancel_to_none() {
        assert_eq!(
            resolve_picker_selection(Some(0), &rows()),
            Some("deepseek-v4.1-flash".to_string())
        );
        assert_eq!(
            resolve_picker_selection(Some(2), &rows()),
            Some("nvidia/nemotron-3-nano:free".to_string())
        );
        // Esc cancels: nothing is picked, so the model never changes.
        assert_eq!(resolve_picker_selection(None, &rows()), None);
        // A stale out-of-range index picks nothing instead of panicking.
        assert_eq!(resolve_picker_selection(Some(3), &rows()), None);
        assert_eq!(resolve_picker_selection(Some(0), &[]), None);
    }

    #[test]
    fn picker_labels_mark_the_current_row() {
        let labels = model_picker_labels("cohere/north-mini-code:free", &rows());
        assert_eq!(labels.len(), 3);
        assert!(labels[0].contains("deepseek-v4.1-flash"));
        assert!(labels[0].contains("experientiallabs"));
        assert!(labels[0].contains("1M ctx"));
        assert!(labels[0].contains("210ms"));
        assert!(!labels[0].starts_with("▸"));
        assert!(labels[1].starts_with("▸"));
        assert!(labels[1].contains("north-mini-code:free"));
        assert!(labels[1].contains("131K ctx"));
        assert!(labels[1].contains("180ms"));
        assert!(!labels[2].starts_with("▸"));
        // A row that was never probed shows a dash for latency.
        assert!(labels[2].contains("—"));
    }

    #[test]
    fn picker_guard_opens_only_on_a_terminal_with_rows() {
        // Truth table of the bare-/model picker guard: the picker opens
        // only when stdin is a terminal AND the list is non-empty.
        assert!(should_open_model_picker(true, &rows()));
        assert!(!should_open_model_picker(true, &[]));
        assert!(!should_open_model_picker(false, &rows()));
        assert!(!should_open_model_picker(false, &[]));
    }

    /// Serialises every test that depends on the process stdin state:
    /// swapping fd 0/2 is process-global, so a pty picker test must
    /// never run beside another test whose slash path prompts on a
    /// terminal (`/clear`, `/undo` check `is_terminal(stdin)` and then
    /// block in `prompt_yes_no`). Without this, the prompt test sees
    /// the picker's pty as its terminal, blocks forever in `read_line`
    /// and steals the picker's keys (main CI run 47986560684 hung the
    /// full 90-minute job timeout this way).
    #[cfg(unix)]
    pub(super) static PICKER_STDIN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    /// How long the key feeder waits for the picker to switch the
    /// slave to raw mode before writing the keys anyway.
    #[cfg(unix)]
    const PICKER_RAW_MODE_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
    /// How long pick_on_pty waits for the key feeder to finish
    /// before detaching it instead of joining it.
    #[cfg(unix)]
    const FEEDER_JOIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

    /// A pty whose slave replaces fd 0 (stdin) and fd 2 (stderr) for the
    /// duration of a test. dialoguer renders to stderr and reads keys
    /// from stdin, so both must be a terminal or the picker spins on
    /// Key::Unknown forever (console returns Unknown without reading
    /// when the term is not a tty). Restores both fds on drop, even
    /// on panic.
    #[cfg(unix)]
    struct PtyStdin {
        saved_stdin: libc::c_int,
        saved_stderr: libc::c_int,
        master: libc::c_int,
    }

    #[cfg(unix)]
    impl PtyStdin {
        fn open() -> Self {
            let mut master: libc::c_int = -1;
            let mut slave: libc::c_int = -1;
            let rc = unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            assert_eq!(rc, 0, "openpty failed");
            let saved_stdin = unsafe { libc::dup(0) };
            let saved_stderr = unsafe { libc::dup(2) };
            assert!(saved_stdin >= 0, "dup stdin failed");
            assert!(saved_stderr >= 0, "dup stderr failed");
            assert_eq!(unsafe { libc::dup2(slave, 0) }, 0);
            assert_eq!(unsafe { libc::dup2(slave, 2) }, 2);
            unsafe { libc::close(slave) };
            // Drain the master: dialoguer renders to the slave and
            // nothing reads the master, so on macOS the pty output
            // queue fills up and the picker's tcsetattr(TCSADRAIN)
            // sleeps forever waiting for output to drain (XNU ttywait
            // with t_timeout defaulting to 0 = no timeout; Linux
            // returns at once). The drainer discards the output and
            // exits on its own when the slave closes (read fails), so
            // it is never joined.
            let drain = unsafe { libc::dup(master) };
            assert!(drain >= 0, "dup pty master for drainer failed");
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    let n = unsafe {
                        libc::read(drain, buf.as_mut_ptr() as *mut libc::c_void, buf.len())
                    };
                    if n <= 0 {
                        break;
                    }
                }
                unsafe { libc::close(drain) };
            });
            Self {
                saved_stdin,
                saved_stderr,
                master,
            }
        }

        /// Feed key bytes to the picker from a thread: the writer waits
        /// until the picker has switched the slave to raw mode, so CR
        /// stays CR and the escape sequence is parsed as one key. Raw
        /// mode is polled via tcgetattr on the master, which shares
        /// the pair's termios; if it never appears within the budget
        /// (or tcgetattr fails on the master), the writer falls back
        /// to writing after a short sleep, as before. The writer owns
        /// its own dup of the master, so the guard can be dropped
        /// (restoring fd 0/2) before the writer finishes, and it
        /// signals completion on a channel so the test never joins it
        /// unbounded: a write to a master whose slave has closed
        /// sleeps forever on macOS (XNU ptcwrite waits for the slave
        /// to open).
        fn feed_keys(
            &self,
            keys: &'static [u8],
        ) -> (std::thread::JoinHandle<()>, std::sync::mpsc::Receiver<()>) {
            let master = unsafe { libc::dup(self.master) };
            assert!(master >= 0, "dup pty master failed");
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let handle = std::thread::spawn(move || {
                let deadline = std::time::Instant::now() + PICKER_RAW_MODE_WAIT;
                loop {
                    let mut termios: libc::termios = unsafe { std::mem::zeroed() };
                    let rc = unsafe { libc::tcgetattr(master, &mut termios) };
                    if rc != 0 {
                        std::thread::sleep(std::time::Duration::from_millis(500));
                        break;
                    }
                    if (termios.c_lflag & libc::ICANON) == 0 {
                        break;
                    }
                    if std::time::Instant::now() >= deadline {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                let mut sent = 0;
                while sent < keys.len() {
                    let n = unsafe {
                        libc::write(
                            master,
                            keys[sent..].as_ptr() as *const libc::c_void,
                            keys.len() - sent,
                        )
                    };
                    assert!(n > 0, "pty write failed");
                    sent += n as usize;
                }
                unsafe { libc::close(master) };
                let _ = done_tx.send(());
            });
            (handle, done_rx)
        }
    }

    #[cfg(unix)]
    impl Drop for PtyStdin {
        fn drop(&mut self) {
            unsafe {
                libc::dup2(self.saved_stdin, 0);
                libc::dup2(self.saved_stderr, 2);
                libc::close(self.saved_stdin);
                libc::close(self.saved_stderr);
                libc::close(self.master);
            }
        }
    }

    /// Block SIGCHLD on this thread while the picker reads keys.
    /// Other tests spawn tokio child processes, and tokio installs a
    /// SIGCHLD handler to reap them: a SIGCHLD landing while console
    /// polls/reads the pty makes the read fail with EINTR, and console
    /// answers that by raising SIGINT, which kills the whole test
    /// binary (observed twice in full-suite runs, never in serial
    /// runs). A blocked SIGCHLD is deferred, not lost, so tokio's
    /// reaping on other threads is unaffected.
    #[cfg(unix)]
    fn block_sigchld() -> libc::sigset_t {
        unsafe {
            let mut mask: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut mask);
            libc::sigaddset(&mut mask, libc::SIGCHLD);
            let mut old: libc::sigset_t = std::mem::zeroed();
            libc::pthread_sigmask(libc::SIG_BLOCK, &mask, &mut old);
            old
        }
    }

    #[cfg(unix)]
    fn restore_sigmask(old: libc::sigset_t) {
        unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
        }
    }

    /// Drive run_model_picker on a pty and return what it picked. The
    /// picker runs on a worker thread so the test thread can time it
    /// out: with no items to pick from (a mutant that empties the
    /// labels) dialoguer ignores Enter and waits for another key
    /// forever, and without a timeout that hangs the whole suite
    /// until cargo-mutants kills it. A timed-out worker is abandoned
    /// (it stays blocked on its own pty, which nothing else uses);
    /// the guard lives on this thread so fd 0/2 are restored before
    /// the test fails, and the mutant is caught fast.
    /// The guard is dropped (fd 0/2 restored) before the result is
    /// asserted, so a failure message is not lost into the pty.
    /// Retries on a fresh pty if the picker errors (a stray signal
    /// can still interrupt console's key read); a retry re-feeds the
    /// keys. A timeout is not retried: the picker is stuck, not slow.
    #[cfg(unix)]
    fn pick_on_pty(current: &str, rows: &[ModelRow], keys: &'static [u8]) -> Option<String> {
        let _lock = PICKER_STDIN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut last_err = None;
        for _attempt in 0..3 {
            let owned_rows: Vec<ModelRow> = rows
                .iter()
                .map(|row| ModelRow {
                    id: row.id.clone(),
                    provider: row.provider.clone(),
                    short: row.short.clone(),
                    context_window: row.context_window,
                    latency_ms: row.latency_ms,
                })
                .collect();
            let owned_current = current.to_string();
            let guard = PtyStdin::open();
            let (feeder, feeder_done) = guard.feed_keys(keys);
            let (tx, rx) = std::sync::mpsc::channel();
            let handle = std::thread::spawn(move || {
                let old_mask = block_sigchld();
                let picked = run_model_picker(&owned_current, &owned_rows);
                restore_sigmask(old_mask);
                let _ = tx.send(picked);
            });
            match rx.recv_timeout(std::time::Duration::from_secs(15)) {
                Ok(picked) => {
                    let _ = handle.join();
                    drop(guard);
                    // Bounded wait for the feeder: on macOS a write
                    // to a master whose slave has closed sleeps
                    // forever (XNU ptcwrite waits for the slave to
                    // open), so an unbounded join could hang the test
                    // and, through PICKER_STDIN_LOCK, the whole suite.
                    // A stuck feeder is detached; it owns only its own
                    // dup of a dead pty.
                    match feeder_done.recv_timeout(FEEDER_JOIN_TIMEOUT) {
                        Ok(()) => {
                            let _ = feeder.join();
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            eprintln!("picker test: key feeder stuck, detaching it");
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                            feeder.join().expect("key feeder thread panicked");
                        }
                    }
                    match picked {
                        Ok(value) => return value,
                        Err(e) => last_err = Some(e),
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    drop(guard);
                    panic!("picker timed out waiting for keys (no items to pick?)");
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = handle.join();
                    drop(guard);
                    panic!("picker thread died");
                }
            }
        }
        panic!("picker failed after retries: {last_err:?}")
    }

    #[cfg(unix)]
    #[test]
    fn picker_enter_selects_the_default_row() {
        // Enter with no movement picks the default row (the current
        // model): distinguishes the real picker from a mutant that
        // always returns None, an empty id, or a bogus id.
        let picked = pick_on_pty("deepseek-v4.1-flash", &rows(), b"\r");
        assert_eq!(picked, Some("deepseek-v4.1-flash".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn picker_arrow_down_then_enter_selects_the_next_row() {
        let picked = pick_on_pty("deepseek-v4.1-flash", &rows(), b"\x1b[B\r");
        assert_eq!(picked, Some("cohere/north-mini-code:free".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn picker_escape_cancels_without_picking() {
        let picked = pick_on_pty("deepseek-v4.1-flash", &rows(), b"\x1b");
        assert_eq!(picked, None);
    }

    #[test]
    fn apply_picked_model_switches_model_and_turns_auto_off() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env_guard = EnvGuard::set("OPENROUTER_API_KEY", "test-openrouter-key");
        let backend = std::sync::Arc::new(RecordingBackend {
            models: std::sync::Mutex::new(vec![]),
        });
        let mut agent = test_agent(backend);
        let mut cfg = test_cfg();
        let dir = std::env::temp_dir().join(format!("zen_apply_picked_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let session_path = dir.join("session.jsonl");
        let mut session_id = crate::session::new_session_id();
        let mut writer = crate::session::TranscriptWriter::new(session_path, &session_id, &dir);
        let mut repl = ReplState {
            session_id: &mut session_id,
            writer: &mut writer,
            mcp_status: vec![],
            interrupts: None,
            recorder: None,
            home_api_key: None,
            auto_model: true,
            goal: None,
            personality: repl_polish::Personality::default(),
            theme: repl_polish::Theme::default(),
            vim_mode: false,
            base_system_prompt: String::new(),
            pre_plan_mode: zen_core::PermissionMode::Default,
            pending_plan: None,
            scope: crate::doneguard::ScopeGuard::default(),
            scope_seeded: false,
            checkpoints: std::sync::Arc::new(zen_tools::checkpoint::Checkpoints::new(
                dir.join("checkpoints"),
            )),
            progress: std::sync::Arc::new(crate::repl_progress::ReplProgressSink::new()),
            flightdeck: std::sync::Arc::new(std::sync::Mutex::new(
                zen_flightdeck::FlightdeckState::new(
                    "test-session",
                    "mock-model",
                    128_000,
                    zen_core::PermissionMode::Default,
                    "auto",
                ),
            )),
            flightdeck_gate: std::sync::Arc::new(zen_flightdeck::GateBridge::new()),
            model_rows: Vec::new(),
        };
        assert_eq!(agent.config.model, "google/gemini-4-argon:free");
        // The switch runs hooks, so it is async; drive it on a local
        // runtime instead of holding the env lock across an await.
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(apply_picked_model(
                "cohere/north-mini-code:free",
                &mut cfg,
                &mut agent,
                &mut repl,
                None,
                &dir,
            ));
        assert_eq!(agent.config.model, "cohere/north-mini-code:free");
        assert_eq!(cfg.model, "cohere/north-mini-code:free");
        assert!(!repl.auto_model, "pinning a model must turn auto off");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pick_by_number_is_one_based() {
        assert_eq!(pick_model("1", &rows()).unwrap(), "deepseek-v4.1-flash");
        assert_eq!(
            pick_model("3", &rows()).unwrap(),
            "nvidia/nemotron-3-nano:free"
        );
        assert!(pick_model("0", &rows()).is_err());
        assert!(pick_model("4", &rows()).is_err());
    }

    #[test]
    fn catalog_rows_are_scoped_to_the_current_provider() {
        // No probe cache at home None, so the catalog fallback runs.
        // The default base IS the free pool now, so both lists are
        // the same two entries, default first.
        let (default_rows, _) = available_model_rows(None, crate::settings::DEFAULT_BASE_URL);
        assert_eq!(default_rows.len(), 2);
        assert_eq!(default_rows[0].id, "nvidia/nemotron-3-ultra-550b-a55b:free");
        let (free_pool, _) = available_model_rows(None, crate::models::FREE_POOL_BASE_URL);
        assert_eq!(free_pool.len(), 2);
        assert!(free_pool.iter().all(|r| r.id != "deepseek-v4.1-flash"));
        // A custom base has no known provider: nothing is excluded.
        let (custom, _) = available_model_rows(None, "https://example.invalid/v1");
        assert_eq!(custom.len(), 2);
        // Numbered picks follow the filtered list, so an id outside
        // the current provider is not pickable at all.
        assert!(pick_model("qwen/qwen3-coder:free", &default_rows).is_err());
    }

    #[test]
    fn stale_probe_cache_rows_carry_a_warning() {
        let home = std::env::temp_dir().join(format!("zen_picker_home_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let probe = crate::models::ModelProbe {
            model: "probe/model-x".to_string(),
            provider: "probe".to_string(),
            context_window: Some(1000),
            free: true,
            latency_ms: 42,
            success: true,
            score: 1.0,
            last_error: None,
        };
        let mut cache = crate::models::ModelsCache {
            verified_at: (chrono::Utc::now() - chrono::Duration::days(2)).to_rfc3339(),
            base_url: crate::settings::DEFAULT_BASE_URL.to_string(),
            results: vec![probe.clone()],
        };
        crate::models::save_cache(Some(&home), &cache).unwrap();
        let (rows, warning) = available_model_rows(Some(&home), crate::settings::DEFAULT_BASE_URL);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "probe/model-x");
        let warning = warning.expect("stale cache must warn");
        assert!(warning.contains("zen models --refresh"), "{warning}");

        cache.verified_at = chrono::Utc::now().to_rfc3339();
        cache.results = vec![probe];
        crate::models::save_cache(Some(&home), &cache).unwrap();
        let (rows, warning) = available_model_rows(Some(&home), crate::settings::DEFAULT_BASE_URL);
        assert_eq!(rows.len(), 1);
        assert!(warning.is_none());

        // Unparseable timestamp: still stale (cache_is_stale defaults
        // to true), but the age is unknown, not "1s".
        cache.verified_at = "not-a-date".to_string();
        crate::models::save_cache(Some(&home), &cache).unwrap();
        let (rows, warning) = available_model_rows(Some(&home), crate::settings::DEFAULT_BASE_URL);
        assert_eq!(rows.len(), 1);
        let warning = warning.expect("unparseable timestamp must still warn");
        assert!(warning.contains("unknown age"), "{warning}");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn pick_by_exact_id_wins_over_substring() {
        assert_eq!(
            pick_model("cohere/north-mini-code:free", &rows()).unwrap(),
            "cohere/north-mini-code:free"
        );
    }

    #[test]
    fn pick_by_id_is_case_insensitive() {
        // `/model DEEPSEEK-V4.1-FLASH` must pick the same entry as the
        // lowercase id (PR #74 review follow-up), and the canonical
        // catalog id is returned, not the user's casing.
        assert_eq!(
            pick_model("DEEPSEEK-V4.1-FLASH", &rows()).unwrap(),
            "deepseek-v4.1-flash"
        );
        assert_eq!(
            pick_model("CoHere/North-Mini-Code:Free", &rows()).unwrap(),
            "cohere/north-mini-code:free"
        );
        // Substring matching is case-insensitive too.
        assert_eq!(
            pick_model("NEMOTRON", &rows()).unwrap(),
            "nvidia/nemotron-3-nano:free"
        );
    }

    #[test]
    fn pick_by_unique_substring() {
        assert_eq!(
            pick_model("nemotron", &rows()).unwrap(),
            "nvidia/nemotron-3-nano:free"
        );
    }

    #[test]
    fn pick_rejects_ambiguous_and_unknown() {
        assert!(pick_model("free", &rows()).is_err());
        assert!(pick_model("does-not-exist", &rows()).is_err());
    }

    // Mock backend that records the model string each request
    // actually carries - the wire id, not the picker label.
    struct RecordingBackend {
        models: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl zen_core::LlmBackend for RecordingBackend {
        async fn chat(&self, req: zen_core::ChatRequest) -> anyhow::Result<zen_core::ChatResponse> {
            self.models.lock().unwrap().push(req.model);
            Ok(zen_core::ChatResponse {
                message: zen_core::ChatMessage::assistant(Some("ok".into()), None),
                usage: zen_core::Usage::default(),
                finish_reason: None,
            })
        }
    }

    struct AllowAll;

    impl zen_core::PermissionChecker for AllowAll {
        fn check(
            &self,
            _name: &str,
            _input: &serde_json::Value,
            _read_only: bool,
            _ctx: &zen_core::ToolContext,
        ) -> zen_core::PermissionDecision {
            zen_core::PermissionDecision::Allow
        }
    }

    // Shared process-wide env lock (crate::settings::ENV_LOCK): the
    // local one used to serialize only this module, so a budget test
    // flipping ZEN_MAX_BUDGET_USD could still race config resolution
    // here (core-perfect C1).
    use crate::settings::{ENV_LOCK, EnvGuard};

    fn test_cfg() -> crate::settings::ResolvedConfig {
        use clap::Parser;
        // Caller holds ENV_LOCK; isolate from ambient model/base-url/key
        // env so the resolved config is the plain default one. A key in
        // the ambient env would otherwise survive into the resolved
        // config, and a later route (which resets the key to the home
        // key, None here) would look like a key change and rebuild the
        // client (core-perfect C1: box runs with ZEN_API_KEY set).
        let _env_guards = EnvGuard::remove_many(crate::settings::CONFIG_ENV);
        let cli = crate::cli::Cli::parse_from(["zen"]);
        let dir = std::env::temp_dir().join(format!("zen_model400_cfg_{}", uuid::Uuid::new_v4()));
        let home = std::env::temp_dir().join(format!("zen_model400_home_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let cfg = crate::settings::resolve_config_with_home(&cli, &dir, Some(&home)).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_dir_all(&home).ok();
        cfg
    }

    fn test_agent(llm: std::sync::Arc<RecordingBackend>) -> zen_agent::Agent {
        let dir = std::env::temp_dir().join(format!("zen_model400_ctx_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = zen_core::ToolContext::new(dir, "test-session");
        let config = zen_agent::AgentConfig {
            model: "google/gemini-4-argon:free".to_string(),
            ..Default::default()
        };
        zen_agent::Agent::new(
            llm,
            zen_core::ToolRegistry::new(),
            std::sync::Arc::new(AllowAll),
            None,
            std::sync::Arc::new(zen_core::NoHooks),
            std::sync::Arc::new(zen_core::NullSink),
            ctx,
            config,
        )
    }

    struct SlowBackend {
        started: Arc<AtomicBool>,
        dropped: Arc<AtomicBool>,
    }

    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[async_trait::async_trait]
    impl zen_core::LlmBackend for SlowBackend {
        async fn chat(
            &self,
            _req: zen_core::ChatRequest,
        ) -> anyhow::Result<zen_core::ChatResponse> {
            self.started.store(true, Ordering::SeqCst);
            let _flag = DropFlag(self.dropped.clone());
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            Ok(zen_core::ChatResponse {
                message: zen_core::ChatMessage::assistant(Some("late".into()), None),
                usage: zen_core::Usage::default(),
                finish_reason: None,
            })
        }
    }

    /// Embed-seam step 4: a REPL interrupt ends the turn through the
    /// agent abort handle (tools kill their trees, sub-agents stop),
    /// not by dropping the turn future after the 5 s fallback.
    #[tokio::test]
    async fn interrupt_ends_turn_through_abort_handle() {
        let started = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let dir = std::env::temp_dir().join(format!("zen_interrupt_ctx_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = zen_core::ToolContext::new(dir, "test-session");
        let config = zen_agent::AgentConfig {
            model: "google/gemini-4-argon:free".to_string(),
            ..Default::default()
        };
        let mut agent = zen_agent::Agent::new(
            Arc::new(SlowBackend {
                started: started.clone(),
                dropped: dropped.clone(),
            }),
            zen_core::ToolRegistry::new(),
            Arc::new(AllowAll),
            None,
            Arc::new(zen_core::NoHooks),
            Arc::new(zen_core::NullSink),
            ctx,
            config,
        );
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let mut intr = ReplInterrupts {
            rx,
            in_turn: Arc::new(AtomicBool::new(false)),
        };
        let started2 = started.clone();
        let sender = tokio::spawn(async move {
            // Bounded: if the turn never starts (e.g. a mutant makes
            // run_turn_interruptible return at once), this task must
            // not hang the test.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !started2.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            let _ = tx.send(());
        });
        let t0 = std::time::Instant::now();
        let out = run_turn_interruptible(&mut agent, "hi", Some(&mut intr)).await;
        sender.abort();
        assert!(out.is_none(), "interrupted turn returns None");
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(3),
            "interrupt must end the turn through the abort handle, not the 5 s fallback; took {:?}",
            t0.elapsed()
        );
        assert!(
            agent.abort_handle().is_aborted(),
            "REPL interrupt must signal the agent abort handle"
        );
        assert!(
            dropped.load(Ordering::SeqCst),
            "the in-flight LLM call must be dropped"
        );
        assert!(
            agent.messages().is_empty(),
            "interrupted turn rolls history back"
        );
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // floor-guard: ENV_LOCK held across await on purpose, env must not change mid-test
    async fn switch_to_default_model_sends_gateway_id() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // The default entry is a catalog id now, so routing needs
        // the provider key; same key on both sides keeps the backend.
        let _key_guard = EnvGuard::set("OPENROUTER_API_KEY", "test-openrouter-key");
        let backend = std::sync::Arc::new(RecordingBackend {
            models: std::sync::Mutex::new(vec![]),
        });
        let mut agent = test_agent(backend.clone());
        let mut cfg = test_cfg();
        assert_eq!(cfg.base_url, crate::settings::DEFAULT_BASE_URL);
        cfg.api_key = Some("test-openrouter-key".to_string());
        let old_llm = agent.llm.clone();

        let msg = apply_model_switch(
            &mut cfg,
            &mut agent,
            None,
            None,
            &None,
            "nvidia/nemotron-3-ultra-550b-a55b:free",
        )
        .unwrap();
        assert!(
            msg.contains("nvidia/nemotron-3-ultra-550b-a55b:free"),
            "{msg}"
        );
        assert_eq!(agent.config.model, "nvidia/nemotron-3-ultra-550b-a55b:free");
        assert_eq!(cfg.base_url, crate::settings::DEFAULT_BASE_URL);
        // Same provider, same key: the backend is left alone.
        assert!(std::sync::Arc::ptr_eq(&old_llm, &agent.llm));

        // The request the agent would send carries the gateway id,
        // not the catalog id the gateway rejects with HTTP 400.
        // The env lock stays held across the await: the switch
        // reads OPENROUTER_API_KEY from the env during the await,
        // and a sibling test changing it mid-await flakes this
        // test (see the allow on this test).
        let req = zen_core::ChatRequest {
            model: agent.config.model.clone(),
            messages: vec![zen_core::ChatMessage::user("hi")],
            tools: vec![],
            max_tokens: Some(10),
        };
        agent.llm.chat(req).await.unwrap();
        assert_eq!(
            backend.models.lock().unwrap().as_slice(),
            ["nvidia/nemotron-3-ultra-550b-a55b:free"]
        );
    }

    #[test]
    fn switch_to_free_pool_model_changes_provider() {
        // The default base IS the free pool now, so the switch
        // starts from a custom base URL instead.
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env_guard = EnvGuard::set("OPENROUTER_API_KEY", "test-openrouter-key");
        let backend = std::sync::Arc::new(RecordingBackend {
            models: std::sync::Mutex::new(vec![]),
        });
        let mut agent = test_agent(backend.clone());
        let mut cfg = test_cfg();
        cfg.base_url = "https://custom.example/v1".to_string();
        cfg.api_key = Some("custom-key".to_string());
        let old_llm = agent.llm.clone();

        let msg = apply_model_switch(
            &mut cfg,
            &mut agent,
            None,
            None,
            &None,
            "nvidia/nemotron-3-ultra-550b-a55b:free",
        )
        .unwrap();
        assert!(msg.contains("openrouter.ai"), "{msg}");
        assert_eq!(agent.config.model, "nvidia/nemotron-3-ultra-550b-a55b:free");
        assert_eq!(cfg.base_url, "https://openrouter.ai/api/v1");
        assert_eq!(cfg.api_key.as_deref(), Some("test-openrouter-key"));
        // Provider changed: the live backend must have been rebuilt.
        assert!(!std::sync::Arc::ptr_eq(&old_llm, &agent.llm));
    }

    #[test]
    fn switch_rebuilds_backend_when_only_base_url_changes() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env_guard = EnvGuard::set("OPENROUTER_API_KEY", "shared-key");
        let backend = std::sync::Arc::new(RecordingBackend {
            models: std::sync::Mutex::new(vec![]),
        });
        let mut agent = test_agent(backend.clone());
        let mut cfg = test_cfg();
        // Same key on both sides: only the base URL moves. The
        // default base IS the free pool now, so the move starts
        // from a custom base URL instead.
        cfg.base_url = "https://custom.example/v1".to_string();
        cfg.api_key = Some("shared-key".to_string());
        let old_llm = agent.llm.clone();

        let msg = apply_model_switch(
            &mut cfg,
            &mut agent,
            None,
            None,
            &None,
            "nvidia/nemotron-3-ultra-550b-a55b:free",
        )
        .unwrap();
        assert!(msg.contains("openrouter.ai"), "{msg}");
        assert_eq!(cfg.base_url, "https://openrouter.ai/api/v1");
        assert_eq!(cfg.api_key.as_deref(), Some("shared-key"));
        // The live backend was built for the old base URL, so it
        // must be rebuilt even though the key is identical.
        assert!(!std::sync::Arc::ptr_eq(&old_llm, &agent.llm));
    }

    #[test]
    fn switch_rebuilds_backend_when_only_key_changes() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // A stale key from an earlier switch (PR #71 review F1): the
        // base URL is already the free pool, only the key moves, so
        // the switch moves between two free-pool models.
        let _env_guard = EnvGuard::set("OPENROUTER_API_KEY", "fresh-key");
        let backend = std::sync::Arc::new(RecordingBackend {
            models: std::sync::Mutex::new(vec![]),
        });
        let mut agent = test_agent(backend.clone());
        let mut cfg = test_cfg();
        cfg.api_key = Some("stale-key".to_string());
        let old_llm = agent.llm.clone();

        let msg = apply_model_switch(
            &mut cfg,
            &mut agent,
            None,
            None,
            &None,
            "google/gemma-4-31b-it:free",
        )
        .unwrap();
        assert!(msg.contains("google/gemma-4-31b-it:free"), "{msg}");
        assert_eq!(cfg.api_key.as_deref(), Some("fresh-key"));
        assert_eq!(cfg.base_url, crate::settings::DEFAULT_BASE_URL);
        // The live backend was built with the stale key, so it must
        // be rebuilt even though the base URL is identical.
        assert!(!std::sync::Arc::ptr_eq(&old_llm, &agent.llm));
    }

    #[test]
    fn switch_to_free_pool_model_without_key_is_refused() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env_guard = EnvGuard::remove("OPENROUTER_API_KEY");
        let backend = std::sync::Arc::new(RecordingBackend {
            models: std::sync::Mutex::new(vec![]),
        });
        let mut agent = test_agent(backend.clone());
        let mut cfg = test_cfg();
        let old_llm = agent.llm.clone();

        let err = apply_model_switch(
            &mut cfg,
            &mut agent,
            None,
            None,
            &None,
            "nvidia/nemotron-3-ultra-550b-a55b:free",
        )
        .unwrap_err();
        assert!(err.contains("OPENROUTER_API_KEY"), "{err}");
        // Refused switch: previous model, provider and backend untouched.
        assert_eq!(agent.config.model, "google/gemini-4-argon:free");
        assert_eq!(cfg.base_url, crate::settings::DEFAULT_BASE_URL);
        assert!(std::sync::Arc::ptr_eq(&old_llm, &agent.llm));
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // floor-guard: ENV_LOCK held across await on purpose, env must not change mid-test
    async fn slash_pin_to_free_pool_model_without_key_is_refused() {
        // Bug hunt #1 (Scout B P1-1 + Scout C F3): a slash command pinning
        // a cross-provider catalog id must route like /model does. With
        // the provider key unset the turn must be refused before any
        // request is sent - not run against the current gateway with
        // the foreign id (HTTP 400, PR #71 class).
        use clap::Parser;
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env_guard = EnvGuard::remove("OPENROUTER_API_KEY");
        let dir = std::env::temp_dir().join(format!("zen_slash_pin_{}", uuid::Uuid::new_v4()));
        let cmd_dir = dir.join(".zen").join("commands");
        std::fs::create_dir_all(&cmd_dir).unwrap();
        std::fs::write(
            cmd_dir.join("probe.md"),
            "---\nmodel: nvidia/nemotron-3-ultra-550b-a55b:free\n---\nSay hi.\n",
        )
        .unwrap();
        let backend = std::sync::Arc::new(RecordingBackend {
            models: std::sync::Mutex::new(vec![]),
        });
        let mut agent = test_agent(backend.clone());
        let mut cfg = test_cfg();
        assert_eq!(cfg.base_url, crate::settings::DEFAULT_BASE_URL);
        let cli = crate::cli::Cli::parse_from(["zen"]);
        let session_path = dir.join("session.jsonl");
        let mut session_id = crate::session::new_session_id();
        let mut writer = crate::session::TranscriptWriter::new(session_path, &session_id, &dir);
        let mut repl = ReplState {
            session_id: &mut session_id,
            writer: &mut writer,
            mcp_status: vec![],
            interrupts: None,
            recorder: None,
            home_api_key: None,
            auto_model: false,
            goal: None,
            personality: repl_polish::Personality::default(),
            theme: repl_polish::Theme::default(),
            vim_mode: false,
            base_system_prompt: String::new(),
            pre_plan_mode: zen_core::PermissionMode::Default,
            pending_plan: None,
            scope: crate::doneguard::ScopeGuard::default(),
            scope_seeded: false,
            checkpoints: std::sync::Arc::new(zen_tools::checkpoint::Checkpoints::new(
                dir.join("checkpoints"),
            )),
            progress: std::sync::Arc::new(crate::repl_progress::ReplProgressSink::new()),
            flightdeck: std::sync::Arc::new(std::sync::Mutex::new(
                zen_flightdeck::FlightdeckState::new(
                    "test-session",
                    "mock-model",
                    128_000,
                    zen_core::PermissionMode::Default,
                    "auto",
                ),
            )),
            flightdeck_gate: std::sync::Arc::new(zen_flightdeck::GateBridge::new()),
            model_rows: Vec::new(),
        };
        // The env lock stays held across the await: the switch
        // reads OPENROUTER_API_KEY from the env during the await,
        // and a sibling test changing it mid-await flakes this
        // test (see the allow on this test).
        let action = handle_slash(
            "/probe hi",
            &cli,
            &dir,
            None,
            &mut cfg,
            &mut repl,
            &mut agent,
        )
        .await
        .unwrap();
        assert!(matches!(action, LineAction::Continue));
        // Refused before the turn: no request sent, nothing switched.
        assert!(backend.models.lock().unwrap().is_empty());
        assert_eq!(agent.config.model, "google/gemini-4-argon:free");
        assert_eq!(cfg.base_url, crate::settings::DEFAULT_BASE_URL);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn switch_to_unknown_pool_id_keeps_string_only() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let backend = std::sync::Arc::new(RecordingBackend {
            models: std::sync::Mutex::new(vec![]),
        });
        let mut agent = test_agent(backend.clone());
        let mut cfg = test_cfg();
        let msg = apply_model_switch(&mut cfg, &mut agent, None, None, &None, "some-probed-model")
            .unwrap();
        assert_eq!(msg, "model set to some-probed-model");
        assert_eq!(agent.config.model, "some-probed-model");
        assert_eq!(cfg.base_url, crate::settings::DEFAULT_BASE_URL);
    }

    #[test]
    fn model_list_marks_current_by_gateway_id() {
        let out = format_model_list("deepseek-v4.1-flash", &rows(), false);
        assert!(out.contains("Models — current: deepseek-v4.1-flash"));
        let first = out.lines().nth(1).unwrap();
        assert!(first.starts_with("▸ 1."), "{first}");
    }

    #[test]
    fn humanise_context_formats() {
        assert_eq!(humanise_context(Some(1_000_000)), "1M");
        assert_eq!(humanise_context(Some(262_144)), "262K");
        assert_eq!(humanise_context(Some(131_072)), "131K");
        assert_eq!(humanise_context(None), "—");
    }

    #[test]
    fn switch_round_trip_keeps_provider_key() {
        // F1, single-provider form: switching between two
        // free-pool models and back must not leak or change the
        // provider key. (The home-key restore this test used to
        // cover died with the second provider: every catalog
        // entry now takes its key from the same env var.)
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env_guard = EnvGuard::set("OPENROUTER_API_KEY", "or-key");
        let backend = std::sync::Arc::new(RecordingBackend {
            models: std::sync::Mutex::new(vec![]),
        });
        let mut agent = test_agent(backend.clone());
        let mut cfg = test_cfg();
        cfg.api_key = Some("or-key".to_string());

        apply_model_switch(
            &mut cfg,
            &mut agent,
            None,
            None,
            &None,
            "google/gemma-4-31b-it:free",
        )
        .unwrap();
        assert_eq!(cfg.api_key.as_deref(), Some("or-key"));
        assert_eq!(cfg.base_url, "https://openrouter.ai/api/v1");

        apply_model_switch(
            &mut cfg,
            &mut agent,
            None,
            None,
            &None,
            "nvidia/nemotron-3-ultra-550b-a55b:free",
        )
        .unwrap();
        assert_eq!(cfg.api_key.as_deref(), Some("or-key"));
        assert_eq!(cfg.base_url, crate::settings::DEFAULT_BASE_URL);
        assert_eq!(agent.config.model, "nvidia/nemotron-3-ultra-550b-a55b:free");
        assert_eq!(cfg.model, "nvidia/nemotron-3-ultra-550b-a55b:free");
    }

    #[test]
    fn route_keeps_default_model_on_default_base() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut cfg = test_cfg();
        assert_eq!(cfg.model, "nvidia/nemotron-3-ultra-550b-a55b:free");
        let routed = crate::settings::route_catalog_model(&mut cfg).unwrap();
        assert!(routed);
        assert_eq!(cfg.model, "nvidia/nemotron-3-ultra-550b-a55b:free");
        assert_eq!(cfg.base_url, crate::settings::DEFAULT_BASE_URL);
    }

    #[test]
    fn build_repl_config_uses_catalog_context_window() {
        // Bug hunt B2, direction (a): the default model is a 1M
        // catalog entry, so a fresh session must compact at 800k,
        // not at the 128k / 100k default pair.
        use clap::Parser;
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cli = crate::cli::Cli::parse_from(["zen"]);
        let mut cfg = test_cfg();
        assert_eq!(cfg.model, "nvidia/nemotron-3-ultra-550b-a55b:free");
        assert_eq!(cfg.context_window, None);
        let config = build_repl_config(&cli, &cfg, &std::env::temp_dir());
        assert_eq!(config.context_window, 1_000_000);
        assert_eq!(config.auto_compact_threshold, Some(800_000));

        // An explicit setting wins over the catalog.
        cfg.context_window = Some(50_000);
        let config = build_repl_config(&cli, &cfg, &std::env::temp_dir());
        assert_eq!(config.context_window, 50_000);
        assert_eq!(config.auto_compact_threshold, Some(40_000));

        // An unknown model falls back to the 128k default.
        cfg.context_window = None;
        cfg.model = "some/unknown-model".to_string();
        let config = build_repl_config(&cli, &cfg, &std::env::temp_dir());
        assert_eq!(config.context_window, 128_000);
        assert_eq!(config.auto_compact_threshold, Some(102_400));
    }

    #[test]
    fn build_repl_config_carries_fallback_models_and_system_prompt() {
        // Issue #397 (mutant killers): build_repl_config must carry
        // the resolved fallback models and the built system prompt
        // into the agent config. A mutant dropping either field falls
        // back to the AgentConfig default (empty vec / empty string)
        // and must fail here.
        use clap::Parser;
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cli = crate::cli::Cli::parse_from(["zen"]);
        let mut cfg = test_cfg();
        cfg.fallback_models = vec!["fb-model".into()];
        let config = build_repl_config(&cli, &cfg, &std::env::temp_dir());
        assert_eq!(config.fallback_models, vec!["fb-model".to_string()]);
        assert!(
            !config.system_prompt.is_empty(),
            "system prompt must be carried into the agent config"
        );
    }

    #[test]
    fn build_repl_config_wires_every_field() {
        // Issue #685: seven delete-field mutants in
        // build_repl_config survived (model, max_turns,
        // permission_mode, tool_timeouts, max_continuations,
        // tool_bundle, max_parallel_tool_calls) because the older
        // tests only asserted context_window, fallback_models,
        // system_prompt and loop_stuck_k. Every sentinel below
        // differs from AgentConfig::default, so deleting any
        // wired field falls back to the default and fails here.
        use clap::Parser;
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _bundle_guard = EnvGuard::remove_many(&["ZEN_TOOL_BUNDLE"]);
        let cli = crate::cli::Cli::parse_from(["zen"]);
        let mut cfg = test_cfg();
        cfg.model = "model-685".into();
        cfg.max_turns = 7;
        cfg.permission_mode = crate::cli::PermissionMode::AcceptEdits;
        cfg.tool_timeouts = std::collections::HashMap::from([("Bash".to_string(), 42)]);
        cfg.max_continuations = 9;
        cfg.tool_bundle = zen_agent::ToolBundle::Core;
        cfg.max_parallel_tool_calls = 11;

        let config = build_repl_config(&cli, &cfg, &std::env::temp_dir());
        assert_eq!(config.model, "model-685");
        assert_eq!(config.max_turns, 7);
        assert!(
            matches!(
                config.permission_mode,
                zen_core::PermissionMode::AcceptEdits
            ),
            "permission mode must come from the resolved config, got {:?}",
            config.permission_mode
        );
        assert_eq!(config.tool_timeouts, cfg.tool_timeouts);
        assert_eq!(config.max_continuations, 9);
        assert!(
            matches!(config.tool_bundle, zen_agent::ToolBundle::Core),
            "tool bundle must come from the resolved config, got {:?}",
            config.tool_bundle
        );
        assert_eq!(config.max_parallel_tool_calls, 11);

        // max_turns clamps at 1 instead of running zero turns.
        cfg.max_turns = 0;
        let config = build_repl_config(&cli, &cfg, &std::env::temp_dir());
        assert_eq!(config.max_turns, 1);
    }

    #[test]
    fn loop_stuck_k_flows_into_agent_config() {
        use clap::Parser;
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cli = crate::cli::Cli::parse_from(["zen"]);
        let mut cfg = test_cfg();
        assert_eq!(
            cfg.loop_stuck_k,
            zen_agent::loop_guard::DEFAULT_LOOP_STUCK_K
        );
        // REPL path and headless path both pass K through; a
        // non-default K flows unchanged, and 0 stays 0 (no clamp).
        for k in [3, 5, 0] {
            cfg.loop_stuck_k = k;
            let config = build_repl_config(&cli, &cfg, &std::env::temp_dir());
            assert_eq!(config.loop_stuck_k, k);
            let config = crate::agent_run::base_agent_config(&cfg, &cli, "");
            assert_eq!(config.loop_stuck_k, k);
        }
    }

    #[test]
    fn model_switch_persists_to_local_settings() {
        use clap::Parser;
        let (_env, _guards) = crate::settings::hermetic_env();
        let dir = std::env::temp_dir().join(format!("zen_model_persist_{}", uuid::Uuid::new_v4()));
        let home =
            std::env::temp_dir().join(format!("zen_model_persist_home_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&home).unwrap();
        // Pin: the saved id is what the next run starts on.
        let path = save_model_choice(
            &dir,
            false,
            "deepseek-v4.1-flash",
            crate::settings::DEFAULT_BASE_URL,
        )
        .unwrap();
        assert_eq!(path, dir.join(".zen").join("settings.local.json"));
        let cli = crate::cli::Cli::parse_from(["zen", "--trust-folder"]);
        let cfg = crate::settings::resolve_config_with_home(&cli, &dir, Some(&home)).unwrap();
        assert_eq!(cfg.model, "deepseek-v4.1-flash");
        assert!(!cfg.model_auto);
        // Auto: the literal `auto` is saved, so auto mode survives.
        save_model_choice(
            &dir,
            true,
            "deepseek-v4.1-flash",
            crate::settings::DEFAULT_BASE_URL,
        )
        .unwrap();
        let cfg = crate::settings::resolve_config_with_home(&cli, &dir, Some(&home)).unwrap();
        assert!(cfg.model_auto);
        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn model_switch_persists_base_url_across_restart() {
        // Bug hunt #2 (Scout A B1 + Scout C F2): /model persists the
        // model id but not its base URL, so a cross-provider switch
        // breaks after restart - and /model auto silently loses the
        // provider. A restart must land on the same provider. The
        // default base IS the free pool now, so the switch starts
        // from a custom base URL instead.
        use clap::Parser;
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Full config env: ZEN_MANAGED_SETTINGS in the ambient env
        // overrides the persisted base URL this test pins.
        let _env_guards_removed = EnvGuard::remove_many(crate::settings::CONFIG_ENV);
        let _env_guard_set = EnvGuard::set("OPENROUTER_API_KEY", "or-key");
        let dir = std::env::temp_dir().join(format!("zen_model_baseurl_{}", uuid::Uuid::new_v4()));
        let home =
            std::env::temp_dir().join(format!("zen_model_baseurl_home_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&home).unwrap();
        let backend = std::sync::Arc::new(RecordingBackend {
            models: std::sync::Mutex::new(vec![]),
        });
        let mut agent = test_agent(backend);
        let cli = crate::cli::Cli::parse_from(["zen", "--trust-folder"]);
        let mut cfg = crate::settings::resolve_config_with_home(&cli, &dir, Some(&home)).unwrap();
        cfg.base_url = "https://custom.example/v1".to_string();
        cfg.api_key = Some("custom-key".to_string());
        let home_key = cfg.api_key.clone();
        apply_model_switch(
            &mut cfg,
            &mut agent,
            None,
            None,
            &home_key,
            "google/gemma-4-31b-it:free",
        )
        .unwrap();
        assert_eq!(cfg.base_url, "https://openrouter.ai/api/v1");
        report_model_switch(&dir, false, &cfg.model, &cfg.base_url, "switched");
        let cfg2 = crate::settings::resolve_config_with_home(&cli, &dir, Some(&home)).unwrap();
        assert_eq!(cfg2.model, "google/gemma-4-31b-it:free");
        assert_eq!(cfg2.base_url, "https://openrouter.ai/api/v1");
        // /model auto after the pin must keep the provider too.
        report_model_switch(&dir, true, &cfg.model, &cfg.base_url, "switched (auto)");
        let cfg3 = crate::settings::resolve_config_with_home(&cli, &dir, Some(&home)).unwrap();
        assert!(cfg3.model_auto);
        assert_eq!(cfg3.base_url, "https://openrouter.ai/api/v1");
        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn env_shadow_note_names_the_shadowing_vars() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env_guards = EnvGuard::remove_many(&["ZEN_MODEL", "ZEN_BASE_URL"]);
        assert!(env_shadow_note().is_none());
        unsafe { std::env::set_var("ZEN_MODEL", "env-pinned") };
        let note = env_shadow_note().expect("ZEN_MODEL shadows the saved model");
        assert!(note.contains("ZEN_MODEL"), "{note}");
        assert!(!note.contains("ZEN_BASE_URL"), "{note}");
        unsafe { std::env::set_var("ZEN_BASE_URL", "https://env.example/v1") };
        let note = env_shadow_note().expect("both vars shadow");
        assert!(
            note.contains("ZEN_MODEL") && note.contains("ZEN_BASE_URL"),
            "{note}"
        );
    }

    #[test]
    fn report_model_switch_persists_choice() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("zen_report_switch_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let _env_guards = EnvGuard::remove_many(&["ZEN_MODEL", "ZEN_BASE_URL"]);
        report_model_switch(
            &dir,
            false,
            "deepseek-v4.1-flash",
            crate::settings::DEFAULT_BASE_URL,
            "switched",
        );
        let path = dir.join(".zen").join("settings.local.json");
        assert!(path.exists(), "report_model_switch must persist choice");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("deepseek-v4.1-flash"),
            "saved model id missing"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_local_settings_leaves_no_temp_file() {
        let dir = std::env::temp_dir().join(format!("zen_atomic_save_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = save_local_settings(&dir, &[("model", "m1"), ("baseUrl", "http://x")]).unwrap();
        assert_eq!(path, dir.join(".zen").join("settings.local.json"));
        let text = std::fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["model"], "m1");
        assert_eq!(value["baseUrl"], "http://x");
        let mut names: Vec<String> = std::fs::read_dir(dir.join(".zen"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        // Issue #469: the settings lock file is a permanent companion
        // of the settings file, not a leftover temp file - it must be
        // the only other entry besides the settings file itself.
        assert_eq!(
            names,
            ["settings.local.json", "settings.local.lock"],
            "temp file must be renamed away"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_local_settings_concurrent_writers_never_tear_the_file() {
        let dir = std::env::temp_dir().join(format!("zen_atomic_race_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut handles = Vec::new();
        for t in 0..4 {
            let d = dir.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..25 {
                    let v = format!("model-{t}-{i}");
                    save_local_settings(&d, &[("model", v.as_str())]).unwrap();
                    // Every completed save leaves a parseable file:
                    // readers never observe a half-written document.
                    let text = std::fs::read_to_string(d.join(".zen").join("settings.local.json"))
                        .unwrap();
                    serde_json::from_str::<serde_json::Value>(&text)
                        .expect("settings file must never be torn or interleaved");
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        std::fs::remove_dir_all(&dir).ok();
    }
    #[test]
    fn save_local_settings_concurrent_writers_keep_each_others_keys() {
        // Issue #469: the read-modify-write in `save_local_settings`
        // had no lock, so two writers racing each other silently lost
        // one side's keys - the last rename won the whole document.
        // Each thread writes its own distinct key; every key must
        // survive, whichever write lands last.
        let dir = std::env::temp_dir().join(format!("zen_lost_update_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let start = std::sync::Arc::new(std::sync::Barrier::new(4));
        let mut handles = Vec::new();
        for t in 0..4 {
            let d = dir.clone();
            let start = start.clone();
            handles.push(std::thread::spawn(move || {
                start.wait();
                for i in 0..50 {
                    let key = format!("key-{t}");
                    let value = format!("v-{t}-{i}");
                    save_local_settings(&d, &[(key.as_str(), value.as_str())]).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let text = std::fs::read_to_string(dir.join(".zen").join("settings.local.json")).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        for t in 0..4 {
            let key = format!("key-{t}");
            assert!(
                value.get(&key).is_some(),
                "concurrent save lost {key}: final file is {text}"
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn lock_local_settings_acquires_and_releases() {
        // Issue #469 / PR #574: the settings lock itself had no direct
        // test - it was only exercised indirectly through
        // save_local_settings. Acquiring twice in a row (with a drop
        // between) pins the happy path the contention guard protects.
        let dir = std::env::temp_dir().join(format!("zen_lock_acquire_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let parent = dir.join(".zen");
        std::fs::create_dir_all(&parent).unwrap();
        {
            let _lock = lock_local_settings(&parent).unwrap();
            assert!(parent.join("settings.local.lock").exists());
        }
        // Dropped: the flock is released with the guard, so a second
        // acquire in the same process must succeed immediately.
        let _lock = lock_local_settings(&parent).unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    // Linux-only: on Windows the same contention yields
    // ErrorKind::Uncategorized (CI run 45926671546, PR #574), and on
    // macOS the raw error is 35 (EAGAIN), not 11 - so this premise
    // test must not run off Linux.
    #[cfg(target_os = "linux")]
    #[test]
    fn lock_contention_on_linux_is_would_block_with_raw_error_11() {
        // PR #574, repl.rs:2790: the contention guard also accepts a
        // raw OS error of 33 (Windows ERROR_LOCK_VIOLATION, which std
        // maps to ErrorKind::Other - issue #319). On Linux, flock
        // contention is always WouldBlock with raw error 11 (EAGAIN),
        // never 33 (EDOM on Linux, which flock never returns). This
        // test pins that Linux premise. The two mutants on the guard
        // itself are killed by the is_lock_contention_* tests below,
        // not by an exclusion in .cargo/mutants.toml.
        use fs2::FileExt;
        let dir =
            std::env::temp_dir().join(format!("zen_lock_contention_kind_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let parent = dir.join(".zen");
        std::fs::create_dir_all(&parent).unwrap();
        let lock_path = parent.join("settings.local.lock");
        let holder = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        holder.lock_exclusive().unwrap();
        let contender = std::fs::OpenOptions::new()
            .write(true)
            .open(&lock_path)
            .unwrap();
        let err = contender.try_lock_exclusive().unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        assert_eq!(err.raw_os_error(), Some(11));
        assert_ne!(err.raw_os_error(), Some(33));
        drop(holder);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn is_lock_contention_accepts_contention_errors() {
        // PR #574 (Z Tester fault injection): a non-WouldBlock error
        // must fail at once instead of retrying for 10 s. The guard
        // is classified here with synthetic errors so both mutants
        // on it are killed deterministically on every platform.
        // WouldBlock (any raw error) is contention.
        assert!(is_lock_contention(&std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "contended"
        )));
        // Raw 33 is Windows ERROR_LOCK_VIOLATION (issue #319):
        // contention even though std maps it to a non-WouldBlock kind.
        assert!(is_lock_contention(&std::io::Error::from_raw_os_error(33)));
    }

    #[test]
    fn is_lock_contention_rejects_other_errors() {
        // PR #574: kills both mutants on the guard. Replacing the
        // guard with true, or == with != in the raw-33 check, makes
        // these errors classify as contention (retry 10 s) instead
        // of failing at once.
        assert!(!is_lock_contention(&std::io::Error::other("other failure")));
        assert!(!is_lock_contention(&std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "missing"
        )));
        // Raw 22 (EINVAL on Linux) is not contention and not 33.
        assert!(!is_lock_contention(&std::io::Error::from_raw_os_error(22)));
        // Raw 11 is deliberately NOT asserted here: on Linux it maps
        // to WouldBlock (covered above) while on Windows it is a
        // different error, so a raw-11 assertion cannot be portable.
        // The Linux flock behaviour is pinned by
        // lock_contention_on_linux_is_would_block_with_raw_error_11.
    }

    #[test]
    fn lock_with_retry_fails_at_once_on_hard_error() {
        // PR #574, repl.rs:2800: the mutant replacing the call-site
        // guard `is_lock_contention(&e)` with `true` survives the
        // `is_lock_contention_*` tests - those only classify the
        // error, they never reach the guard. A hard error injected
        // here must fail at once with "cannot lock" instead of
        // retrying until the 10 s deadline and bailing "locked by
        // another process" (which is what the mutant does).
        let lock_path = std::path::Path::new("settings.local.lock");
        let start = std::time::Instant::now();
        let err =
            lock_with_retry(|| Err(std::io::Error::other("other failure")), lock_path).unwrap_err();
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "hard error must fail at once, took {:?}",
            start.elapsed()
        );
        assert!(
            err.to_string().starts_with("cannot lock"),
            "hard error must fail with 'cannot lock', got: {err}"
        );
    }

    #[test]
    fn lock_with_retry_retries_contention_then_succeeds() {
        // PR #574: the other half of the guard - contention must be
        // retried, not failed at once. A closure that contends twice
        // and then succeeds pins the retry branch of lock_with_retry.
        use std::sync::atomic::{AtomicUsize, Ordering};
        let attempts = AtomicUsize::new(0);
        let lock_path = std::path::Path::new("settings.local.lock");
        lock_with_retry(
            || {
                let n = attempts.fetch_add(1, Ordering::SeqCst);
                if n < 2 {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "contended",
                    ))
                } else {
                    Ok(())
                }
            },
            lock_path,
        )
        .unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn route_moves_free_pool_model_to_its_service() {
        // The free pool IS the default service now, so routing a
        // free-pool model keeps it on the default base and must not
        // clobber the key that is already set.
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env_guard = EnvGuard::set("OPENROUTER_API_KEY", "or-key");
        let mut cfg = test_cfg();
        cfg.model = "google/gemma-4-31b-it:free".to_string();
        cfg.api_key = Some("or-key".to_string());
        let routed = crate::settings::route_catalog_model(&mut cfg).unwrap();
        assert!(routed);
        assert_eq!(cfg.base_url, "https://openrouter.ai/api/v1");
        assert_eq!(cfg.api_key.as_deref(), Some("or-key"));
    }

    #[test]
    fn route_keeps_free_pool_model_without_key_on_default_base() {
        // The refusal this test used to cover died with the second
        // provider: the free pool IS the default base now, so the
        // startup router keeps a free-pool model there without
        // needing the key (the /model switch path still refuses
        // without it; the startup key gate is require_api_key).
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env_guard = EnvGuard::remove("OPENROUTER_API_KEY");
        let mut cfg = test_cfg();
        cfg.model = "google/gemma-4-31b-it:free".to_string();
        let routed = crate::settings::route_catalog_model(&mut cfg).unwrap();
        assert!(routed);
        assert_eq!(cfg.base_url, crate::settings::DEFAULT_BASE_URL);
        assert_eq!(cfg.model, "google/gemma-4-31b-it:free");
    }

    #[test]
    fn route_auto_with_ollama_bails_with_real_reason() {
        // `--provider ollama --model auto` must not end at the Ollama
        // readiness check, whose hint would be `ollama pull auto`
        // (PR #72 review follow-up).
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut cfg = test_cfg();
        cfg.ollama = true;
        cfg.model = "auto".to_string();
        let err = crate::settings::route_catalog_model(&mut cfg).unwrap_err();
        assert!(err.to_string().contains("Ollama"), "{err}");
        assert!(!err.to_string().contains("pull"), "{err}");
        // Casing must not change the meaning (PR #73 review
        // follow-up): `Auto` is refused with the same real reason.
        let mut cfg = test_cfg();
        cfg.ollama = true;
        cfg.model = "Auto".to_string();
        let err = crate::settings::route_catalog_model(&mut cfg).unwrap_err();
        assert!(err.to_string().contains("Ollama"), "{err}");
        assert!(!err.to_string().contains("pull"), "{err}");
    }

    #[test]
    fn route_auto_resolves_to_provider_default() {
        // Auto mode (Leader tin 7962): `auto` means the current
        // provider's best free model.
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut cfg = test_cfg();
        cfg.model = "auto".to_string();
        let routed = crate::settings::route_catalog_model(&mut cfg).unwrap();
        assert!(routed);
        assert_eq!(cfg.model, "nvidia/nemotron-3-ultra-550b-a55b:free");
        // The free-pool base is the default base now, so auto
        // resolves the same way there.
        let _env_guard = EnvGuard::set("OPENROUTER_API_KEY", "or-key");
        let mut cfg = test_cfg();
        cfg.model = "auto".to_string();
        cfg.base_url = crate::models::FREE_POOL_BASE_URL.to_string();
        let routed = crate::settings::route_catalog_model(&mut cfg).unwrap();
        assert!(routed);
        assert_eq!(cfg.model, "nvidia/nemotron-3-ultra-550b-a55b:free");
        // Casing must not change the meaning (PR #73 review
        // follow-up): `Auto` and `AUTO` resolve the same way.
        for spelling in ["Auto", "AUTO"] {
            let mut cfg = test_cfg();
            cfg.model = spelling.to_string();
            let routed = crate::settings::route_catalog_model(&mut cfg).unwrap();
            assert!(routed, "{spelling}");
            assert_eq!(
                cfg.model, "nvidia/nemotron-3-ultra-550b-a55b:free",
                "{spelling}"
            );
        }
        // A custom base has no known provider: auto refuses clearly
        // instead of sending the literal string "auto" to the gateway.
        let mut cfg = test_cfg();
        cfg.model = "auto".to_string();
        cfg.base_url = "https://example.invalid/v1".to_string();
        let err = crate::settings::route_catalog_model(&mut cfg).unwrap_err();
        assert!(err.to_string().contains("known provider"), "{err}");
    }

    #[test]
    fn route_leaves_custom_base_url_untouched() {
        // F3: the user pointed the client at another endpoint by
        // hand while the model is still a catalog entry. Routing
        // must not rewrite the model or the key for an endpoint it
        // does not own - that broke working custom-base setups.
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut cfg = test_cfg();
        // The free-pool URL is the default base now, not a custom
        // one, so the custom endpoint is a different host.
        cfg.base_url = "https://custom.example/v1".to_string();
        cfg.api_key = Some("custom-key".to_string());
        let routed = crate::settings::route_catalog_model(&mut cfg).unwrap();
        assert!(!routed);
        assert_eq!(cfg.model, "nvidia/nemotron-3-ultra-550b-a55b:free");
        assert_eq!(cfg.base_url, "https://custom.example/v1");
        assert_eq!(cfg.api_key.as_deref(), Some("custom-key"));
    }

    /// C3: the `persist -> ()` mutant was missed: no test observed
    /// a turn reaching the transcript file. Persisting must write
    /// the fresh messages so the turn survives a restart.
    #[test]
    fn c3_persist_writes_turn_to_transcript() {
        let dir = std::env::temp_dir().join(format!("zen_c3_persist_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let transcript = dir.join("sess.jsonl");
        let backend = std::sync::Arc::new(RecordingBackend {
            models: std::sync::Mutex::new(vec![]),
        });
        let mut agent = test_agent(backend);
        agent.set_messages(vec![
            zen_core::ChatMessage::user("hello"),
            zen_core::ChatMessage::assistant(Some("hi".into()), None),
        ]);
        let mut writer = crate::session::TranscriptWriter::new(transcript.clone(), "sess", &dir);
        super::persist(&mut writer, &[], &agent);
        assert_eq!(
            crate::session::load_history(&transcript).unwrap(),
            agent.messages()
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod welcome_box_tests {
    use super::*;
    use repl_polish::Theme;

    fn plain_box(
        version: &str,
        model: &str,
        cwd: &str,
        branch: Option<&str>,
        sessions: &[(String, std::path::PathBuf)],
        ephemeral: bool,
    ) -> String {
        welcome_box(
            Theme::None,
            version,
            model,
            cwd,
            branch,
            sessions,
            ephemeral,
        )
    }

    #[test]
    fn welcome_box_has_border_and_contents() {
        let out = plain_box(
            "0.1.0",
            "google/gemini-4-argon:free",
            "/home/zen",
            None,
            &[],
            false,
        );
        assert!(out.starts_with('╭'));
        assert!(out.ends_with('╯'));
        assert!(out.contains("✓ zen 0.1.0"));
        assert!(out.contains("model  gemini-4-argon:free  ·  google"));
        assert!(out.contains("cwd    /home/zen"));
        assert!(out.contains("/model to switch · /help for commands"));
        assert!(!out.contains("EPHEMERAL"));
        // First run: no greeting without a previous session.
        assert!(!out.contains("Welcome back!"));
        // v2: the block-Z mark is gone.
        assert!(!out.contains('█'));
    }

    #[test]
    fn welcome_box_marks_ephemeral_mode() {
        let out = plain_box("0.1.0", "m", "/tmp", None, &[], true);
        assert!(out.contains("EPHEMERAL MODE"));
    }

    #[test]
    fn welcome_box_lines_share_one_width() {
        let out = plain_box(
            "0.1.0",
            "a-very-long-model-id-that-stretches-the-box",
            "/x",
            None,
            &[],
            false,
        );
        let widths: Vec<usize> = out.lines().map(|l| l.chars().count()).collect();
        assert!(widths.windows(2).all(|w| w[0] == w[1]));
    }

    #[test]
    fn welcome_box_caps_width_at_sixty() {
        let out = plain_box(
            "0.1.0",
            "google/gemini-4-argon:free",
            "/home/zen/a/very/long/path/that/should/not/set/the/box/width/at/all",
            None,
            &[],
            false,
        );
        // Inner width 60 + 2 border chars + 2 padding = 64 max per line.
        assert!(out.lines().all(|l| l.chars().count() <= 64));
        assert!(out.contains('…'), "cwd should be middle-truncated");
    }

    #[test]
    fn welcome_box_greets_returning_users() {
        let sessions = vec![(
            "sess-1".to_string(),
            std::path::PathBuf::from("/tmp/x.jsonl"),
        )];
        let out = plain_box("0.1.0", "m", "/tmp", Some("dev/x"), &sessions, false);
        assert!(out.contains("Welcome back!"));
        assert!(out.contains("branch dev/x"));
    }

    #[test]
    fn split_model_id_handles_plain_ids() {
        assert_eq!(
            split_model_id("google/gemini-4-argon:free"),
            ("google", "gemini-4-argon:free")
        );
        assert_eq!(split_model_id("local-model"), ("", "local-model"));
    }

    #[test]
    fn truncate_middle_keeps_head_and_tail() {
        let out = truncate_middle("~/a/b/c/d/e/f/g", 12);
        assert!(out.contains('…'));
        assert!(out.chars().count() <= 12);
        assert!(out.starts_with("~/a"));
    }
}

/// Tests pinning the PR #208 missed mutants in this file (head bc1410c).
///
/// Each test is written as a table where a single case separates the two
/// sides of one boolean operator, following the
/// `classify_api_error_matches_each_single_signal` pattern in
/// `zen-agent`: any one-operator mutation must flip at least one case.
///
/// The print-only branches (`/worktree`, `poll_hook_watchers` system
/// messages) cannot be observed in-process - the test harness captures
/// `println!` - so they use the subprocess-probe pattern from
/// `acp::tests`: a `__pr208_probe_*` test that does the work when its
/// env var is set (a no-op otherwise) and a parent test that spawns the
/// current test binary with `--exact --nocapture` and asserts on the
/// child's stdout/stderr.
#[cfg(test)]
mod pr208_mutant_tests {
    use super::*;
    use crate::settings::{ENV_LOCK, EnvGuard};
    use clap::Parser;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn temp_dir(prefix: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("{prefix}_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_cfg() -> crate::settings::ResolvedConfig {
        use clap::Parser;
        // Caller holds ENV_LOCK; isolate from ambient model/base-url/key
        // env so the resolved config is the plain default one (same
        // contract as the test_cfg helper above).
        let _env_guards = EnvGuard::remove_many(crate::settings::CONFIG_ENV);
        let cli = crate::cli::Cli::parse_from(["zen"]);
        let dir = temp_dir("zen_pr208_cfg");
        let home = temp_dir("zen_pr208_home");
        let cfg = crate::settings::resolve_config_with_home(&cli, &dir, Some(&home)).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_dir_all(&home).ok();
        cfg
    }

    struct RecordingBackend {
        models: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl zen_core::LlmBackend for RecordingBackend {
        async fn chat(&self, req: zen_core::ChatRequest) -> anyhow::Result<zen_core::ChatResponse> {
            self.models.lock().unwrap().push(req.model);
            Ok(zen_core::ChatResponse {
                message: zen_core::ChatMessage::assistant(Some("ok".into()), None),
                usage: zen_core::Usage::default(),
                finish_reason: None,
            })
        }
    }

    /// Backend that records the text of every message in every request,
    /// so a test can see what prompt a turn actually sent.
    struct PromptRecordingBackend {
        prompts: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl zen_core::LlmBackend for PromptRecordingBackend {
        async fn chat(&self, req: zen_core::ChatRequest) -> anyhow::Result<zen_core::ChatResponse> {
            let mut texts = Vec::new();
            for m in &req.messages {
                texts.push(m.text_ref().unwrap_or("").to_string());
            }
            self.prompts.lock().unwrap().push(texts.join("\n"));
            Ok(zen_core::ChatResponse {
                message: zen_core::ChatMessage::assistant(Some("ok".into()), None),
                usage: zen_core::Usage::default(),
                finish_reason: None,
            })
        }
    }

    struct AllowAll;

    impl zen_core::PermissionChecker for AllowAll {
        fn check(
            &self,
            _name: &str,
            _input: &serde_json::Value,
            _read_only: bool,
            _ctx: &zen_core::ToolContext,
        ) -> zen_core::PermissionDecision {
            zen_core::PermissionDecision::Allow
        }
    }

    fn test_agent_with_hooks<L>(
        llm: std::sync::Arc<L>,
        hooks: std::sync::Arc<dyn zen_core::HookRunner>,
    ) -> zen_agent::Agent
    where
        L: zen_core::LlmBackend + 'static,
    {
        let dir = temp_dir("zen_pr208_ctx");
        let ctx = zen_core::ToolContext::new(dir, "test-session");
        let config = zen_agent::AgentConfig {
            model: "google/gemini-4-argon:free".to_string(),
            ..Default::default()
        };
        zen_agent::Agent::new(
            llm,
            zen_core::ToolRegistry::new(),
            std::sync::Arc::new(AllowAll),
            None,
            hooks,
            std::sync::Arc::new(zen_core::NullSink),
            ctx,
            config,
        )
    }

    fn make_repl<'a>(
        session_id: &'a mut String,
        writer: &'a mut crate::session::TranscriptWriter,
        dir: &Path,
    ) -> ReplState<'a> {
        ReplState {
            session_id,
            writer,
            mcp_status: vec![],
            interrupts: None,
            recorder: None,
            home_api_key: None,
            auto_model: false,
            goal: None,
            personality: repl_polish::Personality::default(),
            theme: repl_polish::Theme::default(),
            vim_mode: false,
            base_system_prompt: String::new(),
            pre_plan_mode: zen_core::PermissionMode::Default,
            pending_plan: None,
            scope: crate::doneguard::ScopeGuard::default(),
            scope_seeded: false,
            checkpoints: std::sync::Arc::new(zen_tools::checkpoint::Checkpoints::new(
                dir.join("checkpoints"),
            )),
            progress: std::sync::Arc::new(crate::repl_progress::ReplProgressSink::new()),
            flightdeck: std::sync::Arc::new(std::sync::Mutex::new(
                zen_flightdeck::FlightdeckState::new(
                    "test-session",
                    "mock-model",
                    128_000,
                    zen_core::PermissionMode::Default,
                    "auto",
                ),
            )),
            flightdeck_gate: std::sync::Arc::new(zen_flightdeck::GateBridge::new()),
            model_rows: Vec::new(),
        }
    }

    /// A hook runner driven by a closure, recording every call as
    /// `(Debug(event), matcher_target)`.
    type HookHandler = std::sync::Arc<
        dyn Fn(zen_core::HookEvent, &str, &serde_json::Value) -> zen_core::HookOutcome
            + Send
            + Sync,
    >;

    struct ScriptedHooks {
        handler: HookHandler,
        calls: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
    }

    impl ScriptedHooks {
        fn new(
            handler: impl Fn(zen_core::HookEvent, &str, &serde_json::Value) -> zen_core::HookOutcome
            + Send
            + Sync
            + 'static,
        ) -> std::sync::Arc<Self> {
            std::sync::Arc::new(Self {
                handler: std::sync::Arc::new(handler),
                calls: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            })
        }

        fn called(&self, event: &str) -> bool {
            self.calls.lock().unwrap().iter().any(|(e, _)| e == event)
        }

        fn calls(&self) -> Vec<(String, String)> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl zen_core::HookRunner for ScriptedHooks {
        async fn run(
            &self,
            event: zen_core::HookEvent,
            target: &str,
            payload: serde_json::Value,
        ) -> zen_core::HookOutcome {
            self.calls
                .lock()
                .unwrap()
                .push((format!("{event:?}"), target.to_string()));
            (self.handler)(event, target, &payload)
        }
    }

    /// Run one `__pr208_probe_*` test as a subprocess and return its
    /// combined stdout + stderr. The probe test name is the full libtest
    /// path, e.g. `repl::pr208_mutant_tests::__pr208_probe_worktree`.
    /// The child's stdin is null: probes must never block on it (the
    /// in-process `Ask` test used to hang here reading a pipe).
    fn run_probe(test_path: &str, env_key: &str, env_val: &str) -> String {
        run_probe_with_stdin(test_path, env_key, env_val, None)
    }

    /// Like `run_probe`, but feeds `stdin_data` to the child's stdin
    /// and then closes it, so the child reads the input followed by
    /// EOF. Used by the `Ask` probe to answer the confirmation prompt.
    fn run_probe_with_stdin(
        test_path: &str,
        env_key: &str,
        env_val: &str,
        stdin_data: Option<&[u8]>,
    ) -> String {
        use std::io::Write;
        let exe = std::env::current_exe().unwrap();
        let mut cmd = std::process::Command::new(exe);
        cmd.args([test_path, "--exact", "--nocapture"])
            .env(env_key, env_val);
        let out = match stdin_data {
            Some(data) => {
                // Pipe stdout/stderr too: without this the child
                // inherits the parent's stdio and wait_with_output
                // returns empty output, so callers see nothing.
                cmd.stdin(std::process::Stdio::piped());
                cmd.stdout(std::process::Stdio::piped());
                cmd.stderr(std::process::Stdio::piped());
                let mut child = cmd.spawn().unwrap();
                child.stdin.take().unwrap().write_all(data).unwrap();
                // Dropping the stdin handle closes the pipe, so the
                // child sees EOF right after the input.
                child.wait_with_output().unwrap()
            }
            None => {
                cmd.stdin(std::process::Stdio::null());
                cmd.output().unwrap()
            }
        };
        assert!(
            out.status.success(),
            "probe {test_path} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
        combined.push_str(&String::from_utf8_lossy(&out.stderr));
        combined
    }

    fn switch_setup(
        hooks: std::sync::Arc<dyn zen_core::HookRunner>,
    ) -> (
        crate::settings::ResolvedConfig,
        zen_agent::Agent,
        String,
        crate::session::TranscriptWriter,
        std::path::PathBuf,
    ) {
        let backend = std::sync::Arc::new(RecordingBackend {
            models: std::sync::Mutex::new(vec![]),
        });
        let agent = test_agent_with_hooks(backend, hooks);
        let cfg = test_cfg();
        let dir = temp_dir("zen_pr208_switch");
        let session_id = crate::session::new_session_id();
        let writer =
            crate::session::TranscriptWriter::new(dir.join("session.jsonl"), &session_id, &dir);
        // The writer stores its own copy of the session id; hand that
        // back so the caller owns a `String` to lend to `make_repl`.
        let session_id = writer.session_id.clone();
        (cfg, agent, session_id, writer, dir)
    }

    // Mutant #25 (repl.rs:1281): deleting the `Deny` arm lets a denied
    // switch proceed. The switch must fail with the hook's reason and
    // the model must stay put; the Post hook must not run either.
    #[tokio::test]
    async fn pre_model_switch_deny_blocks_switch_and_keeps_model() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let hooks = ScriptedHooks::new(|event, _, _| match event {
            zen_core::HookEvent::PreModelSwitch => zen_core::HookOutcome {
                permission_override: Some(zen_core::PermissionDecision::Deny(
                    "denied by policy".into(),
                )),
                ..Default::default()
            },
            _ => zen_core::HookOutcome::default(),
        });
        let (mut cfg, mut agent, mut session_id, mut writer, dir) = switch_setup(hooks.clone());
        let mut repl = make_repl(&mut session_id, &mut writer, &dir);
        drop(_env);
        let result = switch_model_with_hooks(ModelSwitchRequest {
            requested: "nvidia/nemotron-3-ultra-550b-a55b:free",
            source: "test",
            cfg: &mut cfg,
            agent: &mut agent,
            repl: &mut repl,
            home: None,
        })
        .await;
        assert_eq!(result, Err("denied by policy".to_string()));
        assert_eq!(agent.config.model, "google/gemini-4-argon:free");
        assert!(hooks.called("PreModelSwitch"));
        assert!(!hooks.called("PostModelSwitch"));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Probe for the `Ask` arm (mutants #26/#27/#28), run as a
    /// subprocess because `prompt_yes_no` reads process stdin: the
    /// parent controls stdin (null = EOF, `y\n` = yes). Without
    /// `PR208_ASK_EXPECT` it is a no-op. The env value is `"decline"`
    /// or `"proceed"`.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // floor-guard: ENV_LOCK held across await on purpose, env must not change mid-test
    async fn __pr208_probe_ask() {
        let Ok(expect) = std::env::var("PR208_ASK_EXPECT") else {
            return;
        };
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // The switch target is a catalog entry now, so routing needs
        // the provider key; the probe asserts on the hook arms.
        let _key_guard = EnvGuard::set("OPENROUTER_API_KEY", "test-openrouter-key");
        let hooks = ScriptedHooks::new(|event, _, _| match event {
            zen_core::HookEvent::PreModelSwitch => zen_core::HookOutcome {
                permission_override: Some(zen_core::PermissionDecision::Ask),
                ..Default::default()
            },
            _ => zen_core::HookOutcome::default(),
        });
        let (mut cfg, mut agent, mut session_id, mut writer, dir) = switch_setup(hooks.clone());
        let mut repl = make_repl(&mut session_id, &mut writer, &dir);
        // The env lock stays held across the await: the switch
        // reads OPENROUTER_API_KEY from the env during the await,
        // and a sibling test changing it mid-await flakes this
        // test (see the allow on this test).
        let result = switch_model_with_hooks(ModelSwitchRequest {
            requested: "nvidia/nemotron-3-ultra-550b-a55b:free",
            source: "test",
            cfg: &mut cfg,
            agent: &mut agent,
            repl: &mut repl,
            home: None,
        })
        .await;
        match expect.as_str() {
            "decline" => {
                let err = result.expect_err("an unconfirmed Ask switch must be declined");
                assert!(err.contains("declined"), "{err}");
                assert_eq!(agent.config.model, "google/gemini-4-argon:free");
                assert!(!hooks.called("PostModelSwitch"));
            }
            "proceed" => {
                assert!(result.is_ok(), "{result:?}");
                assert_eq!(agent.config.model, "nvidia/nemotron-3-ultra-550b-a55b:free");
                assert!(hooks.called("PostModelSwitch"));
            }
            _ => panic!("unknown PR208_ASK_EXPECT value: {expect}"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    // Mutants #26/#27 (repl.rs:1283): the `Ask` arm declines when the
    // user does not confirm. The probe runs with stdin null, so
    // `prompt_yes_no` reads EOF and returns false. Deleting the `!`
    // (#26) or forcing the guard to false (#27) both let the switch
    // proceed, so the probe's decline assertion fails under either.
    #[test]
    fn pre_model_switch_ask_without_confirmation_declines_switch() {
        run_probe(
            "repl::pr208_mutant_tests::__pr208_probe_ask",
            "PR208_ASK_EXPECT",
            "decline",
        );
    }

    // Mutant #28 (repl.rs:1283): forcing the guard to true declines
    // even when the user answers yes. The probe runs with `y` on
    // stdin, so the switch must proceed under the original code.
    #[test]
    fn pre_model_switch_ask_with_confirmation_proceeds() {
        run_probe_with_stdin(
            "repl::pr208_mutant_tests::__pr208_probe_ask",
            "PR208_ASK_EXPECT",
            "proceed",
            Some(b"y\n"),
        );
    }

    // Mutants #29 (repl.rs:1298, call in `switch_model_with_hooks`)
    // and #30 (repl.rs:1328, the feedback filter in
    // `fire_post_model_switch`): a Post hook that returns feedback has
    // it stashed for the next turn. Replacing the call with `()` (#29)
    // or dropping the `!` in the filter (#30, which then keeps only
    // empty feedback) both leave the stash empty.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // floor-guard: ENV_LOCK held across await on purpose, env must not change mid-test
    async fn post_model_switch_feedback_is_stashed_for_next_turn() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // The switch target is a catalog entry now, so routing needs
        // the provider key; the test asserts on the hook feedback.
        let _key_guard = EnvGuard::set("OPENROUTER_API_KEY", "test-openrouter-key");
        let hooks = ScriptedHooks::new(|event, _, _| match event {
            zen_core::HookEvent::PostModelSwitch => zen_core::HookOutcome {
                feedback: Some("post-switch context".into()),
                ..Default::default()
            },
            _ => zen_core::HookOutcome::default(),
        });
        let (mut cfg, mut agent, mut session_id, mut writer, dir) = switch_setup(hooks.clone());
        let mut repl = make_repl(&mut session_id, &mut writer, &dir);
        // The env lock stays held across the await: the switch
        // reads OPENROUTER_API_KEY from the env during the await,
        // and a sibling test changing it mid-await flakes this
        // test (see the allow on this test).
        let result = switch_model_with_hooks(ModelSwitchRequest {
            requested: "nvidia/nemotron-3-ultra-550b-a55b:free",
            source: "test",
            cfg: &mut cfg,
            agent: &mut agent,
            repl: &mut repl,
            home: None,
        })
        .await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(agent.config.model, "nvidia/nemotron-3-ultra-550b-a55b:free");
        assert!(hooks.called("PostModelSwitch"));
        assert_eq!(agent.pending_hook_context, vec!["post-switch context"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    // Mutant #30, other direction: whitespace-only feedback is not
    // context. Dropping the `!` keeps exactly the whitespace feedback
    // and stashes it.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // floor-guard: ENV_LOCK held across await on purpose, env must not change mid-test
    async fn post_model_switch_whitespace_feedback_is_not_stashed() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // The switch target is a catalog entry now, so routing needs
        // the provider key; the test asserts on the hook feedback.
        let _key_guard = EnvGuard::set("OPENROUTER_API_KEY", "test-openrouter-key");
        let hooks = ScriptedHooks::new(|event, _, _| match event {
            zen_core::HookEvent::PostModelSwitch => zen_core::HookOutcome {
                feedback: Some("   ".into()),
                ..Default::default()
            },
            _ => zen_core::HookOutcome::default(),
        });
        let (mut cfg, mut agent, mut session_id, mut writer, dir) = switch_setup(hooks.clone());
        let mut repl = make_repl(&mut session_id, &mut writer, &dir);
        // The env lock stays held across the await: the switch
        // reads OPENROUTER_API_KEY from the env during the await,
        // and a sibling test changing it mid-await flakes this
        // test (see the allow on this test).
        let result = switch_model_with_hooks(ModelSwitchRequest {
            requested: "nvidia/nemotron-3-ultra-550b-a55b:free",
            source: "test",
            cfg: &mut cfg,
            agent: &mut agent,
            repl: &mut repl,
            home: None,
        })
        .await;
        assert!(result.is_ok(), "{result:?}");
        assert!(agent.pending_hook_context.is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    // Mutants #31/#32 (repl.rs:1488, whole function forced to false /
    // true) and #33 (repl.rs:1492, deleting the `!` in
    // `.map(|a| !a.is_empty())`): each case separates one side.
    // `[]` and a missing entry are false, a non-empty array is true,
    // and a non-array value is false.
    #[test]
    fn worktree_hooks_configured_matches_only_nonempty_hook_arrays() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut cfg = test_cfg();
        let cases: Vec<(serde_json::Value, &str, bool)> = vec![
            (serde_json::json!({}), "WorktreeCreate", false),
            (
                serde_json::json!({"WorktreeCreate": []}),
                "WorktreeCreate",
                false,
            ),
            (
                serde_json::json!({"WorktreeCreate": [{"command": "x"}]}),
                "WorktreeCreate",
                true,
            ),
            (
                serde_json::json!({"WorktreeCreate": "not-an-array"}),
                "WorktreeCreate",
                false,
            ),
            (
                serde_json::json!({"WorktreeCreate": null}),
                "WorktreeCreate",
                false,
            ),
            (
                serde_json::json!({"WorktreeRemove": [{"command": "x"}]}),
                "WorktreeCreate",
                false,
            ),
            (
                serde_json::json!({"WorktreeRemove": [{"command": "x"}]}),
                "WorktreeRemove",
                true,
            ),
            (
                serde_json::json!({"WorktreeCreate": [{}, {}]}),
                "WorktreeCreate",
                true,
            ),
        ];
        for (hooks, event, expected) in cases {
            cfg.hooks = hooks;
            assert_eq!(
                worktree_hooks_configured(&cfg, event),
                expected,
                "hooks={} event={event}",
                cfg.hooks
            );
        }
    }

    /// Probe for the `/worktree` hook branches (mutants #34-42), run as
    /// a subprocess by the table tests below so they can assert on the
    /// `println!` / `eprintln!` output. Without `PR208_WORKTREE_JSON`
    /// it is a no-op. The JSON carries one scenario:
    /// `{"op": "rm" | "create", "failed": bool, "blocked": bool,
    /// "worktree_path": string | null, "feedback": string | null,
    /// "exists": bool, "cwd": string, "name": string}`.
    #[tokio::test]
    async fn __pr208_probe_worktree() {
        let Ok(json) = std::env::var("PR208_WORKTREE_JSON") else {
            return;
        };
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        let op = v["op"].as_str().unwrap();
        let failed = v["failed"].as_bool().unwrap();
        let blocked = v["blocked"].as_bool().unwrap();
        let worktree_path = v["worktree_path"].as_str().map(str::to_string);
        let feedback = v["feedback"].as_str().map(str::to_string);
        let exists = v["exists"].as_bool().unwrap();
        let cwd = std::path::PathBuf::from(v["cwd"].as_str().unwrap());
        let name = v["name"].as_str().unwrap().to_string();
        let repo = cwd.file_name().and_then(|n| n.to_str()).unwrap_or("repo");
        let wt_path = cwd.join(format!("../{repo}-{name}"));
        if exists {
            std::fs::create_dir_all(&wt_path).unwrap();
        }
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let hooks = ScriptedHooks::new(move |event, _, _| match event {
            zen_core::HookEvent::WorktreeRemove | zen_core::HookEvent::WorktreeCreate => {
                zen_core::HookOutcome {
                    blocked,
                    failed,
                    worktree_path: worktree_path.clone(),
                    feedback: feedback.clone(),
                    ..Default::default()
                }
            }
            _ => zen_core::HookOutcome::default(),
        });
        let backend = std::sync::Arc::new(RecordingBackend {
            models: std::sync::Mutex::new(vec![]),
        });
        let mut agent = test_agent_with_hooks(backend, hooks);
        let mut cfg = test_cfg();
        cfg.hooks = serde_json::json!({
            "WorktreeRemove": [{"command": "hook"}],
            "WorktreeCreate": [{"command": "hook"}],
        });
        let cli = crate::cli::Cli::parse_from(["zen"]);
        let mut session_id = crate::session::new_session_id();
        let mut writer =
            crate::session::TranscriptWriter::new(cwd.join("session.jsonl"), &session_id, &cwd);
        let mut repl = make_repl(&mut session_id, &mut writer, &cwd);
        drop(_env);
        let line = if op == "rm" {
            format!("/worktree rm {name}")
        } else if op == "rm-bare" {
            "/worktree rm".to_string()
        } else if op == "list" {
            "/worktree".to_string()
        } else {
            format!("/worktree {name}")
        };
        let action = handle_slash(&line, &cli, &cwd, None, &mut cfg, &mut repl, &mut agent)
            .await
            .unwrap();
        assert!(matches!(action, LineAction::Continue));
    }

    /// One `/worktree` probe scenario: the hook outcome the probe's
    /// hooks return plus the filesystem state the probe sets up.
    struct WorktreeScenario<'a> {
        op: &'a str,
        failed: bool,
        blocked: bool,
        worktree_path: Option<&'a str>,
        feedback: Option<&'a str>,
        exists: bool,
        cwd: &'a Path,
        name: &'a str,
    }

    fn worktree_probe_output(s: WorktreeScenario<'_>) -> String {
        let json = serde_json::json!({
            "op": s.op,
            "failed": s.failed,
            "blocked": s.blocked,
            "worktree_path": s.worktree_path,
            "feedback": s.feedback,
            "exists": s.exists,
            "cwd": s.cwd.display().to_string(),
            "name": s.name,
        });
        run_probe(
            "repl::pr208_mutant_tests::__pr208_probe_worktree",
            "PR208_WORKTREE_JSON",
            &json.to_string(),
        )
    }

    fn worktree_probe_cleanup(dir: &Path, name: &str) {
        let repo = dir.file_name().and_then(|n| n.to_str()).unwrap_or("repo");
        std::fs::remove_dir_all(dir.join(format!("../{repo}-{name}"))).ok();
        std::fs::remove_dir_all(dir).ok();
    }

    // Mutants #34/#35/#36 (repl.rs:1840):
    // `if !removed.failed || !wt_path.exists()`. One case per row of
    // the truth table; each mutant flips at least one row:
    // #34 (drop the first `!`) flips (false,true) and (true,true);
    // #35 (`||` -> `&&`) flips (true,false) and (false,true);
    // #36 (drop the second `!`) flips (true,false) and (true,true).
    #[test]
    fn worktree_remove_hook_outcome_table() {
        for (failed, exists, removed) in [
            (false, false, true),
            (false, true, true),
            (true, false, true),
            (true, true, false),
        ] {
            let dir = temp_dir("zen_pr208_wtrm");
            let repo = dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap()
                .to_string();
            let wt_path = dir.join(format!("../{repo}-feat1"));
            let out = worktree_probe_output(WorktreeScenario {
                op: "rm",
                failed,
                blocked: false,
                worktree_path: None,
                feedback: None,
                exists,
                cwd: &dir,
                name: "feat1",
            });
            let removed_marker = format!("removed worktree {}", wt_path.display());
            let kept_marker = format!("worktree removal failed, kept: {}", wt_path.display());
            if removed {
                assert!(
                    out.contains(&removed_marker),
                    "failed={failed} exists={exists}: expected removal, got:\n{out}"
                );
                assert!(
                    !out.contains(&kept_marker),
                    "failed={failed} exists={exists}: unexpected kept message:\n{out}"
                );
            } else {
                assert!(
                    out.contains(&kept_marker),
                    "failed={failed} exists={exists}: expected kept, got:\n{out}"
                );
                assert!(
                    !out.contains(&removed_marker),
                    "failed={failed} exists={exists}: unexpected removal:\n{out}"
                );
            }
            worktree_probe_cleanup(&dir, "feat1");
        }
    }

    // Mutants #37-#41 (repl.rs:1869):
    // `Some(p) if !created.blocked && !created.failed`. The guard must
    // pass only when a path was returned and neither flag is set:
    // #11: every row with a path uses a real registered worktree, so the
    // isolation check inside the arm passes and the guard stays decisive.
    // #37 (drop the first `!`) flips (blocked=true, failed=false);
    // #38 (guard -> false) flips the all-clear row;
    // #39 (guard -> true) flips every blocked/failed row with a path;
    // #40 (`&&` -> `||`) flips (true,false) and (false,true);
    // #41 (drop the second `!`) flips (false,true).
    /// Sets up a real git repo at `dir` with a real registered worktree
    /// at `path` on `branch`, so a WorktreeCreate hook returning `path`
    /// passes the #11 isolation check in the probe.
    fn setup_registered_worktree(dir: &Path, path: &str, branch: &str) {
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };
        assert!(git(&["init", "-q", "-b", "main"]), "setup: git init");
        assert!(
            git(&[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ]),
            "setup: git commit"
        );
        assert!(
            git(&["worktree", "add", "-b", branch, "--", path]),
            "setup: git worktree add"
        );
    }

    #[test]
    fn worktree_create_hook_guard_table() {
        for (blocked, failed, with_path, created) in [
            (false, false, true, true),
            (true, false, true, false),
            (false, true, true, false),
            (true, true, true, false),
            (false, false, false, false),
        ] {
            let dir = temp_dir("zen_pr208_wtcr");
            let path = if with_path {
                Some(
                    std::env::temp_dir()
                        .join(format!("zen_pr208_created_{}", uuid::Uuid::new_v4()))
                        .display()
                        .to_string(),
                )
            } else {
                None
            };
            if let Some(p) = &path {
                setup_registered_worktree(&dir, p, "feat1");
            }
            let out = worktree_probe_output(WorktreeScenario {
                op: "create",
                failed,
                blocked,
                worktree_path: path.as_deref(),
                feedback: None,
                exists: false,
                cwd: &dir,
                name: "feat1",
            });
            if created {
                let marker = format!(
                    "created worktree {} on branch feat1",
                    path.as_deref().unwrap()
                );
                assert!(
                    out.contains(&marker),
                    "blocked={blocked} failed={failed} path={path:?}: expected creation, got:\n{out}"
                );
            } else {
                assert!(
                    out.contains("failed:"),
                    "blocked={blocked} failed={failed} path={path:?}: expected failure, got:\n{out}"
                );
                assert!(
                    !out.contains("created worktree"),
                    "blocked={blocked} failed={failed} path={path:?}: unexpected creation:\n{out}"
                );
            }
            if let Some(p) = &path {
                std::fs::remove_dir_all(p).ok();
            }
            worktree_probe_cleanup(&dir, "feat1");
        }
    }

    // #11: a WorktreeCreate hook returning a path that is not a
    // registered worktree of this repo is refused, never announced as
    // an isolated session.
    #[test]
    fn worktree_create_hook_unregistered_path_refused() {
        let dir = temp_dir("zen_pr208_wtunreg");
        let path = std::env::temp_dir()
            .join(format!("zen_pr208_created_{}", uuid::Uuid::new_v4()))
            .display()
            .to_string();
        let out = worktree_probe_output(WorktreeScenario {
            op: "create",
            failed: false,
            blocked: false,
            worktree_path: Some(&path),
            feedback: None,
            exists: false,
            cwd: &dir,
            name: "feat1",
        });
        assert!(
            out.contains("failed: WorktreeCreate hook returned"),
            "expected refusal, got:\n{out}"
        );
        assert!(
            !out.contains("created worktree"),
            "unexpected creation:\n{out}"
        );
        std::fs::remove_dir_all(&path).ok();
        worktree_probe_cleanup(&dir, "feat1");
    }

    // #11: when the WorktreeCreate hook returns a worktree that already
    // carries an isolation record, the handler must announce creation
    // only when the record's task matches the requested name. Flipping
    // the `record.task == *name` check would announce a foreign task's
    // worktree as created (and report the matching one as failed), so
    // this test kills the `==` -> `!=` mutant.
    #[test]
    fn worktree_create_hook_record_task_match() {
        // Matching record: the hook's worktree is isolated for the
        // requested task, so creation is announced.
        let dir = temp_dir("zen_pr208_wtmatch");
        let path = std::env::temp_dir()
            .join(format!("zen_pr208_created_{}", uuid::Uuid::new_v4()))
            .display()
            .to_string();
        setup_registered_worktree(&dir, &path, "feat1");
        crate::git::create_isolation_record(
            std::path::Path::new(&path),
            "feat1",
            "feat1",
            "sess-1",
        )
        .expect("record");
        let out = worktree_probe_output(WorktreeScenario {
            op: "create",
            failed: false,
            blocked: false,
            worktree_path: Some(&path),
            feedback: None,
            exists: false,
            cwd: &dir,
            name: "feat1",
        });
        let marker = format!("created worktree {path} on branch feat1");
        assert!(
            out.contains(&marker),
            "matching record must announce creation, got:\n{out}"
        );
        assert!(
            !out.contains("failed:"),
            "matching record must not report failure, got:\n{out}"
        );
        std::fs::remove_dir_all(&path).ok();
        worktree_probe_cleanup(&dir, "feat1");

        // Mismatched record: the worktree belongs to another task, so
        // the handler must refuse it, never announce creation.
        let dir = temp_dir("zen_pr208_wtmismatch");
        let path = std::env::temp_dir()
            .join(format!("zen_pr208_created_{}", uuid::Uuid::new_v4()))
            .display()
            .to_string();
        setup_registered_worktree(&dir, &path, "feat1");
        crate::git::create_isolation_record(
            std::path::Path::new(&path),
            "other",
            "feat1",
            "sess-1",
        )
        .expect("record");
        let out = worktree_probe_output(WorktreeScenario {
            op: "create",
            failed: false,
            blocked: false,
            worktree_path: Some(&path),
            feedback: None,
            exists: false,
            cwd: &dir,
            name: "feat1",
        });
        assert!(
            out.contains("failed: WorktreeCreate hook returned"),
            "foreign record must be refused, got:\n{out}"
        );
        assert!(
            !out.contains("created worktree"),
            "foreign record must not announce creation:\n{out}"
        );
        std::fs::remove_dir_all(&path).ok();
        worktree_probe_cleanup(&dir, "feat1");
    }

    // #11: `/worktree` with no args lists worktrees with their
    // isolation label. Deleting the list arm would print usage
    // instead, so this test kills the `delete match arm []` mutant.
    #[test]
    fn worktree_list_shows_isolation_label() {
        let dir = temp_dir("zen_pr208_wtls");
        let path = std::env::temp_dir().join(format!("zen_pr208_list_{}", uuid::Uuid::new_v4()));
        setup_registered_worktree(&dir, path.to_str().unwrap(), "feat1");
        crate::git::create_isolation_record(&path, "feat1", "feat1", "sess-1").expect("record");
        let out = worktree_probe_output(WorktreeScenario {
            op: "list",
            failed: false,
            blocked: false,
            worktree_path: None,
            feedback: None,
            exists: false,
            cwd: &dir,
            name: "feat1",
        });
        let leaf = path.file_name().unwrap().to_str().unwrap();
        assert!(
            out.contains(leaf),
            "list shows the worktree path, got:\n{out}"
        );
        assert!(
            out.contains("isolated:feat1"),
            "list shows the isolation label, got:\n{out}"
        );
        std::fs::remove_dir_all(&path).ok();
        worktree_probe_cleanup(&dir, "feat1");
    }

    // Mutant #42 (repl.rs:1878): the failure reason is the hook's
    // feedback when it is non-blank, else the default message. Dropping
    // the `!` in the filter keeps only blank feedback, so real feedback
    // is replaced by the default and blank feedback is echoed verbatim.
    #[test]
    fn worktree_create_hook_failure_reason_uses_nonempty_feedback() {
        for (feedback, expected_reason) in [
            (Some("hook blew up"), "failed: hook blew up"),
            (
                Some("   "),
                "failed: WorktreeCreate hook did not return a path",
            ),
            (
                Some(""),
                "failed: WorktreeCreate hook did not return a path",
            ),
            (None, "failed: WorktreeCreate hook did not return a path"),
        ] {
            let dir = temp_dir("zen_pr208_wtfb");
            let out = worktree_probe_output(WorktreeScenario {
                op: "create",
                failed: false,
                blocked: true,
                worktree_path: None,
                feedback,
                exists: false,
                cwd: &dir,
                name: "feat1",
            });
            assert!(
                out.contains(expected_reason),
                "feedback={feedback:?}: expected {expected_reason:?}, got:\n{out}"
            );
            worktree_probe_cleanup(&dir, "feat1");
        }
    }

    // Mutant #43 (repl.rs:2023): `/add-dir` stashes the hook's
    // `systemMessage` as context for the next turn when it is non-blank.
    // Dropping the `!` stashes only blank messages and drops real ones.
    #[tokio::test]
    async fn add_dir_hook_system_message_table() {
        for system_message in [Some("remember this dir"), Some("   "), None] {
            let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let hooks = ScriptedHooks::new(move |event, _, _| match event {
                zen_core::HookEvent::DirectoryAdded => zen_core::HookOutcome {
                    system_message: system_message.map(str::to_string),
                    ..Default::default()
                },
                _ => zen_core::HookOutcome::default(),
            });
            let backend = std::sync::Arc::new(RecordingBackend {
                models: std::sync::Mutex::new(vec![]),
            });
            let mut agent = test_agent_with_hooks(backend, hooks);
            let mut cfg = test_cfg();
            let dir = temp_dir("zen_pr208_adddir");
            let new_dir = dir.join("newdir");
            std::fs::create_dir_all(&new_dir).unwrap();
            let cli = crate::cli::Cli::parse_from(["zen"]);
            let mut session_id = crate::session::new_session_id();
            let mut writer =
                crate::session::TranscriptWriter::new(dir.join("session.jsonl"), &session_id, &dir);
            let mut repl = make_repl(&mut session_id, &mut writer, &dir);
            drop(_env);
            let action = handle_slash(
                &format!("/add-dir {}", new_dir.display()),
                &cli,
                &dir,
                None,
                &mut cfg,
                &mut repl,
                &mut agent,
            )
            .await
            .unwrap();
            assert!(matches!(action, LineAction::Continue));
            // `/add-dir` stores the canonicalized path, which on
            // Windows carries the `\\?\` verbatim prefix, so compare
            // against the canonicalized dir, not the raw temp path.
            let canonical = new_dir.canonicalize().unwrap();
            assert!(agent.ctx.extra_dirs.contains(&canonical));
            match system_message {
                Some(text) if !text.trim().is_empty() => {
                    assert_eq!(agent.pending_hook_context, vec![text]);
                }
                _ => assert!(
                    agent.pending_hook_context.is_empty(),
                    "blank/absent systemMessage must not be stashed: {:?}",
                    agent.pending_hook_context
                ),
            }
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    // Mutant #44 (repl.rs:2232): `/review` appends the expansion hook's
    // feedback to the review prompt when it is non-blank. Dropping the
    // `!` appends only blank feedback and drops real feedback.
    #[tokio::test]
    async fn review_hook_feedback_table() {
        for feedback in [Some("extra review notes"), Some("   "), None] {
            let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let prompts = std::sync::Arc::new(PromptRecordingBackend {
                prompts: std::sync::Mutex::new(vec![]),
            });
            let hooks = ScriptedHooks::new(move |event, _, _| match event {
                zen_core::HookEvent::UserPromptExpansion => zen_core::HookOutcome {
                    feedback: feedback.map(str::to_string),
                    ..Default::default()
                },
                _ => zen_core::HookOutcome::default(),
            });
            let mut agent = test_agent_with_hooks(prompts.clone(), hooks);
            let mut cfg = test_cfg();
            let dir = temp_dir("zen_pr208_review");
            let cli = crate::cli::Cli::parse_from(["zen"]);
            let mut session_id = crate::session::new_session_id();
            let mut writer =
                crate::session::TranscriptWriter::new(dir.join("session.jsonl"), &session_id, &dir);
            let mut repl = make_repl(&mut session_id, &mut writer, &dir);
            drop(_env);
            let action = handle_slash("/review", &cli, &dir, None, &mut cfg, &mut repl, &mut agent)
                .await
                .unwrap();
            assert!(matches!(action, LineAction::Continue));
            let recorded = prompts.prompts.lock().unwrap().clone();
            let base = crate::commands::review_prompt("");
            match feedback {
                Some(text) if !text.trim().is_empty() => {
                    assert!(
                        recorded.iter().any(|p| p.contains(text)),
                        "feedback {text:?} must reach the turn prompt, recorded: {recorded:?}"
                    );
                }
                _ => {
                    assert!(
                        recorded.iter().any(|p| p == &base),
                        "blank/absent feedback must leave the review prompt untouched, recorded: {recorded:?}"
                    );
                    assert!(
                        !recorded.iter().any(|p| p.contains("\n\n   ")),
                        "blank feedback must not be appended, recorded: {recorded:?}"
                    );
                }
            }
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    fn write_probe_command(dir: &Path, model: &str) {
        let cmd_dir = dir.join(".zen").join("commands");
        std::fs::create_dir_all(&cmd_dir).unwrap();
        std::fs::write(
            cmd_dir.join("probe.md"),
            format!("---\nmodel: {model}\n---\nSay hi.\n"),
        )
        .unwrap();
    }

    /// Issue #593: the thin `handle_slash` dispatcher must route every
    /// builtin to its extracted `slash_*` handler. Read-only dispatches
    /// (no turn, no network, no prompt) go through the dispatcher and
    /// must all return `Continue`; `/exit` returns `Exit` and an
    /// unknown command stays `Continue`. Commands that need a turn,
    /// a terminal, the network or a git repo are excluded here and
    /// stay covered by their own tests (`/worktree`, `/add-dir`,
    /// `/review`, custom `/probe`).
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // floor-guard: ENV_LOCK held across await on purpose, env must not change mid-test
    async fn slash_dispatch_builtins_return_continue() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let backend = std::sync::Arc::new(RecordingBackend {
            models: std::sync::Mutex::new(vec![]),
        });
        let mut agent = test_agent_with_hooks(backend, std::sync::Arc::new(zen_core::NoHooks));
        let mut cfg = test_cfg();
        let dir = temp_dir("zen_fix593_dispatch");
        let cli = crate::cli::Cli::parse_from(["zen"]);
        let mut session_id = crate::session::new_session_id();
        let mut writer =
            crate::session::TranscriptWriter::new(dir.join("session.jsonl"), &session_id, &dir);
        let mut repl = make_repl(&mut session_id, &mut writer, &dir);
        for line in [
            "/help",
            "/cost",
            "/context",
            "/status",
            "/permissions",
            "/memory",
            "/memories",
            "/todos",
            "/mcp",
            "/skills",
            "/hooks",
            "/theme",
            "/personality",
            "/goal",
            "/vim",
            "/terse",
            "/plan",
            "/scope",
            "/done",
            "/expand",
            "/diff",
            "/config",
            "/rename",
            "/commit",
            "/map",
            "/map-refresh",
            "/export",
        ] {
            let action = handle_slash(line, &cli, &dir, None, &mut cfg, &mut repl, &mut agent)
                .await
                .unwrap();
            assert!(
                matches!(action, LineAction::Continue),
                "{line} should continue"
            );
        }
        let action = handle_slash("/exit", &cli, &dir, None, &mut cfg, &mut repl, &mut agent)
            .await
            .unwrap();
        assert!(matches!(action, LineAction::Exit));
        let action = handle_slash(
            "/no-such-command",
            &cli,
            &dir,
            None,
            &mut cfg,
            &mut repl,
            &mut agent,
        )
        .await
        .unwrap();
        assert!(matches!(action, LineAction::Continue));
        std::fs::remove_dir_all(&dir).ok();
    }

    // Mutant #29 (repl.rs:2598, the restore call in `handle_slash`)
    // and #45 (repl.rs:2597, `if pinned != saved_model`): after a
    // slash command with a model pin runs its turn, the startup route
    // is restored and only then is `PostModelSwitch` fired with source
    // `"auto"`. The Post hook returns feedback for the `"auto"` call
    // only, so the stash proves the restore call ran. With `!=`
    // flipped to `==` the restore call is skipped exactly when the
    // model changed, so the stash stays empty.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // floor-guard: ENV_LOCK held across await on purpose, env must not change mid-test
    async fn slash_command_model_pin_restores_route_and_fires_post_hook() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // The pinned model is a catalog entry now, so routing needs
        // the provider key.
        let _key_guard = EnvGuard::set("OPENROUTER_API_KEY", "test-openrouter-key");
        let hooks = ScriptedHooks::new(|event, _, payload| match event {
            zen_core::HookEvent::PostModelSwitch
                if payload.get("source").and_then(|s| s.as_str()) == Some("auto") =>
            {
                zen_core::HookOutcome {
                    feedback: Some("auto-restore ctx".into()),
                    ..Default::default()
                }
            }
            _ => zen_core::HookOutcome::default(),
        });
        let backend = std::sync::Arc::new(RecordingBackend {
            models: std::sync::Mutex::new(vec![]),
        });
        let mut agent = test_agent_with_hooks(backend.clone(), hooks);
        let mut cfg = test_cfg();
        cfg.api_key = Some("test-openrouter-key".to_string());
        // Issue #330: the probe is a project command, so it only
        // loads (and its model pin only fires) in a trusted folder.
        cfg.folder_trusted = true;
        let dir = temp_dir("zen_pr208_pin");
        write_probe_command(&dir, "nvidia/nemotron-3-ultra-550b-a55b:free");
        let cli = crate::cli::Cli::parse_from(["zen"]);
        let mut session_id = crate::session::new_session_id();
        let mut writer =
            crate::session::TranscriptWriter::new(dir.join("session.jsonl"), &session_id, &dir);
        let mut repl = make_repl(&mut session_id, &mut writer, &dir);
        // The env lock stays held across the await: the switch
        // reads OPENROUTER_API_KEY from the env during the await,
        // and a sibling test changing it mid-await flakes this
        // test (see the allow on this test).
        let action = handle_slash(
            "/probe hi",
            &cli,
            &dir,
            None,
            &mut cfg,
            &mut repl,
            &mut agent,
        )
        .await
        .unwrap();
        assert!(matches!(action, LineAction::Continue));
        // The turn ran against the recording backend, and the route
        // came back to the startup model.
        assert_eq!(backend.models.lock().unwrap().len(), 1);
        assert_eq!(agent.config.model, "google/gemini-4-argon:free");
        assert_eq!(agent.pending_hook_context, vec!["auto-restore ctx"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    // Mutant #45, other direction: pinning the model the session
    // already runs on changes nothing, so the restore is not a model
    // change and no `"auto"` Post hook fires. (`google/gemini-4-argon`
    // is not a catalog entry, so the pin is a string-only switch with
    // no provider routing and no network.) Flipping `!=` to `==`
    // fires the Post hook exactly in this case.
    #[tokio::test]
    async fn slash_command_model_pin_to_current_model_fires_no_post_hook() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let hooks = ScriptedHooks::new(|event, _, payload| match event {
            zen_core::HookEvent::PostModelSwitch
                if payload.get("source").and_then(|s| s.as_str()) == Some("auto") =>
            {
                zen_core::HookOutcome {
                    feedback: Some("auto-restore ctx".into()),
                    ..Default::default()
                }
            }
            _ => zen_core::HookOutcome::default(),
        });
        let backend = std::sync::Arc::new(RecordingBackend {
            models: std::sync::Mutex::new(vec![]),
        });
        let mut agent = test_agent_with_hooks(backend.clone(), hooks);
        let mut cfg = test_cfg();
        // Issue #330: the probe is a project command, so it only
        // loads (and its model pin only fires) in a trusted folder.
        cfg.folder_trusted = true;
        let dir = temp_dir("zen_pr208_pin_same");
        write_probe_command(&dir, "google/gemini-4-argon:free");
        let cli = crate::cli::Cli::parse_from(["zen"]);
        let mut session_id = crate::session::new_session_id();
        let mut writer =
            crate::session::TranscriptWriter::new(dir.join("session.jsonl"), &session_id, &dir);
        let mut repl = make_repl(&mut session_id, &mut writer, &dir);
        drop(_env);
        let action = handle_slash(
            "/probe hi",
            &cli,
            &dir,
            None,
            &mut cfg,
            &mut repl,
            &mut agent,
        )
        .await
        .unwrap();
        assert!(matches!(action, LineAction::Continue));
        assert_eq!(backend.models.lock().unwrap().len(), 1);
        assert_eq!(agent.config.model, "google/gemini-4-argon:free");
        assert!(agent.pending_hook_context.is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    // Mutant #46 (repl.rs:520, `poll_hook_watchers` replaced with
    // `()`): a changed settings file fires `ConfigChange` and a
    // changed watched file fires `FileChanged`. Replacing the whole
    // poll with `()` fires neither. (The call site in the REPL loop
    // itself needs a live terminal session and is not reachable from a
    // unit test; this pins the function the loop calls.)
    #[tokio::test]
    async fn poll_hook_watchers_fires_config_and_file_hooks() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let hooks = ScriptedHooks::new(|_, _, _| zen_core::HookOutcome::default());
        let backend = std::sync::Arc::new(RecordingBackend {
            models: std::sync::Mutex::new(vec![]),
        });
        let mut agent = test_agent_with_hooks(backend, hooks.clone());
        let dir = temp_dir("zen_pr208_poll");
        let home = temp_dir("zen_pr208_poll_home");
        let watched = dir.join("watched.txt");
        std::fs::write(&watched, "one").unwrap();
        let mut config_watcher = crate::hook_watch::ConfigWatcher::new(&dir, Some(&home), true);
        let mut file_watcher = crate::hook_watch::FileWatcher::new(
            &dir,
            &serde_json::json!({"FileChanged": [{"matcher": "watched.txt", "hooks": []}]}),
        );
        // Change both files after the watchers snapshotted them.
        // settings.json is new (the .zen dir did not exist at
        // snapshot), so any write reads as "add" whatever the
        // file-clock tick does; the watched file must be rewritten
        // with a strictly newer mtime (see
        // hook_watch::rewrite_with_newer_mtime), or on Windows two
        // writes inside one file-clock tick leave the mtime unchanged
        // and FileChanged never fires.
        std::fs::create_dir_all(dir.join(".zen")).unwrap();
        std::fs::write(dir.join(".zen").join("settings.json"), "{}").unwrap();
        crate::hook_watch::rewrite_with_newer_mtime(&watched, "two");
        drop(_env);
        poll_hook_watchers(&mut config_watcher, &mut file_watcher, &mut agent).await;
        let calls = hooks.calls();
        assert!(
            calls.iter().any(|(e, _)| e == "ConfigChange"),
            "ConfigChange must fire, calls: {calls:?}"
        );
        assert!(
            calls
                .iter()
                .any(|(e, t)| e == "FileChanged" && t == "watched.txt"),
            "FileChanged for watched.txt must fire, calls: {calls:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_dir_all(&home).ok();
    }

    /// Probe for mutant #47 (repl.rs:564): `poll_hook_watchers` prints
    /// a `FileChanged` hook's `systemMessage` to stderr when it is
    /// non-blank. Without `PR208_POLL_JSON` it is a no-op; the JSON
    /// carries `{"system_message": string | null, "cwd": string,
    /// "home": string}`.
    #[tokio::test]
    async fn __pr208_probe_poll_watchers() {
        let Ok(json) = std::env::var("PR208_POLL_JSON") else {
            return;
        };
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        let system_message = v["system_message"].as_str().map(str::to_string);
        let dir = std::path::PathBuf::from(v["cwd"].as_str().unwrap());
        let home = std::path::PathBuf::from(v["home"].as_str().unwrap());
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let hooks = ScriptedHooks::new(move |event, _, _| match event {
            zen_core::HookEvent::FileChanged => zen_core::HookOutcome {
                system_message: system_message.clone(),
                ..Default::default()
            },
            _ => zen_core::HookOutcome::default(),
        });
        let backend = std::sync::Arc::new(RecordingBackend {
            models: std::sync::Mutex::new(vec![]),
        });
        let mut agent = test_agent_with_hooks(backend, hooks);
        let watched = dir.join("watched.txt");
        std::fs::write(&watched, "one").unwrap();
        let mut config_watcher = crate::hook_watch::ConfigWatcher::new(&dir, Some(&home), true);
        let mut file_watcher = crate::hook_watch::FileWatcher::new(
            &dir,
            &serde_json::json!({"FileChanged": [{"matcher": "watched.txt", "hooks": []}]}),
        );
        // The rewrite must advance the mtime (see
        // hook_watch::rewrite_with_newer_mtime): on Windows two writes
        // inside one file-clock tick leave the mtime unchanged and the
        // watcher would report nothing, so the "file note" case would
        // fail and the blank cases would pass vacuously.
        crate::hook_watch::rewrite_with_newer_mtime(&watched, "two");
        drop(_env);
        poll_hook_watchers(&mut config_watcher, &mut file_watcher, &mut agent).await;
    }

    // Mutant #47 (repl.rs:564): only a non-blank `FileChanged`
    // `systemMessage` is printed. Dropping the `!` prints only blank
    // messages and swallows real ones.
    #[test]
    fn poll_hook_watchers_file_changed_system_message_table() {
        for (system_message, expect_print) in [
            (Some("file note"), true),
            (Some("   "), false),
            (None, false),
        ] {
            let dir = temp_dir("zen_pr208_poll47");
            let home = temp_dir("zen_pr208_poll47_home");
            let json = serde_json::json!({
                "system_message": system_message,
                "cwd": dir.display().to_string(),
                "home": home.display().to_string(),
            });
            let out = run_probe(
                "repl::pr208_mutant_tests::__pr208_probe_poll_watchers",
                "PR208_POLL_JSON",
                &json.to_string(),
            );
            if expect_print {
                assert!(
                    out.contains("[FileChanged] file note"),
                    "system_message={system_message:?}: expected print, got:\n{out}"
                );
            } else {
                assert!(
                    !out.contains("[FileChanged]"),
                    "system_message={system_message:?}: expected silence, got:\n{out}"
                );
            }
            std::fs::remove_dir_all(&dir).ok();
            std::fs::remove_dir_all(&home).ok();
        }
    }

    // ---- Issue #595: kill the mutants CI reported in the `slash_*`
    // handlers split out of `handle_slash` by #593. Probes run as
    // subprocesses (see `run_probe`) so the parent can assert on the
    // `println!` / `eprintln!` output; handlers whose effect is
    // visible in `ReplState` / `Agent` state are tested in-process.

    fn git_ok(args: &[&str], dir: &Path) {
        let ok = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        assert!(ok, "git {} failed in {}", args.join(" "), dir.display());
    }

    fn git_output(args: &[&str], dir: &Path) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Init a repo at `dir` with one committed `file.txt` ("line1"),
    /// then modify it in the working tree. Local user config is set
    /// so `stage_and_commit` (plain `git commit`, no `-c` flags) works.
    fn setup_diff_repo(dir: &Path) {
        git_ok(&["init", "-q", "-b", "main"], dir);
        git_ok(&["config", "user.email", "t@t"], dir);
        git_ok(&["config", "user.name", "t"], dir);
        std::fs::write(dir.join("file.txt"), "line1\n").unwrap();
        git_ok(&["add", "file.txt"], dir);
        git_ok(&["commit", "-q", "-m", "init"], dir);
        std::fs::write(dir.join("file.txt"), "line1\nline2 changed\n").unwrap();
    }

    /// Probe for the `/diff` mutants (#595), run as a subprocess so
    /// the parent can assert on the printed diff. Without
    /// `PR595_DIFF_JSON` it is a no-op. The JSON carries
    /// `{"scenario": ..., "cwd": ...}`.
    #[tokio::test]
    async fn __pr595_probe_diff() {
        let Ok(json) = std::env::var("PR595_DIFF_JSON") else {
            return;
        };
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        let scenario = v["scenario"].as_str().unwrap();
        let cwd = std::path::PathBuf::from(v["cwd"].as_str().unwrap());
        match scenario {
            "working" | "staged" | "stat" => {
                setup_diff_repo(&cwd);
                std::fs::write(cwd.join("new.txt"), "untracked\n").unwrap();
                if scenario == "staged" {
                    git_ok(&["add", "file.txt"], &cwd);
                }
            }
            "unknown" | "turn-empty" | "clean" => {
                setup_diff_repo(&cwd);
                if scenario == "clean" {
                    git_ok(&["checkout", "--", "file.txt"], &cwd);
                }
            }
            "turn" | "last" => {
                setup_diff_repo(&cwd);
                // The checkpoint turn itself is recorded after
                // `make_repl`, below.
            }
            "not-repo" => {}
            _ => panic!("unknown PR595 diff scenario: {scenario}"),
        }
        // Colors on: the color mutants only differ when colors are
        // enabled, so force a color-capable terminal setting.
        unsafe {
            std::env::remove_var("NO_COLOR");
            std::env::set_var("TERM", "xterm-256color");
        }
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let backend = std::sync::Arc::new(RecordingBackend {
            models: std::sync::Mutex::new(vec![]),
        });
        let mut agent = test_agent_with_hooks(backend, std::sync::Arc::new(zen_core::NoHooks));
        let mut cfg = test_cfg();
        let cli = crate::cli::Cli::parse_from(["zen"]);
        let mut session_id = crate::session::new_session_id();
        let mut writer =
            crate::session::TranscriptWriter::new(cwd.join("session.jsonl"), &session_id, &cwd);
        let mut repl = make_repl(&mut session_id, &mut writer, &cwd);
        if scenario == "turn" || scenario == "last" {
            use zen_core::FileCheckpoints;
            let file = cwd.join("file.txt");
            repl.checkpoints.start_turn("probe turn");
            repl.checkpoints.before_write(&file);
            std::fs::write(&file, "line1\nline2 changed\nline3 turned\n").unwrap();
            repl.checkpoints
                .after_write(&file, b"line1\nline2 changed\nline3 turned\n");
        }
        drop(_env);
        let args = match scenario {
            "staged" => "--staged",
            "stat" => "--stat",
            "unknown" => "--bogus",
            "turn" | "turn-empty" => "--turn",
            "last" => "--last",
            _ => "",
        };
        let line = if args.is_empty() {
            "/diff".to_string()
        } else {
            format!("/diff {args}")
        };
        let action = handle_slash(&line, &cli, &cwd, None, &mut cfg, &mut repl, &mut agent)
            .await
            .unwrap();
        assert!(matches!(action, LineAction::Continue));
    }

    fn diff_probe_output(scenario: &str, dir: &Path) -> String {
        let json = serde_json::json!({
            "scenario": scenario,
            "cwd": dir.display().to_string(),
        });
        run_probe(
            "repl::pr208_mutant_tests::__pr595_probe_diff",
            "PR595_DIFF_JSON",
            &json.to_string(),
        )
    }

    // Mutants in `slash_diff` (repl.rs:2213-2215, 2248, 2252, 2254):
    // each flag arm, each diff/untracked guard, and the empty-diff
    // fallback must be reached by a case that separates it.
    #[test]
    fn diff_working_tree_shows_diff_and_untracked_without_color() {
        let dir = temp_dir("zen_pr595_diff_working");
        let out = diff_probe_output("working", &dir);
        assert!(
            out.contains("+line2 changed"),
            "working diff must show the change, got:\n{out}"
        );
        assert!(
            out.contains("Untracked files (1):"),
            "working diff must list the untracked file, got:\n{out}"
        );
        assert!(out.contains("new.txt"), "untracked name, got:\n{out}");
        assert!(
            !out.contains("\u{1b}["),
            "piped stdout is not a terminal, so no ANSI color, got:\n{out}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn diff_staged_shows_staged_change_only() {
        let dir = temp_dir("zen_pr595_diff_staged");
        let out = diff_probe_output("staged", &dir);
        assert!(
            out.contains("+line2 changed"),
            "staged diff must show the staged change, got:\n{out}"
        );
        assert!(
            !out.contains("unknown flag"),
            "--staged must be a known flag, got:\n{out}"
        );
        assert!(
            !out.contains("Untracked files"),
            "staged diff hides the untracked section, got:\n{out}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn diff_stat_shows_stat_without_hunks_or_untracked() {
        let dir = temp_dir("zen_pr595_diff_stat");
        let out = diff_probe_output("stat", &dir);
        assert!(
            out.contains("file.txt"),
            "stat must name the file, got:\n{out}"
        );
        assert!(
            out.contains('|'),
            "stat output must have the | column, got:\n{out}"
        );
        assert!(
            !out.contains("+line2 changed"),
            "stat must not show hunks, got:\n{out}"
        );
        assert!(
            !out.contains("unknown flag"),
            "--stat must be a known flag, got:\n{out}"
        );
        assert!(
            !out.contains("Untracked files"),
            "stat diff hides the untracked section, got:\n{out}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn diff_unknown_flag_is_reported() {
        let dir = temp_dir("zen_pr595_diff_unknown");
        let out = diff_probe_output("unknown", &dir);
        assert!(
            out.contains("unknown flag '--bogus'"),
            "unknown flag must be reported, got:\n{out}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn diff_turn_shows_last_turn_diff() {
        let dir = temp_dir("zen_pr595_diff_turn");
        let out = diff_probe_output("turn", &dir);
        assert!(
            out.contains("Turn 1"),
            "--turn must show the last turn, got:\n{out}"
        );
        assert!(
            out.contains("+line3 turned"),
            "turn diff must show the turn's change, got:\n{out}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn diff_last_alias_shows_last_turn_diff() {
        let dir = temp_dir("zen_pr595_diff_last");
        let out = diff_probe_output("last", &dir);
        assert!(
            out.contains("Turn 1"),
            "--last must show the last turn, got:\n{out}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn diff_turn_without_turns_reports_empty() {
        let dir = temp_dir("zen_pr595_diff_turn_empty");
        let out = diff_probe_output("turn-empty", &dir);
        assert!(
            out.contains("(no turn has changed files"),
            "no turns yet must be reported, got:\n{out}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn diff_outside_repo_reports_not_a_repo() {
        let dir = temp_dir("zen_pr595_diff_notrepo");
        let out = diff_probe_output("not-repo", &dir);
        assert!(
            out.contains("not a git repository"),
            "outside a repo must be reported, got:\n{out}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn diff_clean_repo_reports_no_changes() {
        let dir = temp_dir("zen_pr595_diff_clean");
        let out = diff_probe_output("clean", &dir);
        assert!(
            out.contains("(no changes)"),
            "clean repo must report no changes, got:\n{out}"
        );
        assert!(
            !out.contains("Untracked files"),
            "clean repo has no untracked section, got:\n{out}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Probe for the `/commit` mutants (#595), run as a subprocess
    /// so the parent can assert on the printed message. Without
    /// `PR595_COMMIT_JSON` it is a no-op. The JSON carries
    /// `{"scenario": ..., "cwd": ...}`; stdin is null (EOF) unless
    /// the parent feeds an answer.
    #[tokio::test]
    async fn __pr595_probe_commit() {
        let Ok(json) = std::env::var("PR595_COMMIT_JSON") else {
            return;
        };
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        let scenario = v["scenario"].as_str().unwrap();
        let cwd = std::path::PathBuf::from(v["cwd"].as_str().unwrap());
        setup_diff_repo(&cwd);
        if scenario == "clean" {
            git_ok(&["checkout", "--", "file.txt"], &cwd);
        }
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let backend = std::sync::Arc::new(RecordingBackend {
            models: std::sync::Mutex::new(vec![]),
        });
        let mut agent = test_agent_with_hooks(backend, std::sync::Arc::new(zen_core::NoHooks));
        let mut cfg = test_cfg();
        let cli = crate::cli::Cli::parse_from(["zen"]);
        let mut session_id = crate::session::new_session_id();
        let mut writer =
            crate::session::TranscriptWriter::new(cwd.join("session.jsonl"), &session_id, &cwd);
        let mut repl = make_repl(&mut session_id, &mut writer, &cwd);
        drop(_env);
        let line = match scenario {
            "msg" => "/commit -m \"test msg\"",
            "y" => "/commit -y",
            "decline" | "accept" | "clean" => "/commit",
            _ => panic!("unknown PR595 commit scenario: {scenario}"),
        };
        let action = handle_slash(line, &cli, &cwd, None, &mut cfg, &mut repl, &mut agent)
            .await
            .unwrap();
        assert!(matches!(action, LineAction::Continue));
        let log = git_output(&["log", "--oneline"], &cwd);
        let status = git_output(&["status", "--porcelain"], &cwd);
        match scenario {
            "msg" => {
                assert!(
                    log.contains("test msg"),
                    "msg commit must land, log:\n{log}"
                );
                assert!(
                    status.trim().is_empty(),
                    "msg commit must leave a clean tree, status:\n{status}"
                );
            }
            "y" => {
                assert_eq!(
                    log.lines().count(),
                    2,
                    "-y must add one commit on top of init, log:\n{log}"
                );
                assert!(
                    status.trim().is_empty(),
                    "-y must leave a clean tree, status:\n{status}"
                );
            }
            "decline" => {
                assert!(
                    status.contains("file.txt"),
                    "declined commit must leave the change, status:\n{status}"
                );
            }
            "accept" => {
                assert!(
                    status.trim().is_empty(),
                    "accepted commit must land, status:\n{status}"
                );
            }
            "clean" => {}
            _ => unreachable!(),
        }
    }

    fn commit_probe_output(scenario: &str, dir: &Path, stdin_data: Option<&[u8]>) -> String {
        let json = serde_json::json!({
            "scenario": scenario,
            "cwd": dir.display().to_string(),
        });
        match stdin_data {
            Some(data) => run_probe_with_stdin(
                "repl::pr208_mutant_tests::__pr595_probe_commit",
                "PR595_COMMIT_JSON",
                &json.to_string(),
                Some(data),
            ),
            None => run_probe(
                "repl::pr208_mutant_tests::__pr595_probe_commit",
                "PR595_COMMIT_JSON",
                &json.to_string(),
            ),
        }
    }

    // Mutants in `slash_commit` (repl.rs:2013, 2022): `-m` commits
    // without asking, `-y` commits with the suggested message, and
    // a bare `/commit` asks first. Each case runs with stdin at EOF,
    // so only the no-prompt paths may commit.
    #[test]
    fn commit_with_message_commits_without_prompt() {
        let dir = temp_dir("zen_pr595_commit_msg");
        let out = commit_probe_output("msg", &dir, None);
        assert!(
            out.contains("Message: test msg"),
            "-m must print the given message, got:\n{out}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn commit_yes_commits_with_suggested_message() {
        let dir = temp_dir("zen_pr595_commit_y");
        let out = commit_probe_output("y", &dir, None);
        assert!(
            out.contains("Message: "),
            "-y must print the suggested message, got:\n{out}"
        );
        assert!(
            !out.contains("commit cancelled"),
            "-y must not ask, got:\n{out}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn commit_without_answer_cancels() {
        let dir = temp_dir("zen_pr595_commit_decline");
        let out = commit_probe_output("decline", &dir, None);
        assert!(
            out.contains("commit cancelled"),
            "EOF on the prompt must cancel, got:\n{out}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn commit_with_yes_answer_commits() {
        let dir = temp_dir("zen_pr595_commit_accept");
        let out = commit_probe_output("accept", &dir, Some(b"y\n"));
        assert!(
            out.contains("Message: "),
            "answering yes must commit, got:\n{out}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn commit_clean_tree_reports_nothing_to_commit() {
        let dir = temp_dir("zen_pr595_commit_clean");
        let out = commit_probe_output("clean", &dir, None);
        assert!(
            out.contains("nothing to commit"),
            "clean tree must be reported, got:\n{out}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Backend whose chat always fails, so a turn ends as an error
    /// result with a non-empty message.
    struct FailingBackend;

    #[async_trait::async_trait]
    impl zen_core::LlmBackend for FailingBackend {
        async fn chat(
            &self,
            _req: zen_core::ChatRequest,
        ) -> anyhow::Result<zen_core::ChatResponse> {
            Err(anyhow::anyhow!("synth boom"))
        }
    }

    /// A `Task` tool that answers every researcher prompt with canned
    /// text, so fan-out finishes without sub-agents.
    struct FakeTaskTool {
        reply: String,
    }

    #[async_trait::async_trait]
    impl zen_core::Tool for FakeTaskTool {
        fn name(&self) -> &str {
            "Task"
        }

        fn description(&self) -> &str {
            "fake researcher for tests"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({})
        }

        fn is_read_only(&self) -> bool {
            true
        }

        async fn call(
            &self,
            _args: serde_json::Value,
            _ctx: &zen_core::ToolContext,
        ) -> zen_core::ToolOutput {
            zen_core::ToolOutput::ok(self.reply.clone())
        }
    }

    fn test_agent_with_task_tool<L>(
        llm: std::sync::Arc<L>,
        hooks: std::sync::Arc<dyn zen_core::HookRunner>,
    ) -> zen_agent::Agent
    where
        L: zen_core::LlmBackend + 'static,
    {
        let dir = temp_dir("zen_pr595_task_ctx");
        let ctx = zen_core::ToolContext::new(dir, "test-session");
        let config = zen_agent::AgentConfig {
            model: "google/gemini-4-argon:free".to_string(),
            ..Default::default()
        };
        let mut registry = zen_core::ToolRegistry::new();
        registry.register(std::sync::Arc::new(FakeTaskTool {
            reply: "canned finding".into(),
        }));
        zen_agent::Agent::new(
            llm,
            registry,
            std::sync::Arc::new(AllowAll),
            None,
            hooks,
            std::sync::Arc::new(zen_core::NullSink),
            ctx,
            config,
        )
    }

    /// Probe for the `/deep-research` synthesis-guard mutants (#595).
    /// Without `PR595_DEEP_RESEARCH_JSON` it is a no-op. The JSON
    /// carries `{"mode": "good" | "error"}`: a good synthesis turn
    /// renders the report, a failing one renders the fallback.
    #[tokio::test]
    async fn __pr595_probe_deep_research() {
        let Ok(json) = std::env::var("PR595_DEEP_RESEARCH_JSON") else {
            return;
        };
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        let mode = v["mode"].as_str().unwrap();
        unsafe {
            std::env::remove_var("ZEN_MAX_BUDGET_USD");
        }
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut agent = match mode {
            "good" => test_agent_with_task_tool(
                std::sync::Arc::new(RecordingBackend {
                    models: std::sync::Mutex::new(vec![]),
                }),
                std::sync::Arc::new(zen_core::NoHooks),
            ),
            "error" => test_agent_with_task_tool(
                std::sync::Arc::new(FailingBackend),
                std::sync::Arc::new(zen_core::NoHooks),
            ),
            _ => panic!("unknown PR595 deep-research mode: {mode}"),
        };
        let mut cfg = test_cfg();
        let dir = temp_dir("zen_pr595_deep");
        let cli = crate::cli::Cli::parse_from(["zen"]);
        let mut session_id = crate::session::new_session_id();
        let mut writer =
            crate::session::TranscriptWriter::new(dir.join("session.jsonl"), &session_id, &dir);
        let mut repl = make_repl(&mut session_id, &mut writer, &dir);
        drop(_env);
        let action = handle_slash(
            "/deep-research test topic --max-subagents 1",
            &cli,
            &dir,
            None,
            &mut cfg,
            &mut repl,
            &mut agent,
        )
        .await
        .unwrap();
        assert!(matches!(action, LineAction::Continue));
        std::fs::remove_dir_all(&dir).ok();
    }

    // Mutants in `slash_deep_research` (repl.rs:2645): the synthesis
    // guard `!r.is_error && !r.result.trim().is_empty()`. The good
    // case separates the guard forced false and both `!` deletions;
    // the error case separates the guard forced true and the `&&`
    // flipped to `||`.
    #[test]
    fn deep_research_good_synthesis_renders_report() {
        let json = serde_json::json!({"mode": "good"});
        let out = run_probe(
            "repl::pr208_mutant_tests::__pr595_probe_deep_research",
            "PR595_DEEP_RESEARCH_JSON",
            &json.to_string(),
        );
        assert!(
            out.contains("# Deep Research: test topic"),
            "good synthesis must render the report, got:\n{out}"
        );
        assert!(
            out.contains("1/1 researchers finished ok"),
            "the one researcher must finish ok, got:\n{out}"
        );
        assert!(
            !out.contains("Automated synthesis unavailable"),
            "good synthesis must not fall back, got:\n{out}"
        );
    }

    #[test]
    fn deep_research_failed_synthesis_renders_fallback() {
        let json = serde_json::json!({"mode": "error"});
        let out = run_probe(
            "repl::pr208_mutant_tests::__pr595_probe_deep_research",
            "PR595_DEEP_RESEARCH_JSON",
            &json.to_string(),
        );
        assert!(
            out.contains("Automated synthesis unavailable (synthesis turn failed: synth boom)"),
            "failed synthesis must fall back with the reason, got:\n{out}"
        );
    }

    /// Fake `gh` for `/pr_comments`: answers the four calls
    /// `fetch_pr_comments` makes from fixture files in
    /// `$PR595_GH_DIR`. Same shape as the fake in `github.rs` tests.
    #[cfg(unix)]
    fn write_fake_gh_pr595(bindir: &Path) {
        std::fs::create_dir_all(bindir).unwrap();
        let script = bindir.join("gh");
        std::fs::write(
            &script,
            r#"#!/bin/sh
args="$*"
case "$args" in
  *'repo view'*) printf '{"nameWithOwner":"7enlabs/zencore"}\n'; exit 0 ;;
  *'pulls/42/comments'*) cat "$PR595_GH_DIR/review.json"; exit 0 ;;
  *'issues/42/comments'*) cat "$PR595_GH_DIR/issue.json"; exit 0 ;;
  *'pulls/42'*) printf '{"number":42,"title":"Fix thing","url":"https://github.com/7enlabs/zencore/pull/42"}\n'; exit 0 ;;
  *'auth status'*) exit 0 ;;
  *) echo "unexpected gh call: $args" >&2; exit 1 ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Probe for the `/pr_comments` mutants (#595). Without
    /// `PR595_PR_COMMENTS_JSON` it is a no-op. The JSON carries
    /// `{"review": n, "issue": n, "cwd": ...}`: the fake gh answers
    /// with that many review/issue comments. Stdin answers the fix
    /// offer, so the probe can tell whether a fix turn ran.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // floor-guard: ENV_LOCK held across await on purpose, PATH must not change mid-test
    async fn __pr595_probe_pr_comments() {
        let Ok(json) = std::env::var("PR595_PR_COMMENTS_JSON") else {
            return;
        };
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        let review_n = v["review"].as_u64().unwrap() as usize;
        let issue_n = v["issue"].as_u64().unwrap() as usize;
        let cwd = std::path::PathBuf::from(v["cwd"].as_str().unwrap());
        let bindir = cwd.join("fakebin");
        write_fake_gh_pr595(&bindir);
        let fixture = cwd.join("fixtures");
        std::fs::create_dir_all(&fixture).unwrap();
        let reviews: Vec<serde_json::Value> = (0..review_n)
            .map(|i| {
                serde_json::json!({"id": i + 1, "body": "security issue here", "path": "src/a.rs", "line": 10, "diff_hunk": "@@", "created_at": "2026-01-01", "html_url": "https://example/r1", "user": {"login": "alice"}})
            })
            .collect();
        std::fs::write(
            fixture.join("review.json"),
            serde_json::to_string(&reviews).unwrap(),
        )
        .unwrap();
        let issues: Vec<serde_json::Value> = (0..issue_n)
            .map(|i| {
                serde_json::json!({"id": 100 + i, "body": "general note", "created_at": "", "html_url": "", "user": {"login": "bob"}})
            })
            .collect();
        std::fs::write(
            fixture.join("issue.json"),
            serde_json::to_string(&issues).unwrap(),
        )
        .unwrap();
        // Take the process-wide env lock BEFORE touching PATH: another test in
        // this binary may be reading or restoring PATH at the same moment (#749).
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _path_restore = EnvGuard::set(
            "PATH",
            format!(
                "{}:{}",
                bindir.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        );
        let _gh_dir = EnvGuard::set("PR595_GH_DIR", fixture.as_os_str());
        let prompts = std::sync::Arc::new(PromptRecordingBackend {
            prompts: std::sync::Mutex::new(vec![]),
        });
        let mut agent =
            test_agent_with_hooks(prompts.clone(), std::sync::Arc::new(zen_core::NoHooks));
        let mut cfg = test_cfg();
        let cli = crate::cli::Cli::parse_from(["zen"]);
        let mut session_id = crate::session::new_session_id();
        let mut writer =
            crate::session::TranscriptWriter::new(cwd.join("session.jsonl"), &session_id, &cwd);
        let mut repl = make_repl(&mut session_id, &mut writer, &cwd);
        let action = handle_slash(
            "/pr_comments 42",
            &cli,
            &cwd,
            None,
            &mut cfg,
            &mut repl,
            &mut agent,
        )
        .await
        .unwrap();
        assert!(matches!(action, LineAction::Continue));
        let recorded = prompts.prompts.lock().unwrap().clone();
        let total = review_n + issue_n;
        if total > 0 {
            assert!(
                !recorded.is_empty(),
                "a fix turn must run for {total} comment(s)"
            );
            assert!(
                recorded
                    .iter()
                    .any(|p| p.contains("security issue here") || p.contains("general note")),
                "fix prompt must carry the comment text, recorded: {recorded:?}"
            );
        } else {
            assert!(
                recorded.is_empty(),
                "no fix turn may run for zero comments, recorded: {recorded:?}"
            );
        }
    }

    #[cfg(unix)]
    fn pr_comments_probe_output(review: usize, issue: usize, dir: &Path) -> String {
        let json = serde_json::json!({
            "review": review,
            "issue": issue,
            "cwd": dir.display().to_string(),
        });
        run_probe_with_stdin(
            "repl::pr208_mutant_tests::__pr595_probe_pr_comments",
            "PR595_PR_COMMENTS_JSON",
            &json.to_string(),
            Some(b"y\n"),
        )
    }

    // Mutants in `slash_pr_comments` (repl.rs:2679): the fix turn is
    // offered exactly when `fetched.total() > 0`. Two comments
    // separate `>` from `==` and `<`; zero comments separate it
    // from `>=`. Both cases answer the offer with "y".
    #[cfg(unix)]
    #[test]
    fn pr_comments_with_comments_offers_fix_turn() {
        let dir = temp_dir("zen_pr595_prc2");
        let out = pr_comments_probe_output(2, 0, &dir);
        assert!(
            out.contains("PR #42: Fix thing"),
            "comments must print, got:\n{out}"
        );
        assert!(
            out.contains("2 comment(s):"),
            "two comments must be counted, got:\n{out}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn pr_comments_without_comments_offers_no_fix_turn() {
        let dir = temp_dir("zen_pr595_prc0");
        let out = pr_comments_probe_output(0, 0, &dir);
        assert!(
            out.contains("No review comments."),
            "zero comments must be reported, got:\n{out}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Probe for the `/help` mutants (#595). Without `PR595_HELP` it
    /// is a no-op; the parent asserts on the printed catalog.
    #[tokio::test]
    async fn __pr595_probe_help() {
        if std::env::var("PR595_HELP").is_err() {
            return;
        }
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let backend = std::sync::Arc::new(RecordingBackend {
            models: std::sync::Mutex::new(vec![]),
        });
        let mut agent = test_agent_with_hooks(backend, std::sync::Arc::new(zen_core::NoHooks));
        let mut cfg = test_cfg();
        let dir = temp_dir("zen_pr595_help");
        let cli = crate::cli::Cli::parse_from(["zen"]);
        let mut session_id = crate::session::new_session_id();
        let mut writer =
            crate::session::TranscriptWriter::new(dir.join("session.jsonl"), &session_id, &dir);
        let mut repl = make_repl(&mut session_id, &mut writer, &dir);
        drop(_env);
        let action = handle_slash("/help", &cli, &dir, None, &mut cfg, &mut repl, &mut agent)
            .await
            .unwrap();
        assert!(matches!(action, LineAction::Continue));
        std::fs::remove_dir_all(&dir).ok();
    }

    // Mutants in `slash_help` (repl.rs:1688, 1695): each command
    // prints exactly once, under its own group, and an empty custom
    // list prints no custom section.
    #[test]
    fn help_lists_each_command_once_under_its_group() {
        let out = run_probe(
            "repl::pr208_mutant_tests::__pr595_probe_help",
            "PR595_HELP",
            "1",
        );
        assert!(
            out.contains("Built-in commands:"),
            "help must print the catalog, got:\n{out}"
        );
        for name in ["/diff", "/commit"] {
            let rows = out
                .lines()
                .filter(|l| l.starts_with(&format!("  {name} ")))
                .count();
            assert_eq!(rows, 1, "{name} must appear exactly once, got:\n{out}");
        }
        assert!(
            !out.contains("Custom commands"),
            "no custom commands in an empty dir, got:\n{out}"
        );
    }

    /// Probe for the `/theme` mutants (#595). Without
    /// `PR595_THEME_JSON` it is a no-op. The JSON carries
    /// `{"theme": "dark" | "none", "no_color": bool}`.
    #[tokio::test]
    async fn __pr595_probe_theme() {
        let Ok(json) = std::env::var("PR595_THEME_JSON") else {
            return;
        };
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        let theme = v["theme"].as_str().unwrap();
        let no_color = v["no_color"].as_bool().unwrap();
        unsafe {
            if no_color {
                std::env::set_var("NO_COLOR", "1");
            } else {
                std::env::remove_var("NO_COLOR");
            }
            std::env::set_var("TERM", "xterm-256color");
        }
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let backend = std::sync::Arc::new(RecordingBackend {
            models: std::sync::Mutex::new(vec![]),
        });
        let mut agent = test_agent_with_hooks(backend, std::sync::Arc::new(zen_core::NoHooks));
        let mut cfg = test_cfg();
        let dir = temp_dir("zen_pr595_theme");
        let cli = crate::cli::Cli::parse_from(["zen"]);
        let mut session_id = crate::session::new_session_id();
        let mut writer =
            crate::session::TranscriptWriter::new(dir.join("session.jsonl"), &session_id, &dir);
        let mut repl = make_repl(&mut session_id, &mut writer, &dir);
        drop(_env);
        let action = handle_slash(
            &format!("/theme {theme}"),
            &cli,
            &dir,
            None,
            &mut cfg,
            &mut repl,
            &mut agent,
        )
        .await
        .unwrap();
        assert!(matches!(action, LineAction::Continue));
        std::fs::remove_dir_all(&dir).ok();
    }

    fn theme_probe_output(theme: &str, no_color: bool) -> String {
        let json = serde_json::json!({"theme": theme, "no_color": no_color});
        run_probe(
            "repl::pr208_mutant_tests::__pr595_probe_theme",
            "PR595_THEME_JSON",
            &json.to_string(),
        )
    }

    // Mutants in `slash_theme` (repl.rs:2499): the NO_COLOR note
    // prints exactly when colors are disabled and the new theme is
    // not `none`.
    #[test]
    fn theme_set_without_no_color_prints_plain_confirmation() {
        let out = theme_probe_output("dark", false);
        assert!(
            out.contains("theme set to dark"),
            "dark theme must be confirmed, got:\n{out}"
        );
        assert!(
            !out.contains("NO_COLOR"),
            "no NO_COLOR note without NO_COLOR set, got:\n{out}"
        );
    }

    #[test]
    fn theme_none_with_no_color_prints_plain_confirmation() {
        let out = theme_probe_output("none", true);
        assert!(
            out.contains("theme set to none"),
            "none theme must be confirmed, got:\n{out}"
        );
        assert!(
            !out.contains("note: NO_COLOR"),
            "none theme needs no NO_COLOR note, got:\n{out}"
        );
    }

    /// Probe for the `/todos` mutant (#595). Without
    /// `PR595_TODOS_JSON` it is a no-op. The JSON carries
    /// `{"todos": [[content, status], ...]}`.
    #[tokio::test]
    async fn __pr595_probe_todos() {
        let Ok(json) = std::env::var("PR595_TODOS_JSON") else {
            return;
        };
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let backend = std::sync::Arc::new(RecordingBackend {
            models: std::sync::Mutex::new(vec![]),
        });
        let mut agent = test_agent_with_hooks(backend, std::sync::Arc::new(zen_core::NoHooks));
        {
            let mut todos = agent.ctx.todos.lock().unwrap();
            for t in v["todos"].as_array().unwrap() {
                todos.push(zen_core::TodoItem {
                    content: t[0].as_str().unwrap().to_string(),
                    status: t[1].as_str().unwrap().to_string(),
                    active_form: None,
                });
            }
        }
        let mut cfg = test_cfg();
        let dir = temp_dir("zen_pr595_todos");
        let cli = crate::cli::Cli::parse_from(["zen"]);
        let mut session_id = crate::session::new_session_id();
        let mut writer =
            crate::session::TranscriptWriter::new(dir.join("session.jsonl"), &session_id, &dir);
        let mut repl = make_repl(&mut session_id, &mut writer, &dir);
        drop(_env);
        let action = handle_slash("/todos", &cli, &dir, None, &mut cfg, &mut repl, &mut agent)
            .await
            .unwrap();
        assert!(matches!(action, LineAction::Continue));
        std::fs::remove_dir_all(&dir).ok();
    }

    // Mutant in `slash_todos` (repl.rs:2842): a completed todo gets
    // the checked box, an open one the empty box.
    #[test]
    fn todos_show_completed_with_checked_box() {
        let json =
            serde_json::json!({"todos": [["done thing", "completed"], ["open thing", "pending"]]});
        let out = run_probe(
            "repl::pr208_mutant_tests::__pr595_probe_todos",
            "PR595_TODOS_JSON",
            &json.to_string(),
        );
        assert!(
            out.contains("☑ done thing"),
            "completed todo must be checked, got:\n{out}"
        );
        assert!(
            out.contains("□ open thing"),
            "open todo must be unchecked, got:\n{out}"
        );
    }

    fn slash_test_setup(
        dir_prefix: &str,
    ) -> (
        crate::settings::ResolvedConfig,
        zen_agent::Agent,
        String,
        crate::session::TranscriptWriter,
        std::path::PathBuf,
        crate::cli::Cli,
    ) {
        let backend = std::sync::Arc::new(RecordingBackend {
            models: std::sync::Mutex::new(vec![]),
        });
        let agent = test_agent_with_hooks(backend, std::sync::Arc::new(zen_core::NoHooks));
        let cfg = test_cfg();
        let dir = temp_dir(dir_prefix);
        let cli = crate::cli::Cli::parse_from(["zen"]);
        let session_id = crate::session::new_session_id();
        let writer =
            crate::session::TranscriptWriter::new(dir.join("session.jsonl"), &session_id, &dir);
        let session_id = writer.session_id.clone();
        (cfg, agent, session_id, writer, dir, cli)
    }

    // Mutants in `slash_clear` (repl.rs:1720-1721): clearing with a
    // non-empty conversation drops the messages and starts a new
    // session. With piped stdin the prompt is skipped, so the `||`
    // mutants (which take the "kept" branch on non-empty messages)
    // leave the messages in place.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // floor-guard: stdin lock held across await on purpose, fd 0/2 must not swap mid-test
    async fn clear_with_messages_clears_conversation_and_starts_new_session() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut cfg, mut agent, mut session_id, mut writer, dir, cli) =
            slash_test_setup("zen_pr595_clear");
        agent.set_messages(vec![zen_core::ChatMessage::user("hello".to_string())]);
        let before = session_id.clone();
        let mut repl = make_repl(&mut session_id, &mut writer, &dir);
        repl.goal = Some("keep me".into());
        drop(_env);
        // Hold the stdin lock across the slash call: a parallel pty
        // picker test swaps fd 0/2 process-wide, and this path prompts
        // when stdin looks like a terminal (see PICKER_STDIN_LOCK).
        #[cfg(unix)]
        let _stdin = super::model_picker_tests::PICKER_STDIN_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let action = handle_slash("/clear", &cli, &dir, None, &mut cfg, &mut repl, &mut agent)
            .await
            .unwrap();
        assert!(matches!(action, LineAction::Continue));
        assert!(
            agent.messages().is_empty(),
            "clear must drop the conversation"
        );
        assert_ne!(*repl.session_id, before, "clear must start a new session");
        assert!(repl.goal.is_none(), "clear must drop the session goal");
        std::fs::remove_dir_all(&dir).ok();
    }

    // Mutant in `slash_scope` (repl.rs:2348): `/scope clear` empties
    // the declared scope.
    #[tokio::test]
    async fn scope_clear_empties_declared_scope() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut cfg, mut agent, mut session_id, mut writer, dir, cli) =
            slash_test_setup("zen_pr595_scope");
        let mut repl = make_repl(&mut session_id, &mut writer, &dir);
        drop(_env);
        let action = handle_slash(
            "/scope src/**",
            &cli,
            &dir,
            None,
            &mut cfg,
            &mut repl,
            &mut agent,
        )
        .await
        .unwrap();
        assert!(matches!(action, LineAction::Continue));
        assert_eq!(repl.scope.declared, vec!["src/**".to_string()]);
        assert_eq!(agent.config.done_scope, vec!["src/**".to_string()]);
        let action = handle_slash(
            "/scope clear",
            &cli,
            &dir,
            None,
            &mut cfg,
            &mut repl,
            &mut agent,
        )
        .await
        .unwrap();
        assert!(matches!(action, LineAction::Continue));
        assert!(
            repl.scope.declared.is_empty(),
            "clear must empty the scope, got: {:?}",
            repl.scope.declared
        );
        assert!(
            agent.config.done_scope.is_empty(),
            "clear must empty the done scope"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    // Mutant in `slash_goal` (repl.rs:2446): `/goal clear` drops the
    // session goal.
    #[tokio::test]
    async fn goal_clear_drops_session_goal() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut cfg, mut agent, mut session_id, mut writer, dir, cli) =
            slash_test_setup("zen_pr595_goal");
        let mut repl = make_repl(&mut session_id, &mut writer, &dir);
        drop(_env);
        let action = handle_slash(
            "/goal ship it",
            &cli,
            &dir,
            None,
            &mut cfg,
            &mut repl,
            &mut agent,
        )
        .await
        .unwrap();
        assert!(matches!(action, LineAction::Continue));
        assert_eq!(repl.goal.as_deref(), Some("ship it"));
        let action = handle_slash(
            "/goal clear",
            &cli,
            &dir,
            None,
            &mut cfg,
            &mut repl,
            &mut agent,
        )
        .await
        .unwrap();
        assert!(matches!(action, LineAction::Continue));
        assert!(
            repl.goal.is_none(),
            "clear must drop the goal, got: {:?}",
            repl.goal
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    // Mutant in `slash_vim` (repl.rs:2478): `/vim` toggles vim mode.
    #[tokio::test]
    async fn vim_toggles_vim_mode() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut cfg, mut agent, mut session_id, mut writer, dir, cli) =
            slash_test_setup("zen_pr595_vim");
        let mut repl = make_repl(&mut session_id, &mut writer, &dir);
        drop(_env);
        assert!(!repl.vim_mode);
        let action = handle_slash("/vim", &cli, &dir, None, &mut cfg, &mut repl, &mut agent)
            .await
            .unwrap();
        assert!(matches!(action, LineAction::Continue));
        assert!(repl.vim_mode, "/vim must turn vim mode on");
        let action = handle_slash("/vim", &cli, &dir, None, &mut cfg, &mut repl, &mut agent)
            .await
            .unwrap();
        assert!(matches!(action, LineAction::Continue));
        assert!(!repl.vim_mode, "/vim again must turn vim mode off");
        std::fs::remove_dir_all(&dir).ok();
    }

    // Mutant in `slash_plan` (repl.rs:2749): `/plan` turns plan mode
    // on from the default mode, and off again.
    #[tokio::test]
    async fn plan_toggles_plan_mode() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut cfg, mut agent, mut session_id, mut writer, dir, cli) =
            slash_test_setup("zen_pr595_plan");
        let mut repl = make_repl(&mut session_id, &mut writer, &dir);
        drop(_env);
        assert_eq!(
            agent.config.permission_mode,
            zen_core::PermissionMode::Default
        );
        let action = handle_slash("/plan", &cli, &dir, None, &mut cfg, &mut repl, &mut agent)
            .await
            .unwrap();
        assert!(matches!(action, LineAction::Continue));
        assert_eq!(
            agent.config.permission_mode,
            zen_core::PermissionMode::Plan,
            "/plan must turn plan mode on"
        );
        let action = handle_slash("/plan", &cli, &dir, None, &mut cfg, &mut repl, &mut agent)
            .await
            .unwrap();
        assert!(matches!(action, LineAction::Continue));
        assert_eq!(
            agent.config.permission_mode,
            zen_core::PermissionMode::Default,
            "/plan again must turn plan mode off"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    // Mutants in `slash_add_dir` (repl.rs:2285-2286): a file is not a
    // directory, and adding the same directory twice keeps one entry.
    #[tokio::test]
    async fn add_dir_rejects_non_directory() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut cfg, mut agent, mut session_id, mut writer, dir, cli) =
            slash_test_setup("zen_pr595_adddir_file");
        let mut repl = make_repl(&mut session_id, &mut writer, &dir);
        let file = dir.join("note.txt");
        std::fs::write(&file, "x").unwrap();
        drop(_env);
        let action = handle_slash(
            &format!("/add-dir {}", file.display()),
            &cli,
            &dir,
            None,
            &mut cfg,
            &mut repl,
            &mut agent,
        )
        .await
        .unwrap();
        assert!(matches!(action, LineAction::Continue));
        assert!(
            agent.ctx.extra_dirs.is_empty(),
            "a file must not be added as a working directory: {:?}",
            agent.ctx.extra_dirs
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn add_dir_twice_keeps_single_entry() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut cfg, mut agent, mut session_id, mut writer, dir, cli) =
            slash_test_setup("zen_pr595_adddir_twice");
        let mut repl = make_repl(&mut session_id, &mut writer, &dir);
        let new_dir = dir.join("newdir");
        std::fs::create_dir_all(&new_dir).unwrap();
        drop(_env);
        for _ in 0..2 {
            let action = handle_slash(
                &format!("/add-dir {}", new_dir.display()),
                &cli,
                &dir,
                None,
                &mut cfg,
                &mut repl,
                &mut agent,
            )
            .await
            .unwrap();
            assert!(matches!(action, LineAction::Continue));
        }
        let canonical = new_dir.canonicalize().unwrap();
        assert_eq!(
            agent
                .ctx
                .extra_dirs
                .iter()
                .filter(|d| **d == canonical)
                .count(),
            1,
            "adding the same dir twice must not duplicate it: {:?}",
            agent.ctx.extra_dirs
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    fn record_checkpoint_turn(repl: &mut ReplState<'_>, file: &Path, after: &str) {
        use zen_core::FileCheckpoints;
        repl.checkpoints.start_turn("probe turn");
        repl.checkpoints.before_write(file);
        std::fs::write(file, after).unwrap();
        repl.checkpoints.after_write(file, after.as_bytes());
    }

    // Mutants in `slash_undo` (repl.rs:2200): `/undo` restores the
    // last turn's files, and `/undo --force` restores them even when
    // they changed again after the turn.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // floor-guard: stdin lock held across await on purpose, fd 0/2 must not swap mid-test
    async fn undo_restores_last_turn_files() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut cfg, mut agent, mut session_id, mut writer, dir, cli) =
            slash_test_setup("zen_pr595_undo");
        let mut repl = make_repl(&mut session_id, &mut writer, &dir);
        let file = dir.join("file.txt");
        std::fs::write(&file, "v1\n").unwrap();
        record_checkpoint_turn(&mut repl, &file, "v2\n");
        drop(_env);
        // Hold the stdin lock across the slash call: a parallel pty
        // picker test swaps fd 0/2 process-wide, and this path prompts
        // when stdin looks like a terminal (see PICKER_STDIN_LOCK).
        #[cfg(unix)]
        let _stdin = super::model_picker_tests::PICKER_STDIN_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let action = handle_slash("/undo", &cli, &dir, None, &mut cfg, &mut repl, &mut agent)
            .await
            .unwrap();
        assert!(matches!(action, LineAction::Continue));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "v1\n",
            "undo must restore the file"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // floor-guard: stdin lock held across await on purpose, fd 0/2 must not swap mid-test
    async fn undo_force_restores_files_modified_after_turn() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut cfg, mut agent, mut session_id, mut writer, dir, cli) =
            slash_test_setup("zen_pr595_undo_force");
        let mut repl = make_repl(&mut session_id, &mut writer, &dir);
        let file = dir.join("file.txt");
        std::fs::write(&file, "v1\n").unwrap();
        record_checkpoint_turn(&mut repl, &file, "v2\n");
        std::fs::write(&file, "v3\n").unwrap();
        drop(_env);
        // Hold the stdin lock across the slash call: a parallel pty
        // picker test swaps fd 0/2 process-wide, and this path prompts
        // when stdin looks like a terminal (see PICKER_STDIN_LOCK).
        #[cfg(unix)]
        let _stdin = super::model_picker_tests::PICKER_STDIN_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let action = handle_slash(
            "/undo --force",
            &cli,
            &dir,
            None,
            &mut cfg,
            &mut repl,
            &mut agent,
        )
        .await
        .unwrap();
        assert!(matches!(action, LineAction::Continue));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "v1\n",
            "--force must restore even a file changed after the turn"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    // Mutant in `slash_custom_command` (repl.rs:3005): a `model:
    // inherit` pin is not a switch, so the turn runs on the startup
    // model and no automatic `PostModelSwitch` fires.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // floor-guard: ENV_LOCK held across await on purpose, env must not change mid-test
    async fn slash_command_model_inherit_pin_does_not_switch() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let hooks = ScriptedHooks::new(|event, _, payload| match event {
            zen_core::HookEvent::PostModelSwitch
                if payload.get("source").and_then(|s| s.as_str()) == Some("auto") =>
            {
                zen_core::HookOutcome {
                    feedback: Some("auto-restore ctx".into()),
                    ..Default::default()
                }
            }
            _ => zen_core::HookOutcome::default(),
        });
        let backend = std::sync::Arc::new(RecordingBackend {
            models: std::sync::Mutex::new(vec![]),
        });
        let mut agent = test_agent_with_hooks(backend.clone(), hooks);
        let mut cfg = test_cfg();
        // Issue #330: the probe is a project command, so it only
        // loads (and its model pin only fires) in a trusted folder.
        cfg.folder_trusted = true;
        let dir = temp_dir("zen_pr595_pin_inherit");
        write_probe_command(&dir, "inherit");
        let cli = crate::cli::Cli::parse_from(["zen"]);
        let mut session_id = crate::session::new_session_id();
        let mut writer =
            crate::session::TranscriptWriter::new(dir.join("session.jsonl"), &session_id, &dir);
        let mut repl = make_repl(&mut session_id, &mut writer, &dir);
        // The env lock stays held across the await: the switch reads
        // config from the env during the await, and a sibling test
        // changing it mid-await flakes this test (see the allow).
        let action = handle_slash(
            "/probe hi",
            &cli,
            &dir,
            None,
            &mut cfg,
            &mut repl,
            &mut agent,
        )
        .await
        .unwrap();
        assert!(matches!(action, LineAction::Continue));
        assert_eq!(
            backend.models.lock().unwrap().len(),
            1,
            "the turn must run once"
        );
        assert_eq!(agent.config.model, "google/gemini-4-argon:free");
        assert!(
            agent.pending_hook_context.is_empty(),
            "an inherit pin must not switch, so no auto Post hook may fire: {:?}",
            agent.pending_hook_context
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A mutating test tool for the `/probe` allow-list mutant
    /// (#595). It counts its calls so the test can tell whether the
    /// turn really ran it.
    struct FakeMutTool {
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl zen_core::Tool for FakeMutTool {
        fn name(&self) -> &str {
            "MutTool"
        }

        fn description(&self) -> &str {
            "fake mutating tool for tests"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({})
        }

        fn is_read_only(&self) -> bool {
            false
        }

        async fn call(
            &self,
            _args: serde_json::Value,
            _ctx: &zen_core::ToolContext,
        ) -> zen_core::ToolOutput {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            zen_core::ToolOutput::ok("mutated".to_string())
        }
    }

    /// Backend for the allow-list mutant test: the first turn asks
    /// for one `MutTool` call, later turns answer plain text, so a
    /// denied call ends the turn after one follow-up.
    struct ToolCallBackend {
        chats: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl zen_core::LlmBackend for ToolCallBackend {
        async fn chat(
            &self,
            _req: zen_core::ChatRequest,
        ) -> anyhow::Result<zen_core::ChatResponse> {
            let n = self.chats.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                Ok(zen_core::ChatResponse {
                    message: zen_core::ChatMessage::assistant(
                        None,
                        Some(vec![zen_core::ToolCall {
                            id: "call_1".to_string(),
                            call_type: "function".to_string(),
                            function: zen_core::FunctionCall {
                                name: "MutTool".to_string(),
                                arguments: "{}".to_string(),
                            },
                        }]),
                    ),
                    usage: zen_core::Usage::default(),
                    finish_reason: None,
                })
            } else {
                Ok(zen_core::ChatResponse {
                    message: zen_core::ChatMessage::assistant(Some("ok".into()), None),
                    usage: zen_core::Usage::default(),
                    finish_reason: None,
                })
            }
        }
    }

    fn test_agent_with_mut_tool<L>(
        llm: std::sync::Arc<L>,
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> zen_agent::Agent
    where
        L: zen_core::LlmBackend + 'static,
    {
        let dir = temp_dir("zen_pr595_mut_ctx");
        let ctx = zen_core::ToolContext::new(dir, "test-session");
        let config = zen_agent::AgentConfig {
            model: "google/gemini-4-argon:free".to_string(),
            ..Default::default()
        };
        let mut registry = zen_core::ToolRegistry::new();
        registry.register(std::sync::Arc::new(FakeMutTool { calls }));
        zen_agent::Agent::new(
            llm,
            registry,
            std::sync::Arc::new(AllowAll),
            None,
            std::sync::Arc::new(zen_core::NoHooks),
            std::sync::Arc::new(zen_core::NullSink),
            ctx,
            config,
        )
    }

    // Mutant in `slash_custom_command` (repl.rs:3026): a command
    // that declares `allowed-tools` rebuilds the agent permissions
    // for its turn, so a tool outside the list is denied. Skipping
    // the rebuild keeps the startup checker and the tool runs.
    #[tokio::test]
    async fn slash_command_allowed_tools_rebuild_denies_unlisted_tool() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let chats = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let backend = std::sync::Arc::new(ToolCallBackend {
            chats: chats.clone(),
        });
        let mut agent = test_agent_with_mut_tool(backend, calls.clone());
        let mut cfg = test_cfg();
        // Issue #330: the probe is a project command, so it only
        // loads (and its allow-list only fires) in a trusted folder.
        cfg.folder_trusted = true;
        let dir = temp_dir("zen_pr595_allow_tools");
        let cmd_dir = dir.join(".zen").join("commands");
        std::fs::create_dir_all(&cmd_dir).unwrap();
        std::fs::write(
            cmd_dir.join("probe.md"),
            "---\nallowed-tools: Read\n---\nSay hi.\n",
        )
        .unwrap();
        let cli = crate::cli::Cli::parse_from(["zen"]);
        let mut session_id = crate::session::new_session_id();
        let mut writer =
            crate::session::TranscriptWriter::new(dir.join("session.jsonl"), &session_id, &dir);
        let mut repl = make_repl(&mut session_id, &mut writer, &dir);
        drop(_env);
        let action = handle_slash(
            "/probe hi",
            &cli,
            &dir,
            None,
            &mut cfg,
            &mut repl,
            &mut agent,
        )
        .await
        .unwrap();
        assert!(matches!(action, LineAction::Continue));
        assert!(
            chats.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "the turn must run"
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "MutTool is outside the command allow-list, so the turn must not run it"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    // Mutant in `slash_resume_continue` (repl.rs:2923): `/resume`
    // finds a session by its title.
    #[tokio::test]
    async fn resume_finds_session_by_title() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut cfg, mut agent, mut session_id, mut writer, dir, cli) =
            slash_test_setup("zen_pr595_resume");
        let mut repl = make_repl(&mut session_id, &mut writer, &dir);
        let home = temp_dir("zen_pr595_resume_home");
        let proj = crate::session::project_dir(&home, &crate::session::encode_cwd(&dir));
        std::fs::create_dir_all(&proj).unwrap();
        let prev = proj.join("sess-abc.jsonl");
        let _prev_writer = crate::session::TranscriptWriter::new(prev.clone(), "sess-abc", &dir);
        crate::session::append_title(&prev, "sess-abc", "my title").unwrap();
        drop(_env);
        let action = handle_slash(
            "/resume my title",
            &cli,
            &dir,
            Some(&home),
            &mut cfg,
            &mut repl,
            &mut agent,
        )
        .await
        .unwrap();
        assert!(matches!(action, LineAction::Continue));
        assert_eq!(
            *repl.session_id, "sess-abc",
            "resume by title must switch to the titled session"
        );
        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_dir_all(&home).ok();
    }

    // Mutants in `slash_worktree` (repl.rs:2058, 2090): an invalid
    // worktree name prints usage and never reaches the hook or git
    // path; a bare `/worktree rm` prints usage and never creates a
    // worktree literally named "rm".
    #[test]
    fn worktree_remove_invalid_name_prints_usage() {
        let dir = temp_dir("zen_pr595_wtbad_rm");
        let out = worktree_probe_output(WorktreeScenario {
            op: "rm",
            failed: false,
            blocked: false,
            worktree_path: None,
            feedback: None,
            exists: false,
            cwd: &dir,
            name: "bad!",
        });
        assert!(
            out.contains("usage: /worktree"),
            "invalid rm name must print usage, got:\n{out}"
        );
        assert!(
            !out.contains("removed worktree"),
            "invalid rm name must not remove anything, got:\n{out}"
        );
        worktree_probe_cleanup(&dir, "bad!");
    }

    #[test]
    fn worktree_create_invalid_name_prints_usage() {
        let dir = temp_dir("zen_pr595_wtbad_create");
        let out = worktree_probe_output(WorktreeScenario {
            op: "create",
            failed: false,
            blocked: false,
            worktree_path: None,
            feedback: None,
            exists: false,
            cwd: &dir,
            name: "bad!",
        });
        assert!(
            out.contains("usage: /worktree"),
            "invalid create name must print usage, got:\n{out}"
        );
        assert!(
            !out.contains("created worktree"),
            "invalid create name must not create anything, got:\n{out}"
        );
        worktree_probe_cleanup(&dir, "bad!");
    }

    #[test]
    fn worktree_bare_rm_prints_usage() {
        let dir = temp_dir("zen_pr595_wtbare_rm");
        let out = worktree_probe_output(WorktreeScenario {
            op: "rm-bare",
            failed: false,
            blocked: false,
            worktree_path: None,
            feedback: None,
            exists: false,
            cwd: &dir,
            name: "feat1",
        });
        assert!(
            out.contains("usage: /worktree"),
            "bare /worktree rm must print usage, got:\n{out}"
        );
        assert!(
            !out.contains("created worktree"),
            "bare /worktree rm must not create a worktree named rm, got:\n{out}"
        );
        worktree_probe_cleanup(&dir, "feat1");
    }

    /// Like `run_probe`, but the child runs under `script(1)` so its
    /// stdin/stdout are a terminal: `/clear` and `/diff` only take
    /// the terminal path (`prompt_yes_no`, `is_terminal`) when stdin
    /// / stdout really is one. Linux-only: `script -qec` is GNU-only
    /// (macOS BSD `script` rejects `-c`), and there is no stable
    /// Windows equivalent.
    #[cfg(target_os = "linux")]
    fn run_probe_pty(test_path: &str, env_key: &str, env_val: &str, stdin_data: &[u8]) -> String {
        use std::io::Write;
        let exe = std::env::current_exe().unwrap();
        let cmd = format!("\"{}\" {test_path} --exact --nocapture", exe.display());
        let mut child = std::process::Command::new("script")
            .args(["-qec", &cmd, "/dev/null"])
            .env(env_key, env_val)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(stdin_data).unwrap();
        // Keep stdin open until the child exits: closing `script`'s
        // stdin forwards EOF to the pty, which would SIGHUP the child
        // before it finishes reading its answer.
        let out = child.wait_with_output().unwrap();
        drop(stdin);
        assert!(
            out.status.success(),
            "probe {test_path} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
        combined.push_str(&String::from_utf8_lossy(&out.stderr));
        combined
    }

    /// Probe for the `/clear` terminal-guard mutants (#595). Without
    /// `PR595_CLEAR_JSON` it is a no-op. The JSON carries
    /// `{"expect": "kept" | "cleared"}`: with a non-empty conversation
    /// on a terminal, declining keeps it and accepting clears it. The
    /// parent runs this probe under a pty (see `run_probe_pty`) and
    /// feeds the answer on stdin.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn __pr595_probe_clear() {
        let Ok(json) = std::env::var("PR595_CLEAR_JSON") else {
            return;
        };
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        let expect = v["expect"].as_str().unwrap();
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let backend = std::sync::Arc::new(RecordingBackend {
            models: std::sync::Mutex::new(vec![]),
        });
        let mut agent = test_agent_with_hooks(backend, std::sync::Arc::new(zen_core::NoHooks));
        agent.set_messages(vec![zen_core::ChatMessage::user("hello".to_string())]);
        let mut cfg = test_cfg();
        let dir = temp_dir("zen_pr595_clearpty");
        let cli = crate::cli::Cli::parse_from(["zen"]);
        let mut session_id = crate::session::new_session_id();
        let mut writer =
            crate::session::TranscriptWriter::new(dir.join("session.jsonl"), &session_id, &dir);
        let before = session_id.clone();
        let mut repl = make_repl(&mut session_id, &mut writer, &dir);
        drop(_env);
        let action = handle_slash("/clear", &cli, &dir, None, &mut cfg, &mut repl, &mut agent)
            .await
            .unwrap();
        assert!(matches!(action, LineAction::Continue));
        match expect {
            "kept" => {
                assert!(
                    !agent.messages().is_empty(),
                    "declining the clear prompt must keep the conversation"
                );
                assert_eq!(*repl.session_id, before, "declining must keep the session");
            }
            "cleared" => {
                assert!(
                    agent.messages().is_empty(),
                    "accepting the clear prompt must drop the conversation"
                );
                assert_ne!(
                    *repl.session_id, before,
                    "accepting must start a new session"
                );
            }
            _ => panic!("unknown PR595 clear expectation: {expect}"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    // Mutants in `slash_clear` (repl.rs:1719, 1721): on a terminal,
    // `/clear` asks first, and the answer decides. Declining keeps
    // the conversation; accepting clears it.
    #[cfg(target_os = "linux")]
    #[test]
    fn clear_on_terminal_decline_keeps_conversation() {
        let json = serde_json::json!({"expect": "kept"});
        let out = run_probe_pty(
            "repl::pr208_mutant_tests::__pr595_probe_clear",
            "PR595_CLEAR_JSON",
            &json.to_string(),
            b"n\n",
        );
        assert!(
            out.contains("Kept the current conversation."),
            "decline must report keeping, got:\n{out}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn clear_on_terminal_accept_clears_conversation() {
        let json = serde_json::json!({"expect": "cleared"});
        let out = run_probe_pty(
            "repl::pr208_mutant_tests::__pr595_probe_clear",
            "PR595_CLEAR_JSON",
            &json.to_string(),
            b"y\n",
        );
        assert!(
            out.contains("context cleared, new session:"),
            "accept must report clearing, got:\n{out}"
        );
    }

    // Mutant in `slash_diff` (repl.rs:2246): on a terminal, the diff
    // is colored. The piped-stdout test above separates the `&&`
    // flipped to `||`; this one separates the deleted `!` in
    // `!colors_disabled()`, which only differs when stdout is a
    // terminal and colors are enabled.
    /// Strip ANSI escape sequences (`ESC [ ... <letter>`) so tests
    /// can assert on colored output without the codes splitting the
    /// text they look for.
    #[cfg(target_os = "linux")]
    fn strip_ansi(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\u{1b}' && chars.peek() == Some(&'[') {
                chars.next();
                for c2 in chars.by_ref() {
                    if c2.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn diff_on_terminal_uses_color() {
        let dir = temp_dir("zen_pr595_diff_pty");
        let json = serde_json::json!({
            "scenario": "working",
            "cwd": dir.display().to_string(),
        });
        let out = run_probe_pty(
            "repl::pr208_mutant_tests::__pr595_probe_diff",
            "PR595_DIFF_JSON",
            &json.to_string(),
            b"",
        );
        let plain = strip_ansi(&out);
        assert!(
            plain.contains("+line2 changed"),
            "terminal diff must show the change, got:\n{out}"
        );
        assert!(
            out.contains("\u{1b}["),
            "terminal stdout must get a colored diff, got:\n{out}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod init_prompt_tests {
    use super::*;

    fn temp_dir(prefix: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("{prefix}_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn import_offer_without_candidates_returns_base_prompt() {
        // No memory files under the temp dir: no import offer, no stdin
        // read, the plain init prompt. Kills the mutants that replace
        // this whole function with an empty or a canned string.
        let dir = temp_dir("zen_init_offer_empty");
        let got = init_prompt_with_import_offer(&dir);
        assert_eq!(got, commands::init_prompt());
        assert!(!got.is_empty(), "init prompt must not be empty");
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// Tests pinning the PR #608 missed mutant in this file:
/// `maybe_auto_commit` (repl.rs:924) replaced whole-function with `()`.
///
/// The function only prints (and, on confirmation, commits), so its
/// effects cannot be observed in-process - the test harness captures
/// `println!`/`eprintln!`. Like `pr208_mutant_tests`, these use the
/// subprocess-probe pattern: a `__pr608_probe_*` test that does the
/// work when its env var is set (a no-op otherwise) and a parent test
/// that spawns the current test binary with `--exact --nocapture` and
/// asserts on the child's stdout/stderr. A whole-function `()` mutant
/// prints nothing, so both parents fail under it.
#[cfg(test)]
mod pr608_mutant_tests {
    use super::*;
    use crate::settings::{ENV_LOCK, EnvGuard};
    use clap::Parser;

    fn temp_dir(prefix: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("{prefix}_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Default config with auto-commit switched on, isolated from
    /// ambient model/base-url/key env (same contract as the `test_cfg`
    /// helper in `pr208_mutant_tests`).
    fn test_cfg_auto_commit() -> crate::settings::ResolvedConfig {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env_guards =
            EnvGuard::remove_many(&["ZEN_MODEL", "ZEN_BASE_URL", "ZEN_API_KEY", "OPENAI_API_KEY"]);
        let cli = crate::cli::Cli::parse_from(["zen"]);
        let dir = temp_dir("zen_pr608_cfg");
        let home = temp_dir("zen_pr608_home");
        let mut cfg = crate::settings::resolve_config_with_home(&cli, &dir, Some(&home)).unwrap();
        cfg.auto_commit = true;
        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_dir_all(&home).ok();
        cfg
    }

    /// Run one `__pr608_probe_*` test as a subprocess and return its
    /// combined stdout + stderr. The probe test name is the full libtest
    /// path, e.g. `repl::pr608_mutant_tests::__pr608_probe_auto_commit`.
    /// The child's stdin is null: probes must never block on it.
    fn run_probe(test_path: &str, env_key: &str, env_val: &str) -> String {
        run_probe_with_stdin(test_path, env_key, env_val, None)
    }

    /// Like `run_probe`, but feeds `stdin_data` to the child's stdin
    /// and then closes it, so the child reads the input followed by
    /// EOF. Used by the decline probe to answer the commit prompt.
    fn run_probe_with_stdin(
        test_path: &str,
        env_key: &str,
        env_val: &str,
        stdin_data: Option<&[u8]>,
    ) -> String {
        use std::io::Write;
        let exe = std::env::current_exe().unwrap();
        let mut cmd = std::process::Command::new(exe);
        cmd.args([test_path, "--exact", "--nocapture"])
            .env(env_key, env_val);
        let out = match stdin_data {
            Some(data) => {
                // `wait_with_output` only collects streams configured
                // as piped (unlike `output()`): without these two
                // lines the child's prints bypass the capture and the
                // returned string is empty.
                cmd.stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped());
                let mut child = cmd.spawn().unwrap();
                child.stdin.take().unwrap().write_all(data).unwrap();
                // Dropping the stdin handle closes the pipe, so the
                // child sees EOF right after the input.
                child.wait_with_output().unwrap()
            }
            None => {
                cmd.stdin(std::process::Stdio::null());
                cmd.output().unwrap()
            }
        };
        assert!(
            out.status.success(),
            "probe {test_path} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
        combined.push_str(&String::from_utf8_lossy(&out.stderr));
        combined
    }

    /// Shared probe body: with `PR608_AUTO_COMMIT_SCENARIO` set, run
    /// `maybe_auto_commit` in the scenario named by the value; a
    /// no-op otherwise (plain `cargo test` run).
    #[test]
    fn __pr608_probe_auto_commit() {
        let Ok(scenario) = std::env::var("PR608_AUTO_COMMIT_SCENARIO") else {
            return;
        };
        let cfg = test_cfg_auto_commit();
        match scenario.as_str() {
            "unprobed" => {
                // Not a git repo: `changed_files` returns `None`, so
                // the real function warns and skips instead of
                // treating the tree as clean (#435).
                let dir = temp_dir("zen_pr608_norepo");
                maybe_auto_commit(&dir, &cfg);
                std::fs::remove_dir_all(&dir).ok();
            }
            "dirty_declined" => {
                // A repo with one untracked file: the real function
                // lists it, suggests a message, then asks; the parent
                // feeds `n` on stdin, so nothing is committed.
                let dir = temp_dir("zen_pr608_dirty");
                let git = |args: &[&str]| {
                    std::process::Command::new("git")
                        .args(args)
                        .current_dir(&dir)
                        .env("GIT_CONFIG_NOSYSTEM", "1")
                        .env("GIT_CONFIG_GLOBAL", "/dev/null")
                        .output()
                        .map(|o| o.status.success())
                        .unwrap_or(false)
                };
                assert!(git(&["init", "-q", "-b", "main"]));
                assert!(git(&[
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "user.name=t",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    "init",
                ]));
                std::fs::write(dir.join("notes.txt"), "hello\n").unwrap();
                maybe_auto_commit(&dir, &cfg);
                // Declined, so the file must still be uncommitted.
                let status = crate::git::changed_files(&dir).unwrap();
                assert!(
                    status.contains(&("??".to_string(), "notes.txt".to_string())),
                    "declined auto-commit must leave the file uncommitted, got {status:?}"
                );
                std::fs::remove_dir_all(&dir).ok();
            }
            _ => panic!("unknown PR608_AUTO_COMMIT_SCENARIO value: {scenario}"),
        }
    }

    // Mutant (repl.rs:924): `maybe_auto_commit` replaced whole-function
    // with `()`. With auto-commit on and git unprobable, the real
    // function warns that the auto-commit was skipped; the mutant is
    // silent, so this fails under it.
    #[test]
    fn auto_commit_warns_when_git_status_cannot_be_probed() {
        let out = run_probe(
            "repl::pr608_mutant_tests::__pr608_probe_auto_commit",
            "PR608_AUTO_COMMIT_SCENARIO",
            "unprobed",
        );
        assert!(
            out.contains("warning: could not determine changed files"),
            "expected the unprobed warning, got:\n{out}"
        );
        assert!(
            out.contains("auto-commit skipped"),
            "expected the skip note, got:\n{out}"
        );
    }

    // Same mutant, main path: with a dirty file the real function lists
    // the change and suggests a message before asking. The mutant
    // prints none of it, so this fails under it.
    #[test]
    fn auto_commit_lists_changes_and_skips_on_decline() {
        let out = run_probe_with_stdin(
            "repl::pr608_mutant_tests::__pr608_probe_auto_commit",
            "PR608_AUTO_COMMIT_SCENARIO",
            "dirty_declined",
            Some(b"n\n"),
        );
        assert!(
            out.contains("Changed files:"),
            "expected the change list, got:\n{out}"
        );
        assert!(
            out.contains("notes.txt"),
            "expected the dirty file to be listed, got:\n{out}"
        );
        assert!(
            out.contains("Suggested message:"),
            "expected a suggested message, got:\n{out}"
        );
        assert!(
            out.contains("commit skipped (use /commit to commit later)"),
            "expected the decline note, got:\n{out}"
        );
    }
}
