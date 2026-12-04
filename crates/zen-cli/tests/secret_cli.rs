//! Issue #695: the `zen secret` identity/verify commands print
//! their result unless `--quiet` is given, and `/done` answers
//! locally with the done-check report instead of calling a model.

mod common;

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
