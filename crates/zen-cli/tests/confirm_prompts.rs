//! Confirm prompts for `/clear` (B6) and `/undo` (B7).
//!
//! Both prompts only ask when stdin is a terminal, so they are exercised
//! under `script(1)`, which gives the child a pty. Piped stdin (the usual
//! e2e harness) takes the old behaviour and never reaches the prompt
//! code, which is why these mutants survived until now.
//!
//! Linux-only: `script -qec` is the util-linux spelling; the mutants job
//! runs on ubuntu-latest, and the Windows test workflow skips this file.
#![cfg(target_os = "linux")]

mod common;

use common::*;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

fn tool_call(id: &str, name: &str, args: serde_json::Value) -> Reply {
    Reply::with_tool_calls(
        "",
        Some(serde_json::json!([{
            "id": id,
            "type": "function",
            "function": {"name": name, "arguments": args.to_string()}
        }])),
    )
}

/// Wall-clock ceiling for one `run_pty` session. Deliberately above
/// the shared 60s `TEST_TIMEOUT` (#622): under a full parallel suite a
/// turn that builds a 10 MB checkpoint preview can take tens of seconds
/// on a 4-vCPU machine, and the ceiling must not be the thing that
/// fails a healthy turn.
const PTY_TIMEOUT: Duration = Duration::from_secs(120);

