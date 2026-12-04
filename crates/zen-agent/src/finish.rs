use std::time::Duration;

pub const MAX_VERIFY_ROUNDS: usize = 2;

const TAIL_LINES: usize = 40;
const TAIL_CHARS: usize = 4000;

#[derive(Default)]
pub struct FinishGate {
    changed_since_command: Vec<String>,

    changed_since_verify: Vec<String>,
    reminded: bool,
    verify_rounds: usize,
}

#[derive(Debug, PartialEq)]
pub enum Decision {
    Finish,

    FinishWithNote(String),

    Continue(String),
}

impl FinishGate {
    pub fn observe(&mut self, tool: &str, file_path: Option<&str>, is_error: bool) {
        match tool {
            "Edit" | "MultiEdit" | "Write" if !is_error => {
                if let Some(f) = file_path {
                    for list in [
                        &mut self.changed_since_command,
                        &mut self.changed_since_verify,
                    ] {
                        if !list.iter().any(|x| x == f) {
                            list.push(f.to_string());
                        }
                    }
                }
            }

            "Bash" => self.changed_since_command.clear(),
            _ => {}
        }
    }

    pub async fn decide(
        &mut self,
        reminder: bool,
        verify_command: Option<&str>,
        timeout: Duration,
        ctx: &zen_core::ToolContext,
    ) -> Decision {
        if let Some(cmd) = verify_command {
            if self.changed_since_verify.is_empty() {
                return Decision::Finish;
            }
            if self.verify_rounds >= MAX_VERIFY_ROUNDS {
                return Decision::FinishWithNote(format!(
                    "verify: `{}` was not re-run after the last changes ({} automatic rounds used)",
                    cmd, MAX_VERIFY_ROUNDS
                ));
            }
            self.verify_rounds += 1;
            let (passed, status, tail) = run_command(cmd, ctx, timeout).await;
            if passed {
                // Only a passing run clears the pending changes: on failure
                // the changes stay pending, so a later finish attempt with
                // no intervening edit re-runs the check instead of
                // slipping through the `changed_since_verify.is_empty()`
                // shortcut above (issue #353).
                self.changed_since_verify.clear();
                self.changed_since_command.clear();
                return Decision::Finish;
            }
            return Decision::Continue(format!(
                "[zen: automatic check {} of {}: `{}` failed ({}) after your changes. Last lines of output:\n{}\nFix the cause, then finish.]",
                self.verify_rounds, MAX_VERIFY_ROUNDS, cmd, status, tail
            ));
        }
        if reminder && !self.reminded && !self.changed_since_command.is_empty() {
            self.reminded = true;
            return Decision::Continue(format!(
                "[zen: you changed {} file(s) ({}) and have not run any command since. Before finishing, run the project's build/test checks (`/done` runs them for you) and compare the result with the request. If no check applies, say so in your answer.]",
                self.changed_since_command.len(),
                self.changed_since_command.join(", ")
            ));
        }
        Decision::Finish
    }
}

