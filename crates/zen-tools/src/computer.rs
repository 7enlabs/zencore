//! Computer-use, Chặng 2 — desktop tools (plan
//! `docs/plans/PLAN-computer-use-ch2.md`, decision note
//! `docs/plans/DECISION-computer-use-phase0.md`).
//!
//! Phase 1 (observe): `computer_screenshot` and `computer_windows`,
//! backed by xcap 0.9.11 behind one `ScreenBackend` trait.
//! Phase 2 (input): `computer_move`, `computer_click`,
//! `computer_scroll`, `computer_type` and `computer_key`, backed
//! by enigo 0.6.1 behind one `InputBackend` trait. Tests use fake
//! backends; live tests are `#[ignore]`-gated and run on a headed
//! machine (Xvfb + a real window manager on the dev box).
//! Phase 3 (windows and apps): `computer_launch`,
//! `computer_focus` and `computer_close`, behind one
//! `WindowBackend` trait (Linux X11 via EWMH, Windows via
//! EnumWindows/SetForegroundWindow/WM_CLOSE, macOS via
//! `open`/AppleScript; platforms without a real backend report
//! unavailability instead of faking success). Window tools are
//! stricter than the Phase 2 input tools: no allow rule ever
//! auto-allows them, in any mode (launching an arbitrary app is
//! strictly more powerful than a click), and `computer_close`
//! needs its own approval whenever the window may hold unsaved
//! changes (a backend that cannot tell always counts as
//! "may hold").
//!
//! Decisions recorded here (Leader, PR #647 body):
//! - Linux-first. The xcap backend is compiled out on musl builds
//!   (`target_env = "musl"`): xcap's system libraries (X11/Wayland
//!   dev libs) have no musl builds, so the CI musl jobs would fail
//!   to link. On those builds capture calls fail with a clear
//!   "not available" message instead of breaking the build. The
//!   enigo backend needs no such gate (x11rb is pure Rust); without
//!   a display its constructor fails cleanly at call time.
//! - Downscale default (Q8): the long edge of a captured image is
//!   capped at 1280 px (Lanczos3). Region capture is the zoom
//!   mechanism for small text; a full 1920x1080 frame costs ~56%
//!   fewer pixels at 1280x720 while staying readable.
//! - Input permissions (Q4/Q5): every input tool is mutating and
//!   always asks, in every mode, with no exception for windows the
//!   agent opened itself. A target that hints at a password field
//!   or a destructive action needs its own approval on top of the
//!   tool approval (the browser stage-1 rule, copied). The backend
//!   exposes no element under the cursor, so the hint comes from
//!   the focused window's title/app; every call still asks, and
//!   the limitation is recorded in the Phase 2 handover.
//! - Screenshot binding (Phase 2): coordinates are absolute screen
//!   pixels, and every input call names the screenshot they refer
//!   to — the session's last shot, or a fresh one when there is
//!   none — so a stale screenshot cannot silently mis-click.
//! - Sandbox (Q6, measured in Phase 1): the desktop session runs
//!   in the agent process, outside the child-process sandbox.
//!   Measured: the sandbox does NOT block X11 — a sandboxed child
//!   still reaches the X server (abstract socket
//!   `@/tmp/.X11-unix/X98`, which Landlock does not govern, plus
//!   the WorkspaceWrite grant covering `/tmp`; see
//!   `live_sandbox_does_not_block_x11_socket`). A sandboxed shell
//!   command can therefore observe and drive the desktop around
//!   the computer tools' permission gate. The gate is the control
//!   for the tools themselves; it is not a desktop isolation
//!   boundary, and Phase 2 does not assume otherwise.
//!
//! Window listing on X11, measured 2026-12-01 on the dev box:
//! - Bare Xvfb: `Window::all()` errors (`_NET_CLIENT_LIST_STACKING
//!   not supported`).
//! - Xvfb + xfwm4: `Window::all()` returns `Ok([])` — xfwm4 publishes
//!   `_NET_CLIENT_LIST` but not `_NET_CLIENT_LIST_STACKING` here, so
//!   xcap silently finds nothing. Do not use xfwm4 for headed tests.
//! - Xvfb + openbox: `Window::all()` works. One xcap quirk remains:
//!   `title()` reads `WM_NAME` as `COMPOUND_TEXT` only, so windows
//!   whose `WM_NAME` is type `STRING` (e.g. xmessage) report an empty
//!   title; `app`, geometry and `focused` are correct. Per-field
//!   failures therefore never fail the whole list: unreadable fields
//!   fall back to defaults (see `window_info`).

use async_trait::async_trait;
use image::RgbaImage;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use zen_core::{Tool, ToolContext, ToolOutput};

/// Tool names (plan section 5). Snake-case, as the plan writes them.
pub const COMPUTER_SCREENSHOT: &str = "computer_screenshot";
pub const COMPUTER_WINDOWS: &str = "computer_windows";
pub const COMPUTER_MOVE: &str = "computer_move";
pub const COMPUTER_CLICK: &str = "computer_click";
pub const COMPUTER_SCROLL: &str = "computer_scroll";
pub const COMPUTER_TYPE: &str = "computer_type";
pub const COMPUTER_KEY: &str = "computer_key";
pub const COMPUTER_LAUNCH: &str = "computer_launch";
pub const COMPUTER_FOCUS: &str = "computer_focus";
pub const COMPUTER_CLOSE: &str = "computer_close";

pub fn is_computer_tool(name: &str) -> bool {
    matches!(
        name,
        COMPUTER_SCREENSHOT
            | COMPUTER_WINDOWS
            | COMPUTER_MOVE
            | COMPUTER_CLICK
            | COMPUTER_SCROLL
            | COMPUTER_TYPE
            | COMPUTER_KEY
            | COMPUTER_LAUNCH
            | COMPUTER_FOCUS
            | COMPUTER_CLOSE
    )
}

/// The mutating computer tools (plan section 5): desktop input
/// (Phase 2) and window/app management (Phase 3). The permission
/// gate never auto-allows them in any mode.
pub fn is_computer_mutating(name: &str) -> bool {
    matches!(
        name,
        COMPUTER_MOVE
            | COMPUTER_CLICK
            | COMPUTER_SCROLL
            | COMPUTER_TYPE
            | COMPUTER_KEY
            | COMPUTER_LAUNCH
            | COMPUTER_FOCUS
            | COMPUTER_CLOSE
    )
}

/// The Phase 3 window/app tools. Stricter than the Phase 2 input
/// tools at the gate: an allow rule never auto-allows them in
/// any mode (see the module note), so the gate returns `Ask`
/// for them directly instead of falling through to the allow
/// rules.
pub fn is_computer_window_tool(name: &str) -> bool {
    matches!(name, COMPUTER_LAUNCH | COMPUTER_FOCUS | COMPUTER_CLOSE)
}

/// Default downscale cap (Q8, Leader PR #647): the long edge of a
/// captured image, in pixels. Captures at or below this size are
/// returned untouched; larger ones are resized (Lanczos3) so the long
/// edge equals the cap. Never upscales.
pub const DEFAULT_MAX_EDGE: u32 = 1280;

/// One desktop window, as the model sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    pub id: u32,
    pub title: String,
    pub app: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub focused: bool,
}

/// One monitor (screen).
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorInfo {
    pub id: u32,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub scale_factor: f32,
    pub primary: bool,
}

/// The one trait every OS call goes through (plan section 7).
/// Production code uses the Phase-0 backend (`XcapScreenBackend`);
/// tests use a fake that returns canned screens/windows.
pub trait ScreenBackend: Send + Sync {
    fn monitors(&self) -> Result<Vec<MonitorInfo>, String>;
    fn capture_monitor(&self, index: usize) -> Result<RgbaImage, String>;
    fn capture_region(&self, x: i32, y: i32, width: u32, height: u32) -> Result<RgbaImage, String>;
    fn capture_window(&self, window_id: u32) -> Result<RgbaImage, String>;
    fn windows(&self) -> Result<Vec<WindowInfo>, String>;
}

#[cfg(not(target_env = "musl"))]
fn monitor_info(m: &xcap::Monitor) -> Result<MonitorInfo, String> {
    Ok(MonitorInfo {
        id: m.id().map_err(|e| format!("monitor id: {e}"))?,
        name: m.name().map_err(|e| format!("monitor name: {e}"))?,
        x: m.x().map_err(|e| format!("monitor x: {e}"))?,
        y: m.y().map_err(|e| format!("monitor y: {e}"))?,
        width: m.width().map_err(|e| format!("monitor width: {e}"))?,
        height: m.height().map_err(|e| format!("monitor height: {e}"))?,
        scale_factor: m
            .scale_factor()
            .map_err(|e| format!("monitor scale factor: {e}"))?,
        primary: m
            .is_primary()
            .map_err(|e| format!("monitor primary: {e}"))?,
    })
}

#[cfg(not(target_env = "musl"))]
fn window_info_from(
    id: Option<u32>,
    title: String,
    app: String,
    geometry: (i32, i32, u32, u32),
    focused: bool,
) -> Option<WindowInfo> {
    let (x, y, width, height) = geometry;
    // Per-field failures must never fail the whole list: a window whose
    // title is unreadable (xcap reads WM_NAME as COMPOUND_TEXT only,
    // so STRING-typed titles come back empty) still belongs in the
    // list, and a missing _NET_ACTIVE_WINDOW means "no window is
    // active", not an error. Only a window with no readable id is
    // skipped — without an id it cannot be captured or focused.
    Some(WindowInfo {
        id: id?,
        title,
        app,
        x,
        y,
        width,
        height,
        focused,
    })
}

/// Monitor bounds from the four per-field reads, or the zero-size
/// sentinel when any field is unreadable (a zero-size monitor can
/// never hold a region origin).
#[cfg(not(target_env = "musl"))]
fn monitor_bounds_or_sentinel(
    x: Option<i32>,
    y: Option<i32>,
    width: Option<u32>,
    height: Option<u32>,
) -> (i32, i32, u32, u32) {
    match (x, y, width, height) {
        (Some(mx), Some(my), Some(mw), Some(mh)) => (mx, my, mw, mh),
        _ => (0, 0, 0, 0),
    }
}

/// Index of the monitor whose bounds hold the absolute-screen point
/// (x, y), or `None` when the point is outside every monitor. Bounds
/// are (x, y, width, height); a zero-size entry never matches.
#[cfg(not(target_env = "musl"))]
fn monitor_holding_origin(monitors: &[(i32, i32, u32, u32)], x: i32, y: i32) -> Option<usize> {
    monitors.iter().position(|&(mx, my, mw, mh)| {
        x >= mx && x < mx + mw as i32 && y >= my && y < my + mh as i32
    })
}

/// Clamp an absolute-screen region to one monitor's bounds, returning
/// monitor-relative (x, y, width, height). `None` when the clamped
/// region is empty (xcap errors on out-of-bounds captures).
#[cfg(not(target_env = "musl"))]
fn clamp_region_to_monitor(
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    monitor: (i32, i32, u32, u32),
) -> Option<(u32, u32, u32, u32)> {
    let (mx, my, mw, mh) = monitor;
    let rx = (x - mx).max(0) as u32;
    let ry = (y - my).max(0) as u32;
    let rw = width.min(mw.saturating_sub(rx));
    let rh = height.min(mh.saturating_sub(ry));
    if rw == 0 || rh == 0 {
        return None;
    }
    Some((rx, ry, rw, rh))
}

/// Index of the window with `window_id` in a list of per-window ids
/// (`None` where a window's id was unreadable).
#[cfg(not(target_env = "musl"))]
fn window_index(ids: &[Option<u32>], window_id: u32) -> Option<usize> {
    ids.iter().position(|id| *id == Some(window_id))
}

/// Production backend: xcap 0.9.11 (decision note Phase 0).
#[cfg(not(target_env = "musl"))]
pub struct XcapScreenBackend;

#[cfg(not(target_env = "musl"))]
impl ScreenBackend for XcapScreenBackend {
    fn monitors(&self) -> Result<Vec<MonitorInfo>, String> {
        let mons = xcap::Monitor::all().map_err(|e| format!("list monitors: {e}"))?;
        mons.iter().map(monitor_info).collect()
    }

    fn capture_monitor(&self, index: usize) -> Result<RgbaImage, String> {
        let mons = xcap::Monitor::all().map_err(|e| format!("list monitors: {e}"))?;
        let m = mons
            .get(index)
            .ok_or_else(|| format!("no monitor at index {index} ({} monitors)", mons.len()))?;
        m.capture_image()
            .map_err(|e| format!("capture monitor {index}: {e}"))
    }

    fn capture_region(&self, x: i32, y: i32, width: u32, height: u32) -> Result<RgbaImage, String> {
        let mons = xcap::Monitor::all().map_err(|e| format!("list monitors: {e}"))?;
        // The region is in absolute screen coordinates; find the monitor
        // holding its origin, then capture relative to that monitor. A
        // monitor whose bounds are unreadable gets a zero-size sentinel
        // that can never hold an origin.
        let bounds: Vec<(i32, i32, u32, u32)> = mons
            .iter()
            .map(|m| {
                monitor_bounds_or_sentinel(m.x().ok(), m.y().ok(), m.width().ok(), m.height().ok())
            })
            .collect();
        let index = monitor_holding_origin(&bounds, x, y)
            .ok_or_else(|| format!("region origin ({x},{y}) is outside every monitor"))?;
        let m = &mons[index];
        let (mx, my, mw, mh) = bounds[index];
        let (rx, ry, rw, rh) = clamp_region_to_monitor(x, y, width, height, (mx, my, mw, mh))
            .ok_or_else(|| {
                format!(
                    "region ({x},{y} {width}x{height}) does not overlap monitor {} ({}x{} at {mx},{my})",
                    m.name().unwrap_or_else(|_| "?".to_string()),
                    mw,
                    mh
                )
            })?;
        m.capture_region(rx, ry, rw, rh)
            .map_err(|e| format!("capture region ({x},{y} {width}x{height}): {e}"))
    }

    fn capture_window(&self, window_id: u32) -> Result<RgbaImage, String> {
        let wins = xcap::Window::all().map_err(|e| format!("list windows: {e}"))?;
        let ids: Vec<Option<u32>> = wins.iter().map(|w| w.id().ok()).collect();
        let index = window_index(&ids, window_id)
            .ok_or_else(|| format!("no window with id {window_id} ({} windows)", wins.len()))?;
        wins[index]
            .capture_image()
            .map_err(|e| format!("capture window {window_id}: {e}"))
    }

    fn windows(&self) -> Result<Vec<WindowInfo>, String> {
        let wins = xcap::Window::all().map_err(|e| format!("list windows: {e}"))?;
        Ok(wins
            .iter()
            .filter_map(|w| {
                window_info_from(
                    w.id().ok(),
                    w.title().unwrap_or_default(),
                    w.app_name().unwrap_or_default(),
                    (
                        w.x().unwrap_or(0),
                        w.y().unwrap_or(0),
                        w.width().unwrap_or(0),
                        w.height().unwrap_or(0),
                    ),
                    w.is_focused().unwrap_or(false),
                )
            })
            .collect())
    }
}

/// Fallback backend for builds without a capture library (musl release
/// builds: xcap's system libraries have no musl builds, so the real
/// backend is compiled out there). Every call fails with a clear
/// message instead of the build failing.
pub struct UnavailableScreenBackend;

impl ScreenBackend for UnavailableScreenBackend {
    fn monitors(&self) -> Result<Vec<MonitorInfo>, String> {
        Err(unavailable())
    }
    fn capture_monitor(&self, _index: usize) -> Result<RgbaImage, String> {
        Err(unavailable())
    }
    fn capture_region(&self, _x: i32, _y: i32, _w: u32, _h: u32) -> Result<RgbaImage, String> {
        Err(unavailable())
    }
    fn capture_window(&self, _window_id: u32) -> Result<RgbaImage, String> {
        Err(unavailable())
    }
    fn windows(&self) -> Result<Vec<WindowInfo>, String> {
        Err(unavailable())
    }
}

fn unavailable() -> String {
    "screen capture is not available in this build (musl builds compile \
     without xcap; use a glibc build)"
        .to_string()
}

/// The backend the tools use. On musl builds this is the unavailable
/// stub (see the module docs); everywhere else it is xcap.
pub fn default_backend() -> Arc<dyn ScreenBackend> {
    #[cfg(not(target_env = "musl"))]
    {
        Arc::new(XcapScreenBackend)
    }
    #[cfg(target_env = "musl")]
    {
        Arc::new(UnavailableScreenBackend)
    }
}

// ---------------------------------------------------------------------------
// Input (Phase 2): mouse + keyboard injection behind one trait.
// ---------------------------------------------------------------------------

/// Which mouse button a click presses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
}

impl MouseButton {
    pub fn as_str(self) -> &'static str {
        match self {
            MouseButton::Left => "left",
            MouseButton::Middle => "middle",
            MouseButton::Right => "right",
        }
    }
}

pub fn parse_mouse_button(s: &str) -> Result<MouseButton, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "left" => Ok(MouseButton::Left),
        "middle" => Ok(MouseButton::Middle),
        "right" => Ok(MouseButton::Right),
        other => Err(format!(
            "button must be \"left\", \"middle\" or \"right\", got {other:?}"
        )),
    }
}

/// One modifier key held during a chord.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Modifier {
    Control,
    Alt,
    Shift,
    Meta,
}

impl Modifier {
    pub fn as_str(self) -> &'static str {
        match self {
            Modifier::Control => "ctrl",
            Modifier::Alt => "alt",
            Modifier::Shift => "shift",
            Modifier::Meta => "meta",
        }
    }
}

/// The key a chord presses, named the way the plan writes chords
/// (`ctrl+c`, `alt+tab`, `enter`). `Char` covers letters, digits and
/// punctuation pressed as themselves; chords are case-insensitive
/// (typing uppercase text is `computer_type`'s job).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamedKey {
    Char(char),
    Modifier(Modifier),
    Return,
    Tab,
    Escape,
    Space,
    Backspace,
    Delete,
    Insert,
    Home,
    End,
    PageUp,
    PageDown,
    Up,
    Down,
    Left,
    Right,
    F(u8),
    CapsLock,
    NumLock,
    ScrollLock,
    Pause,
    PrintScreen,
    Menu,
}

impl NamedKey {
    pub fn as_str(self) -> String {
        match self {
            NamedKey::Char(c) => c.to_string(),
            NamedKey::Modifier(m) => m.as_str().to_string(),
            NamedKey::Return => "enter".to_string(),
            NamedKey::Tab => "tab".to_string(),
            NamedKey::Escape => "esc".to_string(),
            NamedKey::Space => "space".to_string(),
            NamedKey::Backspace => "backspace".to_string(),
            NamedKey::Delete => "delete".to_string(),
            NamedKey::Insert => "insert".to_string(),
            NamedKey::Home => "home".to_string(),
            NamedKey::End => "end".to_string(),
            NamedKey::PageUp => "pageup".to_string(),
            NamedKey::PageDown => "pagedown".to_string(),
            NamedKey::Up => "up".to_string(),
            NamedKey::Down => "down".to_string(),
            NamedKey::Left => "left".to_string(),
            NamedKey::Right => "right".to_string(),
            NamedKey::F(n) => format!("f{n}"),
            NamedKey::CapsLock => "capslock".to_string(),
            NamedKey::NumLock => "numlock".to_string(),
            NamedKey::ScrollLock => "scrolllock".to_string(),
            NamedKey::Pause => "pause".to_string(),
            NamedKey::PrintScreen => "printscreen".to_string(),
            NamedKey::Menu => "menu".to_string(),
        }
    }
}

/// A parsed chord: modifiers pressed in order, the key clicked, then
/// modifiers released in reverse order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyChord {
    pub modifiers: Vec<Modifier>,
    pub key: NamedKey,
}

impl KeyChord {
    pub fn describe(&self) -> String {
        let mut parts: Vec<String> = self
            .modifiers
            .iter()
            .map(|m| m.as_str().to_string())
            .collect();
        parts.push(self.key.as_str());
        parts.join("+")
    }
}

fn parse_modifier(token: &str) -> Option<Modifier> {
    match token {
        "ctrl" | "control" => Some(Modifier::Control),
        "alt" => Some(Modifier::Alt),
        "shift" => Some(Modifier::Shift),
        "meta" | "super" | "cmd" | "command" | "win" | "windows" => Some(Modifier::Meta),
        _ => None,
    }
}

fn parse_named_key(token: &str) -> Result<NamedKey, String> {
    let key = match token {
        "enter" | "return" => NamedKey::Return,
        "tab" => NamedKey::Tab,
        "esc" | "escape" => NamedKey::Escape,
        "space" => NamedKey::Space,
        "backspace" => NamedKey::Backspace,
        "delete" | "del" => NamedKey::Delete,
        "insert" | "ins" => NamedKey::Insert,
        "home" => NamedKey::Home,
        "end" => NamedKey::End,
        "pageup" | "pgup" => NamedKey::PageUp,
        "pagedown" | "pgdn" => NamedKey::PageDown,
        "up" => NamedKey::Up,
        "down" => NamedKey::Down,
        "left" => NamedKey::Left,
        "right" => NamedKey::Right,
        "capslock" => NamedKey::CapsLock,
        "numlock" => NamedKey::NumLock,
        "scrolllock" => NamedKey::ScrollLock,
        "pause" => NamedKey::Pause,
        "printscreen" | "printscr" | "prtsc" => NamedKey::PrintScreen,
        "menu" => NamedKey::Menu,
        _ => {
            if let Some(n) = token.strip_prefix('f').and_then(|r| r.parse::<u8>().ok()) {
                if (1..=32).contains(&n) {
                    return Ok(NamedKey::F(n));
                }
                return Err(format!("function key {token:?} is out of range (f1-f32)"));
            }
            let mut chars = token.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) if !c.is_control() => NamedKey::Char(c),
                _ => {
                    return Err(format!(
                        "unknown key {token:?}; use a named key (enter, tab, esc, space, \
                         backspace, delete, insert, home, end, pageup, pagedown, up, down, \
                         left, right, f1-f32, capslock, numlock, scrolllock, pause, \
                         printscreen, menu) or a single character"
                    ));
                }
            }
        }
    };
    Ok(key)
}

/// Parse a chord such as `ctrl+c`, `ctrl+shift+left`, `alt+tab` or
/// `enter`. Parts are `+`-separated and case-insensitive; every part
/// but the last must be a modifier (ctrl, alt, shift, meta).
pub fn parse_key_chord(s: &str) -> Result<KeyChord, String> {
    let raw = s.trim();
    if raw.is_empty() {
        return Err("key must not be empty".to_string());
    }
    let tokens: Vec<String> = raw
        .split('+')
        .map(|t| t.trim().to_ascii_lowercase())
        .collect();
    if tokens.iter().any(|t| t.is_empty()) {
        return Err(format!("malformed key chord {s:?}: empty part around '+'"));
    }
    let (key_token, mod_tokens) = tokens
        .split_last()
        .ok_or_else(|| format!("malformed key chord {s:?}: no key part"))?;
    let mut modifiers: Vec<Modifier> = Vec::new();
    for t in mod_tokens {
        let m = parse_modifier(t).ok_or_else(|| {
            format!("unknown modifier {t:?} in chord {s:?}; modifiers are ctrl, alt, shift, meta")
        })?;
        if modifiers.contains(&m) {
            return Err(format!("duplicate modifier {t:?} in chord {s:?}"));
        }
        modifiers.push(m);
    }
    if parse_modifier(key_token).is_some() {
        return Err(format!(
            "chord {s:?} ends with a modifier; add the key to press, e.g. \"ctrl+c\""
        ));
    }
    let key = parse_named_key(key_token)?;
    Ok(KeyChord { modifiers, key })
}

/// One input primitive, recorded by the fake backend so tests assert
/// exact sequences (plan section 7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputEvent {
    Move { x: i32, y: i32 },
    Press(MouseButton),
    Release(MouseButton),
    Scroll { delta_x: i32, delta_y: i32 },
    Type(String),
    KeyDown(NamedKey),
    KeyUp(NamedKey),
}

/// The one trait every input call goes through (plan section 7).
/// Production code uses enigo 0.6.1 (decision note Phase 0); tests
/// use a fake that records events. All calls are synchronous: they
/// return after the backend has acknowledged the event, never after
/// a fixed sleep (the #622 lesson).
pub trait InputBackend: Send + Sync {
    fn move_to(&self, x: i32, y: i32) -> Result<(), String>;
    fn button(&self, button: MouseButton, pressed: bool) -> Result<(), String>;
    /// Scroll by wheel clicks (15-degree rotations). Positive
    /// `delta_y` scrolls down, positive `delta_x` scrolls right —
    /// enigo's convention, kept as the tool contract.
    fn scroll(&self, delta_x: i32, delta_y: i32) -> Result<(), String>;
    fn type_text(&self, text: &str) -> Result<(), String>;
    fn key(&self, key: NamedKey, pressed: bool) -> Result<(), String>;
    fn pointer_location(&self) -> Result<(i32, i32), String>;
}

// Used only on platforms where enigo lacks the key variant
// (macOS / Windows arms of enigo_key); also compiled in tests so
// the exact message is pinned on every platform.
#[cfg(any(test, not(all(unix, not(target_os = "macos")))))]
fn key_unavailable(key: NamedKey) -> String {
    format!("key {} is not available on this platform", key.as_str())
}

/// Map a named key to enigo's key. Letters and digits go through
/// `Key::Unicode` (enigo's letter variants are Windows-only; the
/// Unicode keysym is what makes `ctrl+c` work on X11). A few keys
/// exist only on some platforms in enigo (F21-F32, Insert,
/// PrintScreen, NumLock, ScrollLock, Pause, Menu — the macOS
/// backend has the smallest set); those return an error instead
/// of pressing the wrong key.
fn enigo_key(key: NamedKey) -> Result<enigo::Key, String> {
    use enigo::Key;
    let mapped = match key {
        NamedKey::Char(c) => Key::Unicode(c),
        NamedKey::Modifier(Modifier::Control) => Key::Control,
        NamedKey::Modifier(Modifier::Alt) => Key::Alt,
        NamedKey::Modifier(Modifier::Shift) => Key::Shift,
        NamedKey::Modifier(Modifier::Meta) => Key::Meta,
        NamedKey::Return => Key::Return,
        NamedKey::Tab => Key::Tab,
        NamedKey::Escape => Key::Escape,
        NamedKey::Space => Key::Space,
        NamedKey::Backspace => Key::Backspace,
        NamedKey::Delete => Key::Delete,
        NamedKey::Insert => {
            #[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
            {
                Key::Insert
            }
            #[cfg(not(any(target_os = "windows", all(unix, not(target_os = "macos")))))]
            {
                return Err(key_unavailable(key));
            }
        }
        NamedKey::Home => Key::Home,
        NamedKey::End => Key::End,
        NamedKey::PageUp => Key::PageUp,
        NamedKey::PageDown => Key::PageDown,
        NamedKey::Up => Key::UpArrow,
        NamedKey::Down => Key::DownArrow,
        NamedKey::Left => Key::LeftArrow,
        NamedKey::Right => Key::RightArrow,
        NamedKey::F(n) => match n {
            1 => Key::F1,
            2 => Key::F2,
            3 => Key::F3,
            4 => Key::F4,
            5 => Key::F5,
            6 => Key::F6,
            7 => Key::F7,
            8 => Key::F8,
            9 => Key::F9,
            10 => Key::F10,
            11 => Key::F11,
            12 => Key::F12,
            13 => Key::F13,
            14 => Key::F14,
            15 => Key::F15,
            16 => Key::F16,
            17 => Key::F17,
            18 => Key::F18,
            19 => Key::F19,
            20 => Key::F20,
            #[cfg(not(target_os = "macos"))]
            21 => Key::F21,
            #[cfg(not(target_os = "macos"))]
            22 => Key::F22,
            #[cfg(not(target_os = "macos"))]
            23 => Key::F23,
            #[cfg(not(target_os = "macos"))]
            24 => Key::F24,
            #[cfg(all(unix, not(target_os = "macos")))]
            25 => Key::F25,
            #[cfg(all(unix, not(target_os = "macos")))]
            26 => Key::F26,
            #[cfg(all(unix, not(target_os = "macos")))]
            27 => Key::F27,
            #[cfg(all(unix, not(target_os = "macos")))]
            28 => Key::F28,
            #[cfg(all(unix, not(target_os = "macos")))]
            29 => Key::F29,
            #[cfg(all(unix, not(target_os = "macos")))]
            30 => Key::F30,
            #[cfg(all(unix, not(target_os = "macos")))]
            31 => Key::F31,
            #[cfg(all(unix, not(target_os = "macos")))]
            _ => Key::F32,
            #[cfg(not(all(unix, not(target_os = "macos"))))]
            _ => return Err(key_unavailable(key)),
        },
        NamedKey::CapsLock => Key::CapsLock,
        NamedKey::NumLock => {
            #[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
            {
                Key::Numlock
            }
            #[cfg(not(any(target_os = "windows", all(unix, not(target_os = "macos")))))]
            {
                return Err(key_unavailable(key));
            }
        }
        NamedKey::ScrollLock => {
            #[cfg(all(unix, not(target_os = "macos")))]
            {
                Key::ScrollLock
            }
            #[cfg(not(all(unix, not(target_os = "macos"))))]
            {
                return Err(key_unavailable(key));
            }
        }
        NamedKey::Pause => {
            #[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
            {
                Key::Pause
            }
            #[cfg(not(any(target_os = "windows", all(unix, not(target_os = "macos")))))]
            {
                return Err(key_unavailable(key));
            }
        }
        NamedKey::PrintScreen => {
            #[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
            {
                Key::PrintScr
            }
            #[cfg(not(any(target_os = "windows", all(unix, not(target_os = "macos")))))]
            {
                return Err(key_unavailable(key));
            }
        }
        NamedKey::Menu => {
            #[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
            {
                Key::LMenu
            }
            #[cfg(not(any(target_os = "windows", all(unix, not(target_os = "macos")))))]
            {
                return Err(key_unavailable(key));
            }
        }
    };
    Ok(mapped)
}

fn input_unavailable(e: &enigo::NewConError) -> String {
    match e {
        enigo::NewConError::NoPermission => "computer input is not permitted by the OS: \
            on macOS grant Accessibility in System Settings > Privacy & Security > \
            Accessibility, then restart the agent"
            .to_string(),
        other => format!("computer input unavailable: {other}"),
    }
}

/// enigo-backed input. One `Enigo` (one X connection on Linux) is
/// held for the backend's lifetime: pointer position does not
/// persist across X connections on the dev box's Xvfb (Phase 0), so
/// move-then-click must share a connection. The connection opens
/// lazily on first use; without a display the constructor fails
/// cleanly and every call reports that error instead of pretending
/// to have acted.
pub struct EnigoInputBackend {
    enigo: StdMutex<Option<enigo::Enigo>>,
    settings: enigo::Settings,
}

impl Default for EnigoInputBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl EnigoInputBackend {
    pub fn new() -> Self {
        Self::with_settings(enigo::Settings::default())
    }

    pub fn with_settings(settings: enigo::Settings) -> Self {
        Self {
            enigo: StdMutex::new(None),
            settings,
        }
    }

    fn with_enigo<T>(
        &self,
        f: impl FnOnce(&mut enigo::Enigo) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut guard = self.enigo.lock().unwrap_or_else(|e| e.into_inner());
        let enigo = lazy_init(&mut guard, || {
            enigo::Enigo::new(&self.settings).map_err(|e| input_unavailable(&e))
        })?;
        f(enigo)
    }
}

impl InputBackend for EnigoInputBackend {
    fn move_to(&self, x: i32, y: i32) -> Result<(), String> {
        use enigo::Mouse;
        self.with_enigo(|e| {
            e.move_mouse(x, y, enigo::Coordinate::Abs)
                .map_err(|e| format!("move failed: {e}"))
        })
    }

    fn button(&self, button: MouseButton, pressed: bool) -> Result<(), String> {
        use enigo::Mouse;
        let b = enigo_button(button);
        let d = enigo_direction(pressed);
        self.with_enigo(|e| e.button(b, d).map_err(|e| format!("button failed: {e}")))
    }

    fn scroll(&self, delta_x: i32, delta_y: i32) -> Result<(), String> {
        use enigo::Mouse;
        self.with_enigo(|e| {
            for (delta, axis) in scroll_plan(delta_x, delta_y) {
                e.scroll(delta, axis)
                    .map_err(|e| format!("scroll failed: {e}"))?;
            }
            Ok(())
        })
    }

    fn type_text(&self, text: &str) -> Result<(), String> {
        use enigo::Keyboard;
        self.with_enigo(|e| e.text(text).map_err(|e| format!("type failed: {e}")))
    }

    fn key(&self, key: NamedKey, pressed: bool) -> Result<(), String> {
        use enigo::Keyboard;
        let d = enigo_direction(pressed);
        let k = enigo_key(key)?;
        self.with_enigo(|e| e.key(k, d).map_err(|e| format!("key failed: {e}")))
    }

    fn pointer_location(&self) -> Result<(i32, i32), String> {
        use enigo::Mouse;
        self.with_enigo(|e| e.location().map_err(|e| format!("location failed: {e}")))
    }
}

/// Construct-once lazy slot: `make` runs only while the slot is
/// empty, and a failed construction leaves the slot empty so the
/// next call retries (a display may appear later). Split out so
/// the construct-once behaviour is unit-testable without a display.
fn lazy_init<T>(
    slot: &mut Option<T>,
    make: impl FnOnce() -> Result<T, String>,
) -> Result<&mut T, String> {
    if slot.is_none() {
        *slot = Some(make()?);
    }
    slot.as_mut()
        .ok_or_else(|| "lazy initialization did not fill the slot".to_string())
}

fn enigo_button(button: MouseButton) -> enigo::Button {
    match button {
        MouseButton::Left => enigo::Button::Left,
        MouseButton::Middle => enigo::Button::Middle,
        MouseButton::Right => enigo::Button::Right,
    }
}

fn enigo_direction(pressed: bool) -> enigo::Direction {
    if pressed {
        enigo::Direction::Press
    } else {
        enigo::Direction::Release
    }
}

/// The enigo scroll calls for one (delta_x, delta_y): vertical
/// first, then horizontal, skipping zero axes.
fn scroll_plan(delta_x: i32, delta_y: i32) -> Vec<(i32, enigo::Axis)> {
    let mut plan = Vec::new();
    if delta_y != 0 {
        plan.push((delta_y, enigo::Axis::Vertical));
    }
    if delta_x != 0 {
        plan.push((delta_x, enigo::Axis::Horizontal));
    }
    plan
}

/// The input backend the tools use. enigo's Linux backend is x11rb
/// (pure Rust), so unlike xcap it needs no musl stub: headless
/// builds compile and fail cleanly at call time.
pub fn default_input_backend() -> Arc<dyn InputBackend> {
    Arc::new(EnigoInputBackend::new())
}

// ---------------------------------------------------------------------------
// Windows and apps (Phase 3): launch/focus/close behind one trait.
// Per-OS implementation follows the Phase 0 matrix: Linux X11 is
// the measured backend (EWMH via x11rb); Windows and macOS are
// implemented but headed-unmeasured (the phase PR states this);
// Wayland window management needs the desktop portal per session
// and reports unavailability instead of injecting silently.
// ---------------------------------------------------------------------------

/// Whether a window may hold unsaved changes, best effort (plan
/// Phase 3). No supported OS exposes a reliable per-window dirty
/// flag to another process (X11 has no standard flag at all), so
/// real backends report `Unknown` and `computer_close` always
/// asks for its own approval; `Clean` exists for backends that
/// can prove it and for tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsavedState {
    Clean,
    Dirty,
    Unknown,
}

impl UnsavedState {
    pub fn as_str(self) -> &'static str {
        match self {
            UnsavedState::Clean => "clean",
            UnsavedState::Dirty => "dirty",
            UnsavedState::Unknown => "unknown",
        }
    }

    /// Anything but proven-clean may lose work on close, so it
    /// needs the separate close approval.
    pub fn may_hold_unsaved(self) -> bool {
        self != UnsavedState::Clean
    }
}

/// The one trait every window/app call goes through (plan
/// section 7). Production code uses the per-OS backend; tests
/// use a fake desktop that records calls and mutates its canned
/// window list. Agent data never enters a shell string: apps
/// launch through structured argv (`std::process::Command`),
/// URLs through the OS opener API, and macOS AppleScript
/// receives its inputs as argv, never interpolated.
pub trait WindowBackend: Send + Sync {
    /// Launch an app by name or path with structured argv.
    /// Returns the spawned pid, or 0 when the OS launcher does
    /// not expose one (macOS `open`); window matching then
    /// falls back to the new-window diff.
    fn launch(&self, app: &str, args: &[String]) -> Result<u32, String>;
    /// Open an http(s) URL in the default browser. The caller
    /// runs the browser target check first (plan risk 6).
    fn launch_url(&self, url: &str) -> Result<(), String>;
    fn focus(&self, window_id: u32) -> Result<(), String>;
    fn close(&self, window_id: u32) -> Result<(), String>;
    fn unsaved_state(&self, window_id: u32) -> UnsavedState;
    /// The window owned by `pid`, for launch matching
    /// (EWMH `_NET_WM_PID` on X11, `EnumWindows` on Windows).
    fn window_for_pid(&self, pid: u32) -> Result<Option<u32>, String>;
}

/// Pick the window a launch produced: the pid-matched window
/// wins when it is in the current list; otherwise the smallest
/// window id that was not open before the launch (an app whose
/// launcher forked, e.g. a single-instance terminal, still
/// matches by diff). `None` while no new window has appeared.
pub fn pick_launched_window(
    before: &[u32],
    current: &[WindowInfo],
    pid_window: Option<u32>,
) -> Option<WindowInfo> {
    if let Some(id) = pid_window
        && let Some(w) = current.iter().find(|w| w.id == id)
    {
        return Some(w.clone());
    }
    current
        .iter()
        .filter(|w| !before.contains(&w.id))
        .min_by_key(|w| w.id)
        .cloned()
}

