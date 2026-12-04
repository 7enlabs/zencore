mod common;

use common::*;

use chrono::{Duration, Utc};

/// Issue #695: decision commands need the store's seat identity to
/// match `--by`. Tests drive several seats through one home, so each
/// seat's identity file is cached under the test home and swapped in.
fn as_seat(home: &TempDir, cwd: &TempDir, seat: &str) {
    let store_dir = home.path().join(".zen");
    std::fs::create_dir_all(&store_dir).unwrap();
    let cache_dir = home.path().join("test-identities");
    std::fs::create_dir_all(&cache_dir).unwrap();
    let cache = cache_dir.join(format!("{seat}.json"));
    let identity = store_dir.join("seat-identity.json");
    if cache.exists() {
        std::fs::copy(&cache, &identity).unwrap();
        return;
    }
    let _ = std::fs::remove_file(&identity);
    let (_, err, code) = ZenRun::new("dry_quiet", home, cwd)
        .args(vec![
            "secret".to_string(),
            "identity".to_string(),
            "init".to_string(),
            "--seat".to_string(),
            seat.to_string(),
        ])
        .run_output();
    assert_eq!(code, 0, "identity init stderr: {err}");
    std::fs::copy(&identity, &cache).unwrap();
}

// Issue #281 follow-up: kill 5 `delete !` mutants in the dry-run previews.
// Every mutant below removes one `!`: three flip `if !quiet` (the preview
// prints only when quiet) and two flip a name filter (the previewed skill
// name collapses). Each test pins the behaviour the `!` guards.

#[test]
fn secret_register_dry_run_prints_unless_quiet() {
    let home = TempDir::new("dry_quiet_home1");
    let cwd = TempDir::new("dry_quiet_cwd1");
    let run = |args: &[&str]| {
        let args: Vec<String> = args.iter().map(|x| x.to_string()).collect();
        ZenRun::new("dry_quiet", &home, &cwd)
            .args(args)
            .run_output()
    };
    let base = [
        "secret",
        "register",
        "--name",
        "DRY_Q_KEY",
        "--class",
        "seat",
        "--service",
        "model-service",
        "--owner",
        "zc-developer",
        "--by",
        "zc-leader",
        "--default-until-days",
        "30",
        "--rotation-days",
        "30",
        "--reason",
        "msg-1",
        "--dry-run",
    ];

    let (out, err, code) = run(&base);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(
        out.contains("would append registration for DRY_Q_KEY"),
        "stdout: {out}"
    );

    let mut quiet = base.to_vec();
    quiet.push("--quiet");
    let (out, err, code) = run(&quiet);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(
        !out.contains("would append registration for DRY_Q_KEY"),
        "quiet dry-run must print nothing, stdout: {out}"
    );
}

#[test]
fn secret_approve_dry_run_prints_unless_quiet() {
    let home = TempDir::new("dry_quiet_home2");
    let cwd = TempDir::new("dry_quiet_cwd2");
    let run = |args: &[&str]| {
        let args: Vec<String> = args.iter().map(|x| x.to_string()).collect();
        ZenRun::new("dry_quiet", &home, &cwd)
            .args(args)
            .run_output()
    };

    as_seat(&home, &cwd, "zc-leader");
    let (_, err, code) = run(&[
        "secret",
        "register",
        "--name",
        "DRY_Q_KEY",
        "--class",
        "seat",
        "--service",
        "model-service",
        "--owner",
        "zc-developer",
        "--by",
        "zc-leader",
        "--default-until-days",
        "30",
        "--rotation-days",
        "30",
        "--reason",
        "msg-1",
    ]);
    assert_eq!(code, 0, "stderr: {err}");
    as_seat(&home, &cwd, "zc-developer");

    // `until` must be future but within the 30-day registry default
    // (secret.rs D2); a fixed date rots, so derive it from now.
    let until = (Utc::now() + Duration::days(7))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let (out, err, code) = run(&[
        "secret",
        "request",
        "--name",
        "DRY_Q_KEY",
        "--purpose",
        "test",
        "--scope",
        "task:DS-7",
        "--until",
        &until,
        "--seat",
        "zc-developer",
    ]);
    assert_eq!(code, 0, "stderr: {err}");
    let id = out
        .split_whitespace()
        .find(|t| t.starts_with("sr-"))
        .expect("request prints its id")
        .to_string();

    let (out, err, code) = run(&[
        "secret",
        "approve",
        "--request",
        &id,
        "--by",
        "zc-leader",
        "--evidence",
        "msg-2",
        "--dry-run",
    ]);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(
        out.contains(&format!("would approve {id}")),
        "stdout: {out}"
    );

    let (out, err, code) = run(&[
        "secret",
        "approve",
        "--request",
        &id,
        "--by",
        "zc-leader",
        "--evidence",
        "msg-2",
        "--dry-run",
        "--quiet",
    ]);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(
        !out.contains(&format!("would approve {id}")),
        "quiet dry-run must print nothing, stdout: {out}"
    );
}

