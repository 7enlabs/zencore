use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use zen_core::LspDiagnostic;
use zen_core::lock_recovery::lock_or_recover;

const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(30);

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Default cap for waiting on `publishDiagnostics` after an edit.
/// This is a CAP, not a fixed wait: the wait resolves as soon as the
/// server's batches settle (see `DIAGNOSTICS_DEBOUNCE`), and only runs
/// the full cap when the server stays silent (a reference agent's
/// `waitForDiagnostics` wraps its debounce in `withTimeout(..., 3000)`).
const DIAGNOSTICS_TIMEOUT: Duration = Duration::from_secs(3);

/// Quiet period after the last diagnostics batch before the wait
/// resolves (a reference agent's `DIAGNOSTICS_DEBOUNCE_MS = 150`).
const DIAGNOSTICS_DEBOUNCE: Duration = Duration::from_millis(150);

/// Maximum body size of one LSP frame.
///
/// `read_frame` allocates the body up front from the server-declared
/// `Content-Length`, so without a cap a misbehaving or compromised
/// server can abort the process by forcing a huge allocation
/// (issue #277). 10 MiB is generous: realistic messages are kilobytes,
/// the largest (a big `workspace/symbol` result or a full diagnostic
/// set) are low megabytes.
pub(crate) const MAX_FRAME_BYTES: usize = 10 * 1024 * 1024;

/// Maximum total size of one LSP frame's headers.
///
/// `read_frame` used to read header lines with no limit, so a
/// misbehaving or compromised server could force an unbounded
/// allocation with one huge header line, or keep the reader looping
/// forever on endless short lines, before the body cap ever applied
/// (issue #385). 8 KiB is generous: real frames carry one or two
/// short headers (`Content-Length`, maybe `Content-Type`), totalling
/// well under 200 bytes.
pub(crate) const MAX_HEADER_BYTES: usize = 8 * 1024;

/// Maximum number of header lines in one LSP frame (issue #385).
/// Stops a server from stalling the reader with endless short
/// header lines that stay under the total-byte cap.
pub(crate) const MAX_HEADER_LINES: usize = 32;

/// Maximum consecutive dead-server failures for one language/project
/// before the manager stops respawning that server for
/// `RESPAWN_COOLDOWN` (#387): a server binary that crashes on every
/// start must not be respawned in a tight loop by repeated calls.
const MAX_CONSECUTIVE_DEAD_SERVERS: u32 = 3;

/// Cooldown after `MAX_CONSECUTIVE_DEAD_SERVERS` consecutive
/// dead-server failures before a fresh server is attempted again
/// (#387). A successful LSP call resets the counter.
const RESPAWN_COOLDOWN: Duration = Duration::from_secs(30);

type Pending = Arc<Mutex<HashMap<u64, tokio::sync::oneshot::Sender<Value>>>>;

/// Latest diagnostics per file URI, as published by the server.
type DiagnosticsMap = Arc<Mutex<HashMap<String, Vec<LspDiagnostic>>>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LspLanguage {
    Rust,
    Python,
    TypeScript,
}

pub struct LspServerSpec {
    pub command: String,
    pub args: Vec<String>,
    pub install_hint: &'static str,

    pub markers: &'static [&'static str],
}

pub fn detect_language(path: &Path) -> Option<LspLanguage> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())?;
    match ext.as_str() {
        "rs" => Some(LspLanguage::Rust),
        "py" => Some(LspLanguage::Python),
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => Some(LspLanguage::TypeScript),
        _ => None,
    }
}

pub fn server_spec(lang: LspLanguage) -> LspServerSpec {
    match lang {
        LspLanguage::Rust => LspServerSpec {
            command: "rust-analyzer".to_string(),
            args: Vec::new(),
            install_hint: "rustup component add rust-analyzer",
            markers: &["Cargo.toml"],
        },
        LspLanguage::Python => LspServerSpec {
            command: "pyright-langserver".to_string(),
            args: vec!["--stdio".to_string()],
            install_hint: "npm install -g pyright",
            markers: &["pyproject.toml", "setup.py", "setup.cfg"],
        },
        LspLanguage::TypeScript => LspServerSpec {
            command: "typescript-language-server".to_string(),
            args: vec!["--stdio".to_string()],
            install_hint: "npm install -g typescript-language-server",
            markers: &["tsconfig.json", "package.json"],
        },
    }
}

fn language_id_for(path: &Path, lang: LspLanguage) -> &'static str {
    match lang {
        LspLanguage::Rust => "rust",
        LspLanguage::Python => "python",
        LspLanguage::TypeScript => {
            match path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .as_deref()
            {
                Some("ts") | Some("tsx") => "typescript",
                _ => "javascript",
            }
        }
    }
}

pub fn find_project_root(file: &Path, lang: LspLanguage) -> PathBuf {
    let spec = server_spec(lang);
    let start = file.parent().map(Path::to_path_buf);
    let mut dir = start.clone();
    while let Some(d) = dir {
        if spec.markers.iter().any(|m| d.join(m).is_file()) {
            return d;
        }
        dir = d.parent().map(Path::to_path_buf);
    }
    start.unwrap_or_else(|| PathBuf::from("."))
}

pub fn find_binary(name: &str) -> Option<PathBuf> {
    let direct = PathBuf::from(name);
    if direct.is_absolute() {
        return direct.is_file().then_some(direct);
    }
    #[cfg(windows)]
    let candidates: Vec<String> = {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".exe") || lower.ends_with(".cmd") || lower.ends_with(".bat") {
            vec![name.to_string()]
        } else {
            vec![
                format!("{name}.exe"),
                format!("{name}.cmd"),
                format!("{name}.bat"),
                name.to_string(),
            ]
        }
    };
    #[cfg(not(windows))]
    let candidates = [name.to_string()];
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for cand in &candidates {
            let full = dir.join(cand);
            if full.is_file() {
                return Some(full);
            }
        }
    }
    None
}

fn encode_uri_path(s: &str, out: &mut String) {
    for &b in s.as_bytes() {
        let c = b as char;
        if c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.' | '~') {
            out.push(c);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
}

pub fn path_to_uri(path: &Path) -> String {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy().replace('\\', "/");
        let mut out = String::from("file://");
        if !s.starts_with('/') {
            out.push('/');
        }
        encode_uri_path(&s, &mut out);
        out
    }
    #[cfg(not(windows))]
    {
        let mut out = String::from("file://");
        encode_uri_path(&path.to_string_lossy(), &mut out);
        out
    }
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let mut bytes = Vec::with_capacity(rest.len());
    let mut it = rest.as_bytes().iter();
    while let Some(&b) = it.next() {
        if b == b'%' {
            let h = hex_val(*it.next()?)?;
            let l = hex_val(*it.next()?)?;
            bytes.push((h << 4) | l);
        } else {
            bytes.push(b);
        }
    }
    let s = String::from_utf8(bytes).ok()?;
    #[cfg(windows)]
    {
        // Only strip the leading slash for drive-letter URIs
        // (file:///C:/x.rs -> C:\x.rs). A drive-less URI such as
        // file:///nonexistent/b.py is a rooted path: stripping the slash
        // would silently turn it into a relative path.
        let b = s.as_bytes();
        let is_drive = b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':';
        let stripped = if is_drive { &s[1..] } else { &s[..] };
        Some(PathBuf::from(stripped.replace('/', "\\")))
    }
    #[cfg(not(windows))]
    {
        Some(PathBuf::from(s))
    }
}

