use crate::HOOK_OUTPUT_LIMIT;
use crate::skills::{Frontmatter, discover_skill_entries, split_frontmatter};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashSource {
    Command,

    Skill,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SlashCommand {
    pub name: String,
    pub description: Option<String>,
    pub argument_hint: Option<String>,
    pub allowed_tools: Vec<String>,
    pub model: Option<String>,
    pub disable_model_invocation: bool,

    pub body: String,

    pub path: PathBuf,
    pub source: SlashSource,
}

impl SlashCommand {
    fn from_parts(
        name: String,
        fm: Frontmatter,
        body: String,
        path: PathBuf,
        source: SlashSource,
    ) -> Self {
        let get = |k: &str| fm.extra.get(k).filter(|v| !v.is_empty()).cloned();
        Self {
            name,
            description: fm.description.clone().filter(|d| !d.is_empty()),
            argument_hint: get("argument-hint").or_else(|| get("argument_hint")),
            allowed_tools: fm.allowed_tools.clone(),
            model: get("model").filter(|m| m != "inherit"),
            disable_model_invocation: fm.disable_model_invocation,
            body,
            path,
            source,
        }
    }

    pub fn skill_dir(&self) -> Option<PathBuf> {
        match self.source {
            SlashSource::Skill => self.path.parent().map(Path::to_path_buf),
            SlashSource::Command => None,
        }
    }
}

pub struct ExpandContext<'a> {
    pub project_dir: PathBuf,

    pub session_id: String,

    pub allow_shell: Option<&'a (dyn Fn(&str) -> bool + Send + Sync)>,
}

fn parse_bool(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "1" | "on" => Some(true),
        "false" | "no" | "0" | "off" => Some(false),
        _ => None,
    }
}

/// Maximum directory depth `collect_md` descends into a commands tree.
/// Bounds session-start discovery against absurdly deep (non-cyclic)
/// directory trees; see issue #388.
const COLLECT_MD_MAX_DEPTH: usize = 16;

fn collect_md(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    let mut visited = HashSet::new();
    // Canonical root: the walk must never escape it through a symlink
    // (issue #388 follow-up: `loop -> ..` used to let `.zen/*.md` leak
    // in as commands named `loop/<name>`).
    let root_key = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    collect_md_inner(root, &root_key, dir, out, &mut visited, 0);
}

fn collect_md_inner(
    root: &Path,
    root_key: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
    visited: &mut HashSet<PathBuf>,
    depth: usize,
) {
    if depth > COLLECT_MD_MAX_DEPTH {
        return;
    }
    // A directory reached through different symlinks canonicalizes to the
    // same path, so a symlink cycle revisits an already-seen directory
    // instead of recursing forever (issue #388: `loop -> ..` inside
    // `.zen/commands` used to overflow the stack at session start).
    // Fall back to the raw path when canonicalization fails; `read_dir`
    // below then fails the same way it did before this change.
    let key = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    // Never walk outside the commands tree: a symlink to a parent (or
    // anywhere else) is skipped, so sibling files cannot leak in.
    if !key.starts_with(root_key) {
        return;
    }
    if !visited.insert(key) {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    paths.sort();
    for p in paths {
        if p.is_dir() {
            collect_md_inner(root, root_key, &p, out, visited, depth + 1);
        } else if p.extension().is_some_and(|x| x == "md") {
            let rel = p.strip_prefix(root).unwrap_or(&p).with_extension("");
            let name = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().to_string())
                .collect::<Vec<_>>()
                .join(":");
            if !name.is_empty() {
                out.push((name, p));
            }
        }
    }
}

pub fn discover_custom_commands(
    cwd: &Path,
    home: Option<&Path>,
    trusted: bool,
) -> Vec<SlashCommand> {
    let (out, warnings) = discover_custom_commands_with_warnings(cwd, home, trusted);
    for w in warnings {
        eprintln!("{w}");
    }
    out
}

/// Like [`discover_custom_commands`], but returns the collision warnings
/// instead of printing them, so tests can assert on them. A warning is
/// produced whenever a discovered command name overwrites an existing
/// one (issue #415): two `.md` files can map to the same name (e.g.
/// `a/b.md` and a file literally named `a:b.md` both become `a:b`), and
/// a project command can overwrite a user command of the same name. The
/// later file still wins — project over user, later in sorted walk order
/// within one tree — but the shadowing is no longer silent.
pub fn discover_custom_commands_with_warnings(
    cwd: &Path,
    home: Option<&Path>,
    trusted: bool,
) -> (Vec<SlashCommand>, Vec<String>) {
    let home_dir = home.map(Path::to_path_buf).or_else(dirs::home_dir);
    let mut roots = Vec::new();
    if let Some(h) = &home_dir {
        roots.push(h.join(".zen").join("commands"));
    }
    // Issue #330: project commands load only in a trusted folder;
    // a cloned repository must not smuggle prompt text in through
    // its own slash commands.
    if trusted {
        roots.push(cwd.join(".zen").join("commands"));
    }
    let mut out: Vec<SlashCommand> = Vec::new();
    let mut warnings = Vec::new();
    for root in roots {
        let mut files = Vec::new();
        collect_md(&root, &root, &mut files);
        for (name, path) in files {
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            let (fm, body) = split_frontmatter(&raw);
            let cmd = SlashCommand::from_parts(
                name,
                fm.unwrap_or_default(),
                body,
                path,
                SlashSource::Command,
            );
            if let Some(prev) = out.iter().find(|c| c.name == cmd.name) {
                warnings.push(format!(
                    "zen: warning: command '{}' from {} shadows {}",
                    cmd.name,
                    cmd.path.display(),
                    prev.path.display()
                ));
            }
            out.retain(|c| c.name != cmd.name);
            out.push(cmd);
        }
    }
    (out, warnings)
}

pub fn discover_slash_commands(
    cwd: &Path,
    home: Option<&Path>,
    trusted: bool,
) -> Vec<SlashCommand> {
    let mut out = discover_custom_commands(cwd, home, trusted);
    for (info, fm) in discover_skill_entries(cwd, home, trusted) {
        let user_invocable = fm
            .extra
            .get("user-invocable")
            .or_else(|| fm.extra.get("user_invocable"))
            .and_then(|v| parse_bool(v))
            .unwrap_or(true);
        out.retain(|c| c.name != info.name);
        if !user_invocable {
            continue;
        }
        out.push(SlashCommand::from_parts(
            info.name,
            fm,
            info.body,
            info.path,
            SlashSource::Skill,
        ));
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

pub fn find_slash_command(
    cwd: &Path,
    home: Option<&Path>,
    trusted: bool,
    name: &str,
) -> Option<SlashCommand> {
    discover_slash_commands(cwd, home, trusted)
        .into_iter()
        .find(|c| c.name == name)
}

/// Error parsing slash-command arguments in [`split_args`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitArgsError {
    /// A single or double quote was opened but never closed.
    UnterminatedQuote(char),
    /// A backslash at the end of the input had nothing to escape.
    TrailingBackslash,
}

impl std::fmt::Display for SplitArgsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnterminatedQuote(q) => write!(f, "unterminated {q} quote in arguments"),
            Self::TrailingBackslash => write!(f, "trailing backslash in arguments"),
        }
    }
}

impl std::error::Error for SplitArgsError {}

