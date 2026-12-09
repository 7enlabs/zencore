use crate::builtin::resolve_path;
use globset::GlobBuilder;
use serde_json::Value;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zen_core::fs::canonicalize_lenient;
use zen_core::lock_recovery::lock_or_recover;
use zen_core::{
    GateBucket, GateInfo, PermissionChecker, PermissionDecision, PermissionMode,
    PermissionSettings, ToolContext,
};

pub fn tool_is_read_only(name: &str) -> bool {
    matches!(
        name,
        "Read"
            | "Glob"
            | "Grep"
            | "TodoWrite"
            | "Task"
            | "delegate"
            | "Skill"
            // Browser agent (spec section 4): the four read-only tools.
            | crate::browser::BROWSER_NAVIGATE
            | crate::browser::BROWSER_CONTENT
            | crate::browser::BROWSER_SCREENSHOT
            | crate::browser::BROWSER_WAIT
            // Computer-use (stage 2 Phase 1): both observe tools.
            | crate::computer::COMPUTER_SCREENSHOT
            | crate::computer::COMPUTER_WINDOWS
    )
}

fn split_rule(rule: &str) -> (&str, Option<&str>) {
    let rule = rule.trim();
    match rule.find('(') {
        Some(i) if rule.ends_with(')') => (&rule[..i], Some(&rule[i + 1..rule.len() - 1])),
        _ => (rule, None),
    }
}

pub(crate) fn path_arg(input: &Value) -> Option<&str> {
    input
        .get("file_path")
        .or_else(|| input.get("path"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
}

fn rule_pattern_path(cwd: &Path, spec: &str) -> (PathBuf, bool) {
    let dir_hint = spec.ends_with('/') || spec.ends_with("/**");
    let spec = spec.trim_end_matches("/**").trim_end_matches('/');
    if let Some(rest) = spec.strip_prefix("//") {
        // The target side is canonicalized (see path_rule_matches),
        // so an absolute pattern must be too: on macOS /etc is a
        // symlink to /private/etc, and //etc/hosts would never meet
        // the canonical target /private/etc/hosts (issue #156).
        (absolute_pattern_path(cwd, rest), dir_hint)
    } else if let Some(rest) = spec.strip_prefix("~/") {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("~"));
        (home.join(rest), dir_hint)
    } else {
        // The target side of the match is canonicalized (see
        // path_rule_matches), so the pattern side must be built from
        // the canonical cwd too. A raw cwd spelled with an 8.3 short
        // name, a symlink, or `..` segments would never meet the
        // canonical target, and the rule would be silently skipped
        // (PR #38: a settings deny lost to a CLI allow on Windows).
        let cwd = canonicalize_lenient(cwd);
        if let Some(rest) = spec.strip_prefix("./").or_else(|| spec.strip_prefix('/')) {
            (cwd.join(rest), dir_hint)
        } else if !spec.contains('/') {
            (cwd.join("**").join(spec), dir_hint)
        } else {
            (cwd.join(spec), dir_hint)
        }
    }
}

fn drive_prefix_of(slash_path: &str) -> Option<&str> {
    let b = slash_path.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        Some(&slash_path[..2])
    } else {
        None
    }
}

/// A Windows drive-qualified spec (`C:/...`, `/C:/...`, or the
/// backslash spellings) names an absolute path on that drive. The
/// compiled matcher must classify it Absolute: the primary matcher
/// reaches the same path through `cwd.join`, which replaces the cwd
/// for a drive-qualified rest, while a Relative compiled matcher
/// would compare the full drive path against cwd-relative targets
/// and never match (PR #735 windows-check: deny rules silently
/// skipped). Drive-relative specs (`C:foo`) stay relative.
fn drive_qualified_spec(spec: &str, is_windows: bool) -> Option<String> {
    if !is_windows {
        return None;
    }
    let slash = spec.replace('\\', "/");
    let body = slash.strip_prefix('/').unwrap_or(&slash);
    drive_prefix_of(body)
        .filter(|_| body.len() == 2 || body.as_bytes()[2] == b'/')
        .map(|_| body.to_string())
}

fn anchored_absolute_candidate(cwd_slash: &str, rest: &str, is_windows: bool) -> Option<String> {
    if !is_windows {
        return None;
    }
    drive_prefix_of(cwd_slash).map(|drive| format!("{drive}/{rest}"))
}

fn absolute_pattern_path(cwd: &Path, rest: &str) -> PathBuf {
    // On Windows a drive-less absolute pattern canonicalizes against
    // the process drive, which may differ from the cwd drive (CI
    // runners build on D: while temp dirs live on C:), so the pattern
    // would never meet the canonical target. Anchor it to the cwd
    // drive: a drive-less spec only ever matches targets on the cwd
    // drive (see path_rule_matches).
    let cwd_slash = cwd.to_string_lossy().replace('\\', "/");
    match anchored_absolute_candidate(&cwd_slash, rest, cfg!(windows)) {
        Some(candidate) => canonicalize_lenient(&PathBuf::from(candidate)),
        None => canonicalize_lenient(&PathBuf::from(format!("/{rest}"))),
    }
}

fn has_drive_prefix(p: &Path) -> bool {
    matches!(p.components().next(), Some(std::path::Component::Prefix(_)))
}

fn path_rule_matches(cwd: &Path, spec: &str, candidate: &str) -> bool {
    let (pattern_path, dir_hint) = rule_pattern_path(cwd, spec);

    let target = canonicalize_lenient(&resolve_path(cwd, candidate));
    // Match in a uniform `/`-separated space. On Windows a pattern such as
    // `\work\proj\src/**` is mangled by globset, which treats `\` as an
    // escape, so no Windows pattern would ever match. On other platforms
    // the conversion is a no-op for ordinary paths.
    let slash = |p: &Path| {
        let s = p.to_string_lossy();
        if cfg!(windows) {
            s.replace('\\', "/")
        } else {
            s.into_owned()
        }
    };
    let pattern_slash = slash(&pattern_path);
    let target_slash = slash(&target);
    // A drive-less pattern cannot name a drive, so it must also match a
    // drive-qualified target by its drive-less remainder - but only when
    // the target sits on the same drive as the cwd (or the cwd itself is
    // drive-less), so a rule that names a drive keeps matching per-drive.
    // (canonicalize_lenient attaches the current drive to drive-less
    // targets on Windows, while patterns built from a synthetic cwd stay
    // drive-less.)
    let mut targets = vec![target_slash.clone()];
    if cfg!(windows) && !has_drive_prefix(&pattern_path) && drive_prefix_of(&target_slash).is_some()
    {
        let cwd_slash = slash(cwd);
        let cwd_drive = drive_prefix_of(&cwd_slash);
        let target_drive = drive_prefix_of(&target_slash);
        if cwd_drive.is_none() || cwd_drive == target_drive {
            targets.push(target_slash[2..].to_string());
        }
    }
    let mut globs = vec![pattern_slash.clone()];
    if dir_hint {
        globs.push(format!("{}/**", pattern_slash));
    }
    for pat in &globs {
        if let Ok(g) = GlobBuilder::new(pat).literal_separator(true).build() {
            let matcher = g.compile_matcher();
            for t in &targets {
                if matcher.is_match_candidate(&globset::Candidate::from_bytes(t.as_bytes())) {
                    return true;
                }
            }
        }
    }
    // Component-wise fallback on the same normalized forms.
    let pattern_pb = PathBuf::from(&pattern_slash);
    for t in &targets {
        let target_pb = PathBuf::from(t);
        if target_pb == pattern_pb || (dir_hint && target_pb.starts_with(&pattern_pb)) {
            return true;
        }
    }
    false
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut mark = 0usize;
    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn bash_rule_matches(spec: &str, command: &str) -> bool {
    let command = command.trim();
    let spec = spec.trim();
    let spec = match spec.strip_suffix(":*") {
        Some(p) => format!("{} *", p.trim_end()),
        None => spec.to_string(),
    };
    if spec == "*" {
        return true;
    }
    if let Some(prefix) = spec.strip_suffix(" *") {
        let prefix = prefix.trim_end();
        return wildcard_match(prefix, command)
            || wildcard_match(&format!("{} *", prefix), command);
    }
    wildcard_match(&spec, command)
}

pub fn split_compound(command: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = command.chars().collect();

    let mut segs: Vec<(String, &'static str)> = Vec::new();
    let mut cur = String::new();
    let (mut sq, mut dq) = (false, false);
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '\\' && !sq {
            cur.push(c);
            if let Some(n) = next {
                cur.push(n);
            }
            i += 2;
            continue;
        }
        if c == '\'' && !dq {
            sq = !sq;
        } else if c == '"' && !sq {
            dq = !dq;
        } else if !sq && !dq {
            let prev = if i > 0 { Some(chars[i - 1]) } else { None };
            let redirect = c == '&' && (matches!(prev, Some('>') | Some('<')) || next == Some('>'));
            let op: Option<(&'static str, usize)> = match (c, next) {
                _ if redirect => None,
                ('&', Some('&')) => Some(("&&", 2)),
                ('|', Some('|')) => Some(("||", 2)),
                ('|', Some('&')) => Some(("|&", 2)),
                ('|', _) => Some(("|", 1)),
                ('&', _) => Some(("&", 1)),
                (';', _) => Some((";", 1)),
                ('\n', _) => Some(("\n", 1)),
                _ => None,
            };
            if let Some((op, len)) = op {
                segs.push((std::mem::take(&mut cur), op));
                i += len;
                continue;
            }
        }
        cur.push(c);
        i += 1;
    }
    segs.push((cur, ""));
    let binary = |op: &str| matches!(op, "&&" | "||" | "|" | "|&");
    let mut out = Vec::new();
    for (idx, (seg, op_after)) in segs.iter().enumerate() {
        let seg = seg.trim();
        if seg.is_empty() {
            let op_before = if idx > 0 { segs[idx - 1].1 } else { "" };
            if binary(op_before) || binary(op_after) {
                return None;
            }
            continue;
        }
        out.push(seg.to_string());
    }
    Some(out)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RuleKind {
    Allow,
    Ask,
    Deny,
}

/// Whether the named tool edits files (M4: the ACP prompter maps it
/// to the `edit` tool kind in `session/request_permission`).
pub fn is_edit_tool(name: &str) -> bool {
    matches!(
        name,
        "Edit"
            | "Write"
            | "MultiEdit"
            | "NotebookEdit"
            // Browser agent (spec section 4.6): the two mutating tools,
            // so the ACP prompter maps them to the `edit` tool kind.
            | crate::browser::BROWSER_CLICK
            | crate::browser::BROWSER_TYPE
            // Computer-use (stage 2 Phase 2, plan section 6): the five
            // input tools, same ACP mapping.
            | crate::computer::COMPUTER_MOVE
            | crate::computer::COMPUTER_CLICK
            | crate::computer::COMPUTER_SCROLL
            | crate::computer::COMPUTER_TYPE
            | crate::computer::COMPUTER_KEY
            // Computer-use (stage 2 Phase 3): the three window/app
            // tools, same ACP mapping.
            | crate::computer::COMPUTER_LAUNCH
            | crate::computer::COMPUTER_FOCUS
            | crate::computer::COMPUTER_CLOSE
    )
}

pub fn rule_matches(rule: &str, tool_name: &str, input: &Value, cwd: &Path) -> bool {
    rule_matches_kind(rule, tool_name, input, cwd, RuleKind::Allow)
}

fn rule_matches_kind(
    rule: &str,
    tool_name: &str,
    input: &Value,
    cwd: &Path,
    kind: RuleKind,
) -> bool {
    let rule = rule.trim();
    if rule.is_empty() {
        return false;
    }
    if !rule.contains('(') {
        if rule.contains('*') && (rule.starts_with("mcp__") || kind != RuleKind::Allow) {
            return wildcard_match(rule, tool_name);
        }

        if rule.starts_with("mcp__") {
            return rule == tool_name || tool_name.starts_with(&format!("{}__", rule));
        }
    }

    let (rule_tool, spec) = split_rule(rule);
    let spec = spec.map(str::trim).filter(|s| !s.is_empty() && *s != "*");

    let name_ok = rule_tool.eq_ignore_ascii_case(tool_name)
        || (rule_tool == "Edit" && is_edit_tool(tool_name))
        || (kind == RuleKind::Deny
            && spec.is_some()
            && rule_tool == "Read"
            && (is_edit_tool(tool_name) || matches!(tool_name, "Grep" | "Glob")))
        // Browser agent (spec section 4.5): a rule may name either
        // spelling, so `BrowserClick` matches `browser_click`; and the
        // `BrowserLogin` class matches a login-gated click/type call.
        || (crate::browser::is_browser_tool(tool_name)
            && crate::browser::norm_tool_name(rule_tool)
                == crate::browser::norm_tool_name(tool_name))
        // Computer-use (stage 2 Phase 2, plan section 6): a rule
        // may name either spelling, so `ComputerType` matches
        // `computer_type`.
        || (crate::computer::is_computer_tool(tool_name)
            && crate::browser::norm_tool_name(rule_tool)
                == crate::browser::norm_tool_name(tool_name))
        || (crate::browser::norm_tool_name(rule_tool) == "browserlogin"
            && browser_login_call(tool_name, input));
    if !name_ok {
        return false;
    }
    let Some(spec) = spec else { return true };
    match rule_tool {
        "Bash" | "bash" => {
            let cmd = input.get("command").and_then(|v| v.as_str()).unwrap_or("");
            bash_rule_matches(spec, cmd)
        }
        t if rule_tool_is_browser(t) => {
            // Host-scoped browser rules (spec section 4.7): the host is
            // the input URL for navigate, the active session's page host
            // for the other tools.
            let url = input.get("url").and_then(|v| v.as_str()).unwrap_or("");
            let host = if url.is_empty() {
                crate::browser::current_browser_host().unwrap_or_default()
            } else {
                host_of(url)
            };
            match spec.strip_prefix("domain:") {
                Some(domain) => host_matches_domain(domain, &host),
                None => {
                    if url.is_empty() {
                        host.contains(spec)
                    } else {
                        url.contains(spec)
                    }
                }
            }
        }
        t if t == "Read" || is_edit_tool(t) => match path_arg(input) {
            Some(fp) => path_rule_matches(cwd, spec, fp),
            None => false,
        },
        "WebFetch" => {
            let url = input.get("url").and_then(|v| v.as_str()).unwrap_or("");
            match spec.strip_prefix("domain:") {
                Some(domain) => domain_matches(domain, url),
                None => url.contains(spec),
            }
        }
        _ => false,
    }
}

fn domain_matches(domain: &str, url: &str) -> bool {
    let domain = domain.trim().to_lowercase();
    let raw = host_raw(url);
    if raw.is_empty() {
        return false;
    }
    if domain == "*" {
        return true;
    }
    if let Some(base) = domain.strip_prefix("*.") {
        return raw.ends_with(&format!(".{}", base));
    }
    host_of(url) == domain.trim_start_matches("www.")
}

pub fn rule_removes_tool(rule: &str, tool_name: &str) -> bool {
    let rule = rule.trim();
    let (rule_tool, spec) = split_rule(rule);
    let tool_level = spec
        .map(|s| s.trim().is_empty() || s.trim() == "*")
        .unwrap_or(true);
    tool_level
        && rule_matches_kind(
            rule_tool,
            tool_name,
            &Value::Null,
            Path::new("/"),
            RuleKind::Deny,
        )
}

fn host_raw(url: &str) -> String {
    let after_scheme = url.split("://").nth(1).unwrap_or(url);
    let host_and_path = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let host = host_and_path
        .split('@')
        .next_back()
        .unwrap_or(host_and_path);
    let host = host.split(':').next().unwrap_or(host);
    host.to_lowercase()
}

fn host_of(url: &str) -> String {
    host_raw(url).trim_start_matches("www.").to_string()
}

fn is_simple_fs_command(command: &str) -> bool {
    match split_compound(command) {
        Some(parts) if !parts.is_empty() => parts.iter().all(|p| {
            matches!(
                p.split_whitespace().next().unwrap_or(""),
                "mkdir" | "touch" | "mv" | "cp"
            )
        }),
        _ => false,
    }
}

fn any_rule<'a>(
    rules: &'a [String],
    tool_name: &str,
    input: &Value,
    cwd: &Path,
    kind: RuleKind,
) -> Option<&'a String> {
    let subs: Vec<Value> = match bash_parts(tool_name, input) {
        Some(Some(parts)) if parts.len() > 1 => parts
            .into_iter()
            .map(|p| serde_json::json!({ "command": p }))
            .collect(),
        _ => Vec::new(),
    };
    rules.iter().find(|r| {
        rule_matches_kind(r, tool_name, input, cwd, kind)
            || subs
                .iter()
                .any(|sub| rule_matches_kind(r, tool_name, sub, cwd, kind))
    })
}

fn allow_covers(rules: &[String], tool_name: &str, input: &Value, cwd: &Path) -> bool {
    let tool_level = |r: &String| {
        let (_, spec) = split_rule(r.trim());
        spec.map(|s| s.trim().is_empty() || s.trim() == "*")
            .unwrap_or(true)
    };
    match bash_parts(tool_name, input) {
        None => rules
            .iter()
            .any(|r| rule_matches_kind(r, tool_name, input, cwd, RuleKind::Allow)),
        Some(None) => rules
            .iter()
            .any(|r| tool_level(r) && rule_matches_kind(r, tool_name, input, cwd, RuleKind::Allow)),
        Some(Some(parts)) if parts.len() <= 1 => rules
            .iter()
            .any(|r| rule_matches_kind(r, tool_name, input, cwd, RuleKind::Allow)),
        Some(Some(parts)) => parts.iter().all(|p| {
            let sub = serde_json::json!({ "command": p });
            rules
                .iter()
                .any(|r| rule_matches_kind(r, tool_name, &sub, cwd, RuleKind::Allow))
        }),
    }
}

fn substitution_bodies(command: &str) -> Vec<String> {
    fn scan(chars: &[char], out: &mut Vec<String>) {
        let (mut sq, mut dq) = (false, false);
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if c == '\\' && !sq {
                i += 2;
                continue;
            }
            if c == '\'' && !dq {
                sq = !sq;
            } else if c == '"' && !sq {
                dq = !dq;
            } else if !sq {
                if c == '$' && chars.get(i + 1) == Some(&'(') {
                    let mut depth = 1usize;
                    let mut j = i + 2;
                    let (mut jsq, mut jdq) = (false, false);
                    while j < chars.len() && depth > 0 {
                        let d = chars[j];
                        if d == '\\' && !jsq {
                            j += 2;
                            continue;
                        }
                        if d == '\'' && !jdq {
                            jsq = !jsq;
                        } else if d == '"' && !jsq {
                            jdq = !jdq;
                        } else if !jsq && !jdq {
                            if d == '(' {
                                depth += 1;
                            } else if d == ')' {
                                depth -= 1;
                            }
                        }
                        j += 1;
                    }
                    if depth == 0 {
                        let inner: String = chars[i + 2..j - 1].iter().collect();
                        out.push(inner.clone());
                        scan(&inner.chars().collect::<Vec<_>>(), out);
                        i = j;
                        continue;
                    }
                } else if c == '`' {
                    let mut j = i + 1;
                    while j < chars.len() {
                        if chars[j] == '\\' {
                            j += 2;
                            continue;
                        }
                        if chars[j] == '`' {
                            break;
                        }
                        j += 1;
                    }
                    if j < chars.len() {
                        let inner: String = chars[i + 1..j].iter().collect();
                        out.push(inner.clone());
                        scan(&inner.chars().collect::<Vec<_>>(), out);
                        i = j + 1;
                        continue;
                    }
                } else if c == '$' && chars.get(i + 1) == Some(&'{') {
                    let mut depth = 1usize;
                    let mut j = i + 2;
                    while j < chars.len() && depth > 0 {
                        match chars[j] {
                            '{' => depth += 1,
                            '}' => depth -= 1,
                            _ => {}
                        }
                        j += 1;
                    }
                    if depth == 0 {
                        let inner: String = chars[i + 2..j - 1].iter().collect();
                        scan(&inner.chars().collect::<Vec<_>>(), out);
                        i = j;
                        continue;
                    }
                }
            }
            i += 1;
        }
    }
    let mut out = Vec::new();
    scan(&command.chars().collect::<Vec<_>>(), &mut out);
    out
}

pub(crate) fn bash_parts(tool_name: &str, input: &Value) -> Option<Option<Vec<String>>> {
    if !tool_name.eq_ignore_ascii_case("Bash") {
        return None;
    }
    let cmd = input.get("command").and_then(|v| v.as_str()).unwrap_or("");
    Some(match split_compound(cmd) {
        None => None,
        Some(parts) => {
            let mut seen: HashSet<String> = parts.iter().cloned().collect();
            let mut all = parts;

            for part in all.clone() {
                for body in substitution_bodies(&part) {
                    match split_compound(&body) {
                        Some(inner) if !inner.is_empty() => {
                            for frag in inner {
                                if seen.insert(frag.clone()) {
                                    all.push(frag);
                                }
                            }
                        }
                        _ => {
                            if seen.insert(body.clone()) {
                                all.push(body);
                            }
                        }
                    }
                }
            }
            Some(all)
        }
    })
}

// Compiled rule matcher (B-724): the compiled matcher is the
// primary rule-layer decision path in `evaluate_full_inner`. It was
// promoted from the shadow-traffic pilot (Leader tin 32100) after
// fixture and live-model measurements showed zero divergences
// against the legacy string matcher. With
// ZEN_SHADOW_RULE_MATCHER=1 the legacy matcher still runs as a
// read-only witness beside it and any divergence is logged; the
// witness never changes the decision, writes a rule, or persists
// anything.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RuleOutcome {
    Deny,
    Ask,
    Allow,
    None,
}

impl RuleOutcome {
    fn as_str(self) -> &'static str {
        match self {
            RuleOutcome::Deny => "deny",
            RuleOutcome::Ask => "ask",
            RuleOutcome::Allow => "allow",
            RuleOutcome::None => "none",
        }
    }
}

struct ShadowRecord {
    tool_name: String,
    primary: RuleOutcome,
    shadow: RuleOutcome,
    primary_latency: Duration,
    shadow_latency: Duration,
    input_hash: String,
}

fn shadow_enabled_from_env() -> bool {
    std::env::var("ZEN_SHADOW_RULE_MATCHER")
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn shadow_input_hash(input: &Value) -> String {
    let bytes = serde_json::to_vec(input).unwrap_or_else(|_| format!("{input:?}").into_bytes());
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    format!("{:012x}", hasher.finish() & 0xffff_ffff_ffff)
}

fn shadow_diverged(record: &ShadowRecord) -> bool {
    record.primary != record.shadow
}

fn format_shadow_record(record: &ShadowRecord) -> String {
    let tool: String = record
        .tool_name
        .chars()
        .map(|c| {
            if c.is_control() || c.is_whitespace() {
                '_'
            } else {
                c
            }
        })
        .collect();
    format!(
        "shadow_rule_matcher tool={} primary_decision={} shadow_decision={} primary_latency_us={} shadow_latency_us={} input_hash={}",
        tool,
        record.primary.as_str(),
        record.shadow.as_str(),
        record.primary_latency.as_micros(),
        record.shadow_latency.as_micros(),
        record.input_hash
    )
}

struct CompiledRuleSet {
    allow: Vec<CompiledRule>,
    ask: Vec<CompiledRule>,
    deny: Vec<CompiledRule>,
    dynamic_allow: Mutex<Vec<Arc<CompiledRule>>>,
}

impl CompiledRuleSet {
    fn new(allow: &[String], ask: &[String], deny: &[String]) -> Self {
        Self {
            allow: compile_rules(allow, RuleKind::Allow),
            ask: compile_rules(ask, RuleKind::Ask),
            deny: compile_rules(deny, RuleKind::Deny),
            dynamic_allow: Mutex::new(Vec::new()),
        }
    }

    fn add_dynamic_allow(&self, rule: &str) {
        let mut dynamic = lock_or_recover(&self.dynamic_allow, "compiled_dynamic_allow");
        if !dynamic.iter().any(|r| r.source == rule) {
            dynamic.push(Arc::new(CompiledRule::compile(rule, RuleKind::Allow)));
        }
    }

    /// Source text of the first deny rule matching the call, in the
    /// same order the legacy `any_rule` reported it (whole input,
    /// then Bash parts), so deny messages keep naming the rule.
    fn deny_match(&self, tool_name: &str, input: &Value, cwd: &Path) -> Option<&str> {
        let mut ctx = CompiledEvalCtx::new(tool_name, input, cwd);
        compiled_first_rule(&self.deny, &mut ctx).map(|r| r.source.as_str())
    }

    fn ask_match(&self, tool_name: &str, input: &Value, cwd: &Path) -> Option<&str> {
        let mut ctx = CompiledEvalCtx::new(tool_name, input, cwd);
        compiled_first_rule(&self.ask, &mut ctx).map(|r| r.source.as_str())
    }

    fn allow_covers(&self, tool_name: &str, input: &Value, cwd: &Path) -> bool {
        let mut ctx = CompiledEvalCtx::new(tool_name, input, cwd);
        let dynamic: Vec<Arc<CompiledRule>> =
            lock_or_recover(&self.dynamic_allow, "compiled_dynamic_allow").clone();
        compiled_allow_covers(&self.allow, &dynamic, &mut ctx)
    }

    fn outcome(&self, tool_name: &str, input: &Value, cwd: &Path) -> RuleOutcome {
        let mut ctx = CompiledEvalCtx::new(tool_name, input, cwd);
        if compiled_any_rule(&self.deny, &mut ctx) {
            return RuleOutcome::Deny;
        }
        if compiled_any_rule(&self.ask, &mut ctx) {
            return RuleOutcome::Ask;
        }
        let dynamic: Vec<Arc<CompiledRule>> =
            lock_or_recover(&self.dynamic_allow, "compiled_dynamic_allow").clone();
        if compiled_allow_covers(&self.allow, &dynamic, &mut ctx) {
            RuleOutcome::Allow
        } else {
            RuleOutcome::None
        }
    }
}

fn compile_rules(rules: &[String], kind: RuleKind) -> Vec<CompiledRule> {
    rules
        .iter()
        .map(|r| CompiledRule::compile(r, kind))
        .collect()
}

struct CompiledRule {
    source: String,
    matcher: CompiledRuleMatcher,
}

enum CompiledRuleMatcher {
    Never,
    BareWildcard(Vec<char>),
    McpPrefix { exact: String, prefix: String },
    Normal(Box<CompiledNormalRule>),
}

struct CompiledNormalRule {
    rule_tool: String,
    rule_tool_norm: String,
    rule_tool_is_edit: bool,
    deny_read_guard: bool,
    browser_login_class: bool,
    tool_level: bool,
    spec: Option<CompiledSpec>,
}

impl CompiledRule {
    fn compile(rule: &str, kind: RuleKind) -> Self {
        let source = rule.to_string();
        let trimmed = rule.trim();
        if trimmed.is_empty() {
            return Self {
                source,
                matcher: CompiledRuleMatcher::Never,
            };
        }
        if !trimmed.contains('(') {
            if trimmed.contains('*') && (trimmed.starts_with("mcp__") || kind != RuleKind::Allow) {
                return Self {
                    source,
                    matcher: CompiledRuleMatcher::BareWildcard(trimmed.chars().collect()),
                };
            }
            if trimmed.starts_with("mcp__") {
                return Self {
                    source,
                    matcher: CompiledRuleMatcher::McpPrefix {
                        exact: trimmed.to_string(),
                        prefix: format!("{trimmed}__"),
                    },
                };
            }
        }
        let (rule_tool, raw_spec) = split_rule(trimmed);
        let tool_level = raw_spec
            .map(|s| s.trim().is_empty() || s.trim() == "*")
            .unwrap_or(true);
        let spec_str = raw_spec
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "*");
        let rule_tool_norm = crate::browser::norm_tool_name(rule_tool);
        let spec = spec_str.map(|s| CompiledSpec::compile(rule_tool, s));
        Self {
            source,
            matcher: CompiledRuleMatcher::Normal(Box::new(CompiledNormalRule {
                rule_tool: rule_tool.to_string(),
                rule_tool_is_edit: rule_tool == "Edit",
                deny_read_guard: kind == RuleKind::Deny
                    && spec_str.is_some()
                    && rule_tool == "Read",
                browser_login_class: rule_tool_norm == "browserlogin",
                rule_tool_norm,
                tool_level,
                spec,
            })),
        }
    }

    fn matches(&self, ctx: &mut CompiledEvalCtx) -> bool {
        match &self.matcher {
            CompiledRuleMatcher::Never => false,
            CompiledRuleMatcher::BareWildcard(pattern) => {
                wildcard_match_chars(pattern, ctx.tool_name_chars())
            }
            CompiledRuleMatcher::McpPrefix { exact, prefix } => {
                exact == ctx.tool_name || ctx.tool_name.starts_with(prefix.as_str())
            }
            CompiledRuleMatcher::Normal(normal) => normal.matches(ctx),
        }
    }

    fn tool_level(&self) -> bool {
        match &self.matcher {
            CompiledRuleMatcher::Normal(normal) => normal.tool_level,
            _ => true,
        }
    }
}

