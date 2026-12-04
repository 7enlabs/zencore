# Embedding ZenCore as a crate (embed seam)

Step 1 of `docs/plans/PLAN-embed-zencore.md` §3: the public API a host
(Zen Desktop, Sen Desktop, or any other embedder) uses to run an agent
in-process instead of spawning the `zen` CLI. The seam is owned by the
zencore side: a change to anything a Desktop depends on needs its own PR
and cross-team review, signed off by the Leader (decided in PR #660).

Status: seam confirmed, no behavior change. The CLI stays: it is the
standalone product, the reference implementation of the composition root,
and the headless/CI/scripting interface. Desktops depend on zencore by
git pin (crates.io publication is a later decision, plan §5). Phase 1
keeps each Desktop's own session store; sessions converge later to one
common module using the CLI session file format (decided in PR #660).
Cutover order: Zen Desktop first, Sen Desktop after.

The proving test is `crates/zen-agent/tests/embed_seam.rs`: it builds an
`Agent` from a crate other than `zen-cli`, using only the public API
below, and runs one turn against a scripted in-test mock LLM.

## Crates

| Crate | Role |
| --- | --- |
| `zen-core` | Wire types, traits and shared low-level helpers, no agent loop: the child-process OS sandbox (`sandbox`: `SandboxConfig`, `apply_to_command`), fd-bound file reads (`fs`), signing (`secret`) and abort handles (`abort`), plus `ChatMessage`, `ToolCall`, `ToolDefinition`, `ChatRequest`/`ChatResponse`, `Usage`, `LlmBackend`, `Tool` + `ToolRegistry`, `PermissionChecker`, `Prompter`, `HookRunner`, `AgentEvent`, `EventSink`, `RunResult`, `Settings`. |
| `zen-agent` | The agent loop: `Agent`, `AgentConfig`, `make_backend`, `ToolBundle`, `RateGate`, `SubAgentExecutor`. Depends only on `zen-core` (+ anyhow, async-trait, serde, serde_json, tokio, dirs, fs2, reqwest, uuid). |
| `zen-tools` | The built-in tools (`builtin`, `permissions`, `classifier`, `checkpoint`, `computer`, `browser`, `jobs`, `atomic`; `sandbox` is re-exported from `zen-core`). Needed only if the host wants the built-in tool set; a host may also register its own tools. |

Only `zen-cli` depends on everything; it is the composition root
(`docs/ARCHITECTURE.md`). The loop never prints anything itself: it only
emits `AgentEvent`s through the sink.

## Minimal example

```rust
use std::sync::Arc;
use zen_agent::{Agent, AgentConfig};
use zen_core::{
    AgentEvent, ChatMessage, ChatRequest, ChatResponse, EventSink, LlmBackend,
    NoHooks, PermissionChecker, PermissionDecision, ToolContext, ToolRegistry, Usage,
};

// The seam ships no public mock backend: implement the one-method
// `LlmBackend` trait (see `crates/zen-agent/tests/embed_seam.rs` for a
// scripted example used by the proving test).
struct MyBackend;
#[async_trait::async_trait]
impl LlmBackend for MyBackend {
    async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
        // ... call the provider, return its reply ...
    }
}

struct MySink;
impl EventSink for MySink {
    fn emit(&self, ev: AgentEvent) { /* forward to the host UI */ }
}

struct AllowAll;
impl PermissionChecker for AllowAll {
    fn check(&self, _t: &str, _i: &serde_json::Value, _ro: bool, _c: &ToolContext)
        -> PermissionDecision
    {
        PermissionDecision::Allow
    }
}

let mut agent = Agent::new(
    Arc::new(MyBackend),
    ToolRegistry::new(),
    Arc::new(AllowAll),
    None,                       // no sync prompter
    Arc::new(NoHooks),
    Arc::new(MySink),
    ToolContext::new(workdir, "my-session-id"),
    AgentConfig::default(),
);
let result = agent.run_turn("Say hello.").await;
assert!(!result.is_error);
```

## `Agent::new`

```rust
pub fn new(
    llm: Arc<dyn LlmBackend>,
    tools: ToolRegistry,
    permissions: Arc<dyn PermissionChecker>,
    prompter: Option<Arc<dyn Prompter>>,
    hooks: Arc<dyn HookRunner>,
    sink: Arc<dyn EventSink>,
    ctx: ToolContext,
    config: AgentConfig,
) -> Self
```

The constructor stamps `config.depth` into `ctx.agent_depth`, so tools
(`Task`/`delegate`) pass the spawning agent's true depth to sub-agents
(issue #327). `async_prompter` starts as `None`; a host that answers
permission questions over an async channel sets it afterwards with
`Agent::set_async_prompter`, which takes precedence over `prompter`.

## `AgentConfig`

All fields are public. `Default` is the CLI's decided default; a host
overrides only what it needs.

| Field | Type | Default | Meaning |
| --- | --- | --- | --- |
| `model` | `String` | `"nvidia/nemotron-3-ultra-550b-a55b:free"` | Model id the backend is asked for. |
| `fallback_models` | `Vec<String>` | `[]` | Model ids to fall back to when the primary model call fails. |
| `system_prompt` | `String` | `""` | Prepended to the conversation. |
| `max_turns` | `usize` | `50` | Loop cap; hitting it ends the turn with subtype `"error_max_turns"`. |
| `loop_stuck_k` | `usize` | `loop_guard::DEFAULT_LOOP_STUCK_K` | Stuck-loop detection threshold. |
| `budget` | `Option<BudgetPolicy>` | `None` | Spend/token budget enforced by the loop; `None` means no budget. |
| `permission_mode` | `PermissionMode` | `Default` | `Default` / `AcceptEdits` / `Plan` / `BypassPermissions` / `DontAsk` / `AskAll`. |
| `context_window` | `u64` | `128_000` | Token window size used for compaction decisions. |
| `auto_compact_threshold` | `Option<u64>` | `Some(100_000)` | Token count at which the loop compacts automatically; `None` disables auto-compaction. |
| `keep_after_compact` | `usize` | `4` | Messages kept after compaction. |
| `depth` | `usize` | `0` | Nesting depth of this agent (`0` = root). |
| `verify_reminder` | `bool` | `false` | Whether to remind the model to verify after edits. |
| `verify_command` | `Option<String>` | `None` | Verification command run after edits. |
| `verify_timeout_secs` | `u64` | `300` | Timeout for `verify_command`. |
| `verify_after_edit` | `Option<String>` | `None` | Verification command run after each edit. |
| `verify_after_edit_timeout_secs` | `u64` | `60` | Timeout for `verify_after_edit`. |
| `diagnostics_provider` | `Option<Arc<dyn DiagnosticsProvider>>` | `None` | Post-edit LSP diagnostics; off unless enabled (the CLI wires it from settings). |
| `tool_timeouts` | `HashMap<String, u64>` | `{}` | Per-tool timeouts in ms. `Bash`, `Task`, `delegate` and `JobOutput` never time out; other tools fall back to the `"default"` entry, then the built-in 300_000 ms. A `0` value disables the timeout. |
| `max_continuations` | `usize` | `3` (`DEFAULT_MAX_CONTINUATIONS`) | Max follow-up model calls after a truncated reply. |
| `prune` | `PruneConfig` | `PruneConfig::default()` | History-pruning settings. |
| `max_output_tokens` | `Option<u32>` | `None` | Output-token cap passed to the model; `None` means the provider default. |
| `tool_bundle` | `ToolBundle` | `All` | Which tool phases are available: `All` (every phase), `Core`, `Read` (Core + Read), `Write` (Core + Write), `Exec` (Core + Exec). |
| `max_parallel_tool_calls` | `usize` | `4` (`DEFAULT_MAX_PARALLEL_TOOL_CALLS`) | Cap on parallel tool calls per batch. |
| `done_scope` | `Vec<String>` | `[]` | Scope patterns (e.g. `src/**`) the turn guard uses to judge whether the task is done; set by the host (the CLI sets it from `/scope`). |
| `env_context_deltas` | `bool` | `false` | Send per-request environment context as deltas (full snapshot on the first request, changed fields after); the CLI enables it. |

Helpers on `AgentConfig`: `tool_timeout_ms(tool)` and
`tool_timeout_with_source(tool)` report the effective timeout and where it
came from (`TimeoutSource`: `PerTool` / `Default` / `BuiltIn` / `None`).

## Running a turn

```rust
pub async fn run_turn(&mut self, prompt: &str) -> RunResult
```

Runs the loop until the model gives a final answer, a hook stops the run,
the turn cap is hit, or an error aborts it. `RunResult`:

| Field | Meaning |
| --- | --- |
| `subtype` | `"success"` on a completed turn; `"error_max_turns"`, `"loop_stuck"`, `"error_during_execution"`, `"error_aborted"` (host cancelled the turn, see Cancellation) and others on failure paths. |
| `is_error` | Whether the turn failed. |
| `result` | Final answer text (or the error/stop text). |
| `num_turns` | Loop iterations the turn took. |
| `usage` / `total_cost_usd` | Token usage (including finished sub-agents) and priced spend. |
| `model` | The model id from `AgentConfig`. |
| `session_id` | From the agent's `ToolContext`. |
| `permission_denials` | Denials recorded during the turn. |

Other `Agent` methods a host may need: `compact(&mut self, focus,
trigger)` (manual compaction; `run_turn` also compacts automatically at
`auto_compact_threshold`), `set_async_prompter`, `total_usage()`,
`total_cost_usd()`, `abort_handle()` (see Cancellation). Public fields
the host reads after a turn: `messages`, `usage`, `subagent_usage`,
`denials`.

## Cancellation

Step 4 of the embed plan. The host stops a running turn through
`zen_core::AbortHandle`:

```rust
let abort = agent.abort_handle(); // keep the clone before spawning
let run = tokio::spawn(async move { agent.run_turn(prompt).await });
// Stop button / timeout:
abort.abort();
let result = run.await; // subtype "error_aborted", is_error true
```

Semantics:

- `abort()` ends the current turn promptly. The loop races the model
  call, auto-compaction, and tool execution against the signal. A tool
  gets a 1 s grace window to finish its own cancellation (the Bash tool
  kills its whole process tree), then its future is dropped.
- Tool calls cut short still record a tool result
  (`[tool call aborted by user]`), so the transcript stays valid and a
  later turn can resume from it. One `SystemMessage` event with
  `event: "Aborted"` is emitted when the abort lands.
- Generations: a depth-0 `run_turn` resets the signal when the turn
  starts, so an abort pressed between turns cannot poison the next
  turn, and the same `Agent` can run further turns after an abort.
- Sub-agents inherit the spawning agent's signal:
  `SubAgentRunner::run_subagent` takes `abort: &AbortHandle` and the
  child runs with it, so one abort stops the whole agent tree.
  Background jobs started with the Bash tool's `background` flag are
  not killed by an abort; they end through `JobKill` as before.
- Limits: a tool blocked in synchronous code that never yields (for
  example a long native call inside computer-use) cannot be preempted;
  the turn ends when the call returns. Dropping an MCP tool future
  cancels the client request; work already running on the MCP server
  is the server's to finish.

## `EventSink` and `AgentEvent`

```rust
pub trait EventSink: Send + Sync {
    fn emit(&self, ev: AgentEvent);
}
```

The sink is the only output channel: the loop never writes to stdout.
`zen_core::NullSink` drops every event. The proving test defines its own
collecting sink; a host sink forwards events to its UI.

`AgentEvent` variants (all `#[non_exhaustive]`):

| Variant | When it is emitted |
| --- | --- |
| `Assistant { message, parent_tool_use_id }` | The model produced a message. |
| `ToolResult { tool_use_id, content, is_error, parent_tool_use_id, parallel }` | A tool call finished. |
| `TextDelta { text }` | A streaming text fragment. |
| `ToolProgress { tool_use_id, tool_name, elapsed_ms }` | Heartbeat (every 5 s) while a tool call runs. |
| `ApiRetry { attempt, max_retries, retry_delay_ms, error_status, error }` | A model call is retried. |
| `CompactBoundary { trigger, pre_tokens, summary }` | Compaction ran. |
| `Pruned { pruned, tokens_saved }` | History was pruned. |
| `PermissionDenied(PermissionDenial)` | A tool call was denied. |
| `PermissionClassified { tool_use_id, tool_name, bucket, reason_code, summary, parent_tool_use_id }` | A tool call passed the permission gate, once per call, before any prompt. |
| `PermissionResolved { tool_use_id, outcome }` | A per-command approval was resolved. |
| `SystemMessage { event, text }` | Hook feedback surfaced as a system message. |

## Backends

```rust
pub trait LlmBackend: Send + Sync {
    async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse>;
}
```

`ChatRequest` carries `model`, `messages`, `tools` and `max_tokens`;
`ChatResponse` carries the assistant `message`, `usage` and
`finish_reason`. Real backends come from `zen_agent::client`:

- `make_backend(base_url, api_key, sink, max_total_wait_ms)` — picks the
  Anthropic or OpenAI client by URL (`is_anthropic_url`).
- `make_backend_with(base_url, api_key, sink, max_total_wait_ms, timeouts)`
  — same, with explicit `HttpTimeouts`.

The seam ships no public mock backend: the `MockLlm` in
`zen-agent`'s unit tests is `#[cfg(test)]` and is not visible to
embedders. An embedder implements `LlmBackend` (one method) or reuses
`make_backend` against a real gateway. The proving test shows the minimal
scripted implementation.

## Tools

- `ToolRegistry::new()` + `register(Arc<dyn Tool>)`. The `Tool` trait
  (`name`, `description`, `parameters_schema`, `is_read_only`, async
  `call`) lives in `zen-core`. An empty registry is valid: a turn with a
  text-only reply completes without any tool call.
- `ToolBundle` (see the `AgentConfig` table) selects which tool phases
  are available when the host assembles the registry from the built-in
  tools.
- `ToolContext::new(cwd, session_id)` builds the context tools run in:
  `cwd` is the workspace root (the persistent shell cwd must never leave
  it), `sandbox_mode` defaults to `Off`, `session_dir` starts as `None`.
  Set `session_dir` / `checkpoints` when the host persists sessions.

## Permissions, prompts, hooks

- `PermissionChecker::check(tool_name, input, read_only, ctx)` returns
  `PermissionDecision`: `Allow`, `Deny(reason)`, or `Ask`. The trait
  also offers `gate_decision` (decision plus GATE bucket and reason code;
  defaults to deriving them from `check`), `add_allow_rule` (no-op by
  default), `ask_rule_matches` (`false` by default), and mode switching.
- `PermissionMode`: `Default`, `AcceptEdits`, `Plan`, `BypassPermissions`,
  `DontAsk`, `AskAll`. Only `Default`, `Plan`, `AcceptEdits` and `AskAll`
  are advertised to ACP clients.
- `Prompter::ask_permission(tool_name, input) -> PromptAnswer` is the
  sync permission prompt (the CLI passes its REPL prompter, or `None`).
  `AsyncPrompter` is the async counterpart for hosts that round-trip the
  question to a client; set it with `Agent::set_async_prompter`.
- `HookRunner::run(HookEvent, target, payload) -> HookOutcome`;
  `zen_core::NoHooks` runs no hooks (every hook returns the default
  outcome). A hook may stop the run, block the prompt, or add feedback.

## What the core does not do (host responsibilities)

- **Free-only policy, approval/execution gates, and the Trust stack live
  in the host layer, not in the core.** The core takes a
  `PermissionChecker` and a `PermissionMode` and enforces them; deciding
  which models are allowed or which approvals a user must give is the
  host's job.
- **No session store in the core.** Phase 1 keeps each Desktop's own
  session metadata store; the CLI's session files
  (`~/.zen/projects/<encoded>/<id>.jsonl`) stay CLI-only.
- **Turn timeouts stay a host policy.** The core provides the abort
  signal (see Cancellation); deciding when to fire it (Sen's subprocess
  parity numbers: turn timeout 120 s, backstop at 180 s) is the host's
  job, as is mapping `error_aborted` to its own stop reason.
- **The sandbox is not a desktop boundary.** On Linux the sandbox
  (Landlock + seccomp) confines child processes of the Bash tool; it does
  not block the agent from driving the desktop through other tools. Hosts
  must not treat it as one.
