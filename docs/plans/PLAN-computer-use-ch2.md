# PLAN: computer-use stage 2 — OS-level desktop control

- Status: **plan only, no code**. Leader approval required before any implementation.
- Branch: `dev/plan-computer-use-ch2`, base `sevenlabs/main` at `686a4195`
  (`fix(tests): make load-sensitive timing tests deterministic (#622) (#646)`).
- Date: 2026-12-01. Author seat: ZC Developer.
- Predecessor: browser agent stage 1, spec `docs/browser-agent-spec.md` at
  `57128f0` (360 lines), implemented as PR #580 (merged 28/11/2026, live demo
  passed on the GOG store page). Zen decided 27/11: browser agent first,
  computer-use after.
- Goal (from Leader, tin 27991, 01/12/2026): browse the web **and** operate
  the computer — mouse/keyboard, windows, apps — as agent tools.

## 1. What stage 1 gives us (verified in the repo today)

Reuse inventory — all of this exists and stage 2 builds on it, it does not
re-invent it:

- **Tool pattern** (`crates/zen-tools/src/builtin.rs`, `crates/zen-core/src/lib.rs`
  `Tool` trait: `name`, `description`, `parameters_schema`, `is_read_only`,
  `call`). The 6 `browser_*` tools are registered in the default tool set
  (`builtin.rs:2266-2271`); new tools join the same list. Tool docs live in
  `docs/tools/<tool>.md`.
- **Session pattern** (`crates/zen-tools/src/browser.rs`, 3336 lines):
  `BrowserSession` is a lazy per-agent-session singleton (`SESSIONS` map keyed
  by `session_id`), spawns its external process on first use, `kill_on_drop`
  so no orphan process survives, temp profile dir removed on drop, artifacts
  (screenshots) written under the session work dir and returned to the model
  as a file path + size + dimensions (`browser_screenshot`, `browser.rs:1586`).
  A desktop session follows the same shape: one session per agent run, lazy
  start, deterministic cleanup.
- **Permissions gate** (`crates/zen-tools/src/permissions.rs`, 6 modes:
  `Default`, `AcceptEdits`, `Plan`, `BypassPermissions`, `DontAsk`, `AskAll`;
  ACP advertises 4). Stage 1 carved out browser-specific rules that stage 2
  copies verbatim in structure:
  - `Plan` blocks every browser tool, even read-only ones
    (`permissions.rs:820-822, 876-877`).
  - `browser_click` / `browser_type` are **never auto-allowed in any mode** —
    not in `AcceptEdits`, not in `BypassPermissions`/`DontAsk`
    (`permissions.rs:860-864, 922-923, 961-966`); they always ask.
  - `is_browser_mutating()` classifier, `is_edit_tool` extension so the ACP
    prompter maps them to `session/request_permission`, suggested rules
    (`BrowserClick`, `BrowserType`, `BrowserLogin`) so users can write
    allow/ask/deny rules, per-origin ask/deny, and audit logging of every
    gated call (tool, host, decision, mode — never the typed content).
  - Fixed-string JS + JSON-argument passing (spec section 3.4): agent data
    never enters code. The desktop equivalent is: agent data never enters a
    shell string (no `format!("... {text}")` into `sh -c` / AppleScript /
    PowerShell); structured APIs only.
- **Existing file/shell tools**: `ReadTool`, `WriteTool`, `EditTool`,
  `MultiEditTool`, `BashTool`, `GlobTool`, `GrepTool`, `TodoWriteTool`
  (`builtin.rs`). The agent can already read/write files and run shell
  commands; stage 2 does **not** need to re-implement file access.
- **CI patterns**: `check` job runs `cargo fmt --check`, `cargo clippy
  --workspace --all-targets -- -D warnings`, `scripts/arch_lint.py` (+
  unittest self-test), `scripts/find_rotting_dates.py` (+ self-test),
  `cargo test --workspace` (`.github/workflows/ci.yml:46-70`). Helper scripts
  live in `scripts/` with a `test_<name>.py` self-test, following the
  `arch_lint` pattern. `windows-test.yml` and the `test-macos` job exist;
  the build matrix covers Linux musl x86_64/aarch64.