impl CompiledNormalRule {
    fn matches(&self, ctx: &mut CompiledEvalCtx) -> bool {
        let name_ok = self.rule_tool.eq_ignore_ascii_case(ctx.tool_name)
            || (self.rule_tool_is_edit && ctx.tool_is_edit)
            || (self.deny_read_guard
                && (ctx.tool_is_edit || matches!(ctx.tool_name, "Grep" | "Glob")))
            || (ctx.tool_is_browser && self.rule_tool_norm == ctx.tool_norm)
            || (ctx.tool_is_computer && self.rule_tool_norm == ctx.tool_norm)
            || (self.browser_login_class && ctx.browser_login_call());
        if !name_ok {
            return false;
        }
        match &self.spec {
            None => true,
            Some(spec) => spec.matches(ctx),
        }
    }
}

enum CompiledSpec {
    Bash(CompiledBash),
    Browser(CompiledHostSpec),
    Path(CompiledPathMatcher),
    WebFetch(CompiledHostSpec),
    Unsupported,
}

impl CompiledSpec {
    fn compile(rule_tool: &str, spec: &str) -> Self {
        match rule_tool {
            "Bash" | "bash" => Self::Bash(CompiledBash::compile(spec)),
            t if rule_tool_is_browser(t) => Self::Browser(CompiledHostSpec::compile(spec)),
            t if t == "Read" || is_edit_tool(t) => Self::Path(CompiledPathMatcher::compile(spec)),
            "WebFetch" => Self::WebFetch(CompiledHostSpec::compile(spec)),
            _ => Self::Unsupported,
        }
    }

    fn matches(&self, ctx: &mut CompiledEvalCtx) -> bool {
        match self {
            CompiledSpec::Bash(bash) => bash.matches(ctx.bash_command_chars()),
            CompiledSpec::Browser(host_spec) => {
                let url = ctx.input.get("url").and_then(|v| v.as_str()).unwrap_or("");
                let host = if url.is_empty() {
                    crate::browser::current_browser_host().unwrap_or_default()
                } else {
                    host_of(url)
                };
                match &host_spec.domain {
                    Some(domain) => host_matches_domain(domain, &host),
                    None => {
                        if url.is_empty() {
                            host.contains(&host_spec.contains)
                        } else {
                            url.contains(&host_spec.contains)
                        }
                    }
                }
            }
            CompiledSpec::Path(path) => path.matches(ctx),
            CompiledSpec::WebFetch(host_spec) => {
                let url = ctx.input.get("url").and_then(|v| v.as_str()).unwrap_or("");
                match &host_spec.domain {
                    Some(domain) => domain_matches(domain, url),
                    None => url.contains(&host_spec.contains),
                }
            }
            CompiledSpec::Unsupported => false,
        }
    }
}

struct CompiledHostSpec {
    domain: Option<String>,
    contains: String,
}

impl CompiledHostSpec {
    fn compile(spec: &str) -> Self {
        Self {
            domain: spec.strip_prefix("domain:").map(str::to_string),
            contains: spec.to_string(),
        }
    }
}

enum CompiledBash {
    Any,
    PrefixSpace {
        prefix: Vec<char>,
        prefix_space: Vec<char>,
    },
    Pattern(Vec<char>),
}

impl CompiledBash {
    fn compile(spec: &str) -> Self {
        let spec = spec.trim();
        let normalized = match spec.strip_suffix(":*") {
            Some(p) => format!("{} *", p.trim_end()),
            None => spec.to_string(),
        };
        if normalized == "*" {
            return Self::Any;
        }
        if let Some(prefix) = normalized.strip_suffix(" *") {
            let prefix = prefix.trim_end();
            return Self::PrefixSpace {
                prefix: prefix.chars().collect(),
                prefix_space: format!("{prefix} *").chars().collect(),
            };
        }
        Self::Pattern(normalized.chars().collect())
    }

    fn matches(&self, command: &[char]) -> bool {
        match self {
            CompiledBash::Any => true,
            CompiledBash::PrefixSpace {
                prefix,
                prefix_space,
            } => {
                wildcard_match_chars(prefix, command) || wildcard_match_chars(prefix_space, command)
            }
            CompiledBash::Pattern(pattern) => wildcard_match_chars(pattern, command),
        }
    }
}

fn wildcard_match_chars(pattern: &[char], text: &[char]) -> bool {
    // Two-row dynamic programming over pattern x text. Bounded
    // O(pattern * text) work with no backtracking loop, so the
    // shadow matcher always terminates in predictable time.
    let mut prev = vec![false; text.len() + 1];
    prev[0] = true;
    for &pc in pattern {
        let mut cur = vec![false; text.len() + 1];
        if pc == '*' {
            cur[0] = prev[0];
            for ti in 1..=text.len() {
                cur[ti] = prev[ti] || cur[ti - 1];
            }
        } else {
            for ti in 1..=text.len() {
                cur[ti] = prev[ti - 1] && pc == text[ti - 1];
            }
        }
        prev = cur;
    }
    prev[text.len()]
}

enum CompiledPathMatcher {
    Absolute(CompiledAbsolutePath),
    Relative(CompiledRelativePath),
}

struct CompiledAbsolutePath {
    matchers: Vec<globset::GlobMatcher>,
    fallback: PathBuf,
    dir_hint: bool,
    has_drive: bool,
    // Drive-less `//` specs: the pattern must canonicalize against
    // the evaluation cwd drive (see absolute_pattern_path), which is
    // only known at match time, so the rest is kept and the matcher
    // is built per evaluation like the primary path does.
    rest: Option<String>,
}

struct CompiledRelativePath {
    matchers: Vec<globset::GlobMatcher>,
    fallback: PathBuf,
    dir_hint: bool,
    matches_cwd_itself: bool,
}

impl CompiledPathMatcher {
    fn compile(spec: &str) -> Self {
        let dir_hint = spec.ends_with('/') || spec.ends_with("/**");
        let trimmed = spec.trim_end_matches("/**").trim_end_matches('/');
        if let Some(rest) = trimmed.strip_prefix("//") {
            return Self::Absolute(CompiledAbsolutePath {
                matchers: Vec::new(),
                fallback: PathBuf::new(),
                dir_hint,
                has_drive: false,
                rest: Some(rest.to_string()),
            });
        }
        if let Some(rest) = trimmed.strip_prefix("~/") {
            let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("~"));
            return Self::Absolute(CompiledAbsolutePath::compile(home.join(rest), dir_hint));
        }
        if let Some(drive_path) = drive_qualified_spec(trimmed, cfg!(windows)) {
            return Self::Absolute(CompiledAbsolutePath::compile(
                canonicalize_lenient(&PathBuf::from(drive_path)),
                dir_hint,
            ));
        }
        let relative = if let Some(rest) = trimmed
            .strip_prefix("./")
            .or_else(|| trimmed.strip_prefix('/'))
        {
            rest.to_string()
        } else if !trimmed.contains('/') {
            if trimmed.is_empty() {
                // Primary joins `**` with the empty spec, leaving a
                // trailing slash in the glob (`cwd/**/`); keep that
                // spelling so the shadow reproduces its matching.
                "**/".to_string()
            } else {
                format!("**/{trimmed}")
            }
        } else {
            trimmed.to_string()
        };
        Self::Relative(CompiledRelativePath::compile(relative, dir_hint))
    }

    fn matches(&self, ctx: &mut CompiledEvalCtx) -> bool {
        let cwd = ctx.cwd.to_path_buf();
        let Some(targets) = ctx.path_targets() else {
            return false;
        };
        match self {
            CompiledPathMatcher::Absolute(absolute) => {
                let rebuilt;
                let absolute = match &absolute.rest {
                    Some(rest) => {
                        rebuilt = CompiledAbsolutePath::compile(
                            absolute_pattern_path(&cwd, rest),
                            absolute.dir_hint,
                        );
                        &rebuilt
                    }
                    None => absolute,
                };
                let selected: &[String] = if absolute.has_drive {
                    &targets.absolute[..targets.absolute.len().min(1)]
                } else {
                    &targets.absolute[..]
                };
                glob_match_any(&absolute.matchers, selected)
                    || fallback_match(&absolute.fallback, absolute.dir_hint, selected)
            }
            CompiledPathMatcher::Relative(relative) => {
                // An empty relative target is the cwd itself. Primary
                // matches it only through the component fallback for a
                // pattern that normalizes to the cwd (for example
                // `./.`); a relative `**` glob must not match it even
                // though globset accepts an empty candidate.
                let non_empty: Vec<&String> = targets
                    .relative
                    .iter()
                    .filter(|target| !target.is_empty())
                    .collect();
                let globbed = relative.matchers.iter().any(|matcher| {
                    non_empty.iter().any(|target| {
                        matcher
                            .is_match_candidate(&globset::Candidate::from_bytes(target.as_bytes()))
                    })
                });
                globbed
                    || fallback_match(&relative.fallback, relative.dir_hint, &targets.relative)
                    || (relative.matches_cwd_itself
                        && targets.relative.iter().any(|target| target.is_empty()))
            }
        }
    }
}

impl CompiledAbsolutePath {
    fn compile(pattern_path: PathBuf, dir_hint: bool) -> Self {
        let pattern_slash = slash_path(&pattern_path);
        Self {
            matchers: compile_globs(&pattern_slash, dir_hint),
            fallback: PathBuf::from(&pattern_slash),
            dir_hint,
            has_drive: has_drive_prefix(&pattern_path),
            rest: None,
        }
    }
}

impl CompiledRelativePath {
    fn compile(relative: String, dir_hint: bool) -> Self {
        let pattern_slash = if cfg!(windows) {
            relative.replace('\\', "/")
        } else {
            relative
        };
        // Primary builds this template as an absolute pattern
        // (`cwd/**/`), which globset matches against nothing; the
        // relative spelling `**/` would match every candidate.
        // Keep only the component fallback for that one template.
        let matchers = if pattern_slash == "**/" {
            Vec::new()
        } else {
            compile_globs(&pattern_slash, dir_hint)
        };
        Self {
            matches_cwd_itself: pattern_slash == "." || pattern_slash.is_empty(),
            matchers,
            fallback: PathBuf::from(&pattern_slash),
            dir_hint,
        }
    }
}

fn compile_glob(pattern: &str) -> Option<globset::GlobMatcher> {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .ok()
        .map(|g| g.compile_matcher())
}

fn compile_globs(pattern_slash: &str, dir_hint: bool) -> Vec<globset::GlobMatcher> {
    let mut matchers = Vec::new();
    if let Some(matcher) = compile_glob(pattern_slash) {
        matchers.push(matcher);
    }
    if dir_hint && let Some(matcher) = compile_glob(&format!("{pattern_slash}/**")) {
        matchers.push(matcher);
    }
    matchers
}

fn glob_match_any(matchers: &[globset::GlobMatcher], targets: &[String]) -> bool {
    matchers.iter().any(|matcher| {
        targets.iter().any(|target| {
            matcher.is_match_candidate(&globset::Candidate::from_bytes(target.as_bytes()))
        })
    })
}

fn fallback_match(pattern: &Path, dir_hint: bool, targets: &[String]) -> bool {
    targets.iter().any(|target| {
        let target_pb = PathBuf::from(target);
        target_pb.as_path() == pattern || (dir_hint && target_pb.starts_with(pattern))
    })
}

fn slash_path(p: &Path) -> String {
    let s = p.to_string_lossy();
    if cfg!(windows) {
        s.replace('\\', "/")
    } else {
        s.into_owned()
    }
}

struct PathTargets {
    absolute: Vec<String>,
    relative: Vec<String>,
}

fn strip_cwd_prefix(cwd_slash: &str, target: &str) -> Option<String> {
    if target == cwd_slash {
        return Some(String::new());
    }
    if cwd_slash == "/" {
        return target.strip_prefix('/').map(str::to_string);
    }
    target
        .strip_prefix(&format!("{cwd_slash}/"))
        .map(str::to_string)
}

fn compute_path_targets(cwd: &Path, candidate: &str) -> PathTargets {
    let cwd_canonical = canonicalize_lenient(cwd);
    let cwd_slash = slash_path(&cwd_canonical);
    let target = canonicalize_lenient(&resolve_path(cwd, candidate));
    let target_slash = slash_path(&target);
    let mut absolute = vec![target_slash.clone()];
    if let Some(stripped) = drive_stripped_target(&cwd_slash, &target_slash, cfg!(windows)) {
        absolute.push(stripped);
    }
    let mut relative = Vec::new();
    for target in &absolute {
        if let Some(rest) = strip_cwd_prefix(&cwd_slash, target)
            && !relative.contains(&rest)
        {
            relative.push(rest);
        }
    }
    PathTargets { absolute, relative }
}

fn drive_stripped_target(cwd_slash: &str, target_slash: &str, is_windows: bool) -> Option<String> {
    let cwd_drive = drive_prefix_of(cwd_slash);
    let target_drive = drive_prefix_of(target_slash);
    if is_windows && target_drive.is_some() && (cwd_drive.is_none() || cwd_drive == target_drive) {
        Some(target_slash[2..].to_string())
    } else {
        None
    }
}

struct CompiledEvalCtx<'a> {
    tool_name: &'a str,
    input: &'a Value,
    cwd: &'a Path,
    tool_norm: String,
    tool_is_edit: bool,
    tool_is_browser: bool,
    tool_is_computer: bool,
    tool_name_chars: Option<Vec<char>>,
    bash_command_chars: Option<Vec<char>>,
    browser_login_call: Option<bool>,
    path_targets: Option<Option<PathTargets>>,
}

impl<'a> CompiledEvalCtx<'a> {
    fn new(tool_name: &'a str, input: &'a Value, cwd: &'a Path) -> Self {
        Self {
            tool_name,
            input,
            cwd,
            tool_norm: crate::browser::norm_tool_name(tool_name),
            tool_is_edit: is_edit_tool(tool_name),
            tool_is_browser: crate::browser::is_browser_tool(tool_name),
            tool_is_computer: crate::computer::is_computer_tool(tool_name),
            tool_name_chars: None,
            bash_command_chars: None,
            browser_login_call: None,
            path_targets: None,
        }
    }

    fn tool_name_chars(&mut self) -> &[char] {
        if self.tool_name_chars.is_none() {
            self.tool_name_chars = Some(self.tool_name.chars().collect());
        }
        self.tool_name_chars.as_deref().unwrap_or(&[])
    }

    fn bash_command_chars(&mut self) -> &[char] {
        if self.bash_command_chars.is_none() {
            let command = self
                .input
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            self.bash_command_chars = Some(command.trim().chars().collect());
        }
        self.bash_command_chars.as_deref().unwrap_or(&[])
    }

    fn browser_login_call(&mut self) -> bool {
        if self.browser_login_call.is_none() {
            self.browser_login_call = Some(browser_login_call(self.tool_name, self.input));
        }
        self.browser_login_call.unwrap_or(false)
    }

    fn path_targets(&mut self) -> Option<&PathTargets> {
        if self.path_targets.is_none() {
            self.path_targets = Some(
                path_arg(self.input).map(|candidate| compute_path_targets(self.cwd, candidate)),
            );
        }
        self.path_targets
            .as_ref()
            .and_then(|targets| targets.as_ref())
    }
}

fn compiled_first_rule<'a>(
    rules: &'a [CompiledRule],
    ctx: &mut CompiledEvalCtx,
) -> Option<&'a CompiledRule> {
    let tool_name = ctx.tool_name;
    let cwd = ctx.cwd;
    let subs: Vec<Value> = match bash_parts(tool_name, ctx.input) {
        Some(Some(parts)) if parts.len() > 1 => parts
            .into_iter()
            .map(|p| serde_json::json!({ "command": p }))
            .collect(),
        _ => Vec::new(),
    };
    rules.iter().find(|rule| {
        rule.matches(ctx)
            || subs.iter().any(|sub| {
                let mut sub_ctx = CompiledEvalCtx::new(tool_name, sub, cwd);
                rule.matches(&mut sub_ctx)
            })
    })
}

fn compiled_any_rule(rules: &[CompiledRule], ctx: &mut CompiledEvalCtx) -> bool {
    compiled_first_rule(rules, ctx).is_some()
}

fn compiled_allow_covers(
    allow: &[CompiledRule],
    dynamic: &[Arc<CompiledRule>],
    ctx: &mut CompiledEvalCtx,
) -> bool {
    let any_allow = |ctx: &mut CompiledEvalCtx| {
        allow.iter().any(|r| r.matches(ctx)) || dynamic.iter().any(|r| r.matches(ctx))
    };
    let any_tool_level_allow = |ctx: &mut CompiledEvalCtx| {
        allow.iter().any(|r| r.tool_level() && r.matches(ctx))
            || dynamic.iter().any(|r| r.tool_level() && r.matches(ctx))
    };
    match bash_parts(ctx.tool_name, ctx.input) {
        None => any_allow(ctx),
        Some(None) => any_tool_level_allow(ctx),
        Some(Some(parts)) if parts.len() <= 1 => any_allow(ctx),
        Some(Some(parts)) => parts.iter().all(|part| {
            let sub = serde_json::json!({ "command": part });
            let mut sub_ctx = CompiledEvalCtx::new(ctx.tool_name, &sub, ctx.cwd);
            any_allow(&mut sub_ctx)
        }),
    }
}

impl RulePermissions {
    /// Legacy string-matcher outcome, kept only as the reverse-shadow
    /// witness (B-724). Decisions never read this.
    fn legacy_rule_outcome(&self, tool_name: &str, input: &Value, cwd: &Path) -> RuleOutcome {
        if any_rule(&self.deny, tool_name, input, cwd, RuleKind::Deny).is_some() {
            RuleOutcome::Deny
        } else if any_rule(&self.ask, tool_name, input, cwd, RuleKind::Ask).is_some() {
            RuleOutcome::Ask
        } else if allow_covers(&self.effective_allow(), tool_name, input, cwd) {
            RuleOutcome::Allow
        } else {
            RuleOutcome::None
        }
    }

    /// Reverse shadow (B-724): with ZEN_SHADOW_RULE_MATCHER=1 the
    /// legacy matcher runs beside the compiled primary so divergences
    /// can be logged. `primary` is the compiled outcome that decided;
    /// `shadow` is the legacy witness outcome.
    fn shadow_record(&self, tool_name: &str, input: &Value, cwd: &Path) -> Option<ShadowRecord> {
        if !self.shadow_legacy {
            return None;
        }
        let primary_start = Instant::now();
        let primary = self.compiled.outcome(tool_name, input, cwd);
        let primary_latency = primary_start.elapsed();
        let shadow_start = Instant::now();
        let shadow_outcome = self.legacy_rule_outcome(tool_name, input, cwd);
        let shadow_latency = shadow_start.elapsed();
        Some(ShadowRecord {
            tool_name: tool_name.to_string(),
            primary,
            shadow: shadow_outcome,
            primary_latency,
            shadow_latency,
            input_hash: shadow_input_hash(input),
        })
    }
}

pub struct RulePermissions {
    /// The mode decisions are evaluated under. A Mutex (not a plain
    /// field) so `session/set_mode` can change it through the shared
    /// `Arc<dyn PermissionChecker>` after construction (M4, Phase 2 #9).
    mode: Mutex<PermissionMode>,
    pub allow: Vec<String>,
    pub ask: Vec<String>,
    pub deny: Vec<String>,
    pub local_settings_path: Option<PathBuf>,
    /// Permissions classifier settings (Flightdeck Phase 2).
    pub classifier: zen_core::ClassifierSettings,

    dynamic_allow: Mutex<Vec<String>>,
    /// Compiled rule matcher: the primary rule-layer decision path
    /// (B-724). Always built; `add_allow_rule` compiles into it
    /// immediately.
    compiled: CompiledRuleSet,
    /// Reverse-shadow witness switch (ZEN_SHADOW_RULE_MATCHER=1):
    /// run the legacy string matcher beside the compiled primary and
    /// log divergences. Never affects decisions.
    shadow_legacy: bool,
}

impl RulePermissions {
    pub fn new(
        mode: PermissionMode,
        settings: &PermissionSettings,
        cli_allow: Vec<String>,
        cli_deny: Vec<String>,
        local_settings_path: Option<PathBuf>,
    ) -> Self {
        let mut allow = settings.allow.clone();
        allow.extend(cli_allow);
        let mut deny = settings.deny.clone();
        deny.extend(cli_deny);
        let compiled = CompiledRuleSet::new(&allow, &settings.ask, &deny);
        Self {
            mode: Mutex::new(mode),
            allow,
            ask: settings.ask.clone(),
            deny,
            local_settings_path,
            classifier: settings.classifier.clone(),
            dynamic_allow: Mutex::new(Vec::new()),
            compiled,
            shadow_legacy: shadow_enabled_from_env(),
        }
    }

    /// The mode decisions are currently evaluated under (M4).
    pub fn current_mode(&self) -> PermissionMode {
        *lock_or_recover(&self.mode, "mode")
    }

    pub fn effective_allow(&self) -> Vec<String> {
        let mut v = self.allow.clone();
        v.extend(
            lock_or_recover(&self.dynamic_allow, "dynamic_allow")
                .iter()
                .cloned(),
        );
        v
    }

    fn working_dirs(&self, ctx: &ToolContext) -> Vec<PathBuf> {
        let mut dirs = vec![canonicalize_lenient(&ctx.cwd())];
        for d in &ctx.extra_dirs {
            dirs.push(canonicalize_lenient(d));
        }
        dirs
    }

    fn path_inside_workdir(&self, input: &Value, ctx: &ToolContext) -> bool {
        let Some(fp) = path_arg(input) else {
            return false;
        };
        let target = canonicalize_lenient(&resolve_path(&ctx.cwd(), fp));
        self.working_dirs(ctx).iter().any(|d| target.starts_with(d))
    }

