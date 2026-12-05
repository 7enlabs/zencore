use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use zen_core::{HookEvent, HookOutcome, HookRunner, PermissionDecision, PermissionMode};

pub const HOOK_OUTPUT_LIMIT: usize = 10_000;

/// Default hook timeout in seconds (docs/hooks.md) when `timeout` is
/// absent or unparseable (issue #421).
pub const HOOK_TIMEOUT_DEFAULT_SECS: u64 = 60;

/// Maximum hook timeout in seconds (issue #421, docs/hooks.md): a
/// larger value is clamped to this with a warning, so a misconfigured
/// hook cannot hang a turn for a day.
pub const HOOK_TIMEOUT_MAX_SECS: u64 = 300;

/// Resolve a hook `timeout` value to seconds (issue #421). Accepts an
/// integer, a float (`30.5` → 30s, truncated), or a string holding
/// either (`"30"`, `"30.5"`). Returns the seconds plus a warning to
/// print, if any: an unparseable value (string that is not a number,
/// zero, negative, fractional below one second, boolean, object)
/// falls back to [`HOOK_TIMEOUT_DEFAULT_SECS`], and a value above
/// [`HOOK_TIMEOUT_MAX_SECS`] is clamped to it. A missing value is the
/// normal default and warns nothing.
fn resolve_hook_timeout(value: Option<&Value>) -> (u64, Option<String>) {
    let Some(v) = value else {
        return (HOOK_TIMEOUT_DEFAULT_SECS, None);
    };
    let parsed: Option<u64> = match v {
        Value::Number(n) => n.as_u64().filter(|t| *t > 0).or_else(|| {
            n.as_f64()
                .filter(|f| f.is_finite() && *f > 0.0)
                .map(|f| f as u64)
                .filter(|t| *t > 0)
        }),
        Value::String(s) => s
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite() && *f > 0.0)
            .map(|f| f as u64)
            .filter(|t| *t > 0),
        _ => None,
    };
    match parsed {
        Some(t) if t > HOOK_TIMEOUT_MAX_SECS => (
            HOOK_TIMEOUT_MAX_SECS,
            Some(format!(
                "timeout {t}s exceeds the maximum {HOOK_TIMEOUT_MAX_SECS}s; clamping"
            )),
        ),
        Some(t) => (t, None),
        None => (
            HOOK_TIMEOUT_DEFAULT_SECS,
            Some(format!(
                "unparseable timeout {v}; using the default {HOOK_TIMEOUT_DEFAULT_SECS}s"
            )),
        ),
    }
}

/// Bytes retained per hook output stream (#391). `cap_output` counts chars,
/// and one char is up to 4 bytes in UTF-8, so `HOOK_OUTPUT_LIMIT * 4` bytes
/// hold any output of at most `HOOK_OUTPUT_LIMIT` chars unchanged; the +1
/// is the probe byte that tells a truncated stream from one that ended
/// exactly at the cap. Bounded either way: ~40 KB per stream, ~80 KB per
/// hook, instead of the whole stream `wait_with_output` used to keep.
const HOOK_OUTPUT_CAP_BYTES: usize = HOOK_OUTPUT_LIMIT * 4 + 1;

pub struct CommandHooks {
    pub hooks: Value,
    pub session_id: String,
    pub transcript_path: String,
    pub cwd: PathBuf,
    pub permission_mode: PermissionMode,

    pub disabled: bool,

    pub env: HashMap<String, String>,

    pub api_key_env: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OnFailure {
    #[default]
    Ignore,

    Block,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CommandHookSpec {
    pub matcher: Option<String>,
    pub command: String,

    pub args: Option<Vec<String>>,
    pub timeout_secs: u64,
    pub on_failure: OnFailure,
}

impl CommandHooks {
    pub fn new(
        hooks: Value,
        session_id: impl Into<String>,
        transcript_path: impl Into<String>,
        cwd: PathBuf,
        permission_mode: PermissionMode,
    ) -> Self {
        Self {
            hooks,
            session_id: session_id.into(),
            transcript_path: transcript_path.into(),
            cwd,
            permission_mode,
            disabled: false,
            env: HashMap::new(),
            api_key_env: None,
        }
    }

    pub fn with_disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn with_env(mut self, env: HashMap<String, String>) -> Self {
        self.env = env;
        self
    }

    pub fn with_api_key_env(mut self, api_key_env: Option<String>) -> Self {
        self.api_key_env = api_key_env;
        self
    }

    pub fn matching_specs(&self, event: HookEvent, matcher_target: &str) -> Vec<CommandHookSpec> {
        if self.disabled {
            return vec![];
        }
        let Some(entries) = self.hooks.get(event.as_str()).and_then(|v| v.as_array()) else {
            return vec![];
        };
        let mut out: Vec<CommandHookSpec> = Vec::new();
        for entry in entries {
            let matcher = entry.get("matcher").and_then(|m| m.as_str());
            if !matches_target(matcher, matcher_target) {
                continue;
            }
            let Some(hooks) = entry.get("hooks").and_then(|v| v.as_array()) else {
                continue;
            };
            for h in hooks {
                if h.get("type").and_then(|t| t.as_str()) != Some("command") {
                    continue;
                }
                let Some(command) = h.get("command").and_then(|c| c.as_str()) else {
                    continue;
                };
                let args = h.get("args").and_then(|v| v.as_array()).map(|arr| {
                    arr.iter()
                        .filter_map(|a| a.as_str().map(str::to_string))
                        .collect::<Vec<_>>()
                });
                // Issue #421: accept integer, float, and string
                // timeouts; warn instead of silently defaulting, and
                // clamp to the documented maximum.
                let (timeout_secs, timeout_warning) = resolve_hook_timeout(h.get("timeout"));
                if let Some(w) = timeout_warning {
                    eprintln!("zen: warning: hook '{command}': {w}");
                }
                let on_failure = match h.get("onFailure").and_then(|v| v.as_str()) {
                    Some(s) if s.eq_ignore_ascii_case("block") => OnFailure::Block,
                    _ => OnFailure::Ignore,
                };
                // Issue #393: dedupe on the execution-relevant fields, not
                // on (command, args) alone. Two specs for the same command
                // that differ in timeout or on_failure are different hooks:
                // dropping the second one could silently drop a
                // block-on-failure hook. `matcher` is intentionally excluded:
                // it is only a routing filter (already applied above) and is
                // never read when the hook runs, so the same hook listed
                // under two matchers is still one hook.
                let spec = CommandHookSpec {
                    matcher: matcher.map(str::to_string),
                    command: command.to_string(),
                    args,
                    timeout_secs,
                    on_failure,
                };
                if out.iter().any(|s| {
                    s.command == spec.command
                        && s.args == spec.args
                        && s.timeout_secs == spec.timeout_secs
                        && s.on_failure == spec.on_failure
                }) {
                    continue;
                }
                out.push(spec);
            }
        }
        out
    }

    fn build_stdin(&self, event: HookEvent, payload: &Value) -> String {
        let mut obj = match payload {
            Value::Object(m) => m.clone(),
            _ => serde_json::Map::new(),
        };
        obj.insert("session_id".into(), json!(self.session_id));
        obj.insert("transcript_path".into(), json!(self.transcript_path));
        obj.insert("cwd".into(), json!(self.cwd.display().to_string()));
        // The task spec names this field `event`; the runner has always
        // sent `hook_event_name` too, and both carry the same value.
        obj.insert("event".into(), json!(event.as_str()));
        obj.insert("hook_event_name".into(), json!(event.as_str()));
        obj.insert(
            "permission_mode".into(),
            json!(self.permission_mode.as_str()),
        );
        Value::Object(obj).to_string()
    }
}

pub fn matches_target(matcher: Option<&str>, target: &str) -> bool {
    let Some(m) = matcher.map(str::trim) else {
        return true;
    };
    if m.is_empty() || m == "*" {
        return true;
    }
    let is_name_list = m
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ' ' | ',' | '|'));
    if is_name_list {
        return m
            .split(['|', ','])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .any(|name| name == target);
    }
    regex::Regex::new(m)
        .map(|re| re.is_match(target))
        .unwrap_or(false)
}

/// Truncate `s` to `HOOK_OUTPUT_LIMIT` chars for display. `truncated`
/// means the reader already cut the stream (#391): the buffered char count
/// is then only a lower bound on the true total, so the note says so
/// instead of stating the buffered count as the total.
fn cap_output(s: &str, truncated: bool) -> String {
    let count = s.chars().count();
    if count <= HOOK_OUTPUT_LIMIT {
        return s.to_string();
    }
    let head: String = s.chars().take(HOOK_OUTPUT_LIMIT).collect();
    if truncated {
        format!(
            "{}\n[hook output truncated: {} of at least {} chars shown]",
            head, HOOK_OUTPUT_LIMIT, count
        )
    } else {
        format!(
            "{}\n[hook output truncated: {} of {} chars shown]",
            head, HOOK_OUTPUT_LIMIT, count
        )
    }
}

fn exit2_blocks(event: HookEvent) -> bool {
    matches!(
        event,
        HookEvent::PreToolUse
            | HookEvent::UserPromptSubmit
            | HookEvent::Stop
            | HookEvent::SubagentStop
            | HookEvent::PreCompact
            | HookEvent::PermissionRequest
            | HookEvent::UserPromptExpansion
            | HookEvent::TaskCreated
            | HookEvent::TaskCompleted
            | HookEvent::ConfigChange
            | HookEvent::PreModelSwitch
            | HookEvent::WorktreeCreate
            // PostToolBatch: exit 2 (or decision block) stops the loop
            // before the next model call; the agent maps `blocked` to a
            // run stop for this event, it never blocks a tool.
            | HookEvent::PostToolBatch
    )
}

