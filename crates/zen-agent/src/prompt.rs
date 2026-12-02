//! System prompt assembly shared by every host that embeds the agent
//! (issue #659, Nhom A step A3).
//!
//! zen-agent owns the prompt text and the assembly order; the host
//! (zen-cli today, the desktops later) renders host-specific blocks
//! (project snapshot, repo map, memory, skills) and hands them in
//! through [`PromptInputs`]. Assembly is pure: no file reads, no
//! clock, no git. Volatile facts arrive pre-collected in
//! [`EnvironmentInfo`], which keeps the stable prefix byte-stable
//! for prompt caching.

/// Version of the assembled system prompt text.
///
/// Bump this in the same change whenever a prompt constant or the
/// assembly order changes. The hash lock test in this module fails
/// when the stable prefix changes without a bump; that lock is the
/// foundation for the eval freeze gate (Nhom A step A1).
pub const PROMPT_VERSION: u32 = 1;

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

/// Output style selection for the assembled prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptStyle {
    Concise,
    Explain,
    Learn,
}

impl PromptStyle {
    /// Map a host style name to a style. Unknown names yield None,
    /// matching the CLI behavior of ignoring unrecognized styles.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "concise" => Some(Self::Concise),
            "explain" => Some(Self::Explain),
            "learn" => Some(Self::Learn),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Concise => "concise",
            Self::Explain => "explain",
            Self::Learn => "learn",
        }
    }

    fn instruction(self) -> &'static str {
        match self {
            Self::Concise => {
                "Be concise: give short, direct answers. Skip explanations unless asked."
            }
            Self::Explain => {
                "Explain thoroughly: give detailed explanations with reasoning for each step."
            }
            Self::Learn => {
                "Teaching mode: explain concepts with examples, assume the user wants to learn."
            }
        }
    }
}

/// Volatile environment facts rendered after the cache marker. The
/// host collects these; assembly never reads the clock or git, so
/// the same inputs always assemble to the same bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvironmentInfo {
    pub cwd: String,
    pub platform: String,
    pub date: String,
    pub branch: Option<String>,
    pub status: Option<String>,
}

/// Render the environment block that closes the prompt, after the
/// volatile cache marker.
pub fn environment_block(env: &EnvironmentInfo) -> String {
    let mut s = String::from("Environment:\n");
    s.push_str(&format!("- working directory: {}\n", env.cwd));
    s.push_str(&format!("- platform: {}\n", env.platform));
    s.push_str(&format!("- date: {}\n", env.date));
    if let Some(branch) = &env.branch {
        s.push_str(&format!("- git branch: {}\n", branch));
    }
    if let Some(status) = &env.status {
        s.push_str(&format!("- git status: {}\n", status));
    }
    s.trim_end().to_string()
}

/// Host-rendered prompt blocks. None means the host has no such
/// block (for example a desktop embed without a repo-map producer
/// yet); assembly simply omits it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostBlocks {
    pub project_snapshot: Option<String>,
    pub repo_map: Option<String>,
    pub memory: Option<String>,
    pub skills: Option<String>,
}

/// Everything [`assemble_system_prompt`] needs. Pure data: no CLI
/// flags, no file paths, no clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptInputs {
    /// Base prompt override; None selects [`DEFAULT_SYSTEM_PROMPT`].
    pub base: Option<String>,
    /// Bare mode: skip host blocks and the done/evidence guidance.
    pub bare: bool,
    pub blocks: HostBlocks,
    /// Extra instructions appended after the host blocks. Blank or
    /// whitespace-only values are ignored.
    pub append: Option<String>,
    pub style: Option<PromptStyle>,
    /// JSON Schema text already read by the host; assembly only
    /// formats it into the output-format section.
    pub json_schema_text: Option<String>,
    pub terse: bool,
    pub environment: EnvironmentInfo,
}