/// Whether `window_id` is the focused window in this list.
pub fn window_focused(windows: &[WindowInfo], window_id: u32) -> bool {
    windows.iter().any(|w| w.id == window_id && w.focused)
}

/// Whether `window_id` no longer appears in this list.
pub fn window_gone(windows: &[WindowInfo], window_id: u32) -> bool {
    !windows.iter().any(|w| w.id == window_id)
}

/// Host part of a URL for audit lines: the audit logs the host
/// only, never the full URL (a query string can carry tokens).
/// Unparseable input yields an empty host.
pub fn url_host(url: &str) -> String {
    let rest = match url.split_once("://") {
        Some((_, rest)) => rest,
        None => return String::new(),
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = match authority.rsplit_once('@') {
        Some((_, host_port)) => host_port,
        None => authority,
    };
    let host = if let Some(stripped) = host_port.strip_prefix('[') {
        // IPv6 literal: keep up to the closing bracket.
        stripped.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    host.to_ascii_lowercase()
}

/// Spawn a GUI app detached: structured argv only, stdio
/// nulled, and a reaper thread waits on the child so an exited
/// app never lingers as a zombie. Returns the child pid.
fn spawn_detached(program: &str, args: &[String]) -> Result<u32, String> {
    let child = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("launch {program:?}: {e}"))?;
    let pid = child.id();
    std::thread::spawn(move || {
        let mut child = child;
        let _ = child.wait();
    });
    Ok(pid)
}

/// Whether an `XDG_SESSION_TYPE` value names a Wayland session,
/// where EWMH window management does not apply (plan risk 1:
/// the portal flow asks the user per session; there is no
/// silent path, so the X11 backend reports unavailability).
#[cfg(any(test, target_os = "linux"))]
fn wayland_session_type(session_type: Option<&str>) -> bool {
    session_type.is_some_and(|t| t.eq_ignore_ascii_case("wayland"))
}

#[cfg(target_os = "linux")]
const WAYLAND_UNAVAILABLE: &str = "window management is not available on Wayland without the desktop portal (the compositor must approve remote-desktop access per session); this build ships the X11 backend only, so launch/focus/close are observe-only here";

/// Parse a 32-bit-format X11 property value into cardinals.
/// A non-32 format or a trailing partial word yields no
/// phantom values.
#[cfg(any(test, target_os = "linux"))]
fn parse_cardinals(value: &[u8], format: u8) -> Vec<u32> {
    if format != 32 {
        return Vec::new();
    }
    value
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect()
}

/// EWMH `_NET_ACTIVE_WINDOW` client-message data: source 1
/// (application), timestamp 0 (CurrentTime), no requestor
/// active window.
#[cfg(any(test, target_os = "linux"))]
fn ewmh_focus_data() -> [u32; 5] {
    [1, 0, 0, 0, 0]
}

/// EWMH `_NET_CLOSE_WINDOW` client-message data: timestamp 0
/// (CurrentTime), source 1 (application).
#[cfg(any(test, target_os = "linux"))]
fn ewmh_close_data() -> [u32; 5] {
    [0, 1, 0, 0, 0]
}

/// Windows UIPI check, platform-independent core: a target
/// whose integrity level is above our own is elevated, and a
/// non-elevated agent cannot focus or close it. Unknown levels
/// never count as elevated (the focus call itself then reports
/// the refusal).
#[cfg(any(test, target_os = "windows"))]
fn integrity_is_elevated(target: Option<u32>, own: Option<u32>) -> bool {
    match (target, own) {
        (Some(t), Some(o)) => t > o,
        _ => false,
    }
}

/// `ShellExecuteW` reports success as a value above 32.
#[cfg(any(test, target_os = "windows"))]
fn shell_execute_ok(result: isize) -> bool {
    result > 32
}

/// UTF-16 encoding of `s` with the trailing NUL `ShellExecuteW`
/// expects. `encode_utf16` over a `&str` yields the same units
/// as the Windows `OsStrExt::encode_wide` path for valid UTF-8.
#[cfg(any(test, target_os = "windows"))]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Byte length of a SID with `count` sub-authorities: the
/// 8-byte header plus one little-endian u32 per sub-authority.
#[cfg(any(test, target_os = "windows"))]
fn sid_len(count: usize) -> usize {
    8 + count * 4
}

/// Whether a token-info buffer can hold the fixed-size
/// TOKEN_MANDATORY_LABEL header the Windows shell reads
/// first. Split out so the bound is unit-tested on Linux;
/// the shell itself only runs on Windows.
#[cfg(any(test, target_os = "windows"))]
fn label_fits(buffer_len: usize, label_size: usize) -> Option<()> {
    (buffer_len >= label_size).then_some(())
}

/// Byte range of the SID inside a TOKEN_MANDATORY_LABEL
/// buffer, validated against the buffer length: the SID
/// offset must land inside the buffer and the full SID its
/// count byte declares must fit; any failed bound
/// yields no range, so the caller never slices past the buffer.
#[cfg(any(test, target_os = "windows"))]
fn sid_range(buffer_len: usize, sid_offset: usize, count: usize) -> Option<std::ops::Range<usize>> {
    if count == 0 {
        return None;
    }
    let end = sid_offset.checked_add(sid_len(count))?;
    (end <= buffer_len).then_some(sid_offset..end)
}

/// Integrity RID of one SID, parsed from its raw bytes: the
/// last sub-authority. A SID is revision(1), sub-authority
/// count(1), authority(6), then count little-endian u32
/// sub-authorities. `None` for an empty or truncated SID.
#[cfg(any(test, target_os = "windows"))]
fn sid_integrity_rid(sid: &[u8]) -> Option<u32> {
    let count = usize::from(*sid.get(1)?);
    if count == 0 {
        return None;
    }
    let offset = 8 + (count - 1) * 4;
    let bytes = sid.get(offset..offset + 4)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// The UIPI refusal for acting on an elevated window, or `Ok`
/// when the target is not above our own integrity level.
#[cfg(any(test, target_os = "windows"))]
fn elevation_refusal(
    window_id: u32,
    pid: u32,
    action: &str,
    target: Option<u32>,
    own: Option<u32>,
) -> Result<(), String> {
    if integrity_is_elevated(target, own) {
        return Err(format!(
            "cannot {action} window {window_id}: it belongs to an elevated process (pid {pid}), and Windows UIPI blocks a non-elevated agent from acting on it; run the agent elevated or act on the window manually"
        ));
    }
    Ok(())
}

/// Validate a window id against its `IsWindow` result.
#[cfg(any(test, target_os = "windows"))]
fn validate_hwnd(window_id: u32, is_window: i32) -> Result<u32, String> {
    if is_window == 0 {
        return Err(format!("no window with id {window_id}"));
    }
    Ok(window_id)
}

/// Map a `SetForegroundWindow` result to the focus outcome.
#[cfg(any(test, target_os = "windows"))]
fn foreground_result(window_id: u32, ret: i32) -> Result<(), String> {
    if ret == 0 {
        return Err(format!(
            "SetForegroundWindow refused window {window_id}: the window may be elevated (UIPI) or foreground-locked by another app"
        ));
    }
    Ok(())
}

/// The error code a close reports: the thread's last-error
/// code when `PostMessageW` failed, 0 when it succeeded.
#[cfg(any(test, target_os = "windows"))]
fn close_error_code(ret: i32, last_error: u32) -> u32 {
    if ret == 0 { last_error } else { 0 }
}

/// Map a `PostMessageW(WM_CLOSE)` result (plus the thread's
/// last-error code on failure) to the close outcome.
#[cfg(any(test, target_os = "windows"))]
fn post_close_result(window_id: u32, ret: i32, err: u32) -> Result<(), String> {
    if ret == 0 {
        return Err(format!(
            "PostMessageW(WM_CLOSE) to window {window_id} failed (error {err}); the window may be elevated (UIPI)"
        ));
    }
    Ok(())
}

/// The window id an `EnumWindows` sweep found: 0 means none.
#[cfg(any(test, target_os = "windows"))]
fn found_window(found: u32) -> Option<u32> {
    if found == 0 { None } else { Some(found) }
}

/// How one macOS launch runs: a direct binary path spawns
/// directly (real pid); an app name or .app bundle goes
/// through `open -a`, which does not expose the pid.
#[cfg(any(test, target_os = "macos"))]
#[derive(Debug, PartialEq, Eq)]
enum MacLaunchPlan {
    Direct { program: String, args: Vec<String> },
    Open { args: Vec<String> },
}

#[cfg(any(test, target_os = "macos"))]
fn mac_launch_plan(app: &str, args: &[String]) -> MacLaunchPlan {
    if app.contains('/') && !app.ends_with(".app") {
        return MacLaunchPlan::Direct {
            program: app.to_string(),
            args: args.to_vec(),
        };
    }
    let mut open_args = vec!["-a".to_string(), app.to_string()];
    if !args.is_empty() {
        open_args.push("--args".to_string());
        open_args.extend(args.iter().cloned());
    }
    MacLaunchPlan::Open { args: open_args }
}

/// One macOS window row as the pure lookups see it:
/// (window id, owning pid, title). A pid that could not be
/// read stays an `Err` so the lookup can surface it.
#[cfg(any(test, target_os = "macos"))]
type MacWindowRow = (Option<u32>, Result<u32, String>, String);

#[cfg(any(test, target_os = "macos"))]
fn find_mac_window(rows: &[MacWindowRow], window_id: u32) -> Result<(u32, String), String> {
    for (id, pid, title) in rows {
        if *id == Some(window_id) {
            return Ok((pid.clone()?, title.clone()));
        }
    }
    Err(format!("no window with id {window_id}"))
}

#[cfg(any(test, target_os = "macos"))]
fn mac_window_for_pid(rows: &[MacWindowRow], pid: u32) -> Option<u32> {
    for (id, row_pid, _title) in rows {
        if row_pid.as_ref().ok().copied() == Some(pid) {
            return *id;
        }
    }
    None
}

/// The argv for the macOS close script, or the refusal when
/// the window title could not be read (the Accessibility
/// window cannot be identified safely without it).
#[cfg(any(test, target_os = "macos"))]
fn mac_close_argv(window_id: u32, pid: u32, title: &str) -> Result<Vec<String>, String> {
    if title.trim().is_empty() {
        return Err(format!(
            "cannot close window {window_id}: its title could not be read, so the Accessibility window cannot be identified safely"
        ));
    }
    Ok(vec![pid.to_string(), title.to_string()])
}

/// Map one finished osascript run to the action outcome.
#[cfg(any(test, target_os = "macos"))]
fn osascript_result(action: &str, success: bool, stderr: &str) -> Result<(), String> {
    if success {
        Ok(())
    } else {
        Err(osascript_error(action, stderr))
    }
}

/// Fixed AppleScript for focusing by pid; the pid arrives as
/// argv (never interpolated into the script text).
#[cfg(any(test, target_os = "macos"))]
const MAC_FOCUS_SCRIPT: &str = "on run argv\nset targetPid to (item 1 of argv) as integer\ntell application \"System Events\" to set frontmost of (first process whose unix id is targetPid) to true\nend run";

/// Fixed AppleScript for closing one window by pid + title,
/// both passed as argv. AXClose presses the window's close
/// button, so an app with unsaved changes can still show its
/// save prompt (the session then reports the window as still
/// open instead of forcing it).
#[cfg(any(test, target_os = "macos"))]
const MAC_CLOSE_SCRIPT: &str = "on run argv\nset targetPid to (item 1 of argv) as integer\nset targetTitle to item 2 of argv\ntell application \"System Events\"\ntell (first process whose unix id is targetPid)\nperform action \"AXClose\" of (first window whose name is targetTitle)\nend tell\nend tell\nend run";

/// Turn an osascript failure into a user-actionable error: a
/// TCC denial names the exact Settings path (plan risk 2)
/// instead of surfacing a bare AppleScript code.
#[cfg(any(test, target_os = "macos"))]
fn osascript_error(action: &str, stderr: &str) -> String {
    let first = stderr.lines().next().unwrap_or("").trim();
    if stderr.contains("-1743") || stderr.to_ascii_lowercase().contains("not authorized") {
        format!(
            "{action} was refused by macOS privacy controls: grant Accessibility (and Automation for System Events) to this app in System Settings > Privacy & Security > Accessibility, then restart the app and retry"
        )
    } else if first.is_empty() {
        format!("{action} failed: osascript reported no detail")
    } else {
        format!("{action} failed: {first}")
    }
}

/// Linux X11 backend: EWMH over x11rb (Phase 0 measured stack:
/// Xvfb + openbox; xfwm4 does not publish the stacking list
/// xcap needs, and bare Xvfb has no window manager at all).
#[cfg(target_os = "linux")]
pub struct X11WindowBackend;

#[cfg(target_os = "linux")]
fn x11_connect() -> Result<(x11rb::rust_connection::RustConnection, u32), String> {
    use x11rb::connection::Connection as _;
    if wayland_session_type(std::env::var("XDG_SESSION_TYPE").ok().as_deref()) {
        return Err(WAYLAND_UNAVAILABLE.to_string());
    }
    let (conn, screen_num) = x11rb::rust_connection::RustConnection::connect(None)
        .map_err(|e| format!("connect to X server: {e} (window management needs an X11 session with a window manager)"))?;
    let root = conn
        .setup()
        .roots
        .get(screen_num)
        .map(|s| s.root)
        .ok_or_else(|| "X server reported no screen".to_string())?;
    Ok((conn, root))
}

#[cfg(target_os = "linux")]
fn x11_atom(conn: &x11rb::rust_connection::RustConnection, name: &str) -> Result<u32, String> {
    use x11rb::protocol::xproto::ConnectionExt as _;
    conn.intern_atom(false, name.as_bytes())
        .map_err(|e| format!("intern atom {name}: {e}"))?
        .reply()
        .map(|r| r.atom)
        .map_err(|e| format!("intern atom {name}: {e}"))
}

#[cfg(target_os = "linux")]
fn x11_send_ewmh(
    conn: &x11rb::rust_connection::RustConnection,
    root: u32,
    window: u32,
    atom: u32,
    data: [u32; 5],
) -> Result<(), String> {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{ClientMessageEvent, ConnectionExt as _, EventMask};
    let event = ClientMessageEvent::new(32, window, atom, data);
    conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        event,
    )
    .map_err(|e| format!("send EWMH message: {e}"))?
    .check()
    .map_err(|e| format!("send EWMH message: {e}"))?;
    conn.flush().map_err(|e| format!("flush X connection: {e}"))
}

#[cfg(target_os = "linux")]
fn x11_cardinal_property(
    conn: &x11rb::rust_connection::RustConnection,
    window: u32,
    atom: u32,
    cardinal_atom: u32,
) -> Result<Vec<u32>, String> {
    use x11rb::protocol::xproto::ConnectionExt as _;
    let reply = conn
        .get_property(false, window, atom, cardinal_atom, 0, u32::MAX)
        .map_err(|e| format!("read X property: {e}"))?
        .reply()
        .map_err(|e| format!("read X property: {e}"))?;
    Ok(parse_cardinals(&reply.value, reply.format))
}

#[cfg(target_os = "linux")]
impl WindowBackend for X11WindowBackend {
    fn launch(&self, app: &str, args: &[String]) -> Result<u32, String> {
        spawn_detached(app, args)
    }

    fn launch_url(&self, url: &str) -> Result<(), String> {
        spawn_detached("xdg-open", &[url.to_string()]).map(|_| ())
    }

    fn focus(&self, window_id: u32) -> Result<(), String> {
        let (conn, root) = x11_connect()?;
        let atom = x11_atom(&conn, "_NET_ACTIVE_WINDOW")?;
        x11_send_ewmh(&conn, root, window_id, atom, ewmh_focus_data())
    }

    fn close(&self, window_id: u32) -> Result<(), String> {
        let (conn, root) = x11_connect()?;
        let atom = x11_atom(&conn, "_NET_CLOSE_WINDOW")?;
        x11_send_ewmh(&conn, root, window_id, atom, ewmh_close_data())
    }

    fn unsaved_state(&self, _window_id: u32) -> UnsavedState {
        // X11/EWMH has no standard per-window dirty flag, so
        // the state is honestly unknown and close always asks
        // for its own approval (plan Phase 3).
        UnsavedState::Unknown
    }

    fn window_for_pid(&self, pid: u32) -> Result<Option<u32>, String> {
        let (conn, root) = x11_connect()?;
        let cardinal = x11_atom(&conn, "CARDINAL")?;
        let pid_atom = x11_atom(&conn, "_NET_WM_PID")?;
        // _NET_CLIENT_LIST is the EWMH list; some window
        // managers publish only the stacking variant, so fall
        // back to it when the plain list is empty.
        let mut clients =
            x11_cardinal_property(&conn, root, x11_atom(&conn, "_NET_CLIENT_LIST")?, cardinal)?;
        if clients.is_empty() {
            clients = x11_cardinal_property(
                &conn,
                root,
                x11_atom(&conn, "_NET_CLIENT_LIST_STACKING")?,
                cardinal,
            )?;
        }
        for window in clients {
            let pids = x11_cardinal_property(&conn, window, pid_atom, cardinal)?;
            if pids.first() == Some(&pid) {
                return Ok(Some(window));
            }
        }
        Ok(None)
    }
}

/// Windows backend: hand-declared user32/kernel32/advapi32 FFI
/// (no new dependency; the `windows` crate stays enigo's).
/// Headed-unmeasured in Phase 3 (no Windows machine in the
/// spike); the session verifies every effect through the
/// window list, so a refused call surfaces as an error, never
/// as fake success.
#[cfg(target_os = "windows")]
pub struct WindowsWindowBackend;

#[cfg(target_os = "windows")]
mod win32 {
    use std::ffi::c_void;

    pub type Hwnd = *mut c_void;
    pub type Handle = *mut c_void;
    pub type EnumWindowsProc = unsafe extern "system" fn(Hwnd, isize) -> i32;

    pub const WM_CLOSE: u32 = 0x0010;
    pub const SW_SHOWNORMAL: i32 = 1;
    pub const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    pub const TOKEN_QUERY: u32 = 0x0008;
    pub const TOKEN_INTEGRITY_LEVEL: u32 = 25;

    #[repr(C)]
    pub struct SidAndAttributes {
        pub sid: *mut c_void,
        pub attributes: u32,
    }

    #[repr(C)]
    pub struct TokenMandatoryLabel {
        pub label: SidAndAttributes,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        pub fn EnumWindows(callback: EnumWindowsProc, lparam: isize) -> i32;
        pub fn GetWindowThreadProcessId(hwnd: Hwnd, pid: *mut u32) -> u32;
        pub fn IsWindow(hwnd: Hwnd) -> i32;
        pub fn IsWindowVisible(hwnd: Hwnd) -> i32;
        pub fn SetForegroundWindow(hwnd: Hwnd) -> i32;
        pub fn PostMessageW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> i32;
    }

    // ShellExecuteW lives in shell32.dll, not user32: declaring
    // it in the user32 block above compiles but fails the MSVC
    // link with LNK2019 (PR #671 windows-check, 2026-12-02).
    #[link(name = "shell32")]
    unsafe extern "system" {
        pub fn ShellExecuteW(
            hwnd: Hwnd,
            operation: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show_cmd: i32,
        ) -> isize;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn GetCurrentProcess() -> Handle;
        pub fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        pub fn CloseHandle(handle: Handle) -> i32;
        pub fn GetLastError() -> u32;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        pub fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
        pub fn GetTokenInformation(
            token: Handle,
            class: u32,
            info: *mut c_void,
            len: u32,
            ret_len: *mut u32,
        ) -> i32;
    }

    /// Integrity level (last SID sub-authority) of a process
    /// token, or `None` when any step fails.
    pub fn integrity_level(pid: Option<u32>) -> Option<u32> {
        // SAFETY: every handle opened here is closed before
        // returning; the token-info buffer is sized by the
        // first GetTokenInformation call and only read while
        // it is alive.
        unsafe {
            let (process, owned) = match pid {
                Some(pid) => {
                    let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
                    if h.is_null() {
                        return None;
                    }
                    (h, true)
                }
                None => (GetCurrentProcess(), false),
            };
            let mut token: Handle = std::ptr::null_mut();
            let opened = OpenProcessToken(process, TOKEN_QUERY, &mut token);
            if owned {
                CloseHandle(process);
            }
            if opened == 0 || token.is_null() {
                return None;
            }
            let mut len: u32 = 0;
            GetTokenInformation(
                token,
                TOKEN_INTEGRITY_LEVEL,
                std::ptr::null_mut(),
                0,
                &mut len,
            );
            if len == 0 {
                CloseHandle(token);
                return None;
            }
            let mut buffer = vec![0u8; len as usize];
            let ok = GetTokenInformation(
                token,
                TOKEN_INTEGRITY_LEVEL,
                buffer.as_mut_ptr().cast(),
                len,
                &mut len,
            );
            CloseHandle(token);
            if ok == 0 {
                return None;
            }
            super::label_fits(buffer.len(), std::mem::size_of::<TokenMandatoryLabel>())?;
            let label = &*(buffer.as_ptr().cast::<TokenMandatoryLabel>());
            // Read for completeness: the integrity RID below is
            // the value that matters, attributes carries flags
            // (e.g. SE_GROUP_INTEGRITY) this check does not need.
            let _ = label.label.attributes;
            let sid = label.label.sid;
            if sid.is_null() {
                return None;
            }
            // The SID lives inside the token-info buffer;
            // validate every bound against the buffer length
            // before slicing it, so a short or corrupt
            // buffer yields None instead of an
            // out-of-bounds read. The SID header is 8
            // bytes; its count byte sizes the full SID.
            let sid_offset = (sid as usize).checked_sub(buffer.as_ptr() as usize)?;
            let header_end = sid_offset.checked_add(8)?;
            let header = buffer.get(sid_offset..header_end)?;
            let count = usize::from(header[1]);
            let range = super::sid_range(buffer.len(), sid_offset, count)?;
            super::sid_integrity_rid(&buffer[range])
        }
    }

    pub struct EnumCtx {
        pub pid: u32,
        pub found: u32,
    }

    pub unsafe extern "system" fn enum_proc(hwnd: Hwnd, lparam: isize) -> i32 {
        // SAFETY: lparam is the &mut EnumCtx the caller passed
        // to EnumWindows; it outlives the enumeration.
        unsafe {
            let ctx = &mut *(lparam as *mut EnumCtx);
            if IsWindowVisible(hwnd) == 0 {
                return 1;
            }
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid == ctx.pid {
                ctx.found = hwnd as usize as u32;
                return 0;
            }
            1
        }
    }
}

#[cfg(target_os = "windows")]
impl WindowsWindowBackend {
    fn hwnd(window_id: u32) -> Result<win32::Hwnd, String> {
        let hwnd = window_id as usize as win32::Hwnd;
        // SAFETY: IsWindow only reads the handle value.
        validate_hwnd(window_id, unsafe { win32::IsWindow(hwnd) })?;
        Ok(hwnd)
    }

    fn pid_of(hwnd: win32::Hwnd) -> u32 {
        let mut pid: u32 = 0;
        // SAFETY: pid is a live local the call writes through.
        unsafe { win32::GetWindowThreadProcessId(hwnd, &mut pid) };
        pid
    }

    fn refuse_if_elevated(window_id: u32, pid: u32, action: &str) -> Result<(), String> {
        elevation_refusal(
            window_id,
            pid,
            action,
            win32::integrity_level(Some(pid)),
            win32::integrity_level(None),
        )
    }
}

#[cfg(target_os = "windows")]
impl WindowBackend for WindowsWindowBackend {
    fn launch(&self, app: &str, args: &[String]) -> Result<u32, String> {
        spawn_detached(app, args)
    }

    fn launch_url(&self, url: &str) -> Result<(), String> {
        let operation = wide("open");
        let file = wide(url);
        // SAFETY: both wide strings are NUL-terminated and
        // outlive the call; null HWND/params/directory are
        // documented ShellExecuteW inputs.
        let result = unsafe {
            win32::ShellExecuteW(
                std::ptr::null_mut(),
                operation.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                win32::SW_SHOWNORMAL,
            )
        };
        if shell_execute_ok(result) {
            Ok(())
        } else {
            Err(format!(
                "open URL in default browser: ShellExecuteW returned {result}"
            ))
        }
    }

    fn focus(&self, window_id: u32) -> Result<(), String> {
        let hwnd = Self::hwnd(window_id)?;
        Self::refuse_if_elevated(window_id, Self::pid_of(hwnd), "focus")?;
        // SAFETY: hwnd was validated by IsWindow above.
        foreground_result(window_id, unsafe { win32::SetForegroundWindow(hwnd) })
    }

    fn close(&self, window_id: u32) -> Result<(), String> {
        let hwnd = Self::hwnd(window_id)?;
        Self::refuse_if_elevated(window_id, Self::pid_of(hwnd), "close")?;
        // SAFETY: hwnd was validated by IsWindow above.
        // WM_CLOSE asks the app to close; it may still show a
        // save prompt, which the session's disappearance check
        // reports instead of forcing the window shut.
        let ret = unsafe { win32::PostMessageW(hwnd, win32::WM_CLOSE, 0, 0) };
        // SAFETY: GetLastError reads thread-local state; read
        // unconditionally, the pure mapping decides its use.
        let code = close_error_code(ret, unsafe { win32::GetLastError() });
        post_close_result(window_id, ret, code)
    }

    fn unsaved_state(&self, _window_id: u32) -> UnsavedState {
        // Windows exposes no reliable per-window dirty flag to
        // another process; WM_CLOSE lets the app prompt, and
        // close always asks for its own approval first.
        UnsavedState::Unknown
    }

    fn window_for_pid(&self, pid: u32) -> Result<Option<u32>, String> {
        let mut ctx = win32::EnumCtx { pid, found: 0 };
        // SAFETY: ctx outlives the synchronous enumeration.
        unsafe { win32::EnumWindows(win32::enum_proc, &mut ctx as *mut _ as isize) };
        Ok(found_window(ctx.found))
    }
}

/// macOS backend: `open` for launch, System Events AppleScript
/// (argv-passed) for focus/close, xcap for pid/title lookup.
/// Headed-unmeasured in Phase 3; TCC denials surface with the
/// Settings path, and the session verifies every effect
/// through the window list.
#[cfg(target_os = "macos")]
pub struct MacWindowBackend;

#[cfg(target_os = "macos")]
fn mac_window_rows() -> Result<Vec<MacWindowRow>, String> {
    let windows = xcap::Window::all().map_err(|e| format!("list windows: {e}"))?;
    Ok(windows
        .iter()
        .map(|w| {
            let id = w.id().ok();
            let pid = w
                .pid()
                .map_err(|e| format!("window {} pid: {e}", id.unwrap_or(0)));
            (id, pid, w.title().unwrap_or_default())
        })
        .collect())
}

#[cfg(target_os = "macos")]
fn mac_window(window_id: u32) -> Result<(u32, String), String> {
    find_mac_window(&mac_window_rows()?, window_id)
}

#[cfg(target_os = "macos")]
fn run_osascript(action: &str, script: &str, argv: &[String]) -> Result<(), String> {
    let output = std::process::Command::new("osascript")
        .arg("-e")
        .arg(script)
        .arg("--")
        .args(argv)
        .output()
        .map_err(|e| format!("run osascript: {e}"))?;
    osascript_result(
        action,
        output.status.success(),
        &String::from_utf8_lossy(&output.stderr),
    )
}

#[cfg(target_os = "macos")]
impl WindowBackend for MacWindowBackend {
    fn launch(&self, app: &str, args: &[String]) -> Result<u32, String> {
        match mac_launch_plan(app, args) {
            MacLaunchPlan::Direct { program, args } => spawn_detached(&program, &args),
            // `open -a` does not expose the pid (0 = match by
            // window diff).
            MacLaunchPlan::Open { args } => spawn_detached("open", &args).map(|_| 0),
        }
    }

    fn launch_url(&self, url: &str) -> Result<(), String> {
        spawn_detached("open", &[url.to_string()]).map(|_| ())
    }

    fn focus(&self, window_id: u32) -> Result<(), String> {
        let (pid, _title) = mac_window(window_id)?;
        run_osascript("focus window", MAC_FOCUS_SCRIPT, &[pid.to_string()])
    }

    fn close(&self, window_id: u32) -> Result<(), String> {
        let (pid, title) = mac_window(window_id)?;
        let argv = mac_close_argv(window_id, pid, &title)?;
        run_osascript("close window", MAC_CLOSE_SCRIPT, &argv)
    }

    fn unsaved_state(&self, _window_id: u32) -> UnsavedState {
        // Accessibility exposes no reliable dirty flag across
        // apps; AXClose lets the app prompt, and close always
        // asks for its own approval first.
        UnsavedState::Unknown
    }

    fn window_for_pid(&self, pid: u32) -> Result<Option<u32>, String> {
        Ok(mac_window_for_pid(&mac_window_rows()?, pid))
    }
}

/// Platforms without a Phase 3 backend: window management is
/// observe-only there (plan Phase 0 rule), reported clearly
/// instead of faked.
#[cfg(any(
    test,
    not(any(target_os = "linux", target_os = "windows", target_os = "macos"))
))]
pub struct UnavailableWindowBackend;

#[cfg(any(
    test,
    not(any(target_os = "linux", target_os = "windows", target_os = "macos"))
))]
impl WindowBackend for UnavailableWindowBackend {
    fn launch(&self, _app: &str, _args: &[String]) -> Result<u32, String> {
        Err(WINDOW_UNAVAILABLE.to_string())
    }
    fn launch_url(&self, _url: &str) -> Result<(), String> {
        Err(WINDOW_UNAVAILABLE.to_string())
    }
    fn focus(&self, _window_id: u32) -> Result<(), String> {
        Err(WINDOW_UNAVAILABLE.to_string())
    }
    fn close(&self, _window_id: u32) -> Result<(), String> {
        Err(WINDOW_UNAVAILABLE.to_string())
    }
    fn unsaved_state(&self, _window_id: u32) -> UnsavedState {
        UnsavedState::Unknown
    }
    fn window_for_pid(&self, _pid: u32) -> Result<Option<u32>, String> {
        Err(WINDOW_UNAVAILABLE.to_string())
    }
}

#[cfg(any(
    test,
    not(any(target_os = "linux", target_os = "windows", target_os = "macos"))
))]
const WINDOW_UNAVAILABLE: &str = "window management is not available on this platform (observe-only: computer_windows and computer_screenshot still work where a capture backend exists)";

/// The window backend the tools use, per the Phase 0 matrix.
pub fn default_window_backend() -> Arc<dyn WindowBackend> {
    #[cfg(target_os = "linux")]
    {
        Arc::new(X11WindowBackend)
    }
    #[cfg(target_os = "windows")]
    {
        Arc::new(WindowsWindowBackend)
    }
    #[cfg(target_os = "macos")]
    {
        Arc::new(MacWindowBackend)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        Arc::new(UnavailableWindowBackend)
    }
}

/// Union of all monitor rectangles: (min_x, min_y, max_x, max_y)
/// with max exclusive. `None` when there are no monitors.
pub fn desktop_bounds(monitors: &[MonitorInfo]) -> Option<(i32, i32, i32, i32)> {
    let first = monitors.first()?;
    let mut min_x = first.x;
    let mut min_y = first.y;
    let mut max_x = first.x.saturating_add(first.width as i32);
    let mut max_y = first.y.saturating_add(first.height as i32);
    for m in &monitors[1..] {
        min_x = min_x.min(m.x);
        min_y = min_y.min(m.y);
        max_x = max_x.max(m.x.saturating_add(m.width as i32));
        max_y = max_y.max(m.y.saturating_add(m.height as i32));
    }
    Some((min_x, min_y, max_x, max_y))
}

pub fn point_in_bounds(bounds: (i32, i32, i32, i32), x: i32, y: i32) -> bool {
    let (min_x, min_y, max_x, max_y) = bounds;
    x >= min_x && x < max_x && y >= min_y && y < max_y
}

// ---------------------------------------------------------------------------
// Gate classification for input calls (plan section 6): the desktop
// copy of the browser gate-mark flow. The gate classifies a call
// from the focused window's title/app; the tool re-checks at
// runtime and refuses when the live target needs an approval the
// gate did not give. The backend exposes no element under the
// cursor, so title/app is the only signal — every mutating call
// still asks, and this heuristic only decides which specific
// approval the ask carries.
// ---------------------------------------------------------------------------

/// What the gate approved for one (session, signature) pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ComputerMark {
    pub password: bool,
    pub destructive: bool,
    /// The focused window could not be classified: none was
    /// focused, or its title could not be read. Such a target
    /// needs its own approval like a password target; an allow
    /// rule never auto-allows it (security review M1/M2).
    pub unclassified: bool,
    /// The focused window the gate classified. A password or
    /// destructive approval covers that window only: if focus
    /// moves before the input lands, the runtime re-check refuses
    /// instead of letting approved text land in another window.
    pub window_id: u32,
    /// Phase 3: the close target may hold unsaved changes, so
    /// closing it needs its own approval on top of the tool
    /// approval (plan Phase 3). Set whenever the backend cannot
    /// prove the window clean.
    pub unsaved: bool,
}

/// What the live target turned out to be at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ComputerRuntimeFlags {
    pub password: bool,
    pub destructive: bool,
    pub unclassified: bool,
    /// Phase 3 close target may hold unsaved changes.
    pub unsaved: bool,
}

static GATE_MARKS: std::sync::LazyLock<StdMutex<HashMap<(String, String), ComputerMark>>> =
    std::sync::LazyLock::new(|| StdMutex::new(HashMap::new()));

/// The newest gate mark per (session, tool), for the focus-change
/// re-check: the signature-keyed map above cannot answer "what
/// did the gate just approve" once focus has moved.
static LAST_GATE_MARKS: std::sync::LazyLock<StdMutex<HashMap<(String, String), ComputerMark>>> =
    std::sync::LazyLock::new(|| StdMutex::new(HashMap::new()));

static RUNTIME_FLAGS: std::sync::LazyLock<
    StdMutex<HashMap<(String, String), ComputerRuntimeFlags>>,
> = std::sync::LazyLock::new(|| StdMutex::new(HashMap::new()));

static LAST_FOCUSED: std::sync::LazyLock<StdMutex<HashMap<String, WindowInfo>>> =
    std::sync::LazyLock::new(|| StdMutex::new(HashMap::new()));

/// Phase 3: the last full window list per session, so the gate
/// can classify a focus/close target by id without a display
/// round-trip of its own. Updated by every session window read.
static LAST_WINDOWS: std::sync::LazyLock<StdMutex<HashMap<String, Vec<WindowInfo>>>> =
    std::sync::LazyLock::new(|| StdMutex::new(HashMap::new()));

/// Phase 3 test seam state: seeded unsaved states per
/// (session, window id) for gate tests without a display.
static SEEDED_UNSAVED: std::sync::LazyLock<StdMutex<HashMap<(String, u32), UnsavedState>>> =
    std::sync::LazyLock::new(|| StdMutex::new(HashMap::new()));

fn mark_signature(tool: &str, focused_id: u32) -> String {
    format!("{tool}:{focused_id}")
}

/// Password-field hints in a window title or app name. Matched
/// against the focused window only; typed text is never inspected.
pub fn password_hint(text: &str) -> bool {
    let l = text.to_lowercase();
    [
        "password",
        "passcode",
        "sign in",
        "sign-in",
        "signin",
        "log in",
        "log-in",
        "login",
        "credential",
        "unlock",
        "authentication",
        "one-time code",
        "verification code",
        // Vietnamese login wording (security review L4).
        "đăng nhập",
        "mật khẩu",
        "dang nhap",
        "mat khau",
    ]
    .iter()
    .any(|k| l.contains(k))
}

pub fn flags_for_window(w: &WindowInfo) -> ComputerRuntimeFlags {
    let text = format!("{} {}", w.title, w.app);
    ComputerRuntimeFlags {
        password: password_hint(&text),
        destructive: crate::browser::text_hints_destructive(&text),
        // An unreadable (empty) title blinds the password and
        // destructive heuristics above, so the window counts as
        // unclassified and needs its own approval (M2).
        unclassified: w.title.trim().is_empty(),
        // Unsaved state comes from the window backend, not the
        // title heuristics; the close path sets it separately.
        unsaved: false,
    }
}

/// Chords that close, quit or lock by themselves, whatever window
/// they land in. They always need the destructive-action approval,
/// even in a plain window (security review M4). Modifier matching
/// is by subset: ctrl+shift+q still quits, so extra modifiers do
/// not wash the classification off.
pub fn chord_is_destructive(chord: &KeyChord) -> bool {
    chord_is_destructive_on(chord, cfg!(target_os = "macos"))
}

/// Platform-parameterized core of [`chord_is_destructive`]: `macos`
/// is a parameter instead of a direct `cfg!` so the macOS-only
/// chords stay unit-testable on every CI platform.
fn chord_is_destructive_on(chord: &KeyChord, macos: bool) -> bool {
    let has = |m: Modifier| chord.modifiers.contains(&m);
    match chord.key {
        NamedKey::F(4) => has(Modifier::Alt),
        NamedKey::Char(c) => match c.to_ascii_lowercase() {
            // quit / close tab or window; on macOS the same
            // actions are Cmd+Q / Cmd+W (Meta), not Ctrl+Q / Ctrl+W
            'q' | 'w' => has(Modifier::Control) || (macos && has(Modifier::Meta)),
            // lock screen (super+l)
            'l' => has(Modifier::Meta),
            _ => false,
        },
        _ => false,
    }
}

/// Test seam: seed the audit cache with a focused window so gate
/// tests can classify without a display.
#[cfg(test)]
pub(crate) fn seed_focused_window_for_test(session_key: &str, w: WindowInfo) {
    record_last_focused(session_key, &w);
}

fn record_last_focused(session_key: &str, w: &WindowInfo) {
    let mut cache = LAST_FOCUSED.lock().unwrap_or_else(|e| e.into_inner());
    cache.insert(session_key.to_string(), w.clone());
}

