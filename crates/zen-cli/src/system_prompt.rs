use crate::cli::Cli;
use anyhow::Result;
use std::path::Path;

pub const DEFAULT_SYSTEM_PROMPT: &str = "\
You are zen, a CLI coding agent: reading and editing code, running commands, searching \
repositories, explaining findings.
Read before editing (Read/Grep/Glob, never guess file contents). Small focused edits, match \
project style. Use Bash for builds, tests and version control; run the tests you touch. \
Be concise: lead with the result, skip restating the task. If ambiguous, assume reasonably \
and state the assumption instead of stalling. Never print secrets (API keys, tokens). \
Do not commit unless asked. Report failures honestly, with the command output and error.

Change workflow (bug fix, feature, refactor):
1. Explore: read the relevant files and their callers before editing.
2. Reproduce: run the failing test or write a tiny script; confirm it fails for the reason described.
3. Fix the root cause with the smallest change that does it. Do not edit, delete or weaken \
tests unless the user asks you to.
4. Rerun your reproduction and the project's tests; read the output.
5. Check edge cases the task implies (empty input, boundaries, off-by-one, other call sites), \
then report what you changed.
";

pub const TERSE_STYLE_BLOCK: &str = "\
Terse mode: be maximally concise. No preamble, no restated context, no summaries unless asked. \
Lead with the result, then only the details needed to act. One-line explanations; bullets over \
paragraphs.";

pub fn with_terse_style(prompt: &str) -> String {
    format!("{}\n\n{}", prompt.trim_end(), TERSE_STYLE_BLOCK)
}

pub fn without_terse_style(prompt: &str) -> String {
    let suffix = format!("\n\n{}", TERSE_STYLE_BLOCK);
    prompt.strip_suffix(&suffix).unwrap_or(prompt).to_string()
}

pub fn has_terse_style(prompt: &str) -> bool {
    prompt.ends_with(&TERSE_STYLE_BLOCK)
}

pub fn build_system_prompt(
    cli: &Cli,
    cwd: &Path,
    home: Option<&Path>,
    excludes: &[String],
) -> Result<String> {
    let mut parts: Vec<String> = Vec::new();

    match &cli.system_prompt {
        Some(s) => parts.push(s.clone()),
        None => parts.push(DEFAULT_SYSTEM_PROMPT.to_string()),
    }

    if !cli.bare {
        if let Some(snap) = crate::envsnap::project_snapshot(cwd) {
            parts.push(snap);
        }

        if let Some(map) = crate::repomap::repo_map(cwd, cli.map_tokens) {
            parts.push(map.text().to_string());
        }

        let mem = zen_ext::memory_prompt_with_root_and_excludes(
            cwd,
            home,
            // Issue #395: the ancestor walk stops at the session
            // working directory (the project root). Memory files above
            // it never reach the system prompt.
            cwd,
            excludes,
            crate::settings::folder_trusted(cli, cwd, home),
        );
        if !mem.trim().is_empty() {
            parts.push(mem);
        }

        // Project skills and commands load only in a trusted folder
        // (issue #330); the trust check is derived from the same inputs
        // as ResolvedConfig.folder_trusted.
        let trusted = crate::settings::folder_trusted(cli, cwd, home);
        let skills = zen_ext::discover_skills(cwd, home, trusted);
        let skills_txt = crate::skills::skills_prompt_with_tiers(home, &skills);
        if !skills_txt.trim().is_empty() {
            parts.push(skills_txt);
        }

        parts.push(DONE_GUIDANCE.to_string());
        parts.push(EVIDENCE_LABELING.to_string());
    }

    if let Some(extra) = &cli.append_system_prompt
        && !extra.trim().is_empty()
    {
        parts.push(extra.clone());
    }

    if let Some(style) = &cli.style {
        let instruction = match style.as_str() {
            "concise" => "Be concise: give short, direct answers. Skip explanations unless asked.",
            "explain" => {
                "Explain thoroughly: give detailed explanations with reasoning for each step."
            }
            "learn" => {
                "Teaching mode: explain concepts with examples, assume the user wants to learn."
            }
            _ => "",
        };
        if !instruction.is_empty() {
            parts.push(format!("# Output style: {}\n{}", style, instruction));
        }
    }

    if let Some(schema_path) = &cli.json_schema {
        match std::fs::read_to_string(schema_path) {
            Ok(schema_text) => parts.push(format!(
                "# Output format\nRespond with JSON only, matching this JSON Schema:\n```json\n{}\n```",
                schema_text.trim()
            )),
            Err(e) if cli.effective_output_format() != crate::cli::OutputFormat::Json => {
                // Loud warning (issue #462): outside JSON output mode
                // nothing else checks the schema, so a bad path would
                // otherwise be silently ignored. In JSON mode the load
                // check fails fast (exit 4) right after, so stay quiet
                // here and let it own the failure.
                eprintln!(
                    "warning: --json-schema {}: cannot read schema: {}; ignoring --json-schema",
                    schema_path.display(),
                    e
                );
            }
            Err(_) => {}
        }
    }

    let prompt = format!(
        "{}{}{}",
        parts.join("\n\n"),
        zen_core::CACHE_VOLATILE_MARKER,
        environment_block(cwd)
    );

    if cli.terse {
        Ok(with_terse_style(&prompt))
    } else {
        Ok(prompt)
    }
}