fn decision_rank(d: &PermissionDecision) -> u8 {
    match d {
        PermissionDecision::Deny(_) => 2,
        PermissionDecision::Ask => 1,
        PermissionDecision::Allow => 0,
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
struct SingleOutcome {
    blocked: bool,
    feedback: Option<String>,
    permission_override: Option<PermissionDecision>,
    stop_run: bool,
    stop_reason: Option<String>,
    updated_input: Option<Value>,
    updated_output: Option<String>,
    system_message: Option<String>,

    allow_retry: bool,
    display_replacement: Option<String>,
    worktree_path: Option<String>,
    watch_paths: Option<Vec<String>>,

    failed: bool,

    /// Set when stdout or stderr produced more than the bounded reader kept
    /// (#391): the true output was larger than what `interpret_output` saw.
    output_truncated: bool,

    logged_error: Option<String>,
}

fn push_feedback(out: &mut SingleOutcome, text: &str) {
    if text.trim().is_empty() {
        return;
    }
    out.feedback = Some(match out.feedback.take() {
        Some(prev) if !prev.trim().is_empty() => format!("{}\n{}", prev, text),
        _ => text.to_string(),
    });
}

#[async_trait]
impl HookRunner for CommandHooks {
    async fn run(&self, event: HookEvent, matcher_target: &str, payload: Value) -> HookOutcome {
        let specs = self.matching_specs(event, matcher_target);
        if specs.is_empty() {
            return HookOutcome::default();
        }
        let stdin_json = self.build_stdin(event, &payload);
        let results = futures::future::join_all(specs.iter().map(|spec| {
            run_one(
                spec,
                &stdin_json,
                &self.cwd,
                &self.env,
                self.api_key_env.as_deref(),
                event,
            )
        }))
        .await;

        let mut outcome = HookOutcome::default();
        let mut feedback_parts: Vec<String> = Vec::new();
        let mut system_parts: Vec<String> = Vec::new();
        for r in results {
            outcome.blocked |= r.blocked;
            outcome.stop_run |= r.stop_run;
            if outcome.stop_reason.is_none() {
                outcome.stop_reason = r.stop_reason;
            }
            if let Some(po) = r.permission_override {
                let stronger = outcome
                    .permission_override
                    .as_ref()
                    .map(|cur| decision_rank(&po) > decision_rank(cur))
                    .unwrap_or(true);
                if stronger {
                    outcome.permission_override = Some(po);
                }
            }
            if outcome.updated_input.is_none() {
                outcome.updated_input = r.updated_input;
            }
            if outcome.updated_output.is_none() {
                outcome.updated_output = r.updated_output;
            }
            if r.allow_retry {
                outcome.allow_retry = true;
            }
            if r.failed {
                outcome.failed = true;
            }
            if outcome.display_replacement.is_none() {
                outcome.display_replacement = r.display_replacement;
            }
            if outcome.worktree_path.is_none() {
                outcome.worktree_path = r.worktree_path;
            }
            if r.watch_paths.is_some() {
                outcome.watch_paths = r.watch_paths;
            }
            if let Some(sm) = r.system_message {
                // Issue #413: cap each hook's systemMessage like feedback
                // (docs/hooks.md: the 10,000-char per-hook cap).
                system_parts.push(cap_output(&sm, r.output_truncated));
            }
            if let Some(fb) = r.feedback {
                let fb = fb.trim();
                if !fb.is_empty() {
                    feedback_parts.push(cap_output(fb, r.output_truncated));
                }
            }
            if let Some(err) = r.logged_error {
                let err = err.trim();
                if !err.is_empty() {
                    eprintln!(
                        "{} hook error: {}",
                        event.as_str(),
                        cap_output(err, r.output_truncated)
                    );
                }
            }
        }
        if !feedback_parts.is_empty() {
            outcome.feedback = Some(feedback_parts.join("\n"));
        }
        if !system_parts.is_empty() {
            // Issue #413: cap the concatenated message too, so several
            // hooks together cannot exceed the per-hook cap.
            outcome.system_message = Some(cap_output(&system_parts.join("\n"), false));
        }
        outcome
    }
}

/// Kill a timed-out hook process and its whole process tree (issue
/// #416). `kill_on_drop` only kills the direct child, so a hook that
/// spawned its own children — a shell script that backgrounds a job, a
/// hook that launches a server — would leave orphaned grandchildren
/// holding files, ports, or locks. The hook runs in its own process
/// group (`process_group(0)` on Unix, see `run_one`), so signalling
/// the negative pid kills the group; on Windows `taskkill /T` kills
/// the tree. The direct child is killed too as a fallback, then
/// reaped. Same approach as the MCP transport (`zen-mcp`), which
/// signals the group with `libc::kill` instead of shelling out to
/// `kill` (minimal images ship no `/bin/kill`).
async fn kill_hook_tree(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id() {
        #[cfg(unix)]
        {
            // SAFETY: kill(2) with a negative pid signals the group led
            // by `pid`. Plain integers, no memory-safety preconditions.
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
        #[cfg(windows)]
        {
            let _ = std::process::Command::new("taskkill")
                .args(["/T", "/F", "/PID", &pid.to_string()])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
}

async fn run_one(
    spec: &CommandHookSpec,
    stdin_json: &str,
    cwd: &Path,
    env: &HashMap<String, String>,
    api_key_env: Option<&str>,
    event: HookEvent,
) -> SingleOutcome {
    // Build a std command first so the Unix process-group flag can be
    // set (issue #416), then convert to a tokio command for async I/O.
    let (mut std_cmd, cmd_display) = match &spec.args {
        Some(args) => {
            let mut c = std::process::Command::new(&spec.command);
            c.args(args);
            let display = format!("{} {}", spec.command, args.join(" "));
            (c, display)
        }
        None => {
            let sh = zen_core::resolve_shell("bash");
            let mut c = std::process::Command::new(&sh.program);
            let argv = sh.args(&spec.command);
            c.args(&argv);
            let display = format!("{} {}", sh.program, argv.join(" "));
            (c, display)
        }
    };
    std_cmd
        .current_dir(cwd)
        .envs(env)
        .env("ZEN_PROJECT_DIR", cwd.display().to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Issue #416: run the hook in its own process group so a timeout
    // can kill the whole tree (see `kill_hook_tree`); `kill_on_drop`
    // alone only kills the direct child, leaving grandchildren behind.
    #[cfg(unix)]
    std_cmd.process_group(0);
    let mut cmd = Command::from(std_cmd);
    cmd.kill_on_drop(true);

    for name in zen_core::all_api_key_env_names(api_key_env) {
        cmd.env_remove(name);
    }

    let failure = |msg: String| -> SingleOutcome {
        if spec.on_failure == OnFailure::Block {
            SingleOutcome {
                blocked: true,
                feedback: Some(msg),
                ..Default::default()
            }
        } else {
            SingleOutcome {
                failed: true,
                logged_error: Some(msg),
                ..Default::default()
            }
        }
    };

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return failure(format!(
                "failed to spawn hook '{}': {} [hook-diag] {}",
                spec.command,
                e,
                hook_diag(spec, &cmd_display, cwd)
            ));
        }
    };

    let timeout = Duration::from_secs(spec.timeout_secs);

    // #396: the stdin write is covered by the same timeout as the wait
    // below. Without it a hook that never reads stdin blocks `write_all`
    // forever (the pipe buffer is 64 KiB, the payload can be larger)
    // and the turn never reaches the timed wait.
    if let Some(mut stdin) = child.stdin.take() {
        let write_stdin = async {
            let _ = stdin.write_all(stdin_json.as_bytes()).await;
            let _ = stdin.shutdown().await;
        };
        if tokio::time::timeout(timeout, write_stdin).await.is_err() {
            kill_hook_tree(&mut child).await;
            return failure(format!(
                "hook timed out after {}s: {} [hook-diag] {}",
                spec.timeout_secs,
                spec.command,
                hook_diag(spec, &cmd_display, cwd)
            ));
        }
    }

    // Awaited separately so the `&mut child` borrow ends before the
    // timeout arm kills the tree (issue #416): the timed-out wait used
    // to return without killing anything, leaving the child to
    // `kill_on_drop` and its grandchildren alive.
    let waited = tokio::time::timeout(timeout, wait_with_bounded_output(&mut child)).await;
    match waited {
        Err(_) => {
            kill_hook_tree(&mut child).await;
            failure(format!(
                "hook timed out after {}s: {} [hook-diag] {}",
                spec.timeout_secs,
                spec.command,
                hook_diag(spec, &cmd_display, cwd)
            ))
        }
        Ok(Err(e)) => failure(format!(
            "hook failed to run: {} [hook-diag] {}",
            e,
            hook_diag(spec, &cmd_display, cwd)
        )),
        Ok(Ok(bounded)) => {
            let output = std::process::Output {
                status: bounded.status,
                stdout: bounded.stdout,
                stderr: bounded.stderr,
            };
            let mut out = interpret_output(&output, event);
            out.output_truncated = bounded.truncated;
            if let Some(err) = &mut out.logged_error {
                err.push_str(" [hook-diag] ");
                err.push_str(&hook_diag(spec, &cmd_display, cwd));
            } else if output.status.success() {
                // Diagnostics only: a zero exit whose redirect target
                // was never created is exactly the silent failure the
                // PC hook tests hit. Surface it as a logged error; the
                // outcome's control flow does not change.
                if let Some(missing) = missing_redirect_target(spec, cwd) {
                    out.logged_error = Some(format!(
                        "hook exited 0 but redirect target was not created: {} \
                         [hook-diag] {}",
                        missing,
                        hook_diag(spec, &cmd_display, cwd)
                    ));
                }
            }
            out
        }
    }
}

/// Read at most `HOOK_OUTPUT_CAP_BYTES` bytes from `reader`, returning the
/// bytes kept and whether the stream produced more (#391). The extra probe
/// byte is read but discarded, so a stream that ends exactly at the cap is
/// not reported as truncated.
async fn read_capped<R>(reader: &mut R) -> (Vec<u8>, bool)
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut buf = Vec::new();
    let mut limited = reader.take(HOOK_OUTPUT_CAP_BYTES as u64 + 1);
    let truncated = match limited.read_to_end(&mut buf).await {
        Ok(_) => buf.len() > HOOK_OUTPUT_CAP_BYTES,
        Err(_) => false,
    };
    buf.truncate(HOOK_OUTPUT_CAP_BYTES);
    (buf, truncated)
}

struct BoundedOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    truncated: bool,
}

/// Bounded replacement for `Child::wait_with_output` (#391): stdout and
/// stderr are drained concurrently with a per-stream byte cap, so a hook
/// that streams output forever cannot grow the parent's memory without
/// bound. As soon as either stream passes the cap the child is killed, so
/// the other stream's drain cannot block on a child wedged writing to a
/// full pipe. The exit status is then the kill's (signal on Unix), which
/// `interpret_output` already reports as a failed hook.
async fn wait_with_bounded_output(
    child: &mut tokio::process::Child,
) -> std::io::Result<BoundedOutput> {
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let mut stdout_task = tokio::spawn(async move {
        match stdout_pipe {
            Some(mut pipe) => read_capped(&mut pipe).await,
            None => (Vec::new(), false),
        }
    });
    let mut stderr_task = tokio::spawn(async move {
        match stderr_pipe {
            Some(mut pipe) => read_capped(&mut pipe).await,
            None => (Vec::new(), false),
        }
    });
    let mut stdout_out: Option<(Vec<u8>, bool)> = None;
    let mut stderr_out: Option<(Vec<u8>, bool)> = None;
    while stdout_out.is_none() || stderr_out.is_none() {
        tokio::select! {
            result = &mut stdout_task, if stdout_out.is_none() => {
                let out = result.unwrap_or((Vec::new(), false));
                if out.1 {
                    let _ = child.kill().await;
                }
                stdout_out = Some(out);
            }
            result = &mut stderr_task, if stderr_out.is_none() => {
                let out = result.unwrap_or((Vec::new(), false));
                if out.1 {
                    let _ = child.kill().await;
                }
                stderr_out = Some(out);
            }
        }
    }
    let status = child.wait().await?;
    let (stdout, stdout_truncated) = stdout_out.unwrap_or_default();
    let (stderr, stderr_truncated) = stderr_out.unwrap_or_default();
    Ok(BoundedOutput {
        status,
        stdout,
        stderr,
        truncated: stdout_truncated || stderr_truncated,
    })
}

/// Round-4 diagnostics for PR #18 - diagnostics ONLY: this never
/// changes a hook's outcome, it only widens the error text a failure
/// already produces. A `[hook-diag]` suffix is appended AFTER the
/// original error text, reporting the full spawned command line, the
/// cwd the hook ran with, and, for every redirect target in the
/// command, whether the target and its parent directory exist. The
/// six PC hook tests fail with the output file simply missing and no
/// usable evidence (the temp path has no spaces, ruling out the
/// word-splitting theory); this is the evidence the next diagnosis
/// round needs from a single failing PC test run.
fn hook_diag(spec: &CommandHookSpec, cmd_display: &str, cwd: &Path) -> String {
    let mut s = format!(
        "cmd: {}; cwd: {} (exists: {})",
        cmd_display,
        cwd.display(),
        cwd.exists()
    );
    let targets = redirect_targets(&spec.command);
    if targets.is_empty() {
        s.push_str("; redirect targets: none");
    } else {
        for raw in &targets {
            let probe = probe_path(cwd, raw);
            let parent_exists = probe.parent().map(|p| p.exists()).unwrap_or(false);
            let parent = probe
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            s.push_str(&format!(
                "; redirect target: {} -> {} (exists: {}; parent {} exists: {})",
                raw,
                probe.display(),
                probe.exists(),
                parent,
                parent_exists
            ));
        }
    }
    s
}

/// Redirect targets (`> path`, `>> path`, `>path`, `2>path`) named in
/// a hook command string. Deliberately conservative: targets that
/// cannot be resolved literally (fd redirects like `>&2`, `/dev/null`,
/// anything with expansions or quotes) are skipped - this feeds
/// diagnostics only, never execution.
fn redirect_targets(command: &str) -> Vec<String> {
    let tokens: Vec<&str> = command.split_whitespace().collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i];
        let bare = tok
            .trim_start_matches(|c: char| c.is_ascii_digit())
            .trim_start_matches([';', '&', '|']);
        if bare == ">" || bare == ">>" {
            if let Some(next) = tokens.get(i + 1) {
                push_target(&mut out, next);
            }
            i += 2;
            continue;
        }
        if let Some(rest) = bare.strip_prefix(">>").or_else(|| bare.strip_prefix('>'))
            && !rest.is_empty()
        {
            push_target(&mut out, rest);
        }
        i += 1;
    }
    out
}

