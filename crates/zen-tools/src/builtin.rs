use crate::edit_match::apply_edit;
use async_trait::async_trait;
use regex::Regex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use zen_core::gitignore::{is_ignored, load_ignore_rules};
use zen_core::lock_recovery::lock_or_recover;
use zen_core::{TodoItem, Tool, ToolContext, ToolOutput};

pub const BASH_MAX_CHARS: usize = 30_000;

pub const BASH_DEFAULT_TIMEOUT_MS: u64 = 120_000;

pub const READ_DEFAULT_LIMIT: usize = 2000;

pub const READ_MAX_LINE_CHARS: usize = 2000;

fn detect_binary_kind(bytes: &[u8]) -> &'static str {
    if bytes.len() >= 8 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" {
        "PNG image"
    } else if bytes.len() >= 3 && &bytes[0..3] == b"\xff\xd8\xff" {
        "JPEG image"
    } else if bytes.len() >= 6 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
        "GIF image"
    } else if bytes.len() >= 4
        && &bytes[0..4] == b"RIFF"
        && bytes.len() >= 12
        && &bytes[8..12] == b"WEBP"
    {
        "WebP image"
    } else if bytes.len() >= 4 && &bytes[0..4] == b"%PDF" {
        "PDF document"
    } else if bytes.len() >= 2 && &bytes[0..2] == b"\x1f\x8b" {
        "gzip archive"
    } else if bytes.len() >= 4 && &bytes[0..4] == b"\x7fELF" {
        "ELF binary"
    } else if bytes.len() >= 4 && &bytes[0..4] == b"PK\x03\x04" {
        "ZIP archive"
    } else if bytes.len() >= 2 && &bytes[0..2] == b"BM" {
        "BMP image"
    } else if bytes.len() >= 4 && (&bytes[0..4] == b"II\x2a\x00" || &bytes[0..4] == b"MM\x00\x2a") {
        "TIFF image"
    } else {
        "binary"
    }
}

pub fn expand_tilde(input: &str) -> PathBuf {
    if input == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from("~"));
    }
    if let Some(rest) = input.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(input)
}

pub fn resolve_path(cwd: &Path, input: &str) -> PathBuf {
    let expanded = expand_tilde(input);
    // On Windows a rooted path such as `/etc/hosts` is NOT absolute by
    // Rust's definition (no drive letter), so `cwd.join` would silently
    // treat it as cwd-relative. A leading root means filesystem-root
    // absolute on every platform; on Windows canonicalization attaches
    // the current drive. This keeps permission rules and tools agreeing
    // on what an absolute candidate means.
    if expanded.is_absolute() || expanded.has_root() {
        expanded
    } else {
        cwd.join(expanded)
    }
}

/// Strip a Windows verbatim `\\?\` prefix so canonicalized paths compare
/// equal to the plain DOS paths callers hold (`std::fs::canonicalize`
/// returns verbatim paths on Windows, which breaks cwd comparisons).
/// UNC paths keep their leading `\\`: `\\?\UNC\server\share` -> `\\server\share`.
pub fn strip_verbatim_prefix(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    p.to_path_buf()
}

/// Convert a POSIX-shell `$PWD` to a native path on Windows.
///
/// Git Bash reports MSYS paths (`/c/Users/...` or `/cygdrive/c/...`)
/// that are not valid Windows paths, so the `is_dir()` check in the
/// Bash tool would fail and a `cd` would never stick. Other shells on
/// Windows report the same directory differently: WSL-flavoured shells
/// use `/mnt/c/...`, a doubled leading slash (`//c/...`) shows up when
/// the path crosses a UNC-style boundary, and a drive path may arrive
/// with forward slashes (`C:/...`). All of these name the same directory
/// and are normalized to one native path here. Git Bash additionally
/// mounts `/tmp` on the Windows temp directory, so `/tmp/...` is mapped
/// through `std::env::temp_dir()`. Native Windows paths pass through
/// unchanged. On other platforms this is identity.
fn native_shell_path(pwd: &str) -> PathBuf {
    if cfg!(windows) {
        // Git Bash mounts its own root `/tmp` on the Windows temp
        // directory (%TEMP%), so a `$PWD` of `/tmp/...` names a real
        // directory under `std::env::temp_dir()`. Without this mapping
        // the path passes through unchanged, `is_dir()` fails, and a
        // `cd` into a temp workspace never sticks (PC probe round 3,
        // section C: marker captured, raw $PWD `/tmp/...`, native
        // conversion unchanged, exists: false).
        if pwd == "/tmp" || pwd.starts_with("/tmp/") {
            let tail = pwd["/tmp".len()..].trim_start_matches('/');
            let mut p = std::env::temp_dir();
            for seg in tail.split('/').filter(|s| !s.is_empty()) {
                p.push(seg);
            }
            return p;
        }
        let mut rest = pwd;
        if let Some(r) = rest.strip_prefix("/cygdrive/") {
            rest = r;
        } else if let Some(r) = rest.strip_prefix("/mnt/") {
            rest = r;
        } else if let Some(r) = rest.strip_prefix("//") {
            rest = r;
        }
        let b = rest.as_bytes();
        let mut drive: Option<u8> = None;
        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b'/' {
            drive = Some(b[0]);
            rest = &rest[2..];
        } else if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b'/' {
            drive = Some(b[1]);
            rest = &rest[3..];
        } else if b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && (b[2] == b'\\' || b[2] == b'/')
        {
            drive = Some(b[0]);
            rest = &rest[3..];
        }
        if let Some(d) = drive {
            let drive = (d as char).to_ascii_uppercase();
            return PathBuf::from(format!("{}:\\{}", drive, rest.replace('/', "\\")));
        }
    }
    PathBuf::from(pwd)
}

pub fn canonicalize_lenient(p: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(p) {
        return strip_verbatim_prefix(&c);
    }

    let mut existing: &Path = p;
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    while !existing.as_os_str().is_empty() && !existing.exists() {
        match existing.file_name() {
            Some(name) => {
                rest.push(name.to_os_string());
                existing = existing.parent().unwrap_or(Path::new(""));
            }
            None => break,
        }
    }
    let base = if existing.as_os_str().is_empty() {
        return lexical_normalize(p);
    } else {
        match std::fs::canonicalize(existing) {
            Ok(c) => strip_verbatim_prefix(&c),
            Err(_) => return lexical_normalize(p),
        }
    };
    let mut out = base;
    for comp in rest.iter().rev() {
        out.push(comp);
    }
    lexical_normalize(&out)
}

fn lexical_normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn arg_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
}

fn missing(key: &str) -> ToolOutput {
    ToolOutput::err(format!("Error: missing required parameter '{}'", key))
}

pub fn truncate_middle(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let head_len = max_chars / 2;
    let tail_len = max_chars - head_len;
    let head: String = s.chars().take(head_len).collect();
    let tail: String = s.chars().skip(count - tail_len).collect();
    format!(
        "{}\n... [truncated {} chars] ...\n{}",
        head,
        count - max_chars,
        tail
    )
}

fn safe_file_stem(id: &str) -> String {
    let s: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(80)
        .collect();
    if s.is_empty() { "output".into() } else { s }
}

fn fresh_stem() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(
        "out-{}-{}-{}",
        std::process::id(),
        nanos,
        N.fetch_add(1, Ordering::Relaxed)
    )
}

pub fn spill_output(text: &str, max_chars: usize, ctx: &ToolContext) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let dir = ctx.scratch_dir().join("tool-output");
    let mut stem = ctx
        .current_tool_use_id
        .as_deref()
        .map(safe_file_stem)
        .unwrap_or_else(fresh_stem);
    if dir.join(format!("{}.txt", stem)).exists() {
        stem = format!("{}-{}", stem, fresh_stem());
    }
    let path = dir.join(format!("{}.txt", stem));
    let written = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, text));
    if let Err(e) = written {
        return format!(
            "{}\n[zen: could not save the full output to {}: {}]",
            truncate_middle(text, max_chars),
            path.display(),
            e
        );
    }
    let lines = text.lines().count();
    let head_len = max_chars / 2;
    let tail_len = max_chars - head_len;
    let head: String = text.chars().take(head_len).collect();
    let tail: String = text.chars().skip(count - tail_len).collect();
    let head_lines = head.lines().count();
    format!(
        "{}\n... [output too long: {} bytes, {} lines in total; {} chars omitted here. Full output saved to {} \
         (lines 1-{} shown above, the end below). Use Read with offset/limit or Grep on that file to see the rest.] ...\n{}",
        head,
        text.len(),
        lines,
        count - max_chars,
        path.display(),
        head_lines,
        tail
    )
}

pub struct ReadTool;

#[async_trait]
impl Tool for ReadTool {
    fn name(&self) -> &str {
        "Read"
    }
    fn description(&self) -> &str {
        "Read a text file with 1-based line numbers (marks it read, enabling Write/Edit); page with offset/limit."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "file_path": {"type": "string", "description": "File to read, absolute or relative to the working directory."},
                "offset": {"type": "integer", "description": "1-based line number to start from."},
                "limit": {"type": "integer", "description": "Maximum number of lines to return (default 2000)."}
            },
            "required": ["file_path"],
            "additionalProperties": false
        })
    }
    fn is_read_only(&self) -> bool {
        true
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(fp) = arg_str(&args, "file_path") else {
            return missing("file_path");
        };
        let offset = args
            .get("offset")
            .and_then(|v| v.as_u64())
            .unwrap_or(1)
            .max(1) as usize;
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
            .unwrap_or(READ_DEFAULT_LIMIT);

        let path = canonicalize_lenient(&resolve_path(&ctx.cwd(), fp));
        if path.is_dir() {
            return ToolOutput::err(format!(
                "Error: {} is a directory, not a file",
                path.display()
            ));
        }

        let bytes = match tokio::fs::read(&path).await {
            Ok(b) => b,
            Err(e) => return ToolOutput::err(format!("Error reading {}: {}", path.display(), e)),
        };

        if bytes.contains(&0) {
            let kind = detect_binary_kind(&bytes);
            return ToolOutput::err(format!(
                "Error: {} is a binary file ({} bytes, {}) - Read only handles UTF-8 text",
                path.display(),
                bytes.len(),
                kind
            ));
        }

        let text = match String::from_utf8(bytes) {
            Ok(t) => t,
            Err(_) => {
                return ToolOutput::err(format!(
                    "Error: {} is not valid UTF-8 text ({} bytes) - Read only handles text files",
                    path.display(),
                    path.metadata().map(|m| m.len()).unwrap_or(0)
                ));
            }
        };
        lock_or_recover(&ctx.read_files, "read_files")
            .insert(path.clone(), content_stamp(text.as_bytes()));

        let total = text.lines().count();
        let mut out = String::new();
        for (idx, line) in text.lines().enumerate().skip(offset - 1).take(limit) {
            let shown = if line.chars().count() > READ_MAX_LINE_CHARS {
                let cut: String = line.chars().take(READ_MAX_LINE_CHARS).collect();
                format!("{}... [line truncated]", cut)
            } else {
                line.to_string()
            };
            out.push_str(&format!("{:>6}\t{}\n", idx + 1, shown));
        }
        if out.is_empty() {
            return ToolOutput::ok(format!(
                "(file {} has {} lines; nothing in range offset={} limit={})",
                path.display(),
                total,
                offset,
                limit
            ));
        }
        ToolOutput::ok(out)
    }
}

pub struct WriteTool;

#[async_trait]
impl Tool for WriteTool {
    fn name(&self) -> &str {
        "Write"
    }
    fn description(&self) -> &str {
        "Create or overwrite a file (existing files must have been read first); parent dirs are created."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "file_path": {"type": "string", "description": "File to write, absolute or relative to the working directory."},
                "content": {"type": "string", "description": "Full new contents of the file."}
            },
            "required": ["file_path", "content"],
            "additionalProperties": false
        })
    }
    fn is_read_only(&self) -> bool {
        false
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(fp) = arg_str(&args, "file_path") else {
            return missing("file_path");
        };
        let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");
        let path = canonicalize_lenient(&resolve_path(&ctx.cwd(), fp));

        let mut old_text: Option<String> = None;
        if path.exists() {
            if path.is_dir() {
                return ToolOutput::err(format!("Error: {} is a directory", path.display()));
            }
            let known = lock_or_recover(&ctx.read_files, "read_files").contains_key(&path);
            if !known {
                return ToolOutput::err(format!(
                    "Error: {} already exists and has not been read in this session. Read it before overwriting.",
                    path.display()
                ));
            }
            if let Ok(current) = tokio::fs::read(&path).await {
                if let Err(e) = check_fresh(ctx, &path, &current) {
                    return e;
                }
                old_text = String::from_utf8(current).ok();
            }
        }
        if let Err(msg) =
            crate::syntax_guard::guard_write(&path, old_text.as_deref(), content).await
        {
            return ToolOutput::err(msg);
        }
        if let Some(parent) = path.parent()
            && let Err(e) = tokio::fs::create_dir_all(parent).await
        {
            return ToolOutput::err(format!(
                "Error creating directory {}: {}",
                parent.display(),
                e
            ));
        }
        let ck_warning = checkpoint_before(ctx, &path);
        match crate::atomic::write_atomic_async(path.clone(), content.as_bytes().to_vec()).await {
            Ok(warning) => {
                checkpoint_after(ctx, &path, content.as_bytes());
                lock_or_recover(&ctx.read_files, "read_files")
                    .insert(path.clone(), content_stamp(content.as_bytes()));
                ToolOutput::ok(with_warning(
                    with_warning(
                        format!("Wrote {} bytes to {}", content.len(), path.display()),
                        warning,
                    ),
                    ck_warning,
                ))
            }
            Err(e) => ToolOutput::err(format!("Error writing {}: {}", path.display(), e)),
        }
    }
}