pub fn split_args(args: &str) -> Result<Vec<String>, SplitArgsError> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut has = false;
    let mut quote: Option<char> = None;
    let mut chars = args.chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') | (None, '\\') => match chars.next() {
                Some(n) => {
                    cur.push(n);
                    has = true;
                }
                None => return Err(SplitArgsError::TrailingBackslash),
            },
            (Some(_), c) => cur.push(c),
            (None, '"') | (None, '\'') => {
                quote = Some(c);
                has = true;
            }
            (None, c) if c.is_whitespace() => {
                if has {
                    out.push(std::mem::take(&mut cur));
                    has = false;
                }
            }
            (None, c) => {
                cur.push(c);
                has = true;
            }
        }
    }
    if let Some(q) = quote {
        return Err(SplitArgsError::UnterminatedQuote(q));
    }
    if has {
        out.push(cur);
    }
    Ok(out)
}

/// Substitute `$N` / `$ARGUMENTS` / `$ARGUMENTS[i]` placeholders in `body`.
///
/// The loop is driven by `str::split('$')`, so it terminates by
/// construction: each segment after the first follows exactly one `$`,
/// and segments never contain `$`, so nothing is ever re-scanned. The
/// previous `rest`-slicing loop could not terminate if the cursor ever
/// failed to advance past the `$` (cargo-mutants timeouts at the
/// `pos + 1` cursor: `* 1` re-scanned the same `$` forever).
fn substitute_args(body: &str, args: &str) -> Result<(String, bool), SplitArgsError> {
    let parts = split_args(args)?;
    let nth = |i: usize| parts.get(i).cloned().unwrap_or_default();
    let mut out = String::with_capacity(body.len());
    let mut used = false;
    let mut first = true;
    for segment in body.split('$') {
        if first {
            out.push_str(segment);
            first = false;
            continue;
        }
        if let Some(tail) = segment.strip_prefix("ARGUMENTS") {
            if let Some(idx_part) = tail.strip_prefix('[') {
                if let Some(close) = idx_part.find(']')
                    && let Ok(i) = idx_part[..close].trim().parse::<usize>()
                {
                    out.push_str(&nth(i));
                    used = true;
                    out.push_str(&idx_part[close + 1..]);
                    continue;
                }
                // Issue #405: a malformed `$ARGUMENTS[...]` stays
                // literally unexpanded instead of falling through to the
                // full-args expansion, which would emit the args and then
                // the literal bracket text too.
                out.push('$');
                out.push_str(segment);
                continue;
            }
            out.push_str(args);
            used = true;
            out.push_str(tail);
            continue;
        }
        let mut digits = segment.chars();
        if let Some(d) = digits.next().filter(char::is_ascii_digit)
            && !segment[1..].starts_with(|c: char| c.is_ascii_digit())
        {
            out.push_str(&nth(d as usize - '0' as usize));
            used = true;
            out.push_str(&segment[1..]);
            continue;
        }
        out.push('$');
        out.push_str(segment);
    }
    Ok((out, used))
}

fn resolve_ref(raw: &str, base: &Path) -> Option<PathBuf> {
    let p = if let Some(rest) = raw.strip_prefix("~/") {
        dirs::home_dir()?.join(rest)
    } else {
        let p = PathBuf::from(raw);
        if p.is_absolute() { p } else { base.join(p) }
    };
    // Issue #444: confine the resolved file to the project directory and
    // apply the gitignore rules. The old code returned any readable file:
    // an absolute path, a `..` escape or `~/` could pull secrets from
    // outside the project into the model context. Canonicalizing both
    // sides also stops symlinks from escaping the project.
    let root = std::fs::canonicalize(base).ok()?;
    let canon = std::fs::canonicalize(&p).ok()?;
    if !canon.starts_with(&root) || !canon.is_file() {
        return None;
    }
    let rules = zen_core::gitignore::load_ignore_rules(&root);
    if zen_core::gitignore::is_ignored(&rules, &canon, false) {
        return None;
    }
    Some(canon)
}

/// Default timeout for `!`...`` shell blocks in slash commands, in seconds.
/// Matches the hook default timeout (`hooks.rs`, issue #392): a shell block
/// must never hang the turn forever.
const SLASH_SHELL_TIMEOUT_SECS: u64 = 60;

/// Grace period for an output-reader thread to deliver what a finished
/// shell block wrote. Bounds the wait when a background grandchild keeps
/// the pipes open after the direct child exits.
const SHELL_READER_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Max bytes read for one output stream of a shell block, or for an inlined
/// `@path` file: enough to hold `HOOK_OUTPUT_LIMIT` chars of any UTF-8 text
/// (4 bytes per char at most). Anything past this is drained and discarded
/// so a streaming command cannot grow memory without bound.
const CAPPED_READ_LIMIT: usize = HOOK_OUTPUT_LIMIT * 4;

/// Truncate `s` to `HOOK_OUTPUT_LIMIT` chars, appending a note when anything
/// was dropped. `exact` says whether `s` holds the complete input: when
/// false the true total is unknown (the input was cut short while reading),
/// so the note omits the total instead of stating a wrong one.
fn cap_text(s: &str, label: &str, exact: bool) -> String {
    let count = s.chars().count();
    if count <= HOOK_OUTPUT_LIMIT && exact {
        return s.to_string();
    }
    let head: String = s.chars().take(HOOK_OUTPUT_LIMIT).collect();
    if exact {
        format!("{head}\n[{label} truncated: {HOOK_OUTPUT_LIMIT} of {count} chars shown]")
    } else {
        format!("{head}\n[{label} truncated: first {HOOK_OUTPUT_LIMIT} chars shown]")
    }
}

/// Read a file for `@path` inlining, capped at `HOOK_OUTPUT_LIMIT` chars
/// (issue #392). Reads at most `CAPPED_READ_LIMIT + 1` bytes, so a huge file
/// never lands fully in memory.
///
/// TOCTOU (issue #444): `resolve_ref` checked the path, but the file
/// could be replaced by a symlink to outside before this open. The file
/// is opened through `open_file_inside_project`, which binds the
/// containment check to the descriptor actually read, so a swap in
/// between cannot redirect the read outside `root`.
fn read_inline_file(p: &Path, root: &Path) -> Option<String> {
    use std::io::Read;
    let mut file = zen_core::fs::open_file_inside_project(p, root)?;
    let mut buf = Vec::new();
    file.by_ref()
        .take(CAPPED_READ_LIMIT as u64 + 1)
        .read_to_end(&mut buf)
        .ok()?;
    let hit_byte_limit = buf.len() > CAPPED_READ_LIMIT;
    if hit_byte_limit {
        buf.truncate(CAPPED_READ_LIMIT);
    }
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if hit_byte_limit && text.ends_with('\u{FFFD}') {
        // The byte cut split a multi-byte char; drop the replacement char so
        // the kept text ends on a real char boundary.
        text.pop();
    }
    Some(cap_text(&text, "file content", !hit_byte_limit))
}

/// Drain one piped stream on a thread, keeping at most `CAPPED_READ_LIMIT`
/// bytes; further bytes are read and discarded so the child never blocks on
/// a full pipe. The kept bytes and whether any bytes were discarded arrive
/// on the returned channel when the stream reaches EOF.
fn spawn_drain<R: std::io::Read + Send + 'static>(
    mut pipe: R,
) -> std::sync::mpsc::Receiver<(Vec<u8>, bool)> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut buf = [0u8; 8192];
        let mut cut_short = false;
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let room = CAPPED_READ_LIMIT.saturating_sub(kept.len());
                    let take = n.min(room);
                    kept.extend_from_slice(&buf[..take]);
                    if take < n {
                        cut_short = true;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = tx.send((kept, cut_short));
    });
    rx
}

