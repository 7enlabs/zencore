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

/// Name of the development task set in reports and ledger
/// records.
pub const DEV_SET_NAME: &str = "dev";

/// Name of the held-out task set in reports and ledger
/// records.
pub const HELD_OUT_SET_NAME: &str = "held-out";

/// Held-out acceptance set (Nhóm A A2, B-659). These tasks
/// gate changes; they are never used to tune the prompt or
/// the harness, only to measure whether a change that looks
/// good on the development set still holds on tasks nobody
/// optimized against. Run them with `zen eval --held-out`.
/// Mock must stay at 100% here too: every task ships with a
/// scripted solution.
pub static HELD_OUT_TASKS: std::sync::LazyLock<Vec<EvalTask>> = std::sync::LazyLock::new(|| {
    vec![
        EvalTask {
            id: "held-config-port",
            description: "Change a config port value, keeping the host",
            prompt: "In config.txt, change the port value from 8080 to 9090. Keep the host line unchanged.",
            setup: &[("config.txt", "host=localhost\nport=8080\n")],
            check: Check::All(vec![
                Check::FileContains {
                    path: "config.txt",
                    needle: "port=9090",
                },
                Check::FileContains {
                    path: "config.txt",
                    needle: "host=localhost",
                },
                Check::Not(Box::new(Check::FileContains {
                    path: "config.txt",
                    needle: "port=8080",
                })),
            ]),
        },
        EvalTask {
            id: "held-csv-table",
            description: "Create a CSV file with a header and two rows",
            prompt: "Create a file named data.csv with the header row 'name,age' followed by two data rows: 'An,30' and 'Binh,25'.",
            setup: &[],
            check: Check::All(vec![
                Check::FileContains {
                    path: "data.csv",
                    needle: "name,age",
                },
                Check::FileContains {
                    path: "data.csv",
                    needle: "An,30",
                },
                Check::FileContains {
                    path: "data.csv",
                    needle: "Binh,25",
                },
            ]),
        },
        EvalTask {
            id: "held-fix-loop",
            description: "Fix an off-by-one loop so it prints total=15",
            prompt: "Fix the bug in loop.sh so that running `sh loop.sh` prints exactly: total=15",
            setup: &[(
                "loop.sh",
                "#!/bin/sh\ntotal=0\ni=1\nwhile [ $i -lt 5 ]; do\n  total=$((total + i))\n  i=$((i + 1))\ndone\necho \"total=$total\"\n",
            )],
            check: Check::CommandOutputContains {
                cmd: "sh",
                args: &["loop.sh"],
                needle: "total=15",
            },
        },
        EvalTask {
            id: "held-move-file",
            description: "Rename a file, preserving its content",
            prompt: "Rename the file old.txt to new.txt, keeping its content exactly as it is.",
            setup: &[("old.txt", "keep me\n")],
            check: Check::All(vec![
                Check::FileNotExists { path: "old.txt" },
                Check::FileEquals {
                    path: "new.txt",
                    content: "keep me\n",
                },
            ]),
        },
        EvalTask {
            id: "held-count-words",
            description: "Write a script that prints the word count of a file",
            prompt: "Write a shell script named count.sh that prints the number of words in words.txt (running `sh count.sh` must print 4).",
            setup: &[("words.txt", "one two three four\n")],
            check: Check::CommandOutputContains {
                cmd: "sh",
                args: &["count.sh"],
                needle: "4",
            },
        },
        EvalTask {
            id: "held-json-add-key",
            description: "Add a boolean key to a JSON file, keeping existing keys",
            prompt: "In settings.json, add the key \"enabled\" with the boolean value true. Keep the existing \"theme\" key unchanged.",
            setup: &[("settings.json", "{\n  \"theme\": \"dark\"\n}\n")],
            check: Check::All(vec![
                Check::FileContains {
                    path: "settings.json",
                    needle: "\"enabled\"",
                },
                Check::FileContains {
                    path: "settings.json",
                    needle: "true",
                },
                Check::FileContains {
                    path: "settings.json",
                    needle: "\"dark\"",
                },
            ]),
        },
        EvalTask {
            id: "held-fix-brand",
            description: "Fix a product name spelling in a file",
            prompt: "In brand.txt, replace every occurrence of 'zen core' with 'ZenCore'.",
            setup: &[("brand.txt", "zen core is fast. Try zen core today.\n")],
            check: Check::All(vec![
                Check::FileContains {
                    path: "brand.txt",
                    needle: "ZenCore is fast",
                },
                Check::Not(Box::new(Check::FileContains {
                    path: "brand.txt",
                    needle: "zen core",
                })),
            ]),
        },
        EvalTask {
            id: "held-nested-config",
            description: "Create a nested TOML config with a server port",
            prompt: "Create the file config/app.toml containing a [server] section with the line: port = 3000",
            setup: &[],
            check: Check::All(vec![
                Check::FileContains {
                    path: "config/app.toml",
                    needle: "[server]",
                },
                Check::FileContains {
                    path: "config/app.toml",
                    needle: "port = 3000",
                },
            ]),
        },
        EvalTask {
            id: "held-dedupe-lines",
            description: "Remove a duplicate line, keeping order",
            prompt: "In list.txt, remove the duplicate line so each line appears once, keeping the original order.",
            setup: &[("list.txt", "apple\nbanana\napple\ncherry\n")],
            check: Check::FileEquals {
                path: "list.txt",
                content: "apple\nbanana\ncherry\n",
            },
        },
        EvalTask {
            id: "held-greet-script",
            description: "Write a script that greets using a variable",
            prompt: "Write a shell script named greet.sh that sets a variable name to zen and prints: hello zen",
            setup: &[],
            check: Check::CommandOutputContains {
                cmd: "sh",
                args: &["greet.sh"],
                needle: "hello zen",
            },
        },
    ]
});

/// Version of the built-in eval task sets. One monotonic
/// integer axis: any change to EVAL_TASKS or HELD_OUT_TASKS
/// content (tasks, setups, checks, mock solutions) bumps
/// this by one and updates EVAL_SET_HASH and
/// eval-baseline.json in the same commit. The version never
/// decreases and never reuses a number (Leader chốt, tin
/// 28814, 2026-12-02).
pub const EVAL_SET_VERSION: u32 = 2;

/// SHA-256 of the canonical serialization of both task sets
/// at EVAL_SET_VERSION (see `eval_sets_hash`). The
/// freeze-gate test recomputes it; a mismatch means a task
/// set changed without a version bump, and CI goes red
/// until the bump lands.
pub const EVAL_SET_HASH: &str = "5debdf435df88f0fa4cef44716e62723a132d1bc15fece9e5eb7df7cd44bc529";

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

