# Browser Agent — Spec (Stage 1)

- Status: **spec + spike, not yet implemented**. Leader review: spec
  **CONDITIONAL PASS** (Telegram message 32706, 09/12/2026) — fix 6 points
  (a)–(f) in sections 3.3, 6.8, 2.5/6, 6, 1/4 and settle section 9, then the
  Leader re-checks; implementation waits for the scope decision at the 19:30
  handover on 09/12/2026, no self-merge.
- Branch: `dev/browser-agent-spec`, base `origin/main` at `6986330` (27/11/2026).
- Assignment: ZC Leader, Telegram message 25353, 13:13:20 UTC 27/11/2026.
- Order settled by Zen: **browser agent first, computer-use after**.
- Accompanying spike: `examples/browser-cdp-spike/` (runs on the box, see section 8).
- Post-review fixes: Z Tester independent review (Telegram message 25382),
  Leader assigned the fixes (message 25385) — fmt the spike, re-run the spike,
  state Chromium explicitly, add whole-session network control + separate
  approval for submit/destructive actions + safe selector serialization.

## 1. Current state

ZenCore currently only has one-way WebFetch/WebSearch reads
(`crates/zen-tools/src/builtin.rs`: `WebFetchTool`, `WebSearchTool` — the spec
records only file names and function/struct names, not absolute line numbers,
because line numbers drift with every code change). Neither can act on the web:
no clicking, no form filling, no JS execution, no login, no reading of
JS-rendered content. WebFetch uses reqwest, 10s timeout, 5MB cap, blocks private
networks via `check_fetch_target`, accepts only `http(s)`.

Direction: drive headless Chromium over CDP (Chrome DevTools Protocol) as tools
inside the agent loop. One browser session lives inside the agent session; each
tool call is one or more CDP commands.

## 2. Tool surface

Six new tools, placed in `zen-tools` next to WebFetch/WebSearch, all implementing
the `zen_core::Tool` trait (`name`, `description`, `parameters_schema`,
`is_read_only`, `call` — `crates/zen-core/src/lib.rs`). Names follow PascalCase
like the existing tools.

### 2.1 `browser_navigate` — read (read-only)

| Parameter | Type | Required | Description |
|---|---|---|---|
| `url` | string | yes | Absolute `http(s)` URL. Upgrade `http` to `https` like WebFetch (`upgrade_scheme`). |
| `wait_until` | string | no | `load` (default) or `networkidle`. `load` returns immediately; `networkidle` waits until 500ms pass with no network requests. |
| `timeout_ms` | integer | no | Default 30000, maximum 120000. |

Returns: final URL after redirects, HTTP status, `title`, `innerText` length.
Every redirect hop is re-checked with `check_fetch_target` like the initial URL
(section 6, point 9): a redirect to a private network is blocked, navigation
does not continue. Errors: invalid URL, timeout, page returns an HTTP error,
target closed.

### 2.2 `browser_click` — state-changing (mutating)

| Parameter | Type | Required | Description |
|---|---|---|---|
| `selector` | string | yes | CSS selector, exactly one element. |
| `timeout_ms` | integer | no | Default 10000. |

Flow: `Runtime.evaluate` finds the element (`document.querySelector`), scrolls it
into the viewport, `Input.dispatchMouseEvent` clicks at the center of the
bounding box. Returns: selector, text of the clicked element, URL after the click
(if it navigated). Errors: element not found, element not visible/not clickable,
timeout. Does not click a `type=password` element or the submit button of a login
form in stage 1 — typing into a password field is banned outright in this stage
(section 5, Leader decision in section 9), so submitting a login form does not
run either.

### 2.3 `browser_type` — state-changing (mutating)

| Parameter | Type | Required | Description |
|---|---|---|---|
| `selector` | string | yes | CSS selector of an `input`/`textarea`/contenteditable. |
| `text` | string | yes | Text to type. |
| `submit` | boolean | no | Default `false`. `true` = press Enter after typing. |
| `timeout_ms` | integer | no | Default 10000. |

Flow: focus the element, `Input.insertText` (no per-key typing unless the page
requires key events — then use `Input.dispatchKeyEvent`). Returns: selector,
length typed (content is not echoed back). **Stage 1 bans typing into password
fields outright** (Leader decision in section 9): a selector pointing at
`type=password` or a password field makes the tool refuse immediately, with no
approval round opening it; and typed content is never logged or returned
(section 6).

### 2.4 `browser_content` — read (read-only)

