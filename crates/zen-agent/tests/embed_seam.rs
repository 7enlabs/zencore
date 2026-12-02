//! Embed seam smoke test (PLAN-embed-zencore.md step 1): build an `Agent`
//! from a crate other than `zen-cli`, using only the public API of
//! `zen-agent` and `zen-core`, and run one turn against a scripted
//! in-test mock LLM. No `zen-cli` type is used anywhere in this file.
//!
//! The seam ships no public mock backend (the `MockLlm` in `zen-agent`'s
//! unit tests is `#[cfg(test)]`), so the test defines the minimal
//! scripted backend an embedder would write: one `LlmBackend::chat`
//! method answering from a queue.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use zen_agent::{Agent, AgentConfig};
use zen_core::{
    AgentEvent, ChatMessage, ChatRequest, ChatResponse, EventSink, LlmBackend, NoHooks,
    PermissionChecker, PermissionDecision, ToolContext, ToolRegistry, Usage,
};

/// Scripted backend: answers each request with the next queued reply and
/// records every request it receives.
struct ScriptedLlm {
    replies: Mutex<VecDeque<ChatResponse>>,
    requests: Mutex<Vec<ChatRequest>>,
}

impl ScriptedLlm {
    fn new(replies: Vec<ChatResponse>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into()),
            requests: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait::async_trait]
impl LlmBackend for ScriptedLlm {
    async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
        self.requests.lock().unwrap().push(req);
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| anyhow::anyhow!("scripted: no replies left"))
    }
}

/// Sink that records every event for assertions.
#[derive(Default)]
struct CollectingSink {
    events: Mutex<Vec<AgentEvent>>,
}

impl EventSink for CollectingSink {
    fn emit(&self, ev: AgentEvent) {
        self.events.lock().unwrap().push(ev);
    }
}

/// Permissive checker: the turn under test makes no tool calls, so the
/// checker is never consulted; it exists because `Agent::new` requires one.
struct AllowAll;

impl PermissionChecker for AllowAll {
    fn check(
        &self,
        _tool_name: &str,
        _input: &Value,
        _read_only: bool,
        _ctx: &ToolContext,
    ) -> PermissionDecision {
        PermissionDecision::Allow
    }
}

fn text_reply(text: &str) -> ChatResponse {
    ChatResponse {
        message: ChatMessage::assistant(Some(text.to_string()), None),
        usage: Usage::default(),
        finish_reason: Some("stop".to_string()),
    }
}

#[tokio::test]
async fn embed_seam_builds_agent_outside_cli_and_runs_one_turn() {
    let workdir = std::env::temp_dir().join(format!("zen-embed-seam-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&workdir).unwrap();

    let llm = ScriptedLlm::new(vec![text_reply("Hello from the embedded agent.")]);
    let sink = Arc::new(CollectingSink::default());
    let mut agent = Agent::new(
        llm.clone(),
        ToolRegistry::new(),
        Arc::new(AllowAll),
        None,
        Arc::new(NoHooks),
        sink.clone(),
        ToolContext::new(workdir, "embed-seam-test"),
        AgentConfig::default(),
    );

    let result = agent.run_turn("Say hello.").await;

    assert!(!result.is_error, "turn failed: {}", result.result);
    assert_eq!(result.subtype, "success");
    assert_eq!(result.num_turns, 1);
    assert!(
        result.result.contains("Hello from the embedded agent."),
        "unexpected result: {}",
        result.result
    );

    let requests = llm.requests.lock().unwrap();
    assert_eq!(requests.len(), 1, "expected exactly one model call");
    assert_eq!(requests[0].model, AgentConfig::default().model);

    let events = sink.events.lock().unwrap();
    assert!(
        events.iter().any(|ev| matches!(
            ev,
            AgentEvent::Assistant { message, .. }
                if message.text().contains("Hello from the embedded agent.")
        )),
        "sink saw no Assistant event with the reply; events: {events:?}"
    );
}