fn record_last_windows(session_key: &str, windows: &[WindowInfo]) {
    let mut cache = LAST_WINDOWS.lock().unwrap_or_else(|e| e.into_inner());
    cache.insert(session_key.to_string(), windows.to_vec());
    if let Some(w) = windows.iter().find(|w| w.focused) {
        record_last_focused(session_key, w);
    }
}

/// Test seam: seed the window-list cache so gate tests can
/// classify focus/close targets without a display.
#[cfg(test)]
pub(crate) fn seed_windows_for_test(session_key: &str, windows: Vec<WindowInfo>) {
    record_last_windows(session_key, &windows);
}

/// Test seam: seed one window's unsaved state for gate tests.
#[cfg(test)]
pub(crate) fn seed_unsaved_state_for_test(session_key: &str, window_id: u32, state: UnsavedState) {
    let mut seeded = SEEDED_UNSAVED.lock().unwrap_or_else(|e| e.into_inner());
    seeded.insert((session_key.to_string(), window_id), state);
}

/// The session's current window list for gate classification:
/// live through the session when it exists and is not locked,
/// otherwise the last list any computer call saw.
pub fn windows_for(session_key: &str) -> Option<Vec<WindowInfo>> {
    let session = {
        let sessions = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
        sessions.get(session_key).cloned()
    };
    if let Some(session) = session
        && let Ok(s) = session.try_lock()
        && let Ok(windows) = s.list_windows()
    {
        return Some(windows);
    }
    let cache = LAST_WINDOWS.lock().unwrap_or_else(|e| e.into_inner());
    cache.get(session_key).cloned()
}

/// One window by id for gate classification and audit.
pub fn window_for(session_key: &str, window_id: u32) -> Option<WindowInfo> {
    windows_for(session_key)?
        .into_iter()
        .find(|w| w.id == window_id)
}

/// Unsaved state of one window for gate classification: live
/// through the session's window backend when available,
/// otherwise the seeded test state, otherwise `Unknown`
/// (fail-closed: close asks for its own approval).
pub fn unsaved_state_for(session_key: &str, window_id: u32) -> UnsavedState {
    let session = {
        let sessions = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
        sessions.get(session_key).cloned()
    };
    if let Some(session) = session
        && let Ok(s) = session.try_lock()
    {
        return s.unsaved_state(window_id);
    }
    let seeded = SEEDED_UNSAVED.lock().unwrap_or_else(|e| e.into_inner());
    seeded
        .get(&(session_key.to_string(), window_id))
        .copied()
        .unwrap_or(UnsavedState::Unknown)
}

/// Audit target label for one computer call (plan section 6):
/// the window/app the call acts on. Input tools name the
/// focused window; focus/close name their target window;
/// launch names the app (or the URL host, never the full URL).
pub fn audit_target_label(session_key: &str, tool_name: &str, input: &Value) -> String {
    if tool_name == COMPUTER_LAUNCH {
        if let Some(app) = input.get("app").and_then(Value::as_str) {
            let app = app.replace(['\n', '\r'], " ");
            return format!("app \"{app}\"");
        }
        if let Some(url) = input.get("url").and_then(Value::as_str) {
            return format!("url host \"{}\"", url_host(url));
        }
        return "unknown".to_string();
    }
    if tool_name == COMPUTER_FOCUS || tool_name == COMPUTER_CLOSE {
        if let Some(id) = input
            .get("window_id")
            .and_then(Value::as_u64)
            .and_then(|id| u32::try_from(id).ok())
        {
            return match window_for(session_key, id) {
                Some(w) => window_label(&w),
                None => format!("window {id}"),
            };
        }
        return "unknown".to_string();
    }
    focused_window_label(session_key)
}

/// The focused window for a session, for gate classification and
/// audit. Reads live through the session when it exists and is not
/// locked (the gate runs before the tool call, so it is free);
/// otherwise falls back to the last window any computer call saw.
pub fn focused_window_for(session_key: &str) -> Option<WindowInfo> {
    let session = {
        let sessions = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
        sessions.get(session_key).cloned()
    };
    if let Some(session) = session
        && let Ok(s) = session.try_lock()
        && let Some(w) = s.focused_window()
    {
        return Some(w);
    }
    let cache = LAST_FOCUSED.lock().unwrap_or_else(|e| e.into_inner());
    cache.get(session_key).cloned()
}

/// Short label of the focused window for audit lines. Never
/// includes typed text.
pub fn focused_window_label(session_key: &str) -> String {
    match focused_window_for(session_key) {
        Some(w) => window_label(&w),
        None => "unknown".to_string(),
    }
}

/// The audit line for one performed input call (plan section 6).
/// Split from the `eprintln!` so the exact format is unit-testable.
fn audit_line(tool: &str, detail: &str, focused: Option<&WindowInfo>, shot: &ShotInfo) -> String {
    format!(
        "computer input: tool={tool} {detail} window={} shot={}",
        focused
            .map(window_audit_label)
            .unwrap_or_else(|| "unknown".to_string()),
        shot.path.display()
    )
}

fn window_label(w: &WindowInfo) -> String {
    let title = w.title.replace(['\n', '\r'], " ");
    format!("\"{title}\" ({})", w.app)
}

/// The audit-log label for one window (issue #667): window id and
/// app only. The title never enters the durable audit log because
/// titles can carry document names, page titles, and chat subjects.
fn window_audit_label(w: &WindowInfo) -> String {
    format!("id={} ({})", w.id, w.app)
}

/// The audit line for one performed Phase 3 window call (plan
/// section 6): tool, action detail, target window/app. Never
/// includes typed text, clipboard content, or pixels.
fn window_audit_line(tool: &str, detail: &str, target_label: &str) -> String {
    format!("computer window: tool={tool} {detail} window={target_label}")
}

/// One window in the `computer_windows` line format, shared by
/// the Phase 3 tool results so ids parse the same way.
fn window_line(w: &WindowInfo) -> String {
    let title = w.title.replace(['\n', '\r'], " ");
    format!(
        "id={} title=\"{}\" app=\"{}\" {}x{} at {},{} {}",
        w.id,
        title,
        w.app,
        w.width,
        w.height,
        w.x,
        w.y,
        if w.focused { "focused" } else { "" }
    )
}

fn record_gate_mark(session_key: &str, signature: &str, mark: ComputerMark) {
    let mut marks = GATE_MARKS.lock().unwrap_or_else(|e| e.into_inner());
    marks.insert((session_key.to_string(), signature.to_string()), mark);
}

fn record_last_gate_mark(session_key: &str, tool_name: &str, mark: ComputerMark) {
    let mut marks = LAST_GATE_MARKS.lock().unwrap_or_else(|e| e.into_inner());
    marks.insert((session_key.to_string(), tool_name.to_string()), mark);
}

fn last_gate_mark(session_key: &str, tool_name: &str) -> Option<ComputerMark> {
    let marks = LAST_GATE_MARKS.lock().unwrap_or_else(|e| e.into_inner());
    marks
        .get(&(session_key.to_string(), tool_name.to_string()))
        .copied()
}

fn gate_mark_for(session_key: &str, signature: &str) -> ComputerMark {
    let marks = GATE_MARKS.lock().unwrap_or_else(|e| e.into_inner());
    marks
        .get(&(session_key.to_string(), signature.to_string()))
        .copied()
        .unwrap_or_default()
}

fn record_runtime_flags(session_key: &str, signature: &str, flags: ComputerRuntimeFlags) {
    let mut all = RUNTIME_FLAGS.lock().unwrap_or_else(|e| e.into_inner());
    all.insert((session_key.to_string(), signature.to_string()), flags);
}

fn runtime_flags_for(session_key: &str, signature: &str) -> Option<ComputerRuntimeFlags> {
    let all = RUNTIME_FLAGS.lock().unwrap_or_else(|e| e.into_inner());
    all.get(&(session_key.to_string(), signature.to_string()))
        .copied()
}

/// Gate-time classification of one input call (plan section 6).
/// Uses the focused window's title/app plus any runtime flags an
/// earlier refusal recorded for the same target signature. Writes
/// the mark for the runtime re-check and returns it.
pub(crate) fn classify_computer_call(
    tool_name: &str,
    session_key: &str,
    chord: Option<&KeyChord>,
) -> ComputerMark {
    let focused = focused_window_for(session_key);
    let fid = focused.as_ref().map(|w| w.id).unwrap_or(0);
    let sig = mark_signature(tool_name, fid);
    let mut mark = ComputerMark {
        window_id: fid,
        ..ComputerMark::default()
    };
    match &focused {
        Some(w) => {
            let f = flags_for_window(w);
            mark.password = f.password;
            mark.destructive = f.destructive;
            mark.unclassified = f.unclassified;
        }
        // No focused window known: the target cannot be
        // classified, so it needs its own approval instead of
        // passing on an allow rule (M1, fail-closed).
        None => mark.unclassified = true,
    }
    if let Some(f) = runtime_flags_for(session_key, &sig) {
        mark.password |= f.password;
        mark.destructive |= f.destructive;
        mark.unclassified |= f.unclassified;
        mark.unsaved |= f.unsaved;
    }
    if let Some(c) = chord
        && chord_is_destructive(c)
    {
        mark.destructive = true;
    }
    record_gate_mark(session_key, &sig, mark);
    record_last_gate_mark(session_key, tool_name, mark);
    mark
}

/// Runtime re-check (plan section 6): the live focused window says
/// what the action really targets. When it hints at a password
/// field or a destructive action and the gate did not mark this
/// target as such, refuse and record the real flags, so the next
/// gate evaluation classifies it correctly and asks the user for
/// that specific action.
pub(crate) fn check_computer_gate_mark(
    session_key: &str,
    tool_name: &str,
    focused: Option<&WindowInfo>,
) -> Result<(), String> {
    let fid = focused.map(|w| w.id).unwrap_or(0);
    let sig = mark_signature(tool_name, fid);
    let runtime = focused.map(flags_for_window).unwrap_or_default();
    // Focus-change guard: a password or destructive approval
    // covers the window the gate classified. If focus moved (or
    // vanished) before the input lands, refuse — approved text
    // must not land in a different window than the one approved.
    if let Some(gm) = last_gate_mark(session_key, tool_name)
        && (gm.password || gm.destructive)
        && gm.window_id != fid
    {
        record_runtime_flags(session_key, &sig, runtime);
        let now = if fid == 0 {
            "no window".to_string()
        } else {
            format!("window {fid}")
        };
        return Err(format!(
            "refused: the focused window changed since approval (approved window {}, now {now}). The approval covered a password or destructive target in the earlier window; ask the user to approve again for the current window, then retry the same call.",
            gm.window_id
        ));
    }
    // Vanish guard: the gate classified a real window, but no
    // window is focused now. Input would land on an unknown
    // target, so refuse instead of failing open (M1).
    if fid == 0
        && let Some(gm) = last_gate_mark(session_key, tool_name)
        && gm.window_id != 0
    {
        record_runtime_flags(session_key, &sig, runtime);
        return Err(format!(
            "refused: no window is focused now, but the gate classified window {}. Input on an unknown target is refused; focus the target window, ask the user to approve again, then retry the same call.",
            gm.window_id
        ));
    }
    if !runtime.password && !runtime.destructive && !runtime.unclassified {
        return Ok(());
    }
    let mark = gate_mark_for(session_key, &sig);
    let mut missing: Vec<&str> = Vec::new();
    if runtime.password && !mark.password {
        missing.push("a separate approval for a password field");
    }
    if runtime.destructive && !mark.destructive {
        missing.push("a separate approval for a destructive action");
    }
    if runtime.unclassified && !mark.unclassified {
        missing
            .push("a separate approval for an unclassified window (its title could not be read)");
    }
    if missing.is_empty() {
        return Ok(());
    }
    record_runtime_flags(session_key, &sig, runtime);
    Err(format!(
        "refused: this action needs {} first. The permission gate did not approve this specific action (its mark is missing or stale). Ask the user to approve it, then retry the same call.",
        missing.join(", ")
    ))
}

/// Gate-time classification of one Phase 3 window call (plan
/// section 6 + Phase 3). Focus/close classify their target
/// window (title/app heuristics plus, for close, the unsaved
/// state); launch classifies the app target (a destructive
/// hint in the app name needs its own approval; a URL launch
/// is controlled by the browser target check instead). A
/// target that cannot be found or read is unclassified, so it
/// asks for its own approval instead of passing (fail-closed,
/// the Phase 2 M1 rule). Writes the mark for the runtime
/// re-check and returns it.
pub(crate) fn classify_window_call(
    tool_name: &str,
    session_key: &str,
    input: &Value,
) -> ComputerMark {
    let mut mark = ComputerMark::default();
    if tool_name == COMPUTER_LAUNCH {
        mark.window_id = 0;
        if let Some(app) = input.get("app").and_then(Value::as_str) {
            mark.destructive = crate::browser::text_hints_destructive(app);
        }
    } else {
        let target_id = input
            .get("window_id")
            .and_then(Value::as_u64)
            .and_then(|id| u32::try_from(id).ok())
            .filter(|id| *id != 0);
        match target_id {
            Some(id) => {
                mark.window_id = id;
                match window_for(session_key, id) {
                    Some(w) => {
                        let f = flags_for_window(&w);
                        mark.password = f.password;
                        mark.destructive = f.destructive;
                        mark.unclassified = f.unclassified;
                    }
                    None => mark.unclassified = true,
                }
                if tool_name == COMPUTER_CLOSE {
                    mark.unsaved = unsaved_state_for(session_key, id).may_hold_unsaved();
                }
            }
            None => mark.unclassified = true,
        }
    }
    let sig = mark_signature(tool_name, mark.window_id);
    if let Some(f) = runtime_flags_for(session_key, &sig) {
        mark.password |= f.password;
        mark.destructive |= f.destructive;
        mark.unclassified |= f.unclassified;
        mark.unsaved |= f.unsaved;
    }
    record_gate_mark(session_key, &sig, mark);
    record_last_gate_mark(session_key, tool_name, mark);
    mark
}

/// Runtime re-check for Phase 3 window calls: the live target
/// says what the action really acts on. A separate approval
/// (password, destructive, or unsaved-changes) covers the
/// window the gate classified; acting on a different window,
/// or on a target whose live flags exceed the gate mark, is
/// refused and the real flags are recorded so the next gate
/// evaluation asks for that specific action.
pub(crate) fn check_window_gate_mark(
    session_key: &str,
    tool_name: &str,
    target_id: u32,
    runtime: ComputerRuntimeFlags,
) -> Result<(), String> {
    let sig = mark_signature(tool_name, target_id);
    if let Some(gm) = last_gate_mark(session_key, tool_name)
        && (gm.password || gm.destructive || gm.unsaved)
        && gm.window_id != target_id
    {
        record_runtime_flags(session_key, &sig, runtime);
        return Err(format!(
            "refused: the target window changed since approval (approved window {}, now window {target_id}). The approval covered a password, destructive, or unsaved-changes target in the earlier window; ask the user to approve again for the current window, then retry the same call.",
            gm.window_id
        ));
    }
    if !runtime.password && !runtime.destructive && !runtime.unclassified && !runtime.unsaved {
        return Ok(());
    }
    let mark = gate_mark_for(session_key, &sig);
    let mut missing: Vec<&str> = Vec::new();
    if runtime.password && !mark.password {
        missing.push("a separate approval for a password field");
    }
    if runtime.destructive && !mark.destructive {
        missing.push("a separate approval for a destructive action");
    }
    if runtime.unsaved && !mark.unsaved {
        missing.push("a separate approval to close a window that may hold unsaved changes");
    }
    if runtime.unclassified && !mark.unclassified {
        missing
            .push("a separate approval for an unclassified window (its title could not be read)");
    }
    if missing.is_empty() {
        return Ok(());
    }
    record_runtime_flags(session_key, &sig, runtime);
    Err(format!(
        "refused: this action needs {} first. The permission gate did not approve this specific action (its mark is missing or stale). Ask the user to approve it, then retry the same call.",
        missing.join(", ")
    ))
}

/// Downscale `img` so its long edge is at most `max_edge` (Lanczos3).
/// Images already at or below the cap, and `max_edge == 0`, are
/// returned untouched; never upscales.
pub fn downscale_to_max_edge(img: RgbaImage, max_edge: u32) -> RgbaImage {
    let (w, h) = img.dimensions();
    let long = w.max(h);
    if max_edge == 0 || long <= max_edge {
        return img;
    }
    let scale = max_edge as f64 / long as f64;
    let nw = ((w as f64 * scale).round() as u32).max(1);
    let nh = ((h as f64 * scale).round() as u32).max(1);
    image::imageops::resize(&img, nw, nh, image::imageops::FilterType::Lanczos3)
}

fn encode_png(img: &RgbaImage) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    let mut cur = std::io::Cursor::new(&mut buf);
    img.write_to(&mut cur, image::ImageFormat::Png)
        .map_err(|e| format!("encode PNG: {e}"))?;
    Ok(buf)
}

/// What a screenshot captures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScreenshotTarget {
    /// A whole monitor; `None` means the primary monitor.
    FullScreen { monitor: Option<usize> },
    /// One window by the id `computer_windows` reports.
    Window(u32),
    /// An absolute-screen rectangle (x, y, width, height).
    Region {
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    },
}

/// The newest screenshot a session saved. Input tools report it
/// so coordinates always name the screenshot they refer to (plan
/// Phase 2: a stale screenshot cannot silently mis-click).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShotInfo {
    pub path: PathBuf,
    /// Saved image size (after the downscale cap).
    pub width: u32,
    pub height: u32,
    /// Size the backend captured, before downscaling. Input
    /// coordinates are absolute desktop pixels, so a caller
    /// grounding on the saved image scales by
    /// captured/saved on each axis.
    pub captured_width: u32,
    pub captured_height: u32,
    pub n: u32,
    /// When the shot was taken, so input results can state the
    /// screenshot's age (plan risk 4: a stale screenshot must not
    /// silently mis-click).
    pub captured_at: std::time::Instant,
}

/// One desktop session, mirroring `BrowserSession`: one session per
/// agent run, lazy start (the backends need no process — xcap and
/// enigo are libraries), artifacts written under the session work
/// dir.
/// Bounded polling for Phase 3 window effects: re-read the
/// window list until the effect is visible or the attempts run
/// out (the #622 lesson: wait on the observed condition with a
/// reported deadline, never on a fixed sleep as
/// synchronisation). The interval only paces the re-reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollConfig {
    pub attempts: usize,
    pub interval: std::time::Duration,
}

impl Default for PollConfig {
    fn default() -> Self {
        Self {
            attempts: 100,
            interval: std::time::Duration::from_millis(100),
        }
    }
}

/// Whether the poll loop sleeps after attempt `attempt`
/// (0-based): between attempts, never after the last one.
fn poll_should_sleep(attempt: usize, attempts: usize) -> bool {
    attempt + 1 < attempts
}

pub struct ComputerSession {
    work_dir: PathBuf,
    shot_count: u32,
    backend: Arc<dyn ScreenBackend>,
    input: Arc<dyn InputBackend>,
    window_backend: Arc<dyn WindowBackend>,
    poll: PollConfig,
    session_key: String,
    last_shot: Option<ShotInfo>,
}

impl ComputerSession {
    pub fn new(
        session_key: String,
        work_dir: PathBuf,
        backend: Arc<dyn ScreenBackend>,
        input: Arc<dyn InputBackend>,
    ) -> Self {
        Self::new_full(
            session_key,
            work_dir,
            backend,
            input,
            default_window_backend(),
            PollConfig::default(),
        )
    }

    pub fn new_full(
        session_key: String,
        work_dir: PathBuf,
        backend: Arc<dyn ScreenBackend>,
        input: Arc<dyn InputBackend>,
        window_backend: Arc<dyn WindowBackend>,
        poll: PollConfig,
    ) -> Self {
        Self {
            work_dir,
            shot_count: 0,
            backend,
            input,
            window_backend,
            poll,
            session_key,
            last_shot: None,
        }
    }

    pub fn session_key(&self) -> &str {
        &self.session_key
    }

    pub fn last_shot(&self) -> Option<&ShotInfo> {
        self.last_shot.as_ref()
    }

    /// Capture a screenshot, downscale to the default cap, and save it
    /// as `computer-screenshot-{n}.png` under the session work dir.
    /// Returns (path, file size in bytes, width, height) — the same
    /// contract as `browser_screenshot`.
    pub fn screenshot(
        &mut self,
        target: ScreenshotTarget,
    ) -> Result<(PathBuf, u64, u32, u32), String> {
        let img = match target {
            ScreenshotTarget::FullScreen { monitor } => {
                let index = match monitor {
                    Some(i) => i,
                    None => self.primary_monitor_index()?,
                };
                self.backend.capture_monitor(index)?
            }
            ScreenshotTarget::Window(id) => self.backend.capture_window(id)?,
            ScreenshotTarget::Region {
                x,
                y,
                width,
                height,
            } => self.backend.capture_region(x, y, width, height)?,
        };
        let (captured_width, captured_height) = img.dimensions();
        let img = downscale_to_max_edge(img, DEFAULT_MAX_EDGE);
        let (width, height) = img.dimensions();
        let bytes = encode_png(&img)?;
        std::fs::create_dir_all(&self.work_dir)
            .map_err(|e| format!("create work dir {}: {e}", self.work_dir.display()))?;
        self.shot_count += 1;
        let path = self
            .work_dir
            .join(format!("computer-screenshot-{}.png", self.shot_count));
        std::fs::write(&path, &bytes).map_err(|e| format!("write {}: {e}", path.display()))?;
        self.last_shot = Some(ShotInfo {
            path: path.clone(),
            width,
            height,
            captured_width,
            captured_height,
            n: self.shot_count,
            captured_at: std::time::Instant::now(),
        });
        Ok((path, bytes.len() as u64, width, height))
    }

    pub fn list_windows(&self) -> Result<Vec<WindowInfo>, String> {
        let windows = self.backend.windows()?;
        record_last_windows(&self.session_key, &windows);
        Ok(windows)
    }

    /// Unsaved state of one window through the window backend.
    pub fn unsaved_state(&self, window_id: u32) -> UnsavedState {
        self.window_backend.unsaved_state(window_id)
    }

    /// The focused window right now, or `None` when the backend
    /// cannot list windows or none is focused. Updates the audit
    /// cache the permission gate reads.
    pub fn focused_window(&self) -> Option<WindowInfo> {
        self.list_windows().ok()?.into_iter().find(|w| w.focused)
    }

    /// The screenshot input coordinates refer to: the last one the
    /// session took, or a fresh full-screen shot when there is
    /// none, so a call never acts on coordinates with no named
    /// screenshot behind them.
    fn ensure_shot(&mut self) -> Result<ShotInfo, String> {
        if self.last_shot.is_none() {
            self.screenshot(ScreenshotTarget::FullScreen { monitor: None })?;
        }
        self.last_shot
            .clone()
            .ok_or_else(|| "screenshot did not record a shot".to_string())
    }

    fn shot_reference(shot: &ShotInfo) -> String {
        format!(
            "coordinates refer to {} ({}x{} image, captured at {}x{}, taken {}s ago; pass absolute desktop pixels)",
            shot.path.display(),
            shot.width,
            shot.height,
            shot.captured_width,
            shot.captured_height,
            shot.captured_at.elapsed().as_secs()
        )
    }

    fn focused_reference(focused: Option<&WindowInfo>) -> String {
        match focused {
            Some(w) => format!("focused window {}", window_label(w)),
            None => "focused window unknown".to_string(),
        }
    }

    /// Audit line for one performed input call (plan section 6):
    /// tool, coordinates or character count, target window,
    /// screenshot. Typed text is never logged.
    fn audit_input(
        &self,
        tool: &str,
        detail: &str,
        focused: Option<&WindowInfo>,
        shot: &ShotInfo,
    ) -> String {
        let line = audit_line(tool, detail, focused, shot);
        eprintln!("{line}");
        line
    }

    /// Audit a failed input attempt (plan section 6: every
    /// mutating call is logged). A backend error can leave
    /// partial input behind — half-typed text, a press without
    /// its release — so the attempt is logged with its outcome
    /// instead of vanishing.
    fn audit_input_error(
        &self,
        tool: &str,
        detail: &str,
        focused: Option<&WindowInfo>,
        shot: &ShotInfo,
    ) -> String {
        self.audit_input(tool, &format!("{detail} outcome=error"), focused, shot)
    }

    /// Post-input focus re-read (security review M3): focus can
    /// move between the pre-flight check and the input landing (a
    /// popup steals focus, the user alt-tabs). The input cannot be
    /// taken back, but the result must say so instead of silently
    /// claiming the input landed in the window the gate
    /// classified. Returns the warning text and the window focus
    /// moved to.
    fn focus_change_note(
        &self,
        before: Option<&WindowInfo>,
    ) -> Option<(String, Option<WindowInfo>)> {
        let before = before?;
        let after = self.focused_window();
        match &after {
            Some(a) if a.id == before.id => None,
            Some(a) => Some((
                format!(
                    "focus changed after input: was window {}, now window {}",
                    before.id, a.id
                ),
                after,
            )),
            None => Some((
                format!(
                    "focus changed after input: was window {}, now no window is focused",
                    before.id
                ),
                after,
            )),
        }
    }

    /// Append the post-input focus warning (M3) to a successful
    /// result, auditing the change against the window focus
    /// moved to.
    fn with_focus_change_note(
        &self,
        tool: &str,
        detail: &str,
        before: Option<&WindowInfo>,
        shot: &ShotInfo,
        mut out: String,
    ) -> String {
        if let Some((note, after)) = self.focus_change_note(before) {
            self.audit_input(
                tool,
                &format!("{detail} outcome=focus_changed_after_input"),
                after.as_ref(),
                shot,
            );
            out.push_str(&format!("; warning: {note}"));
        }
        out
    }

    /// Shared pre-flight for coordinate input: validate the point
    /// against the live desktop bounds, bind the call to a
    /// screenshot, and run the gate-mark re-check against the live
    /// focused window. Nothing touches the input backend before
    /// all three pass.
    fn prepare_input(
        &mut self,
        tool: &str,
        x: i32,
        y: i32,
    ) -> Result<(ShotInfo, Option<WindowInfo>), String> {
        let monitors = self.backend.monitors()?;
        let bounds = desktop_bounds(&monitors).ok_or_else(|| "no monitors found".to_string())?;
        if !point_in_bounds(bounds, x, y) {
            return Err(format!(
                "coordinates ({x}, {y}) are outside the desktop bounds ({}, {})..({}, {})",
                bounds.0, bounds.1, bounds.2, bounds.3
            ));
        }
        let shot = self.ensure_shot()?;
        let focused = self.focused_window();
        check_computer_gate_mark(&self.session_key, tool, focused.as_ref())?;
        Ok((shot, focused))
    }

    /// Pre-flight for keyboard input, which has no coordinates:
    /// bind to a screenshot and re-check the gate mark against the
    /// live focused window the keys will land in.
    fn prepare_input_no_coords(
        &mut self,
        tool: &str,
    ) -> Result<(ShotInfo, Option<WindowInfo>), String> {
        self.prepare_keyboard(tool, None)
    }

    /// Keyboard pre-flight with an optional target window (plan
    /// Phase 2: `computer_type` takes an optional target window).
    /// The target is a binding, not a focus request: typing fails
    /// unless that window is the focused one right now, so text
    /// cannot land in a different app than the one named. Focusing
    /// a window is Phase 3 (`computer_focus`).
    fn prepare_keyboard(
        &mut self,
        tool: &str,
        target_window: Option<u32>,
    ) -> Result<(ShotInfo, Option<WindowInfo>), String> {
        let shot = self.ensure_shot()?;
        let focused = self.focused_window();
        if let Some(id) = target_window {
            match &focused {
                Some(w) if w.id == id => {}
                Some(w) => {
                    return Err(format!(
                        "window {id} is not focused (window {} is focused); click the target window first",
                        w.id
                    ));
                }
                None => {
                    return Err(format!(
                        "window {id} is not focused (no window is focused); click the target window first"
                    ));
                }
            }
        }
        check_computer_gate_mark(&self.session_key, tool, focused.as_ref())?;
        Ok((shot, focused))
    }

    pub fn move_pointer(&mut self, x: i32, y: i32) -> Result<String, String> {
        let (shot, focused) = self.prepare_input(COMPUTER_MOVE, x, y)?;
        if let Err(e) = self.input.move_to(x, y) {
            self.audit_input_error(
                COMPUTER_MOVE,
                &format!("x={x} y={y}"),
                focused.as_ref(),
                &shot,
            );
            return Err(e);
        }
        let detail = format!("x={x} y={y}");
        self.audit_input(COMPUTER_MOVE, &detail, focused.as_ref(), &shot);
        Ok(self.with_focus_change_note(
            COMPUTER_MOVE,
            &detail,
            focused.as_ref(),
            &shot,
            format!(
                "moved pointer to ({x}, {y}); {}; {}",
                Self::shot_reference(&shot),
                Self::focused_reference(focused.as_ref())
            ),
        ))
    }

    pub fn click(
        &mut self,
        x: i32,
        y: i32,
        button: MouseButton,
        count: u32,
    ) -> Result<String, String> {
        let (shot, focused) = self.prepare_input(COMPUTER_CLICK, x, y)?;
        let detail = format!("x={x} y={y} button={} count={count}", button.as_str());
        let attempt = (|| -> Result<(), String> {
            self.input.move_to(x, y)?;
            for _ in 0..count {
                self.input.button(button, true)?;
                if let Err(e) = self.input.button(button, false) {
                    // A failed release can leave the button stuck
                    // down; retry the release once before giving up.
                    self.input
                        .button(button, false)
                        .map_err(|e2| format!("{e}; release retry also failed: {e2}"))?;
                }
            }
            Ok(())
        })();
        if let Err(e) = attempt {
            self.audit_input_error(COMPUTER_CLICK, &detail, focused.as_ref(), &shot);
            return Err(e);
        }
        self.audit_input(COMPUTER_CLICK, &detail, focused.as_ref(), &shot);
        Ok(self.with_focus_change_note(
            COMPUTER_CLICK,
            &detail,
            focused.as_ref(),
            &shot,
            format!(
                "clicked {} x{count} at ({x}, {y}); {}; {}",
                button.as_str(),
                Self::shot_reference(&shot),
                Self::focused_reference(focused.as_ref())
            ),
        ))
    }

    pub fn scroll(&mut self, x: i32, y: i32, delta_x: i32, delta_y: i32) -> Result<String, String> {
        let (shot, focused) = self.prepare_input(COMPUTER_SCROLL, x, y)?;
        let detail = format!("x={x} y={y} delta_x={delta_x} delta_y={delta_y}");
        let attempt = (|| -> Result<(), String> {
            self.input.move_to(x, y)?;
            self.input.scroll(delta_x, delta_y)
        })();
        if let Err(e) = attempt {
            self.audit_input_error(COMPUTER_SCROLL, &detail, focused.as_ref(), &shot);
            return Err(e);
        }
        self.audit_input(COMPUTER_SCROLL, &detail, focused.as_ref(), &shot);
        Ok(self.with_focus_change_note(
            COMPUTER_SCROLL,
            &detail,
            focused.as_ref(),
            &shot,
            format!(
                "scrolled ({delta_x}, {delta_y}) wheel clicks at ({x}, {y}); {}; {}",
                Self::shot_reference(&shot),
                Self::focused_reference(focused.as_ref())
            ),
        ))
    }

    pub fn type_text(&mut self, text: &str, target_window: Option<u32>) -> Result<String, String> {
        let (shot, focused) = self.prepare_keyboard(COMPUTER_TYPE, target_window)?;
        let chars = text.chars().count();
        if let Err(e) = self.input.type_text(text) {
            self.audit_input_error(
                COMPUTER_TYPE,
                &format!("chars={chars}"),
                focused.as_ref(),
                &shot,
            );
            return Err(e);
        }
        let detail = format!("chars={chars}");
        self.audit_input(COMPUTER_TYPE, &detail, focused.as_ref(), &shot);
        Ok(self.with_focus_change_note(
            COMPUTER_TYPE,
            &detail,
            focused.as_ref(),
            &shot,
            format!(
                "typed {chars} characters into {}; {}",
                Self::focused_reference(focused.as_ref()),
                Self::shot_reference(&shot)
            ),
        ))
    }

