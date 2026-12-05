//! Issue #695: the `zen secret` identity/verify commands print
//! their result unless `--quiet` is given, and `/done` answers
//! locally with the done-check report instead of calling a model.
//! Issue #704: the same holds for `secret use` and `secret check`.

mod common;

use chrono::{Duration, Utc};
use common::{TempDir, ZenRun};

fn stdout(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn secret(home: &TempDir, cwd: &TempDir, args: &[&str], quiet: bool) -> std::process::Output {
    let mut run = ZenRun::new("secret-cli", home, cwd).args(args.iter().copied());
    if quiet {
        run = run.arg("--quiet");
    }
    run.run()
}

fn init_leader(home: &TempDir, cwd: &TempDir, quiet: bool) -> std::process::Output {
    secret(
        home,
        cwd,
        &["secret", "identity", "init", "--seat", "zc-leader"],
        quiet,
    )
}

#[test]
fn secret_identity_init_prints_unless_quiet() {
    let home = TempDir::new("secret-init-home");
    let cwd = TempDir::new("secret-init-cwd");
    let out = init_leader(&home, &cwd, false);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("identity zc-leader"), "{text}");
    assert!(text.contains("register this public key"), "{text}");

    let home2 = TempDir::new("secret-init-home2");
    let out = init_leader(&home2, &cwd, true);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stdout(&out).trim().is_empty(), "{}", stdout(&out));
    // Quiet suppresses the printout, not the work.
    let out = secret(&home2, &cwd, &["secret", "identity", "show"], false);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(
        stdout(&out).contains("identity zc-leader"),
        "{}",
        stdout(&out)
    );
}

#[test]
fn secret_identity_show_prints_unless_quiet() {
    let home = TempDir::new("secret-show-home");
    let cwd = TempDir::new("secret-show-cwd");
    init_leader(&home, &cwd, true);

    let out = secret(&home, &cwd, &["secret", "identity", "show"], false);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(
        stdout(&out).contains("identity zc-leader"),
        "{}",
        stdout(&out)
    );

    let out = secret(&home, &cwd, &["secret", "identity", "show"], true);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stdout(&out).trim().is_empty(), "{}", stdout(&out));
}

#[test]
fn secret_identity_register_prints_unless_quiet() {
    let home = TempDir::new("secret-register-home");
    let cwd = TempDir::new("secret-register-cwd");
    let out = init_leader(&home, &cwd, false);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let public_key = stdout(&out)
        .lines()
        .find_map(|l| l.strip_prefix("identity zc-leader "))
        .expect("identity line with public key")
        .trim()
        .to_string();

    let out = secret(
        &home,
        &cwd,
        &[
            "secret",
            "identity",
            "register",
            "--seat",
            "zc-leader",
            "--public-key",
            &public_key,
        ],
        false,
    );
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(
        stdout(&out).contains("registered approver zc-leader"),
        "{}",
        stdout(&out)
    );

    let out = secret(
        &home,
        &cwd,
        &[
            "secret",
            "identity",
            "register",
            "--seat",
            "zen",
            "--public-key",
            &public_key,
        ],
        true,
    );
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stdout(&out).trim().is_empty(), "{}", stdout(&out));
}

#[test]
fn secret_verify_prints_unless_quiet() {
    let home = TempDir::new("secret-verify-home");
    let cwd = TempDir::new("secret-verify-cwd");

    let out = secret(&home, &cwd, &["secret", "verify"], false);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(
        stdout(&out).contains("no decisions recorded"),
        "{}",
        stdout(&out)
    );

    let out = secret(&home, &cwd, &["secret", "verify"], true);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stdout(&out).trim().is_empty(), "{}", stdout(&out));
}

/// Switch the acting seat: a store holds exactly one identity, so
/// swap the cached file for the next seat in. The identity is
/// inited once per seat and cached: re-init would rotate the key
/// and break the registered approver binding.
fn as_seat(home: &TempDir, cwd: &TempDir, seat: &str) {
    let cache_dir = home.path().join("test-identities");
    std::fs::create_dir_all(&cache_dir).unwrap();
    let cache = cache_dir.join(format!("{seat}.json"));
    let store_identity = home.path().join(".zen/seat-identity.json");
    if cache.exists() {
        std::fs::copy(&cache, &store_identity).unwrap();
    } else {
        let _ = std::fs::remove_file(&store_identity);
        let out = secret(
            home,
            cwd,
            &["secret", "identity", "init", "--seat", seat],
            true,
        );
        assert!(out.status.success(), "init {seat}: {}", stderr(&out));
        std::fs::copy(&store_identity, &cache).unwrap();
    }
}

/// File a request as zd-developer and return its id (the first
/// token of the printed line).
fn request_id(home: &TempDir, cwd: &TempDir, until: &str) -> String {
    let out = secret(
        home,
        cwd,
        &[
            "secret",
            "request",
            "--name",
            "MODEL_API_KEY",
            "--purpose",
            "verification runs",
            "--scope",
            "task:DS-7",
            "--until",
            until,
            "--seat",
            "zd-developer",
        ],
        false,
    );
    assert!(out.status.success(), "request: {}", stderr(&out));
    stdout(&out)
        .split_whitespace()
        .next()
        .expect("request id in output")
        .to_string()
}

/// Approve as zc-leader, then issue as z-ops.
fn approve_and_issue(home: &TempDir, cwd: &TempDir, id: &str) {
    as_seat(home, cwd, "zc-leader");
    let out = secret(
        home,
        cwd,
        &[
            "secret",
            "approve",
            "--request",
            id,
            "--by",
            "zc-leader",
            "--evidence",
            "tin 8071",
        ],
        true,
    );
    assert!(out.status.success(), "approve {id}: {}", stderr(&out));
    as_seat(home, cwd, "z-ops");
    let out = secret(
        home,
        cwd,
        &["secret", "issue", "--request", id, "--by", "z-ops"],
        true,
    );
    assert!(out.status.success(), "issue {id}: {}", stderr(&out));
}

