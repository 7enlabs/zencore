# Decision note: computer-use stage 2, Phase 0 — input + capture backends

- Date: 2026-12-01. Seat: ZC Developer. Assignment: Leader, Telegram tin 28023, 01/12/2026.
- Plan: `docs/plans/PLAN-computer-use-ch2.md` (PR #647, merged as `d4e6e66`).
- Status: spike only, no production code. This note is the Phase 0 output; Phase 1–3 start
  only after the Leader approves the choices below.

## Decision

- **Input injection: `enigo` 0.6.1 (MIT).**
- **Screen / window capture: `xcap` 0.9.11 (Apache-2.0).**
- Both behind one trait each (`InputBackend`, `ScreenBackend`) in `crates/zen-tools`,
  so the choice can be swapped per OS without touching the tools. Tests use a fake
  backend that records calls and returns canned screens/windows (plan §7).

## What was verified (measured 2026-12-01, not assumed)

Versions, licenses and release dates are from the crates.io API on 2026-12-01:

| Crate | Latest | License | Last release | Downloads |
|---|---|---|---|---|
| `enigo` | 0.6.1 | MIT | 2025-08-28 | 4.4M |
| `rdev` | 0.5.3 | MIT | 2023-06-26 | 0.9M |
| `rdevin` (rdev fork) | 0.1.0 | MIT | 2025-05-10 | — |
| `xcap` | 0.9.11 | Apache-2.0 | 2026-11-28 | 3.2M |
| `scap` | 0.1.0-beta.1 | MIT | 2025-08-04 | 78K |
| `mouse-keyboard-input` | 0.9.1 | MIT OR Apache-2.0 | 2024-06-07 | — |

Repo state on `origin/main` (`d4e6e66`, fetched 2026-12-01 on box `zencode`):
- `Cargo.lock` contains no `enigo`, `rdev`, `xcap`, `screenshots` or `scap`.
- No `target_os = "windows"` anywhere in `crates/` — zero Windows-native code paths today.
- Workspace edition is 2024, license MIT, no `rust-toolchain` file — `xcap` 0.9.11
  (edition 2024) is edition-compatible; Apache-2.0 as a dependency of an MIT project
  is the standard Rust combination, not a blocker.

### Linux/X11 — measured on box `zencode` (Debian 13 trixie, x86_64, headless)

- Toolchain: rustc/cargo 1.99.0. No display server running (`XDG_SESSION_TYPE=tty`).
- `Xvfb`, `xvfb-run`, `xdotool`, `xprop`, `xwininfo`, `scrot` are installed.
- `enigo` 0.6.1 (default features, `x11rb` backend): builds clean with **no system
  library** installed. Probe under `Xvfb :96` (1280x800):
  `Enigo::new` OK, `move_mouse(100, 100, Abs)` OK, `location()` read-back `100 100`,
  click OK, `text("hi")` OK. Without `DISPLAY`, `Enigo::new` fails cleanly with
  `EstablishCon("no successful connection")` — detectable, not silent.
- `xcap` 0.9.11: needs the documented Debian dev libs. They were **absent** on the box
  (only `pkg-config` present; runtime `libxcb1`, `libxrandr2`, `libdbus-1-3`,
  `libwayland-client0` present, `libpipewire-0.3-0`/`libegl1` absent) and were
  installed for this spike with
  `apt-get install pkg-config libclang-dev libxcb1-dev libxrandr-dev libdbus-1-dev
  libpipewire-0.3-dev libwayland-dev libegl-dev` (passwordless sudo, exit 0).
  Linking then failed on a missing `libgbm` (`rust-lld: error: unable to find
  library -lgbm`) — the README list omits it. Installing `libgbm-dev libdrm-dev`
  fixed the link. **CI note: the real Linux dev-lib list is the README list plus
  `libgbm-dev libdrm-dev`.**
  Probe under `Xvfb :93` (1280x800) with an `xmessage` window open:
  `Monitor::all` → 1 monitor (`"screen"`, 1280x800 at 0,0, scale 1.0);
  `capture_image()` → OK 1280x800, saved as PNG (RGBA, 23469 bytes). Pixel check
  (stdlib PNG decode on the box): 13369 non-black pixels in bbox x 1–212, y 1–70
  — exactly the `xmessage` window — so the capture holds real window pixels, not
  a blank frame.
  `Window::all()` → `Error("_NET_CLIENT_LIST_STACKING not supported")`: xcap's X11
  window enumeration needs an EWMH-compliant window manager, and bare Xvfb has none.
  **Consequence: window listing cannot be tested on a bare X server; Phase 1 headed
  acceptance needs a real desktop/WM.**
- `scrot` capture under Xvfb works: 1280x800 PNG, 3072 bytes.

### Xvfb pointer quirk (measured, affects test design, not the choice)

- Pointer position does **not** persist across X connections on this Xvfb:
  `xdotool mousemove --sync 300 300 getmouselocation` (one invocation) reads
  `300 300`, but a separate `xdotool getmouselocation` right after reads the
  center `640 400`. The same holds across tools: after enigo moved to `100 100`
  (its own `query_pointer` read-back confirmed it), xdotool still read `640 400`,
  and after `xdotool mousemove --sync 200 200`, enigo's next `location()` read
  `640 400`.
- Read from the enigo 0.6.1 source (`x11rb.rs`): `move_mouse` sends XTest fake
  motion, `location()` is a real `query_pointer(root)` — not a cache. So the move
  is real and the read-back is real; only the cross-connection visibility is broken
  on this Xvfb.
- Consequence: headed acceptance must verify **effects** (click lands on the target
  app, typed text appears), never a cross-process pointer query; and `xdotool
  getmouselocation` must not be used as ground truth on this box.

## Why enigo, not the alternatives

- `enigo` 0.6.1: maintained (0.4 → 0.6 in Jun–Aug 2025), largest adoption, one API
  for Windows (SendInput via the `windows` crate), macOS (CGEvent) and Linux X11
  (`x11rb`, no system lib). Wayland via opt-in features (`wayland`, `libei`,
  `xdg_desktop`) — all marked experimental upstream, with known bugs.
- `rdev` 0.5.3: last release 2023-06-26, self-described pet project. Linux
  `listen`/`simulate` are X11-only; no Wayland path at all. Rejected: unmaintained
  and no Wayland story.
- `rdevin` 0.1.0: maintained fork with RustDesk's additions, but version 0.1.0
  (2025-05-10), small user base. Fallback if enigo ever goes unmaintained.
- `mouse-keyboard-input` 0.9.1 (2024-06-07): X11/Wayland via evdev/uinput, which
  needs `/dev/uinput` access (root or `input` group) — a privilege the agent cannot
  assume. Rejected.
- OS-native direct (SendInput / CGEvent / XTest by hand): more code to own, no
  benefit over enigo, which already wraps exactly those APIs. Fallback only.

## Why xcap, not the alternatives

- `xcap` 0.9.11: actively maintained (released 2026-11-28), 3.2M downloads, one API
  for monitor / window / region capture on Windows (≥8.1), macOS and Linux X11,
  Wayland listed as supported "but not fully supported in some special scenarios".
  API note measured in the probe: geometry getters return `Result<_, XCapError>`
  in 0.9.11, not plain values.
- `scap` 0.1.0-beta.1: ScreenCaptureKit (macOS) / Windows.Graphics.Capture /
  PipeWire (Linux) — architecturally the right backends, but beta and far smaller
  adoption. Fallback if xcap's Wayland gaps block us.
- `screenshots` crate: older, narrower, less maintained. Not chosen.

## Per-OS capability matrix

| OS | Observe (screenshot + windows) | Input (mouse + keyboard) | Permission / user step | Verdict |
|---|---|---|---|---|
| Windows | xcap: supported (≥8.1) | enigo SendInput: stable | None for basic use. **UIPI**: a non-elevated agent cannot inject into an elevated window — detect and report, never silently mis-click. | **GO** (not measured — no Windows machine in this spike; headed acceptance on Zen's PC or a VM, plan Q2) |
| macOS | xcap: supported | enigo CGEvent: stable | **Accessibility** (input) + **Screen Recording** (capture) via TCC. enigo returns `NewConError::NoPermission` detectably when denied; the agent must tell the user the exact Settings path and restart after granting (a grant does not promote a running process). Ad-hoc-signed dev builds break TCC on rebuild (cdhash changes) — a stable signing identity matters. | **GO with user-granted permissions** (not measured — no macOS machine in this spike) |
| Linux X11 | xcap: full | enigo x11rb: stable | None (X session access). | **GO — measured on box `zencode` under Xvfb** (see above) |
| Linux Wayland | xcap via PipeWire portal: partial | enigo only via portal (`xdg_desktop` feature, XDG Desktop Portal RemoteDesktop) or experimental `wayland`/`libei` features | **System dialog per session**: the compositor asks the user to approve remote-desktop / screen-cast access. No silent injection. Native `wayland` protocols need compositor support (wlroots virtual-pointer/keyboard; GNOME does not implement them). | **CONDITIONAL — portal dialog per session** (not measured — box is headless X11-only; needs a headed Wayland session to confirm the portal flow) |

Rule from the plan, confirmed by the spike: **if no backend satisfies "works without a
separate daemon the user must install" on an OS, that OS ships observe-only in this
stage** — no OS hits that rule, but Linux/Wayland input is portal-gated, not silent.

## CI and build notes

- `enigo` default features need no system library on Linux CI.
- `xcap` needs the dev libs on Linux CI/dev machines (Debian/Ubuntu):
  `pkg-config libclang-dev libxcb1-dev libxrandr-dev libdbus-1-dev
  libpipewire-0.3-dev libwayland-dev libegl-dev libgbm-dev libdrm-dev`
  (the last two are missing from xcap's README — measured link failure without them).
  Add to the CI image / setup step in Phase 1; without them the Linux build fails
  at link time.
- Headless CI stays green via the fake backend (plan §7). Headed live tests are
  `#[ignore]`-gated and run manually on a headed machine, recorded in the phase PR.
- The Xvfb pointer quirk above means headless "live" tests on the box can only assert
  within-process read-backs and effects, never cross-process pointer state.


## Phase 1 correction (2026-12-01)

Measured while implementing Phase 1 (branch `dev/phase1-computer-use-observe`):
- Bare Xvfb: `Window::all()` errors as the spike found.
- Xvfb + xfwm4: `Window::all()` returns `Ok([])` — xfwm4 publishes
  `_NET_CLIENT_LIST` but not `_NET_CLIENT_LIST_STACKING` on this
  setup, so xcap silently finds nothing. Headed tests must not use
  xfwm4 here.
- Xvfb + openbox: `Window::all()` works. One xcap quirk remains:
  `title()` reads `WM_NAME` as `COMPOUND_TEXT` only, so windows whose
  `WM_NAME` is type `STRING` (e.g. xmessage) report an empty title;
  `app`, geometry and `focused` are correct. Phase 1 tolerates
  per-field failures instead of failing the whole list.

## Open items (not decided here)

- Q6 (sandbox): **not measured in this spike**. Phase 1 must test whether the Linux
  Landlock/seccomp sandbox allows the X11 socket, XTest and MIT-SHM the backends need;
  if it blocks them, the desktop session runs outside the sandbox and the phase PR
  states the security consequence.
- Q1 (first OS), Q2 (headed demo machine), Q3–Q5, Q7, Q8 from the plan §10 stay open
  for the Leader.
- Windows/macOS rows are GO on documentation + crate claims only; they need headed
  acceptance before Phase 2/3 code for those OSes merges.

## Evidence log (this spike)

- Probe crates (scratch, on box `zencode`, not in the repo): `/tmp/enigo-probe`
  (`enigo 0.6`, move/click/text + location read-back), `/tmp/xcap-probe`
  (`xcap 0.9`, monitor list + capture + window list).
- Xvfb sessions used: `:94`, `:95`, `:96`, `:97`, `:98` (1280x800x24), all stopped
  after their test (`pkill -f "Xvfb :NN"`).
- System change on the box: installed the 10 xcap dev-lib packages listed above
  (apt, exit 0). No repo files were touched by the spike.