#[test]
fn skill_install_local_dry_run_uses_directory_name() {
    // Kills skills.rs:1476: with no manifest and no frontmatter name the
    // previewed name comes only from the directory name, so dropping the
    // `!` in `.filter(|n| !n.is_empty())` makes the preview fail.
    let home = TempDir::new("dry_quiet_home3");
    let cwd = TempDir::new("dry_quiet_cwd3");
    let run = |args: &[&str]| {
        let args: Vec<String> = args.iter().map(|x| x.to_string()).collect();
        ZenRun::new("dry_quiet", &home, &cwd)
            .args(args)
            .run_output()
    };

    let fixture = cwd.path().join("plain-skill");
    std::fs::create_dir_all(&fixture).unwrap();
    std::fs::write(
        fixture.join("SKILL.md"),
        "# Plain\n\nNo frontmatter here.\n",
    )
    .unwrap();

    let (out, err, code) = run(&["skill", "install", "--dry-run", "./plain-skill"]);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(
        out.contains("would install skill plain-skill v0.0.0"),
        "stdout: {out}"
    );
    assert!(!home.path().join(".zen/skills/plain-skill").exists());
}

#[test]
fn skill_install_local_dry_run_uses_frontmatter_name() {
    // Kills skills.rs:1495: with no manifest the SKILL.md frontmatter name
    // wins over the directory name, so dropping the `!` in
    // `.filter(|n| !n.trim().is_empty())` prints the directory name instead.
    let home = TempDir::new("dry_quiet_home4");
    let cwd = TempDir::new("dry_quiet_cwd4");
    let run = |args: &[&str]| {
        let args: Vec<String> = args.iter().map(|x| x.to_string()).collect();
        ZenRun::new("dry_quiet", &home, &cwd)
            .args(args)
            .run_output()
    };

    let fixture = cwd.path().join("fm-skill");
    std::fs::create_dir_all(&fixture).unwrap();
    std::fs::write(
        fixture.join("SKILL.md"),
        "---\nname: fm-named\ndescription: Frontmatter named skill\nallowed-tools: read\n---\n\n# FM\n",
    )
    .unwrap();

    let (out, err, code) = run(&["skill", "install", "--dry-run", "./fm-skill"]);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(
        out.contains("would install skill fm-named v0.0.0"),
        "stdout: {out}"
    );
    assert!(
        !out.contains("would install skill fm-skill"),
        "frontmatter name must win over the directory name, stdout: {out}"
    );
    assert!(!home.path().join(".zen/skills/fm-named").exists());
}

#[test]
fn import_dry_run_prints_unless_quiet() {
    // Kills export.rs:701: the dry-run preview prints only when not quiet.
    let home = TempDir::new("dry_quiet_home5");
    let cwd = TempDir::new("dry_quiet_cwd5");
    let run = |args: &[&str]| {
        let args: Vec<String> = args.iter().map(|x| x.to_string()).collect();
        ZenRun::new("dry_quiet", &home, &cwd)
            .args(args)
            .run_output()
    };

    let file = cwd.path().join("export.json");
    std::fs::write(
        &file,
        "{\"format_version\": 1, \"exported_by\": \"test\", \"exported_at\": \"2026-11-23T00:00:00Z\", \"session_id\": \"sess-dry-1\", \"usage\": {\"input_tokens\": 10, \"output_tokens\": 5}, \"redacted\": false, \"messages\": [{\"type\": \"user\", \"payload\": {\"text\": \"hi\"}}, {\"type\": \"assistant\", \"payload\": {\"text\": \"hello\"}}]}",
    )
    .unwrap();

    let (out, err, code) = run(&["import", file.to_str().unwrap(), "--dry-run"]);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("would import 2 message(s)"), "stdout: {out}");

    let (out, err, code) = run(&["import", file.to_str().unwrap(), "--dry-run", "--quiet"]);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(
        !out.contains("would import 2 message(s)"),
        "quiet dry-run must print nothing, stdout: {out}"
    );
}

#[test]
fn builtin_install_writes_the_named_skill_content() {
    // Kills skills.rs:607: install_builtin finds the builtin by name, so
    // flipping `==` to `!=` would install another skill's files under
    // this name. The manifest comes from the name, but SKILL.md comes
    // from the found entry, so assert on the file content.
    let home = TempDir::new("dry_quiet_home6");
    let cwd = TempDir::new("dry_quiet_cwd6");
    let run = |args: &[&str]| {
        let args: Vec<String> = args.iter().map(|x| x.to_string()).collect();
        ZenRun::new("dry_quiet", &home, &cwd)
            .args(args)
            .run_output()
    };

    let (_, err, code) = run(&["skill", "install", "--yes", "builtin:tdd"]);
    assert_eq!(code, 0, "stderr: {err}");
    let skill_md = std::fs::read_to_string(home.path().join(".zen/skills/tdd/SKILL.md")).unwrap();
    assert!(
        skill_md.contains("name: tdd"),
        "installed SKILL.md is not the tdd one: {skill_md}"
    );
    assert!(
        !skill_md.contains("name: token-diet"),
        "installed SKILL.md came from another builtin: {skill_md}"
    );
}