pub struct EditTool;

#[async_trait]
impl Tool for EditTool {
    fn name(&self) -> &str {
        "Edit"
    }
    fn description(&self) -> &str {
        "Replace an exact string in a file (exactly once unless replace_all); file must have been read first."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "file_path": {"type": "string", "description": "File to edit."},
                "old_string": {"type": "string", "description": "Exact text to replace."},
                "new_string": {"type": "string", "description": "Replacement text."},
                "replace_all": {"type": "boolean", "description": "Replace every occurrence instead of requiring uniqueness."}
            },
            "required": ["file_path", "old_string", "new_string"],
            "additionalProperties": false
        })
    }
    fn is_read_only(&self) -> bool {
        false
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(fp) = arg_str(&args, "file_path") else {
            return missing("file_path");
        };
        let Some(old) = args.get("old_string").and_then(|v| v.as_str()) else {
            return missing("old_string");
        };
        let Some(new) = args.get("new_string").and_then(|v| v.as_str()) else {
            return missing("new_string");
        };
        let replace_all = args
            .get("replace_all")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let (path, text) = match load_for_edit(ctx, fp).await {
            Ok(v) => v,
            Err(e) => return e,
        };
        let label = path.display().to_string();
        let applied = match apply_edit(&text, old, new, replace_all, &label) {
            Ok(a) => a,
            Err(e) => return ToolOutput::err(format!("Error: {}", e)),
        };
        let warning = match save_edit(ctx, &path, &text, &applied.text).await {
            Ok(w) => w,
            Err(e) => return e,
        };
        let note = applied
            .note
            .map(|n| format!(" ({})", n))
            .unwrap_or_default();
        ToolOutput::ok(with_warning(
            format!(
                "Replaced {} occurrence(s) in {}{}\n{}",
                if replace_all { applied.count } else { 1 },
                path.display(),
                note,
                snippet_around(&applied.text, new)
            ),
            warning,
        ))
    }
}

fn content_stamp(bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

fn check_fresh(ctx: &ToolContext, path: &Path, current: &[u8]) -> Result<(), ToolOutput> {
    let seen = lock_or_recover(&ctx.read_files, "read_files")
        .get(path)
        .copied();
    match seen {
        Some(stamp) if stamp != content_stamp(current) => Err(ToolOutput::err(format!(
            "Error: {} changed on disk since you last read it (another command, a formatter or a person modified it). Read it again before editing.",
            path.display()
        ))),
        _ => Ok(()),
    }
}

async fn load_for_edit(ctx: &ToolContext, fp: &str) -> Result<(PathBuf, String), ToolOutput> {
    let path = canonicalize_lenient(&resolve_path(&ctx.cwd(), fp));
    if path.is_dir() {
        return Err(ToolOutput::err(format!(
            "Error: {} is a directory",
            path.display()
        )));
    }
    if !lock_or_recover(&ctx.read_files, "read_files").contains_key(&path) {
        return Err(ToolOutput::err(format!(
            "Error: {} has not been read in this session. Read it before editing.",
            path.display()
        )));
    }
    let text = match tokio::fs::read_to_string(&path).await {
        Ok(t) => t,
        Err(e) => {
            return Err(ToolOutput::err(format!(
                "Error reading {}: {}",
                path.display(),
                e
            )));
        }
    };
    check_fresh(ctx, &path, text.as_bytes())?;
    Ok((path, text))
}

async fn save_edit(
    ctx: &ToolContext,
    path: &Path,
    old: &str,
    text: &str,
) -> Result<Option<String>, ToolOutput> {
    if let Err(msg) = crate::syntax_guard::guard_write(path, Some(old), text).await {
        return Err(ToolOutput::err(msg));
    }
    let ck_warning = checkpoint_before(ctx, path);
    let warning =
        match crate::atomic::write_atomic_async(path.to_path_buf(), text.as_bytes().to_vec()).await
        {
            Ok(w) => w,
            Err(e) => {
                return Err(ToolOutput::err(format!(
                    "Error writing {}: {}",
                    path.display(),
                    e
                )));
            }
        };
    checkpoint_after(ctx, path, text.as_bytes());
    lock_or_recover(&ctx.read_files, "read_files")
        .insert(path.to_path_buf(), content_stamp(text.as_bytes()));
    Ok(match (warning, ck_warning) {
        (Some(w), Some(c)) => Some(format!("{w}\n{c}")),
        (w, c) => w.or(c),
    })
}

fn checkpoint_before(ctx: &ToolContext, path: &Path) -> Option<String> {
    ctx.checkpoints.as_ref().and_then(|c| c.before_write(path))
}

fn checkpoint_after(ctx: &ToolContext, path: &Path, content: &[u8]) {
    if let Some(c) = &ctx.checkpoints {
        c.after_write(path, content);
    }
}

fn with_warning(mut msg: String, warning: Option<String>) -> String {
    if let Some(w) = warning {
        msg.push('\n');
        msg.push_str(&w);
    }
    msg
}

pub struct MultiEditTool;

#[async_trait]
impl Tool for MultiEditTool {
    fn name(&self) -> &str {
        "MultiEdit"
    }
    fn description(&self) -> &str {
        "Apply several ordered string replacements to one file atomically; file must have been read first."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "file_path": {"type": "string", "description": "File to edit."},
                "edits": {
                    "type": "array",
                    "description": "Replacements to apply in order.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "old_string": {"type": "string", "description": "Exact text to replace."},
                            "new_string": {"type": "string", "description": "Replacement text."},
                            "replace_all": {"type": "boolean", "description": "Replace every occurrence."}
                        },
                        "required": ["old_string", "new_string"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["file_path", "edits"],
            "additionalProperties": false
        })
    }
    fn is_read_only(&self) -> bool {
        false
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(fp) = arg_str(&args, "file_path") else {
            return missing("file_path");
        };
        let Some(edits) = args
            .get("edits")
            .and_then(|v| v.as_array())
            .filter(|e| !e.is_empty())
        else {
            return missing("edits");
        };
        let (path, original) = match load_for_edit(ctx, fp).await {
            Ok(v) => v,
            Err(e) => return e,
        };
        let mut text = original.clone();
        let label = path.display().to_string();
        let mut total = 0;
        let mut notes = Vec::new();
        for (i, e) in edits.iter().enumerate() {
            let old = e.get("old_string").and_then(|v| v.as_str()).unwrap_or("");
            let new = e.get("new_string").and_then(|v| v.as_str()).unwrap_or("");
            let all = e
                .get("replace_all")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            match apply_edit(&text, old, new, all, &label) {
                Ok(a) => {
                    total += if all { a.count } else { 1 };
                    if let Some(n) = a.note {
                        notes.push(format!("edit {}: {}", i + 1, n));
                    }
                    text = a.text;
                }
                Err(msg) => {
                    return ToolOutput::err(format!(
                        "Error: edit {} of {} failed, so no edits were written: {}",
                        i + 1,
                        edits.len(),
                        msg
                    ));
                }
            }
        }
        let warning = match save_edit(ctx, &path, &original, &text).await {
            Ok(w) => w,
            Err(e) => return e,
        };
        let note = if notes.is_empty() {
            String::new()
        } else {
            format!(" ({})", notes.join("; "))
        };
        ToolOutput::ok(with_warning(
            format!(
                "Applied {} edit(s), {} replacement(s), to {}{}",
                edits.len(),
                total,
                path.display(),
                note
            ),
            warning,
        ))
    }
}

fn snippet_around(text: &str, needle: &str) -> String {
    let Some(pos) = text.find(needle) else {
        return String::new();
    };
    let start = text[..pos].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let start = text[..start].rfind('\n').map(|i| i + 1).unwrap_or(start);
    let end_off = pos + needle.len();
    let mut end = text[end_off..]
        .find('\n')
        .map(|i| end_off + i + 1)
        .unwrap_or(text.len());
    if let Some(i) = text[end..].find('\n') {
        end += i + 1;
    }
    text[start..end.min(text.len())].to_string()
}

pub struct BashTool;

#[async_trait]
impl Tool for BashTool {
    fn name(&self) -> &str {
        "Bash"
    }
    fn description(&self) -> &str {
        "Run a shell command (persistent working directory); background:true runs it as a job (see JobOutput/JobKill)."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "Shell command to run with bash -c."},
                "timeout_ms": {"type": "integer", "description": "Kill the command after this many milliseconds (default 120000 or settings toolTimeouts.Bash, max 600000). Not applied to background jobs."},
                "description": {"type": "string", "description": "Short human-readable note about what the command does."},
                "background": {"type": "boolean", "description": "Run as a background job: returns a job id immediately; use JobOutput to read its output and JobKill to stop it. Use for servers, watchers and long builds/tests."},
                "run_in_background": {"type": "boolean", "description": "Same as background."}
            },
            "required": ["command"],
            "additionalProperties": false
        })
    }
    fn is_read_only(&self) -> bool {
        false
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(cmd_str) = arg_str(&args, "command") else {
            return missing("command");
        };
        let timeout_ms = args
            .get("timeout_ms")
            .and_then(|v| v.as_u64())
            .or(ctx.tool_timeout_ms.filter(|t| *t > 0))
            .unwrap_or(BASH_DEFAULT_TIMEOUT_MS)
            .clamp(1, 600_000);
        let flag = |k: &str| args.get(k).and_then(|v| v.as_bool()).unwrap_or(false);
        let background = flag("background") || flag("run_in_background");
        let cwd = ctx.cwd();

        let shell = zen_core::resolve_shell("bash");
        if background {
            return match crate::jobs::start_job(
                cmd_str,
                &cwd,
                &ctx.env,
                &ctx.scratch_dir(),
                ctx.api_key_env.as_deref(),
                &crate::sandbox::SandboxConfig::from_tool_context(ctx),
            ) {
                Ok(j) => ToolOutput::ok(format!(
                    "Started background job {} (pid {}). Output is logged to {}. Read new output with \
                     JobOutput {{\"job_id\":\"{}\"}} (add wait_ms to wait for it to finish); stop it with JobKill.",
                    j.id,
                    j.pid.unwrap_or(0),
                    j.log.display(),
                    j.id
                )),
                Err(e) => ToolOutput::err(format!("Error: {}", e)),
            };
        }

        let marker = "__ZEN_PWD_8f3a__";

        let wrapped = match shell.kind {
            zen_core::ShellKind::Posix => format!(
                "{{ {cmd_str}\n}} 2>&1\n__zen_exit=$?\nprintf '\\n{marker}%s\\n' \"$PWD\"\nexit $__zen_exit"
            ),
            zen_core::ShellKind::PowerShell => {
                format!("& {{ {cmd_str} }} 2>&1; exit $LASTEXITCODE")
            }
            zen_core::ShellKind::Cmd => format!("({cmd_str}) 2>&1"),
        };
        let mut command = tokio::process::Command::new(&shell.program);
        command
            .args(shell.args(&wrapped))
            .current_dir(&cwd)
            .envs(ctx.env.iter())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        for name in zen_core::all_api_key_env_names(ctx.api_key_env.as_deref()) {
            command.env_remove(name);
        }
        // Own process group so abort/timeout can kill the whole tree
        // (embed-seam step 4); kill_on_drop alone only reaches the shell.
        #[cfg(unix)]
        command.process_group(0);

        // Phase 2 #12: the OS-level sandbox is the single enforcement
        // point for child processes. A failure to apply it refuses the
        // spawn instead of running unsandboxed.
        if let Err(e) = crate::sandbox::apply_to_command(
            &mut command,
            &crate::sandbox::SandboxConfig::from_tool_context(ctx),
        ) {
            return ToolOutput::err(format!("Error: sandbox: {e}"));
        }

        let child = match command.spawn() {
            Ok(c) => c,
            Err(e) => return ToolOutput::err(format!("Error: failed to start bash: {}", e)),
        };

        let pid = child.id();
        let fut = async {
            let mut child = child;
            let mut stdout_pipe = child.stdout.take();
            let read_out = async {
                let mut buf = Vec::new();
                if let Some(p) = stdout_pipe.as_mut() {
                    let _ = p.read_to_end(&mut buf).await;
                }
                buf
            };
            let (out_bytes, status) = tokio::join!(read_out, child.wait());
            (out_bytes, status)
        };

        enum BashEnd {
            Done(Vec<u8>, std::io::Result<std::process::ExitStatus>),
            TimedOut,
            Aborted,
        }
        let end = tokio::select! {
            (out_bytes, status) = fut => BashEnd::Done(out_bytes, status),
            _ = tokio::time::sleep(Duration::from_millis(timeout_ms)) => BashEnd::TimedOut,
            _ = ctx.abort.aborted() => BashEnd::Aborted,
        };
        match end {
            BashEnd::TimedOut => {
                crate::jobs::kill_tree(pid);
                ToolOutput::err(format!(
                    "Error: command timed out after {} ms and was killed",
                    timeout_ms
                ))
            }
            BashEnd::Aborted => {
                crate::jobs::kill_tree(pid);
                ToolOutput::err("[tool call aborted by user]")
            }
            BashEnd::Done(out_bytes, status) => {
                let status = match status {
                    Ok(s) => s,
                    Err(e) => return ToolOutput::err(format!("Error waiting for bash: {}", e)),
                };
                let mut combined = String::from_utf8_lossy(&out_bytes).to_string();

                if let Some(pos) = combined.rfind(marker) {
                    let after = &combined[pos + marker.len()..];
                    let (new_pwd, rest) = match after.find('\n') {
                        Some(nl) => (&after[..nl], &after[nl + 1..]),
                        None => (after, ""),
                    };
                    let new_pwd = new_pwd.trim();
                    if !new_pwd.is_empty() {
                        let p = native_shell_path(new_pwd);
                        if p.is_dir() {
                            // Issue #321: the persistent shell cwd must
                            // never leave the workspace root, or the
                            // Landlock write set would follow it outside.
                            let canon = canonicalize_lenient(&p);
                            let root = canonicalize_lenient(&ctx.workspace_root());
                            if canon == root || canon.starts_with(&root) {
                                *lock_or_recover(&ctx.cwd, "cwd") = canon;
                            }
                        }
                    }
                    combined = format!("{}{}", &combined[..pos], rest);
                }

                let combined = combined.trim_end_matches('\n').to_string();
                let code = status.code().unwrap_or(-1);
                let body = spill_output(&combined, BASH_MAX_CHARS, ctx);
                if status.success() {
                    ToolOutput::ok(body)
                } else if code == 126 {
                    // 126 is the shell's "command cannot execute": inside
                    // the sandbox that means Landlock denied the real
                    // binary's path (issue #254). Name the location so
                    // the failure is diagnosable instead of bare.
                    let path_var = std::env::var("PATH").unwrap_or_default();
                    ToolOutput::err(format!(
                        "Exit code {}\n{}\n{}",
                        code,
                        body,
                        crate::sandbox::exit_126_hint(cmd_str, &path_var)
                    ))
                } else {
                    ToolOutput::err(format!("Exit code {}\n{}", code, body))
                }
            }
        }
    }
}

