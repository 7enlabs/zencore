//! Host side of system prompt assembly (issue #659, Nhom A step A3).
//!
//! The prompt text and the assembly order live in
//! `zen_agent::prompt`, shared with embedded hosts. This module is
//! the zen-cli host layer: it renders the CLI-owned blocks (project
//! snapshot, repo map, memory, skills), applies the folder-trust
//! gates, reads the `--json-schema` file with its warning behavior,
//! collects the volatile environment facts, and maps CLI flags
//! onto `zen_agent::prompt::PromptInputs`.

use crate::cli::Cli;
use anyhow::Result;
use std::path::Path;
use zen_agent::prompt::{
    EnvironmentInfo, HostBlocks, PromptInputs, PromptStyle, assemble_system_prompt,
};

pub use zen_agent::prompt::{
    DEFAULT_SYSTEM_PROMPT, DONE_GUIDANCE, EVIDENCE_LABELING, TERSE_STYLE_BLOCK, has_terse_style,
    with_terse_style, without_terse_style,
};

/// Collect the volatile environment facts for `cwd` (date, platform,
/// git state). Rendering lives in `zen_agent::prompt` so embedded
/// hosts format the block identically.
pub fn environment_info(cwd: &Path) -> EnvironmentInfo {
    let (branch, status) = crate::git::git_info(cwd);
    EnvironmentInfo {
        cwd: cwd.display().to_string(),
        platform: crate::git::os_info(),
        date: chrono::Utc::now().format("%Y-%m-%d").to_string(),
        branch,
        status,
    }
}

/// Host collection step: render every CLI-owned block and map the
/// CLI flags onto pure prompt inputs. Assembly itself is
/// `zen_agent::prompt::assemble_system_prompt`.
fn prompt_inputs(cli: &Cli, cwd: &Path, home: Option<&Path>, excludes: &[String]) -> PromptInputs {
    let mut blocks = HostBlocks::default();
    if !cli.bare {
        blocks.project_snapshot = crate::envsnap::project_snapshot(cwd);
        blocks.repo_map =
            crate::repomap::repo_map(cwd, cli.map_tokens).map(|map| map.text().to_string());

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
        blocks.memory = Some(mem);

        // Project skills and commands load only in a trusted folder
        // (issue #330); the trust check is derived from the same inputs
        // as ResolvedConfig.folder_trusted.
        let trusted = crate::settings::folder_trusted(cli, cwd, home);
        let skills = zen_ext::discover_skills(cwd, home, trusted);
        blocks.skills = Some(crate::skills::skills_prompt_with_tiers(home, &skills));
    }

    let json_schema_text = match &cli.json_schema {
        Some(schema_path) => match std::fs::read_to_string(schema_path) {
            Ok(schema_text) => Some(schema_text),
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
                None
            }
            Err(_) => None,
        },
        None => None,
    };

    PromptInputs {
        base: cli.system_prompt.clone(),
        bare: cli.bare,
        blocks,
        append: cli.append_system_prompt.clone(),
        style: cli.style.as_deref().and_then(PromptStyle::from_name),
        json_schema_text,
        terse: cli.terse,
        environment: environment_info(cwd),
    }
}