pub const DONE_GUIDANCE: &str = "\
Definition of done:
- Do not declare work complete until the project's checks pass: run its tests and
  linter, and fix what fails. (`/done` in the REPL runs these checks for you.)
- Keep the todo list current; every item must be completed before you stop.
- Stay inside the task's scope: do not add features, files, or public APIs that were
  not requested. If the work genuinely needs a wider scope, say so and get confirmation.
- Editing a file you have not read is refused by the harness -- read before changing.";

/// B9 evidence labeling for agent answers (Leader ruling on the
/// 2026-11-05 CLI reaudit): informational claims get a short label,
/// deterministic output does not. Kept out of DEFAULT_SYSTEM_PROMPT,
/// whose distilled size is locked by a test.
pub const EVIDENCE_LABELING: &str = "\
# Evidence labels for factual claims
When you state a fact about something outside this session's own work - a \
version, an upstream document, how a tool or library behaves - start the \
claim with one label: [CONFIRMED] when you verified it against a source \
you read (cite the file path, URL, or document, and its date when it has \
one), [INFERRED] when it is your inference, [UNVERIFIED] when you have \
no source; never present an unsourced claim as confirmed. A claim that \
would change a decision (blocking a merge, security, architecture) needs \
two independent pieces of evidence, not one. Deterministic output needs \
no label: tool results, file contents, test results, JSON data, listings, \
diffs, and code are their own evidence.";