pub struct GlobTool;

#[async_trait]
impl Tool for GlobTool {
    fn name(&self) -> &str {
        "Glob"
    }
    fn description(&self) -> &str {
        "Find files by glob pattern (e.g. '**/*.rs'); skips ignored dirs, newest first, max 1000 paths."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Glob pattern such as '**/*.rs' or '*.toml'."},
                "path": {"type": "string", "description": "Directory to search in (defaults to the working directory)."}
            },
            "required": ["pattern"],
            "additionalProperties": false
        })
    }
    fn is_read_only(&self) -> bool {
        true
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(pattern) = arg_str(&args, "pattern") else {
            return missing("pattern");
        };
        let cwd = ctx.cwd();
        let base = match arg_str(&args, "path") {
            Some(p) => resolve_path(&cwd, p),
            None => cwd.clone(),
        };
        if !base.exists() {
            return ToolOutput::err(format!(
                "Error: directory does not exist: {}",
                base.display()
            ));
        }
        let matcher = match globset::GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()
        {
            Ok(g) => g.compile_matcher(),
            Err(e) => return ToolOutput::err(format!("Error: invalid glob pattern: {}", e)),
        };
        let rules = load_ignore_rules(&base);
        let matches = glob_paths(&base, &matcher, &rules, !pattern.contains('/'), 1000);
        if matches.is_empty() {
            return ToolOutput::ok("No files matched");
        }
        ToolOutput::ok(
            matches
                .iter()
                .map(|(p, _)| p.to_string_lossy().to_string())
                .collect::<Vec<_>>()
                .join("\n"),
        )
    }
}

type Matches = Vec<(PathBuf, std::time::SystemTime)>;

fn glob_paths(
    base: &Path,
    matcher: &globset::GlobMatcher,
    rules: &[zen_core::gitignore::IgnoreRule],
    match_file_name: bool,
    cap: usize,
) -> Matches {
    let mut out: Matches = Vec::new();
    let walker = walkdir::WalkDir::new(base).into_iter().filter_entry(|e| {
        let name = e.file_name().to_string_lossy();
        if name == ".git" || name == "target" || name == "node_modules" {
            return false;
        }
        if e.file_type().is_dir() {
            !is_ignored(rules, e.path(), true)
        } else {
            !is_ignored(rules, e.path(), false)
        }
    });
    for entry in walker.flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let full = entry.path();
        let rel = full.strip_prefix(base).unwrap_or(full);
        let file_name = Path::new(full.file_name().unwrap_or_default());
        let hit = matcher.is_match(rel) || (match_file_name && matcher.is_match(file_name));
        if !hit {
            continue;
        }
        let mtime = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        out.push((rel.to_path_buf(), mtime));
    }
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out.truncate(cap);
    out
}

pub struct GrepTool;

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        "Grep"
    }
    fn description(&self) -> &str {
        "Search file contents with a regex (ripgrep if installed); modes: files_with_matches, content, count."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Regular expression to search for."},
                "path": {"type": "string", "description": "File or directory to search (defaults to the working directory)."},
                "glob": {"type": "string", "description": "Only search files matching this glob, e.g. '*.rs'."},
                "type": {"type": "string", "description": "Only search files of this ripgrep file type, e.g. 'rust'."},
                "output_mode": {"type": "string", "enum": ["files_with_matches", "content", "count"], "description": "Result style (default files_with_matches)."},
                "-i": {"type": "boolean", "description": "Case-insensitive search."},
                "-n": {"type": "boolean", "description": "Prefix content matches with line numbers."},
                "-A": {"type": "integer", "description": "Lines of trailing context."},
                "-B": {"type": "integer", "description": "Lines of leading context."},
                "-C": {"type": "integer", "description": "Lines of context on both sides."},
                "head_limit": {"type": "integer", "description": "Maximum number of result lines (default 250)."}
            },
            "required": ["pattern"],
            "additionalProperties": false
        })
    }
    fn is_read_only(&self) -> bool {
        true
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(pattern) = arg_str(&args, "pattern") else {
            return missing("pattern");
        };
        let cwd = ctx.cwd();
        let target = match arg_str(&args, "path") {
            Some(p) => resolve_path(&cwd, p),
            None => cwd.clone(),
        };
        if !target.exists() {
            return ToolOutput::err(format!("Error: path does not exist: {}", target.display()));
        }
        let glob = arg_str(&args, "glob").map(|s| s.to_string());
        let ftype = arg_str(&args, "type").map(|s| s.to_string());
        let mode = arg_str(&args, "output_mode")
            .unwrap_or("files_with_matches")
            .to_string();
        let case_insensitive = args.get("-i").and_then(|v| v.as_bool()).unwrap_or(false);
        let line_numbers = args.get("-n").and_then(|v| v.as_bool()).unwrap_or(false);
        let mut after = args.get("-A").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let mut before = args.get("-B").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        if let Some(c) = args.get("-C").and_then(|v| v.as_u64()) {
            after = c as usize;
            before = c as usize;
        }
        let head_limit = args
            .get("head_limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(250)
            .max(1) as usize;

        if !matches!(mode.as_str(), "files_with_matches" | "content" | "count") {
            return ToolOutput::err(format!(
                "Error: output_mode must be files_with_matches, content or count (got '{}')",
                mode
            ));
        }

        let (pattern, literal_note) = match regex::Regex::new(pattern) {
            Ok(_) => (pattern.to_string(), None),
            Err(e) => (
                regex::escape(pattern),
                Some(literal_fallback_note(pattern, &e.to_string())),
            ),
        };

        let with_note = |s: String| -> ToolOutput {
            match &literal_note {
                Some(n) if s.trim().is_empty() || s.trim() == "No matches found" => {
                    ToolOutput::err(format!(
                        "Error: invalid regex, and no literal matches either. {}",
                        n
                    ))
                }
                Some(n) => ToolOutput::ok(format!("{}\n{}", n, s)),
                None => ToolOutput::ok(s),
            }
        };
        if rg_available() {
            match run_rg(
                &target,
                &cwd,
                &pattern,
                &mode,
                case_insensitive,
                line_numbers,
                before,
                after,
                glob.as_deref(),
                ftype.as_deref(),
                head_limit,
            )
            .await
            {
                Ok(s) => return with_note(s),

                Err(RgError::BadPattern(msg)) => return ToolOutput::err(msg),
                Err(RgError::Spawn) => {}
            }
        }
        let builtin = regex::RegexBuilder::new(&pattern)
            .case_insensitive(case_insensitive)
            .build();
        let re = match builtin {
            Ok(r) => r,
            Err(e) => return ToolOutput::err(format!("Error: invalid regex: {}", e)),
        };
        with_note(search_builtin(
            &target,
            &cwd,
            &re,
            &mode,
            line_numbers,
            before,
            after,
            glob.as_deref(),
            head_limit,
        ))
    }
}

fn literal_fallback_note(pattern: &str, err: &str) -> String {
    let first = err
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with("error:"))
        .unwrap_or("")
        .trim();
    let why = first.strip_prefix("error:").unwrap_or(first).trim();
    if why.is_empty() {
        format!(
            "[zen: '{}' is not a valid regex; searched for it as literal text]",
            pattern
        )
    } else {
        format!(
            "[zen: '{}' is not a valid regex ({}); searched for it as literal text]",
            pattern, why
        )
    }
}

enum RgError {
    Spawn,
    BadPattern(String),
}

fn rg_available() -> bool {
    use std::sync::OnceLock;
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        std::process::Command::new("rg")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    })
}

#[allow(clippy::too_many_arguments)] // floor-guard: params-struct refactor deferred
async fn run_rg(
    target: &Path,
    cwd: &Path,
    pattern: &str,
    mode: &str,
    case_insensitive: bool,
    line_numbers: bool,
    before: usize,
    after: usize,
    glob: Option<&str>,
    ftype: Option<&str>,
    head_limit: usize,
) -> Result<String, RgError> {
    let mut cmd = tokio::process::Command::new("rg");
    cmd.arg("--color").arg("never");
    if case_insensitive {
        cmd.arg("-i");
    }
    if glob.is_some() || ftype.is_some() {
        cmd.arg("--no-ignore-vcs");
    }
    match mode {
        "files_with_matches" => {
            cmd.arg("-l");
        }
        "count" => {
            cmd.arg("-c");
        }
        _ => {
            if line_numbers {
                cmd.arg("--line-number");
            }
            if before > 0 {
                cmd.arg("-B").arg(before.to_string());
            }
            if after > 0 {
                cmd.arg("-A").arg(after.to_string());
            }
        }
    }
    if let Some(g) = glob {
        cmd.arg("-g").arg(g);
    }
    if let Some(t) = ftype {
        cmd.arg("-t").arg(t);
    }
    cmd.arg("--").arg(pattern).arg(target);
    cmd.current_dir(cwd);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let out = tokio::time::timeout(Duration::from_secs(60), cmd.output())
        .await
        .map_err(|_| RgError::Spawn)?
        .map_err(|_| RgError::Spawn)?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();

    if out.status.code() == Some(2) {
        let msg = stderr.trim();
        if msg.contains("regex") || msg.contains("pattern") {
            return Err(RgError::BadPattern(format!(
                "Error: invalid regex: {}",
                msg
            )));
        }
    }
    Ok(truncate_lines(
        &normalize_paths(&stdout, target, cwd),
        head_limit,
    ))
}

fn normalize_paths(text: &str, target: &Path, cwd: &Path) -> String {
    if !target.is_absolute() {
        return text.to_string();
    }
    let prefix = format!("{}/", target.display());
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let rel = line
            .strip_prefix(&prefix)
            .map(|rest| {
                let base = target.strip_prefix(cwd).unwrap_or(target);
                if base.as_os_str().is_empty() {
                    rest.to_string()
                } else {
                    format!("{}/{}", base.display(), rest)
                }
            })
            .unwrap_or_else(|| line.to_string());
        out.push_str(&rel);
        out.push('\n');
    }
    out
}

fn truncate_lines(text: &str, head_limit: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= head_limit {
        return text.to_string();
    }
    let mut out = lines[..head_limit].join("\n");
    out.push_str(&format!(
        "\n... [{} more matching lines not shown]",
        lines.len() - head_limit
    ));
    out
}