pub fn build_system_prompt(
    cli: &Cli,
    cwd: &Path,
    home: Option<&Path>,
    excludes: &[String],
) -> Result<String> {
    Ok(assemble_system_prompt(&prompt_inputs(
        cli, cwd, home, excludes,
    )))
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

    fn temp_project(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("zen_sp_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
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
    fn bare_skips_memory_and_skills() {
        let dir = temp_project("bare");
        std::fs::write(dir.join("ZEN.md"), "PROJECT MEMORY NOTE").unwrap();

        let c = cli(&["--bare"]);
        let p = build_system_prompt(&c, &dir, None, &[]).unwrap();
        assert!(!p.contains("PROJECT MEMORY NOTE"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_bare_includes_memory() {
        let dir = temp_project("mem");
        std::fs::write(dir.join("ZEN.md"), "PROJECT MEMORY NOTE").unwrap();

        let c = cli(&["--setting-sources", ""]);
        let p = build_system_prompt(&c, &dir, None, &[]).unwrap();
        assert!(p.contains("PROJECT MEMORY NOTE"), "prompt was: {}", p);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r7_project_snapshot_included_unless_bare() {
        let _env = crate::settings::env_lock();
        let dir = temp_project("snap");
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
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn issue_395_system_prompt_excludes_memory_above_project_root() {
        // Issue #395: production memory loading must stop the ancestor
        // walk at the project root (the session working directory). An
        // AGENTS.md sitting in a parent of the project must not leak
        // into the system prompt.
        let base = temp_project("395");
        let proj = base.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(base.join("AGENTS.md"), "OUTSIDE-PROJECT-ROOT").unwrap();
        std::fs::write(proj.join("ZEN.md"), "INSIDE-PROJECT-ROOT").unwrap();

        let p = build_system_prompt(&cli(&["--setting-sources", ""]), &proj, None, &[]).unwrap();
        assert!(
            !p.contains("OUTSIDE-PROJECT-ROOT"),
            "memory above the project root leaked into the prompt: {p}"
        );
        assert!(
            p.contains("INSIDE-PROJECT-ROOT"),
            "project memory missing from the prompt: {p}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn repo_map_in_prompt_unless_bare_or_zero() {
        let dir = temp_project("map");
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

    #[test]
    fn prompt_inputs_collects_blocks_only_when_not_bare() {
        let dir = temp_project("collect");
        std::fs::write(dir.join("ZEN.md"), "PROJECT MEMORY NOTE").unwrap();

        let bare = prompt_inputs(&cli(&["--bare"]), &dir, None, &[]);
        assert!(bare.bare);
        assert_eq!(bare.blocks, HostBlocks::default());

        let full = prompt_inputs(&cli(&["--setting-sources", ""]), &dir, None, &[]);
        assert!(!full.bare);
        let memory = full.blocks.memory.expect("memory block collected");
        assert!(memory.contains("PROJECT MEMORY NOTE"), "memory: {memory}");
        assert!(full.blocks.skills.is_some(), "skills block collected");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prompt_inputs_maps_cli_flags() {
        let c = cli(&[
            "--system-prompt",
            "CUSTOM ROLE",
            "--append-system-prompt",
            "EXTRA RULE",
            "--style",
            "learn",
            "--terse",
            "--bare",
        ]);
        let inputs = prompt_inputs(&c, Path::new("/tmp"), None, &[]);
        assert_eq!(inputs.base.as_deref(), Some("CUSTOM ROLE"));
        assert_eq!(inputs.append.as_deref(), Some("EXTRA RULE"));
        assert_eq!(inputs.style, Some(PromptStyle::Learn));
        assert!(inputs.terse);
        assert!(inputs.bare);
        assert_eq!(inputs.json_schema_text, None);
        assert_eq!(inputs.environment.cwd, "/tmp");
    }

    #[test]
    fn unknown_style_flag_is_ignored() {
        let c = cli(&["--style", "verbose", "--bare"]);
        let inputs = prompt_inputs(&c, Path::new("/tmp"), None, &[]);
        assert_eq!(inputs.style, None);
        let p = build_system_prompt(&c, Path::new("/tmp"), None, &[]).unwrap();
        assert!(!p.contains("# Output style:"));
    }

    #[test]
    fn style_flag_renders_style_block() {
        let c = cli(&["--style", "concise", "--bare"]);
        let p = build_system_prompt(&c, Path::new("/tmp"), None, &[]).unwrap();
        assert!(p.contains(
            "# Output style: concise\nBe concise: give short, direct answers. Skip explanations unless asked."
        ));
    }

    #[test]
    fn environment_info_collects_cwd_platform_and_date() {
        let info = environment_info(Path::new("/tmp"));
        assert_eq!(info.cwd, "/tmp");
        assert!(!info.platform.is_empty());
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        assert_eq!(info.date, today);
    }

    #[test]
    fn build_matches_shared_assembly_of_collected_inputs() {
        let _env = crate::settings::env_lock();
        // A3 byte equivalence at the host boundary: the CLI path must
        // produce exactly what the shared zen-agent assembly produces
        // from the inputs the host collected.
        let dir = temp_project("equiv");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]").unwrap();
        std::fs::write(
            dir.join("src/main.rs"),
            "pub fn entry() {}\nfn main() { entry(); }\n",
        )
        .unwrap();
        std::fs::write(dir.join("ZEN.md"), "PROJECT MEMORY NOTE").unwrap();

        let c = cli(&[
            "--setting-sources",
            "",
            "--append-system-prompt",
            "EXTRA RULE",
            "--style",
            "concise",
            "--terse",
        ]);
        let inputs = prompt_inputs(&c, &dir, None, &[]);
        let via_assemble = assemble_system_prompt(&inputs);
        let via_build = build_system_prompt(&c, &dir, None, &[]).unwrap();

        let (stable_a, volatile_a) = zen_core::split_stable_volatile(&via_assemble);
        let (stable_b, volatile_b) = zen_core::split_stable_volatile(&via_build);
        assert_eq!(stable_a, stable_b, "stable prefixes must be byte-identical");
        assert!(stable_a.contains("PROJECT MEMORY NOTE"));
        assert!(stable_a.contains("EXTRA RULE"));
        assert!(stable_a.contains("# Output style: concise"));
        // Volatile tails come from two collections microseconds apart;
        // normalize the date line so a midnight crossing cannot flake.
        let normalize = |tail: &str| {
            tail.lines()
                .map(|line| {
                    if line.starts_with("- date:") {
                        "- date: <today>"
                    } else {
                        line
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert_eq!(normalize(volatile_a), normalize(volatile_b));
        assert!(has_terse_style(&via_build));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
