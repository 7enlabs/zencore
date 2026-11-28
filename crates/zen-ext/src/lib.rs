mod commands;
mod hooks;
mod memory;
mod settings;
mod skills;
#[cfg(test)]
mod testutil;
mod trust;

pub use commands::{
    ExpandContext, SlashCommand, SlashSource, SplitArgsError, discover_custom_commands,
    discover_custom_commands_with_warnings, discover_slash_commands, expand_command,
    expand_slash_prompt, find_slash_command, split_args,
};
pub use hooks::{
    CommandHookSpec, CommandHooks, HOOK_OUTPUT_LIMIT, HOOK_TIMEOUT_DEFAULT_SECS,
    HOOK_TIMEOUT_MAX_SECS, OnFailure, matches_target,
};
pub use memory::{
    MANAGED_MEMORY_PATH, MAX_IMPORT_DEPTH, MemoryFile, append_memory_note,
    detect_import_candidates, detect_import_candidates_with_root, memories_report,
    memories_report_with_excludes, memories_report_with_root,
    memories_report_with_root_and_excludes, memory_files, memory_files_with_excludes,
    memory_files_with_managed, memory_files_with_managed_excludes, memory_files_with_root,
    memory_files_with_root_and_excludes, memory_prompt, memory_prompt_with_excludes,
    memory_prompt_with_root, memory_prompt_with_root_and_excludes, split_rule_frontmatter,
};
pub use settings::{
    LoadedSettings, load_settings, load_settings_trust, load_settings_with_managed, merge_json,
};
pub use skills::{
    Frontmatter, SkillTool, SkippedSkill, discover_skill_entries,
    discover_skill_entries_with_warnings, discover_skills, discover_skills_with_warnings,
    load_skill, load_skill_entry, skills_prompt, split_frontmatter,
};
pub use trust::{
    TRUST_ENV, gated_project_config, is_folder_trusted, project_mcp_files, trust_env_set,
    trust_folder, trust_store_path,
};