#[allow(clippy::too_many_arguments)] // floor-guard: params-struct refactor deferred
pub fn search_builtin(
    target: &Path,
    cwd: &Path,
    re: &Regex,
    mode: &str,
    line_numbers: bool,
    before: usize,
    after: usize,
    glob: Option<&str>,
    head_limit: usize,
) -> String {
    let glob_matcher = glob.and_then(|g| {
        globset::GlobBuilder::new(g)
            .build()
            .ok()
            .map(|g| g.compile_matcher())
    });
    let base = if target.is_dir() {
        target
    } else {
        target.parent().unwrap_or(cwd)
    };
    let rules = load_ignore_rules(base);

    let mut files: Vec<PathBuf> = Vec::new();
    if target.is_file() {
        files.push(target.to_path_buf());
    } else {
        let walker = walkdir::WalkDir::new(target).into_iter().filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            if name == ".git" || name == "target" || name == "node_modules" {
                return false;
            }
            if e.file_type().is_dir() {
                !is_ignored(&rules, e.path(), true)
            } else {
                !is_ignored(&rules, e.path(), false)
            }
        });
        for entry in walker.flatten() {
            if !entry.file_type().is_file() {
                continue;
            }
            if let Some(m) = &glob_matcher {
                let rel = entry.path().strip_prefix(base).unwrap_or(entry.path());
                let name = Path::new(entry.file_name());
                if !m.is_match(rel) && !m.is_match(name) {
                    continue;
                }
            }
            files.push(entry.path().to_path_buf());
        }
        files.sort();
    }

    let display = |p: &Path| -> String {
        p.strip_prefix(cwd)
            .unwrap_or(p)
            .to_string_lossy()
            .to_string()
    };

    let mut out_lines: Vec<String> = Vec::new();
    let mut total_matches = 0usize;
    for file in &files {
        let Ok(content) = std::fs::read(file) else {
            continue;
        };
        if content.contains(&0u8) {
            continue;
        }
        let text = String::from_utf8_lossy(&content);
        let lines: Vec<&str> = text.lines().collect();
        let mut hits: Vec<usize> = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            if re.is_match(line) {
                hits.push(i);
            }
        }
        if hits.is_empty() {
            continue;
        }
        total_matches += hits.len();
        match mode {
            "files_with_matches" => out_lines.push(display(file)),
            "count" => out_lines.push(format!("{}:{}", display(file), hits.len())),
            _ => {
                let mut shown = vec![false; lines.len()];
                for &h in &hits {
                    let lo = h.saturating_sub(before);
                    let hi = (h + after + 1).min(lines.len());
                    for s in shown.iter_mut().take(hi).skip(lo) {
                        *s = true;
                    }
                }
                for (i, line) in lines.iter().enumerate() {
                    if !shown[i] {
                        continue;
                    }
                    let is_hit = hits.contains(&i);
                    let sep = if is_hit { ':' } else { '-' };
                    if line_numbers {
                        out_lines.push(format!("{}{}{}{}{}", display(file), sep, i + 1, sep, line));
                    } else if is_hit {
                        out_lines.push(format!("{}:{}", display(file), line));
                    } else {
                        out_lines.push(format!("{}-{}", display(file), line));
                    }
                }
            }
        }
        if out_lines.len() >= head_limit {
            break;
        }
    }

    if out_lines.is_empty() {
        return "No matches found".to_string();
    }
    let shown = out_lines.len();
    let mut text = out_lines[..shown.min(head_limit)].join("\n");
    if mode == "content" && total_matches > 0 && shown >= head_limit {
        text.push_str(&format!("\n... [truncated at {} lines]", head_limit));
    }
    text
}

pub struct WebFetchTool;

#[async_trait]
impl Tool for WebFetchTool {
    fn name(&self) -> &str {
        "WebFetch"
    }
    fn description(&self) -> &str {
        "Fetch a URL and return it as readable text (follows redirects, 10s timeout, 5MB cap)."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {"type": "string", "description": "Absolute http(s) URL to fetch."},
                "prompt": {"type": "string", "description": "What to look for on the page; recorded as a focus hint in the tool result."}
            },
            "required": ["url"],
            "additionalProperties": false
        })
    }
    fn is_read_only(&self) -> bool {
        false
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(url) = arg_str(&args, "url") else {
            return missing("url");
        };
        let prompt = arg_str(&args, "prompt").unwrap_or("").to_string();
        let url = upgrade_scheme(url);
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return ToolOutput::err(format!("Error: unsupported URL '{}'", url));
        }
        let allow_private = ctx.allow_private_network;

        let pinned = Arc::new(PinnedResolver::default());
        let client = match with_extra_roots(reqwest::Client::builder())
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(pinned.clone())
            .user_agent("Zen/0.1 (+https://example.invalid/zen)")
            .build()
        {
            Ok(c) => c,
            Err(e) => return ToolOutput::err(format!("Error: could not build HTTP client: {}", e)),
        };

        let mut url = url;
        let mut hops = 0u32;
        let resp = loop {
            if let Err(e) = check_fetch_target(&url, allow_private, &pinned).await {
                return ToolOutput::err(e);
            }
            let r = match client.get(&url).send().await {
                Ok(r) => r,
                Err(e) => return ToolOutput::err(format!("Error fetching {}: {}", url, e)),
            };
            if !r.status().is_redirection() {
                break r;
            }
            hops += 1;
            if hops > 10 {
                return ToolOutput::err(format!("Error: too many redirects fetching {}", url));
            }
            let loc = r
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            if loc.is_empty() {
                break r;
            }
            url = match join_redirect_url(&url, &loc) {
                Ok(u) => u,
                Err(e) => return ToolOutput::err(e),
            };
        };
        let status = resp.status();
        if !status.is_success() {
            return ToolOutput::err(format!("Error: {} returned HTTP {}", url, status.as_u16()));
        }
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let bytes = match read_capped(resp, WEBFETCH_MAX_BYTES).await {
            Ok(b) => b,
            Err(e) => return ToolOutput::err(format!("Error reading {}: {}", url, e)),
        };
        let raw = String::from_utf8_lossy(&bytes).to_string();
        let is_html = content_type.contains("html") || looks_like_html(&raw);
        let text = if is_html { html_to_text(&raw) } else { raw };
        let body = truncate_chars(&text, WEBFETCH_MAX_CHARS);
        let mut out = format!("URL: {}\nContent-Type: {}\n\n", url, content_type);
        if !prompt.is_empty() {
            out.push_str(&format!("(focus requested: {})\n\n", prompt));
        }
        out.push_str(&body);
        ToolOutput::ok(out)
    }
}

pub const WEBSEARCH_MAX_RESULTS: usize = 10;

pub const WEBSEARCH_SNIPPET_MAX_CHARS: usize = 500;

const WEBSEARCH_MAX_BYTES: usize = 1024 * 1024;

/// One web search hit: title, URL and a short snippet. The page itself is
/// never fetched; use `WebFetch` for that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

/// A search backend: it only knows its own endpoint and page layout. The
/// tool owns the HTTP client, timeout, redirects and the SSRF guard, so
/// swapping backends does not touch the tool.
pub trait SearchProvider: Send + Sync {
    fn search_url(&self, query: &str) -> Result<String, String>;
    fn parse_results(&self, html: &str, max_results: usize) -> Result<Vec<SearchResult>, String>;
}

/// Keyless DuckDuckGo HTML backend (`https://html.duckduckgo.com/html/`).
/// No API key, no account. The endpoint is unofficial: it may rate-limit or
/// change layout, and it answers bare-bones requests with a bot-check
/// ("anomaly") page, so the tool sends browser-like headers (see
/// `search_with_provider`).
pub struct DuckDuckGoHtml;

impl SearchProvider for DuckDuckGoHtml {
    fn search_url(&self, query: &str) -> Result<String, String> {
        let mut url = reqwest::Url::parse("https://html.duckduckgo.com/html/")
            .map_err(|e| format!("Error: cannot build search URL: {}", e))?;
        url.query_pairs_mut().append_pair("q", query);
        Ok(url.to_string())
    }

    fn parse_results(&self, html: &str, max_results: usize) -> Result<Vec<SearchResult>, String> {
        parse_ddg_html(html, max_results)
    }
}

pub struct WebSearchTool;

#[async_trait]
impl Tool for WebSearchTool {
    fn name(&self) -> &str {
        "WebSearch"
    }
    fn description(&self) -> &str {
        "Search the web and return titles, URLs and short snippets (keyless DuckDuckGo HTML, max 10 results, 10s timeout)."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Search query."},
                "count": {"type": "integer", "description": "Max results to return (default 10, max 10)."}
            },
            "required": ["query"],
            "additionalProperties": false
        })
    }
    fn is_read_only(&self) -> bool {
        false
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        search_with_provider(&DuckDuckGoHtml, args, ctx).await
    }
}

fn normalize_search_count(raw: Option<u64>) -> usize {
    match raw {
        None | Some(0) => WEBSEARCH_MAX_RESULTS,
        Some(n) => (n as usize).min(WEBSEARCH_MAX_RESULTS),
    }
}

async fn search_with_provider(
    provider: &dyn SearchProvider,
    args: Value,
    ctx: &ToolContext,
) -> ToolOutput {
    let Some(query) = arg_str(&args, "query")
        .map(str::trim)
        .filter(|q| !q.is_empty())
    else {
        return ToolOutput::err("Error: 'query' must not be empty".to_string());
    };
    // `query` borrows `args`; copy it before the await points below.
    let query = query.to_string();
    let count = normalize_search_count(args.get("count").and_then(|v| v.as_u64()));
    let url = match provider.search_url(&query) {
        Ok(u) => u,
        Err(e) => return ToolOutput::err(e),
    };
    if !url.starts_with("https://") {
        return ToolOutput::err(format!("Error: search URL must be https: {}", url));
    }
    let allow_private = ctx.allow_private_network;

    let pinned = Arc::new(PinnedResolver::default());
    let client = match with_extra_roots(reqwest::Client::builder())
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(pinned.clone())
        .user_agent("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36")
        .build()
    {
        Ok(c) => c,
        Err(e) => return ToolOutput::err(format!("Error: could not build HTTP client: {}", e)),
    };

    let resp = match fetch_with_redirects(&client, url, allow_private, &pinned).await {
        Ok(r) => r,
        Err(e) => return ToolOutput::err(e),
    };
    let bytes = match read_capped(resp, WEBSEARCH_MAX_BYTES).await {
        Ok(b) => b,
        Err(e) => return ToolOutput::err(format!("Error reading search results: {}", e)),
    };
    let html = String::from_utf8_lossy(&bytes).to_string();
    let results = match provider.parse_results(&html, count) {
        Ok(r) => r,
        Err(e) => return ToolOutput::err(e),
    };
    if results.is_empty() {
        return ToolOutput::err(
            "Error: search returned no results; the provider may have blocked the request, try again later"
                .to_string(),
        );
    }
    ToolOutput::ok(format_search_results(&results))
}

