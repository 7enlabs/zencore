use anyhow::Result;
use chrono::Utc;
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const DEFAULT_MAX_SUBAGENTS: usize = 4;

pub const MAX_SUBAGENTS_HARD_CAP: usize = 8;

pub const DEFAULT_RESEARCHER_TIMEOUT_SECS: u64 = 600;

pub const MIN_RESEARCHER_TIMEOUT_SECS: u64 = 30;

pub const MAX_FINDING_CHARS: usize = 4000;

pub const ESTIMATED_USD_PER_RESEARCHER: f64 = 0.25;

pub const ESTIMATED_USD_SYNTHESIS: f64 = 0.10;

#[derive(Debug, Clone, PartialEq)]
pub struct DeepResearchOptions {
    pub topic: String,
    pub max_subagents: usize,
    pub researcher_timeout_secs: u64,
    pub max_budget_usd: Option<f64>,
}

fn tokenize(args: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut has_token = false;
    for ch in args.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                has_token = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if has_token {
                    out.push(std::mem::take(&mut cur));
                    has_token = false;
                }
            }
            c => {
                cur.push(c);
                has_token = true;
            }
        }
    }
    if has_token {
        out.push(cur);
    }
    out
}

pub fn parse_deep_research_args(args: &str) -> Result<DeepResearchOptions, String> {
    let tokens = tokenize(args);
    let mut topic_parts: Vec<String> = Vec::new();
    let mut max_subagents = DEFAULT_MAX_SUBAGENTS;
    let mut timeout_secs = DEFAULT_RESEARCHER_TIMEOUT_SECS;
    let mut max_budget_usd: Option<f64> = None;
    let mut i = 0;
    while i < tokens.len() {
        match tokens[i].as_str() {
            "--max-subagents" => {
                i += 1;
                let v = tokens.get(i).ok_or("--max-subagents needs a value")?;
                max_subagents = v
                    .parse::<usize>()
                    .map_err(|_| format!("bad --max-subagents value: {v}"))?;
            }
            "--timeout-secs" => {
                i += 1;
                let v = tokens.get(i).ok_or("--timeout-secs needs a value")?;
                timeout_secs = v
                    .parse::<u64>()
                    .map_err(|_| format!("bad --timeout-secs value: {v}"))?;
            }
            "--max-budget-usd" => {
                i += 1;
                let v = tokens.get(i).ok_or("--max-budget-usd needs a value")?;
                let f: f64 = v
                    .parse()
                    .map_err(|_| format!("bad --max-budget-usd value: {v}"))?;
                if !f.is_finite() || f <= 0.0 {
                    return Err("--max-budget-usd must be positive".into());
                }
                max_budget_usd = Some(f);
            }
            other if other.starts_with("--") => return Err(format!("unknown flag: {other}")),
            _ => topic_parts.push(tokens[i].clone()),
        }
        i += 1;
    }
    if topic_parts.is_empty() {
        return Err(
            "usage: /deep-research <topic> [--max-subagents N] [--timeout-secs N] [--max-budget-usd X]"
                .into(),
        );
    }
    if max_subagents == 0 {
        return Err("--max-subagents must be at least 1".into());
    }
    Ok(DeepResearchOptions {
        topic: topic_parts.join(" "),
        max_subagents: max_subagents.min(MAX_SUBAGENTS_HARD_CAP),
        researcher_timeout_secs: timeout_secs.max(MIN_RESEARCHER_TIMEOUT_SECS),
        max_budget_usd,
    })
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResearchAngle {
    pub name: &'static str,
    pub title: &'static str,
    pub brief: &'static str,
}

pub static RESEARCH_ANGLES: &[ResearchAngle] = &[
    ResearchAngle {
        name: "docs",
        title: "Official docs & specs",
        brief: "Find the authoritative documentation, specifications, READMEs and API \
                references. Prefer primary sources over blog posts and tutorials.",
    },
    ResearchAngle {
        name: "code",
        title: "Codebase exploration",
        brief: "Explore the local codebase with Read/Glob/Grep for how the topic is \
                implemented, used, or tested here. If the topic is unrelated to this \
                repository, say so in one sentence and stop.",
    },
    ResearchAngle {
        name: "web",
        title: "Web research",
        brief: "Use WebSearch for current information: recent releases, changelogs, \
                community discussion, known issues. Note dates for time-sensitive claims.",
    },
    ResearchAngle {
        name: "competitors",
        title: "Alternatives & comparison",
        brief: "Research alternatives and competitors: what else solves this problem, \
                how they compare on the dimensions users care about, and when each wins.",
    },
];

pub fn research_angles(max: usize) -> Vec<&'static ResearchAngle> {
    RESEARCH_ANGLES
        .iter()
        .take(max.min(RESEARCH_ANGLES.len()))
        .collect()
}