#[test]
fn secret_use_and_check_print_unless_quiet() {
    // Issue #704, mutant kill: `use` and `check` print their
    // result unless `--quiet` is given. Dropping the `!` in
    // `if !quiet` silences the loud run and prints the quiet one.
    // A real subprocess is used: the test harness captures
    // `println!` output in-process, so fd redirection cannot see it.
    let home = TempDir::new("secret-use-quiet-home");
    let cwd = TempDir::new("secret-use-quiet-cwd");
    let out = init_leader(&home, &cwd, false);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let public_key = stdout(&out)
        .lines()
        .find_map(|l| l.strip_prefix("identity zc-leader "))
        .expect("identity line with public key")
        .trim()
        .to_string();
    // Cache the leader identity for the seat switches below.
    let cache_dir = home.path().join("test-identities");
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::copy(
        home.path().join(".zen/seat-identity.json"),
        cache_dir.join("zc-leader.json"),
    )
    .unwrap();
    let out = secret(
        &home,
        &cwd,
        &[
            "secret",
            "identity",
            "register",
            "--seat",
            "zc-leader",
            "--public-key",
            &public_key,
        ],
        true,
    );
    assert!(out.status.success(), "register approver: {}", stderr(&out));
    // Register z-ops as an approver too: `check` verifies the
    // issuance against the issuer's registered key.
    as_seat(&home, &cwd, "z-ops");
    let out = secret(&home, &cwd, &["secret", "identity", "show"], false);
    assert!(out.status.success(), "show z-ops: {}", stderr(&out));
    let ops_key = stdout(&out)
        .lines()
        .find_map(|l| l.strip_prefix("identity z-ops "))
        .expect("identity line with public key")
        .trim()
        .to_string();
    // Only the Leader (or Zen) registers approver keys.
    as_seat(&home, &cwd, "zc-leader");
    let out = secret(
        &home,
        &cwd,
        &[
            "secret",
            "identity",
            "register",
            "--seat",
            "z-ops",
            "--public-key",
            &ops_key,
        ],
        true,
    );
    assert!(
        out.status.success(),
        "register z-ops approver: {}",
        stderr(&out)
    );
    let out = secret(
        &home,
        &cwd,
        &[
            "secret",
            "register",
            "--name",
            "MODEL_API_KEY",
            "--class",
            "seat",
            "--service",
            "model-service",
            "--owner",
            "zc-leader",
            "--by",
            "zc-leader",
            "--default-until-days",
            "7",
            "--rotation-days",
            "90",
            "--reason",
            "tin 8071",
        ],
        true,
    );
    assert!(out.status.success(), "register secret: {}", stderr(&out));
    let until = (Utc::now() + Duration::days(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    // Two issued requests: one per quiet mode, so each `use` is a
    // first use.
    as_seat(&home, &cwd, "zd-developer");
    let id_loud = request_id(&home, &cwd, &until);
    let id_quiet = request_id(&home, &cwd, &until);
    assert_ne!(id_loud, id_quiet);
    approve_and_issue(&home, &cwd, &id_loud);
    approve_and_issue(&home, &cwd, &id_quiet);
    as_seat(&home, &cwd, "zd-developer");

    let out = secret(
        &home,
        &cwd,
        &[
            "secret",
            "check",
            "--request",
            &id_loud,
            "--seat",
            "zd-developer",
        ],
        false,
    );
    assert!(out.status.success(), "check: {}", stderr(&out));
    assert!(
        stdout(&out).contains(&format!("allowed request {id_loud}")),
        "loud check must print: {}",
        stdout(&out)
    );
    let out = secret(
        &home,
        &cwd,
        &[
            "secret",
            "check",
            "--request",
            &id_loud,
            "--seat",
            "zd-developer",
        ],
        true,
    );
    assert!(out.status.success(), "quiet check: {}", stderr(&out));
    assert!(
        stdout(&out).trim().is_empty(),
        "quiet check must not print: {}",
        stdout(&out)
    );

    let out = secret(
        &home,
        &cwd,
        &[
            "secret",
            "use",
            "--request",
            &id_loud,
            "--seat",
            "zd-developer",
        ],
        false,
    );
    assert!(out.status.success(), "use: {}", stderr(&out));
    assert!(
        stdout(&out).contains(&format!("used {id_loud}: state active")),
        "loud use must print: {}",
        stdout(&out)
    );
    let out = secret(
        &home,
        &cwd,
        &[
            "secret",
            "use",
            "--request",
            &id_quiet,
            "--seat",
            "zd-developer",
        ],
        true,
    );
    assert!(out.status.success(), "quiet use: {}", stderr(&out));
    assert!(
        stdout(&out).trim().is_empty(),
        "quiet use must not print: {}",
        stdout(&out)
    );
}

#[test]
fn done_command_reports_done_checks_without_a_model_call() {
    let home = TempDir::new("done-home");
    let cwd = TempDir::new("done-cwd");
    // The base URL is unreachable on purpose: /done is a local
    // command and must answer without any model call.
    let out = ZenRun::new("done", &home, &cwd)
        .args([
            "-p",
            "--bare",
            "--setting-sources",
            "",
            "--model",
            "mock-model",
            "--base-url",
            "http://127.0.0.1:9/v1",
            "/done",
        ])
        .run();
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("definition of done"), "{text}");
    assert!(text.contains("[SKIP] tests"), "{text}");
}