pub(crate) fn col_to_utf16(line: &str, col1: usize) -> u32 {
    let mut units: u32 = 0;
    for (i, c) in line.chars().enumerate() {
        if i + 1 >= col1 {
            break;
        }
        units += c.len_utf16() as u32;
    }
    units
}

pub(crate) fn utf16_to_col(line: &str, utf16: u32) -> usize {
    let mut units: u32 = 0;
    let mut col: usize = 1;
    for c in line.chars() {
        if units >= utf16 {
            break;
        }
        units += c.len_utf16() as u32;
        col += 1;
    }
    col
}

pub(crate) async fn write_frame<W>(w: &mut W, msg: &Value) -> anyhow::Result<()>
where
    W: AsyncWriteExt + Unpin,
{
    let body = serde_json::to_vec(msg)?;
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    w.write_all(header.as_bytes()).await?;
    w.write_all(&body).await?;
    w.flush().await?;
    Ok(())
}

pub(crate) async fn read_frame<R>(r: &mut R) -> anyhow::Result<Value>
where
    R: AsyncBufReadExt + Unpin,
{
    let mut content_length: Option<usize> = None;
    let mut header_bytes = 0usize;
    let mut header_lines = 0usize;
    loop {
        header_lines += 1;
        if header_lines > MAX_HEADER_LINES {
            anyhow::bail!("LSP frame has more than {MAX_HEADER_LINES} header lines");
        }
        let mut line = String::new();
        // Read through `take` so one huge header line cannot grow
        // `line` without bound: the read stops at the remaining
        // header budget, and a line cut short by the cap is rejected
        // below instead of being buffered in full (#385).
        let n = r
            .take((MAX_HEADER_BYTES - header_bytes) as u64)
            .read_line(&mut line)
            .await?;
        if n == 0 {
            if header_bytes >= MAX_HEADER_BYTES {
                anyhow::bail!("LSP frame headers exceed the {MAX_HEADER_BYTES} byte limit");
            }
            anyhow::bail!("LSP server closed the connection");
        }
        header_bytes += n;
        if !line.ends_with('\n') {
            // No newline: either the line ran past the header cap
            // (`take` stopped mid-line, which always fills the cap
            // exactly) or the stream ended mid-line.
            if header_bytes >= MAX_HEADER_BYTES {
                anyhow::bail!("LSP frame headers exceed the {MAX_HEADER_BYTES} byte limit");
            }
            anyhow::bail!("LSP server closed the connection");
        }
        let line = line.trim();
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = Some(
                v.trim()
                    .parse()
                    .map_err(|_| anyhow::anyhow!("LSP frame has invalid Content-Length"))?,
            );
        }
    }
    let len = content_length.ok_or_else(|| anyhow::anyhow!("LSP frame without Content-Length"))?;
    if len > MAX_FRAME_BYTES {
        anyhow::bail!("LSP frame of {len} bytes exceeds the {MAX_FRAME_BYTES} byte limit");
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await?;
    Ok(serde_json::from_slice(&body)?)
}