pub fn researcher_prompt(topic: &str, angle: &ResearchAngle) -> String {
    format!(
        "You are a research sub-agent. Your angle: **{title}**.\n\
         \n\
         Topic: {topic}\n\
         \n\
         {brief}\n\
         \n\
         Rules:\n\
         - Work independently; do not ask follow-up questions.\n\
         - Be thorough but efficient: aim to finish in a handful of tool calls.\n\
         - Cite every factual claim inline as [source: <url or file path>].\n\
         - End with a \"Key findings\" list (3-8 bullets) and a one-line confidence \
         note (high/medium/low) per finding.\n\
         - Reply with your findings as plain text; no preamble about your role.",
        title = angle.title,
        topic = topic,
        brief = angle.brief,
    )
}

pub fn estimate_cost_usd(max_subagents: usize) -> f64 {
    max_subagents as f64 * ESTIMATED_USD_PER_RESEARCHER + ESTIMATED_USD_SYNTHESIS
}

/// Refuse when the conservative cost estimate exceeds the cap; with no
/// cap there is no check. The estimate is deliberately pessimistic
/// (full per-researcher price plus synthesis), so a pass is not a promise
/// the run will stay under budget.
pub fn check_budget_usd(max_budget_usd: Option<f64>, max_subagents: usize) -> Result<(), String> {
    if let Some(cap) = max_budget_usd {
        let est = estimate_cost_usd(max_subagents);
        if est > cap {
            return Err(format!(
                "estimated deep-research cost ${est:.2} exceeds the ${cap:.2} budget \
                 (conservative estimate: ${per:.2}/researcher + ${syn:.2} synthesis). \
                 Lower --max-subagents or raise the budget.",
                est = est,
                cap = cap,
                per = ESTIMATED_USD_PER_RESEARCHER,
                syn = ESTIMATED_USD_SYNTHESIS,
            ));
        }
    }
    Ok(())
}

pub fn resolve_budget_usd(flag: Option<f64>) -> Option<f64> {
    if flag.is_some() {
        return flag;
    }
    std::env::var("ZEN_MAX_BUDGET_USD")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|f| *f > 0.0)
}

#[derive(Debug, Clone)]
pub struct ResearchFinding {
    pub angle_name: String,
    pub angle_title: String,
    pub text: String,
    pub ok: bool,
    pub elapsed_secs: u64,
}