| Parameter | Type | Required | Description |
|---|---|---|---|
| `selector` | string | no | Absent = the whole `document.body.innerText`. Present = innerText of that element. |
| `max_chars` | integer | no | Default 20000, maximum 100000. Over the cap it truncates and states that it truncated. |

Returns text after JS has run (this is exactly where it differs from WebFetch).
Error: selector not found.

### 2.5 `browser_screenshot` — read (read-only)

| Parameter | Type | Required | Description |
|---|---|---|---|
| `selector` | string | no | Absent = capture the viewport. Present = capture exactly the element bounding box. |
| `full_page` | boolean | no | Default `false`. `true` = capture the whole page (`captureBeyondViewport`). |

Returns: path of the PNG file saved in the session working directory (no base64
embedded in the tool result — large images overflow the context), with the file
size and viewport size. Errors: target closed, element not seen. **Retention**:
a screenshot lives only in the session directory and is deleted with the session
when the agent session ends (at the same time as the temporary `--user-data-dir`
in section 3.3); screenshots are not kept across sessions and not copied to
another directory unless the user explicitly asks.

### 2.6 `browser_wait` — read (read-only)

| Parameter | Type | Required | Description |
|---|---|---|---|
| `selector` | string | no | Wait for an element to appear. Absent, wait for `timeout_ms`. |
| `text` | string | no | Wait for text to appear in `innerText`. Use only one of the two: `selector` or `text`. |
| `timeout_ms` | integer | no | Default 10000, maximum 60000. |

Returns: which condition was satisfied, actual wait time. On timeout it returns a
clear error (it does not silently return the old page).

### 2.7 Common rules

- One session = one browser + one default tab. The first tool call
  (`browser_navigate` or any other tool) initializes the session lazily; the
  session closes when the agent session ends.
- Each tool call has its own `timeout_ms`; past the limit the pending CDP command
  is cancelled so the agent does not hang.
- Every CDP error returns as `Error: <tool>: <reason>` like the WebFetch
  convention, never a panic.
- An invalid selector (bad CSS syntax) returns an error immediately and is not
  sent down to CDP.

## 3. CDP client: choose raw CDP over WebSocket

### 3.1 Options measured for real on box `zencode` on 27/11/2026

Box: cargo 1.99.0, rustc 1.99.0, system Chromium 155.0.8059.79 (see section 8).
`cargo fetch` downloads from crates.io (the `crates.io` API returns 403 but
`index.crates.io` and `static.crates.io` return 200 — fetch still works).