fn id_to_u64(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

pub(crate) struct LspClient {
    // Shared with the reader task so it can answer server-to-client
    // requests (issue #386): the reader owns no writer otherwise.
    writer: Arc<tokio::sync::Mutex<tokio::process::ChildStdin>>,
    pending: Pending,
    next_id: AtomicU64,
    child: Mutex<Option<tokio::process::Child>>,

    child_pid: Mutex<Option<u32>>,
    diagnostics: DiagnosticsMap,
    diagnostics_notify: Arc<tokio::sync::Notify>,
    /// Open documents, shared with `LspConnection` (#407): the reader
    /// task parses `publishDiagnostics` against the text the server
    /// was sent, not whatever is on disk when the batch arrives.
    docs: Arc<Mutex<HashMap<PathBuf, OpenDoc>>>,
}

impl LspClient {
    pub(crate) fn spawn(command: &str, args: &[String]) -> anyhow::Result<Arc<Self>> {
        let mut cmd = tokio::process::Command::new(command);
        cmd.args(args);

        // Strip every known provider API key, not just the two defaults:
        // on the provider-routed path the live key (GROQ_API_KEY, ...)
        // would otherwise be inherited by the language server child
        // (issue #523). LspClient has no ResolvedConfig, so there is no
        // configured name to add: None covers the defaults plus the
        // whole registry list.
        for name in zen_core::all_api_key_env_names(None) {
            cmd.env_remove(name);
        }
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::null());
        cmd.kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);

        let mut child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                anyhow::anyhow!("language server '{command}' not found on PATH")
            } else {
                anyhow::anyhow!("failed to spawn '{command}': {e}")
            }
        })?;
        let child_pid = child.id();
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("no stdin pipe"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("no stdout pipe"))?;

        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let reader_pending = pending.clone();
        let writer = Arc::new(tokio::sync::Mutex::new(stdin));
        let reader_writer = writer.clone();
        let diagnostics: DiagnosticsMap = Arc::new(Mutex::new(HashMap::new()));
        let reader_diagnostics = diagnostics.clone();
        let diagnostics_notify = Arc::new(tokio::sync::Notify::new());
        let reader_notify = diagnostics_notify.clone();
        let docs: Arc<Mutex<HashMap<PathBuf, OpenDoc>>> = Arc::new(Mutex::new(HashMap::new()));
        let reader_docs = docs.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            while let Ok(val) = read_frame(&mut reader).await {
                // A JSON-RPC frame is always an object. A non-object
                // means the server is misbehaving: break out instead of
                // looping on it. Without this, a read that returns a
                // default value without consuming input spins here at
                // 100% CPU and starves the runtime (issue #277
                // follow-up).
                if !val.is_object() {
                    break;
                }
                // JSON-RPC routing: a `method` means the frame comes
                // from the server (a request when it also carries an
                // `id`, a notification when it does not); only an `id`
                // with no `method` is a response to one of our
                // requests. The old code checked `id` first, so a
                // server request such as
                // `window/workDoneProgress/create` was delivered to a
                // pending waiter as if it were that request's response
                // - corrupting the caller's result - or dropped
                // silently when no waiter matched, leaving the server
                // request unanswered (issue #386).
                if let Some(method) = val.get("method").and_then(Value::as_str) {
                    if method == "textDocument/publishDiagnostics" {
                        // The server diagnosed the text it was sent
                        // (the opened document), not whatever is on
                        // disk when the batch arrives: parse against
                        // the cached document text when the file is
                        // open (#407). The lookup is by the
                        // notification's own URI, so it cannot pick up
                        // another file's text; an unopened file falls
                        // back to reading from disk, as before.
                        let cached_text = val
                            .get("params")
                            .and_then(|p| p.get("uri"))
                            .and_then(Value::as_str)
                            .and_then(uri_to_path)
                            .and_then(|p| {
                                lock_or_recover(&reader_docs, "docs")
                                    .get(&p)
                                    .map(|doc| doc.text.clone())
                            });
                        if let Some((uri, diags)) =
                            parse_publish_diagnostics_with_text(&val, cached_text.as_deref())
                        {
                            lock_or_recover(&reader_diagnostics, "diagnostics").insert(uri, diags);
                            reader_notify.notify_waiters();
                        }
                    } else if let Some(id) = val.get("id") {
                        // A server-to-client request we do not handle:
                        // answer Method-not-found (-32601) so the server
                        // learns the method is unsupported instead of
                        // hanging on a reply that never comes. The
                        // request `id` is echoed verbatim (it may be a
                        // string, which `id_to_u64` cannot represent).
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {
                                "code": -32601,
                                "message": format!("Method not found: {method}"),
                            },
                        });
                        let mut w = reader_writer.lock().await;
                        if write_frame(&mut *w, &reply).await.is_err() {
                            break;
                        }
                    }
                    // Any other notification (a `method` with no `id`)
                    // needs no reply: ignore it.
                } else if let Some(id) = val.get("id").and_then(id_to_u64) {
                    let tx = lock_or_recover(&reader_pending, "reader_pending").remove(&id);
                    if let Some(tx) = tx {
                        let _ = tx.send(val);
                    }
                }
            }
            // The server closed stdout: drop its diagnostics so a later
            // read never reports errors from a dead server, and wake any
            // waiter so a diagnostics wait ends promptly instead of
            // running to its cap.
            lock_or_recover(&reader_diagnostics, "diagnostics").clear();
            reader_notify.notify_waiters();

            let mut map = lock_or_recover(&reader_pending, "reader_pending");
            for (_, tx) in map.drain() {
                let _ = tx.send(
                    json!({"jsonrpc":"2.0","error":{"code":-32000,"message":"LSP server closed"}}),
                );
            }
        });

        Ok(Arc::new(Self {
            writer,
            pending,
            next_id: AtomicU64::new(1),
            child: Mutex::new(Some(child)),
            child_pid: Mutex::new(child_pid),
            diagnostics,
            diagnostics_notify,
            docs,
        }))
    }

    /// Handle to the open-documents map, shared with the owning
    /// `LspConnection` (#407): the connection populates it in
    /// `ensure_open`, the reader task reads it when parsing
    /// `publishDiagnostics`.
    pub(crate) fn open_docs(&self) -> Arc<Mutex<HashMap<PathBuf, OpenDoc>>> {
        self.docs.clone()
    }

    /// Latest published diagnostics for one file URI (empty when the
    /// server never published for it). A poisoned lock degrades to
    /// empty: diagnostics are best effort.
    pub(crate) fn diagnostics_snapshot(&self, uri: &str) -> Vec<LspDiagnostic> {
        self.diagnostics
            .lock()
            .ok()
            .and_then(|map| map.get(uri).cloned())
            .unwrap_or_default()
    }

    pub(crate) fn diagnostics_notify(&self) -> Arc<tokio::sync::Notify> {
        self.diagnostics_notify.clone()
    }

    /// Cheap liveness probe: the child server process must still be
    /// running. `try_wait` reaps a zombie child, so a dead-but-unreaped
    /// server reads as dead, not alive (same idea as the
    /// `waitpid(WNOHANG)` probe in `Session::is_alive`,
    /// `transport.rs` #375; here the client owns the tokio `Child`
    /// handle, so `try_wait` does the reaping directly). A missing
    /// child handle (already killed) is dead, and a wait error is
    /// treated as dead: a server that cannot even be waited on is not
    /// one to keep serving.
    pub(crate) fn is_alive(&self) -> bool {
        let Ok(mut guard) = self.child.lock() else {
            return false;
        };
        match guard.as_mut() {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            None => false,
        }
    }

    pub(crate) async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> anyhow::Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let msg = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        let (tx, rx) = tokio::sync::oneshot::channel();
        lock_or_recover(&self.pending, "pending").insert(id, tx);
        {
            let mut w = self.writer.lock().await;
            if let Err(e) = write_frame(&mut *w, &msg).await {
                lock_or_recover(&self.pending, "pending").remove(&id);
                return Err(anyhow::anyhow!("write to LSP server failed: {e}"));
            }
        }
        let val = match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(v)) => v,
            Ok(Err(_)) => return Err(anyhow::anyhow!("LSP server dropped the response")),
            Err(_) => {
                lock_or_recover(&self.pending, "pending").remove(&id);
                return Err(anyhow::anyhow!(
                    "LSP request '{method}' timed out after {}s",
                    timeout.as_secs()
                ));
            }
        };
        if let Some(err) = val.get("error") {
            return Err(anyhow::anyhow!("LSP error: {err}"));
        }
        Ok(val.get("result").cloned().unwrap_or(Value::Null))
    }

    pub(crate) async fn notify(&self, method: &str, params: Value) -> anyhow::Result<()> {
        let msg = json!({"jsonrpc":"2.0","method":method,"params":params});
        let mut w = self.writer.lock().await;
        write_frame(&mut *w, &msg)
            .await
            .map_err(|e| anyhow::anyhow!("LSP notify '{method}' failed: {e}"))
    }

    pub(crate) async fn initialize(&self, root: &Path) -> anyhow::Result<()> {
        let params = json!({
            "processId": std::process::id(),
            "rootUri": path_to_uri(root),
            "capabilities": {
                "textDocument": {
                    "synchronization": {"dynamicRegistration": false},
                    "definition": {"dynamicRegistration": false, "linkSupport": true},
                    "hover": {"dynamicRegistration": false, "contentFormat": ["markdown", "plaintext"]},
                    "references": {"dynamicRegistration": false},
                }
            },
        });
        self.request("initialize", params, INITIALIZE_TIMEOUT)
            .await
            .map_err(|e| anyhow::anyhow!("LSP initialize failed: {e}"))?;
        self.notify("initialized", json!({}))
            .await
            .map_err(|e| anyhow::anyhow!("LSP initialized notification failed: {e}"))?;
        Ok(())
    }

    /// PID of the child server process, if it has not been killed yet
    /// (#409): lets tests observe the child in /proc directly.
    #[cfg(all(test, unix))]
    pub(crate) fn child_pid(&self) -> Option<u32> {
        self.child_pid.lock().ok().and_then(|g| *g)
    }

    /// Kill the child server process (and its process group). Called
    /// when the manager evicts a dead connection (#387) so no orphan
    /// survives the cache removal.
    pub(crate) async fn kill(&self) {
        let pid = self.child_pid.lock().ok().and_then(|mut g| g.take());
        // Take the child out of the mutex first: the guard must not
        // be held across the wait() await below.
        let child = match self.child.lock() {
            Ok(mut guard) => guard.take(),
            Err(_) => None,
        };
        if let Some(mut child) = child {
            let _ = child.start_kill();
            kill_process_group(pid);
            // Reap the child (#409): without wait() the killed server
            // stays a zombie (defunct) until this process exits, and
            // repeated restarts accumulate zombies. Dropping the
            // handle would hand the child to tokio's background
            // orphan queue instead, which only reaps while the
            // runtime's signal driver runs - kill must reap it
            // itself before returning.
            let _ = child.wait().await;
        } else {
            kill_process_group(pid);
        }
    }
}