- **Sandbox** (`crates/zen-tools/src/sandbox.rs`, Linux Landlock/seccomp):
  already gates what the agent's subprocesses may do. Its interaction with
  input injection and screen capture is an open question (see §8).

## 2. What is missing (verified gaps, not guesses)

- **No OS input injection at all.** `Cargo.lock` contains no `enigo`,
  `rdev`, `xcap`, or `screenshots` crate; there is no `xdotool` /
  `osascript` / PowerShell invocation anywhere in `crates/`. No
  `#[cfg(target_os = "windows")]` exists anywhere in `crates/` — the repo has
  zero Windows-native code paths today, although the product is Windows-first.
- **No OS-level screenshot.** `browser_screenshot` captures the browser
  viewport only, via CDP. Nothing captures the desktop, a window, or a
  region of the screen.
- **No window/app model.** No window enumeration, no focused-window query, no
  focus/raise/minimize/close, no app launch beyond `BashTool` (which has no
  GUI targeting and no window handle to act on afterwards).
- **No display-server detection.** Nothing distinguishes X11 vs Wayland vs
  Win32 vs macOS Quartz, and nothing records which one the current machine
  uses.
- **No input backend that CI can test.** Headless CI has no desktop, so a
  real mouse/keyboard call cannot run there. Stage 1 solved the analogous
  problem with a fake CDP server over a loopback WebSocket; stage 2 needs
  the same trick (a fake input backend) or it cannot be tested in CI at all.

## 3. Scope

### In scope (stage 2)

- Observe the desktop: OS-level screenshot (full screen, one window, one
  region), list windows (title, app, geometry, focused flag).
- Act on the desktop: move mouse, click (left/right/double), scroll, press
  keys / type text, focus a window, launch an app by name/path.
- One desktop session per agent run, following the `BrowserSession` shape.
- Permissions extension following the stage-1 carve-outs (§6).
- Tool docs (`docs/tools/computer-*.md`), CI wiring, fake backend for tests.

### Out of scope (explicitly not this stage)

- Driving a **remote** machine (no RDP/VNC agent; only the machine the agent
  runs on — same trust boundary as `BashTool`).
- Password-manager / credential autofill outside the browser; typing into
  password fields in other apps needs its own gate and is deferred to a
  follow-up decision (see Q5).
- Screen recording / video; audio input/output.
- Multi-monitor window placement rules beyond reporting geometry.
- Accessibility-tree UI automation (reading the OS accessibility tree to find
  a button by name). Screenshot + coordinates only in this stage; the
  accessibility tree is a later stage if the screenshot approach proves too
  brittle.
- Persistent desktop sessions across agent runs (same as stage 1: session
  ends with the run; login persistence stays out, as in spec §7).

## 4. Phases (in order; each phase merges only when its acceptance passes)

### Phase 0 — Spike: pick the input backend (no production code)

