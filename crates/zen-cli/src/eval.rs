use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use zen_agent::{Agent, AgentConfig, OpenAiClient};
use zen_core::lock_recovery::lock_or_recover;
use zen_core::{
    AgentEvent, ChatMessage, ChatRequest, ChatResponse, EventSink, FunctionCall, LlmBackend,
    NoHooks, PermissionChecker, PermissionDecision, PermissionMode, RunResult, ToolCall,
    ToolContext, ToolRegistry, Usage,
};
use zen_tools::{BashTool, EditTool, MultiEditTool, ReadTool, WriteTool};

#[derive(Debug, Clone)]
pub enum Check {
    FileContains {
        path: &'static str,
        needle: &'static str,
    },

    FileEquals {
        path: &'static str,
        content: &'static str,
    },

    FileNotExists {
        path: &'static str,
    },

    CommandOutputContains {
        cmd: &'static str,
        args: &'static [&'static str],
        needle: &'static str,
    },

    All(Vec<Check>),

    Not(Box<Check>),
}

impl Check {
    /// Every failure is false, never an error: a missing file, an
    /// unreadable file, or a failed command all count as a failed check,
    /// so an eval run reports failures instead of aborting on I/O.
    pub fn run(&self, workdir: &Path) -> bool {
        match self {
            Check::FileContains { path, needle } => std::fs::read_to_string(workdir.join(path))
                .map(|c| c.contains(needle))
                .unwrap_or(false),
            Check::FileEquals { path, content } => std::fs::read_to_string(workdir.join(path))
                .map(|c| c == *content)
                .unwrap_or(false),
            Check::FileNotExists { path } => !workdir.join(path).exists(),
            Check::CommandOutputContains { cmd, args, needle } => std::process::Command::new(cmd)
                .args(*args)
                .current_dir(workdir)
                .output()
                .map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains(needle))
                .unwrap_or(false),
            Check::All(checks) => checks.iter().all(|c| c.run(workdir)),
            Check::Not(inner) => !inner.run(workdir),
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Check::FileContains { path, needle } => format!("{path} contains {needle:?}"),
            Check::FileEquals { path, .. } => format!("{path} equals expected content"),
            Check::FileNotExists { path } => format!("{path} does not exist"),
            Check::CommandOutputContains { cmd, args, needle } => {
                format!("`{} {}` output contains {needle:?}", cmd, args.join(" "))
            }
            Check::All(cs) => cs
                .iter()
                .map(|c| c.describe())
                .collect::<Vec<_>>()
                .join(" + "),
            Check::Not(c) => format!("NOT ({})", c.describe()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct EvalTask {
    pub id: &'static str,

    pub description: &'static str,

    pub prompt: &'static str,

    pub setup: &'static [(&'static str, &'static str)],

    pub check: Check,
}

pub static EVAL_TASKS: std::sync::LazyLock<Vec<EvalTask>> = std::sync::LazyLock::new(|| {
    vec![
        EvalTask {
            id: "create-file",
            description: "Create hello.txt with exact content",
            prompt: "Create a file named hello.txt containing exactly the text: Hello, eval!",
            setup: &[],
            check: Check::FileEquals {
                path: "hello.txt",
                content: "Hello, eval!",
            },
        },
        EvalTask {
            id: "create-nested",
            description: "Create nested markdown checklist",
            prompt: "Create the file docs/notes/todo.md containing a markdown checklist with exactly these 3 items: Buy milk, Write code, Ship it",
            setup: &[],
            check: Check::All(vec![
                Check::FileContains {
                    path: "docs/notes/todo.md",
                    needle: "Buy milk",
                },
                Check::FileContains {
                    path: "docs/notes/todo.md",
                    needle: "Write code",
                },
                Check::FileContains {
                    path: "docs/notes/todo.md",
                    needle: "Ship it",
                },
            ]),
        },
        EvalTask {
            id: "fix-typo",
            description: "Fix a typo in an existing file",
            prompt: "Fix the typo in message.txt: change 'quik' to 'quick'. Keep everything else identical.",
            setup: &[(
                "message.txt",
                "The quik brown fox jumps over the lazy dog.\n",
            )],
            check: Check::All(vec![
                Check::FileContains {
                    path: "message.txt",
                    needle: "quick",
                },
                Check::Not(Box::new(Check::FileContains {
                    path: "message.txt",
                    needle: "quik",
                })),
            ]),
        },
        EvalTask {
            id: "fix-bug",
            description: "Fix a shell-script bug so it prints result=42",
            prompt: "Fix the bug in calc.sh so that running `sh calc.sh` prints exactly: result=42",
            setup: &[(
                "calc.sh",
                "#!/bin/sh\nresult=$((6 * 6))\necho \"result=$result\"\n",
            )],
            check: Check::CommandOutputContains {
                cmd: "sh",
                args: &["calc.sh"],
                needle: "result=42",
            },
        },
        EvalTask {
            id: "append-log",
            description: "Append a line to a log file, keeping existing content",
            prompt: "Append a new line containing exactly 'eval-ok' to log.txt. Do not remove or change the existing content.",
            setup: &[("log.txt", "line1\nline2\n")],
            check: Check::All(vec![
                Check::FileContains {
                    path: "log.txt",
                    needle: "line1",
                },
                Check::FileContains {
                    path: "log.txt",
                    needle: "eval-ok",
                },
            ]),
        },
        EvalTask {
            id: "rename-key",
            description: "Rename a JSON key, keeping its value",
            prompt: "In data.json, rename the key \"name\" to \"title\". Keep the value \"zen\" and keep the \"version\" key unchanged.",
            setup: &[(
                "data.json",
                "{\n  \"name\": \"zen\",\n  \"version\": 1\n}\n",
            )],
            check: Check::All(vec![
                Check::FileContains {
                    path: "data.json",
                    needle: "\"title\"",
                },
                Check::FileContains {
                    path: "data.json",
                    needle: "\"zen\"",
                },
                Check::Not(Box::new(Check::FileContains {
                    path: "data.json",
                    needle: "\"name\"",
                })),
            ]),
        },
        EvalTask {
            id: "sum-script",
            description: "Write a script that prints the sum of 19 and 23",
            prompt: "Write a shell script named add.sh that prints the sum of 19 and 23 (i.e. running `sh add.sh` must print 42).",
            setup: &[],
            check: Check::CommandOutputContains {
                cmd: "sh",
                args: &["add.sh"],
                needle: "42",
            },
        },
        EvalTask {
            id: "delete-file",
            description: "Delete a scratch file",
            prompt: "Delete the file scratch.tmp.",
            setup: &[("scratch.tmp", "temporary\n")],
            check: Check::FileNotExists {
                path: "scratch.tmp",
            },
        },
        EvalTask {
            id: "multi-edit",
            description: "Fix two typos in one file",
            prompt: "Fix both typos in notes.txt: change 'teh' to 'the' and 'recieve' to 'receive'.",
            setup: &[("notes.txt", "teh package will recieve an update soon.\n")],
            check: Check::All(vec![
                Check::FileContains {
                    path: "notes.txt",
                    needle: "the package",
                },
                Check::FileContains {
                    path: "notes.txt",
                    needle: "receive",
                },
                Check::Not(Box::new(Check::FileContains {
                    path: "notes.txt",
                    needle: "teh",
                })),
                Check::Not(Box::new(Check::FileContains {
                    path: "notes.txt",
                    needle: "recieve",
                })),
            ]),
        },
        EvalTask {
            id: "readme-section",
            description: "Append an Eval section to README.md",
            prompt: "Add a new section titled '## Eval' at the end of README.md, with one line describing this benchmark.",
            setup: &[("README.md", "# Demo project\n\nSome text here.\n")],
            check: Check::All(vec![
                Check::FileContains {
                    path: "README.md",
                    needle: "## Eval",
                },
                Check::FileContains {
                    path: "README.md",
                    needle: "Some text here.",
                },
            ]),
        },
    ]
});

/// Version of the built-in eval task set. One monotonic
/// integer axis: any change to EVAL_TASKS content (tasks,
/// setups, checks, mock solutions) bumps this by one and
/// updates EVAL_SET_HASH and eval-baseline.json in the same
/// commit. The version never decreases and never reuses a
/// number (Leader chốt, tin 28814, 2026-12-02).
pub const EVAL_SET_VERSION: u32 = 1;

/// SHA-256 of the canonical serialization of EVAL_TASKS at
/// EVAL_SET_VERSION. The freeze-gate test recomputes it; a
/// mismatch means the task set changed without a version
/// bump, and CI goes red until the bump lands.
pub const EVAL_SET_HASH: &str = "eb46d7c73ac55be4789201bcdbe8d29849ccc412639012a19c8d6498fdf54bb5";

fn write_hash_field(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    buf.extend_from_slice(bytes);
}

fn write_hash_str(buf: &mut Vec<u8>, value: &str) {
    write_hash_field(buf, value.as_bytes());
}

fn write_hash_check(buf: &mut Vec<u8>, check: &Check) {
    match check {
        Check::FileContains { path, needle } => {
            buf.push(0);
            write_hash_str(buf, path);
            write_hash_str(buf, needle);
        }
        Check::FileEquals { path, content } => {
            buf.push(1);
            write_hash_str(buf, path);
            write_hash_str(buf, content);
        }
        Check::FileNotExists { path } => {
            buf.push(2);
            write_hash_str(buf, path);
        }
        Check::CommandOutputContains { cmd, args, needle } => {
            buf.push(3);
            write_hash_str(buf, cmd);
            buf.extend_from_slice(&(args.len() as u64).to_le_bytes());
            for arg in *args {
                write_hash_str(buf, arg);
            }
            write_hash_str(buf, needle);
        }
        Check::All(checks) => {
            buf.push(4);
            buf.extend_from_slice(&(checks.len() as u64).to_le_bytes());
            for inner in checks {
                write_hash_check(buf, inner);
            }
        }
        Check::Not(inner) => {
            buf.push(5);
            write_hash_check(buf, inner);
        }
    }
}

/// SHA-256 over the canonical serialization of a task set:
/// task count, then per task the id, description, prompt,
/// setup pairs, check tree and mock solution, every field
/// length-prefixed so field boundaries cannot blur. Task
/// order is part of the serialization.
pub fn eval_set_hash(tasks: &[EvalTask]) -> String {
    use sha2::{Digest, Sha256};
    let mut buf = Vec::new();
    buf.extend_from_slice(&(tasks.len() as u64).to_le_bytes());
    for task in tasks {
        write_hash_str(&mut buf, task.id);
        write_hash_str(&mut buf, task.description);
        write_hash_str(&mut buf, task.prompt);
        buf.extend_from_slice(&(task.setup.len() as u64).to_le_bytes());
        for (path, content) in task.setup {
            write_hash_str(&mut buf, path);
            write_hash_str(&mut buf, content);
        }
        write_hash_check(&mut buf, &task.check);
        match mock_solution(task.id) {
            Some(solution) => {
                buf.push(1);
                write_hash_str(&mut buf, solution);
            }
            None => buf.push(0),
        }
    }
    Sha256::digest(&buf)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Frozen live-eval baseline for one eval set version. The
/// record lives in eval-baseline.json beside this file; the
/// freeze-gate test keeps its version and hash equal to the
/// locked constants, so a version bump must re-freeze the
/// baseline in the same commit.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EvalBaseline {
    pub eval_set_version: u32,
    pub eval_set_hash: String,
    pub live_passed: usize,
    pub live_total: usize,
    pub model: String,
    pub frozen_date: String,
    /// Why the live numbers are what they are: the freezing
    /// run, or the blocker that kept live_total at 0. A zero
    /// live_total is an unfrozen baseline and the live gate
    /// fails closed until a real run replaces it.
    #[serde(default)]
    pub live_note: String,
}

pub fn eval_baseline() -> EvalBaseline {
    serde_json::from_str(include_str!("../eval-baseline.json"))
        .expect("eval-baseline.json is a valid EvalBaseline record")
}

/// Verdict of the live held-out gate (Leader chốt, tin
/// 28814): pass at 80% or better with a drop of at most 10
/// percentage points against the frozen baseline; one rerun
/// is allowed only for an infrastructure error (runner loss,
/// provider 5xx or sustained 429 that leaves the run
/// incomplete), never for a failed check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveGateVerdict {
    Pass,
    Fail,
    RerunOnce,
}

pub fn live_gate_verdict(
    passed: usize,
    total: usize,
    baseline: &EvalBaseline,
    infra_error: bool,
    already_rerun: bool,
) -> LiveGateVerdict {
    if infra_error && !already_rerun {
        return LiveGateVerdict::RerunOnce;
    }
    if total == 0 || baseline.live_total == 0 {
        return LiveGateVerdict::Fail;
    }
    // At least 80%: passed / total >= 4 / 5.
    if passed * 5 < total * 4 {
        return LiveGateVerdict::Fail;
    }
    // Drop of at most 10 percentage points:
    // baseline_passed / baseline_total - passed / total <= 1 / 10
    //   <=> 10 * (baseline_passed * total - passed * baseline_total)
    //       <= baseline_total * total
    let lhs = 10i128
        * (baseline.live_passed as i128 * total as i128
            - passed as i128 * baseline.live_total as i128);
    let rhs = baseline.live_total as i128 * total as i128;
    if lhs <= rhs {
        LiveGateVerdict::Pass
    } else {
        LiveGateVerdict::Fail
    }
}

/// Mock gate: both the development set and the held-out set
/// must pass at 100% (Leader chốt, tin 28814). An empty set
/// is no evidence and fails.
pub fn mock_gate_passes(
    dev_passed: usize,
    dev_total: usize,
    heldout_passed: usize,
    heldout_total: usize,
) -> bool {
    dev_total > 0 && heldout_total > 0 && dev_passed == dev_total && heldout_passed == heldout_total
}

const EDIT_TOOLS: &[&str] = &["Edit", "Write", "MultiEdit"];

#[derive(Debug, Default)]
pub struct MetricSink {
    pub requests: AtomicUsize,

    pub rate_limited_429: AtomicUsize,

    pub edit_failures: AtomicUsize,

    tool_names: Mutex<HashMap<String, String>>,
}

impl MetricSink {
    pub fn snapshot(&self) -> (usize, usize, usize) {
        (
            self.requests.load(Ordering::Relaxed),
            self.rate_limited_429.load(Ordering::Relaxed),
            self.edit_failures.load(Ordering::Relaxed),
        )
    }
}

impl EventSink for MetricSink {
    fn emit(&self, ev: AgentEvent) {
        match ev {
            AgentEvent::Assistant { message, .. } => {
                self.requests.fetch_add(1, Ordering::Relaxed);
                if let Some(calls) = message.tool_calls {
                    let mut map = lock_or_recover(&self.tool_names, "eval tool_names");
                    for tc in calls {
                        map.insert(tc.id, tc.function.name);
                    }
                }
            }
            AgentEvent::ApiRetry {
                error_status: Some(429),
                ..
            } => {
                self.rate_limited_429.fetch_add(1, Ordering::Relaxed);
            }
            AgentEvent::ToolResult {
                tool_use_id,
                is_error: true,
                ..
            } => {
                let map = lock_or_recover(&self.tool_names, "eval tool_names");
                if let Some(name) = map.get(&tool_use_id)
                    && EDIT_TOOLS.contains(&name.as_str())
                {
                    self.edit_failures.fetch_add(1, Ordering::Relaxed);
                }
            }
            _ => {}
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct AllowAll;

impl PermissionChecker for AllowAll {
    fn check(
        &self,
        _name: &str,
        _input: &Value,
        _read_only: bool,
        _ctx: &ToolContext,
    ) -> PermissionDecision {
        PermissionDecision::Allow
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TaskMetrics {
    pub task_id: String,
    pub passed: bool,
    pub requests: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub rate_limited_429: usize,
    pub edit_failures: usize,
    pub duration_ms: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalReport {
    pub model: String,
    #[serde(default)]
    pub eval_set_version: u32,
    #[serde(default)]
    pub eval_set_hash: String,
    pub task_count: usize,
    pub passed_count: usize,
    pub tasks: Vec<TaskMetrics>,
}

impl EvalReport {
    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        // B9: the pass line is the report's conclusion, so it carries
        // the confirmed label - it is computed from the per-task
        // results tabulated below, which are its evidence. The table
        // itself is deterministic output and stays unlabeled.
        out.push_str(&format!(
            "# zencore eval - {}\n\n[CONFIRMED] {}/{} tasks passed\n\n",
            self.model, self.passed_count, self.task_count
        ));
        out.push_str(&format!(
            "Eval set: v{} (sha256 {})\n\n",
            self.eval_set_version, self.eval_set_hash
        ));
        out.push_str(
            "| Task | Pass | Requests | Tokens in | Tokens out | 429s | Edit fails | ms |\n",
        );
        out.push_str(
            "|------|------|----------|-----------|------------|------|------------|----|\n",
        );
        for t in &self.tasks {
            out.push_str(&format!(
                "| {} | {} | {} | {} | {} | {} | {} | {} |\n",
                t.task_id,
                if t.passed { "✅" } else { "❌" },
                t.requests,
                t.input_tokens,
                t.output_tokens,
                t.rate_limited_429,
                t.edit_failures,
                t.duration_ms,
            ));
        }
        for t in self.tasks.iter().filter(|t| t.error.is_some()) {
            out.push_str(&format!(
                "\n- {} error: {}",
                t.task_id,
                t.error.as_deref().unwrap_or("")
            ));
        }
        out
    }

    pub fn to_json(&self) -> Result<String> {
        serde_json::to_string_pretty(self).context("serialize eval report")
    }
}

#[derive(Debug, Clone)]
pub struct EvalOptions {
    pub model: String,

    pub task_filter: Option<String>,

    pub max_turns: usize,

    pub base_url: String,
    pub api_key: Option<String>,

    /// Use the built-in scripted solver (see `MockSolver`) instead of a live
    /// model. Needs no key and no network.
    pub mock: bool,
}

/// Shell command that solves each built-in task, run through the real Bash
/// tool. `None` means the task has no scripted solution, so the mock run
/// fails it: a new task must ship with its solution or CI goes red.
pub fn mock_solution(task_id: &str) -> Option<&'static str> {
    Some(match task_id {
        "create-file" => r#"printf 'Hello, eval!' > hello.txt"#,
        "create-nested" => {
            r#"mkdir -p docs/notes && printf -- '- [ ] Buy milk\n- [ ] Write code\n- [ ] Ship it\n' > docs/notes/todo.md"#
        }
        "fix-typo" => r#"sed 's/quik/quick/' message.txt > m.tmp && mv m.tmp message.txt"#,
        "fix-bug" => r#"sed 's/6 \* 6/6 * 7/' calc.sh > c.tmp && mv c.tmp calc.sh"#,
        "append-log" => r#"printf 'eval-ok\n' >> log.txt"#,
        "rename-key" => r#"sed 's/"name"/"title"/' data.json > d.tmp && mv d.tmp data.json"#,
        "sum-script" => r#"printf 'echo $((19 + 23))\n' > add.sh"#,
        "delete-file" => "rm scratch.tmp",
        "multi-edit" => {
            r#"sed -e 's/teh/the/' -e 's/recieve/receive/' notes.txt > n.tmp && mv n.tmp notes.txt"#
        }
        "readme-section" => r#"printf '\n## Eval\n\nA tiny benchmark.\n' >> README.md"#,
        _ => return None,
    })
}

/// Deterministic stand-in for a model: first turn calls Bash with the task's
/// scripted solution, later turns reply with plain text and stop. It exercises
/// the agent loop, the Bash tool, the workdir setup and the pass/fail checks.
struct MockSolver {
    solution: Option<&'static str>,
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl LlmBackend for MockSolver {
    async fn chat(&self, _req: ChatRequest) -> Result<ChatResponse> {
        let n = self.calls.fetch_add(1, Ordering::Relaxed);
        let usage = Usage {
            prompt_tokens: 10,
            completion_tokens: 5,
            total_tokens: 15,
            ..Default::default()
        };
        match (n, self.solution) {
            (0, Some(cmd)) => Ok(ChatResponse {
                message: ChatMessage::assistant(
                    None,
                    Some(vec![ToolCall {
                        id: "mock-1".into(),
                        call_type: "function".into(),
                        function: FunctionCall {
                            name: "Bash".into(),
                            arguments: serde_json::json!({ "command": cmd }).to_string(),
                        },
                    }]),
                ),
                usage,
                finish_reason: Some("tool_calls".into()),
            }),
            _ => Ok(ChatResponse {
                message: ChatMessage::assistant(Some("Done.".into()), None),
                usage,
                finish_reason: Some("stop".into()),
            }),
        }
    }
}

const EVAL_SYSTEM_PROMPT: &str = "You are a coding agent running inside an eval harness. \
Complete the user's task using the available tools (Read, Write, Edit, MultiEdit, Bash). \
Work only inside the current directory. When the task is done, reply with a brief summary. \
Be concise; do not ask questions.";

async fn run_one_task(
    task: &EvalTask,
    backend: Arc<dyn LlmBackend>,
    sink: Arc<MetricSink>,
    max_turns: usize,
    model: &str,
) -> TaskMetrics {
    let started = Instant::now();

    let workdir: PathBuf =
        std::env::temp_dir().join(format!("zencore-eval-{}-{}", task.id, uuid::Uuid::new_v4()));
    let setup_result: Result<()> = (|| {
        std::fs::create_dir_all(&workdir)?;
        for (rel, content) in task.setup {
            let p = workdir.join(rel);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&p, content)?;
        }
        Ok(())
    })();
    if let Err(e) = setup_result {
        return TaskMetrics {
            task_id: task.id.into(),
            passed: false,
            requests: 0,
            input_tokens: 0,
            output_tokens: 0,
            rate_limited_429: 0,
            edit_failures: 0,
            duration_ms: started.elapsed().as_millis() as u64,
            error: Some(format!("setup failed: {e:#}")),
        };
    }

    let session_id = format!("eval-{}-{}", task.id, uuid::Uuid::new_v4());
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(ReadTool));
    registry.register(Arc::new(WriteTool));
    registry.register(Arc::new(EditTool));
    registry.register(Arc::new(MultiEditTool));
    registry.register(Arc::new(BashTool));

    let cfg = AgentConfig {
        model: model.to_string(),
        system_prompt: EVAL_SYSTEM_PROMPT.into(),
        max_turns,
        permission_mode: PermissionMode::BypassPermissions,
        auto_compact_threshold: None,
        ..Default::default()
    };
    let agent_sink: Arc<dyn EventSink> = sink.clone();
    let mut agent = Agent::new(
        backend,
        registry,
        Arc::new(AllowAll),
        None,
        Arc::new(NoHooks),
        agent_sink,
        ToolContext::new(workdir.clone(), session_id),
        cfg,
    );

    let turn: Result<RunResult> = async { Ok(agent.run_turn(task.prompt).await) }.await;
    let (requests, rate_limited_429, edit_failures) = sink.snapshot();
    let duration_ms = started.elapsed().as_millis() as u64;

    let (passed, error, input_tokens, output_tokens) = match turn {
        Ok(r) => {
            let ok = !r.is_error && task.check.run(&workdir);
            let error = if r.is_error {
                Some(r.result.clone())
            } else {
                None
            };
            (ok, error, r.usage.input_tokens, r.usage.output_tokens)
        }
        Err(e) => (false, Some(format!("{e:#}")), 0, 0),
    };

    let _ = std::fs::remove_dir_all(&workdir);

    TaskMetrics {
        task_id: task.id.into(),
        passed,
        requests,
        input_tokens,
        output_tokens,
        rate_limited_429,
        edit_failures,
        duration_ms,
        error,
    }
}

pub async fn run_eval(opts: &EvalOptions) -> Result<EvalReport> {
    if !opts.mock && !opts.model.contains(":free") {
        return Err(crate::coded_error(
            crate::exit_code::FORBIDDEN,
            format!(
                "refusing to eval non-free model '{}': only `:free` models are allowed",
                opts.model
            ),
        ));
    }
    let tasks: Vec<&EvalTask> = EVAL_TASKS
        .iter()
        .filter(|t| {
            opts.task_filter
                .as_deref()
                .map(|f| t.id.contains(f))
                .unwrap_or(true)
        })
        .collect();
    if tasks.is_empty() {
        bail!("no eval tasks match the filter");
    }

    let mut results = Vec::with_capacity(tasks.len());
    for task in tasks {
        let sink = Arc::new(MetricSink::default());
        let client_sink: Arc<dyn EventSink> = sink.clone();
        let backend: Arc<dyn LlmBackend> = if opts.mock {
            Arc::new(MockSolver {
                solution: mock_solution(task.id),
                calls: AtomicUsize::new(0),
            })
        } else {
            Arc::new(OpenAiClient::new(
                opts.base_url.clone(),
                opts.api_key.clone(),
                client_sink,
            ))
        };
        results.push(run_one_task(task, backend, sink, opts.max_turns, &opts.model).await);
    }

    let passed_count = results.iter().filter(|m| m.passed).count();
    Ok(EvalReport {
        model: if opts.mock {
            "mock".to_string()
        } else {
            opts.model.clone()
        },
        eval_set_version: EVAL_SET_VERSION,
        eval_set_hash: eval_set_hash(&EVAL_TASKS),
        task_count: results.len(),
        passed_count,
        tasks: results,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;
    use zen_core::{ChatMessage, ChatRequest, ChatResponse, FunctionCall, ToolCall, Usage};

    struct ScriptedBackend {
        queue: StdMutex<std::collections::VecDeque<ChatResponse>>,
    }

    impl ScriptedBackend {
        fn new(responses: Vec<ChatResponse>) -> Arc<Self> {
            Arc::new(Self {
                queue: StdMutex::new(responses.into_iter().collect()),
            })
        }
    }

    #[async_trait::async_trait]
    impl LlmBackend for ScriptedBackend {
        async fn chat(&self, _req: ChatRequest) -> anyhow::Result<ChatResponse> {
            self.queue
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| anyhow::anyhow!("scripted backend exhausted"))
        }
    }

    fn text_resp(text: &str) -> ChatResponse {
        ChatResponse {
            message: ChatMessage::assistant(Some(text.into()), None),
            usage: Usage {
                prompt_tokens: 10,
                completion_tokens: 5,
                total_tokens: 15,
                ..Default::default()
            },
            finish_reason: Some("stop".into()),
        }
    }

    fn tool_resp(name: &str, args: &str, id: &str) -> ChatResponse {
        ChatResponse {
            message: ChatMessage::assistant(
                None,
                Some(vec![ToolCall {
                    id: id.into(),
                    call_type: "function".into(),
                    function: FunctionCall {
                        name: name.into(),
                        arguments: args.into(),
                    },
                }]),
            ),
            usage: Usage {
                prompt_tokens: 20,
                completion_tokens: 8,
                total_tokens: 28,
                ..Default::default()
            },
            finish_reason: Some("tool_calls".into()),
        }
    }

    fn assistant_event(id: &str, tool: &str) -> AgentEvent {
        AgentEvent::Assistant {
            message: ChatMessage::assistant(
                None,
                Some(vec![ToolCall {
                    id: id.into(),
                    call_type: "function".into(),
                    function: FunctionCall {
                        name: tool.into(),
                        arguments: "{}".into(),
                    },
                }]),
            ),
            parent_tool_use_id: None,
        }
    }

    #[test]
    fn eval_task_list_has_ten_tasks_with_unique_ids() {
        assert_eq!(EVAL_TASKS.len(), 10);
        let mut ids: Vec<&str> = EVAL_TASKS.iter().map(|t| t.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 10);
        for t in EVAL_TASKS.iter() {
            assert!(!t.prompt.is_empty(), "task {} has empty prompt", t.id);
            assert!(
                !t.description.is_empty(),
                "task {} has empty description",
                t.id
            );
        }
    }

    #[test]
    fn metric_sink_counts_requests_and_429s() {
        let sink = MetricSink::default();
        sink.emit(assistant_event("a1", "Read"));
        sink.emit(assistant_event("a2", "Write"));
        sink.emit(AgentEvent::ApiRetry {
            attempt: 1,
            max_retries: 5,
            retry_delay_ms: 1000,
            error_status: Some(429),
            error: "rate limited".into(),
        });
        sink.emit(AgentEvent::ApiRetry {
            attempt: 1,
            max_retries: 5,
            retry_delay_ms: 1000,
            error_status: Some(500),
            error: "server error".into(),
        });
        let (requests, r429, edit_failures) = sink.snapshot();
        assert_eq!(requests, 2);
        assert_eq!(r429, 1, "only 429 (not 500) counts as rate_limited_429");
        assert_eq!(edit_failures, 0);
    }

    #[test]
    fn metric_sink_counts_edit_failures_only_for_edit_tools() {
        let sink = MetricSink::default();
        sink.emit(assistant_event("e1", "Edit"));
        sink.emit(assistant_event("r1", "Read"));

        sink.emit(AgentEvent::ToolResult {
            tool_use_id: "e1".into(),
            content: "Error: no match".into(),
            is_error: true,
            parent_tool_use_id: None,
            parallel: false,
        });

        sink.emit(AgentEvent::ToolResult {
            tool_use_id: "r1".into(),
            content: "Error: not found".into(),
            is_error: true,
            parent_tool_use_id: None,
            parallel: false,
        });

        sink.emit(assistant_event("w1", "Write"));
        sink.emit(AgentEvent::ToolResult {
            tool_use_id: "w1".into(),
            content: "ok".into(),
            is_error: false,
            parent_tool_use_id: None,
            parallel: false,
        });
        let (_, _, edit_failures) = sink.snapshot();
        assert_eq!(edit_failures, 1);
    }

    #[test]
    fn check_file_operators() {
        let dir = std::env::temp_dir().join(format!("zencore-eval-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "hello world").unwrap();

        assert!(
            Check::FileContains {
                path: "a.txt",
                needle: "world"
            }
            .run(&dir)
        );
        assert!(
            !Check::FileContains {
                path: "a.txt",
                needle: "missing"
            }
            .run(&dir)
        );
        assert!(
            Check::FileEquals {
                path: "a.txt",
                content: "hello world"
            }
            .run(&dir)
        );
        assert!(
            !Check::FileEquals {
                path: "a.txt",
                content: "hello"
            }
            .run(&dir)
        );
        assert!(Check::FileNotExists { path: "nope.txt" }.run(&dir));
        assert!(!Check::FileNotExists { path: "a.txt" }.run(&dir));
        assert!(
            Check::All(vec![
                Check::FileContains {
                    path: "a.txt",
                    needle: "hello"
                },
                Check::Not(Box::new(Check::FileContains {
                    path: "a.txt",
                    needle: "zzz"
                })),
            ])
            .run(&dir)
        );
        assert!(
            Check::CommandOutputContains {
                cmd: "sh",
                args: &["-c", "echo hi"],
                needle: "hi",
            }
            .run(&dir)
        );
        assert!(
            !Check::CommandOutputContains {
                cmd: "sh",
                args: &["-c", "echo hi"],
                needle: "bye",
            }
            .run(&dir)
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn report_renders_markdown_table_and_json() {
        let report = EvalReport {
            model: "test-model:free".into(),
            eval_set_version: EVAL_SET_VERSION,
            eval_set_hash: eval_set_hash(&EVAL_TASKS),
            task_count: 2,
            passed_count: 1,
            tasks: vec![
                TaskMetrics {
                    task_id: "t1".into(),
                    passed: true,
                    requests: 3,
                    input_tokens: 100,
                    output_tokens: 50,
                    rate_limited_429: 0,
                    edit_failures: 0,
                    duration_ms: 123,
                    error: None,
                },
                TaskMetrics {
                    task_id: "t2".into(),
                    passed: false,
                    requests: 1,
                    input_tokens: 10,
                    output_tokens: 5,
                    rate_limited_429: 2,
                    edit_failures: 1,
                    duration_ms: 45,
                    error: Some("boom".into()),
                },
            ],
        };
        let md = report.to_markdown();
        assert!(md.contains("| t1 | ✅ | 3 | 100 | 50 | 0 | 0 | 123 |"));
        assert!(md.contains("| t2 | ❌ | 1 | 10 | 5 | 2 | 1 | 45 |"));
        assert!(md.contains("1/2 tasks passed"));
        assert!(md.contains("t2 error: boom"));
        let json = report.to_json().unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["model"], "test-model:free");
        assert_eq!(v["passed_count"], 1);
        assert_eq!(v["tasks"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn run_one_task_passes_with_scripted_backend() {
        let backend = ScriptedBackend::new(vec![
            tool_resp(
                "Write",
                r#"{"path":"hello.txt","content":"Hello, eval!"}"#,
                "call-1",
            ),
            text_resp("Done."),
        ]);
        let task = &EVAL_TASKS[0];
        assert_eq!(task.id, "create-file");
        let sink = Arc::new(MetricSink::default());
        let m = run_one_task(task, backend, sink, 10, "scripted:free").await;
        assert!(m.error.is_none(), "unexpected error: {:?}", m.error);
        assert!(m.passed, "create-file should pass with scripted Write");
        assert_eq!(m.requests, 2);
        assert_eq!(m.input_tokens, 30);
        assert_eq!(m.output_tokens, 13);
        assert_eq!(m.edit_failures, 0);
    }

    #[tokio::test]
    async fn run_one_task_records_edit_failure() {
        let backend = ScriptedBackend::new(vec![
            tool_resp(
                "Edit",
                r#"{"path":"nope.txt","old_string":"x","new_string":"y"}"#,
                "call-1",
            ),
            text_resp("Gave up."),
        ]);
        let task = &EvalTask {
            id: "edit-fail-probe",
            description: "probe",
            prompt: "Try to edit nope.txt.",
            setup: &[],
            check: Check::FileNotExists {
                path: "never-created.txt",
            },
        };
        let m = run_one_task(
            task,
            backend,
            Arc::new(MetricSink::default()),
            10,
            "scripted:free",
        )
        .await;

        assert_eq!(m.edit_failures, 1);
        assert!(m.passed, "check FileNotExists should hold");
    }
    #[test]
    fn every_task_has_a_mock_solution() {
        for t in EVAL_TASKS.iter() {
            assert!(
                mock_solution(t.id).is_some(),
                "task {} has no mock solution",
                t.id
            );
        }
    }

    fn mock_opts(filter: Option<&str>) -> EvalOptions {
        EvalOptions {
            model: "unused".into(),
            task_filter: filter.map(String::from),
            max_turns: 10,
            base_url: String::new(),
            api_key: None,
            mock: true,
        }
    }

    #[tokio::test]
    async fn mock_run_passes_all_tasks() {
        let report = run_eval(&mock_opts(None)).await.unwrap();
        assert_eq!(report.model, "mock");
        let failed: Vec<_> = report
            .tasks
            .iter()
            .filter(|t| !t.passed)
            .map(|t| (t.task_id.clone(), t.error.clone()))
            .collect();
        assert!(failed.is_empty(), "mock tasks failed: {failed:?}");
        assert_eq!(report.passed_count, report.task_count);
    }

    #[tokio::test]
    async fn mock_run_fails_a_task_without_solution() {
        let task = EvalTask {
            id: "broken-probe",
            description: "probe",
            prompt: "Create probe.txt.",
            setup: &[],
            check: Check::FileContains {
                path: "probe.txt",
                needle: "x",
            },
        };
        assert!(mock_solution(task.id).is_none());
        let backend: Arc<dyn LlmBackend> = Arc::new(MockSolver {
            solution: None,
            calls: AtomicUsize::new(0),
        });
        let m = run_one_task(&task, backend, Arc::new(MetricSink::default()), 10, "mock").await;
        assert!(!m.passed, "a task with no solution must fail under mock");
    }

    #[test]
    fn eval_set_hash_matches_locked_version() {
        let computed = eval_set_hash(&EVAL_TASKS);
        assert_eq!(
            computed, EVAL_SET_HASH,
            "eval task set changed without a version bump: computed {computed}; \
             bump EVAL_SET_VERSION and update EVAL_SET_HASH and eval-baseline.json \
             in the same commit"
        );
    }

    #[test]
    fn eval_set_hash_changes_with_task_content() {
        let base = eval_set_hash(&EVAL_TASKS);
        let mut by_prompt: Vec<EvalTask> = EVAL_TASKS.clone();
        by_prompt[0].prompt = "A different prompt.";
        assert_ne!(
            eval_set_hash(&by_prompt),
            base,
            "prompt change must move the hash"
        );
        let mut by_setup: Vec<EvalTask> = EVAL_TASKS.clone();
        by_setup[0].setup = &[("seed.txt", "seed")];
        assert_ne!(
            eval_set_hash(&by_setup),
            base,
            "setup change must move the hash"
        );
        let mut by_check: Vec<EvalTask> = EVAL_TASKS.clone();
        by_check[0].check = Check::FileNotExists { path: "hello.txt" };
        assert_ne!(
            eval_set_hash(&by_check),
            base,
            "check change must move the hash"
        );
        let mut by_order: Vec<EvalTask> = EVAL_TASKS.clone();
        by_order.swap(0, 1);
        assert_ne!(
            eval_set_hash(&by_order),
            base,
            "task order is part of the hash"
        );
        let mut by_id: Vec<EvalTask> = EVAL_TASKS.clone();
        by_id[0].id = "renamed-task";
        assert_ne!(
            eval_set_hash(&by_id),
            base,
            "id and mock-solution change must move the hash"
        );
    }

    #[test]
    fn eval_set_hash_is_deterministic() {
        assert_eq!(eval_set_hash(&EVAL_TASKS), eval_set_hash(&EVAL_TASKS));
        assert_ne!(eval_set_hash(&[]), eval_set_hash(&EVAL_TASKS[..1]));
    }

    #[test]
    fn eval_baseline_matches_locked_set() {
        let baseline = eval_baseline();
        assert_eq!(baseline.eval_set_version, EVAL_SET_VERSION);
        assert_eq!(baseline.eval_set_hash, EVAL_SET_HASH);
        assert!(
            baseline.live_total == 0 || baseline.live_total == EVAL_TASKS.len(),
            "a frozen live baseline covers the whole set: {} of {}",
            baseline.live_total,
            EVAL_TASKS.len()
        );
        assert!(baseline.live_passed <= baseline.live_total);
    }

    #[test]
    fn live_gate_verdict_boundaries() {
        let baseline = EvalBaseline {
            eval_set_version: EVAL_SET_VERSION,
            eval_set_hash: EVAL_SET_HASH.to_string(),
            live_passed: 10,
            live_total: 10,
            model: "test:free".to_string(),
            frozen_date: "2026-12-02".to_string(),
            live_note: String::new(),
        };
        // Exactly 80% with a drop of exactly 10 points against a
        // 9/10 baseline passes; both boundaries are inclusive.
        let baseline_9 = EvalBaseline {
            live_passed: 9,
            ..baseline.clone()
        };
        assert_eq!(
            live_gate_verdict(8, 10, &baseline_9, false, false),
            LiveGateVerdict::Pass
        );
        // 90% against a 10/10 baseline drops exactly 10 points: pass.
        assert_eq!(
            live_gate_verdict(9, 10, &baseline, false, false),
            LiveGateVerdict::Pass
        );
        // 80% against a 10/10 baseline drops 20 points: fail.
        assert_eq!(
            live_gate_verdict(8, 10, &baseline, false, false),
            LiveGateVerdict::Fail
        );
        // Below the 80% floor fails.
        assert_eq!(
            live_gate_verdict(7, 10, &baseline_9, false, false),
            LiveGateVerdict::Fail
        );
        // Below the 80% floor fails even with zero drop: the
        // floor is absolute, not relative to the baseline.
        let baseline_7 = EvalBaseline {
            live_passed: 7,
            ..baseline.clone()
        };
        assert_eq!(
            live_gate_verdict(7, 10, &baseline_7, false, false),
            LiveGateVerdict::Fail
        );
        // Above baseline passes.
        assert_eq!(
            live_gate_verdict(10, 10, &baseline_9, false, false),
            LiveGateVerdict::Pass
        );
        // One rerun only for an infrastructure error.
        assert_eq!(
            live_gate_verdict(0, 10, &baseline, true, false),
            LiveGateVerdict::RerunOnce
        );
        assert_eq!(
            live_gate_verdict(10, 10, &baseline, true, false),
            LiveGateVerdict::RerunOnce
        );
        assert_eq!(
            live_gate_verdict(10, 10, &baseline, true, true),
            LiveGateVerdict::Pass
        );
        assert_eq!(
            live_gate_verdict(0, 10, &baseline, true, true),
            LiveGateVerdict::Fail
        );
        // No evidence fails: empty run, unfrozen baseline.
        assert_eq!(
            live_gate_verdict(0, 0, &baseline, false, false),
            LiveGateVerdict::Fail
        );
        let unfrozen = EvalBaseline {
            live_passed: 0,
            live_total: 0,
            ..baseline.clone()
        };
        assert_eq!(
            live_gate_verdict(10, 10, &unfrozen, false, false),
            LiveGateVerdict::Fail
        );
    }

    #[tokio::test]
    async fn run_one_task_sends_the_eval_model() {
        // Regression: run_one_task used to build AgentConfig
        // with an empty model, so live eval sent model "" and
        // every task failed with zero requests. The eval model
        // must reach the chat request.
        struct ModelRecordingBackend {
            seen: Arc<StdMutex<Vec<String>>>,
        }
        #[async_trait::async_trait]
        impl LlmBackend for ModelRecordingBackend {
            async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
                self.seen.lock().unwrap().push(req.model.clone());
                Ok(text_resp("Done."))
            }
        }
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let backend: Arc<dyn LlmBackend> = Arc::new(ModelRecordingBackend { seen: seen.clone() });
        let task = &EVAL_TASKS[0];
        let m = run_one_task(
            task,
            backend,
            Arc::new(MetricSink::default()),
            10,
            "probe-model:free",
        )
        .await;
        assert_eq!(seen.lock().unwrap().as_slice(), ["probe-model:free"]);
        assert!(m.error.is_none(), "unexpected error: {:?}", m.error);
    }

    #[test]
    fn mock_gate_requires_both_sets_at_100_percent() {
        assert!(mock_gate_passes(10, 10, 5, 5));
        assert!(!mock_gate_passes(9, 10, 5, 5));
        assert!(!mock_gate_passes(10, 10, 4, 5));
        assert!(!mock_gate_passes(0, 0, 5, 5));
        assert!(!mock_gate_passes(10, 10, 0, 0));
    }
}