#[test]
fn secret_register_dry_run_reports_what_it_would_replace() {
    // Kills secret.rs:917 (zen-core preview_register_secret): the
    // existing entry is found by name, so flipping `==` to `!=` reports
    // no replacement for a name that is already taken.
    let home = TempDir::new("dry_quiet_home7");
    let cwd = TempDir::new("dry_quiet_cwd7");
    let run = |args: &[&str]| {
        let args: Vec<String> = args.iter().map(|x| x.to_string()).collect();
        ZenRun::new("dry_quiet", &home, &cwd)
            .args(args)
            .run_output()
    };
    let base = [
        "secret",
        "register",
        "--name",
        "DRY_Q_KEY",
        "--class",
        "seat",
        "--service",
        "model-service",
        "--owner",
        "zc-developer",
        "--by",
        "zc-leader",
        "--default-until-days",
        "30",
        "--rotation-days",
        "30",
        "--reason",
        "msg-1",
    ];

    as_seat(&home, &cwd, "zc-leader");
    let (_, err, code) = run(&base);
    assert_eq!(code, 0, "stderr: {err}");

    // A taken name is refused without --force, even for a preview:
    // pass --force so the dry run shows the replacement instead.
    let mut dry = base.to_vec();
    dry.push("--force");
    dry.push("--dry-run");
    let (out, err, code) = run(&dry);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(
        out.contains("replaces: DRY_Q_KEY"),
        "dry-run must name the registration it would replace, stdout: {out}"
    );
}

#[test]
fn skill_install_local_dry_run_uses_manifest_name() {
    // Kills skills.rs:1490: with a manifest present the manifest name
    // wins over the directory name, so dropping the `!` in
    // `if !m.name.trim().is_empty()` prints the directory name instead.
    let home = TempDir::new("dry_quiet_home8");
    let cwd = TempDir::new("dry_quiet_cwd8");
    let run = |args: &[&str]| {
        let args: Vec<String> = args.iter().map(|x| x.to_string()).collect();
        ZenRun::new("dry_quiet", &home, &cwd)
            .args(args)
            .run_output()
    };

    let fixture = cwd.path().join("local-dir");
    std::fs::create_dir_all(&fixture).unwrap();
    std::fs::write(
        fixture.join("SKILL.md"),
        "---\nname: manifest-named\ndescription: Manifest named skill\nallowed-tools: read\n---\n\n# M\n",
    )
    .unwrap();
    std::fs::write(
        fixture.join("zen-plugin.json"),
        "{\"name\": \"manifest-named\", \"version\": \"0.3.0\", \"description\": \"Manifest named skill\", \"author\": \"\"}",
    )
    .unwrap();

    let (out, err, code) = run(&["skill", "install", "--dry-run", "./local-dir"]);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(
        out.contains("would install skill manifest-named v0.3.0"),
        "stdout: {out}"
    );
    assert!(
        !out.contains("would install skill local-dir"),
        "manifest name must win over the directory name, stdout: {out}"
    );
}

// Issue #695: the identity subcommands print their result unless
// --quiet. Each `if !quiet` guard is pinned from both sides.
#[test]
fn secret_identity_commands_print_unless_quiet() {
    let home = TempDir::new("dry_quiet_id_home");
    let cwd = TempDir::new("dry_quiet_id_cwd");
    let run = |args: &[&str]| {
        let args: Vec<String> = args.iter().map(|x| x.to_string()).collect();
        ZenRun::new("dry_quiet", &home, &cwd)
            .args(args)
            .run_output()
    };

    let (out, err, code) = run(&["secret", "identity", "init", "--seat", "zc-leader"]);
    assert_eq!(code, 0, "init stderr: {err}");
    assert!(out.contains("zc-leader"), "init stdout: {out}");
    let public_key = out
        .split_whitespace()
        .find(|w| w.len() == 64 && w.chars().all(|c| c.is_ascii_hexdigit()))
        .expect("init prints the public key")
        .to_string();

    let (out, err, code) = run(&["secret", "identity", "show"]);
    assert_eq!(code, 0, "show stderr: {err}");
    assert!(out.contains("zc-leader"), "show stdout: {out}");

    let (out, err, code) = run(&["secret", "identity", "show", "--quiet"]);
    assert_eq!(code, 0, "show --quiet stderr: {err}");
    assert!(out.trim().is_empty(), "show --quiet stdout: {out}");

    let (out, err, code) = run(&[
        "secret",
        "identity",
        "register",
        "--seat",
        "zc-leader",
        "--public-key",
        &public_key,
    ]);
    assert_eq!(code, 0, "register stderr: {err}");
    assert!(out.contains("zc-leader"), "register stdout: {out}");

    let (out, err, code) = run(&[
        "secret",
        "identity",
        "register",
        "--seat",
        "zc-leader",
        "--public-key",
        &public_key,
        "--quiet",
    ]);
    assert_eq!(code, 0, "register --quiet stderr: {err}");
    assert!(out.trim().is_empty(), "register --quiet stdout: {out}");
}
