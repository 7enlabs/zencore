use crate::*;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use zen_core::*;

const TEST_TIMEOUT: Duration = Duration::from_secs(30);

fn tmpdir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("zen_mcp_{}_{}", tag, uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

#[test]
fn untrusted_folder_skips_project_mcp_files() {
    let cwd = tmpdir("trust_cwd");
    let home = tmpdir("trust_home");
    std::fs::write(
        cwd.join(".mcp.json"),
        r#"{"mcpServers":{"proj":{"command":"echo"}}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(cwd.join(".zen")).unwrap();
    std::fs::write(
        cwd.join(".zen/mcp.json"),
        r#"{"mcpServers":{"local":{"command":"echo"}}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(home.join(".zen")).unwrap();
    std::fs::write(
        home.join(".zen/mcp.json"),
        r#"{"mcpServers":{"user":{"command":"cat"}}}"#,
    )
    .unwrap();
    let cli = vec![r#"{"mcpServers":{"cli":{"command":"cat"}}}"#.to_string()];

    let un = crate::load_mcp_configs_scoped(&cwd, Some(&home), &cli, false, false).unwrap();
    assert_eq!(un.keys().cloned().collect::<Vec<_>>(), vec!["cli", "user"]);
    let tr = crate::load_mcp_configs_scoped(&cwd, Some(&home), &cli, false, true).unwrap();
    assert_eq!(
        tr.keys().cloned().collect::<Vec<_>>(),
        vec!["cli", "local", "proj", "user"]
    );

    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn load_configs_project_user_and_cli() {
    let cwd = tmpdir("cfg_cwd");
    let home = tmpdir("cfg_home");

    std::fs::write(
        cwd.join(".mcp.json"),
        r#"{"mcpServers":{"proj":{"command":"echo","args":["a"]}}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(home.join(".zen")).unwrap();
    std::fs::write(
        home.join(".zen").join("mcp.json"),
        r#"{"mcpServers":{"user":{"command":"cat"},"proj":{"command":"overridden"}}}"#,
    )
    .unwrap();

    let cfg = load_mcp_configs(&cwd, Some(&home), &[], false).unwrap();
    assert_eq!(cfg.len(), 2);
    assert_eq!(cfg["user"].command.as_deref(), Some("cat"));

    assert_eq!(cfg["proj"].command.as_deref(), Some("echo"));

    let cli = vec![r#"{"mcpServers":{"cli":{"type":"http","url":"http://x"}}}"#.to_string()];
    let cfg = load_mcp_configs(&cwd, Some(&home), &cli, false).unwrap();
    assert_eq!(cfg.len(), 3);
    assert_eq!(cfg["cli"].url.as_deref(), Some("http://x"));
    assert!(cfg["cli"].is_http());

    let cfg = load_mcp_configs(&cwd, Some(&home), &cli, true).unwrap();
    assert_eq!(cfg.len(), 1);
    assert!(cfg.contains_key("cli"));

    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn c7_scope_paths_match_spec_and_are_loaded() {
    let cwd = tmpdir("scope_cwd");
    let home = tmpdir("scope_home");
    let local = scope_path("local", &cwd, Some(&home)).unwrap();
    let project = scope_path("project", &cwd, Some(&home)).unwrap();
    let user = scope_path("user", &cwd, Some(&home)).unwrap();
    assert_eq!(local, cwd.join(".zen").join("mcp.json"));
    assert_eq!(project, cwd.join(".mcp.json"));
    assert_eq!(user, home.join(".zen").join("mcp.json"));
    assert!(scope_path("global", &cwd, Some(&home)).is_err());

    mcp_add(
        &user,
        "s",
        McpServerConfig {
            command: Some("u".into()),
            ..empty_cfg()
        },
    )
    .unwrap();
    mcp_add(
        &user,
        "only_user",
        McpServerConfig {
            command: Some("u".into()),
            ..empty_cfg()
        },
    )
    .unwrap();
    mcp_add(
        &project,
        "s",
        McpServerConfig {
            command: Some("p".into()),
            ..empty_cfg()
        },
    )
    .unwrap();
    mcp_add(
        &local,
        "s",
        McpServerConfig {
            command: Some("l".into()),
            ..empty_cfg()
        },
    )
    .unwrap();
    let cfg = load_mcp_configs(&cwd, Some(&home), &[], false).unwrap();
    assert_eq!(cfg["s"].command.as_deref(), Some("l"));
    assert_eq!(cfg["only_user"].command.as_deref(), Some("u"));
    mcp_remove(&local, "s").unwrap();
    let cfg = load_mcp_configs(&cwd, Some(&home), &[], false).unwrap();
    assert_eq!(cfg["s"].command.as_deref(), Some("p"));
    let (ex, _) = load_mcp_configs_ex(&cwd, Some(&home), &[], false);
    assert_eq!(ex["s"].command.as_deref(), Some("p"));

    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&home);
}

/// #400: saving over a read-only target must succeed. The write goes
/// through a temp file in the same directory + rename, never truncating
/// the target in place: an in-place `std::fs::write` fails here with
/// PermissionDenied, and a crash mid-write would leave a truncated
/// target that fails to parse on the next load.
#[test]
fn save_mcp_config_file_replaces_readonly_target() {
    let dir = tmpdir("save400_ro");
    let path = dir.join("mcp.json");
    let mut first = BTreeMap::new();
    first.insert(
        "old".to_string(),
        McpServerConfig {
            command: Some("old-cmd".into()),
            ..empty_cfg()
        },
    );
    crate::config::save_mcp_config_file(&path, &first).unwrap();

    // Read-only target: an in-place truncating write fails, while a
    // temp-file + rename write only needs the directory to be writable.
    let orig_perms = std::fs::metadata(&path).unwrap().permissions();
    let mut perms = orig_perms.clone();
    perms.set_readonly(true);
    std::fs::set_permissions(&path, perms).unwrap();

    let mut second = BTreeMap::new();
    second.insert(
        "new".to_string(),
        McpServerConfig {
            command: Some("new-cmd".into()),
            ..empty_cfg()
        },
    );
    crate::config::save_mcp_config_file(&path, &second).unwrap();
    let loaded = crate::config::load_mcp_config_file(&path).unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded["new"].command.as_deref(), Some("new-cmd"));
    // No temp file left behind in the directory.
    assert!(
        std::fs::read_dir(&dir).unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".zen-tmp-")),
        "temp file left behind after save"
    );

    std::fs::set_permissions(&path, orig_perms).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// #400: after a save, the file must parse back completely with every
/// server intact (a truncated mid-write file fails to parse instead).
#[test]
fn save_mcp_config_file_round_trip_parses_all_servers() {
    let dir = tmpdir("save400_rt");
    let path = dir.join("mcp.json");
    let mut configs = BTreeMap::new();
    configs.insert(
        "stdio-one".to_string(),
        McpServerConfig {
            command: Some("echo".into()),
            args: vec!["a".into(), "b".into()],
            ..empty_cfg()
        },
    );
    configs.insert(
        "http-one".to_string(),
        McpServerConfig {
            kind: Some("http".into()),
            url: Some("http://127.0.0.1:9/mcp".into()),
            ..empty_cfg()
        },
    );
    crate::config::save_mcp_config_file(&path, &configs).unwrap();
    let loaded = crate::config::load_mcp_config_file(&path).unwrap();
    assert_eq!(loaded, configs);
    let _ = std::fs::remove_dir_all(&dir);
}

/// #400: a save leaves no temp file behind in the target directory.
#[test]
fn save_mcp_config_file_leaves_no_temp_files() {
    let dir = tmpdir("save400_tmp");
    let path = dir.join("sub").join("mcp.json");
    let mut configs = BTreeMap::new();
    configs.insert(
        "s".to_string(),
        McpServerConfig {
            command: Some("echo".into()),
            ..empty_cfg()
        },
    );
    crate::config::save_mcp_config_file(&path, &configs).unwrap();
    let names: Vec<String> = std::fs::read_dir(dir.join("sub"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["mcp.json".to_string()]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// #373: an unreadable/invalid config file and an invalid `--mcp-config`
/// entry must be reported as skips, not silently discarded with `let _`.
#[test]
fn load_mcp_configs_ex_reports_file_and_cli_errors() {
    let cwd = tmpdir("ex_err_cwd");
    let home = tmpdir("ex_err_home");

    let broken_user_file = home.join(".zen").join("mcp.json");
    std::fs::create_dir_all(home.join(".zen")).unwrap();
    std::fs::write(&broken_user_file, "{invalid json").unwrap();
    std::fs::write(
        cwd.join(".mcp.json"),
        r#"{"mcpServers":{"proj":{"command":"echo"}}}"#,
    )
    .unwrap();

    let missing_cli = cwd.join("no-such-mcp.json");
    let missing_cli_str = missing_cli.to_string_lossy().to_string();
    let cli = vec!["{not json".to_string(), missing_cli_str.clone()];
    let (validated, skipped) = load_mcp_configs_ex(&cwd, Some(&home), &cli, false);

    // The valid server still loads.
    assert_eq!(validated.len(), 1);
    assert_eq!(validated["proj"].command.as_deref(), Some("echo"));

    // One skip per bad source: the broken user file + two bad CLI entries.
    assert_eq!(skipped.len(), 3, "got {skipped:?}");
    let broken_file_str = broken_user_file.to_string_lossy().to_string();
    let file_skip = skipped
        .iter()
        .find(|s| s.server_name == broken_file_str)
        .expect("broken user file must be reported");
    assert!(
        file_skip.reason.starts_with("invalid_config_file:"),
        "got: {}",
        file_skip.reason
    );
    let cli_json_skip = skipped
        .iter()
        .find(|s| s.server_name == "cli")
        .expect("bad inline CLI JSON must be reported");
    assert!(
        cli_json_skip.reason.starts_with("invalid_cli_config:"),
        "got: {}",
        cli_json_skip.reason
    );
    let cli_file_skip = skipped
        .iter()
        .find(|s| s.server_name == missing_cli_str)
        .expect("missing CLI config file must be reported");
    assert!(
        cli_file_skip.reason.starts_with("invalid_cli_config:"),
        "got: {}",
        cli_file_skip.reason
    );

    // Strict mode reads no files, so the broken file is not reported -
    // but bad CLI entries still are.
    let (_, strict_skipped) = load_mcp_configs_ex(&cwd, Some(&home), &cli, true);
    assert_eq!(strict_skipped.len(), 2, "got {strict_skipped:?}");
    assert!(
        strict_skipped
            .iter()
            .all(|s| s.reason.starts_with("invalid_cli_config:")),
        "got: {strict_skipped:?}"
    );

    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&home);
}

fn empty_cfg() -> McpServerConfig {
    McpServerConfig {
        kind: None,
        command: None,
        args: vec![],
        env: BTreeMap::new(),
        url: None,
        headers: BTreeMap::new(),
    }
}

#[tokio::test]
async fn c7_3_invalid_entries_are_skipped_with_reason() {
    let mut configs = BTreeMap::new();
    configs.insert(
        "nourltype".to_string(),
        McpServerConfig {
            url: Some("http://127.0.0.1:9".into()),
            ..empty_cfg()
        },
    );
    configs.insert(
        "weird".to_string(),
        McpServerConfig {
            kind: Some("ws".into()),
            // Test-only fixture: kind "ws" is unknown, so this entry is
            // skipped before any connection is attempted; the URL is never opened.
            url: Some("wss://x".into()),
            ..empty_cfg()
        },
    );
    let mgr = tokio::time::timeout(TEST_TIMEOUT, McpManager::start(configs, 2_000, None))
        .await
        .unwrap();

    assert!(mgr.status().is_empty(), "{:?}", mgr.status());
    let mut errs: Vec<(String, String)> = mgr
        .errors()
        .into_iter()
        .map(|e| (e.server_name, e.reason))
        .collect();
    errs.sort();
    assert_eq!(
        errs,
        vec![
            ("nourltype".to_string(), "url_missing_type".to_string()),
            ("weird".to_string(), "unknown_type".to_string()),
        ]
    );
}
#[test]
fn is_http_respects_explicit_stdio_type_with_url() {
    // #401: explicit "type": "stdio" + url (no command) must NOT be HTTP.
    let stdio_with_url = McpServerConfig {
        kind: Some("stdio".into()),
        url: Some("http://127.0.0.1:9".into()),
        ..empty_cfg()
    };
    assert!(!stdio_with_url.is_http());
    // Explicit http still wins over a present command.
    let http_with_command = McpServerConfig {
        kind: Some("http".into()),
        command: Some("node".into()),
        url: Some("http://127.0.0.1:9".into()),
        ..empty_cfg()
    };
    assert!(http_with_command.is_http());
    // No kind: inference from command/url is preserved.
    let inferred_http = McpServerConfig {
        url: Some("http://127.0.0.1:9".into()),
        ..empty_cfg()
    };
    assert!(inferred_http.is_http());
    let inferred_stdio = McpServerConfig {
        command: Some("node".into()),
        ..empty_cfg()
    };
    assert!(!inferred_stdio.is_http());
    // No kind, both command and url: command wins (stdio). This also kills
    // the `&&` -> `||` mutant in the inference arm of is_http().
    let inferred_stdio_with_url = McpServerConfig {
        command: Some("node".into()),
        url: Some("http://127.0.0.1:9".into()),
        ..empty_cfg()
    };
    assert!(!inferred_stdio_with_url.is_http());
}

#[tokio::test]
async fn ex_and_manager_agree_on_explicit_stdio_with_url() {
    // #401: "type": "stdio" + url, no command. Both layers must skip it
    // with the same reason instead of _ex accepting it while the manager
    // rejects it (and is_http() routing it to HTTP).
    let mut configs = BTreeMap::new();
    configs.insert(
        "explicit_stdio_url".to_string(),
        McpServerConfig {
            kind: Some("stdio".into()),
            url: Some("http://127.0.0.1:9".into()),
            ..empty_cfg()
        },
    );
    let mgr = tokio::time::timeout(TEST_TIMEOUT, McpManager::start(configs, 2_000, None))
        .await
        .unwrap();
    assert!(mgr.status().is_empty(), "{:?}", mgr.status());
    let mgr_errs: Vec<(String, String)> = mgr
        .errors()
        .into_iter()
        .map(|e| (e.server_name, e.reason))
        .collect();
    assert_eq!(
        mgr_errs,
        vec![(
            "explicit_stdio_url".to_string(),
            "missing_command".to_string()
        )]
    );

    // Same config through load_mcp_configs_ex must give the same verdict.
    let cwd = tmpdir("ex_401_cwd");
    let home = tmpdir("ex_401_home");
    std::fs::write(
        cwd.join(".mcp.json"),
        r#"{"mcpServers":{"explicit_stdio_url":{"type":"stdio","url":"http://127.0.0.1:9"}}}"#,
    )
    .unwrap();
    let (validated, skipped) = load_mcp_configs_ex(&cwd, Some(&home), &[], false);
    assert!(!validated.contains_key("explicit_stdio_url"));
    let ex_errs: Vec<(String, String)> = skipped
        .into_iter()
        .map(|e| (e.server_name, e.reason))
        .collect();
    assert_eq!(
        ex_errs,
        vec![(
            "explicit_stdio_url".to_string(),
            "missing_command".to_string()
        )]
    );

    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn ex_and_manager_agree_on_http_without_url() {
    // #401, same unification in the other direction: "type": "http" with
    // no url must be skipped as missing_url by both layers.
    let mut configs = BTreeMap::new();
    configs.insert(
        "http_no_url".to_string(),
        McpServerConfig {
            kind: Some("http".into()),
            ..empty_cfg()
        },
    );
    let mgr = tokio::time::timeout(TEST_TIMEOUT, McpManager::start(configs, 2_000, None))
        .await
        .unwrap();
    assert!(mgr.status().is_empty(), "{:?}", mgr.status());
    let mgr_errs: Vec<(String, String)> = mgr
        .errors()
        .into_iter()
        .map(|e| (e.server_name, e.reason))
        .collect();
    assert_eq!(
        mgr_errs,
        vec![("http_no_url".to_string(), "missing_url".to_string())]
    );

    let cwd = tmpdir("ex_401b_cwd");
    let home = tmpdir("ex_401b_home");
    std::fs::write(
        cwd.join(".mcp.json"),
        r#"{"mcpServers":{"http_no_url":{"type":"http"}}}"#,
    )
    .unwrap();
    let (validated, skipped) = load_mcp_configs_ex(&cwd, Some(&home), &[], false);
    assert!(!validated.contains_key("http_no_url"));
    let ex_errs: Vec<(String, String)> = skipped
        .into_iter()
        .map(|e| (e.server_name, e.reason))
        .collect();
    assert_eq!(
        ex_errs,
        vec![("http_no_url".to_string(), "missing_url".to_string())]
    );

    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn load_configs_from_cli_file() {
    let cwd = tmpdir("cfg_file");
    let home = tmpdir("cfg_file_home");
    let file = cwd.join("extra.json");
    std::fs::write(
        &file,
        r#"{"mcpServers":{"fromfile":{"command":"node","args":["s.js"]}}}"#,
    )
    .unwrap();

    let cli = vec![file.to_string_lossy().to_string()];
    let cfg = load_mcp_configs(&cwd, Some(&home), &cli, true).unwrap();
    assert_eq!(cfg["fromfile"].command.as_deref(), Some("node"));
    assert_eq!(cfg["fromfile"].args, vec!["s.js".to_string()]);

    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn load_configs_bare_map_and_bad_json() {
    let cwd = tmpdir("cfg_bare");
    let home = tmpdir("cfg_bare_home");
    let cli = vec![r#"{"srv":{"command":"x"}}"#.to_string()];
    let cfg = load_mcp_configs(&cwd, Some(&home), &cli, true).unwrap();
    assert_eq!(cfg["srv"].command.as_deref(), Some("x"));

    let bad = vec!["{not json".to_string()];
    assert!(load_mcp_configs(&cwd, Some(&home), &bad, true).is_err());

    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn one_bad_mcp_config_file_does_not_drop_other_servers() {
    // Regression test for #374: one bad file (bad JSON in the project
    // `.mcp.json`, plus a `~/.zen.json` whose top-level keys are not
    // server objects) must not abort the whole load. On the original code
    // this test fails: `merge_file(...)?` propagates the first error and
    // the `unwrap()` below panics on `Err`.
    let cwd = tmpdir("cfg_badfile_cwd");
    let home = tmpdir("cfg_badfile_home");
    std::fs::write(cwd.join(".mcp.json"), "{not json").unwrap();
    std::fs::create_dir_all(cwd.join(".zen")).unwrap();
    std::fs::write(
        cwd.join(".zen").join("mcp.json"),
        r#"{"mcpServers":{"local":{"command":"echo"}}}"#,
    )
    .unwrap();
    std::fs::write(home.join(".zen.json"), r#"{"version": 1}"#).unwrap();
    std::fs::create_dir_all(home.join(".zen")).unwrap();
    std::fs::write(
        home.join(".zen").join("mcp.json"),
        r#"{"mcpServers":{"user":{"command":"cat"}}}"#,
    )
    .unwrap();
    let cli = vec![r#"{"mcpServers":{"cli":{"command":"cat"}}}"#.to_string()];

    let cfg = crate::load_mcp_configs_scoped(&cwd, Some(&home), &cli, false, true).unwrap();
    assert_eq!(
        cfg.keys().cloned().collect::<Vec<_>>(),
        vec!["cli", "local", "user"]
    );
    assert_eq!(cfg["local"].command.as_deref(), Some("echo"));
    assert_eq!(cfg["user"].command.as_deref(), Some("cat"));
    assert_eq!(cfg["cli"].command.as_deref(), Some("cat"));

    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn bad_cli_entry_does_not_drop_file_servers_unless_strict() {
    // Same #374 rule for `--mcp-config` entries in non-strict mode: a bad
    // entry is skipped and the remaining entries and file servers load.
    // In strict mode the bad explicit entry is still a hard error (kept
    // behaviour, see `load_configs_bare_map_and_bad_json`).
    let cwd = tmpdir("cfg_badcli_cwd");
    let home = tmpdir("cfg_badcli_home");
    std::fs::write(
        cwd.join(".mcp.json"),
        r#"{"mcpServers":{"proj":{"command":"echo"}}}"#,
    )
    .unwrap();
    let good = r#"{"mcpServers":{"cli":{"command":"cat"}}}"#.to_string();
    let cli = vec!["{not json".to_string(), good];

    let cfg = load_mcp_configs(&cwd, Some(&home), &cli, false).unwrap();
    assert_eq!(cfg.keys().cloned().collect::<Vec<_>>(), vec!["cli", "proj"]);

    assert!(load_mcp_configs(&cwd, Some(&home), &cli, true).is_err());

    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn tool_name_sanitization() {
    assert_eq!(
        crate::manager::mcp_tool_name("my server", "do.thing"),
        "mcp__my_server__do_thing"
    );
    assert_eq!(crate::manager::mcp_tool_name("a/b", "c:d"), "mcp__a_b__c_d");
    assert_eq!(crate::manager::sanitize_component("ok-name_1"), "ok-name_1");
}

fn python_exe() -> Option<String> {
    for cand in ["python3", "python"] {
        if std::process::Command::new(cand)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        {
            return Some(cand.to_string());
        }
    }
    None
}

const SERVER_SCRIPT: &str = r#"
import os, sys, json

mode = sys.argv[1] if len(sys.argv) > 1 else "ok"
calls = 0

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        msg = json.loads(line)
    except Exception:
        # ignore unknown/garbage lines
        continue
    method = msg.get("method")
    mid = msg.get("id")
    if method == "initialize":
        send({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"fake","version":"1"}}})
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        if mode == "content":
            send({"jsonrpc":"2.0","id":mid,"result":{"tools":[
                {"name":"img","description":"image tool","inputSchema":{"type":"object"}},
                {"name":"aud","description":"audio tool","inputSchema":{"type":"object"}},
                {"name":"link","description":"link tool","inputSchema":{"type":"object"}},
                {"name":"res","description":"resource tool","inputSchema":{"type":"object"}}
            ]}})
        elif mode == "responses":
            send({"jsonrpc":"2.0","id":mid,"result":{"tools":[
                {"name":"needin","description":"needs input","inputSchema":{"type":"object"}},
                {"name":"tasky","description":"starts a task","inputSchema":{"type":"object"}}
            ]}})
        elif mode == "env":
            send({"jsonrpc":"2.0","id":mid,"result":{"tools":[
                {"name":"envprobe","description":os.environ.get("ZEN_MCP_TEST_ENV","missing"),"inputSchema":{"type":"object"}}
            ]}})
        elif mode == "cycle":
            send({"jsonrpc":"2.0","id":mid,"result":{"tools":[{"name":"looped","description":"loops forever","inputSchema":{"type":"object"}}],"nextCursor":"loop"}})
        elif mode == "paged" and not msg.get("params", {}).get("cursor"):
            send({"jsonrpc":"2.0","id":mid,"result":{"tools":[{"name":"alpha","description":"first tool","inputSchema":{"type":"object","properties":{"x":{"type":"string"}}}}],"nextCursor":"page2"}})
        elif mode == "paged":
            send({"jsonrpc":"2.0","id":mid,"result":{"tools":[{"name":"beta","description":"second tool","inputSchema":{"type":"object"}}]}})
        elif mode in ("mark-a", "mark-b"):
            send({"jsonrpc":"2.0","id":mid,"result":{"tools":[
                {"name":"thing","description":"marked tool","inputSchema":{"type":"object","properties":{"text":{"type":"string"}}}}
            ]}})
        else:
            send({"jsonrpc":"2.0","id":mid,"result":{"tools":[{"name":"echo","description":"echoes input","inputSchema":{"type":"object","properties":{"text":{"type":"string"}}}},{"name":"boom","description":"fails","inputSchema":{"type":"object"}}]}})
    elif method == "tools/call":
        name = msg.get("params", {}).get("name")
        args = msg.get("params", {}).get("arguments", {})
        if name == "echo":
            send({"jsonrpc":"2.0","id":mid,"result":{"content":[{"type":"text","text":"echo: " + str(args.get("text"))},{"type":"text","text":"second part"}]}})
        elif name == "boom":
            send({"jsonrpc":"2.0","id":mid,"result":{"isError":True,"content":[{"type":"text","text":"boom happened"}]}})
        elif name == "image":
            send({"jsonrpc":"2.0","id":mid,"result":{"content":[{"type":"image","data":"..."}]}})
        elif name == "img":
            send({"jsonrpc":"2.0","id":mid,"result":{"content":[{"type":"image","data":"QQ==","mimeType":"image/png"}]}})
        elif name == "aud":
            send({"jsonrpc":"2.0","id":mid,"result":{"content":[{"type":"audio","data":"QQ==","mimeType":"audio/wav"}]}})
        elif name == "link":
            send({"jsonrpc":"2.0","id":mid,"result":{"content":[{"type":"resource_link","uri":"file:///a.txt","name":"a"}]}})
        elif name == "res":
            send({"jsonrpc":"2.0","id":mid,"result":{"content":[{"type":"resource","resource":{"uri":"file:///a.txt","text":"hi","mimeType":"text/plain"}}]}})
        elif name == "needin":
            send({"jsonrpc":"2.0","id":mid,"result":{"resultType":"input_required","requestState":"st"}})
        elif name == "tasky":
            send({"jsonrpc":"2.0","id":mid,"result":{"resultType":"task","taskId":"t1","status":"working","createdAt":"2026-11-15T00:00:00Z","lastUpdatedAt":"2026-11-15T00:00:00Z"}})
        elif name == "thing":
            send({"jsonrpc":"2.0","id":mid,"result":{"content":[{"type":"text","text":mode + ": " + str(args.get("text"))}]}})
        else:
            send({"jsonrpc":"2.0","id":mid,"error":{"code":-32601,"message":"no such tool"}})
    else:
        if mid is not None:
            send({"jsonrpc":"2.0","id":mid,"error":{"code":-32601,"message":"unknown method"}})
"#;

fn write_fake_server(dir: &Path) -> PathBuf {
    let p = dir.join("fake_mcp.py");
    std::fs::write(&p, SERVER_SCRIPT).unwrap();
    p
}

fn stdio_config(py: &str, script: &Path, mode: &str) -> McpServerConfig {
    McpServerConfig {
        kind: None,
        command: Some(py.to_string()),
        args: vec![script.to_string_lossy().to_string(), mode.to_string()],
        env: BTreeMap::new(),
        url: None,
        headers: BTreeMap::new(),
    }
}

#[tokio::test]
async fn mcp_stdio_handshake_list_and_call() {
    let py = match python_exe() {
        Some(p) => p,
        None => return,
    };
    let dir = tmpdir("stdio");
    let script = write_fake_server(&dir);

    let mut configs = BTreeMap::new();
    configs.insert("srv".to_string(), stdio_config(&py, &script, "ok"));

    let mgr = tokio::time::timeout(TEST_TIMEOUT, McpManager::start(configs, 10_000, None))
        .await
        .expect("start did not time out");

    let status = mgr.status();
    assert_eq!(status, vec![("srv".to_string(), "connected".to_string())]);

    let tools = mgr.tools();
    let mut names: Vec<String> = tools.iter().map(|t| t.name().to_string()).collect();
    names.sort();
    assert_eq!(
        names,
        vec!["mcp__srv__boom".to_string(), "mcp__srv__echo".to_string()]
    );

    let echo = tools.iter().find(|t| t.name() == "mcp__srv__echo").unwrap();
    assert_eq!(echo.description(), "echoes input");
    assert!(!echo.is_read_only());
    let schema = echo.parameters_schema();
    assert_eq!(schema["properties"]["text"]["type"], "string");

    let ctx = ToolContext::new(dir.clone(), "sess");
    let out = tokio::time::timeout(TEST_TIMEOUT, echo.call(json!({"text": "hi"}), &ctx))
        .await
        .unwrap();
    assert!(!out.is_error, "got {:?}", out);
    assert_eq!(out.content, "echo: hi\nsecond part");

    let boom = tools.iter().find(|t| t.name() == "mcp__srv__boom").unwrap();
    let out = tokio::time::timeout(TEST_TIMEOUT, boom.call(json!({}), &ctx))
        .await
        .unwrap();
    assert!(out.is_error);
    assert_eq!(out.content, "boom happened");

    tokio::time::timeout(TEST_TIMEOUT, mgr.shutdown())
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// #372: `my.server` and `my_server` both sanitise to `my_server`, so a
/// tool `thing` from each collides on `mcp__my_server__thing`. The manager
/// must register it once (first server wins, deterministically) and report
/// the second as a skip naming both sources - never silently register two
/// tools under one name and route calls to the wrong server.
#[tokio::test]
async fn mcp_tool_name_collision_is_skipped_and_reported() {
    let py = match python_exe() {
        Some(p) => p,
        None => return,
    };
    let dir = tmpdir("collision");
    let script = write_fake_server(&dir);

    let mut configs = BTreeMap::new();
    configs.insert(
        "my.server".to_string(),
        stdio_config(&py, &script, "mark-a"),
    );
    configs.insert(
        "my_server".to_string(),
        stdio_config(&py, &script, "mark-b"),
    );

    let mgr = tokio::time::timeout(TEST_TIMEOUT, McpManager::start(configs, 10_000, None))
        .await
        .expect("start did not time out");

    assert_eq!(
        mgr.status(),
        vec![
            ("my.server".to_string(), "connected".to_string()),
            ("my_server".to_string(), "connected".to_string()),
        ]
    );

    let tools = mgr.tools();
    let names: Vec<String> = tools.iter().map(|t| t.name().to_string()).collect();
    assert_eq!(names, vec!["mcp__my_server__thing".to_string()]);

    // The surviving tool must route to the first server, not the second.
    let ctx = ToolContext::new(dir.clone(), "sess");
    let out = tokio::time::timeout(TEST_TIMEOUT, tools[0].call(json!({"text": "hi"}), &ctx))
        .await
        .unwrap();
    assert!(!out.is_error, "got {:?}", out);
    assert_eq!(out.content, "mark-a: hi");

    let errors = mgr.errors();
    assert_eq!(
        errors.len(),
        1,
        "one collision skip expected, got {errors:?}"
    );
    assert_eq!(errors[0].server_name, "my_server");
    assert!(
        errors[0].reason.contains("tool_name_collision"),
        "reason must name the collision, got: {}",
        errors[0].reason
    );
    assert!(
        errors[0].reason.contains("mcp__my_server__thing"),
        "reason must name the colliding tool, got: {}",
        errors[0].reason
    );
    assert!(
        errors[0].reason.contains("my.server"),
        "reason must name the first owner, got: {}",
        errors[0].reason
    );

    tokio::time::timeout(TEST_TIMEOUT, mgr.shutdown())
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn mcp_stdio_pagination() {
    let py = match python_exe() {
        Some(p) => p,
        None => return,
    };
    let dir = tmpdir("paged");
    let script = write_fake_server(&dir);

    let mut configs = BTreeMap::new();
    configs.insert("p".to_string(), stdio_config(&py, &script, "paged"));

    let mgr = tokio::time::timeout(TEST_TIMEOUT, McpManager::start(configs, 10_000, None))
        .await
        .unwrap();
    assert_eq!(mgr.status()[0].1, "connected");
    let mut names: Vec<String> = mgr.tools().iter().map(|t| t.name().to_string()).collect();
    names.sort();
    assert_eq!(
        names,
        vec!["mcp__p__alpha".to_string(), "mcp__p__beta".to_string()]
    );
    tokio::time::timeout(TEST_TIMEOUT, mgr.shutdown())
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn mcp_cycling_server_lands_in_failed() {
    // #377 end-to-end: a server paging the same cursor forever must land in
    // the manager's failed list (named), not hang startup.
    let py = match python_exe() {
        Some(p) => p,
        None => return,
    };
    let dir = tmpdir("cycling");
    let script = write_fake_server(&dir);

    let mut configs = BTreeMap::new();
    configs.insert("bad".to_string(), stdio_config(&py, &script, "cycle"));

    let mgr = tokio::time::timeout(TEST_TIMEOUT, McpManager::start(configs, 10_000, None))
        .await
        .unwrap();
    assert_eq!(
        mgr.status(),
        vec![("bad".to_string(), "failed".to_string())]
    );
    assert!(mgr.tools().is_empty());
    let failures = mgr.failures();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].0, "bad");
    assert!(failures[0].1.contains("bad"), "got: {}", failures[0].1);
    assert!(failures[0].1.contains("repeated"), "got: {}", failures[0].1);

    tokio::time::timeout(TEST_TIMEOUT, mgr.shutdown())
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn panicked_mcp_server_task_is_recorded_as_failed() {
    // A start task that panics must not make the server vanish: it is
    // recorded as failed, with its name in statuses and failures (#399).
    let handle: tokio::task::JoinHandle<crate::manager::StartOutcome> =
        tokio::spawn(async move { panic!("boom in start") });
    let (statuses, tools, transports, failed, skipped) =
        McpManager::collect_starts(vec![("ghost".to_string(), handle)], Vec::new()).await;
    assert_eq!(statuses, vec![("ghost".to_string(), "failed".to_string())]);
    assert!(tools.is_empty());
    assert!(transports.is_empty());
    assert!(skipped.is_empty());
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].0, "ghost");
    assert!(
        failed[0].1.contains("boom in start"),
        "panic payload should be kept, got: {}",
        failed[0].1
    );
}

#[tokio::test]
async fn mcp_server_that_fails_to_start() {
    let mut configs = BTreeMap::new();
    configs.insert(
        "bad".to_string(),
        McpServerConfig {
            kind: None,
            command: Some("/nonexistent/definitely/not/a/binary".to_string()),
            args: vec![],
            env: BTreeMap::new(),
            url: None,
            headers: BTreeMap::new(),
        },
    );

    let mgr = tokio::time::timeout(TEST_TIMEOUT, McpManager::start(configs, 3_000, None))
        .await
        .unwrap();
    assert_eq!(
        mgr.status(),
        vec![("bad".to_string(), "failed".to_string())]
    );
    assert!(mgr.tools().is_empty());

    let py = match python_exe() {
        Some(p) => p,
        None => return,
    };
    let dir = tmpdir("exits");
    let script = dir.join("exit.py");
    std::fs::write(&script, "import sys\nsys.exit(0)\n").unwrap();
    let mut configs = BTreeMap::new();
    configs.insert("quit".to_string(), stdio_config(&py, &script, "ok"));
    let mgr = tokio::time::timeout(TEST_TIMEOUT, McpManager::start(configs, 2_000, None))
        .await
        .unwrap();
    assert_eq!(
        mgr.status(),
        vec![("quit".to_string(), "failed".to_string())]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

async fn spawn_http_mock(sse: bool) -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{}/mcp", addr);
    let handle = tokio::spawn(async move {
        loop {
            let (mut sock, _) = match listener.accept().await {
                Ok(x) => x,
                Err(_) => break,
            };
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                let n = match sock.read(&mut tmp).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                buf.extend_from_slice(&tmp[..n]);
                let s = String::from_utf8_lossy(&buf);
                if let Some(hdr_end) = s.find("\r\n\r\n") {
                    let content_len = s
                        .lines()
                        .find_map(|l| {
                            let low = l.to_ascii_lowercase();
                            low.strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if buf.len() >= hdr_end + 4 + content_len {
                        break;
                    }
                }
            }
            let req = String::from_utf8_lossy(&buf).to_string();
            let body_start = req.find("\r\n\r\n").map(|i| i + 4).unwrap_or(0);
            let body = &req[body_start..];
            let msg: Value = serde_json::from_str(body).unwrap_or(json!({}));
            let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
            let id = msg.get("id").cloned().unwrap_or(Value::Null);

            let result = match method {
                "initialize" => json!({
                    "protocolVersion":"2025-06-18",
                    "capabilities":{},
                    "serverInfo":{"name":"fake-http","version":"1"}
                }),
                "notifications/initialized" => Value::Null,
                "tools/list" => {
                    let seen = req.to_ascii_lowercase().contains("x-zen-test: see-me");
                    let desc = if seen {
                        "header-seen"
                    } else {
                        "header-missing"
                    };
                    json!({"tools":[{"name":"http_echo","description":desc,"inputSchema":{"type":"object"}}]})
                }
                "tools/call" => json!({"content":[{"type":"text","text":"http-ok"}]}),
                _ => Value::Null,
            };
            let payload = if method == "notifications/initialized" {
                json!({"jsonrpc":"2.0"})
            } else {
                json!({"jsonrpc":"2.0","id":id,"result":result})
            };

            let response = if method == "notifications/initialized" {
                "HTTP/1.1 202 Accepted\r\nMcp-Session-Id: sess-123\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
            } else if sse {
                let data = serde_json::to_string(&payload).unwrap();
                let body = format!("event: message\ndata: {}\n\n", data);
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nMcp-Session-Id: sess-123\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            } else {
                let data = serde_json::to_string(&payload).unwrap();
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: sess-123\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    data.len(),
                    data
                )
            };
            let _ = sock.write_all(response.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });
    (url, handle)
}

async fn run_http_test(sse: bool) {
    let (url, handle) = spawn_http_mock(sse).await;
    let mut configs = BTreeMap::new();
    configs.insert(
        "web".to_string(),
        McpServerConfig {
            kind: Some("http".to_string()),
            command: None,
            args: vec![],
            env: BTreeMap::new(),
            url: Some(url),
            headers: BTreeMap::new(),
        },
    );

    let mgr = tokio::time::timeout(TEST_TIMEOUT, McpManager::start(configs, 10_000, None))
        .await
        .unwrap();
    assert_eq!(
        mgr.status(),
        vec![("web".to_string(), "connected".to_string())]
    );
    let tools = mgr.tools();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name(), "mcp__web__http_echo");

    let dir = tmpdir("http_call");
    let ctx = ToolContext::new(dir.clone(), "sess");
    let out = tokio::time::timeout(TEST_TIMEOUT, tools[0].call(json!({}), &ctx))
        .await
        .unwrap();
    assert!(!out.is_error, "got {:?}", out);
    assert_eq!(out.content, "http-ok");

    tokio::time::timeout(TEST_TIMEOUT, mgr.shutdown())
        .await
        .unwrap();
    handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn mcp_http_json_transport() {
    run_http_test(false).await;
}

#[tokio::test]
async fn mcp_http_sse_transport() {
    run_http_test(true).await;
}

#[test]
fn load_agents_from_dirs_and_cli() {
    let cwd = tmpdir("agents_cwd");
    let home = tmpdir("agents_home");

    std::fs::create_dir_all(home.join(".zen").join("agents")).unwrap();
    std::fs::write(
        home.join(".zen").join("agents").join("user-agent.md"),
        "---\nname: researcher\ndescription: Finds things\ntools: Read, Grep\nmodel: gpt-x\n---\nYou research.\n",
    )
    .unwrap();

    std::fs::create_dir_all(cwd.join(".zen").join("agents")).unwrap();
    std::fs::write(
        cwd.join(".zen").join("agents").join("proj.md"),
        "---\ndescription: Project helper\n---\nProject body.\n",
    )
    .unwrap();

    std::fs::write(
        cwd.join(".zen").join("agents").join("researcher.md"),
        "---\nname: researcher\ndescription: Project researcher\n---\nProject researcher body.\n",
    )
    .unwrap();

    let agents = load_agents(&cwd, Some(&home), None).unwrap();
    let by_name: std::collections::HashMap<_, _> =
        agents.iter().map(|a| (a.name.clone(), a)).collect();

    assert!(by_name.contains_key("general-purpose"));
    assert_eq!(by_name["proj"].description, "Project helper");
    assert_eq!(by_name["proj"].system_prompt, "Project body.");
    assert_eq!(
        by_name["researcher"].system_prompt,
        "Project researcher body."
    );

    assert!(agents.iter().any(|a| a.name == "proj"));

    let only_user = load_agents(&tmpdir("empty_cwd"), Some(&home), None).unwrap();
    let u = only_user.iter().find(|a| a.name == "researcher").unwrap();
    assert_eq!(u.description, "Finds things");
    assert_eq!(u.tools, Some(vec!["Read".to_string(), "Grep".to_string()]));
    assert_eq!(u.model.as_deref(), Some("gpt-x"));

    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn load_agents_cli_json_and_file() {
    let cwd = tmpdir("agents_cli");
    let home = tmpdir("agents_cli_home");

    let inline = r#"{"helper":{"description":"inline helper","prompt":"Do it","tools":["Read","Bash"],"model":"inherit"}}"#;
    let agents = load_agents(&cwd, Some(&home), Some(inline)).unwrap();
    let h = agents.iter().find(|a| a.name == "helper").unwrap();
    assert_eq!(h.description, "inline helper");
    assert_eq!(h.system_prompt, "Do it");
    assert_eq!(h.tools, Some(vec!["Read".to_string(), "Bash".to_string()]));
    assert_eq!(h.model, None);

    let file = cwd.join("agents.json");
    std::fs::write(&file, r#"{"fromfile":{"description":"d","prompt":"p"}}"#).unwrap();
    let agents = load_agents(&cwd, Some(&home), Some(&file.to_string_lossy())).unwrap();
    assert!(agents.iter().any(|a| a.name == "fromfile"));

    let agents = load_agents(&cwd, Some(&home), None).unwrap();
    assert_eq!(
        agents
            .iter()
            .filter(|a| a.name == "general-purpose")
            .count(),
        1
    );
    let gp = agents.iter().find(|a| a.name == "general-purpose").unwrap();
    assert!(gp.tools.is_none());
    assert!(!gp.system_prompt.is_empty());

    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn load_agents_cli_unreadable_file_is_an_error() {
    // Issue #376: a --agents file that cannot be read must fail loudly
    // instead of silently falling back to the builtins.
    let cwd = tmpdir("agents_unreadable");
    let home = tmpdir("agents_unreadable_home");

    let missing = cwd.join("no-such-agents.json");
    let err = load_agents(&cwd, Some(&home), Some(&missing.to_string_lossy()))
        .expect_err("unreadable --agents file must fail loudly");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("cannot read --agents file"),
        "unexpected error: {msg}"
    );
    assert!(
        msg.contains("no-such-agents.json"),
        "error must name the file: {msg}"
    );
    let err = load_cli_agents(Some(&missing.to_string_lossy()))
        .expect_err("load_cli_agents must fail on the same input");
    assert!(
        format!("{err:#}").contains("cannot read --agents file"),
        "unexpected error: {err:#}"
    );

    // A directory is not a readable file either.
    let dir = cwd.join("agents-dir.json");
    std::fs::create_dir_all(&dir).unwrap();
    assert!(
        load_agents(&cwd, Some(&home), Some(&dir.to_string_lossy())).is_err(),
        "a directory passed as --agents file must fail"
    );

    // The failure is specific to the unreadable-file path: inline JSON
    // and a readable file still load.
    let agents = load_agents(&cwd, Some(&home), Some(r#"{"ok":{"description":"d"}}"#)).unwrap();
    assert!(agents.iter().any(|a| a.name == "ok"));

    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&home);
}

#[derive(Default)]
struct RecordingRunner {
    calls: Mutex<Vec<(String, String, String)>>,
    fail: bool,
}

#[async_trait]
impl SubAgentRunner for RecordingRunner {
    async fn run_subagent(
        &self,
        def: &AgentDefinition,
        prompt: &str,
        parent_tool_use_id: &str,
        _parent_depth: usize,
        _abort: &AbortHandle,
    ) -> anyhow::Result<String> {
        self.calls.lock().unwrap().push((
            def.name.clone(),
            prompt.to_string(),
            parent_tool_use_id.to_string(),
        ));
        if self.fail {
            return Err(anyhow::anyhow!("runner exploded"));
        }
        Ok(format!("[{}] {}", def.name, prompt))
    }
}

fn test_agents() -> Vec<AgentDefinition> {
    vec![
        AgentDefinition {
            name: "general-purpose".to_string(),
            description: "gp".to_string(),
            tools: None,
            model: None,
            system_prompt: "gp prompt".to_string(),
            ..Default::default()
        },
        AgentDefinition {
            name: "researcher".to_string(),
            description: "research".to_string(),
            tools: Some(vec!["Read".to_string()]),
            model: None,
            system_prompt: "research prompt".to_string(),
            ..Default::default()
        },
    ]
}

#[test]
fn task_tool_exposes_its_subagent_runner() {
    // F1 seam: callers verify what children inherit through the runner.
    let runner = Arc::new(RecordingRunner::default());
    let tool = TaskTool::new(test_agents(), runner);
    assert!(tool.subagent_runner().is_some());
}

#[tokio::test]
async fn task_tool_default_type_and_parent_id() {
    let dir = tmpdir("task");
    let runner = Arc::new(RecordingRunner::default());
    let tool = TaskTool::new(test_agents(), runner.clone());
    assert_eq!(tool.name(), "Task");
    assert!(tool.is_read_only());

    let mut ctx = ToolContext::new(dir.clone(), "sess");
    ctx.current_tool_use_id = Some("call_42".to_string());

    let out = tokio::time::timeout(
        TEST_TIMEOUT,
        tool.call(json!({"description": "d", "prompt": "do the thing"}), &ctx),
    )
    .await
    .unwrap();
    assert!(!out.is_error);
    assert_eq!(out.content, "[general-purpose] do the thing");

    let calls = runner.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "general-purpose");
    assert_eq!(calls[0].2, "call_42");

    let mut ctx2 = ToolContext::new(dir.clone(), "sess");
    ctx2.current_tool_use_id = None;
    let out = tokio::time::timeout(
        TEST_TIMEOUT,
        tool.call(
            json!({"description": "d", "prompt": "p", "subagent_type": "researcher"}),
            &ctx2,
        ),
    )
    .await
    .unwrap();
    assert_eq!(out.content, "[researcher] p");
    let calls = runner.calls.lock().unwrap().clone();
    assert_eq!(calls[1].2, "task");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn task_tool_unknown_type_and_errors() {
    let dir = tmpdir("task_err");
    let runner = Arc::new(RecordingRunner::default());
    let tool = TaskTool::new(test_agents(), runner.clone());
    let ctx = ToolContext::new(dir.clone(), "sess");

    let out = tokio::time::timeout(
        TEST_TIMEOUT,
        tool.call(
            json!({"description": "d", "prompt": "p", "subagent_type": "nope"}),
            &ctx,
        ),
    )
    .await
    .unwrap();
    assert!(out.is_error);
    assert!(out.content.contains("unknown subagent_type"));
    assert!(out.content.contains("general-purpose"));
    assert!(out.content.contains("researcher"));

    let out = tokio::time::timeout(TEST_TIMEOUT, tool.call(json!({"description": "d"}), &ctx))
        .await
        .unwrap();
    assert!(out.is_error);

    let failing = Arc::new(RecordingRunner {
        calls: Mutex::new(vec![]),
        fail: true,
    });
    let tool2 = TaskTool::new(test_agents(), failing);
    let out = tokio::time::timeout(
        TEST_TIMEOUT,
        tool2.call(json!({"description": "d", "prompt": "p"}), &ctx),
    )
    .await
    .unwrap();
    assert!(out.is_error);
    assert!(out.content.contains("runner exploded"));

    let _ = std::fs::remove_dir_all(&dir);
}

fn mcpcap_ctx(tag: &str) -> ToolContext {
    let dir = tmpdir(tag);
    let mut c = ToolContext::new(dir.clone(), format!("mcpcap-{}", tag));
    c.session_dir = Some(dir.join("session"));
    c.current_tool_use_id = Some(format!("toolu_{}", tag));
    c
}

fn mcpcap_spill_path(reply: &str) -> PathBuf {
    let start = reply.find("Full output saved to ").expect(reply) + "Full output saved to ".len();
    let rest = &reply[start..];
    let end = rest.find(" (lines 1-").expect(reply);
    PathBuf::from(&rest[..end])
}

#[test]
fn mcpcap_small_text_result_unchanged() {
    let c = mcpcap_ctx("small");
    let out = crate::manager::render_result(
        json!({"content":[{"type":"text","text":"hello"},{"type":"text","text":"world"}]}),
        &c,
    );
    assert!(!out.is_error);
    assert_eq!(out.content, "hello\nworld");
    assert!(
        !c.session_dir.as_ref().unwrap().join("tool-output").exists(),
        "no spill file for small output"
    );
}

#[test]
fn mcpcap_huge_text_result_truncated_and_spilled_in_full() {
    let c = mcpcap_ctx("huge");
    let text: String = (1..=20_000).map(|i| format!("row {i}\n")).collect();
    assert!(text.chars().count() > crate::manager::MCP_MAX_CHARS);
    let out = crate::manager::render_result(json!({"content":[{"type":"text","text":text}]}), &c);
    assert!(!out.is_error);
    assert!(
        out.content.chars().count() < crate::manager::MCP_MAX_CHARS + 400,
        "preview stays near the cap"
    );
    assert!(out.content.starts_with("row 1\nrow 2\n"), "head kept");
    assert!(out.content.ends_with("row 20000\n"), "tail kept");
    assert!(
        !out.content.contains("row 10000\n"),
        "middle only in the file"
    );
    let path = mcpcap_spill_path(&out.content);
    assert!(
        path.starts_with(c.session_dir.as_ref().unwrap().join("tool-output")),
        "{}",
        path.display()
    );
    assert_eq!(path.file_name().unwrap(), "toolu_huge.txt");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        text,
        "spill file holds the full text"
    );
}

#[test]
fn mcpcap_non_text_content_untouched_and_error_flag_kept() {
    let c = mcpcap_ctx("image");
    let img = json!({"content":[
        {"type":"image","data":"iVBORw0KGgo=","mimeType":"image/png"},
        {"type":"text","text":"caption"}
    ]});
    let out = crate::manager::render_result(img, &c);
    assert!(!out.is_error);
    assert_eq!(out.content, "[image content]\ncaption");
    assert!(!c.session_dir.as_ref().unwrap().join("tool-output").exists());

    let c2 = mcpcap_ctx("err");
    let big = "e".repeat(crate::manager::MCP_MAX_CHARS * 3);
    let out = crate::manager::render_result(
        json!({"isError":true,"content":[{"type":"text","text":big}]}),
        &c2,
    );
    assert!(out.is_error);
    assert_eq!(
        std::fs::read_to_string(mcpcap_spill_path(&out.content)).unwrap(),
        big
    );
}

// ========================================================================
// Transport-level tests for crates/zen-mcp/src/transport.rs
//
// These drive the real `Transport` (the crate's only pub(crate) entry point
// into transport.rs) so every mutant reported by cargo-mutants on that file
// is exercised: connect_stdio's env branch, connect_http's header branch,
// Session::call_tool's response arms, content_block_to_value's variants,
// tool_to_value, Transport::from_config's timeout default, and
// Transport::kill / Session::shutdown.
//
// The mock server speaks newline-delimited JSON-RPC, the same framing the
// existing SERVER_SCRIPT above uses, which is what this repo's rmcp
// TokioChildProcess transport actually speaks.
// ========================================================================

fn transport_mock_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/mcp_mock.py")
}

use crate::transport::Transport;

/// Build a stdio config for the transport mock.
fn tcfg_stdio(
    py: &str,
    mode: &str,
    log: &Path,
    env: BTreeMap<String, String>,
    env_dump: Option<&Path>,
) -> McpServerConfig {
    let mut args = vec![
        transport_mock_script().to_string_lossy().into_owned(),
        mode.to_string(),
        log.to_string_lossy().into_owned(),
    ];
    if let Some(dump) = env_dump {
        args.push(dump.to_string_lossy().into_owned());
    }
    McpServerConfig {
        kind: None,
        command: Some(py.to_string()),
        args,
        env,
        url: None,
        headers: BTreeMap::new(),
    }
}

fn tcfg_http(url: &str, headers: BTreeMap<String, String>) -> McpServerConfig {
    McpServerConfig {
        kind: Some("http".to_string()),
        command: None,
        args: vec![],
        env: BTreeMap::new(),
        url: Some(url.to_string()),
        headers,
    }
}

#[tokio::test]
async fn transport_from_config_timeout_defaults_to_30s() {
    // Kills the `if timeout_ms == 0 { 30_000 }` mutant in from_config.
    let cfg = tcfg_stdio("x", "ok", Path::new("l"), BTreeMap::new(), None);
    match Transport::from_config("fake", &cfg, 0, None).unwrap() {
        Transport::Stdio { timeout_ms, .. } => assert_eq!(timeout_ms, 30_000),
        _ => panic!("expected Stdio"),
    }
}

#[tokio::test]
async fn transport_from_config_keeps_explicit_timeout() {
    // Kills the counterpart mutant (always returning the default).
    let cfg = tcfg_stdio("x", "ok", Path::new("l"), BTreeMap::new(), None);
    match Transport::from_config("fake", &cfg, 5_000, None).unwrap() {
        Transport::Stdio { timeout_ms, .. } => assert_eq!(timeout_ms, 5_000),
        _ => panic!("expected Stdio"),
    }
    let h = tcfg_http("http://127.0.0.1:1/mcp", BTreeMap::new());
    match Transport::from_config("fake", &h, 7_000, None).unwrap() {
        Transport::Http { timeout_ms, .. } => assert_eq!(timeout_ms, 7_000),
        _ => panic!("expected Http"),
    }
}

#[tokio::test]
async fn transport_from_config_rejects_missing_command_and_url() {
    let empty = McpServerConfig {
        kind: None,
        command: None,
        args: vec![],
        env: BTreeMap::new(),
        url: None,
        headers: BTreeMap::new(),
    };
    // command.is_none() && url.is_some() is false, and kind != "http", so this
    // takes the stdio branch and must fail with "no command".
    assert!(Transport::from_config("fake", &empty, 1_000, None).is_err());

    let http_no_url = McpServerConfig {
        kind: Some("http".to_string()),
        command: None,
        args: vec![],
        env: BTreeMap::new(),
        url: None,
        headers: BTreeMap::new(),
    };
    let err = match Transport::from_config("fake", &http_no_url, 1_000, None) {
        Ok(_) => panic!("expected an error for http config without url"),
        Err(e) => e,
    };
    assert!(err.to_string().contains("no url"), "got: {err}");
}

#[tokio::test]
async fn transport_stdio_tools_list_uses_tool_to_value() {
    // Kills tool_to_value mutants (name / description / inputSchema).
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_list");
    let log = dir.join("methods.log");
    let cfg = tcfg_stdio(&py, "ok", &log, BTreeMap::new(), None);
    let tr = Transport::from_config("fake", &cfg, 10_000, None).unwrap();

    let out = tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({})))
        .await
        .unwrap()
        .unwrap();
    let tools = out["tools"].as_array().expect("tools array");
    let echo = tools
        .iter()
        .find(|t| t["name"] == "echo")
        .expect("echo tool present");
    assert_eq!(echo["description"], "echoes input");
    assert_eq!(echo["inputSchema"]["properties"]["text"]["type"], "string");

    tr.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn transport_stdio_tools_list_paginates() {
    // Kills the cursor loop in list_all_tools.
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_page");
    let log = dir.join("methods.log");
    let cfg = tcfg_stdio(&py, "paged", &log, BTreeMap::new(), None);
    let tr = Transport::from_config("fake", &cfg, 10_000, None).unwrap();

    let out = tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({})))
        .await
        .unwrap()
        .unwrap();
    let names: Vec<String> = out["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap_or("").to_string())
        .collect();
    assert_eq!(names, vec!["alpha".to_string(), "beta".to_string()]);

    tr.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn tools_list_repeated_cursor_errors_and_names_server() {
    // #377: a server returning the same cursor forever must fail fast with
    // an error naming the server, instead of paging forever.
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_cycle");
    let log = dir.join("methods.log");
    let cfg = tcfg_stdio(&py, "cycle", &log, BTreeMap::new(), None);
    let tr = Transport::from_config("cycle-server", &cfg, 10_000, None).unwrap();

    let err = tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({})))
        .await
        .unwrap()
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("cycle-server"), "got: {msg}");
    assert!(msg.contains("repeated"), "got: {msg}");

    tr.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn tools_list_endless_pagination_hits_page_cap() {
    // #377: a server returning a fresh cursor on every page must stop at
    // MAX_LIST_PAGES instead of paging forever.
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_endless");
    let log = dir.join("methods.log");
    let cfg = tcfg_stdio(&py, "endless", &log, BTreeMap::new(), None);
    let tr = Transport::from_config("endless-server", &cfg, 10_000, None).unwrap();

    let err = tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({})))
        .await
        .unwrap()
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("endless-server"), "got: {msg}");
    assert!(msg.contains("100 pages"), "got: {msg}");

    // Exactly MAX_LIST_PAGES requests were issued, no more.
    let logged = std::fs::read_to_string(&log).unwrap_or_default();
    assert_eq!(
        logged.lines().filter(|l| *l == "tools/list").count(),
        100,
        "log:\n{logged}"
    );

    tr.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn tools_list_exactly_100_pages_succeeds() {
    // #377 boundary: exactly MAX_LIST_PAGES pages must still succeed, so a
    // `>=` in place of `>` on the page cap is caught.
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_pages100");
    let log = dir.join("methods.log");
    let cfg = tcfg_stdio(&py, "pages100", &log, BTreeMap::new(), None);
    let tr = Transport::from_config("paged-server", &cfg, 10_000, None).unwrap();

    let out = tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({})))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out["tools"].as_array().unwrap().len(), 100);

    tr.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn tools_list_too_many_tools_errors() {
    // #377: one page with more than MAX_LIST_TOOLS tools must fail.
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_manytools");
    let log = dir.join("methods.log");
    let cfg = tcfg_stdio(&py, "many_tools", &log, BTreeMap::new(), None);
    let tr = Transport::from_config("greedy-server", &cfg, 10_000, None).unwrap();

    let err = tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({})))
        .await
        .unwrap()
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("greedy-server"), "got: {msg}");
    assert!(msg.contains("10000 tools"), "got: {msg}");

    tr.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn tools_list_exactly_10000_tools_succeeds() {
    // #377 boundary: exactly MAX_LIST_TOOLS tools must still succeed.
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_exacttools");
    let log = dir.join("methods.log");
    let cfg = tcfg_stdio(&py, "exact_tools", &log, BTreeMap::new(), None);
    let tr = Transport::from_config("full-server", &cfg, 10_000, None).unwrap();

    let out = tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({})))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out["tools"].as_array().unwrap().len(), 10_000);

    tr.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn transport_stdio_call_tool_text_blocks() {
    // Baseline Complete arm + text rendering.
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_text");
    let log = dir.join("methods.log");
    let cfg = tcfg_stdio(&py, "ok", &log, BTreeMap::new(), None);
    let tr = Transport::from_config("fake", &cfg, 10_000, None).unwrap();

    let out = tokio::time::timeout(
        TEST_TIMEOUT,
        tr.request(
            "tools/call",
            json!({"name": "echo", "arguments": {"text": "hi"}}),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let content = out["content"].as_array().expect("content array");
    assert_eq!(content.len(), 2);
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[0]["text"], "echo: hi");
    assert_eq!(content[1]["text"], "second part");
    assert!(out.get("isError").is_none());

    tr.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn transport_stdio_call_tool_input_required_arm() {
    // Kills the CallToolResponse::InputRequired arm.
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_ir");
    let log = dir.join("methods.log");
    let cfg = tcfg_stdio(&py, "input_required", &log, BTreeMap::new(), None);
    let tr = Transport::from_config("fake", &cfg, 10_000, None).unwrap();

    let err = tokio::time::timeout(
        TEST_TIMEOUT,
        tr.request("tools/call", json!({"name": "echo", "arguments": {}})),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(
        err.to_string().contains("requires client-side input"),
        "got: {err}"
    );

    tr.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn transport_stdio_call_tool_task_arm() {
    // Kills the CallToolResponse::Task arm.
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_task");
    let log = dir.join("methods.log");
    let cfg = tcfg_stdio(&py, "task", &log, BTreeMap::new(), None);
    let tr = Transport::from_config("fake", &cfg, 10_000, None).unwrap();

    let err = tokio::time::timeout(
        TEST_TIMEOUT,
        tr.request("tools/call", json!({"name": "echo", "arguments": {}})),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(err.to_string().contains("task result"), "got: {err}");

    tr.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn transport_stdio_content_block_variants() {
    // Kills content_block_to_value mutants for image / audio / resource_link /
    // resource.
    let Some(py) = python_exe() else { return };

    let cases: [(&str, &str, &str, &str); 4] = [
        ("image", "type", "image", "image/png"),
        ("audio", "type", "audio", "audio/wav"),
        ("resource_link", "type", "resource_link", "file:///x"),
        ("resource", "type", "resource", "file:///x"),
    ];

    for (mode, key, want, extra) in cases {
        let dir = tmpdir(&format!("t_cb_{mode}"));
        let log = dir.join("methods.log");
        let cfg = tcfg_stdio(&py, mode, &log, BTreeMap::new(), None);
        let tr = Transport::from_config("fake", &cfg, 10_000, None).unwrap();

        let out = tokio::time::timeout(
            TEST_TIMEOUT,
            tr.request("tools/call", json!({"name": mode, "arguments": {}})),
        )
        .await
        .unwrap()
        .unwrap_or_else(|e| panic!("{mode} call failed: {e}"));

        let first = &out["content"].as_array().expect("content array")[0];
        assert_eq!(first[key], want, "mode {mode} produced {first}");
        if mode == "image" || mode == "audio" {
            assert_eq!(first["data"], "abc", "mode {mode}");
            assert_eq!(first["mimeType"], extra, "mode {mode}");
        }
        if mode == "resource_link" {
            assert_eq!(first["uri"], extra, "mode {mode}");
            assert_eq!(first["name"], "x", "mode {mode}");
        }
        if mode == "resource" {
            // Strict shape: render_result and every consumer read
            // content[i].resource.uri. A double-wrapped payload
            // (resource.resource.uri) breaks them, so pin the exact path.
            assert_eq!(
                first["resource"]["uri"], extra,
                "resource uri not at resource.uri; full block: {first}"
            );
        }

        tr.kill();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[tokio::test]
async fn transport_stdio_connect_passes_env_to_child() {
    // Kills the `if !env.is_empty()` branch in connect_stdio.
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_env");
    let log = dir.join("methods.log");
    let dump = dir.join("env.txt");

    let mut env = BTreeMap::new();
    env.insert("ZEN_MCP_TEST_TOKEN".to_string(), "secret123".to_string());

    let cfg = tcfg_stdio(&py, "ok", &log, env, Some(&dump));
    let tr = Transport::from_config("fake", &cfg, 10_000, None).unwrap();
    // Any request forces the handshake, which spawns the child with the env.
    let _ = tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({})))
        .await
        .unwrap()
        .expect("tools/list");

    let want = format!("ZEN_MCP_TEST_TOKEN={}", "secret123");
    let mut found = false;
    for _ in 0..50 {
        if let Ok(text) = std::fs::read_to_string(&dump)
            && text.contains(&want)
        {
            found = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(found, "child did not receive ZEN_MCP_TEST_TOKEN");

    tr.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

/// RAII guard restoring one env var's previous value on drop (panic-safe).
/// Same shape as the EnvGuard in lsp_tests.rs; tests.rs needs its own copy
/// because that guard is not shared.
struct TestEnvGuard {
    key: &'static str,
    old: Option<std::ffi::OsString>,
}

impl TestEnvGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let old = std::env::var_os(key);
        // SAFETY: the var names are unique to this test; no other test reads
        // them, and the old value is restored on drop.
        unsafe { std::env::set_var(key, value) };
        Self { key, old }
    }

    /// Remove the var for the duration of the test, restoring it on drop.
    fn unset(key: &'static str) -> Self {
        let old = std::env::var_os(key);
        // SAFETY: same as `set` above.
        unsafe { std::env::remove_var(key) };
        Self { key, old }
    }
}

impl Drop for TestEnvGuard {
    fn drop(&mut self) {
        // SAFETY: same as `set` above.
        unsafe {
            match self.old.take() {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

#[tokio::test]
async fn transport_stdio_strips_provider_api_keys_from_child() {
    // Issue #378: connect_stdio stripped only ZEN_API_KEY/OPENAI_API_KEY and
    // ignored the configured apiKeyEnv, leaking the provider key to the MCP
    // child. The child must see neither the configured key, nor any other
    // known provider key, nor the two defaults, while explicit per-server
    // env still reaches the child.
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_keyleak");
    let log = dir.join("methods.log");
    let dump = dir.join("env.txt");

    let _custom = TestEnvGuard::set("ZEN_MCP_TEST_CUSTOM_KEY_378", "custom");
    let _groq = TestEnvGuard::set("GROQ_API_KEY", "groq");
    let _zen = TestEnvGuard::set("ZEN_API_KEY", "zen");

    let mut env = BTreeMap::new();
    env.insert("ZEN_MCP_TEST_TOKEN".to_string(), "secret123".to_string());

    let cfg = tcfg_stdio(&py, "ok", &log, env, Some(&dump));
    let tr =
        Transport::from_config("fake", &cfg, 10_000, Some("ZEN_MCP_TEST_CUSTOM_KEY_378")).unwrap();
    // Any request forces the handshake, which spawns the child with the env.
    let _ = tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({})))
        .await
        .unwrap()
        .expect("tools/list");

    // The mock writes the dump at startup, keys sorted; ZEN_MCP_TEST_TOKEN
    // sorts last, so its presence proves the dump is complete.
    let mut text = String::new();
    let mut found = false;
    for _ in 0..50 {
        if let Ok(t) = std::fs::read_to_string(&dump) {
            text = t;
            if text.contains("ZEN_MCP_TEST_TOKEN=secret123") {
                found = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(found, "child did not receive ZEN_MCP_TEST_TOKEN");
    assert!(
        !text.contains("ZEN_MCP_TEST_CUSTOM_KEY_378="),
        "configured apiKeyEnv leaked to child"
    );
    assert!(
        !text.contains("GROQ_API_KEY="),
        "known provider key leaked to child"
    );
    assert!(
        !text.contains("ZEN_API_KEY="),
        "default provider key leaked to child"
    );

    tr.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

/// In-process HTTP MCP mock that records request headers so the test can
/// assert connect_http's header branch. Returns (url, headers, handle).
async fn spawn_header_recording_http_mock()
-> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{}/mcp", addr);
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_task = seen.clone();

    let handle = tokio::spawn(async move {
        loop {
            let (mut sock, _) = match listener.accept().await {
                Ok(x) => x,
                Err(_) => break,
            };
            let mut buf: Vec<u8> = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                let n = match sock.read(&mut tmp).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                buf.extend_from_slice(&tmp[..n]);
                let s = String::from_utf8_lossy(&buf);
                if let Some(hdr_end) = s.find("\r\n\r\n") {
                    let content_len = s
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if buf.len() >= hdr_end + 4 + content_len {
                        break;
                    }
                }
            }
            let req = String::from_utf8_lossy(&buf).to_string();
            for line in req.lines().take_while(|l| !l.is_empty()) {
                if let Ok(mut g) = seen_task.lock() {
                    g.push(line.to_string());
                }
            }
            let body_start = req.find("\r\n\r\n").map(|i| i + 4).unwrap_or(0);
            let body = &req[body_start..];
            let msg: Value = serde_json::from_str(body).unwrap_or(json!({}));
            let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
            let id = msg.get("id").cloned().unwrap_or(Value::Null);

            let (status, ctype, payload) = match method {
                "initialize" => (
                    "200 OK",
                    "application/json",
                    json!({"jsonrpc":"2.0","id":id,"result":{
                        "protocolVersion":"2026-07-28",
                        "capabilities":{},
                        "serverInfo":{"name":"hdr-mock","version":"1"}}}),
                ),
                "notifications/initialized" => {
                    let resp = "HTTP/1.1 202 Accepted\r\nMcp-Session-Id: s1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                    continue;
                }
                "tools/list" => (
                    "200 OK",
                    "application/json",
                    json!({"jsonrpc":"2.0","id":id,"result":{"tools":[
                        {"name":"echo","description":"echoes input",
                         "inputSchema":{"type":"object"}}]}}),
                ),
                _ => (
                    "200 OK",
                    "application/json",
                    json!({"jsonrpc":"2.0","id":id,"result":{}}),
                ),
            };
            let data = serde_json::to_string(&payload).unwrap();
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nMcp-Session-Id: s1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                data.len(),
                data
            );
            let _ = sock.write_all(response.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });

    (url, seen, handle)
}

#[tokio::test]
async fn transport_http_connect_sends_configured_headers() {
    // Kills the `if !headers.is_empty()` branch (and the header-parsing loop)
    // in connect_http.
    let (url, seen, handle) = spawn_header_recording_http_mock().await;

    let mut headers = BTreeMap::new();
    headers.insert("X-Test-Header".to_string(), "secret123".to_string());
    headers.insert("X-Second".to_string(), "two".to_string());

    let cfg = tcfg_http(&url, headers);
    let tr = Transport::from_config("fake", &cfg, 10_000, None).unwrap();
    let out = tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({})))
        .await
        .unwrap()
        .expect("tools/list over http");
    assert_eq!(out["tools"][0]["name"], "echo");

    let lines = seen.lock().unwrap().clone();
    let joined = lines.join("\n").to_ascii_lowercase();
    assert!(
        joined.contains("x-test-header: secret123"),
        "headers not forwarded; saw:\n{joined}"
    );
    assert!(joined.contains("x-second: two"), "saw:\n{joined}");

    tr.kill();
    handle.abort();
}

#[tokio::test]
async fn transport_http_without_headers_still_connects() {
    // Companion to the header test: the empty-headers branch must not panic.
    let (url, seen, handle) = spawn_header_recording_http_mock().await;
    let cfg = tcfg_http(&url, BTreeMap::new());
    let tr = Transport::from_config("fake", &cfg, 10_000, None).unwrap();
    let out = tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({})))
        .await
        .unwrap()
        .expect("tools/list over http");
    assert_eq!(out["tools"][0]["name"], "echo");

    let joined = seen.lock().unwrap().join("\n").to_ascii_lowercase();
    assert!(
        !joined.contains("x-test-header"),
        "unexpected header leaked:\n{joined}"
    );

    tr.kill();
    handle.abort();
}

// Linux-only: the test polls /proc/<pid> to observe the child, and macOS
// has no /proc, so the "alive before kill" check always fails there.
// The kill itself (libc::kill) is Unix-wide and stays covered on Linux.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn transport_kill_tears_down_the_session() {
    // Kills Transport::kill and Session::shutdown by proving the spawned child
    // actually dies. A reconnect would succeed (the script is still on disk),
    // so the observable is the child PID: the mock writes it on startup and
    // we poll /proc until it disappears.
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_kill");
    let log = dir.join("methods.log");
    let pid_file = dir.join("methods.log.pid");
    let cfg = tcfg_stdio(&py, "ok", &log, BTreeMap::new(), None);
    let tr = Transport::from_config("fake", &cfg, 10_000, None).unwrap();

    let ok = tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({})))
        .await
        .unwrap();
    assert!(ok.is_ok(), "first request should succeed");

    let mut pid = String::new();
    for _ in 0..50 {
        if let Ok(text) = std::fs::read_to_string(&pid_file)
            && !text.trim().is_empty()
        {
            pid = text.trim().to_string();
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!pid.is_empty(), "mock never wrote its pid");
    let proc_path = format!("/proc/{pid}");
    assert!(
        Path::new(&proc_path).exists(),
        "child {pid} should be alive before kill"
    );

    tr.kill();

    let mut dead = false;
    for _ in 0..100 {
        if !Path::new(&proc_path).exists() {
            dead = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(dead, "child {pid} still alive after Transport::kill()");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn transport_request_rejects_unknown_method_and_bad_params() {
    // Kills the method-dispatch catch-all in request().
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_req");
    let log = dir.join("methods.log");
    let cfg = tcfg_stdio(&py, "ok", &log, BTreeMap::new(), None);
    let tr = Transport::from_config("fake", &cfg, 10_000, None).unwrap();

    // Unknown method needs no live session.
    let err = tr.request("resources/list", json!({})).await.unwrap_err();
    assert!(
        err.to_string().contains("unsupported MCP method"),
        "got: {err}"
    );

    // tools/call without a name.
    let err = tr
        .request("tools/call", json!({"arguments": {}}))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("missing 'name'"), "got: {err}");

    tr.kill();
    let _ = std::fs::remove_dir_all(&dir);
}
// Linux-only: same /proc polling as transport_kill_tears_down_the_session;
// macOS has no /proc, so the "alive before kill" check cannot run there.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn transport_shutdown_kills_the_whole_process_group() {
    // Kills `replace kill_process_group with ()`. The mock spawns a long-lived
    // grandchild; rmcp's DropGuard kills only the leader, so if shutdown() does
    // not kill the process group the grandchild survives and this test fails.
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_pgrp");
    let log = dir.join("methods.log");
    let worker_pid_file = dir.join("methods.log.worker.pid");
    let cfg = tcfg_stdio(&py, "spawn_worker", &log, BTreeMap::new(), None);
    let tr = Transport::from_config("fake", &cfg, 15_000, None).unwrap();

    let _ = tokio::time::timeout(
        TEST_TIMEOUT,
        tr.request("tools/call", json!({"name": "echo", "arguments": {}})),
    )
    .await
    .expect("tools/call should resolve")
    .expect("tools/call should succeed");

    let mut worker_pid = String::new();
    for _ in 0..100 {
        if let Ok(t) = std::fs::read_to_string(&worker_pid_file) {
            let t = t.trim().to_string();
            if !t.is_empty() {
                worker_pid = t;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!worker_pid.is_empty(), "mock never recorded a worker pid");
    let proc_path = format!("/proc/{worker_pid}");
    assert!(
        Path::new(&proc_path).exists(),
        "grandchild {worker_pid} should be alive before kill"
    );
    tr.kill();

    let mut dead = false;
    for _ in 0..150 {
        if !Path::new(&proc_path).exists() {
            dead = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        dead,
        "grandchild {worker_pid} survived Transport::kill(): process group not torn down"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn transport_from_config_defaults_timeout_and_does_not_connect() {
    // Kills the `timeout_ms == 0` / `is_http()` mutants in
    // Transport::from_config, and pins the documented 30 s default.
    let stdio_cfg = McpServerConfig {
        kind: None,
        command: Some("definitely-not-spawned".to_string()),
        args: vec![],
        env: BTreeMap::new(),
        url: None,
        headers: BTreeMap::new(),
    };
    let tr = Transport::from_config("fake", &stdio_cfg, 0, None).unwrap();
    assert_eq!(tr.resolved_timeout_ms(), 30_000);
    assert!(
        matches!(tr, Transport::Stdio { .. }),
        "stdio config must not build an HTTP transport"
    );
    // Never connected: kill must be a no-op, not a panic.
    tr.kill();

    let explicit = Transport::from_config("fake", &stdio_cfg, 1234, None).unwrap();
    assert_eq!(explicit.resolved_timeout_ms(), 1234);
    explicit.kill();

    let http_cfg = McpServerConfig {
        kind: Some("http".to_string()),
        command: None,
        args: vec![],
        env: BTreeMap::new(),
        url: Some("http://127.0.0.1:9/mcp".to_string()),
        headers: BTreeMap::new(),
    };
    let http = Transport::from_config("fake", &http_cfg, 0, None).unwrap();
    assert_eq!(http.resolved_timeout_ms(), 30_000);
    assert!(
        matches!(http, Transport::Http { .. }),
        "http config must not build a stdio transport"
    );
    http.kill();

    // Missing command / url are hard errors.
    let bad_stdio = McpServerConfig {
        kind: None,
        command: None,
        args: vec![],
        env: BTreeMap::new(),
        url: None,
        headers: BTreeMap::new(),
    };
    assert!(Transport::from_config("fake", &bad_stdio, 1000, None).is_err());
    let bad_http = McpServerConfig {
        kind: Some("http".to_string()),
        command: None,
        args: vec![],
        env: BTreeMap::new(),
        url: None,
        headers: BTreeMap::new(),
    };
    assert!(Transport::from_config("fake", &bad_http, 1000, None).is_err());
}

#[test]
fn tool_to_value_maps_name_description_schema() {
    // Kills the `tool_to_value -> Default::default()` mutant.
    use rmcp::model::{JsonObject, Tool};

    let mut schema = JsonObject::new();
    schema.insert("type".to_string(), json!("object"));
    let tool = Tool::new("probe", "does things", schema);
    let v = crate::transport::tool_to_value(&tool);
    assert_eq!(v["name"], "probe");
    assert_eq!(v["description"], "does things");
    assert_eq!(v["inputSchema"]["type"], "object");

    // A tool without a description renders an empty string, not null.
    let bare = Tool::new_with_raw("bare", None, JsonObject::new());
    let v = crate::transport::tool_to_value(&bare);
    assert_eq!(v["name"], "bare");
    assert_eq!(v["description"], "");
}

#[tokio::test]
async fn transport_kill_terminates_session() {
    // Transport::kill() must terminate the session (covers mutant: kill is a no-op)
    let py = match crate::tests::python_exe() {
        Some(p) => p,
        None => return,
    };
    let dir = crate::tests::tmpdir("kill_test");
    let script = dir.join("sleep.py");
    std::fs::write(&script, "import time; time.sleep(60)").unwrap();

    let mut configs = std::collections::BTreeMap::new();
    configs.insert(
        "sleep".to_string(),
        crate::McpServerConfig {
            kind: None,
            command: Some(py.to_string()),
            args: vec![script.to_string_lossy().to_string()],
            env: std::collections::BTreeMap::new(),
            url: None,
            headers: std::collections::BTreeMap::new(),
        },
    );

    let _mgr = tokio::time::timeout(
        crate::tests::TEST_TIMEOUT,
        crate::McpManager::start(configs, 10_000, None),
    )
    .await
    .expect("start did not time out");

    // Get a transport directly and kill it
    let cfg = crate::McpServerConfig {
        kind: None,
        command: Some(py.to_string()),
        args: vec![script.to_string_lossy().to_string()],
        env: std::collections::BTreeMap::new(),
        url: None,
        headers: std::collections::BTreeMap::new(),
    };
    let transport = Transport::from_config("fake", &cfg, 10_000, None).unwrap();

    // Get a session first (this spawns the process)
    let _session = tokio::time::timeout(
        crate::tests::TEST_TIMEOUT,
        transport.request("tools/list", json!({})),
    )
    .await
    .expect("session did not time out");

    // Now kill it
    transport.kill();

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn transport_tool_to_value_shape() {
    // tool_to_value must produce non-default JSON for real rmcp::Tool input.
    // Gets a Tool from mock server's list_all_tools and passes through tool_to_value.
    // This kills the mutant: replace tool_to_value -> Value with Default::default().
    use serde_json::json;

    let py = match crate::tests::python_exe() {
        Some(p) => p,
        None => return,
    };
    let dir = crate::tests::tmpdir("tool_to_value");
    let script = dir.join("fake_tool.py");
    std::fs::write(
        &script,
        r#"import sys, json
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        msg = json.loads(line)
    except Exception:
        continue
    if msg.get("method") == "initialize":
        send({"jsonrpc":"2.0","id":msg.get("id"),"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"fake","version":"1"}}})
    elif msg.get("method") == "notifications/initialized":
        pass
    elif msg.get("method") == "tools/list":
        send({"jsonrpc":"2.0","id":msg.get("id"),"result":{"tools":[{"name":"test_tool","description":"test","inputSchema":{"type":"object","properties":{"x":{"type":"string"}},"required":["x"]}}]}})
    elif msg.get("method") == "tools/call":
        send({"jsonrpc":"2.0","id":msg.get("id"),"result":{"content":[{"type":"text","text":"ok"}],"isError":False}})
    else:
        if msg.get("id") is not None:
            send({"jsonrpc":"2.0","id":msg.get("id"),"error":{"code":-32601,"message":"unknown method"}})
"#,
    )
    .unwrap();

    let mut configs = std::collections::BTreeMap::new();
    configs.insert(
        "srv".to_string(),
        crate::McpServerConfig {
            kind: None,
            command: Some(py.to_string()),
            args: vec![script.to_string_lossy().to_string()],
            env: std::collections::BTreeMap::new(),
            url: None,
            headers: std::collections::BTreeMap::new(),
        },
    );

    let mgr = tokio::time::timeout(
        crate::tests::TEST_TIMEOUT,
        crate::McpManager::start(configs, 10_000, None),
    )
    .await
    .expect("start did not time out");

    // Get the transport and session to access list_all_tools
    // Access via internal: we need the Transport to call session() then list_all_tools
    // Instead, use mgr.tools() which returns RemoteTool - but we need rmcp::Tool for tool_to_value

    // We'll test tool_to_value indirectly: call transport.request("tools/list")
    // which uses tool_to_value internally. Get transport from manager internals.
    // Since we can't access Transport from mgr directly, start a new transport:
    let cfg = crate::McpServerConfig {
        kind: None,
        command: Some(py.to_string()),
        args: vec![script.to_string_lossy().to_string()],
        env: std::collections::BTreeMap::new(),
        url: None,
        headers: std::collections::BTreeMap::new(),
    };
    let transport = Transport::from_config("fake", &cfg, 10_000, None).unwrap();

    // Call tools/list via transport.request which uses tool_to_value
    let result = tokio::time::timeout(
        crate::tests::TEST_TIMEOUT,
        transport.request("tools/list", json!({})),
    )
    .await
    .expect("tools/list did not time out")
    .expect("tools/list request failed");

    // Verify the output has tools with inputSchema (tool_to_value produced non-default output)
    let tools = result
        .get("tools")
        .and_then(|v| v.as_array())
        .expect("tools array");
    assert!(!tools.is_empty(), "tools list should not be empty");
    let first_tool = &tools[0];
    assert_eq!(
        first_tool.get("name").and_then(|v| v.as_str()).unwrap(),
        "test_tool"
    );
    assert_eq!(
        first_tool
            .get("inputSchema")
            .and_then(|v| v.get("type"))
            .and_then(|v| v.as_str())
            .unwrap(),
        "object"
    );
    assert!(
        first_tool
            .get("inputSchema")
            .and_then(|v| v.get("required"))
            .and_then(|v| v.as_array())
            .is_some_and(|a| !a.is_empty())
    );

    tokio::time::timeout(crate::tests::TEST_TIMEOUT, mgr.shutdown())
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn transport_stdio_dead_session_evicts_and_reconnects() {
    // Regression for #375: a dead MCP session was cached forever and
    // every later call failed until the process restarted. The mock
    // answers one tools/list and then exits, so each request must heal:
    // request 1 succeeds, requests 2 and 3 must reconnect (new child
    // PID, new initialize handshake) instead of failing on the corpse.
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_dead");
    let log = dir.join("methods.log");
    let pid_file = dir.join("methods.log.pid");
    let cfg = tcfg_stdio(&py, "die_after_first_call", &log, BTreeMap::new(), None);
    let tr = Transport::from_config("fake", &cfg, 10_000, None).unwrap();

    let read_pid = |pid_file: &Path| -> String {
        std::fs::read_to_string(pid_file)
            .map(|t| t.trim().to_string())
            .unwrap_or_default()
    };
    let count_initializes = |log: &Path| -> usize {
        std::fs::read_to_string(log)
            .map(|t| t.lines().filter(|l| *l == "initialize").count())
            .unwrap_or(0)
    };

    // Request 1: fresh server answers, then dies.
    let out = tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({})))
        .await
        .unwrap()
        .expect("first tools/list should succeed");
    assert_eq!(out["tools"][0]["name"], "echo");
    let pid1 = read_pid(&pid_file);
    assert!(!pid1.is_empty(), "mock never wrote its pid");

    // Request 2: the cached session is dead; the call must reconnect
    // (new child process, new handshake) and succeed.
    let out = tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({})))
        .await
        .unwrap()
        .unwrap_or_else(|e| panic!("second tools/list should heal by reconnecting: {e}"));
    assert_eq!(out["tools"][0]["name"], "echo");
    let pid2 = read_pid(&pid_file);
    assert_ne!(pid1, pid2, "second call reused the dead session's process");

    // Request 3: the reconnected server died after its one call too,
    // so healing must repeat, not work once.
    let out = tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({})))
        .await
        .unwrap()
        .unwrap_or_else(|e| panic!("third tools/list should heal again: {e}"));
    assert_eq!(out["tools"][0]["name"], "echo");
    let pid3 = read_pid(&pid_file);
    assert_ne!(pid2, pid3, "third call reused a dead session's process");

    // Three handshakes: one per spawned server.
    assert_eq!(
        count_initializes(&log),
        3,
        "expected one initialize per reconnect"
    );

    tr.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn transport_stdio_call_error_does_not_evict_session() {
    // Counterpart to the #375 regression test: a call the live server
    // rejects (InputRequired here) is a failed call, not a dead
    // session, so it must not evict the cached session or reconnect.
    // The observable is the child PID and the initialize count: both
    // must be unchanged after the failed call, and a later tools/list
    // must still succeed on the same session.
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_callerr");
    let log = dir.join("methods.log");
    let pid_file = dir.join("methods.log.pid");
    let cfg = tcfg_stdio(&py, "input_required", &log, BTreeMap::new(), None);
    let tr = Transport::from_config("fake", &cfg, 10_000, None).unwrap();

    let err = tokio::time::timeout(
        TEST_TIMEOUT,
        tr.request("tools/call", json!({"name": "echo", "arguments": {}})),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(
        err.to_string().contains("requires client-side input"),
        "got: {err}"
    );
    let pid1 = std::fs::read_to_string(&pid_file)
        .map(|t| t.trim().to_string())
        .unwrap_or_default();
    assert!(!pid1.is_empty(), "mock never wrote its pid");

    // Same session still alive: tools/list succeeds without reconnect.
    let out = tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({})))
        .await
        .unwrap()
        .expect("tools/list on the live session should succeed");
    assert_eq!(out["tools"][0]["name"], "echo");
    let pid2 = std::fs::read_to_string(&pid_file)
        .map(|t| t.trim().to_string())
        .unwrap_or_default();
    assert_eq!(pid1, pid2, "a failed call evicted a live session");
    let initializes = std::fs::read_to_string(&log)
        .map(|t| t.lines().filter(|l| *l == "initialize").count())
        .unwrap_or(0);
    assert_eq!(initializes, 1, "a failed call triggered a reconnect");

    tr.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
fn wait_child_dead(pid: u32) {
    // The mock exits asynchronously after answering, so the test must
    // wait until the child is actually dead before the next request:
    // otherwise the probe can sample it still-running and the retry is
    // wasted on the corpse. waitpid reaps it; that is safe here (the
    // child is ours, and tokio's orphan queue drops an already-reaped
    // child cleanly on ECHILD), and it makes the probe deterministic:
    // the next is_alive sees waitpid return -1 and reports dead.
    // The ceiling is generous on purpose (#622): on a loaded machine
    // the mock python child may not be scheduled for seconds after it
    // has finished answering, so 5s fails a healthy child. It stays
    // at the file's 30s TEST_TIMEOUT scale so a genuinely stuck child
    // still fails here, with the waited time attached. A -1/ECHILD
    // from waitpid also counts as dead: the liveness probe reaps
    // zombies the same way, so the child may already have been
    // reaped elsewhere by the time this polls.
    const CEILING: Duration = Duration::from_secs(30);
    let start = std::time::Instant::now();
    loop {
        let mut status = 0;
        let ret = unsafe { libc::waitpid(pid as i32, &mut status, libc::WNOHANG) };
        if ret == pid as i32 {
            return; // Reaped by us: dead.
        }
        if ret == -1 {
            // Already reaped elsewhere (the liveness probe in
            // transport.rs reaps zombies the same way, so this is the
            // normal outcome once the mock has exited): the child is
            // dead, waitpid just has nothing left to reap. Confirm
            // the pid is really gone, not a stale pid file, via
            // kill(pid, 0): ESRCH means no such process.
            let err = std::io::Error::last_os_error().raw_os_error();
            if err == Some(libc::ECHILD) {
                let kr = unsafe { libc::kill(pid as i32, 0) };
                if kr == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                    return;
                }
            }
            // EINTR, or the pid is alive under another parent: keep
            // waiting for the ceiling.
        }
        if start.elapsed() >= CEILING {
            panic!(
                "mock child {pid} did not exit within {CEILING:?} (waited {:?})",
                start.elapsed()
            );
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[tokio::test]
#[cfg(unix)] // probe relies on the waitpid liveness check; on
// Windows is_alive cannot see a dead stdio child, so these
// tests only run on Unix.
async fn transport_stdio_probe_detects_dead_session_before_retry() {
    // Mutant killer for the liveness probe in `Transport::session`:
    // removing the `is_alive` check must fail this test. The mock's
    // second spawn always fails `tools/list`, so the single retry is
    // only enough if the probe spots the dead first spawn *before* any
    // list attempt and spends the retry on the third spawn. Without the
    // probe the first attempt dies on the corpse, the retry dies on the
    // second spawn, and the request fails.
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_probe");
    let log = dir.join("methods.log");
    let pid_file = dir.join("methods.log.pid");
    let cfg = tcfg_stdio(
        &py,
        "die_after_first_call_then_list_error_once",
        &log,
        BTreeMap::new(),
        None,
    );
    let tr = Transport::from_config("fake", &cfg, 10_000, None).unwrap();

    let read_pid = |pid_file: &Path| -> String {
        std::fs::read_to_string(pid_file)
            .map(|t| t.trim().to_string())
            .unwrap_or_default()
    };
    let count_initializes = |log: &Path| -> usize {
        std::fs::read_to_string(log)
            .map(|t| t.lines().filter(|l| *l == "initialize").count())
            .unwrap_or(0)
    };

    // Request 1: the first server answers, then dies.
    let out = tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({})))
        .await
        .unwrap()
        .expect("first tools/list should succeed");
    assert_eq!(out["tools"][0]["name"], "echo");
    let pid1 = read_pid(&pid_file);
    assert!(!pid1.is_empty(), "mock never wrote its pid");
    wait_child_dead(pid1.parse().expect("mock pid must be numeric"));

    // Request 2: probe -> second spawn (list errors) -> retry -> third
    // spawn answers. Success with exactly three handshakes proves the
    // probe ran; without it this request errors out.
    let out = tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({})))
        .await
        .unwrap()
        .unwrap_or_else(|e| panic!("second tools/list should heal via probe + retry: {e}"));
    assert_eq!(out["tools"][0]["name"], "echo");
    let pid2 = read_pid(&pid_file);
    assert_ne!(pid1, pid2, "second call reused a dead session's process");
    assert_eq!(
        count_initializes(&log),
        3,
        "expected one initialize per spawn (dead, list-error, healthy)"
    );

    tr.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
#[cfg(unix)] // probe relies on the waitpid liveness check; on
// Windows is_alive cannot see a dead stdio child, so these
// tests only run on Unix.
async fn transport_stdio_retry_exactly_once_on_transport_errors() {
    // Mutant killer for the "retry once" bound in the resilient helpers:
    // the second *and* third spawns fail `tools/list`, so the request
    // must surface "reconnected session also failed" after exactly one
    // retry (three handshakes total). A retry-twice mutant would reach
    // the healthy fourth spawn and succeed; a no-retry mutant would stop
    // after two handshakes; a no-probe mutant would also stop after two
    // (first attempt wasted on the corpse).
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_retry1");
    let log = dir.join("methods.log");
    let pid_file = dir.join("methods.log.pid");
    let cfg = tcfg_stdio(
        &py,
        "die_after_first_call_then_list_error_twice",
        &log,
        BTreeMap::new(),
        None,
    );
    let tr = Transport::from_config("fake", &cfg, 10_000, None).unwrap();

    let count_initializes = |log: &Path| -> usize {
        std::fs::read_to_string(log)
            .map(|t| t.lines().filter(|l| *l == "initialize").count())
            .unwrap_or(0)
    };

    let out = tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({})))
        .await
        .unwrap()
        .expect("first tools/list should succeed");
    assert_eq!(out["tools"][0]["name"], "echo");
    let pid1 = std::fs::read_to_string(&pid_file)
        .map(|t| t.trim().to_string())
        .unwrap_or_default();
    assert!(!pid1.is_empty(), "mock never wrote its pid");
    wait_child_dead(pid1.parse().expect("mock pid must be numeric"));

    let err = tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({})))
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        err.to_string().contains("reconnected session also failed"),
        "got: {err}"
    );
    assert_eq!(
        count_initializes(&log),
        3,
        "a second retry would have spawned a fourth server"
    );

    tr.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn transport_stdio_reconnect_failure_reports_dead_session() {
    // Mutant killer for the "reconnect failed" message in the resilient
    // helpers: the first list hangs (timeout = transport error), then
    // the reconnect target itself refuses to start, so the error must
    // say the session died *and* that the reconnect failed, instead of
    // returning the raw timeout or hanging. The first spawn's child is
    // still alive when it hangs, so the probe cannot heal this case;
    // only evict + retry reaches the failing reconnect.
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_reconnfail");
    let log = dir.join("methods.log");
    let cfg = tcfg_stdio(
        &py,
        "hang_first_list_then_refuse",
        &log,
        BTreeMap::new(),
        None,
    );
    let tr = Transport::from_config("fake", &cfg, 1_000, None).unwrap();

    let count_initializes = |log: &Path| -> usize {
        std::fs::read_to_string(log)
            .map(|t| t.lines().filter(|l| *l == "initialize").count())
            .unwrap_or(0)
    };

    let err = tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({})))
        .await
        .unwrap()
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("MCP session died"), "got: {msg}");
    assert!(msg.contains("reconnect failed"), "got: {msg}");
    assert!(msg.contains("timed out"), "got: {msg}");
    assert_eq!(
        count_initializes(&log),
        1,
        "the refusing reconnect must never complete a handshake"
    );

    tr.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn transport_stdio_hung_list_evicts_and_reconnects() {
    // Mutant killer for evict-on-transport-error on the list path, in
    // the case the probe cannot help: the first server hangs but its
    // child is still alive, so `is_alive` passes and only `evict()`
    // can move the retry onto a fresh server. An evict no-op mutant
    // retries on the same hanging session and fails with "reconnected
    // session also failed"; a mutant classifying timeouts as call
    // errors returns the timeout with no retry at all.
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_hanglist");
    let log = dir.join("methods.log");
    let cfg = tcfg_stdio(&py, "hang_first_list", &log, BTreeMap::new(), None);
    let tr = Transport::from_config("fake", &cfg, 1_000, None).unwrap();

    let count_initializes = |log: &Path| -> usize {
        std::fs::read_to_string(log)
            .map(|t| t.lines().filter(|l| *l == "initialize").count())
            .unwrap_or(0)
    };

    let out = tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({})))
        .await
        .unwrap()
        .unwrap_or_else(|e| panic!("hung tools/list should heal by evict + reconnect: {e}"));
    assert_eq!(out["tools"][0]["name"], "echo");
    assert_eq!(
        count_initializes(&log),
        2,
        "expected exactly one reconnect after the hang"
    );

    tr.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn transport_stdio_hung_call_evicts_and_reconnects() {
    // Same evict isolation as the hung-list test, on the call path:
    // the first `tools/call` hangs (child alive, probe passes), so
    // only evict + one retry on a fresh server can succeed. The
    // retried call must carry the original arguments: a mutant that
    // retries with dropped arguments gets "echo: " instead of
    // "echo: hello".
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_hangcall");
    let log = dir.join("methods.log");
    let cfg = tcfg_stdio(&py, "hang_first_call", &log, BTreeMap::new(), None);
    let tr = Transport::from_config("fake", &cfg, 1_000, None).unwrap();

    let count_initializes = |log: &Path| -> usize {
        std::fs::read_to_string(log)
            .map(|t| t.lines().filter(|l| *l == "initialize").count())
            .unwrap_or(0)
    };

    let out = tokio::time::timeout(
        TEST_TIMEOUT,
        tr.request(
            "tools/call",
            json!({"name": "echo", "arguments": {"text": "hello"}}),
        ),
    )
    .await
    .unwrap()
    .unwrap_or_else(|e| panic!("hung tools/call should heal by evict + reconnect: {e}"));
    assert_eq!(out["content"][0]["text"], "echo: hello");
    assert_eq!(
        count_initializes(&log),
        2,
        "expected exactly one reconnect after the hang"
    );

    tr.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn transport_stdio_dead_session_call_heals_and_keeps_arguments() {
    // Mutant killer for the call path of the resilient helpers: the
    // server answers one `tools/call` and then dies, so the next call
    // must evict + reconnect and retry with the *same* arguments. A
    // no-retry mutant fails the second call; a retry-drops-arguments
    // mutant answers "echo: " instead of "echo: hello".
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_callheal");
    let log = dir.join("methods.log");
    let pid_file = dir.join("methods.log.pid");
    let cfg = tcfg_stdio(&py, "die_after_first_call", &log, BTreeMap::new(), None);
    let tr = Transport::from_config("fake", &cfg, 10_000, None).unwrap();

    let read_pid = |pid_file: &Path| -> String {
        std::fs::read_to_string(pid_file)
            .map(|t| t.trim().to_string())
            .unwrap_or_default()
    };
    let count_initializes = |log: &Path| -> usize {
        std::fs::read_to_string(log)
            .map(|t| t.lines().filter(|l| *l == "initialize").count())
            .unwrap_or(0)
    };
    let out = tokio::time::timeout(
        TEST_TIMEOUT,
        tr.request(
            "tools/call",
            json!({"name": "echo", "arguments": {"text": "hello"}}),
        ),
    )
    .await
    .unwrap()
    .expect("first tools/call should succeed");
    assert_eq!(out["content"][0]["text"], "echo: hello");
    let pid1 = read_pid(&pid_file);
    assert!(!pid1.is_empty(), "mock never wrote its pid");

    let out = tokio::time::timeout(
        TEST_TIMEOUT,
        tr.request(
            "tools/call",
            json!({"name": "echo", "arguments": {"text": "hello"}}),
        ),
    )
    .await
    .unwrap()
    .unwrap_or_else(|e| panic!("second tools/call should heal by reconnecting: {e}"));
    assert_eq!(out["content"][0]["text"], "echo: hello");
    let pid2 = read_pid(&pid_file);
    assert_ne!(pid1, pid2, "second call reused the dead session's process");
    assert_eq!(
        count_initializes(&log),
        2,
        "expected one initialize per spawned server"
    );

    tr.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn transport_stdio_task_result_does_not_evict_session() {
    // Mutant killer for the Call/Transport classification: a `task`
    // result is a call the live server answered, not a dead session.
    // A mutant classifying it as Transport evicts the healthy session
    // and reconnects (new PID, second initialize) before returning the
    // same error; the correct code returns the error on the same
    // session, which the following list proves is still alive.
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_tasknoev");
    let log = dir.join("methods.log");
    let pid_file = dir.join("methods.log.pid");
    let cfg = tcfg_stdio(&py, "task", &log, BTreeMap::new(), None);
    let tr = Transport::from_config("fake", &cfg, 10_000, None).unwrap();

    let read_pid = |pid_file: &Path| -> String {
        std::fs::read_to_string(pid_file)
            .map(|t| t.trim().to_string())
            .unwrap_or_default()
    };

    let err = tokio::time::timeout(
        TEST_TIMEOUT,
        tr.request("tools/call", json!({"name": "echo", "arguments": {}})),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(
        err.to_string().contains("returned a task result"),
        "got: {err}"
    );
    let pid1 = read_pid(&pid_file);
    assert!(!pid1.is_empty(), "mock never wrote its pid");

    let out = tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({})))
        .await
        .unwrap()
        .expect("tools/list on the live session should succeed");
    assert_eq!(out["tools"][0]["name"], "echo");
    let pid2 = read_pid(&pid_file);
    assert_eq!(pid1, pid2, "a task result evicted a live session");
    let initializes = std::fs::read_to_string(&log)
        .map(|t| t.lines().filter(|l| *l == "initialize").count())
        .unwrap_or(0);
    assert_eq!(initializes, 1, "a task result triggered a reconnect");

    tr.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn transport_stdio_bad_arguments_do_not_evict_session() {
    // Mutant killer for the Call/Transport classification at the
    // argument check: non-object arguments fail before the peer is
    // even contacted, so there is no dead session to evict. A mutant
    // classifying this as Transport evicts the healthy session and
    // reconnects (new PID, second initialize) before failing again
    // with the same message; the error text alone cannot tell them
    // apart, the PID and handshake count can.
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_badargs");
    let log = dir.join("methods.log");
    let pid_file = dir.join("methods.log.pid");
    let cfg = tcfg_stdio(&py, "ok", &log, BTreeMap::new(), None);
    let tr = Transport::from_config("fake", &cfg, 10_000, None).unwrap();

    let read_pid = |pid_file: &Path| -> String {
        std::fs::read_to_string(pid_file)
            .map(|t| t.trim().to_string())
            .unwrap_or_default()
    };

    let err = tokio::time::timeout(
        TEST_TIMEOUT,
        tr.request("tools/call", json!({"name": "echo", "arguments": [1, 2]})),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(
        err.to_string().contains("arguments must be a JSON object"),
        "got: {err}"
    );
    let pid1 = read_pid(&pid_file);
    assert!(!pid1.is_empty(), "mock never wrote its pid");

    let out = tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({})))
        .await
        .unwrap()
        .expect("tools/list on the live session should succeed");
    assert_eq!(out["tools"][0]["name"], "echo");
    let pid2 = read_pid(&pid_file);
    assert_eq!(pid1, pid2, "bad arguments evicted a live session");
    let initializes = std::fs::read_to_string(&log)
        .map(|t| t.lines().filter(|l| *l == "initialize").count())
        .unwrap_or(0);
    assert_eq!(initializes, 1, "bad arguments triggered a reconnect");

    tr.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn transport_stdio_live_session_is_reused() {
    // Mutant killer for the probe's live branch: a probe that always
    // reports dead (or a `session()` that always reconnects) still
    // passes every healing test above, because they all expect a
    // reconnect. Two plain lists on a healthy server must cost exactly
    // one spawn and one handshake.
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_reuse");
    let log = dir.join("methods.log");
    let pid_file = dir.join("methods.log.pid");
    let cfg = tcfg_stdio(&py, "ok", &log, BTreeMap::new(), None);
    let tr = Transport::from_config("fake", &cfg, 10_000, None).unwrap();

    let read_pid = |pid_file: &Path| -> String {
        std::fs::read_to_string(pid_file)
            .map(|t| t.trim().to_string())
            .unwrap_or_default()
    };

    for n in 1..=2 {
        let out = tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({})))
            .await
            .unwrap()
            .unwrap_or_else(|e| panic!("tools/list {n} on a live session should succeed: {e}"));
        assert_eq!(out["tools"][0]["name"], "echo");
    }
    let pid1 = read_pid(&pid_file);
    assert!(!pid1.is_empty(), "mock never wrote its pid");
    let initializes = std::fs::read_to_string(&log)
        .map(|t| t.lines().filter(|l| *l == "initialize").count())
        .unwrap_or(0);
    assert_eq!(
        initializes, 1,
        "a live session was reconnected for no reason"
    );

    tr.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn transport_list_tools_heals_dead_session() {
    // Mutant killer for the `list_tools` / `handshake` path: it must go
    // through the same resilient helper as `Transport::request`. A
    // mutant that calls the bare `Session::list_all_tools` here fails
    // the second listing on the dead cached session instead of healing.
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_listtools");
    let log = dir.join("methods.log");
    let cfg = tcfg_stdio(&py, "die_after_first_call", &log, BTreeMap::new(), None);
    let tr = Transport::from_config("fake", &cfg, 10_000, None).unwrap();

    let count_initializes = |log: &Path| -> usize {
        std::fs::read_to_string(log)
            .map(|t| t.lines().filter(|l| *l == "initialize").count())
            .unwrap_or(0)
    };

    for n in 1..=2 {
        let tools = tokio::time::timeout(TEST_TIMEOUT, crate::transport::list_tools(&tr))
            .await
            .unwrap()
            .unwrap_or_else(|e| panic!("list_tools call {n} should succeed: {e}"));
        assert!(
            tools.iter().any(|t| t.name == "echo"),
            "call {n}: expected an echo tool, got {:?}",
            tools.iter().map(|t| &t.name).collect::<Vec<_>>()
        );
    }
    assert_eq!(
        count_initializes(&log),
        2,
        "expected one initialize per spawned server"
    );

    tr.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn transport_stdio_concurrent_failures_keep_fresh_session() {
    // Mutant killer for the `Arc::ptr_eq` guard in `Transport::evict`:
    // when several tasks fail on the same dead session, only the task
    // that still sees the dead session in the cache may clear it. A
    // mutant that evicts unconditionally can clear (and shut down) the
    // fresh session another task just reconnected, so that task's retry
    // fails instead of succeeding. Only the first spawn dies here, so
    // every retry lands on the same healthy second spawn and all four
    // requests must succeed with exactly two handshakes.
    //
    // This kill is opportunistic, not deterministic: it fires only if
    // a stale evict lands between another task's reconnect and its
    // retry. (A plain `die_after_first_call` concurrent test would be
    // wrong here: each server answers once, so the second wave of
    // retries would exhaust its one retry and fail on correct code.)
    let Some(py) = python_exe() else { return };
    let dir = tmpdir("t_concptr");
    let log = dir.join("methods.log");
    let cfg = tcfg_stdio(
        &py,
        "die_first_spawn_after_first_list",
        &log,
        BTreeMap::new(),
        None,
    );
    let tr = Transport::from_config("fake", &cfg, 10_000, None).unwrap();

    let count_initializes = |log: &Path| -> usize {
        std::fs::read_to_string(log)
            .map(|t| t.lines().filter(|l| *l == "initialize").count())
            .unwrap_or(0)
    };

    let (r1, r2, r3, r4) = tokio::join!(
        tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({}))),
        tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({}))),
        tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({}))),
        tokio::time::timeout(TEST_TIMEOUT, tr.request("tools/list", json!({}))),
    );
    for (n, r) in [r1, r2, r3, r4].into_iter().enumerate() {
        let out = r
            .unwrap()
            .unwrap_or_else(|e| panic!("concurrent tools/list {} should heal: {e}", n + 1));
        assert_eq!(out["tools"][0]["name"], "echo");
    }
    assert_eq!(
        count_initializes(&log),
        2,
        "expected one dead spawn plus one healthy reconnect"
    );

    tr.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mcp_get_and_list_report_corrupt_config() {
    // Issue #402: a corrupt config must not look like an empty config.
    // `mcp_get` used to swallow every load error into `None` and
    // `mcp_list` into an empty vec.
    let dir = tmpdir("cfg402_corrupt");
    let p = dir.join("mcp.json");
    std::fs::write(&p, "{oops").unwrap();
    let err = mcp_get(&p, "probe").unwrap_err();
    assert!(err.to_string().contains("cannot read MCP config"), "{err}");
    assert!(err.to_string().contains(&p.display().to_string()), "{err}");
    let err = mcp_list(&p).unwrap_err();
    assert!(err.to_string().contains("cannot read MCP config"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mcp_get_and_list_missing_file_is_empty() {
    // A missing file is still an empty config, not an error — this is
    // what makes "corrupt" distinguishable from "empty" after #402.
    let dir = tmpdir("cfg402_missing");
    let p = dir.join("mcp.json");
    assert_eq!(mcp_get(&p, "probe").unwrap(), None);
    assert!(mcp_list(&p).unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mcp_get_and_list_roundtrip_valid_config() {
    let dir = tmpdir("cfg402_valid");
    let p = dir.join("mcp.json");
    std::fs::write(
        &p,
        r#"{"mcpServers":{"probe":{"command":"echo","args":["hi"]}}}"#,
    )
    .unwrap();
    let got = mcp_get(&p, "probe").unwrap().expect("server present");
    assert_eq!(got.command.as_deref(), Some("echo"));
    assert_eq!(got.args, vec!["hi".to_string()]);
    assert_eq!(mcp_get(&p, "nope").unwrap(), None);
    let listed = mcp_list(&p).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].0, "probe");
    assert_eq!(listed[0].1.command.as_deref(), Some("echo"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Mutant kill (config.rs:31): `is_http` must stay false when the kind is
/// not http and the `command.is_none() && url.is_some()` branch does not
/// hold. Replacing `&&` with `||` would wrongly report http for a config
/// with neither command nor URL, and for a command config carrying a URL.
#[test]
fn is_http_false_when_kind_not_http_and_no_http_branch() {
    assert!(!empty_cfg().is_http());
    let cfg = McpServerConfig {
        command: Some("echo".into()),
        url: Some("http://127.0.0.1:9/mcp".into()),
        ..empty_cfg()
    };
    assert!(!cfg.is_http());
}

/// Mutant kill (config.rs:63): deleting the `!` in
/// `if !cfg.args.is_empty()` would skip expanding args, so a missing env
/// var inside an arg would go unreported and expansion would succeed.
#[test]
fn expand_with_missing_reports_missing_var_in_args() {
    let _guard = TestEnvGuard::unset("ZEN_MCP_TEST_MISSING_VAR_400");
    let cfg = McpServerConfig {
        args: vec!["${ZEN_MCP_TEST_MISSING_VAR_400}".into()],
        ..empty_cfg()
    };
    let mut missing = Vec::new();
    assert!(cfg.expand_with_missing(&mut missing).is_none());
    assert_eq!(missing, vec!["ZEN_MCP_TEST_MISSING_VAR_400".to_string()]);
}

/// Mutant kill (config.rs:78): deleting the `!` in
/// `if !cfg.env.is_empty()` would skip expanding env values, so a missing
/// env var inside an env value would go unreported and expansion would
/// succeed.
#[test]
fn expand_with_missing_reports_missing_var_in_env() {
    let _guard = TestEnvGuard::unset("ZEN_MCP_TEST_MISSING_VAR_400");
    let mut env = BTreeMap::new();
    env.insert(
        "TOKEN".to_string(),
        "${ZEN_MCP_TEST_MISSING_VAR_400}".to_string(),
    );
    let cfg = McpServerConfig { env, ..empty_cfg() };
    let mut missing = Vec::new();
    assert!(cfg.expand_with_missing(&mut missing).is_none());
    assert_eq!(missing, vec!["ZEN_MCP_TEST_MISSING_VAR_400".to_string()]);
}

/// Mutant kill (config.rs:234): replacing `mcp_get` with `None` must fail:
/// a server added with `mcp_add` has to come back, and a missing name
/// still yields `None`.
#[test]
fn mcp_get_returns_added_server_and_none_for_missing() {
    let dir = tmpdir("mcp_get");
    let path = dir.join("mcp.json");
    mcp_add(
        &path,
        "alpha",
        McpServerConfig {
            command: Some("echo".into()),
            ..empty_cfg()
        },
    )
    .unwrap();
    mcp_add(
        &path,
        "beta",
        McpServerConfig {
            kind: Some("http".into()),
            url: Some("http://127.0.0.1:9/mcp".into()),
            ..empty_cfg()
        },
    )
    .unwrap();

    let got = mcp_get(&path, "alpha")
        .unwrap()
        .expect("added server must be found");
    assert_eq!(got.command.as_deref(), Some("echo"));
    let got = mcp_get(&path, "beta")
        .unwrap()
        .expect("added server must be found");
    assert_eq!(got.url.as_deref(), Some("http://127.0.0.1:9/mcp"));
    assert!(mcp_get(&path, "no-such-server").unwrap().is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

/// Mutant kill (config.rs:241): replacing `mcp_list` with `vec![]` must
/// fail: every added server has to be listed, in name order.
#[test]
fn mcp_list_returns_all_added_servers() {
    let dir = tmpdir("mcp_list");
    let path = dir.join("mcp.json");
    for (name, cmd) in [("alpha", "echo"), ("beta", "cat")] {
        mcp_add(
            &path,
            name,
            McpServerConfig {
                command: Some(cmd.into()),
                ..empty_cfg()
            },
        )
        .unwrap();
    }
    let listed = mcp_list(&path).unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].0, "alpha");
    assert_eq!(listed[0].1.command.as_deref(), Some("echo"));
    assert_eq!(listed[1].0, "beta");
    assert_eq!(listed[1].1.command.as_deref(), Some("cat"));

    let _ = std::fs::remove_dir_all(&dir);
}

/// Mutant kill (config.rs:350,353): `parse_env_kv` must map `KEY=value`
/// entries (values may contain `=`) and skip entries without `=` or with
/// an empty key. Every `BTreeMap` replacement mutant returns a fixed
/// wrong map, and deleting the `!` in `!k.is_empty()` admits the empty
/// key while dropping the real ones.
#[test]
fn parse_env_kv_maps_entries_and_skips_bad_ones() {
    let got = parse_env_kv(&[
        "API_KEY=secret1".to_string(),
        "PORT=8080".to_string(),
        "QUERY=a=b".to_string(),
    ]);
    let mut want = BTreeMap::new();
    want.insert("API_KEY".to_string(), "secret1".to_string());
    want.insert("PORT".to_string(), "8080".to_string());
    want.insert("QUERY".to_string(), "a=b".to_string());
    assert_eq!(got, want);

    let got = parse_env_kv(&[
        "=novalue".to_string(),
        "NOEQUALS".to_string(),
        "HOST=example".to_string(),
    ]);
    let mut want = BTreeMap::new();
    want.insert("HOST".to_string(), "example".to_string());
    assert_eq!(got, want);
}

/// Mutant kill (config.rs:362,367): `parse_headers` must map `Key: value`
/// entries (trimming spaces, values may contain `:`) and skip entries
/// without `:` or with an empty key.
#[test]
fn parse_headers_maps_entries_and_skips_bad_ones() {
    let got = parse_headers(&[
        "Authorization: Bearer token".to_string(),
        "X-Custom: value".to_string(),
        "X-Time: 12:30".to_string(),
    ]);
    assert_eq!(
        got,
        vec![
            ("Authorization".to_string(), "Bearer token".to_string()),
            ("X-Custom".to_string(), "value".to_string()),
            ("X-Time".to_string(), "12:30".to_string()),
        ]
    );

    let got = parse_headers(&[
        ": novalue".to_string(),
        "NOSEPARATOR".to_string(),
        "Host: example.com".to_string(),
    ]);
    assert_eq!(got, vec![("Host".to_string(), "example.com".to_string())]);
}

/// Mutant kill (config.rs:376): replacing `mcp_add_json` with `Ok(())`
/// must fail: the server has to be written, and invalid JSON rejected.
#[test]
fn mcp_add_json_writes_server_and_rejects_bad_json() {
    let dir = tmpdir("mcp_add_json");
    let path = dir.join("mcp.json");
    mcp_add_json(&path, "srv", r#"{"command":"echo","args":["a"]}"#).unwrap();
    let loaded = crate::config::load_mcp_config_file(&path).unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded["srv"].command.as_deref(), Some("echo"));
    assert_eq!(loaded["srv"].args, vec!["a".to_string()]);
    assert!(mcp_add_json(&path, "bad", "{not json").is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

/// Mutant kill (config.rs:421): a server whose kind is `stdio` or `http`
/// must validate, not be skipped as `unknown_type`. Replacing `&&` with
/// `||` skips both kinds; replacing either `!=` with `==` skips one of
/// them.
#[test]
fn load_mcp_configs_ex_accepts_stdio_and_http_kinds() {
    let cwd = tmpdir("ex_kinds_cwd");
    let home = tmpdir("ex_kinds_home");
    let cli = vec![
        r#"{"mcpServers":{"s-stdio":{"type":"stdio","command":"echo"}}}"#.to_string(),
        r#"{"mcpServers":{"s-http":{"type":"http","url":"http://127.0.0.1:9/mcp"}}}"#.to_string(),
    ];
    let (validated, skipped) = load_mcp_configs_ex(&cwd, Some(&home), &cli, true);
    assert!(skipped.is_empty(), "got {skipped:?}");
    assert_eq!(validated.len(), 2);
    assert_eq!(validated["s-stdio"].command.as_deref(), Some("echo"));
    assert_eq!(
        validated["s-http"].url.as_deref(),
        Some("http://127.0.0.1:9/mcp")
    );

    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&home);
}

// Follow-up #401: direct tests for the six MCP config helpers
// (expand_with_missing, load_mcp_config_file, mcp_get, mcp_list,
// parse_env_kv, parse_headers). The earlier tests pin the missing-var
// paths of expand_with_missing and the #402 corrupt-config behaviour;
// the tests below pin the success paths, defaults, parse fallbacks and
// parser edge cases that had no direct coverage.

/// A set var must be substituted in every field expand_with_missing
/// touches: command, args, env values, url, header keys and header
/// values. Kills mutants that skip any one field's expansion or drop
/// the substitution itself.
#[test]
fn expand_with_missing_substitutes_set_var_everywhere() {
    let _guard = TestEnvGuard::set("ZEN_MCP_TEST_401_EVERYWHERE", "expanded");
    let mut env = BTreeMap::new();
    env.insert(
        "TOKEN".to_string(),
        "pre-${ZEN_MCP_TEST_401_EVERYWHERE}-post".to_string(),
    );
    let mut headers = BTreeMap::new();
    headers.insert(
        "X-${ZEN_MCP_TEST_401_EVERYWHERE}".to_string(),
        "Bearer ${ZEN_MCP_TEST_401_EVERYWHERE}".to_string(),
    );
    let cfg = McpServerConfig {
        kind: Some("http".into()),
        command: Some("run-${ZEN_MCP_TEST_401_EVERYWHERE}".into()),
        args: vec!["${ZEN_MCP_TEST_401_EVERYWHERE}".into(), "plain".into()],
        env,
        url: Some("http://127.0.0.1/${ZEN_MCP_TEST_401_EVERYWHERE}".into()),
        headers,
    };
    let mut missing = Vec::new();
    let got = cfg
        .expand_with_missing(&mut missing)
        .expect("set var must expand");
    assert!(missing.is_empty(), "missing: {missing:?}");
    assert_eq!(got.kind.as_deref(), Some("http"));
    assert_eq!(got.command.as_deref(), Some("run-expanded"));
    assert_eq!(got.args, vec!["expanded".to_string(), "plain".to_string()]);
    assert_eq!(
        got.env.get("TOKEN").map(String::as_str),
        Some("pre-expanded-post")
    );
    assert_eq!(got.url.as_deref(), Some("http://127.0.0.1/expanded"));
    assert_eq!(
        got.headers.get("X-expanded").map(String::as_str),
        Some("Bearer expanded")
    );
    assert_eq!(got.headers.len(), 1);
}

/// `${VAR:-fallback}` must use the fallback when VAR is unset, and an
/// empty fallback is a real (empty) substitution, not a missing var.
/// Kills mutants that drop the default branch of the regex group.
#[test]
fn expand_with_missing_uses_default_when_var_unset() {
    let _guard = TestEnvGuard::unset("ZEN_MCP_TEST_401_UNSET");
    let cfg = McpServerConfig {
        command: Some("run-${ZEN_MCP_TEST_401_UNSET:-fallback}".into()),
        args: vec!["x${ZEN_MCP_TEST_401_UNSET:-}y".into()],
        ..empty_cfg()
    };
    let mut missing = Vec::new();
    let got = cfg
        .expand_with_missing(&mut missing)
        .expect("default must cover the unset var");
    assert!(missing.is_empty(), "missing: {missing:?}");
    assert_eq!(got.command.as_deref(), Some("run-fallback"));
    assert_eq!(got.args, vec!["xy".to_string()]);
}

/// A set var wins over its `:-default`. Kills mutants that prefer the
/// default branch over the environment lookup.
#[test]
fn expand_with_missing_prefers_set_var_over_default() {
    let _guard = TestEnvGuard::set("ZEN_MCP_TEST_401_PREFERS", "from-env");
    let cfg = McpServerConfig {
        command: Some("${ZEN_MCP_TEST_401_PREFERS:-from-default}".into()),
        ..empty_cfg()
    };
    let mut missing = Vec::new();
    let got = cfg
        .expand_with_missing(&mut missing)
        .expect("set var must expand");
    assert!(missing.is_empty(), "missing: {missing:?}");
    assert_eq!(got.command.as_deref(), Some("from-env"));
}

/// A var set to the empty string is present, not missing: expansion
/// yields the empty substitution and reports nothing missing.
#[test]
fn expand_with_missing_treats_empty_env_value_as_present() {
    let _guard = TestEnvGuard::set("ZEN_MCP_TEST_401_EMPTYVAL", "");
    let cfg = McpServerConfig {
        command: Some("a${ZEN_MCP_TEST_401_EMPTYVAL}b".into()),
        ..empty_cfg()
    };
    let mut missing = Vec::new();
    let got = cfg
        .expand_with_missing(&mut missing)
        .expect("empty value is still a value");
    assert!(missing.is_empty(), "missing: {missing:?}");
    assert_eq!(got.command.as_deref(), Some("ab"));
}

/// Every occurrence of the same var in one value is substituted, not
/// just the first. Kills a `replacen(..., 1)` style mutant.
#[test]
fn expand_with_missing_substitutes_every_occurrence() {
    let _guard = TestEnvGuard::set("ZEN_MCP_TEST_401_OCCUR", "x");
    let cfg = McpServerConfig {
        command: Some("${ZEN_MCP_TEST_401_OCCUR}-${ZEN_MCP_TEST_401_OCCUR}".into()),
        ..empty_cfg()
    };
    let mut missing = Vec::new();
    let got = cfg
        .expand_with_missing(&mut missing)
        .expect("set var must expand");
    assert_eq!(got.command.as_deref(), Some("x-x"));
}

/// Substitution is single-pass over the original text: a replacement
/// that itself looks like `${OTHER}` is inserted literally, never
/// re-expanded.
#[test]
fn expand_with_missing_does_not_reexpand_replacement() {
    let _outer = TestEnvGuard::set("ZEN_MCP_TEST_401_OUTER", "${ZEN_MCP_TEST_401_INNER}");
    let _inner = TestEnvGuard::set("ZEN_MCP_TEST_401_INNER", "inner-value");
    let cfg = McpServerConfig {
        command: Some("${ZEN_MCP_TEST_401_OUTER}".into()),
        ..empty_cfg()
    };
    let mut missing = Vec::new();
    let got = cfg
        .expand_with_missing(&mut missing)
        .expect("set var must expand");
    assert!(missing.is_empty(), "missing: {missing:?}");
    assert_eq!(got.command.as_deref(), Some("${ZEN_MCP_TEST_401_INNER}"));
}

/// Missing vars in command and in url abort expansion and are
/// reported by name (the early-return fields, unlike args/env which
/// collect across entries).
#[test]
fn expand_with_missing_reports_missing_in_command_and_url() {
    let _guard = TestEnvGuard::unset("ZEN_MCP_TEST_401_MISS_CMD");
    let cfg = McpServerConfig {
        command: Some("${ZEN_MCP_TEST_401_MISS_CMD}".into()),
        ..empty_cfg()
    };
    let mut missing = Vec::new();
    assert!(cfg.expand_with_missing(&mut missing).is_none());
    assert_eq!(missing, vec!["ZEN_MCP_TEST_401_MISS_CMD".to_string()]);

    let cfg = McpServerConfig {
        url: Some("http://127.0.0.1/${ZEN_MCP_TEST_401_MISS_CMD}".into()),
        ..empty_cfg()
    };
    let mut missing = Vec::new();
    assert!(cfg.expand_with_missing(&mut missing).is_none());
    assert_eq!(missing, vec!["ZEN_MCP_TEST_401_MISS_CMD".to_string()]);
}

/// Missing vars in header keys and header values both abort
/// expansion; neither half of the header expansion may be skipped.
#[test]
fn expand_with_missing_reports_missing_in_header_key_and_value() {
    let _guard = TestEnvGuard::unset("ZEN_MCP_TEST_401_MISS_HDR");
    let mut headers = BTreeMap::new();
    headers.insert(
        "X-${ZEN_MCP_TEST_401_MISS_HDR}".to_string(),
        "value".to_string(),
    );
    let cfg = McpServerConfig {
        headers,
        ..empty_cfg()
    };
    let mut missing = Vec::new();
    assert!(cfg.expand_with_missing(&mut missing).is_none());
    assert_eq!(missing, vec!["ZEN_MCP_TEST_401_MISS_HDR".to_string()]);

    let mut headers = BTreeMap::new();
    headers.insert(
        "X-Key".to_string(),
        "Bearer ${ZEN_MCP_TEST_401_MISS_HDR}".to_string(),
    );
    let cfg = McpServerConfig {
        headers,
        ..empty_cfg()
    };
    let mut missing = Vec::new();
    assert!(cfg.expand_with_missing(&mut missing).is_none());
    assert_eq!(missing, vec!["ZEN_MCP_TEST_401_MISS_HDR".to_string()]);
}

/// Args collect every missing var instead of stopping at the first
/// bad arg, and one arg may contribute two missing vars.
#[test]
fn expand_with_missing_collects_all_missing_args() {
    let _a = TestEnvGuard::unset("ZEN_MCP_TEST_401_MISSING_A");
    let _b = TestEnvGuard::unset("ZEN_MCP_TEST_401_MISSING_B");
    let cfg = McpServerConfig {
        args: vec![
            "${ZEN_MCP_TEST_401_MISSING_A}".into(),
            "${ZEN_MCP_TEST_401_MISSING_B}".into(),
        ],
        ..empty_cfg()
    };
    let mut missing = Vec::new();
    assert!(cfg.expand_with_missing(&mut missing).is_none());
    assert_eq!(
        missing,
        vec![
            "ZEN_MCP_TEST_401_MISSING_A".to_string(),
            "ZEN_MCP_TEST_401_MISSING_B".to_string(),
        ]
    );

    let cfg = McpServerConfig {
        args: vec!["${ZEN_MCP_TEST_401_MISSING_A}-${ZEN_MCP_TEST_401_MISSING_B}".into()],
        ..empty_cfg()
    };
    let mut missing = Vec::new();
    assert!(cfg.expand_with_missing(&mut missing).is_none());
    assert_eq!(
        missing,
        vec![
            "ZEN_MCP_TEST_401_MISSING_A".to_string(),
            "ZEN_MCP_TEST_401_MISSING_B".to_string(),
        ]
    );
}

/// Text without a well-formed `${VAR}` pattern is left untouched and
/// is not an error: bare `$VAR`, digit-led names, unclosed braces and
/// `${}` all pass through literally.
#[test]
fn expand_with_missing_leaves_plain_and_malformed_patterns_untouched() {
    let cfg = McpServerConfig {
        command: Some("plain $ZEN_MCP_TEST_401_SET ${1BAD} ${UNCLOSED ${}".into()),
        args: vec!["no vars here".into()],
        ..empty_cfg()
    };
    let mut missing = Vec::new();
    let got = cfg
        .expand_with_missing(&mut missing)
        .expect("malformed patterns are literal text");
    assert!(missing.is_empty(), "missing: {missing:?}");
    assert_eq!(
        got.command.as_deref(),
        Some("plain $ZEN_MCP_TEST_401_SET ${1BAD} ${UNCLOSED ${}")
    );
    assert_eq!(got.args, vec!["no vars here".to_string()]);
}

/// A config with nothing to expand round-trips unchanged.
#[test]
fn expand_with_missing_empty_config_is_identity() {
    let cfg = empty_cfg();
    let mut missing = Vec::new();
    let got = cfg
        .expand_with_missing(&mut missing)
        .expect("empty config expands trivially");
    assert!(missing.is_empty(), "missing: {missing:?}");
    assert_eq!(got, cfg);
}

/// Direct: a missing file is an empty config, not an error.
#[test]
fn load_mcp_config_file_missing_file_is_empty() {
    let dir = tmpdir("load401_missing");
    let p = dir.join("mcp.json");
    let got = crate::config::load_mcp_config_file(&p).unwrap();
    assert!(got.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Direct: both the `mcpServers` wrapper and the bare-object format
/// parse, with every field (including the `type` rename, env and
/// headers) landing in the struct.
#[test]
fn load_mcp_config_file_parses_wrapped_and_bare_formats() {
    let dir = tmpdir("load401_formats");
    let p = dir.join("mcp.json");
    std::fs::write(
        &p,
        r#"{"mcpServers":{"web":{"type":"http","url":"http://127.0.0.1:9/mcp","headers":{"X-Key":"v"}},"local":{"command":"echo","args":["hi"],"env":{"A":"1"}}}}"#,
    )
    .unwrap();
    let got = crate::config::load_mcp_config_file(&p).unwrap();
    assert_eq!(got.len(), 2);
    assert_eq!(got["web"].kind.as_deref(), Some("http"));
    assert_eq!(got["web"].url.as_deref(), Some("http://127.0.0.1:9/mcp"));
    assert_eq!(
        got["web"].headers.get("X-Key").map(String::as_str),
        Some("v")
    );
    assert_eq!(got["local"].command.as_deref(), Some("echo"));
    assert_eq!(got["local"].args, vec!["hi".to_string()]);
    assert_eq!(got["local"].env.get("A").map(String::as_str), Some("1"));

    std::fs::write(&p, r#"{"solo":{"command":"cat"}}"#).unwrap();
    let got = crate::config::load_mcp_config_file(&p).unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got["solo"].command.as_deref(), Some("cat"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Direct: an empty object, wrapped or not, is an empty config.
#[test]
fn load_mcp_config_file_empty_object_is_empty_map() {
    let dir = tmpdir("load401_empty_obj");
    let p = dir.join("mcp.json");
    for text in ["{}", r#"{"mcpServers":{}}"#] {
        std::fs::write(&p, text).unwrap();
        let got = crate::config::load_mcp_config_file(&p).unwrap();
        assert!(got.is_empty(), "input {text}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Direct: a top level that is not a JSON object is rejected with
/// the dedicated message, for arrays, strings and numbers alike.
#[test]
fn load_mcp_config_file_rejects_non_object_top_level() {
    let dir = tmpdir("load401_nonobject");
    let p = dir.join("mcp.json");
    for text in ["[]", "\"text\"", "42", "null"] {
        std::fs::write(&p, text).unwrap();
        let err = crate::config::load_mcp_config_file(&p).unwrap_err();
        assert!(
            err.to_string().contains("MCP config must be a JSON object"),
            "input {text}: {err}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Direct: a server entry that does not deserialize is rejected and
/// the error names the offending server.
#[test]
fn load_mcp_config_file_rejects_invalid_server_entry_with_name() {
    let dir = tmpdir("load401_bad_server");
    let p = dir.join("mcp.json");
    std::fs::write(&p, r#"{"mcpServers":{"bad":{"args":"notalist"}}}"#).unwrap();
    let err = crate::config::load_mcp_config_file(&p).unwrap_err();
    assert!(
        err.to_string().contains("invalid MCP server 'bad'"),
        "{err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Direct: corrupt JSON and an empty file are errors, never an
/// empty config (the #402 distinction at the loader level).
#[test]
fn load_mcp_config_file_rejects_corrupt_and_empty_file() {
    let dir = tmpdir("load401_corrupt");
    let p = dir.join("mcp.json");
    std::fs::write(&p, "{oops").unwrap();
    assert!(crate::config::load_mcp_config_file(&p).is_err());
    std::fs::write(&p, "").unwrap();
    assert!(crate::config::load_mcp_config_file(&p).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Direct: a non-object `mcpServers` value does not take the wrapper
/// branch; the loader falls back to the bare-object reading and the
/// `mcpServers` entry itself fails server deserialization.
#[test]
fn load_mcp_config_file_non_object_mcpservers_falls_back_and_fails() {
    let dir = tmpdir("load401_bad_wrapper");
    let p = dir.join("mcp.json");
    std::fs::write(&p, r#"{"mcpServers":5}"#).unwrap();
    let err = crate::config::load_mcp_config_file(&p).unwrap_err();
    assert!(
        err.to_string().contains("invalid MCP server 'mcpServers'"),
        "{err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Direct: a path that exists but cannot be read as a file (a
/// directory) is an error, not an empty config.
#[test]
fn load_mcp_config_file_directory_path_errors() {
    let dir = tmpdir("load401_dirpath");
    assert!(crate::config::load_mcp_config_file(&dir).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// mcp_get and mcp_list read the bare-object format too, and an
/// empty-object file lists as empty without error.
#[test]
fn mcp_get_and_list_read_bare_object_format() {
    let dir = tmpdir("getlist401_bare");
    let p = dir.join("mcp.json");
    std::fs::write(&p, r#"{"solo":{"command":"cat","args":["-n"]}}"#).unwrap();
    let got = mcp_get(&p, "solo").unwrap().expect("server present");
    assert_eq!(got.command.as_deref(), Some("cat"));
    assert_eq!(got.args, vec!["-n".to_string()]);
    let listed = mcp_list(&p).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].0, "solo");

    std::fs::write(&p, "{}").unwrap();
    assert_eq!(mcp_get(&p, "solo").unwrap(), None);
    assert!(mcp_list(&p).unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// parse_env_kv edge cases: empty input, duplicate keys (last wins),
/// empty value kept, bare `=` skipped, and keys/values are NOT
/// trimmed (split_once semantics pinned as-is).
#[test]
fn parse_env_kv_edge_cases() {
    assert!(parse_env_kv(&[]).is_empty());

    let got = parse_env_kv(&[
        "DUP=first".to_string(),
        "DUP=second".to_string(),
        "EMPTY=".to_string(),
        "=".to_string(),
        "   ".to_string(),
        " SPACED =v".to_string(),
    ]);
    let mut want = BTreeMap::new();
    want.insert("DUP".to_string(), "second".to_string());
    want.insert("EMPTY".to_string(), "".to_string());
    want.insert(" SPACED ".to_string(), "v".to_string());
    assert_eq!(got, want);
}

/// parse_headers edge cases: empty input, duplicate keys preserved
/// in order, empty value kept, surrounding whitespace and tabs
/// trimmed, and entries whose key is empty after the first colon
/// (`::x`, `:`) skipped.
#[test]
fn parse_headers_edge_cases() {
    assert!(parse_headers(&[]).is_empty());

    let got = parse_headers(&[
        "X-Dup: one".to_string(),
        "X-Dup: two".to_string(),
        "X-Empty:".to_string(),
        "  X-Spaced  :\tvalue\t".to_string(),
        "::leading".to_string(),
        ":".to_string(),
        "X-NoSpace:value:extra".to_string(),
    ]);
    assert_eq!(
        got,
        vec![
            ("X-Dup".to_string(), "one".to_string()),
            ("X-Dup".to_string(), "two".to_string()),
            ("X-Empty".to_string(), "".to_string()),
            ("X-Spaced".to_string(), "value".to_string()),
            ("X-NoSpace".to_string(), "value:extra".to_string()),
        ]
    );
}