fn push_target(out: &mut Vec<String>, raw: &str) {
    let t = raw.trim_matches(['"', '\'']).trim_end_matches(';');
    if t.is_empty()
        || t.starts_with('&')
        || t == "/dev/null"
        || t.contains('$')
        || t.contains('`')
        || t.contains('(')
        || t.contains('"')
        || t.contains('\'')
    {
        return;
    }
    if !out.iter().any(|x| x == t) {
        out.push(t.to_string());
    }
}

/// First redirect target of the hook command that does not exist on
/// disk after the run, as written in the command; `None` when every
/// target exists (the normal success path).
fn missing_redirect_target(spec: &CommandHookSpec, cwd: &Path) -> Option<String> {
    redirect_targets(&spec.command)
        .into_iter()
        .find(|raw| !probe_path(cwd, raw).exists())
}

/// Resolve a redirect target as written in a shell command to the
/// path whose existence is worth reporting. Relative targets resolve
/// against the hook's cwd. On Windows an MSYS target (`/c/...`) is
/// translated to its native drive form - the same file the shell
/// wrote - because the raw MSYS form means nothing to Windows APIs.
fn probe_path(cwd: &Path, raw: &str) -> PathBuf {
    let p = if cfg!(windows) {
        let b = raw.as_bytes();
        if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b'/' {
            let drive = (b[1] as char).to_ascii_uppercase();
            PathBuf::from(format!("{}:\\{}", drive, raw[3..].replace('/', "\\")))
        } else {
            PathBuf::from(raw.replace('/', "\\"))
        }
    } else {
        PathBuf::from(raw)
    };
    if p.is_absolute() { p } else { cwd.join(p) }
}

fn interpret_output(output: &std::process::Output, event: HookEvent) -> SingleOutcome {
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let reason = || {
        if stderr.trim().is_empty() {
            stdout.clone()
        } else {
            stderr.clone()
        }
    };

    match output.status.code() {
        Some(0) => interpret_success(&stdout, event),
        Some(2) if exit2_blocks(event) => SingleOutcome {
            blocked: true,
            feedback: Some(reason()),
            ..Default::default()
        },
        Some(2)
            if matches!(
                event,
                HookEvent::PostToolUse | HookEvent::PostToolUseFailure
            ) =>
        {
            SingleOutcome {
                feedback: Some(reason()),
                ..Default::default()
            }
        }
        other => {
            let mut msg = format!(
                "exit code {}",
                other
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "signal".into())
            );
            let detail = reason();
            if !detail.trim().is_empty() {
                msg.push_str(": ");
                msg.push_str(detail.trim());
            }
            SingleOutcome {
                failed: true,
                logged_error: Some(msg),
                ..Default::default()
            }
        }
    }
}

fn interpret_success(stdout: &str, event: HookEvent) -> SingleOutcome {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return SingleOutcome::default();
    }
    if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) {
        return interpret_json_stdout(&obj, event);
    }

    if matches!(event, HookEvent::UserPromptSubmit | HookEvent::SessionStart) {
        SingleOutcome {
            feedback: Some(stdout.to_string()),
            ..Default::default()
        }
    } else if event == HookEvent::MessageDisplay {
        // Plain stdout is the replacement text for what is shown.
        SingleOutcome {
            display_replacement: Some(stdout.trim_end_matches(['\r', '\n']).to_string()),
            ..Default::default()
        }
    } else if event == HookEvent::WorktreeCreate {
        // The last non-empty stdout line is the created worktree path.
        SingleOutcome {
            worktree_path: trimmed.lines().last().map(str::to_string),
            ..Default::default()
        }
    } else {
        SingleOutcome::default()
    }
}