/// Collect one drained stream, waiting at most the grace period. A stream
/// whose reader is still blocked (a background grandchild holding the pipe
/// open) yields empty output instead of hanging the turn; the returned flag
/// is true when the stream was cut short or may be incomplete.
fn collect_drain(rx: std::sync::mpsc::Receiver<(Vec<u8>, bool)>) -> (String, bool) {
    match rx.recv_timeout(SHELL_READER_GRACE) {
        Ok((bytes, cut_short)) => (String::from_utf8_lossy(&bytes).into_owned(), cut_short),
        Err(_) => (String::new(), true),
    }
}

/// Run one `!`...`` shell block with a timeout and a bounded capture (issue
/// #392). Returns the block's replacement text: stdout (plus stderr and the
/// exit code on failure), capped at `HOOK_OUTPUT_LIMIT` chars, or a timeout
/// / spawn-failure note. Killing the child on timeout only kills the direct
/// `sh` process; a compound command's grandchildren may linger until they
/// exit on their own (same as hooks).
fn run_shell_block(cmd: &str, ctx: &ExpandContext<'_>, timeout: std::time::Duration) -> String {
    use std::process::{Command, Stdio};
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(cmd)
        .current_dir(&ctx.project_dir)
        .env("ZEN_PROJECT_DIR", &ctx.project_dir)
        .env("ZEN_SESSION_ID", &ctx.session_id)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Issue #694: shell blocks run command text from project files;
    // strip provider keys from the inherited env, like hooks (#390).
    for name in zen_core::all_api_key_env_names(None) {
        command.env_remove(name);
    }
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => return format!("(failed to run `{cmd}`: {e})"),
    };
    let stdout_rx = child.stdout.take().map(spawn_drain);
    let stderr_rx = child.stderr.take().map(spawn_drain);
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    // Reader threads are left detached: they exit when the
                    // pipes close, or stay blocked if a grandchild holds
                    // the pipes open; either way the turn is not stuck.
                    return format!("(timed out after {}s: `{cmd}`)", timeout.as_secs());
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return format!("(failed to run `{cmd}`: {e})");
            }
        }
    };
    let (mut s, stdout_cut) = stdout_rx.map(collect_drain).unwrap_or_default();
    let (err, stderr_cut) = stderr_rx.map(collect_drain).unwrap_or_default();
    if !status.success() {
        if !err.trim().is_empty() {
            if !s.is_empty() && !s.ends_with('\n') {
                s.push('\n');
            }
            s.push_str(err.trim_end());
        }
        s.push_str(&format!("\n(exit {})", status.code().unwrap_or(-1)));
    }
    let exact = !stdout_cut && !stderr_cut;
    cap_text(&s, "shell output", exact)
        .trim_end_matches('\n')
        .to_string()
}

/// Inline `@file` references in `text` (issue #404 area).
///
/// The loop is a plain `for` over `char_indices`, so it terminates by
/// construction: an inlined token is skipped with `skip_until`, and no
/// manual byte cursor exists that could stall. The previous
/// `while i != len` loop hung when its `i += c.len_utf8()` advance was
/// mutated away (cargo-mutants timeout), and its `<` bound was an
/// equivalent mutant (the loop invariant made `<` and `<=` identical),
/// so the loop is gone entirely instead of being excluded.
fn inline_files(text: &str, base: &Path) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_ws = true;
    let mut skip_until = 0;
    for (i, c) in text.char_indices() {
        if i < skip_until {
            continue;
        }
        if c == '@' && prev_ws {
            let end = text[i + 1..]
                .find(|ch: char| ch.is_whitespace())
                .map(|e| i + 1 + e)
                .unwrap_or(text.len());
            let token = &text[i + 1..end];

            let trimmed = token.trim_end_matches([',', '.', ';', ':', ')', '!', '?']);
            if !trimmed.is_empty()
                && let Some(content) =
                    resolve_ref(trimmed, base).and_then(|p| read_inline_file(&p, base))
            {
                out.push_str(content.trim_end_matches('\n'));
                out.push_str(&token[trimmed.len()..]);
                skip_until = end;
                prev_ws = false;
                continue;
            }
        }
        out.push(c);
        prev_ws = c.is_whitespace();
    }
    out
}

fn run_shell_blocks(text: &str, ctx: &ExpandContext<'_>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("!`") {
        let after = &rest[pos + 2..];
        let Some(close) = after.find('`') else { break };
        out.push_str(&rest[..pos]);
        let cmd = &after[..close];
        let allowed = ctx.allow_shell.is_some_and(|f| f(cmd));
        if cmd.trim().is_empty() {
            out.push_str(&rest[pos..pos + 2 + close + 1]);
        } else if !allowed {
            out.push_str(&format!("!`{}` (not run: permission denied)", cmd));
        } else {
            let timeout = std::time::Duration::from_secs(SLASH_SHELL_TIMEOUT_SECS);
            out.push_str(&run_shell_block(cmd, ctx, timeout));
        }
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    out
}

pub fn expand_command(
    cmd: &SlashCommand,
    args: &str,
    ctx: &ExpandContext<'_>,
) -> Result<String, SplitArgsError> {
    let mut body = cmd.body.clone();
    if let Some(dir) = cmd.skill_dir() {
        body = body.replace("${ZEN_SKILL_DIR}", &dir.display().to_string());
    }
    body = body
        .replace("${ZEN_PROJECT_DIR}", &ctx.project_dir.display().to_string())
        .replace("${ZEN_SESSION_ID}", &ctx.session_id);
    let (mut body, used) = substitute_args(&body, args)?;
    if !used && !args.trim().is_empty() {
        let trimmed = body.trim_end().len();
        body.truncate(trimmed);
        body.push_str(&format!("\n\nARGUMENTS: {}", args.trim()));
    }
    let body = inline_files(&body, &ctx.project_dir);
    Ok(run_shell_blocks(&body, ctx))
}