| Criterion | A. Raw CDP over `tokio-tungstenite` | B. `chromiumoxide` 0.7.0 | C. `headless_chrome` 1.x |
|---|---|---|---|
| Measured version | `tokio-tungstenite 0.26.2` + `tungstenite 0.26.2` | `0.7.0` (+ `chromiumoxide_cdp 0.7.0`, `_pdl 0.7.0`, `_types 0.7.0`) | `1.0.22` (resolves on the box) |
| Packages in the probe project's `Cargo.lock` | 65 (probe `/tmp/cdp-probe`) | 190 (probe `/tmp/cdp-probe2`, lock 1847 lines) | 139 (probe `/tmp/cdp-probe3`) |
| Runtime | tokio — the same runtime ZenCore already uses | async-std by default; tokio requires enabling the `tokio` feature (docs.rs: "By default chromiumoxide is configured with async-std") | synchronous (blocking), spawns its own thread + channel |
| API | Hand-written JSON messages per protocol 1.3; only the domains needed: `Page`, `Runtime`, `Input` | High-level API, fully typed CDP (code generated from PDL in `chromiumoxide_cdp`'s build.rs) | Simple synchronous API (`Browser::default`, `new_tab`) |
| Browser binary | Uses system Chromium, downloads nothing extra | Finds an installed Chromium by default; has a `fetcher` that downloads its own build if the feature is enabled (docs.rs) | Finds/downloads Chromium itself if missing |
| Maintenance | `tokio-tungstenite`/`tungstenite` actively maintained | Maintained (0.7.0 latest at measurement time); a fork `spider_chromiumoxide_cdp 0.7.1` exists | Few major updates recently; dev.to calls it "less maintained" |
| Risk | We own event parsing and id matching | Heavy build (PDL codegen), API changes across majors; the handler task must be polled continuously (`Browser::launch` returns `(browser, handler)`) | Synchronous API blocks the agent's async thread; less typed CDP than B |

Sources: `docs.rs/crate/chromiumoxide_cdp/0.7.0` (API description, fetcher,
generated code), `cargo tree -p chromiumoxide` run on the box, `cargo fetch` of
all three options.

### 3.2 Conclusion: choose A — raw CDP over `tokio-tungstenite`

- Same existing stack: ZenCore already uses tokio 1.x + serde_json; this adds only
  2 small crates (`tokio-tungstenite 0.26.2`, `tungstenite 0.26.2`), no second
  runtime.
- No external browser download: uses exactly the verified system Chromium
  (155.0.8059.79), avoiding a fetcher pulling an unknown binary onto the box —
  matching the free-only rule and the safety policy.
- Enough for the 6 tools in section 2: only 3 CDP domains are needed
  (`Page.navigate`/`Page.captureScreenshot`, `Runtime.evaluate`,
  `Input.dispatchMouseEvent`/`insertText`). Fully typed CDP is excess at this
  stage.
- The spike at `examples/browser-cdp-spike/` proves A works for real (section 8).
- Fallback: if broad typed CDP is needed later (network interception, console log,
  ...), switch to B (`chromiumoxide` 0.7.0, `tokio` feature) — the tool interface
  in section 2 does not change, only the client layer underneath.

### 3.3 Client design (implement later)

- New module at `crates/zen-tools/src/browser.rs` (Leader decision in section 9,
  message 32706 — no separate crate at this stage): a `BrowserSession` struct
  holding the `Child` (Chromium process), `WebSocketStream`, `next_id`, and an
  event buffer.
- Startup: find the binary in the order `CHROMIUM_BIN` (env) → `which chromium` →
  `which google-chrome`; flags: `--headless=new --disable-gpu
  --disable-dev-shm-usage --remote-debugging-port=<free port> --user-data-dir=<dedicated temp>`.
  The free port is obtained by binding `127.0.0.1:0` and releasing it.
- **`--no-sandbox` — the biggest risk, NOT used by default** (point (a) of the
  Leader review, message 32706): try without the flag first; `--no-sandbox` may
  only be added when the runtime environment provably requires it (sandbox startup
  failure with proving logs), and when the flag is kept the reason must be stated
  in this spec and recorded in `docs/known-issues.md`; do not run the browser
  agent on a box holding sensitive data before A1 is fixed. Verified 09/12/2026 on
  box `zencode`: `chromium --headless=new --disable-gpu --disable-dev-shm-usage
  --dump-dom about:blank` exits 0 without `--no-sandbox` (Chromium 155.0.8059.79)
  — the current box does not require this flag, so the implementation drops it.
- HTTP handshake: poll `GET /json/version` until 200 (max 30s) → `PUT /json/new`
  creates a target → take `webSocketDebuggerUrl` → connect the WebSocket.
- Sending commands: JSON `{id, method, params}`; wait for the message with the
  same `id`; events (`method`, no `id`) go into the buffer for `browser_wait` and
  the `Page.loadEventFired` wait to read later.
- Cleanup: close the WebSocket, kill the process, delete the temporary
  `--user-data-dir` when the session ends.
- A session only talks to `127.0.0.1`; remote-debugging is never opened outward.

### 3.4 Safe selector serialization for `Runtime.evaluate`

- **String-built JS is banned**: never do
  `format!("document.querySelector('{selector}')")` or similar concatenation with
  an agent-supplied selector/text — a selector containing `'` breaks the syntax,
  and agent data could become arbitrary JS running on the page.
- **The correct way (the only one)**: pass data through CDP JSON parameters and
  let the JSON encoder handle escaping:
  - `Runtime.callFunctionOn` with `functionDeclaration` a fixed string in code
    (`function(sel) { return document.querySelector(sel); }`, containing no agent
    data) and `arguments: [{"value": selector}]` — the selector travels in a JSON
    value, not in code.
  - Or `Runtime.evaluate` with `expression` a fixed template + a string literal
    JSON-encoded with `serde_json::to_string(selector)` (escaping quotes,
    backslashes, and newlines itself), never `format!` directly on raw data.
- **Validate the selector first**: check CSS selector syntax on the Rust side
  before sending it down to CDP (a bad selector returns an error immediately,
  section 2.7); `querySelector` returning `null` reports "element not found" and
  evaluates no further.
- **Typed text is data too**: `browser_type` passes text through
  `Input.insertText` (`text` is a JSON parameter); text is never embedded into
  `Runtime.evaluate`.
- The spike `examples/browser-cdp-spike/` currently only evaluates fixed strings
  in code (`document.querySelectorAll('.quote').length`, `document.readyState`,
  ...), so it does not hit this bug; the rule above is mandatory when implementing
  the real tools that take selectors from the agent.

## 4. Permissions model: wire into the permissions gate under construction

Existing gate: `PermissionMode` with 6 modes (`crates/zen-core/src/lib.rs`):
`Default`, `AcceptEdits`, `Plan`, `BypassPermissions`, `DontAsk`, `AskAll`. ACP
advertises only 4 modes (`Default`, `Plan`, `AcceptEdits`, `AskAll`);
`bypassPermissions` and `dontAsk` are never advertised. Decisions go through
`RulePermissions` (`crates/zen-tools/src/permissions.rs`): `allow` / `ask` /
`deny` + `is_edit_tool` (`permissions.rs`) + `tool_is_read_only` (`builtin.rs`,
currently listing `WebFetch`, `WebSearch` as read-only).

Classification of the 6 new tools:

| Tool | `is_read_only` | Default (`Default` mode) | Reason |
|---|---|---|---|
| `browser_navigate` | true | allow | Only reads public pages; blocks private networks like WebFetch |
| `browser_content` | true | allow | Only reads rendered text |
| `browser_screenshot` | true | allow | Only writes a PNG file in the session directory |
| `browser_wait` | true | allow | Only waits, changes no state |
| `browser_click` | false | ask in every mode, never auto-allowed | Can trigger actions on a page (buy, delete, send); submit or destructive actions need separate approval (point 9) |
| `browser_type` | false | ask in every mode, never auto-allowed | Puts data into a page; especially sensitive for password fields; submit needs separate approval (point 9) |

Detailed rules:

1. **`Plan` mode**: every browser tool (including read-only ones) is blocked —
   plan mode allows neither state-changing tools nor external reads, matching the
   existing rule in `permissions.rs`.
2. **`AskAll` mode**: every browser tool asks, including read-only ones.
3. **`AcceptEdits` mode**: `browser_click`/`browser_type` are NOT auto-allowed —
   they still ask as in `Default` mode (point 9 below). `AcceptEdits` only waives
   asking for file edits; it does not apply to browser actions; login actions
   still go through their own gate (point 5 below).
4. **`BypassPermissions` / `DontAsk`**: never auto-allow
   `browser_click`/`browser_type` — even when these modes skip asking for other
   tools; the same holds for login or submitting a form with credentials. The
   other browser tools (read-only) follow the gate's general rules.
5. **Suggested rules** (`suggested_rule`/`suggested_rules` in `permissions.rs`):
   add `BrowserClick`, `BrowserType`, `BrowserLogin` so users can write
   `allow`/`ask`/`deny` rules in settings, e.g. `deny BrowserLogin` blocks every
   login.
6. **Extend `is_edit_tool`**: add `browser_click`, `browser_type` to the edit
   group so the ACP prompter maps `session/request_permission` correctly (today
   only `Edit|Write|MultiEdit|NotebookEdit`).
7. **Per origin**: `ask`/`deny` rules can attach to a host (e.g. ask only when
   clicking on an unfamiliar host, allow clicks on an approved host). The
   implementation states the host clearly in the permission prompt: tool,
   selector, host, action.
8. **Audit**: every browser tool run through the permissions gate logs: tool,
   host, decision (allow/ask/deny), mode — never typed content or cookies.
9. **Submit and destructive actions need separate approval**:
   `browser_click`/`browser_type` are never auto-allowed in any permission mode —
   including `AcceptEdits`, `BypassPermissions`, `DontAsk` (see points 3, 4
   above). Two cases always need their own user approval round, not merged into
   the approval of a previous tool call: (a) form submit (`browser_type` with
   `submit: true`, or clicking a submit button); (b) destructive or irreversible
   actions (delete, cancel, buy, send money, send data outward). The permission
   prompt must state the concrete action (which form is submitted,
   what is deleted/bought/sent, and to where) so the user approves the actual
   task, not blindly.

## 5. Login and form submit (sensitive state-changing actions)

- **No automatic login — stage 1 bans typing passwords outright** (Leader decision
  in section 9, message 32706): `browser_type` into a `type=password` field is
  refused immediately in every mode, and no manual approval round can open it at
  this stage; `browser_click` on the submit button of a form containing a
  password field does not run either. The `BrowserLogin` kind stays in the rule
  table so users can write `deny BrowserLogin` as a hard block, and so a later
  stage (if the Leader decides to open approved login) can wire in without
  changing the tool surface.
- Credentials never sit in a tool call: the agent does not receive passwords/tokens
  through tool parameters. If a page requires login, the tool returns an error
  instructing the user to log in manually, and the agent continues from that
  logged-in session (the later computer-use stage examines this more deeply —
  outside this spec's scope).
- No login cookies/sessions are stored on disk outside the session's temporary
  `--user-data-dir`; that directory is deleted when the session ends. Cookies are
  never exported into a tool result.
- Submitting a form without credentials (search, filter, send feedback): still
  needs separate approval per section 4 point 9 — asks in every mode, no allow by
  rule. It differs from a credential submit only in not passing the
  `BrowserLogin` gate.

## 6. Safety policy

1. **No credentials in logs**: do not log `browser_type` content when the target
   is a password field; `browser_click` logs record only selector + host, never
   secret-bearing text; the `browser_type` tool result returns only the length,
   never echoes content.
2. **No automatic login** (section 5). Do not store tokens/cookies in plain files,
   do not send them to Telegram/Notion.
3. **`http(s)` only**: like WebFetch, refuse `file://`, `chrome://`, `data:` as
   navigation targets from tools (the spike's internal use of `about:blank` is
   fine; it does not go through a tool).
4. **Block private networks**: reuse WebFetch's `check_fetch_target` for
   `browser_navigate` — block `localhost`/private IPs unless
   `allow_private_network` is explicitly enabled in the session.
5. **Isolated sessions**: each agent session uses its own temporary
   `--user-data-dir`, deleted afterwards; never share the user's browser profile.
6. **Resource limits**: at most 1 browser + 1 tab per session at this stage;
   default timeouts per section 2; a reasonable viewport size cap for
   screenshots; a character cap for `browser_content`.
7. **No arbitrary JS from the agent**: the agent has no `browser_evaluate` tool
   running arbitrary JS at this stage — only the structured operations in
   section 2. (If needed later, that is a separate Leader decision, because
   arbitrary JS = code execution on the page.)
8. **CDP loopback only**: remote-debugging binds `127.0.0.1`, random port, never
   exposed. **Do not run a browser session on a box where untrusted processes run
   at the same time** (point (b) of the Leader review, message 32706): loopback
   CDP is still reachable by other local processes, so a box running untrusted
   code does not open browser sessions.
9. **Whole-session network request control**: checking only the initial URL in
   `browser_navigate` is not enough — redirects and subrequests (scripts,
   XHR/fetch, images) can still reach private networks. Enable CDP-level blocking
   for the whole session as soon as the session opens: use `Fetch.enable`
   (pattern `*`, `requestStage: Request`) or `Network.setRequestInterception`,
   aborting every request that WebFetch's `check_fetch_target` refuses
   (localhost/private IPs/metadata endpoints), including requests arising after
   redirects. A blocked request makes the tool return a clear error and log the
   host + block reason; it never retries through another route. When `navigate`
   meets a redirect, every destination URL is re-checked before being followed.
10. **Safe selector serialization** (see section 3.4): never build JavaScript
    strings with agent-supplied data.
11. **Download handling** (point (d) of the Leader review, message 32706):
    downloads from pages are blocked by default (clicking a download link writes
    no file to the user's disk). Only when the user approves that specific
    download separately may it download into the session directory, with a file
    size cap (default 50MB; over the cap the download is cancelled and a clear
    error returned); downloaded files are deleted with the session like
    screenshots (section 2.5), never opened/run automatically, and the tool
    result returns only the file name + size + path inside the session directory.
12. **Screenshots are deleted with the session** (point (c) of the Leader review,
    message 32706): see the retention rule in section 2.5 — screenshots do not
    outlive the agent session.

## 7. Implementation roadmap (for the Leader to assign later)

1. Raw CDP client (`browser.rs`): startup, handshake, send commands, wait for
   events, cleanup. With unit tests against a fake CDP server (fake WebSocket on
   loopback).
2. The 4 read-only tools (`navigate`, `content`, `screenshot`, `wait`) + tests on
   a public JS page.
3. The 2 mutating tools (`click`, `type`) + permissions gate wiring per section 4
   + permission-prompt tests.
4. Stage-1 password-typing ban + `BrowserLogin` deny rule + log redaction
   (sections 5, 6) + regression tests: `browser_type` into a password field is
   refused immediately and never leaks into logs; downloads are blocked by
   default, an approved download lands in the session directory under the cap and
   is deleted with the session.
5. Whole-session network request control (section 6 point 9) + safe selector
   serialization (section 3.4) + regression tests: a request to a private IP is
   aborted, a selector containing a quote cannot break the expression.
6. Tool docs (`docs/tools/browser-*.md`) following the `docs/tools/webfetch.md`
   template.

Out of scope for this stage: computer-use (desktop control), long-lived login
session storage, multi-tab, arbitrary JS execution.

## 8. Verification environment + spike

Measured for real on box `zencode` on 27/11/2026:

- Chromium: `155.0.8059.79` (`chromium --version`), Debian package
  `155.0.8059.79-1~deb13u1` on `trixie` (`apt-cache policy chromium`); a newer
  candidate `156.0.8078.79-1~deb13u1` is available but was NOT upgraded to in the
  spike. Installed on the box: `sudo apt install chromium` (package `chromium`,
  not snap, not `chromium-browser`). `/json/version` returns
  `Protocol-Version: 1.3`, `V8-Version: 15.5.35.23`.
- **Re-run after review (27/11/2026 ~21:26 Asia/Saigon)**: same Chromium
  `155.0.8059.79` (box `zencode`, not upgraded), spike re-run exit 0, screenshot
  reproduced at exactly **75878 bytes**, SHA256
  `e03d93385e708c609110fb4f9c6380f656b0478a81e7e842467b44feb1f6b33d` (matches the
  committed image, identical across 2 re-runs) — see `RUN_LOG.md`. Z Tester
  re-ran on another machine and got 77077 bytes, SHA256
  `5988988d1a6b2cbf34c4b881f785eef4b7ea77273ff24379e5ff5b4b2ca3708e`, with Chromium
  `154.0.8037.57`: screenshots **depend on the Chromium version** (rendering
  differs between builds), so a screenshot SHA is meaningful only together with
  the exact Chromium version. **How to verify the version** (record all three in
  `RUN_LOG.md` on every re-run): `chromium --version`, the
  `CDP: browser=Chrome/<ver>` line in the run log, and `apt-cache policy chromium`
  (the installed Debian package). On a Chromium upgrade, re-run the spike and
  update to the new SHA — never keep the old SHA.
- Rust: cargo 1.99.0, rustc 1.99.0.
- Spike: `examples/browser-cdp-spike/` — a standalone crate (its own `[workspace]`
  to stay separate from the main workspace), using `tokio-tungstenite 0.26.2` +
  `serde_json` + `reqwest 0.12` + `base64 0.22`. Run:
  `cargo run --release` inside `examples/browser-cdp-spike/`.
  The spike starts system Chromium, navigates to `https://quotes.toscrape.com/js/`
  (a public page whose content appears only after JS runs), counts `.quote` after
  JS, reads `innerText`, and captures a real PNG screenshot. See
  `examples/browser-cdp-spike/README.md` and `RUN_LOG.md` for the real run results
  (screenshot path + size).
- **Real run result (27/11/2026 ~20:40 +07, exit 0)**: release build 29.73s;
  Chromium 155.0.8059.79, CDP protocol 1.3, V8 15.5.35.23; navigated to
  `https://quotes.toscrape.com/js/`, load event fired, `readyState=complete`,
  jQuery loaded, **10 quotes rendered by JS**, `innerText` 1499 characters
  (excerpt: Einstein, J.K. Rowling); screenshot
  `examples/browser-cdp-spike/screenshot.png`, **75878 bytes**, PNG 1280x713,
  SHA256 `e03d93385e708c609110fb4f9c6380f656b0478a81e7e842467b44feb1f6b33d`;
  PNG decode verified 184 distinct colors in the sample — a real render.
  Full details in `examples/browser-cdp-spike/RUN_LOG.md`.
- The spike page is public only: no credentials, no login.

## 9. Leader decisions (Telegram message 32706, 09/12/2026)

1. The browser module lives at `crates/zen-tools/src/browser.rs` (no separate
   crate at this stage).
2. **Typing into password fields is banned in stage 1** — no per-case manual
   approval (sections 2.3, 5).
3. Screenshots are stored in the session directory and deleted with the session
   (section 2.5, section 6 point 12).
4. `browser_evaluate` (arbitrary JS execution) **stays banned** — no such tool in
   stage 1 (section 6 point 7).
