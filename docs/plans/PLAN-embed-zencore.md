# PLAN: embed ZenCore as a crate in both Desktops (branch dev/plan-embed-zencore)

Decision (ZC Leader, 2026-12-01, Telegram msg 28411): ZenCore is embedded as a crate
in both Desktops (Zen Desktop and Sen Desktop), replacing subprocess + stream-json
as the bridge. This plan is docs only, no code. Evidence for the current state was
gathered 2026-12-01 and spot-checked against the repos (see "Evidence" at the end).

## 1. Current state of the bridge

### 1.1 ZenCore side (7enlabs/zencore, main 7fbe5a1)

- Workspace, 7 crates, version 0.1.0, edition 2024 (`Cargo.toml`): `zen-core`,
  `zen-agent`, `zen-tools`, `zen-cli`, `zen-ext`, `zen-mcp`, `zen-flightdeck`.
- The embeddable core is `zen-core` + `zen-agent` + `zen-tools`. There is no single
  crate named "zencore" that runs an agent:
  - `zen-core` (`crates/zen-core/src/lib.rs`, 2659 lines) holds wire types and
    traits only, no agent loop: `ChatMessage`, `ToolCall`, `ToolDefinition`,
    `ChatRequest`/`ChatResponse`, `Usage` (lines 14-336); trait `LlmBackend`
    with `async fn chat(ChatRequest) -> ChatResponse` (line 343); trait `Tool`
    + `ToolRegistry` (lines 702-732); `PermissionChecker`, `Prompter`,
    `HookRunner`; enum `AgentEvent` (line 1148: Assistant, ToolResult,
    TextDelta, ToolProgress, ApiRetry, CompactBoundary, Pruned,
    PermissionDenied, PermissionClassified, PermissionResolved, SystemMessage);
    trait `EventSink` (line 1217); `RunResult`, `Settings`. Its dependencies
    are pure (anyhow, async-trait, chrono, fs2, globset, libc, serde,
    serde_json, walkdir).
  - `zen-agent` (`crates/zen-agent/src/agent.rs`, 2648 lines) holds the loop:
    `Agent::new` (line 382), `pub async fn run_turn(&mut self, prompt: &str)
    -> RunResult` (line 858), `compact` (line 2200), `AgentConfig` (line 63:
    model, fallback_models, system_prompt, max_turns, permission_mode,
    tool_bundle, budget, ...). It depends only on `zen-core` (+ anyhow,
    tokio, reqwest, serde, serde_json, uuid, dirs, fs2).
  - `zen-tools` holds the built-in tools (`builtin`, `sandbox`, `permissions`,
    `classifier`, `checkpoint`, `computer`, `browser`, `jobs`, `atomic`).
  - `zen-cli` is the composition root and the only crate that depends on
    everything (`docs/ARCHITECTURE.md`: "Only `zen-cli` depends on
    everything; it is the composition root. The layer map is enforced by
    `scripts/arch_lint.py` (rule A1)"). The loop never prints anything
    itself: it only emits `AgentEvent`s.
- stream-json v1 contract (`docs/stream-json-v1.md`): NDJSON on stdout, every
  record carries a top-level `v` (currently `1`, issue #19); breaking changes
  bump `v`, additive changes do not. Written by `StreamJsonSink` in
  `output.rs` + `agent_run.rs`; fixtures in `docs/fixtures/stream-json/`
  are generated from the real binary with a mock LLM; test
  `crates/zen-cli/tests/stream_json_contract.rs` fails when output drifts.
  CLI flags: `-p`/`--print`, `--output-format text|json|stream-json`,
  `--input-format text|stream-json`. CLI sessions live at
  `~/.zen/projects/<encoded>/<id>.jsonl` (`session.rs:151,201,259`).
  Exit codes follow the contract: 0/1/130/143.
- No "pin release CLI" rule exists in zencore itself (grep finds only
  `docs/plugin-curation.md:53`, "no pinned-to-`main` git URLs", about
  plugins).

### 1.2 Zen Desktop side (7enlabs/zencode-desktop, main 536ee1f)

- Layout: `engine/` (crate `zen_engine` v0.3.0-dev), `desktop/` (Tauri 2,
  `zen-desktop` 0.1.0), `core/` (crate `zen_core` 0.1.0, README:14 "frozen
  pilot crate, kept for reference, do not extend"), `rebuild/` (cowsay pilot).
- `engine` depends on **no zencore crate**. `engine/Cargo.toml` description:
  "runs the Zen CLI as a subprocess (zen -p --output-format stream-json)
  and observes its event stream"; deps are only anyhow, libc,
  minisign-verify, serde, serde_json, sha2, tokio, uuid.
- Spawn (`engine/src/cli_spawn.rs`): `resolve_zen_binary()` (line 69) tries
  `ZEN_BIN` first, then PATH; "No sidecar yet" (line 68); a missing binary
  errors with install instructions. `build_argv` (lines 143-172):
  `zen -p --output-format stream-json --model <m> --base-url <url>
  --max-turns <n> --session-id <fresh-uuid-v4-per-run> [--system-prompt ...]
  [--add-dir=...] [--permission-mode bypassPermissions] <prompt>`. Child is
  `std::process::Command::new(binary)` (line 583), stdin null, stdout/stderr
  piped; stdout is read line by line and each line goes through
  `parse_stream_json`; ETXTBSY retry while the binary is being overwritten;
  provider-error fallback to another model; `ZEN_API_KEY` goes through env,
  never argv.
- Own parser (`engine/src/stream_json.rs`): `STREAM_JSON_VERSION: u64 = 1`
  (line 31), records with a different `v` are rejected; `parse_stream_json`,
  `to_desktop_events`, `interpret_exit_code` (0 Success, 1 Error,
  130 Interrupted, 143 Terminated). Tests: `engine/tests/stream_json.rs`
  (DV-2), `contract_harness.rs`, `tier3_live_cli.rs` (runs the real binary).
- IPC (`engine/src/ipc_bridge.rs` + `events.rs`): `IpcEnvelope {v (=
  SCHEMA_VERSION = 1, events.rs:5), seq, type, payload}`; trait
  `DesktopEventSink`; enum `DesktopEvent` (AssistantMessage, ToolResult,
  TextDelta, ApiRetry, CompactBoundary, PermissionDenied, SystemMessage,
  SessionEnd, Unknown).
- Own session store (`engine/src/session_store.rs`): `default_root()` =
  `$HOME/.zen/sessions` (lines 51-55), `index.json` version 1, `SessionMeta`
  (id, title, preview, created/updated, message_count, model, cwd,
  parent_id). This is separate from the CLI store at `~/.zen/projects`.
- Tauri (`desktop/src-tauri/src/main.rs`): depends on `zen_engine = { path =
  "../../engine" }` (`desktop/src-tauri/Cargo.toml:34`); `AppState {sinks,
  running}`; `ForwardingSink` pushes `IpcEnvelope` through a Tauri `Channel`;
  `#[tauri::command] run_task(prompt, model, base_url, cwd, on_event:
  Channel<IpcEnvelope>)` with a free-only check (model must end in `:free`).
  Frontend `desktop/src/app.js` calls `invoke("run_task")`,
  `invoke("list_sessions")`, `invoke("get_log_since")`.
- No CLI version check at runtime: grepping `engine/src/`, `core/src/`,
  `desktop/src-tauri/src/` finds no `--version` probe or minimum CLI
  version; only `release_signing.rs` (minisign verify for the Desktop
  itself) and `sovereign.rs` (policy version).
- Stale README (recorded discrepancy): README:8-10 says the engine is a
  "thin assembly layer over CLI crates (`zen-agent`, `zen-tools`, `zen-core`
  from `gitlab.com/atzenn/zencode` at a pinned rev)". That contradicts the
  current `Cargo.toml` (no git dependencies). The README is out of date
  relative to the code and must be fixed as part of this work.
- Branch `dv4` (77aa150, working branch, not main): contract-harness, diff
  vs main 129 files, +3790/-5790 lines.

### 1.3 Sen Desktop side (7enlabs/sen-desktop, dev/scaffold 336056e)

- Layout: `apps/desktop` (Tauri 2, productName "Sen Desktop", identifier
  `dev.7enlab.sen-desktop`) + `packages/{core,tools,providers,prompts,ui}`
  (TypeScript). Rust backend: `apps/desktop/src-tauri/src/commands/`
  (22 files).
- Bridge Phase 2: `commands/cli_bin.rs`, `cli_spawn.rs`, `stream_json.rs`,
  `session.rs`, `registry.rs`.
- CLI pin (`commands/cli_bin.rs`): `PINNED_CLI_VERSION = "0.1.0"` (line 24),
  `PINNED_CLI_REV = "8ac73fe"` (line 27, report-only, not verifiable at
  runtime). Binary lookup: `ZEN_BIN` first, then PATH; "No binary is bundled
  with the app". Probe `<bin> --version` is the release-line gate (timeout
  10s, `PROBE_TIMEOUT_MS`); errors `CLI_NOT_FOUND` /
  `CLI_VERSION_MISMATCH` / `CLI_PROBE_FAILED`. The module comment states
  the limit honestly: the gate proves the release line, not the exact rev.
- Spawn (`commands/cli_spawn.rs`): one `CliBridge` handle per session, held
  in `Registry` (`registry.rs:404`, `bridges: HashMap<String,
  Arc<CliBridge>>`). One turn runs `zen -p --output-format stream-json
  --bare --setting-sources "" --model <model> [--base-url <url>]
  [--session-id <id> | -r <id>] -- <prompt>` (line 217+; prompt last,
  after `--`). First turn uses `--session-id`, later turns resume with `-r`
  (verified: `--session-id` alone does NOT load history, `-r` sends full
  history). Turn timeout 120s (`CLI_TURN_TIMEOUT`); abort sends SIGINT,
  waits 5s, then SIGKILL; backstop process kill at 180s. Keys never appear
  in argv. The file notes honestly: CLI 0.1.0 `-p` is one-shot, no process
  lives between turns; a session persists through the CLI session store +
  `-r`.
- Own parser (`commands/stream_json.rs`): `STREAM_JSON_VERSION: u32 = 1`
  (line 26); `parse_stream_json_line`; `translate_cli_record` to enum
  `SenEvent` (line 87): SessionStart, Message, MessageUpdate, ToolResult,
  System, Result, Unknown. Strange records are counted, not fatal.
- Session/Tauri (`commands/session.rs` + `lib.rs:99`): commands
  `sen_session_create/steer/follow_up/abort/end` are thin wrappers that
  delegate to `registry.rs` (statechart, contract check) and `cli_spawn.rs`
  (turn). Events reach the frontend as Tauri event `"sen-session-event"`
  (`SEN_SESSION_EVENT`). `invoke_handler` lists about 31 commands (session,
  tools, events subscribe/unsubscribe, settings model/base_url/router,
  memory, telegram, mcp delegate, skills, brief).
- TypeScript side: `packages/core/src/session.ts` (`SessionManager` is only
  a local statechart: Running/AwaitingApproval/Error/Completed/Cancelled/
  Failed; it does not call models, no SDK left).
  `apps/desktop/src/ipc/session-client.ts` drives sessions through `invoke`
  (create: backend first, local after).
  `apps/desktop/src/ipc/session-events.ts` listens for `sen-session-event`
  with the `SenEvent` shape matching the Rust enum.

### 1.4 The two Desktops do not share a bridge

Each side wrote its own bridge; only the stream-json v1 contract is shared
(`v=1`, additive-only):

- Separate parsers: ZD `engine/src/stream_json.rs` (+ `to_desktop_events`
  to `DesktopEvent`) vs Sen `commands/stream_json.rs` (+
  `translate_cli_record` to `SenEvent`). Different event enums, different
  IPC envelopes (ZD `IpcEnvelope {v, seq, type, payload}`; Sen Tauri event
  `sen-session-event` with `SenEvent`, serde tag `type`, camelCase).
- Common points: both resolve `zen` through `ZEN_BIN` then PATH and bundle
  no binary; both spawn `zen -p --output-format stream-json`; both treat
  strange records as non-fatal; both pass keys through env, never argv.
- Key differences: Sen pins the CLI release line 0.1.0 + probes `--version`;
  ZD checks no CLI version at runtime. Sen uses `--bare --setting-sources
  ""` and resumes with `-r`; ZD uses `--system-prompt`/`--add-dir` and
  mints a fresh UUID session per run. ZD adds a Trust stack inside the
  engine (cost_firewall, scope, convergence, claims, budget, timeline, its
  own session store at `~/.zen/sessions`, release_signing); Sen has an
  approval-gate/execution-gate in the registry + TS.

## 2. Target architecture

- Both Desktops depend on the zencore crates as git dependencies pinned to a
  release rev, e.g. `zen-agent = { git =
  "https://github.com/7enlabs/zencore", rev = "<release rev>" }` (same pin
  pattern the old atzenn gitlab pin used, now on the GitHub org). Path
  dependencies are for local development only, never in a release. A
  published-crates.io route is a later decision, not part of this plan.
  The pinned unit is the whole workspace rev; a Desktop bumps the pin when
  it adopts a new core release. CI on each Desktop runs against its pinned
  rev, and the bump procedure is documented in the Desktop repo.
- The Desktop Rust backend constructs `Agent` directly (`Agent::new` +
  `AgentConfig` from `zen-agent`) and implements `EventSink` from
  `zen-core` to forward `AgentEvent`s into the existing translation layer
  (`DesktopEvent` / `SenEvent`) and then to the existing Tauri
  channel/event. The event translation code stays; only the producer
  changes (in-process `Agent` instead of a child process stdout parser).
- `zen-cli` stays the composition root and keeps working standalone. The
  library crates stay UI-free: the loop emits only `AgentEvent`s, never
  prints (already the rule in `docs/ARCHITECTURE.md`). Nothing in
  `zen-core`/`zen-agent`/`zen-tools` may depend on Tauri, on either
  Desktop, or on `zen-cli`.
- The Desktop keeps its product policy in the Desktop layer, not in the
  core: ZD's free-only model gate (model must end in `:free`), Sen's
  approval-gate/execution-gate, ZD's Trust stack. The core exposes the
  seam (`PermissionChecker` trait, `permission_mode` in `AgentConfig`); the
  Desktop implements the policy on top of it.
- Session persistence is the one open design point (see section 5). The
  default for phase 1: each Desktop keeps its own session metadata store
  exactly as today (ZD `~/.zen/sessions`, Sen registry + CLI store), and the
  embedded `Agent` is constructed per turn/session with history supplied by
  the Desktop. Converging on one session store (reusing the CLI session
  file format through a shared session module) is a follow-up decision, not
  a precondition for embedding.
- Keys: the Desktop passes the provider key to the backend through
  `AgentConfig`/backend construction from its own secure storage. Keys
  never appear in argv (there is no argv any more), never in `AgentEvent`s,
  never in logs.

## 3. Migration steps (each with proof)

1. Confirm the embed seam in zencore (no behavior change): document the
   public API for headless embedded use (`Agent`, `AgentConfig`,
   `EventSink`, backends from `zen-agent`) and add a test that builds an
   `Agent` from a crate other than `zen-cli` and runs one turn against the
   mock LLM. Proof: the new test passes; `cargo test --workspace` stays
   green; the mock eval gate still passes at 100%.
   Owner: zencore side. No Desktop change.
2. Zen Desktop: add an embedded path behind a flag/env switch next to the
   subprocess path in `engine/` (same `run_task` command, same
   `DesktopEvent`s out). The subprocess path stays the default during the
   transition. Proof: the existing contract harness tiers (parser tests,
   live-subprocess check) pass; a new harness tier runs the same
   expectations against the embedded path and passes.
   Owner: ZD line.
3. Sen Desktop: same, behind a flag, in `commands/` (same `SenEvent`s out,
   same `sen_session_create/steer/follow_up/abort/end` commands). The
   subprocess path stays the default during the transition. Proof: the
   existing B2 bridge checks pass; a new check runs the same expectations
   against the embedded path and passes.
   Owner: Sen line.
4. Abort/timeout parity: re-implement the subprocess abort semantics
   in-process before either Desktop flips its default. Sen today: turn
   timeout 120s, abort SIGINT, wait 5s, then SIGKILL, backstop kill at
   180s. ZD today: per-run UUID session, provider-error model fallback.
   The embedded path needs cancellation (token/abort handle on `Agent`)
   with the same observable behavior: a turn ends promptly on abort, no
   orphaned work, the session stays usable afterwards. Proof: a test that
   aborts a long turn mid-flight and then runs the next turn in the same
   session.
   Owner: whoever implements the Desktop embedded path, reviewed on the
   zencore side for the cancellation API.
5. Cutover per Desktop, separately: flip the default to embedded, keep the
   subprocess path behind an escape-hatch env flag for one release cycle
   (see section 6). Proof: the Desktop CI suite passes with the embedded
   default; the escape hatch is exercised once in CI.
   Owner: each Desktop line, announced to the Leader.
6. Delete the dead bridge code per Desktop once its embedded default has
   shipped one release with no fallback use: ZD `engine/src/cli_spawn.rs`
   + `engine/src/stream_json.rs` (and the `ZEN_BIN`/PATH resolution);
   Sen `commands/cli_spawn.rs` + `commands/stream_json.rs` (+ the
   `--version` probe in `cli_bin.rs` once the CLI pin is replaced by the
   crate pin). Fix the stale ZD README claim about git CLI crates at the
   same time. Proof: `grep` finds no remaining `Command::new("zen")`,
   `ZEN_BIN`, or `stream-json` parser references in the Desktop repo;
   the Desktop builds and its tests pass.
   Owner: each Desktop line.
7. Pin and bump procedure: each Desktop repo documents its pinned zencore
   rev, how to bump it, and what to run after a bump (Desktop CI +
   contract harness). Proof: the procedure exists in the Desktop repo docs
   and one real bump follows it.
   Owner: each Desktop line, Leader reviews the first bump.

## 4. Risks

- Core API churn. `zen-core`/`zen-agent` are internal APIs at 0.1.0 with
  no stability promise; embedding couples Desktop releases to core API
  changes. Mitigation: pin a rev per Desktop; treat a breaking core API
  change as requiring a Desktop bump, never a silent drift; keep the
  public embed surface small (section 2).
- Behavior drift between the two run modes. The embedded loop and the
  subprocess loop can diverge (env, cwd, signal handling, timeouts,
  abort). Mitigation: step 4 (abort/timeout parity test) before any
  cutover; keep the subprocess escape hatch for one release.
- Session semantics differ today and the plan does not hide that. Sen
  resumes with `-r` and relies on the CLI session store; ZD mints a fresh
  UUID per run and keeps its own store. If the embedded path changes what
  "resume" means, sessions created before the cutover must still open.
  Mitigation: phase 1 keeps each Desktop's store as-is (section 2);
  session convergence is a separate, later decision.
- Build cost. Both Desktops now compile the core + its dependency tree
  (tokio, reqwest, and the tool crates). ZD `engine` already depends on
  tokio; Sen's backend is already a Rust workspace member, so the
  incremental cost is the core crates plus their deps. Measure the clean
  build time on each Desktop before cutover; if it grows beyond what the
  Desktop line accepts, split the work (e.g. embed `zen-agent` only, keep
  heavy tools behind a feature flag).
- Secrets. Keys move from child-process env to in-process backend
  construction. A key must never be written into an `AgentEvent`, a log
  line, or a crash report. Mitigation: the Desktop passes keys only
  through `AgentConfig`/backend construction; the existing rule (keys
  never in argv) becomes "keys never in events or logs", checked by the
  same review that checks the embed seam.
- Two bridges become three during the transition. While the flag exists,
  both Desktops carry an embedded path and a subprocess path. That doubles
  the test surface temporarily. Mitigation: one release cycle only (step
  5), then delete (step 6); do not add features to the subprocess path
  during the transition.
- Stale docs mislead the next reader. The ZD README already claims git
  CLI-crate dependencies that do not exist. Mitigation: step 6 fixes it;
  the plan itself is the current record until then.

## 5. Open questions (for the Leader, not decided here)

- Session convergence: after embedding, should both Desktops converge on
  one session store (reusing the CLI session file format through a shared
  session module), or keep their own stores permanently? Phase 1 does not
  need the answer.
- Crate publication: stay on git pins, or publish the core crates to
  crates.io later? Git pins for now.
- Who owns the embed seam review: any change to `Agent`/`AgentConfig`/
  `EventSink` that a Desktop depends on needs a cross-team review, the
  same rule the stream-json contract already has (breaking change needs a
  PR of its own + cross-team review).
- Order of cutover: ZD first or Sen first? The plan allows either; the
  Leader decides the order.

## 6. What keeps subprocess

- The `zen` CLI itself stays: standalone product, headless/CI/scripting
  use, and the reference implementation of the composition root. Embedding
  does not remove it.
- Desktop escape hatch: an env flag (name decided by each Desktop line,
  e.g. `ZEN_DESKTOP_USE_SUBPROCESS=1`) runs the old subprocess path for
  one release cycle after cutover, for debugging and for environments
  where the embedded core cannot load. Deleted with the bridge code in
  step 6.
- Subprocess as a tool, not as the bridge: MCP servers, sandbox commands,
  and external tools that shell out are unaffected; only the Desktop-to-
  core bridge changes.
- Remote/headless agents keep using the CLI over stdio. Out of scope for
  the Desktops.

## Evidence

- zencore main 7fbe5a1, read from the local clone
  `/home/hatch/spec-flightdeck-stage2` (workspace members in root
  `Cargo.toml`; `crates/zen-core/src/lib.rs` traits at lines 343/702/1148/
  1217; `crates/zen-agent/src/agent.rs` `AgentConfig` line 63, `Agent::new`
  line 382, `run_turn` line 858; `docs/stream-json-v1.md` `v` field line
  18, additive-only line 20; `docs/ARCHITECTURE.md` composition-root line
  25).
- Zen Desktop main 536ee1f, cloned public via git (GitHub `search_code`
  returned 0 results with `incomplete_results: true`, so it was not used):
  `engine/Cargo.toml` (no zencore deps); `engine/src/cli_spawn.rs`
  (`build_argv` line 143, `Command::new` line 583);
  `engine/src/stream_json.rs` (`STREAM_JSON_VERSION` line 31);
  `engine/src/session_store.rs` (`default_root` lines 51-55);
  `desktop/src-tauri/src/main.rs` (`run_task`, free-only check).
- Sen Desktop dev/scaffold 336056e, cloned public via git:
  `apps/desktop/src-tauri/src/commands/cli_bin.rs`
  (`PINNED_CLI_VERSION` line 24, `PINNED_CLI_REV` line 27);
  `commands/cli_spawn.rs` (argv comment lines 10-16, `resume` lines
  203-204, `--bare` line 220); `commands/stream_json.rs`
  (`STREAM_JSON_VERSION` line 26, `SenEvent` line 87);
  `commands/registry.rs` (`bridges` line 404).
- Not verified: whether ZD `core/` (`zen_core`) is used by any code at
  runtime (grep found no dependents; README says frozen/reference-only);
  whether `zen-desktop run` exists in code (README mentions it); the
  behavior of `zen sessions delete` on Sen session end (only a
  `DELETE_TIMEOUT` comment in `cli_spawn.rs`); the full dv4 branch diff
  (only log/stat read).