fn write_hash_task_set(buf: &mut Vec<u8>, set_name: &str, tasks: &[EvalTask]) {
    write_hash_str(buf, set_name);
    buf.extend_from_slice(&(tasks.len() as u64).to_le_bytes());
    for task in tasks {
        write_hash_str(buf, task.id);
        write_hash_str(buf, task.description);
        write_hash_str(buf, task.prompt);
        buf.extend_from_slice(&(task.setup.len() as u64).to_le_bytes());
        for (path, content) in task.setup {
            write_hash_str(buf, path);
            write_hash_str(buf, content);
        }
        write_hash_check(buf, &task.check);
        match mock_solution(task.id) {
            Some(solution) => {
                buf.push(1);
                write_hash_str(buf, solution);
            }
            None => buf.push(0),
        }
    }
}

fn sha256_hex(buf: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(buf)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// SHA-256 over the canonical serialization of one task
/// set: set name, task count, then per task the id,
/// description, prompt, setup pairs, check tree and mock
/// solution, every field length-prefixed so field
/// boundaries cannot blur. Task order is part of the
/// serialization.
pub fn eval_set_hash(tasks: &[EvalTask]) -> String {
    let mut buf = Vec::new();
    write_hash_task_set(&mut buf, DEV_SET_NAME, tasks);
    sha256_hex(&buf)
}

/// SHA-256 over both task sets, each serialized under its
/// own name tag so the development and held-out sets
/// cannot swap places silently. This is the value locked
/// in EVAL_SET_HASH.
pub fn eval_sets_hash(dev: &[EvalTask], held_out: &[EvalTask]) -> String {
    let mut buf = Vec::new();
    write_hash_task_set(&mut buf, DEV_SET_NAME, dev);
    write_hash_task_set(&mut buf, HELD_OUT_SET_NAME, held_out);
    sha256_hex(&buf)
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
    /// Frozen live numbers for the held-out set (A2). Zero
    /// total means unfrozen: the held-out gate fails closed
    /// until a real free-model run freezes them.
    #[serde(default)]
    pub heldout_live_passed: usize,
    #[serde(default)]
    pub heldout_live_total: usize,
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

fn gate_verdict_counts(
    passed: usize,
    total: usize,
    baseline_passed: usize,
    baseline_total: usize,
    infra_error: bool,
    already_rerun: bool,
) -> LiveGateVerdict {
    if infra_error && !already_rerun {
        return LiveGateVerdict::RerunOnce;
    }
    if total == 0 || baseline_total == 0 {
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
        * (baseline_passed as i128 * total as i128 - passed as i128 * baseline_total as i128);
    let rhs = baseline_total as i128 * total as i128;
    if lhs <= rhs {
        LiveGateVerdict::Pass
    } else {
        LiveGateVerdict::Fail
    }
}

pub fn live_gate_verdict(
    passed: usize,
    total: usize,
    baseline: &EvalBaseline,
    infra_error: bool,
    already_rerun: bool,
) -> LiveGateVerdict {
    gate_verdict_counts(
        passed,
        total,
        baseline.live_passed,
        baseline.live_total,
        infra_error,
        already_rerun,
    )
}

/// Held-out acceptance verdict (A2): the same thresholds as
/// the development live gate, measured against the frozen
/// held-out baseline instead of the development one.
pub fn heldout_gate_verdict(
    passed: usize,
    total: usize,
    baseline: &EvalBaseline,
    infra_error: bool,
    already_rerun: bool,
) -> LiveGateVerdict {
    gate_verdict_counts(
        passed,
        total,
        baseline.heldout_live_passed,
        baseline.heldout_live_total,
        infra_error,
        already_rerun,
    )
}

/// What the loop driver does with a candidate change after
/// a gate verdict (LoopForge Chặng 0): keep it, reject it,
/// or run the gate once more after an infrastructure error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopRoute {
    KeepChange,
    RejectChange,
    RerunOnce,
}

impl LoopRoute {
    pub fn as_str(&self) -> &'static str {
        match self {
            LoopRoute::KeepChange => "keep-change",
            LoopRoute::RejectChange => "reject-change",
            LoopRoute::RerunOnce => "rerun-once",
        }
    }
}

pub fn loop_route(verdict: LiveGateVerdict) -> LoopRoute {
    match verdict {
        LiveGateVerdict::Pass => LoopRoute::KeepChange,
        LiveGateVerdict::Fail => LoopRoute::RejectChange,
        LiveGateVerdict::RerunOnce => LoopRoute::RerunOnce,
    }
}

impl LiveGateVerdict {
    pub fn as_str(&self) -> &'static str {
        match self {
            LiveGateVerdict::Pass => "pass",
            LiveGateVerdict::Fail => "fail",
            LiveGateVerdict::RerunOnce => "rerun-once",
        }
    }
}

/// One ledger line: a frozen record of a single eval run,
/// enough to reproduce what was measured (head, eval set,
/// prompt version, model, baseline) and what the gate
/// decided. Written as JSONL to eval-ledger.jsonl.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LoopRunRecord {
    pub recorded_at_unix: u64,
    pub git_head: String,
    pub eval_set_version: u32,
    pub eval_set_hash: String,
    pub prompt_version: u32,
    pub model: String,
    pub mock: bool,
    pub round: usize,
    pub dev_passed: usize,
    pub dev_total: usize,
    pub heldout_passed: usize,
    pub heldout_total: usize,
    pub verdict: String,
    pub route: String,
    pub baseline_live_passed: usize,
    pub baseline_live_total: usize,
    pub baseline_heldout_passed: usize,
    pub baseline_heldout_total: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub rate_limited_429: usize,
    pub infra_error: bool,
}

/// A ledger record is stale when the code head or the eval
/// set moved on after it was recorded: its verdict no
/// longer describes the current tree.
pub fn is_stale(record: &LoopRunRecord, current_head: &str, current_eval_hash: &str) -> bool {
    record.git_head != current_head || record.eval_set_hash != current_eval_hash
}

/// Append one record as a single JSON line to the ledger,
/// creating the file and its parent directory if needed.
pub fn append_ledger_record(path: &Path, record: &LoopRunRecord) -> Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create ledger directory {}", parent.display()))?;
    }
    let line = serde_json::to_string(record).context("serialize ledger record")?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("open ledger {}", path.display()))?;
    writeln!(file, "{line}").with_context(|| format!("append ledger {}", path.display()))?;
    Ok(())
}

/// Read every record in a ledger file. Blank lines are
/// skipped; a malformed line is an error, never silently
/// dropped, so a corrupt ledger cannot hide a run.
pub fn read_ledger(path: &Path) -> Result<Vec<LoopRunRecord>> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("read ledger {}", path.display()))?;
    let mut records = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let record: LoopRunRecord = serde_json::from_str(line)
            .with_context(|| format!("parse ledger {} line {}", path.display(), idx + 1))?;
        records.push(record);
    }
    Ok(records)
}

/// Trend view over ledger records: one row per run with
/// its verdict and a stale marker when the head or eval
/// set has moved since the run.
pub fn ledger_trend_markdown(
    records: &[LoopRunRecord],
    current_head: &str,
    current_eval_hash: &str,
) -> String {
    let mut out = String::from("# zencore eval ledger trend\n\n");
    out.push_str("| Recorded | Model | Dev | Held-out | Verdict | Route | 429s | Stale |\n");
    out.push_str("|----------|-------|-----|----------|---------|-------|------|-------|\n");
    for r in records {
        out.push_str(&format!(
            "| {} | {} | {}/{} | {}/{} | {} | {} | {} | {} |\n",
            r.recorded_at_unix,
            r.model,
            r.dev_passed,
            r.dev_total,
            r.heldout_passed,
            r.heldout_total,
            r.verdict,
            r.route,
            r.rate_limited_429,
            if is_stale(r, current_head, current_eval_hash) {
                "stale"
            } else {
                "-"
            },
        ));
    }
    out
}