pub(crate) async fn run_command(
    cmd: &str,
    ctx: &zen_core::ToolContext,
    timeout: Duration,
) -> (bool, String, String) {
    let shell = zen_core::resolve_shell("sh");
    let mut c = tokio::process::Command::new(&shell.program);
    c.args(shell.args(cmd))
        .current_dir(ctx.cwd())
        .envs(&ctx.env)
        .kill_on_drop(true);
    // Issue #694: the verify command runs project code the model may
    // have edited, so it gets the Bash treatment: provider keys
    // stripped from the child env (the explicit map and the inherited
    // process env alike) and the OS sandbox applied, failing closed.
    for name in zen_core::all_api_key_env_names(ctx.api_key_env.as_deref()) {
        c.env_remove(name);
    }
    let sandbox = zen_tools::sandbox::SandboxConfig::from_tool_context(ctx);
    if let Err(e) = zen_tools::sandbox::apply_to_command(&mut c, &sandbox) {
        return (false, format!("sandbox: {e}"), String::new());
    }
    c.stdin(std::process::Stdio::null());
    match tokio::time::timeout(timeout, c.output()).await {
        Err(_) => (
            false,
            format!("timed out after {}s", timeout.as_secs()),
            String::new(),
        ),
        Ok(Err(e)) => (false, format!("could not start: {}", e), String::new()),
        Ok(Ok(out)) => {
            let mut text = String::from_utf8_lossy(&out.stdout).to_string();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            let lines: Vec<&str> = text.lines().collect();
            let mut tail = lines[lines.len().saturating_sub(TAIL_LINES)..].join("\n");
            if tail.chars().count() > TAIL_CHARS {
                tail = tail
                    .chars()
                    .rev()
                    .take(TAIL_CHARS)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
            }
            let status = match out.status.code() {
                Some(c) => format!("exit {}", c),
                None => "killed by a signal".into(),
            };
            (out.status.success(), status, tail)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn decide(g: &mut FinishGate, reminder: bool, cmd: Option<&str>) -> Decision {
        let ctx = zen_core::ToolContext::new(std::env::temp_dir(), "finish-test");
        g.decide(reminder, cmd, Duration::from_secs(10), &ctx).await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_command_strips_provider_keys() {
        // Issue #694: the automatic finish-gate verify runs project
        // code; provider keys must not reach the child.
        let mut ctx = zen_core::ToolContext::new(std::env::temp_dir(), "finish-test");
        ctx.env
            .insert("ZEN_API_KEY".to_string(), "sk-secret".to_string());
        ctx.env
            .insert("PLAIN_VAR".to_string(), "visible".to_string());
        let (passed, _status, tail) = run_command(
            "echo A=[$ZEN_API_KEY] D=[$PLAIN_VAR]",
            &ctx,
            Duration::from_secs(10),
        )
        .await;
        assert!(passed, "{tail}");
        assert!(tail.contains("A=[]"), "{tail}");
        assert!(tail.contains("D=[visible]"), "{tail}");
        assert!(!tail.contains("sk-secret"), "{tail}");
    }

    #[tokio::test]
    async fn one_reminder_after_edits_without_a_command() {
        let mut g = FinishGate::default();
        assert_eq!(
            decide(&mut g, true, None).await,
            Decision::Finish,
            "no edits, no reminder"
        );
        g.observe("Edit", Some("a.rs"), false);
        g.observe("Write", Some("b.rs"), false);
        g.observe("Edit", Some("a.rs"), false);
        match decide(&mut g, true, None).await {
            Decision::Continue(t) => assert!(t.contains("2 file(s) (a.rs, b.rs)"), "{}", t),
            d => panic!("expected a reminder, got {:?}", d),
        }
        g.observe("Edit", Some("c.rs"), false);
        assert_eq!(
            decide(&mut g, true, None).await,
            Decision::Finish,
            "only one reminder per turn"
        );
    }

    #[tokio::test]
    async fn a_command_or_failed_edit_means_no_reminder() {
        let mut g = FinishGate::default();
        g.observe("Edit", Some("a.rs"), false);
        g.observe("Bash", None, true);
        assert_eq!(decide(&mut g, true, None).await, Decision::Finish);
        let mut g = FinishGate::default();
        g.observe("Edit", Some("a.rs"), true);
        assert_eq!(decide(&mut g, true, None).await, Decision::Finish);
        let mut g = FinishGate::default();
        g.observe("Edit", Some("a.rs"), false);
        assert_eq!(
            decide(&mut g, false, None).await,
            Decision::Finish,
            "reminder disabled"
        );
    }

    #[tokio::test]
    async fn verify_command_runs_feeds_back_failure_and_caps_rounds() {
        let mut g = FinishGate::default();
        g.observe("Edit", Some("a.rs"), false);
        match decide(&mut g, true, Some("echo first; echo boom >&2; exit 3")).await {
            Decision::Continue(t) => {
                assert!(
                    t.contains("check 1 of 2") && t.contains("exit 3") && t.contains("boom"),
                    "{}",
                    t
                )
            }
            d => panic!("{:?}", d),
        }

        // A failed check stays pending: finishing again with no
        // intervening edit must re-run the check (round 2), not finish.
        // (Regression for issue #353: this used to return `Finish` here,
        // letting a known-failing check be bypassed.)
        assert!(
            matches!(decide(&mut g, true, Some("exit 3")).await, Decision::Continue(t) if t.contains("check 2 of 2"))
        );
        // After the cap is exhausted the gate finishes with a note that
        // the check never passed; it never reports a clean finish.
        assert!(matches!(
            decide(&mut g, true, Some("exit 3")).await,
            Decision::FinishWithNote(_)
        ));
    }

    #[tokio::test]
    async fn failed_verify_cannot_be_bypassed_by_finishing_without_another_edit() {
        let mut g = FinishGate::default();
        g.observe("Edit", Some("a.rs"), false);
        assert!(matches!(
            decide(&mut g, true, Some("exit 3")).await,
            Decision::Continue(t) if t.contains("check 1 of 2")
        ));
        // No edit, no fix, model just tries to finish again: the gate
        // must force a second check round, never a bare `Finish`.
        assert!(matches!(
            decide(&mut g, true, Some("exit 3")).await,
            Decision::Continue(t) if t.contains("check 2 of 2")
        ));
        // Still no edit and rounds exhausted: FinishWithNote, not Finish.
        assert!(matches!(
            decide(&mut g, true, Some("exit 3")).await,
            Decision::FinishWithNote(t) if t.contains("not re-run")
        ));
        // A later edit after the cap does not reset the cap either.
        g.observe("Edit", Some("a.rs"), false);
        assert!(matches!(
            decide(&mut g, true, Some("exit 3")).await,
            Decision::FinishWithNote(_)
        ));
    }

    #[tokio::test]
    async fn passing_verify_finishes_without_reminder() {
        let mut g = FinishGate::default();
        g.observe("Edit", Some("a.rs"), false);
        assert_eq!(decide(&mut g, true, Some("true")).await, Decision::Finish);
        // A passing run clears the pending changes: a later finish
        // attempt must not re-run the check, even if the command would
        // now fail. (Kills the mutant that drops the clear on pass.)
        assert_eq!(decide(&mut g, true, Some("exit 3")).await, Decision::Finish);
    }
}
