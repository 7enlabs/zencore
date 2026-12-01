//! Computer-use, Chặng 2 Phase 1 — observe-only desktop tools
//! (plan `docs/plans/PLAN-computer-use-ch2.md` § Phase 1, decision note
//! `docs/plans/DECISION-computer-use-phase0.md`).
//!
//! Two read-only tools backed by xcap 0.9.11 (screen/window capture)
//! behind one `ScreenBackend` trait, so the backend can be swapped per
//! OS without touching the tools. Tests use a fake backend that returns
//! canned screens/windows; live tests are `#[ignore]`-gated and run on a
//! headed machine (Xvfb + a real window manager on the dev box).
//!
//! Decisions recorded here (Leader, PR #647 body):
//! - Linux-first. The real backend is compiled out on musl builds
//!   (`target_env = "musl"`): xcap's system libraries (X11/Wayland dev
//!   libs) have no musl builds, so the CI musl jobs would fail to link.
//!   On those builds every call fails with a clear "not available"
//!   message instead of breaking the build.
//! - Downscale default (Q8): the long edge of a captured image is
//!   capped at 1280 px (Lanczos3). Region capture is the zoom mechanism
//!   for small text; a full 1920x1080 frame costs ~56% fewer pixels at
//!   1280x720 while staying readable.
//! - Sandbox (Q6): the desktop session runs in the agent process,
//!   outside the child-process sandbox. The sandbox (Landlock/seccomp,
//!   `sandbox.rs`) is applied only to children spawned through
//!   `apply_to_command` (Bash tool, background jobs); in-process tools
//!   are never sandboxed — the same accepted gap as the in-process file
//!   tools. Measured: a sandboxed child cannot open the X11 display at
//!   all (see `live_sandbox_blocks_x11_socket`), so a future
//!   out-of-process helper would need an explicit `/tmp/.X11-unix`
//!   exception. Until then the permission layer is the only control:
//!   Plan blocks both tools, AskAll asks, and (from Phase 2) every
//!   mutating call always asks.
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

pub fn is_computer_tool(name: &str) -> bool {
    matches!(name, COMPUTER_SCREENSHOT | COMPUTER_WINDOWS)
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

/// One desktop session, mirroring `BrowserSession`: one session per
/// agent run, lazy start (the backend needs no process — xcap is a
/// library), artifacts written under the session work dir.
pub struct ComputerSession {
    work_dir: PathBuf,
    shot_count: u32,
    backend: Arc<dyn ScreenBackend>,
    session_key: String,
    /// Last screenshot (path, width, height). Phase 2 reads this to bind
    /// input coordinates to the screenshot they refer to.
    last_shot: Option<(PathBuf, u32, u32)>,
}

impl ComputerSession {
    pub fn new(session_key: String, work_dir: PathBuf, backend: Arc<dyn ScreenBackend>) -> Self {
        Self {
            work_dir,
            shot_count: 0,
            backend,
            session_key,
            last_shot: None,
        }
    }

    pub fn session_key(&self) -> &str {
        &self.session_key
    }

    pub fn last_shot(&self) -> Option<&(PathBuf, u32, u32)> {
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
        self.last_shot = Some((path.clone(), width, height));
        Ok((path, bytes.len() as u64, width, height))
    }

    pub fn list_windows(&self) -> Result<Vec<WindowInfo>, String> {
        self.backend.windows()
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
    let session = ComputerSession::new(key.clone(), work_dir, default_backend());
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
    }

    impl FakeScreenBackend {
        fn new(image: RgbaImage, windows: Vec<WindowInfo>) -> Self {
            Self {
                image,
                windows,
                monitors: canned_monitors(),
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
            Ok(self.windows.clone())
        }
    }

    fn fake_session(name: &str) -> (ComputerSession, PathBuf) {
        fake_session_with(FakeScreenBackend::default(), name)
    }

    fn fake_session_with(backend: FakeScreenBackend, name: &str) -> (ComputerSession, PathBuf) {
        let dir = tmpdir(name);
        let s = ComputerSession::new(format!("fake-{name}"), dir.clone(), Arc::new(backend));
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
        assert_eq!(
            s.last_shot(),
            Some(&(path2.clone(), 1, 1)),
            "last_shot records the newest screenshot for Phase 2"
        );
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
        let mut s =
            ComputerSession::new("primary-pick".to_string(), dir.clone(), Arc::new(backend));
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
    }

    // ------------------------------------------------------------------
    // Headed live tests. `#[ignore]`-gated: CI never runs them; run
    // manually on a headed machine with DISPLAY set, e.g.
    //   Xvfb :99 -screen 0 1280x800x24 & openbox &
    //   DISPLAY=:99 cargo test -p zen-tools --lib computer -- --ignored --nocapture
    // openbox (not xfwm4): xfwm4 does not publish
    // _NET_CLIENT_LIST_STACKING here, so xcap finds no windows under it.
    // ------------------------------------------------------------------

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
    // floor-guard: headed live test, needs a real X server via DISPLAY; CI covers the tools through the fake backend
    #[ignore = "headed: needs DISPLAY with a real X server"]
    async fn live_screenshot_is_valid_png_of_reported_size() {
        let display = headed_display();
        let dir = tmpdir("live-shot");
        let mut s = ComputerSession::new("live-shot".to_string(), dir.clone(), default_backend());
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
        let s = ComputerSession::new("live-windows".to_string(), dir.clone(), default_backend());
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