fn kill_process_group(pid: Option<u32>) {
    let Some(pid) = pid else { return };
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("kill")
            .args(["-KILL", "--", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

pub(crate) struct OpenDoc {
    version: i32,
    mtime: SystemTime,
    text: String,
}

pub(crate) struct LspConnection {
    client: Arc<LspClient>,
    language: LspLanguage,
    /// Open documents, shared with the `LspClient` reader task (#407)
    /// so diagnostics are parsed against the opened text.
    docs: Arc<Mutex<HashMap<PathBuf, OpenDoc>>>,
}

impl LspConnection {
    pub(crate) async fn start(
        lang: LspLanguage,
        command: &str,
        args: &[String],
        root: &Path,
    ) -> anyhow::Result<Arc<Self>> {
        let client = LspClient::spawn(command, args)?;
        let docs = client.open_docs();
        client.initialize(root).await?;
        Ok(Arc::new(Self {
            client,
            language: lang,
            docs,
        }))
    }

    /// Snapshot of the opened documents' text, keyed by path (#407):
    /// locations a server returns can point at any opened file, so the
    /// parse step looks each location's path up in this map instead of
    /// re-reading the file from disk for every location.
    pub(crate) fn cached_texts(&self) -> HashMap<PathBuf, String> {
        lock_or_recover(&self.docs, "docs")
            .iter()
            .map(|(path, doc)| (path.clone(), doc.text.clone()))
            .collect()
    }

    /// Cheap liveness probe for the child server process (#387).
    pub(crate) fn is_alive(&self) -> bool {
        self.client.is_alive()
    }

    /// Kill the child server process (and its process group). Used
    /// when the manager evicts this connection (#387).
    pub(crate) async fn kill(&self) {
        self.client.kill().await;
    }

    /// PID of the child server process, if it has not been killed yet
    /// (#409): lets tests observe the child in /proc directly.
    #[cfg(all(test, unix))]
    pub(crate) fn child_pid(&self) -> Option<u32> {
        self.client.child_pid()
    }

    async fn ensure_open(&self, path: &Path) -> anyhow::Result<String> {
        let mtime = std::fs::metadata(path)
            .and_then(|m| m.modified())
            .map_err(|e| anyhow::anyhow!("cannot stat '{}': {e}", path.display()))?;
        // LSP text is UTF-8 by spec, but a source file on disk need
        // not be: `read_to_string` failed every LSP operation on a
        // file with invalid UTF-8. Decode lossily instead so the
        // operation still runs; the unreadable bytes become U+FFFD
        // in the text sent to the server (#384).
        let bytes = std::fs::read(path)
            .map_err(|e| anyhow::anyhow!("cannot read '{}': {e}", path.display()))?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let uri = path_to_uri(path);
        let lang_id = language_id_for(path, self.language);

        enum Action {
            None,
            Open,
            Change(i32),
        }
        let (action, current) = {
            let mut docs = lock_or_recover(&self.docs, "docs");
            match docs.get_mut(path) {
                // mtime alone cannot prove the content is unchanged:
                // a rewrite can land on the same mtime (coarse
                // filesystem granularity, or a restored mtime), so
                // compare the freshly read text too. Comparing the
                // content we already read is free, and reusing the
                // cache without it would silently serve stale text
                // and never send `didChange` (#383).
                Some(doc) if doc.mtime == mtime && doc.text == text => {
                    (Action::None, doc.text.clone())
                }
                Some(doc) => {
                    doc.version += 1;
                    doc.mtime = mtime;
                    doc.text.clone_from(&text);
                    (Action::Change(doc.version), text.clone())
                }
                None => {
                    docs.insert(
                        path.to_path_buf(),
                        OpenDoc {
                            version: 1,
                            mtime,
                            text: text.clone(),
                        },
                    );
                    (Action::Open, text.clone())
                }
            }
        };
        match action {
            Action::None => {}
            Action::Open => {
                self.client
                    .notify(
                        "textDocument/didOpen",
                        json!({"textDocument": {"uri": uri, "languageId": lang_id, "version": 1, "text": text}}),
                    )
                    .await
                    .map_err(|e| anyhow::anyhow!("textDocument/didOpen failed: {e}"))?;
            }
            Action::Change(version) => {
                self.client
                    .notify(
                        "textDocument/didChange",
                        json!({"textDocument": {"uri": uri, "version": version},
                               "contentChanges": [{"text": text}]}),
                    )
                    .await
                    .map_err(|e| anyhow::anyhow!("textDocument/didChange failed: {e}"))?;
            }
        }
        Ok(current)
    }

    fn position(&self, text: &str, line1: usize, col1: usize) -> anyhow::Result<Value> {
        let line0 = line1
            .checked_sub(1)
            .ok_or_else(|| anyhow::anyhow!("line must be >= 1, got {line1}"))?;
        let line_text = text.lines().nth(line0).ok_or_else(|| {
            anyhow::anyhow!(
                "line {line1} out of range (file has {} lines)",
                text.lines().count()
            )
        })?;
        Ok(json!({"line": line0, "character": col_to_utf16(line_text, col1)}))
    }

    async fn text_document_request(
        &self,
        method: &str,
        path: &Path,
        line1: usize,
        col1: usize,
        extra: Value,
    ) -> anyhow::Result<Value> {
        let text = self.ensure_open(path).await?;
        let position = self.position(&text, line1, col1)?;
        let mut params = json!({"textDocument": {"uri": path_to_uri(path)}, "position": position});
        if let Value::Object(map) = extra
            && let Value::Object(p) = &mut params
        {
            p.extend(map);
        }
        self.client.request(method, params, REQUEST_TIMEOUT).await
    }

    pub(crate) async fn definition(
        &self,
        path: &Path,
        line1: usize,
        col1: usize,
    ) -> anyhow::Result<Value> {
        self.text_document_request("textDocument/definition", path, line1, col1, json!({}))
            .await
    }

    pub(crate) async fn hover(
        &self,
        path: &Path,
        line1: usize,
        col1: usize,
    ) -> anyhow::Result<Value> {
        self.text_document_request("textDocument/hover", path, line1, col1, json!({}))
            .await
    }

    pub(crate) async fn references(
        &self,
        path: &Path,
        line1: usize,
        col1: usize,
        include_declaration: bool,
    ) -> anyhow::Result<Value> {
        self.text_document_request(
            "textDocument/references",
            path,
            line1,
            col1,
            json!({"context": {"includeDeclaration": include_declaration}}),
        )
        .await
    }

    /// Latest cached diagnostics for `path`, without sending anything
    /// to the server.
    pub(crate) fn cached_diagnostics(&self, path: &Path) -> Vec<LspDiagnostic> {
        self.client.diagnostics_snapshot(&path_to_uri(path))
    }

    /// Snapshot the diagnostics for `path`, send the edit to the server,
    /// wait for fresh diagnostics, and return only the NEW ones (snapshot
    /// diff). The wait subscribes BEFORE `didChange` is sent so the
    /// first batch is never missed (a reference agent's `touchFile` pattern).
    /// `timeout` is a CAP, not a fixed wait: the wait resolves `debounce`
    /// after the last batch, and only runs the full cap when the server
    /// stays silent.
    pub(crate) async fn diagnostics_after_edit(
        &self,
        path: &Path,
        timeout: Duration,
        debounce: Duration,
    ) -> anyhow::Result<Vec<LspDiagnostic>> {
        let uri = path_to_uri(path);
        let before = self.client.diagnostics_snapshot(&uri);
        let notify = self.client.diagnostics_notify();
        let mut fut = Box::pin(notify.notified());
        fut.as_mut().enable();
        self.ensure_open(path).await?;
        let start = Instant::now();
        let mut seen_batch = false;
        loop {
            let elapsed = start.elapsed();
            if elapsed >= timeout {
                break;
            }
            let wait_for = debounce.min(timeout - elapsed);
            match tokio::time::timeout(wait_for, fut.as_mut()).await {
                Ok(()) => {
                    seen_batch = true;
                    fut = Box::pin(notify.notified());
                    fut.as_mut().enable();
                }
                Err(_) => {
                    if seen_batch {
                        break;
                    }
                    fut = Box::pin(notify.notified());
                    fut.as_mut().enable();
                }
            }
        }
        let after = self.client.diagnostics_snapshot(&uri);
        Ok(diff_diagnostics(&before, &after))
    }
}

/// Diagnostics in `after` whose (range, message) was not in `before`,
/// keeping only Error and Warning severities (Q5): Information and
/// Hint are filtered out at collection so the feedback loop only sees
/// diagnostics the model can act on.
fn diff_diagnostics(before: &[LspDiagnostic], after: &[LspDiagnostic]) -> Vec<LspDiagnostic> {
    let old: std::collections::HashSet<_> = before.iter().map(LspDiagnostic::dedup_key).collect();
    after
        .iter()
        .filter(|d| d.is_actionable() && !old.contains(&d.dedup_key()))
        .cloned()
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LspLocation {
    pub uri: String,
    pub path: String,
    pub line: usize,
    pub col: usize,
    pub end_line: usize,
    pub end_col: usize,
}

/// Parse a `textDocument/publishDiagnostics` notification into its file
/// URI and diagnostics. Returns None when the shape is wrong (missing
/// `params.uri` or `params.diagnostics`); malformed items inside the
/// array are skipped, an empty array is a valid "no diagnostics" batch.
/// Disk-reading variant of `parse_publish_diagnostics_with_text`,
/// kept for the tests: production callers pass the cached document
/// text (#407).
#[cfg(test)]
pub(crate) fn parse_publish_diagnostics(val: &Value) -> Option<(String, Vec<LspDiagnostic>)> {
    parse_publish_diagnostics_with_text(val, None)
}

/// Same as `parse_publish_diagnostics`, but diagnostics for the file
/// are parsed against `cached_text` - the opened document's text -
/// when given, instead of re-reading the file from disk for every
/// diagnostic (#407). `None` keeps the old behaviour: read from disk.
/// The cached text belongs to the notification's own URI; a line past
/// the end of it falls back to UTF-16 + 1.
pub(crate) fn parse_publish_diagnostics_with_text(
    val: &Value,
    cached_text: Option<&str>,
) -> Option<(String, Vec<LspDiagnostic>)> {
    let params = val.get("params")?;
    let uri = params.get("uri")?.as_str()?.to_string();
    let items = params.get("diagnostics")?.as_array()?;
    let path = uri_to_path(&uri);
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if let Some(d) = parse_diagnostic(item, path.as_deref(), cached_text) {
            out.push(d);
        }
    }
    Some((uri, out))
}

fn parse_diagnostic(
    item: &Value,
    path: Option<&Path>,
    cached_text: Option<&str>,
) -> Option<LspDiagnostic> {
    let range = item.get("range")?;
    let (line0, col_utf16) = range_pos(range, "start")?;
    let (end_line0, end_col_utf16) = range_pos(range, "end")?;
    let message = item.get("message")?.as_str()?.to_string();
    // Severity is optional in LSP; a server that omits it is treated as
    // reporting an error, so the diagnostic is never silently dropped.
    // A present severity must fit u8 and be in the LSP 1..=4 range:
    // anything else (256, 0, 5, a string) is a malformed server value,
    // so the whole diagnostic is skipped instead of being silently
    // truncated to a wrong severity (#406).
    let severity = match item.get("severity") {
        None => 1,
        Some(v) => {
            let n = v.as_u64()?;
            u8::try_from(n).ok().filter(|s| (1..=4).contains(s))?
        }
    };
    let source = item
        .get("source")
        .and_then(Value::as_str)
        .map(str::to_string);
    let code = match item.get("code") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    };
    let (col, end_col) = match (path, cached_text) {
        (Some(_), Some(text)) => (
            display_col_from_text(text, line0, col_utf16),
            display_col_from_text(text, end_line0, end_col_utf16),
        ),
        (Some(p), None) => {
            let s = p.to_string_lossy();
            (
                display_col(&s, line0, col_utf16),
                display_col(&s, end_line0, end_col_utf16),
            )
        }
        // No file to read: fall back to UTF-16 + 1, saturating so
        // u32::MAX cannot wrap to 0 (#406).
        (None, _) => (
            (col_utf16 as usize).saturating_add(1),
            (end_col_utf16 as usize).saturating_add(1),
        ),
    };
    Some(LspDiagnostic {
        // `line0 + 1` must not wrap: a u64::MAX line is rejected above
        // by `range_pos`, but the checked add keeps the 1-based
        // conversion safe even if that ever changes (#406).
        line: line0.checked_add(1)?,
        col,
        end_line: end_line0.checked_add(1)?,
        end_col,
        severity,
        message,
        source,
        code,
    })
}

/// Disk-reading variant of `parse_locations_with_cached`, kept for
/// the tests: production callers pass the cached document texts (#407).
#[cfg(test)]
pub fn parse_locations(result: &Value) -> Vec<LspLocation> {
    parse_locations_with_cached(result, &HashMap::new())
}

/// Same as `parse_locations`, but a location whose file is open uses
/// that file's cached document text instead of re-reading the file
/// from disk (#407). Files absent from `cached` fall back to reading
/// from disk, as before.
pub fn parse_locations_with_cached(
    result: &Value,
    cached: &HashMap<PathBuf, String>,
) -> Vec<LspLocation> {
    let mut out = Vec::new();
    match result {
        Value::Null => {}
        Value::Array(items) => {
            for item in items {
                if let Some(loc) = parse_location_like(item, cached) {
                    out.push(loc);
                }
            }
        }
        obj @ Value::Object(_) => {
            if let Some(loc) = parse_location_like(obj, cached) {
                out.push(loc);
            }
        }
        _ => {}
    }
    out
}

fn parse_location_like(v: &Value, cached: &HashMap<PathBuf, String>) -> Option<LspLocation> {
    let (uri, range) = if let Some(u) = v.get("targetUri").and_then(Value::as_str) {
        (u, v.get("targetRange")?)
    } else {
        (v.get("uri")?.as_str()?, v.get("range")?)
    };
    let (sl, sc) = range_pos(range, "start")?;
    let (el, ec) = range_pos(range, "end")?;
    let path_buf = uri_to_path(uri).unwrap_or_else(|| PathBuf::from(uri));
    let path = path_buf.to_string_lossy().into_owned();
    let (col, end_col) = match cached.get(&path_buf) {
        Some(text) => (
            display_col_from_text(text, sl, sc),
            display_col_from_text(text, el, ec),
        ),
        None => (display_col(&path, sl, sc), display_col(&path, el, ec)),
    };
    Some(LspLocation {
        uri: uri.to_string(),
        path,
        // Checked so a u64::MAX line cannot wrap to line 1 (#406).
        line: sl.checked_add(1)?,
        col,
        end_line: el.checked_add(1)?,
        end_col,
    })
}

fn range_pos(range: &Value, key: &str) -> Option<(usize, u32)> {
    let p = range.get(key)?;
    // Server-controlled numbers: checked conversions, never `as`
    // casts, so a 64-bit value that does not fit is rejected and the
    // item is skipped instead of being shown at a truncated position
    // (#406).
    Some((
        usize::try_from(p.get("line")?.as_u64()?).ok()?,
        u32::try_from(p.get("character")?.as_u64()?).ok()?,
    ))
}

fn display_col(path: &str, line0: usize, utf16: u32) -> usize {
    if let Ok(text) = std::fs::read_to_string(path) {
        return display_col_from_text(&text, line0, utf16);
    }
    // Saturating so u32::MAX cannot wrap to 0 (#406).
    (utf16 as usize).saturating_add(1)
}

/// Display column for one line of already-read text: the cached
/// document variant of `display_col` (#407). Falls back to UTF-16 + 1
/// when the line is past the end of the text.
fn display_col_from_text(text: &str, line0: usize, utf16: u32) -> usize {
    match text.lines().nth(line0) {
        Some(line) => utf16_to_col(line, utf16),
        // Saturating so u32::MAX cannot wrap to 0 (#406).
        None => (utf16 as usize).saturating_add(1),
    }
}

pub fn render_hover(result: &Value) -> String {
    match result.get("contents").unwrap_or(&Value::Null) {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(render_hover_part)
            .collect::<Vec<_>>()
            .join("\n\n"),
        obj @ Value::Object(_) => render_hover_part(obj).unwrap_or_default(),
        _ => String::new(),
    }
}

fn render_hover_part(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Object(map) => {
            let value = map.get("value")?.as_str()?;
            if map.get("kind").and_then(Value::as_str).is_some() {
                return Some(value.to_string());
            }
            let lang = map.get("language")?.as_str()?;
            Some(format!("```{lang}\n{value}\n```"))
        }
        _ => None,
    }
}

/// Whether an LSP call error means the server itself is dead, so the
/// cached connection must be evicted (#387; same Transport-vs-Call
/// split as `SessionError` in `transport.rs` #375, but the LSP client
/// reports `anyhow` errors, so the split is made on the message the
/// client produces).
///
/// Transport errors (evict): a write to the server failed, the reader
/// task ended and dropped the pending response, the reader task
/// reported the server closed, or a notify write failed. Timeouts are
/// NOT transport errors here, unlike #375: a live server can
/// legitimately exceed the 15 s request timeout while indexing, and
/// killing it would only force a slower re-initialize; a dead server
/// always surfaces promptly as a closed pipe instead. Likewise a live
/// server's own error response (`LSP error:` with any other message)
/// and local failures (missing file, bad position) never evict.
pub(crate) fn is_lsp_transport_error(e: &anyhow::Error) -> bool {
    let msg = e.to_string();
    msg.contains("write to LSP server failed")
        || msg.contains("LSP server dropped the response")
        || msg.contains("LSP server closed")
        || msg.contains("LSP notify")
}

/// Cache key for the server covering `path`: its language plus the
/// project root the server was started in.
pub(crate) fn server_key(path: &Path) -> anyhow::Result<ServerKey> {
    let lang = detect_language(path).ok_or_else(|| {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("(none)");
        anyhow::anyhow!(
            "unsupported file type '.{ext}' - LSP code intelligence covers \
             Rust (.rs), Python (.py) and TypeScript/JavaScript \
             (.ts, .tsx, .js, .jsx, .mjs, .cjs)"
        )
    })?;
    Ok(ServerKey {
        language: lang,
        root: find_project_root(path, lang),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
/// Cache key for one language server: the language plus the project
/// root it serves. pub(crate) so the mutant-killer tests in lsp_tests
/// can name the key type when evicting a specific connection (#387,
/// PR #521).
pub(crate) struct ServerKey {
    language: LspLanguage,
    root: PathBuf,
}

#[derive(Clone, Copy)]
struct DiagnosticsTiming {
    /// Cap for the post-edit diagnostics wait (settings
    /// `lsp.diagnosticsTimeoutSecs`, default 3s).
    timeout: Duration,
    /// Quiet period after the last batch (settings
    /// `lsp.diagnosticsDebounceMs`, default 150ms).
    debounce: Duration,
}

pub struct LspManager {
    servers: Mutex<HashMap<ServerKey, Arc<LspConnection>>>,

    overrides: Mutex<HashMap<LspLanguage, (String, Vec<String>)>>,

    timing: Mutex<DiagnosticsTiming>,

    /// Consecutive dead-server failures per key, with the time of the
    /// latest one (#387). A successful LSP call clears the entry; the
    /// count only grows while the server keeps dying, and at
    /// `MAX_CONSECUTIVE_DEAD_SERVERS` the manager refuses to respawn
    /// until `RESPAWN_COOLDOWN` has passed.
    failures: Mutex<HashMap<ServerKey, (u32, Instant)>>,

    /// Serializes `connection_for` (#408): the cache check and the
    /// insert are separated by the async server start, so without
    /// this two concurrent calls for the same key would both miss
    /// the cache and spawn duplicate servers, leaking the loser's
    /// child process. A tokio mutex (not one of the std mutexes
    /// above) because it is held across the start await. No caller
    /// holds it while calling back into `connection_for`, so it
    /// cannot deadlock re-entrantly.
    start_lock: tokio::sync::Mutex<()>,
}

impl LspManager {
    pub fn new() -> Self {
        Self {
            servers: Mutex::new(HashMap::new()),
            overrides: Mutex::new(HashMap::new()),
            timing: Mutex::new(DiagnosticsTiming {
                timeout: DIAGNOSTICS_TIMEOUT,
                debounce: DIAGNOSTICS_DEBOUNCE,
            }),
            failures: Mutex::new(HashMap::new()),
            start_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Override the diagnostics wait timing (settings
    /// `lsp.diagnosticsTimeoutSecs` / `lsp.diagnosticsDebounceMs`;
    /// tests use short values). Values are clamped to at least 1ms so
    /// a zero config can never spin the wait loop.
    pub fn set_diagnostics_timing(&self, timeout: Duration, debounce: Duration) {
        let mut timing = lock_or_recover(&self.timing, "diagnostics timing");
        timing.timeout = timeout.max(Duration::from_millis(1));
        timing.debounce = debounce.max(Duration::from_millis(1));
    }

    /// Effective diagnostics wait timing (timeout cap, debounce).
    pub fn diagnostics_timing(&self) -> (Duration, Duration) {
        let timing = lock_or_recover(&self.timing, "diagnostics timing");
        (timing.timeout, timing.debounce)
    }

    /// Drop the cached connection for `key`, but only if it is still
    /// the connection the caller just failed on: another task may
    /// already have respawned, and its fresh server must not be
    /// evicted by a stale failure (same guard as `Transport::evict`
    /// in `transport.rs` #375). The evicted server's child process
    /// is killed so no orphan survives the cache removal.
    // pub(crate) so the mutant-killer tests in lsp_tests can evict a
    // specific (possibly stale) connection directly (#387, PR #521).
    pub(crate) async fn evict(&self, key: &ServerKey, dead: &Arc<LspConnection>) {
        let removed = {
            let mut servers = lock_or_recover(&self.servers, "servers");
            match servers.get(key) {
                Some(existing) if Arc::ptr_eq(existing, dead) => {
                    servers.remove(key);
                    true
                }
                _ => false,
            }
        };
        if removed {
            dead.kill().await;
        }
    }

    /// Record one dead-server observation for `key` (a failed
    /// liveness probe, a transport-error eviction, or a failed start).
    fn record_dead_server(&self, key: &ServerKey) {
        let mut failures = lock_or_recover(&self.failures, "lsp failures");
        let count = failures.get(key).map(|(n, _)| *n).unwrap_or(0);
        failures.insert(key.clone(), (count + 1, Instant::now()));
    }

    /// A call through the server for `key` succeeded: the server is
    /// alive, so any earlier failure streak is forgotten.
    fn record_success(&self, key: &ServerKey) {
        lock_or_recover(&self.failures, "lsp failures").remove(key);
    }

    /// Refuse to respawn a server that failed
    /// `MAX_CONSECUTIVE_DEAD_SERVERS` times in a row within
    /// `RESPAWN_COOLDOWN` (#387). The caller reports this instead of
    /// spawning, so a crashing binary is not respawned in a tight
    /// loop. The just-observed failure counts toward the streak, so
    /// the refusal can trigger on the same call that records the
    /// threshold failure; a later call retries once the cooldown has
    /// passed.
    fn check_respawn_backoff(&self, key: &ServerKey) -> anyhow::Result<()> {
        let failures = lock_or_recover(&self.failures, "lsp failures");
        let Some(&(count, last_failed_at)) = failures.get(key) else {
            return Ok(());
        };
        if count < MAX_CONSECUTIVE_DEAD_SERVERS {
            return Ok(());
        }
        match RESPAWN_COOLDOWN.checked_sub(last_failed_at.elapsed()) {
            Some(remaining) if !remaining.is_zero() => {
                anyhow::bail!(
                    "language server for {:?} at '{}' failed {count} times in a row; \
                     not respawning for {}s",
                    key.language,
                    key.root.display(),
                    remaining.as_secs().max(1),
                );
            }
            _ => Ok(()),
        }
    }

    /// Post-edit diagnostics for `path`: only the NEW diagnostics since
    /// the snapshot taken before the edit, or empty when the file has no
    /// language server, the server is missing, or the wait hits its cap.
    /// Never errors: diagnostics are best effort and must never fail a
    /// run. The whole operation (server start included) is bounded by
    /// the timeout cap.
    pub async fn diagnostics_after_edit(&self, path: &Path) -> Vec<LspDiagnostic> {
        if detect_language(path).is_none() {
            return Vec::new();
        }
        let (timeout, debounce) = self.diagnostics_timing();
        tokio::time::timeout(
            timeout,
            self.diagnostics_after_edit_inner(path, timeout, debounce),
        )
        .await
        .unwrap_or_default()
    }

    async fn diagnostics_after_edit_inner(
        &self,
        path: &Path,
        timeout: Duration,
        debounce: Duration,
    ) -> Vec<LspDiagnostic> {
        let key = server_key(path).ok();
        let Ok(conn) = self.connection_for(path).await else {
            return Vec::new();
        };
        match conn.diagnostics_after_edit(path, timeout, debounce).await {
            Ok(diags) => {
                if let Some(key) = &key {
                    self.record_success(key);
                }
                diags
            }
            Err(e) => {
                // Best effort as before, but a dead server must not
                // stay cached: evict it so the next call respawns
                // (#387). No retry here: the whole operation is
                // already bounded by the diagnostics timeout cap, and
                // the next call retries on a fresh server.
                if is_lsp_transport_error(&e)
                    && let Some(key) = &key
                {
                    self.evict(key, &conn).await;
                    self.record_dead_server(key);
                }
                Vec::new()
            }
        }
    }

    /// Diagnostics currently cached for `path`, without spawning a
    /// server or waiting. Only Error and Warning severities are
    /// returned; Information and Hint are filtered out (Q5). Returns
    /// None when no language server is running for the file's
    /// language/project (the `diagnostics` tool reports that instead
    /// of starting a server for a read-only query).
    pub async fn cached_diagnostics(&self, path: &Path) -> Option<Vec<LspDiagnostic>> {
        let key = server_key(path).ok()?;
        let conn = self.servers.lock().ok()?.get(&key).cloned()?;
        if !conn.is_alive() {
            // A dead server's diagnostics were already cleared by its
            // reader task; drop the corpse so the `diagnostics` tool
            // reports "no server" instead of an empty cache (#387).
            self.evict(&key, &conn).await;
            self.record_dead_server(&key);
            return None;
        }
        let diags = conn.cached_diagnostics(path);
        Some(
            diags
                .into_iter()
                .filter(LspDiagnostic::is_actionable)
                .collect(),
        )
    }

    pub fn set_server_command(&self, lang: LspLanguage, command: String, args: Vec<String>) {
        lock_or_recover(&self.overrides, "overrides").insert(lang, (command, args));
    }

    pub(crate) async fn connection_for(&self, path: &Path) -> anyhow::Result<Arc<LspConnection>> {
        let key = server_key(path)?;
        // Hold the start lock for the whole check + start + insert
        // (#408): without it a second concurrent call for the same
        // key misses the cache while the first is still starting its
        // server and spawns a duplicate. The waiter then finds the
        // first caller's connection in the cache. The guard drops on
        // every return path, including a failed start, so a failure
        // can never wedge later calls.
        let _start_guard = self.start_lock.lock().await;
        // Take the cached connection out of the lock first: the evict
        // below re-locks `servers`, so holding the guard from the `if
        // let` scrutinee across it would deadlock the thread. Found by
        // the `is_alive -> false` mutant (#387, PR #521): the probe
        // normally returns true for a live server, which hid the fact
        // that a dead server seen by the probe deadlocks here instead of
        // respawning (the mock's child usually has not finished exiting
        // yet, so the probe races true and the retry path evicts
        // without the lock held).
        let cached = lock_or_recover(&self.servers, "servers").get(&key).cloned();
        if let Some(conn) = cached {
            if conn.is_alive() {
                return Ok(conn);
            }
            // Dead server: evict it so the fresh start below replaces
            // it instead of serving calls from the corpse (#387).
            self.evict(&key, &conn).await;
            self.record_dead_server(&key);
        }
        self.check_respawn_backoff(&key)?;
        let spec = server_spec(key.language);
        let (command, args) = lock_or_recover(&self.overrides, "overrides")
            .get(&key.language)
            .cloned()
            .unwrap_or((spec.command.clone(), spec.args.clone()));
        if find_binary(&command).is_none() {
            anyhow::bail!(
                "language server '{command}' not found on PATH - install it with: {}",
                spec.install_hint
            );
        }
        let conn = match LspConnection::start(key.language, &command, &args, &key.root).await {
            Ok(conn) => conn,
            Err(e) => {
                // A server that dies during its own start (crash,
                // immediate exit) counts toward the respawn backoff,
                // or a crashing binary would be respawned on every call.
                self.record_dead_server(&key);
                return Err(anyhow::anyhow!("failed to start '{}': {e}", spec.command));
            }
        };
        lock_or_recover(&self.servers, "servers").insert(key, conn.clone());
        Ok(conn)
    }

    pub async fn goto_definition(
        &self,
        path: &Path,
        line: usize,
        col: usize,
    ) -> anyhow::Result<Vec<LspLocation>> {
        let key = server_key(path)?;
        let conn = self.connection_for(path).await?;
        match conn.definition(path, line, col).await {
            Ok(value) => {
                self.record_success(&key);
                Ok(parse_locations_with_cached(&value, &conn.cached_texts()))
            }
            Err(e) if is_lsp_transport_error(&e) => {
                // Dead server: evict it and retry once on a fresh one
                // (#387; same shape as `Transport::call_tool_resilient`
                // in `transport.rs` #375).
                let first = e.to_string();
                self.evict(&key, &conn).await;
                self.record_dead_server(&key);
                let fresh = self.connection_for(path).await.map_err(|e| {
                    anyhow::anyhow!("LSP server died ({first}); restart failed: {e}")
                })?;
                fresh
                    .definition(path, line, col)
                    .await
                    .map(|value| {
                        self.record_success(&key);
                        parse_locations_with_cached(&value, &fresh.cached_texts())
                    })
                    .map_err(|retry| {
                        if is_lsp_transport_error(&retry) {
                            anyhow::anyhow!(
                                "LSP server died ({first}); restarted server also failed: {retry}"
                            )
                        } else {
                            retry
                        }
                    })
            }
            Err(e) => Err(e),
        }
    }

    pub async fn hover(&self, path: &Path, line: usize, col: usize) -> anyhow::Result<String> {
        let key = server_key(path)?;
        let conn = self.connection_for(path).await?;
        match conn.hover(path, line, col).await {
            Ok(value) => {
                self.record_success(&key);
                Ok(render_hover(&value))
            }
            Err(e) if is_lsp_transport_error(&e) => {
                // Dead server: evict it and retry once on a fresh one
                // (#387; same shape as `Transport::call_tool_resilient`
                // in `transport.rs` #375).
                let first = e.to_string();
                self.evict(&key, &conn).await;
                self.record_dead_server(&key);
                let fresh = self.connection_for(path).await.map_err(|e| {
                    anyhow::anyhow!("LSP server died ({first}); restart failed: {e}")
                })?;
                fresh
                    .hover(path, line, col)
                    .await
                    .map(|value| {
                        self.record_success(&key);
                        render_hover(&value)
                    })
                    .map_err(|retry| {
                        if is_lsp_transport_error(&retry) {
                            anyhow::anyhow!(
                                "LSP server died ({first}); restarted server also failed: {retry}"
                            )
                        } else {
                            retry
                        }
                    })
            }
            Err(e) => Err(e),
        }
    }

    pub async fn find_references(
        &self,
        path: &Path,
        line: usize,
        col: usize,
        include_declaration: bool,
    ) -> anyhow::Result<Vec<LspLocation>> {
        let key = server_key(path)?;
        let conn = self.connection_for(path).await?;
        match conn.references(path, line, col, include_declaration).await {
            Ok(value) => {
                self.record_success(&key);
                Ok(parse_locations_with_cached(&value, &conn.cached_texts()))
            }
            Err(e) if is_lsp_transport_error(&e) => {
                // Dead server: evict it and retry once on a fresh one
                // (#387; same shape as `Transport::call_tool_resilient`
                // in `transport.rs` #375).
                let first = e.to_string();
                self.evict(&key, &conn).await;
                self.record_dead_server(&key);
                let fresh = self.connection_for(path).await.map_err(|e| {
                    anyhow::anyhow!("LSP server died ({first}); restart failed: {e}")
                })?;
                fresh
                    .references(path, line, col, include_declaration)
                    .await
                    .map(|value| {
                        self.record_success(&key);
                        parse_locations_with_cached(&value, &fresh.cached_texts())
                    })
                    .map_err(|retry| {
                        if is_lsp_transport_error(&retry) {
                            anyhow::anyhow!(
                                "LSP server died ({first}); restarted server also failed: {retry}"
                            )
                        } else {
                            retry
                        }
                    })
            }
            Err(e) => Err(e),
        }
    }
}

#[async_trait::async_trait]
impl zen_core::DiagnosticsProvider for LspManager {
    async fn diagnostics_after_edit(&self, path: &Path) -> Vec<zen_core::LspDiagnostic> {
        LspManager::diagnostics_after_edit(self, path).await
    }
}

impl Default for LspManager {
    fn default() -> Self {
        Self::new()
    }
}