/// Fetch one URL, following at most 10 redirects, and fail on a non-success
/// status. The caller owns the https check and the provider parsing; this
/// only does the fetch loop so the redirect cap is testable against a local
/// server. `allow_private` is the tool context's SSRF setting, checked on
/// every hop.
async fn fetch_with_redirects(
    client: &reqwest::Client,
    mut url: String,
    allow_private: bool,
    pinned: &PinnedResolver,
) -> Result<reqwest::Response, String> {
    let mut hops = 0u32;
    let resp = loop {
        check_fetch_target(&url, allow_private, pinned).await?;
        let r = client
            .get(&url)
            .header(
                reqwest::header::ACCEPT,
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
            .header(reqwest::header::REFERER, "https://duckduckgo.com/")
            .send()
            .await
            .map_err(|e| format!("Error searching: {}", e))?;
        if !r.status().is_redirection() {
            break r;
        }
        hops += 1;
        if hops > 10 {
            return Err("Error: too many redirects searching".to_string());
        }
        let loc = r
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        if loc.is_empty() {
            break r;
        }
        url = join_redirect_url(&url, &loc)?;
    };
    let status = resp.status();
    if !status.is_success() {
        return Err(format!(
            "Error: search provider returned HTTP {}",
            status.as_u16()
        ));
    }
    Ok(resp)
}

/// Render search hits as numbered lines; a hit with no snippet prints no
/// snippet line.
fn format_search_results(results: &[SearchResult]) -> String {
    let mut out = String::new();
    for (i, r) in results.iter().enumerate() {
        out.push_str(&format!("{}. {}\n   {}\n", i + 1, r.title, r.url));
        if !r.snippet.is_empty() {
            out.push_str(&format!("   {}\n", r.snippet));
        }
    }
    out.trim_end().to_string()
}

/// Parse a DuckDuckGo HTML results page into at most `max_results` hits.
/// Titles and snippets are paired by document order (the page emits one
/// snippet per result, in the same order as the titles).
fn parse_ddg_html(html: &str, max_results: usize) -> Result<Vec<SearchResult>, String> {
    if html.contains("anomaly-modal") {
        return Err(
            "Error: the search provider served a bot-check page; try again later".to_string(),
        );
    }
    let titles = extract_ddg_anchors(html, "result__a");
    let snippets = extract_ddg_anchors(html, "result__snippet");
    let mut out = Vec::new();
    for (i, (href, title)) in titles.into_iter().enumerate() {
        if out.len() >= max_results {
            break;
        }
        let url = ddg_target_url(&href);
        let snippet = snippets
            .get(i)
            .map(|(_, s)| cap_snippet(s))
            .unwrap_or_default();
        out.push(SearchResult {
            title,
            url,
            snippet,
        });
    }
    Ok(out)
}

/// Extract (href, inner text) pairs for `<a ... class="<class>" ...>` anchors,
/// in document order.
fn extract_ddg_anchors(html: &str, class: &str) -> Vec<(String, String)> {
    let anchor = Regex::new(r#"(?is)<a\b([^>]*)>(.*?)</a>"#).expect("ddg anchor regex");
    let href = Regex::new(r#"(?i)\bhref="([^"]*)""#).expect("ddg href regex");
    let needle = format!("class=\"{}\"", class);
    let mut out = Vec::new();
    for cap in anchor.captures_iter(html) {
        let attrs = &cap[1];
        if !attrs.contains(&needle) {
            continue;
        }
        let Some(href) = href
            .captures(attrs)
            .and_then(|c| c.get(1).map(|m| m.as_str().to_string()))
        else {
            continue;
        };
        out.push((decode_entities(&href), ddg_text(&cap[2])));
    }
    out
}

/// Strip inner tags, decode entities and collapse whitespace in a DDG title
/// or snippet fragment.
fn ddg_text(fragment: &str) -> String {
    let tags = Regex::new(r"(?s)<[^>]*>").expect("ddg tag regex");
    let stripped = tags.replace_all(fragment, " ").to_string();
    let decoded = decode_numeric_entities(&decode_entities(&stripped));
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Decode numeric character references (`&#39;`, `&#x27;`) that
/// `decode_entities` does not cover.
fn decode_numeric_entities(s: &str) -> String {
    let re = Regex::new(r"&#(?:[xX]([0-9a-fA-F]+)|([0-9]+));").expect("numeric entity regex");
    re.replace_all(s, |cap: &regex::Captures| {
        let num = cap
            .get(1)
            .map(|m| (m.as_str(), 16))
            .or_else(|| cap.get(2).map(|m| (m.as_str(), 10)));
        match num
            .and_then(|(digits, radix)| u32::from_str_radix(digits, radix).ok())
            .and_then(char::from_u32)
        {
            Some(c) => c.to_string(),
            None => cap
                .get(0)
                .map(|m| m.as_str().to_string())
                .unwrap_or_default(),
        }
    })
    .to_string()
}

/// Resolve a DDG result link to the real target URL: result links point at
/// `duckduckgo.com/l/?uddg=<url-encoded target>`.
fn ddg_target_url(href: &str) -> String {
    let absolute = if let Some(rest) = href.strip_prefix("//") {
        format!("https://{}", rest)
    } else if href.starts_with("http://") || href.starts_with("https://") {
        href.to_string()
    } else {
        return href.to_string();
    };
    let Ok(url) = reqwest::Url::parse(&absolute) else {
        return href.to_string();
    };
    for (k, v) in url.query_pairs() {
        if k == "uddg" {
            return v.into_owned();
        }
    }
    absolute
}

fn cap_snippet(s: &str) -> String {
    let mut out: String = s.chars().take(WEBSEARCH_SNIPPET_MAX_CHARS).collect();
    if s.chars().count() > WEBSEARCH_SNIPPET_MAX_CHARS {
        out.push('…');
    }
    out
}

pub const WEBFETCH_MAX_BYTES: usize = 5 * 1024 * 1024;

pub const WEBFETCH_MAX_CHARS: usize = 100_000;

pub(crate) fn upgrade_scheme(url: &str) -> String {
    let t = url.trim();
    if let Some(rest) = t.strip_prefix("http://") {
        return format!("https://{}", rest);
    }
    t.to_string()
}

fn is_public_ip(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip {
        IpAddr::V4(v4) => {
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || (v4.octets()[0] == 100 && (v4.octets()[1] & 0b1100_0000) == 0b0100_0000))
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }

            let is_doc = v6.segments()[0] == 0x2001 && v6.segments()[1] == 0x0db8;
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || is_doc)
        }
    }
}

pub(crate) fn url_host_port(url: &str) -> (String, u16) {
    let default_port = if url.starts_with("https://") { 443 } else { 80 };
    let after_scheme = url.split("://").nth(1).unwrap_or(url);
    let host_port = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = host_port.split('@').next_back().unwrap_or(host_port);
    if let Some(rest) = host_port.strip_prefix('[')
        && let Some(end) = rest.find(']')
    {
        let host = &rest[..end];
        let port = rest[end + 1..]
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(default_port);
        return (host.to_string(), port);
    }
    match host_port.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => {
            (h.to_string(), p.parse().unwrap_or(default_port))
        }
        _ => (host_port.to_string(), default_port),
    }
}

fn join_redirect_url(base: &str, loc: &str) -> Result<String, String> {
    let base_url = reqwest::Url::parse(base)
        .map_err(|e| format!("Error: cannot parse URL '{}': {}", base, e))?;
    base_url
        .join(loc)
        .map(|u| u.to_string())
        .map_err(|e| format!("Error: bad redirect target '{}': {}", loc, e))
}

pub(crate) async fn check_fetch_target(
    url: &str,
    allow_private: bool,
    pinned: &PinnedResolver,
) -> Result<(), String> {
    let (host, port) = url_host_port(url);
    if host.is_empty() {
        return Err(format!("Error: cannot parse host from URL '{}'", url));
    }

    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        if !allow_private && !is_public_ip(ip) {
            return Err(format!(
                "Error: refusing to fetch non-public address '{}' (set allowPrivateNetwork to allow)",
                host
            ));
        }
        pinned.pin(&host, vec![std::net::SocketAddr::new(ip, port)]);
        return Ok(());
    }

    let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host(format!("{}:{}", host, port))
        .await
        .map_err(|e| format!("Error: cannot resolve host '{}': {}", host, e))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("Error: host '{}' resolved to no addresses", host));
    }
    if !allow_private {
        for addr in &addrs {
            if !is_public_ip(addr.ip()) {
                return Err(format!(
                    "Error: refusing to fetch '{}' (resolves to non-public address {}; set allowPrivateNetwork to allow)",
                    host,
                    addr.ip()
                ));
            }
        }
    }
    pinned.pin(&host, addrs);
    Ok(())
}

/// DNS resolver that only returns addresses the SSRF guard already validated.
///
/// `check_fetch_target` resolves the host, rejects any non-public address
/// (unless private networks are allowed), and pins the validated addresses
/// here. reqwest then connects to a pinned address instead of resolving the
/// hostname a second time, closing the DNS-rebinding TOCTOU between the check
/// and the connect: an attacker domain answering with TTL 0 can no longer
/// return a public IP to the check and a private IP to the connect. The URL
/// still carries the original hostname, so TLS SNI and the Host header are
/// unchanged; only the socket address comes from the pin.
///
/// A host that was never pinned is resolved normally. That path exists for
/// hosts reqwest resolves for its own plumbing, such as the egress proxy
/// when one is configured; every fetch target is pinned by the guard before
/// the connect, so a fetch target never takes the fallback path.
#[derive(Debug, Default)]
pub(crate) struct PinnedResolver {
    pinned: Mutex<HashMap<String, Vec<std::net::SocketAddr>>>,
}

impl PinnedResolver {
    pub(crate) fn pin(&self, host: &str, addrs: Vec<std::net::SocketAddr>) {
        if let Ok(mut map) = self.pinned.lock() {
            map.insert(host.to_ascii_lowercase(), addrs);
        }
    }
}

impl reqwest::dns::Resolve for PinnedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_ascii_lowercase();
        let addrs = self
            .pinned
            .lock()
            .ok()
            .and_then(|map| map.get(&host).cloned());
        Box::pin(async move {
            match addrs {
                Some(addrs) => Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs),
                None => {
                    let resolved: Vec<std::net::SocketAddr> =
                        tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
                    Ok(Box::new(resolved.into_iter()) as reqwest::dns::Addrs)
                }
            }
        })
    }
}

fn looks_like_html(s: &str) -> bool {
    let head = s
        .trim_start()
        .chars()
        .take(200)
        .collect::<String>()
        .to_lowercase();
    head.starts_with("<!doctype html") || head.starts_with("<html") || head.contains("<head>")
}