    pub fn press_key(&mut self, chord: &KeyChord) -> Result<String, String> {
        let (shot, focused) = self.prepare_input_no_coords(COMPUTER_KEY)?;
        let mut pressed: Vec<Modifier> = Vec::new();
        let mut result: Result<(), String> = Ok(());
        for m in &chord.modifiers {
            match self.input.key(NamedKey::Modifier(*m), true) {
                Ok(()) => pressed.push(*m),
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        if result.is_ok() {
            result = self.input.key(chord.key, true).and_then(|()| {
                self.input.key(chord.key, false).or_else(|e| {
                    // A failed release can leave the key stuck
                    // down; retry the release once before giving up.
                    self.input
                        .key(chord.key, false)
                        .map_err(|e2| format!("{e}; release retry also failed: {e2}"))
                })
            });
        }
        // Release every modifier that went down, even when the key
        // press failed: a stuck modifier would poison later input.
        for m in pressed.iter().rev() {
            let _ = self.input.key(NamedKey::Modifier(*m), false);
        }
        if let Err(e) = result {
            self.audit_input_error(
                COMPUTER_KEY,
                &format!("key={}", chord.describe()),
                focused.as_ref(),
                &shot,
            );
            return Err(e);
        }
        let detail = format!("key={}", chord.describe());
        self.audit_input(COMPUTER_KEY, &detail, focused.as_ref(), &shot);
        Ok(self.with_focus_change_note(
            COMPUTER_KEY,
            &detail,
            focused.as_ref(),
            &shot,
            format!(
                "pressed {} in {}; {}",
                chord.describe(),
                Self::focused_reference(focused.as_ref()),
                Self::shot_reference(&shot)
            ),
        ))
    }

    /// Audit line for one performed window call (plan section
    /// 6): tool, action detail, target window/app. Split from
    /// the `eprintln!` in `audit_window` so the exact format
    /// is unit-testable (see `window_audit_line`).
    fn audit_window(&self, tool: &str, detail: &str, target_label: &str) -> String {
        let line = window_audit_line(tool, detail, target_label);
        eprintln!("{line}");
        line
    }

    fn audit_window_error(&self, tool: &str, detail: &str, target_label: &str) -> String {
        self.audit_window(tool, &format!("{detail} outcome=error"), target_label)
    }

    /// Re-read the window list until `pred` holds or the poll
    /// budget runs out. Returns the satisfying list; on timeout
    /// the error reports attempts and elapsed time (#622).
    fn wait_for_windows<F: Fn(&[WindowInfo]) -> bool>(
        &self,
        what: &str,
        pred: F,
    ) -> Result<Vec<WindowInfo>, String> {
        let start = std::time::Instant::now();
        let mut last_err: Option<String> = None;
        for attempt in 0..self.poll.attempts {
            match self.list_windows() {
                Ok(windows) => {
                    if pred(&windows) {
                        return Ok(windows);
                    }
                }
                Err(e) => last_err = Some(e),
            }
            if poll_should_sleep(attempt, self.poll.attempts) {
                std::thread::sleep(self.poll.interval);
            }
        }
        Err(format!(
            "{what} was not observed after {} window-list reads in {}ms{}",
            self.poll.attempts,
            start.elapsed().as_millis(),
            match last_err {
                Some(e) => format!(" (last list error: {e})"),
                None => String::new(),
            }
        ))
    }

    fn find_window(&self, window_id: u32) -> Result<WindowInfo, String> {
        self.list_windows()?
            .into_iter()
            .find(|w| w.id == window_id)
            .ok_or_else(|| {
                format!("no window with id {window_id} (list windows with computer_windows)")
            })
    }

    /// Launch an app and wait for its window (plan Phase 3):
    /// snapshot the open windows, re-check the gate mark,
    /// spawn through the backend, then poll the window list
    /// for the pid-matched (or first new) window. Returns the
    /// launched window's id in the result text.
    pub fn launch_app(&mut self, app: &str, args: &[String]) -> Result<String, String> {
        let runtime = ComputerRuntimeFlags {
            destructive: crate::browser::text_hints_destructive(app),
            ..ComputerRuntimeFlags::default()
        };
        check_window_gate_mark(&self.session_key, COMPUTER_LAUNCH, 0, runtime)?;
        let before: Vec<u32> = self.list_windows()?.iter().map(|w| w.id).collect();
        let label = format!("app \"{}\"", app.replace(['\n', '\r'], " "));
        let pid = match self.window_backend.launch(app, args) {
            Ok(pid) => pid,
            Err(e) => {
                self.audit_window_error(COMPUTER_LAUNCH, "launch=app", &label);
                return Err(e);
            }
        };
        self.finish_launch(&before, pid, &label, &format!("app={app} pid={pid}"))
    }

    /// Open a URL in the default browser and wait for its
    /// window. The caller runs the browser target check first
    /// (plan risk 6); matching is by new-window diff because
    /// the OS opener does not expose the browser pid.
    pub fn launch_url(&mut self, url: &str) -> Result<String, String> {
        check_window_gate_mark(
            &self.session_key,
            COMPUTER_LAUNCH,
            0,
            ComputerRuntimeFlags::default(),
        )?;
        let before: Vec<u32> = self.list_windows()?.iter().map(|w| w.id).collect();
        let host = url_host(url);
        let label = format!("url host \"{host}\"");
        if let Err(e) = self.window_backend.launch_url(url) {
            self.audit_window_error(COMPUTER_LAUNCH, "launch=url", &label);
            return Err(e);
        }
        self.finish_launch(&before, 0, &label, &format!("url_host={host}"))
    }

    fn finish_launch(
        &self,
        before: &[u32],
        pid: u32,
        label: &str,
        detail: &str,
    ) -> Result<String, String> {
        let backend = self.window_backend.clone();
        let before_owned = before.to_vec();
        let windows = match self.wait_for_windows("the launched window", |windows| {
            let pid_window = if pid == 0 {
                None
            } else {
                backend.window_for_pid(pid).ok().flatten()
            };
            pick_launched_window(&before_owned, windows, pid_window).is_some()
        }) {
            Ok(windows) => windows,
            Err(e) => {
                self.audit_window_error(COMPUTER_LAUNCH, detail, label);
                return Err(format!(
                    "launched, but its window did not appear: {e}; the app may have exited or opened no window"
                ));
            }
        };
        let pid_window = if pid == 0 {
            None
        } else {
            self.window_backend.window_for_pid(pid).ok().flatten()
        };
        let window = pick_launched_window(before, &windows, pid_window)
            .ok_or_else(|| "launched window vanished before it could be reported".to_string())?;
        self.audit_window(
            COMPUTER_LAUNCH,
            &format!("{detail} window_id={}", window.id),
            &window_audit_label(&window),
        );
        Ok(format!(
            "launched {}; window {}",
            label,
            window_line(&window)
        ))
    }

    /// Focus one window and verify the focused flag moved to
    /// it (plan Phase 3 acceptance: screenshot shows the
    /// launched app focused).
    pub fn focus_window(&mut self, window_id: u32) -> Result<String, String> {
        let target = self.find_window(window_id)?;
        let label = window_audit_label(&target);
        let runtime = flags_for_window(&target);
        check_window_gate_mark(&self.session_key, COMPUTER_FOCUS, window_id, runtime)?;
        if let Err(e) = self.window_backend.focus(window_id) {
            self.audit_window_error(COMPUTER_FOCUS, &format!("window_id={window_id}"), &label);
            return Err(e);
        }
        let windows = match self.wait_for_windows("the focus change", |windows| {
            window_focused(windows, window_id)
        }) {
            Ok(windows) => windows,
            Err(e) => {
                self.audit_window_error(COMPUTER_FOCUS, &format!("window_id={window_id}"), &label);
                return Err(format!(
                    "focus request sent, but window {window_id} did not become focused: {e}"
                ));
            }
        };
        let focused = windows
            .iter()
            .find(|w| w.id == window_id)
            .ok_or_else(|| format!("window {window_id} vanished after focus"))?;
        self.audit_window(
            COMPUTER_FOCUS,
            &format!("window_id={window_id}"),
            &window_audit_label(focused),
        );
        Ok(format!("focused window {}", window_line(focused)))
    }

    /// Close one window and verify it left the window list.
    /// The gate asks separately whenever the window may hold
    /// unsaved changes; the runtime re-check enforces that
    /// approval here. A window that stays open (its app is
    /// showing a save prompt) is reported, never force-killed.
    pub fn close_window(&mut self, window_id: u32) -> Result<String, String> {
        let target = self.find_window(window_id)?;
        let label = window_audit_label(&target);
        let unsaved = self.window_backend.unsaved_state(window_id);
        let mut runtime = flags_for_window(&target);
        runtime.unsaved = unsaved.may_hold_unsaved();
        check_window_gate_mark(&self.session_key, COMPUTER_CLOSE, window_id, runtime)?;
        let detail = format!("window_id={window_id} unsaved={}", unsaved.as_str());
        if let Err(e) = self.window_backend.close(window_id) {
            self.audit_window_error(COMPUTER_CLOSE, &detail, &label);
            return Err(e);
        }
        match self.wait_for_windows("the window to close", |windows| {
            window_gone(windows, window_id)
        }) {
            Ok(_) => {
                self.audit_window(COMPUTER_CLOSE, &detail, &label);
                Ok(format!(
                    "closed window id={window_id} {} (unsaved state: {})",
                    label,
                    unsaved.as_str()
                ))
            }
            Err(e) => {
                self.audit_window_error(COMPUTER_CLOSE, &detail, &label);
                Err(format!(
                    "close request sent, but window {window_id} is still open: {e}; the app may be showing a save prompt - screenshot the desktop, answer the prompt, then retry"
                ))
            }
        }
    }

    fn primary_monitor_index(&self) -> Result<usize, String> {
        let mons = self.backend.monitors()?;
        if mons.is_empty() {
            return Err("no monitors found".to_string());
        }
        Ok(mons.iter().position(|m| m.primary).unwrap_or(0))
    }
}

static SESSIONS: std::sync::LazyLock<
    StdMutex<HashMap<String, Arc<tokio::sync::Mutex<ComputerSession>>>>,
> = std::sync::LazyLock::new(|| StdMutex::new(HashMap::new()));

pub fn session_for(ctx: &ToolContext) -> Result<Arc<tokio::sync::Mutex<ComputerSession>>, String> {
    let key = if ctx.session_id.is_empty() {
        "default".to_string()
    } else {
        ctx.session_id.clone()
    };
    {
        let sessions = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = sessions.get(&key) {
            return Ok(s.clone());
        }
    }
    let work_dir = ctx.session_dir.clone().unwrap_or_else(std::env::temp_dir);
    let session = ComputerSession::new(
        key.clone(),
        work_dir,
        default_backend(),
        default_input_backend(),
    );
    let arc = Arc::new(tokio::sync::Mutex::new(session));
    {
        let mut sessions = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = sessions.get(&key) {
            return Ok(existing.clone());
        }
        sessions.insert(key, arc.clone());
    }
    Ok(arc)
}

// ---------------------------------------------------------------------------
// Argument helpers.
// ---------------------------------------------------------------------------

fn arg_u64(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(Value::as_u64)
}

fn arg_i64(args: &Value, key: &str) -> Option<i64> {
    args.get(key).and_then(Value::as_i64)
}

fn tool_err(tool: &str, msg: String) -> ToolOutput {
    ToolOutput::err(format!("Error: {tool}: {msg}"))
}

fn parse_screenshot_args(args: &Value) -> Result<ScreenshotTarget, String> {
    let window_id = arg_u64(args, "window_id");
    let region = args.get("region");
    let monitor = arg_u64(args, "monitor");
    if window_id.is_some() && region.is_some() {
        return Err("pass at most one of window_id and region".to_string());
    }
    if monitor.is_some() && (window_id.is_some() || region.is_some()) {
        return Err("monitor only applies to a full-screen capture".to_string());
    }
    if let Some(id) = window_id {
        let id: u32 =
            u32::try_from(id).map_err(|_| format!("window_id {id} does not fit in u32"))?;
        return Ok(ScreenshotTarget::Window(id));
    }
    if let Some(r) = region {
        let x = arg_i64(r, "x").ok_or_else(|| "region.x must be an integer".to_string())?;
        let y = arg_i64(r, "y").ok_or_else(|| "region.y must be an integer".to_string())?;
        let width = r
            .get("width")
            .and_then(Value::as_u64)
            .ok_or_else(|| "region.width must be a non-negative integer".to_string())?;
        let height = r
            .get("height")
            .and_then(Value::as_u64)
            .ok_or_else(|| "region.height must be a non-negative integer".to_string())?;
        if width == 0 || height == 0 {
            return Err("region width and height must be greater than 0".to_string());
        }
        let (x, y) = (
            i32::try_from(x).map_err(|_| format!("region.x {x} does not fit in i32"))?,
            i32::try_from(y).map_err(|_| format!("region.y {y} does not fit in i32"))?,
        );
        let (width, height) = (
            u32::try_from(width)
                .map_err(|_| format!("region.width {width} does not fit in u32"))?,
            u32::try_from(height)
                .map_err(|_| format!("region.height {height} does not fit in u32"))?,
        );
        return Ok(ScreenshotTarget::Region {
            x,
            y,
            width,
            height,
        });
    }
    let monitor = match monitor {
        Some(m) => {
            Some(usize::try_from(m).map_err(|_| format!("monitor {m} does not fit in usize"))?)
        }
        None => None,
    };
    Ok(ScreenshotTarget::FullScreen { monitor })
}

// ---------------------------------------------------------------------------
// The two tools.
// ---------------------------------------------------------------------------

pub struct ComputerScreenshotTool;

#[async_trait]
impl Tool for ComputerScreenshotTool {
    fn name(&self) -> &str {
        COMPUTER_SCREENSHOT
    }
    fn description(&self) -> &str {
        "Capture a PNG screenshot of the desktop: a whole monitor, one window by id, or a screen region. Returns the saved path, size and dimensions."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "monitor": {"type": "integer", "description": "0-based monitor index; omit for primary"},
                "window_id": {"type": "integer", "description": "Window id from computer_windows; cannot combine with region or monitor"},
                "region": {"type": "object", "description": "Absolute-screen rectangle {x, y, width, height}; cannot combine with window_id or monitor",
                    "properties": {
                        "x": {"type": "integer"},
                        "y": {"type": "integer"},
                        "width": {"type": "integer"},
                        "height": {"type": "integer"}
                    },
                    "required": ["x", "y", "width", "height"],
                    "additionalProperties": false}
            },
            "required": [],
            "additionalProperties": false
        })
    }
    fn is_read_only(&self) -> bool {
        true
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let target = match parse_screenshot_args(&args) {
            Ok(t) => t,
            Err(e) => return tool_err(COMPUTER_SCREENSHOT, e),
        };
        let session = match session_for(ctx) {
            Ok(s) => s,
            Err(e) => return tool_err(COMPUTER_SCREENSHOT, e),
        };
        let mut s = session.lock().await;
        match s.screenshot(target) {
            Ok((path, size, width, height)) => ToolOutput::ok(format!(
                "screenshot saved to {}\nfile size: {} bytes\nimage: {}x{}",
                path.display(),
                size,
                width,
                height
            )),
            Err(e) => tool_err(COMPUTER_SCREENSHOT, e.to_string()),
        }
    }
}

pub struct ComputerWindowsTool;

#[async_trait]
impl Tool for ComputerWindowsTool {
    fn name(&self) -> &str {
        COMPUTER_WINDOWS
    }
    fn description(&self) -> &str {
        "List the open desktop windows with id, title, app, geometry and which one is focused."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {},
            "required": [],
            "additionalProperties": false
        })
    }
    fn is_read_only(&self) -> bool {
        true
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let _ = args;
        let session = match session_for(ctx) {
            Ok(s) => s,
            Err(e) => return tool_err(COMPUTER_WINDOWS, e),
        };
        let s = session.lock().await;
        match s.list_windows() {
            Ok(wins) => {
                let mut out = format!("{} windows:\n", wins.len());
                for w in &wins {
                    let title = w.title.replace(['\n', '\r'], " ");
                    out.push_str(&format!(
                        "id={} title=\"{}\" app=\"{}\" {}x{} at {},{} {}\n",
                        w.id,
                        title,
                        w.app,
                        w.width,
                        w.height,
                        w.x,
                        w.y,
                        if w.focused { "focused" } else { "" }
                    ));
                }
                ToolOutput::ok(out)
            }
            Err(e) => tool_err(COMPUTER_WINDOWS, e.to_string()),
        }
    }
}

// ---------------------------------------------------------------------------
// Input argument parsing (Phase 2). Pure functions: every rejection
// happens before the session or the backend is touched.
// ---------------------------------------------------------------------------

fn arg_coord(args: &Value, key: &str) -> Result<i32, String> {
    let v = arg_i64(args, key).ok_or_else(|| format!("{key} must be an integer"))?;
    i32::try_from(v).map_err(|_| format!("{key} {v} does not fit in i32"))
}

pub struct MoveArgs {
    pub x: i32,
    pub y: i32,
}

pub struct ClickArgs {
    pub x: i32,
    pub y: i32,
    pub button: MouseButton,
    pub count: u32,
}

pub struct ScrollArgs {
    pub x: i32,
    pub y: i32,
    pub delta_x: i32,
    pub delta_y: i32,
}

pub struct TypeArgs {
    pub text: String,
    pub window_id: Option<u32>,
}

pub struct KeyArgs {
    pub chord: KeyChord,
}

fn parse_move_args(args: &Value) -> Result<MoveArgs, String> {
    Ok(MoveArgs {
        x: arg_coord(args, "x")?,
        y: arg_coord(args, "y")?,
    })
}

fn parse_click_args(args: &Value) -> Result<ClickArgs, String> {
    let button = match args.get("button") {
        None => MouseButton::Left,
        Some(v) => parse_mouse_button(
            v.as_str()
                .ok_or_else(|| "button must be a string".to_string())?,
        )?,
    };
    let count = match args.get("count") {
        None => 1,
        Some(v) => {
            let c = v
                .as_u64()
                .ok_or_else(|| "count must be an integer".to_string())?;
            let c = u32::try_from(c).map_err(|_| format!("count {c} does not fit in u32"))?;
            if !(1..=3).contains(&c) {
                return Err(format!("count must be between 1 and 3, got {c}"));
            }
            c
        }
    };
    Ok(ClickArgs {
        x: arg_coord(args, "x")?,
        y: arg_coord(args, "y")?,
        button,
        count,
    })
}

fn parse_scroll_args(args: &Value) -> Result<ScrollArgs, String> {
    let delta = |key: &str| -> Result<i32, String> {
        let v = match args.get(key) {
            None => 0,
            Some(v) => v
                .as_i64()
                .ok_or_else(|| format!("{key} must be an integer"))?,
        };
        let v = i32::try_from(v).map_err(|_| format!("{key} {v} does not fit in i32"))?;
        if !(-100..=100).contains(&v) {
            return Err(format!("{key} must be between -100 and 100, got {v}"));
        }
        Ok(v)
    };
    let delta_x = delta("delta_x")?;
    let delta_y = delta("delta_y")?;
    if delta_x == 0 && delta_y == 0 {
        return Err("delta_x and delta_y must not both be 0".to_string());
    }
    Ok(ScrollArgs {
        x: arg_coord(args, "x")?,
        y: arg_coord(args, "y")?,
        delta_x,
        delta_y,
    })
}

/// Longest text one computer_type call may type. Typing is
/// per-keystroke input with no timeout at this layer, so an
/// unbounded text would hold the desktop for as long as it takes
/// to type (security review L2).
pub const MAX_TYPE_CHARS: usize = 10_000;

fn parse_type_args(args: &Value) -> Result<TypeArgs, String> {
    let text = args
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| "text must be a string".to_string())?;
    if text.is_empty() {
        return Err("text must not be empty".to_string());
    }
    if text.contains('\0') {
        return Err("text must not contain NUL bytes".to_string());
    }
    if text.chars().count() > MAX_TYPE_CHARS {
        return Err(format!(
            "text must be at most {MAX_TYPE_CHARS} characters; split longer text into several computer_type calls"
        ));
    }
    let window_id = match args.get("window_id") {
        None => None,
        Some(v) => {
            let id = v
                .as_u64()
                .ok_or_else(|| "window_id must be an integer".to_string())?;
            let id =
                u32::try_from(id).map_err(|_| format!("window_id {id} does not fit in u32"))?;
            if id == 0 {
                return Err("window_id must be a window id from computer_windows".to_string());
            }
            Some(id)
        }
    };
    Ok(TypeArgs {
        text: text.to_string(),
        window_id,
    })
}

fn parse_key_args(args: &Value) -> Result<KeyArgs, String> {
    let key = args
        .get("key")
        .and_then(Value::as_str)
        .ok_or_else(|| "key must be a string".to_string())?;
    Ok(KeyArgs {
        chord: parse_key_chord(key)?,
    })
}

/// What `computer_launch` opens: an app (name or path, with
/// structured argv) or an http(s) URL in the default browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchTarget {
    App { app: String, args: Vec<String> },
    Url { url: String },
}

/// Longest app name/path one launch call accepts.
pub const MAX_APP_CHARS: usize = 512;
/// Most argv entries one launch call accepts.
pub const MAX_LAUNCH_ARGS: usize = 32;
/// Longest single argv entry one launch call accepts.
pub const MAX_LAUNCH_ARG_CHARS: usize = 1024;

fn parse_launch_args(args: &Value) -> Result<LaunchTarget, String> {
    let app = args.get("app");
    let url = args.get("url");
    match (app, url) {
        (Some(_), Some(_)) => {
            return Err("pass exactly one of app and url".to_string());
        }
        (None, None) => {
            return Err("pass exactly one of app and url".to_string());
        }
        _ => {}
    }
    if let Some(url) = url {
        if args.get("args").is_some() {
            return Err("args only applies to app launches".to_string());
        }
        let url = url
            .as_str()
            .ok_or_else(|| "url must be a string".to_string())?;
        let lower = url.to_ascii_lowercase();
        if !lower.starts_with("http://") && !lower.starts_with("https://") {
            return Err(
                "url must start with http:// or https:// (other schemes are not opened)"
                    .to_string(),
            );
        }
        if url.contains('\0') {
            return Err("url must not contain NUL bytes".to_string());
        }
        return Ok(LaunchTarget::Url {
            url: url.to_string(),
        });
    }
    let app = app
        .and_then(Value::as_str)
        .ok_or_else(|| "app must be a string".to_string())?;
    if app.trim().is_empty() {
        return Err("app must not be empty".to_string());
    }
    if app.contains('\0') {
        return Err("app must not contain NUL bytes".to_string());
    }
    if app.chars().count() > MAX_APP_CHARS {
        return Err(format!("app must be at most {MAX_APP_CHARS} characters"));
    }
    let mut argv: Vec<String> = Vec::new();
    if let Some(raw) = args.get("args") {
        let items = raw
            .as_array()
            .ok_or_else(|| "args must be an array of strings".to_string())?;
        if items.len() > MAX_LAUNCH_ARGS {
            return Err(format!("args must have at most {MAX_LAUNCH_ARGS} entries"));
        }
        for item in items {
            let item = item
                .as_str()
                .ok_or_else(|| "args must be an array of strings".to_string())?;
            if item.contains('\0') {
                return Err("args must not contain NUL bytes".to_string());
            }
            if item.chars().count() > MAX_LAUNCH_ARG_CHARS {
                return Err(format!(
                    "each args entry must be at most {MAX_LAUNCH_ARG_CHARS} characters"
                ));
            }
            argv.push(item.to_string());
        }
    }
    Ok(LaunchTarget::App {
        app: app.to_string(),
        args: argv,
    })
}

fn parse_window_id_args(args: &Value) -> Result<u32, String> {
    let id = args
        .get("window_id")
        .and_then(Value::as_u64)
        .ok_or_else(|| "window_id must be an integer".to_string())?;
    let id = u32::try_from(id).map_err(|_| format!("window_id {id} does not fit in u32"))?;
    if id == 0 {
        return Err("window_id must be a window id from computer_windows".to_string());
    }
    Ok(id)
}

// ---------------------------------------------------------------------------
// The five input tools (Phase 2). All mutating: the permission gate
// asks on every call in every mode (permissions.rs 2c), and each
// call re-checks its gate mark against the live focused window.
// ---------------------------------------------------------------------------

pub struct ComputerMoveTool;

#[async_trait]
impl Tool for ComputerMoveTool {
    fn name(&self) -> &str {
        COMPUTER_MOVE
    }
    fn description(&self) -> &str {
        "Move the mouse pointer to absolute screen coordinates (x, y). Mutating: always asks for approval."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "x": {"type": "integer", "description": "Absolute screen x in pixels"},
                "y": {"type": "integer", "description": "Absolute screen y in pixels"}
            },
            "required": ["x", "y"],
            "additionalProperties": false
        })
    }
    fn is_read_only(&self) -> bool {
        false
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let a = match parse_move_args(&args) {
            Ok(a) => a,
            Err(e) => return tool_err(COMPUTER_MOVE, e),
        };
        let session = match session_for(ctx) {
            Ok(s) => s,
            Err(e) => return tool_err(COMPUTER_MOVE, e),
        };
        let mut s = session.lock().await;
        match s.move_pointer(a.x, a.y) {
            Ok(text) => ToolOutput::ok(text),
            Err(e) => tool_err(COMPUTER_MOVE, e),
        }
    }
}

pub struct ComputerClickTool;

#[async_trait]
impl Tool for ComputerClickTool {
    fn name(&self) -> &str {
        COMPUTER_CLICK
    }
    fn description(&self) -> &str {
        "Click the mouse at absolute screen coordinates (x, y); button (left/middle/right) and count optional. Always asks."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "x": {"type": "integer", "description": "Absolute screen x in pixels"},
                "y": {"type": "integer", "description": "Absolute screen y in pixels"},
                "button": {"type": "string", "description": "left (default), middle or right"},
                "count": {"type": "integer", "description": "Click count, 1-3 (default 1)"}
            },
            "required": ["x", "y"],
            "additionalProperties": false
        })
    }
    fn is_read_only(&self) -> bool {
        false
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let a = match parse_click_args(&args) {
            Ok(a) => a,
            Err(e) => return tool_err(COMPUTER_CLICK, e),
        };
        let session = match session_for(ctx) {
            Ok(s) => s,
            Err(e) => return tool_err(COMPUTER_CLICK, e),
        };
        let mut s = session.lock().await;
        match s.click(a.x, a.y, a.button, a.count) {
            Ok(text) => ToolOutput::ok(text),
            Err(e) => tool_err(COMPUTER_CLICK, e),
        }
    }
}

pub struct ComputerScrollTool;

#[async_trait]
impl Tool for ComputerScrollTool {
    fn name(&self) -> &str {
        COMPUTER_SCROLL
    }
    fn description(&self) -> &str {
        "Scroll the mouse wheel at (x, y) by delta_x/delta_y wheel clicks (positive delta_y scrolls down). Always asks."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "x": {"type": "integer", "description": "Absolute screen x in pixels"},
                "y": {"type": "integer", "description": "Absolute screen y in pixels"},
                "delta_x": {"type": "integer", "description": "Horizontal wheel clicks, -100..100 (default 0); positive scrolls right"},
                "delta_y": {"type": "integer", "description": "Vertical wheel clicks, -100..100 (default 0); positive scrolls down"}
            },
            "required": ["x", "y"],
            "additionalProperties": false
        })
    }
    fn is_read_only(&self) -> bool {
        false
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let a = match parse_scroll_args(&args) {
            Ok(a) => a,
            Err(e) => return tool_err(COMPUTER_SCROLL, e),
        };
        let session = match session_for(ctx) {
            Ok(s) => s,
            Err(e) => return tool_err(COMPUTER_SCROLL, e),
        };
        let mut s = session.lock().await;
        match s.scroll(a.x, a.y, a.delta_x, a.delta_y) {
            Ok(text) => ToolOutput::ok(text),
            Err(e) => tool_err(COMPUTER_SCROLL, e),
        }
    }
}

pub struct ComputerTypeTool;

#[async_trait]
impl Tool for ComputerTypeTool {
    fn name(&self) -> &str {
        COMPUTER_TYPE
    }
    fn description(&self) -> &str {
        "Type text verbatim into the focused window. Always asks; passwords need a separate approval."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "text": {"type": "string", "description": "Text to type into the focused window, verbatim"},
                "window_id": {"type": "integer", "description": "Optional target window id from computer_windows; typing fails if it is not focused"}
            },
            "required": ["text"],
            "additionalProperties": false
        })
    }
    fn is_read_only(&self) -> bool {
        false
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let a = match parse_type_args(&args) {
            Ok(a) => a,
            Err(e) => return tool_err(COMPUTER_TYPE, e),
        };
        let session = match session_for(ctx) {
            Ok(s) => s,
            Err(e) => return tool_err(COMPUTER_TYPE, e),
        };
        let mut s = session.lock().await;
        match s.type_text(&a.text, a.window_id) {
            Ok(text) => ToolOutput::ok(text),
            Err(e) => tool_err(COMPUTER_TYPE, e),
        }
    }
}

pub struct ComputerKeyTool;

#[async_trait]
impl Tool for ComputerKeyTool {
    fn name(&self) -> &str {
        COMPUTER_KEY
    }
    fn description(&self) -> &str {
        "Press a key or chord (ctrl+c, alt+tab, enter, f5) in the focused window. Always asks for approval."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "key": {"type": "string", "description": "Key or chord: modifiers ctrl/alt/shift/meta joined with '+' to a named key or single character"}
            },
            "required": ["key"],
            "additionalProperties": false
        })
    }
    fn is_read_only(&self) -> bool {
        false
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let a = match parse_key_args(&args) {
            Ok(a) => a,
            Err(e) => return tool_err(COMPUTER_KEY, e),
        };
        let session = match session_for(ctx) {
            Ok(s) => s,
            Err(e) => return tool_err(COMPUTER_KEY, e),
        };
        let mut s = session.lock().await;
        match s.press_key(&a.chord) {
            Ok(text) => ToolOutput::ok(text),
            Err(e) => tool_err(COMPUTER_KEY, e),
        }
    }
}

// ---------------------------------------------------------------------------
// The three window/app tools (Phase 3). All mutating: the
// permission gate asks on every call in every mode and no allow
// rule auto-allows them (permissions.rs 2c), and each call
// re-checks its gate mark against the live target window.
// ---------------------------------------------------------------------------

pub struct ComputerLaunchTool;

#[async_trait]
impl Tool for ComputerLaunchTool {
    fn name(&self) -> &str {
        COMPUTER_LAUNCH
    }
    fn description(&self) -> &str {
        "Launch a desktop app by name or path (or open an http(s) URL) and return its window id. Always asks; no allow rule auto-allows it."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "app": {"type": "string", "description": "App name (resolved by the OS) or executable path; pass exactly one of app and url"},
                "url": {"type": "string", "description": "http(s) URL to open in the default browser; checked against the browser network rules"},
                "args": {"type": "array", "items": {"type": "string"}, "description": "Structured argv for app launches (never a shell string)"}
            },
            "required": [],
            "additionalProperties": false
        })
    }
    fn is_read_only(&self) -> bool {
        false
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let target = match parse_launch_args(&args) {
            Ok(t) => t,
            Err(e) => return tool_err(COMPUTER_LAUNCH, e),
        };
        // Plan risk 6: a URL opened through the desktop goes
        // through the same target check as browser_navigate,
        // so the desktop cannot bypass the browser network
        // rules (private-network targets stay refused unless
        // the session allows them).
        if let LaunchTarget::Url { url } = &target {
            let pinned = crate::builtin::PinnedResolver::default();
            if let Err(e) =
                crate::builtin::check_fetch_target(url, ctx.allow_private_network, &pinned).await
            {
                return tool_err(COMPUTER_LAUNCH, e);
            }
        }
        let session = match session_for(ctx) {
            Ok(s) => s,
            Err(e) => return tool_err(COMPUTER_LAUNCH, e),
        };
        let mut s = session.lock().await;
        let result = match &target {
            LaunchTarget::App { app, args } => s.launch_app(app, args),
            LaunchTarget::Url { url } => s.launch_url(url),
        };
        match result {
            Ok(text) => ToolOutput::ok(text),
            Err(e) => tool_err(COMPUTER_LAUNCH, e),
        }
    }
}

pub struct ComputerFocusTool;

#[async_trait]
impl Tool for ComputerFocusTool {
    fn name(&self) -> &str {
        COMPUTER_FOCUS
    }
    fn description(&self) -> &str {
        "Bring one desktop window (by id from computer_windows) to the foreground and verify it focused. Always asks; no allow rule auto-allows it."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "window_id": {"type": "integer", "description": "Window id from computer_windows"}
            },
            "required": ["window_id"],
            "additionalProperties": false
        })
    }
    fn is_read_only(&self) -> bool {
        false
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let window_id = match parse_window_id_args(&args) {
            Ok(id) => id,
            Err(e) => return tool_err(COMPUTER_FOCUS, e),
        };
        let session = match session_for(ctx) {
            Ok(s) => s,
            Err(e) => return tool_err(COMPUTER_FOCUS, e),
        };
        let mut s = session.lock().await;
        match s.focus_window(window_id) {
            Ok(text) => ToolOutput::ok(text),
            Err(e) => tool_err(COMPUTER_FOCUS, e),
        }
    }
}

pub struct ComputerCloseTool;