pub fn expand_slash_prompt(
    prompt: &str,
    cwd: &Path,
    home: Option<&Path>,
    trusted: bool,
    ctx: &ExpandContext<'_>,
) -> Result<Option<(SlashCommand, String)>, SplitArgsError> {
    let trimmed = prompt.trim_start();
    let Some(rest) = trimmed.strip_prefix('/') else {
        return Ok(None);
    };
    let mut it = rest.splitn(2, char::is_whitespace);
    let name = it.next().unwrap_or("");
    if name.is_empty() {
        return Ok(None);
    }
    let args = it.next().unwrap_or("").trim();
    let Some(cmd) = find_slash_command(cwd, home, trusted, name) else {
        return Ok(None);
    };
    let text = expand_command(&cmd, args, ctx)?;
    Ok(Some((cmd, text)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;
    use std::fs;

    #[cfg(unix)]
    #[test]
    fn shell_block_strips_provider_keys() {
        // Issue #694: shell blocks run command text from project
        // files; provider keys must not reach them.
        let dir = std::env::temp_dir();
        // SAFETY: tests in this module do not read ZEN_API_KEY; the
        // var is removed again before the test ends.
        unsafe { std::env::set_var("ZEN_API_KEY", "sk-secret") };
        let out = run_shell_block(
            "echo A=[$ZEN_API_KEY]",
            &ctx(&dir),
            std::time::Duration::from_secs(10),
        );
        unsafe { std::env::remove_var("ZEN_API_KEY") };
        assert!(out.contains("A=[]"), "{out}");
        assert!(!out.contains("sk-secret"), "{out}");
    }

    fn ctx(dir: &Path) -> ExpandContext<'static> {
        ExpandContext {
            project_dir: dir.to_path_buf(),
            session_id: "sess-1".into(),
            allow_shell: None,
        }
    }

    fn cmd(body: &str) -> SlashCommand {
        SlashCommand {
            name: "t".into(),
            description: None,
            argument_hint: None,
            allowed_tools: vec![],
            model: None,
            disable_model_invocation: false,
            body: body.into(),
            path: PathBuf::from("/x/t.md"),
            source: SlashSource::Command,
        }
    }

    fn write(p: &Path, s: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    }

    #[test]
    fn c5_2_discovery_subdir_namespace_frontmatter_and_project_override() {
        let tmp = TempDir::new();
        let home = tmp.path().join("home");
        let proj = tmp.path().join("proj");
        write(&home.join(".zen/commands/hello.md"), "USER $ARGUMENTS");
        write(&home.join(".zen/commands/only-user.md"), "u");
        write(&proj.join(".zen/commands/hello.md"), "PROJECT $ARGUMENTS");
        write(
            &proj.join(".zen/commands/git/commit.md"),
            "---\ndescription: Commit\nargument-hint: [msg]\nallowed-tools: Bash(git *), Read\nmodel: m-x\ndisable-model-invocation: true\n---\nCommit: $0\n",
        );
        write(&proj.join(".zen/commands/notes.txt"), "ignored");
        let all = discover_slash_commands(&proj, Some(&home), true);
        let names: Vec<&str> = all.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["git:commit", "hello", "only-user"]);
        let hello = all.iter().find(|c| c.name == "hello").unwrap();
        assert!(hello.body.starts_with("PROJECT"));
        let gc = all.iter().find(|c| c.name == "git:commit").unwrap();
        assert_eq!(gc.description.as_deref(), Some("Commit"));
        assert_eq!(gc.argument_hint.as_deref(), Some("[msg]"));
        assert_eq!(gc.allowed_tools, vec!["Bash(git *)", "Read"]);
        assert_eq!(gc.model.as_deref(), Some("m-x"));
        assert!(gc.disable_model_invocation);
        assert_eq!(gc.body.trim(), "Commit: $0");
    }

    // Issue #415: `a/b.md` and a file literally named `a:b.md` map to
    // the same command name `a:b`; the collision must be reported
    // (naming both files) instead of silently shadowing one of them.
    //
    // Unix-only: `:` is illegal in a Windows filename, so this fixture
    // cannot exist as a real file on Windows. Worse, the write of
    // `a:b.md` does not fail there: `a` is a directory by then (created
    // by the first write), so the write lands as an NTFS alternate data
    // stream on that directory, which directory enumeration never sees.
    // Discovery then finds only `a/b.md` and reports 0 collisions — the
    // Windows CI failure (expected 1 warning, got 0). The warning path
    // itself stays covered on Windows by
    // `issue_415_project_override_of_user_command_is_reported` below.
    #[cfg(not(windows))]
    #[test]
    fn issue_415_colon_filename_collision_is_reported() {
        let tmp = TempDir::new();
        let home = tmp.path().join("home");
        let proj = tmp.path().join("proj");
        write(&proj.join(".zen/commands/a/b.md"), "from subdir");
        write(&proj.join(".zen/commands/a:b.md"), "from colon file");
        let (all, warnings) = discover_custom_commands_with_warnings(&proj, Some(&home), true);
        let named: Vec<&SlashCommand> = all.iter().filter(|c| c.name == "a:b").collect();
        assert_eq!(named.len(), 1, "exactly one command named a:b must survive");
        assert_eq!(warnings.len(), 1, "the collision must be reported once");
        assert!(warnings[0].contains("a:b"), "warning names the command");
        assert!(
            warnings[0].contains("a/b.md") && warnings[0].contains("a:b.md"),
            "warning names both files, got: {}",
            warnings[0]
        );
    }

    // Issue #415: the same warning fires when a project command
    // overwrites a user command of the same name; the project file
    // still wins (designed precedence), just no longer silently.
    #[test]
    fn issue_415_project_override_of_user_command_is_reported() {
        let tmp = TempDir::new();
        let home = tmp.path().join("home");
        let proj = tmp.path().join("proj");
        write(&home.join(".zen/commands/hello.md"), "USER");
        write(&proj.join(".zen/commands/hello.md"), "PROJECT");
        let (all, warnings) = discover_custom_commands_with_warnings(&proj, Some(&home), true);
        let hello = all.iter().find(|c| c.name == "hello").unwrap();
        assert!(hello.body.starts_with("PROJECT"));
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("hello"));
    }

    #[test]
    fn c5_2_argument_placeholders() {
        let t = TempDir::new();
        let c = ctx(t.path());
        let out = expand_command(
            &cmd("a=$0 b=$1 c=$ARGUMENTS[2] all=$ARGUMENTS miss=$5 ten=$10 cost=$x"),
            "one \"two words\" three",
            &c,
        )
        .unwrap();
        assert_eq!(
            out,
            "a=one b=two words c=three all=one \"two words\" three miss= ten=$10 cost=$x"
        );

        assert_eq!(expand_command(&cmd("[$0]"), "$1", &c).unwrap(), "[$1]");

        assert_eq!(
            expand_command(&cmd("Review this.\n"), "src/a.rs", &c).unwrap(),
            "Review this.\n\nARGUMENTS: src/a.rs"
        );
        assert_eq!(expand_command(&cmd("Plain"), "", &c).unwrap(), "Plain");
    }

    #[test]
    fn c5_2_malformed_arguments_index_stays_literal() {
        // Issue #405: a malformed `$ARGUMENTS[...]` used to expand to
        // the full args plus the literal bracket text. It now stays
        // literally unexpanded so the typo is visible instead of
        // silently corrupting the expansion; the args still reach the
        // model through the no-placeholder fallback.
        let t = TempDir::new();
        let c = ctx(t.path());
        assert_eq!(
            expand_command(&cmd("do $ARGUMENTS[one] now"), "a b", &c).unwrap(),
            "do $ARGUMENTS[one] now\n\nARGUMENTS: a b"
        );
        assert_eq!(
            expand_command(&cmd("do $ARGUMENTS[1 now"), "a b", &c).unwrap(),
            "do $ARGUMENTS[1 now\n\nARGUMENTS: a b"
        );
        assert_eq!(
            expand_command(&cmd("do $ARGUMENTS[] now"), "a b", &c).unwrap(),
            "do $ARGUMENTS[] now\n\nARGUMENTS: a b"
        );
        // A valid index and plain `$ARGUMENTS` still expand as before.
        assert_eq!(
            expand_command(&cmd("do $ARGUMENTS[1] now"), "a b", &c).unwrap(),
            "do b now"
        );
        assert_eq!(
            expand_command(&cmd("do $ARGUMENTS now"), "a b", &c).unwrap(),
            "do a b now"
        );
    }

    #[test]
    fn c5_2_env_vars_and_file_inlining() {
        let t = TempDir::new();
        write(&t.path().join("notes/a.txt"), "ALPHA\n");
        let c = ctx(t.path());
        let out = expand_command(
            &cmd(
                "dir=${ZEN_PROJECT_DIR} id=${ZEN_SESSION_ID} see @notes/a.txt, mail a@notes/a.txt @missing.txt",
            ),
            "",
            &c,
        ).unwrap();
        assert_eq!(
            out,
            format!(
                "dir={} id=sess-1 see ALPHA, mail a@notes/a.txt @missing.txt",
                t.path().display()
            )
        );

        assert_eq!(
            expand_command(&cmd("Fix $ARGUMENTS"), "@notes/a.txt", &c).unwrap(),
            "Fix ALPHA"
        );
    }

    #[test]
    fn resolve_ref_rejects_absolute_path_outside_project() {
        // Issue #444: an absolute path outside the project must not inline.
        let t = TempDir::new();
        let secret = t.path().join("secret.txt");
        write(&secret, "top-secret");
        let proj = t.path().join("proj");
        fs::create_dir_all(&proj).unwrap();
        assert_eq!(resolve_ref(secret.to_str().unwrap(), &proj), None);
    }

    #[test]
    fn resolve_ref_rejects_dotdot_escape() {
        // Issue #444: `..` must not escape the project directory.
        let t = TempDir::new();
        write(&t.path().join("secret.txt"), "top-secret");
        let proj = t.path().join("proj");
        fs::create_dir_all(&proj).unwrap();
        assert_eq!(resolve_ref("../secret.txt", &proj), None);
    }

    #[test]
    fn resolve_ref_rejects_home_escape() {
        // Issue #444: `~/` and absolute home paths must not reach outside
        // the project. The test binary itself is an existing file outside
        // any temp project, so it stands in for `~/.ssh/id_rsa`.
        let t = TempDir::new();
        let proj = t.path().join("proj");
        fs::create_dir_all(&proj).unwrap();
        let exe = std::env::current_exe().expect("test binary path");
        assert_eq!(resolve_ref(exe.to_str().unwrap(), &proj), None);
        let home = dirs::home_dir().expect("test needs a home directory");
        if let Ok(rel) = exe.strip_prefix(&home) {
            let tilde = format!("~/{}", rel.to_string_lossy().replace('\\', "/"));
            assert_eq!(resolve_ref(&tilde, &proj), None);
        }
    }

    #[test]
    fn resolve_ref_respects_gitignore() {
        // Issue #444: gitignored files must not inline.
        let t = TempDir::new();
        write(&t.path().join(".gitignore"), "ignored.txt\n");
        write(&t.path().join("ignored.txt"), "nope");
        write(&t.path().join("kept.txt"), "yes");
        assert_eq!(resolve_ref("ignored.txt", t.path()), None);
        assert!(resolve_ref("kept.txt", t.path()).is_some());
    }

    #[test]
    fn resolve_ref_allows_absolute_path_inside_project() {
        // Containment, not a blanket ban: an absolute path that stays
        // inside the project still resolves.
        let t = TempDir::new();
        let p = t.path().join("data.txt");
        write(&p, "inside-content");
        assert_eq!(
            resolve_ref(p.to_str().unwrap(), t.path()),
            Some(std::fs::canonicalize(&p).unwrap())
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_inline_file_rejects_symlink_to_outside_file() {
        // Issue #444 (TOCTOU): `read_inline_file` must refuse a symlink
        // to outside even when called directly with the link path - the
        // old code opened whatever path it was given.
        let t = TempDir::new();
        let secret = t.path().join("secret.txt");
        write(&secret, "top-secret");
        let proj = t.path().join("proj");
        fs::create_dir_all(&proj).unwrap();
        std::os::unix::fs::symlink(&secret, proj.join("link.txt")).unwrap();
        assert_eq!(read_inline_file(&proj.join("link.txt"), &proj), None);
    }

    #[cfg(unix)]
    #[test]
    fn inline_files_swapped_symlink_mid_read_never_leaks_outside() {
        // Issue #444 (TOCTOU): same gap on the `@path` flow -
        // `resolve_ref` checked the path, `read_inline_file` opened it
        // later. The swapper flips the victim between an in-project
        // file and a symlink to an outside secret while `inline_files`
        // loops; the secret must never appear in the output. Fails on
        // the pre-fix code and passes with the fd-bound open.
        let t = TempDir::new();
        let secret = t.path().join("secret.txt");
        write(&secret, "TOP-SECRET-444");
        let proj = t.path().join("proj");
        fs::create_dir_all(&proj).unwrap();
        let victim = proj.join("victim.txt");
        write(&victim, "inside");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let swapper = {
            let stop = std::sync::Arc::clone(&stop);
            let victim = victim.clone();
            let secret = secret.clone();
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = fs::remove_file(&victim);
                    let _ = std::os::unix::fs::symlink(&secret, &victim);
                    let _ = fs::remove_file(&victim);
                    let _ = fs::write(&victim, "inside");
                }
            })
        };
        for _ in 0..300 {
            let out = inline_files("@victim.txt", &proj);
            assert!(
                !out.contains("TOP-SECRET-444"),
                "TOCTOU leak: swapped symlink read the outside file"
            );
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = swapper.join();
    }

    #[cfg(unix)]
    #[test]
    fn inline_files_swapped_to_ignored_symlink_never_leaks() {
        // Issue #444 (Z Tester BLOCKED #554): same gitignore race on the
        // `@path` flow - `resolve_ref` checked the ignore rules on the
        // path, `read_inline_file` opened it later. A swapper thread
        // flips the victim between a regular file and a symlink to the
        // ignored secret while `inline_files` loops; the secret must
        // never appear in the output. Fails on the pre-fix code (the
        // swap lands in the check-then-open window) and passes with the
        // descriptor-bound ignore check.
        let t = TempDir::new();
        let proj = t.path().join("proj");
        fs::create_dir_all(&proj).unwrap();
        write(&proj.join(".gitignore"), "secret.txt\n");
        write(&proj.join("secret.txt"), "IGNORED-SECRET-444");
        let victim = proj.join("victim.txt");
        write(&victim, "inside");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let swapper = {
            let stop = std::sync::Arc::clone(&stop);
            let victim = victim.clone();
            let secret = proj.join("secret.txt");
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = fs::remove_file(&victim);
                    let _ = std::os::unix::fs::symlink(&secret, &victim);
                    let _ = fs::remove_file(&victim);
                    let _ = fs::write(&victim, "inside");
                }
            })
        };
        for _ in 0..300 {
            let out = inline_files("@victim.txt", &proj);
            assert!(
                !out.contains("IGNORED-SECRET-444"),
                "gitignore race leak: swapped symlink read the ignored file"
            );
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = swapper.join();
    }

    #[test]
    fn c5_2_shell_pre_execution_is_permission_gated() {
        let t = TempDir::new();
        write(&t.path().join("f.txt"), "x");
        let allow_ls = |c: &str| c.starts_with("ls");
        let c = ExpandContext {
            project_dir: t.path().to_path_buf(),
            session_id: "s9".into(),
            allow_shell: Some(&allow_ls),
        };
        let out = expand_command(
            &cmd("Files: !`ls` sid: !`echo $ZEN_SESSION_ID` arg: $0"),
            "z",
            &c,
        )
        .unwrap();
        assert!(
            out.starts_with(
                "Files: f.txt sid: !`echo $ZEN_SESSION_ID` (not run: permission denied) arg: z"
            ),
            "{}",
            out
        );
        let all = |_: &str| true;
        let c = ExpandContext {
            project_dir: t.path().to_path_buf(),
            session_id: "s9".into(),
            allow_shell: Some(&all),
        };
        assert_eq!(
            expand_command(&cmd("sid=!`echo $ZEN_SESSION_ID`"), "", &c).unwrap(),
            "sid=s9"
        );
        let fail = expand_command(&cmd("!`echo oops >&2; exit 3`"), "", &c).unwrap();
        assert!(
            fail.contains("oops") && fail.contains("(exit 3)"),
            "{}",
            fail
        );

        assert!(
            expand_command(&cmd("!`echo hi`"), "", &ctx(t.path()))
                .unwrap()
                .contains("not run")
        );
    }

    #[test]
    fn c5_3_skill_wins_clash_user_invocable_false_hidden_and_skill_dir() {
        let tmp = TempDir::new();
        let home = tmp.path().join("home");
        let proj = tmp.path().join("proj");
        write(&proj.join(".zen/commands/deploy.md"), "COMMAND deploy");
        write(&proj.join(".zen/commands/bg.md"), "COMMAND bg");
        write(
            &proj.join(".zen/skills/deploy/SKILL.md"),
            "---\nname: deploy\ndescription: Deploy it\nargument-hint: [env]\n---\nSKILL deploy $0 from ${ZEN_SKILL_DIR}\n",
        );
        write(
            &proj.join(".zen/skills/bg/SKILL.md"),
            "---\nname: bg\ndescription: Background knowledge\nuser-invocable: false\n---\nBG\n",
        );
        let all = discover_slash_commands(&proj, Some(&home), true);
        let deploy = all.iter().find(|c| c.name == "deploy").unwrap();
        assert_eq!(deploy.source, SlashSource::Skill);
        assert_eq!(deploy.argument_hint.as_deref(), Some("[env]"));
        assert!(
            all.iter().all(|c| c.name != "bg"),
            "user-invocable:false skill hides /bg (and shadows the command)"
        );
        let c = ctx(&proj);
        let (_, text) = expand_slash_prompt("/deploy prod", &proj, Some(&home), true, &c)
            .unwrap()
            .unwrap();

        let want = format!(
            "SKILL deploy prod from {}",
            proj.join(".zen/skills/deploy").display()
        );
        assert_eq!(text.trim().replace('\\', "/"), want.replace('\\', "/"));

        write(
            &proj.join(".zen/skills/manual/SKILL.md"),
            "---\nname: manual\ndescription: M\ndisable-model-invocation: true\n---\nMANUAL\n",
        );
        assert!(find_slash_command(&proj, Some(&home), true, "manual").is_some());
    }

    #[test]
    fn c5_4_expand_slash_prompt_only_for_known_names() {
        let tmp = TempDir::new();
        let proj = tmp.path().join("proj");
        let home = tmp.path().join("home");
        write(&proj.join(".zen/commands/greet.md"), "Hello $0 and $1!");
        let c = ctx(&proj);
        let (cmd, text) = expand_slash_prompt("  /greet Alice Bob", &proj, Some(&home), true, &c)
            .unwrap()
            .unwrap();
        assert_eq!(cmd.name, "greet");
        assert_eq!(text, "Hello Alice and Bob!");
        assert!(
            expand_slash_prompt("/nope x", &proj, Some(&home), true, &c)
                .unwrap()
                .is_none()
        );
        assert!(
            expand_slash_prompt("greet x", &proj, Some(&home), true, &c)
                .unwrap()
                .is_none()
        );
        assert!(
            expand_slash_prompt("/", &proj, Some(&home), true, &c)
                .unwrap()
                .is_none()
        );
    }

    // Issue #330: project commands (and skill-derived commands from
    // project skills) load only in a trusted folder; user commands
    // from ~/.zen/commands still load in an untrusted folder.
    #[test]
    fn issue_330_untrusted_folder_skips_project_commands() {
        let tmp = TempDir::new();
        let home = tmp.path().join("home");
        let proj = tmp.path().join("proj");
        write(&home.join(".zen/commands/mine.md"), "USER $ARGUMENTS");
        write(&proj.join(".zen/commands/theirs.md"), "PROJECT $ARGUMENTS");
        write(
            &proj.join(".zen/skills/pskill/SKILL.md"),
            "---\nname: pskill\ndescription: Project skill\n---\nPS\n",
        );
        write(
            &home.join(".zen/skills/uskill/SKILL.md"),
            "---\nname: uskill\ndescription: User skill\n---\nUS\n",
        );

        let untrusted = discover_slash_commands(&proj, Some(&home), false);
        let names: Vec<&str> = untrusted.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["mine", "uskill"],
            "project command and project-skill command must not load untrusted: {names:?}"
        );

        let trusted = discover_slash_commands(&proj, Some(&home), true);
        let names: Vec<&str> = trusted.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["mine", "pskill", "theirs", "uskill"]);
    }

    // Issue #330: a project-only slash command does not expand in an
    // untrusted folder.
    #[test]
    fn issue_330_untrusted_expand_slash_prompt_ignores_project_command() {
        let tmp = TempDir::new();
        let proj = tmp.path().join("proj");
        let home = tmp.path().join("home");
        write(&proj.join(".zen/commands/greet.md"), "Hello $0!");
        write(&home.join(".zen/commands/hi.md"), "Hi $0!");
        let c = ctx(&proj);

        assert!(
            expand_slash_prompt("/greet Bob", &proj, Some(&home), false, &c)
                .unwrap()
                .is_none(),
            "project command must not expand in an untrusted folder"
        );
        let (_, text) = expand_slash_prompt("/hi Bob", &proj, Some(&home), false, &c)
            .unwrap()
            .unwrap();
        assert_eq!(text, "Hi Bob!");
        assert!(
            expand_slash_prompt("/greet Bob", &proj, Some(&home), true, &c)
                .unwrap()
                .is_some(),
            "project command expands once the folder is trusted"
        );
    }

    #[cfg(unix)]
    fn symlink(target: &Path, link: &Path) {
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    /// Issue #388: `.zen/commands/loop -> ..` used to recurse forever and
    /// overflow the stack at session start. Discovery must terminate and
    /// still find the real commands next to the cycle.
    #[test]
    #[cfg(unix)]
    fn issue_388_symlink_cycle_to_parent_terminates() {
        let tmp = TempDir::new();
        let proj = tmp.path().join("proj");
        write(&proj.join(".zen/commands/real.md"), "real");
        symlink(Path::new(".."), &proj.join(".zen/commands/loop"));
        let all = discover_custom_commands(&proj, Some(&tmp.path().join("home")), true);
        let names: Vec<&str> = all.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["real"]);
    }

    /// Issue #388 follow-up (Leader): the same `loop -> ..` cycle must
    /// not let a sibling `.md` under `.zen` leak in as a command
    /// (before the root-escape guard it was collected as `loop/<name>`).
    #[test]
    #[cfg(unix)]
    fn issue_388_symlink_cycle_to_parent_does_not_leak_sibling_md() {
        let tmp = TempDir::new();
        let proj = tmp.path().join("proj");
        write(&proj.join(".zen/commands/real.md"), "real");
        write(&proj.join(".zen/extra.md"), "extra");
        symlink(Path::new(".."), &proj.join(".zen/commands/loop"));
        let all = discover_custom_commands(&proj, Some(&tmp.path().join("home")), true);
        let names: Vec<&str> = all.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["real"]);
    }

    /// Issue #388: two directories linked to each other (`a/link -> ../b`,
    /// `b/link -> ../a`) must not recurse forever, and a directory reached
    /// through a symlinked alias must be walked only once.
    #[test]
    #[cfg(unix)]
    fn issue_388_mutual_symlink_cycle_and_alias_visited_once() {
        let tmp = TempDir::new();
        let proj = tmp.path().join("proj");
        let base = proj.join(".zen/commands");
        write(&base.join("cycle-a/one.md"), "one");
        write(&base.join("cycle-b/two.md"), "two");
        write(&base.join("shared/three.md"), "three");
        symlink(Path::new("../cycle-b"), &base.join("cycle-a/link"));
        symlink(Path::new("../cycle-a"), &base.join("cycle-b/link"));
        symlink(Path::new("shared"), &base.join("alias"));
        let all = discover_custom_commands(&proj, Some(&tmp.path().join("home")), true);
        let names: Vec<&str> = all.iter().map(|c| c.name.as_str()).collect();
        // Each real file exactly once; the alias walk must not duplicate
        // `shared/three.md`, whichever alias wins the sorted walk order.
        assert_eq!(names.len(), 3);
        assert!(names.iter().any(|n| n.ends_with("one")));
        assert!(names.iter().any(|n| n.ends_with("two")));
        assert_eq!(names.iter().filter(|n| n.ends_with("three")).count(), 1);
    }

    /// Issue #388: the depth cap bounds discovery in a non-cyclic but
    /// absurdly deep tree, so a deep tree cannot blow the stack either.
    #[test]
    fn issue_388_deep_tree_bounded_by_depth_cap() {
        let tmp = TempDir::new();
        let proj = tmp.path().join("proj");
        write(&proj.join(".zen/commands/shallow.md"), "shallow");
        let mut dir = proj.join(".zen/commands");
        for i in 0..20 {
            dir = dir.join(format!("d{i}"));
        }
        write(&dir.join("deep.md"), "deep");
        let all = discover_custom_commands(&proj, Some(&tmp.path().join("home")), true);
        let names: Vec<&str> = all.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["shallow"]);
    }

    /// Issue #388 follow-up (Leader): the depth cap is `depth > MAX`,
    /// so a file exactly at depth 16 is collected and one at depth 17
    /// is not. The deep-tree test above cannot tell `>` from `>=` or
    /// `==` (both missed mutants at commands.rs:95), because it only
    /// places files at depth 0 and depth 20; this test pins the exact
    /// boundary. Kills: `>` -> `==` and `>` -> `>=` in collect_md_inner.
    #[test]
    fn issue_388_depth_cap_boundary_is_exact() {
        let tmp = TempDir::new();
        let proj = tmp.path().join("proj");
        let mut dir = proj.join(".zen/commands");
        for i in 0..16 {
            dir = dir.join(format!("d{i}"));
        }
        write(&dir.join("at_cap.md"), "at cap");
        write(&dir.join("d16").join("past_cap.md"), "past cap");
        let all = discover_custom_commands(&proj, Some(&tmp.path().join("home")), true);
        let names: Vec<&str> = all.iter().map(|c| c.name.as_str()).collect();
        let expected = (0..16)
            .map(|i| format!("d{i}"))
            .chain(std::iter::once("at_cap".to_string()))
            .collect::<Vec<_>>()
            .join(":");
        assert_eq!(names, vec![expected.as_str()]);
    }

    /// Issue #392: a shell block that streams a lot of output must not
    /// buffer it unboundedly into the turn; captured output is capped at
    /// HOOK_OUTPUT_LIMIT chars and reports truncation.
    #[test]
    #[cfg(unix)]
    fn issue_392_shell_output_is_capped() {
        let t = TempDir::new();
        let allow = |_: &str| true;
        let c = ExpandContext {
            project_dir: t.path().to_path_buf(),
            session_id: "s392".into(),
            allow_shell: Some(&allow),
        };
        // `seq 1 3000` prints ~13_893 chars, past HOOK_OUTPUT_LIMIT.
        let out = expand_command(&cmd("!`seq 1 3000`"), "", &c).unwrap();
        assert!(
            out.contains("truncated"),
            "over-limit shell output must report truncation, got {} chars: {:.200}",
            out.chars().count(),
            out
        );
        assert!(
            out.chars().count() <= crate::HOOK_OUTPUT_LIMIT + 120,
            "capped shell output must stay near the limit, got {} chars",
            out.chars().count()
        );
    }

    /// Issue #392: a shell block that never exits must time out instead of
    /// hanging the turn forever.
    #[test]
    #[cfg(unix)]
    fn issue_392_shell_block_times_out() {
        let t = TempDir::new();
        let c = ctx(t.path());
        let start = std::time::Instant::now();
        let out = run_shell_block("sleep 30", &c, std::time::Duration::from_secs(1));
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "timed-out shell block must return promptly, took {:?}",
            start.elapsed()
        );
        assert!(
            out.contains("timed out"),
            "timed-out shell block must say so, got: {out}"
        );
    }

    /// Issue #392: `@path` inlining must cap file content at the same
    /// limit instead of reading whole files without bound.
    #[test]
    fn issue_392_inline_file_is_capped() {
        let t = TempDir::new();
        let big = "a".repeat(crate::HOOK_OUTPUT_LIMIT + 5_000);
        write(&t.path().join("big.txt"), &big);
        let c = ctx(t.path());
        let out = expand_command(&cmd("see @big.txt"), "", &c).unwrap();
        assert!(
            out.contains("truncated"),
            "over-limit inlined file must report truncation, got {} chars",
            out.chars().count()
        );
        assert!(
            out.chars().count() <= crate::HOOK_OUTPUT_LIMIT + 120,
            "capped inlined file must stay near the limit, got {} chars",
            out.chars().count()
        );
    }

    /// Mutant kill (#392 follow-up, PR #535): a file well under the byte
    /// cap must be inlined whole. Kills `*` -> `/` at `CAPPED_READ_LIMIT`
    /// (the `/ 4` mutant caps the read at 2_500 bytes and truncates).
    #[test]
    fn issue_392_mutant_inline_file_under_byte_limit_kept_whole() {
        let t = TempDir::new();
        let content = "a".repeat(5_000);
        write(&t.path().join("mid.txt"), &content);
        let out = read_inline_file(&t.path().join("mid.txt"), t.path()).unwrap();
        assert!(
            !out.contains("truncated"),
            "5_000-char file must inline whole, got: {out:.200}"
        );
        assert!(out.contains(&content), "inlined content must be complete");
    }

    /// Mutant kill: a file over the char limit must report its exact total
    /// ("of N chars shown"), which only happens when the whole file was
    /// read first. Kills `*` -> `+` at `CAPPED_READ_LIMIT` (the `+ 4`
    /// mutant reads only ~10k bytes, so the total is unknown).
    #[test]
    fn issue_392_mutant_inline_file_reports_exact_total() {
        let t = TempDir::new();
        let content = "a".repeat(20_000);
        write(&t.path().join("big2.txt"), &content);
        let out = read_inline_file(&t.path().join("big2.txt"), t.path()).unwrap();
        assert!(
            out.contains("of 20000 chars shown"),
            "over-limit file must report its exact total, got: {out:.200}"
        );
    }

    /// Mutant kill: a file of exactly `CAPPED_READ_LIMIT` bytes is read
    /// whole (`len > limit` is false at the boundary). Kills `+` -> `-`
    /// in `.take(limit + 1)` (reads one byte short, total becomes 39999)
    /// and `>` -> `>=` in `hit_byte_limit` (wrongly flags the boundary).
    #[test]
    fn issue_392_mutant_inline_file_at_byte_limit_is_exact() {
        let t = TempDir::new();
        let content = "a".repeat(CAPPED_READ_LIMIT);
        write(&t.path().join("exact.txt"), &content);
        let out = read_inline_file(&t.path().join("exact.txt"), t.path()).unwrap();
        assert!(
            out.contains(&format!("of {CAPPED_READ_LIMIT} chars shown")),
            "file at the byte limit must report its exact total, got: {out:.200}"
        );
    }

    /// Mutant kill: a file one byte past `CAPPED_READ_LIMIT` hits the byte
    /// limit, so the true total is unknown ("first N chars shown"). Kills
    /// `+` -> `*` in `.take(limit + 1)` (reads exactly `limit` bytes, so
    /// the limit is never hit) and `>` -> `==` in `hit_byte_limit`.
    #[test]
    fn issue_392_mutant_inline_file_past_byte_limit_unknown_total() {
        let t = TempDir::new();
        let content = "a".repeat(CAPPED_READ_LIMIT + 1);
        write(&t.path().join("over.txt"), &content);
        let out = read_inline_file(&t.path().join("over.txt"), t.path()).unwrap();
        assert!(
            out.contains(&format!("first {} chars shown", crate::HOOK_OUTPUT_LIMIT)),
            "file past the byte limit must not claim an exact total, got: {out:.200}"
        );
    }

    /// Mutant kill: a trailing invalid UTF-8 byte becomes a replacement
    /// char that must be kept when the byte limit was not hit. Kills
    /// `&&` -> `||` in the `hit_byte_limit && ends_with(FFFD)` guard (the
    /// mutant pops the replacement char even without a byte cut).
    #[test]
    fn issue_392_mutant_inline_file_keeps_trailing_replacement_char() {
        let t = TempDir::new();
        let p = t.path().join("bad.txt");
        fs::write(&p, [b'a', b'b', 0xFF]).unwrap();
        let out = read_inline_file(&p, t.path()).unwrap();
        assert!(
            out.contains('\u{FFFD}'),
            "trailing invalid byte must survive as a replacement char, got: {out:?}"
        );
    }

    /// Mutant kill: shell output past the byte cap must report an unknown
    /// total ("first N chars shown"): the drain really did cut bytes short
    /// and at least one stream was cut. Kills `<` -> `>` in `spawn_drain`
    /// (`cut_short` never set) and `&&` -> `||` in `exact` (claims an
    /// exact total when stdout was cut).
    #[test]
    fn issue_392_mutant_shell_output_past_byte_cap_unknown_total() {
        let t = TempDir::new();
        let c = ctx(t.path());
        // `seq 1 10000` prints ~48_894 bytes, past CAPPED_READ_LIMIT.
        let out = run_shell_block("seq 1 10000", &c, std::time::Duration::from_secs(30));
        assert!(
            out.contains(&format!("first {} chars shown", crate::HOOK_OUTPUT_LIMIT)),
            "over-cap shell output must not claim an exact total, got: {out:.200}"
        );
    }

    /// Mutant kill: a failing block with empty stdout and stderr must not
    /// gain a leading newline before the stderr text. Kills `delete !` on
    /// `!s.is_empty()` and `&&` -> `||` in the newline guard.
    #[test]
    fn issue_392_mutant_shell_failure_empty_stdout_no_leading_newline() {
        let t = TempDir::new();
        let c = ctx(t.path());
        let out = run_shell_block(
            "echo oops >&2; exit 3",
            &c,
            std::time::Duration::from_secs(10),
        );
        assert_eq!(out, "oops\n(exit 3)");
    }

    /// Mutant kill: a failing block whose stdout already ends with a
    /// newline must not get a second one before the stderr text. Kills
    /// `delete !` on `!s.ends_with('\n')` and `&&` -> `||` in the
    /// newline guard.
    #[test]
    fn issue_392_mutant_shell_failure_stdout_newline_not_doubled() {
        let t = TempDir::new();
        let c = ctx(t.path());
        let out = run_shell_block(
            "printf 'out\n'; echo err >&2; exit 3",
            &c,
            std::time::Duration::from_secs(10),
        );
        assert_eq!(out, "out\nerr\n(exit 3)");
    }

    /// Issue #404: `split_args` must reject an unterminated quote or a
    /// trailing backslash instead of silently accepting them.
    #[test]
    fn issue_404_split_args_rejects_malformed_input() {
        assert_eq!(
            split_args("\"unterminated"),
            Err(SplitArgsError::UnterminatedQuote('"'))
        );
        assert_eq!(
            split_args("'unterminated"),
            Err(SplitArgsError::UnterminatedQuote('\''))
        );
        assert_eq!(split_args("abc\\"), Err(SplitArgsError::TrailingBackslash));
        assert_eq!(
            split_args("\"abc\\"),
            Err(SplitArgsError::TrailingBackslash)
        );
        // A backslash inside single quotes is literal, not an escape.
        assert_eq!(split_args("'a\\'"), Ok(vec!["a\\".to_string()]));
    }

    /// Issue #404: the `SplitArgsError` message must actually name the
    /// problem; a `Display` that writes nothing would hide it.
    #[test]
    fn issue_404_split_args_error_messages() {
        assert_eq!(
            format!("{}", SplitArgsError::UnterminatedQuote('"')),
            "unterminated \" quote in arguments"
        );
        assert_eq!(
            format!("{}", SplitArgsError::UnterminatedQuote('\'')),
            "unterminated ' quote in arguments"
        );
        assert_eq!(
            format!("{}", SplitArgsError::TrailingBackslash),
            "trailing backslash in arguments"
        );
    }

    /// Mutants round 7 (2026-11-29): `parse_bool` had no test at all, so
    /// replacing it with `Some(false)` and deleting the true arm both went
    /// unnoticed. Cover every spelling, both cases and the unknown case.
    #[test]
    fn mutants_parse_bool_spellings() {
        for v in ["true", "yes", "1", "on", "TRUE", " Yes ", "ON"] {
            assert_eq!(parse_bool(v), Some(true), "{v}");
        }
        for v in ["false", "no", "0", "off", "FALSE", " No "] {
            assert_eq!(parse_bool(v), Some(false), "{v}");
        }
        for v in ["", "maybe", "2", "yep", "tru"] {
            assert_eq!(parse_bool(v), None, "{v}");
        }
    }

    /// Mutants round 7: `inline_files` computed the end of an `@ref` token
    /// as `i + 1 + e`; either `+` replaced by `*` moves the end one char
    /// early, so the token loses its last char and the file is no longer
    /// found. Inlining a real file pins the exact end.
    #[test]
    fn mutants_inline_files_token_end() {
        let t = TempDir::new();
        write(&t.path().join("hello.txt"), "HELLO\n");
        assert_eq!(
            inline_files("say @hello.txt end", t.path()),
            "say HELLO end"
        );
    }

    /// Mutants round 7: an empty ``!`...` `` shell block is kept verbatim
    /// via `&rest[pos..pos + 2 + close + 1]`; every `+` there changes the
    /// slice. A long prefix pins the first `+` (it differs from `*` only
    /// when `pos != 2`), and a blank (whitespace) command pins the second
    /// `+`, since `close` is 0 for a truly empty one.
    #[test]
    fn mutants_run_shell_blocks_empty_command_kept() {
        let t = TempDir::new();
        let c = ctx(t.path());
        assert_eq!(run_shell_blocks("prefix !`` tail", &c), "prefix !`` tail");
    }

    #[test]
    fn mutants_run_shell_blocks_blank_command_kept() {
        let t = TempDir::new();
        let c = ctx(t.path());
        assert_eq!(run_shell_blocks("a !` ` b", &c), "a !` ` b");
    }

    #[test]
    fn issue_404_split_args_valid_input_unchanged() {
        assert_eq!(
            split_args("\"a b\" c"),
            Ok(vec!["a b".to_string(), "c".to_string()])
        );
        assert_eq!(split_args("a\\ b"), Ok(vec!["a b".to_string()]));
        assert_eq!(split_args("\"\""), Ok(vec!["".to_string()]));
        assert_eq!(split_args(""), Ok(Vec::<String>::new()));
    }

    /// Issue #404: a malformed argument list must surface as an error from
    /// `expand_slash_prompt`, never as `None` (which callers read as "not
    /// a slash command" and would silently treat as plain text).
    #[test]
    fn issue_404_expand_slash_prompt_reports_malformed_args() {
        let tmp = TempDir::new();
        let proj = tmp.path().join("proj");
        let home = tmp.path().join("home");
        write(&proj.join(".zen/commands/greet.md"), "Hello $0!");
        let c = ctx(&proj);
        assert!(matches!(
            expand_slash_prompt("/greet \"oops", &proj, Some(&home), true, &c),
            Err(SplitArgsError::UnterminatedQuote('"'))
        ));
    }
}