async fn read_capped(resp: reqwest::Response, cap: usize) -> anyhow::Result<Vec<u8>> {
    let mut stream = resp;
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.chunk().await? {
        if buf.len() + chunk.len() > cap {
            let room = cap.saturating_sub(buf.len());
            buf.extend_from_slice(&chunk[..room]);
            break;
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

fn with_extra_roots(mut b: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    if let Some(pem) = zen_core::extra_root_pem()
        && let Ok(certs) = reqwest::Certificate::from_pem_bundle(&pem)
    {
        for c in certs {
            b = b.add_root_certificate(c);
        }
    }
    b
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars).collect();
    out.push_str("\n... [truncated]");
    out
}

fn strip_tag(html: &str, tag: &str) -> String {
    let re = Regex::new(&format!(r"(?is)<{0}\b[^>]*>.*?</{0}\s*>", tag)).expect("strip-tag regex");
    re.replace_all(html, " ").to_string()
}

fn decode_entities(s: &str) -> String {
    s.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
}

pub fn html_to_text(html: &str) -> String {
    let mut s = html.to_string();

    let comment = Regex::new(r"(?s)<!--.*?-->").expect("comment regex");
    s = comment.replace_all(&s, " ").to_string();
    for tag in ["script", "style", "noscript", "svg", "head", "template"] {
        s = strip_tag(&s, tag);
    }

    let block = Regex::new(
        r"(?i)</?(p|div|br|li|ul|ol|tr|table|thead|tbody|h[1-6]|section|article|header|footer|nav|pre|blockquote|hr)\b[^>]*>",
    )
    .expect("block-tag regex");
    s = block.replace_all(&s, "\n").to_string();
    let tags = Regex::new(r"(?s)<[^>]*>").expect("tag regex");
    s = tags.replace_all(&s, " ").to_string();
    s = decode_entities(&s);

    let mut out = String::with_capacity(s.len());
    let mut blank = 0;
    for line in s.lines() {
        let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            blank += 1;
            if blank <= 1 && !out.is_empty() {
                out.push('\n');
            }
        } else {
            blank = 0;
            out.push_str(&collapsed);
            out.push('\n');
        }
    }
    out.trim().to_string()
}

pub struct TodoWriteTool;

#[async_trait]
impl Tool for TodoWriteTool {
    fn name(&self) -> &str {
        "TodoWrite"
    }
    fn description(&self) -> &str {
        "Replace the session task list; keep exactly one item in_progress."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "todos": {
                    "type": "array",
                    "description": "The complete task list (this replaces the previous one).",
                    "items": {
                        "type": "object",
                        "properties": {
                            "content": {"type": "string", "description": "What needs to be done."},
                            "status": {"type": "string", "enum": ["pending", "in_progress", "completed"]},
                            "activeForm": {"type": "string", "description": "Present-tense wording shown while the item is in progress."}
                        },
                        "required": ["content", "status"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["todos"],
            "additionalProperties": false
        })
    }
    fn is_read_only(&self) -> bool {
        true
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(arr) = args.get("todos").and_then(|v| v.as_array()) else {
            return missing("todos");
        };
        let mut items = Vec::new();
        for (i, raw) in arr.iter().enumerate() {
            let content = raw
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if content.is_empty() {
                return ToolOutput::err(format!("Error: todos[{}] is missing 'content'", i));
            }
            let status = raw
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("pending")
                .to_string();
            if !matches!(status.as_str(), "pending" | "in_progress" | "completed") {
                return ToolOutput::err(format!(
                    "Error: todos[{}] has invalid status '{}' (expected pending, in_progress or completed)",
                    i, status
                ));
            }
            let active_form = raw
                .get("activeForm")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            items.push(TodoItem {
                content,
                status,
                active_form,
            });
        }
        *lock_or_recover(&ctx.todos, "todos") = items.clone();
        ToolOutput::ok(render_todos(&items))
    }
}

pub fn render_todos(items: &[TodoItem]) -> String {
    if items.is_empty() {
        return "Todo list cleared (0 items).".to_string();
    }
    let mut out = String::new();
    for item in items {
        let (mark, label) = match item.status.as_str() {
            "completed" => ("[x]", item.content.clone()),
            "in_progress" => (
                "[>]",
                item.active_form
                    .clone()
                    .unwrap_or_else(|| item.content.clone()),
            ),
            _ => ("[ ]", item.content.clone()),
        };
        out.push_str(&format!("{} {}\n", mark, label));
    }
    let done = items.iter().filter(|i| i.status == "completed").count();
    out.push_str(&format!(
        "\n{} of {} done, {} in progress.",
        done,
        items.len(),
        items.iter().filter(|i| i.status == "in_progress").count()
    ));
    out
}

pub fn builtin_tools() -> Vec<std::sync::Arc<dyn Tool>> {
    vec![
        std::sync::Arc::new(ReadTool),
        std::sync::Arc::new(WriteTool),
        std::sync::Arc::new(EditTool),
        std::sync::Arc::new(MultiEditTool),
        std::sync::Arc::new(BashTool),
        std::sync::Arc::new(GlobTool),
        std::sync::Arc::new(GrepTool),
        std::sync::Arc::new(WebFetchTool),
        std::sync::Arc::new(WebSearchTool),
        std::sync::Arc::new(crate::browser::BrowserNavigateTool),
        std::sync::Arc::new(crate::browser::BrowserContentTool),
        std::sync::Arc::new(crate::browser::BrowserScreenshotTool),
        std::sync::Arc::new(crate::browser::BrowserWaitTool),
        std::sync::Arc::new(crate::browser::BrowserClickTool),
        std::sync::Arc::new(crate::browser::BrowserTypeTool),
        std::sync::Arc::new(crate::computer::ComputerScreenshotTool),
        std::sync::Arc::new(crate::computer::ComputerWindowsTool),
        std::sync::Arc::new(crate::computer::ComputerMoveTool),
        std::sync::Arc::new(crate::computer::ComputerClickTool),
        std::sync::Arc::new(crate::computer::ComputerScrollTool),
        std::sync::Arc::new(crate::computer::ComputerTypeTool),
        std::sync::Arc::new(crate::computer::ComputerKeyTool),
        std::sync::Arc::new(crate::computer::ComputerLaunchTool),
        std::sync::Arc::new(crate::computer::ComputerFocusTool),
        std::sync::Arc::new(crate::computer::ComputerCloseTool),
        std::sync::Arc::new(TodoWriteTool),
    ]
}

#[cfg(test)]
mod tests {
    #[test]
    fn ssrf_guard_rejects_ipv4_mapped_ipv6() {
        use std::net::IpAddr;
        assert!(!super::is_public_ip(
            "::ffff:127.0.0.1".parse::<IpAddr>().unwrap()
        ));
        assert!(!super::is_public_ip(
            "::ffff:10.0.0.1".parse::<IpAddr>().unwrap()
        ));
        assert!(!super::is_public_ip(
            "::ffff:169.254.169.254".parse::<IpAddr>().unwrap()
        ));
        assert!(super::is_public_ip(
            "::ffff:8.8.8.8".parse::<IpAddr>().unwrap()
        ));
    }

    use super::*;
    use serde_json::json;
    use std::io::{BufRead, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn tmpdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "zen-tools-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn ctx_for(dir: &Path) -> ToolContext {
        ToolContext::new(dir.to_path_buf(), "test-session")
    }

    #[tokio::test]
    async fn read_numbers_lines_and_pages() {
        let dir = tmpdir("read");
        let file = dir.join("a.txt");
        std::fs::write(&file, "alpha\nbeta\ngamma\ndelta\n").unwrap();
        let ctx = ctx_for(&dir);

        let out = ReadTool
            .call(json!({"file_path": "a.txt", "offset": 2, "limit": 2}), &ctx)
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("     2\tbeta"), "{}", out.content);
        assert!(out.content.contains("     3\tgamma"), "{}", out.content);
        assert!(!out.content.contains("alpha"));
        assert!(!out.content.contains("delta"));

        let canonical = canonicalize_lenient(&file);
        assert!(ctx.read_files.lock().unwrap().contains_key(&canonical));

        let err = ReadTool
            .call(json!({"file_path": "missing.txt"}), &ctx)
            .await;
        assert!(err.is_error);
        assert!(err.content.contains("missing.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn write_requires_prior_read_for_existing_file() {
        let dir = tmpdir("write");
        let existing = dir.join("e.txt");
        std::fs::write(&existing, "old").unwrap();
        let ctx = ctx_for(&dir);

        let denied = WriteTool
            .call(json!({"file_path": "e.txt", "content": "new"}), &ctx)
            .await;
        assert!(denied.is_error);
        assert!(
            denied.content.contains("has not been read"),
            "{}",
            denied.content
        );
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "old");

        ReadTool.call(json!({"file_path": "e.txt"}), &ctx).await;
        let ok = WriteTool
            .call(json!({"file_path": "e.txt", "content": "new"}), &ctx)
            .await;
        assert!(!ok.is_error, "{}", ok.content);
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "new");

        let created = WriteTool
            .call(
                json!({"file_path": "deep/nested/f.txt", "content": "hi"}),
                &ctx,
            )
            .await;
        assert!(!created.is_error, "{}", created.content);
        assert_eq!(
            std::fs::read_to_string(dir.join("deep/nested/f.txt")).unwrap(),
            "hi"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn edit_unique_replace_all_and_not_found() {
        let dir = tmpdir("edit");
        let file = dir.join("c.txt");
        std::fs::write(&file, "one\ntwo\none\n").unwrap();
        let ctx = ctx_for(&dir);
        ReadTool.call(json!({"file_path": "c.txt"}), &ctx).await;

        let nf = EditTool
            .call(
                json!({"file_path": "c.txt", "old_string": "zzz", "new_string": "x"}),
                &ctx,
            )
            .await;
        assert!(nf.is_error);
        assert!(nf.content.contains("not found"), "{}", nf.content);

        let amb = EditTool
            .call(
                json!({"file_path": "c.txt", "old_string": "one", "new_string": "ONE"}),
                &ctx,
            )
            .await;
        assert!(amb.is_error);
        assert!(amb.content.contains("occurs 2 times"), "{}", amb.content);

        let all = EditTool
            .call(
                json!({"file_path": "c.txt", "old_string": "one", "new_string": "ONE", "replace_all": true}),
                &ctx,
            )
            .await;
        assert!(!all.is_error, "{}", all.content);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "ONE\ntwo\nONE\n");

        let one = EditTool
            .call(
                json!({"file_path": "c.txt", "old_string": "two", "new_string": "TWO"}),
                &ctx,
            )
            .await;
        assert!(!one.is_error, "{}", one.content);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "ONE\nTWO\nONE\n");

        let same = EditTool
            .call(
                json!({"file_path": "c.txt", "old_string": "TWO", "new_string": "TWO"}),
                &ctx,
            )
            .await;
        assert!(same.is_error);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn edit_requires_prior_read() {
        let dir = tmpdir("edit-noread");
        std::fs::write(dir.join("x.txt"), "hello").unwrap();
        let ctx = ctx_for(&dir);
        let out = EditTool
            .call(
                json!({"file_path": "x.txt", "old_string": "hello", "new_string": "bye"}),
                &ctx,
            )
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("has not been read"), "{}", out.content);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bash_reports_exit_code_and_combines_output() {
        let dir = tmpdir("bash-out");
        let ctx = ctx_for(&dir);
        let ok = BashTool
            .call(json!({"command": "echo out; echo err 1>&2"}), &ctx)
            .await;
        assert!(!ok.is_error, "{}", ok.content);
        assert!(ok.content.contains("out"));
        assert!(ok.content.contains("err"));

        let bad = BashTool
            .call(json!({"command": "echo boom 1>&2; exit 3"}), &ctx)
            .await;
        assert!(bad.is_error);
        assert!(bad.content.contains("Exit code 3"), "{}", bad.content);
        assert!(bad.content.contains("boom"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A shell exit of 126 is the sandbox's "command cannot execute"
    /// signature (issue #254): the tool appends the hint naming the
    /// blocked location instead of returning the bare exit code.
    #[tokio::test]
    async fn bash_exit_126_appends_sandbox_hint() {
        let dir = tmpdir("bash-126");
        let ctx = ctx_for(&dir);
        let out = BashTool.call(json!({"command": "exit 126"}), &ctx).await;
        assert!(out.is_error);
        assert!(out.content.contains("Exit code 126"), "{}", out.content);
        assert!(
            out.content
                .contains("hint: exit 126 means the sandbox refused to execute a program"),
            "{}",
            out.content
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bash_cd_persists_between_calls() {
        // The commands below are POSIX (`mkdir -p`, `pwd`); without a
        // POSIX shell (e.g. a Windows machine without Git Bash) they
        // cannot run meaningfully, and the fallback shells have no PWD
        // tracking to persist a `cd`.
        if zen_core::resolve_shell("bash").kind != zen_core::ShellKind::Posix {
            return;
        }
        let dir = tmpdir("bash-cd");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let ctx = ctx_for(&dir);

        let first = tokio::time::timeout(
            Duration::from_secs(10),
            BashTool.call(json!({"command": "mkdir -p deeper && cd deeper"}), &ctx),
        )
        .await
        .expect("no hang");
        assert!(!first.is_error, "{}", first.content);
        assert_eq!(ctx.cwd(), canonicalize_lenient(&dir.join("deeper")));

        let second = tokio::time::timeout(
            Duration::from_secs(10),
            BashTool.call(json!({"command": "pwd"}), &ctx),
        )
        .await
        .expect("no hang");
        assert!(second.content.contains("deeper"), "{}", second.content);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bash_cd_outside_workspace_does_not_persist() {
        // Issue #321: a persistent `cd` outside the workspace must not
        // move the session cwd, or the Landlock write set would follow.
        if zen_core::resolve_shell("bash").kind != zen_core::ShellKind::Posix {
            return;
        }
        let dir = tmpdir("bash-cd-outside");
        let ctx = ctx_for(&dir);
        let before = ctx.cwd();

        let out = tokio::time::timeout(
            Duration::from_secs(10),
            BashTool.call(json!({"command": "cd /tmp"}), &ctx),
        )
        .await
        .expect("no hang");
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(ctx.cwd(), before, "cwd escaped the workspace root");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bash_timeout_kills_the_command() {
        let dir = tmpdir("bash-timeout");
        let ctx = ctx_for(&dir);
        let t0 = std::time::Instant::now();
        let out = tokio::time::timeout(
            Duration::from_secs(10),
            BashTool.call(json!({"command": "sleep 30", "timeout_ms": 300}), &ctx),
        )
        .await
        .expect("tool returned instead of hanging");
        assert!(out.is_error);
        assert!(out.content.contains("timed out"), "{}", out.content);
        assert!(t0.elapsed() < Duration::from_secs(5));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bash_truncates_middle_output() {
        let dir = tmpdir("bash-trunc");
        let ctx = ctx_for(&dir);
        let out = BashTool.call(json!({"command": "seq 1 40000"}), &ctx).await;

        assert!(
            out.content.contains("output too long") && out.content.contains("Full output saved to"),
            "no spill notice"
        );
        assert!(out.content.chars().count() <= BASH_MAX_CHARS + 400);

        assert!(
            out.content.starts_with('1'),
            "{}",
            &out.content[..20.min(out.content.len())]
        );
        assert!(out.content.trim_end().ends_with("40000"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncate_middle_keeps_head_and_tail() {
        let s: String = (1..=1000).map(|i| format!("line{}\n", i)).collect();
        let t = truncate_middle(&s, 100);
        assert!(t.chars().count() < s.chars().count());
        assert!(t.starts_with("line1\n"));
        assert!(t.trim_end().ends_with("line1000"));
        assert!(t.contains("truncated"));
        assert_eq!(truncate_middle("short", 100), "short");
    }

    #[tokio::test]
    async fn glob_sorts_by_mtime_desc_and_skips_ignored() {
        let dir = tmpdir("glob");
        std::fs::write(dir.join("old.rs"), "old").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(dir.join("new.rs"), "new").unwrap();
        std::fs::write(dir.join("skip.txt"), "x").unwrap();
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::write(dir.join("target/nope.rs"), "x").unwrap();
        std::fs::create_dir_all(dir.join("node_modules")).unwrap();
        std::fs::write(dir.join("node_modules/nope.rs"), "x").unwrap();
        std::fs::write(dir.join(".gitignore"), "ignored.rs\n").unwrap();
        std::fs::write(dir.join("ignored.rs"), "x").unwrap();
        let ctx = ctx_for(&dir);

        let out = GlobTool.call(json!({"pattern": "**/*.rs"}), &ctx).await;
        assert!(!out.is_error, "{}", out.content);
        let lines: Vec<&str> = out.content.lines().collect();
        assert_eq!(lines, vec!["new.rs", "old.rs"], "got: {}", out.content);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn grep_three_modes_builtin_walker() {
        let dir = tmpdir("grep");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "fn alpha() {}\nfn beta() {}\n").unwrap();
        std::fs::write(dir.join("src/b.rs"), "// nothing here\n").unwrap();
        std::fs::write(dir.join("src/c.txt"), "alpha again\n").unwrap();
        let ctx = ctx_for(&dir);
        let re = Regex::new("alpha").unwrap();

        let files = search_builtin(
            &dir,
            &dir,
            &re,
            "files_with_matches",
            false,
            0,
            0,
            Some("*.rs"),
            100,
        )
        .replace('\\', "/");
        assert!(files.contains("src/a.rs"), "{}", files);
        assert!(!files.contains("src/c.txt"), "{}", files);
        assert!(!files.contains("src/b.rs"), "{}", files);

        let content =
            search_builtin(&dir, &dir, &re, "content", true, 0, 0, None, 100).replace('\\', "/");
        assert!(content.contains("src/a.rs:1:fn alpha() {}"), "{}", content);

        let counts =
            search_builtin(&dir, &dir, &re, "count", false, 0, 0, None, 100).replace('\\', "/");
        assert!(counts.contains("src/a.rs:1"), "{}", counts);
        assert!(counts.contains("src/c.txt:1"), "{}", counts);

        let ci = GrepTool
            .call(
                json!({"pattern": "ALPHA", "-i": true, "glob": "*.rs"}),
                &ctx,
            )
            .await;
        assert!(!ci.is_error, "{}", ci.content);
        assert!(ci.content.contains("a.rs"), "{}", ci.content);

        let counted = GrepTool
            .call(json!({"pattern": "alpha", "output_mode": "count"}), &ctx)
            .await;
        assert!(counted.content.contains(":"), "{}", counted.content);

        let none = search_builtin(
            &dir,
            &dir,
            &Regex::new("zzzznope").unwrap(),
            "content",
            false,
            0,
            0,
            None,
            100,
        );
        assert_eq!(none, "No matches found");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn grep_invalid_regex_is_an_error() {
        let dir = tmpdir("grep-bad");
        let ctx = ctx_for(&dir);
        let out = GrepTool.call(json!({"pattern": "(unclosed"}), &ctx).await;
        assert!(out.is_error);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn html_to_text_strips_markup_and_scripts() {
        let html = r#"<html><head><title>T</title><style>.x{color:red}</style>
            </head><body><script>alert('bad')</script>
            <h1>Heading</h1><p>Hello&nbsp;world &amp; friends</p>
            <!-- comment --><div>Second   line</div></body></html>"#;
        let text = html_to_text(html);
        assert!(text.contains("Heading"), "{}", text);
        assert!(text.contains("Hello world & friends"), "{}", text);
        assert!(text.contains("Second line"), "{}", text);
        assert!(!text.contains("alert"), "{}", text);
        assert!(!text.contains("color:red"), "{}", text);
        assert!(!text.contains("<!--"), "{}", text);
        assert!(!text.contains("<p>"), "{}", text);
    }

    #[test]
    fn scheme_upgrade_and_truncate() {
        assert_eq!(
            upgrade_scheme("http://example.com/x"),
            "https://example.com/x"
        );
        assert_eq!(upgrade_scheme("https://example.com"), "https://example.com");
        assert!(looks_like_html("<!DOCTYPE html><p>x</p>"));
        assert!(!looks_like_html("{\"json\":true}"));
        assert!(truncate_chars("abcdef", 3).starts_with("abc"));
        assert_eq!(truncate_chars("abc", 10), "abc");
    }

    #[tokio::test]
    async fn todo_write_replaces_list_and_renders() {
        let dir = tmpdir("todo");
        let ctx = ctx_for(&dir);
        let out = TodoWriteTool
            .call(
                json!({"todos": [
                    {"content": "write code", "status": "in_progress", "activeForm": "writing code"},
                    {"content": "run tests", "status": "pending"},
                    {"content": "ship it", "status": "completed"}
                ]}),
                &ctx,
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("[>] writing code"), "{}", out.content);
        assert!(out.content.contains("[ ] run tests"), "{}", out.content);
        assert!(out.content.contains("[x] ship it"), "{}", out.content);
        assert!(out.content.contains("1 of 3 done"), "{}", out.content);
        assert_eq!(ctx.todos.lock().unwrap().len(), 3);

        TodoWriteTool
            .call(
                json!({"todos": [{"content": "only", "status": "pending"}]}),
                &ctx,
            )
            .await;
        assert_eq!(ctx.todos.lock().unwrap().len(), 1);
        assert_eq!(ctx.todos.lock().unwrap()[0].content, "only");

        let bad = TodoWriteTool
            .call(
                json!({"todos": [{"content": "x", "status": "bogus"}]}),
                &ctx,
            )
            .await;
        assert!(bad.is_error);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn builtin_tools_cover_the_spec_list() {
        let names: Vec<String> = builtin_tools()
            .iter()
            .map(|t| t.name().to_string())
            .collect();
        assert_eq!(
            names,
            vec![
                "Read",
                "Write",
                "Edit",
                "MultiEdit",
                "Bash",
                "Glob",
                "Grep",
                "WebFetch",
                "WebSearch",
                "browser_navigate",
                "browser_content",
                "browser_screenshot",
                "browser_wait",
                "browser_click",
                "browser_type",
                "computer_screenshot",
                "computer_windows",
                "computer_move",
                "computer_click",
                "computer_scroll",
                "computer_type",
                "computer_key",
                "computer_launch",
                "computer_focus",
                "computer_close",
                "TodoWrite"
            ]
        );
        let tools = builtin_tools();
        for t in &tools {
            assert_eq!(t.parameters_schema()["type"], "object");
            assert!(!t.description().is_empty());
        }
        let readonly = |n: &str| tools.iter().find(|t| t.name() == n).unwrap().is_read_only();
        assert!(
            readonly("Read")
                && readonly("Glob")
                && readonly("Grep")
                && readonly("TodoWrite")
                && readonly("browser_navigate")
                && readonly("browser_content")
                && readonly("browser_screenshot")
                && readonly("browser_wait")
                && readonly("computer_screenshot")
                && readonly("computer_windows")
        );
        assert!(
            !readonly("Write")
                && !readonly("Edit")
                && !readonly("MultiEdit")
                && !readonly("Bash")
                && !readonly("WebFetch")
                && !readonly("WebSearch")
                && !readonly("browser_click")
                && !readonly("browser_type")
                && !readonly("computer_move")
                && !readonly("computer_click")
                && !readonly("computer_scroll")
                && !readonly("computer_type")
                && !readonly("computer_key")
                && !readonly("computer_launch")
                && !readonly("computer_focus")
                && !readonly("computer_close")
        );
    }

    const DDG_SAMPLE: &str = r#"<html><body>
<div class="result">
<a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Ffirst&amp;rut=aaa">First &amp; Title</a>
<a class="result__snippet" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Ffirst&amp;rut=aaa">First snippet with &#x27;quotes&#x27; inside.</a>
</div>
<div class="result">
<a rel="nofollow" class="result__a" href="https://example.test/second">Second Title</a>
<a class="result__snippet" href="https://example.test/second">Second snippet.</a>
</div>
<div class="result">
<a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fthird">Third Title</a>
</div>
</body></html>"#;

    #[test]
    fn websearch_parses_ddg_html_results() {
        let results = parse_ddg_html(DDG_SAMPLE, 10).expect("parse sample");
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].title, "First & Title");
        assert_eq!(results[0].url, "https://example.com/first");
        assert_eq!(results[0].snippet, "First snippet with 'quotes' inside.");
        assert_eq!(results[1].url, "https://example.test/second");
        assert_eq!(results[1].snippet, "Second snippet.");
        assert_eq!(results[2].title, "Third Title");
        assert_eq!(results[2].url, "https://example.com/third");
        assert!(results[2].snippet.is_empty());
    }

    #[test]
    fn websearch_caps_results_and_snippets() {
        let mut html = String::from("<html><body>");
        for i in 0..12 {
            html.push_str(&format!(
                "<div class=\"result\"><a class=\"result__a\" href=\"https://example.test/{i}\">Title {i}</a>\
                 <a class=\"result__snippet\" href=\"https://example.test/{i}\">{}</a></div>",
                "s".repeat(600)
            ));
        }
        html.push_str("</body></html>");
        let results = parse_ddg_html(&html, 10).expect("parse many");
        assert_eq!(results.len(), 10);
        assert_eq!(results[0].title, "Title 0");
        assert_eq!(results[9].title, "Title 9");
        assert_eq!(results[0].snippet.chars().count(), 501);
        assert!(results[0].snippet.ends_with('…'));
    }

    #[test]
    fn websearch_rejects_anomaly_page() {
        let html = "<html><body><div class=\"anomaly-modal__check\">prove you are human</div></body></html>";
        assert!(parse_ddg_html(html, 10).is_err());
        assert!(
            parse_ddg_html("<html><body>no results here</body></html>", 10)
                .expect("empty page parses")
                .is_empty()
        );
    }

    #[test]
    fn websearch_count_normalization() {
        assert_eq!(normalize_search_count(None), 10);
        assert_eq!(normalize_search_count(Some(0)), 10);
        assert_eq!(normalize_search_count(Some(3)), 3);
        assert_eq!(normalize_search_count(Some(99)), 10);
    }

    #[tokio::test]
    async fn websearch_rejects_empty_query_without_network() {
        let dir = tmpdir("websearch-empty");
        let ctx = ctx_for(&dir);
        let out = WebSearchTool.call(json!({"query": "  "}), &ctx).await;
        assert!(out.is_error, "{}", out.content);
        let missing = WebSearchTool.call(json!({}), &ctx).await;
        assert!(missing.is_error, "{}", missing.content);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn websearch_max_bytes_is_one_mebibyte() {
        assert_eq!(WEBSEARCH_MAX_BYTES, 1_048_576);
    }

    #[test]
    fn websearch_search_url_encodes_query() {
        assert_eq!(
            DuckDuckGoHtml.search_url("hello world").unwrap(),
            "https://html.duckduckgo.com/html/?q=hello+world"
        );
    }

    #[test]
    fn websearch_trait_parse_results_returns_hits() {
        let results = DuckDuckGoHtml
            .parse_results(DDG_SAMPLE, 10)
            .expect("parse sample via trait");
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].title, "First & Title");
        assert_eq!(results[0].url, "https://example.com/first");
    }

    #[test]
    fn websearch_description_is_exact() {
        assert_eq!(
            WebSearchTool.description(),
            "Search the web and return titles, URLs and short snippets (keyless DuckDuckGo HTML, max 10 results, 10s timeout)."
        );
    }

    /// Stub backend whose search URL is whatever the test sets, so the
    /// https guard in `search_with_provider` is reachable without network.
    struct StubSearchProvider {
        url: String,
    }

    impl SearchProvider for StubSearchProvider {
        fn search_url(&self, _query: &str) -> Result<String, String> {
            Ok(self.url.clone())
        }
        fn parse_results(
            &self,
            _html: &str,
            _max_results: usize,
        ) -> Result<Vec<SearchResult>, String> {
            Ok(vec![SearchResult {
                title: "Stub".to_string(),
                url: "https://example.test/stub".to_string(),
                snippet: "Stub snippet.".to_string(),
            }])
        }
    }

    #[tokio::test]
    async fn websearch_rejects_http_search_url() {
        let dir = tmpdir("websearch-http");
        let ctx = ctx_for(&dir);
        let stub = StubSearchProvider {
            url: "http://127.0.0.1:9/search?q=x".to_string(),
        };
        let out = search_with_provider(&stub, json!({"query": "hello"}), &ctx).await;
        assert!(out.is_error, "{}", out.content);
        assert!(out.content.contains("must be https"), "{}", out.content);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn websearch_results_omit_empty_snippet_lines() {
        let results = vec![
            SearchResult {
                title: "First".to_string(),
                url: "https://example.test/first".to_string(),
                snippet: "First snippet.".to_string(),
            },
            SearchResult {
                title: "Second".to_string(),
                url: "https://example.test/second".to_string(),
                snippet: String::new(),
            },
        ];
        assert_eq!(
            format_search_results(&results),
            "1. First\n   https://example.test/first\n   First snippet.\n2. Second\n   https://example.test/second"
        );
    }

    #[test]
    fn websearch_parses_absolute_uddg_link() {
        let html = r#"<html><body><div class="result">
<a rel="nofollow" class="result__a" href="https://duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fabs">Abs Title</a>
</div></body></html>"#;
        let results = parse_ddg_html(html, 10).expect("parse absolute uddg");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].url, "https://example.com/abs");
    }

    #[test]
    fn websearch_snippet_exactly_at_cap_has_no_ellipsis() {
        let snippet = "s".repeat(500);
        let html = format!(
            "<html><body><div class=\"result\"><a class=\"result__a\" href=\"https://example.test/x\">T</a>\
             <a class=\"result__snippet\" href=\"https://example.test/x\">{}</a></div></body></html>",
            snippet
        );
        let results = parse_ddg_html(&html, 10).expect("parse exact cap");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].snippet.chars().count(), 500);
        assert!(!results[0].snippet.ends_with('…'));
    }

    /// One canned HTTP response served by the local test server.
    struct CannedResponse {
        status: u16,
        reason: &'static str,
        headers: Vec<(&'static str, String)>,
        body: &'static [u8],
    }

    fn redirect_response(location: &str) -> CannedResponse {
        CannedResponse {
            status: 302,
            reason: "Found",
            headers: vec![("Location", location.to_string())],
            body: b"",
        }
    }

    fn ok_response(body: &'static [u8]) -> CannedResponse {
        CannedResponse {
            status: 200,
            reason: "OK",
            headers: vec![("Content-Type", "text/html".to_string())],
            body,
        }
    }

    /// Serve the scripted responses in order (the last one repeats) on a
    /// loopback port, one request per connection. Returns the address and
    /// the request count. The serving thread is detached; it stops once the
    /// test process exits.
    fn spawn_canned_server(
        script: Vec<CannedResponse>,
    ) -> (std::net::SocketAddr, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("test server addr");
        let count = Arc::new(AtomicUsize::new(0));
        let served = Arc::clone(&count);
        std::thread::spawn(move || {
            for stream in listener.incoming().take(64) {
                let Ok(stream) = stream else { break };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                let mut reader = std::io::BufReader::new(stream);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) => break,
                        Ok(_) => {
                            if line == "\r\n" {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                    if line.len() > 8192 {
                        break;
                    }
                }
                let n = served.fetch_add(1, Ordering::SeqCst);
                let resp = script.get(n).or_else(|| script.last()).expect("script");
                let mut out = format!(
                    "HTTP/1.1 {} {}\r\nConnection: close\r\n",
                    resp.status, resp.reason
                );
                for (k, v) in &resp.headers {
                    out.push_str(&format!("{}: {}\r\n", k, v));
                }
                out.push_str(&format!("Content-Length: {}\r\n\r\n", resp.body.len()));
                let mut stream = reader.into_inner();
                let _ = stream.write_all(out.as_bytes());
                let _ = stream.write_all(resp.body);
                let _ = stream.flush();
            }
        });
        (addr, count)
    }

    fn fetch_test_client() -> (reqwest::Client, Arc<PinnedResolver>) {
        let pinned = Arc::new(PinnedResolver::default());
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(pinned.clone())
            .build()
            .expect("test client");
        (client, pinned)
    }

    #[tokio::test]
    async fn websearch_fetch_connects_to_pinned_address_without_dns() {
        // Regression test for the DNS-rebinding TOCTOU (#324): the client
        // must connect to the address the guard validated, never resolve the
        // hostname a second time. `pinned.invalid` does not exist in DNS,
        // so without the pinned resolver this fetch fails at name resolution.
        // The client skips the egress proxy so the proxy never has to
        // resolve the fake hostname either.
        let (addr, count) = spawn_canned_server(vec![ok_response(b"<html></html>")]);
        let pinned = Arc::new(PinnedResolver::default());
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(pinned.clone())
            .no_proxy()
            .build()
            .expect("test client");
        pinned.pin("pinned.invalid", vec![addr]);
        let resp = client
            .get(format!("http://pinned.invalid:{}/", addr.port()))
            .send()
            .await
            .expect("pinned fetch");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn check_fetch_target_rejects_literal_private_ip() {
        // Kills the mutants that flip the is_public_ip guard on the
        // literal-IP path (#324): without the guard a literal 127.0.0.1
        // fetch would pass the SSRF check.
        let pinned = PinnedResolver::default();
        let err = check_fetch_target("http://127.0.0.1:8080/", false, &pinned)
            .await
            .expect_err("literal private IP must be refused");
        assert!(err.contains("non-public"), "{}", err);
    }

    #[tokio::test]
    async fn check_fetch_target_rejects_hostname_resolving_to_private_ip() {
        // `localhost` resolves to a loopback address, so the DNS path must
        // refuse it too; otherwise the guard only protects literal IPs
        // (#324).
        let pinned = PinnedResolver::default();
        let err = check_fetch_target("http://localhost:8080/", false, &pinned)
            .await
            .expect_err("localhost must be refused");
        assert!(err.contains("non-public"), "{}", err);
    }

    #[tokio::test]
    async fn websearch_fetch_direct_200_needs_no_redirect() {
        let (addr, count) = spawn_canned_server(vec![ok_response(b"<html></html>")]);
        let (client, pinned) = fetch_test_client();
        let resp = fetch_with_redirects(&client, format!("http://{}/", addr), true, &pinned)
            .await
            .expect("direct 200");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn websearch_fetch_rejects_non_success_status() {
        let (addr, count) = spawn_canned_server(vec![CannedResponse {
            status: 404,
            reason: "Not Found",
            headers: vec![],
            body: b"nope",
        }]);
        let (client, pinned) = fetch_test_client();
        let err = fetch_with_redirects(&client, format!("http://{}/", addr), true, &pinned)
            .await
            .expect_err("404 must fail");
        assert!(err.contains("returned HTTP 404"), "{}", err);
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn websearch_fetch_follows_one_redirect() {
        let (addr, count) = spawn_canned_server(vec![
            redirect_response("/final"),
            ok_response(b"<html></html>"),
        ]);
        let (client, pinned) = fetch_test_client();
        let resp = fetch_with_redirects(&client, format!("http://{}/start", addr), true, &pinned)
            .await
            .expect("follow redirect");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn websearch_fetch_stops_after_ten_redirects() {
        // The server redirects for the first 15 requests, then answers 200,
        // so a mutant that never trips the cap still terminates.
        let mut script = Vec::new();
        for _ in 0..15 {
            script.push(redirect_response("/loop"));
        }
        script.push(ok_response(b"<html></html>"));
        let (addr, count) = spawn_canned_server(script);
        let (client, pinned) = fetch_test_client();
        let err = fetch_with_redirects(&client, format!("http://{}/loop", addr), true, &pinned)
            .await
            .expect_err("endless redirects must fail");
        assert!(err.contains("too many redirects"), "{}", err);
        assert_eq!(count.load(Ordering::SeqCst), 11);
    }

    /// Live check against the real DuckDuckGo HTML endpoint. Ignored by
    /// default: CI has no network. Run with
    /// `ZEN_LIVE_WEBSEARCH=1 cargo test -p zen-tools -- --ignored websearch_live`.
    #[tokio::test]
    // floor-guard: live test cần mạng DuckDuckGo, chạy tay bằng ZEN_LIVE_WEBSEARCH=1
    #[ignore]
    async fn websearch_live_returns_results() {
        if std::env::var("ZEN_LIVE_WEBSEARCH").as_deref() != Ok("1") {
            return;
        }
        let dir = tmpdir("websearch-live");
        let ctx = ctx_for(&dir);
        let out = WebSearchTool
            .call(json!({"query": "Rust programming language"}), &ctx)
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("http"), "{}", out.content);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn r7_edit_and_write_refuse_a_file_changed_since_read() {
        let dir = tmpdir("stale");
        let file = dir.join("s.txt");
        std::fs::write(&file, "hello\n").unwrap();
        let ctx = ctx_for(&dir);
        ReadTool.call(json!({"file_path": "s.txt"}), &ctx).await;
        std::fs::write(&file, "hello world\n").unwrap();

        let e = EditTool
            .call(
                json!({"file_path": "s.txt", "old_string": "hello", "new_string": "bye"}),
                &ctx,
            )
            .await;
        assert!(
            e.is_error && e.content.contains("changed on disk"),
            "{}",
            e.content
        );
        let w = WriteTool
            .call(json!({"file_path": "s.txt", "content": "x"}), &ctx)
            .await;
        assert!(
            w.is_error && w.content.contains("changed on disk"),
            "{}",
            w.content
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "hello world\n");

        ReadTool.call(json!({"file_path": "s.txt"}), &ctx).await;
        for (o, n) in [("hello", "bye"), ("world", "moon")] {
            let ok = EditTool
                .call(
                    json!({"file_path": "s.txt", "old_string": o, "new_string": n}),
                    &ctx,
                )
                .await;
            assert!(!ok.is_error, "{}", ok.content);
        }
        let ok = WriteTool
            .call(json!({"file_path": "s.txt", "content": "final\n"}), &ctx)
            .await;
        assert!(!ok.is_error, "{}", ok.content);
        let ok = EditTool
            .call(
                json!({"file_path": "s.txt", "old_string": "final", "new_string": "done"}),
                &ctx,
            )
            .await;
        assert!(!ok.is_error, "{}", ok.content);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "done\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn r7_edit_indent_fallback_and_closest_match_on_miss() {
        let dir = tmpdir("fuzzy");
        let file = dir.join("m.py");
        std::fs::write(&file, "def f():\n\tif x:\n\t\treturn 1\n\treturn 0\n").unwrap();
        let ctx = ctx_for(&dir);
        ReadTool.call(json!({"file_path": "m.py"}), &ctx).await;

        let ok = EditTool
            .call(json!({"file_path": "m.py", "old_string": "    if x:\n        return 1", "new_string": "    if x:\n        return 2"}), &ctx)
            .await;
        assert!(!ok.is_error, "{}", ok.content);
        assert!(
            ok.content.contains("indentation"),
            "the result says a fallback was used: {}",
            ok.content
        );
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "def f():\n\tif x:\n\t\treturn 2\n\treturn 0\n"
        );

        let miss = EditTool
            .call(
                json!({"file_path": "m.py", "old_string": "return 9", "new_string": "return 3"}),
                &ctx,
            )
            .await;
        assert!(miss.is_error);
        assert!(
            miss.content.contains("not found") && miss.content.contains("return 2"),
            "{}",
            miss.content
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn r7_multiedit_is_all_or_nothing() {
        let dir = tmpdir("multi");
        let file = dir.join("t.rs");
        std::fs::write(&file, "let a = 1;\nlet b = 2;\nlet c = 3;\n").unwrap();
        let ctx = ctx_for(&dir);

        let unread = MultiEditTool
            .call(
                json!({"file_path": "t.rs", "edits": [{"old_string": "1", "new_string": "9"}]}),
                &ctx,
            )
            .await;
        assert!(
            unread.is_error && unread.content.contains("has not been read"),
            "{}",
            unread.content
        );
        ReadTool.call(json!({"file_path": "t.rs"}), &ctx).await;

        let failed = MultiEditTool
            .call(
                json!({"file_path": "t.rs", "edits": [
                    {"old_string": "a = 1", "new_string": "a = 10"},
                    {"old_string": "zzz", "new_string": "q"},
                    {"old_string": "c = 3", "new_string": "c = 30"}
                ]}),
                &ctx,
            )
            .await;
        assert!(
            failed.is_error && failed.content.contains("edit 2 of 3"),
            "{}",
            failed.content
        );
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "let a = 1;\nlet b = 2;\nlet c = 3;\n"
        );

        let ok = MultiEditTool
            .call(
                json!({"file_path": "t.rs", "edits": [
                    {"old_string": "a = 1", "new_string": "a = 10"},
                    {"old_string": "a = 10;\nlet b", "new_string": "a = 10;\nlet bb"},
                    {"old_string": "let", "new_string": "const", "replace_all": true}
                ]}),
                &ctx,
            )
            .await;
        assert!(!ok.is_error, "{}", ok.content);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "const a = 10;\nconst bb = 2;\nconst c = 3;\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn r8_edit_that_breaks_python_is_not_written() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = tmpdir("synguard");
        let file = dir.join("g.py");
        std::fs::write(&file, "def f(x):\n    return x + 1\n").unwrap();
        let ctx = ctx_for(&dir);
        ReadTool.call(json!({"file_path": "g.py"}), &ctx).await;
        let bad = EditTool
            .call(json!({"file_path": "g.py", "old_string": "return x + 1", "new_string": "return (x + 1"}), &ctx)
            .await;
        assert!(
            bad.is_error && bad.content.contains("NOT applied"),
            "{}",
            bad.content
        );
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "def f(x):\n    return x + 1\n"
        );
        let ok = EditTool
            .call(json!({"file_path": "g.py", "old_string": "return x + 1", "new_string": "return x + 2"}), &ctx)
            .await;
        assert!(!ok.is_error, "{}", ok.content);
        let w = WriteTool
            .call(
                json!({"file_path": "h.py", "content": "def broken(:\n"}),
                &ctx,
            )
            .await;
        assert!(w.is_error && !dir.join("h.py").exists(), "{}", w.content);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bash_abort_returns_fast_with_aborted_message() {
        let dir = tmpdir("bash-abort");
        let ctx = ctx_for(&dir);
        let abort = ctx.abort.clone();
        let run = tokio::spawn(async move {
            BashTool
                .call(json!({"command": "sleep 60", "timeout_ms": 60000}), &ctx)
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        abort.abort();
        let out = tokio::time::timeout(std::time::Duration::from_secs(5), run)
            .await
            .expect("Bash must return promptly after abort")
            .unwrap();
        assert!(out.is_error);
        assert_eq!(out.content, "[tool call aborted by user]");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_abort_kills_grandchild_processes() {
        let dir = tmpdir("bash-abort-tree");
        let pidfile = dir.join("grandchild.pid");
        let ctx = ctx_for(&dir);
        let abort = ctx.abort.clone();
        let cmd = format!(
            "sleep 60 & echo $! > {}; wait",
            pidfile.display()
        );
        let run = tokio::spawn(async move {
            BashTool
                .call(json!({"command": cmd, "timeout_ms": 60000}), &ctx)
                .await
        });
        // Wait for the grandchild to exist and record its pid.
        let mut pid: Option<u32> = None;
        for _ in 0..50 {
            if let Ok(text) = std::fs::read_to_string(&pidfile) {
                if let Ok(n) = text.trim().parse::<u32>() {
                    pid = Some(n);
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let pid = pid.expect("grandchild pid file must appear");
        abort.abort();
        let out = tokio::time::timeout(std::time::Duration::from_secs(5), run)
            .await
            .expect("Bash must return promptly after abort")
            .unwrap();
        assert!(out.is_error);
        // The grandchild must be dead: kill -0 fails once the process is
        // gone (allow a short reap window).
        let mut dead = false;
        for _ in 0..30 {
            let alive = std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !alive {
                dead = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(dead, "grandchild sleep (pid {pid}) must be killed by abort");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_timeout_kills_grandchild_processes() {
        let dir = tmpdir("bash-timeout-tree");
        let pidfile = dir.join("grandchild.pid");
        let ctx = ctx_for(&dir);
        let cmd = format!(
            "sleep 60 & echo $! > {}; wait",
            pidfile.display()
        );
        let out = BashTool
            .call(json!({"command": cmd, "timeout_ms": 800}), &ctx)
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("timed out"), "{}", out.content);
        let pid: u32 = std::fs::read_to_string(&pidfile)
            .expect("grandchild pid file must exist")
            .trim()
            .parse()
            .expect("pid file holds a number");
        let mut dead = false;
        for _ in 0..30 {
            let alive = std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !alive {
                dead = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(dead, "grandchild sleep (pid {pid}) must be killed by timeout");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