fn interpret_json_stdout(obj: &serde_json::Map<String, Value>, event: HookEvent) -> SingleOutcome {
    let mut out = SingleOutcome::default();
    let is_stop = matches!(event, HookEvent::Stop | HookEvent::SubagentStop);

    if obj.get("continue").and_then(|v| v.as_bool()) == Some(false) {
        out.stop_run = true;
        out.stop_reason = obj
            .get("stopReason")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string);
    }
    if let Some(sm) = obj.get("systemMessage").and_then(|v| v.as_str())
        && !sm.trim().is_empty()
    {
        out.system_message = Some(sm.to_string());
    }

    // `watchPaths` (CwdChanged / FileChanged): replace the dynamic watch list.
    // Canonical location is `hookSpecificOutput.watchPaths` (see
    // docs/hooks.md); a top-level `watchPaths` is also accepted for
    // backwards compatibility. When both are present, the canonical
    // `hookSpecificOutput` form wins.
    if matches!(event, HookEvent::CwdChanged | HookEvent::FileChanged) {
        let paths = obj
            .get("hookSpecificOutput")
            .and_then(|v| v.as_object())
            .and_then(|hso| hso.get("watchPaths").and_then(|v| v.as_array()))
            .or_else(|| obj.get("watchPaths").and_then(|v| v.as_array()));
        if let Some(paths) = paths {
            out.watch_paths = Some(
                paths
                    .iter()
                    .filter_map(|p| p.as_str().map(str::to_string))
                    .collect(),
            );
        }
    }

    // `MessageDisplay`: a JSON object may carry the replacement text.
    if event == HookEvent::MessageDisplay {
        for key in ["displayText", "replacement", "displayReplacement"] {
            if let Some(t) = obj.get(key).and_then(|v| v.as_str()) {
                out.display_replacement = Some(t.to_string());
                break;
            }
        }
    }

    if let Some(decision) = obj.get("decision").and_then(|v| v.as_str()) {
        let reason = obj.get("reason").and_then(|v| v.as_str()).unwrap_or("");
        if decision.eq_ignore_ascii_case("block") {
            // Issue #414: a JSON decision block may only block events
            // where exit 2 blocks too; on other events (e.g. PostToolUse,
            // the tool already ran) it downgrades to feedback.
            if exit2_blocks(event) {
                out.blocked = true;
            }
            push_feedback(&mut out, reason);
        } else if decision.eq_ignore_ascii_case("approve") && event == HookEvent::PreToolUse {
            out.permission_override = Some(PermissionDecision::Allow);
        }
    }

    if let Some(hso) = obj.get("hookSpecificOutput").and_then(|v| v.as_object()) {
        // `permissionDecision` is honored on PreToolUse and on
        // PreModelSwitch (allow/deny/ask a model switch). On other events
        // it is ignored, matching the reference.
        if event == HookEvent::PreToolUse || event == HookEvent::PreModelSwitch {
            if let Some(pd) = hso.get("permissionDecision").and_then(|v| v.as_str()) {
                let reason = hso
                    .get("permissionDecisionReason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                match pd.to_ascii_lowercase().as_str() {
                    "allow" => out.permission_override = Some(PermissionDecision::Allow),
                    "ask" => out.permission_override = Some(PermissionDecision::Ask),
                    "deny" => {
                        let reason = if reason.trim().is_empty() {
                            "Denied by PreToolUse hook"
                        } else {
                            reason
                        };
                        out.permission_override = Some(PermissionDecision::Deny(reason.to_string()))
                    }
                    _ => {}
                }

                if pd.eq_ignore_ascii_case("allow") || pd.eq_ignore_ascii_case("ask") {
                    push_feedback(&mut out, reason);
                }
            }
            if event == HookEvent::PreToolUse
                && let Some(ui) = hso.get("updatedInput").filter(|v| v.is_object())
            {
                out.updated_input = Some(ui.clone());
            }
        }

        // `PermissionDenied`: `retry: true` tells the model it may retry.
        if event == HookEvent::PermissionDenied
            && hso.get("retry").and_then(|v| v.as_bool()) == Some(true)
        {
            out.allow_retry = true;
        }

        // `WorktreeCreate`: `hookSpecificOutput.worktreePath`.
        if event == HookEvent::WorktreeCreate
            && let Some(p) = hso.get("worktreePath").and_then(|v| v.as_str())
            && !p.trim().is_empty()
        {
            out.worktree_path = Some(p.to_string());
        }

        if event == HookEvent::PostToolUse
            && let Some(ut) = hso.get("updatedToolOutput")
        {
            out.updated_output = Some(match ut.as_str() {
                Some(s) => s.to_string(),
                None => ut.to_string(),
            });
        }

        if let Some(ctx) = hso.get("additionalContext").and_then(|v| v.as_str())
            && !ctx.trim().is_empty()
        {
            if is_stop {
                out.blocked = true;
            }
            push_feedback(&mut out, ctx);
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;
    use std::fs;

    fn hooks_with(event: &str, matcher: Option<&str>, command: &str, timeout: u64) -> Value {
        let matcher_val = match matcher {
            Some(m) => json!(m),
            None => Value::Null,
        };
        json!({ event: [ { "matcher": matcher_val, "hooks": [ {"type": "command", "command": command, "timeout": timeout} ] } ] })
    }

    fn runner(hooks: Value, cwd: &Path) -> CommandHooks {
        CommandHooks::new(
            hooks,
            "sess-1",
            "/tmp/transcript.jsonl",
            cwd.to_path_buf(),
            PermissionMode::Default,
        )
    }

    // Render a path for interpolation into a POSIX shell command. A raw
    // Windows path (C:\...) is mangled by the shell, which reads \U,
    // \T, ... as escapes, so the redirect target silently points
    // somewhere else and the expected output file is never created.
    // A drive path with forward slashes (C:/...) is no better: Git Bash
    // does not treat it as an absolute path for redirection, so the file
    // still lands in the wrong place. The MSYS form (/c/...) is the only
    // unambiguous absolute path under Git Bash, and it names the same
    // on-disk file, so reading it back through the native path works.
    fn shell_path(p: &Path) -> String {
        let s = p.to_string_lossy();
        let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
        let b = s.as_bytes();
        if b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && (b[2] == b'\\' || b[2] == b'/')
        {
            let drive = (b[0] as char).to_ascii_lowercase();
            return format!("/{}{}", drive, s[2..].replace('\\', "/"));
        }
        s.replace('\\', "/")
    }

    #[tokio::test]
    async fn test_exit0_context_feedback() {
        let tmp = TempDir::new();
        let hooks = hooks_with("UserPromptSubmit", None, "echo 'extra context'", 10);
        let r = runner(hooks, tmp.path());
        let out = tokio::time::timeout(
            Duration::from_secs(10),
            r.run(HookEvent::UserPromptSubmit, "", json!({"prompt": "hi"})),
        )
        .await
        .unwrap();
        assert!(!out.blocked);
        assert_eq!(
            out.feedback.as_deref().map(|s| s.trim()),
            Some("extra context")
        );
    }

    #[tokio::test]
    async fn test_exit2_blocked_with_stderr() {
        let tmp = TempDir::new();
        let hooks = hooks_with("PreToolUse", Some("Bash"), "echo 'nope' >&2; exit 2", 10);
        let r = runner(hooks, tmp.path());
        let out = tokio::time::timeout(
            Duration::from_secs(10),
            r.run(HookEvent::PreToolUse, "Bash", json!({"tool_name": "Bash"})),
        )
        .await
        .unwrap();
        assert!(out.blocked);
        assert_eq!(out.feedback.as_deref().map(|s| s.trim()), Some("nope"));
    }

    #[tokio::test]
    async fn test_other_exit_non_blocking() {
        let tmp = TempDir::new();
        let hooks = hooks_with("PreToolUse", None, "echo 'oops' >&2; exit 3", 10);
        let r = runner(hooks, tmp.path());
        let out = tokio::time::timeout(
            Duration::from_secs(10),
            r.run(HookEvent::PreToolUse, "Bash", json!({})),
        )
        .await
        .unwrap();
        assert!(!out.blocked);
        assert!(out.feedback.is_none());
    }

    #[tokio::test]
    async fn test_matcher_regex_filter() {
        let tmp = TempDir::new();
        let hooks = hooks_with("SessionStart", Some("Edit|Write"), "echo matched", 10);
        let r = runner(hooks, tmp.path());

        let out_edit = tokio::time::timeout(
            Duration::from_secs(10),
            r.run(HookEvent::SessionStart, "Edit", json!({})),
        )
        .await
        .unwrap();
        assert!(out_edit.feedback.is_some());

        let out_bash = tokio::time::timeout(
            Duration::from_secs(10),
            r.run(HookEvent::SessionStart, "Bash", json!({})),
        )
        .await
        .unwrap();
        assert!(out_bash.feedback.is_none());
    }

    #[tokio::test]
    async fn test_matcher_star_matches_all() {
        let tmp = TempDir::new();
        let hooks = hooks_with("SessionStart", Some("*"), "echo matched", 10);
        let r = runner(hooks, tmp.path());
        let out = tokio::time::timeout(
            Duration::from_secs(10),
            r.run(HookEvent::SessionStart, "Anything", json!({})),
        )
        .await
        .unwrap();
        assert!(out.feedback.is_some());
    }

    #[tokio::test]
    async fn test_pretooluse_json_context_only() {
        let tmp = TempDir::new();
        let hooks = hooks_with("PreToolUse", None, "echo plain", 10);
        let r = runner(hooks, tmp.path());
        let out = tokio::time::timeout(
            Duration::from_secs(10),
            r.run(HookEvent::PreToolUse, "Bash", json!({})),
        )
        .await
        .unwrap();
        assert!(out.feedback.is_none());
    }

    #[tokio::test]
    async fn test_json_permission_decision_deny() {
        let tmp = TempDir::new();
        let cmd = r#"printf '{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"not allowed"}}'"#;
        let hooks = hooks_with("PreToolUse", None, cmd, 10);
        let r = runner(hooks, tmp.path());
        let out = tokio::time::timeout(
            Duration::from_secs(10),
            r.run(HookEvent::PreToolUse, "Bash", json!({})),
        )
        .await
        .unwrap();
        assert_eq!(
            out.permission_override,
            Some(PermissionDecision::Deny("not allowed".into()))
        );
    }

    #[tokio::test]
    async fn test_json_permission_decision_allow_and_ask() {
        let tmp = TempDir::new();
        for (word, expected) in [
            ("allow", PermissionDecision::Allow),
            ("ask", PermissionDecision::Ask),
        ] {
            let cmd = format!(
                r#"printf '{{"hookSpecificOutput":{{"permissionDecision":"{}"}}}}'"#,
                word
            );
            let hooks = hooks_with("PreToolUse", None, &cmd, 10);
            let r = runner(hooks, tmp.path());
            let out = tokio::time::timeout(
                Duration::from_secs(10),
                r.run(HookEvent::PreToolUse, "Bash", json!({})),
            )
            .await
            .unwrap();
            assert_eq!(out.permission_override, Some(expected));
        }
    }

    #[tokio::test]
    async fn test_json_continue_false_stop_run() {
        let tmp = TempDir::new();
        let cmd = r#"printf '{"continue":false,"stopReason":"halt now"}'"#;
        let hooks = hooks_with("Stop", None, cmd, 10);
        let r = runner(hooks, tmp.path());
        let out = tokio::time::timeout(
            Duration::from_secs(10),
            r.run(HookEvent::Stop, "", json!({})),
        )
        .await
        .unwrap();
        assert!(out.stop_run);
        assert_eq!(out.stop_reason.as_deref(), Some("halt now"));
    }

    #[tokio::test]
    async fn test_json_decision_block() {
        let tmp = TempDir::new();
        let cmd = r#"printf '{"decision":"block","reason":"blocked by hook"}'"#;
        let hooks = hooks_with("PreToolUse", None, cmd, 10);
        let r = runner(hooks, tmp.path());
        let out = tokio::time::timeout(
            Duration::from_secs(10),
            r.run(HookEvent::PreToolUse, "Bash", json!({})),
        )
        .await
        .unwrap();
        assert!(out.blocked);
        assert_eq!(out.feedback.as_deref(), Some("blocked by hook"));
    }

    // Issue #414: a JSON decision block must not block events where
    // exit 2 deliberately does not block (PostToolUse already ran);
    // it downgrades to feedback instead.
    #[tokio::test]
    async fn issue_414_json_decision_block_posttooluse_is_feedback_only() {
        let tmp = TempDir::new();
        let cmd = r#"printf '{"decision":"block","reason":"lint failed"}'"#;
        let hooks = hooks_with("PostToolUse", None, cmd, 10);
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::PostToolUse,
            "Bash",
            json!({}),
        )
        .await;
        assert!(
            !out.blocked,
            "PostToolUse cannot block: the tool already ran"
        );
        assert_eq!(out.feedback.as_deref(), Some("lint failed"));
    }

    // Issue #414: the same decision block still blocks an event that
    // exit 2 can block.
    #[tokio::test]
    async fn issue_414_json_decision_block_pretooluse_still_blocks() {
        let tmp = TempDir::new();
        let cmd = r#"printf '{"decision":"block","reason":"not allowed"}'"#;
        let hooks = hooks_with("PreToolUse", None, cmd, 10);
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::PreToolUse,
            "Bash",
            json!({}),
        )
        .await;
        assert!(out.blocked);
        assert_eq!(out.feedback.as_deref(), Some("not allowed"));
    }

    // Issue #416: on timeout the whole hook process group must die, not
    // just the direct child. A grandchild that would write a marker
    // file after the timeout must never get to run.
    #[tokio::test]
    #[cfg(unix)]
    async fn issue_416_timeout_kills_grandchildren_too() {
        let tmp = TempDir::new();
        let marker = tmp.path().join("grandchild_alive");
        let cmd = format!("(sleep 6; echo alive > {}) & sleep 30", shell_path(&marker));
        let hooks = hooks_with("PostToolUse", None, &cmd, 1);
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::PostToolUse,
            "Bash",
            json!({}),
        )
        .await;
        assert!(out.failed, "hook should have timed out (failed=true)");
        // The grandchild would write the marker ~6s after start; the
        // timeout fired at ~1s, so waiting past 6s proves it died.
        // The wide margin matters: on a loaded CI runner the task
        // that runs the kill can be scheduled seconds late, and with
        // a 2s marker that delay alone let the grandchild write
        // first (main CI run 47567314407, macOS aarch64).
        tokio::time::sleep(Duration::from_secs(7)).await;
        assert!(
            !marker.exists(),
            "grandchild survived the timeout and wrote the marker"
        );
    }

    #[tokio::test]
    async fn test_json_additional_context() {
        let tmp = TempDir::new();
        let cmd = r#"printf '{"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":"project uses cargo"}}'"#;
        let hooks = hooks_with("SessionStart", None, cmd, 10);
        let r = runner(hooks, tmp.path());
        let out = tokio::time::timeout(
            Duration::from_secs(10),
            r.run(HookEvent::SessionStart, "startup", json!({})),
        )
        .await
        .unwrap();
        assert_eq!(out.feedback.as_deref(), Some("project uses cargo"));
    }

    #[tokio::test]
    async fn test_timeout_is_non_blocking() {
        let tmp = TempDir::new();
        let hooks = hooks_with("PreToolUse", None, "sleep 5", 1);
        let r = runner(hooks, tmp.path());
        let start = std::time::Instant::now();
        let out = tokio::time::timeout(
            Duration::from_secs(8),
            r.run(HookEvent::PreToolUse, "Bash", json!({})),
        )
        .await
        .unwrap();
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(!out.blocked);
        assert!(out.feedback.is_none());
    }

    // #396: a hook that never reads stdin must fail on the timeout
    // instead of hanging the turn forever. The payload is far larger
    // than the 64 KiB pipe buffer, so the stdin write can only finish
    // if the hook actually reads it; `sleep` never does.
    #[tokio::test]
    async fn test_stdin_write_timeout_when_hook_ignores_stdin() {
        let tmp = TempDir::new();
        let big = "x".repeat(200_000);
        let hooks = hooks_with("UserPromptSubmit", None, "sleep 30", 1);
        let r = runner(hooks, tmp.path());
        let start = std::time::Instant::now();
        let out = tokio::time::timeout(
            Duration::from_secs(10),
            r.run(HookEvent::UserPromptSubmit, "", json!({"prompt": big})),
        )
        .await
        .expect("hook run must return within the outer guard");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "hook run took {:?}: the stdin write is not covered by the timeout",
            start.elapsed()
        );
        assert!(!out.blocked);
        assert!(out.failed, "timed-out stdin write must be a hook failure");
    }

    #[tokio::test]
    async fn test_stdin_payload_contains_context() {
        let tmp = TempDir::new();
        let outfile = tmp.path().join("out.json");
        let cmd = format!("cat > {}", shell_path(&outfile));
        let hooks = hooks_with("UserPromptSubmit", None, &cmd, 10);
        let r = runner(hooks, tmp.path());
        let _ = tokio::time::timeout(
            Duration::from_secs(10),
            r.run(HookEvent::UserPromptSubmit, "", json!({"prompt": "hello"})),
        )
        .await
        .unwrap();

        let written = fs::read_to_string(&outfile).unwrap();
        let v: Value = serde_json::from_str(&written).unwrap();
        assert_eq!(v.get("prompt").and_then(|p| p.as_str()), Some("hello"));
        assert_eq!(v.get("session_id").and_then(|p| p.as_str()), Some("sess-1"));
        assert_eq!(
            v.get("hook_event_name").and_then(|p| p.as_str()),
            Some("UserPromptSubmit")
        );
        assert_eq!(
            v.get("permission_mode").and_then(|p| p.as_str()),
            Some("default")
        );
        assert!(v.get("cwd").is_some());
    }

    #[tokio::test]
    async fn test_env_zen_project_dir() {
        let tmp = TempDir::new();
        let outfile = tmp.path().join("env.txt");
        let cmd = format!("echo $ZEN_PROJECT_DIR > {}", shell_path(&outfile));
        let hooks = hooks_with("SessionStart", None, &cmd, 10);
        let r = runner(hooks, tmp.path());
        let _ = tokio::time::timeout(
            Duration::from_secs(10),
            r.run(HookEvent::SessionStart, "startup", json!({})),
        )
        .await
        .unwrap();
        let written = fs::read_to_string(&outfile).unwrap();
        assert!(
            written
                .trim()
                .contains(tmp.path().to_string_lossy().as_ref())
        );
    }

    #[tokio::test]
    async fn test_no_hooks_for_event() {
        let tmp = TempDir::new();
        let hooks = hooks_with("Stop", None, "echo x", 10);
        let r = runner(hooks, tmp.path());
        let out = tokio::time::timeout(
            Duration::from_secs(10),
            r.run(HookEvent::SessionEnd, "", json!({})),
        )
        .await
        .unwrap();
        assert_eq!(out, HookOutcome::default());
    }

    #[test]
    fn test_matches_target_variants() {
        assert!(matches_target(None, "Bash"));
        assert!(matches_target(Some(""), "Bash"));
        assert!(matches_target(Some("*"), "Bash"));
        assert!(matches_target(Some("Edit|Write"), "Write"));
        assert!(!matches_target(Some("Edit|Write"), "Bash"));
    }

    async fn run_ev(r: &CommandHooks, ev: HookEvent, target: &str, payload: Value) -> HookOutcome {
        tokio::time::timeout(Duration::from_secs(15), r.run(ev, target, payload))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn c3_1_args_exec_form_without_shell() {
        let tmp = TempDir::new();
        let hooks = json!({"SessionStart": [{"hooks": [
            {"type": "command", "command": "printf", "args": ["%s|", "a  b", "$HOME"]}
        ]}]});
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::SessionStart,
            "startup",
            json!({}),
        )
        .await;

        assert_eq!(out.feedback.as_deref(), Some("a  b|$HOME|"));
    }

    #[tokio::test]
    async fn c3_1_disabled_runs_nothing() {
        let tmp = TempDir::new();
        let marker = tmp.path().join("ran");
        let hooks = hooks_with(
            "PreToolUse",
            None,
            &format!("touch {}; exit 2", marker.display()),
            10,
        );
        let r = runner(hooks, tmp.path()).with_disabled(true);
        let out = run_ev(&r, HookEvent::PreToolUse, "Bash", json!({})).await;
        assert_eq!(out, HookOutcome::default());
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn c3_1_non_command_types_ignored_and_default_timeout() {
        let tmp = TempDir::new();
        let r = runner(
            json!({"Stop": [{"hooks": [
                {"type": "http", "url": "http://x"},
                {"type": "command", "command": "true"}
            ]}]}),
            tmp.path(),
        );
        let specs = r.matching_specs(HookEvent::Stop, "");
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].timeout_secs, 60);
        assert_eq!(specs[0].on_failure, OnFailure::Ignore);
    }

    // Issue #421: `timeout` accepts integer, float, and string forms
    // (`"30"`, `30.5`); unparseable values fall back to the 60s
    // default with a warning; values above the documented maximum are
    // clamped to it with a warning.
    #[test]
    fn issue_421_timeout_string_and_float_forms_parse() {
        assert_eq!(resolve_hook_timeout(Some(&json!("30"))).0, 30);
        assert_eq!(resolve_hook_timeout(Some(&json!("30.5"))).0, 30);
        assert_eq!(resolve_hook_timeout(Some(&json!(30.5))).0, 30);
        assert_eq!(resolve_hook_timeout(Some(&json!(30))).0, 30);
        assert_eq!(resolve_hook_timeout(Some(&json!(" 45 "))).0, 45);
    }

    #[test]
    fn issue_421_timeout_missing_defaults_silently() {
        let (secs, warning) = resolve_hook_timeout(None);
        assert_eq!(secs, 60);
        assert!(warning.is_none(), "a missing timeout is the normal default");
    }

    #[test]
    fn issue_421_timeout_unparseable_falls_back_with_warning() {
        for v in [
            json!("abc"),
            json!("30s"),
            json!(0),
            json!(-5),
            json!(0.5),
            json!(true),
            json!(null),
            json!({"x": 1}),
        ] {
            let (secs, warning) = resolve_hook_timeout(Some(&v));
            assert_eq!(secs, 60, "unparseable timeout {v} must fall back to 60s");
            assert!(warning.is_some(), "unparseable timeout {v} must warn");
        }
    }

    #[test]
    fn issue_421_timeout_above_max_is_clamped_with_warning() {
        let (secs, warning) = resolve_hook_timeout(Some(&json!(86400)));
        assert_eq!(secs, 300);
        assert!(warning.is_some(), "clamping to the maximum must warn");
        let (secs, warning) = resolve_hook_timeout(Some(&json!(300)));
        assert_eq!(secs, 300);
        assert!(warning.is_none(), "exactly the maximum needs no warning");
    }

    // Issue #421 (PR #612 mutants): very large finite values clamp to
    // 300s through both the integer and the float paths. Note the two
    // number-path mutants this does NOT kill, because they are
    // equivalent for every `Value::Number` serde_json can hold: the
    // `> 0` -> `< 0` flip on `as_u64` (an integer either survives the
    // f64 round-trip exactly or is above the 300s clamp either way),
    // and the `&&` -> `||` / `> 0.0` -> `>= 0.0` flips on the float
    // filter (serde_json rejects out-of-range numbers, so a parsed
    // number is always finite; a non-positive float truncates to 0 and
    // is discarded by the downstream `> 0` filter in both cases).
    #[test]
    fn issue_421_timeout_huge_values_clamp() {
        let (secs, warning) = resolve_hook_timeout(Some(&json!(1e30)));
        assert_eq!(secs, 300);
        assert!(warning.is_some(), "1e30s must warn about clamping");
        let (secs, warning) = resolve_hook_timeout(Some(&json!(18_446_744_073_709_551_615u64)));
        assert_eq!(secs, 300);
        assert!(
            warning.is_some(),
            "u64::MAX seconds must warn about clamping"
        );
    }

    // Issue #421 (PR #612 mutants): the string path parses with
    // `f64::from_str`, which accepts "inf"; and a string that parses
    // to zero (or below one second) must fall back, not resolve to 0s.
    // "inf" kills the `&&` -> `||` mutant on the string filter;
    // "0"/"0.5" kill the `> 0` -> `>= 0` mutant on the string filter.
    #[test]
    fn issue_421_timeout_string_inf_and_zero_fall_back() {
        for s in ["inf", "1e400", "0", "0.5", "0.9", "-0.0"] {
            let v = json!(s);
            let (secs, warning) = resolve_hook_timeout(Some(&v));
            assert_eq!(secs, 60, "string timeout {s:?} must fall back to 60s");
            assert!(
                warning.is_some(),
                "string timeout {s:?} must warn, got {warning:?}"
            );
        }
    }

    // Issue #421: string forms honour the same 300s clamp boundary as
    // numbers (just above the maximum clamps, just below it does not).
    #[test]
    fn issue_421_timeout_string_clamp_boundary() {
        let (secs, warning) = resolve_hook_timeout(Some(&json!("301")));
        assert_eq!(secs, 300);
        assert!(warning.is_some(), "301s must warn about clamping");
        let (secs, warning) = resolve_hook_timeout(Some(&json!("300.9")));
        assert_eq!(secs, 300);
        assert!(
            warning.is_none(),
            "300.9s truncates to 300s with no warning"
        );
    }

    #[tokio::test]
    async fn issue_421_timeout_string_form_reaches_the_spec() {
        let tmp = TempDir::new();
        let r = runner(
            json!({"Stop": [{"hooks": [
                {"type": "command", "command": "true", "timeout": "30"},
                {"type": "command", "command": "false", "timeout": 86400}
            ]}]}),
            tmp.path(),
        );
        let specs = r.matching_specs(HookEvent::Stop, "");
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].timeout_secs, 30);
        assert_eq!(specs[1].timeout_secs, 300);
    }

    #[tokio::test]
    async fn c3_14_settings_env_exported() {
        let tmp = TempDir::new();
        let outfile = tmp.path().join("env.txt");
        let hooks = hooks_with(
            "SessionStart",
            None,
            &format!("echo \"$FOO:$ZEN_PROJECT_DIR\" > {}", shell_path(&outfile)),
            10,
        );
        let env = HashMap::from([("FOO".to_string(), "bar".to_string())]);
        let r = runner(hooks, tmp.path()).with_env(env);
        run_ev(&r, HookEvent::SessionStart, "startup", json!({})).await;
        let written = fs::read_to_string(&outfile).unwrap();
        assert_eq!(written.trim(), format!("bar:{}", tmp.path().display()));
    }

    #[test]
    fn c3_3_matcher_semantics() {
        assert!(matches_target(Some("Edit,Write"), "Write"));
        assert!(matches_target(Some("Edit | Write"), "Edit"));
        assert!(!matches_target(Some("Bash"), "BashOutput"));
        assert!(!matches_target(Some("Edit|Write"), "WriteFile"));

        assert!(matches_target(Some("mcp__.*"), "mcp__srv__tool"));
        assert!(matches_target(Some("Notebook.*"), "NotebookEdit"));
        assert!(matches_target(Some("^Web"), "WebFetch"));
        assert!(!matches_target(Some("^Web"), "MyWeb"));

        assert!(!matches_target(Some("(unclosed"), "(unclosed"));
    }

    #[tokio::test]
    async fn c3_5_exit2_posttooluse_feeds_model_without_block() {
        let tmp = TempDir::new();
        let hooks = hooks_with("PostToolUse", None, "echo 'lint failed' >&2; exit 2", 10);
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::PostToolUse,
            "Edit",
            json!({}),
        )
        .await;
        assert!(!out.blocked);
        assert_eq!(out.feedback.as_deref(), Some("lint failed"));
    }

    #[tokio::test]
    async fn c3_5_exit2_non_blockable_event_is_plain_error() {
        let tmp = TempDir::new();
        let hooks = hooks_with("SessionEnd", None, "echo 'meh' >&2; exit 2", 10);
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::SessionEnd,
            "",
            json!({}),
        )
        .await;
        // A plain error: nothing is blocked and no feedback reaches the
        // model, but the outcome records the failure (used by
        // WorktreeRemove to decide whether the removal failed).
        assert!(!out.blocked);
        assert!(out.feedback.is_none());
        assert!(out.failed);
    }

    #[tokio::test]
    async fn c3_5_exit2_blocks_stop_and_precompact() {
        let tmp = TempDir::new();
        for ev in ["Stop", "SubagentStop", "PreCompact", "UserPromptSubmit"] {
            let hooks = hooks_with(ev, None, "echo 'keep going' >&2; exit 2", 10);
            let event = match ev {
                "Stop" => HookEvent::Stop,
                "SubagentStop" => HookEvent::SubagentStop,
                "PreCompact" => HookEvent::PreCompact,
                _ => HookEvent::UserPromptSubmit,
            };
            let out = run_ev(&runner(hooks, tmp.path()), event, "", json!({})).await;
            assert!(out.blocked, "{ev} should block");
            assert_eq!(out.feedback.as_deref(), Some("keep going"));
        }
    }

    #[tokio::test]
    async fn c3_5_non_object_json_stdout_is_plain_text() {
        let tmp = TempDir::new();
        let hooks = hooks_with("UserPromptSubmit", None, "echo '[1,2]'", 10);
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::UserPromptSubmit,
            "",
            json!({}),
        )
        .await;
        assert_eq!(out.feedback.as_deref(), Some("[1,2]"));
    }

    #[tokio::test]
    async fn c3_6_system_message_and_suppress_output() {
        let tmp = TempDir::new();
        let cmd = r#"printf '{"systemMessage":"careful","suppressOutput":true}'"#;
        let hooks = hooks_with("PostToolUse", None, cmd, 10);
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::PostToolUse,
            "Bash",
            json!({}),
        )
        .await;
        assert_eq!(out.system_message.as_deref(), Some("careful"));
        assert!(!out.blocked);
        assert!(out.feedback.is_none());
    }

    // Issue #413: a hook's `systemMessage` must be capped at
    // HOOK_OUTPUT_LIMIT chars like feedback, per docs/hooks.md.
    #[tokio::test]
    async fn issue_413_system_message_is_capped() {
        let tmp = TempDir::new();
        let cmd = r#"printf '{"systemMessage":"'; printf 'x%.0s' $(seq 1 15000); printf '"}'"#;
        let hooks = hooks_with("PostToolUse", None, cmd, 10);
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::PostToolUse,
            "Bash",
            json!({}),
        )
        .await;
        let sm = out.system_message.expect("systemMessage should be present");
        assert!(
            sm.chars().count() <= HOOK_OUTPUT_LIMIT + 100,
            "systemMessage was {} chars, must be capped at {}",
            sm.chars().count(),
            HOOK_OUTPUT_LIMIT
        );
        assert!(
            sm.contains("truncated"),
            "capped message must note truncation"
        );
    }

    // Issue #413: the concatenated system message from several hooks
    // must be capped too, not just each part.
    #[tokio::test]
    async fn issue_413_joined_system_messages_are_capped() {
        let tmp = TempDir::new();
        let cmd_x = r#"printf '{"systemMessage":"'; printf 'x%.0s' $(seq 1 6000); printf '"}'"#;
        let cmd_y = r#"printf '{"systemMessage":"'; printf 'y%.0s' $(seq 1 6000); printf '"}'"#;
        let hooks = json!({"PostToolUse": [{"hooks": [
            {"type": "command", "command": cmd_x, "timeout": 10},
            {"type": "command", "command": cmd_y, "timeout": 10}
        ]}]});
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::PostToolUse,
            "Bash",
            json!({}),
        )
        .await;
        let sm = out.system_message.expect("systemMessage should be present");
        assert!(
            sm.chars().count() <= HOOK_OUTPUT_LIMIT + 100,
            "joined systemMessage was {} chars, must be capped at {}",
            sm.chars().count(),
            HOOK_OUTPUT_LIMIT
        );
        assert!(
            sm.contains("truncated"),
            "capped message must note truncation"
        );
    }

    #[tokio::test]
    async fn c3_7_updated_input_and_deny_reason() {
        let tmp = TempDir::new();
        let cmd = r#"printf '{"hookSpecificOutput":{"permissionDecision":"allow","updatedInput":{"command":"ls -la"}}}'"#;
        let hooks = hooks_with("PreToolUse", Some("Bash"), cmd, 10);
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::PreToolUse,
            "Bash",
            json!({}),
        )
        .await;
        assert_eq!(out.permission_override, Some(PermissionDecision::Allow));
        assert_eq!(out.updated_input, Some(json!({"command": "ls -la"})));

        let cmd = r#"printf '{"hookSpecificOutput":{"permissionDecision":"deny"}}'"#;
        let hooks = hooks_with("PreToolUse", None, cmd, 10);
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::PreToolUse,
            "Bash",
            json!({}),
        )
        .await;
        assert_eq!(
            out.permission_override,
            Some(PermissionDecision::Deny("Denied by PreToolUse hook".into()))
        );
    }

    #[tokio::test]
    async fn c3_7_updated_input_ignored_outside_pretooluse() {
        let tmp = TempDir::new();
        let cmd = r#"printf '{"hookSpecificOutput":{"updatedInput":{"x":1},"permissionDecision":"deny"}}'"#;
        let hooks = hooks_with("PostToolUse", None, cmd, 10);
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::PostToolUse,
            "Bash",
            json!({}),
        )
        .await;
        assert!(out.updated_input.is_none());
        assert!(out.permission_override.is_none());
    }

    #[tokio::test]
    async fn c3_8_updated_tool_output_and_context() {
        let tmp = TempDir::new();
        let cmd = r#"printf '{"decision":"block","reason":"tests fail","hookSpecificOutput":{"updatedToolOutput":"[redacted]","additionalContext":"see CI"}}'"#;
        let hooks = hooks_with("PostToolUse", None, cmd, 10);
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::PostToolUse,
            "Bash",
            json!({}),
        )
        .await;
        assert_eq!(out.updated_output.as_deref(), Some("[redacted]"));
        assert_eq!(out.feedback.as_deref(), Some("tests fail\nsee CI"));
    }

    #[tokio::test]
    async fn c3_9_stop_block_and_additional_context_continue() {
        let tmp = TempDir::new();
        let cmd = r#"printf '{"decision":"block","reason":"run the tests first"}'"#;
        let out = run_ev(
            &runner(hooks_with("Stop", None, cmd, 10), tmp.path()),
            HookEvent::Stop,
            "",
            json!({}),
        )
        .await;
        assert!(out.blocked);
        assert_eq!(out.feedback.as_deref(), Some("run the tests first"));

        let cmd = r#"printf '{"hookSpecificOutput":{"additionalContext":"also update docs"}}'"#;
        let out = run_ev(
            &runner(hooks_with("SubagentStop", None, cmd, 10), tmp.path()),
            HookEvent::SubagentStop,
            "",
            json!({}),
        )
        .await;
        assert!(out.blocked);
        assert_eq!(out.feedback.as_deref(), Some("also update docs"));
    }

    #[tokio::test]
    async fn c3_10_user_prompt_submit_block_and_context() {
        let tmp = TempDir::new();
        let cmd = r#"printf '{"decision":"block","reason":"no secrets"}'"#;
        let out = run_ev(
            &runner(hooks_with("UserPromptSubmit", None, cmd, 10), tmp.path()),
            HookEvent::UserPromptSubmit,
            "",
            json!({}),
        )
        .await;
        assert!(out.blocked);
        assert_eq!(out.feedback.as_deref(), Some("no secrets"));

        let cmd = r#"printf '{"hookSpecificOutput":{"additionalContext":"today is Thursday"}}'"#;
        let out = run_ev(
            &runner(hooks_with("UserPromptSubmit", None, cmd, 10), tmp.path()),
            HookEvent::UserPromptSubmit,
            "",
            json!({}),
        )
        .await;
        assert!(!out.blocked);
        assert_eq!(out.feedback.as_deref(), Some("today is Thursday"));
    }

    #[tokio::test]
    async fn c3_12_timeout_discards_output_and_on_failure_block() {
        let tmp = TempDir::new();
        let hooks = hooks_with(
            "PreToolUse",
            None,
            "echo early; echo bad >&2; sleep 5; exit 2",
            1,
        );
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::PreToolUse,
            "Bash",
            json!({}),
        )
        .await;
        // A timeout discards the output and never blocks, but the
        // failure is recorded on the outcome.
        assert!(!out.blocked);
        assert!(out.feedback.is_none());
        assert!(out.failed);

        let hooks = json!({"PreToolUse": [{"hooks": [
            {"type": "command", "command": "sleep 5", "timeout": 1, "onFailure": "block"}
        ]}]});
        let start = std::time::Instant::now();
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::PreToolUse,
            "Bash",
            json!({}),
        )
        .await;
        assert!(start.elapsed() < Duration::from_secs(4));
        assert!(out.blocked);
        assert!(out.feedback.unwrap().contains("timed out"));
    }

    #[tokio::test]
    async fn c3_13_output_capped() {
        let tmp = TempDir::new();
        let hooks = hooks_with(
            "UserPromptSubmit",
            None,
            "head -c 25000 /dev/zero | tr '\\0' 'x'",
            10,
        );
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::UserPromptSubmit,
            "",
            json!({}),
        )
        .await;
        let fb = out.feedback.unwrap();
        assert!(fb.starts_with(&"x".repeat(HOOK_OUTPUT_LIMIT)));
        assert!(!fb.contains(&"x".repeat(HOOK_OUTPUT_LIMIT + 1)));
        assert!(fb.contains("truncated"));
    }

    #[test]
    fn c3_13_cap_is_char_safe() {
        let s = "é".repeat(HOOK_OUTPUT_LIMIT + 5);
        let capped = cap_output(&s, false);
        assert!(capped.starts_with(&"é".repeat(HOOK_OUTPUT_LIMIT)));
        assert!(capped.contains("truncated"));
        assert!(!capped.contains("at least"));
        // The reader already cut the stream (#391): the note must say the
        // buffered count is only a lower bound on the true total.
        let capped_cut = cap_output(&s, true);
        assert!(capped_cut.contains("at least"));
    }

    // #391: a hook that streams output forever must not grow the parent's
    // memory without bound. Before the fix `run_one` used
    // `wait_with_output`, so a flooding hook ran until its timeout; these
    // tests fail on the old code because the run takes the whole timeout.
    // The producers below are bash `echo` loops on purpose: `yes` would
    // buffer gigabytes in the 10s pre-fix window, these stay in the tens
    // of MB while still hitting the cap instantly after the fix.
    #[tokio::test]
    async fn c391_stdout_flood_is_bounded() {
        let tmp = TempDir::new();
        let hooks = hooks_with(
            "UserPromptSubmit",
            None,
            "while true; do echo 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx'; done",
            10,
        );
        let start = std::time::Instant::now();
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::UserPromptSubmit,
            "",
            json!({}),
        )
        .await;
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "flooding hook took {:?}, expected it to be killed once the output cap is hit",
            start.elapsed()
        );
        assert!(out.failed);
    }

    #[tokio::test]
    async fn c391_stderr_flood_is_bounded() {
        let tmp = TempDir::new();
        let hooks = hooks_with(
            "UserPromptSubmit",
            None,
            "while true; do echo 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx' >&2; done",
            10,
        );
        let start = std::time::Instant::now();
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::UserPromptSubmit,
            "",
            json!({}),
        )
        .await;
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "flooding hook took {:?}, expected it to be killed once the output cap is hit",
            start.elapsed()
        );
        assert!(out.failed);
    }

    #[tokio::test]
    async fn c391_both_streams_flood_is_bounded() {
        let tmp = TempDir::new();
        let hooks = hooks_with(
            "UserPromptSubmit",
            None,
            "while true; do echo 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx'; echo 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx' >&2; done",
            10,
        );
        let start = std::time::Instant::now();
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::UserPromptSubmit,
            "",
            json!({}),
        )
        .await;
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "flooding hook took {:?}, expected it to be killed once the output cap is hit",
            start.elapsed()
        );
        assert!(out.failed);
    }

    #[tokio::test]
    async fn parallel_run_and_dedupe() {
        let tmp = TempDir::new();
        let log = tmp.path().join("log");
        let dup = format!("sleep 2; echo x >> {}", shell_path(&log));
        let hooks = json!({"PreToolUse": [
            {"matcher": "Bash", "hooks": [{"type": "command", "command": dup}, {"type": "command", "command": "sleep 2"}]},
            {"matcher": "*", "hooks": [{"type": "command", "command": dup}]}
        ]});
        let r = runner(hooks, tmp.path());
        assert_eq!(r.matching_specs(HookEvent::PreToolUse, "Bash").len(), 2);
        let start = std::time::Instant::now();
        run_ev(&r, HookEvent::PreToolUse, "Bash", json!({})).await;
        // Parallel takes ~2s, sequential ~4s; 3.5s sits between them with
        // margin on both sides even on a loaded Windows runner, where
        // 1s sleeps with a 1.9s bound used to flake.
        assert!(
            start.elapsed() < Duration::from_millis(3500),
            "hooks should run concurrently"
        );
        assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 1);
    }

    // Issue #393: specs for the same command that differ in timeout or
    // on_failure are different hooks and must both survive dedupe; only
    // exact duplicates are dropped.
    #[test]
    fn issue_393_dedupe_keeps_specs_differing_in_timeout_or_on_failure() {
        let tmp = TempDir::new();
        let hooks = json!({"PreToolUse": [
            {"matcher": "Bash", "hooks": [
                {"type": "command", "command": "true", "timeout": 30, "onFailure": "block"},
                {"type": "command", "command": "true", "timeout": 60, "onFailure": "ignore"},
            ]},
            {"matcher": "Bash", "hooks": [
                {"type": "command", "command": "true", "timeout": 30, "onFailure": "block"},
            ]},
        ]});
        let r = runner(hooks, tmp.path());
        let specs = r.matching_specs(HookEvent::PreToolUse, "Bash");
        assert_eq!(specs.len(), 2);
        assert!(
            specs
                .iter()
                .any(|s| s.timeout_secs == 30 && s.on_failure == OnFailure::Block),
            "the block-on-failure spec must survive dedupe"
        );
        assert!(
            specs
                .iter()
                .any(|s| s.timeout_secs == 60 && s.on_failure == OnFailure::Ignore),
            "the differing-timeout spec must survive dedupe"
        );
    }

    // Issue #393: the exact reported harm - a block-on-failure hook listed
    // after an ignore twin for the same command must still block the event.
    // on_failure only bites on spawn failure / timeout (exit codes go through
    // interpret_output, which blocks on exit 2 regardless), so the twins
    // sleep past a 1s timeout instead of exiting 2.
    #[tokio::test]
    async fn issue_393_block_hook_survives_when_ignore_twin_exists() {
        let tmp = TempDir::new();
        let hooks = json!({"PreToolUse": [
            {"matcher": "Bash", "hooks": [
                {"type": "command", "command": "sleep 5", "timeout": 1, "onFailure": "ignore"},
            ]},
            {"matcher": "Bash", "hooks": [
                {"type": "command", "command": "sleep 5", "timeout": 1, "onFailure": "block"},
            ]},
        ]});
        let r = runner(hooks, tmp.path());
        let out = run_ev(&r, HookEvent::PreToolUse, "Bash", json!({})).await;
        assert!(out.blocked, "the block-on-failure hook must not vanish");
    }

    #[tokio::test]
    async fn combine_precedence_and_fields() {
        let tmp = TempDir::new();
        let hooks = json!({"PreToolUse": [{"hooks": [
            {"type": "command", "command": r#"printf '{"hookSpecificOutput":{"permissionDecision":"allow","updatedInput":{"a":1}},"systemMessage":"one"}'"#},
            {"type": "command", "command": r#"printf '{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"policy"},"systemMessage":"two"}'"#},
            {"type": "command", "command": r#"printf '{"hookSpecificOutput":{"permissionDecision":"ask","updatedInput":{"a":2}}}'"#}
        ]}]});
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::PreToolUse,
            "Bash",
            json!({}),
        )
        .await;
        assert_eq!(
            out.permission_override,
            Some(PermissionDecision::Deny("policy".into()))
        );
        assert_eq!(out.updated_input, Some(json!({"a": 1})));
        assert_eq!(out.system_message.as_deref(), Some("one\ntwo"));
    }

    #[tokio::test]
    async fn c3_4_tool_event_payload_passthrough() {
        let tmp = TempDir::new();
        let outfile = tmp.path().join("in.json");
        let hooks = hooks_with(
            "PostToolUse",
            Some("Bash"),
            &format!("cat > {}", shell_path(&outfile)),
            10,
        );
        run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::PostToolUse,
            "Bash",
            json!({"tool_name": "Bash", "tool_input": {"command": "ls"}, "tool_use_id": "t1", "tool_response": "ok"}),
        )
        .await;
        let v: Value = serde_json::from_str(&fs::read_to_string(&outfile).unwrap()).unwrap();
        assert_eq!(v["tool_name"], "Bash");
        assert_eq!(v["tool_input"]["command"], "ls");
        assert_eq!(v["tool_use_id"], "t1");
        assert_eq!(v["tool_response"], "ok");
        assert_eq!(v["hook_event_name"], "PostToolUse");
        assert_eq!(v["transcript_path"], "/tmp/transcript.jsonl");
    }

    #[tokio::test]
    async fn payload_schema_five_events() {
        let tmp = TempDir::new();
        let cases: Vec<(HookEvent, &str, Value, Vec<&str>)> = vec![
            (
                HookEvent::PreToolUse,
                "Bash",
                json!({"tool_name": "Bash", "tool_input": {"command": "ls"}, "tool_use_id": "t1"}),
                vec!["tool_name", "tool_input", "tool_use_id"],
            ),
            (
                HookEvent::PostToolUse,
                "Bash",
                json!({"tool_name": "Bash", "tool_input": {"command": "ls"}, "tool_use_id": "t1", "tool_response": "ok"}),
                vec!["tool_name", "tool_input", "tool_use_id", "tool_response"],
            ),
            (
                HookEvent::UserPromptSubmit,
                "",
                json!({"prompt": "hi"}),
                vec!["prompt"],
            ),
            (
                HookEvent::Stop,
                "",
                json!({"stop_hook_active": false, "last_assistant_message": "done"}),
                vec!["stop_hook_active", "last_assistant_message"],
            ),
            (
                HookEvent::PreCompact,
                "auto",
                json!({"trigger": "auto", "custom_instructions": "", "pre_tokens": 123}),
                vec!["trigger", "custom_instructions", "pre_tokens"],
            ),
        ];
        for (event, target, payload, specific) in cases {
            let outfile = tmp.path().join(format!("{}.json", event.as_str()));
            let hooks = hooks_with(
                event.as_str(),
                None,
                &format!("cat > {}", shell_path(&outfile)),
                10,
            );
            run_ev(&runner(hooks, tmp.path()), event, target, payload).await;
            let v: Value = serde_json::from_str(&fs::read_to_string(&outfile).unwrap()).unwrap();

            assert!(
                v.get("session_id").and_then(|s| s.as_str()).is_some(),
                "{event:?} session_id"
            );
            assert!(
                v.get("transcript_path").and_then(|s| s.as_str()).is_some(),
                "{event:?} transcript_path"
            );
            assert!(
                v.get("cwd").and_then(|s| s.as_str()).is_some(),
                "{event:?} cwd"
            );
            assert_eq!(
                v.get("hook_event_name").and_then(|s| s.as_str()),
                Some(event.as_str()),
                "{event:?} hook_event_name"
            );
            assert!(
                v.get("permission_mode").and_then(|s| s.as_str()).is_some(),
                "{event:?} permission_mode"
            );

            for field in specific {
                assert!(v.get(field).is_some(), "{event:?} missing field {field}");
            }
        }
    }

    #[tokio::test]
    async fn wave1_event_field_present_in_stdin() {
        let tmp = TempDir::new();
        let outfile = tmp.path().join("ev.json");
        let hooks = hooks_with("Stop", None, &format!("cat > {}", shell_path(&outfile)), 10);
        run_ev(&runner(hooks, tmp.path()), HookEvent::Stop, "", json!({})).await;
        let v: Value = serde_json::from_str(&fs::read_to_string(&outfile).unwrap()).unwrap();
        assert_eq!(v["event"], "Stop");
        assert_eq!(v["hook_event_name"], "Stop");
    }

    #[tokio::test]
    async fn wave1_exit2_blocks_new_blocking_events() {
        let tmp = TempDir::new();
        for ev in [
            HookEvent::UserPromptExpansion,
            HookEvent::TaskCreated,
            HookEvent::TaskCompleted,
            HookEvent::ConfigChange,
            HookEvent::PreModelSwitch,
            HookEvent::PermissionRequest,
            HookEvent::WorktreeCreate,
        ] {
            let hooks = hooks_with(ev.as_str(), None, "echo 'no' >&2; exit 2", 10);
            let out = run_ev(&runner(hooks, tmp.path()), ev, "", json!({})).await;
            assert!(out.blocked, "{ev:?} exit 2 should block");
            assert_eq!(out.feedback.as_deref(), Some("no"));
        }
    }

    #[tokio::test]
    async fn wave1_exit2_does_not_block_observational_events() {
        let tmp = TempDir::new();
        for ev in [
            HookEvent::SessionStart,
            HookEvent::SessionEnd,
            HookEvent::StopFailure,
            HookEvent::MessageDisplay,
            HookEvent::Notification,
            HookEvent::CwdChanged,
            HookEvent::DirectoryAdded,
            HookEvent::FileChanged,
            HookEvent::InstructionsLoaded,
            HookEvent::PostCompact,
            HookEvent::PostModelSwitch,
            HookEvent::SubagentStart,
            HookEvent::WorktreeRemove,
            HookEvent::TeammateIdle,
            HookEvent::Elicitation,
            HookEvent::ElicitationResult,
        ] {
            let hooks = hooks_with(ev.as_str(), None, "echo 'meh' >&2; exit 2", 10);
            let out = run_ev(&runner(hooks, tmp.path()), ev, "", json!({})).await;
            // Not a block and no feedback, but the failure is recorded.
            assert!(!out.blocked, "{ev:?} exit 2 must not block");
            assert!(out.feedback.is_none(), "{ev:?}");
            assert!(out.failed, "{ev:?} exit 2 is a hook failure");
        }
    }

    #[tokio::test]
    async fn wave1_message_display_plain_stdout_is_replacement() {
        let tmp = TempDir::new();
        let hooks = hooks_with("MessageDisplay", None, "printf 'REDACTED\\n'", 10);
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::MessageDisplay,
            "",
            json!({"delta": "secret"}),
        )
        .await;
        assert_eq!(out.display_replacement.as_deref(), Some("REDACTED"));
        assert!(!out.blocked);
    }

    #[tokio::test]
    async fn wave1_worktree_create_last_stdout_line_is_path() {
        let tmp = TempDir::new();
        let hooks = hooks_with(
            "WorktreeCreate",
            None,
            "echo setting up; echo /tmp/wt-x",
            10,
        );
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::WorktreeCreate,
            "",
            json!({"name": "wt-x"}),
        )
        .await;
        assert_eq!(out.worktree_path.as_deref(), Some("/tmp/wt-x"));

        let cmd = r#"printf '{"hookSpecificOutput":{"worktreePath":"/tmp/wt-json"}}'"#;
        let hooks = hooks_with("WorktreeCreate", None, cmd, 10);
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::WorktreeCreate,
            "",
            json!({"name": "wt-x"}),
        )
        .await;
        assert_eq!(out.worktree_path.as_deref(), Some("/tmp/wt-json"));
    }

    #[tokio::test]
    async fn wave1_watch_paths_from_cwd_changed() {
        let tmp = TempDir::new();
        let cmd = r#"printf '{"watchPaths":["/tmp/a.env","/tmp/b.env"]}'"#;
        let hooks = hooks_with("CwdChanged", None, cmd, 10);
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::CwdChanged,
            "",
            json!({"old_cwd": "/a", "new_cwd": "/b"}),
        )
        .await;
        assert_eq!(
            out.watch_paths,
            Some(vec!["/tmp/a.env".to_string(), "/tmp/b.env".to_string()])
        );
    }

    #[test]
    fn watch_paths_from_hook_specific_output() {
        // Issue #394: docs/hooks.md shows `watchPaths` inside
        // `hookSpecificOutput`, but the parser only read the JSON top
        // level, so the documented form was silently ignored.
        let cases: &[(HookEvent, Value, Option<Vec<&str>>)] = &[
            (
                HookEvent::CwdChanged,
                json!({"hookSpecificOutput": {"watchPaths": ["src/", "docs/"]}}),
                Some(vec!["src/", "docs/"]),
            ),
            (
                HookEvent::FileChanged,
                json!({"hookSpecificOutput": {"watchPaths": ["src/"]}}),
                Some(vec!["src/"]),
            ),
            // Other events must NOT pick up a watch list.
            (
                HookEvent::PreToolUse,
                json!({"hookSpecificOutput": {"watchPaths": ["src/"]}}),
                None,
            ),
            // Top-level form still works (backwards compatibility).
            (
                HookEvent::CwdChanged,
                json!({"watchPaths": ["legacy/"]}),
                Some(vec!["legacy/"]),
            ),
            // When both are present, the canonical
            // `hookSpecificOutput` form wins.
            (
                HookEvent::CwdChanged,
                json!({"watchPaths": ["legacy/"], "hookSpecificOutput": {"watchPaths": ["src/"]}}),
                Some(vec!["src/"]),
            ),
        ];
        for (event, obj, expected) in cases {
            let out = interpret_json_stdout(&json_obj(obj.clone()), *event);
            assert_eq!(
                out.watch_paths,
                expected
                    .as_ref()
                    .map(|paths| paths.iter().map(|p| p.to_string()).collect()),
                "event: {event:?}, obj: {obj}"
            );
        }
    }

    #[tokio::test]
    async fn wave1_permission_denied_retry_flag() {
        let tmp = TempDir::new();
        let cmd = r#"printf '{"hookSpecificOutput":{"retry":true}}'"#;
        let hooks = hooks_with("PermissionDenied", None, cmd, 10);
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::PermissionDenied,
            "Bash",
            json!({}),
        )
        .await;
        assert!(out.allow_retry);
    }

    #[tokio::test]
    async fn wave1_pre_model_switch_permission_decision() {
        let tmp = TempDir::new();
        let cmd = r#"printf '{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"too pricey"}}'"#;
        let hooks = hooks_with("PreModelSwitch", None, cmd, 10);
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::PreModelSwitch,
            "opus",
            json!({}),
        )
        .await;
        assert_eq!(
            out.permission_override,
            Some(PermissionDecision::Deny("too pricey".into()))
        );
        // PreModelSwitch never accepts updatedInput.
        assert!(out.updated_input.is_none());
    }

    fn json_obj(value: Value) -> serde_json::Map<String, Value> {
        match value {
            Value::Object(map) => map,
            other => panic!("expected a JSON object, got {other:?}"),
        }
    }

    #[test]
    fn interpret_json_stdout_message_display_only_on_message_display() {
        // Pins the `==` at hooks.rs:670: every case carries a
        // display-text key, so flipping `==` to `!=` either drops the
        // replacement for MessageDisplay or adds one for every other
        // event, and the test fails either way.
        let cases: &[(HookEvent, Value, Option<&str>)] = &[
            (
                HookEvent::MessageDisplay,
                json!({"displayText": "hello"}),
                Some("hello"),
            ),
            (
                HookEvent::MessageDisplay,
                json!({"replacement": "second"}),
                Some("second"),
            ),
            (
                HookEvent::MessageDisplay,
                json!({"displayReplacement": "third"}),
                Some("third"),
            ),
            // First matching key wins.
            (
                HookEvent::MessageDisplay,
                json!({"displayText": "first", "replacement": "second"}),
                Some("first"),
            ),
            // The same payload on other events must NOT produce a
            // replacement.
            (HookEvent::PreToolUse, json!({"displayText": "hello"}), None),
            (HookEvent::Stop, json!({"displayText": "hello"}), None),
            (
                HookEvent::SessionStart,
                json!({"replacement": "hello"}),
                None,
            ),
            (
                HookEvent::UserPromptSubmit,
                json!({"displayReplacement": "hello"}),
                None,
            ),
        ];
        for (event, obj, expected) in cases {
            let out = interpret_json_stdout(&json_obj(obj.clone()), *event);
            assert_eq!(
                out.display_replacement.as_deref(),
                *expected,
                "event: {event:?}, obj: {obj}"
            );
        }
    }

    #[test]
    fn interpret_json_stdout_permission_denied_retry_needs_both_operands() {
        // Pins the `&&` at hooks.rs:726: each case satisfies exactly
        // one operand of the `event == PermissionDenied &&
        // retry == Some(true)` conjunction (or neither), so replacing
        // `&&` with `||` sets allow_retry on a case where it must stay
        // false. The both-true case pins the positive direction.
        let cases: &[(HookEvent, Value, bool)] = &[
            // Both operands true: retry allowed.
            (
                HookEvent::PermissionDenied,
                json!({"hookSpecificOutput": {"retry": true}}),
                true,
            ),
            // Event matches but retry is false: must NOT allow retry.
            (
                HookEvent::PermissionDenied,
                json!({"hookSpecificOutput": {"retry": false}}),
                false,
            ),
            // Event matches but retry is absent: must NOT allow retry.
            (
                HookEvent::PermissionDenied,
                json!({"hookSpecificOutput": {}}),
                false,
            ),
            // Event matches but retry is not a bool: must NOT allow retry.
            (
                HookEvent::PermissionDenied,
                json!({"hookSpecificOutput": {"retry": "yes"}}),
                false,
            ),
            // Retry is true but the event is not PermissionDenied.
            (
                HookEvent::PreToolUse,
                json!({"hookSpecificOutput": {"retry": true}}),
                false,
            ),
            (
                HookEvent::Stop,
                json!({"hookSpecificOutput": {"retry": true}}),
                false,
            ),
            // Neither operand true.
            (
                HookEvent::PreToolUse,
                json!({"hookSpecificOutput": {"retry": false}}),
                false,
            ),
        ];
        for (event, obj, expected) in cases {
            let out = interpret_json_stdout(&json_obj(obj.clone()), *event);
            assert_eq!(out.allow_retry, *expected, "event: {event:?}, obj: {obj}");
        }
    }

    #[tokio::test]
    async fn test_hook_child_does_not_inherit_provider_routed_keys() {
        // Issue #390: on the provider-routed path ResolvedConfig.api_key_env
        // stays None, so the hook child must still not see provider keys.
        // The keys arrive here through the explicit env map (the same
        // env_remove applies to keys inherited from the parent process).
        let tmp = TempDir::new();
        let hooks = hooks_with(
            "UserPromptSubmit",
            None,
            "printenv GROQ_API_KEY; printenv ANTHROPIC_API_KEY; printenv DEEPSEEK_API_KEY; printenv CLOUDFLARE_API_TOKEN; printenv ZEN_HOOK_MARKER",
            10,
        );
        let mut env = HashMap::new();
        env.insert("GROQ_API_KEY".to_string(), "sk-live-groq".to_string());
        env.insert(
            "ANTHROPIC_API_KEY".to_string(),
            "sk-live-anthropic".to_string(),
        );
        env.insert(
            "DEEPSEEK_API_KEY".to_string(),
            "sk-live-deepseek".to_string(),
        );
        env.insert(
            "CLOUDFLARE_API_TOKEN".to_string(),
            "sk-live-cloudflare".to_string(),
        );
        env.insert("ZEN_HOOK_MARKER".to_string(), "visible".to_string());
        // api_key_env stays None: the provider-routed case from #390.
        let r = runner(hooks, tmp.path()).with_env(env);
        let out = run_ev(&r, HookEvent::UserPromptSubmit, "", json!({"prompt": "hi"})).await;
        assert!(!out.blocked);
        let feedback = out.feedback.as_deref().unwrap_or("");
        assert!(
            !feedback.contains("sk-live-"),
            "hook child saw a provider key: {feedback}"
        );
        assert!(
            feedback.contains("visible"),
            "hook child lost its normal env: {feedback}"
        );
    }
    // #391 mutant kills: the byte-cap arithmetic at hooks.rs:20 and the
    // probe logic in `read_capped` (hooks.rs:482/484). Each test pins an
    // exact boundary so a one-operator mutation changes an observed
    // length or flag:
    // - exactly HOOK_OUTPUT_CAP_BYTES bytes: kept whole, not truncated.
    //   Kills `*` -> `+` at 20:56 (cap 10_005), `+` -> `-`/`*` at 20:60
    //   (cap 39_999/40_000), `+` -> `-` at 482:64 (take 40_000), and
    //   `>` -> `>=`/`==` at 484:28 (40_001 reported truncated).
    // - one byte over the cap: kept at exactly the cap, truncated.
    //   Kills `+` -> `*` at 482:64 (take 40_001 reads only the cap, so
    //   the extra byte is never seen) and `>` -> `==`/`<` at 484:28.
    // - a huge stream: kept at exactly the cap, truncated.
    /// Absolute byte cap the reader must enforce: HOOK_OUTPUT_LIMIT
    /// chars (10_000) at up to 4 bytes each, plus one probe byte.
    /// Written out instead of reusing HOOK_OUTPUT_CAP_BYTES on purpose:
    /// the tests pin the cap's VALUE, so mutating the arithmetic at
    /// hooks.rs:20 (e.g. star to plus, cap 10_005) changes what the code
    /// keeps but not what the test expects, and the test fails.
    const EXPECTED_CAP_BYTES: usize = 40_001;

    #[tokio::test]
    async fn c391_read_capped_keeps_exact_cap_bytes() {
        let data = vec![b'x'; EXPECTED_CAP_BYTES];
        let mut cursor = std::io::Cursor::new(data);
        let (buf, truncated) = read_capped(&mut cursor).await;
        assert_eq!(buf.len(), EXPECTED_CAP_BYTES);
        assert!(
            !truncated,
            "a stream ending exactly at the cap is not truncated"
        );
    }

    #[tokio::test]
    async fn c391_read_capped_reports_one_byte_over_cap() {
        let data = vec![b'x'; EXPECTED_CAP_BYTES + 1];
        let mut cursor = std::io::Cursor::new(data);
        let (buf, truncated) = read_capped(&mut cursor).await;
        assert_eq!(buf.len(), EXPECTED_CAP_BYTES);
        assert!(
            truncated,
            "one byte past the cap must be reported truncated"
        );
    }

    #[tokio::test]
    async fn c391_read_capped_truncates_huge_stream_to_cap() {
        let data = vec![b'x'; EXPECTED_CAP_BYTES * 3];
        let mut cursor = std::io::Cursor::new(data);
        let (buf, truncated) = read_capped(&mut cursor).await;
        assert_eq!(buf.len(), EXPECTED_CAP_BYTES);
        assert!(truncated);
    }

    // #391 mutant kill: the `||` at hooks.rs:549 combines the two
    // per-stream flags. A flood on exactly one stream must still mark
    // the output truncated; `||` -> `&&` would clear it whenever the
    // other stream stayed under the cap. The producers mirror the
    // c391 flood tests: an echo loop the bounded reader kills as soon
    // as the cap is hit.
    #[tokio::test]
    async fn c391_stdout_only_flood_marks_output_truncated() {
        let tmp = TempDir::new();
        let spec = CommandHookSpec {
            matcher: None,
            command: "while true; do echo 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx'; done"
                .to_string(),
            args: None,
            timeout_secs: 10,
            on_failure: OnFailure::Ignore,
        };
        let out = run_one(
            &spec,
            "{}",
            tmp.path(),
            &HashMap::new(),
            None,
            HookEvent::UserPromptSubmit,
        )
        .await;
        assert!(
            out.output_truncated,
            "stdout past the cap must mark the output truncated"
        );
    }

    #[tokio::test]
    async fn c391_stderr_only_flood_marks_output_truncated() {
        let tmp = TempDir::new();
        let spec = CommandHookSpec {
            matcher: None,
            command: "while true; do echo 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx' >&2; done"
                .to_string(),
            args: None,
            timeout_secs: 10,
            on_failure: OnFailure::Ignore,
        };
        let out = run_one(
            &spec,
            "{}",
            tmp.path(),
            &HashMap::new(),
            None,
            HookEvent::UserPromptSubmit,
        )
        .await;
        assert!(
            out.output_truncated,
            "stderr past the cap must mark the output truncated"
        );
    }

    /// Probe entry point for `c391_hook_error_is_logged_to_stderr` below.
    /// The parent test runs this test as a subprocess (current_exe with
    /// this test name); it runs a hook that times out with on_failure
    /// Ignore, so `run` logs the failure to stderr. Without the env var
    /// it is a no-op, so a plain `cargo test` run is unaffected. If the
    /// `!` at hooks.rs:342 were deleted, the non-empty error would never
    /// reach stderr and the parent test would fail.
    #[tokio::test]
    async fn __c391_probe_hook_error_logged() {
        if std::env::var("C391_PROBE_HOOK_ERROR").is_err() {
            return;
        }
        let tmp = TempDir::new();
        let hooks = hooks_with("UserPromptSubmit", None, "sleep 5", 1);
        let out = run_ev(
            &runner(hooks, tmp.path()),
            HookEvent::UserPromptSubmit,
            "",
            json!({}),
        )
        .await;
        assert!(out.failed, "the timed-out hook must report failed");
    }

    #[test]
    fn c391_hook_error_is_logged_to_stderr() {
        let exe = std::env::current_exe().unwrap();
        let out = std::process::Command::new(exe)
            .args([
                "hooks::tests::__c391_probe_hook_error_logged",
                "--exact",
                "--nocapture",
            ])
            .env("C391_PROBE_HOOK_ERROR", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "probe run failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("hook error:"),
            "expected the hook failure on stderr, got: {stderr}"
        );
        assert!(
            stderr.contains("timed out"),
            "expected the timeout message on stderr, got: {stderr}"
        );
    }
}