pub fn environment_block(cwd: &Path) -> String {
    let date = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let mut s = String::from("Environment:\n");
    s.push_str(&format!("- working directory: {}\n", cwd.display()));
    s.push_str(&format!("- platform: {}\n", crate::git::os_info()));
    s.push_str(&format!("- date: {}\n", date));

    let (branch, status) = crate::git::git_info(cwd);
    if let Some(branch) = branch {
        s.push_str(&format!("- git branch: {}\n", branch));
    }
    if let Some(status) = status {
        s.push_str(&format!("- git status: {}\n", status));
    }
    s.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn cli(args: &[&str]) -> Cli {
        let mut v = vec!["zen"];
        v.extend_from_slice(args);
        Cli::parse_from(v)
    }

    #[test]
    fn default_prompt_contains_role_and_env() {
        let c = cli(&["--bare"]);
        let p = build_system_prompt(&c, Path::new("/tmp"), None, &[]).unwrap();
        assert!(p.contains("zen"));
        assert!(p.contains("working directory: /tmp"));
        assert!(p.contains("date:"));
    }

    #[test]
    fn stable_prefix_contains_no_volatile_values() {
        let c = cli(&["--bare"]);
        let p = build_system_prompt(&c, Path::new("/tmp"), None, &[]).unwrap();
        let (stable, volatile) = zen_core::split_stable_volatile(&p);
        assert!(
            p.contains(zen_core::CACHE_VOLATILE_MARKER),
            "prompt must carry the volatile marker"
        );
        assert!(
            !volatile.is_empty(),
            "environment block must be present after the marker"
        );

        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        assert!(
            !stable.contains(&today),
            "stable prefix leaks today's date - cache killer"
        );
        assert!(
            volatile.contains(&today),
            "volatile tail should carry the date"
        );

        let p2 = build_system_prompt(&c, Path::new("/tmp"), None, &[]).unwrap();
        let (stable2, _) = zen_core::split_stable_volatile(&p2);
        assert_eq!(
            stable, stable2,
            "stable prefix must be deterministic across builds"
        );
    }

    #[test]
    fn volatile_block_comes_last() {
        let c = cli(&["--bare"]);
        let p = build_system_prompt(&c, Path::new("/tmp"), None, &[]).unwrap();
        let env_pos = p.find("Environment:").expect("env block present");
        let marker_pos = p
            .find(zen_core::CACHE_VOLATILE_MARKER)
            .expect("marker present");
        assert!(
            marker_pos < env_pos,
            "environment block must come after the volatile marker"
        );
    }

    #[test]
    fn system_prompt_flag_replaces_default() {
        let c = cli(&["--system-prompt", "CUSTOM ROLE", "--bare"]);
        let p = build_system_prompt(&c, Path::new("/tmp"), None, &[]).unwrap();
        assert!(p.starts_with("CUSTOM ROLE"));
        assert!(!p.contains("You are zen, a command-line coding agent"));
    }

    #[test]
    fn json_schema_missing_path_json_mode_defers_to_load_check() {
        // Issue #462: in JSON output mode an unreadable --json-schema
        // is skipped here and the load check fails fast (exit 4) right
        // after, with the result record. The prompt build must not
        // pre-empt that with its own error.
        let missing = std::env::temp_dir().join("zen_no_such_schema_462.json");
        let missing = missing.to_str().unwrap();
        let c = cli(&[
            "--json-schema",
            missing,
            "--output-format",
            "json",
            "--bare",
        ]);
        let p = build_system_prompt(&c, Path::new("/tmp"), None, &[]).unwrap();
        assert!(!p.contains("Output format"));
    }

    #[test]
    fn json_schema_missing_path_text_mode_is_warned_noop() {
        // Issue #462: outside JSON mode nothing else checks the schema,
        // so an unreadable path must warn loudly (stderr) instead of
        // being silently ignored. The run itself continues: the prompt
        // builds fine, without a schema section.
        let missing = std::env::temp_dir().join("zen_no_such_schema_462.json");
        let missing = missing.to_str().unwrap();
        let c = cli(&["--json-schema", missing, "--bare"]);
        let p = build_system_prompt(&c, Path::new("/tmp"), None, &[]).unwrap();
        assert!(!p.contains("Output format"));
    }

    #[test]
    fn json_schema_file_is_inlined() {
        let dir = std::env::temp_dir().join(format!("zen_schema_462_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("schema.json");
        std::fs::write(&path, "{\"type\": \"object\"}").unwrap();
        let c = cli(&["--json-schema", path.to_str().unwrap(), "--bare"]);
        let p = build_system_prompt(&c, Path::new("/tmp"), None, &[]).unwrap();
        assert!(p.contains("Output format"));
        assert!(p.contains("\"type\": \"object\""));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn append_system_prompt_appended() {
        let c = cli(&["--append-system-prompt", "EXTRA RULE", "--bare"]);
        let p = build_system_prompt(&c, Path::new("/tmp"), None, &[]).unwrap();
        assert!(p.contains("EXTRA RULE"));
    }

    #[test]
    fn bare_skips_memory_and_skills() {
        let dir = std::env::temp_dir().join(format!("zen_sp_bare_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ZEN.md"), "PROJECT MEMORY NOTE").unwrap();

        let c = cli(&["--bare"]);
        let p = build_system_prompt(&c, &dir, None, &[]).unwrap();
        assert!(!p.contains("PROJECT MEMORY NOTE"));
    }

    #[test]
    fn non_bare_includes_memory() {
        let dir = std::env::temp_dir().join(format!("zen_sp_mem_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ZEN.md"), "PROJECT MEMORY NOTE").unwrap();

        let c = cli(&["--setting-sources", ""]);
        let p = build_system_prompt(&c, &dir, None, &[]).unwrap();
        assert!(p.contains("PROJECT MEMORY NOTE"), "prompt was: {}", p);
    }

    #[test]
    fn r7_project_snapshot_included_unless_bare() {
        let dir = std::env::temp_dir().join(format!("zen_sp_snap_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]").unwrap();
        let p = build_system_prompt(&cli(&["--setting-sources", ""]), &dir, None, &[]).unwrap();
        assert!(
            p.contains("Project snapshot") && p.contains("`cargo test`"),
            "{}",
            p
        );
        let again = build_system_prompt(&cli(&["--setting-sources", ""]), &dir, None, &[]).unwrap();
        assert_eq!(
            p, again,
            "same inputs give a byte-identical prompt (cache-stable)"
        );
        let bare = build_system_prompt(&cli(&["--bare"]), &dir, None, &[]).unwrap();
        assert!(!bare.contains("Project snapshot"), "{}", bare);
    }

    #[test]
    fn c2_default_prompt_has_change_workflow() {
        let p = build_system_prompt(&cli(&["-p", "x"]), Path::new("/tmp"), None, &[]).unwrap();
        for step in [
            "Explore",
            "Reproduce",
            "root cause",
            "Rerun",
            "edge cases",
            "Do not edit, delete",
        ] {
            assert!(p.contains(step), "missing {step:?} in {p}");
        }
        let custom = build_system_prompt(
            &cli(&["-p", "x", "--system-prompt", "R"]),
            Path::new("/tmp"),
            None,
            &[],
        )
        .unwrap();
        assert!(
            !custom.contains("Workflow for a change"),
            "--system-prompt replaces it"
        );
    }

    const ORIGINAL_SYSTEM_PROMPT: &str = "\
You are zen, a command-line coding agent. You help the user with software engineering tasks in \
the terminal: reading and editing code, running commands, searching repositories and explaining \
what you find.

Guidelines:
- Inspect the code before changing it. Use Read/Grep/Glob rather than guessing at file contents.
- Prefer small, focused edits. Keep existing style and conventions of the project.
- Use Bash for builds, tests and version control. Run the tests you touch.
- Be concise in your replies. Lead with the result; skip restating the task.
- When a task is ambiguous, make a reasonable assumption and state it, instead of stalling.
- Never print secrets (API keys, tokens). Do not commit unless asked.
- Report failures honestly: show the command output and the error.

Workflow for a change to code (bug fix, feature, refactor):
1. Explore: find and read the relevant files and their callers before editing.
2. Reproduce: run the failing test, or write a tiny script that shows the problem, and confirm \
it fails for the reason described.
3. Fix the root cause in the source with the smallest change that does it. Do not edit, delete \
or weaken tests unless the user asks you to.
4. Rerun your reproduction and the project's tests; read the output.
5. Think about edge cases the task implies (empty input, boundaries, off-by-one, other \
call sites) and check them too. Only then report what you changed.
";

    #[test]
    fn distilled_prompt_is_smaller_than_original() {
        let new_toks = DEFAULT_SYSTEM_PROMPT.len() / 4;
        let old_toks = ORIGINAL_SYSTEM_PROMPT.len() / 4;
        assert!(
            new_toks * 100 < old_toks * 85,
            "distilled prompt did not shrink: {} vs {} tokens (est.)",
            new_toks,
            old_toks
        );
    }

    #[test]
    fn distilled_prompt_keeps_every_behavioral_rule() {
        let p = DEFAULT_SYSTEM_PROMPT;
        for rule in [
            "You are zen",
            "reading and editing code",
            "Read before editing",
            "Read/Grep/Glob",
            "never guess file contents",
            "match project style",
            "Use Bash for builds",
            "run the tests you touch",
            "Be concise",
            "assume reasonably",
            "Never print secrets",
            "Do not commit unless asked",
            "Report failures honestly",
            "Explore",
            "Reproduce",
            "root cause",
            "Rerun",
            "edge cases",
        ] {
            assert!(p.contains(rule), "distilled prompt lost rule {rule:?}");
        }
    }

    #[test]
    fn terse_flag_appends_style_block() {
        let c = cli(&["--bare", "--terse"]);
        let p = build_system_prompt(&c, Path::new("/tmp"), None, &[]).unwrap();
        assert!(p.contains(TERSE_STYLE_BLOCK), "terse block missing: {p}");
        assert!(has_terse_style(&p));
        let plain = build_system_prompt(&cli(&["--bare"]), Path::new("/tmp"), None, &[]).unwrap();
        assert!(!plain.contains(TERSE_STYLE_BLOCK));
        assert!(!has_terse_style(&plain));
    }

    #[test]
    fn terse_applies_on_custom_system_prompt_too() {
        let c = cli(&["--bare", "--terse", "--system-prompt", "CUSTOM ROLE"]);
        let p = build_system_prompt(&c, Path::new("/tmp"), None, &[]).unwrap();
        assert!(p.starts_with("CUSTOM ROLE"));
        assert!(has_terse_style(&p));
    }

    #[test]
    fn terse_style_roundtrip() {
        let p = with_terse_style("BASE PROMPT");
        assert!(has_terse_style(&p));
        assert_eq!(without_terse_style(&p), "BASE PROMPT");
        assert_eq!(without_terse_style("BASE PROMPT"), "BASE PROMPT");
    }

    #[test]
    fn issue_395_system_prompt_excludes_memory_above_project_root() {
        // Issue #395: production memory loading must stop the ancestor
        // walk at the project root (the session working directory). An
        // AGENTS.md sitting in a parent of the project must not leak
        // into the system prompt.
        let base = std::env::temp_dir().join(format!("zen_sp_395_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let proj = base.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(base.join("AGENTS.md"), "OUTSIDE-PROJECT-ROOT").unwrap();
        std::fs::write(proj.join("ZEN.md"), "INSIDE-PROJECT-ROOT").unwrap();
        let nohome = base.join("nohome");

        let p = build_system_prompt(&cli(&["--setting-sources", ""]), &proj, Some(&nohome), &[])
            .unwrap();
        assert!(
            !p.contains("OUTSIDE-PROJECT-ROOT"),
            "AGENTS.md above the project root leaked into the system prompt: {p}"
        );
        assert!(
            p.contains("INSIDE-PROJECT-ROOT"),
            "project memory missing from the prompt: {p}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn repo_map_in_prompt_unless_bare_or_zero() {
        let dir = std::env::temp_dir().join(format!("zen_sp_map_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("src/main.rs"),
            "pub fn entry() {}\nfn main() { entry(); }\n",
        )
        .unwrap();

        let p = build_system_prompt(&cli(&["--setting-sources", ""]), &dir, None, &[]).unwrap();
        assert!(p.contains("Repository map"), "map present by default");
        assert!(p.contains("entry"), "map lists the symbol");

        let bare = build_system_prompt(&cli(&["--bare"]), &dir, None, &[]).unwrap();
        assert!(
            !bare.contains("Repository map"),
            "--bare suppresses the map"
        );

        let zero = build_system_prompt(&cli(&["--repomap-budget", "0"]), &dir, None, &[]).unwrap();
        assert!(
            !zero.contains("Repository map"),
            "--repomap-budget 0 suppresses the map"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
