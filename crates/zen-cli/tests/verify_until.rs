#![cfg(unix)]

mod common;

use common::*;

fn base_args() -> Vec<&'static str> {
    vec![
        "-p",
        "--output-format",
        "json",
        "--bare",
        "--setting-sources",
        "",
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn until_passes_first_try_no_retry() {
    let home = TempDir::new("until_home");
    let cwd = TempDir::new("until_cwd");
    let server = MockServer::start(vec![Reply::text("did the thing")]).await;
    let (stdout, stderr, code) = tokio::time::timeout(TEST_TIMEOUT, async {
        ZenRun::new("until_pass", &home, &cwd)
            .args(base_args())
            .args(["--until", "exit 0"])
            .mock("mock-model", &server)
            .arg("do it")
            .run_output()
    })
    .await
    .expect("timed out");
    assert_eq!(code, 0, "stderr: {}", stderr);
    assert_eq!(last_result(&stdout)["result"], "did the thing");

    assert_eq!(server.finish().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn until_failure_retries_then_gives_up() {
    let home = TempDir::new("until_home");
    let cwd = TempDir::new("until_cwd");

    let server = MockServer::start(vec![
        Reply::text("try one"),
        Reply::text("try two"),
        Reply::text("try three"),
    ])
    .await;
    let (stdout, stderr, code) = tokio::time::timeout(TEST_TIMEOUT, async {
        ZenRun::new("until_fail", &home, &cwd)
            .args(base_args())
            .args(["--until", "exit 3", "--max-verify-retries", "2"])
            .mock("mock-model", &server)
            .arg("do it")
            .run_output()
    })
    .await
    .expect("timed out");
    assert_eq!(code, 1, "stderr: {}", stderr);
    let reqs = server.finish().await;
    assert_eq!(reqs.len(), 3, "expected 1 run + 2 retries");
    let result = last_result(&stdout);
    assert_eq!(result["is_error"], true);
    let text = result["result"].as_str().unwrap_or_default();
    assert!(text.contains("Verify failed"), "{text}");
    assert!(text.contains("exited with code 3"), "{text}");
    assert!(text.contains("3 attempt(s)"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn until_failure_output_feeds_back_into_retry() {
    let home = TempDir::new("until_home");
    let cwd = TempDir::new("until_cwd");
    let server = MockServer::start(vec![Reply::text("first"), Reply::text("fixed")]).await;
    let (stdout, stderr, code) = tokio::time::timeout(TEST_TIMEOUT, async {
        ZenRun::new("until_feedback", &home, &cwd)
            .args(base_args())
            .args([
                "--until",
                "echo VERIFY-OUTPUT-MARKER; exit 1",
                "--max-verify-retries",
                "1",
            ])
            .mock("mock-model", &server)
            .arg("do it")
            .run_output()
    })
    .await
    .expect("timed out");
    assert_eq!(code, 1, "stderr: {}", stderr);
    let reqs = server.finish().await;
    assert_eq!(reqs.len(), 2);

    let retry_text = request_messages_text(&reqs[1]);
    assert!(retry_text.contains("VERIFY-OUTPUT-MARKER"), "{retry_text}");
    assert!(retry_text.contains("verification command"), "{retry_text}");
    assert_eq!(last_result(&stdout)["is_error"], true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn until_retry_succeeds_when_command_passes() {
    let home = TempDir::new("until_home");
    let cwd = TempDir::new("until_cwd");

    cwd.write("counter", "0");
    let server = MockServer::start(vec![Reply::text("first"), Reply::text("fixed")]).await;
    let (stdout, stderr, code) = tokio::time::timeout(TEST_TIMEOUT, async {
        ZenRun::new("until_eventual", &home, &cwd)
            .args(base_args())
            .args([
                "--until",
                "n=$(cat counter); n=$((n+1)); echo $n > counter; test $n -ge 2",
                "--max-verify-retries",
                "3",
            ])
            .mock("mock-model", &server)
            .arg("do it")
            .run_output()
    })
    .await
    .expect("timed out");
    assert_eq!(code, 0, "stderr: {}", stderr);
    assert_eq!(last_result(&stdout)["result"], "fixed");
    assert_eq!(server.finish().await.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn until_emits_verify_event_in_stream_json() {
    let home = TempDir::new("until_home");
    let cwd = TempDir::new("until_cwd");
    let server = MockServer::start(vec![Reply::text("done")]).await;
    let (stdout, stderr, code) = tokio::time::timeout(TEST_TIMEOUT, async {
        ZenRun::new("until_stream", &home, &cwd)
            .args([
                "-p",
                "--output-format",
                "stream-json",
                "--bare",
                "--setting-sources",
                "",
            ])
            .args(["--until", "exit 0"])
            .mock("mock-model", &server)
            .arg("do it")
            .run_output()
    })
    .await
    .expect("timed out");
    assert_eq!(code, 0, "stderr: {}", stderr);

    assert!(
        stdout.contains("\"hook_event_name\":\"verify\""),
        "no verify event in stream-json output"
    );
    assert!(stdout.contains("\"type\":\"system\""));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_mode_plans_first_then_executes_with_yes() {
    let home = TempDir::new("plan_home");
    let cwd = TempDir::new("plan_cwd");
    let server = MockServer::start(vec![
        Reply::text("1. Create foo.txt\n2. Done\nExitPlanMode"),
        Reply::text("executed"),
    ])
    .await;
    let (stdout, stderr, code) = tokio::time::timeout(TEST_TIMEOUT, async {
        ZenRun::new("plan_yes", &home, &cwd)
            .args(base_args())
            .args(["--plan", "--yes"])
            .mock("mock-model", &server)
            .arg("make foo")
            .run_output()
    })
    .await
    .expect("timed out");
    assert_eq!(code, 0, "stderr: {}", stderr);
    let reqs = server.finish().await;
    assert_eq!(reqs.len(), 2, "plan turn + execution turn");

    let plan_sys = system_message(&reqs[0]);
    assert!(plan_sys.contains("Plan mode"), "{plan_sys}");
    let plan_tools = request_tool_names(&reqs[0]);
    assert!(
        !plan_tools.iter().any(|t| t == "Write"),
        "Write visible in plan mode: {plan_tools:?}"
    );

    let exec_tools = request_tool_names(&reqs[1]);
    assert!(
        exec_tools.iter().any(|t| t == "Write"),
        "Write missing in exec turn: {exec_tools:?}"
    );
    let exec_text = request_messages_text(&reqs[1]);
    assert!(exec_text.contains("Approved plan"), "{exec_text}");
    assert!(exec_text.contains("Create foo.txt"), "{exec_text}");

    assert_eq!(last_result(&stdout)["result"], "executed");
}

/// Issue #248: `-p --permission-mode plan` printed the trailing
/// `ExitPlanMode` marker instead of stripping it. The marker is the
/// internal signal to leave plan mode, not plan content.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_mode_headless_strips_exit_marker() {
    let home = TempDir::new("plan_strip_home");
    let cwd = TempDir::new("plan_strip_cwd");
    let server = MockServer::start(vec![Reply::text(
        "1. Create foo.txt\n2. Done\nExitPlanMode",
    )])
    .await;
    let (stdout, stderr, code) = tokio::time::timeout(TEST_TIMEOUT, async {
        ZenRun::new("plan_strip", &home, &cwd)
            .args(base_args())
            .args(["--permission-mode", "plan"])
            .mock("mock-model", &server)
            .arg("make foo")
            .run_output()
    })
    .await
    .expect("timed out");
    assert_eq!(code, 0, "stderr: {}", stderr);
    let result = last_result(&stdout)["result"].as_str().unwrap().to_string();
    assert_eq!(result, "1. Create foo.txt\n2. Done");
    assert!(!result.contains("ExitPlanMode"), "{result}");
}

/// The plan turn must NOT run `--until` verification: run_plan_flow
/// clears `until` on the plan-phase Cli, so a failing verify command
/// only gates the execution turn. If the plan turn verified, the
/// failing command would abort the plan before anything executes
/// (and the run would make only 1 request instead of 2).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_turn_does_not_run_until_verification() {
    let home = TempDir::new("plan_until_home");
    let cwd = TempDir::new("plan_until_cwd");
    let server = MockServer::start(vec![
        Reply::text("1. Create foo.txt\n2. Done\nExitPlanMode"),
        Reply::text("executed"),
    ])
    .await;
    let (stdout, stderr, code) = tokio::time::timeout(TEST_TIMEOUT, async {
        ZenRun::new("plan_until", &home, &cwd)
            .args(base_args())
            .args([
                "--plan",
                "--yes",
                "--until",
                "exit 1",
                "--max-verify-retries",
                "0",
            ])
            .mock("mock-model", &server)
            .arg("make foo")
            .run_output()
    })
    .await
    .expect("timed out");
    // The execution turn ran and its verify failed: exit 1, and the
    // result is the exec turn's output plus the verify failure note.
    assert_eq!(code, 1, "stderr: {}", stderr);
    let reqs = server.finish().await;
    assert_eq!(reqs.len(), 2, "plan turn + execution turn");
    let result = last_result(&stdout)["result"].as_str().unwrap().to_string();
    assert!(result.contains("executed"), "{result}");
    assert!(result.contains("Verify failed"), "{result}");
}

const SCHEMA_ANSWER_NUMBER: &str = r#"{"type":"object","properties":{"answer":{"type":"number"}},"required":["answer"],"additionalProperties":false}"#;

// Issue #252: a schema validation failure must be visible in the stdout
// JSON, not only in the exit code. Before the fix the result record said
// is_error:false / subtype:success while the process exited 2.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_schema_failure_marks_result_error() {
    let home = TempDir::new("schema_home");
    let cwd = TempDir::new("schema_cwd");
    let schema = cwd.write("schema.json", SCHEMA_ANSWER_NUMBER);
    let server = MockServer::start(vec![Reply::text("Hello!")]).await;
    let (stdout, stderr, code) = tokio::time::timeout(TEST_TIMEOUT, async {
        ZenRun::new("schema_fail", &home, &cwd)
            .args(base_args())
            .arg("--json-schema")
            .arg(schema.to_string_lossy())
            .mock("mock-model", &server)
            .arg("Say hello in plain text, no JSON.")
            .run_output()
    })
    .await
    .expect("timed out");
    assert_eq!(code, 2, "stderr: {}", stderr);
    assert!(
        stderr.contains("JSON schema validation failed"),
        "stderr: {}",
        stderr
    );
    let result = last_result(&stdout);
    assert_eq!(result["is_error"], true, "stdout: {}", stdout);
    assert_eq!(
        result["subtype"], "schema_validation_failed",
        "stdout: {}",
        stdout
    );
    assert_eq!(result["result"], "Hello!");
    let schema_error = result["schema_error"].as_str().unwrap_or_default();
    assert!(
        schema_error.contains("not valid JSON"),
        "stdout: {}",
        stdout
    );
    assert_eq!(server.finish().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_schema_valid_output_passes() {
    let home = TempDir::new("schema_home");
    let cwd = TempDir::new("schema_cwd");
    let schema = cwd.write("schema.json", SCHEMA_ANSWER_NUMBER);
    let server = MockServer::start(vec![Reply::text(r#"{"answer": 42}"#)]).await;
    let (stdout, stderr, code) = tokio::time::timeout(TEST_TIMEOUT, async {
        ZenRun::new("schema_pass", &home, &cwd)
            .args(base_args())
            .arg("--json-schema")
            .arg(schema.to_string_lossy())
            .mock("mock-model", &server)
            .arg("Answer 42 as JSON.")
            .run_output()
    })
    .await
    .expect("timed out");
    assert_eq!(code, 0, "stderr: {}", stderr);
    let result = last_result(&stdout);
    assert_eq!(result["is_error"], false, "stdout: {}", stdout);
    assert!(result.get("schema_error").is_none(), "stdout: {}", stdout);
    assert_eq!(server.finish().await.len(), 1);
}

// Issue #252 (smaller finding): a bad schema path must fail before any
// model call, with exit 4 (VALIDATION) and a message naming the flag.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_schema_bad_path_fails_fast_before_model_call() {
    let home = TempDir::new("schema_home");
    let cwd = TempDir::new("schema_cwd");
    let missing = cwd.path().join("missing-schema.json");
    let server = MockServer::start(vec![Reply::text("Hello!")]).await;
    let (stdout, stderr, code) = tokio::time::timeout(TEST_TIMEOUT, async {
        ZenRun::new("schema_badpath", &home, &cwd)
            .args(base_args())
            .arg("--json-schema")
            .arg(missing.to_string_lossy())
            .mock("mock-model", &server)
            .arg("Say hello.")
            .run_output()
    })
    .await
    .expect("timed out");
    assert_eq!(code, 4, "stderr: {}", stderr);
    assert!(stderr.contains("--json-schema"), "stderr: {}", stderr);
    assert!(stderr.contains("missing-schema.json"), "stderr: {}", stderr);
    // Issue #462: in JSON mode the prompt build must stay quiet and
    // defer to the load check below; a warning here would mean the
    // prompt build pre-empted the exit-4 path.
    assert!(
        !stderr.contains("ignoring --json-schema"),
        "stderr: {}",
        stderr
    );
    let result = last_result(&stdout);
    assert_eq!(result["is_error"], true, "stdout: {}", stdout);
    assert!(
        result["schema_error"].as_str().is_some(),
        "stdout: {}",
        stdout
    );
    assert_eq!(
        server.finish().await.len(),
        0,
        "no model call should happen"
    );
}

// In text output mode --json-schema stays a warned no-op: a bad path
// must not fail the run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_schema_ignored_in_text_mode() {
    let home = TempDir::new("schema_home");
    let cwd = TempDir::new("schema_cwd");
    let missing = cwd.path().join("missing-schema.json");
    let server = MockServer::start(vec![Reply::text("hi")]).await;
    let (stdout, stderr, code) = tokio::time::timeout(TEST_TIMEOUT, async {
        ZenRun::new("schema_text", &home, &cwd)
            .args([
                "-p",
                "--output-format",
                "text",
                "--bare",
                "--setting-sources",
                "",
            ])
            .arg("--json-schema")
            .arg(missing.to_string_lossy())
            .mock("mock-model", &server)
            .arg("Say hi.")
            .run_output()
    })
    .await
    .expect("timed out");
    assert_eq!(code, 0, "stderr: {}", stderr);
    assert!(
        stderr.contains("warning: --json-schema requires --output-format json"),
        "stderr: {}",
        stderr
    );
    // Issue #462: the unreadable path must also warn loudly from the
    // prompt build, not just from the post-run check above.
    assert!(stderr.contains("cannot read schema"), "stderr: {}", stderr);
    assert!(stdout.contains("hi"), "stdout: {}", stdout);
    assert_eq!(server.finish().await.len(), 1);
}