- Survey the realistic backends against the repo's three OS targets and
  record the result as a decision note in the phase-0 PR:
  - Rust crates: `enigo`, `rdev` (simulate + listen; check current
    maintenance state, Wayland support, and license at spike time — do not
    trust this plan's snapshot).
  - OS-native fallbacks: `xdotool`/`ydotool` (Linux X11), XDG Desktop
    Portal RemoteDesktop (Wayland), Win32 `SendInput`, macOS Quartz
    `CGEvent` / AppleScript.
  - Criteria, in order: (a) works on Windows + macOS + Linux without a
    separate daemon the user must install; (b) testable headless via a fake
    backend; (c) no new network surface; (d) license compatible with the
    repo; (e) maintained.
- Measure on real machines: the box `zencode` (Linux, headless — expected to
  need Xvfb or a virtual display; record what works there), and one Windows
  and one macOS machine if available. Record versions and exact commands.
- Output: backend choice + rationale, per-OS capability matrix (what works /
  what needs a user-granted permission / what is impossible), and a
  go/no-go per OS. **If no backend satisfies (a) on an OS, that OS ships
  observe-only in this stage** — the plan does not pretend otherwise.
- Acceptance: decision note merged; the matrix has a row per OS with a
  measured result, not an assumption.

### Phase 1 — Observe: screenshot + window list (read-only)

- New file `crates/zen-tools/src/computer.rs` (mirrors `browser.rs`
  structure): `ComputerSession` + `ComputerScreenshotTool`
  (`computer_screenshot`: full screen / window id / region; PNG under the
  session work dir; returns path + size + dimensions, same contract as
  `browser_screenshot`) and `ComputerWindowsTool` (`computer_windows`:
  list windows with id, title, app, x/y/w/h, focused).
- Permissions: read-only tools, but `Plan` blocks them (same as stage 1
  read-only browser tools); `AskAll` asks. No auto-allow question arises
  for reads.
- Tests: unit tests with the fake backend (window list returns canned data;
  screenshot returns a fixed 1x1 PNG); a live test on a machine with a
  display, gated so headless CI skips it instead of failing.
- Acceptance: on a headed machine, screenshot file is a valid PNG of the
  reported dimensions and the window list contains the focused window; `cargo
  test --workspace`, `fmt`, `clippy -D warnings` green; docs added.
- Demo: agent lists windows and screenshots the desktop, then describes what
  it sees (same live-demo shape as stage 1's GOG page).

### Phase 2 — Input: mouse + keyboard (mutating)

- New tools: `computer_click` (x, y, button, click count), `computer_type`
  (text, optional target window), `computer_key` (named key / chord, e.g.
  `ctrl+c`), `computer_scroll` (x, y, delta), `computer_move` (x, y).
  Coordinates are absolute screen pixels; every call first takes a fresh
  screenshot or reuses the last one and reports which screenshot the
  coordinates refer to, so a stale screenshot cannot silently mis-click.
- Permissions: all five are mutating and **never auto-allowed in any mode**,
  copying `browser_click`/`browser_type` exactly: `is_computer_mutating()`
  classifier, `Plan` blocks, `AcceptEdits`/`BypassPermissions`/`DontAsk`
  still ask, suggested rules (`ComputerClick`, `ComputerType`,
  `ComputerKey`, `ComputerScroll`), audit log (tool, target window title,
  decision, mode — never the typed text). A separate explicit approval is
  required before any call whose target is a password field or a destructive
  control (same "submit / destructive needs its own approval" rule as spec
  §4 point 9); the first version detects this heuristically from the
  focused window title + the element under the cursor only if the backend
  exposes it, otherwise it asks on every mutating call and records the
  limitation.
- Safety hard rules: no typing into a password field without a separate
  approval; no clicking a control whose label hints at a destructive action
  ("Delete", "Buy", "Pay", "Send", "Format", … — reuse the
  `text_hints_destructive` heuristic from `browser.rs`) without a separate
  approval; every mutating call is logged with coordinates + target window.
- Tests: fake backend records the exact input events, so tests assert the
  exact sequence (move → click at x,y; type text verbatim) without a real
  display. Timing: no wall-clock ceilings in tests — the #622 lesson (tests
  that fail only under parallel load because of 5s/60s ceilings) applies
  here: injected input waits on the backend's acknowledgement, not on a
  fixed sleep.
- Acceptance: scripted sequence (open a text editor, type a known string,
  screenshot, read back the text from the screenshot or the file) passes on
  a headed machine; fake-backend tests assert exact event sequences; CI
  green.
- Demo: agent opens the OS text editor (or Notepad on Windows), types a
  sentence, screenshots the result. Deterministic, no network, no account.

### Phase 3 — Windows and apps

- New tools: `computer_launch` (app name or path; returns window id),
  `computer_focus` (window id), `computer_close` (window id; asks
  separately if the window has unsaved changes — best effort; if the
  backend cannot tell, it always asks).
- Per-OS implementation behind one trait; Phase 0's matrix decides which
  OS gets a real implementation and which stays observe-only.
- Acceptance: launch → focus → screenshot shows the launched app focused;
  close returns the window to the closed state; CI green.
- Demo: launch calculator (or the platform equivalent named in the phase
  PR), compute `2+3`, screenshot the result.

### Phase 4 — Stretch (only if Phases 1–3 are merged and green)

- Clipboard read/write tool (`computer_clipboard`), drag (`computer_drag`:
  press → move → release as one tool call so the sequence cannot be split
  by an approval prompt), multi-monitor geometry reporting.
- Each stretch item is its own small PR with its own acceptance; none of
  them blocks the stage-2 close.

## 5. Proposed tool surface (stage 2, v1)

| Tool | Read-only | Permission |
|---|---|---|
| `computer_screenshot` | yes | allow (Plan blocks, AskAll asks) |
| `computer_windows` | yes | allow (Plan blocks, AskAll asks) |
| `computer_move` | no | always ask, every mode |
| `computer_click` | no | always ask, every mode |
| `computer_scroll` | no | always ask, every mode |
| `computer_type` | no | always ask, every mode |
| `computer_key` | no | always ask, every mode |
| `computer_launch` | no | always ask, every mode |
| `computer_focus` | no | always ask, every mode |
| `computer_close` | no | always ask, every mode |

Rationale for "always ask": desktop input can act on any app — mail,
banking, system settings — not just one browser tab. Stage 1's
"never auto-allow mutating browser tools" is the floor; desktop input is
strictly more powerful, so it gets the same treatment, not a weaker one.
Whether a narrower auto-allow (e.g. allow clicks only inside a window the
agent itself launched) is safe is Q4 for the Leader.

## 6. Permissions and safety (extension, not redesign)

- Add `is_computer_mutating()` next to `is_browser_mutating()` and wire it
  into the same decision points in `permissions.rs` (Plan block, AskAll,
  Bypass/DontAsk carve-outs, `is_edit_tool` for the ACP prompter).
- Suggested rules: `ComputerClick`, `ComputerType`, `ComputerKey`,
  `ComputerLaunch`, `ComputerFocus`, `ComputerClose`, so users can write
  `deny ComputerType` etc. in settings.
- Audit: every computer tool call logs tool, target window/app, decision,
  mode. Never log typed text, clipboard content, or screenshot pixels.
- Destructive / submit actions need a separate approval even when the tool
  itself was already approved (stage-1 §4 point 9, applied to the desktop).
- Sandbox interaction (open question, Q6): the Linux Landlock/seccomp sandbox
  may block the syscalls a screen-capture or input backend needs. Phase 1
  must record whether the sandboxed agent can capture/inject at all, and if
  not, whether the desktop session runs outside the sandbox — with the
  security consequence stated in the phase PR, not silently.
- No credential handling: the tools never read stored passwords, never touch
  the OS keychain, and never type into a password field without the separate
  approval above. Login persistence stays out of scope (§3).

## 7. Test strategy

- Fake backend trait: all OS calls go through one trait (`InputBackend` /
  `ScreenBackend`); production code uses the Phase-0 backend, tests use a
  fake that records calls and returns canned screens/windows. No test spawns
  a real display unless explicitly gated (`#[ignore]` + headed-machine run).
- Determinism rules (from #622): no fixed sleeps as synchronisation; wait
  on backend acknowledgement; no wall-clock ceilings below 60s in tests;
  report elapsed time in any timeout panic.
- CI: `fmt`, `clippy -D warnings`, `cargo test --workspace` on the
  existing jobs; headed live tests run manually on a headed machine and are
  recorded in the phase PR (machine, OS, backend, result) — the same
  evidence shape as stage 1's spike log.
- Mutants: new logic follows the repo's mutation-testing practice; pure
  coordinate/geometry helpers get unit tests with hard-coded values.

## 8. Risks

1. **Wayland may refuse global input injection.** On Wayland, synthetic
   input normally requires the XDG Desktop Portal RemoteDesktop flow, which
   shows a system dialog the user must accept per session. If the portal
   flow is the only path, Linux/Wayland input is "ask the user once per
   session via the OS dialog" — acceptable, but it must be measured in
   Phase 0, not assumed.
2. **macOS needs Accessibility permission (TCC).** `CGEvent` input
   injection fails silently without it. The agent must detect the missing
   permission and tell the user exactly where to grant it
   (System Settings → Privacy & Security → Accessibility), not fail with a
   generic error.
3. **Windows UIPI.** A non-elevated agent cannot send input to an elevated
   window. Same treatment: detect, report, do not silently mis-click.
4. **Stale screenshots mis-click.** Mitigated by §4 Phase 2 (coordinates
   are tied to a named screenshot), but the model can still act on an
   outdated picture. The tool result always states the screenshot's age.
5. **Token cost of screenshots.** A 1920×1080 PNG per observation is
   heavy in model context. The screenshot tool downscales by default
   (exact default is a Phase-1 decision, recorded in the PR) and supports
   region capture so the model can look at a small area.
6. **Scope creep into a second browser.** The desktop must not become a
   way to bypass stage-1's network controls (e.g. launching a browser and
   clicking through to a private-network address). The plan keeps the
   browser network rules intact: computer-use does not re-implement
   navigation, and any URL opened via `computer_launch` goes through the
   same target check as `browser_navigate` where applicable.
7. **Flaky timing.** Covered in §7 (the #622 lesson).

## 9. Sequencing and dependencies

- Order: Phase 0 (spike) → Phase 1 (observe) → Phase 2 (input) →
  Phase 3 (windows/apps) → Phase 4 (stretch). Each phase is 1–2 PRs,
  one branch per PR, Leader opens the PR (seat cannot, 403).
- Depends on: stage-1 code as-is (no stage-1 changes needed except the
  permissions wiring in §6, which is part of Phase 2).
- Independent of: #622/#643 follow-ups, the Renovate removal, the ACP
  permission-mode work already merged. No shared files with in-flight work
  except `permissions.rs` and the default tool list.
- Estimated shape (not a time promise): Phase 0 is a spike + decision note;
  Phases 1–3 are each one focused PR. If Phase 0 finds an OS
  unimplementable, that OS is dropped from the phase scope by a Leader
  decision rather than by silent omission.

## 10. Open questions for the Leader (decide before code)

1. **First OS?** Windows-first (product direction) or Linux-first (the dev
   box and CI are Linux; the spike is cheapest there)? The phase order
   above assumes the spike covers all three and implementation starts with
   the Leader's pick.
2. **Demo machine for headed acceptance?** Headed tests need a real
   desktop. Options: Zen's Windows PC, a headed VM, or Xvfb on the box
   (Xvfb gives pixels but no real apps). Who provides it, and is a
   screen-sharing check acceptable for the demo?
3. **Tool surface: is the §5 table the right v1?** In particular, is
   `computer_launch` in v1, or does launching stay with `BashTool` and
   stage 2 only drives already-open windows?
4. **Auto-allow for self-launched windows?** May the agent click/type
   without asking inside a window it launched itself in the same session,
   or is every mutating call always-ask with no exception?
5. **Password fields in other apps?** Is typing into a password field
   outside the browser allowed with a separate approval, or denied outright
   in this stage?
6. **Sandbox vs desktop session?** If the Linux sandbox blocks capture /
   injection, does the desktop session run outside the sandbox (state the
   security consequence), or does Linux stay observe-only?
7. **ACP advertising?** Are the `computer_*` tools advertised to ACP
   clients (the 4 advertised permission modes), or CLI-only like some
   existing tools? Stage 1's browser tools set the precedent — confirm it
   still holds.
8. **Screenshot budget?** Default downscale / max dimension for
   `computer_screenshot`, and whether region capture is in v1 or deferred.

## 11. Status

- [ ] Leader approves this plan (or requests changes)
- [ ] Phase 0 — spike + backend decision note
- [ ] Phase 1 — observe (`computer_screenshot`, `computer_windows`)
- [ ] Phase 2 — input (mouse/keyboard, always-ask)
- [ ] Phase 3 — windows/apps
- [ ] Phase 4 — stretch (clipboard, drag, multi-monitor)