    fn fs_args_inside_workdir(&self, command: &str, ctx: &ToolContext) -> bool {
        if command.contains(['`', '>', '<', '$']) {
            return false;
        }
        let cwd = ctx.cwd();
        let dirs = self.working_dirs(ctx);
        split_compound(command)
            .unwrap_or_default()
            .iter()
            .all(|part| {
                part.split_whitespace()
                    .skip(1)
                    // A `--opt=value` argument hides a path after the
                    // `=` (issue #322): `cp --target-directory=/etc`
                    // must not slip past as a plain flag. The value
                    // after the first `=` is checked as a path; a bare
                    // flag (`--verbose`, `-p`) carries no path.
                    .filter_map(|a| {
                        if let Some(rest) = a.strip_prefix('-')
                            && let Some(eq) = rest.find('=')
                        {
                            Some(&rest[eq + 1..])
                        } else if a.starts_with('-') {
                            None
                        } else {
                            Some(a)
                        }
                    })
                    .filter(|a| !a.is_empty())
                    .all(|arg| {
                        let arg = arg.trim_matches(|c| c == '"' || c == '\'');

                        let target = canonicalize_lenient(&resolve_path(&cwd, arg));
                        dirs.iter().any(|d| target.starts_with(d))
                    })
            })
    }

    fn evaluate(
        &self,
        tool_name: &str,
        input: &Value,
        read_only: bool,
        ctx: &ToolContext,
    ) -> PermissionDecision {
        self.evaluate_full(tool_name, input, read_only, ctx).0
    }

    /// Full gate evaluation with the browser audit log (spec section
    /// 4.8): every browser tool decision is logged with tool, host,
    /// decision, and mode. The log never includes typed text or
    /// cookies.
    fn evaluate_full(
        &self,
        tool_name: &str,
        input: &Value,
        read_only: bool,
        ctx: &ToolContext,
    ) -> (PermissionDecision, GateInfo) {
        let result = self.evaluate_full_inner(tool_name, input, read_only, ctx);
        if crate::browser::is_browser_tool(tool_name) {
            let decision = match &result.0 {
                PermissionDecision::Allow => "allow",
                PermissionDecision::Ask => "ask",
                PermissionDecision::Deny(_) => "deny",
            };
            let host = crate::browser::current_browser_host().unwrap_or_default();
            eprintln!(
                "browser permission: tool={tool_name} host={host} decision={decision} mode={} reason={}",
                self.current_mode().as_str(),
                result.1.reason_code
            );
        }
        // Computer-use audit (plan section 6): every computer tool
        // decision is logged with tool, focused window, decision,
        // and mode. The log never includes typed text.
        if crate::computer::is_computer_tool(tool_name) {
            let session_key = if ctx.session_id.is_empty() {
                "default".to_string()
            } else {
                ctx.session_id.clone()
            };
            // Phase 3: the audit names the target window/app of
            // the call, not just the focused window.
            let window = crate::computer::audit_target_label(&session_key, tool_name, input);
            eprintln!(
                "{}",
                computer_permission_audit_line(
                    tool_name,
                    &window,
                    &result.0,
                    self.current_mode().as_str(),
                    &result.1.reason_code,
                )
            );
        }
        if let Some(record) = self.shadow_record(tool_name, input, &ctx.cwd())
            && shadow_diverged(&record)
        {
            eprintln!("{}", format_shadow_record(&record));
        }
        result
    }

    /// The full gate evaluation (Flightdeck Phase 2): the decision
    /// plus the GATE bucket and reason code that produced it. The
    /// classifier verdict is computed once here and reused by both
    /// the dangerous hard-deny and the safe auto-allow below.
    fn evaluate_full_inner(
        &self,
        tool_name: &str,
        input: &Value,
        read_only: bool,
        ctx: &ToolContext,
    ) -> (PermissionDecision, GateInfo) {
        let cwd = ctx.cwd();
        let mode = self.current_mode();
        let allowed = self.compiled.allow_covers(tool_name, input, &cwd);
        let classification = if self.classifier.enabled {
            Some(crate::classifier::classify(
                tool_name,
                input,
                &cwd,
                &self.working_dirs(ctx),
            ))
        } else {
            None
        };
        // Reason code for an Ask that reaches the mode fallback: a
        // labelled mutation (warn.*, sudo escalation) keeps its label
        // so the approver sees why the call is flagged.
        let ask_code = match &classification {
            Some(c)
                if c.class == crate::classifier::RiskClass::Mutating
                    && c.reason_code != "mutating.default" =>
            {
                c.reason_code.to_string()
            }
            _ => format!("mode.{}", mode.as_str()),
        };

        // 1. Deny rules: the highest layer, unchanged.
        if let Some(rule) = self.compiled.deny_match(tool_name, input, &cwd) {
            return (
                PermissionDecision::Deny(format!("Denied by rule '{}'", rule)),
                GateInfo {
                    bucket: GateBucket::Denied,
                    reason_code: format!("rule:{rule}"),
                },
            );
        }

        // 2. Classifier hard-deny of dangerous calls (D2: an exact
        // allow rule still wins; bypass mode does NOT override this).
        if let Some(c) = &classification
            && c.class == crate::classifier::RiskClass::Dangerous
            && !allowed
        {
            return (
                PermissionDecision::Deny(format!(
                    "Blocked by classifier [{}]: {}",
                    c.reason_code, c.reason
                )),
                GateInfo {
                    bucket: GateBucket::Denied,
                    reason_code: c.reason_code.to_string(),
                },
            );
        }

        // 2b. Browser tools (spec section 4): the permission gate for
        // the six browser tools. Classification comes from the selector
        // text, the `submit` flag, and the cached page state; the mark
        // is recorded for the runtime re-check in `browser.rs`.
        // Login, submit, and destructive actions always need their own
        // approval: Ask directly, never via `resolve_ask` (its
        // BypassPermissions arm would turn the Ask into Allow).
        if crate::browser::is_browser_tool(tool_name) {
            // Rule 1: Plan mode blocks every browser tool, read-only
            // included.
            if mode == PermissionMode::Plan {
                return (
                    PermissionDecision::Deny("plan mode: browser tools are not available".into()),
                    GateInfo {
                        bucket: GateBucket::Denied,
                        reason_code: "mode.plan.browser".into(),
                    },
                );
            }
            if crate::browser::is_browser_mutating(tool_name) {
                let session_key = if ctx.session_id.is_empty() {
                    "default".to_string()
                } else {
                    ctx.session_id.clone()
                };
                let (mark, _) =
                    crate::browser::classify_browser_call(tool_name, input, &session_key);
                // Rule 9 + section 5: login, submit, and destructive
                // actions always need a separate approval, in every
                // mode, and no allow rule overrides this.
                if mark.login {
                    return (
                        PermissionDecision::Ask,
                        GateInfo {
                            bucket: GateBucket::Classifier,
                            reason_code: "browser.login".into(),
                        },
                    );
                }
                if mark.submit || mark.destructive {
                    return (
                        PermissionDecision::Ask,
                        GateInfo {
                            bucket: GateBucket::Classifier,
                            reason_code: "browser.submit".into(),
                        },
                    );
                }
                // Rule 4: BypassPermissions never auto-allows
                // click/type, even though it skips asking for other
                // tools. Read-only browser tools follow the general
                // gate below.
                if mode == PermissionMode::BypassPermissions {
                    return (
                        PermissionDecision::Ask,
                        GateInfo {
                            bucket: GateBucket::Classifier,
                            reason_code: "browser.mutating".into(),
                        },
                    );
                }
            }
        }

        // 2c. Computer-use tools (stage 2): Plan blocks every
        // computer tool, read-only included — the same carve-out
        // as the browser tools above. The Phase 2 input tools copy
        // the browser mutating rules: a password-field or
        // destructive target always needs its own approval (Ask
        // directly, never via `resolve_ask`, and no allow rule
        // overrides it), and BypassPermissions never auto-allows
        // input. AskAll and Default fall through to the general
        // gate below, which asks for non-read-only tools.
        if crate::computer::is_computer_tool(tool_name) {
            if mode == PermissionMode::Plan {
                return (
                    PermissionDecision::Deny("plan mode: computer tools are not available".into()),
                    GateInfo {
                        bucket: GateBucket::Denied,
                        reason_code: "mode.plan.computer".into(),
                    },
                );
            }
            if crate::computer::is_computer_mutating(tool_name) {
                let session_key = if ctx.session_id.is_empty() {
                    "default".to_string()
                } else {
                    ctx.session_id.clone()
                };
                // Phase 3 window tools classify their target
                // window/app; Phase 2 input tools classify the
                // focused window (plus the chord, for key).
                let mark = if crate::computer::is_computer_window_tool(tool_name) {
                    crate::computer::classify_window_call(tool_name, &session_key, input)
                } else {
                    let chord = if tool_name == crate::computer::COMPUTER_KEY {
                        input
                            .get("key")
                            .and_then(|v| v.as_str())
                            .and_then(|k| crate::computer::parse_key_chord(k).ok())
                    } else {
                        None
                    };
                    crate::computer::classify_computer_call(tool_name, &session_key, chord.as_ref())
                };
                if mark.password {
                    return (
                        PermissionDecision::Ask,
                        GateInfo {
                            bucket: GateBucket::Classifier,
                            reason_code: "computer.password".into(),
                        },
                    );
                }
                if mark.destructive {
                    return (
                        PermissionDecision::Ask,
                        GateInfo {
                            bucket: GateBucket::Classifier,
                            reason_code: "computer.destructive".into(),
                        },
                    );
                }
                if mark.unsaved {
                    return (
                        PermissionDecision::Ask,
                        GateInfo {
                            bucket: GateBucket::Classifier,
                            reason_code: "computer.unsaved".into(),
                        },
                    );
                }
                if mark.unclassified {
                    return (
                        PermissionDecision::Ask,
                        GateInfo {
                            bucket: GateBucket::Classifier,
                            reason_code: "computer.unclassified".into(),
                        },
                    );
                }
                // Phase 3 window tools ask in every mode and no
                // allow rule auto-allows them (launching an app
                // is strictly more powerful than a click, whose
                // plain case an allow rule may pass in Default);
                // Phase 2 input tools keep the Bypass carve-out.
                if crate::computer::is_computer_window_tool(tool_name)
                    || mode == PermissionMode::BypassPermissions
                {
                    return (
                        PermissionDecision::Ask,
                        GateInfo {
                            bucket: GateBucket::Classifier,
                            reason_code: "computer.mutating".into(),
                        },
                    );
                }
            }
        }

        // 3. Plan mode: only read-only tools run.
        if mode == PermissionMode::Plan && !read_only {
            return (
                PermissionDecision::Deny("plan mode: only read-only tools are available".into()),
                GateInfo {
                    bucket: GateBucket::Denied,
                    reason_code: "mode.plan".into(),
                },
            );
        }

        // 4. Ask rules.
        if let Some(rule) = self.compiled.ask_match(tool_name, input, &cwd) {
            let decision = self.resolve_ask(format!("Ask rule '{}' matches", rule));
            let info = match &decision {
                PermissionDecision::Allow => GateInfo {
                    bucket: GateBucket::Allowed,
                    reason_code: "mode.bypassPermissions".into(),
                },
                PermissionDecision::Deny(_) => GateInfo {
                    bucket: GateBucket::Denied,
                    reason_code: format!("mode.{}", mode.as_str()),
                },
                PermissionDecision::Ask => GateInfo {
                    bucket: GateBucket::Classifier,
                    reason_code: format!("rule:{rule}"),
                },
            };
            return (decision, info);
        }

        // 5+6. Allow rules, then bypass mode.
        if mode == PermissionMode::BypassPermissions {
            return (
                PermissionDecision::Allow,
                GateInfo {
                    bucket: GateBucket::Allowed,
                    reason_code: "mode.bypassPermissions".into(),
                },
            );
        }

        // askAll: an allow rule never self-allows, and a read-only tool
        // never auto-allows. Everything past the deny/ask rules above
        // falls through to the mode match, which asks.
        if allowed
            && mode != PermissionMode::AskAll
            && !(mode == PermissionMode::DontAsk
                && (crate::browser::is_browser_mutating(tool_name)
                    || crate::computer::is_computer_mutating(tool_name)))
        {
            return (
                PermissionDecision::Allow,
                GateInfo {
                    bucket: GateBucket::Allowed,
                    reason_code: "rule.allow".into(),
                },
            );
        }

        // 7. Read-only tools, then classifier-Safe auto-allow (D3:
        // only when safeAutoAllow is switched on in settings).
        if (read_only || tool_is_read_only(tool_name)) && mode != PermissionMode::AskAll {
            return (
                PermissionDecision::Allow,
                GateInfo {
                    bucket: GateBucket::Allowed,
                    reason_code: "safe.read-only".into(),
                },
            );
        }
        if let Some(c) = &classification
            && c.class == crate::classifier::RiskClass::Safe
            && self.classifier.safe_auto_allow
            && mode != PermissionMode::AskAll
        {
            return (
                PermissionDecision::Allow,
                GateInfo {
                    bucket: GateBucket::Allowed,
                    reason_code: c.reason_code.to_string(),
                },
            );
        }

        // 8. Mode fallback.
        match mode {
            PermissionMode::AcceptEdits => {
                // Browser agent (spec section 4, rule 3): AcceptEdits
                // only waives asking for file edits, never for browser
                // click/type, which still ask.
                let is_edit = is_edit_tool(tool_name)
                    && !crate::browser::is_browser_mutating(tool_name)
                    && !crate::computer::is_computer_mutating(tool_name);
                if is_edit && self.path_inside_workdir(input, ctx) {
                    return (
                        PermissionDecision::Allow,
                        GateInfo {
                            bucket: GateBucket::Allowed,
                            reason_code: "mode.acceptEdits".into(),
                        },
                    );
                }
                if tool_name == "Bash" {
                    let cmd = input.get("command").and_then(|v| v.as_str()).unwrap_or("");
                    if is_simple_fs_command(cmd) && self.fs_args_inside_workdir(cmd, ctx) {
                        return (
                            PermissionDecision::Allow,
                            GateInfo {
                                bucket: GateBucket::Allowed,
                                reason_code: "mode.acceptEdits".into(),
                            },
                        );
                    }
                }
                (
                    PermissionDecision::Ask,
                    GateInfo {
                        bucket: GateBucket::Classifier,
                        reason_code: ask_code,
                    },
                )
            }
            PermissionMode::DontAsk => (
                PermissionDecision::Deny("dontAsk mode: permission request suppressed".into()),
                GateInfo {
                    bucket: GateBucket::Denied,
                    reason_code: "mode.dontAsk".into(),
                },
            ),
            PermissionMode::AskAll => (
                PermissionDecision::Ask,
                GateInfo {
                    bucket: GateBucket::Classifier,
                    reason_code: ask_code,
                },
            ),
            PermissionMode::Default | PermissionMode::Plan | PermissionMode::BypassPermissions => (
                PermissionDecision::Ask,
                GateInfo {
                    bucket: GateBucket::Classifier,
                    reason_code: ask_code,
                },
            ),
        }
    }

    fn resolve_ask(&self, reason: String) -> PermissionDecision {
        match self.current_mode() {
            PermissionMode::DontAsk => {
                PermissionDecision::Deny(format!("{} (dontAsk mode denies prompts)", reason))
            }

            PermissionMode::Plan => PermissionDecision::Deny("plan mode".into()),
            PermissionMode::BypassPermissions => PermissionDecision::Allow,
            _ => PermissionDecision::Ask,
        }
    }
}

impl PermissionChecker for RulePermissions {
    fn check(
        &self,
        tool_name: &str,
        input: &Value,
        read_only: bool,
        ctx: &ToolContext,
    ) -> PermissionDecision {
        self.evaluate(tool_name, input, read_only, ctx)
    }

    fn gate_decision(
        &self,
        tool_name: &str,
        input: &Value,
        read_only: bool,
        ctx: &ToolContext,
    ) -> (PermissionDecision, GateInfo) {
        self.evaluate_full(tool_name, input, read_only, ctx)
    }

    fn ask_rule_matches(&self, tool_name: &str, input: &Value, ctx: &ToolContext) -> bool {
        self.compiled
            .ask_match(tool_name, input, &ctx.cwd())
            .is_some()
    }

    fn set_mode(&self, mode: PermissionMode) {
        *lock_or_recover(&self.mode, "mode") = mode;
    }

    fn add_allow_rule(&self, rule: &str) {
        let rule = rule.trim();
        if rule.is_empty() {
            return;
        }
        {
            let mut dyn_rules = lock_or_recover(&self.dynamic_allow, "dynamic_allow");
            if !dyn_rules.iter().any(|r| r == rule) {
                dyn_rules.push(rule.to_string());
            }
        }
        self.compiled.add_dynamic_allow(rule);
        if let Some(path) = &self.local_settings_path
            && let Err(e) = persist_allow_rule(path, rule)
        {
            eprintln!(
                "warning: could not save rule '{}' to {}: {}",
                rule,
                path.display(),
                e
            );
        }
    }
}

pub fn persist_allow_rule(path: &Path, rule: &str) -> anyhow::Result<()> {
    let mut root: Value = match std::fs::read_to_string(path) {
        Ok(text) if !text.trim().is_empty() => {
            serde_json::from_str(&text).unwrap_or_else(|_| Value::Object(Default::default()))
        }
        _ => Value::Object(Default::default()),
    };
    if !root.is_object() {
        root = Value::Object(Default::default());
    }
    let obj = root
        .as_object_mut()
        .expect("root is an object: coerced to one above");
    let perms = obj
        .entry("permissions")
        .or_insert_with(|| Value::Object(Default::default()));
    if !perms.is_object() {
        *perms = Value::Object(Default::default());
    }
    let perms = perms
        .as_object_mut()
        .expect("permissions entry is an object: coerced to one above");
    let allow = perms.entry("allow").or_insert_with(|| Value::Array(vec![]));
    if !allow.is_array() {
        *allow = Value::Array(vec![]);
    }
    let arr = allow
        .as_array_mut()
        .expect("allow entry is an array: coerced to one above");
    let already = arr.iter().any(|v| v.as_str() == Some(rule));
    if !already {
        arr.push(Value::String(rule.to_string()));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, serde_json::to_string_pretty(&root)?)?;
    Ok(())
}

/// Whether this browser call is a login call (spec section 5): typing
/// into a password field, or clicking submit on a form that holds a
/// password field. Used for `BrowserLogin` rules. Mirrors the gate
/// classification in `browser.rs`; with no input and no active session
/// it is conservatively false.
/// Whether a rule's tool name refers to a browser tool (either
/// spelling) or to the `BrowserLogin` class (spec section 4.5).
/// `norm_tool_name` drops `_`, so the comparison normalises both sides
/// (via the tool constants, so a rename stays correct) instead of
/// matching the canonical spelling only.
fn rule_tool_is_browser(rule_tool: &str) -> bool {
    let norm = crate::browser::norm_tool_name(rule_tool);
    [
        crate::browser::BROWSER_NAVIGATE,
        crate::browser::BROWSER_CLICK,
        crate::browser::BROWSER_TYPE,
        crate::browser::BROWSER_CONTENT,
        crate::browser::BROWSER_SCREENSHOT,
        crate::browser::BROWSER_WAIT,
    ]
    .iter()
    .any(|c| crate::browser::norm_tool_name(c) == norm)
        || norm == "browserlogin"
}

fn browser_login_call(tool_name: &str, input: &Value) -> bool {
    if !crate::browser::is_browser_mutating(tool_name) {
        return false;
    }
    crate::browser::classify_current_browser_call(tool_name, input).1
}

/// Host-vs-domain match, shared by browser rules (spec section 4.7).
/// `*.example.com` matches subdomains; a bare domain matches exactly
/// (ignoring a `www.` prefix); `*` matches any non-empty host.
fn host_matches_domain(domain: &str, host: &str) -> bool {
    let domain = domain.trim().to_lowercase();
    let host = host.trim().to_lowercase();
    if host.is_empty() {
        return false;
    }
    if domain == "*" {
        return true;
    }
    if let Some(base) = domain.strip_prefix("*.") {
        return host.ends_with(&format!(".{base}"));
    }
    host.trim_start_matches("www.") == domain.trim_start_matches("www.")
}

/// The computer permission audit line (plan section 6). Split
/// from the `eprintln!` so the exact format is unit-testable.
fn computer_permission_audit_line(
    tool_name: &str,
    window: &str,
    decision: &PermissionDecision,
    mode: &str,
    reason_code: &str,
) -> String {
    let decision = match decision {
        PermissionDecision::Allow => "allow",
        PermissionDecision::Ask => "ask",
        PermissionDecision::Deny(_) => "deny",
    };
    format!(
        "computer permission: tool={tool_name} window={window} decision={decision} mode={mode} reason={reason_code}"
    )
}

pub fn suggested_rule(tool_name: &str, input: &Value) -> Option<String> {
    match tool_name {
        "Bash" => input
            .get("command")
            .and_then(|v| v.as_str())
            .map(|c| format!("Bash({})", c)),
        "Read" | "Edit" | "MultiEdit" | "Write" => {
            path_arg(input).map(|p| format!("{}({})", tool_name, p))
        }
        "WebFetch" => input.get("url").and_then(|v| v.as_str()).and_then(|u| {
            let h = host_of(u);
            if h.is_empty() {
                None
            } else {
                Some(format!("WebFetch(domain:{})", h))
            }
        }),
        // Browser agent (spec section 4.5): suggest the rule class the
        // user can write. Login calls suggest `BrowserLogin`; other
        // click/type calls suggest a host-scoped rule when the active
        // session's host is known.
        "browser_navigate" => input.get("url").and_then(|v| v.as_str()).map(|u| {
            let h = host_of(u);
            if h.is_empty() {
                "browser_navigate".to_string()
            } else {
                format!("browser_navigate(domain:{h})")
            }
        }),
        "browser_click" | "browser_type" => {
            if browser_login_call(tool_name, input) {
                Some("BrowserLogin".to_string())
            } else if let Some(h) = crate::browser::current_browser_host().filter(|h| !h.is_empty())
            {
                Some(format!("{tool_name}(domain:{h})"))
            } else {
                Some(tool_name.to_string())
            }
        }
        // Computer-use (stage 2 Phase 2, plan section 6): suggest
        // the rule class the user can write, e.g. `deny ComputerType`.
        "computer_move" => Some("ComputerMove".to_string()),
        "computer_click" => Some("ComputerClick".to_string()),
        "computer_scroll" => Some("ComputerScroll".to_string()),
        "computer_type" => Some("ComputerType".to_string()),
        "computer_key" => Some("ComputerKey".to_string()),
        "computer_launch" => Some("ComputerLaunch".to_string()),
        "computer_focus" => Some("ComputerFocus".to_string()),
        "computer_close" => Some("ComputerClose".to_string()),
        other => Some(other.to_string()),
    }
}

pub fn suggested_rules(tool_name: &str, input: &Value) -> Vec<String> {
    if tool_name == "Bash" {
        let cmd = input.get("command").and_then(|v| v.as_str()).unwrap_or("");
        if let Some(parts) = split_compound(cmd)
            && parts.len() > 1
        {
            return dedup(parts.into_iter().map(|p| format!("Bash({})", p)).collect())
                .into_iter()
                .take(5)
                .collect();
        }
    }
    suggested_rule(tool_name, input).into_iter().collect()
}

pub fn dedup(mut rules: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    rules.retain(|r| seen.insert(r.clone()));
    rules
}

#[cfg(test)]
mod tests {
    use super::*;
    use zen_core::PermissionMode;

    fn test_perms(deny: &[&str], allow: &[&str]) -> RulePermissions {
        RulePermissions::new(
            PermissionMode::Default,
            &PermissionSettings {
                deny: deny.iter().map(|s| s.to_string()).collect(),
                allow: allow.iter().map(|s| s.to_string()).collect(),
                ..Default::default()
            },
            vec![],
            vec![],
            None,
        )
    }

    fn check_bash(perms: &RulePermissions, cmd: &str) -> PermissionDecision {
        let ctx = ToolContext::new(std::path::PathBuf::from("/tmp"), "test");
        perms.check("Bash", &serde_json::json!({ "command": cmd }), false, &ctx)
    }

    fn is_deny(d: &PermissionDecision) -> bool {
        matches!(d, PermissionDecision::Deny(_))
    }

    #[test]
    fn substitution_deny_bypass_blocked() {
        let perms = test_perms(&["Bash(rm *)"], &["Bash(echo *)"]);
        assert!(
            is_deny(&check_bash(&perms, "echo $(rm -rf ~)")),
            "$() bypass not blocked"
        );
        assert!(
            is_deny(&check_bash(&perms, "echo `rm -rf ~`")),
            "backtick bypass not blocked"
        );
        assert!(
            is_deny(&check_bash(&perms, "echo $(echo $(rm -rf ~))")),
            "nested bypass not blocked"
        );
        assert!(
            is_deny(&check_bash(&perms, "echo ${X:-$(rm -rf ~)}")),
            "${{}} bypass not blocked"
        );
        assert!(is_deny(&check_bash(&perms, "rm -rf /tmp/x")));
    }

    #[test]
    fn substitution_allow_fails_closed() {
        let perms = test_perms(&[], &["Bash(echo *)", "Bash(date *)"]);
        assert!(matches!(
            check_bash(&perms, "echo $(date)"),
            PermissionDecision::Allow
        ));
        let perms2 = test_perms(&[], &["Bash(echo *)"]);
        assert!(matches!(
            check_bash(&perms2, "echo $(date)"),
            PermissionDecision::Ask
        ));
    }

    #[test]
    fn substitution_inside_double_quotes_blocked() {
        let perms = test_perms(&["Bash(rm *)"], &["Bash(echo *)"]);
        assert!(
            is_deny(&check_bash(&perms, "echo \"$(rm -rf ~)\"")),
            "dq $() bypass not blocked"
        );
        assert!(
            is_deny(&check_bash(&perms, "echo \"x `rm -rf ~` y\"")),
            "dq backtick bypass not blocked"
        );
        assert!(
            is_deny(&check_bash(&perms, "echo \"${X:-$(rm -rf ~)}\"")),
            "dq ${{}} bypass not blocked"
        );
    }

    #[test]
    fn substitution_single_quoted_not_extracted() {
        let perms = test_perms(&["Bash(rm *)"], &[]);
        assert!(!is_deny(&check_bash(&perms, "echo '$(rm -rf ~)'")));
        assert!(substitution_bodies("echo '$(rm)'").is_empty());
    }