pub async fn fan_out_research(
    task_tool: &Arc<dyn zen_core::Tool>,
    ctx: &zen_core::ToolContext,
    topic: &str,
    opts: &DeepResearchOptions,
    on_progress: &dyn Fn(String),
) -> Vec<ResearchFinding> {
    let topic = topic.to_string();
    let angles = research_angles(opts.max_subagents);
    let total = angles.len();
    let mut set = tokio::task::JoinSet::new();
    for (idx, angle) in angles.iter().enumerate() {
        let task = Arc::clone(task_tool);
        let ctx = ctx.clone();
        let prompt = researcher_prompt(&topic, angle);
        let name = angle.name.to_string();
        let title = angle.title.to_string();
        let description = format!("Research {name}: {topic}");
        let timeout = Duration::from_secs(opts.researcher_timeout_secs);
        set.spawn(async move {
            let start = Instant::now();
            let args = json!({
                "description": description,
                "prompt": prompt,
                "subagent_type": "general-purpose",
            });
            let outcome = tokio::time::timeout(timeout, task.call(args, &ctx)).await;
            let elapsed_secs = start.elapsed().as_secs();
            let (text, ok) = match outcome {
                Ok(out) => (out.content, !out.is_error),
                Err(_) => (
                    format!("(researcher timed out after {}s)", timeout.as_secs()),
                    false,
                ),
            };
            (
                idx,
                ResearchFinding {
                    angle_name: name,
                    angle_title: title,
                    text,
                    ok,
                    elapsed_secs,
                },
            )
        });
    }
    let mut indexed: Vec<(usize, ResearchFinding)> = Vec::new();
    while let Some(res) = set.join_next().await {
        match res {
            Ok((idx, finding)) => {
                on_progress(format!(
                    "[{}/{}] '{}' {} ({}s)",
                    indexed.len() + 1,
                    total,
                    finding.angle_title,
                    if finding.ok { "done" } else { "FAILED" },
                    finding.elapsed_secs,
                ));
                indexed.push((idx, finding));
            }
            Err(e) => {
                on_progress(format!("researcher task panicked: {e}"));
            }
        }
    }
    // A researcher task that panicked leaves no finding of its own, so
    // fill the gap: the report must still show every requested angle,
    // marked failed, instead of silently dropping the angle.
    let mut seen = vec![false; total];
    for (idx, _) in &indexed {
        seen[*idx] = true;
    }
    for (idx, angle) in angles.iter().enumerate() {
        if !seen[idx] {
            indexed.push((
                idx,
                ResearchFinding {
                    angle_name: angle.name.to_string(),
                    angle_title: angle.title.to_string(),
                    text: "(researcher task panicked)".to_string(),
                    ok: false,
                    elapsed_secs: 0,
                },
            ));
        }
    }
    indexed.sort_by_key(|(i, _)| *i);
    indexed.into_iter().map(|(_, f)| f).collect()
}

pub fn synthesis_prompt(topic: &str, findings: &[ResearchFinding]) -> String {
    let mut p = format!(
        "Synthesize the following {n} parallel research reports on \"{topic}\" into ONE cited markdown report.\n\n",
        n = findings.len(),
        topic = topic,
    );
    p.push_str(
        "Write markdown with EXACTLY these sections, in this order:\n\
         ## Summary\n\
         ## Findings\n\
         ## Sources\n\
         ## Confidence\n\
         ## Open questions\n\
         \n\
         Rules:\n\
         - ## Summary: 3-6 sentences with the essential answer.\n\
         - ## Findings: group by theme (not by researcher); merge duplicates.\n\
         - ## Sources: every distinct [source: ...] citation from the reports, deduplicated.\n\
         - ## Confidence: the key claims with High/Medium/Low and one line why.\n\
         - ## Open questions: what the research could not answer.\n\
         - Drop researcher sections that failed or timed out; note it under Open questions if material.\n\
         \n\
         --- researcher reports ---\n\n",
    );
    for f in findings {
        p.push_str(&format!(
            "### {} ({})\n{}\n\n",
            f.angle_title,
            if f.ok { "ok" } else { "FAILED" },
            truncate(&f.text, MAX_FINDING_CHARS),
        ));
    }
    p
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…\n\n(truncated from {} chars)", &s[..end], s.len())
}

pub fn render_report(
    topic: &str,
    model: &str,
    opts: &DeepResearchOptions,
    findings: &[ResearchFinding],
    synthesis: &str,
) -> String {
    let mut out = format!(
        "# Deep Research: {topic}\n\n_Generated {ts} · {n} researcher(s) · model `{model}` · \
         {t}s timeout/researcher_\n\n",
        topic = topic,
        ts = Utc::now().format("%Y-%m-%d %H:%M UTC"),
        n = findings.len(),
        model = model,
        t = opts.researcher_timeout_secs,
    );
    out.push_str(synthesis.trim());
    out.push_str("\n\n---\n\n## Appendix: raw researcher output\n");
    for f in findings {
        out.push_str(&format!(
            "\n### {} - `{}` ({}s){}\n\n{}\n",
            f.angle_title,
            f.angle_name,
            f.elapsed_secs,
            if f.ok { "" } else { " - FAILED" },
            truncate(&f.text, MAX_FINDING_CHARS),
        ));
    }
    out
}