/// Strip ANSI escape sequences so markers match the visible text
/// regardless of the theme's colour codes.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.next() == Some('[') {
                for c2 in chars.by_ref() {
                    if ('@'..='~').contains(&c2) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// Run the zen binary under `script` so its stdin is a real terminal.
/// Lines are written one at a time, each only after the child's output
/// shows the prompt that reads it (`wait_for[i]` must appear in the
/// output, in order, before `lines[i]` is written). The old fixed
/// 500 ms pause let the confirm answer arrive before the question was
/// printed: rustyline had already swallowed it into its own buffer, so
/// `prompt_yes_no`'s separate `stdin().read_line` blocked until the
/// timeout (#622). Waiting for the prompt removes that race instead of
/// moving it later.
/// Returns (stdout with CRLF normalised, exit code).
fn run_pty(
    home: &TempDir,
    cwd: &TempDir,
    server: &MockServer,
    lines: &[&str],
    wait_for: &[&str],
) -> (String, i32) {
    assert_eq!(
        lines.len(),
        wait_for.len(),
        "run_pty: lines and wait_for must pair up"
    );
    let cmdline = format!(
        "{} --setting-sources '' --permission-mode bypassPermissions --model mock-model --base-url {}",
        zen_bin().display(),
        server.base_url()
    );
    let mut child = scrub_zen_env(Command::new("script"))
        .args(["-qec", &cmdline, "/dev/null"])
        .current_dir(cwd.path())
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("TERM", "xterm")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn script");
    let mut stdin = child.stdin.take().expect("pty stdin");
    let mut stdout_pipe = child.stdout.take().expect("pty stdout");
    // The reader thread owns the stdout pipe and appends to the shared
    // buffer; the writer thread polls it for the next prompt marker.
    let output = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let output_r = Arc::clone(&output);
    let reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = [0u8; 8192];
        loop {
            match stdout_pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => output_r.lock().unwrap().extend_from_slice(&buf[..n]),
                Err(_) => break,
            }
        }
    });
    let done = Arc::new(AtomicBool::new(false));
    let written = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let done_w = Arc::clone(&done);
    let written_w = Arc::clone(&written);
    let output_w = Arc::clone(&output);
    let owned: Vec<String> = lines.iter().map(|s| s.to_string()).collect();
    let markers: Vec<String> = wait_for.iter().map(|s| s.to_string()).collect();
    let start = Instant::now();
    let deadline = start + PTY_TIMEOUT;
    let writer = std::thread::spawn(move || {
        let mut search_from = 0usize;
        for (line, marker) in owned.iter().zip(markers.iter()) {
            // Wait for the prompt that reads this line (or the session
            // ending: `done` is set when the child exits or times out).
            loop {
                if done_w.load(Ordering::SeqCst) {
                    return;
                }
                let stripped = {
                    let buf = output_w.lock().unwrap();
                    strip_ansi(&String::from_utf8_lossy(&buf))
                };
                let from = search_from.min(stripped.len());
                if let Some(at) = stripped[from..].find(marker.as_str()) {
                    search_from = from + at + marker.len();
                    break;
                }
                if Instant::now() > deadline {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            if stdin.write_all(line.as_bytes()).is_err() {
                break;
            }
            if stdin.write_all(b"\n").is_err() {
                break;
            }
            let _ = stdin.flush();
            written_w.fetch_add(1, Ordering::SeqCst);
        }
        while !done_w.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(200));
        }
    });
    loop {
        match child.try_wait().expect("try_wait") {
            Some(status) => {
                done.store(true, Ordering::SeqCst);
                let _ = writer.join();
                let _ = reader.join();
                let out = {
                    let buf = output.lock().unwrap();
                    String::from_utf8_lossy(&buf).replace("\r\n", "\n")
                };
                return (out, status.code().unwrap_or(-1));
            }
            None => {
                if Instant::now() > deadline {
                    let _ = child.kill();
                    done.store(true, Ordering::SeqCst);
                    let _ = writer.join();
                    let _ = child.wait();
                    let _ = reader.join();
                    let out = {
                        let buf = output.lock().unwrap();
                        String::from_utf8_lossy(&buf).replace("\r\n", "\n")
                    };
                    panic!(
                        "zen under pty exceeded {:?} (elapsed {:?}, wrote {}/{} lines)\nstdout: {}",
                        PTY_TIMEOUT,
                        start.elapsed(),
                        written.load(Ordering::SeqCst),
                        lines.len(),
                        out
                    );
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_asks_and_keeps_on_no() {
    // Kills repl.rs:1258 (delete ! on messages().is_empty()) and :1260
    // (delete ! on prompt_yes_no): with a non-empty conversation and an
    // "n" answer the conversation must be kept, not cleared.
    let home = TempDir::new("b6_home");
    let cwd = TempDir::new("b6_cwd");
    let server = MockServer::start(vec![Reply::text("hi")]).await;
    let (stdout, code) = run_pty(
        &home,
        &cwd,
        &server,
        &["hello", "/clear", "n", "/exit"],
        &[
            "> ",
            "> ",
            "Clear the conversation and start a new session?",
            "> ",
        ],
    );
    assert_eq!(code, 0, "stdout {stdout}");
    assert!(
        stdout.contains("Clear the conversation and start a new session?"),
        "{stdout}"
    );
    assert!(
        stdout.contains("Kept the current conversation."),
        "{stdout}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_edit_asks_and_keeps_on_no() {
    // Restored-only preview. Kills repl.rs:2362 (delete ! on
    // restored.is_empty()) and :2381 (delete ! on prompt_yes_no).
    let home = TempDir::new("b7_edit_home");
    let cwd = TempDir::new("b7_edit_cwd");
    cwd.write("a.txt", "old line\nkeep\n");
    let server = MockServer::start(vec![
        tool_call("r1", "Read", serde_json::json!({"file_path": "a.txt"})),
        tool_call(
            "e1",
            "Edit",
            serde_json::json!({"file_path": "a.txt", "old_string": "old line", "new_string": "new line"}),
        ),
        Reply::text("edited"),
    ])
    .await;
    let (stdout, code) = run_pty(
        &home,
        &cwd,
        &server,
        &["edit please", "/undo", "n", "/exit"],
        &["> ", "> ", "Undo this turn?", "> "],
    );
    assert_eq!(code, 0, "stdout {stdout}");
    assert!(
        stdout.contains(&format!("restore {}", cwd.path().join("a.txt").display())),
        "{stdout}"
    );
    assert!(stdout.contains("Undo this turn?"), "{stdout}");
    assert!(stdout.contains("Kept the files as they are."), "{stdout}");
    assert!(
        std::fs::read_to_string(cwd.path().join("a.txt"))
            .unwrap()
            .contains("new line"),
        "undo ran despite 'n'"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_create_asks_and_keeps_on_no() {
    // Removed-only preview (the turn only created a file). Kills
    // repl.rs:2363, both the delete-! and the || -> && mutant, and :2381.
    let home = TempDir::new("b7_create_home");
    let cwd = TempDir::new("b7_create_cwd");
    let server = MockServer::start(vec![
        tool_call(
            "w1",
            "Write",
            serde_json::json!({"file_path": "b.txt", "content": "created\n"}),
        ),
        Reply::text("created"),
    ])
    .await;
    let (stdout, code) = run_pty(
        &home,
        &cwd,
        &server,
        &["create please", "/undo", "n", "/exit"],
        &["> ", "> ", "Undo this turn?", "> "],
    );
    assert_eq!(code, 0, "stdout {stdout}");
    assert!(
        stdout.contains(&format!(
            "delete {} (created in that turn)",
            cwd.path().join("b.txt").display()
        )),
        "{stdout}"
    );
    assert!(stdout.contains("Undo this turn?"), "{stdout}");
    assert!(stdout.contains("Kept the files as they are."), "{stdout}");
    assert!(cwd.path().join("b.txt").exists(), "undo ran despite 'n'");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_oversize_file_asks_and_keeps_on_no() {
    // Skipped-only preview: the file is over the 10 MB checkpoint limit,
    // so its entry is Skipped, not Saved. Kills repl.rs:2364, both the
    // delete-! and the || -> && mutant, and :2381.
    let home = TempDir::new("b7_big_home");
    let cwd = TempDir::new("b7_big_cwd");
    let big = format!("BIGFILE-OLD\n{}", "x".repeat(10 * 1024 * 1024));
    std::fs::write(cwd.path().join("big.txt"), big).unwrap();
    let server = MockServer::start(vec![
        tool_call("r1", "Read", serde_json::json!({"file_path": "big.txt"})),
        tool_call(
            "e1",
            "Edit",
            serde_json::json!({"file_path": "big.txt", "old_string": "BIGFILE-OLD", "new_string": "BIGFILE-NEW"}),
        ),
        Reply::text("edited"),
    ])
    .await;
    let (stdout, code) = run_pty(
        &home,
        &cwd,
        &server,
        &["edit big", "/undo", "n", "/exit"],
        &["> ", "> ", "Undo this turn?", "> "],
    );
    assert_eq!(code, 0, "stdout {stdout}");
    assert!(
        stdout.contains(&format!(
            "NOT restore {}",
            cwd.path().join("big.txt").display()
        )),
        "{stdout}"
    );
    assert!(stdout.contains("Undo this turn?"), "{stdout}");
    assert!(stdout.contains("Kept the files as they are."), "{stdout}");
    let after = std::fs::read_to_string(cwd.path().join("big.txt")).unwrap();
    assert!(after.starts_with("BIGFILE-NEW"), "undo ran despite 'n'");
}