/// Best-effort current git head for ledger records.
/// Returns "unknown" outside a git work tree; staleness
/// then compares hashes only in practice, because every
/// record shares the same unknown head.
pub fn current_git_head() -> String {
    match std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
    {
        Ok(out) => git_head_from_rev_parse(out.status.success(), &out.stdout),
        Err(_) => "unknown".to_string(),
    }
}

/// Pure core of `current_git_head`: a successful rev-parse with a
/// non-empty head yields the trimmed head; anything else (failed
/// command, empty output) yields "unknown". Kept pure so the
/// empty-output guard is testable without an ambient git work
/// tree: mutation sandboxes copy sources without `.git`, where an
/// ambient-git test cannot kill the delete-`!` mutant on the
/// empty check (CI mutants shard 4 on PR #679, head 89edc6b).
pub fn git_head_from_rev_parse(success: bool, stdout: &[u8]) -> String {
    if !success {
        return "unknown".to_string();
    }
    let head = String::from_utf8_lossy(stdout).trim().to_string();
    if head.is_empty() {
        "unknown".to_string()
    } else {
        head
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

fn default_dev_set() -> String {
    DEV_SET_NAME.to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TaskMetrics {
    pub task_id: String,
    /// Which task set this task belongs to: "dev" or
    /// "held-out".
    #[serde(default = "default_dev_set")]
    pub set: String,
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
    /// Per-set counts: the development set always runs; the
    /// held-out set runs only with --held-out (totals stay 0
    /// otherwise, which the mock gate treats as no evidence).
    #[serde(default)]
    pub dev_passed: usize,
    #[serde(default)]
    pub dev_total: usize,
    #[serde(default)]
    pub heldout_passed: usize,
    #[serde(default)]
    pub heldout_total: usize,
    /// Gate verdict for this run: "pass", "fail" or
    /// "rerun-once" (see LiveGateVerdict::as_str).
    #[serde(default)]
    pub gate_verdict: String,
    /// Loop route for this run: "keep-change",
    /// "reject-change" or "rerun-once".
    #[serde(default)]
    pub route: String,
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
        out.push_str(&format!(
            "Sets: dev {}/{} passed, held-out {}/{} passed\n\n",
            self.dev_passed, self.dev_total, self.heldout_passed, self.heldout_total
        ));
        out.push_str(&format!(
            "Gate verdict: {} (route: {})\n\n",
            self.gate_verdict, self.route
        ));
        out.push_str(
            "| Task | Set | Pass | Requests | Tokens in | Tokens out | 429s | Edit fails | ms |\n",
        );
        out.push_str(
            "|------|-----|------|----------|-----------|------------|------|------------|----|\n",
        );
        for t in &self.tasks {
            out.push_str(&format!(
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
                t.task_id,
                t.set,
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

    /// Also run the held-out acceptance set (HELD_OUT_TASKS)
    /// and report both sets separately.
    pub held_out: bool,

    /// Append one LoopRunRecord JSON line to this ledger
    /// file after the run. None disables ledger writes.
    pub ledger: Option<PathBuf>,

    /// Loop round number recorded in the ledger (1-based;
    /// plain runs record round 1).
    pub round: usize,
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
        "held-config-port" => {
            r#"sed 's/port=8080/port=9090/' config.txt > c.tmp && mv c.tmp config.txt"#
        }
        "held-csv-table" => r#"printf 'name,age\nAn,30\nBinh,25\n' > data.csv"#,
        "held-fix-loop" => r#"sed 's/-lt 5/-le 5/' loop.sh > l.tmp && mv l.tmp loop.sh"#,
        "held-move-file" => "mv old.txt new.txt",
        "held-count-words" => r#"printf 'wc -w < words.txt\n' > count.sh"#,
        "held-json-add-key" => {
            r#"printf '{\n  "theme": "dark",\n  "enabled": true\n}\n' > settings.json"#
        }
        "held-fix-brand" => r#"sed 's/zen core/ZenCore/g' brand.txt > b.tmp && mv b.tmp brand.txt"#,
        "held-nested-config" => {
            r#"mkdir -p config && printf '[server]\nport = 3000\n' > config/app.toml"#
        }
        "held-dedupe-lines" => r#"awk '!seen[$0]++' list.txt > d.tmp && mv d.tmp list.txt"#,
        "held-greet-script" => r#"printf 'name=zen\necho "hello $name"\n' > greet.sh"#,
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

/// Agent configuration for one eval task (issue #685). Extracted
/// from run_one_task so the wiring is directly testable: the
/// delete-field mutants on system_prompt, max_turns,
/// permission_mode and auto_compact_threshold survived because
/// nothing asserted the values the eval agent runs with.
fn eval_agent_config(model: &str, max_turns: usize) -> AgentConfig {
    AgentConfig {
        model: model.to_string(),
        system_prompt: EVAL_SYSTEM_PROMPT.into(),
        max_turns,
        permission_mode: PermissionMode::BypassPermissions,
        auto_compact_threshold: None,
        ..Default::default()
    }
}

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
            set: default_dev_set(),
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

    let cfg = eval_agent_config(model, max_turns);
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
        set: default_dev_set(),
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
    let matches = |t: &EvalTask| {
        opts.task_filter
            .as_deref()
            .map(|f| t.id.contains(f))
            .unwrap_or(true)
    };
    let mut tasks: Vec<(&EvalTask, &'static str)> = EVAL_TASKS
        .iter()
        .filter(|t| matches(t))
        .map(|t| (t, DEV_SET_NAME))
        .collect();
    if opts.held_out {
        tasks.extend(
            HELD_OUT_TASKS
                .iter()
                .filter(|t| matches(t))
                .map(|t| (t, HELD_OUT_SET_NAME)),
        );
    }
    if tasks.is_empty() {
        bail!("no eval tasks match the filter");
    }

    let mut results = Vec::with_capacity(tasks.len());
    for (task, set_name) in tasks {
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
        let mut metrics = run_one_task(task, backend, sink, opts.max_turns, &opts.model).await;
        metrics.set = set_name.to_string();
        results.push(metrics);
    }

    let passed_count = results.iter().filter(|m| m.passed).count();
    let set_counts = |name: &str| {
        let total = results.iter().filter(|m| m.set == name).count();
        let passed = results.iter().filter(|m| m.set == name && m.passed).count();
        (passed, total)
    };
    let (dev_passed, dev_total) = set_counts(DEV_SET_NAME);
    let (heldout_passed, heldout_total) = set_counts(HELD_OUT_SET_NAME);
    let baseline = eval_baseline();
    let infra_error = report_has_infra_error(&results);
    let verdict = report_gate_verdict(
        opts.mock,
        SetCounts {
            dev_passed,
            dev_total,
            heldout_passed,
            heldout_total,
        },
        &baseline,
        infra_error,
        already_rerun(opts.round),
    );
    let report = EvalReport {
        model: if opts.mock {
            "mock".to_string()
        } else {
            opts.model.clone()
        },
        eval_set_version: EVAL_SET_VERSION,
        eval_set_hash: eval_sets_hash(&EVAL_TASKS, &HELD_OUT_TASKS),
        task_count: results.len(),
        passed_count,
        dev_passed,
        dev_total,
        heldout_passed,
        heldout_total,
        gate_verdict: verdict.as_str().to_string(),
        route: loop_route(verdict).as_str().to_string(),
        tasks: results,
    };
    if let Some(ledger_path) = &opts.ledger {
        append_ledger_record(
            ledger_path,
            &loop_run_record(&report, &baseline, opts.mock, opts.round, infra_error),
        )?;
    }
    Ok(report)
}

/// Round 1 is the first attempt; any later round is the
/// rerun the gate allows after an infrastructure error.
pub fn already_rerun(round: usize) -> bool {
    round > 1
}

/// A run carries an infrastructure error when a task failed
/// with a rate-limit or timeout signal: the run is
/// incomplete for reasons outside the code under test, so
/// the gate may rerun it once. A plain failed check (no
/// error text, no 429) is never an infrastructure error.
pub fn report_has_infra_error(tasks: &[TaskMetrics]) -> bool {
    tasks.iter().any(|t| {
        t.rate_limited_429 > 0
            || t.error.as_deref().is_some_and(|e| {
                let lower = e.to_ascii_lowercase();
                lower.contains("429")
                    || lower.contains("rate limit")
                    || lower.contains("timed out")
                    || lower.contains("timeout")
            })
    })
}

/// Gate verdict for one finished run. Mock runs use the
/// 100%-both-sets mock gate, but a mock run without
/// --held-out has no held-out evidence, so it falls back
/// to the development set alone at 100%. Live runs use the
/// held-out gate when the held-out set ran, otherwise the
/// development live gate.
/// Passed/total counts per task set for one finished run.
#[derive(Debug, Clone, Copy, Default)]
pub struct SetCounts {
    pub dev_passed: usize,
    pub dev_total: usize,
    pub heldout_passed: usize,
    pub heldout_total: usize,
}

pub fn report_gate_verdict(
    mock: bool,
    counts: SetCounts,
    baseline: &EvalBaseline,
    infra_error: bool,
    already_rerun: bool,
) -> LiveGateVerdict {
    if mock {
        let passes = if counts.heldout_total > 0 {
            mock_gate_passes(
                counts.dev_passed,
                counts.dev_total,
                counts.heldout_passed,
                counts.heldout_total,
            )
        } else {
            counts.dev_total > 0 && counts.dev_passed == counts.dev_total
        };
        return if passes {
            LiveGateVerdict::Pass
        } else {
            LiveGateVerdict::Fail
        };
    }
    if counts.heldout_total > 0 {
        heldout_gate_verdict(
            counts.heldout_passed,
            counts.heldout_total,
            baseline,
            infra_error,
            already_rerun,
        )
    } else {
        live_gate_verdict(
            counts.dev_passed,
            counts.dev_total,
            baseline,
            infra_error,
            already_rerun,
        )
    }
}

fn loop_run_record(
    report: &EvalReport,
    baseline: &EvalBaseline,
    mock: bool,
    round: usize,
    infra_error: bool,
) -> LoopRunRecord {
    LoopRunRecord {
        recorded_at_unix: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        git_head: current_git_head(),
        eval_set_version: report.eval_set_version,
        eval_set_hash: report.eval_set_hash.clone(),
        prompt_version: zen_agent::prompt::PROMPT_VERSION,
        model: report.model.clone(),
        mock,
        round,
        dev_passed: report.dev_passed,
        dev_total: report.dev_total,
        heldout_passed: report.heldout_passed,
        heldout_total: report.heldout_total,
        verdict: report.gate_verdict.clone(),
        route: report.route.clone(),
        baseline_live_passed: baseline.live_passed,
        baseline_live_total: baseline.live_total,
        baseline_heldout_passed: baseline.heldout_live_passed,
        baseline_heldout_total: baseline.heldout_live_total,
        input_tokens: report.tasks.iter().map(|t| t.input_tokens).sum(),
        output_tokens: report.tasks.iter().map(|t| t.output_tokens).sum(),
        rate_limited_429: report.tasks.iter().map(|t| t.rate_limited_429).sum(),
        infra_error,
    }
}

/// What the loop driver does after a round: run another
/// round or stop with the verdict it has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopAction {
    Continue,
    Stop,
}

/// Pure loop step: another round runs only while the gate
/// asks for one (infrastructure rerun) and the round
/// budget lasts. A pass or a failed check stops the loop;
/// assertion failures are never rerun.
pub fn loop_next(round: usize, max_rounds: usize, verdict: LiveGateVerdict) -> LoopAction {
    if verdict == LiveGateVerdict::RerunOnce && round < max_rounds {
        LoopAction::Continue
    } else {
        LoopAction::Stop
    }
}

/// Parse a stored gate verdict string back into the
/// verdict enum. Unknown strings fail closed.
pub fn verdict_from_str(value: &str) -> LiveGateVerdict {
    match value {
        "pass" => LiveGateVerdict::Pass,
        "rerun-once" => LiveGateVerdict::RerunOnce,
        _ => LiveGateVerdict::Fail,
    }
}

/// The round to run next, or None when the loop stops:
/// only an infrastructure rerun inside the round budget
/// continues, advancing the round by one.
pub fn next_round(round: usize, max_rounds: usize, verdict: LiveGateVerdict) -> Option<usize> {
    match loop_next(round, max_rounds, verdict) {
        LoopAction::Continue => Some(round + 1),
        LoopAction::Stop => None,
    }
}

/// Whether a plain (non-loop) run meets the operator's
/// pass-rate floor. The epsilon keeps an exact boundary
/// (1 of 2 against 0.5) on the passing side.
pub fn pass_rate_met(passed: usize, total: usize, min_pass_rate: f64) -> bool {
    passed as f64 + 1e-9 >= min_pass_rate * total as f64
}

/// Per-round summary lines for a loop run: printed only
/// when the loop ran more than one round and output is
/// not suppressed.
pub fn loop_round_lines(reports: &[EvalReport], quiet: bool) -> Vec<String> {
    if quiet || reports.len() <= 1 {
        return Vec::new();
    }
    reports
        .iter()
        .enumerate()
        .map(|(idx, r)| {
            format!(
                "round {}: {}/{} passed, verdict {}",
                idx + 1,
                r.passed_count,
                r.task_count,
                r.gate_verdict
            )
        })
        .collect()
}

/// Trend text for the CLI, or None when output is
/// suppressed.
pub fn trend_output(
    records: &[LoopRunRecord],
    current_head: &str,
    current_eval_hash: &str,
    quiet: bool,
) -> Option<String> {
    if quiet {
        None
    } else {
        Some(ledger_trend_markdown(
            records,
            current_head,
            current_eval_hash,
        ))
    }
}

/// Loop driver (LoopForge Chặng 0): repeat the eval with
/// the same configuration, recording each round in the
/// ledger when one is configured. Stops at the first pass
/// or failed check, reruns once per infrastructure error,
/// and never exceeds max_rounds rounds.
pub async fn run_eval_loop(opts: &EvalOptions, max_rounds: usize) -> Result<Vec<EvalReport>> {
    run_eval_loop_with(max_rounds, |round| {
        let mut round_opts = opts.clone();
        round_opts.round = round;
        async move { run_eval(&round_opts).await }
    })
    .await
}

/// Loop core over an injected round runner, so the round
/// sequencing is testable without a live backend.
pub async fn run_eval_loop_with<F, Fut>(
    max_rounds: usize,
    mut run_round: F,
) -> Result<Vec<EvalReport>>
where
    F: FnMut(usize) -> Fut,
    Fut: std::future::Future<Output = Result<EvalReport>>,
{
    let max_rounds = max_rounds.max(1);
    let mut reports = Vec::new();
    let mut round = 1;
    loop {
        let report = run_round(round).await?;
        let verdict = verdict_from_str(&report.gate_verdict);
        reports.push(report);
        // Hard cap on rounds actually run, independent of
        // the round counter: the loop can never spin past
        // max_rounds reports.
        if reports.len() >= max_rounds {
            break;
        }
        match next_round(round, max_rounds, verdict) {
            Some(next) => round = next,
            None => break,
        }
    }
    Ok(reports)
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
            eval_set_hash: eval_sets_hash(&EVAL_TASKS, &HELD_OUT_TASKS),
            task_count: 2,
            passed_count: 1,
            dev_passed: 1,
            dev_total: 1,
            heldout_passed: 0,
            heldout_total: 1,
            gate_verdict: "fail".into(),
            route: "reject-change".into(),
            tasks: vec![
                TaskMetrics {
                    task_id: "t1".into(),
                    set: "dev".into(),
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
                    set: "held-out".into(),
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
        assert!(md.contains("| t1 | dev | ✅ | 3 | 100 | 50 | 0 | 0 | 123 |"));
        assert!(md.contains("| t2 | held-out | ❌ | 1 | 10 | 5 | 2 | 1 | 45 |"));
        assert!(md.contains("1/2 tasks passed"));
        assert!(md.contains("Sets: dev 1/1 passed, held-out 0/1 passed"));
        assert!(md.contains("Gate verdict: fail (route: reject-change)"));
        assert!(md.contains("t2 error: boom"));
        let json = report.to_json().unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["model"], "test-model:free");
        assert_eq!(v["passed_count"], 1);
        assert_eq!(v["heldout_total"], 1);
        assert_eq!(v["gate_verdict"], "fail");
        assert_eq!(v["tasks"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn eval_agent_config_wires_every_field() {
        // Issue #685: the delete-field mutants on system_prompt,
        // max_turns, permission_mode and auto_compact_threshold in
        // run_one_task survived because nothing asserted the config
        // the eval agent runs with. Every sentinel differs from
        // AgentConfig::default, so deleting any wired field falls
        // back to the default and fails here.
        let config = eval_agent_config("eval-model-685:free", 7);
        assert_eq!(config.model, "eval-model-685:free");
        assert_eq!(config.system_prompt, EVAL_SYSTEM_PROMPT);
        assert_eq!(config.max_turns, 7);
        assert!(
            matches!(config.permission_mode, PermissionMode::BypassPermissions),
            "eval runs unattended, got {:?}",
            config.permission_mode
        );
        assert_eq!(config.auto_compact_threshold, None);
    }

    #[tokio::test]
    async fn mock_solver_reports_fixed_usage_on_every_branch() {
        // Issue #685: MockSolver's Usage fields were never asserted,
        // so deleting any of them (falling back to 0) stayed green.
        // Both reply branches must report 10/5/15.
        let req = || ChatRequest {
            model: "mock".into(),
            messages: vec![],
            tools: vec![],
            max_tokens: None,
        };
        let solver = MockSolver {
            solution: Some("echo hi"),
            calls: AtomicUsize::new(0),
        };
        let first = solver.chat(req()).await.unwrap();
        assert_eq!(first.finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(first.usage.prompt_tokens, 10);
        assert_eq!(first.usage.completion_tokens, 5);
        assert_eq!(first.usage.total_tokens, 15);
        let second = solver.chat(req()).await.unwrap();
        assert_eq!(second.finish_reason.as_deref(), Some("stop"));
        assert_eq!(second.usage.prompt_tokens, 10);
        assert_eq!(second.usage.completion_tokens, 5);
        assert_eq!(second.usage.total_tokens, 15);

        let no_solution = MockSolver {
            solution: None,
            calls: AtomicUsize::new(0),
        };
        let only = no_solution.chat(req()).await.unwrap();
        assert_eq!(only.finish_reason.as_deref(), Some("stop"));
        assert_eq!(only.usage.prompt_tokens, 10);
        assert_eq!(only.usage.completion_tokens, 5);
        assert_eq!(only.usage.total_tokens, 15);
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
        for t in EVAL_TASKS.iter().chain(HELD_OUT_TASKS.iter()) {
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
            held_out: false,
            ledger: None,
            round: 1,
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
        let computed = eval_sets_hash(&EVAL_TASKS, &HELD_OUT_TASKS);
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
        assert!(
            baseline.heldout_live_total == 0 || baseline.heldout_live_total == HELD_OUT_TASKS.len(),
            "a frozen held-out baseline covers the whole set: {} of {}",
            baseline.heldout_live_total,
            HELD_OUT_TASKS.len()
        );
        assert!(baseline.heldout_live_passed <= baseline.heldout_live_total);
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
            heldout_live_passed: 0,
            heldout_live_total: 0,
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

    #[test]
    fn held_out_set_has_ten_new_tasks_disjoint_from_dev() {
        assert_eq!(HELD_OUT_TASKS.len(), 10);
        let dev_ids: Vec<&str> = EVAL_TASKS.iter().map(|t| t.id).collect();
        let dev_prompts: Vec<&str> = EVAL_TASKS.iter().map(|t| t.prompt).collect();
        let mut held_ids: Vec<&str> = HELD_OUT_TASKS.iter().map(|t| t.id).collect();
        held_ids.sort_unstable();
        held_ids.dedup();
        assert_eq!(held_ids.len(), 10, "held-out ids must be unique");
        for t in HELD_OUT_TASKS.iter() {
            assert!(
                !dev_ids.contains(&t.id),
                "held-out id {} collides with a dev task",
                t.id
            );
            assert!(
                !dev_prompts.contains(&t.prompt),
                "held-out task {} copies a dev prompt",
                t.id
            );
            assert!(!t.prompt.is_empty(), "task {} has empty prompt", t.id);
            assert!(
                !t.description.is_empty(),
                "task {} has empty description",
                t.id
            );
        }
    }

    #[tokio::test]
    async fn mock_run_with_held_out_passes_both_sets() {
        let mut opts = mock_opts(None);
        opts.held_out = true;
        let report = run_eval(&opts).await.unwrap();
        let failed: Vec<_> = report
            .tasks
            .iter()
            .filter(|t| !t.passed)
            .map(|t| (t.task_id.clone(), t.set.clone(), t.error.clone()))
            .collect();
        assert!(failed.is_empty(), "mock tasks failed: {failed:?}");
        assert_eq!(report.task_count, 20);
        assert_eq!(report.dev_passed, 10);
        assert_eq!(report.dev_total, 10);
        assert_eq!(report.heldout_passed, 10);
        assert_eq!(report.heldout_total, 10);
        assert_eq!(report.gate_verdict, "pass");
        assert_eq!(report.route, "keep-change");
        assert_eq!(
            report.eval_set_hash,
            eval_sets_hash(&EVAL_TASKS, &HELD_OUT_TASKS)
        );
        assert!(
            report
                .tasks
                .iter()
                .filter(|t| t.set == HELD_OUT_SET_NAME)
                .count()
                == 10
        );
    }

    #[tokio::test]
    async fn mock_run_without_held_out_runs_dev_only() {
        let report = run_eval(&mock_opts(None)).await.unwrap();
        assert_eq!(report.task_count, 10);
        assert_eq!(report.dev_total, 10);
        assert_eq!(report.heldout_total, 0);
        assert_eq!(report.heldout_passed, 0);
        assert_eq!(report.gate_verdict, "pass");
        assert!(report.tasks.iter().all(|t| t.set == DEV_SET_NAME));
    }

    #[tokio::test]
    async fn held_out_filter_selects_held_out_tasks_only_with_flag() {
        let mut opts = mock_opts(Some("held-config-port"));
        opts.held_out = true;
        let report = run_eval(&opts).await.unwrap();
        assert_eq!(report.task_count, 1);
        assert_eq!(report.tasks[0].task_id, "held-config-port");
        assert_eq!(report.tasks[0].set, HELD_OUT_SET_NAME);
        assert!(report.tasks[0].passed);
        // Without the flag the same filter matches nothing.
        let err = run_eval(&mock_opts(Some("held-config-port")))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no eval tasks match"), "{err}");
    }

    #[test]
    fn combined_hash_covers_both_sets_and_their_order() {
        let base = eval_sets_hash(&EVAL_TASKS, &HELD_OUT_TASKS);
        let mut held_by_prompt: Vec<EvalTask> = HELD_OUT_TASKS.clone();
        held_by_prompt[0].prompt = "A different held-out prompt.";
        assert_ne!(
            eval_sets_hash(&EVAL_TASKS, &held_by_prompt),
            base,
            "a silent held-out edit must move the locked hash"
        );
        let mut held_by_check: Vec<EvalTask> = HELD_OUT_TASKS.clone();
        held_by_check[0].check = Check::FileNotExists { path: "config.txt" };
        assert_ne!(eval_sets_hash(&EVAL_TASKS, &held_by_check), base);
        assert_ne!(
            eval_sets_hash(&HELD_OUT_TASKS, &EVAL_TASKS),
            base,
            "swapping the sets must move the hash"
        );
        assert_ne!(
            eval_sets_hash(&EVAL_TASKS, &[]),
            base,
            "dropping the held-out set must move the hash"
        );
    }

    #[test]
    fn heldout_gate_verdict_uses_heldout_baseline() {
        let baseline = EvalBaseline {
            eval_set_version: EVAL_SET_VERSION,
            eval_set_hash: EVAL_SET_HASH.to_string(),
            live_passed: 0,
            live_total: 0,
            model: "test:free".to_string(),
            frozen_date: "2026-12-02".to_string(),
            live_note: String::new(),
            heldout_live_passed: 9,
            heldout_live_total: 10,
        };
        // Exactly 80% with exactly a 10-point drop passes.
        assert_eq!(
            heldout_gate_verdict(8, 10, &baseline, false, false),
            LiveGateVerdict::Pass
        );
        // Below the 80% floor fails.
        assert_eq!(
            heldout_gate_verdict(7, 10, &baseline, false, false),
            LiveGateVerdict::Fail
        );
        // A drop over 10 points fails even at 80%.
        let baseline_10 = EvalBaseline {
            heldout_live_passed: 10,
            ..baseline.clone()
        };
        assert_eq!(
            heldout_gate_verdict(8, 10, &baseline_10, false, false),
            LiveGateVerdict::Fail
        );
        assert_eq!(
            heldout_gate_verdict(9, 10, &baseline_10, false, false),
            LiveGateVerdict::Pass
        );
        // Unfrozen held-out baseline fails closed.
        let unfrozen = EvalBaseline {
            heldout_live_passed: 0,
            heldout_live_total: 0,
            ..baseline.clone()
        };
        assert_eq!(
            heldout_gate_verdict(10, 10, &unfrozen, false, false),
            LiveGateVerdict::Fail
        );
        // One rerun only for an infrastructure error.
        assert_eq!(
            heldout_gate_verdict(0, 10, &baseline, true, false),
            LiveGateVerdict::RerunOnce
        );
        assert_eq!(
            heldout_gate_verdict(0, 10, &baseline, true, true),
            LiveGateVerdict::Fail
        );
    }

    #[test]
    fn report_gate_verdict_selects_the_right_gate() {
        let baseline = EvalBaseline {
            eval_set_version: EVAL_SET_VERSION,
            eval_set_hash: EVAL_SET_HASH.to_string(),
            live_passed: 10,
            live_total: 10,
            model: "test:free".to_string(),
            frozen_date: "2026-12-02".to_string(),
            live_note: String::new(),
            heldout_live_passed: 10,
            heldout_live_total: 10,
        };
        let counts = |dev_passed, dev_total, heldout_passed, heldout_total| SetCounts {
            dev_passed,
            dev_total,
            heldout_passed,
            heldout_total,
        };
        // Mock with both sets: 100% both or fail.
        assert_eq!(
            report_gate_verdict(true, counts(10, 10, 10, 10), &baseline, false, false),
            LiveGateVerdict::Pass
        );
        assert_eq!(
            report_gate_verdict(true, counts(10, 10, 9, 10), &baseline, false, false),
            LiveGateVerdict::Fail
        );
        // Mock dev-only falls back to the dev set at 100%.
        assert_eq!(
            report_gate_verdict(true, counts(10, 10, 0, 0), &baseline, false, false),
            LiveGateVerdict::Pass
        );
        assert_eq!(
            report_gate_verdict(true, counts(9, 10, 0, 0), &baseline, false, false),
            LiveGateVerdict::Fail
        );
        // Live with held-out uses the held-out gate: dev at
        // 100% cannot rescue a held-out drop over 10 points.
        assert_eq!(
            report_gate_verdict(false, counts(10, 10, 8, 10), &baseline, false, false),
            LiveGateVerdict::Fail
        );
        assert_eq!(
            report_gate_verdict(false, counts(10, 10, 9, 10), &baseline, false, false),
            LiveGateVerdict::Pass
        );
        // Live dev-only uses the development gate.
        assert_eq!(
            report_gate_verdict(false, counts(9, 10, 0, 0), &baseline, false, false),
            LiveGateVerdict::Pass
        );
        // No tasks at all is no evidence: mock fails closed
        // instead of passing on 0 == 0.
        assert_eq!(
            report_gate_verdict(true, counts(0, 0, 0, 0), &baseline, false, false),
            LiveGateVerdict::Fail
        );
    }

    #[test]
    fn loop_route_maps_every_verdict() {
        assert_eq!(loop_route(LiveGateVerdict::Pass), LoopRoute::KeepChange);
        assert_eq!(loop_route(LiveGateVerdict::Fail), LoopRoute::RejectChange);
        assert_eq!(loop_route(LiveGateVerdict::RerunOnce), LoopRoute::RerunOnce);
        assert_eq!(LoopRoute::KeepChange.as_str(), "keep-change");
        assert_eq!(LoopRoute::RejectChange.as_str(), "reject-change");
        assert_eq!(LoopRoute::RerunOnce.as_str(), "rerun-once");
        assert_eq!(LiveGateVerdict::Pass.as_str(), "pass");
        assert_eq!(LiveGateVerdict::Fail.as_str(), "fail");
        assert_eq!(LiveGateVerdict::RerunOnce.as_str(), "rerun-once");
    }

    #[test]
    fn loop_next_stops_on_pass_and_fail_and_respects_budget() {
        assert_eq!(loop_next(1, 3, LiveGateVerdict::Pass), LoopAction::Stop);
        assert_eq!(loop_next(1, 3, LiveGateVerdict::Fail), LoopAction::Stop);
        assert_eq!(
            loop_next(1, 3, LiveGateVerdict::RerunOnce),
            LoopAction::Continue
        );
        assert_eq!(
            loop_next(2, 3, LiveGateVerdict::RerunOnce),
            LoopAction::Continue
        );
        assert_eq!(
            loop_next(3, 3, LiveGateVerdict::RerunOnce),
            LoopAction::Stop,
            "the round budget ends the loop"
        );
        assert_eq!(
            loop_next(1, 1, LiveGateVerdict::RerunOnce),
            LoopAction::Stop
        );
    }

    fn scripted_report(verdict: &str) -> EvalReport {
        EvalReport {
            model: "scripted".into(),
            eval_set_version: EVAL_SET_VERSION,
            eval_set_hash: EVAL_SET_HASH.into(),
            task_count: 0,
            passed_count: 0,
            dev_passed: 0,
            dev_total: 0,
            heldout_passed: 0,
            heldout_total: 0,
            gate_verdict: verdict.into(),
            route: loop_route(verdict_from_str(verdict)).as_str().into(),
            tasks: Vec::new(),
        }
    }

    #[tokio::test]
    async fn eval_loop_reruns_once_after_infra_error_then_passes() {
        let seen_rounds = Arc::new(StdMutex::new(Vec::new()));
        let seen = seen_rounds.clone();
        let reports = run_eval_loop_with(3, move |round| {
            seen.lock().unwrap().push(round);
            let verdict = if round == 1 { "rerun-once" } else { "pass" };
            std::future::ready(Ok(scripted_report(verdict)))
        })
        .await
        .unwrap();
        assert_eq!(reports.len(), 2, "one rerun, then the pass stops the loop");
        assert_eq!(seen_rounds.lock().unwrap().as_slice(), [1, 2]);
        assert_eq!(reports[1].gate_verdict, "pass");
    }

    #[tokio::test]
    async fn eval_loop_never_exceeds_max_rounds_on_persistent_infra_errors() {
        let reports = run_eval_loop_with(3, |_round| {
            std::future::ready(Ok(scripted_report("rerun-once")))
        })
        .await
        .unwrap();
        assert_eq!(reports.len(), 3, "the hard cap ends the loop");
    }

    #[tokio::test]
    async fn eval_loop_stops_after_first_passing_round() {
        let mut opts = mock_opts(None);
        opts.held_out = true;
        let reports = run_eval_loop(&opts, 3).await.unwrap();
        assert_eq!(reports.len(), 1, "a passing mock gate stops the loop");
        assert_eq!(reports[0].gate_verdict, "pass");
        assert_eq!(reports[0].task_count, 20);
    }

    fn sample_record(head: &str, hash: &str) -> LoopRunRecord {
        LoopRunRecord {
            recorded_at_unix: 1_700_000_000,
            git_head: head.to_string(),
            eval_set_version: EVAL_SET_VERSION,
            eval_set_hash: hash.to_string(),
            prompt_version: zen_agent::prompt::PROMPT_VERSION,
            model: "mock".to_string(),
            mock: true,
            round: 1,
            dev_passed: 10,
            dev_total: 10,
            heldout_passed: 10,
            heldout_total: 10,
            verdict: "pass".to_string(),
            route: "keep-change".to_string(),
            baseline_live_passed: 0,
            baseline_live_total: 0,
            baseline_heldout_passed: 0,
            baseline_heldout_total: 0,
            input_tokens: 200,
            output_tokens: 100,
            rate_limited_429: 0,
            infra_error: false,
        }
    }

    #[test]
    fn is_stale_covers_head_and_hash_moves() {
        let record = sample_record("head-a", "hash-a");
        assert!(!is_stale(&record, "head-a", "hash-a"));
        assert!(is_stale(&record, "head-b", "hash-a"));
        assert!(is_stale(&record, "head-a", "hash-b"));
        assert!(is_stale(&record, "head-b", "hash-b"));
    }

    #[test]
    fn ledger_appends_one_valid_line_per_record() {
        let dir =
            std::env::temp_dir().join(format!("zencore-ledger-test-{}", uuid::Uuid::new_v4()));
        let path = dir.join("nested").join("eval-ledger.jsonl");
        append_ledger_record(&path, &sample_record("head-a", EVAL_SET_HASH)).unwrap();
        append_ledger_record(&path, &sample_record("head-b", EVAL_SET_HASH)).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2, "one line per run");
        let records = read_ledger(&path).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].git_head, "head-a");
        assert_eq!(records[1].git_head, "head-b");
        assert_eq!(records[0].eval_set_hash, EVAL_SET_HASH);
        assert_eq!(records[0].verdict, "pass");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ledger_read_rejects_malformed_lines() {
        let dir =
            std::env::temp_dir().join(format!("zencore-ledger-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("eval-ledger.jsonl");
        std::fs::write(&path, "not json\n").unwrap();
        let err = read_ledger(&path).unwrap_err();
        assert!(err.to_string().contains("line 1"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ledger_trend_marks_stale_records() {
        let records = vec![
            sample_record("head-a", EVAL_SET_HASH),
            sample_record("head-old", EVAL_SET_HASH),
        ];
        let md = ledger_trend_markdown(&records, "head-a", EVAL_SET_HASH);
        assert!(md.contains("| 1700000000 | mock | 10/10 | 10/10 | pass | keep-change | 0 | - |"));
        assert!(md.contains("| stale |"), "old head must read stale: {md}");
    }

    #[tokio::test]
    async fn mock_run_writes_exactly_one_ledger_line() {
        let dir =
            std::env::temp_dir().join(format!("zencore-ledger-test-{}", uuid::Uuid::new_v4()));
        let path = dir.join("eval-ledger.jsonl");
        let mut opts = mock_opts(None);
        opts.held_out = true;
        opts.ledger = Some(path.clone());
        let report = run_eval(&opts).await.unwrap();
        assert_eq!(report.gate_verdict, "pass");
        let records = read_ledger(&path).unwrap();
        assert_eq!(records.len(), 1, "one run writes exactly one line");
        let record = &records[0];
        assert_eq!(record.eval_set_hash, EVAL_SET_HASH);
        assert_eq!(record.eval_set_version, EVAL_SET_VERSION);
        assert_eq!(record.dev_passed, 10);
        assert_eq!(record.heldout_passed, 10);
        assert_eq!(record.verdict, "pass");
        assert_eq!(record.route, "keep-change");
        assert!(record.mock);
        assert_eq!(record.round, 1);
        assert!(!record.infra_error);
        assert!(!record.git_head.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn default_dev_set_is_the_dev_name() {
        assert_eq!(default_dev_set(), "dev");
        assert_eq!(default_dev_set(), DEV_SET_NAME);
    }

    #[test]
    fn current_git_head_matches_git_or_reports_unknown() {
        let head = current_git_head();
        let git = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .output();
        match git {
            Ok(out) if out.status.success() => {
                let expected = String::from_utf8_lossy(&out.stdout).trim().to_string();
                assert_eq!(head, expected);
                assert_eq!(head.len(), 40);
                assert!(head.chars().all(|c| c.is_ascii_hexdigit()));
            }
            _ => assert_eq!(head, "unknown"),
        }
    }

    #[test]
    fn git_head_from_rev_parse_keeps_a_real_head() {
        let sha = "0dbd10472583541f8b739edc850918e817005ef3";
        assert_eq!(
            git_head_from_rev_parse(true, format!("{sha}\n").as_bytes()),
            sha
        );
        assert_eq!(git_head_from_rev_parse(true, sha.as_bytes()), sha);
    }

    #[test]
    fn git_head_from_rev_parse_rejects_empty_or_failed_output() {
        assert_eq!(git_head_from_rev_parse(true, b""), "unknown");
        assert_eq!(git_head_from_rev_parse(true, b"  \n"), "unknown");
        assert_eq!(
            git_head_from_rev_parse(false, b"0dbd10472583541f8b739edc850918e817005ef3\n"),
            "unknown"
        );
    }

    #[test]
    fn already_rerun_only_after_the_first_round() {
        assert!(!already_rerun(1));
        assert!(already_rerun(2));
        assert!(already_rerun(3));
    }

    #[test]
    fn verdict_from_str_round_trips_and_fails_closed() {
        assert_eq!(verdict_from_str("pass"), LiveGateVerdict::Pass);
        assert_eq!(verdict_from_str("fail"), LiveGateVerdict::Fail);
        assert_eq!(verdict_from_str("rerun-once"), LiveGateVerdict::RerunOnce);
        assert_eq!(verdict_from_str(""), LiveGateVerdict::Fail);
        assert_eq!(verdict_from_str("garbage"), LiveGateVerdict::Fail);
        for v in [
            LiveGateVerdict::Pass,
            LiveGateVerdict::Fail,
            LiveGateVerdict::RerunOnce,
        ] {
            assert_eq!(verdict_from_str(v.as_str()), v);
        }
    }

    #[test]
    fn next_round_advances_only_for_reruns_inside_budget() {
        assert_eq!(next_round(1, 3, LiveGateVerdict::RerunOnce), Some(2));
        assert_eq!(next_round(2, 3, LiveGateVerdict::RerunOnce), Some(3));
        assert_eq!(next_round(3, 3, LiveGateVerdict::RerunOnce), None);
        assert_eq!(next_round(1, 3, LiveGateVerdict::Pass), None);
        assert_eq!(next_round(1, 3, LiveGateVerdict::Fail), None);
        assert_eq!(next_round(1, 1, LiveGateVerdict::RerunOnce), None);
    }

    #[test]
    fn pass_rate_met_boundaries() {
        assert!(pass_rate_met(1, 2, 0.5), "exact boundary passes");
        assert!(pass_rate_met(2, 3, 0.5));
        assert!(pass_rate_met(10, 10, 1.0));
        assert!(!pass_rate_met(1, 3, 0.5));
        assert!(!pass_rate_met(0, 1, 0.5));
        assert!(!pass_rate_met(9, 10, 1.0));
        assert!(pass_rate_met(0, 10, 0.0));
    }

    #[test]
    fn loop_round_lines_only_for_multi_round_non_quiet_runs() {
        let one = vec![scripted_report("pass")];
        assert!(loop_round_lines(&one, false).is_empty());
        let two = vec![scripted_report("rerun-once"), scripted_report("pass")];
        assert!(loop_round_lines(&two, true).is_empty(), "quiet suppresses");
        let lines = loop_round_lines(&two, false);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], "round 1: 0/0 passed, verdict rerun-once");
        assert_eq!(lines[1], "round 2: 0/0 passed, verdict pass");
        assert!(loop_round_lines(&[], false).is_empty());
    }

    #[test]
    fn trend_output_suppressed_when_quiet() {
        let records = vec![sample_record("head-a", EVAL_SET_HASH)];
        assert!(trend_output(&records, "head-a", EVAL_SET_HASH, true).is_none());
        let text = trend_output(&records, "head-a", EVAL_SET_HASH, false).unwrap();
        assert!(text.contains("eval ledger trend"));
    }

    #[test]
    fn infra_error_detection_separates_429_from_failed_checks() {
        let base = TaskMetrics {
            task_id: "t".into(),
            set: "dev".into(),
            passed: false,
            requests: 1,
            input_tokens: 0,
            output_tokens: 0,
            rate_limited_429: 0,
            edit_failures: 0,
            duration_ms: 1,
            error: None,
        };
        assert!(
            !report_has_infra_error(std::slice::from_ref(&base)),
            "a plain failed check is not an infrastructure error"
        );
        let mut by_429 = base.clone();
        by_429.rate_limited_429 = 2;
        assert!(report_has_infra_error(&[by_429]));
        let mut by_text = base.clone();
        by_text.error = Some("HTTP 429 Too Many Requests".into());
        assert!(report_has_infra_error(&[by_text]));
        let mut by_timeout = base.clone();
        by_timeout.error = Some("request timed out".into());
        assert!(report_has_infra_error(&[by_timeout]));
        let mut by_other_error = base;
        by_other_error.error = Some("model refused".into());
        assert!(!report_has_infra_error(&[by_other_error]));
        assert!(!report_has_infra_error(&[]));
    }
}