#[async_trait]
impl Tool for ComputerCloseTool {
    fn name(&self) -> &str {
        COMPUTER_CLOSE
    }
    fn description(&self) -> &str {
        "Close one desktop window (by id) and verify it closed. Always asks, separately if it may hold unsaved changes; no allow rule auto-allows."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "window_id": {"type": "integer", "description": "Window id from computer_windows"}
            },
            "required": ["window_id"],
            "additionalProperties": false
        })
    }
    fn is_read_only(&self) -> bool {
        false
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let window_id = match parse_window_id_args(&args) {
            Ok(id) => id,
            Err(e) => return tool_err(COMPUTER_CLOSE, e),
        };
        let session = match session_for(ctx) {
            Ok(s) => s,
            Err(e) => return tool_err(COMPUTER_CLOSE, e),
        };
        let mut s = session.lock().await;
        match s.close_window(window_id) {
            Ok(text) => ToolOutput::ok(text),
            Err(e) => tool_err(COMPUTER_CLOSE, e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{GenericImageView, Rgba};

    fn tmpdir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("zen-computer-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create test temp dir");
        dir
    }

    fn canned_windows() -> Vec<WindowInfo> {
        vec![
            WindowInfo {
                id: 11,
                title: "Terminal".to_string(),
                app: "gnome-terminal".to_string(),
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                focused: true,
            },
            WindowInfo {
                id: 22,
                title: "Notes - draft".to_string(),
                app: "gedit".to_string(),
                x: 810,
                y: 10,
                width: 400,
                height: 300,
                focused: false,
            },
        ]
    }

    fn canned_monitors() -> Vec<MonitorInfo> {
        vec![MonitorInfo {
            id: 1,
            name: "screen".to_string(),
            x: 0,
            y: 0,
            width: 1280,
            height: 800,
            scale_factor: 1.0,
            primary: true,
        }]
    }

    /// Fake backend (plan section 7): canned screens/windows, no display.
    /// The default capture is the fixed 1x1 image the plan specifies.
    struct FakeScreenBackend {
        image: RgbaImage,
        windows: Vec<WindowInfo>,
        monitors: Vec<MonitorInfo>,
        /// Focus-switch scripting for the M3 post-input re-read:
        /// after `after_calls` windows() calls, later calls return
        /// the switched list (a popup stealing focus mid-call).
        windows_calls: std::sync::atomic::AtomicUsize,
        windows_switch: Option<(usize, Vec<WindowInfo>)>,
    }

    impl FakeScreenBackend {
        fn new(image: RgbaImage, windows: Vec<WindowInfo>) -> Self {
            Self {
                image,
                windows,
                monitors: canned_monitors(),
                windows_calls: std::sync::atomic::AtomicUsize::new(0),
                windows_switch: None,
            }
        }

        fn switching(
            windows: Vec<WindowInfo>,
            after_calls: usize,
            switched: Vec<WindowInfo>,
        ) -> Self {
            Self {
                image: RgbaImage::from_pixel(1, 1, Rgba([255, 0, 0, 255])),
                windows,
                monitors: canned_monitors(),
                windows_calls: std::sync::atomic::AtomicUsize::new(0),
                windows_switch: Some((after_calls, switched)),
            }
        }

        fn solid(width: u32, height: u32) -> Self {
            Self::new(
                RgbaImage::from_pixel(width, height, Rgba([10, 20, 30, 255])),
                canned_windows(),
            )
        }
    }

    impl Default for FakeScreenBackend {
        fn default() -> Self {
            Self::new(
                RgbaImage::from_pixel(1, 1, Rgba([255, 0, 0, 255])),
                canned_windows(),
            )
        }
    }

    impl ScreenBackend for FakeScreenBackend {
        fn monitors(&self) -> Result<Vec<MonitorInfo>, String> {
            Ok(self.monitors.clone())
        }
        fn capture_monitor(&self, index: usize) -> Result<RgbaImage, String> {
            if index >= self.monitors.len() {
                return Err(format!("no monitor at index {index}"));
            }
            Ok(self.image.clone())
        }
        fn capture_region(
            &self,
            _x: i32,
            _y: i32,
            width: u32,
            height: u32,
        ) -> Result<RgbaImage, String> {
            if width == 0 || height == 0 {
                return Err("region width and height must be greater than 0".to_string());
            }
            Ok(RgbaImage::from_pixel(
                width,
                height,
                Rgba([10, 20, 30, 255]),
            ))
        }
        fn capture_window(&self, window_id: u32) -> Result<RgbaImage, String> {
            if self.windows.iter().any(|w| w.id == window_id) {
                Ok(self.image.clone())
            } else {
                Err(format!("no window with id {window_id}"))
            }
        }
        fn windows(&self) -> Result<Vec<WindowInfo>, String> {
            let n = self
                .windows_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            if let Some((after_calls, switched)) = &self.windows_switch
                && n > *after_calls
            {
                return Ok(switched.clone());
            }
            Ok(self.windows.clone())
        }
    }

    fn fake_session(name: &str) -> (ComputerSession, PathBuf) {
        fake_session_with(FakeScreenBackend::default(), name)
    }

    fn fake_session_with(backend: FakeScreenBackend, name: &str) -> (ComputerSession, PathBuf) {
        fake_session_full(backend, FakeInputBackend::default(), name)
    }

    fn fake_session_full(
        backend: FakeScreenBackend,
        input: FakeInputBackend,
        name: &str,
    ) -> (ComputerSession, PathBuf) {
        let dir = tmpdir(name);
        let s = ComputerSession::new(
            format!("fake-{name}"),
            dir.clone(),
            Arc::new(backend),
            Arc::new(input),
        );
        (s, dir)
    }

    #[test]
    fn is_computer_tool_matches_only_computer_tools() {
        assert!(is_computer_tool("computer_screenshot"));
        assert!(is_computer_tool("computer_windows"));
        assert!(!is_computer_tool("browser_screenshot"));
        assert!(!is_computer_tool("Read"));
    }

    #[test]
    fn screenshot_full_saves_numbered_png() {
        let (mut s, dir) = fake_session("shot-numbering");
        let (path1, size1, w1, h1) = s
            .screenshot(ScreenshotTarget::FullScreen { monitor: None })
            .expect("first screenshot");
        assert!(size1 > 0);
        assert!(path1.exists());
        assert_eq!(
            path1.file_name().unwrap().to_string_lossy(),
            "computer-screenshot-1.png"
        );
        assert_eq!((w1, h1), (1, 1));
        // The file is a valid PNG of the reported dimensions.
        let img = image::open(&path1).expect("decode saved PNG");
        assert_eq!(img.dimensions(), (1, 1));
        let (path2, _, _, _) = s
            .screenshot(ScreenshotTarget::FullScreen { monitor: None })
            .expect("second screenshot");
        assert_eq!(
            path2.file_name().unwrap().to_string_lossy(),
            "computer-screenshot-2.png"
        );
        let last = s
            .last_shot()
            .expect("last_shot records the newest screenshot");
        assert_eq!(last.path, path2);
        assert_eq!((last.width, last.height), (1, 1));
        assert_eq!((last.captured_width, last.captured_height), (1, 1));
        assert_eq!(last.n, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn downscale_geometry_is_hardcoded() {
        // (input w, h) -> (output w, h) at the 1280 default cap.
        for (w, h, ew, eh) in [
            (2560, 1440, 1280, 720),
            (1920, 1080, 1280, 720),
            (1280, 800, 1280, 800),
            (800, 600, 800, 600),
            (100, 2000, 64, 1280),
            (1, 1, 1, 1),
        ] {
            let img = RgbaImage::from_pixel(w, h, Rgba([0, 0, 0, 255]));
            let out = downscale_to_max_edge(img, DEFAULT_MAX_EDGE);
            assert_eq!(
                out.dimensions(),
                (ew, eh),
                "{w}x{h} must downscale to {ew}x{eh}"
            );
        }
        // max_edge 0 disables downscaling.
        let img = RgbaImage::from_pixel(2560, 1440, Rgba([0, 0, 0, 255]));
        assert_eq!(downscale_to_max_edge(img, 0).dimensions(), (2560, 1440));
    }

    #[test]
    fn screenshot_downscales_large_capture() {
        let (mut s, dir) = fake_session_with(FakeScreenBackend::solid(2560, 1440), "shot-big");
        let (path, _, w, h) = s
            .screenshot(ScreenshotTarget::FullScreen { monitor: None })
            .expect("large screenshot");
        assert_eq!((w, h), (1280, 720));
        assert_eq!(image::open(&path).unwrap().dimensions(), (1280, 720));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn screenshot_small_capture_is_untouched() {
        let (mut s, dir) = fake_session_with(FakeScreenBackend::solid(800, 600), "shot-small");
        let (path, _, w, h) = s
            .screenshot(ScreenshotTarget::FullScreen { monitor: None })
            .expect("small screenshot");
        assert_eq!((w, h), (800, 600));
        assert_eq!(image::open(&path).unwrap().dimensions(), (800, 600));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn screenshot_window_unknown_id_errors() {
        let (mut s, dir) = fake_session("shot-bad-window");
        let err = s
            .screenshot(ScreenshotTarget::Window(999))
            .expect_err("unknown window id must fail");
        assert!(err.contains("no window with id 999"), "err: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn screenshot_region_returns_requested_size() {
        let (mut s, dir) = fake_session("shot-region");
        let (path, _, w, h) = s
            .screenshot(ScreenshotTarget::Region {
                x: 10,
                y: 20,
                width: 320,
                height: 240,
            })
            .expect("region screenshot");
        assert_eq!((w, h), (320, 240));
        assert_eq!(image::open(&path).unwrap().dimensions(), (320, 240));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn screenshot_monitor_out_of_range_errors() {
        let (mut s, dir) = fake_session("shot-bad-monitor");
        let err = s
            .screenshot(ScreenshotTarget::FullScreen { monitor: Some(7) })
            .expect_err("monitor 7 must fail with one canned monitor");
        assert!(err.contains("no monitor at index 7"), "err: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_windows_returns_canned_windows() {
        let (s, dir) = fake_session("windows-canned");
        let wins = s.list_windows().expect("list windows");
        assert_eq!(wins.len(), 2);
        assert_eq!(wins[0].id, 11);
        assert_eq!(wins[0].title, "Terminal");
        assert_eq!(wins[0].app, "gnome-terminal");
        assert_eq!((wins[0].x, wins[0].y), (0, 0));
        assert_eq!((wins[0].width, wins[0].height), (800, 600));
        assert!(wins[0].focused);
        assert_eq!(wins[1].id, 22);
        assert!(!wins[1].focused);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_screenshot_args_rejects_conflicts() {
        // window_id + region together.
        let err = parse_screenshot_args(&json!({
            "window_id": 11,
            "region": {"x": 0, "y": 0, "width": 10, "height": 10}
        }))
        .expect_err("window_id + region must fail");
        assert!(
            err.contains("at most one of window_id and region"),
            "err: {err}"
        );
        // monitor + window_id together.
        let err = parse_screenshot_args(&json!({"monitor": 0, "window_id": 11}))
            .expect_err("monitor + window_id must fail");
        assert!(err.contains("monitor only applies"), "err: {err}");
        // Zero-size region.
        let err = parse_screenshot_args(&json!({
            "region": {"x": 0, "y": 0, "width": 0, "height": 10}
        }))
        .expect_err("zero-width region must fail");
        assert!(err.contains("greater than 0"), "err: {err}");
        // Plain cases parse.
        assert_eq!(
            parse_screenshot_args(&json!({})).unwrap(),
            ScreenshotTarget::FullScreen { monitor: None }
        );
        assert_eq!(
            parse_screenshot_args(&json!({"monitor": 1})).unwrap(),
            ScreenshotTarget::FullScreen { monitor: Some(1) }
        );
        assert_eq!(
            parse_screenshot_args(&json!({"window_id": 11})).unwrap(),
            ScreenshotTarget::Window(11)
        );
    }

    #[tokio::test]
    async fn screenshot_tool_rejects_conflicting_args_without_a_display() {
        // Argument validation runs before any session/backend touch, so
        // this passes headless.
        let dir = tmpdir("tool-arg-check");
        let ctx = ToolContext::new(dir.clone(), "tool-arg-check");
        let tool = ComputerScreenshotTool;
        let out = tool
            .call(
                json!({"window_id": 11, "region": {"x": 0, "y": 0, "width": 10, "height": 10}}),
                &ctx,
            )
            .await;
        assert!(
            out.is_error,
            "conflicting args must error, got: {}",
            out.content
        );
        assert!(out.content.contains("at most one of window_id and region"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unavailable_backend_always_errors_with_the_musl_message() {
        let b = UnavailableScreenBackend;
        for err in [
            b.monitors().expect_err("monitors must fail"),
            b.capture_monitor(0).expect_err("capture_monitor must fail"),
            b.capture_region(0, 0, 10, 10)
                .expect_err("capture_region must fail"),
            b.capture_window(1).expect_err("capture_window must fail"),
            b.windows().expect_err("windows must fail"),
        ] {
            assert!(err.contains("not available"), "err: {err}");
            assert!(err.contains("musl"), "err: {err}");
        }
        assert!(unavailable().contains("screen capture is not available"));
    }

    #[cfg(not(target_env = "musl"))]
    #[test]
    fn xcap_backend_error_paths_hold_without_a_display() {
        let b = XcapScreenBackend;
        // A real display lists at least one monitor; an empty list is
        // the signature of a stubbed-out backend, and a headless run
        // errors instead of listing.
        if let Ok(mons) = b.monitors() {
            assert!(!mons.is_empty(), "a display must list a monitor");
        }
        assert!(b.capture_monitor(usize::MAX).is_err());
        assert!(b.capture_window(u32::MAX).is_err());
        assert!(b.capture_region(10_000_000, 10_000_000, 10, 10).is_err());
        // Headless Linux CI (the mutants job) has no display server,
        // so listing windows must error there. Windows and macOS
        // enumerate windows without a DISPLAY variable, so the strict
        // assert is Linux-only; headed runs may list everywhere.
        if cfg!(target_os = "linux")
            && std::env::var_os("DISPLAY").is_none()
            && std::env::var_os("WAYLAND_DISPLAY").is_none()
        {
            assert!(b.windows().is_err(), "headless windows() must error");
        }
    }

    #[cfg(not(target_env = "musl"))]
    #[test]
    fn monitor_bounds_or_sentinel_keeps_readable_bounds() {
        assert_eq!(
            monitor_bounds_or_sentinel(Some(100), Some(50), Some(1280), Some(800)),
            (100, 50, 1280, 800)
        );
        assert_eq!(
            monitor_bounds_or_sentinel(None, Some(50), Some(1280), Some(800)),
            (0, 0, 0, 0)
        );
        assert_eq!(
            monitor_bounds_or_sentinel(Some(100), Some(50), Some(1280), None),
            (0, 0, 0, 0)
        );
    }

    #[cfg(not(target_env = "musl"))]
    #[test]
    fn monitor_holding_origin_respects_boundaries() {
        let mons = [(0, 0, 1280, 800), (1280, 0, 1024, 768)];
        assert_eq!(monitor_holding_origin(&mons, 0, 0), Some(0));
        assert_eq!(monitor_holding_origin(&mons, 1279, 799), Some(0));
        assert_eq!(monitor_holding_origin(&mons, 1280, 0), Some(1));
        assert_eq!(monitor_holding_origin(&mons, 2303, 767), Some(1));
        assert_eq!(monitor_holding_origin(&mons, 2304, 0), None);
        assert_eq!(monitor_holding_origin(&mons, 1280, 768), None);
        assert_eq!(monitor_holding_origin(&mons, -1, 0), None);
        assert_eq!(monitor_holding_origin(&mons, 0, -1), None);
        assert_eq!(monitor_holding_origin(&[], 0, 0), None);
        // Offset monitor: the origin must clear both the near edge
        // (x >= mx) and the far edge (x < mx + mw).
        let offset = [(100, 50, 1280, 800)];
        assert_eq!(monitor_holding_origin(&offset, 100, 50), Some(0));
        assert_eq!(monitor_holding_origin(&offset, 1379, 849), Some(0));
        assert_eq!(monitor_holding_origin(&offset, 99, 50), None);
        assert_eq!(monitor_holding_origin(&offset, 1380, 50), None);
        assert_eq!(monitor_holding_origin(&offset, 100, 850), None);
        // A zero-size sentinel (unreadable bounds) never matches.
        let sentinel = [(0, 0, 0, 0), (0, 0, 1280, 800)];
        assert_eq!(monitor_holding_origin(&sentinel, 0, 0), Some(1));
    }

    #[cfg(not(target_env = "musl"))]
    #[test]
    fn clamp_region_to_monitor_clamps_and_rejects_empty() {
        // Interior region on an offset monitor.
        assert_eq!(
            clamp_region_to_monitor(200, 150, 10, 20, (100, 50, 1280, 800)),
            Some((100, 100, 10, 20))
        );
        // Origin exactly at the monitor corner.
        assert_eq!(
            clamp_region_to_monitor(100, 50, 10, 20, (100, 50, 1280, 800)),
            Some((0, 0, 10, 20))
        );
        // Overflow past the right and bottom edges clamps.
        assert_eq!(
            clamp_region_to_monitor(1300, 800, 500, 500, (100, 50, 1280, 800)),
            Some((1200, 750, 80, 50))
        );
        // Origin on the far edge leaves no overlap.
        assert_eq!(
            clamp_region_to_monitor(1380, 50, 10, 10, (100, 50, 1280, 800)),
            None
        );
        assert_eq!(
            clamp_region_to_monitor(100, 850, 10, 10, (100, 50, 1280, 800)),
            None
        );
        // Zero-size regions are empty.
        assert_eq!(
            clamp_region_to_monitor(100, 50, 0, 10, (100, 50, 1280, 800)),
            None
        );
        assert_eq!(
            clamp_region_to_monitor(100, 50, 10, 0, (100, 50, 1280, 800)),
            None
        );
        assert_eq!(
            clamp_region_to_monitor(100, 50, 0, 0, (100, 50, 1280, 800)),
            None
        );
    }

    #[cfg(not(target_env = "musl"))]
    #[test]
    fn window_index_finds_only_the_matching_id() {
        let ids = [Some(11), None, Some(42)];
        assert_eq!(window_index(&ids, 11), Some(0));
        assert_eq!(window_index(&ids, 42), Some(2));
        assert_eq!(window_index(&ids, 7), None);
        assert_eq!(window_index(&[], 11), None);
    }

    #[cfg(not(target_env = "musl"))]
    #[test]
    fn window_info_from_keeps_fields_and_skips_id_less_windows() {
        let info = window_info_from(
            Some(7),
            "title".to_string(),
            "app".to_string(),
            (10, 20, 300, 200),
            true,
        )
        .expect("a window with an id is listed");
        assert_eq!(info.id, 7);
        assert_eq!(info.title, "title");
        assert_eq!(info.app, "app");
        assert_eq!(
            (info.x, info.y, info.width, info.height),
            (10, 20, 300, 200)
        );
        assert!(info.focused);
        assert!(
            window_info_from(None, String::new(), String::new(), (0, 0, 0, 0), false).is_none()
        );
    }

    #[test]
    fn primary_monitor_index_picks_the_primary_monitor() {
        struct PrimaryFakeBackend {
            monitors: Vec<MonitorInfo>,
        }
        impl ScreenBackend for PrimaryFakeBackend {
            fn monitors(&self) -> Result<Vec<MonitorInfo>, String> {
                Ok(self.monitors.clone())
            }
            fn capture_monitor(&self, index: usize) -> Result<RgbaImage, String> {
                // Width encodes the index so the test can see which
                // monitor the session picked.
                Ok(RgbaImage::from_pixel(
                    (index + 1) as u32,
                    1,
                    Rgba([1, 2, 3, 255]),
                ))
            }
            fn capture_region(
                &self,
                _x: i32,
                _y: i32,
                _w: u32,
                _h: u32,
            ) -> Result<RgbaImage, String> {
                Err("unused".to_string())
            }
            fn capture_window(&self, _window_id: u32) -> Result<RgbaImage, String> {
                Err("unused".to_string())
            }
            fn windows(&self) -> Result<Vec<WindowInfo>, String> {
                Ok(Vec::new())
            }
        }
        let backend = PrimaryFakeBackend {
            monitors: vec![
                MonitorInfo {
                    id: 1,
                    name: "left".to_string(),
                    x: 0,
                    y: 0,
                    width: 800,
                    height: 600,
                    scale_factor: 1.0,
                    primary: false,
                },
                MonitorInfo {
                    id: 2,
                    name: "main".to_string(),
                    x: 800,
                    y: 0,
                    width: 1280,
                    height: 800,
                    scale_factor: 1.0,
                    primary: true,
                },
            ],
        };
        let dir = tmpdir("primary-pick");
        let mut s = ComputerSession::new(
            "primary-pick".to_string(),
            dir.clone(),
            Arc::new(backend),
            Arc::new(FakeInputBackend::default()),
        );
        let (_path, _size, w, _h) = s
            .screenshot(ScreenshotTarget::FullScreen { monitor: None })
            .expect("primary screenshot");
        assert_eq!(w, 2, "the primary monitor is index 1");
        let _ = std::fs::remove_dir_all(&dir);

        // No monitors at all is an error, not monitor 0.
        let dir = tmpdir("primary-none");
        let mut s = ComputerSession::new(
            "primary-none".to_string(),
            dir.clone(),
            Arc::new(PrimaryFakeBackend {
                monitors: Vec::new(),
            }),
            Arc::new(FakeInputBackend::default()),
        );
        let err = s
            .screenshot(ScreenshotTarget::FullScreen { monitor: None })
            .expect_err("no monitors must fail");
        assert!(err.contains("no monitors"), "err: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_key_returns_the_session_key() {
        let (s, dir) = fake_session("key-check");
        assert_eq!(s.session_key(), "fake-key-check");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_screenshot_args_reads_region_values() {
        assert_eq!(
            parse_screenshot_args(&json!({
                "region": {"x": -5, "y": 7, "width": 10, "height": 20}
            }))
            .unwrap(),
            ScreenshotTarget::Region {
                x: -5,
                y: 7,
                width: 10,
                height: 20
            }
        );
        let err = parse_screenshot_args(&json!({
            "region": {"y": 7, "width": 10, "height": 20}
        }))
        .expect_err("region without x must fail");
        assert!(err.contains("region.x"), "err: {err}");
        let err = parse_screenshot_args(&json!({
            "region": {"x": "left", "y": 7, "width": 10, "height": 20}
        }))
        .expect_err("non-integer region.x must fail");
        assert!(err.contains("region.x"), "err: {err}");
        // Both dimensions zero is still an empty region.
        let err = parse_screenshot_args(&json!({
            "region": {"x": 0, "y": 0, "width": 0, "height": 0}
        }))
        .expect_err("zero-size region must fail");
        assert!(err.contains("greater than 0"), "err: {err}");
        let err = parse_screenshot_args(&json!({
            "region": {"x": 0, "y": 0, "width": 10, "height": 0}
        }))
        .expect_err("zero-height region must fail");
        assert!(err.contains("greater than 0"), "err: {err}");
    }

    #[test]
    fn tool_descriptions_name_what_the_tools_do() {
        assert!(
            ComputerScreenshotTool
                .description()
                .contains("PNG screenshot"),
            "description: {}",
            ComputerScreenshotTool.description()
        );
        assert!(
            ComputerWindowsTool
                .description()
                .contains("open desktop windows"),
            "description: {}",
            ComputerWindowsTool.description()
        );
        assert_eq!(
            ComputerMoveTool.description(),
            "Move the mouse pointer to absolute screen coordinates (x, y). Mutating: always asks for approval."
        );
        assert_eq!(
            ComputerClickTool.description(),
            "Click the mouse at absolute screen coordinates (x, y); button (left/middle/right) and count optional. Always asks."
        );
        assert_eq!(
            ComputerScrollTool.description(),
            "Scroll the mouse wheel at (x, y) by delta_x/delta_y wheel clicks (positive delta_y scrolls down). Always asks."
        );
        assert_eq!(
            ComputerTypeTool.description(),
            "Type text verbatim into the focused window. Always asks; passwords need a separate approval."
        );
        assert_eq!(
            ComputerKeyTool.description(),
            "Press a key or chord (ctrl+c, alt+tab, enter, f5) in the focused window. Always asks for approval."
        );
    }

    // ------------------------------------------------------------------
    // Headed live tests. `#[ignore]`-gated: CI never runs them; run
    // manually on a headed machine with DISPLAY set, e.g.
    //   Xvfb :99 -screen 0 1280x800x24 & openbox &
    //   DISPLAY=:99 cargo test -p zen-tools --lib computer -- --ignored --nocapture
    // openbox (not xfwm4): xfwm4 does not publish
    // _NET_CLIENT_LIST_STACKING here, so xcap finds no windows under it.
    // ------------------------------------------------------------------

    /// Fake input backend (plan section 7): records every event so
    /// tests assert exact sequences. `fail_at` fails the Nth call
    /// (0-based) without recording it, so error paths and modifier
    /// cleanup are testable without a display. Clones share state,
    /// so a test keeps a handle after the session takes ownership.
    #[derive(Clone, Default)]
    struct FakeInputBackend {
        state: Arc<StdMutex<FakeInputState>>,
    }

    #[derive(Default)]
    struct FakeInputState {
        events: Vec<InputEvent>,
        calls: usize,
        fail_at: Option<usize>,
        pointer: (i32, i32),
    }

    impl FakeInputBackend {
        fn failing_at(call: usize) -> Self {
            let b = Self::default();
            b.state.lock().unwrap().fail_at = Some(call);
            b
        }

        fn events(&self) -> Vec<InputEvent> {
            self.state.lock().unwrap().events.clone()
        }

        fn record(&self, ev: InputEvent) -> Result<(), String> {
            let mut st = self.state.lock().unwrap();
            let n = st.calls;
            st.calls += 1;
            if st.fail_at == Some(n) {
                return Err(format!("fake input failure at call {n}"));
            }
            if let InputEvent::Move { x, y } = ev {
                st.pointer = (x, y);
            }
            st.events.push(ev);
            Ok(())
        }
    }

    impl InputBackend for FakeInputBackend {
        fn move_to(&self, x: i32, y: i32) -> Result<(), String> {
            self.record(InputEvent::Move { x, y })
        }
        fn button(&self, button: MouseButton, pressed: bool) -> Result<(), String> {
            self.record(if pressed {
                InputEvent::Press(button)
            } else {
                InputEvent::Release(button)
            })
        }
        fn scroll(&self, delta_x: i32, delta_y: i32) -> Result<(), String> {
            self.record(InputEvent::Scroll { delta_x, delta_y })
        }
        fn type_text(&self, text: &str) -> Result<(), String> {
            self.record(InputEvent::Type(text.to_string()))
        }
        fn key(&self, key: NamedKey, pressed: bool) -> Result<(), String> {
            self.record(if pressed {
                InputEvent::KeyDown(key)
            } else {
                InputEvent::KeyUp(key)
            })
        }
        fn pointer_location(&self) -> Result<(i32, i32), String> {
            Ok(self.state.lock().unwrap().pointer)
        }
    }

    #[test]
    fn is_computer_mutating_matches_only_input_tools() {
        for t in [
            "computer_move",
            "computer_click",
            "computer_scroll",
            "computer_type",
            "computer_key",
        ] {
            assert!(is_computer_mutating(t), "{t} must be mutating");
            assert!(is_computer_tool(t), "{t} must be a computer tool");
        }
        assert!(!is_computer_mutating("computer_screenshot"));
        assert!(!is_computer_mutating("computer_windows"));
        assert!(!is_computer_mutating("browser_click"));
        assert!(!is_computer_mutating("Read"));
    }

    #[test]
    fn parse_mouse_button_accepts_three_buttons() {
        assert_eq!(parse_mouse_button("left").unwrap(), MouseButton::Left);
        assert_eq!(parse_mouse_button("MIDDLE").unwrap(), MouseButton::Middle);
        assert_eq!(parse_mouse_button(" right ").unwrap(), MouseButton::Right);
        assert!(parse_mouse_button("back").is_err());
        assert!(parse_mouse_button("").is_err());
    }

    #[test]
    fn parse_key_chord_reads_modifiers_and_keys() {
        assert_eq!(
            parse_key_chord("ctrl+c").unwrap(),
            KeyChord {
                modifiers: vec![Modifier::Control],
                key: NamedKey::Char('c'),
            }
        );
        assert_eq!(
            parse_key_chord("ctrl+shift+left").unwrap().describe(),
            "ctrl+shift+left"
        );
        assert_eq!(
            parse_key_chord("enter").unwrap(),
            KeyChord {
                modifiers: vec![],
                key: NamedKey::Return,
            }
        );
        assert_eq!(parse_key_chord("Alt+Tab").unwrap().describe(), "alt+tab");
        assert_eq!(parse_key_chord("f5").unwrap().key, NamedKey::F(5));
        assert_eq!(parse_key_chord("f32").unwrap().key, NamedKey::F(32));
        assert_eq!(
            parse_key_chord("meta+space").unwrap().modifiers,
            vec![Modifier::Meta]
        );
        assert_eq!(parse_key_chord("a").unwrap().key, NamedKey::Char('a'));
        assert_eq!(parse_key_chord("5").unwrap().key, NamedKey::Char('5'));
        assert_eq!(
            parse_key_chord("ctrl+alt+delete").unwrap().key,
            NamedKey::Delete
        );
        assert_eq!(parse_key_chord("esc").unwrap().key, NamedKey::Escape);
        assert_eq!(parse_key_chord("pgdn").unwrap().key, NamedKey::PageDown);
        // Aliases and spacing.
        assert_eq!(parse_key_chord("return").unwrap().key, NamedKey::Return);
        assert_eq!(parse_key_chord("del").unwrap().key, NamedKey::Delete);
        assert_eq!(parse_key_chord("ins").unwrap().key, NamedKey::Insert);
        assert_eq!(parse_key_chord("pgup").unwrap().key, NamedKey::PageUp);
        assert_eq!(parse_key_chord("prtsc").unwrap().key, NamedKey::PrintScreen);
        assert_eq!(parse_key_chord("f").unwrap().key, NamedKey::Char('f'));
        assert_eq!(parse_key_chord(" ctrl + c ").unwrap().describe(), "ctrl+c");
        for alias in ["control", "super", "cmd", "command", "win", "windows"] {
            let chord = parse_key_chord(&format!("{alias}+x")).unwrap();
            assert_eq!(chord.modifiers.len(), 1, "{alias}");
        }
        assert_eq!(
            parse_key_chord("control+c").unwrap().modifiers,
            vec![Modifier::Control]
        );
        assert_eq!(
            parse_key_chord("super+l").unwrap().modifiers,
            vec![Modifier::Meta]
        );
        assert_eq!(parse_key_chord("meta+q").unwrap().describe(), "meta+q");
    }

    #[test]
    fn named_key_as_str_covers_every_variant() {
        let cases: &[(NamedKey, &str)] = &[
            (NamedKey::Char('z'), "z"),
            (NamedKey::Modifier(Modifier::Control), "ctrl"),
            (NamedKey::Modifier(Modifier::Alt), "alt"),
            (NamedKey::Modifier(Modifier::Shift), "shift"),
            (NamedKey::Modifier(Modifier::Meta), "meta"),
            (NamedKey::Return, "enter"),
            (NamedKey::Tab, "tab"),
            (NamedKey::Escape, "esc"),
            (NamedKey::Space, "space"),
            (NamedKey::Backspace, "backspace"),
            (NamedKey::Delete, "delete"),
            (NamedKey::Insert, "insert"),
            (NamedKey::Home, "home"),
            (NamedKey::End, "end"),
            (NamedKey::PageUp, "pageup"),
            (NamedKey::PageDown, "pagedown"),
            (NamedKey::Up, "up"),
            (NamedKey::Down, "down"),
            (NamedKey::Left, "left"),
            (NamedKey::Right, "right"),
            (NamedKey::F(1), "f1"),
            (NamedKey::F(12), "f12"),
            (NamedKey::F(32), "f32"),
            (NamedKey::CapsLock, "capslock"),
            (NamedKey::NumLock, "numlock"),
            (NamedKey::ScrollLock, "scrolllock"),
            (NamedKey::Pause, "pause"),
            (NamedKey::PrintScreen, "printscreen"),
            (NamedKey::Menu, "menu"),
        ];
        for (key, want) in cases {
            assert_eq!(key.as_str(), *want, "{key:?}");
            // as_str output parses back to the same key (modifiers
            // excluded: a bare modifier is not a valid chord).
            if !matches!(key, NamedKey::Modifier(_)) {
                assert_eq!(parse_key_chord(want).unwrap().key, *key, "{want}");
            }
        }
        assert_eq!(MouseButton::Left.as_str(), "left");
        assert_eq!(MouseButton::Middle.as_str(), "middle");
        assert_eq!(MouseButton::Right.as_str(), "right");
    }

    #[test]
    fn enigo_key_maps_every_named_key() {
        use enigo::Key;
        let cases: &[(NamedKey, Key)] = &[
            (NamedKey::Char('c'), Key::Unicode('c')),
            (NamedKey::Char('5'), Key::Unicode('5')),
            (NamedKey::Char('é'), Key::Unicode('é')),
            (NamedKey::Modifier(Modifier::Control), Key::Control),
            (NamedKey::Modifier(Modifier::Alt), Key::Alt),
            (NamedKey::Modifier(Modifier::Shift), Key::Shift),
            (NamedKey::Modifier(Modifier::Meta), Key::Meta),
            (NamedKey::Return, Key::Return),
            (NamedKey::Tab, Key::Tab),
            (NamedKey::Escape, Key::Escape),
            (NamedKey::Space, Key::Space),
            (NamedKey::Backspace, Key::Backspace),
            (NamedKey::Delete, Key::Delete),
            (NamedKey::Home, Key::Home),
            (NamedKey::End, Key::End),
            (NamedKey::PageUp, Key::PageUp),
            (NamedKey::PageDown, Key::PageDown),
            (NamedKey::Up, Key::UpArrow),
            (NamedKey::Down, Key::DownArrow),
            (NamedKey::Left, Key::LeftArrow),
            (NamedKey::Right, Key::RightArrow),
            (NamedKey::CapsLock, Key::CapsLock),
        ];
        for (named, want) in cases {
            assert_eq!(enigo_key(*named).unwrap(), *want, "{named:?}");
        }
        let fkeys = [
            Key::F1,
            Key::F2,
            Key::F3,
            Key::F4,
            Key::F5,
            Key::F6,
            Key::F7,
            Key::F8,
            Key::F9,
            Key::F10,
            Key::F11,
            Key::F12,
            Key::F13,
            Key::F14,
            Key::F15,
            Key::F16,
            Key::F17,
            Key::F18,
            Key::F19,
            Key::F20,
        ];
        for (i, want) in fkeys.iter().enumerate() {
            let n = u8::try_from(i + 1).unwrap();
            assert_eq!(enigo_key(NamedKey::F(n)).unwrap(), *want, "f{n}");
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            for (n, want) in [
                (25, Key::F25),
                (26, Key::F26),
                (27, Key::F27),
                (28, Key::F28),
                (29, Key::F29),
                (30, Key::F30),
                (31, Key::F31),
                (32, Key::F32),
            ] {
                assert_eq!(enigo_key(NamedKey::F(n)).unwrap(), want, "f{n}");
            }
            assert_eq!(enigo_key(NamedKey::NumLock).unwrap(), Key::Numlock);
            assert_eq!(enigo_key(NamedKey::ScrollLock).unwrap(), Key::ScrollLock);
            assert_eq!(enigo_key(NamedKey::Pause).unwrap(), Key::Pause);
            assert_eq!(enigo_key(NamedKey::Menu).unwrap(), Key::LMenu);
        }
        #[cfg(target_os = "windows")]
        {
            assert_eq!(enigo_key(NamedKey::NumLock).unwrap(), Key::Numlock);
            assert_eq!(enigo_key(NamedKey::Pause).unwrap(), Key::Pause);
            assert_eq!(enigo_key(NamedKey::Menu).unwrap(), Key::LMenu);
            assert!(enigo_key(NamedKey::F(25)).is_err());
            assert!(enigo_key(NamedKey::ScrollLock).is_err());
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(enigo_key(NamedKey::Insert).unwrap(), Key::Insert);
            assert_eq!(enigo_key(NamedKey::PrintScreen).unwrap(), Key::PrintScr);
            for (n, want) in [
                (21, Key::F21),
                (22, Key::F22),
                (23, Key::F23),
                (24, Key::F24),
            ] {
                assert_eq!(enigo_key(NamedKey::F(n)).unwrap(), want, "f{n}");
            }
        }
        #[cfg(target_os = "macos")]
        {
            assert!(enigo_key(NamedKey::F(21)).is_err());
            assert!(enigo_key(NamedKey::F(25)).is_err());
            assert!(enigo_key(NamedKey::Insert).is_err());
            assert!(enigo_key(NamedKey::PrintScreen).is_err());
            assert!(enigo_key(NamedKey::NumLock).is_err());
            assert!(enigo_key(NamedKey::ScrollLock).is_err());
            assert!(enigo_key(NamedKey::Pause).is_err());
            assert!(enigo_key(NamedKey::Menu).is_err());
        }
    }

    #[test]
    fn key_unavailable_message_is_exact() {
        assert_eq!(
            key_unavailable(NamedKey::F(25)),
            "key f25 is not available on this platform"
        );
        assert_eq!(
            key_unavailable(NamedKey::ScrollLock),
            "key scrolllock is not available on this platform"
        );
    }

    #[test]
    fn enigo_button_direction_and_scroll_plan_are_exact() {
        assert_eq!(enigo_button(MouseButton::Left), enigo::Button::Left);
        assert_eq!(enigo_button(MouseButton::Middle), enigo::Button::Middle);
        assert_eq!(enigo_button(MouseButton::Right), enigo::Button::Right);
        assert_eq!(enigo_direction(true), enigo::Direction::Press);
        assert_eq!(enigo_direction(false), enigo::Direction::Release);
        assert_eq!(scroll_plan(0, 0), Vec::new());
        assert_eq!(scroll_plan(5, 0), vec![(5, enigo::Axis::Horizontal)]);
        assert_eq!(scroll_plan(0, -3), vec![(-3, enigo::Axis::Vertical)]);
        assert_eq!(
            scroll_plan(5, -3),
            vec![(-3, enigo::Axis::Vertical), (5, enigo::Axis::Horizontal)]
        );
    }

    #[test]
    fn lazy_init_constructs_once_and_retries_after_failure() {
        let mut slot: Option<u32> = None;
        let mut calls = 0;
        let v = lazy_init(&mut slot, || {
            calls += 1;
            Ok(7)
        })
        .unwrap();
        assert_eq!(*v, 7);
        let v = lazy_init(&mut slot, || {
            calls += 1;
            Ok(9)
        })
        .unwrap();
        assert_eq!(*v, 7, "second call must reuse the constructed value");
        assert_eq!(calls, 1);

        let mut slot: Option<u32> = None;
        let err = lazy_init(&mut slot, || Err("no display".to_string())).unwrap_err();
        assert_eq!(err, "no display");
        assert!(slot.is_none(), "failure must leave the slot empty");
        let v = lazy_init(&mut slot, || Ok(3)).unwrap();
        assert_eq!(*v, 3, "retry after failure must construct");
    }

    #[test]
    fn audit_input_returns_the_line_it_prints() {
        let (s, dir) = fake_session("audit-input");
        let shot = ShotInfo {
            path: PathBuf::from("/tmp/s/computer-screenshot-3.png"),
            width: 1280,
            height: 800,
            captured_width: 1280,
            captured_height: 800,
            n: 3,
            captured_at: std::time::Instant::now(),
        };
        let win = WindowInfo {
            id: 5,
            title: "Terminal".to_string(),
            app: "gnome-terminal".to_string(),
            x: 0,
            y: 0,
            width: 800,
            height: 600,
            focused: true,
        };
        assert_eq!(
            s.audit_input(
                "computer_click",
                "x=10 y=20 button=left count=2",
                Some(&win),
                &shot,
            ),
            "computer input: tool=computer_click x=10 y=20 button=left count=2 window=id=5 (gnome-terminal) shot=/tmp/s/computer-screenshot-3.png"
        );
        assert_eq!(
            s.audit_input("computer_type", "chars=5", None, &shot),
            "computer input: tool=computer_type chars=5 window=unknown shot=/tmp/s/computer-screenshot-3.png"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audit_input_error_line_names_outcome() {
        let (s, dir) = fake_session("audit-error-line");
        let shot = ShotInfo {
            path: PathBuf::from("/tmp/s/computer-screenshot-3.png"),
            width: 1280,
            height: 800,
            captured_width: 1280,
            captured_height: 800,
            n: 3,
            captured_at: std::time::Instant::now(),
        };
        let win = WindowInfo {
            id: 5,
            title: "Terminal".to_string(),
            app: "gnome-terminal".to_string(),
            x: 0,
            y: 0,
            width: 800,
            height: 600,
            focused: true,
        };
        assert_eq!(
            s.audit_input_error(
                "computer_click",
                "x=10 y=20 button=left count=2",
                Some(&win),
                &shot,
            ),
            "computer input: tool=computer_click x=10 y=20 button=left count=2 outcome=error window=id=5 (gnome-terminal) shot=/tmp/s/computer-screenshot-3.png"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audit_line_format_is_exact() {
        let shot = ShotInfo {
            path: PathBuf::from("/tmp/s/computer-screenshot-2.png"),
            width: 1280,
            height: 800,
            captured_width: 2560,
            captured_height: 1600,
            n: 2,
            captured_at: std::time::Instant::now(),
        };
        let win = WindowInfo {
            id: 11,
            title: "Term\ninal\rX".to_string(),
            app: "gnome-terminal".to_string(),
            x: 0,
            y: 0,
            width: 800,
            height: 600,
            focused: true,
        };
        assert_eq!(
            audit_line(
                "computer_click",
                "x=10 y=20 button=left count=2",
                Some(&win),
                &shot
            ),
            "computer input: tool=computer_click x=10 y=20 button=left count=2 window=id=11 (gnome-terminal) shot=/tmp/s/computer-screenshot-2.png"
        );
        assert_eq!(
            audit_line("computer_type", "chars=5", None, &shot),
            "computer input: tool=computer_type chars=5 window=unknown shot=/tmp/s/computer-screenshot-2.png"
        );
    }

    #[test]
    fn audit_lines_never_carry_the_window_title() {
        // Issue #667: window titles can hold document names, page
        // titles, and chat subjects, so the durable audit log keeps
        // only the window id and app.
        let win = WindowInfo {
            id: 42,
            title: "Q3 layoff plan - confidential".to_string(),
            app: "gedit".to_string(),
            x: 0,
            y: 0,
            width: 800,
            height: 600,
            focused: true,
        };
        let shot = ShotInfo {
            path: PathBuf::from("/tmp/s/computer-screenshot-1.png"),
            width: 1280,
            height: 800,
            captured_width: 1280,
            captured_height: 800,
            n: 1,
            captured_at: std::time::Instant::now(),
        };
        let input = audit_line("computer_click", "x=1 y=2", Some(&win), &shot);
        assert!(!input.contains("layoff"), "{input}");
        assert!(input.contains("window=id=42 (gedit)"), "{input}");
        let window = window_audit_line("computer_close", "window_id=42", &window_audit_label(&win));
        assert!(!window.contains("layoff"), "{window}");
        assert!(window.contains("window=id=42 (gedit)"), "{window}");
    }

    #[test]
    fn input_unavailable_messages_are_exact() {
        let msg = input_unavailable(&enigo::NewConError::NoPermission);
        assert!(msg.contains("not permitted"), "{msg}");
        assert!(msg.contains("Accessibility"), "{msg}");
        let msg = input_unavailable(&enigo::NewConError::EstablishCon("no display"));
        assert_eq!(
            msg,
            "computer input unavailable: no connection could be established: (no display)"
        );
    }

    #[test]
    fn parse_key_chord_rejects_malformed_chords() {
        for bad in [
            "",
            "ctrl+",
            "+c",
            "ctrl++c",
            "ctrl+banana",
            "ctrl+ctrl+c",
            "ctrl+control+c",
            "control",
            "shift",
            "ctrl+shift",
            "f0",
            "f33",
            "\u{1}",
            "ctrl+\u{7f}",
        ] {
            assert!(parse_key_chord(bad).is_err(), "{bad:?} must fail");
        }
    }

    #[test]
    fn desktop_bounds_unions_monitors() {
        assert_eq!(desktop_bounds(&[]), None);
        assert_eq!(desktop_bounds(&canned_monitors()), Some((0, 0, 1280, 800)));
        let two = vec![
            MonitorInfo {
                id: 1,
                name: "left".to_string(),
                x: -1280,
                y: 0,
                width: 1280,
                height: 800,
                scale_factor: 1.0,
                primary: false,
            },
            MonitorInfo {
                id: 2,
                name: "main".to_string(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_factor: 1.0,
                primary: true,
            },
        ];
        assert_eq!(desktop_bounds(&two), Some((-1280, 0, 1920, 1080)));
    }

    #[test]
    fn point_in_bounds_is_half_open() {
        let b = (0, 0, 1280, 800);
        assert!(point_in_bounds(b, 0, 0));
        assert!(point_in_bounds(b, 1279, 799));
        assert!(!point_in_bounds(b, 1280, 800));
        assert!(!point_in_bounds(b, 1280, 0));
        assert!(!point_in_bounds(b, 0, 800));
        assert!(!point_in_bounds(b, -1, 0));
        assert!(!point_in_bounds(b, 0, -1));
    }

    #[test]
    fn move_records_event_and_names_screenshot() {
        let input = FakeInputBackend::default();
        let (mut s, dir) =
            fake_session_full(FakeScreenBackend::default(), input.clone(), "input-move");
        let out = s.move_pointer(10, 20).expect("move");
        assert_eq!(input.events(), vec![InputEvent::Move { x: 10, y: 20 }]);
        assert!(out.contains("moved pointer to (10, 20)"), "{out}");
        assert!(out.contains("computer-screenshot-1.png"), "{out}");
        assert!(
            out.contains("focused window \"Terminal\" (gnome-terminal)"),
            "{out}"
        );
        assert!(out.contains("s ago"), "result states screenshot age: {out}");
        // A second call reuses the same screenshot.
        s.move_pointer(11, 21).expect("move again");
        assert_eq!(s.last_shot().map(|shot| shot.n), Some(1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn move_report_names_captured_size_behind_downscaled_image() {
        let input = FakeInputBackend::default();
        let backend = FakeScreenBackend {
            image: RgbaImage::from_pixel(2560, 1440, Rgba([10, 20, 30, 255])),
            windows: canned_windows(),
            monitors: vec![MonitorInfo {
                id: 1,
                name: "screen".to_string(),
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
                scale_factor: 1.0,
                primary: true,
            }],
            windows_calls: std::sync::atomic::AtomicUsize::new(0),
            windows_switch: None,
        };
        let (mut s, dir) = fake_session_full(backend, input.clone(), "input-move-scale");
        let out = s.move_pointer(2000, 1000).expect("move");
        assert!(
            out.contains("1280x720 image, captured at 2560x1440"),
            "{out}"
        );
        assert!(out.contains("pass absolute desktop pixels"), "{out}");
        let shot = s.last_shot().expect("shot recorded");
        assert_eq!((shot.width, shot.height), (1280, 720));
        assert_eq!((shot.captured_width, shot.captured_height), (2560, 1440));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn click_records_move_then_press_release_per_count() {
        let input = FakeInputBackend::default();
        let (mut s, dir) =
            fake_session_full(FakeScreenBackend::default(), input.clone(), "input-click");
        let out = s.click(100, 50, MouseButton::Left, 2).expect("click");
        assert_eq!(
            input.events(),
            vec![
                InputEvent::Move { x: 100, y: 50 },
                InputEvent::Press(MouseButton::Left),
                InputEvent::Release(MouseButton::Left),
                InputEvent::Press(MouseButton::Left),
                InputEvent::Release(MouseButton::Left),
            ]
        );
        assert!(out.contains("clicked left x2 at (100, 50)"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn click_outside_desktop_bounds_never_touches_backend() {
        let input = FakeInputBackend::default();
        let (mut s, dir) =
            fake_session_full(FakeScreenBackend::default(), input.clone(), "input-bounds");
        for (x, y) in [(1280, 0), (0, 800), (-1, 0), (0, -1)] {
            let err = s
                .click(x, y, MouseButton::Left, 1)
                .expect_err("out-of-bounds click must fail");
            assert!(err.contains("outside the desktop bounds"), "{err}");
        }
        assert!(input.events().is_empty(), "no event may be recorded");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scroll_records_move_then_scroll() {
        let input = FakeInputBackend::default();
        let (mut s, dir) =
            fake_session_full(FakeScreenBackend::default(), input.clone(), "input-scroll");
        let out = s.scroll(5, 5, 0, -3).expect("scroll");
        assert_eq!(
            input.events(),
            vec![
                InputEvent::Move { x: 5, y: 5 },
                InputEvent::Scroll {
                    delta_x: 0,
                    delta_y: -3
                },
            ]
        );
        assert!(
            out.contains("scrolled (0, -3) wheel clicks at (5, 5)"),
            "{out}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn type_records_text_verbatim_and_never_echoes_it() {
        let input = FakeInputBackend::default();
        let (mut s, dir) =
            fake_session_full(FakeScreenBackend::default(), input.clone(), "input-type");
        let out = s.type_text("héllo\nworld", None).expect("type");
        assert_eq!(
            input.events(),
            vec![InputEvent::Type("héllo\nworld".to_string())]
        );
        assert!(out.contains("typed 11 characters"), "{out}");
        assert!(!out.contains("héllo"), "report must not echo text: {out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn type_target_window_must_be_focused() {
        let input = FakeInputBackend::default();
        let (mut s, dir) = fake_session_full(
            FakeScreenBackend::default(),
            input.clone(),
            "input-type-target",
        );
        // canned_windows: id 11 focused, id 22 not.
        let err = s
            .type_text("hello", Some(22))
            .expect_err("typing into an unfocused target must fail");
        assert!(err.contains("window 22 is not focused"), "{err}");
        assert!(err.contains("window 11 is focused"), "{err}");
        assert!(input.events().is_empty(), "no event may be recorded");
        let out = s
            .type_text("hello", Some(11))
            .expect("focused target types");
        assert_eq!(input.events(), vec![InputEvent::Type("hello".to_string())]);
        assert!(out.contains("typed 5 characters"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn key_chord_presses_modifiers_in_order_and_releases_in_reverse() {
        let input = FakeInputBackend::default();
        let (mut s, dir) =
            fake_session_full(FakeScreenBackend::default(), input.clone(), "input-key");
        let chord = parse_key_chord("ctrl+shift+c").unwrap();
        let out = s.press_key(&chord).expect("key");
        assert_eq!(
            input.events(),
            vec![
                InputEvent::KeyDown(NamedKey::Modifier(Modifier::Control)),
                InputEvent::KeyDown(NamedKey::Modifier(Modifier::Shift)),
                InputEvent::KeyDown(NamedKey::Char('c')),
                InputEvent::KeyUp(NamedKey::Char('c')),
                InputEvent::KeyUp(NamedKey::Modifier(Modifier::Shift)),
                InputEvent::KeyUp(NamedKey::Modifier(Modifier::Control)),
            ]
        );
        assert!(out.contains("pressed ctrl+shift+c"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn key_chord_releases_modifiers_when_key_press_fails() {
        // Calls: 0 = ctrl down, 1 = shift down, 2 = c down (fails).
        let input = FakeInputBackend::failing_at(2);
        let (mut s, dir) = fake_session_full(
            FakeScreenBackend::default(),
            input.clone(),
            "input-key-fail",
        );
        let chord = parse_key_chord("ctrl+shift+c").unwrap();
        let err = s.press_key(&chord).expect_err("failing key press");
        assert!(err.contains("fake input failure at call 2"), "{err}");
        assert_eq!(
            input.events(),
            vec![
                InputEvent::KeyDown(NamedKey::Modifier(Modifier::Control)),
                InputEvent::KeyDown(NamedKey::Modifier(Modifier::Shift)),
                InputEvent::KeyUp(NamedKey::Modifier(Modifier::Shift)),
                InputEvent::KeyUp(NamedKey::Modifier(Modifier::Control)),
            ],
            "modifiers must be released even when the key press fails"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn key_chord_modifier_press_failure_stops_and_releases() {
        // Call 0 (ctrl down) fails: nothing else may be pressed.
        let input = FakeInputBackend::failing_at(0);
        let (mut s, dir) = fake_session_full(
            FakeScreenBackend::default(),
            input.clone(),
            "input-key-modfail0",
        );
        let err = s
            .press_key(&parse_key_chord("ctrl+shift+c").unwrap())
            .expect_err("modifier press failure must propagate");
        assert!(err.contains("fake input failure at call 0"), "{err}");
        assert!(
            input.events().is_empty(),
            "no key may go down: {:?}",
            input.events()
        );
        let _ = std::fs::remove_dir_all(&dir);

        // Call 1 (shift down) fails: ctrl went down, so ctrl must
        // be released and the key itself never pressed.
        let input = FakeInputBackend::failing_at(1);
        let (mut s, dir) = fake_session_full(
            FakeScreenBackend::default(),
            input.clone(),
            "input-key-modfail1",
        );
        s.press_key(&parse_key_chord("ctrl+shift+c").unwrap())
            .expect_err("modifier press failure must propagate");
        assert_eq!(
            input.events(),
            vec![
                InputEvent::KeyDown(NamedKey::Modifier(Modifier::Control)),
                InputEvent::KeyUp(NamedKey::Modifier(Modifier::Control)),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn click_release_failure_retries_once() {
        // Calls: 0 = move, 1 = press, 2 = release (fails),
        // 3 = release retry. The button must not stay down.
        let input = FakeInputBackend::failing_at(2);
        let (mut s, dir) = fake_session_full(
            FakeScreenBackend::default(),
            input.clone(),
            "input-click-release-retry",
        );
        s.click(10, 20, MouseButton::Left, 1)
            .expect("release retry recovers the click");
        assert_eq!(
            input.events(),
            vec![
                InputEvent::Move { x: 10, y: 20 },
                InputEvent::Press(MouseButton::Left),
                InputEvent::Release(MouseButton::Left),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn key_release_failure_retries_once() {
        // Calls: 0 = c down, 1 = c up (fails), 2 = c up retry.
        let input = FakeInputBackend::failing_at(1);
        let (mut s, dir) = fake_session_full(
            FakeScreenBackend::default(),
            input.clone(),
            "input-key-release-retry",
        );
        s.press_key(&parse_key_chord("c").unwrap())
            .expect("release retry recovers the key press");
        assert_eq!(
            input.events(),
            vec![
                InputEvent::KeyDown(NamedKey::Char('c')),
                InputEvent::KeyUp(NamedKey::Char('c')),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn click_reports_focus_change_after_input() {
        // The pre-flight read sees window 5; by the post-input
        // re-read focus has moved to window 9 (M3). The click
        // landed, but the result must say focus moved.
        let terminal = WindowInfo {
            id: 5,
            title: "Terminal".to_string(),
            app: "gnome-terminal".to_string(),
            x: 0,
            y: 0,
            width: 800,
            height: 600,
            focused: true,
        };
        let sign_in = WindowInfo {
            id: 9,
            title: "Sign in".to_string(),
            app: "browser".to_string(),
            ..terminal.clone()
        };
        let screen = FakeScreenBackend::switching(vec![terminal], 1, vec![sign_in]);
        let (mut s, dir) =
            fake_session_full(screen, FakeInputBackend::default(), "input-focus-change");
        let out = s
            .click(10, 20, MouseButton::Left, 1)
            .expect("click succeeds");
        assert!(
            out.contains("focus changed after input: was window 5, now window 9"),
            "{out}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn click_reports_focus_vanishing_after_input() {
        let terminal = WindowInfo {
            id: 5,
            title: "Terminal".to_string(),
            app: "gnome-terminal".to_string(),
            x: 0,
            y: 0,
            width: 800,
            height: 600,
            focused: true,
        };
        let screen = FakeScreenBackend::switching(vec![terminal], 1, vec![]);
        let (mut s, dir) =
            fake_session_full(screen, FakeInputBackend::default(), "input-focus-vanish");
        let out = s
            .click(10, 20, MouseButton::Left, 1)
            .expect("click succeeds");
        assert!(
            out.contains("focus changed after input: was window 5, now no window is focused"),
            "{out}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn click_has_no_focus_warning_when_focus_is_stable() {
        let (mut s, dir) = fake_session_full(
            FakeScreenBackend::default(),
            FakeInputBackend::default(),
            "input-focus-stable",
        );
        let out = s
            .click(10, 20, MouseButton::Left, 1)
            .expect("click succeeds");
        assert!(!out.contains("focus changed"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backend_error_propagates_from_move() {
        let input = FakeInputBackend::failing_at(0);
        let (mut s, dir) = fake_session_full(
            FakeScreenBackend::default(),
            input.clone(),
            "input-move-fail",
        );
        let err = s.move_pointer(1, 1).expect_err("failing backend");
        assert!(err.contains("fake input failure at call 0"), "{err}");
        assert!(input.events().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_click_args_defaults_and_bounds() {
        let a = parse_click_args(&json!({"x": 1, "y": 2})).unwrap();
        assert_eq!(a.button, MouseButton::Left);
        assert_eq!(a.count, 1);
        assert_eq!((a.x, a.y), (1, 2));
        assert!(parse_click_args(&json!({"x": 1, "y": 2, "count": 3})).is_ok());
        assert!(parse_click_args(&json!({"x": 1, "y": 2, "count": 0})).is_err());
        assert!(parse_click_args(&json!({"x": 1, "y": 2, "count": 4})).is_err());
        assert!(parse_click_args(&json!({"x": 1, "y": 2, "button": "back"})).is_err());
        // A present-but-wrong-typed count is an error, never a
        // silent default to 1.
        assert!(parse_click_args(&json!({"x": 1, "y": 2, "count": "2"})).is_err());
        assert!(parse_click_args(&json!({"x": 1, "y": 2, "count": -1})).is_err());
        assert!(parse_click_args(&json!({"x": 1, "y": 2, "count": 2.5})).is_err());
        assert!(parse_click_args(&json!({"y": 2})).is_err());
        assert!(parse_click_args(&json!({"x": 1099511627776_i64, "y": 2})).is_err());
    }

    #[test]
    fn parse_scroll_args_rejects_zero_and_out_of_range() {
        assert!(parse_scroll_args(&json!({"x": 1, "y": 2})).is_err());
        assert!(parse_scroll_args(&json!({"x": 1, "y": 2, "delta_y": 101})).is_err());
        assert!(parse_scroll_args(&json!({"x": 1, "y": 2, "delta_y": "3"})).is_err());
        assert!(parse_scroll_args(&json!({"x": 1, "y": 2, "delta_x": 1.5})).is_err());
        assert!(parse_scroll_args(&json!({"x": 1, "y": 2, "delta_y": -100})).is_ok());
        assert!(parse_scroll_args(&json!({"x": 1, "y": 2, "delta_y": 100})).is_ok());
        assert!(parse_scroll_args(&json!({"x": 1, "y": 2, "delta_x": -101})).is_err());
        let a = parse_scroll_args(&json!({"x": 1, "y": 2, "delta_x": 5})).unwrap();
        assert_eq!((a.delta_x, a.delta_y), (5, 0));
    }

    #[test]
    fn parse_type_args_rejects_empty_and_nul() {
        assert!(parse_type_args(&json!({"text": ""})).is_err());
        assert!(parse_type_args(&json!({"text": "a\u{0}b"})).is_err());
        assert!(parse_type_args(&json!({})).is_err());
        assert_eq!(parse_type_args(&json!({"text": "ok"})).unwrap().text, "ok");
        assert_eq!(
            parse_type_args(&json!({"text": "ok"})).unwrap().window_id,
            None
        );
        assert_eq!(
            parse_type_args(&json!({"text": "ok", "window_id": 11}))
                .unwrap()
                .window_id,
            Some(11)
        );
        assert!(parse_type_args(&json!({"text": "ok", "window_id": 0})).is_err());
        assert!(parse_type_args(&json!({"text": "ok", "window_id": "11"})).is_err());
        assert!(parse_type_args(&json!({"text": "ok", "window_id": 4294967296_u64})).is_err());
    }

    #[test]
    fn parse_key_args_rejects_bad_chord() {
        assert!(parse_key_args(&json!({"key": "ctrl+"})).is_err());
        assert!(parse_key_args(&json!({})).is_err());
        assert_eq!(
            parse_key_args(&json!({"key": "ctrl+c"}))
                .unwrap()
                .chord
                .describe(),
            "ctrl+c"
        );
    }

    #[test]
    fn password_hint_matches_login_windows() {
        assert!(password_hint("Sign in to GitHub"));
        assert!(password_hint("Enter password"));
        assert!(password_hint("Unlock Keyring"));
        assert!(password_hint("login"));
        assert!(password_hint("Đăng nhập"));
        assert!(password_hint("Nhập mật khẩu"));
        assert!(password_hint("dang nhap"));
        assert!(password_hint("mat khau"));
        assert!(!password_hint("Terminal"));
        assert!(!password_hint("Notes - draft"));
    }

    #[test]
    fn destructive_chords_are_classified() {
        for raw in [
            "alt+f4",
            "ctrl+q",
            "ctrl+w",
            "meta+l",
            "ctrl+shift+q",
            "alt+shift+f4",
        ] {
            let chord = parse_key_chord(raw).unwrap();
            assert!(chord_is_destructive(&chord), "{raw} must be destructive");
        }
        for raw in ["ctrl+c", "alt+tab", "f4", "meta+d", "q", "ctrl+l", "alt+q"] {
            let chord = parse_key_chord(raw).unwrap();
            assert!(
                !chord_is_destructive(&chord),
                "{raw} must not be destructive"
            );
        }
        // macOS quit/close is Cmd+Q / Cmd+W (Meta), not Ctrl+Q /
        // Ctrl+W: the Meta chords are destructive on macOS only,
        // while the Ctrl chords stay destructive everywhere.
        for raw in ["meta+q", "meta+w", "meta+shift+q"] {
            let chord = parse_key_chord(raw).unwrap();
            assert!(
                chord_is_destructive_on(&chord, true),
                "{raw} must be destructive on macOS"
            );
            assert!(
                !chord_is_destructive_on(&chord, false),
                "{raw} must not be destructive off macOS"
            );
        }
        for raw in ["ctrl+q", "ctrl+w"] {
            let chord = parse_key_chord(raw).unwrap();
            assert!(
                chord_is_destructive_on(&chord, true),
                "{raw} must stay destructive on macOS"
            );
        }
        for raw in ["alt+q", "meta+c", "ctrl+l"] {
            let chord = parse_key_chord(raw).unwrap();
            assert!(
                !chord_is_destructive_on(&chord, true),
                "{raw} must not be destructive on macOS"
            );
        }
    }

    #[test]
    fn classify_marks_unclassified_without_focused_window() {
        // M1: no session and no seeded window for this key, so
        // the target cannot be classified.
        let mark = classify_computer_call(COMPUTER_TYPE, "unclassified-none-test", None);
        assert!(mark.unclassified);
        assert!(!mark.password);
        assert!(!mark.destructive);
    }

    #[test]
    fn classify_marks_unclassified_for_empty_title() {
        // M2: a focused window whose title cannot be read.
        let key = "unclassified-empty-title-test";
        seed_focused_window_for_test(
            key,
            WindowInfo {
                id: 51,
                title: String::new(),
                app: "xmessage".to_string(),
                x: 0,
                y: 0,
                width: 400,
                height: 200,
                focused: true,
            },
        );
        let mark = classify_computer_call(COMPUTER_CLICK, key, None);
        assert!(mark.unclassified);
        assert_eq!(mark.window_id, 51);
        // The runtime re-check accepts the same window once the
        // gate classified it unclassified.
        let win = WindowInfo {
            id: 51,
            title: String::new(),
            app: "xmessage".to_string(),
            x: 0,
            y: 0,
            width: 400,
            height: 200,
            focused: true,
        };
        assert!(check_computer_gate_mark(key, COMPUTER_CLICK, Some(&win)).is_ok());
    }

    #[test]
    fn runtime_refuses_empty_title_without_unclassified_mark() {
        // Gate classified a plain window; at runtime the same
        // window reports an empty title, so the plain approval
        // must not carry the input (M2).
        let key = "runtime-empty-title-test";
        let plain = WindowInfo {
            id: 61,
            title: "Terminal".to_string(),
            app: "gnome-terminal".to_string(),
            x: 0,
            y: 0,
            width: 800,
            height: 600,
            focused: true,
        };
        seed_focused_window_for_test(key, plain.clone());
        let mark = classify_computer_call(COMPUTER_TYPE, key, None);
        assert!(!mark.unclassified);
        let blank = WindowInfo {
            title: String::new(),
            ..plain
        };
        let err = check_computer_gate_mark(key, COMPUTER_TYPE, Some(&blank))
            .expect_err("empty title without unclassified mark must refuse");
        assert!(err.contains("unclassified window"), "{err}");
    }

    #[test]
    fn runtime_refuses_when_focus_vanishes_after_classification() {
        // M1: gate classified window 71; by execution time no
        // window is focused, so input is refused, not failed open.
        let key = "runtime-vanish-test";
        seed_focused_window_for_test(
            key,
            WindowInfo {
                id: 71,
                title: "Terminal".to_string(),
                app: "gnome-terminal".to_string(),
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                focused: true,
            },
        );
        let mark = classify_computer_call(COMPUTER_CLICK, key, None);
        assert_eq!(mark.window_id, 71);
        let err = check_computer_gate_mark(key, COMPUTER_CLICK, None)
            .expect_err("vanished focus must refuse");
        assert!(err.contains("no window is focused"), "{err}");
    }

    #[test]
    fn parse_type_args_caps_text_length() {
        // L2: 10,000 chars type, 10,001 refuse.
        let at_cap = "a".repeat(MAX_TYPE_CHARS);
        assert!(parse_type_args(&json!({"text": at_cap})).is_ok());
        let over_cap = "a".repeat(MAX_TYPE_CHARS + 1);
        match parse_type_args(&json!({"text": over_cap})) {
            Ok(_) => panic!("over-cap text must refuse"),
            Err(err) => assert!(err.contains("10000"), "{err}"),
        }
    }

    #[test]
    fn flags_for_window_reads_title_and_app() {
        let destructive = WindowInfo {
            id: 9,
            title: "Delete account".to_string(),
            app: "Settings".to_string(),
            x: 0,
            y: 0,
            width: 400,
            height: 300,
            focused: true,
        };
        let f = flags_for_window(&destructive);
        assert!(f.destructive);
        assert!(!f.password);
        let signin = WindowInfo {
            title: "Sign in".to_string(),
            ..destructive.clone()
        };
        let f = flags_for_window(&signin);
        assert!(f.password);
        assert!(!f.destructive);
        let plain = WindowInfo {
            title: "Terminal".to_string(),
            app: "gnome-terminal".to_string(),
            ..destructive
        };
        assert_eq!(flags_for_window(&plain), ComputerRuntimeFlags::default());
    }

    #[test]
    fn gate_mark_refuses_unapproved_password_target_then_learns() {
        let input = FakeInputBackend::default();
        let backend = FakeScreenBackend::new(
            RgbaImage::from_pixel(1, 1, Rgba([255, 0, 0, 255])),
            vec![WindowInfo {
                id: 7,
                title: "Sign in".to_string(),
                app: "browser".to_string(),
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                focused: true,
            }],
        );
        let (mut s, dir) = fake_session_full(backend, input.clone(), "gate-password");
        // No gate mark recorded: the runtime re-check refuses and
        // nothing is typed.
        let err = s
            .type_text("secret", None)
            .expect_err("password target without approval must refuse");
        assert!(
            err.contains("separate approval for a password field"),
            "{err}"
        );
        assert!(input.events().is_empty(), "nothing may be typed");
        // The gate now classifies from the recorded runtime flags
        // and marks the call; the retry passes the re-check.
        let mark = classify_computer_call(COMPUTER_TYPE, s.session_key(), None);
        assert!(mark.password, "gate must mark the password target");
        s.type_text("secret", None).expect("approved retry");
        assert_eq!(input.events(), vec![InputEvent::Type("secret".to_string())]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gate_mark_refuses_unapproved_destructive_click_then_learns() {
        let input = FakeInputBackend::default();
        let backend = FakeScreenBackend::new(
            RgbaImage::from_pixel(1, 1, Rgba([255, 0, 0, 255])),
            vec![WindowInfo {
                id: 9,
                title: "Delete account".to_string(),
                app: "Settings".to_string(),
                x: 0,
                y: 0,
                width: 400,
                height: 300,
                focused: true,
            }],
        );
        let (mut s, dir) = fake_session_full(backend, input.clone(), "gate-destructive");
        let err = s
            .click(10, 10, MouseButton::Left, 1)
            .expect_err("destructive target without approval must refuse");
        assert!(
            err.contains("separate approval for a destructive action"),
            "{err}"
        );
        assert!(input.events().is_empty(), "no click may land");
        let mark = classify_computer_call(COMPUTER_CLICK, s.session_key(), None);
        assert!(mark.destructive, "gate must mark the destructive target");
        s.click(10, 10, MouseButton::Left, 1)
            .expect("approved retry");
        assert_eq!(input.events().len(), 3, "move + press + release");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn classify_merges_runtime_flags_only_for_same_signature() {
        let key = "gate-merge-test";
        // Focused window looks ordinary now, but an earlier runtime
        // refusal recorded password flags for this exact signature:
        // the merge must still mark the call.
        seed_focused_window_for_test(
            key,
            WindowInfo {
                id: 42,
                title: "Terminal".to_string(),
                app: "gnome-terminal".to_string(),
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                focused: true,
            },
        );
        record_runtime_flags(
            key,
            &mark_signature(COMPUTER_TYPE, 42),
            ComputerRuntimeFlags {
                password: true,
                destructive: false,
                unclassified: false,
                unsaved: false,
            },
        );
        let mark = classify_computer_call(COMPUTER_TYPE, key, None);
        assert!(mark.password, "runtime flags must merge into the mark");
        assert!(!mark.destructive);
        // A different tool has a different signature: no merge.
        let mark = classify_computer_call(COMPUTER_CLICK, key, None);
        assert!(!mark.password && !mark.destructive);
        // The password approval above covers window 42 only: with
        // no window focused at runtime the re-check refuses, and
        // the label for a missing session is "unknown".
        let err = check_computer_gate_mark(key, COMPUTER_TYPE, None)
            .expect_err("password approval must not float to no window");
        assert!(err.contains("changed since approval"), "{err}");
        assert_eq!(
            focused_window_label("gate-merge-no-such-session"),
            "unknown"
        );
        assert_eq!(mark_signature(COMPUTER_CLICK, 7), "computer_click:7");
    }

    #[test]
    fn classify_merges_runtime_flags_over_focused_flags() {
        let key = "gate-merge-over-focused-test";
        // The focused window alone marks only the destructive flag;
        // the recorded runtime flags add the password flag. The
        // merge must keep both (an `&=` merge would drop both).
        seed_focused_window_for_test(
            key,
            WindowInfo {
                id: 44,
                title: "Delete account".to_string(),
                app: "Settings".to_string(),
                x: 0,
                y: 0,
                width: 400,
                height: 300,
                focused: true,
            },
        );
        record_runtime_flags(
            key,
            &mark_signature(COMPUTER_CLICK, 44),
            ComputerRuntimeFlags {
                password: true,
                destructive: false,
                unclassified: false,
                unsaved: false,
            },
        );
        let mark = classify_computer_call(COMPUTER_CLICK, key, None);
        assert!(mark.password, "runtime password flag must merge in");
        assert!(
            mark.destructive,
            "focused destructive flag must survive the merge"
        );
    }

    #[test]
    fn gate_refusal_names_both_missing_approvals() {
        let win = WindowInfo {
            id: 43,
            title: "Delete password".to_string(),
            app: "Settings".to_string(),
            x: 0,
            y: 0,
            width: 400,
            height: 300,
            focused: true,
        };
        let err = check_computer_gate_mark("gate-both-test", COMPUTER_CLICK, Some(&win))
            .expect_err("password + destructive target without marks must refuse");
        assert!(
            err.contains(
                "a separate approval for a password field, a separate approval for a destructive action"
            ),
            "{err}"
        );
        // An ordinary window passes the re-check with no mark at all.
        let plain = WindowInfo {
            title: "Terminal".to_string(),
            app: "gnome-terminal".to_string(),
            ..win.clone()
        };
        assert!(check_computer_gate_mark("gate-both-test", COMPUTER_CLICK, Some(&plain)).is_ok());
    }

    #[test]
    fn classify_merges_runtime_unclassified_flag() {
        let key = "gate-merge-unclassified-test";
        // The focused window has a readable title, so classify
        // alone would not mark it unclassified; an earlier runtime
        // refusal recorded the unclassified flag for this exact
        // signature, and the merge must still mark the call.
        seed_focused_window_for_test(
            key,
            WindowInfo {
                id: 42,
                title: "Terminal".to_string(),
                app: "gnome-terminal".to_string(),
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                focused: true,
            },
        );
        record_runtime_flags(
            key,
            &mark_signature(COMPUTER_TYPE, 42),
            ComputerRuntimeFlags {
                password: false,
                destructive: false,
                unclassified: true,
                unsaved: false,
            },
        );
        let mark = classify_computer_call(COMPUTER_TYPE, key, None);
        assert!(
            mark.unclassified,
            "runtime unclassified flag must merge into the mark"
        );
        assert!(!mark.password && !mark.destructive);
    }

    #[test]
    fn gate_mark_refuses_when_focus_changes_after_password_approval() {
        let key = "gate-focus-change-test";
        let sign_in = WindowInfo {
            id: 7,
            title: "Sign in".to_string(),
            app: "browser".to_string(),
            x: 0,
            y: 0,
            width: 800,
            height: 600,
            focused: true,
        };
        seed_focused_window_for_test(key, sign_in.clone());
        let mark = classify_computer_call(COMPUTER_TYPE, key, None);
        assert!(mark.password);
        assert_eq!(mark.window_id, 7);
        // Same window: the approval holds.
        assert!(check_computer_gate_mark(key, COMPUTER_TYPE, Some(&sign_in)).is_ok());
        // Focus moved to a plain window: approved password text
        // must not land there.
        let plain = WindowInfo {
            id: 9,
            title: "Terminal".to_string(),
            app: "gnome-terminal".to_string(),
            ..sign_in.clone()
        };
        let err = check_computer_gate_mark(key, COMPUTER_TYPE, Some(&plain))
            .expect_err("focus change after password approval must refuse");
        assert!(err.contains("changed since approval"), "{err}");
        assert!(err.contains("approved window 7, now window 9"), "{err}");
        // Focus vanished: also refuse.
        let err = check_computer_gate_mark(key, COMPUTER_TYPE, None)
            .expect_err("vanished focus after password approval must refuse");
        assert!(err.contains("changed since approval"), "{err}");
        assert!(err.contains("approved window 7, now no window"), "{err}");
        // A plain approval carries no window binding: focus may
        // move between plain windows.
        let key2 = "gate-focus-change-plain-test";
        seed_focused_window_for_test(key2, plain.clone());
        let mark = classify_computer_call(COMPUTER_TYPE, key2, None);
        assert!(!mark.password && !mark.destructive);
        let other_plain = WindowInfo {
            id: 12,
            ..plain.clone()
        };
        assert!(
            check_computer_gate_mark(key2, COMPUTER_TYPE, Some(&other_plain)).is_ok(),
            "plain approval must not bind to one window"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn enigo_backend_with_bogus_display_errors() {
        let b = EnigoInputBackend::with_settings(enigo::Settings {
            x11_display: Some(":999999".to_string()),
            ..enigo::Settings::default()
        });
        let err = b.move_to(1, 1).expect_err("bogus display must fail");
        assert!(err.contains("computer input unavailable"), "{err}");
        assert!(b.pointer_location().is_err());
        assert!(b.type_text("x").is_err());
        assert!(b.button(MouseButton::Left, true).is_err());
        assert!(b.button(MouseButton::Right, false).is_err());
        assert!(b.scroll(0, 1).is_err());
        assert!(b.scroll(1, 0).is_err());
        assert!(b.key(NamedKey::Return, true).is_err());
        assert!(b.key(NamedKey::Modifier(Modifier::Control), false).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn enigo_backend_headless_linux_errors() {
        // Headless Linux CI (the mutants job) has no display
        // server, so input must error there instead of reporting
        // success. Headed runs skip the strict assert.
        if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
            let b = EnigoInputBackend::new();
            assert!(b.move_to(1, 1).is_err(), "headless move must error");
            assert!(b.type_text("x").is_err(), "headless type must error");
        }
    }

    // -----------------------------------------------------------------
    // Phase 3: window/app tools behind the WindowBackend trait.
    // -----------------------------------------------------------------

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum WindowEvent {
        Launch { app: String, args: Vec<String> },
        LaunchUrl { url: String },
        Focus(u32),
        Close(u32),
    }

    /// Fake desktop (plan section 7): one shared state behind
    /// both the screen and window traits, so launch/focus/close
    /// mutate the same window list the session verifies
    /// against. Scriptable: delayed focus, a stuck close (the
    /// app's save prompt), per-window unsaved states, and
    /// backend failures.
    #[derive(Clone, Default)]
    struct FakeDesktop {
        state: Arc<StdMutex<FakeDesktopState>>,
    }

    #[derive(Default)]
    struct FakeDesktopState {
        windows: Vec<WindowInfo>,
        events: Vec<WindowEvent>,
        launch_window: Option<WindowInfo>,
        launch_pid: u32,
        pid_window: Option<u32>,
        pid_zero_window: Option<u32>,
        launch_extra_window: Option<WindowInfo>,
        launch_delay_calls: usize,
        pending_launch_window: Option<(WindowInfo, usize)>,
        unsaved: HashMap<u32, UnsavedState>,
        fail_launch: bool,
        fail_focus: bool,
        fail_close: bool,
        focus_delay_calls: usize,
        pending_focus: Option<(u32, usize)>,
        close_stuck: bool,
    }

    impl FakeDesktop {
        fn new(windows: Vec<WindowInfo>) -> Self {
            let d = Self::default();
            d.state.lock().unwrap().windows = windows;
            d
        }

        fn events(&self) -> Vec<WindowEvent> {
            self.state.lock().unwrap().events.clone()
        }

        fn set_launch(&self, window: WindowInfo, pid: u32, pid_window: Option<u32>) {
            let mut st = self.state.lock().unwrap();
            st.launch_window = Some(window);
            st.launch_pid = pid;
            st.pid_window = pid_window;
        }

        fn set_unsaved(&self, window_id: u32, state: UnsavedState) {
            self.state.lock().unwrap().unsaved.insert(window_id, state);
        }

        fn apply_focus(st: &mut FakeDesktopState, window_id: u32) {
            for w in &mut st.windows {
                w.focused = w.id == window_id;
            }
        }
    }

    impl ScreenBackend for FakeDesktop {
        fn monitors(&self) -> Result<Vec<MonitorInfo>, String> {
            Ok(canned_monitors())
        }
        fn capture_monitor(&self, _index: usize) -> Result<RgbaImage, String> {
            Ok(RgbaImage::from_pixel(1, 1, Rgba([255, 0, 0, 255])))
        }
        fn capture_region(
            &self,
            _x: i32,
            _y: i32,
            width: u32,
            height: u32,
        ) -> Result<RgbaImage, String> {
            Ok(RgbaImage::from_pixel(
                width,
                height,
                Rgba([10, 20, 30, 255]),
            ))
        }
        fn capture_window(&self, window_id: u32) -> Result<RgbaImage, String> {
            if self
                .state
                .lock()
                .unwrap()
                .windows
                .iter()
                .any(|w| w.id == window_id)
            {
                Ok(RgbaImage::from_pixel(1, 1, Rgba([255, 0, 0, 255])))
            } else {
                Err(format!("no window with id {window_id}"))
            }
        }
        fn windows(&self) -> Result<Vec<WindowInfo>, String> {
            let mut st = self.state.lock().unwrap();
            if let Some((w, remaining)) = st.pending_launch_window.take() {
                if remaining <= 1 {
                    let id = w.id;
                    st.windows.push(w);
                    Self::apply_focus(&mut st, id);
                } else {
                    st.pending_launch_window = Some((w, remaining - 1));
                }
            }
            if let Some((id, remaining)) = st.pending_focus {
                if remaining <= 1 {
                    st.pending_focus = None;
                    Self::apply_focus(&mut st, id);
                } else {
                    st.pending_focus = Some((id, remaining - 1));
                }
            }
            Ok(st.windows.clone())
        }
    }

    impl WindowBackend for FakeDesktop {
        fn launch(&self, app: &str, args: &[String]) -> Result<u32, String> {
            let mut st = self.state.lock().unwrap();
            st.events.push(WindowEvent::Launch {
                app: app.to_string(),
                args: args.to_vec(),
            });
            if st.fail_launch {
                return Err("fake launch failure".to_string());
            }
            if let Some(w) = st.launch_extra_window.take() {
                st.windows.push(w);
            }
            if let Some(w) = st.launch_window.take() {
                if st.launch_delay_calls > 0 {
                    st.pending_launch_window = Some((w, st.launch_delay_calls));
                } else {
                    let id = w.id;
                    st.windows.push(w);
                    Self::apply_focus(&mut st, id);
                }
            }
            Ok(st.launch_pid)
        }
        fn launch_url(&self, url: &str) -> Result<(), String> {
            let mut st = self.state.lock().unwrap();
            st.events.push(WindowEvent::LaunchUrl {
                url: url.to_string(),
            });
            if st.fail_launch {
                return Err("fake launch failure".to_string());
            }
            if let Some(w) = st.launch_extra_window.take() {
                st.windows.push(w);
            }
            if let Some(w) = st.launch_window.take() {
                if st.launch_delay_calls > 0 {
                    st.pending_launch_window = Some((w, st.launch_delay_calls));
                } else {
                    let id = w.id;
                    st.windows.push(w);
                    Self::apply_focus(&mut st, id);
                }
            }
            Ok(())
        }
        fn focus(&self, window_id: u32) -> Result<(), String> {
            let mut st = self.state.lock().unwrap();
            st.events.push(WindowEvent::Focus(window_id));
            if st.fail_focus {
                return Err("fake focus failure".to_string());
            }
            if !st.windows.iter().any(|w| w.id == window_id) {
                return Err(format!("no window with id {window_id}"));
            }
            if st.focus_delay_calls == 0 {
                Self::apply_focus(&mut st, window_id);
            } else {
                st.pending_focus = Some((window_id, st.focus_delay_calls));
            }
            Ok(())
        }
        fn close(&self, window_id: u32) -> Result<(), String> {
            let mut st = self.state.lock().unwrap();
            st.events.push(WindowEvent::Close(window_id));
            if st.fail_close {
                return Err("fake close failure".to_string());
            }
            if !st.close_stuck {
                st.windows.retain(|w| w.id != window_id);
            }
            Ok(())
        }
        fn unsaved_state(&self, window_id: u32) -> UnsavedState {
            self.state
                .lock()
                .unwrap()
                .unsaved
                .get(&window_id)
                .copied()
                .unwrap_or(UnsavedState::Unknown)
        }
        fn window_for_pid(&self, pid: u32) -> Result<Option<u32>, String> {
            let st = self.state.lock().unwrap();
            Ok(if pid == 0 {
                st.pid_zero_window
            } else if pid == st.launch_pid {
                st.pid_window
            } else {
                None
            })
        }
    }

    fn desktop_session(name: &str, desktop: FakeDesktop) -> (ComputerSession, PathBuf) {
        let dir = tmpdir(name);
        let s = ComputerSession::new_full(
            format!("fake-{name}"),
            dir.clone(),
            Arc::new(desktop.clone()),
            Arc::new(FakeInputBackend::default()),
            Arc::new(desktop),
            PollConfig {
                attempts: 6,
                interval: std::time::Duration::ZERO,
            },
        );
        (s, dir)
    }

    fn classify_window(s: &ComputerSession, tool: &str, input: Value) -> ComputerMark {
        // The gate reads the session window list; record it the
        // way a live session would before classifying.
        let _ = s.list_windows();
        classify_window_call(tool, s.session_key(), &input)
    }

    fn calc_window() -> WindowInfo {
        WindowInfo {
            id: 42,
            title: "Calculator".to_string(),
            app: "xcalc".to_string(),
            x: 100,
            y: 100,
            width: 300,
            height: 400,
            focused: true,
        }
    }

    #[test]
    fn phase3_tools_are_mutating_window_tools() {
        for tool in [COMPUTER_LAUNCH, COMPUTER_FOCUS, COMPUTER_CLOSE] {
            assert!(is_computer_tool(tool), "{tool}");
            assert!(is_computer_mutating(tool), "{tool}");
            assert!(is_computer_window_tool(tool), "{tool}");
        }
        for tool in [
            COMPUTER_SCREENSHOT,
            COMPUTER_WINDOWS,
            COMPUTER_CLICK,
            COMPUTER_TYPE,
        ] {
            assert!(!is_computer_window_tool(tool), "{tool}");
        }
        assert!(!is_computer_window_tool("browser_click"));
    }

    #[test]
    fn wide_encodes_utf16_with_nul_terminator() {
        assert_eq!(wide("open"), vec![111u16, 112, 101, 110, 0]);
        assert_eq!(wide(""), vec![0u16]);
        assert_eq!(wide("\u{e9}"), vec![233u16, 0]);
        assert_eq!(
            wide("https://x"),
            vec![104u16, 116, 116, 112, 115, 58, 47, 47, 120, 0]
        );
    }

    #[test]
    fn sid_integrity_rid_reads_last_subauthority() {
        // S-1-16-8192 (medium): revision 1, count 1, authority 16.
        let medium = [1u8, 1, 0, 0, 0, 0, 0, 16, 0x00, 0x20, 0x00, 0x00];
        assert_eq!(sid_integrity_rid(&medium), Some(8192));
        // Two sub-authorities: the last one is the RID.
        let two = [
            1u8, 2, 0, 0, 0, 0, 0, 16, 16, 0, 0, 0, 0x00, 0x30, 0x00, 0x00,
        ];
        assert_eq!(sid_integrity_rid(&two), Some(12288));
        assert_eq!(sid_integrity_rid(&[1u8, 0, 0, 0, 0, 0, 0, 16]), None);
        assert_eq!(sid_integrity_rid(&[1u8, 1, 0, 0, 0, 0, 0, 16, 0x00]), None);
        assert_eq!(sid_integrity_rid(&[]), None);
        assert_eq!(sid_integrity_rid(&[1u8]), None);
    }

    #[test]
    fn label_fits_requires_the_whole_header() {
        assert_eq!(label_fits(16, 16), Some(()));
        assert_eq!(label_fits(17, 16), Some(()));
        assert_eq!(label_fits(15, 16), None);
        assert_eq!(label_fits(0, 16), None);
    }

    #[test]
    fn sid_range_validates_every_bound() {
        // One sub-authority: SID is 12 bytes at offset 16.
        assert_eq!(sid_range(28, 16, 1), Some(16..28));
        // Two sub-authorities: SID is 16 bytes.
        assert_eq!(sid_range(32, 16, 2), Some(16..32));
        // Declared SID runs one byte past the buffer.
        assert_eq!(sid_range(27, 16, 1), None);
        // Offset already past the buffer.
        assert_eq!(sid_range(28, 29, 1), None);
        // A SID with no sub-authorities carries no RID.
        assert_eq!(sid_range(28, 16, 0), None);
        // Offset arithmetic must not wrap.
        assert_eq!(sid_range(usize::MAX, usize::MAX - 4, 1), None);
    }

    #[test]
    fn elevation_refusal_blocks_only_higher_integrity() {
        let err = elevation_refusal(42, 777, "focus", Some(12288), Some(8192)).unwrap_err();
        assert_eq!(
            err,
            "cannot focus window 42: it belongs to an elevated process (pid 777), and Windows UIPI blocks a non-elevated agent from acting on it; run the agent elevated or act on the window manually"
        );
        assert!(elevation_refusal(42, 777, "close", Some(8192), Some(8192)).is_ok());
        assert!(elevation_refusal(42, 777, "close", Some(4096), Some(8192)).is_ok());
        assert!(elevation_refusal(42, 777, "close", None, Some(8192)).is_ok());
        assert!(elevation_refusal(42, 777, "close", Some(12288), None).is_ok());
    }

    #[test]
    fn windows_result_helpers_are_exact() {
        assert_eq!(validate_hwnd(42, 1), Ok(42));
        assert_eq!(
            validate_hwnd(42, 0),
            Err("no window with id 42".to_string())
        );
        assert!(foreground_result(7, 1).is_ok());
        assert_eq!(
            foreground_result(7, 0),
            Err("SetForegroundWindow refused window 7: the window may be elevated (UIPI) or foreground-locked by another app".to_string())
        );
        assert!(post_close_result(7, 1, 0).is_ok());
        assert_eq!(
            post_close_result(7, 0, 5),
            Err("PostMessageW(WM_CLOSE) to window 7 failed (error 5); the window may be elevated (UIPI)".to_string())
        );
        assert_eq!(found_window(0), None);
        assert_eq!(found_window(9), Some(9));
        assert_eq!(sid_len(0), 8);
        assert_eq!(sid_len(1), 12);
        assert_eq!(sid_len(2), 16);
        assert_eq!(sid_len(5), 28);
        assert_eq!(close_error_code(0, 5), 5);
        assert_eq!(close_error_code(1, 5), 0);
        assert_eq!(close_error_code(0, 0), 0);
    }

    #[test]
    fn mac_launch_plan_picks_direct_binary_vs_open() {
        assert_eq!(
            mac_launch_plan("/usr/bin/xcalc", &["-rpn".to_string()]),
            MacLaunchPlan::Direct {
                program: "/usr/bin/xcalc".to_string(),
                args: vec!["-rpn".to_string()],
            }
        );
        assert_eq!(
            mac_launch_plan("/Applications/Calculator.app", &[]),
            MacLaunchPlan::Open {
                args: vec!["-a".to_string(), "/Applications/Calculator.app".to_string()],
            }
        );
        assert_eq!(
            mac_launch_plan("Calculator", &["--flag".to_string()]),
            MacLaunchPlan::Open {
                args: vec![
                    "-a".to_string(),
                    "Calculator".to_string(),
                    "--args".to_string(),
                    "--flag".to_string(),
                ],
            }
        );
        assert_eq!(
            mac_launch_plan("Calculator", &[]),
            MacLaunchPlan::Open {
                args: vec!["-a".to_string(), "Calculator".to_string()],
            }
        );
    }

    #[test]
    fn find_mac_window_matches_id_and_propagates_pid_errors() {
        let rows: Vec<MacWindowRow> = vec![
            (Some(5), Ok(111), "Calc".to_string()),
            (
                Some(6),
                Err("window 6 pid: boom".to_string()),
                "Notes".to_string(),
            ),
            (None, Ok(222), "Ghost".to_string()),
        ];
        assert_eq!(find_mac_window(&rows, 5), Ok((111, "Calc".to_string())));
        assert_eq!(
            find_mac_window(&rows, 6),
            Err("window 6 pid: boom".to_string())
        );
        assert_eq!(
            find_mac_window(&rows, 7),
            Err("no window with id 7".to_string())
        );
        assert_eq!(mac_window_for_pid(&rows, 111), Some(5));
        assert_eq!(mac_window_for_pid(&rows, 222), None);
        assert_eq!(mac_window_for_pid(&rows, 999), None);
    }

    #[test]
    fn mac_close_argv_requires_title_and_osascript_result_maps_status() {
        assert_eq!(
            mac_close_argv(42, 4242, "Notes - draft"),
            Ok(vec!["4242".to_string(), "Notes - draft".to_string()])
        );
        let err = mac_close_argv(42, 4242, "  ").unwrap_err();
        assert_eq!(
            err,
            "cannot close window 42: its title could not be read, so the Accessibility window cannot be identified safely"
        );
        assert!(mac_close_argv(42, 4242, "").is_err());
        assert!(osascript_result("focus window", true, "").is_ok());
        let denied = osascript_result("close window", false, "execution error -1743").unwrap_err();
        assert!(
            denied.contains("System Settings > Privacy & Security > Accessibility"),
            "{denied}"
        );
        assert_eq!(
            osascript_result("focus window", false, "boom").unwrap_err(),
            "focus window failed: boom"
        );
    }

    #[test]
    fn unavailable_window_backend_always_errors() {
        let backend = UnavailableWindowBackend;
        assert_eq!(
            backend.launch("xcalc", &[]),
            Err(WINDOW_UNAVAILABLE.to_string())
        );
        assert_eq!(
            backend.launch_url("https://example.com"),
            Err(WINDOW_UNAVAILABLE.to_string())
        );
        assert_eq!(backend.focus(42), Err(WINDOW_UNAVAILABLE.to_string()));
        assert_eq!(backend.close(42), Err(WINDOW_UNAVAILABLE.to_string()));
        assert_eq!(
            backend.window_for_pid(4242),
            Err(WINDOW_UNAVAILABLE.to_string())
        );
        assert_eq!(backend.unsaved_state(42), UnsavedState::Unknown);
    }

    #[test]
    fn poll_should_sleep_boundaries() {
        assert!(poll_should_sleep(0, 3));
        assert!(poll_should_sleep(1, 3));
        assert!(!poll_should_sleep(2, 3));
        assert!(!poll_should_sleep(0, 1));
        assert!(!poll_should_sleep(0, 0));
    }

    #[test]
    fn audit_window_lines_are_exact() {
        let desktop = FakeDesktop::new(canned_windows());
        let (s, dir) = desktop_session("audit-window", desktop);
        assert_eq!(
            s.audit_window(
                COMPUTER_CLOSE,
                "window_id=22 unsaved=unknown",
                "id=22 (gedit)"
            ),
            "computer window: tool=computer_close window_id=22 unsaved=unknown window=id=22 (gedit)"
        );
        assert_eq!(
            s.audit_window_error(COMPUTER_FOCUS, "window_id=22", "id=22 (gedit)"),
            "computer window: tool=computer_focus window_id=22 outcome=error window=id=22 (gedit)"
        );
        assert_eq!(s.find_window(22).map(|w| w.id), Ok(22));
        assert_eq!(
            s.find_window(99),
            Err("no window with id 99 (list windows with computer_windows)".to_string())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn classify_window_call_merges_runtime_flags() {
        let desktop = FakeDesktop::new(canned_windows());
        let (s, dir) = desktop_session("classify-merge", desktop);
        let key = s.session_key().to_string();
        let sig = mark_signature(COMPUTER_FOCUS, 22);
        // Baseline: the plain Notes window classifies clean.
        let base = classify_window(&s, COMPUTER_FOCUS, json!({"window_id": 22}));
        assert!(!base.password && !base.destructive && !base.unclassified && !base.unsaved);
        for (name, flags) in [
            (
                "password",
                ComputerRuntimeFlags {
                    password: true,
                    ..Default::default()
                },
            ),
            (
                "destructive",
                ComputerRuntimeFlags {
                    destructive: true,
                    ..Default::default()
                },
            ),
            (
                "unclassified",
                ComputerRuntimeFlags {
                    unclassified: true,
                    ..Default::default()
                },
            ),
            (
                "unsaved",
                ComputerRuntimeFlags {
                    unsaved: true,
                    ..Default::default()
                },
            ),
        ] {
            record_runtime_flags(&key, &sig, flags);
            let mark = classify_window(&s, COMPUTER_FOCUS, json!({"window_id": 22}));
            let merged = match name {
                "password" => mark.password,
                "destructive" => mark.destructive,
                "unclassified" => mark.unclassified,
                _ => mark.unsaved,
            };
            assert!(merged, "runtime {name} flag must merge into the gate mark");
            record_runtime_flags(&key, &sig, ComputerRuntimeFlags::default());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn classify_computer_call_merges_runtime_flags() {
        let desktop = FakeDesktop::new(canned_windows());
        let (s, dir) = desktop_session("classify-input-merge", desktop);
        let key = s.session_key().to_string();
        let _ = s.list_windows();
        // Focused Terminal (id 11) classifies clean on its own.
        let base = classify_computer_call(COMPUTER_CLICK, &key, None);
        assert!(!base.password && !base.destructive && !base.unclassified && !base.unsaved);
        assert_eq!(base.window_id, 11);
        let sig = mark_signature(COMPUTER_CLICK, 11);
        for (name, flags) in [
            (
                "password",
                ComputerRuntimeFlags {
                    password: true,
                    ..Default::default()
                },
            ),
            (
                "destructive",
                ComputerRuntimeFlags {
                    destructive: true,
                    ..Default::default()
                },
            ),
            (
                "unclassified",
                ComputerRuntimeFlags {
                    unclassified: true,
                    ..Default::default()
                },
            ),
            (
                "unsaved",
                ComputerRuntimeFlags {
                    unsaved: true,
                    ..Default::default()
                },
            ),
        ] {
            record_runtime_flags(&key, &sig, flags);
            let mark = classify_computer_call(COMPUTER_CLICK, &key, None);
            let merged = match name {
                "password" => mark.password,
                "destructive" => mark.destructive,
                "unclassified" => mark.unclassified,
                _ => mark.unsaved,
            };
            assert!(
                merged,
                "runtime {name} flag must merge into the input gate mark"
            );
            record_runtime_flags(&key, &sig, ComputerRuntimeFlags::default());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_window_gate_mark_refuses_single_flag_window_change() {
        for (name, mark) in [
            (
                "password",
                ComputerMark {
                    window_id: 42,
                    password: true,
                    ..Default::default()
                },
            ),
            (
                "destructive",
                ComputerMark {
                    window_id: 42,
                    destructive: true,
                    ..Default::default()
                },
            ),
            (
                "unsaved",
                ComputerMark {
                    window_id: 42,
                    unsaved: true,
                    ..Default::default()
                },
            ),
        ] {
            let key = format!("gate-change-{name}");
            record_last_gate_mark(&key, COMPUTER_FOCUS, mark);
            let err =
                check_window_gate_mark(&key, COMPUTER_FOCUS, 43, ComputerRuntimeFlags::default())
                    .unwrap_err();
            assert!(
                err.contains("target window changed since approval"),
                "{name}: {err}"
            );
            assert!(
                err.contains("approved window 42, now window 43"),
                "{name}: {err}"
            );
            // The same window the approval covered still passes.
            assert!(
                check_window_gate_mark(&key, COMPUTER_FOCUS, 42, ComputerRuntimeFlags::default())
                    .is_ok()
            );
        }
    }

    #[test]
    fn check_window_gate_mark_requires_each_runtime_flag() {
        let key = "gate-flags";
        for (flags, needle) in [
            (
                ComputerRuntimeFlags {
                    password: true,
                    ..Default::default()
                },
                "password field",
            ),
            (
                ComputerRuntimeFlags {
                    destructive: true,
                    ..Default::default()
                },
                "destructive action",
            ),
            (
                ComputerRuntimeFlags {
                    unsaved: true,
                    ..Default::default()
                },
                "unsaved changes",
            ),
            (
                ComputerRuntimeFlags {
                    unclassified: true,
                    ..Default::default()
                },
                "unclassified window",
            ),
        ] {
            let err = check_window_gate_mark(key, COMPUTER_FOCUS, 42, flags).unwrap_err();
            assert!(err.contains(needle), "{err}");
        }
        assert!(
            check_window_gate_mark(key, COMPUTER_FOCUS, 42, ComputerRuntimeFlags::default())
                .is_ok()
        );
        // A mark covering the runtime flag lets the call through.
        let sig = mark_signature(COMPUTER_FOCUS, 42);
        record_gate_mark(
            key,
            &sig,
            ComputerMark {
                window_id: 42,
                password: true,
                ..Default::default()
            },
        );
        assert!(
            check_window_gate_mark(
                key,
                COMPUTER_FOCUS,
                42,
                ComputerRuntimeFlags {
                    password: true,
                    ..Default::default()
                }
            )
            .is_ok()
        );
    }

    #[test]
    fn launch_url_ignores_pid_zero_match_and_waits_for_new_window() {
        let old = WindowInfo {
            id: 99,
            title: "Old".to_string(),
            app: "browser".to_string(),
            x: 0,
            y: 0,
            width: 100,
            height: 100,
            focused: true,
        };
        let desktop = FakeDesktop::new(vec![old]);
        {
            let mut st = desktop.state.lock().unwrap();
            st.pid_zero_window = Some(99);
            st.launch_delay_calls = 2;
            st.launch_window = Some(WindowInfo {
                id: 55,
                title: "Example".to_string(),
                app: "browser".to_string(),
                x: 0,
                y: 0,
                width: 100,
                height: 100,
                focused: false,
            });
        }
        let (mut s, dir) = desktop_session("launch-url-pid0", desktop);
        let out = s.launch_url("https://example.com/").expect("launch url");
        assert!(out.contains("id=55"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn launch_app_prefers_pid_window_over_smaller_new_window() {
        let desktop = FakeDesktop::new(canned_windows());
        {
            let mut st = desktop.state.lock().unwrap();
            st.launch_pid = 4242;
            st.pid_window = Some(77);
            st.launch_extra_window = Some(WindowInfo {
                id: 55,
                title: "Other".to_string(),
                app: "other".to_string(),
                x: 0,
                y: 0,
                width: 100,
                height: 100,
                focused: false,
            });
            st.launch_window = Some(WindowInfo {
                id: 77,
                title: "Calculator".to_string(),
                app: "xcalc".to_string(),
                x: 0,
                y: 0,
                width: 100,
                height: 100,
                focused: false,
            });
        }
        let (mut s, dir) = desktop_session("launch-pid-pick", desktop);
        let out = s.launch_app("xcalc", &[]).expect("launch app");
        assert!(out.contains("id=77"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_launch_args_boundaries_are_exact() {
        let app_ok = "a".repeat(512);
        assert!(parse_launch_args(&json!({"app": app_ok})).is_ok());
        let app_long = "a".repeat(513);
        assert_eq!(
            parse_launch_args(&json!({"app": app_long})),
            Err("app must be at most 512 characters".to_string())
        );
        let args_ok: Vec<String> = (0..32).map(|i| i.to_string()).collect();
        assert!(parse_launch_args(&json!({"app": "xcalc", "args": args_ok})).is_ok());
        let args_many: Vec<String> = (0..33).map(|i| i.to_string()).collect();
        assert_eq!(
            parse_launch_args(&json!({"app": "xcalc", "args": args_many})),
            Err("args must have at most 32 entries".to_string())
        );
        let arg_ok = "b".repeat(1024);
        assert!(parse_launch_args(&json!({"app": "xcalc", "args": [arg_ok]})).is_ok());
        let arg_long = "b".repeat(1025);
        assert_eq!(
            parse_launch_args(&json!({"app": "xcalc", "args": [arg_long]})),
            Err("each args entry must be at most 1024 characters".to_string())
        );
    }

    #[test]
    fn window_tool_descriptions_and_schemas_are_exact() {
        assert_eq!(
            ComputerLaunchTool.description(),
            "Launch a desktop app by name or path (or open an http(s) URL) and return its window id. Always asks; no allow rule auto-allows it."
        );
        assert_eq!(
            ComputerLaunchTool.parameters_schema(),
            json!({
                "type": "object",
                "properties": {
                    "app": {"type": "string", "description": "App name (resolved by the OS) or executable path; pass exactly one of app and url"},
                    "url": {"type": "string", "description": "http(s) URL to open in the default browser; checked against the browser network rules"},
                    "args": {"type": "array", "items": {"type": "string"}, "description": "Structured argv for app launches (never a shell string)"}
                },
                "required": [],
                "additionalProperties": false
            })
        );
        assert_eq!(
            ComputerFocusTool.description(),
            "Bring one desktop window (by id from computer_windows) to the foreground and verify it focused. Always asks; no allow rule auto-allows it."
        );
        assert_eq!(
            ComputerCloseTool.description(),
            "Close one desktop window (by id) and verify it closed. Always asks, separately if it may hold unsaved changes; no allow rule auto-allows."
        );
        let focus_schema = ComputerFocusTool.parameters_schema();
        assert_eq!(focus_schema["properties"]["window_id"]["type"], "integer");
        assert_eq!(focus_schema["required"], json!(["window_id"]));
        let close_schema = ComputerCloseTool.parameters_schema();
        assert_eq!(close_schema["properties"]["window_id"]["type"], "integer");
        assert_eq!(close_schema["required"], json!(["window_id"]));
    }

    /// Serialises the tests that mutate process env (DISPLAY,
    /// PATH) so parallel test threads do not race each other.
    #[cfg(target_os = "linux")]
    static ENV_TEST_LOCK: std::sync::LazyLock<StdMutex<()>> =
        std::sync::LazyLock::new(|| StdMutex::new(()));

    #[cfg(target_os = "linux")]
    struct EnvRestore {
        key: &'static str,
        old: Option<String>,
    }

    #[cfg(target_os = "linux")]
    impl EnvRestore {
        fn set(key: &'static str, val: &str) -> Self {
            let old = std::env::var(key).ok();
            unsafe { std::env::set_var(key, val) };
            EnvRestore { key, old }
        }
        fn remove(key: &'static str) -> Self {
            let old = std::env::var(key).ok();
            unsafe { std::env::remove_var(key) };
            EnvRestore { key, old }
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for EnvRestore {
        fn drop(&mut self) {
            match &self.old {
                Some(v) => unsafe { std::env::set_var(self.key, v) },
                None => unsafe { std::env::remove_var(self.key) },
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn default_window_backend_is_the_x11_backend() {
        let _lock = ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _display = EnvRestore::remove("DISPLAY");
        let _session = EnvRestore::set("XDG_SESSION_TYPE", "x11");
        let backend = default_window_backend();
        let err = backend.window_for_pid(4242).unwrap_err();
        assert!(err.contains("connect to X server"), "{err}");
        assert_eq!(backend.unsaved_state(42), UnsavedState::Unknown);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn default_window_backend_is_the_windows_backend() {
        let backend = default_window_backend();
        let err = backend.launch("zen-no-such-program-xyz", &[]).unwrap_err();
        assert!(err.contains("launch"), "{err}");
        assert_eq!(backend.unsaved_state(42), UnsavedState::Unknown);
        assert!(win32::integrity_level(None).is_some());
        assert_eq!(
            win32::integrity_level(Some(std::process::id())),
            win32::integrity_level(None)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn run_osascript_executes_and_reports_errors() {
        assert!(run_osascript("test action", "return 1", &[]).is_ok());
        let err = run_osascript("test action", "this is not applescript", &[]).unwrap_err();
        assert!(err.contains("test action failed"), "{err}");
        let backend = default_window_backend();
        assert_eq!(backend.unsaved_state(42), UnsavedState::Unknown);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn x11_launch_spawns_real_process_and_reports_missing() {
        let backend = X11WindowBackend;
        let pid = backend
            .launch("sleep", &["30".to_string()])
            .expect("launch sleep");
        assert!(pid > 1, "pid {pid}");
        assert!(
            std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "spawned pid {pid} must exist"
        );
        let _ = std::process::Command::new("kill")
            .arg(pid.to_string())
            .status();
        let err = backend.launch("zen-no-such-program-xyz", &[]).unwrap_err();
        assert!(err.contains("launch"), "{err}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn x11_launch_url_runs_xdg_open() {
        let _lock = ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tmpdir("xdg-open");
        let marker = dir.join("opened.txt");
        let script = dir.join("xdg-open");
        let tmp_marker = dir.join("opened.txt.tmp");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf %s \"$1\" > \"{}\" && mv \"{}\" \"{}\"\n",
                tmp_marker.display(),
                tmp_marker.display(),
                marker.display()
            ),
        )
        .expect("write fake xdg-open");
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake xdg-open");
        }
        let old_path = std::env::var("PATH").unwrap_or_default();
        let _path = EnvRestore::set("PATH", &format!("{}:{old_path}", dir.display()));
        X11WindowBackend
            .launch_url("https://example.com/zen")
            .expect("launch url");
        // launch_url spawns xdg-open detached, so poll until the
        // marker holds the URL. The fake script publishes the
        // marker with an atomic rename, and the poll stops only
        // on the expected content: a marker that exists but is
        // not yet complete can never be read as an empty result.
        // The deadline is generous so a loaded CI runner still
        // finishes well inside it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut seen = String::new();
        loop {
            if let Ok(text) = std::fs::read_to_string(&marker) {
                seen = text;
                if seen == "https://example.com/zen" {
                    break;
                }
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(seen, "https://example.com/zen");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One Xvfb server for the EWMH round-trip test, killed on
    /// drop. Returns the display name (":97" style).
    #[cfg(target_os = "linux")]
    struct XvfbGuard {
        child: std::process::Child,
        display: String,
    }

    #[cfg(target_os = "linux")]
    impl Drop for XvfbGuard {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[cfg(target_os = "linux")]
    fn start_xvfb() -> Option<(XvfbGuard, x11rb::rust_connection::RustConnection, usize)> {
        // Try a range of displays: a socket file alone proves
        // nothing (stale sockets outlive killed servers), so a
        // display counts only when a connection succeeds. The
        // successful probe connection is returned and kept open
        // as the test listener: dropping it would take the
        // server to zero clients, and the X server resets in
        // that window, resetting the next connect (CI mutants
        // baseline 2026-12-02, shard 11: Connection reset by
        // peer after retries; box repro 1 failure in 15 runs).
        for n in 90u32..=96 {
            let display = format!(":{n}");
            let child = std::process::Command::new("Xvfb")
                .arg(&display)
                .args(["-screen", "0", "800x600x24"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
            let mut child = match child {
                Ok(c) => c,
                Err(_) => return None,
            };
            let mut ready = None;
            for _ in 0..50 {
                if child.try_wait().ok().flatten().is_some() {
                    break;
                }
                if let Ok(pair) = x11rb::rust_connection::RustConnection::connect(Some(&display)) {
                    // The connect may have reached a foreign
                    // server already holding this display while
                    // our child died on the bind; only a live
                    // child proves this server is ours.
                    if child.try_wait().ok().flatten().is_none() {
                        ready = Some(pair);
                    }
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(40));
            }
            if let Some((conn, screen)) = ready {
                return Some((XvfbGuard { child, display }, conn, screen));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        None
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn x11_ewmh_round_trip_on_xvfb() {
        use x11rb::connection::Connection as _;
        use x11rb::protocol::Event;
        use x11rb::protocol::xproto::{
            ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt as _, CreateWindowAux,
            EventMask, PropMode, WindowClass,
        };
        use x11rb::wrapper::ConnectionExt as _;

        let _lock = ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // start_xvfb returns its probe connection as the
        // listener, so the server never drops to zero clients
        // between readiness and the creator connect. The
        // whole-bring-up retry stays as a backstop for a
        // server that dies outright during bring-up.
        // Skipping stays reserved for machines with no Xvfb
        // server at all, as before.
        let mut last_err = String::new();
        let mut setup = None;
        for attempt in 0..3u64 {
            let Some((xvfb, listener, screen)) = start_xvfb() else {
                if attempt > 0 {
                    // A retry found no usable display at all;
                    // name that instead of reprinting the
                    // previous attempt connect error.
                    last_err = format!(
                        "start_xvfb found no usable display on attempt {}; last error: {last_err}",
                        attempt + 1
                    );
                }
                break;
            };
            match x11rb::rust_connection::RustConnection::connect(Some(&xvfb.display)) {
                Ok((creator, _)) => {
                    setup = Some((xvfb, listener, screen, creator));
                    break;
                }
                Err(e) => {
                    last_err = format!("connect creator: {e}");
                    drop(listener);
                    drop(xvfb);
                    std::thread::sleep(std::time::Duration::from_millis(100 * (attempt + 1)));
                }
            }
        }
        let Some((xvfb, listener, screen, creator)) = setup else {
            if last_err.is_empty() {
                // No Xvfb on this machine: the EWMH helpers
                // need a live X server, so this test cannot
                // run here.
                return;
            }
            panic!("x11 bring-up failed after retries: {last_err}");
        };
        let _display = EnvRestore::set("DISPLAY", &xvfb.display);
        let _session = EnvRestore::set("XDG_SESSION_TYPE", "x11");
        let root = listener.setup().roots[screen].root;
        let root_depth = listener.setup().roots[screen].root_depth;
        let root_visual = listener.setup().roots[screen].root_visual;
        listener
            .change_window_attributes(
                root,
                &ChangeWindowAttributesAux::new()
                    .event_mask(EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT),
            )
            .expect("select root events")
            .check()
            .expect("select root events check");
        listener.flush().expect("flush listener");

        let window = creator.generate_id().expect("window id");
        creator
            .create_window(
                root_depth,
                window,
                root,
                0,
                0,
                200,
                100,
                0,
                WindowClass::INPUT_OUTPUT,
                root_visual,
                &CreateWindowAux::new(),
            )
            .expect("create window")
            .check()
            .expect("create window check");
        creator
            .map_window(window)
            .expect("map window")
            .check()
            .expect("map check");
        creator.flush().expect("flush creator");

        // x11_atom interns a real atom that round-trips by name.
        let active_atom = x11_atom(&creator, "_NET_ACTIVE_WINDOW").expect("intern atom");
        assert!(active_atom > 1, "atom {active_atom}");
        let name = creator
            .get_atom_name(active_atom)
            .expect("get atom name")
            .reply()
            .expect("atom name reply");
        assert_eq!(name.name, b"_NET_ACTIVE_WINDOW".to_vec());

        // x11_cardinal_property reads back what was written.
        let cardinal = x11_atom(&creator, "CARDINAL").expect("cardinal atom");
        let pid_atom = x11_atom(&creator, "_NET_WM_PID").expect("pid atom");
        creator
            .change_property32(PropMode::REPLACE, window, pid_atom, cardinal, &[4242])
            .expect("set pid property")
            .check()
            .expect("set pid check");
        creator.flush().expect("flush property");
        assert_eq!(
            x11_cardinal_property(&creator, window, pid_atom, cardinal),
            Ok(vec![4242])
        );

        let next_client_message = |listener: &x11rb::rust_connection::RustConnection| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            loop {
                match listener.poll_for_event() {
                    Ok(Some(Event::ClientMessage(ev))) => return Some(ev),
                    Ok(_) => {}
                    Err(_) => return None,
                }
                if std::time::Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };

        // x11_send_ewmh delivers to mask listeners: the mask
        // must be SUBSTRUCTURE_REDIRECT|SUBSTRUCTURE_NOTIFY.
        // Sending to the created window (not root) makes the
        // check discriminate: a zero mask would deliver to the
        // window's creator instead of this listener.
        listener
            .change_window_attributes(
                window,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY),
            )
            .expect("select window events")
            .check()
            .expect("select window events check");
        listener.flush().expect("flush window select");
        x11_send_ewmh(&creator, window, window, active_atom, [1, 0, 0, 0, 0]).expect("send ewmh");
        let ev: ClientMessageEvent = next_client_message(&listener).expect("client message");
        assert_eq!(ev.type_, active_atom);
        assert_eq!(ev.window, window);
        assert_eq!(ev.format, 32);
        assert_eq!(ev.data.as_data32(), [1, 0, 0, 0, 0]);

        // Backend focus/close send the same EWMH messages.
        let backend = X11WindowBackend;
        backend.focus(window).expect("focus");
        let ev = next_client_message(&listener).expect("focus message");
        assert_eq!(ev.type_, active_atom);
        assert_eq!(ev.window, window);
        assert_eq!(ev.data.as_data32(), [1, 0, 0, 0, 0]);

        let close_atom = x11_atom(&creator, "_NET_CLOSE_WINDOW").expect("close atom");
        backend.close(window).expect("close");
        let ev = next_client_message(&listener).expect("close message");
        assert_eq!(ev.type_, close_atom);
        assert_eq!(ev.window, window);
        assert_eq!(ev.data.as_data32(), [0, 1, 0, 0, 0]);

        // window_for_pid matches through _NET_CLIENT_LIST.
        let list_atom = x11_atom(&creator, "_NET_CLIENT_LIST").expect("client list atom");
        creator
            .change_property32(PropMode::REPLACE, root, list_atom, cardinal, &[window])
            .expect("set client list")
            .check()
            .expect("set client list check");
        creator.flush().expect("flush client list");
        assert_eq!(backend.window_for_pid(4242), Ok(Some(window)));
        assert_eq!(backend.window_for_pid(9999), Ok(None));
        assert_eq!(backend.unsaved_state(window), UnsavedState::Unknown);
    }

    #[test]
    fn pick_launched_window_prefers_pid_match_then_smallest_new() {
        let before = [11u32, 22];
        let current = vec![
            WindowInfo {
                id: 11,
                title: "Terminal".into(),
                app: "term".into(),
                x: 0,
                y: 0,
                width: 10,
                height: 10,
                focused: false,
            },
            WindowInfo {
                id: 30,
                title: "B".into(),
                app: "b".into(),
                x: 0,
                y: 0,
                width: 10,
                height: 10,
                focused: false,
            },
            WindowInfo {
                id: 42,
                title: "Calculator".into(),
                app: "xcalc".into(),
                x: 0,
                y: 0,
                width: 10,
                height: 10,
                focused: true,
            },
        ];
        // Pid match wins over the smaller new id.
        assert_eq!(
            pick_launched_window(&before, &current, Some(42)).map(|w| w.id),
            Some(42)
        );
        // No pid match: smallest new id.
        assert_eq!(
            pick_launched_window(&before, &current, None).map(|w| w.id),
            Some(30)
        );
        // Pid match absent from the list falls back to the diff.
        assert_eq!(
            pick_launched_window(&before, &current, Some(99)).map(|w| w.id),
            Some(30)
        );
        // Pid match on a pre-existing window (single-instance
        // app reusing its window) still returns that window.
        assert_eq!(
            pick_launched_window(&before, &current, Some(11)).map(|w| w.id),
            Some(11)
        );
        // Nothing new: None.
        let old_only = vec![current[0].clone()];
        assert!(pick_launched_window(&before, &old_only, None).is_none());
        assert!(pick_launched_window(&[], &[], None).is_none());
    }

    #[test]
    fn window_focused_and_gone_are_exact() {
        let wins = canned_windows();
        assert!(window_focused(&wins, 11));
        assert!(!window_focused(&wins, 22));
        assert!(!window_focused(&wins, 99));
        assert!(!window_gone(&wins, 11));
        assert!(window_gone(&wins, 99));
        assert!(window_gone(&[], 11));
    }

    #[test]
    fn url_host_keeps_host_only() {
        assert_eq!(
            url_host("https://User@Example.COM:8443/p?q=secret"),
            "example.com"
        );
        assert_eq!(url_host("http://127.0.0.1:8080/x"), "127.0.0.1");
        assert_eq!(url_host("http://[::1]:9/x"), "::1");
        assert_eq!(url_host("https://example.com"), "example.com");
        assert_eq!(url_host("https://example.com#frag"), "example.com");
        assert_eq!(url_host("example.com/no-scheme"), "");
        assert_eq!(url_host(""), "");
    }

    #[test]
    fn unsaved_state_names_and_risk() {
        assert_eq!(UnsavedState::Clean.as_str(), "clean");
        assert_eq!(UnsavedState::Dirty.as_str(), "dirty");
        assert_eq!(UnsavedState::Unknown.as_str(), "unknown");
        assert!(!UnsavedState::Clean.may_hold_unsaved());
        assert!(UnsavedState::Dirty.may_hold_unsaved());
        assert!(UnsavedState::Unknown.may_hold_unsaved());
    }

    #[test]
    fn parse_cardinals_reads_32bit_words_only() {
        assert_eq!(parse_cardinals(&[1, 0, 0, 0, 2, 0, 0, 0], 32), vec![1, 2]);
        assert_eq!(
            parse_cardinals(&[0xff, 0xff, 0xff, 0xff], 32),
            vec![u32::MAX]
        );
        assert!(parse_cardinals(&[1, 2, 3], 32).is_empty());
        assert!(parse_cardinals(&[1, 0, 0, 0], 8).is_empty());
        assert!(parse_cardinals(&[], 32).is_empty());
    }

    #[test]
    fn ewmh_message_data_is_exact() {
        assert_eq!(ewmh_focus_data(), [1, 0, 0, 0, 0]);
        assert_eq!(ewmh_close_data(), [0, 1, 0, 0, 0]);
    }

    #[test]
    fn integrity_elevation_needs_both_levels() {
        assert!(integrity_is_elevated(Some(12288), Some(8192)));
        assert!(!integrity_is_elevated(Some(8192), Some(8192)));
        assert!(!integrity_is_elevated(Some(4096), Some(8192)));
        assert!(!integrity_is_elevated(None, Some(8192)));
        assert!(!integrity_is_elevated(Some(12288), None));
        assert!(!integrity_is_elevated(None, None));
    }

    #[test]
    fn shell_execute_threshold_is_32() {
        assert!(!shell_execute_ok(0));
        assert!(!shell_execute_ok(32));
        assert!(shell_execute_ok(33));
    }

    #[test]
    fn osascript_error_names_tcc_path_on_denial() {
        let denied = osascript_error(
            "focus window",
            "execution error: Not authorized to send Apple events (-1743)",
        );
        assert!(
            denied.contains("Privacy & Security > Accessibility"),
            "{denied}"
        );
        let plain = osascript_error(
            "close window",
            "execution error: window missing\nsecond line",
        );
        assert_eq!(
            plain,
            "close window failed: execution error: window missing"
        );
        let empty = osascript_error("close window", "");
        assert_eq!(empty, "close window failed: osascript reported no detail");
    }

    #[test]
    fn mac_scripts_pass_inputs_as_argv_never_interpolated() {
        // The scripts are fixed text; pid/title arrive as argv
        // items, so agent data never enters AppleScript code.
        assert!(MAC_FOCUS_SCRIPT.starts_with("on run argv"));
        assert!(MAC_FOCUS_SCRIPT.contains("item 1 of argv"));
        assert!(MAC_CLOSE_SCRIPT.starts_with("on run argv"));
        assert!(MAC_CLOSE_SCRIPT.contains("item 2 of argv"));
        assert!(MAC_CLOSE_SCRIPT.contains("AXClose"));
        assert!(!MAC_FOCUS_SCRIPT.contains("{pid}"));
        assert!(!MAC_CLOSE_SCRIPT.contains("{title}"));
    }

    #[test]
    fn wayland_session_detection() {
        assert!(wayland_session_type(Some("wayland")));
        assert!(wayland_session_type(Some("Wayland")));
        assert!(!wayland_session_type(Some("x11")));
        assert!(!wayland_session_type(Some("tty")));
        assert!(!wayland_session_type(None));
    }

    #[test]
    fn parse_launch_args_accepts_app_and_url_forms() {
        assert_eq!(
            parse_launch_args(&json!({"app": "xcalc"})).unwrap(),
            LaunchTarget::App {
                app: "xcalc".into(),
                args: vec![]
            }
        );
        assert_eq!(
            parse_launch_args(&json!({"app": "/usr/bin/xterm", "args": ["-e", "bc"]})).unwrap(),
            LaunchTarget::App {
                app: "/usr/bin/xterm".into(),
                args: vec!["-e".into(), "bc".into()]
            }
        );
        assert_eq!(
            parse_launch_args(&json!({"url": "HTTPS://example.com/x"})).unwrap(),
            LaunchTarget::Url {
                url: "HTTPS://example.com/x".into()
            }
        );
    }

    #[test]
    fn parse_launch_args_rejects_bad_forms() {
        for (input, needle) in [
            (json!({}), "exactly one"),
            (
                json!({"app": "x", "url": "https://example.com"}),
                "exactly one",
            ),
            (
                json!({"url": "https://example.com", "args": []}),
                "args only applies",
            ),
            (json!({"url": "ftp://example.com"}), "http:// or https://"),
            (json!({"url": "file:///etc/passwd"}), "http:// or https://"),
            (json!({"url": 42}), "url must be a string"),
            (json!({"app": "  "}), "app must not be empty"),
            (json!({"app": 42}), "app must be a string"),
            (json!({"app": "x", "args": "nope"}), "array of strings"),
            (json!({"app": "x", "args": [42]}), "array of strings"),
        ] {
            let err = parse_launch_args(&input).unwrap_err();
            assert!(err.contains(needle), "{input}: {err}");
        }
        let many: Vec<String> = (0..=MAX_LAUNCH_ARGS).map(|i| i.to_string()).collect();
        let err = parse_launch_args(&json!({"app": "x", "args": many})).unwrap_err();
        assert!(err.contains("at most"), "{err}");
        let long_app = "a".repeat(MAX_APP_CHARS + 1);
        let err = parse_launch_args(&json!({"app": long_app})).unwrap_err();
        assert!(err.contains("at most"), "{err}");
    }

    #[test]
    fn parse_window_id_args_is_exact() {
        assert_eq!(parse_window_id_args(&json!({"window_id": 42})).unwrap(), 42);
        for (input, needle) in [
            (json!({}), "must be an integer"),
            (json!({"window_id": 0}), "from computer_windows"),
            (json!({"window_id": "42"}), "must be an integer"),
            (json!({"window_id": 4294967296u64}), "does not fit in u32"),
        ] {
            let err = parse_window_id_args(&input).unwrap_err();
            assert!(err.contains(needle), "{input}: {err}");
        }
    }

    #[test]
    fn launch_returns_pid_matched_window_id() {
        let desktop = FakeDesktop::new(canned_windows());
        desktop.set_launch(calc_window(), 777, Some(42));
        let (mut s, dir) = desktop_session("launch-pid", desktop.clone());
        let out = s.launch_app("xcalc", &[]).expect("launch");
        assert!(out.contains("id=42"), "{out}");
        assert!(out.contains("xcalc"), "{out}");
        assert_eq!(
            desktop.events(),
            vec![WindowEvent::Launch {
                app: "xcalc".into(),
                args: vec![]
            }]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn launch_falls_back_to_new_window_diff() {
        let desktop = FakeDesktop::new(canned_windows());
        // Pid known but the backend maps it to no window (the
        // launcher forked): the new-window diff still matches.
        desktop.set_launch(calc_window(), 777, None);
        let (mut s, dir) = desktop_session("launch-diff", desktop);
        let out = s
            .launch_app("xcalc", &["-rpn".to_string()])
            .expect("launch");
        assert!(out.contains("id=42"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn launch_url_matches_by_diff() {
        let desktop = FakeDesktop::new(canned_windows());
        let mut browser = calc_window();
        browser.title = "Example".into();
        browser.app = "firefox".into();
        desktop.set_launch(browser, 0, None);
        let (mut s, dir) = desktop_session("launch-url", desktop.clone());
        let out = s.launch_url("https://example.com/").expect("launch url");
        assert!(out.contains("id=42"), "{out}");
        assert!(out.contains("example.com"), "{out}");
        assert_eq!(
            desktop.events(),
            vec![WindowEvent::LaunchUrl {
                url: "https://example.com/".into()
            }]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn launch_without_window_times_out_with_attempts() {
        let desktop = FakeDesktop::new(canned_windows());
        let (mut s, dir) = desktop_session("launch-timeout", desktop);
        let err = s.launch_app("xcalc", &[]).unwrap_err();
        assert!(err.contains("did not appear"), "{err}");
        assert!(err.contains("6 window-list reads"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn launch_backend_failure_propagates() {
        let desktop = FakeDesktop::new(canned_windows());
        desktop.state.lock().unwrap().fail_launch = true;
        let (mut s, dir) = desktop_session("launch-fail", desktop);
        let err = s.launch_app("xcalc", &[]).unwrap_err();
        assert_eq!(err, "fake launch failure");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn launch_destructive_app_needs_separate_approval() {
        let desktop = FakeDesktop::new(canned_windows());
        desktop.set_launch(calc_window(), 777, Some(42));
        let (mut s, dir) = desktop_session("launch-destructive", desktop);
        let err = s.launch_app("disk-format-tool", &[]).unwrap_err();
        assert!(err.contains("destructive action"), "{err}");
        let mark = classify_window(&s, COMPUTER_LAUNCH, json!({"app": "disk-format-tool"}));
        assert!(mark.destructive);
        let out = s
            .launch_app("disk-format-tool", &[])
            .expect("approved launch");
        assert!(out.contains("id=42"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn focus_moves_and_verifies_the_focused_flag() {
        let desktop = FakeDesktop::new(canned_windows());
        let (mut s, dir) = desktop_session("focus-ok", desktop.clone());
        let out = s.focus_window(22).expect("focus");
        assert!(out.contains("id=22"), "{out}");
        assert!(out.contains("focused"), "{out}");
        assert_eq!(desktop.events(), vec![WindowEvent::Focus(22)]);
        assert!(window_focused(&s.list_windows().unwrap(), 22));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn focus_polls_until_the_flag_moves() {
        let desktop = FakeDesktop::new(canned_windows());
        desktop.state.lock().unwrap().focus_delay_calls = 3;
        let (mut s, dir) = desktop_session("focus-delayed", desktop);
        let out = s.focus_window(22).expect("delayed focus still verifies");
        assert!(out.contains("id=22"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn focus_that_never_lands_reports_failure() {
        let desktop = FakeDesktop::new(canned_windows());
        desktop.state.lock().unwrap().focus_delay_calls = 100;
        let (mut s, dir) = desktop_session("focus-stuck", desktop);
        let err = s.focus_window(22).unwrap_err();
        assert!(err.contains("did not become focused"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn focus_unknown_window_errors_before_backend() {
        let desktop = FakeDesktop::new(canned_windows());
        let (mut s, dir) = desktop_session("focus-unknown", desktop.clone());
        let err = s.focus_window(99).unwrap_err();
        assert!(err.contains("no window with id 99"), "{err}");
        assert!(desktop.events().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn focus_password_target_needs_separate_approval() {
        let mut wins = canned_windows();
        wins[1].title = "Sign in".into();
        let desktop = FakeDesktop::new(wins);
        let (mut s, dir) = desktop_session("focus-password", desktop);
        let err = s.focus_window(22).unwrap_err();
        assert!(err.contains("password field"), "{err}");
        let mark = classify_window(&s, COMPUTER_FOCUS, json!({"window_id": 22}));
        assert!(mark.password);
        assert_eq!(mark.window_id, 22);
        s.focus_window(22).expect("approved focus");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn close_clean_window_verifies_disappearance() {
        let desktop = FakeDesktop::new(canned_windows());
        desktop.set_unsaved(22, UnsavedState::Clean);
        let (mut s, dir) = desktop_session("close-clean", desktop.clone());
        seed_unsaved_state_for_test(s.session_key(), 22, UnsavedState::Clean);
        let mark = classify_window(&s, COMPUTER_CLOSE, json!({"window_id": 22}));
        assert!(!mark.unsaved);
        let out = s.close_window(22).expect("close");
        assert!(out.contains("closed window id=22"), "{out}");
        assert!(out.contains("unsaved state: clean"), "{out}");
        assert!(window_gone(&s.list_windows().unwrap(), 22));
        assert_eq!(desktop.events(), vec![WindowEvent::Close(22)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn close_unknown_unsaved_needs_separate_approval() {
        // No seeded state: the backend reports Unknown (the
        // X11 case), so close refuses until the gate approved
        // the unsaved-changes risk specifically.
        let desktop = FakeDesktop::new(canned_windows());
        let (mut s, dir) = desktop_session("close-unknown", desktop.clone());
        let err = s.close_window(22).unwrap_err();
        assert!(err.contains("unsaved changes"), "{err}");
        assert!(desktop.events().is_empty(), "refused before the backend");
        let mark = classify_window(&s, COMPUTER_CLOSE, json!({"window_id": 22}));
        assert!(mark.unsaved);
        let out = s.close_window(22).expect("approved close");
        assert!(out.contains("unsaved state: unknown"), "{out}");
        assert!(window_gone(&s.list_windows().unwrap(), 22));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn close_dirty_window_needs_separate_approval() {
        let desktop = FakeDesktop::new(canned_windows());
        desktop.set_unsaved(22, UnsavedState::Dirty);
        let (mut s, dir) = desktop_session("close-dirty", desktop);
        seed_unsaved_state_for_test(s.session_key(), 22, UnsavedState::Dirty);
        let err = s.close_window(22).unwrap_err();
        assert!(err.contains("unsaved changes"), "{err}");
        let mark = classify_window(&s, COMPUTER_CLOSE, json!({"window_id": 22}));
        assert!(mark.unsaved);
        s.close_window(22).expect("approved close");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn close_stuck_window_reports_save_prompt() {
        let desktop = FakeDesktop::new(canned_windows());
        desktop.set_unsaved(22, UnsavedState::Clean);
        desktop.state.lock().unwrap().close_stuck = true;
        let (mut s, dir) = desktop_session("close-stuck", desktop);
        seed_unsaved_state_for_test(s.session_key(), 22, UnsavedState::Clean);
        let err = s.close_window(22).unwrap_err();
        assert!(err.contains("still open"), "{err}");
        assert!(err.contains("save prompt"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn close_approval_for_another_window_does_not_transfer() {
        let desktop = FakeDesktop::new(canned_windows());
        desktop.set_unsaved(11, UnsavedState::Clean);
        desktop.set_unsaved(22, UnsavedState::Dirty);
        let (mut s, dir) = desktop_session("close-transfer", desktop);
        seed_unsaved_state_for_test(s.session_key(), 11, UnsavedState::Clean);
        seed_unsaved_state_for_test(s.session_key(), 22, UnsavedState::Dirty);
        let mark = classify_window(&s, COMPUTER_CLOSE, json!({"window_id": 22}));
        assert!(mark.unsaved);
        // Window 11 is clean and plain, but the unsaved
        // approval covered window 22 only.
        let err = s.close_window(11).unwrap_err();
        assert!(err.contains("changed since approval"), "{err}");
        assert!(err.contains("approved window 22"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn classify_window_call_covers_targets() {
        let key = "classify-window-test";
        seed_windows_for_test(key, canned_windows());
        // Launch: plain app and URL classify clean.
        let mark = classify_window_call(COMPUTER_LAUNCH, key, &json!({"app": "xcalc"}));
        assert_eq!(
            mark,
            ComputerMark {
                window_id: 0,
                ..ComputerMark::default()
            }
        );
        let mark = classify_window_call(
            COMPUTER_LAUNCH,
            key,
            &json!({"url": "https://example.com/"}),
        );
        assert_eq!(
            mark,
            ComputerMark {
                window_id: 0,
                ..ComputerMark::default()
            }
        );
        // Focus: found plain window.
        let mark = classify_window_call(COMPUTER_FOCUS, key, &json!({"window_id": 22}));
        assert_eq!(mark.window_id, 22);
        assert!(!mark.password && !mark.destructive && !mark.unclassified && !mark.unsaved);
        // Focus: missing window is unclassified.
        let mark = classify_window_call(COMPUTER_FOCUS, key, &json!({"window_id": 99}));
        assert_eq!(mark.window_id, 99);
        assert!(mark.unclassified);
        // Focus: no id at all is unclassified with id 0.
        let mark = classify_window_call(COMPUTER_FOCUS, key, &json!({}));
        assert_eq!(mark.window_id, 0);
        assert!(mark.unclassified);
        // Close: unseeded unsaved state counts as may-hold.
        let mark = classify_window_call(COMPUTER_CLOSE, key, &json!({"window_id": 22}));
        assert!(mark.unsaved);
        seed_unsaved_state_for_test(key, 22, UnsavedState::Clean);
        let mark = classify_window_call(COMPUTER_CLOSE, key, &json!({"window_id": 22}));
        assert!(!mark.unsaved);
    }

    #[test]
    fn classify_close_empty_title_is_unclassified() {
        let key = "classify-empty-title-test";
        let mut wins = canned_windows();
        wins[1].title = String::new();
        seed_windows_for_test(key, wins);
        seed_unsaved_state_for_test(key, 22, UnsavedState::Clean);
        let mark = classify_window_call(COMPUTER_CLOSE, key, &json!({"window_id": 22}));
        assert!(mark.unclassified);
        assert!(!mark.unsaved);
    }

    #[test]
    fn window_audit_line_and_window_line_are_exact() {
        assert_eq!(
            window_audit_line(
                COMPUTER_CLOSE,
                "window_id=22 unsaved=unknown",
                "id=22 (gedit)"
            ),
            "computer window: tool=computer_close window_id=22 unsaved=unknown window=id=22 (gedit)"
        );
        assert_eq!(
            window_line(&calc_window()),
            "id=42 title=\"Calculator\" app=\"xcalc\" 300x400 at 100,100 focused"
        );
        let mut unfocused = calc_window();
        unfocused.focused = false;
        assert!(window_line(&unfocused).ends_with("at 100,100 "));
    }

    #[test]
    fn audit_target_label_names_the_action_target() {
        let key = "audit-target-test";
        seed_windows_for_test(key, canned_windows());
        assert_eq!(
            audit_target_label(key, COMPUTER_LAUNCH, &json!({"app": "xcalc"})),
            "app \"xcalc\""
        );
        let url_label = audit_target_label(
            key,
            COMPUTER_LAUNCH,
            &json!({"url": "https://user@Example.com:8443/x?token=secret"}),
        );
        assert_eq!(url_label, "url host \"example.com\"");
        assert!(!url_label.contains("secret"));
        assert_eq!(
            audit_target_label(key, COMPUTER_FOCUS, &json!({"window_id": 22})),
            "\"Notes - draft\" (gedit)"
        );
        assert_eq!(
            audit_target_label(key, COMPUTER_CLOSE, &json!({"window_id": 99})),
            "window 99"
        );
        assert_eq!(
            audit_target_label(key, COMPUTER_FOCUS, &json!({})),
            "unknown"
        );
        // Input tools keep the focused-window label.
        assert_eq!(
            audit_target_label(key, COMPUTER_TYPE, &json!({"text": "hi"})),
            "\"Terminal\" (gnome-terminal)"
        );
    }

    #[tokio::test]
    async fn phase3_tools_reject_bad_args_without_a_display() {
        let dir = tmpdir("phase3-tool-args");
        let ctx = ToolContext::new(dir.clone(), "phase3-tool-args");
        let out = ComputerLaunchTool
            .call(json!({"app": "x", "url": "https://example.com"}), &ctx)
            .await;
        assert!(
            out.is_error && out.content.contains("exactly one"),
            "{}",
            out.content
        );
        let out = ComputerFocusTool.call(json!({"window_id": 0}), &ctx).await;
        assert!(
            out.is_error && out.content.contains("computer_windows"),
            "{}",
            out.content
        );
        let out = ComputerCloseTool.call(json!({}), &ctx).await;
        assert!(
            out.is_error && out.content.contains("must be an integer"),
            "{}",
            out.content
        );
        // A private-network URL is refused by the browser
        // target check before any launch happens.
        let out = ComputerLaunchTool
            .call(json!({"url": "http://127.0.0.1:9/admin"}), &ctx)
            .await;
        assert!(
            out.is_error && out.content.contains("non-public"),
            "{}",
            out.content
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn spawn_detached_spawns_and_reports_missing_program() {
        let pid = spawn_detached("true", &[]).expect("spawn true");
        assert!(pid > 0);
        let err = spawn_detached("zen-no-such-program-xyz", &[]).unwrap_err();
        assert!(err.contains("zen-no-such-program-xyz"), "{err}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn x11_window_backend_headless_errors() {
        // Headless Linux CI has no display server, so window
        // management must error there instead of reporting
        // success. Headed runs skip the strict assert.
        if std::env::var_os("DISPLAY").is_none() {
            let b = X11WindowBackend;
            assert!(b.focus(1).is_err(), "headless focus must error");
            assert!(b.close(1).is_err(), "headless close must error");
            assert!(
                b.window_for_pid(1).is_err(),
                "headless pid lookup must error"
            );
            assert_eq!(b.unsaved_state(1), UnsavedState::Unknown);
        }
    }

    fn headed_display() -> String {
        std::env::var("DISPLAY")
            .ok()
            .filter(|d| !d.is_empty())
            .expect(
                "live test needs DISPLAY set to a headed X server \
                 (e.g. Xvfb :99 with xfwm4 running)",
            )
    }

    #[tokio::test]
    // floor-guard: headed live test, needs a real X server + window manager via DISPLAY; CI covers the tools through the fake desktop
    #[ignore = "headed: needs DISPLAY with a real window manager and xcalc"]
    async fn live_phase3_launch_focus_type_close() {
        // Phase 3 demo (plan Phase 3): launch calculator,
        // focus it, compute 2+3 through the input tools,
        // screenshot the result, close it, and confirm the
        // window left the list. Everything goes through the
        // Tool trait, with gate marks classified first the way
        // the permission gate would (close needs the unsaved
        // approval: X11 reports the state as unknown).
        let display = headed_display();
        let dir = tmpdir("live-phase3");
        let mut ctx = ToolContext::new(dir.clone(), "live-phase3");
        ctx.session_dir = Some(dir.clone());
        let key = "live-phase3";

        let parse_id = |content: &str| -> u32 {
            content
                .split_whitespace()
                .find_map(|t| t.strip_prefix("id="))
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or_else(|| panic!("no window id in tool output: {content}"))
        };

        let out = ComputerLaunchTool.call(json!({"app": "xcalc"}), &ctx).await;
        assert!(
            !out.is_error,
            "computer_launch xcalc on {display} failed: {}",
            out.content
        );
        let win_id = parse_id(&out.content);
        println!("live phase3: launched xcalc window id={win_id}");

        let mark = classify_window_call(COMPUTER_FOCUS, key, &json!({"window_id": win_id}));
        println!("live phase3: focus mark {mark:?}");
        let out = ComputerFocusTool
            .call(json!({"window_id": win_id}), &ctx)
            .await;
        assert!(!out.is_error, "computer_focus failed: {}", out.content);
        assert!(out.content.contains("focused"), "{}", out.content);

        let out = ComputerWindowsTool.call(json!({}), &ctx).await;
        assert!(!out.is_error, "computer_windows failed: {}", out.content);
        let line = out
            .content
            .lines()
            .find(|l| l.contains(&format!("id={win_id} ")))
            .unwrap_or_else(|| panic!("window {win_id} missing from list: {}", out.content));
        assert!(
            line.contains("focused"),
            "launched app must be focused: {line}"
        );

        classify_computer_call(COMPUTER_TYPE, key, None);
        let out = ComputerTypeTool
            .call(json!({"text": "2+3", "window_id": win_id}), &ctx)
            .await;
        assert!(!out.is_error, "computer_type failed: {}", out.content);
        classify_computer_call(COMPUTER_KEY, key, parse_key_chord("enter").ok().as_ref());
        let out = ComputerKeyTool.call(json!({"key": "enter"}), &ctx).await;
        assert!(!out.is_error, "computer_key enter failed: {}", out.content);

        let out = ComputerScreenshotTool.call(json!({}), &ctx).await;
        assert!(!out.is_error, "computer_screenshot failed: {}", out.content);
        let shot_path = out
            .content
            .lines()
            .find_map(|l| l.strip_prefix("screenshot saved to "))
            .unwrap_or_else(|| panic!("no screenshot path in output: {}", out.content))
            .to_string();
        let img = image::open(&shot_path).expect("demo screenshot decodes");
        println!(
            "live phase3: screenshot {} ({}x{})",
            shot_path,
            img.dimensions().0,
            img.dimensions().1
        );
        // Keep the demo frame as repo evidence (the test is
        // ignored in CI, so this only runs on headed manual
        // demo runs).
        let demo_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/demo/computer-use-phase3");
        std::fs::create_dir_all(&demo_dir).expect("create demo dir");
        let demo_png = demo_dir.join("phase3-calculator-2plus3.png");
        std::fs::copy(&shot_path, &demo_png).expect("copy demo screenshot");
        println!(
            "live phase3: demo screenshot copied to {}",
            demo_png.display()
        );

        let mark = classify_window_call(COMPUTER_CLOSE, key, &json!({"window_id": win_id}));
        assert!(
            mark.unsaved,
            "X11 close must need the unsaved approval: {mark:?}"
        );
        let out = ComputerCloseTool
            .call(json!({"window_id": win_id}), &ctx)
            .await;
        assert!(!out.is_error, "computer_close failed: {}", out.content);
        assert!(out.content.contains("closed window"), "{}", out.content);

        let out = ComputerWindowsTool.call(json!({}), &ctx).await;
        assert!(
            !out.is_error,
            "computer_windows after close failed: {}",
            out.content
        );
        assert!(
            !out.content.contains(&format!("id={win_id} ")),
            "window {win_id} must be gone after close: {}",
            out.content
        );
        println!("live phase3: closed window id={win_id}, list confirms it is gone");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    // floor-guard: headed live test, needs a real X server via DISPLAY; CI covers the tools through the fake backend
    #[ignore = "headed: needs DISPLAY with a real X server"]
    async fn live_screenshot_is_valid_png_of_reported_size() {
        let display = headed_display();
        let dir = tmpdir("live-shot");
        let mut s = ComputerSession::new(
            "live-shot".to_string(),
            dir.clone(),
            default_backend(),
            default_input_backend(),
        );
        let (path, size, w, h) = s
            .screenshot(ScreenshotTarget::FullScreen { monitor: None })
            .unwrap_or_else(|e| panic!("live screenshot on {display} failed: {e}"));
        assert!(size > 0, "screenshot file must not be empty");
        assert!(
            path.exists(),
            "screenshot file must exist: {}",
            path.display()
        );
        let img = image::open(&path).expect("saved file must decode as an image");
        assert_eq!(
            img.dimensions(),
            (w, h),
            "decoded PNG dimensions must match the reported size"
        );
        let mons = s
            .backend
            .monitors()
            .expect("list monitors on a headed display");
        assert!(!mons.is_empty(), "at least one monitor on {display}");
        println!(
            "live screenshot: {display} {}x{} -> {} ({} bytes)",
            w,
            h,
            path.display(),
            size
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    // floor-guard: headed live test, needs a real window manager via DISPLAY; CI covers the tools through the fake backend
    #[ignore = "headed: needs DISPLAY with a real window manager"]
    async fn live_windows_contain_focused_window() {
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let display = headed_display();
        let dir = tmpdir("live-windows");
        // Open a window with a recognisable app; openbox focuses new
        // windows, so it must show up focused in the list. Match on the
        // app, not the title: xcap reads WM_NAME as COMPOUND_TEXT only,
        // so xmessage (STRING-typed WM_NAME) reports an empty title.
        let mut child = Command::new("xmessage")
            .args([
                "-display",
                &display,
                "-center",
                "zen computer-use phase1 probe",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn xmessage (install x11-utils)");
        let s = ComputerSession::new(
            "live-windows".to_string(),
            dir.clone(),
            default_backend(),
            default_input_backend(),
        );
        let start = Instant::now();
        let deadline = Duration::from_secs(30);
        let found = loop {
            match s.list_windows() {
                Ok(wins) => {
                    let probe = wins.iter().find(|w| w.app == "Xmessage");
                    let focused = wins.iter().find(|w| w.focused);
                    if let (Some(p), Some(f)) = (probe, focused) {
                        break Some((p.clone(), f.clone(), wins.len()));
                    }
                }
                Err(e) => {
                    // No window manager yet / enumeration not ready:
                    // keep polling until the deadline.
                    let _ = e;
                }
            }
            if start.elapsed() >= deadline {
                break None;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        let (probe, focused, count) = found.unwrap_or_else(|| {
            panic!(
                "no focused probe window appeared within {}ms on {display}",
                start.elapsed().as_millis()
            )
        });
        assert_eq!(probe.app, "Xmessage");
        assert_eq!(
            focused.id, probe.id,
            "the focused window must be the probe window just opened"
        );
        println!(
            "live windows: {count} windows on {display}, probe id={} focused id={} ({}ms)",
            probe.id,
            focused.id,
            start.elapsed().as_millis()
        );
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Phase 2 acceptance (plan Phase 2): scripted sequence on a
    /// headed machine — open a terminal running `cat > file`,
    /// click into it, type a known string, screenshot, and read
    /// the text back from the file. Deterministic, no network.
    #[cfg(unix)]
    #[tokio::test]
    // floor-guard: headed live test, drives a real terminal via DISPLAY; CI covers input through the fake backend
    #[ignore = "headed: needs DISPLAY with a real window manager"]
    async fn live_input_types_into_terminal_and_reads_back() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let display = headed_display();
        let dir = tmpdir("live-input-type");
        let out_file = dir.join("typed.txt");
        let script = dir.join("cat-to-file.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\ncat > {}\n", out_file.display()),
        )
        .expect("write cat script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod cat script");
        let mut child = Command::new("xfce4-terminal")
            .args(["--display", &display, "-e"])
            .arg(&script)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn xfce4-terminal");

        let mut s = ComputerSession::new(
            "live-input-type".to_string(),
            dir.clone(),
            default_backend(),
            default_input_backend(),
        );

        // Poll for the terminal window (condition wait with a
        // deadline, elapsed reported on timeout — #622 rules).
        let start = Instant::now();
        let win = loop {
            if let Ok(wins) = s.list_windows()
                && let Some(w) = wins
                    .iter()
                    .find(|w| w.app.to_lowercase().contains("terminal"))
            {
                break w.clone();
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "no terminal window appeared within {}ms on {display}",
                start.elapsed().as_millis()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        };

        let cx = win.x + (win.width / 2) as i32;
        let cy = win.y + (win.height / 2) as i32;
        s.click(cx, cy, MouseButton::Left, 1)
            .unwrap_or_else(|e| panic!("live click into terminal failed: {e}"));
        s.type_text("zen phase2 probe", Some(win.id))
            .unwrap_or_else(|e| panic!("live type failed: {e}"));
        s.press_key(&parse_key_chord("enter").unwrap())
            .unwrap_or_else(|e| panic!("live enter failed: {e}"));

        // cat writes the line as soon as Enter lands; poll the
        // file instead of sleeping a fixed time.
        let start = Instant::now();
        let content = loop {
            if let Ok(c) = std::fs::read_to_string(&out_file)
                && c == "zen phase2 probe\n"
            {
                break c;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "typed text did not reach {} within {}ms (got {:?})",
                out_file.display(),
                start.elapsed().as_millis(),
                std::fs::read_to_string(&out_file).ok()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        assert_eq!(content, "zen phase2 probe\n");

        let (path, size, w, h) = s
            .screenshot(ScreenshotTarget::FullScreen { monitor: None })
            .unwrap_or_else(|e| panic!("live screenshot after typing failed: {e}"));
        assert!(size > 0 && path.exists());
        let img = image::open(&path).expect("decode live screenshot");
        assert_eq!(img.dimensions(), (w, h));
        let demo_dir = PathBuf::from("/tmp/phase2-demo");
        let _ = std::fs::create_dir_all(&demo_dir);
        let _ = std::fs::copy(&path, demo_dir.join("live-type.png"));

        s.press_key(&parse_key_chord("ctrl+c").unwrap())
            .unwrap_or_else(|e| panic!("live ctrl+c failed: {e}"));
        println!(
            "live input: typed into terminal window id={} on {display}, read back {content:?}",
            win.id
        );
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Tool-trait proof (brief: demo through the Tool trait): the
    /// terminal flow driven exactly as the agent loop drives it —
    /// `Tool::call` with JSON args for windows, click, type, key,
    /// and screenshot.
    #[cfg(unix)]
    #[tokio::test]
    // floor-guard: headed live test, drives real tools via DISPLAY; CI covers input through the fake backend
    #[ignore = "headed: needs DISPLAY with a real window manager"]
    async fn live_tools_type_into_terminal_via_tool_trait() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let display = headed_display();
        let dir = tmpdir("live-tools-type");
        let out_file = dir.join("typed.txt");
        let script = dir.join("cat-to-file.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\ncat > {}\n", out_file.display()),
        )
        .expect("write cat script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod cat script");
        let mut child = Command::new("xfce4-terminal")
            .args(["--display", &display, "-e"])
            .arg(&script)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn xfce4-terminal");

        let mut ctx = ToolContext::new(dir.clone(), "live-tools-type");
        ctx.session_dir = Some(dir.clone());

        // Poll computer_windows until the terminal appears; parse
        // its id and geometry out of the tool output.
        let start = Instant::now();
        let (win_id, cx, cy) = loop {
            let out = ComputerWindowsTool.call(json!({}), &ctx).await;
            assert!(!out.is_error, "computer_windows failed: {}", out.content);
            let found = out
                .content
                .lines()
                .find(|l| l.to_lowercase().contains("terminal"))
                .and_then(|line| {
                    let toks: Vec<&str> = line.split_whitespace().collect();
                    let mut id = None;
                    let mut geom = None;
                    let mut pos = None;
                    for (i, t) in toks.iter().enumerate() {
                        if let Some(v) = t.strip_prefix("id=") {
                            id = v.parse::<u32>().ok();
                        }
                        if t.contains('x') && toks.get(i + 1) == Some(&"at") {
                            let mut wh = t.split('x');
                            let w = wh.next()?.parse::<i32>().ok()?;
                            let h = wh.next()?.parse::<i32>().ok()?;
                            geom = Some((w, h));
                            let mut xy = toks.get(i + 2)?.split(',');
                            pos = Some((
                                xy.next()?.parse::<i32>().ok()?,
                                xy.next()?.parse::<i32>().ok()?,
                            ));
                        }
                    }
                    match (id, geom, pos) {
                        (Some(id), Some((w, h)), Some((x, y))) => Some((id, x + w / 2, y + h / 2)),
                        _ => None,
                    }
                });
            if let Some(v) = found {
                break v;
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "no terminal window in computer_windows output within {}ms: {}",
                start.elapsed().as_millis(),
                out.content
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        };

        let out = ComputerClickTool
            .call(json!({"x": cx, "y": cy}), &ctx)
            .await;
        assert!(!out.is_error, "computer_click failed: {}", out.content);
        assert!(out.content.contains("clicked left x1"), "{}", out.content);

        let out = ComputerTypeTool
            .call(
                json!({"text": "zen phase2 tool probe", "window_id": win_id}),
                &ctx,
            )
            .await;
        assert!(!out.is_error, "computer_type failed: {}", out.content);
        assert!(
            out.content.contains("typed 21 characters"),
            "{}",
            out.content
        );
        assert!(
            !out.content.contains("zen phase2 tool probe"),
            "type report must not echo text: {}",
            out.content
        );

        let out = ComputerKeyTool.call(json!({"key": "enter"}), &ctx).await;
        assert!(!out.is_error, "computer_key failed: {}", out.content);

        let start = Instant::now();
        let content = loop {
            if let Ok(c) = std::fs::read_to_string(&out_file)
                && c == "zen phase2 tool probe\n"
            {
                break c;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "typed text did not reach the file within {}ms",
                start.elapsed().as_millis()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        assert_eq!(content, "zen phase2 tool probe\n");

        let out = ComputerScreenshotTool.call(json!({}), &ctx).await;
        assert!(!out.is_error, "computer_screenshot failed: {}", out.content);
        let path = out
            .content
            .lines()
            .next()
            .and_then(|l| l.strip_prefix("screenshot saved to "))
            .map(PathBuf::from)
            .expect("screenshot path in tool output");
        assert!(path.exists());
        let demo_dir = PathBuf::from("/tmp/phase2-demo");
        let _ = std::fs::create_dir_all(&demo_dir);
        let _ = std::fs::copy(&path, demo_dir.join("live-tools-type.png"));

        let out = ComputerKeyTool.call(json!({"key": "ctrl+c"}), &ctx).await;
        assert!(!out.is_error, "computer_key ctrl+c failed: {}", out.content);
        println!(
            "live tools: typed via Tool trait into terminal window id={win_id} on {display}, read back {content:?}"
        );
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Click proof: the xmessage "okay" button closes the window,
    /// so a landed click is observable in the window list — an
    /// effect check, never a cross-process pointer query (Phase 0
    /// consequence).
    #[tokio::test]
    // floor-guard: headed live test, clicks a real window via DISPLAY; CI covers input through the fake backend
    #[ignore = "headed: needs DISPLAY with a real window manager"]
    async fn live_input_click_closes_xmessage() {
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let display = headed_display();
        let dir = tmpdir("live-input-click");
        let mut child = Command::new("xmessage")
            .args(["-display", &display, "-center", "zen phase2 click probe"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn xmessage");

        let mut s = ComputerSession::new(
            "live-input-click".to_string(),
            dir.clone(),
            default_backend(),
            default_input_backend(),
        );

        let start = Instant::now();
        let win = loop {
            if let Ok(wins) = s.list_windows()
                && let Some(w) = wins.iter().find(|w| w.app == "Xmessage")
            {
                break w.clone();
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "no xmessage window appeared within {}ms on {display}",
                start.elapsed().as_millis()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        };

        // The xmessage "okay" button sits at the window's
        // bottom-left (Phase 1 demo geometry: 296x68 window, button
        // centre ~27px from the left edge, ~17px above the bottom).
        let bx = win.x + 27;
        let by = win.y + win.height as i32 - 17;
        s.click(bx, by, MouseButton::Left, 1)
            .unwrap_or_else(|e| panic!("live click on okay failed: {e}"));

        let start = Instant::now();
        loop {
            let gone = s
                .list_windows()
                .map(|wins| wins.iter().all(|w| w.id != win.id))
                .unwrap_or(false);
            if gone {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "xmessage window id={} still open {}ms after clicking ({bx}, {by}) on window {}x{} at {},{}",
                win.id,
                start.elapsed().as_millis(),
                win.width,
                win.height,
                win.x,
                win.y
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let (path, size, _, _) = s
            .screenshot(ScreenshotTarget::FullScreen { monitor: None })
            .unwrap_or_else(|e| panic!("live screenshot after click failed: {e}"));
        assert!(size > 0 && path.exists());
        let demo_dir = PathBuf::from("/tmp/phase2-demo");
        let _ = std::fs::create_dir_all(&demo_dir);
        let _ = std::fs::copy(&path, demo_dir.join("live-click.png"));
        println!(
            "live input: click at ({bx}, {by}) closed xmessage id={} on {display}",
            win.id
        );
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    // floor-guard: headed live test, moves the real pointer via DISPLAY; CI covers input through the fake backend
    #[ignore = "headed: needs DISPLAY with a real X server"]
    async fn live_input_pointer_location_reads_back() {
        let display = headed_display();
        let dir = tmpdir("live-input-pointer");
        let mut s = ComputerSession::new(
            "live-input-pointer".to_string(),
            dir.clone(),
            default_backend(),
            default_input_backend(),
        );
        s.move_pointer(100, 100)
            .unwrap_or_else(|e| panic!("live move on {display} failed: {e}"));
        assert_eq!(
            s.input
                .pointer_location()
                .unwrap_or_else(|e| panic!("live location on {display} failed: {e}")),
            (100, 100),
            "pointer read-back on {display}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Q6 (Leader PR #647, decision 6): measure whether the Linux
    /// Landlock/seccomp sandbox allows the X11 socket, XTest and
    /// MIT-SHM the backends need. The desktop session itself runs
    /// in-process, outside the child-process sandbox — this test
    /// measures the counterfactual (a sandboxed child) so the phase
    /// PR can state the security consequence with evidence.
    ///
    /// Measured 2026-12-01 (Xvfb + openbox, Landlock ABI 7): the
    /// sandboxed child REACHES the X server. Two reasons, either
    /// sufficient: the X server listens on the abstract socket
    /// `@/tmp/.X11-unix/X98`, which Landlock (filesystem rules)
    /// cannot govern, and the WorkspaceWrite grant set includes
    /// `/tmp`, covering the filesystem socket too. Consequence:
    /// the sandbox does not isolate the desktop from sandboxed
    /// children — a sandboxed shell command can observe and drive
    /// the same desktop, bypassing the computer tools' permission
    /// gates. Phase 2 must not assume otherwise. If this test
    /// starts failing, the sandbox changed: re-measure Q6 and
    /// update the phase PR note.
    #[tokio::test]
    // floor-guard: headed live test, measures the sandbox against a real X server via DISPLAY; cannot run headless in CI
    #[ignore = "headed: needs DISPLAY; measures the sandbox (Q6)"]
    #[cfg(target_os = "linux")]
    async fn live_sandbox_does_not_block_x11_socket() {
        use crate::sandbox::{SandboxConfig, apply_to_command};
        use zen_core::SandboxMode;

        let display = headed_display();
        let dir = tmpdir("sandbox-x11");

        async fn run_xprop(display: &str, sandbox: Option<&SandboxConfig>) -> (bool, String) {
            let mut cmd = tokio::process::Command::new("xprop");
            cmd.args(["-root", "-display", display])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped());
            if let Some(cfg) = sandbox {
                apply_to_command(&mut cmd, cfg).expect("apply the sandbox to the probe child");
            }
            let out = cmd.output().await.expect("spawn xprop (install x11-utils)");
            (
                out.status.success(),
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            )
        }

        // Control: without the sandbox the display opens.
        let (ok, err) = run_xprop(&display, None).await;
        assert!(
            ok,
            "control xprop failed without a sandbox on {display}: {err} — \
             the X server itself is not reachable, so the measurement is void"
        );
        // Sandboxed: measured 2026-12-01, the child still reaches
        // the display (abstract socket + /tmp grant; see the test
        // doc comment). Assert the measured behavior so a future
        // sandbox change trips this test and forces a Q6
        // re-measurement instead of silently changing the record.
        let cfg = SandboxConfig::new(
            SandboxMode::WorkspaceWrite,
            dir.clone(),
            vec![],
            dir.clone(),
        );
        let (ok, err) = run_xprop(&display, Some(&cfg)).await;
        assert!(
            ok,
            "sandboxed xprop no longer reaches the X server on {display} ({err}) — \
             the sandbox now blocks X11: re-measure Q6 and update the phase PR note"
        );
        println!(
            "sandbox Q6: unsandboxed xprop OK; sandboxed xprop also reached \
             the X server (sandbox does not block X11)"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