    #[test]
    fn substitution_bodies_extraction() {
        assert_eq!(substitution_bodies("echo $(rm -rf ~)"), vec!["rm -rf ~"]);
        assert_eq!(substitution_bodies("echo `rm -rf ~`"), vec!["rm -rf ~"]);
        assert_eq!(substitution_bodies("echo hi"), Vec::<String>::new());
        let nested = substitution_bodies("a $(b $(c)) d");
        assert!(nested.contains(&"b $(c)".to_string()));
        assert!(nested.contains(&"c".to_string()));
        assert!(substitution_bodies("echo $(oops").is_empty());
    }

    #[test]
    fn compound_without_substitution_unchanged() {
        let perms = test_perms(&[], &["Bash(echo *)", "Bash(ls *)"]);
        assert!(matches!(
            check_bash(&perms, "echo hi && ls /tmp"),
            PermissionDecision::Allow
        ));
        // Phase 2: the classifier hard-denies the dangerous part of
        // a compound even when the other parts are allow-ruled.
        assert!(matches!(
            check_bash(&perms, "echo hi && rm -rf /"),
            PermissionDecision::Deny(_)
        ));
    }

    #[test]
    fn symlink_inside_workdir_blocked() {
        let dir = std::env::temp_dir().join(format!("zen-perm-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("work")).unwrap();
        #[cfg(unix)]
        {
            std::fs::create_dir_all(dir.join("outside")).unwrap();
            std::os::unix::fs::symlink(dir.join("outside"), dir.join("work").join("link")).unwrap();
        }
        let perms = test_perms(&[], &[]);
        let ctx = ToolContext::new(dir.join("work"), "test");
        let ok = serde_json::json!({ "file_path": "sub/file.txt" });
        assert!(perms.path_inside_workdir(&ok, &ctx));
        #[cfg(unix)]
        {
            let evil = serde_json::json!({ "file_path": "link/secret.txt" });
            assert!(
                !perms.path_inside_workdir(&evil, &ctx),
                "symlink escape passed the workdir check"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_parsing() {
        assert_eq!(host_of("https://www.example.com/a/b?x=1"), "example.com");
        assert_eq!(
            host_of("http://user:pw@api.example.com:8443/x"),
            "api.example.com"
        );
        assert_eq!(host_of("example.com/x"), "example.com");
    }

    #[test]
    fn simple_fs_commands() {
        assert!(is_simple_fs_command("mkdir -p a/b"));
        assert!(is_simple_fs_command("touch x.txt"));
        assert!(!is_simple_fs_command("rm -rf /"));
        assert!(!is_simple_fs_command("cargo test"));
    }
}

#[cfg(test)]
mod permission_tests {
    use super::*;
    use serde_json::json;

    fn tmpdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "zen-perm-{}-{}-{}",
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
        ToolContext::new(dir.to_path_buf(), "perm-session")
    }

    fn perms(
        mode: PermissionMode,
        allow: &[&str],
        ask: &[&str],
        deny: &[&str],
        local: Option<PathBuf>,
    ) -> RulePermissions {
        let settings = PermissionSettings {
            allow: allow.iter().map(|s| s.to_string()).collect(),
            ask: ask.iter().map(|s| s.to_string()).collect(),
            deny: deny.iter().map(|s| s.to_string()).collect(),
            default_mode: None,
            additional_directories: vec![],
            sandbox_mode: None,
            classifier: Default::default(),
        };
        RulePermissions::new(mode, &settings, vec![], vec![], local)
    }

    fn is_allow(d: &PermissionDecision) -> bool {
        matches!(d, PermissionDecision::Allow)
    }
    fn is_ask(d: &PermissionDecision) -> bool {
        matches!(d, PermissionDecision::Ask)
    }
    fn deny_reason(d: &PermissionDecision) -> String {
        match d {
            PermissionDecision::Deny(r) => r.clone(),
            other => panic!("expected Deny, got {:?}", other),
        }
    }

    #[test]
    fn fs_args_inside_workdir_strips_quotes_before_path_check() {
        let dir = tmpdir("fsargs");
        let ctx = ctx_for(&dir);
        let p = perms(PermissionMode::Default, &[], &[], &[], None);
        // Plain relative paths inside the workdir pass.
        assert!(p.fs_args_inside_workdir("cat notes.txt", &ctx));
        assert!(p.fs_args_inside_workdir("cat \"notes.txt\"", &ctx));
        // Escapes fail whether quoted or not: quotes are stripped
        // before the path check, so a quoted escape cannot hide
        // behind its quote characters.
        assert!(!p.fs_args_inside_workdir("cat ../escape.txt", &ctx));
        assert!(!p.fs_args_inside_workdir("cat \"../escape.txt\"", &ctx));
        assert!(!p.fs_args_inside_workdir("cat '../escape.txt'", &ctx));
        assert!(!p.fs_args_inside_workdir("cat \"/etc/passwd\"", &ctx));
        // Every argument must be inside, not just the first.
        assert!(!p.fs_args_inside_workdir("cp notes.txt ../escape.txt", &ctx));
        // A --opt=value argument is checked by its value after '='.
        assert!(!p.fs_args_inside_workdir("cp --target-directory=/etc notes.txt", &ctx));
        assert!(p.fs_args_inside_workdir("cp --target-directory=. notes.txt", &ctx));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_ask_maps_each_mode() {
        let plan = perms(PermissionMode::Plan, &[], &[], &[], None);
        assert_eq!(deny_reason(&plan.resolve_ask("why".into())), "plan mode");
        let dont = perms(PermissionMode::DontAsk, &[], &[], &[], None);
        assert_eq!(
            deny_reason(&dont.resolve_ask("why".into())),
            "why (dontAsk mode denies prompts)"
        );
        let bypass = perms(PermissionMode::BypassPermissions, &[], &[], &[], None);
        assert!(is_allow(&bypass.resolve_ask("why".into())));
        for mode in [
            PermissionMode::Default,
            PermissionMode::AcceptEdits,
            PermissionMode::AskAll,
        ] {
            let p = perms(mode, &[], &[], &[], None);
            assert!(is_ask(&p.resolve_ask("why".into())), "mode {mode:?}");
        }
    }

    #[test]
    fn persist_allow_rule_handles_blank_and_existing_files() {
        let dir = tmpdir("persist");
        let allow_of = |path: &Path| -> Value {
            let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            v["permissions"]["allow"].clone()
        };
        // Whitespace-only and empty files count as fresh settings.
        let blank = dir.join("blank.json");
        std::fs::write(&blank, "  \n\t ").unwrap();
        persist_allow_rule(&blank, "Bash(ls)").unwrap();
        assert_eq!(allow_of(&blank), json!(["Bash(ls)"]));
        let empty = dir.join("empty.json");
        std::fs::write(&empty, "").unwrap();
        persist_allow_rule(&empty, "Bash(pwd)").unwrap();
        assert_eq!(allow_of(&empty), json!(["Bash(pwd)"]));
        // Existing valid settings survive and gain the new rule.
        let existing = dir.join("existing.json");
        std::fs::write(
            &existing,
            r#"{"permissions":{"allow":["Read(a.txt)"]},"other":1}"#,
        )
        .unwrap();
        persist_allow_rule(&existing, "Bash(ls)").unwrap();
        assert_eq!(allow_of(&existing), json!(["Read(a.txt)", "Bash(ls)"]));
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&existing).unwrap()).unwrap();
        assert_eq!(v["other"], json!(1));
        // A rule already present is not duplicated.
        persist_allow_rule(&existing, "Bash(ls)").unwrap();
        assert_eq!(allow_of(&existing), json!(["Read(a.txt)", "Bash(ls)"]));
        // Invalid JSON and non-object shapes fall back to fresh
        // settings instead of failing.
        let invalid = dir.join("invalid.json");
        std::fs::write(&invalid, "not json").unwrap();
        persist_allow_rule(&invalid, "Bash(ls)").unwrap();
        assert_eq!(allow_of(&invalid), json!(["Bash(ls)"]));
        let array = dir.join("array.json");
        std::fs::write(&array, "[]").unwrap();
        persist_allow_rule(&array, "Bash(ls)").unwrap();
        assert_eq!(allow_of(&array), json!(["Bash(ls)"]));
        let bad_perms = dir.join("bad-perms.json");
        std::fs::write(&bad_perms, r#"{"permissions":"nope"}"#).unwrap();
        persist_allow_rule(&bad_perms, "Bash(ls)").unwrap();
        assert_eq!(allow_of(&bad_perms), json!(["Bash(ls)"]));
        let bad_allow = dir.join("bad-allow.json");
        std::fs::write(&bad_allow, r#"{"permissions":{"allow":"nope"}}"#).unwrap();
        persist_allow_rule(&bad_allow, "Bash(ls)").unwrap();
        assert_eq!(allow_of(&bad_allow), json!(["Bash(ls)"]));
        // A missing file in a missing directory is created.
        let nested = dir.join("sub/settings.json");
        persist_allow_rule(&nested, "Bash(ls)").unwrap();
        assert_eq!(allow_of(&nested), json!(["Bash(ls)"]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn suggested_rules_single_command_uses_raw_command() {
        // One segment: the raw command is suggested verbatim, not
        // the trimmed segment split_compound would produce.
        assert_eq!(
            suggested_rules("Bash", &json!({"command": "  ls -la  "})),
            vec!["Bash(  ls -la  )".to_string()]
        );
        assert_eq!(
            suggested_rules("Bash", &json!({"command": "ls -la;"})),
            vec!["Bash(ls -la;)".to_string()]
        );
        // Compound command: one rule per segment.
        assert_eq!(
            suggested_rules("Bash", &json!({"command": "ls && pwd"})),
            vec!["Bash(ls)".to_string(), "Bash(pwd)".to_string()]
        );
        // Non-Bash tools delegate to the single-rule suggestion.
        assert_eq!(
            suggested_rules("Read", &json!({"file_path": "a.txt"})),
            vec!["Read(a.txt)".to_string()]
        );
    }

    fn shadow_perms(allow: &[&str], ask: &[&str], deny: &[&str]) -> RulePermissions {
        let mut perms = perms(PermissionMode::Default, allow, ask, deny, None);
        perms.shadow_legacy = true;
        perms
    }

    struct ShadowFixture {
        rule: &'static str,
        kind: RuleKind,
        tool: &'static str,
        input: Value,
    }

    fn shadow_fixtures() -> Vec<ShadowFixture> {
        let cmd = |c: &str| json!({ "command": c });
        let file = |p: &str| json!({ "file_path": p });
        vec![
            ShadowFixture {
                rule: "Bash",
                kind: RuleKind::Allow,
                tool: "Bash",
                input: cmd("ls"),
            },
            ShadowFixture {
                rule: "Read",
                kind: RuleKind::Allow,
                tool: "Read",
                input: file("x"),
            },
            ShadowFixture {
                rule: "Read",
                kind: RuleKind::Allow,
                tool: "Write",
                input: file("x"),
            },
            ShadowFixture {
                rule: "Bash(*)",
                kind: RuleKind::Allow,
                tool: "Bash",
                input: cmd("anything"),
            },
            ShadowFixture {
                rule: "mcp__files",
                kind: RuleKind::Allow,
                tool: "mcp__files__read",
                input: json!({}),
            },
            ShadowFixture {
                rule: "mcp__files",
                kind: RuleKind::Allow,
                tool: "mcp__other__read",
                input: json!({}),
            },
            ShadowFixture {
                rule: "mcp__srv__*",
                kind: RuleKind::Allow,
                tool: "mcp__srv__query",
                input: json!({}),
            },
            ShadowFixture {
                rule: "mcp__srv__*",
                kind: RuleKind::Deny,
                tool: "mcp__other__query",
                input: json!({}),
            },
            ShadowFixture {
                rule: "Bash(npm run test)",
                kind: RuleKind::Allow,
                tool: "Bash",
                input: cmd("npm run test"),
            },
            ShadowFixture {
                rule: "Bash(npm run test)",
                kind: RuleKind::Allow,
                tool: "Bash",
                input: cmd("npm run test --watch"),
            },
            ShadowFixture {
                rule: "Bash(git diff *)",
                kind: RuleKind::Allow,
                tool: "Bash",
                input: cmd("git diff HEAD"),
            },
            ShadowFixture {
                rule: "Bash(git diff *)",
                kind: RuleKind::Allow,
                tool: "Bash",
                input: cmd("git diff"),
            },
            ShadowFixture {
                rule: "Bash(git diff *)",
                kind: RuleKind::Allow,
                tool: "Bash",
                input: cmd("git diff-index"),
            },
            ShadowFixture {
                rule: "Bash(git diff*)",
                kind: RuleKind::Allow,
                tool: "Bash",
                input: cmd("git diff-index --cached"),
            },
            ShadowFixture {
                rule: "Bash(git diff*)",
                kind: RuleKind::Allow,
                tool: "Bash",
                input: cmd("git status"),
            },
            ShadowFixture {
                rule: "Bash(git diff:*)",
                kind: RuleKind::Allow,
                tool: "Bash",
                input: cmd("git diff HEAD"),
            },
            ShadowFixture {
                rule: "Bash(echo *)",
                kind: RuleKind::Ask,
                tool: "Bash",
                input: cmd("echo hi"),
            },
            ShadowFixture {
                rule: "Read(./.env)",
                kind: RuleKind::Allow,
                tool: "Read",
                input: file(".env"),
            },
            ShadowFixture {
                rule: "Read(./.env)",
                kind: RuleKind::Allow,
                tool: "Read",
                input: file("src/.env"),
            },
            ShadowFixture {
                rule: "Edit(src/**)",
                kind: RuleKind::Allow,
                tool: "Edit",
                input: file("src/main.rs"),
            },
            ShadowFixture {
                rule: "Edit(src/**)",
                kind: RuleKind::Allow,
                tool: "Edit",
                input: file("tests/a.rs"),
            },
            ShadowFixture {
                rule: "Edit(src/**)",
                kind: RuleKind::Allow,
                tool: "Write",
                input: file("src/new.rs"),
            },
            ShadowFixture {
                rule: "Write(//etc/hosts)",
                kind: RuleKind::Allow,
                tool: "Write",
                input: file("/etc/hosts"),
            },
            ShadowFixture {
                rule: "Write(//etc/hosts)",
                kind: RuleKind::Allow,
                tool: "Write",
                input: file("etc/hosts"),
            },
            ShadowFixture {
                rule: "Read(~/notes.txt)",
                kind: RuleKind::Allow,
                tool: "Read",
                input: file("~/notes.txt"),
            },
            ShadowFixture {
                rule: "Read(src/**, tests/**)",
                kind: RuleKind::Allow,
                tool: "Read",
                input: file("src/x"),
            },
            ShadowFixture {
                rule: "Read(/src/**)",
                kind: RuleKind::Allow,
                tool: "Read",
                input: file("src/a.rs"),
            },
            ShadowFixture {
                rule: "Read(/src/**)",
                kind: RuleKind::Allow,
                tool: "Read",
                input: file("/src/a.rs"),
            },
            ShadowFixture {
                rule: "Read(//src/**)",
                kind: RuleKind::Allow,
                tool: "Read",
                input: file("/src/a.rs"),
            },
            ShadowFixture {
                rule: "Read(.env)",
                kind: RuleKind::Allow,
                tool: "Read",
                input: file("a/b/.env"),
            },
            ShadowFixture {
                rule: "Read(.env)",
                kind: RuleKind::Allow,
                tool: "Read",
                input: file("a/.envrc"),
            },
            ShadowFixture {
                rule: "Read(*.log)",
                kind: RuleKind::Allow,
                tool: "Read",
                input: file("logs/x.log"),
            },
            ShadowFixture {
                rule: "Read(*.log)",
                kind: RuleKind::Allow,
                tool: "Read",
                input: file("x.log"),
            },
            ShadowFixture {
                rule: "Read(src/*.rs)",
                kind: RuleKind::Allow,
                tool: "Read",
                input: file("src/a.rs"),
            },
            ShadowFixture {
                rule: "Read(src/*.rs)",
                kind: RuleKind::Allow,
                tool: "Read",
                input: file("src/deep/a.rs"),
            },
            ShadowFixture {
                rule: "Read(./secrets/**)",
                kind: RuleKind::Deny,
                tool: "Edit",
                input: file("secrets/k"),
            },
            ShadowFixture {
                rule: "Read(./secrets/**)",
                kind: RuleKind::Deny,
                tool: "Grep",
                input: json!({ "pattern": "x", "path": "secrets" }),
            },
            ShadowFixture {
                rule: "Read(./secrets/**)",
                kind: RuleKind::Deny,
                tool: "Glob",
                input: json!({ "pattern": "*", "path": "secrets/sub" }),
            },
            ShadowFixture {
                rule: "Read(./secrets/**)",
                kind: RuleKind::Deny,
                tool: "Write",
                input: file("src/k"),
            },
            ShadowFixture {
                rule: "WebFetch(domain:*.example.com)",
                kind: RuleKind::Allow,
                tool: "WebFetch",
                input: json!({ "url": "https://api.example.com/x" }),
            },
            ShadowFixture {
                rule: "WebFetch(domain:*.example.com)",
                kind: RuleKind::Allow,
                tool: "WebFetch",
                input: json!({ "url": "https://example.com/x" }),
            },
            ShadowFixture {
                rule: "WebFetch(domain:*)",
                kind: RuleKind::Allow,
                tool: "WebFetch",
                input: json!({ "url": "https://anything.test/" }),
            },
            ShadowFixture {
                rule: "WebFetch(domain:*)",
                kind: RuleKind::Allow,
                tool: "WebFetch",
                input: json!({ "url": "" }),
            },
            ShadowFixture {
                rule: "BrowserNavigate(domain:example.com)",
                kind: RuleKind::Allow,
                tool: "browser_navigate",
                input: json!({ "url": "https://example.com/page" }),
            },
            ShadowFixture {
                rule: "BrowserNavigate(domain:example.com)",
                kind: RuleKind::Allow,
                tool: "browser_navigate",
                input: json!({ "url": "https://other.test/page" }),
            },
            ShadowFixture {
                rule: "BrowserLogin(domain:example.com)",
                kind: RuleKind::Allow,
                tool: "browser_click",
                input: json!({ "url": "https://example.com/login", "selector": "input[type=password]" }),
            },
            ShadowFixture {
                rule: "BrowserLogin(domain:example.com)",
                kind: RuleKind::Allow,
                tool: "browser_click",
                input: json!({ "url": "https://example.com/page", "selector": "#ok" }),
            },
            ShadowFixture {
                rule: "ComputerType(hello)",
                kind: RuleKind::Allow,
                tool: "computer_type",
                input: json!({ "text": "hello" }),
            },
            ShadowFixture {
                rule: "UnknownTool(spec)",
                kind: RuleKind::Allow,
                tool: "UnknownTool",
                input: json!({}),
            },
            ShadowFixture {
                rule: "",
                kind: RuleKind::Allow,
                tool: "Bash",
                input: cmd("ls"),
            },
            ShadowFixture {
                rule: "Bash(",
                kind: RuleKind::Allow,
                tool: "Bash",
                input: cmd("ls"),
            },
            ShadowFixture {
                rule: "Bash()",
                kind: RuleKind::Allow,
                tool: "Bash",
                input: cmd("ls"),
            },
            ShadowFixture {
                rule: "Read(src/**)",
                kind: RuleKind::Deny,
                tool: "Read",
                input: file("src/a.rs"),
            },
            ShadowFixture {
                rule: "Bash(rm *)",
                kind: RuleKind::Deny,
                tool: "Bash",
                input: cmd("rm -rf /tmp/x"),
            },
            ShadowFixture {
                rule: "Read(/)",
                kind: RuleKind::Allow,
                tool: "Read",
                input: file("."),
            },
            ShadowFixture {
                rule: "Read(/)",
                kind: RuleKind::Allow,
                tool: "Read",
                input: file("src/a.rs"),
            },
            ShadowFixture {
                rule: "Read(.)",
                kind: RuleKind::Allow,
                tool: "Read",
                input: file("."),
            },
            ShadowFixture {
                rule: "Read(.)",
                kind: RuleKind::Allow,
                tool: "Read",
                input: file("x"),
            },
            ShadowFixture {
                rule: "Edit(src/)",
                kind: RuleKind::Allow,
                tool: "Edit",
                input: file("src"),
            },
            ShadowFixture {
                rule: "Read(../secret)",
                kind: RuleKind::Allow,
                tool: "Read",
                input: file("../secret"),
            },
            ShadowFixture {
                rule: "Read(src/../secret)",
                kind: RuleKind::Allow,
                tool: "Read",
                input: file("secret"),
            },
        ]
    }

    #[test]
    fn shadow_compiled_matcher_matches_primary_on_fixtures() {
        let cwd = PathBuf::from("/work/proj");
        let mut divergences = Vec::new();
        for fixture in shadow_fixtures() {
            let primary = rule_matches_kind(
                fixture.rule,
                fixture.tool,
                &fixture.input,
                &cwd,
                fixture.kind,
            );
            let compiled = CompiledRule::compile(fixture.rule, fixture.kind);
            let mut ctx = CompiledEvalCtx::new(fixture.tool, &fixture.input, &cwd);
            let shadow = compiled.matches(&mut ctx);
            if primary != shadow {
                divergences.push(format!(
                    "rule {:?} kind {:?} tool {} input {} primary={} shadow={}",
                    fixture.rule, fixture.kind, fixture.tool, fixture.input, primary, shadow
                ));
            }
        }
        assert!(
            divergences.is_empty(),
            "shadow divergences:\n{}",
            divergences.join("\n")
        );
    }

    #[test]
    fn shadow_fixture_measurement_report() {
        let cwd = PathBuf::from("/work/proj");
        let fixtures = shadow_fixtures();
        let mut primary_ns: Vec<u128> = Vec::new();
        let mut shadow_ns: Vec<u128> = Vec::new();
        let mut divergences = 0usize;
        for fixture in &fixtures {
            let compiled = CompiledRule::compile(fixture.rule, fixture.kind);
            for _ in 0..120 {
                let start = Instant::now();
                let primary = rule_matches_kind(
                    fixture.rule,
                    fixture.tool,
                    &fixture.input,
                    &cwd,
                    fixture.kind,
                );
                primary_ns.push(start.elapsed().as_nanos());
                let start = Instant::now();
                let mut ctx = CompiledEvalCtx::new(fixture.tool, &fixture.input, &cwd);
                let shadow = compiled.matches(&mut ctx);
                shadow_ns.push(start.elapsed().as_nanos());
                if primary != shadow {
                    divergences += 1;
                }
                std::hint::black_box((primary, shadow));
            }
        }
        assert_eq!(divergences, 0);
        fn percentile(values: &[u128], p: f64) -> u128 {
            let mut sorted = values.to_vec();
            sorted.sort_unstable();
            let idx = ((p * sorted.len() as f64).ceil() as usize)
                .saturating_sub(1)
                .min(sorted.len() - 1);
            sorted[idx]
        }
        println!(
            "SHADOW_FIXTURE_MEASUREMENT fixtures={} samples={} divergences={} primary_p50_ns={} primary_p95_ns={} shadow_p50_ns={} shadow_p95_ns={}",
            fixtures.len(),
            primary_ns.len(),
            divergences,
            percentile(&primary_ns, 0.50),
            percentile(&primary_ns, 0.95),
            percentile(&shadow_ns, 0.50),
            percentile(&shadow_ns, 0.95)
        );
    }

    #[test]
    fn shadow_rule_outcomes_match_primary() {
        let dir = tmpdir("shadow-outcomes");
        let cases: Vec<(RulePermissions, &str, Value, RuleOutcome)> = vec![
            (
                shadow_perms(&["Bash(echo *)"], &[], &["Bash(rm *)"]),
                "Bash",
                json!({ "command": "echo $(rm -rf ~)" }),
                RuleOutcome::Deny,
            ),
            (
                shadow_perms(&["Bash(echo *)", "Bash(ls *)"], &[], &[]),
                "Bash",
                json!({ "command": "echo hi && ls" }),
                RuleOutcome::Allow,
            ),
            (
                shadow_perms(&["Bash(echo *)"], &[], &[]),
                "Bash",
                json!({ "command": "echo hi && ls" }),
                RuleOutcome::None,
            ),
            (
                shadow_perms(&["Bash(ls *)"], &["Bash(ls *)"], &[]),
                "Bash",
                json!({ "command": "ls -la" }),
                RuleOutcome::Ask,
            ),
            (
                shadow_perms(&[], &[], &["Read(./secrets/**)"]),
                "Edit",
                json!({ "file_path": "secrets/k" }),
                RuleOutcome::Deny,
            ),
            (
                shadow_perms(&["Read(src/**)"], &[], &[]),
                "Read",
                json!({ "file_path": "src/a.rs" }),
                RuleOutcome::Allow,
            ),
            (
                shadow_perms(&[], &[], &[]),
                "Read",
                json!({ "file_path": "src/a.rs" }),
                RuleOutcome::None,
            ),
        ];
        for (perms, tool, input, expected) in cases {
            let record = perms
                .shadow_record(tool, &input, &dir)
                .expect("shadow enabled in test helper");
            assert_eq!(
                record.primary, expected,
                "primary outcome for {tool} {input}"
            );
            assert_eq!(record.shadow, expected, "shadow outcome for {tool} {input}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shadow_does_not_change_primary_decision_or_log_input() {
        let dir = tmpdir("shadow-primary");
        let ctx = ctx_for(&dir);
        let plain = perms(
            PermissionMode::Default,
            &["Bash(echo *)"],
            &[],
            &["Bash(rm *)"],
            None,
        );
        let shadowed = shadow_perms(&["Bash(echo *)"], &[], &["Bash(rm *)"]);
        for command in ["echo hi", "rm -rf /tmp/x", "echo $(rm -rf ~)", "ls"] {
            let input = json!({ "command": command });
            assert_eq!(
                format!("{:?}", plain.check("Bash", &input, false, &ctx)),
                format!("{:?}", shadowed.check("Bash", &input, false, &ctx)),
                "shadow changed primary decision for {command}"
            );
        }
        let record = shadowed
            .shadow_record("Bash", &json!({ "command": "echo SECRET_VALUE" }), &dir)
            .expect("shadow enabled in test helper");
        let line = format_shadow_record(&record);
        assert!(line.contains("primary_decision=allow"), "{line}");
        assert!(line.contains("shadow_decision=allow"), "{line}");
        assert!(line.contains("input_hash="), "{line}");
        assert!(!line.contains("SECRET_VALUE"), "{line}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shadow_dynamic_allow_rule_is_compiled_on_add() {
        let dir = tmpdir("shadow-dynamic");
        let perms = shadow_perms(&[], &[], &[]);
        perms.add_allow_rule("Bash(echo *)");
        let record = perms
            .shadow_record("Bash", &json!({ "command": "echo hi" }), &dir)
            .expect("shadow enabled in test helper");
        assert_eq!(record.primary, RuleOutcome::Allow);
        assert_eq!(record.shadow, RuleOutcome::Allow);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn shadow_absolute_path_rule_matches_symlinked_parent() {
        let root = tmpdir("shadow-link");
        let real = root.join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("hosts"), "x").unwrap();
        std::os::unix::fs::symlink(&real, root.join("link")).unwrap();
        let cwd = PathBuf::from("/work/proj");
        let rule = format!("Write(//{}/hosts)", root.join("link").display());
        let input = json!({ "file_path": format!("/{}/hosts", root.join("link").display()) });
        let primary = rule_matches(&rule, "Write", &input, &cwd);
        let compiled = CompiledRule::compile(&rule, RuleKind::Allow);
        let mut ctx = CompiledEvalCtx::new("Write", &input, &cwd);
        let shadow = compiled.matches(&mut ctx);
        assert!(primary);
        assert_eq!(primary, shadow);
        let _ = std::fs::remove_dir_all(&root);
    }

    fn shadow_outcomes(
        perms: &RulePermissions,
        tool: &str,
        input: &Value,
        dir: &Path,
    ) -> (RuleOutcome, RuleOutcome) {
        let record = perms
            .shadow_record(tool, input, dir)
            .expect("shadow enabled in test helper");
        (record.primary, record.shadow)
    }

    #[test]
    fn shadow_env_gate_controls_legacy_witness() {
        let prior = std::env::var("ZEN_SHADOW_RULE_MATCHER").ok();
        let dir = tmpdir("shadow-env");
        unsafe { std::env::remove_var("ZEN_SHADOW_RULE_MATCHER") };
        assert!(!shadow_enabled_from_env());
        let off = perms(PermissionMode::Default, &["Bash(ls *)"], &[], &[], None);
        assert!(
            off.shadow_record("Bash", &json!({ "command": "ls -la" }), &dir)
                .is_none()
        );
        unsafe { std::env::set_var("ZEN_SHADOW_RULE_MATCHER", "1") };
        assert!(shadow_enabled_from_env());
        let on = perms(PermissionMode::Default, &["Bash(ls *)"], &[], &[], None);
        let record = on
            .shadow_record("Bash", &json!({ "command": "ls -la" }), &dir)
            .expect("env gate on records a witness pair");
        assert_eq!(record.primary, RuleOutcome::Allow);
        assert_eq!(record.shadow, RuleOutcome::Allow);
        unsafe { std::env::set_var("ZEN_SHADOW_RULE_MATCHER", " YES ") };
        assert!(shadow_enabled_from_env());
        unsafe { std::env::set_var("ZEN_SHADOW_RULE_MATCHER", "off") };
        assert!(!shadow_enabled_from_env());
        let off_again = perms(PermissionMode::Default, &["Bash(ls *)"], &[], &[], None);
        assert!(
            off_again
                .shadow_record("Bash", &json!({ "command": "ls -la" }), &dir)
                .is_none()
        );
        match prior {
            Some(v) => unsafe { std::env::set_var("ZEN_SHADOW_RULE_MATCHER", v) },
            None => unsafe { std::env::remove_var("ZEN_SHADOW_RULE_MATCHER") },
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // B-724 smoke: end-to-end decisions through evaluate_full with
    // the compiled matcher as the primary rule-layer path. Reason
    // codes pin which layer decided, so a pass cannot come from a
    // fallback layer covering for a broken rule layer.

    #[test]
    fn b724_smoke_read_allow_rule_decides() {
        let dir = tmpdir("b724-read-allow");
        let ok = dir.join("ok.txt");
        std::fs::write(&ok, "x").unwrap();
        let rule = format!("Read(/{})", ok.display());
        let p = perms(PermissionMode::Default, &[&rule], &[], &[], None);
        let ctx = ctx_for(&dir);
        let (d, info) = p.gate_decision(
            "Read",
            &json!({ "file_path": ok.to_str().unwrap() }),
            true,
            &ctx,
        );
        assert!(is_allow(&d), "{d:?}");
        assert_eq!(info.reason_code, "rule.allow");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn b724_smoke_deny_beats_allow() {
        let dir = tmpdir("b724-deny");
        let secret = dir.join("secret.txt");
        std::fs::write(&secret, "x").unwrap();
        let deny = format!("Read(/{})", secret.display());
        let p = perms(PermissionMode::Default, &["Read"], &[], &[&deny], None);
        let ctx = ctx_for(&dir);
        let (d, info) = p.gate_decision(
            "Read",
            &json!({ "file_path": secret.to_str().unwrap() }),
            true,
            &ctx,
        );
        assert!(is_deny(&d), "{d:?}");
        assert_eq!(info.reason_code, format!("rule:{deny}"));
        let ok = dir.join("ok.txt");
        let (d2, info2) = p.gate_decision(
            "Read",
            &json!({ "file_path": ok.to_str().unwrap() }),
            true,
            &ctx,
        );
        assert!(is_allow(&d2), "{d2:?}");
        assert_eq!(info2.reason_code, "rule.allow");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn b724_smoke_read_symlink_to_denied_target() {
        let dir = tmpdir("b724-symlink");
        let secret = dir.join("secret.txt");
        std::fs::write(&secret, "x").unwrap();
        let link = dir.join("link.txt");
        std::os::unix::fs::symlink(&secret, &link).unwrap();
        let deny = format!("Read(/{})", secret.display());
        let p = perms(PermissionMode::Default, &["Read"], &[], &[&deny], None);
        let ctx = ctx_for(&dir);
        let (d, info) = p.gate_decision(
            "Read",
            &json!({ "file_path": link.to_str().unwrap() }),
            true,
            &ctx,
        );
        assert!(is_deny(&d), "{d:?}");
        assert_eq!(info.reason_code, format!("rule:{deny}"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn b724_smoke_bash_single_and_compound() {
        let dir = tmpdir("b724-bash");
        let ctx = ctx_for(&dir);
        let p = perms(PermissionMode::Default, &["Bash(ls *)"], &[], &[], None);
        let (d, info) = p.gate_decision("Bash", &json!({ "command": "ls -la" }), false, &ctx);
        assert!(is_allow(&d), "{d:?}");
        assert_eq!(info.reason_code, "rule.allow");
        // Compound: every part must be covered; pwd is not.
        let (d2, _) = p.gate_decision("Bash", &json!({ "command": "ls -la && pwd" }), false, &ctx);
        assert!(is_ask(&d2), "{d2:?}");
        let p2 = perms(
            PermissionMode::Default,
            &["Bash(ls *)", "Bash(pwd)"],
            &[],
            &[],
            None,
        );
        let (d3, info3) =
            p2.gate_decision("Bash", &json!({ "command": "ls -la && pwd" }), false, &ctx);
        assert!(is_allow(&d3), "{d3:?}");
        assert_eq!(info3.reason_code, "rule.allow");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn b724_smoke_bash_substitution_deny_and_allow() {
        let dir = tmpdir("b724-subst");
        let ctx = ctx_for(&dir);
        let p = perms(
            PermissionMode::Default,
            &["Bash(echo *)"],
            &[],
            &["Bash(rm *)"],
            None,
        );
        // The deny rule reaches inside the substitution body.
        let (d, info) = p.gate_decision(
            "Bash",
            &json!({ "command": "echo $(rm secret.txt)" }),
            false,
            &ctx,
        );
        assert!(is_deny(&d), "{d:?}");
        assert_eq!(info.reason_code, "rule:Bash(rm *)");
        // A benign substitution is not covered by a spec allow rule.
        let (d2, _) = p.gate_decision("Bash", &json!({ "command": "echo $(pwd)" }), false, &ctx);
        assert!(is_ask(&d2), "{d2:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn b724_smoke_ask_rule_beats_allow() {
        let dir = tmpdir("b724-ask");
        let ctx = ctx_for(&dir);
        let p = perms(
            PermissionMode::Default,
            &["Bash(git *)"],
            &["Bash(git push *)"],
            &[],
            None,
        );
        let (d, info) = p.gate_decision(
            "Bash",
            &json!({ "command": "git push origin main" }),
            false,
            &ctx,
        );
        assert!(is_ask(&d), "{d:?}");
        assert_eq!(info.reason_code, "rule:Bash(git push *)");
        let (d2, info2) = p.gate_decision("Bash", &json!({ "command": "git status" }), false, &ctx);
        assert!(is_allow(&d2), "{d2:?}");
        assert_eq!(info2.reason_code, "rule.allow");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn b724_smoke_dynamic_allow_rule_takes_effect_immediately() {
        let dir = tmpdir("b724-dynamic");
        let ctx = ctx_for(&dir);
        let target = dir.join("out.txt");
        let p = perms(PermissionMode::Default, &[], &[], &[], None);
        let input = json!({ "file_path": target.to_str().unwrap(), "content": "x" });
        let (d, _) = p.gate_decision("Write", &input, false, &ctx);
        assert!(is_ask(&d), "{d:?}");
        p.add_allow_rule(&format!("Write(/{})", target.display()));
        let (d2, info2) = p.gate_decision("Write", &input, false, &ctx);
        assert!(is_allow(&d2), "{d2:?}");
        assert_eq!(info2.reason_code, "rule.allow");
        let other = json!({
            "file_path": dir.join("other.txt").to_str().unwrap(),
            "content": "x"
        });
        let (d3, _) = p.gate_decision("Write", &other, false, &ctx);
        assert!(is_ask(&d3), "{d3:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shadow_input_hash_is_stable_hex() {
        let a = shadow_input_hash(&json!({ "command": "ls" }));
        assert_eq!(a.len(), 12, "{a}");
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()), "{a}");
        assert_eq!(a, shadow_input_hash(&json!({ "command": "ls" })));
        assert_ne!(a, shadow_input_hash(&json!({ "command": "pwd" })));
    }

    #[test]
    fn shadow_record_format_sanitizes_tool_name() {
        let record = ShadowRecord {
            tool_name: "a b\u{1}c".to_string(),
            primary: RuleOutcome::Allow,
            shadow: RuleOutcome::None,
            primary_latency: Duration::from_micros(3),
            shadow_latency: Duration::from_micros(4),
            input_hash: "0123456789ab".to_string(),
        };
        let line = format_shadow_record(&record);
        assert!(line.contains("tool=a_b_c "), "{line}");
        assert!(line.contains("primary_decision=allow"), "{line}");
        assert!(line.contains("shadow_decision=none"), "{line}");
        assert!(line.contains("input_hash=0123456789ab"), "{line}");
    }

    #[test]
    fn shadow_diverged_only_when_outcomes_differ() {
        let base = ShadowRecord {
            tool_name: "Read".to_string(),
            primary: RuleOutcome::Allow,
            shadow: RuleOutcome::Allow,
            primary_latency: Duration::from_micros(1),
            shadow_latency: Duration::from_micros(1),
            input_hash: "0123456789ab".to_string(),
        };
        assert!(!shadow_diverged(&base));
        let diverged = ShadowRecord {
            shadow: RuleOutcome::Deny,
            ..base
        };
        assert!(shadow_diverged(&diverged));
        let diverged_back = ShadowRecord {
            primary: RuleOutcome::None,
            shadow: RuleOutcome::Allow,
            ..diverged
        };
        assert!(shadow_diverged(&diverged_back));
    }

    #[test]
    fn drive_qualified_spec_windows_only() {
        assert_eq!(
            drive_qualified_spec("/C:\\Users\\x", true),
            Some("C:/Users/x".to_string())
        );
        assert_eq!(
            drive_qualified_spec("C:/proj", true),
            Some("C:/proj".to_string())
        );
        assert_eq!(
            drive_qualified_spec("/D:/a/b", true),
            Some("D:/a/b".to_string())
        );
        assert_eq!(drive_qualified_spec("C:foo", true), None);
        assert_eq!(drive_qualified_spec("src/main.rs", true), None);
        assert_eq!(drive_qualified_spec("/etc/hosts", true), None);
        assert_eq!(drive_qualified_spec("CC:/x", true), None);
        assert_eq!(drive_qualified_spec("/C:/x", false), None);
        assert_eq!(drive_qualified_spec("C:/x", false), None);
    }

    #[test]
    fn shadow_dynamic_allow_adds_distinct_rules() {
        let dir = tmpdir("shadow-dynamic-distinct");
        let matcher = CompiledRuleSet::new(&[], &[], &[]);
        matcher.add_dynamic_allow("Bash(ls *)");
        assert_eq!(
            matcher.outcome("Bash", &json!({ "command": "ls -la" }), &dir),
            RuleOutcome::Allow
        );
        matcher.add_dynamic_allow("Bash(echo *)");
        assert_eq!(
            matcher.outcome("Bash", &json!({ "command": "echo hi" }), &dir),
            RuleOutcome::Allow
        );
        matcher.add_dynamic_allow("Bash(ls *)");
        assert_eq!(
            matcher.outcome("Bash", &json!({ "command": "pwd" }), &dir),
            RuleOutcome::None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shadow_bare_wildcard_kind_gate() {
        let dir = tmpdir("shadow-bare-wildcard");
        let deny = shadow_perms(&[], &[], &["Bash*"]);
        assert_eq!(
            shadow_outcomes(&deny, "Bash", &json!({ "command": "ls" }), &dir),
            (RuleOutcome::Deny, RuleOutcome::Deny)
        );
        let allow = shadow_perms(&["Bash*"], &[], &[]);
        assert_eq!(
            shadow_outcomes(&allow, "Bash", &json!({ "command": "ls" }), &dir),
            (RuleOutcome::None, RuleOutcome::None)
        );
        let mcp = shadow_perms(&["mcp__files*"], &[], &[]);
        assert_eq!(
            shadow_outcomes(&mcp, "mcp__files__read", &json!({}), &dir),
            (RuleOutcome::Allow, RuleOutcome::Allow)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shadow_tool_level_flags() {
        assert!(CompiledRule::compile("Bash(*)", RuleKind::Allow).tool_level());
        assert!(CompiledRule::compile("Bash()", RuleKind::Allow).tool_level());
        assert!(CompiledRule::compile("Bash", RuleKind::Allow).tool_level());
        assert!(!CompiledRule::compile("Bash(ls *)", RuleKind::Allow).tool_level());
        assert!(CompiledRule::compile("mcp__files", RuleKind::Allow).tool_level());
        assert!(CompiledRule::compile("Bash*", RuleKind::Deny).tool_level());
        assert!(CompiledRule::compile("", RuleKind::Allow).tool_level());
    }

    #[test]
    fn shadow_deny_read_guard_only_for_deny_read() {
        let dir = tmpdir("shadow-deny-read-guard");
        let allow_read = shadow_perms(&["Read(src/**)"], &[], &[]);
        assert_eq!(
            shadow_outcomes(
                &allow_read,
                "Edit",
                &json!({ "file_path": "src/a.rs" }),
                &dir
            ),
            (RuleOutcome::None, RuleOutcome::None)
        );
        let deny_read = shadow_perms(&[], &[], &["Read(src/**)"]);
        assert_eq!(
            shadow_outcomes(
                &deny_read,
                "Edit",
                &json!({ "file_path": "src/a.rs" }),
                &dir
            ),
            (RuleOutcome::Deny, RuleOutcome::Deny)
        );
        assert_eq!(
            shadow_outcomes(&deny_read, "Grep", &json!({ "path": "src/a.rs" }), &dir),
            (RuleOutcome::Deny, RuleOutcome::Deny)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shadow_edit_rule_does_not_cover_read() {
        let dir = tmpdir("shadow-edit-rule");
        let perms = shadow_perms(&["Edit(src/**)"], &[], &[]);
        assert_eq!(
            shadow_outcomes(&perms, "Read", &json!({ "file_path": "src/a.rs" }), &dir),
            (RuleOutcome::None, RuleOutcome::None)
        );
        assert_eq!(
            shadow_outcomes(&perms, "Edit", &json!({ "file_path": "src/a.rs" }), &dir),
            (RuleOutcome::Allow, RuleOutcome::Allow)
        );
        assert_eq!(
            shadow_outcomes(&perms, "Write", &json!({ "file_path": "src/a.rs" }), &dir),
            (RuleOutcome::Allow, RuleOutcome::Allow)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shadow_browser_rule_requires_same_norm() {
        let dir = tmpdir("shadow-browser-norm");
        let perms = shadow_perms(&["BrowserNavigate(domain:example.com)"], &[], &[]);
        let input = json!({ "url": "https://example.com/x" });
        assert_eq!(
            shadow_outcomes(&perms, "browser_navigate", &input, &dir),
            (RuleOutcome::Allow, RuleOutcome::Allow)
        );
        assert_eq!(
            shadow_outcomes(&perms, "browser_click", &input, &dir),
            (RuleOutcome::None, RuleOutcome::None)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shadow_computer_rule_requires_same_norm() {
        let dir = tmpdir("shadow-computer-norm");
        let perms = shadow_perms(&["ComputerClick"], &[], &[]);
        assert_eq!(
            shadow_outcomes(&perms, "computer_click", &json!({}), &dir),
            (RuleOutcome::Allow, RuleOutcome::Allow)
        );
        assert_eq!(
            shadow_outcomes(&perms, "computer_type", &json!({}), &dir),
            (RuleOutcome::None, RuleOutcome::None)
        );
        assert_eq!(
            shadow_outcomes(&perms, "Read", &json!({ "file_path": "x" }), &dir),
            (RuleOutcome::None, RuleOutcome::None)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shadow_wildcard_match_chars_cases() {
        let m = |p: &str, t: &str| {
            wildcard_match_chars(
                &p.chars().collect::<Vec<_>>(),
                &t.chars().collect::<Vec<_>>(),
            )
        };
        assert!(m("abc", "abc"));
        assert!(!m("abc", "abd"));
        assert!(m("a*c", "abc"));
        assert!(m("a*c", "ac"));
        assert!(m("*a", "ba"));
        assert!(!m("a*", "ba"));
        assert!(m("", ""));
        assert!(m("*", ""));
        assert!(!m("", "a"));
        assert!(m("a*b*c", "axxbyyc"));
        assert!(!m("a*b*c", "acb"));
        assert!(m("*a*b*", "xxaybzz"));
        assert!(m("*a*b", "aab"));
        assert!(m("a*b*b", "abb"));
        assert!(!m("a*b*b", "ab"));
        assert!(m("*a*a*a*b", "aaab"));
        assert!(!m("*a*a*a*b", "aaa"));
        assert!(m("*a*b*c*d*e", "aabbbcccdde"));
        assert!(!m("*a*b*c*d*e", "aabbbcccd"));
        assert!(!m("a*b*c*d*e", "edcba"));
    }

    #[test]
    fn shadow_wildcard_match_chars_terminates() {
        // Hang mutants in the star/backtrack increments must fail this
        // test quickly instead of spinning until the harness timeout.
        let run = |p: &str, t: &str| -> bool {
            let pattern: Vec<char> = p.chars().collect();
            let text: Vec<char> = t.chars().collect();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(wildcard_match_chars(&pattern, &text));
            });
            rx.recv_timeout(Duration::from_secs(2))
                .unwrap_or_else(|_| panic!("wildcard_match_chars({p:?}, {t:?}) did not terminate"))
        };
        assert!(run("a*c", "abc"));
        assert!(run("*a*b", "aab"));
        assert!(run("a*", "a"));
        assert!(run("*", "abc"));
        assert!(!run("*a*b", "aa"));
    }

    #[test]
    fn anchored_absolute_candidate_uses_cwd_drive_on_windows() {
        assert_eq!(
            anchored_absolute_candidate("C:/work/proj", "Users/x/a.rs", true),
            Some("C:/Users/x/a.rs".to_string())
        );
        assert_eq!(
            anchored_absolute_candidate("d:/a/zencore", "Users/x/a.rs", true),
            Some("d:/Users/x/a.rs".to_string())
        );
        assert_eq!(
            anchored_absolute_candidate("/work/proj", "Users/x/a.rs", true),
            None
        );
        assert_eq!(
            anchored_absolute_candidate("work/proj", "Users/x/a.rs", true),
            None
        );
        assert_eq!(
            anchored_absolute_candidate("C:/work/proj", "Users/x/a.rs", false),
            None
        );
        assert_eq!(anchored_absolute_candidate("", "Users/x/a.rs", true), None);
        assert_eq!(
            anchored_absolute_candidate("1:/work", "Users/x/a.rs", true),
            None
        );
    }

    #[test]
    fn shadow_path_glob_and_fallback_branches() {
        let dir = tmpdir("shadow-path-branches");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "x").unwrap();

        // Absolute specs are drive-less (`//Users/...`): build the spec
        // from the slash-normalized, drive-stripped temp dir so the same
        // rule text is valid on Windows and Unix. A raw `dir.display()`
        // on Windows yields `//C:\\...`, which neither matcher accepts.
        // The matchers anchor the drive-less pattern to the cwd drive,
        // so this also holds when the process drive differs (CI
        // runners build on D: while temp dirs live on C:).
        let dir_slash = dir.to_string_lossy().replace('\\', "/");
        let dir_abs = dir_slash.trim_start_matches('/');
        let dir_abs = if dir_abs.len() >= 2 && dir_abs.as_bytes()[1] == b':' {
            dir_abs[2..].trim_start_matches('/')
        } else {
            dir_abs
        };

        // Absolute: glob matches through a wildcard component while the
        // literal fallback cannot.
        let abs_glob = shadow_perms(&[&format!("Read(//{dir_abs}/s*c/a.rs)")], &[], &[]);
        let abs_input = json!({ "file_path": format!("{}/src/a.rs", dir.display()) });
        assert_eq!(
            shadow_outcomes(&abs_glob, "Read", &abs_input, &dir),
            (RuleOutcome::Allow, RuleOutcome::Allow)
        );

        // Absolute: invalid glob, literal fallback matches exactly.
        let abs_fallback = shadow_perms(&[&format!("Read(//{dir_abs}/src/a[.rs)")], &[], &[]);
        let abs_fb_input = json!({ "file_path": format!("{}/src/a[.rs", dir.display()) });
        assert_eq!(
            shadow_outcomes(&abs_fallback, "Read", &abs_fb_input, &dir),
            (RuleOutcome::Allow, RuleOutcome::Allow)
        );

        // Relative: glob matches, fallback does not.
        let rel_glob = shadow_perms(&["Read(s*c/a.rs)"], &[], &[]);
        assert_eq!(
            shadow_outcomes(&rel_glob, "Read", &json!({ "file_path": "src/a.rs" }), &dir),
            (RuleOutcome::Allow, RuleOutcome::Allow)
        );

        // Relative: invalid glob, exact fallback matches.
        let rel_fallback = shadow_perms(&["Read(src/a[.rs)"], &[], &[]);
        assert_eq!(
            shadow_outcomes(
                &rel_fallback,
                "Read",
                &json!({ "file_path": "src/a[.rs" }),
                &dir
            ),
            (RuleOutcome::Allow, RuleOutcome::Allow)
        );

        // Relative: invalid glob with dir hint, prefix fallback matches.
        let rel_dir_fallback = shadow_perms(&["Read(src/a[/)"], &[], &[]);
        assert_eq!(
            shadow_outcomes(
                &rel_dir_fallback,
                "Read",
                &json!({ "file_path": "src/a[/x.rs" }),
                &dir
            ),
            (RuleOutcome::Allow, RuleOutcome::Allow)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shadow_relative_cwd_itself_flag() {
        assert!(CompiledRelativePath::compile(".".to_string(), false).matches_cwd_itself);
        assert!(CompiledRelativePath::compile(String::new(), false).matches_cwd_itself);
        assert!(!CompiledRelativePath::compile("src".to_string(), false).matches_cwd_itself);
        let dir = tmpdir("shadow-cwd-itself");
        let perms = shadow_perms(&["Read(./.)"], &[], &[]);
        assert_eq!(
            shadow_outcomes(&perms, "Read", &json!({ "file_path": "." }), &dir),
            (RuleOutcome::Allow, RuleOutcome::Allow)
        );
        assert_eq!(
            shadow_outcomes(&perms, "Read", &json!({ "file_path": "src/a.rs" }), &dir),
            (RuleOutcome::None, RuleOutcome::None)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shadow_drive_stripped_target_windows_gate() {
        assert_eq!(
            drive_stripped_target("/x", "C:/a", true),
            Some("/a".to_string())
        );
        assert_eq!(
            drive_stripped_target("C:/x", "C:/a", true),
            Some("/a".to_string())
        );
        assert_eq!(drive_stripped_target("D:/x", "C:/a", true), None);
        assert_eq!(drive_stripped_target("/x", "C:/a", false), None);
        assert_eq!(drive_stripped_target("/x", "/a", true), None);
        assert_eq!(drive_stripped_target("C:/x", "/a", true), None);
    }

    #[test]
    fn shadow_single_part_command_uses_whole_evaluation() {
        let dir = tmpdir("shadow-single-part");
        let deny = shadow_perms(&[], &[], &["Bash(ls)"]);
        assert_eq!(
            shadow_outcomes(&deny, "Bash", &json!({ "command": "ls;" }), &dir),
            (RuleOutcome::None, RuleOutcome::None)
        );
        assert_eq!(
            shadow_outcomes(&deny, "Bash", &json!({ "command": "ls" }), &dir),
            (RuleOutcome::Deny, RuleOutcome::Deny)
        );
        let allow = shadow_perms(&["Bash(ls *)"], &[], &[]);
        assert_eq!(
            shadow_outcomes(&allow, "Bash", &json!({ "command": "ls;" }), &dir),
            (RuleOutcome::None, RuleOutcome::None)
        );
        assert_eq!(
            shadow_outcomes(&allow, "Bash", &json!({ "command": "" }), &dir),
            (RuleOutcome::None, RuleOutcome::None)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shadow_unparseable_command_requires_tool_level() {
        let dir = tmpdir("shadow-unparseable");
        let specd = shadow_perms(&["Bash(ls *)"], &[], &[]);
        assert_eq!(
            shadow_outcomes(&specd, "Bash", &json!({ "command": "ls &&" }), &dir),
            (RuleOutcome::None, RuleOutcome::None)
        );
        let tool_level = shadow_perms(&["Bash"], &[], &[]);
        assert_eq!(
            shadow_outcomes(&tool_level, "Bash", &json!({ "command": "ls &&" }), &dir),
            (RuleOutcome::Allow, RuleOutcome::Allow)
        );
        let dynamic_specd = shadow_perms(&[], &[], &[]);
        dynamic_specd.add_allow_rule("Bash(ls *)");
        assert_eq!(
            shadow_outcomes(&dynamic_specd, "Bash", &json!({ "command": "ls &&" }), &dir),
            (RuleOutcome::None, RuleOutcome::None)
        );
        let dynamic_tool_level = shadow_perms(&[], &[], &[]);
        dynamic_tool_level.add_allow_rule("Bash");
        assert_eq!(
            shadow_outcomes(
                &dynamic_tool_level,
                "Bash",
                &json!({ "command": "ls &&" }),
                &dir
            ),
            (RuleOutcome::Allow, RuleOutcome::Allow)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rule_bare_tool_names() {
        let cwd = PathBuf::from("/tmp/work");
        assert!(rule_matches(
            "Bash",
            "Bash",
            &json!({"command": "ls"}),
            &cwd
        ));
        assert!(rule_matches(
            "Read",
            "Read",
            &json!({"file_path": "x"}),
            &cwd
        ));
        assert!(!rule_matches(
            "Read",
            "Write",
            &json!({"file_path": "x"}),
            &cwd
        ));
        assert!(rule_matches(
            "Bash(*)",
            "Bash",
            &json!({"command": "anything"}),
            &cwd
        ));
        assert!(rule_matches(
            "mcp__files",
            "mcp__files__read",
            &json!({}),
            &cwd
        ));
        assert!(rule_matches("mcp__files", "mcp__files", &json!({}), &cwd));
        assert!(!rule_matches(
            "mcp__files",
            "mcp__other__read",
            &json!({}),
            &cwd
        ));
        assert!(rule_matches(
            "mcp__files__read",
            "mcp__files__read",
            &json!({}),
            &cwd
        ));
        assert!(!rule_matches(
            "mcp__files__read",
            "mcp__files__write",
            &json!({}),
            &cwd
        ));
    }

    #[test]
    fn rule_bash_exact_prefix_and_space_prefix() {
        let cwd = PathBuf::from("/tmp/work");
        let cmd = |c: &str| json!({"command": c});

        assert!(rule_matches(
            "Bash(npm run test)",
            "Bash",
            &cmd("npm run test"),
            &cwd
        ));
        assert!(!rule_matches(
            "Bash(npm run test)",
            "Bash",
            &cmd("npm run test --watch"),
            &cwd
        ));

        assert!(rule_matches(
            "Bash(git diff *)",
            "Bash",
            &cmd("git diff HEAD"),
            &cwd
        ));
        assert!(rule_matches(
            "Bash(git diff *)",
            "Bash",
            &cmd("git diff"),
            &cwd
        ));
        assert!(!rule_matches(
            "Bash(git diff *)",
            "Bash",
            &cmd("git diff-index"),
            &cwd
        ));

        assert!(rule_matches(
            "Bash(git diff*)",
            "Bash",
            &cmd("git diff-index --cached"),
            &cwd
        ));
        assert!(rule_matches(
            "Bash(git diff*)",
            "Bash",
            &cmd("git diff"),
            &cwd
        ));
        assert!(!rule_matches(
            "Bash(git diff*)",
            "Bash",
            &cmd("git status"),
            &cwd
        ));
    }

    #[test]
    fn rule_path_globs_relative_absolute_and_home() {
        let cwd = PathBuf::from("/work/proj");
        let f = |p: &str| json!({"file_path": p});
        assert!(rule_matches("Read(./.env)", "Read", &f(".env"), &cwd));
        assert!(rule_matches("Read(./.env)", "Read", &f("./.env"), &cwd));
        assert!(!rule_matches("Read(./.env)", "Read", &f("src/.env"), &cwd));
        assert!(rule_matches(
            "Edit(src/**)",
            "Edit",
            &f("src/main.rs"),
            &cwd
        ));
        assert!(rule_matches(
            "Edit(src/**)",
            "Edit",
            &f("src/deep/a/b.rs"),
            &cwd
        ));
        assert!(!rule_matches(
            "Edit(src/**)",
            "Edit",
            &f("tests/a.rs"),
            &cwd
        ));
        assert!(rule_matches(
            "Write(//etc/hosts)",
            "Write",
            &f("/etc/hosts"),
            &cwd
        ));

        assert!(!rule_matches(
            "Write(//etc/hosts)",
            "Write",
            &f("etc/hosts"),
            &cwd
        ));
        assert!(rule_matches(
            "Read(~/notes.txt)",
            "Read",
            &f("~/notes.txt"),
            &cwd
        ));
        assert!(!rule_matches(
            "Read(src/**, tests/**)",
            "Read",
            &f("src/x"),
            &cwd
        ));
    }

    #[test]
    #[cfg(unix)]
    fn absolute_rule_matches_through_a_symlinked_parent() {
        // Issue #156: on macOS /etc is a symlink to /private/etc, so
        // a //etc/hosts rule pattern must be canonicalized like the
        // target side. Reproduce the mechanism with a symlinked temp
        // dir (Linux has no /etc symlink).
        let root = tmpdir("link");
        let real = root.join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("hosts"), "x").unwrap();
        std::os::unix::fs::symlink(&real, root.join("link")).unwrap();
        let cwd = PathBuf::from("/work/proj");
        let f = |p: &str| json!({"file_path": p});
        let rule = format!("Write(//{}/hosts)", root.join("link").display());
        let candidate = format!("/{}/hosts", root.join("link").display());
        assert!(rule_matches(&rule, "Write", &f(&candidate), &cwd));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn path_rules_match_when_cwd_spelling_is_not_canonical() {
        // Regression (PR #38 windows-check): the pattern side was built
        // from the raw cwd while the target side is canonicalized, so
        // when the cwd spelling was not the canonical one (a `..`
        // segment, a symlink, or an 8.3 short name on Windows) the glob
        // never met the target and a path deny rule was silently
        // skipped - settings deny lost to a CLI allow.
        let dir = tmpdir("noncanon");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("test.txt"), "x").unwrap();
        let alias = dir.join("sub").join("..");
        assert!(
            path_rule_matches(&alias, "test.txt", "test.txt"),
            "deny pattern built from a non-canonical cwd must still match"
        );
        assert!(path_rule_matches(&alias, "./test.txt", "test.txt"));
        // A different file must still not match.
        assert!(!path_rule_matches(&alias, "other.txt", "test.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn path_rules_match_with_windows_short_path_cwd() {
        // Regression (PR #38): on the GitHub Windows runner the process
        // cwd is spelled with an 8.3 short name (e.g. RUNNER~1) while
        // targets canonicalize to the long name (runneradmin), so deny
        // rules built from the raw cwd never matched.
        use std::os::windows::ffi::OsStrExt;
        unsafe extern "system" {
            fn GetShortPathNameW(long: *const u16, short: *mut u16, len: u32) -> u32;
        }
        let dir = tmpdir("short83");
        let long_dir = dir.join("longdirectoryname");
        std::fs::create_dir_all(&long_dir).unwrap();
        std::fs::write(long_dir.join("test.txt"), "x").unwrap();
        let wide: Vec<u16> = long_dir
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut buf = vec![0u16; 1024];
        let n = unsafe { GetShortPathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
        assert!(n > 0, "GetShortPathNameW failed");
        let short = String::from_utf16_lossy(&buf[..n as usize]);
        if short == long_dir.to_string_lossy() {
            // 8.3 name generation is disabled on this machine; the
            // non-canonical-spelling test above covers the mechanism.
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        assert!(
            path_rule_matches(Path::new(&short), "test.txt", "test.txt"),
            "deny pattern built from the 8.3 cwd {short} must match the canonical target"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rule_webfetch_domain() {
        let cwd = PathBuf::from("/work");
        let u = |s: &str| json!({"url": s});
        assert!(rule_matches(
            "WebFetch(domain:example.com)",
            "WebFetch",
            &u("https://www.example.com/page"),
            &cwd
        ));

        assert!(!rule_matches(
            "WebFetch(domain:example.com)",
            "WebFetch",
            &u("https://api.example.com/v1"),
            &cwd
        ));
        assert!(!rule_matches(
            "WebFetch(domain:example.com)",
            "WebFetch",
            &u("https://notexample.com/"),
            &cwd
        ));
        assert!(!rule_matches(
            "WebFetch(domain:example.com)",
            "WebFetch",
            &u("https://example.org/"),
            &cwd
        ));
    }

    #[test]
    fn rule_empty_and_unknown_forms_do_not_match() {
        let cwd = PathBuf::from("/work");
        assert!(!rule_matches("", "Bash", &json!({"command": "ls"}), &cwd));
        assert!(!rule_matches(
            "Bash",
            "Read",
            &json!({"file_path": "x"}),
            &cwd
        ));
        assert!(!rule_matches("Bash(ls)", "Bash", &json!({}), &cwd));
    }

    #[test]
    fn default_mode_readonly_allowed_mutating_asks() {
        let dir = tmpdir("default");
        let ctx = ctx_for(&dir);
        let p = perms(PermissionMode::Default, &[], &[], &[], None);
        assert!(is_allow(&p.check(
            "Read",
            &json!({"file_path": "a"}),
            true,
            &ctx
        )));
        assert!(is_allow(&p.check(
            "Grep",
            &json!({"pattern": "x"}),
            true,
            &ctx
        )));
        assert!(is_ask(&p.check(
            "Write",
            &json!({"file_path": "a"}),
            false,
            &ctx
        )));
        assert!(is_ask(&p.check(
            "Bash",
            &json!({"command": "ls"}),
            false,
            &ctx
        )));
        assert!(is_ask(&p.check(
            "WebFetch",
            &json!({"url": "https://x.test"}),
            false,
            &ctx
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn accept_edits_mode() {
        let dir = tmpdir("accept");
        let ctx = ctx_for(&dir);
        let p = perms(PermissionMode::AcceptEdits, &[], &[], &[], None);
        assert!(is_allow(&p.check(
            "Write",
            &json!({"file_path": "src/a.rs"}),
            false,
            &ctx
        )));
        assert!(is_allow(&p.check(
            "Edit",
            &json!({"file_path": "./a.rs"}),
            false,
            &ctx
        )));
        assert!(is_allow(&p.check(
            "Bash",
            &json!({"command": "mkdir -p a/b"}),
            false,
            &ctx
        )));
        assert!(is_allow(&p.check(
            "Bash",
            &json!({"command": "cp a b"}),
            false,
            &ctx
        )));
        // Phase 2: dangerous commands are hard-denied by the
        // classifier in every mode, acceptEdits included.
        assert!(matches!(
            p.check("Bash", &json!({"command": "rm -rf /"}), false, &ctx),
            PermissionDecision::Deny(_)
        ));
        assert!(is_ask(&p.check(
            "Bash",
            &json!({"command": "cargo test"}),
            false,
            &ctx
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Issue #322: `--opt=value` must not smuggle a path outside
    /// the workdir past the AcceptEdits auto-allow.
    #[test]
    fn accept_edits_rejects_target_directory_equals_escape() {
        let dir = tmpdir("accept-target-dir");
        let ctx = ctx_for(&dir);
        let p = perms(PermissionMode::AcceptEdits, &[], &[], &[], None);
        let bash = |cmd: &str| p.check("Bash", &json!({"command": cmd}), false, &ctx);
        // The `=` form escapes the old flag filter: /etc/cron.d is
        // outside the workdir, so this must ask, not auto-allow.
        assert!(is_ask(&bash("cp --target-directory=/etc/cron.d payload")));
        assert!(is_ask(&bash("mv --target-directory=/etc/cron.d payload")));
        // The space-separated form was already caught.
        assert!(is_ask(&bash("cp -t /etc/cron.d payload")));
        // An in-workdir target still auto-allows.
        assert!(is_allow(&bash("cp --target-directory=dest payload")));
        assert!(is_allow(&bash("cp --target-directory=sub/dir payload")));
        // A non-path `--opt=value` flag stays auto-allowed.
        assert!(is_allow(&bash("cp --color=always a b")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// M4: `set_mode` moves the checker between modes, so a session
    /// that switches mode mid-conversation gets the new mode's
    /// decisions from the next tool call on.
    #[test]
    fn set_mode_changes_permission_decisions() {
        let dir = tmpdir("m4-set-mode");
        let ctx = ctx_for(&dir);
        let perms = perms(PermissionMode::Default, &[], &[], &[], None);
        let edit = serde_json::json!({"file_path": "x.rs"});
        // Default mode asks for a non-read-only edit tool.
        assert!(is_ask(&perms.check("Edit", &edit, false, &ctx)));
        // Plan mode denies it outright (read-only tools only).
        perms.set_mode(PermissionMode::Plan);
        assert_eq!(perms.current_mode(), PermissionMode::Plan);
        assert!(matches!(
            perms.check("Edit", &edit, false, &ctx),
            PermissionDecision::Deny(_)
        ));
        // AcceptEdits allows an edit inside the workdir...
        perms.set_mode(PermissionMode::AcceptEdits);
        assert!(is_allow(&perms.check("Edit", &edit, false, &ctx)));
        // ...and still asks for a shell command that is not a simple
        // filesystem command.
        let bash = serde_json::json!({"command": "cargo test"});
        assert!(is_ask(&perms.check("Bash", &bash, false, &ctx)));
        // AskAll asks even for a read-only tool.
        perms.set_mode(PermissionMode::AskAll);
        assert_eq!(perms.current_mode(), PermissionMode::AskAll);
        assert!(is_ask(&perms.check(
            "Read",
            &serde_json::json!({"file_path": "x.rs"}),
            true,
            &ctx
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn accept_edits_stays_inside_working_dirs() {
        let dir = tmpdir("accept-outside");
        let ctx = ctx_for(&dir);
        let p = perms(PermissionMode::AcceptEdits, &[], &[], &[], None);
        assert!(is_ask(&p.check(
            "Write",
            &json!({"file_path": "/definitely/outside/file.txt"}),
            false,
            &ctx
        )));

        let mut ctx2 = ctx_for(&dir);
        let extra = tmpdir("accept-extra");
        ctx2.extra_dirs = vec![extra.clone()];
        let target = extra.join("ok.txt");
        assert!(is_allow(&p.check(
            "Write",
            &json!({"file_path": target.to_string_lossy()}),
            false,
            &ctx2
        )));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&extra);
    }

    #[test]
    fn plan_mode_denies_all_mutating_tools() {
        let dir = tmpdir("plan");
        let ctx = ctx_for(&dir);
        let p = perms(PermissionMode::Plan, &[], &[], &[], None);
        assert!(is_allow(&p.check(
            "Read",
            &json!({"file_path": "a"}),
            true,
            &ctx
        )));
        for (tool, input) in [
            ("Write", json!({"file_path": "a", "content": "x"})),
            ("Edit", json!({"file_path": "a"})),
            ("Bash", json!({"command": "ls"})),
            ("WebFetch", json!({"url": "https://x.test"})),
        ] {
            let d = p.check(tool, &input, false, &ctx);
            assert_eq!(
                deny_reason(&d),
                "plan mode: only read-only tools are available"
            );
        }

        let p2 = perms(PermissionMode::Plan, &["Write"], &[], &[], None);
        assert!(matches!(
            p2.check("Write", &json!({"file_path": "a"}), false, &ctx),
            PermissionDecision::Deny(_)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bypass_permissions_allows_unless_denied() {
        let dir = tmpdir("bypass");
        let ctx = ctx_for(&dir);
        let p = perms(PermissionMode::BypassPermissions, &[], &[], &[], None);
        // Phase 2 (D2): bypass does NOT override the classifier's
        // hard deny of dangerous commands.
        assert!(matches!(
            p.check("Bash", &json!({"command": "rm -rf /"}), false, &ctx),
            PermissionDecision::Deny(_)
        ));
        assert!(is_allow(&p.check(
            "Write",
            &json!({"file_path": "/etc/x"}),
            false,
            &ctx
        )));

        let p2 = perms(PermissionMode::BypassPermissions, &[], &["Bash"], &[], None);
        assert!(is_allow(&p2.check(
            "Bash",
            &json!({"command": "ls"}),
            false,
            &ctx
        )));

        let p3 = perms(
            PermissionMode::BypassPermissions,
            &[],
            &[],
            &["Bash(rm *)"],
            None,
        );
        assert!(matches!(
            p3.check("Bash", &json!({"command": "rm -rf /"}), false, &ctx),
            PermissionDecision::Deny(_)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn perms_with_classifier(
        mode: PermissionMode,
        allow: &[&str],
        ask: &[&str],
        deny: &[&str],
        classifier: zen_core::ClassifierSettings,
    ) -> RulePermissions {
        let settings = PermissionSettings {
            allow: allow.iter().map(|s| s.to_string()).collect(),
            ask: ask.iter().map(|s| s.to_string()).collect(),
            deny: deny.iter().map(|s| s.to_string()).collect(),
            default_mode: None,
            additional_directories: vec![],
            sandbox_mode: None,
            classifier,
        };
        RulePermissions::new(mode, &settings, vec![], vec![], None)
    }

    #[test]
    fn classifier_gate_order_and_codes() {
        use zen_core::{GateBucket, PermissionChecker as _};
        let dir = tmpdir("gateorder");
        let ctx = ctx_for(&dir);

        // Deny rule beats the classifier: the reason names the rule.
        let p = perms(PermissionMode::Default, &[], &[], &["Bash(rm *)"], None);
        let (d, info) = p.gate_decision("Bash", &bash("rm -rf /"), false, &ctx);
        assert!(matches!(d, PermissionDecision::Deny(_)));
        assert_eq!(info.bucket, GateBucket::Denied);
        assert!(
            info.reason_code.starts_with("rule:"),
            "{}",
            info.reason_code
        );

        // An exact allow rule beats the classifier's dangerous verdict
        // (D2) — but only for the exact command it covers.
        let p = perms(PermissionMode::Default, &["Bash(rm -rf /)"], &[], &[], None);
        let (d, info) = p.gate_decision("Bash", &bash("rm -rf /"), false, &ctx);
        assert!(matches!(d, PermissionDecision::Allow));
        assert_eq!(info.bucket, GateBucket::Allowed);
        let (d, info) = p.gate_decision("Bash", &bash("echo hi && rm -rf /"), false, &ctx);
        assert!(matches!(d, PermissionDecision::Deny(_)));
        assert_eq!(info.reason_code, "danger.rm-recursive-root");

        // No rule: the classifier denies with its own code.
        let p = perms(PermissionMode::Default, &[], &[], &[], None);
        let (d, info) = p.gate_decision("Bash", &bash("rm -rf /"), false, &ctx);
        assert!(matches!(d, PermissionDecision::Deny(_)));
        assert_eq!(info.bucket, GateBucket::Denied);
        assert_eq!(info.reason_code, "danger.rm-recursive-root");

        // A warn-labelled mutation lands in the Classifier bucket
        // carrying its label for the approver.
        let (d, info) = p.gate_decision("Bash", &bash("git reset --hard"), false, &ctx);
        assert!(matches!(d, PermissionDecision::Ask));
        assert_eq!(info.bucket, GateBucket::Classifier);
        assert_eq!(info.reason_code, "warn.git-destructive");

        // DontAsk turns the Classifier bucket into a denial.
        let p = perms(PermissionMode::DontAsk, &[], &[], &[], None);
        let (d, info) = p.gate_decision("Bash", &bash("cargo test"), false, &ctx);
        assert!(matches!(d, PermissionDecision::Deny(_)));
        assert_eq!(info.bucket, GateBucket::Denied);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn classifier_safe_auto_allow_is_opt_in() {
        use zen_core::{ClassifierSettings, PermissionChecker as _};
        let dir = tmpdir("gateauto");
        let ctx = ctx_for(&dir);
        // Default settings: safeAutoAllow off — a safe command still asks.
        let p = perms(PermissionMode::Default, &[], &[], &[], None);
        let (d, _) = p.gate_decision("Bash", &bash("ls -la"), false, &ctx);
        assert!(matches!(d, PermissionDecision::Ask));
        // Opted in: the same command is allowed with the safe code.
        let p = perms_with_classifier(
            PermissionMode::Default,
            &[],
            &[],
            &[],
            ClassifierSettings {
                enabled: true,
                safe_auto_allow: true,
            },
        );
        let (d, info) = p.gate_decision("Bash", &bash("ls -la"), false, &ctx);
        assert!(matches!(d, PermissionDecision::Allow));
        assert_eq!(info.reason_code, "safe.bash-readonly");
        // Disabled classifier: the dangerous hard-deny goes away too.
        let p = perms_with_classifier(
            PermissionMode::Default,
            &[],
            &[],
            &[],
            ClassifierSettings {
                enabled: false,
                safe_auto_allow: false,
            },
        );
        let (d, _) = p.gate_decision("Bash", &bash("rm -rf /"), false, &ctx);
        assert!(matches!(d, PermissionDecision::Ask));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dont_ask_turns_prompts_into_denials_but_keeps_allow_rules() {
        let dir = tmpdir("dontask");
        let ctx = ctx_for(&dir);
        let p = perms(PermissionMode::DontAsk, &[], &[], &[], None);
        assert!(is_allow(&p.check(
            "Read",
            &json!({"file_path": "a"}),
            true,
            &ctx
        )));
        assert!(matches!(
            p.check("Write", &json!({"file_path": "a"}), false, &ctx),
            PermissionDecision::Deny(_)
        ));
        assert!(matches!(
            p.check("Bash", &json!({"command": "ls"}), false, &ctx),
            PermissionDecision::Deny(_)
        ));

        let p2 = perms(PermissionMode::DontAsk, &[], &["WebFetch"], &[], None);
        assert!(matches!(
            p2.check("WebFetch", &json!({"url": "https://x.test"}), false, &ctx),
            PermissionDecision::Deny(_)
        ));

        let p3 = perms(
            PermissionMode::DontAsk,
            &["Bash(cargo test)"],
            &[],
            &[],
            None,
        );
        assert!(is_allow(&p3.check(
            "Bash",
            &json!({"command": "cargo test"}),
            false,
            &ctx
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ask_all_asks_everything_including_read_only() {
        let dir = tmpdir("ask-all");
        let ctx = ctx_for(&dir);
        let p = perms(PermissionMode::AskAll, &[], &[], &[], None);
        // Read-only tools ask too: that is the one empty cell askAll fills.
        assert!(is_ask(&p.check(
            "Read",
            &json!({"file_path": "a"}),
            true,
            &ctx
        )));
        assert!(is_ask(&p.check(
            "Glob",
            &json!({"pattern": "**/*.rs"}),
            true,
            &ctx
        )));
        // Mutating tools ask as well, inside the workdir or outside it.
        assert!(is_ask(&p.check(
            "Write",
            &json!({"file_path": "a", "content": "x"}),
            false,
            &ctx
        )));
        assert!(is_ask(&p.check(
            "Edit",
            &json!({"file_path": "a"}),
            false,
            &ctx
        )));
        assert!(is_ask(&p.check(
            "Bash",
            &json!({"command": "ls"}),
            false,
            &ctx
        )));
        assert!(is_ask(&p.check(
            "mcp__server__tool",
            &json!({}),
            false,
            &ctx
        )));
        // The same read-only call is allowed in default mode, so the
        // Ask above comes from the mode, not from the tool.
        let p2 = perms(PermissionMode::Default, &[], &[], &[], None);
        assert!(is_allow(&p2.check(
            "Read",
            &json!({"file_path": "a"}),
            true,
            &ctx
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ask_all_ignores_allow_rules_but_keeps_deny_rules() {
        let dir = tmpdir("ask-all-rules");
        let ctx = ctx_for(&dir);
        // An allow rule never self-allows in askAll.
        let p = perms(PermissionMode::AskAll, &["Read", "Bash"], &[], &[], None);
        assert!(is_ask(&p.check(
            "Read",
            &json!({"file_path": "a"}),
            true,
            &ctx
        )));
        assert!(is_ask(&p.check(
            "Bash",
            &json!({"command": "ls"}),
            false,
            &ctx
        )));
        // A deny rule still wins first, and an ask rule still asks.
        let p2 = perms(
            PermissionMode::AskAll,
            &["Bash"],
            &["Bash(git push *)"],
            &["Bash(rm *)"],
            None,
        );
        assert!(matches!(
            p2.check("Bash", &json!({"command": "rm -rf /"}), false, &ctx),
            PermissionDecision::Deny(_)
        ));
        assert!(is_ask(&p2.check(
            "Bash",
            &json!({"command": "git push origin main"}),
            false,
            &ctx
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_allow_needs_either_flag_or_tool_list() {
        let dir = tmpdir("read-only-or");
        let ctx = ctx_for(&dir);
        let p = perms(PermissionMode::Default, &[], &[], &[], None);
        // Either side of the `||` allows on its own: the caller flag
        // with a tool that is not on the read-only list, and a listed
        // tool with the flag off. If `||` became `&&`, both would ask.
        assert!(is_allow(&p.check(
            "Bash",
            &json!({"command": "ls"}),
            true,
            &ctx
        )));
        assert!(is_allow(&p.check(
            "Read",
            &json!({"file_path": "a"}),
            false,
            &ctx
        )));
        // In askAll neither side allows: the mode guard still asks.
        let p2 = perms(PermissionMode::AskAll, &[], &[], &[], None);
        assert!(is_ask(&p2.check(
            "Bash",
            &json!({"command": "ls"}),
            true,
            &ctx
        )));
        assert!(is_ask(&p2.check(
            "Read",
            &json!({"file_path": "a"}),
            false,
            &ctx
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deny_beats_allow_and_ask() {
        let dir = tmpdir("deny-wins");
        let ctx = ctx_for(&dir);
        let p = perms(
            PermissionMode::Default,
            &["Bash"],
            &[],
            &["Bash(rm *)"],
            None,
        );
        assert!(is_allow(&p.check(
            "Bash",
            &json!({"command": "ls"}),
            false,
            &ctx
        )));
        assert!(matches!(
            p.check("Bash", &json!({"command": "rm -rf /"}), false, &ctx),
            PermissionDecision::Deny(_)
        ));

        let p2 = perms(
            PermissionMode::Default,
            &["Bash"],
            &["Bash(rm *)"],
            &["Bash(rm *)"],
            None,
        );
        assert!(matches!(
            p2.check("Bash", &json!({"command": "rm x"}), false, &ctx),
            PermissionDecision::Deny(_)
        ));

        let p3 = perms(
            PermissionMode::Default,
            &["Bash"],
            &["Bash(git push *)"],
            &[],
            None,
        );
        assert!(is_ask(&p3.check(
            "Bash",
            &json!({"command": "git push origin main"}),
            false,
            &ctx
        )));
        assert!(is_allow(&p3.check(
            "Bash",
            &json!({"command": "git status"}),
            false,
            &ctx
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_tools_allowed_in_default_and_accept_edits() {
        let dir = tmpdir("readonly-tools");
        let ctx = ctx_for(&dir);
        for mode in [
            PermissionMode::Default,
            PermissionMode::AcceptEdits,
            PermissionMode::DontAsk,
        ] {
            let p = perms(mode, &[], &[], &[], None);
            for tool in [
                "Read",
                "Glob",
                "Grep",
                "TodoWrite",
                "Task",
                "delegate",
                "Skill",
            ] {
                assert!(
                    is_allow(&p.check(tool, &json!({}), true, &ctx)),
                    "{} should be allowed in {}",
                    tool,
                    mode.as_str()
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_allow_rule_updates_state_and_file() {
        let dir = tmpdir("always");
        let settings_path = dir.join(".zen/settings.local.json");
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        std::fs::write(
            &settings_path,
            r#"{"model":"keep-me","permissions":{"allow":["Read"],"deny":["Bash(rm *)"]}}"#,
        )
        .unwrap();

        let ctx = ctx_for(&dir);
        let p = perms(
            PermissionMode::Default,
            &["Read"],
            &[],
            &[],
            Some(settings_path.clone()),
        );
        assert!(is_ask(&p.check(
            "Write",
            &json!({"file_path": "a"}),
            false,
            &ctx
        )));
        p.add_allow_rule("Write");
        assert!(is_allow(&p.check(
            "Write",
            &json!({"file_path": "a"}),
            false,
            &ctx
        )));

        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(saved["model"], json!("keep-me"));
        assert_eq!(saved["permissions"]["deny"], json!(["Bash(rm *)"]));
        let allow = saved["permissions"]["allow"].as_array().unwrap();
        assert!(allow.contains(&json!("Read")));
        assert!(allow.contains(&json!("Write")));

        p.add_allow_rule("Write");
        let saved2: Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(saved2["permissions"]["allow"].as_array().unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_allow_rule_creates_missing_file() {
        let dir = tmpdir("always-new");
        let settings_path = dir.join("nested/deeper/settings.local.json");
        let ctx = ctx_for(&dir);
        let p = perms(
            PermissionMode::Default,
            &[],
            &[],
            &[],
            Some(settings_path.clone()),
        );
        p.add_allow_rule("Bash(cargo test)");
        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(saved["permissions"]["allow"], json!(["Bash(cargo test)"]));
        assert!(is_allow(&p.check(
            "Bash",
            &json!({"command": "cargo test"}),
            false,
            &ctx
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_allow_rule_without_path_only_updates_memory() {
        let dir = tmpdir("always-mem");
        let ctx = ctx_for(&dir);
        let p = perms(PermissionMode::Default, &[], &[], &[], None);
        p.add_allow_rule("Edit");
        assert!(is_allow(&p.check(
            "Edit",
            &json!({"file_path": "a"}),
            false,
            &ctx
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn suggested_rules_are_sane() {
        assert_eq!(
            suggested_rule("Bash", &json!({"command": "ls -la"})).unwrap(),
            "Bash(ls -la)"
        );
        assert_eq!(
            suggested_rule("Read", &json!({"file_path": "a.txt"})).unwrap(),
            "Read(a.txt)"
        );
        assert_eq!(
            suggested_rule("WebFetch", &json!({"url": "https://www.example.com/x"})).unwrap(),
            "WebFetch(domain:example.com)"
        );
        assert_eq!(
            suggested_rule("TodoWrite", &json!({})).unwrap(),
            "TodoWrite"
        );
    }

    fn bash(c: &str) -> Value {
        json!({ "command": c })
    }

    #[test]
    fn c2_1_first_match_wins_specificity_ignored() {
        let dir = tmpdir("c21");
        let ctx = ctx_for(&dir);

        let p = perms(
            PermissionMode::Default,
            &["Bash(git push origin main)"],
            &["Bash(git *)"],
            &[],
            None,
        );
        assert!(is_ask(&p.check(
            "Bash",
            &bash("git push origin main"),
            false,
            &ctx
        )));
        let p2 = perms(
            PermissionMode::Default,
            &["Bash(*)"],
            &[],
            &["Bash(curl *)"],
            None,
        );
        assert!(matches!(
            p2.check("Bash", &bash("curl x"), false, &ctx),
            PermissionDecision::Deny(_)
        ));
        assert!(is_allow(&p2.check("Bash", &bash("ls"), false, &ctx)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn c2_2_only_tool_level_deny_removes_tool() {
        assert!(rule_removes_tool("Bash", "Bash"));
        assert!(rule_removes_tool("Bash(*)", "Bash"));
        assert!(rule_removes_tool("WebFetch", "WebFetch"));
        assert!(!rule_removes_tool("Bash(rm *)", "Bash"));
        assert!(!rule_removes_tool("Read(./.env)", "Read"));
        assert!(rule_removes_tool("mcp__srv", "mcp__srv__q"));
        assert!(rule_removes_tool("mcp__*", "mcp__srv__q"));
        assert!(!rule_removes_tool("Bash", "Read"));
    }

    #[test]
    fn c2_3_bash_wildcards() {
        let cwd = PathBuf::from("/w");
        let m = |r: &str, c: &str| rule_matches(r, "Bash", &bash(c), &cwd);
        assert!(m("Bash(ls *)", "ls"));
        assert!(m("Bash(ls *)", "ls -la"));
        assert!(!m("Bash(ls *)", "lsof"));
        assert!(m("Bash(ls*)", "lsof"));
        assert!(m("Bash(ls:*)", "ls -la"));
        assert!(m("Bash(ls:*)", "ls"));
        assert!(!m("Bash(ls:*)", "lsof"));

        assert!(m("Bash(git * main)", "git push origin main"));
        assert!(!m("Bash(git * main)", "git push origin dev"));
        assert!(m("Bash(* --version)", "node --version"));
        assert!(m("Bash(npm run *:fast)", "npm run test:fast"));
    }

    #[test]
    fn c2_4_compound_commands() {
        assert_eq!(
            split_compound("a && b || c; d | e |& f & g\nh").unwrap(),
            vec!["a", "b", "c", "d", "e", "f", "g", "h"]
        );
        assert_eq!(split_compound("echo 'a && b' \"c;d\"").unwrap().len(), 1);
        assert_eq!(
            split_compound("cargo test 2>&1 | tail").unwrap(),
            vec!["cargo test 2>&1", "tail"]
        );
        assert_eq!(split_compound("ls;").unwrap(), vec!["ls"]);
        assert!(split_compound("ls &&").is_none());

        let dir = tmpdir("c24");
        let ctx = ctx_for(&dir);
        let p = perms(
            PermissionMode::Default,
            &["Bash(git status)", "Bash(ls *)"],
            &[],
            &["Bash(rm *)"],
            None,
        );

        assert!(is_allow(&p.check(
            "Bash",
            &bash("git status && ls -la"),
            false,
            &ctx
        )));
        assert!(is_ask(&p.check(
            "Bash",
            &bash("git status && curl x"),
            false,
            &ctx
        )));

        assert!(matches!(
            p.check("Bash", &bash("ls && rm -rf x"), false, &ctx),
            PermissionDecision::Deny(_)
        ));

        let p2 = perms(
            PermissionMode::Default,
            &["Bash"],
            &["Bash(git push *)"],
            &[],
            None,
        );
        assert!(is_ask(&p2.check(
            "Bash",
            &bash("git add . && git push origin"),
            false,
            &ctx
        )));

        assert!(is_ask(&p.check(
            "Bash",
            &bash("git status &&"),
            false,
            &ctx
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn c2_7_path_rule_forms() {
        let cwd = PathBuf::from("/work/proj");
        let f = |p: &str| json!({ "file_path": p });

        assert!(rule_matches("Read(/src/**)", "Read", &f("src/a.rs"), &cwd));
        assert!(!rule_matches(
            "Read(/src/**)",
            "Read",
            &f("/src/a.rs"),
            &cwd
        ));
        assert!(rule_matches(
            "Read(//src/**)",
            "Read",
            &f("/src/a.rs"),
            &cwd
        ));

        assert!(rule_matches("Read(.env)", "Read", &f(".env"), &cwd));
        assert!(rule_matches("Read(.env)", "Read", &f("a/b/.env"), &cwd));
        assert!(rule_matches("Read(*.log)", "Read", &f("logs/x.log"), &cwd));
        assert!(!rule_matches("Read(.env)", "Read", &f("a/.envrc"), &cwd));

        assert!(rule_matches(
            "Edit(src/**)",
            "Write",
            &f("src/new.rs"),
            &cwd
        ));
        assert!(rule_matches("Edit", "Write", &f("x"), &cwd));
    }

    #[test]
    fn c2_7_read_deny_guards_edit_write_grep_glob() {
        let dir = tmpdir("c27");
        let ctx = ctx_for(&dir);
        let p = perms(
            PermissionMode::BypassPermissions,
            &[],
            &[],
            &["Read(./secrets/**)"],
            None,
        );
        for (tool, input) in [
            ("Read", json!({"file_path": "secrets/k"})),
            ("Edit", json!({"file_path": "secrets/k"})),
            ("Write", json!({"file_path": "secrets/k", "content": ""})),
            ("Grep", json!({"pattern": "x", "path": "secrets"})),
            ("Glob", json!({"pattern": "*", "path": "secrets/sub"})),
        ] {
            assert!(
                matches!(
                    p.check(tool, &input, false, &ctx),
                    PermissionDecision::Deny(_)
                ),
                "{} should be denied",
                tool
            );
        }
        assert!(is_allow(&p.check(
            "Write",
            &json!({"file_path": "src/k"}),
            false,
            &ctx
        )));

        let p2 = perms(PermissionMode::Default, &["Read(./src/**)"], &[], &[], None);
        assert!(is_ask(&p2.check(
            "Write",
            &json!({"file_path": "src/k"}),
            false,
            &ctx
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn c2_8_webfetch_domain_forms() {
        let cwd = PathBuf::from("/w");
        let m = |r: &str, u: &str| rule_matches(r, "WebFetch", &json!({ "url": u }), &cwd);
        assert!(m("WebFetch(domain:Example.COM)", "https://EXAMPLE.com/x"));
        assert!(m(
            "WebFetch(domain:*.example.com)",
            "https://api.example.com/x"
        ));
        assert!(m(
            "WebFetch(domain:*.example.com)",
            "https://a.b.example.com/x"
        ));
        assert!(!m(
            "WebFetch(domain:*.example.com)",
            "https://example.com/x"
        ));
        assert!(!m(
            "WebFetch(domain:*.example.com)",
            "https://badexample.com/x"
        ));
        assert!(m("WebFetch(domain:*)", "https://anything.test/"));
        assert!(!m("WebFetch(domain:*)", ""));
    }

    #[test]
    fn c2_9_mcp_rules_and_globs() {
        let dir = tmpdir("c29");
        let ctx = ctx_for(&dir);
        let cwd = dir.clone();
        let v = json!({});
        assert!(rule_matches("mcp__srv__*", "mcp__srv__query", &v, &cwd));
        assert!(!rule_matches("mcp__srv__*", "mcp__other__query", &v, &cwd));

        let p = perms(PermissionMode::Default, &["*"], &["mcp__*"], &[], None);
        assert!(is_ask(&p.check("mcp__srv__q", &v, false, &ctx)));
        assert!(
            is_ask(&p.check("Bash", &bash("ls"), false, &ctx)),
            "allow `*` must not match"
        );
        let p2 = perms(PermissionMode::BypassPermissions, &[], &[], &["*"], None);
        assert!(matches!(
            p2.check("Bash", &bash("ls"), false, &ctx),
            PermissionDecision::Deny(_)
        ));
        let p3 = perms(PermissionMode::Default, &["mcp__srv__*"], &[], &[], None);
        assert!(is_allow(&p3.check("mcp__srv__q", &v, false, &ctx)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn c2_11_mode_aliases_and_accept_edits_fs_scope() {
        // 'manual' and 'auto' are not modes and never silently mean default.
        assert_eq!(PermissionMode::parse("manual"), None);
        assert_eq!(PermissionMode::parse("auto"), None);
        // Kebab-case spellings parse the same as camelCase.
        assert_eq!(
            PermissionMode::parse("accept-edits"),
            Some(PermissionMode::AcceptEdits)
        );
        assert_eq!(
            PermissionMode::parse("dont-ask"),
            Some(PermissionMode::DontAsk)
        );
        let dir = tmpdir("c211");
        let ctx = ctx_for(&dir);
        let p = perms(PermissionMode::AcceptEdits, &[], &[], &[], None);
        assert!(is_allow(&p.check(
            "Bash",
            &bash("mkdir -p a/b && touch a/b/c"),
            false,
            &ctx
        )));
        // Phase 2: copying into a system path is classifier-dangerous.
        assert!(matches!(
            p.check("Bash", &bash("cp a /etc/passwd"), false, &ctx),
            PermissionDecision::Deny(_)
        ));
        assert!(is_ask(&p.check(
            "Bash",
            &bash("mv a ../outside"),
            false,
            &ctx
        )));
        assert!(is_ask(&p.check(
            "Bash",
            &bash("mkdir a && rm -rf b"),
            false,
            &ctx
        )));
        assert!(is_ask(&p.check(
            "Bash",
            &bash("touch $(whoami)"),
            false,
            &ctx
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn c2_12_always_allow_one_rule_per_subcommand() {
        assert_eq!(
            suggested_rules("Bash", &bash("git add . && git commit -m x")),
            vec!["Bash(git add .)", "Bash(git commit -m x)"]
        );
        assert_eq!(suggested_rules("Bash", &bash("a;b;c;d;e;f;g")).len(), 5);
        assert_eq!(suggested_rules("Bash", &bash("ls")), vec!["Bash(ls)"]);
        assert_eq!(
            suggested_rules("Write", &json!({"file_path": "a"})),
            vec!["Write(a)"]
        );

        let dir = tmpdir("c212");
        let path = dir.join(".zen/settings.local.json");
        let ctx = ctx_for(&dir);
        let p = perms(PermissionMode::Default, &[], &[], &[], Some(path.clone()));
        for r in suggested_rules("Bash", &bash("git add . && git commit -m x")) {
            p.add_allow_rule(&r);
        }
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["permissions"]["allow"].as_array().unwrap().len(), 2);
        assert!(is_allow(&p.check(
            "Bash",
            &bash("git add . && git commit -m x"),
            false,
            &ctx
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn c2_13_ask_rule_detection() {
        let dir = tmpdir("c213");
        let ctx = ctx_for(&dir);
        let p = perms(
            PermissionMode::Default,
            &[],
            &["Bash(git push *)"],
            &[],
            None,
        );
        assert!(p.ask_rule_matches("Bash", &bash("git push"), &ctx));
        assert!(p.ask_rule_matches("Bash", &bash("ls && git push x"), &ctx));
        assert!(!p.ask_rule_matches("Bash", &bash("ls"), &ctx));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plain_mutating_ask_keeps_mode_reason_code() {
        // Kills the guard -> true mutant on the ask_code match: a
        // Mutating classification with the default reason code must
        // fall through to "mode.default", not keep "mutating.default".
        use zen_core::PermissionChecker as _;
        let dir = tmpdir("plainask");
        let ctx = ctx_for(&dir);
        let p = perms(PermissionMode::Default, &[], &[], &[], None);
        let (d, info) = p.gate_decision("Bash", &bash("cargo test"), false, &ctx);
        assert!(matches!(d, PermissionDecision::Ask));
        assert_eq!(info.bucket, GateBucket::Classifier);
        assert_eq!(info.reason_code, "mode.default");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Browser agent (spec section 4): the permission gate for the six
    // browser tools. The test session key is "perm-session" (ctx_for).
    fn browser_ctx() -> (PathBuf, ToolContext) {
        let dir = tmpdir("browser-gate");
        let ctx = ctx_for(&dir);
        (dir, ctx)
    }

    fn is_deny(d: &PermissionDecision) -> bool {
        matches!(d, PermissionDecision::Deny(_))
    }

    fn browser_perms(
        mode: PermissionMode,
        allow: &[&str],
        ask: &[&str],
        deny: &[&str],
    ) -> RulePermissions {
        perms(mode, allow, ask, deny, None)
    }

    fn browser_input(tool: &str) -> Value {
        match tool {
            "browser_navigate" => serde_json::json!({"url": "https://example.com/page"}),
            "browser_click" => serde_json::json!({"selector": "#ok"}),
            "browser_type" => serde_json::json!({"selector": "#q", "text": "hello"}),
            _ => serde_json::json!({}),
        }
    }

    #[test]
    fn browser_tool_classification() {
        assert!(tool_is_read_only("browser_navigate"));
        assert!(tool_is_read_only("browser_content"));
        assert!(tool_is_read_only("browser_screenshot"));
        assert!(tool_is_read_only("browser_wait"));
        assert!(!tool_is_read_only("browser_click"));
        assert!(!tool_is_read_only("browser_type"));
        assert!(is_edit_tool("browser_click"));
        assert!(is_edit_tool("browser_type"));
    }

    #[test]
    fn browser_read_only_tools_allow_in_default() {
        let (dir, ctx) = browser_ctx();
        let p = browser_perms(PermissionMode::Default, &[], &[], &[]);
        for tool in [
            "browser_navigate",
            "browser_content",
            "browser_screenshot",
            "browser_wait",
        ] {
            let d = p.check(tool, &browser_input(tool), true, &ctx);
            assert!(is_allow(&d), "{tool}: expected Allow, got {d:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browser_click_and_type_ask_in_default() {
        let (dir, ctx) = browser_ctx();
        let p = browser_perms(PermissionMode::Default, &[], &[], &[]);
        for tool in ["browser_click", "browser_type"] {
            let d = p.check(tool, &browser_input(tool), false, &ctx);
            assert!(is_ask(&d), "{tool}: expected Ask, got {d:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browser_plan_mode_denies_all_browser_tools() {
        let (dir, ctx) = browser_ctx();
        let p = browser_perms(PermissionMode::Plan, &[], &[], &[]);
        for tool in [
            "browser_navigate",
            "browser_click",
            "browser_type",
            "browser_content",
            "browser_screenshot",
            "browser_wait",
        ] {
            let d = p.check(tool, &browser_input(tool), tool_is_read_only(tool), &ctx);
            assert!(is_deny(&d), "{tool}: expected Deny, got {d:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browser_ask_all_asks_every_browser_tool() {
        let (dir, ctx) = browser_ctx();
        let p = browser_perms(PermissionMode::AskAll, &[], &[], &[]);
        for tool in [
            "browser_navigate",
            "browser_click",
            "browser_type",
            "browser_content",
            "browser_screenshot",
            "browser_wait",
        ] {
            let d = p.check(tool, &browser_input(tool), tool_is_read_only(tool), &ctx);
            assert!(is_ask(&d), "{tool}: expected Ask, got {d:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Computer-use (stage 2 Phase 1): the two observe tools are
    // read-only, but Plan blocks them like the browser tools, and
    // AskAll asks.
    #[test]
    fn computer_tool_classification() {
        assert!(tool_is_read_only("computer_screenshot"));
        assert!(tool_is_read_only("computer_windows"));
        assert!(crate::computer::is_computer_tool("computer_screenshot"));
        assert!(crate::computer::is_computer_tool("computer_windows"));
        assert!(!crate::computer::is_computer_tool("browser_screenshot"));
        // Phase 2 input tools: mutating, edit-kind for the ACP
        // prompter, never read-only.
        for tool in [
            "computer_move",
            "computer_click",
            "computer_scroll",
            "computer_type",
            "computer_key",
        ] {
            assert!(crate::computer::is_computer_tool(tool), "{tool}");
            assert!(crate::computer::is_computer_mutating(tool), "{tool}");
            assert!(!tool_is_read_only(tool), "{tool}");
            assert!(is_edit_tool(tool), "{tool}");
        }
    }

    #[test]
    fn computer_plan_mode_denies_both_tools() {
        let (dir, ctx) = browser_ctx();
        let p = browser_perms(PermissionMode::Plan, &[], &[], &[]);
        for tool in ["computer_screenshot", "computer_windows"] {
            let d = p.check(tool, &browser_input(tool), true, &ctx);
            assert!(is_deny(&d), "{tool}: expected Deny, got {d:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn computer_ask_all_asks_both_tools() {
        let (dir, ctx) = browser_ctx();
        let p = browser_perms(PermissionMode::AskAll, &[], &[], &[]);
        for tool in ["computer_screenshot", "computer_windows"] {
            let d = p.check(tool, &browser_input(tool), true, &ctx);
            assert!(is_ask(&d), "{tool}: expected Ask, got {d:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn computer_read_only_tools_allow_in_default() {
        let (dir, ctx) = browser_ctx();
        let p = browser_perms(PermissionMode::Default, &[], &[], &[]);
        for tool in ["computer_screenshot", "computer_windows"] {
            let d = p.check(tool, &browser_input(tool), true, &ctx);
            assert!(is_allow(&d), "{tool}: expected Allow, got {d:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Computer-use (stage 2 Phase 2): input tools always ask.
    fn computer_input(tool: &str) -> Value {
        match tool {
            "computer_move" => serde_json::json!({"x": 10, "y": 20}),
            "computer_click" => serde_json::json!({"x": 10, "y": 20}),
            "computer_scroll" => serde_json::json!({"x": 10, "y": 20, "delta_y": 3}),
            "computer_type" => serde_json::json!({"text": "hello"}),
            "computer_key" => serde_json::json!({"key": "ctrl+c"}),
            _ => serde_json::json!({}),
        }
    }

    const COMPUTER_INPUT_TOOLS: [&str; 5] = [
        "computer_move",
        "computer_click",
        "computer_scroll",
        "computer_type",
        "computer_key",
    ];

    #[test]
    fn computer_input_tools_ask_in_default() {
        let (dir, ctx) = browser_ctx();
        let p = browser_perms(PermissionMode::Default, &[], &[], &[]);
        for tool in COMPUTER_INPUT_TOOLS {
            let d = p.check(tool, &computer_input(tool), false, &ctx);
            assert!(is_ask(&d), "{tool}: expected Ask, got {d:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn computer_input_tools_ask_in_bypass() {
        let (dir, ctx) = browser_ctx();
        crate::computer::seed_focused_window_for_test(
            "perm-session",
            crate::computer::WindowInfo {
                id: 11,
                title: "Terminal".to_string(),
                app: "gnome-terminal".to_string(),
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                focused: true,
            },
        );

        let p = browser_perms(PermissionMode::BypassPermissions, &[], &[], &[]);
        for tool in COMPUTER_INPUT_TOOLS {
            let (d, info) = p.gate_decision(tool, &computer_input(tool), false, &ctx);
            assert!(is_ask(&d), "{tool}: expected Ask, got {d:?}");
            assert_eq!(info.reason_code, "computer.mutating", "{tool}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn computer_input_tools_deny_in_plan() {
        let (dir, ctx) = browser_ctx();
        let p = browser_perms(PermissionMode::Plan, &[], &[], &[]);
        for tool in COMPUTER_INPUT_TOOLS {
            let (d, info) = p.gate_decision(tool, &computer_input(tool), false, &ctx);
            assert!(is_deny(&d), "{tool}: expected Deny, got {d:?}");
            assert_eq!(info.reason_code, "mode.plan.computer", "{tool}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn computer_input_tools_ask_in_accept_edits() {
        let (dir, ctx) = browser_ctx();
        let p = browser_perms(PermissionMode::AcceptEdits, &[], &[], &[]);
        for tool in COMPUTER_INPUT_TOOLS {
            let d = p.check(tool, &computer_input(tool), false, &ctx);
            assert!(is_ask(&d), "{tool}: expected Ask, got {d:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn computer_input_allow_rule_allows_plain_click_in_default() {
        let (dir, ctx) = browser_ctx();
        crate::computer::seed_focused_window_for_test(
            "perm-session",
            crate::computer::WindowInfo {
                id: 11,
                title: "Terminal".to_string(),
                app: "gnome-terminal".to_string(),
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                focused: true,
            },
        );

        let p = browser_perms(PermissionMode::Default, &["ComputerClick"], &[], &[]);
        let d = p.check(
            "computer_click",
            &computer_input("computer_click"),
            false,
            &ctx,
        );
        assert!(
            is_allow(&d),
            "plain click with allow rule: expected Allow, got {d:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn computer_input_dontask_denies_despite_allow_rule() {
        let (dir, ctx) = browser_ctx();
        crate::computer::seed_focused_window_for_test(
            "perm-session",
            crate::computer::WindowInfo {
                id: 11,
                title: "Terminal".to_string(),
                app: "gnome-terminal".to_string(),
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                focused: true,
            },
        );

        let p = browser_perms(PermissionMode::DontAsk, &["ComputerClick"], &[], &[]);
        let d = p.check(
            "computer_click",
            &computer_input("computer_click"),
            false,
            &ctx,
        );
        assert!(
            is_deny(&d),
            "dontAsk click with allow rule: expected Deny, got {d:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn computer_password_target_asks_in_dontask() {
        // Mirrors the browser login carve-out: a password target
        // needs its own approval in every mode, so the gate
        // returns Ask directly even in DontAsk (plain calls deny
        // there; see computer_input_dontask_denies_despite_allow_rule).
        let dir = tmpdir("computer-password-dontask");
        let ctx = ToolContext::new(dir.clone(), "computer-password-dontask-test");
        crate::computer::seed_focused_window_for_test(
            "computer-password-dontask-test",
            crate::computer::WindowInfo {
                id: 7,
                title: "Sign in".to_string(),
                app: "browser".to_string(),
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                focused: true,
            },
        );
        let p = browser_perms(PermissionMode::DontAsk, &[], &[], &[]);
        let (d, info) = p.gate_decision(
            "computer_type",
            &computer_input("computer_type"),
            false,
            &ctx,
        );
        assert!(
            is_ask(&d),
            "dontAsk password target: expected Ask, got {d:?}"
        );
        assert_eq!(info.reason_code, "computer.password");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn computer_unclassified_window_asks_despite_allow_rule() {
        // M2: an empty (unreadable) title blinds classification,
        // so the target asks for its own approval even with an
        // allow rule, like a password target.
        let dir = tmpdir("computer-unclassified-gate");
        let ctx = ToolContext::new(dir.clone(), "computer-unclassified-test");
        crate::computer::seed_focused_window_for_test(
            "computer-unclassified-test",
            crate::computer::WindowInfo {
                id: 31,
                title: String::new(),
                app: "xmessage".to_string(),
                x: 0,
                y: 0,
                width: 400,
                height: 200,
                focused: true,
            },
        );
        let p = browser_perms(PermissionMode::Default, &["ComputerType"], &[], &[]);
        let (d, info) = p.gate_decision(
            "computer_type",
            &computer_input("computer_type"),
            false,
            &ctx,
        );
        assert!(is_ask(&d), "unclassified target: expected Ask, got {d:?}");
        assert_eq!(info.reason_code, "computer.unclassified");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn computer_no_focused_window_asks_despite_allow_rule() {
        // M1: with no focused window known, the target is
        // unclassified and asks; an allow rule must not pass it.
        let dir = tmpdir("computer-nofocus-gate");
        let ctx = ToolContext::new(dir.clone(), "computer-nofocus-test");
        let p = browser_perms(PermissionMode::Default, &["ComputerClick"], &[], &[]);
        let (d, info) = p.gate_decision(
            "computer_click",
            &computer_input("computer_click"),
            false,
            &ctx,
        );
        assert!(is_ask(&d), "no-focus target: expected Ask, got {d:?}");
        assert_eq!(info.reason_code, "computer.unclassified");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn computer_destructive_chord_asks_as_destructive() {
        // M4: alt+f4 closes the window by itself, so it needs
        // the destructive-action approval even in a plain window.
        let dir = tmpdir("computer-chord-gate");
        let ctx = ToolContext::new(dir.clone(), "computer-chord-test");
        crate::computer::seed_focused_window_for_test(
            "computer-chord-test",
            crate::computer::WindowInfo {
                id: 41,
                title: "Terminal".to_string(),
                app: "gnome-terminal".to_string(),
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                focused: true,
            },
        );
        let p = browser_perms(PermissionMode::Default, &["ComputerKey"], &[], &[]);
        let (d, info) = p.gate_decision(
            "computer_key",
            &serde_json::json!({"key": "alt+f4"}),
            false,
            &ctx,
        );
        assert!(is_ask(&d), "alt+f4: expected Ask, got {d:?}");
        assert_eq!(info.reason_code, "computer.destructive");
        // A plain chord in the same window is not destructive.
        let (d2, info2) = p.gate_decision(
            "computer_key",
            &serde_json::json!({"key": "ctrl+c"}),
            false,
            &ctx,
        );
        assert_ne!(info2.reason_code, "computer.destructive", "ctrl+c: {d2:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn computer_deny_rule_blocks_type() {
        let (dir, ctx) = browser_ctx();
        let p = browser_perms(PermissionMode::Default, &[], &[], &["ComputerType"]);
        let d = p.check(
            "computer_type",
            &computer_input("computer_type"),
            false,
            &ctx,
        );
        assert!(
            is_deny(&d),
            "type with deny ComputerType: expected Deny, got {d:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn computer_password_target_asks_despite_allow_rule() {
        let dir = tmpdir("computer-password-gate");
        let ctx = ToolContext::new(dir.clone(), "computer-password-test");
        crate::computer::seed_focused_window_for_test(
            "computer-password-test",
            crate::computer::WindowInfo {
                id: 7,
                title: "Sign in".to_string(),
                app: "browser".to_string(),
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                focused: true,
            },
        );
        // Even with an explicit allow rule, a password target asks
        // for its own approval, in Default and in Bypass alike.
        for mode in [PermissionMode::Default, PermissionMode::BypassPermissions] {
            let p = browser_perms(mode, &["ComputerType"], &[], &[]);
            let (d, info) = p.gate_decision(
                "computer_type",
                &computer_input("computer_type"),
                false,
                &ctx,
            );
            assert!(is_ask(&d), "{mode:?}: expected Ask, got {d:?}");
            assert_eq!(info.reason_code, "computer.password", "{mode:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn computer_destructive_target_asks_despite_allow_rule() {
        let dir = tmpdir("computer-destructive-gate");
        let ctx = ToolContext::new(dir.clone(), "computer-destructive-test");
        crate::computer::seed_focused_window_for_test(
            "computer-destructive-test",
            crate::computer::WindowInfo {
                id: 9,
                title: "Delete account".to_string(),
                app: "Settings".to_string(),
                x: 0,
                y: 0,
                width: 400,
                height: 300,
                focused: true,
            },
        );
        let p = browser_perms(PermissionMode::Default, &["ComputerClick"], &[], &[]);
        let (d, info) = p.gate_decision(
            "computer_click",
            &computer_input("computer_click"),
            false,
            &ctx,
        );
        assert!(is_ask(&d), "destructive click: expected Ask, got {d:?}");
        assert_eq!(info.reason_code, "computer.destructive");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rule_computer_name_matching_needs_same_tool() {
        let cwd = PathBuf::from("/tmp/work");
        // A rule naming computer_click must not match computer_type.
        assert!(!rule_matches(
            "ComputerClick",
            "computer_type",
            &json!({}),
            &cwd
        ));
        // ... and must not match a browser tool.
        assert!(!rule_matches(
            "ComputerClick",
            "browser_click",
            &json!({}),
            &cwd
        ));
        // Positive controls: both spellings match the same tool.
        assert!(rule_matches(
            "ComputerClick",
            "computer_click",
            &json!({}),
            &cwd
        ));
        assert!(rule_matches(
            "computer_click",
            "computer_click",
            &json!({}),
            &cwd
        ));
    }

    #[test]
    fn computer_permission_audit_line_is_exact() {
        assert_eq!(
            computer_permission_audit_line(
                "computer_click",
                "unknown",
                &PermissionDecision::Ask,
                "default",
                "computer.mutating"
            ),
            "computer permission: tool=computer_click window=unknown decision=ask mode=default reason=computer.mutating"
        );
        assert_eq!(
            computer_permission_audit_line(
                "computer_screenshot",
                "\"Terminal\" (gnome-terminal)",
                &PermissionDecision::Allow,
                "bypassPermissions",
                "rule:ComputerScreenshot"
            ),
            "computer permission: tool=computer_screenshot window=\"Terminal\" (gnome-terminal) decision=allow mode=bypassPermissions reason=rule:ComputerScreenshot"
        );
        assert_eq!(
            computer_permission_audit_line(
                "computer_type",
                "unknown",
                &PermissionDecision::Deny("no".to_string()),
                "plan",
                "mode.plan.computer"
            ),
            "computer permission: tool=computer_type window=unknown decision=deny mode=plan reason=mode.plan.computer"
        );
    }

    #[test]
    fn computer_suggested_rules() {
        assert_eq!(
            suggested_rule("computer_move", &serde_json::json!({})),
            Some("ComputerMove".to_string())
        );
        assert_eq!(
            suggested_rule("computer_click", &serde_json::json!({})),
            Some("ComputerClick".to_string())
        );
        assert_eq!(
            suggested_rule("computer_scroll", &serde_json::json!({})),
            Some("ComputerScroll".to_string())
        );
        assert_eq!(
            suggested_rule("computer_type", &serde_json::json!({})),
            Some("ComputerType".to_string())
        );
        assert_eq!(
            suggested_rule("computer_key", &serde_json::json!({})),
            Some("ComputerKey".to_string())
        );
    }

    // Computer-use (stage 2 Phase 3): window/app tools ask in
    // every mode, and no allow rule auto-allows them.
    fn phase3_windows() -> Vec<crate::computer::WindowInfo> {
        vec![
            crate::computer::WindowInfo {
                id: 11,
                title: "Terminal".to_string(),
                app: "gnome-terminal".to_string(),
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                focused: true,
            },
            crate::computer::WindowInfo {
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

    fn phase3_input(tool: &str) -> Value {
        match tool {
            "computer_launch" => serde_json::json!({"app": "xcalc"}),
            "computer_focus" => serde_json::json!({"window_id": 22}),
            "computer_close" => serde_json::json!({"window_id": 22}),
            _ => serde_json::json!({}),
        }
    }

    const COMPUTER_WINDOW_TOOLS: [&str; 3] =
        ["computer_launch", "computer_focus", "computer_close"];

    #[test]
    fn computer_window_tools_classification() {
        for tool in COMPUTER_WINDOW_TOOLS {
            assert!(crate::computer::is_computer_tool(tool), "{tool}");
            assert!(crate::computer::is_computer_mutating(tool), "{tool}");
            assert!(crate::computer::is_computer_window_tool(tool), "{tool}");
            assert!(!tool_is_read_only(tool), "{tool}");
            assert!(is_edit_tool(tool), "{tool}");
        }
    }

    #[test]
    fn computer_window_tools_deny_in_plan() {
        let (dir, ctx) = browser_ctx();
        crate::computer::seed_windows_for_test("perm-session", phase3_windows());
        let p = browser_perms(PermissionMode::Plan, &[], &[], &[]);
        for tool in COMPUTER_WINDOW_TOOLS {
            let (d, info) = p.gate_decision(tool, &phase3_input(tool), false, &ctx);
            assert!(is_deny(&d), "{tool}: expected Deny, got {d:?}");
            assert_eq!(info.reason_code, "mode.plan.computer", "{tool}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn computer_window_tools_ask_in_every_mode() {
        let (dir, ctx) = browser_ctx();
        crate::computer::seed_windows_for_test("perm-session", phase3_windows());
        crate::computer::seed_unsaved_state_for_test(
            "perm-session",
            22,
            crate::computer::UnsavedState::Clean,
        );
        for mode in [
            PermissionMode::Default,
            PermissionMode::AcceptEdits,
            PermissionMode::AskAll,
            PermissionMode::BypassPermissions,
            PermissionMode::DontAsk,
        ] {
            let p = browser_perms(mode, &[], &[], &[]);
            for tool in COMPUTER_WINDOW_TOOLS {
                let (d, info) = p.gate_decision(tool, &phase3_input(tool), false, &ctx);
                assert!(is_ask(&d), "{mode:?} {tool}: expected Ask, got {d:?}");
                assert_eq!(info.reason_code, "computer.mutating", "{mode:?} {tool}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn computer_window_tools_allow_rule_never_auto_allows() {
        // Stricter than the Phase 2 plain-click case: an
        // explicit allow rule for the window tools still asks,
        // in Default and Bypass alike.
        let (dir, ctx) = browser_ctx();
        crate::computer::seed_windows_for_test("perm-session", phase3_windows());
        crate::computer::seed_unsaved_state_for_test(
            "perm-session",
            22,
            crate::computer::UnsavedState::Clean,
        );
        for mode in [PermissionMode::Default, PermissionMode::BypassPermissions] {
            let p = browser_perms(
                mode,
                &["ComputerLaunch", "ComputerFocus", "ComputerClose"],
                &[],
                &[],
            );
            for tool in COMPUTER_WINDOW_TOOLS {
                let (d, info) = p.gate_decision(tool, &phase3_input(tool), false, &ctx);
                assert!(is_ask(&d), "{mode:?} {tool}: expected Ask, got {d:?}");
                assert_eq!(info.reason_code, "computer.mutating", "{mode:?} {tool}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn computer_close_unsaved_asks_separately_despite_allow_rule() {
        let dir = tmpdir("computer-close-unsaved-gate");
        let ctx = ToolContext::new(dir.clone(), "computer-close-unsaved-test");
        crate::computer::seed_windows_for_test("computer-close-unsaved-test", phase3_windows());
        // Unknown (nothing seeded): close asks for the
        // unsaved-changes approval specifically.
        let p = browser_perms(PermissionMode::Default, &["ComputerClose"], &[], &[]);
        let (d, info) = p.gate_decision(
            "computer_close",
            &phase3_input("computer_close"),
            false,
            &ctx,
        );
        assert!(is_ask(&d), "unknown unsaved: expected Ask, got {d:?}");
        assert_eq!(info.reason_code, "computer.unsaved");
        // Dirty: same separate approval.
        crate::computer::seed_unsaved_state_for_test(
            "computer-close-unsaved-test",
            22,
            crate::computer::UnsavedState::Dirty,
        );
        let (d, info) = p.gate_decision(
            "computer_close",
            &phase3_input("computer_close"),
            false,
            &ctx,
        );
        assert!(is_ask(&d), "dirty: expected Ask, got {d:?}");
        assert_eq!(info.reason_code, "computer.unsaved");
        // Clean: still asks (window tools never auto-allow),
        // but as the plain mutating ask, not the unsaved one.
        crate::computer::seed_unsaved_state_for_test(
            "computer-close-unsaved-test",
            22,
            crate::computer::UnsavedState::Clean,
        );
        let (d, info) = p.gate_decision(
            "computer_close",
            &phase3_input("computer_close"),
            false,
            &ctx,
        );
        assert!(is_ask(&d), "clean: expected Ask, got {d:?}");
        assert_eq!(info.reason_code, "computer.mutating");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn computer_focus_password_target_asks_separately() {
        let dir = tmpdir("computer-focus-password-gate");
        let ctx = ToolContext::new(dir.clone(), "computer-focus-password-test");
        let mut wins = phase3_windows();
        wins[1].title = "Sign in".to_string();
        crate::computer::seed_windows_for_test("computer-focus-password-test", wins);
        let p = browser_perms(PermissionMode::Default, &["ComputerFocus"], &[], &[]);
        let (d, info) = p.gate_decision(
            "computer_focus",
            &phase3_input("computer_focus"),
            false,
            &ctx,
        );
        assert!(is_ask(&d), "password focus: expected Ask, got {d:?}");
        assert_eq!(info.reason_code, "computer.password");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn computer_launch_destructive_app_asks_separately() {
        let (dir, ctx) = browser_ctx();
        let p = browser_perms(PermissionMode::Default, &["ComputerLaunch"], &[], &[]);
        let (d, info) = p.gate_decision(
            "computer_launch",
            &serde_json::json!({"app": "disk-format-tool"}),
            false,
            &ctx,
        );
        assert!(is_ask(&d), "destructive launch: expected Ask, got {d:?}");
        assert_eq!(info.reason_code, "computer.destructive");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn computer_window_tools_deny_rule_blocks() {
        let (dir, ctx) = browser_ctx();
        crate::computer::seed_windows_for_test("perm-session", phase3_windows());
        let p = browser_perms(PermissionMode::Default, &[], &[], &["ComputerClose"]);
        let d = p.check(
            "computer_close",
            &phase3_input("computer_close"),
            false,
            &ctx,
        );
        assert!(is_deny(&d), "deny ComputerClose: expected Deny, got {d:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn computer_window_tools_suggested_rules() {
        assert_eq!(
            suggested_rule("computer_launch", &serde_json::json!({})),
            Some("ComputerLaunch".to_string())
        );
        assert_eq!(
            suggested_rule("computer_focus", &serde_json::json!({})),
            Some("ComputerFocus".to_string())
        );
        assert_eq!(
            suggested_rule("computer_close", &serde_json::json!({})),
            Some("ComputerClose".to_string())
        );
        // Rule spelling matches only the same tool.
        let cwd = PathBuf::from("/tmp/work");
        assert!(rule_matches(
            "ComputerLaunch",
            "computer_launch",
            &json!({}),
            &cwd
        ));
        assert!(!rule_matches(
            "ComputerLaunch",
            "computer_focus",
            &json!({}),
            &cwd
        ));
        assert!(!rule_matches(
            "ComputerClose",
            "computer_click",
            &json!({}),
            &cwd
        ));
    }

    #[test]
    fn browser_accept_edits_does_not_auto_allow_click_type() {
        let (dir, ctx) = browser_ctx();
        let p = browser_perms(PermissionMode::AcceptEdits, &[], &[], &[]);
        for tool in ["browser_click", "browser_type"] {
            let d = p.check(tool, &browser_input(tool), false, &ctx);
            assert!(is_ask(&d), "{tool}: expected Ask, got {d:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browser_bypass_never_auto_allows_click_type() {
        let (dir, ctx) = browser_ctx();
        let p = browser_perms(PermissionMode::BypassPermissions, &[], &[], &[]);
        for tool in ["browser_click", "browser_type"] {
            let d = p.check(tool, &browser_input(tool), false, &ctx);
            assert!(is_ask(&d), "{tool}: expected Ask, got {d:?}");
        }
        // Read-only browser tools follow the general gate in Bypass.
        let d = p.check(
            "browser_navigate",
            &browser_input("browser_navigate"),
            true,
            &ctx,
        );
        assert!(is_allow(&d), "navigate: expected Allow, got {d:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browser_submit_always_asks_despite_allow_rule() {
        let (dir, ctx) = browser_ctx();
        let p = browser_perms(
            PermissionMode::Default,
            &["BrowserType", "BrowserClick"],
            &[],
            &[],
        );
        let d = p.check(
            "browser_type",
            &serde_json::json!({"selector": "#q", "text": "x", "submit": true}),
            false,
            &ctx,
        );
        assert!(is_ask(&d), "submit type: expected Ask, got {d:?}");
        let d = p.check(
            "browser_click",
            &serde_json::json!({"selector": "button[type=submit]"}),
            false,
            &ctx,
        );
        assert!(is_ask(&d), "submit click: expected Ask, got {d:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browser_login_always_asks_and_browser_login_deny_blocks() {
        let (dir, ctx) = browser_ctx();
        let login = serde_json::json!({"selector": "#password", "text": "s3cret"});
        // Even with an explicit allow rule, a login call asks.
        let p = browser_perms(PermissionMode::Default, &["BrowserType"], &[], &[]);
        let d = p.check("browser_type", &login, false, &ctx);
        assert!(is_ask(&d), "login type: expected Ask, got {d:?}");
        // In BypassPermissions, a login call still asks.
        let pb = browser_perms(
            PermissionMode::BypassPermissions,
            &["BrowserType"],
            &[],
            &[],
        );
        let d = pb.check("browser_type", &login, false, &ctx);
        assert!(is_ask(&d), "login type in Bypass: expected Ask, got {d:?}");
        // And a BrowserLogin deny rule blocks it outright.
        let pd = browser_perms(PermissionMode::Default, &[], &[], &["BrowserLogin"]);
        let d = pd.check("browser_type", &login, false, &ctx);
        assert!(
            is_deny(&d),
            "login type with deny BrowserLogin: expected Deny, got {d:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browser_allow_rule_allows_plain_click_in_default() {
        let (dir, ctx) = browser_ctx();
        let p = browser_perms(PermissionMode::Default, &["BrowserClick"], &[], &[]);
        let d = p.check(
            "browser_click",
            &browser_input("browser_click"),
            false,
            &ctx,
        );
        assert!(
            is_allow(&d),
            "plain click with allow rule: expected Allow, got {d:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browser_deny_rule_by_host() {
        let (dir, ctx) = browser_ctx();
        let p = browser_perms(
            PermissionMode::Default,
            &[],
            &[],
            &["browser_navigate(domain:example.com)"],
        );
        let d = p.check(
            "browser_navigate",
            &serde_json::json!({"url": "https://example.com/page"}),
            true,
            &ctx,
        );
        assert!(
            is_deny(&d),
            "navigate to example.com: expected Deny, got {d:?}"
        );
        let d = p.check(
            "browser_navigate",
            &serde_json::json!({"url": "https://other.test/"}),
            true,
            &ctx,
        );
        assert!(
            is_allow(&d),
            "navigate to other.test: expected Allow, got {d:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browser_destructive_click_always_asks() {
        let (dir, ctx) = browser_ctx();
        let p = browser_perms(PermissionMode::Default, &["BrowserClick"], &[], &[]);
        let d = p.check(
            "browser_click",
            &serde_json::json!({"selector": "#delete-account"}),
            false,
            &ctx,
        );
        assert!(is_ask(&d), "destructive click: expected Ask, got {d:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browser_suggested_rule() {
        assert_eq!(
            suggested_rule(
                "browser_type",
                &serde_json::json!({"selector": "#password"})
            ),
            Some("BrowserLogin".to_string())
        );
        assert_eq!(
            suggested_rule(
                "browser_navigate",
                &serde_json::json!({"url": "https://example.com/page"})
            ),
            Some("browser_navigate(domain:example.com)".to_string())
        );
    }

    // ==================== PR #580 mutant kills ====================

    #[test]
    fn rule_browser_name_matching_needs_same_tool() {
        let cwd = PathBuf::from("/tmp/work");
        // A rule naming browser_click must not match browser_navigate.
        assert!(!rule_matches(
            "BrowserClick",
            "browser_navigate",
            &json!({}),
            &cwd
        ));
        // ... and BrowserLogin must not match a read-only browser tool.
        assert!(!rule_matches(
            "BrowserLogin",
            "browser_navigate",
            &json!({}),
            &cwd
        ));
        // Positive control: the same tool matches (BrowserClick spelling).
        assert!(rule_matches(
            "BrowserClick",
            "browser_click",
            &json!({}),
            &cwd
        ));
    }

    #[test]
    fn browser_login_call_needs_a_mutating_login_call() {
        // Read-only browser tools are never login calls.
        assert!(!browser_login_call("browser_navigate", &json!({})));
        assert!(!browser_login_call("browser_content", &json!({})));
        // A mutating call on a password selector is a login call.
        assert!(browser_login_call(
            "browser_click",
            &json!({"selector": "#password"})
        ));
        assert!(browser_login_call(
            "browser_type",
            &json!({"selector": "#password"})
        ));
        // ... but the same tools on a plain selector are not.
        assert!(!browser_login_call(
            "browser_click",
            &json!({"selector": "#ok"})
        ));
    }

    #[test]
    fn accept_edits_does_not_allow_unlisted_tools_with_paths() {
        let dir = tmpdir("accept-edits-2");
        let ctx = ctx_for(&dir);
        let p = perms(PermissionMode::AcceptEdits, &[], &[], &[], None);
        // A tool that is neither an edit tool nor a browser tool must still ask,
        // even when its file path is inside the workdir.
        let d = p.evaluate(
            "mcp__files__write",
            &json!({"file_path": "x.txt"}),
            false,
            &ctx,
        );
        assert!(
            is_ask(&d),
            "AcceptEdits must ask for unlisted tools, got {d:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browser_suggested_rule_prefers_the_host_scoped_rule() {
        // With a known host, click/type suggest the host-scoped rule.
        crate::browser::update_cached_page(
            "suggest-key",
            "https://example.com/page".to_string(),
            false,
        );
        assert_eq!(
            suggested_rule("browser_click", &json!({"selector": "#ok"})),
            Some("browser_click(domain:example.com)".to_string())
        );
        assert_eq!(
            suggested_rule("browser_type", &json!({"selector": "#ok"})),
            Some("browser_type(domain:example.com)".to_string())
        );
    }
}