/// Assemble the system prompt from pure inputs.
///
/// Part order and separators match the original zen-cli assembly
/// byte for byte: base, host blocks and guidance (unless bare),
/// append, style, JSON schema section, then the volatile marker
/// and the environment block. Terse mode wraps the result last.
pub fn assemble_system_prompt(inputs: &PromptInputs) -> String {
    let mut parts: Vec<String> = Vec::new();

    match &inputs.base {
        Some(s) => parts.push(s.clone()),
        None => parts.push(DEFAULT_SYSTEM_PROMPT.to_string()),
    }

    if !inputs.bare {
        if let Some(snap) = &inputs.blocks.project_snapshot {
            parts.push(snap.clone());
        }
        if let Some(map) = &inputs.blocks.repo_map {
            parts.push(map.clone());
        }
        if let Some(mem) = &inputs.blocks.memory
            && !mem.trim().is_empty()
        {
            parts.push(mem.clone());
        }
        if let Some(skills) = &inputs.blocks.skills
            && !skills.trim().is_empty()
        {
            parts.push(skills.clone());
        }
        parts.push(DONE_GUIDANCE.to_string());
        parts.push(EVIDENCE_LABELING.to_string());
    }

    if let Some(extra) = &inputs.append
        && !extra.trim().is_empty()
    {
        parts.push(extra.clone());
    }

    if let Some(style) = inputs.style {
        parts.push(format!(
            "# Output style: {}\n{}",
            style.name(),
            style.instruction()
        ));
    }

    if let Some(schema_text) = &inputs.json_schema_text {
        parts.push(format!(
            "# Output format\nRespond with JSON only, matching this JSON Schema:\n```json\n{}\n```",
            schema_text.trim()
        ));
    }

    let prompt = format!(
        "{}{}{}",
        parts.join("\n\n"),
        zen_core::CACHE_VOLATILE_MARKER,
        environment_block(&inputs.environment)
    );

    if inputs.terse {
        with_terse_style(&prompt)
    } else {
        prompt
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_env() -> EnvironmentInfo {
        EnvironmentInfo {
            cwd: "/tmp".to_string(),
            platform: "test-os".to_string(),
            date: "2026-12-02".to_string(),
            branch: None,
            status: None,
        }
    }

    fn default_inputs() -> PromptInputs {
        PromptInputs {
            base: None,
            bare: false,
            blocks: HostBlocks::default(),
            append: None,
            style: None,
            json_schema_text: None,
            terse: false,
            environment: test_env(),
        }
    }

    fn bare_inputs() -> PromptInputs {
        PromptInputs {
            bare: true,
            ..default_inputs()
        }
    }

    #[test]
    fn default_prompt_contains_role_and_env() {
        let p = assemble_system_prompt(&bare_inputs());
        assert!(p.contains("zen"));
        assert!(p.contains("working directory: /tmp"));
        assert!(p.contains("date:"));
    }

    #[test]
    fn bare_default_exact_bytes() {
        let p = assemble_system_prompt(&bare_inputs());
        let expected = format!(
            "{}{}Environment:\n- working directory: /tmp\n- platform: test-os\n- date: 2026-12-02",
            DEFAULT_SYSTEM_PROMPT,
            zen_core::CACHE_VOLATILE_MARKER
        );
        assert_eq!(p, expected);
    }

    #[test]
    fn stable_prefix_contains_no_volatile_values() {
        let p = assemble_system_prompt(&bare_inputs());
        let (stable, volatile) = zen_core::split_stable_volatile(&p);
        assert!(
            p.contains(zen_core::CACHE_VOLATILE_MARKER),
            "prompt must carry the volatile marker"
        );
        assert!(
            !volatile.is_empty(),
            "environment block must be present after the marker"
        );
        assert!(
            !stable.contains("2026-12-02"),
            "stable prefix leaks the date - cache killer"
        );
        assert!(
            volatile.contains("2026-12-02"),
            "volatile tail should carry the date"
        );

        let p2 = assemble_system_prompt(&bare_inputs());
        let (stable2, _) = zen_core::split_stable_volatile(&p2);
        assert_eq!(
            stable, stable2,
            "stable prefix must be deterministic across builds"
        );
        assert_eq!(p, p2, "same inputs give a byte-identical prompt");
    }

    #[test]
    fn volatile_block_comes_last() {
        let p = assemble_system_prompt(&bare_inputs());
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
    fn base_replaces_default() {
        let inputs = PromptInputs {
            base: Some("CUSTOM ROLE".to_string()),
            ..bare_inputs()
        };
        let p = assemble_system_prompt(&inputs);
        assert!(p.starts_with("CUSTOM ROLE"));
        assert!(!p.contains(DEFAULT_SYSTEM_PROMPT));
    }

    #[test]
    fn append_included_when_nonempty_and_skipped_when_blank() {
        let inputs = PromptInputs {
            append: Some("EXTRA RULE".to_string()),
            ..bare_inputs()
        };
        let p = assemble_system_prompt(&inputs);
        assert!(p.contains("EXTRA RULE"));

        for blank in ["", "  \n\t "] {
            let inputs = PromptInputs {
                append: Some(blank.to_string()),
                ..bare_inputs()
            };
            let p = assemble_system_prompt(&inputs);
            let expected = assemble_system_prompt(&bare_inputs());
            assert_eq!(p, expected, "blank append {blank:?} must be skipped");
        }
    }

    #[test]
    fn bare_skips_blocks_and_guidance() {
        let inputs = PromptInputs {
            blocks: HostBlocks {
                project_snapshot: Some("SNAPSHOT BLOCK".to_string()),
                repo_map: Some("MAP BLOCK".to_string()),
                memory: Some("PROJECT MEMORY NOTE".to_string()),
                skills: Some("SKILLS BLOCK".to_string()),
            },
            ..bare_inputs()
        };
        let p = assemble_system_prompt(&inputs);
        assert!(!p.contains("SNAPSHOT BLOCK"));
        assert!(!p.contains("MAP BLOCK"));
        assert!(!p.contains("PROJECT MEMORY NOTE"));
        assert!(!p.contains("SKILLS BLOCK"));
        assert!(!p.contains(DONE_GUIDANCE));
        assert!(!p.contains(EVIDENCE_LABELING));
    }

    #[test]
    fn non_bare_includes_blocks_and_guidance_in_order() {
        let inputs = PromptInputs {
            blocks: HostBlocks {
                project_snapshot: Some("SNAPSHOT BLOCK".to_string()),
                repo_map: Some("MAP BLOCK".to_string()),
                memory: Some("PROJECT MEMORY NOTE".to_string()),
                skills: Some("SKILLS BLOCK".to_string()),
            },
            ..default_inputs()
        };
        let p = assemble_system_prompt(&inputs);
        let order = [
            "SNAPSHOT BLOCK",
            "MAP BLOCK",
            "PROJECT MEMORY NOTE",
            "SKILLS BLOCK",
        ];
        let mut last = 0;
        for block in order {
            let pos = p.find(block).unwrap_or_else(|| panic!("missing {block}"));
            assert!(pos > last, "{block} out of order");
            last = pos;
        }
        assert!(p.contains(DONE_GUIDANCE));
        assert!(p.contains(EVIDENCE_LABELING));
        let done_pos = p.find(DONE_GUIDANCE).unwrap();
        let evidence_pos = p.find(EVIDENCE_LABELING).unwrap();
        assert!(done_pos > last, "guidance comes after host blocks");
        assert!(
            evidence_pos > done_pos,
            "evidence labeling after done guidance"
        );
    }

    #[test]
    fn whitespace_only_memory_and_skills_are_skipped() {
        let inputs = PromptInputs {
            blocks: HostBlocks {
                memory: Some("  \n ".to_string()),
                skills: Some("\t".to_string()),
                ..HostBlocks::default()
            },
            ..default_inputs()
        };
        let p = assemble_system_prompt(&inputs);
        let expected = assemble_system_prompt(&default_inputs());
        assert_eq!(p, expected, "blank memory/skills must not add parts");
    }

    #[test]
    fn empty_snapshot_and_map_blocks_still_occupy_their_slot() {
        // The legacy assembly pushed producer output whenever the
        // producer returned Some, even for an empty string. Assembly
        // keeps that byte behavior; hosts pass None to omit a block.
        let inputs = PromptInputs {
            blocks: HostBlocks {
                project_snapshot: Some(String::new()),
                repo_map: Some(String::new()),
                ..HostBlocks::default()
            },
            ..default_inputs()
        };
        let p = assemble_system_prompt(&inputs);
        let expected = format!(
            "{}\n\n\n\n\n\n{}{}{}",
            DEFAULT_SYSTEM_PROMPT, DONE_GUIDANCE, "\n\n", EVIDENCE_LABELING
        );
        let (stable, _) = zen_core::split_stable_volatile(&p);
        assert_eq!(stable, expected);
    }

    #[test]
    fn c2_default_prompt_has_change_workflow() {
        let p = assemble_system_prompt(&default_inputs());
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
        let custom = assemble_system_prompt(&PromptInputs {
            base: Some("R".to_string()),
            ..default_inputs()
        });
        assert!(
            !custom.contains("Workflow for a change"),
            "custom base replaces it"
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
        let inputs = PromptInputs {
            terse: true,
            ..bare_inputs()
        };
        let p = assemble_system_prompt(&inputs);
        assert!(p.contains(TERSE_STYLE_BLOCK), "terse block missing: {p}");
        assert!(has_terse_style(&p));
        let plain = assemble_system_prompt(&bare_inputs());
        assert!(!plain.contains(TERSE_STYLE_BLOCK));
        assert!(!has_terse_style(&plain));
    }

    #[test]
    fn terse_applies_on_custom_base_too() {
        let inputs = PromptInputs {
            base: Some("CUSTOM ROLE".to_string()),
            terse: true,
            ..bare_inputs()
        };
        let p = assemble_system_prompt(&inputs);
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
    fn with_terse_style_trims_trailing_whitespace_first() {
        let p = with_terse_style("BASE PROMPT\n\n  ");
        assert_eq!(p, format!("BASE PROMPT\n\n{TERSE_STYLE_BLOCK}"));
    }

    #[test]
    fn style_variants_render_their_instruction() {
        for (style, name, instruction) in [
            (
                PromptStyle::Concise,
                "concise",
                "Be concise: give short, direct answers. Skip explanations unless asked.",
            ),
            (
                PromptStyle::Explain,
                "explain",
                "Explain thoroughly: give detailed explanations with reasoning for each step.",
            ),
            (
                PromptStyle::Learn,
                "learn",
                "Teaching mode: explain concepts with examples, assume the user wants to learn.",
            ),
        ] {
            let inputs = PromptInputs {
                style: Some(style),
                ..bare_inputs()
            };
            let p = assemble_system_prompt(&inputs);
            assert!(
                p.contains(&format!("# Output style: {name}\n{instruction}")),
                "style {name} missing: {p}"
            );
        }
        let no_style = assemble_system_prompt(&bare_inputs());
        assert!(!no_style.contains("# Output style:"));
    }

    #[test]
    fn style_from_name_maps_known_and_rejects_unknown() {
        assert_eq!(
            PromptStyle::from_name("concise"),
            Some(PromptStyle::Concise)
        );
        assert_eq!(
            PromptStyle::from_name("explain"),
            Some(PromptStyle::Explain)
        );
        assert_eq!(PromptStyle::from_name("learn"), Some(PromptStyle::Learn));
        assert_eq!(PromptStyle::from_name("verbose"), None);
        assert_eq!(PromptStyle::from_name("Concise"), None);
        assert_eq!(PromptStyle::from_name(""), None);
    }

    #[test]
    fn json_schema_text_is_inlined_and_trimmed() {
        let inputs = PromptInputs {
            json_schema_text: Some("\n  {\"type\": \"object\"}  \n".to_string()),
            ..bare_inputs()
        };
        let p = assemble_system_prompt(&inputs);
        assert!(p.contains(
            "# Output format\nRespond with JSON only, matching this JSON Schema:\n```json\n{\"type\": \"object\"}\n```"
        ));
        let no_schema = assemble_system_prompt(&bare_inputs());
        assert!(!no_schema.contains("Output format"));
    }

    #[test]
    fn environment_block_renders_all_field_combinations() {
        let full = EnvironmentInfo {
            branch: Some("dev/x".to_string()),
            status: Some("clean".to_string()),
            ..test_env()
        };
        assert_eq!(
            environment_block(&full),
            "Environment:\n- working directory: /tmp\n- platform: test-os\n- date: 2026-12-02\n- git branch: dev/x\n- git status: clean"
        );

        let branch_only = EnvironmentInfo {
            branch: Some("main".to_string()),
            ..test_env()
        };
        assert_eq!(
            environment_block(&branch_only),
            "Environment:\n- working directory: /tmp\n- platform: test-os\n- date: 2026-12-02\n- git branch: main"
        );

        let status_only = EnvironmentInfo {
            status: Some("2 modified".to_string()),
            ..test_env()
        };
        assert_eq!(
            environment_block(&status_only),
            "Environment:\n- working directory: /tmp\n- platform: test-os\n- date: 2026-12-02\n- git status: 2 modified"
        );

        assert_eq!(
            environment_block(&test_env()),
            "Environment:\n- working directory: /tmp\n- platform: test-os\n- date: 2026-12-02"
        );
    }

    #[test]
    fn full_assembly_exact_bytes() {
        let inputs = PromptInputs {
            base: Some("BASE".to_string()),
            bare: false,
            blocks: HostBlocks {
                project_snapshot: Some("SNAP".to_string()),
                repo_map: Some("MAP".to_string()),
                memory: Some("MEM".to_string()),
                skills: Some("SKILLS".to_string()),
            },
            append: Some("APPEND".to_string()),
            style: Some(PromptStyle::Explain),
            json_schema_text: Some("{}".to_string()),
            terse: true,
            environment: EnvironmentInfo {
                branch: Some("main".to_string()),
                status: Some("clean".to_string()),
                ..test_env()
            },
        };
        let p = assemble_system_prompt(&inputs);
        let stable = [
            "BASE",
            "SNAP",
            "MAP",
            "MEM",
            "SKILLS",
            DONE_GUIDANCE,
            EVIDENCE_LABELING,
            "APPEND",
            "# Output style: explain\nExplain thoroughly: give detailed explanations with reasoning for each step.",
            "# Output format\nRespond with JSON only, matching this JSON Schema:\n```json\n{}\n```",
        ]
        .join("\n\n");
        let expected = format!(
            "{}{}Environment:\n- working directory: /tmp\n- platform: test-os\n- date: 2026-12-02\n- git branch: main\n- git status: clean\n\n{}",
            stable,
            zen_core::CACHE_VOLATILE_MARKER,
            TERSE_STYLE_BLOCK
        );
        assert_eq!(p, expected);
    }

    /// Reference transcription of the legacy zen-cli assembly
    /// (build_system_prompt before A3), driven by the same inputs.
    /// assemble_system_prompt must match it byte for byte over the
    /// whole input matrix.
    fn legacy_reference(inputs: &PromptInputs) -> String {
        let mut parts: Vec<String> = Vec::new();
        match &inputs.base {
            Some(s) => parts.push(s.clone()),
            None => parts.push(DEFAULT_SYSTEM_PROMPT.to_string()),
        }
        if !inputs.bare {
            if let Some(snap) = &inputs.blocks.project_snapshot {
                parts.push(snap.clone());
            }
            if let Some(map) = &inputs.blocks.repo_map {
                parts.push(map.clone());
            }
            let mem = inputs.blocks.memory.clone().unwrap_or_default();
            if !mem.trim().is_empty() {
                parts.push(mem);
            }
            let skills_txt = inputs.blocks.skills.clone().unwrap_or_default();
            if !skills_txt.trim().is_empty() {
                parts.push(skills_txt);
            }
            parts.push(DONE_GUIDANCE.to_string());
            parts.push(EVIDENCE_LABELING.to_string());
        }
        if let Some(extra) = &inputs.append
            && !extra.trim().is_empty()
        {
            parts.push(extra.clone());
        }
        if let Some(style) = inputs.style {
            let name = match style {
                PromptStyle::Concise => "concise",
                PromptStyle::Explain => "explain",
                PromptStyle::Learn => "learn",
            };
            let instruction = match name {
                "concise" => {
                    "Be concise: give short, direct answers. Skip explanations unless asked."
                }
                "explain" => {
                    "Explain thoroughly: give detailed explanations with reasoning for each step."
                }
                "learn" => {
                    "Teaching mode: explain concepts with examples, assume the user wants to learn."
                }
                _ => "",
            };
            if !instruction.is_empty() {
                parts.push(format!("# Output style: {}\n{}", name, instruction));
            }
        }
        if let Some(schema_text) = &inputs.json_schema_text {
            parts.push(format!(
                "# Output format\nRespond with JSON only, matching this JSON Schema:\n```json\n{}\n```",
                schema_text.trim()
            ));
        }
        let env = &inputs.environment;
        let mut env_block = String::from("Environment:\n");
        env_block.push_str(&format!("- working directory: {}\n", env.cwd));
        env_block.push_str(&format!("- platform: {}\n", env.platform));
        env_block.push_str(&format!("- date: {}\n", env.date));
        if let Some(branch) = &env.branch {
            env_block.push_str(&format!("- git branch: {}\n", branch));
        }
        if let Some(status) = &env.status {
            env_block.push_str(&format!("- git status: {}\n", status));
        }
        let prompt = format!(
            "{}{}{}",
            parts.join("\n\n"),
            zen_core::CACHE_VOLATILE_MARKER,
            env_block.trim_end()
        );
        if inputs.terse {
            with_terse_style(&prompt)
        } else {
            prompt
        }
    }

    #[test]
    fn assembly_matches_legacy_reference_over_input_matrix() {
        let block_sets = [
            HostBlocks::default(),
            HostBlocks {
                project_snapshot: Some("SNAP".to_string()),
                repo_map: Some("MAP".to_string()),
                memory: Some("MEM".to_string()),
                skills: Some("SKILLS".to_string()),
            },
            HostBlocks {
                project_snapshot: Some(String::new()),
                repo_map: None,
                memory: Some(" \n".to_string()),
                skills: Some(String::new()),
            },
            HostBlocks {
                project_snapshot: None,
                repo_map: Some("MAP".to_string()),
                memory: None,
                skills: Some("SKILLS".to_string()),
            },
        ];
        let appends = [None, Some("APPEND".to_string()), Some("  ".to_string())];
        let styles = [
            None,
            Some(PromptStyle::Concise),
            Some(PromptStyle::Explain),
            Some(PromptStyle::Learn),
        ];
        let schemas = [None, Some(" {\"a\":1} ".to_string())];
        let envs = [
            test_env(),
            EnvironmentInfo {
                branch: Some("main".to_string()),
                status: Some("clean".to_string()),
                ..test_env()
            },
        ];
        for bare in [false, true] {
            for blocks in &block_sets {
                for append in &appends {
                    for style in &styles {
                        for schema in &schemas {
                            for terse in [false, true] {
                                for env in &envs {
                                    for base in [None, Some("BASE".to_string())] {
                                        let inputs = PromptInputs {
                                            base,
                                            bare,
                                            blocks: blocks.clone(),
                                            append: append.clone(),
                                            style: *style,
                                            json_schema_text: schema.clone(),
                                            terse,
                                            environment: env.clone(),
                                        };
                                        assert_eq!(
                                            assemble_system_prompt(&inputs),
                                            legacy_reference(&inputs),
                                            "mismatch for {inputs:?}"
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn stable_prefix_hash_is_locked_to_prompt_version() {
        let p = assemble_system_prompt(&default_inputs());
        let (stable, _) = zen_core::split_stable_volatile(&p);
        assert_eq!(PROMPT_VERSION, 1);
        assert_eq!(
            crate::env_context::sha256_hex(stable.as_bytes()),
            "c344bfcb8680c0968c11c9b7ad45731767d7f5c020d0cb28f82a7efa5dba6969",
            "stable prompt prefix changed: bump PROMPT_VERSION and update the locked hash in the same change"
        );
    }
}