pub fn render_fallback_report(
    topic: &str,
    model: &str,
    opts: &DeepResearchOptions,
    findings: &[ResearchFinding],
    why: &str,
) -> String {
    let body = format!(
        "## Summary\n\n_Automated synthesis unavailable ({why}); findings below are unmerged._\n\n\
         ## Findings\n\n(See the per-researcher reports in the appendix.)\n\n\
         ## Sources\n\nSee per-researcher citations in the appendix.\n\n\
         ## Confidence\n\nUnassessed - synthesis did not run.\n\n\
         ## Open questions\n\n- Re-run synthesis to merge these findings into a single narrative.\n"
    );
    render_report(topic, model, opts, findings, &body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn test_opts() -> DeepResearchOptions {
        DeepResearchOptions {
            topic: "prompt caching".into(),
            max_subagents: 4,
            researcher_timeout_secs: 600,
            max_budget_usd: None,
        }
    }

    #[test]
    fn parse_defaults() {
        let o = parse_deep_research_args("rust async").unwrap();
        assert_eq!(o.topic, "rust async");
        assert_eq!(o.max_subagents, DEFAULT_MAX_SUBAGENTS);
        assert_eq!(o.researcher_timeout_secs, DEFAULT_RESEARCHER_TIMEOUT_SECS);
        assert_eq!(o.max_budget_usd, None);
    }

    #[test]
    fn parse_quoted_topic_and_flags() {
        let o = parse_deep_research_args(
            "\"prompt caching\" --max-subagents 2 --timeout-secs 120 --max-budget-usd 1.5",
        )
        .unwrap();
        assert_eq!(o.topic, "prompt caching");
        assert_eq!(o.max_subagents, 2);
        assert_eq!(o.researcher_timeout_secs, 120);
        assert_eq!(o.max_budget_usd, Some(1.5));
    }

    #[test]
    fn parse_clamps_huge_fanout() {
        let o = parse_deep_research_args("x --max-subagents 99").unwrap();
        assert_eq!(o.max_subagents, MAX_SUBAGENTS_HARD_CAP);
    }

    #[test]
    fn parse_rejects_bad_input() {
        assert!(parse_deep_research_args("").is_err());
        assert!(parse_deep_research_args("--max-subagents 2").is_err());
        assert!(parse_deep_research_args("x --max-subagents 0").is_err());
        assert!(parse_deep_research_args("x --max-subagents abc").is_err());
        assert!(parse_deep_research_args("x --bogus-flag 1").is_err());
        assert!(parse_deep_research_args("x --max-budget-usd -2").is_err());
        assert!(parse_deep_research_args("x --max-budget-usd 0").is_err());
    }

    #[test]
    fn parse_enforces_min_timeout() {
        let o = parse_deep_research_args("x --timeout-secs 5").unwrap();
        assert_eq!(o.researcher_timeout_secs, MIN_RESEARCHER_TIMEOUT_SECS);
    }

    #[test]
    fn angles_are_distinct_and_capped() {
        let four = research_angles(4);
        assert_eq!(four.len(), 4);
        let names: Vec<&str> = four.iter().map(|a| a.name).collect();
        let mut dedup = names.clone();
        dedup.sort_unstable();
        dedup.dedup();
        assert_eq!(names.len(), dedup.len(), "angle names must be distinct");
        assert_eq!(research_angles(2).len(), 2);
        assert_eq!(research_angles(99).len(), RESEARCH_ANGLES.len());
    }

    #[test]
    fn researcher_prompt_covers_topic_and_citations() {
        let angle = &RESEARCH_ANGLES[0];
        let p = researcher_prompt("vector databases", angle);
        assert!(p.contains("vector databases"));
        assert!(p.contains(angle.title));
        assert!(
            p.contains("[source:"),
            "researchers must be told the citation format"
        );
        assert!(p.contains("do not ask follow-up questions"));
    }

    #[test]
    fn budget_gate_math() {
        assert!(
            (estimate_cost_usd(4) - (4.0 * ESTIMATED_USD_PER_RESEARCHER + ESTIMATED_USD_SYNTHESIS))
                .abs()
                < 1e-9
        );
        assert!(check_budget_usd(None, 4).is_ok());
        assert!(check_budget_usd(Some(10.0), 4).is_ok());
        let err = check_budget_usd(Some(0.5), 4).unwrap_err();
        assert!(err.contains("exceeds"), "unexpected: {err}");

        let exact = estimate_cost_usd(4);
        assert!(check_budget_usd(Some(exact), 4).is_ok());
    }

    #[test]
    fn synthesis_prompt_has_required_sections() {
        let findings = vec![ResearchFinding {
            angle_name: "web".into(),
            angle_title: "Web research".into(),
            text: "fact [source: https://example.com]".into(),
            ok: true,
            elapsed_secs: 3,
        }];
        let p = synthesis_prompt("topic", &findings);
        for section in [
            "## Summary",
            "## Findings",
            "## Sources",
            "## Confidence",
            "## Open questions",
        ] {
            assert!(p.contains(section), "missing {section}");
        }
        assert!(p.contains("topic"));
        assert!(p.contains("https://example.com"));
    }

    #[test]
    fn report_structure() {
        let opts = test_opts();
        let findings = vec![ResearchFinding {
            angle_name: "docs".into(),
            angle_title: "Official docs & specs".into(),
            text: "some finding [source: https://docs.example]".into(),
            ok: true,
            elapsed_secs: 12,
        }];
        let r = render_report(
            "my topic",
            "test-model",
            &opts,
            &findings,
            "## Summary\n\nAll good.",
        );
        assert!(r.starts_with("# Deep Research: my topic"));
        assert!(r.contains("test-model"));
        assert!(r.contains("## Summary\n\nAll good."));
        assert!(r.contains("## Appendix: raw researcher output"));
        assert!(r.contains("Official docs & specs"));
        let f = render_fallback_report("my topic", "test-model", &opts, &findings, "boom");
        assert!(f.contains("Automated synthesis unavailable (boom)"));
        assert!(f.contains("## Open questions"));
    }

    #[test]
    fn truncate_respects_char_boundaries() {
        let s = "héllo wörld - emoji 🎉 done";
        let t = truncate(s, 12);
        assert!(t.len() < s.len() + 60);
        assert!(t.contains("truncated from"));
        assert_eq!(truncate("short", 100), "short");
    }

    struct FakeTask {
        calls: Arc<AtomicUsize>,
        inflight: Arc<AtomicUsize>,
        max_inflight: Arc<AtomicUsize>,
        delay_ms: u64,
        fail_substr: Option<String>,
        panic_substr: Option<String>,
    }

    #[async_trait::async_trait]
    impl zen_core::Tool for FakeTask {
        fn name(&self) -> &str {
            "Task"
        }
        fn description(&self) -> &str {
            "fake task tool for tests"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        fn is_read_only(&self) -> bool {
            true
        }
        async fn call(
            &self,
            args: serde_json::Value,
            _ctx: &zen_core::ToolContext,
        ) -> zen_core::ToolOutput {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let cur = self.inflight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_inflight.fetch_max(cur, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
            self.inflight.fetch_sub(1, Ordering::SeqCst);
            let desc = args
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if self.panic_substr.as_ref().is_some_and(|p| desc.contains(p)) {
                panic!("mock researcher panic");
            }
            if self.fail_substr.as_ref().is_some_and(|f| desc.contains(f)) {
                return zen_core::ToolOutput::err("boom");
            }

            let prompt = args.get("prompt").and_then(|v| v.as_str()).unwrap_or("");
            assert!(
                prompt.contains("[source:"),
                "researcher prompt lost citation format"
            );
            zen_core::ToolOutput::ok(format!("finding #{n} [source: https://example.com/{n}]"))
        }
    }

    fn fake_tool(
        delay_ms: u64,
        fail_substr: Option<String>,
    ) -> (Arc<dyn zen_core::Tool>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let inflight = Arc::new(AtomicUsize::new(0));
        let max_inflight = Arc::new(AtomicUsize::new(0));
        let tool: Arc<dyn zen_core::Tool> = Arc::new(FakeTask {
            calls: calls.clone(),
            inflight: inflight.clone(),
            max_inflight: max_inflight.clone(),
            delay_ms,
            fail_substr,
            panic_substr: None,
        });
        (tool, calls, max_inflight)
    }

    fn fake_tool_panicking(
        delay_ms: u64,
        panic_substr: &str,
    ) -> (Arc<dyn zen_core::Tool>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let inflight = Arc::new(AtomicUsize::new(0));
        let max_inflight = Arc::new(AtomicUsize::new(0));
        let tool: Arc<dyn zen_core::Tool> = Arc::new(FakeTask {
            calls: calls.clone(),
            inflight: inflight.clone(),
            max_inflight: max_inflight.clone(),
            delay_ms,
            fail_substr: None,
            panic_substr: Some(panic_substr.to_string()),
        });
        (tool, calls, max_inflight)
    }

    fn test_ctx() -> zen_core::ToolContext {
        zen_core::ToolContext::new(std::env::temp_dir(), "deep-research-test")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn fan_out_runs_all_angles_concurrently_in_order() {
        use std::sync::Mutex;
        let (tool, calls, max_inflight) = fake_tool(120, None);
        let mut opts = test_opts();
        opts.max_subagents = 3;
        let progress: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let progress_cb = {
            let progress = progress.clone();
            move |s: String| {
                progress.lock().unwrap().push(s);
            }
        };
        let findings = fan_out_research(&tool, &test_ctx(), "topic", &opts, &progress_cb).await;
        assert_eq!(calls.load(Ordering::SeqCst), 3, "one Task call per angle");
        assert_eq!(findings.len(), 3);
        assert!(findings.iter().all(|f| f.ok));

        let names: Vec<&str> = findings.iter().map(|f| f.angle_name.as_str()).collect();
        assert_eq!(names, vec!["docs", "code", "web"]);
        assert_eq!(
            progress.lock().unwrap().len(),
            3,
            "progress fires per researcher"
        );
        assert!(
            max_inflight.load(Ordering::SeqCst) >= 2,
            "researchers should overlap (max inflight = {})",
            max_inflight.load(Ordering::SeqCst)
        );
        assert!(findings[0].text.contains("[source: https://example.com/"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fan_out_marks_failures_without_aborting() {
        let (tool, calls, _) = fake_tool(10, Some("code".into()));
        let mut opts = test_opts();
        opts.max_subagents = 2;
        let findings = fan_out_research(&tool, &test_ctx(), "topic", &opts, &|_| {}).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(findings.len(), 2);
        assert!(findings[0].ok, "docs should succeed");
        assert!(!findings[1].ok, "code should be marked failed");
        assert!(findings[1].text.contains("boom"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fan_out_timeout_marks_finding_failed() {
        let (tool, _, _) = fake_tool(30_000, None);
        let mut opts = test_opts();
        opts.max_subagents = 1;
        opts.researcher_timeout_secs = 1;
        let findings = fan_out_research(&tool, &test_ctx(), "topic", &opts, &|_| {}).await;
        assert_eq!(findings.len(), 1);
        assert!(!findings[0].ok);
        assert!(findings[0].text.contains("timed out"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fan_out_marks_panicked_researcher_failed() {
        // Issue #448: a researcher task that panics used to leave its
        // angle out of the report with no trace. The panicked angle must
        // still produce a failed finding, in angle order.
        let (tool, calls, _) = fake_tool_panicking(10, "code");
        let mut opts = test_opts();
        opts.max_subagents = 2;
        let findings = fan_out_research(&tool, &test_ctx(), "topic", &opts, &|_| {}).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            findings.len(),
            2,
            "a panicked researcher must still produce a finding"
        );
        assert!(findings[0].ok, "docs should succeed");
        assert!(!findings[1].ok, "code should be marked failed");
        assert_eq!(findings[1].angle_name, "code");
        assert!(findings[1].text.contains("panicked"));
    }

    #[test]
    fn resolve_budget_prefers_flag_then_env() {
        // Hold the shared env lock: this test flips the same var the
        // budget tests read (core-perfect C1).
        let _env = crate::settings::env_lock();
        // Guard first: the mid-test flips below must not leak the
        // ambient value, even if an assert panics halfway.
        let _env_guard = crate::settings::EnvGuard::remove("ZEN_MAX_BUDGET_USD");
        assert_eq!(resolve_budget_usd(Some(2.0)), Some(2.0));

        unsafe { std::env::set_var("ZEN_MAX_BUDGET_USD", "3.25") };
        assert_eq!(resolve_budget_usd(None), Some(3.25));
        unsafe { std::env::remove_var("ZEN_MAX_BUDGET_USD") };
        assert_eq!(resolve_budget_usd(None), None);
        unsafe { std::env::set_var("ZEN_MAX_BUDGET_USD", "not-a-number") };
        assert_eq!(resolve_budget_usd(None), None);
    }
}
