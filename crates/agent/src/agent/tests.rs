use super::*;
use crate::AgentTool;
use crate::Skill;
use crate::session::{SessionManager, SessionRecord};
use async_trait::async_trait;
use llm::{ContentBlock, LlmApi, LlmError, LlmEvent, LlmResponse, ReasoningEffort, StopReason};
use providers::{ModelInfo, OpenRouterProvider, ProviderId};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

struct FakeApi;

#[async_trait]
impl LlmApi for FakeApi {
    async fn stream(&self, request: llm::LlmRequest<'_>) -> Result<llm::LlmStream, LlmError> {
        let user = request
            .messages
            .iter()
            .rev()
            .find_map(|message| message.content.clone())
            .unwrap_or_default();
        let response = LlmResponse {
            content: vec![ContentBlock::Text(format!("echo: {user}"))],
            stop_reason: StopReason::Stop,
            usage: None,
            model: Some(request.model_id.to_owned()),
            reasoning: None,
            reasoning_details: Vec::new(),
            output_items: Vec::new(),
        };
        let text = response.text();
        let model = response.model.clone();
        Ok(Box::pin(futures_util::stream::iter([
            Ok(llm::LlmEvent::TextDelta { text }),
            Ok(llm::LlmEvent::Done {
                stop_reason: StopReason::Stop,
                usage: None,
                model,
            }),
        ])))
    }
}

struct FailAfterFirstApi {
    calls: AtomicUsize,
}

struct PendingAfterFirstApi {
    calls: AtomicUsize,
}

#[async_trait]
impl LlmApi for FailAfterFirstApi {
    async fn stream(&self, request: llm::LlmRequest<'_>) -> Result<llm::LlmStream, LlmError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Ok(Box::pin(futures_util::stream::iter([
                Ok(LlmEvent::TextDelta {
                    text: "first response".into(),
                }),
                Ok(LlmEvent::Done {
                    stop_reason: StopReason::Stop,
                    usage: None,
                    model: Some(request.model_id.to_owned()),
                }),
            ])));
        }

        Ok(Box::pin(futures_util::stream::iter([
            Ok(LlmEvent::TextDelta {
                text: "partial response".into(),
            }),
            Err(LlmError::InvalidResponse(
                "stream ended without [DONE]".into(),
            )),
        ])))
    }
}

#[async_trait]
impl LlmApi for PendingAfterFirstApi {
    async fn stream(&self, request: llm::LlmRequest<'_>) -> Result<llm::LlmStream, LlmError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Ok(Box::pin(futures_util::stream::iter([
                Ok(LlmEvent::TextDelta {
                    text: "first response".into(),
                }),
                Ok(LlmEvent::Done {
                    stop_reason: StopReason::Stop,
                    usage: None,
                    model: Some(request.model_id.to_owned()),
                }),
            ])));
        }

        Ok(Box::pin(futures_util::stream::unfold(
            0,
            |state| async move {
                match state {
                    0 => Some((
                        Ok(LlmEvent::TextDelta {
                            text: "partial response".into(),
                        }),
                        1,
                    )),
                    _ => futures_util::future::pending().await,
                }
            },
        )))
    }
}

fn model_with_api(api: Arc<dyn LlmApi>) -> Model {
    let info = ModelInfo {
        provider: ProviderId::new("openrouter"),
        id: "test".into(),
        name: "Test".into(),
        pricing: None,
        context_length: None,
        reasoning: None,
    };
    let provider = OpenRouterProvider::builder("key")
        .with_models([info])
        .with_api(api)
        .build()
        .unwrap();
    providers::bind_model(&provider, "test", providers::ModelOptions::default()).unwrap()
}

fn model() -> Model {
    model_with_api(Arc::new(FakeApi))
}

fn model_with_reasoning(effort: llm::ReasoningEffort) -> Model {
    let info = ModelInfo {
        provider: ProviderId::new("openrouter"),
        id: "test".into(),
        name: "Test".into(),
        pricing: None,
        context_length: None,
        reasoning: None,
    };
    let provider = OpenRouterProvider::builder("key")
        .with_models([info])
        .with_api(Arc::new(FakeApi))
        .build()
        .unwrap();
    providers::bind_model(
        &provider,
        "test",
        providers::ModelOptions {
            reasoning_effort: effort,
            ..Default::default()
        },
    )
    .unwrap()
}

// ---------------------------------------------------------------------------
// Helper: build an Arc<Agent> with the given model and optional setup
// ---------------------------------------------------------------------------

fn agent(model: Model) -> Arc<Agent> {
    Arc::new(Agent::builder(model).build().unwrap())
}

fn agent_with_manager(model: Model, manager: Arc<SessionManager>) -> Arc<Agent> {
    Arc::new(
        Agent::builder(model)
            .session_manager(manager)
            .build()
            .unwrap(),
    )
}

// ---------------------------------------------------------------------------
// PromptBuilder API tests
// ---------------------------------------------------------------------------

/// A skill with the fields a prompt test cares about.
fn skill(name: &str, instructions: &str) -> Skill {
    Skill {
        name: name.to_owned(),
        description: format!("{name} description"),
        instructions: instructions.to_owned(),
        directory: None,
    }
}

#[tokio::test]
async fn an_attached_skill_is_inlined_into_the_user_message() {
    let a = agent(model());
    let deploy = skill("deploy", "Run the release checklist.");

    a.ask(a.prompt().content("ship it").skills([deploy]))
        .unwrap()
        .into_response()
        .await
        .unwrap();

    let text = first_user_text(&a).await;
    assert!(text.starts_with("ship it"));
    assert!(text.contains("<attached_skills>"));
    assert!(text.contains("Run the release checklist."));
    assert!(text.contains("<name>deploy</name>"));
}

#[tokio::test]
async fn a_prompt_without_skills_is_unchanged() {
    let a = agent(model());

    a.ask(a.prompt().content("plain question"))
        .unwrap()
        .into_response()
        .await
        .unwrap();

    let text = first_user_text(&a).await;
    assert!(!text.contains("attached_skills"));
}

#[tokio::test]
async fn a_steered_message_carries_its_own_skills() {
    let a = agent(model());

    // A steer and a prompt can name different skills; each gets its own.
    a.steer(
        "also #review".into(),
        vec![skill("review", "Check the diff.")],
    );
    a.ask(
        a.prompt()
            .content("ship it")
            .skills([skill("deploy", "Run the release checklist.")]),
    )
    .unwrap()
    .into_response()
    .await
    .unwrap();

    let messages = a.messages().await;
    let texts: Vec<&str> = messages
        .iter()
        .filter_map(|message| match message {
            AgentMessage::User { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();

    assert!(
        texts
            .iter()
            .any(|text| text.contains("Run the release checklist.")),
        "prompt skill missing from {texts:?}"
    );
    assert!(
        texts.iter().any(|text| text.contains("Check the diff.")),
        "steer skill missing from {texts:?}"
    );
}

#[tokio::test]
async fn prompt_owns_history_and_system_prompt() {
    let a = Arc::new(
        Agent::builder(model())
            .system_prompt("Be helpful")
            .build()
            .unwrap(),
    );
    let response = a
        .ask(a.prompt().content("hello"))
        .unwrap()
        .into_response()
        .await
        .unwrap();
    assert_eq!(response.text(), "echo: hello");
    assert_eq!(a.messages().await.len(), 2);
}

#[tokio::test]
async fn stream_false_suppresses_text_deltas() {
    let a = Arc::new(
        Agent::builder(model())
            .system_prompt("Be helpful")
            .build()
            .unwrap(),
    );
    let mut rx = a.ask(a.prompt().content("hello").stream(false)).unwrap();

    let mut events = Vec::new();
    while let Some(event) = rx.recv().await {
        events.push(event.unwrap());
    }

    // stream=false suppresses TextDelta; only Finished should arrive.
    assert_eq!(events.len(), 1);
    assert!(matches!(&events[0], AgentEvent::Finished { .. }));
    assert_eq!(a.messages().await.len(), 2);
}

#[tokio::test]
async fn stream_true_emits_text_deltas_and_finished() {
    let a = Arc::new(
        Agent::builder(model())
            .system_prompt("Be helpful")
            .build()
            .unwrap(),
    );
    let mut rx = a.ask(a.prompt().content("hello").stream(true)).unwrap();

    let mut events = Vec::new();
    while let Some(event) = rx.recv().await {
        events.push(event.unwrap());
    }

    assert!(matches!(
        &events[0],
        AgentEvent::TextDelta(text) if text == "echo: hello"
    ));
    assert!(matches!(events.last(), Some(AgentEvent::Finished { .. })));
    assert_eq!(a.messages().await.len(), 2);
}

#[tokio::test]
async fn empty_prompt_content_returns_error() {
    let a = agent(model());
    let result = a.ask(a.prompt().content("   "));
    assert!(result.is_err(), "must reject blank prompt");
}

#[tokio::test]
async fn missing_content_returns_error() {
    let a = agent(model());
    let result = a.ask(a.prompt());
    assert!(result.is_err(), "must reject builder with no content");
}

#[tokio::test]
async fn into_response_extracts_final_response() {
    let a = Arc::new(
        Agent::builder(model())
            .system_prompt("Be helpful")
            .build()
            .unwrap(),
    );
    let stream = a.ask(a.prompt().content("hello").stream(true)).unwrap();
    let response = stream.into_response().await.unwrap();
    assert_eq!(response.text(), "echo: hello");
    assert_eq!(a.messages().await.len(), 2);
}

#[tokio::test]
async fn images_are_passed_through_builder() {
    let api = Arc::new(ImageInspectApi);
    let a = Arc::new(Agent::builder(model_with_api(api)).build().unwrap());

    let images = vec![llm::ImageUrl {
        url: "data:image/png;base64,abc123".into(),
    }];
    let response = a
        .ask(a.prompt().content("describe this").images(images))
        .unwrap()
        .into_response()
        .await
        .unwrap();
    assert_eq!(response.text(), "text=true,images=1");
}

// ---------------------------------------------------------------------------
// Reasoning streaming
// ---------------------------------------------------------------------------

struct ReasoningApi;

#[async_trait]
impl LlmApi for ReasoningApi {
    async fn stream(&self, _request: llm::LlmRequest<'_>) -> Result<llm::LlmStream, LlmError> {
        Ok(Box::pin(futures_util::stream::iter([
            Ok(llm::LlmEvent::ReasoningDelta {
                reasoning: "thinking...".into(),
                details: vec![serde_json::json!({
                    "type": "reasoning.text",
                    "text": "thinking..."
                })],
            }),
            Ok(llm::LlmEvent::TextDelta {
                text: "done thinking".into(),
            }),
            Ok(llm::LlmEvent::Done {
                stop_reason: StopReason::Stop,
                usage: None,
                model: Some("reasoning-model".into()),
            }),
        ])))
    }
}

#[tokio::test]
async fn stream_true_emits_reasoning_and_text_deltas() {
    let a = Arc::new(
        Agent::builder(model_with_api(Arc::new(ReasoningApi)))
            .build()
            .unwrap(),
    );
    let mut rx = a.ask(a.prompt().content("hello").stream(true)).unwrap();

    let mut events = Vec::new();
    while let Some(event) = rx.recv().await {
        events.push(event.unwrap());
    }

    assert!(matches!(
        &events[0],
        AgentEvent::ReasoningDelta(text) if text == "thinking..."
    ));
    assert!(matches!(
        &events[1],
        AgentEvent::TextDelta(text) if text == "done thinking"
    ));
    assert!(matches!(events.last(), Some(AgentEvent::Finished { .. })));

    let messages = a.messages().await;
    assert_eq!(messages.len(), 2);
    if let AgentMessage::Assistant(resp) = &messages[1] {
        assert_eq!(resp.reasoning.as_deref(), Some("thinking..."));
        assert_eq!(resp.text(), "done thinking");
    } else {
        panic!("expected assistant message");
    }
}

#[tokio::test]
async fn stream_false_suppresses_reasoning_deltas() {
    let a = Arc::new(
        Agent::builder(model_with_api(Arc::new(ReasoningApi)))
            .build()
            .unwrap(),
    );
    let mut rx = a.ask(a.prompt().content("hello").stream(false)).unwrap();

    let mut events = Vec::new();
    while let Some(event) = rx.recv().await {
        events.push(event.unwrap());
    }

    // ReasoningDelta should be suppressed.
    assert_eq!(events.len(), 1);
    assert!(matches!(&events[0], AgentEvent::Finished { .. }));
}

// ---------------------------------------------------------------------------
// Error recovery
// ---------------------------------------------------------------------------

#[tokio::test]
async fn streaming_error_preserves_previous_history() {
    let api = Arc::new(FailAfterFirstApi {
        calls: AtomicUsize::new(0),
    });
    let a = Arc::new(Agent::builder(model_with_api(api)).build().unwrap());

    a.ask(a.prompt().content("first"))
        .unwrap()
        .into_response()
        .await
        .unwrap();

    let mut stream = a.ask(a.prompt().content("second").stream(true)).unwrap();
    let mut error = None;
    while let Some(event) = stream.recv().await {
        if let Err(error_event) = event {
            error = Some(error_event);
            break;
        }
    }

    assert_eq!(
        error.unwrap().to_string(),
        "invalid response: stream ended without [DONE]"
    );
    let messages = a.messages().await;
    assert_eq!(messages.len(), 4);
    assert!(matches!(&messages[0], AgentMessage::User { text, .. } if text == "first"));
    assert!(
        matches!(&messages[1], AgentMessage::Assistant(response) if response.text() == "first response")
    );
    assert!(matches!(&messages[2], AgentMessage::User { text, .. } if text == "second"));
    assert!(
        matches!(&messages[3], AgentMessage::Assistant(response) if response.text() == "partial response")
    );
}

#[tokio::test]
async fn abort_preserves_partial_assistant_output() {
    let api = Arc::new(PendingAfterFirstApi {
        calls: AtomicUsize::new(0),
    });
    let a = Arc::new(Agent::builder(model_with_api(api)).build().unwrap());

    a.ask(a.prompt().content("first"))
        .unwrap()
        .into_response()
        .await
        .unwrap();

    let mut stream = a.ask(a.prompt().content("second").stream(true)).unwrap();
    assert!(matches!(
        stream.recv().await,
        Some(Ok(AgentEvent::TextDelta(text))) if text == "partial response"
    ));
    stream.abort();
    assert!(matches!(
        stream.recv().await,
        Some(Err(AgentError::Aborted))
    ));

    let messages = a.messages().await;
    assert_eq!(messages.len(), 4);
    assert!(matches!(&messages[2], AgentMessage::User { text, .. } if text == "second"));
    assert!(
        matches!(&messages[3], AgentMessage::Assistant(response) if response.text() == "partial response")
    );
}

struct BlockingToolApi {
    calls: AtomicUsize,
}

#[async_trait]
impl LlmApi for BlockingToolApi {
    async fn stream(&self, request: llm::LlmRequest<'_>) -> Result<llm::LlmStream, LlmError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(Box::pin(futures_util::stream::iter([
            Ok(LlmEvent::ToolCallDelta {
                index: 0,
                id: Some("call-blocking".into()),
                name: Some("wait".into()),
                arguments: "{}".into(),
                signature: None,
            }),
            Ok(LlmEvent::Done {
                stop_reason: StopReason::ToolUse,
                usage: None,
                model: Some(request.model_id.to_owned()),
            }),
        ])))
    }
}

struct BlockingToolExecutor {
    started: Arc<tokio::sync::Notify>,
    dropped: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait]
impl tools::ToolExecutor for BlockingToolExecutor {
    async fn execute(&self, _call: &llm::ToolCall) -> Result<tools::ToolOutput, tools::ToolError> {
        struct ExecutionGuard(Arc<std::sync::atomic::AtomicBool>);

        impl Drop for ExecutionGuard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        self.started.notify_one();
        let _guard = ExecutionGuard(self.dropped.clone());
        std::future::pending::<Result<tools::ToolOutput, tools::ToolError>>().await
    }
}

#[tokio::test]
async fn abort_cancels_an_in_flight_tool_execution() {
    let api = Arc::new(BlockingToolApi {
        calls: AtomicUsize::new(0),
    });
    let started = Arc::new(tokio::sync::Notify::new());
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let a = Arc::new(
        Agent::builder(model_with_api(api.clone()))
            .with_tools(vec![AgentTool::new(
                llm::ToolDefinition {
                    name: "wait".into(),
                    description: "Wait indefinitely".into(),
                    parameters: serde_json::json!({"type": "object"}),
                },
                BlockingToolExecutor {
                    started: started.clone(),
                    dropped: dropped.clone(),
                },
            )])
            .build()
            .unwrap(),
    );

    let mut stream = a.ask(a.prompt().content("run the wait tool")).unwrap();
    assert!(matches!(
        stream.recv().await,
        Some(Ok(AgentEvent::ToolCallStarted { name, .. })) if name == "wait"
    ));

    // Synchronize on the executor itself instead of relying on a timing delay.
    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
        .await
        .expect("tool should start");

    stream.abort();
    let failure = tokio::time::timeout(std::time::Duration::from_secs(5), stream.recv())
        .await
        .expect("cancellation should report the tool failure");
    assert!(matches!(
        failure,
        Some(Ok(AgentEvent::ToolCallFailed { id, error }))
            if id == "call-blocking" && error == "tool execution cancelled"
    ));
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), stream.recv())
        .await
        .expect("cancellation should stop the in-flight tool");
    assert!(matches!(result, Some(Err(AgentError::Aborted))));
    assert!(
        dropped.load(Ordering::SeqCst),
        "tool future should be cancelled"
    );
    assert_eq!(api.calls.load(Ordering::SeqCst), 1);

    let messages = a.messages().await;
    assert_eq!(
        messages.len(),
        3,
        "a cancelled tool result must be recorded"
    );
    assert!(matches!(&messages[1], AgentMessage::Assistant(_)));
    assert!(
        matches!(&messages[2], AgentMessage::ToolResult { tool_call_id, content, .. }
            if tool_call_id == "call-blocking" && content == "tool execution cancelled by user"),
        "the orphaned call must be answered so the next request is valid"
    );
}

/// Records the messages of every request so a test can prove the history sent
/// to the provider has no dangling tool call after an abort.
struct RecordingToolApi {
    calls: AtomicUsize,
    seen: std::sync::Mutex<Vec<Vec<llm::Message>>>,
}

#[async_trait]
impl LlmApi for RecordingToolApi {
    async fn stream(&self, request: llm::LlmRequest<'_>) -> Result<llm::LlmStream, LlmError> {
        self.seen.lock().unwrap().push(request.messages.to_vec());
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Ok(Box::pin(futures_util::stream::iter([
                Ok(LlmEvent::ToolCallDelta {
                    index: 0,
                    id: Some("call-blocking".into()),
                    name: Some("wait".into()),
                    arguments: "{}".into(),
                    signature: None,
                }),
                Ok(LlmEvent::Done {
                    stop_reason: StopReason::ToolUse,
                    usage: None,
                    model: Some(request.model_id.to_owned()),
                }),
            ])));
        }
        Ok(Box::pin(futures_util::stream::iter([
            Ok(LlmEvent::TextDelta {
                text: "done".into(),
            }),
            Ok(LlmEvent::Done {
                stop_reason: StopReason::Stop,
                usage: None,
                model: Some(request.model_id.to_owned()),
            }),
        ])))
    }
}

/// Regression: cancelling mid-tool used to persist the assistant turn's tool
/// call without any matching output, so the next request was rejected by the
/// provider with HTTP 400.
#[tokio::test]
async fn aborted_tool_round_leaves_no_orphaned_call_in_the_next_request() {
    let api = Arc::new(RecordingToolApi {
        calls: AtomicUsize::new(0),
        seen: std::sync::Mutex::new(Vec::new()),
    });
    let started = Arc::new(tokio::sync::Notify::new());
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let a = Arc::new(
        Agent::builder(model_with_api(api.clone()))
            .with_tools(vec![AgentTool::new(
                llm::ToolDefinition {
                    name: "wait".into(),
                    description: "Wait indefinitely".into(),
                    parameters: serde_json::json!({"type": "object"}),
                },
                BlockingToolExecutor {
                    started: started.clone(),
                    dropped: dropped.clone(),
                },
            )])
            .build()
            .unwrap(),
    );

    let mut stream = a.ask(a.prompt().content("run the wait tool")).unwrap();
    assert!(matches!(
        stream.recv().await,
        Some(Ok(AgentEvent::ToolCallStarted { name, .. })) if name == "wait"
    ));
    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
        .await
        .expect("tool should start");

    stream.abort();
    loop {
        match tokio::time::timeout(std::time::Duration::from_secs(5), stream.recv()).await {
            Ok(Some(Err(AgentError::Aborted))) => break,
            Ok(Some(_)) => continue,
            other => panic!("expected abort, got {other:?}"),
        }
    }
    drop(stream);
    assert!(dropped.load(Ordering::SeqCst));

    a.ask(a.prompt().content("next"))
        .unwrap()
        .into_response()
        .await
        .unwrap();

    let seen = api.seen.lock().unwrap();
    let second = seen.last().expect("second request recorded");
    let call_ids: std::collections::HashSet<_> = second
        .iter()
        .filter(|m| m.role == llm::Role::Assistant)
        .filter_map(|m| m.tool_calls.as_ref())
        .flatten()
        .map(|call| call.id.clone())
        .collect();
    let output_ids: std::collections::HashSet<_> = second
        .iter()
        .filter(|m| m.role == llm::Role::Tool)
        .filter_map(|m| m.tool_call_id.clone())
        .collect();
    assert!(
        !call_ids.is_empty(),
        "the aborted call must still be in history"
    );
    for id in &call_ids {
        assert!(
            output_ids.contains(id),
            "tool call {id} has no matching output in the next request"
        );
    }
}

struct ToolCallingApi {
    calls: AtomicUsize,
}

/// Records every call it authorizes, so tests can assert the hook saw it.
#[derive(Default)]
struct RecordingPermissionManager {
    seen: std::sync::Mutex<Vec<(String, String)>>,
    titles: std::sync::Mutex<Vec<Option<String>>>,
    allow: bool,
}

#[async_trait]
impl ToolPermissionManager for RecordingPermissionManager {
    async fn authorize(&self, request: ToolAuthorization<'_>) -> Permission {
        let ToolAuthorization { call, title, .. } = request;
        self.titles.lock().unwrap().push(title.map(str::to_owned));
        self.seen
            .lock()
            .unwrap()
            .push((call.name.clone(), call.arguments.clone()));
        if self.allow {
            Permission::Allowed
        } else {
            Permission::Denied
        }
    }
}

fn bash_tool() -> AgentTool {
    AgentTool::new(
        llm::ToolDefinition {
            name: "bash".into(),
            description: "Run a shell command".into(),
            parameters: serde_json::json!({}),
        },
        tools::BashExecutor,
    )
}

#[tokio::test]
async fn permission_manager_denial_blocks_the_tool_and_is_reported() {
    // Regression: the alan binary built an `AlanPermissionManager` but never
    // passed it to the agent, so tools ran unchecked.
    let root = std::env::temp_dir().join(format!("alan-perm-deny-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let manager = Arc::new(SessionManager::new(&root));
    let pm = Arc::new(RecordingPermissionManager::default());
    let a = Arc::new(
        Agent::builder(model_with_api(Arc::new(ToolCallingApi {
            calls: AtomicUsize::new(0),
        })))
        .session_manager(manager)
        .with_model_tools(vec![bash_tool()])
        .permission_manager(pm.clone())
        .build()
        .unwrap(),
    );

    a.ask(a.prompt().content("run echo hi"))
        .unwrap()
        .into_response()
        .await
        .unwrap();

    // The hook saw the call as the model issued it.
    let seen = pm.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "authorize must be called once");
    assert_eq!(seen[0].0, "bash");
    assert!(seen[0].1.contains("echo hi"), "arguments reach the hook");

    // The denial reaches the model as a tool result and the stream still
    // completes normally.
    let messages = a.messages().await;
    let denial = messages
        .iter()
        .find_map(|m| match m {
            AgentMessage::ToolResult { content, .. } => Some(content.clone()),
            _ => None,
        })
        .expect("denial recorded as a tool result");
    assert!(denial.contains("permission denied"), "got: {denial}");
}

#[tokio::test]
async fn allow_all_is_the_default_when_no_manager_is_supplied() {
    // With no manager wired the tool runs and nothing is injected.
    let root = std::env::temp_dir().join(format!("alan-perm-default-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let manager = Arc::new(SessionManager::new(&root));
    let a = Arc::new(
        Agent::builder(model_with_api(Arc::new(ToolCallingApi {
            calls: AtomicUsize::new(0),
        })))
        .session_manager(manager)
        .with_tools([bash_tool()])
        .build()
        .unwrap(),
    );

    a.ask(a.prompt().content("run echo hi"))
        .unwrap()
        .into_response()
        .await
        .unwrap();

    let messages = a.messages().await;
    assert!(
        !messages.iter().any(|m| matches!(
            m,
            AgentMessage::ToolResult { content, .. } if content.contains("permission denied")
        )),
        "default manager must not deny"
    );
}

#[async_trait]
impl LlmApi for ToolCallingApi {
    async fn stream(&self, request: llm::LlmRequest<'_>) -> Result<llm::LlmStream, LlmError> {
        let call_count = self.calls.fetch_add(1, Ordering::SeqCst);
        if call_count == 0 {
            let response = LlmResponse {
                content: vec![],
                stop_reason: StopReason::ToolUse,
                usage: Some(llm::Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                    ..llm::Usage::default()
                }),
                model: Some(request.model_id.to_owned()),
                reasoning: None,
                reasoning_details: Vec::new(),
                output_items: Vec::new(),
            };
            Ok(Box::pin(futures_util::stream::iter([
                Ok(LlmEvent::ToolCallDelta {
                    index: 0,
                    id: Some("call-1".into()),
                    name: Some("bash".into()),
                    arguments: serde_json::json!({"command": "echo hi"}).to_string(),
                    signature: None,
                }),
                Ok(LlmEvent::Done {
                    stop_reason: StopReason::ToolUse,
                    usage: response.usage.clone(),
                    model: response.model.clone(),
                }),
            ])))
        } else {
            let response = LlmResponse {
                content: vec![ContentBlock::Text("done".into())],
                stop_reason: StopReason::Stop,
                usage: Some(llm::Usage {
                    input_tokens: 20,
                    output_tokens: 3,
                    ..llm::Usage::default()
                }),
                model: Some(request.model_id.to_owned()),
                reasoning: None,
                reasoning_details: Vec::new(),
                output_items: Vec::new(),
            };
            let text = response.text();
            let model = response.model.clone();
            Ok(Box::pin(futures_util::stream::iter([
                Ok(LlmEvent::TextDelta { text }),
                Ok(LlmEvent::Done {
                    stop_reason: StopReason::Stop,
                    usage: response.usage.clone(),
                    model,
                }),
            ])))
        }
    }
}

/// Two-round API: round 1 queues a steering message on the agent (as if the
/// user submitted it mid-run) and returns a tool call; round 2 records the
/// user messages it was given so the test can assert the steer joined them.
struct SteeringApi {
    calls: AtomicUsize,
    agent: std::sync::OnceLock<Arc<Agent>>,
    round_user_texts: std::sync::Mutex<Vec<Vec<String>>>,
}

#[async_trait]
impl LlmApi for SteeringApi {
    async fn stream(&self, request: llm::LlmRequest<'_>) -> Result<llm::LlmStream, LlmError> {
        let user_texts: Vec<String> = request
            .messages
            .iter()
            .filter(|m| m.role == llm::Role::User)
            .filter_map(|m| m.content.clone())
            .collect();
        self.round_user_texts.lock().unwrap().push(user_texts);

        match self.calls.fetch_add(1, Ordering::SeqCst) {
            0 => {
                if let Some(agent) = self.agent.get() {
                    agent.steer("steer: prefer ripgrep".into(), Vec::new());
                }
                Ok(Box::pin(futures_util::stream::iter([
                    Ok(LlmEvent::ToolCallDelta {
                        index: 0,
                        id: Some("call-1".into()),
                        name: Some("bash".into()),
                        arguments: serde_json::json!({"command": "echo hi"}).to_string(),
                        signature: None,
                    }),
                    Ok(LlmEvent::Done {
                        stop_reason: StopReason::ToolUse,
                        usage: None,
                        model: Some(request.model_id.to_owned()),
                    }),
                ])))
            }
            _ => Ok(Box::pin(futures_util::stream::iter([
                Ok(LlmEvent::TextDelta {
                    text: "done".into(),
                }),
                Ok(LlmEvent::Done {
                    stop_reason: StopReason::Stop,
                    usage: None,
                    model: Some(request.model_id.to_owned()),
                }),
            ]))),
        }
    }
}

#[tokio::test]
async fn steer_joins_the_next_llm_round_exactly_once() {
    let api = Arc::new(SteeringApi {
        calls: AtomicUsize::new(0),
        agent: std::sync::OnceLock::new(),
        round_user_texts: std::sync::Mutex::new(Vec::new()),
    });
    let a = Arc::new(
        Agent::builder(model_with_api(api.clone()))
            .with_tools([AgentTool::new(
                llm::ToolDefinition {
                    name: "bash".into(),
                    description: "Run a shell command".into(),
                    parameters: serde_json::json!({}),
                },
                tools::BashExecutor,
            )])
            .build()
            .unwrap(),
    );
    api.agent.set(a.clone()).ok().expect("agent set twice");

    a.ask(a.prompt().content("initial"))
        .unwrap()
        .into_response()
        .await
        .unwrap();

    let rounds = api.round_user_texts.lock().unwrap().clone();
    assert_eq!(rounds.len(), 2);
    // Round 1 saw only the original prompt.
    assert_eq!(rounds[0], vec!["initial".to_string()]);
    // Round 2 saw the steer appended after it, exactly once.
    assert_eq!(
        rounds[1],
        vec!["initial".to_string(), "steer: prefer ripgrep".to_string()]
    );
    // The steer persisted as a regular user message in the conversation.
    let messages = a.messages().await;
    assert!(
        messages.iter().any(
            |m| matches!(m, AgentMessage::User { text, .. } if text == "steer: prefer ripgrep")
        )
    );
    // Slot drained: a later peek sees nothing.
    assert!(a.take_pending_steer().is_none());
}

#[tokio::test]
async fn steer_replaces_previous_and_rejects_blank() {
    let a = agent(model());
    a.steer("first".into(), Vec::new());
    a.steer("second".into(), Vec::new());
    assert_eq!(
        a.take_pending_steer().map(|steer| steer.text),
        Some("second".into())
    );
    assert!(a.take_pending_steer().is_none());

    a.steer("   ".into(), Vec::new());
    assert!(a.take_pending_steer().is_none());
}

#[tokio::test]
async fn building_agent_with_manager_creates_no_file() {
    let root = std::env::temp_dir().join(format!("alan-plan3-build-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let manager = Arc::new(SessionManager::new(&root));
    let _a = Arc::new(
        Agent::builder(model())
            .session_manager(manager)
            .build()
            .unwrap(),
    );

    // No session file should exist before any prompt.
    let entries: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert!(
        entries.is_empty(),
        "building must not create a session file"
    );
}

#[tokio::test]
async fn first_prompt_creates_session_and_persists_messages() {
    let root = std::env::temp_dir().join(format!("alan-plan3-buffered-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let manager = Arc::new(SessionManager::new(&root));
    let a = agent_with_manager(model(), manager.clone());

    let response = a
        .ask(a.prompt().content("hello"))
        .unwrap()
        .into_response()
        .await
        .unwrap();
    assert_eq!(response.text(), "echo: hello");

    let entries: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert_eq!(entries.len(), 1, "one pwd directory created");
    let pwd_dir = entries[0].path();
    let files: Vec<_> = std::fs::read_dir(&pwd_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert_eq!(files.len(), 1, "one session file created");

    let session_file = files[0].path();
    let content = std::fs::read_to_string(&session_file).unwrap();
    let lines: Vec<_> = content.lines().collect();
    assert_eq!(lines.len(), 3, "header + user + assistant");

    let header: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(header["type"], "session");

    let user_record: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(user_record["type"], "message");
    assert_eq!(user_record["message"]["kind"], "user");
    assert_eq!(user_record["message"]["content"], "hello");

    let assistant_record: serde_json::Value = serde_json::from_str(lines[2]).unwrap();
    assert_eq!(assistant_record["type"], "message");
    assert_eq!(assistant_record["message"]["kind"], "assistant");
}

#[tokio::test]
async fn reset_session_clears_state_and_changes_id() {
    let root = std::env::temp_dir().join(format!("alan-plan3-reset-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let manager = Arc::new(SessionManager::new(&root));
    let a = agent_with_manager(model(), manager.clone());

    // Seed some state so reset has something to clear.
    let _ = a
        .ask(a.prompt().content("hello"))
        .unwrap()
        .into_response()
        .await;
    let before = a
        .session_id()
        .await
        .expect("session created by first prompt");
    assert_eq!(a.messages().await.len(), 2);

    a.reset_session().await.expect("reset");
    assert!(a.messages().await.is_empty());
    let after = a.session_id().await.expect("session created by reset");
    assert_ne!(after, before, "session id must change");
    let cwd = std::env::current_dir().unwrap();
    assert!(
        manager.get_session(&after, &cwd).await.is_ok(),
        "new id must be resumable"
    );
}

#[tokio::test]
async fn reset_session_with_seeds_the_new_session() {
    let root = std::env::temp_dir().join(format!("alan-plan6-seed-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let manager = Arc::new(SessionManager::new(&root));
    let a = agent_with_manager(model(), manager.clone());

    // Seed some state so reset has something to clear.
    let _ = a
        .ask(a.prompt().content("hello"))
        .unwrap()
        .into_response()
        .await;
    let before = a
        .session_id()
        .await
        .expect("session created by first prompt");
    assert_eq!(a.messages().await.len(), 2);

    a.reset_session_with(vec![AgentMessage::user("seed")])
        .await
        .expect("reset with seed");
    assert_eq!(a.messages().await, vec![AgentMessage::user("seed")]);
    assert_eq!(a.usage().await, Usage::default(), "usage must be reset");
    let after = a.session_id().await.expect("session created by reset");
    assert_ne!(after, before, "session id must change");
    let cwd = std::env::current_dir().unwrap();
    assert!(
        manager.get_session(&after, &cwd).await.is_ok(),
        "new id must be resumable"
    );
    // The seed must be persisted, so resuming the new session still has it.
    let session = manager
        .get_session(&after, &cwd)
        .await
        .expect("load new session");
    let resumed = Arc::new(
        Agent::builder(model())
            .session_manager(manager.clone())
            .resume_session(session)
            .build()
            .expect("build with resume"),
    );
    assert_eq!(
        resumed.messages().await,
        vec![AgentMessage::user("seed")],
        "resumed session must carry the seed"
    );
}

#[tokio::test]
async fn fork_session_new_copies_whole_conversation_without_switching() {
    let root = std::env::temp_dir().join(format!("alan-plan1-forknew-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let manager = Arc::new(SessionManager::new(&root));

    let a = Arc::new(
        Agent::builder(model_with_api(Arc::new(ToolCallingApi {
            calls: AtomicUsize::new(0),
        })))
        .session_manager(manager.clone())
        .with_tools([bash_tool()])
        .build()
        .unwrap(),
    );

    let _ = a
        .ask(a.prompt().content("run echo hi"))
        .unwrap()
        .into_response()
        .await
        .unwrap();
    let original_id = a
        .session_id()
        .await
        .expect("session created by first prompt");
    let original = a.messages().await;
    let original_usage = a.usage().await;
    assert!(
        original_usage.input_tokens > 0 && original_usage.output_tokens > 0,
        "source must have a non-zero usage counter, got {original_usage:?}"
    );

    let forked = a.fork_session_new().await.expect("fork");
    assert_ne!(forked.id, original_id, "fork must get a fresh id");
    assert_eq!(forked.parent.as_deref(), Some(original_id.as_str()));
    assert_eq!(
        (forked.provider.as_str(), forked.model.as_str()),
        ("openrouter", "test"),
        "fork must inherit the source model identity"
    );
    assert_eq!(
        forked.usage, original_usage,
        "fork must inherit the usage counter"
    );

    // The live agent must not have switched: same id, same messages, same usage.
    assert_eq!(a.session_id().await, Some(original_id.clone()));
    assert_eq!(a.messages().await, original);
    assert_eq!(a.usage().await, original_usage);

    // Resume the fork with a fresh agent (what `ALAN_SESSION=<id> alan` does):
    // it must load the full history, the inherited counter, and pass the
    // model-identity check.
    let cwd = std::env::current_dir().unwrap();
    let on_disk = manager
        .get_session(&forked.id, &cwd)
        .await
        .expect("load fork");
    assert_eq!(
        on_disk.messages, original,
        "fork file must hold the whole conversation"
    );
    assert_eq!(
        on_disk.usage, original_usage,
        "fork file must carry the usage"
    );
    let resumed = Arc::new(
        Agent::builder(model_with_api(Arc::new(ToolCallingApi {
            calls: AtomicUsize::new(0),
        })))
        .session_manager(manager.clone())
        .resume_session(on_disk)
        .build()
        .expect("resume fork with the same model"),
    );
    assert_eq!(resumed.session_id().await, Some(forked.id.clone()));
    assert_eq!(resumed.messages().await, original);
    assert_eq!(resumed.usage().await, original_usage);
    // The original session is still resumable and unchanged.
    let original_loaded = manager
        .get_session(&original_id, &cwd)
        .await
        .expect("load original");
    assert_eq!(original_loaded.messages, original);
    assert_eq!(original_loaded.usage, original_usage);
}

/// Forking before any prompt (no active session file) is an error, mirroring
/// `/fork`.
#[tokio::test]
async fn fork_session_new_without_active_session_is_error() {
    let root = std::env::temp_dir().join(format!("alan-plan1-forknone-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let a = agent_with_manager(model(), Arc::new(SessionManager::new(&root)));
    assert!(a.fork_session_new().await.is_err());
}

/// A reset-with-seed records the previous session id as the parent of the new
/// one, so a summarized session stays traceable to its origin.
#[tokio::test]
async fn reset_session_with_records_parent_lineage() {
    let root = std::env::temp_dir().join(format!("alan-plan11-lineage-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let manager = Arc::new(SessionManager::new(&root));
    let a = agent_with_manager(model(), manager.clone());

    let _ = a
        .ask(a.prompt().content("hello"))
        .unwrap()
        .into_response()
        .await;
    let before = a
        .session_id()
        .await
        .expect("session created by first prompt");

    a.reset_session_with(vec![AgentMessage::user("seed")])
        .await
        .expect("reset with seed");
    let after = a.session_id().await.expect("session created by reset");
    assert_ne!(after, before, "session id must change");

    let loaded = manager
        .get_session(&after, &std::env::current_dir().unwrap())
        .await
        .expect("load new session");
    assert_eq!(
        loaded.parent.as_deref(),
        Some(before.as_str()),
        "new session must record the previous session as its parent"
    );
    // The parent session itself is untouched and still resumable.
    assert!(
        manager
            .get_session(&before, &std::env::current_dir().unwrap())
            .await
            .is_ok(),
        "parent session must remain resumable"
    );
}

#[tokio::test]
async fn reset_session_with_empty_seed_is_just_a_reset() {
    let root = std::env::temp_dir().join(format!("alan-plan6-empty-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let manager = Arc::new(SessionManager::new(&root));
    let a = agent_with_manager(model(), manager.clone());

    let _ = a
        .ask(a.prompt().content("hello"))
        .unwrap()
        .into_response()
        .await;
    let before = a
        .session_id()
        .await
        .expect("session created by first prompt");
    assert_eq!(a.messages().await.len(), 2);

    a.reset_session_with(Vec::new()).await.expect("empty reset");
    assert!(a.messages().await.is_empty());
    let after = a.session_id().await.expect("session created by reset");
    assert_ne!(after, before, "session id must change");
}

#[tokio::test]
async fn provider_is_not_called_if_session_creation_fails() {
    let _root =
        std::env::temp_dir().join(format!("alan-plan3-fail-create-{}", uuid::Uuid::new_v4()));
    let manager = Arc::new(SessionManager::new("/proc/self/mem/unwritable-dir"));
    let a = agent_with_manager(model(), manager);

    let result = a
        .ask(a.prompt().content("hello"))
        .unwrap()
        .into_response()
        .await;
    assert!(result.is_err(), "must fail when session creation fails");
}

#[tokio::test]
async fn tool_call_responses_and_results_are_persisted_in_order() {
    let root = std::env::temp_dir().join(format!("alan-plan3-tool-order-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let manager = Arc::new(SessionManager::new(&root));
    let api = Arc::new(ToolCallingApi {
        calls: AtomicUsize::new(0),
    });
    let a = Arc::new(
        Agent::builder(model_with_api(api))
            .session_manager(manager.clone())
            .with_tools([AgentTool::new(
                llm::ToolDefinition {
                    name: "bash".into(),
                    description: "Run a shell command".into(),
                    parameters: serde_json::json!({}),
                },
                tools::BashExecutor,
            )])
            .build()
            .unwrap(),
    );

    let response = a
        .ask(a.prompt().content("run echo hi"))
        .unwrap()
        .into_response()
        .await
        .unwrap();
    assert_eq!(response.text(), "done");

    let content = {
        let entries: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        let pwd_dir = entries[0].path();
        let files: Vec<_> = std::fs::read_dir(&pwd_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        std::fs::read_to_string(files[0].path()).unwrap()
    };
    let lines: Vec<_> = content.lines().collect();
    assert!(
        lines.len() >= 5,
        "expected at least 5 records, got {}",
        lines.len()
    );

    let types: Vec<_> = lines
        .iter()
        .map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).unwrap();
            v["type"].as_str().unwrap().to_owned()
        })
        .collect();
    assert_eq!(types[0], "session");
    assert_eq!(types[1], "message");
    assert_eq!(types[types.len() - 1], "message");
}

#[tokio::test]
async fn aggregate_usage_from_multiple_rounds_is_persisted() {
    let root = std::env::temp_dir().join(format!("alan-plan3-usage-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let manager = Arc::new(SessionManager::new(&root));
    let api = Arc::new(ToolCallingApi {
        calls: AtomicUsize::new(0),
    });
    let a = Arc::new(
        Agent::builder(model_with_api(api))
            .session_manager(manager.clone())
            .with_tools([AgentTool::new(
                llm::ToolDefinition {
                    name: "bash".into(),
                    description: "Run a shell command".into(),
                    parameters: serde_json::json!({}),
                },
                tools::BashExecutor,
            )])
            .build()
            .unwrap(),
    );

    let response = a
        .ask(a.prompt().content("run echo hi"))
        .unwrap()
        .into_response()
        .await
        .unwrap();
    assert_eq!(response.text(), "done");

    let entries: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    let pwd_dir = entries[0].path();
    let files: Vec<_> = std::fs::read_dir(&pwd_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    let session_file = files[0].path();

    let session = {
        let content = std::fs::read_to_string(&session_file).unwrap();
        let lines: Vec<_> = content.lines().collect();
        let header_line = lines[0];
        let record = SessionRecord::parse(header_line).unwrap();
        let SessionRecord::Session { id, .. } = record else {
            panic!("expected session header");
        };
        manager
            .get_session(&id, &std::env::current_dir().unwrap())
            .await
            .expect("load session for usage check")
    };

    assert_eq!(session.usage.input_tokens, 20);
    assert_eq!(session.usage.output_tokens, 3);
    // `context_tokens` is the size of the most recent round, not the total.
    assert_eq!(a.context_tokens().await, 23);
}

#[tokio::test]
async fn resumed_agent_includes_restored_messages_in_first_request() {
    let root = std::env::temp_dir().join(format!("alan-plan3-resume-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let manager = Arc::new(SessionManager::new(&root));

    let session = manager
        .create(&root, "openrouter", "test", ReasoningEffort::None, None)
        .await
        .expect("create session");
    manager
        .append_message(
            &session.id,
            &session.pwd,
            &AgentMessage::user("restored message"),
        )
        .await
        .expect("append message");
    let session = manager
        .get_session(&session.id, &root)
        .await
        .expect("load session with restored message");

    let m = model();
    let a = Arc::new(
        Agent::builder(m)
            .session_manager(manager.clone())
            .resume_session(session)
            .build()
            .expect("build with resume"),
    );

    let response = a
        .ask(a.prompt().content("new message"))
        .unwrap()
        .into_response()
        .await
        .unwrap();
    assert_eq!(response.text(), "echo: new message");

    let messages = a.messages().await;
    assert!(
        messages.len() >= 2,
        "must include restored user + new user + assistant response, got {} messages",
        messages.len()
    );
    assert!(
        matches!(&messages[0], AgentMessage::User { text, .. } if text == "restored message"),
        "first message must be the restored message, got {:?}",
        messages[0]
    );
}

#[tokio::test]
async fn request_uses_persisted_session_id_and_cache_key() {
    let root = std::env::temp_dir().join(format!("alan-plan3-session-id-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let manager = Arc::new(SessionManager::new(&root));
    let a = agent_with_manager(model(), manager);

    a.ask(a.prompt().content("check session id"))
        .unwrap()
        .into_response()
        .await
        .unwrap();

    let entries: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    let pwd_dir = entries[0].path();
    let files: Vec<_> = std::fs::read_dir(&pwd_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    let content = std::fs::read_to_string(files[0].path()).unwrap();
    let lines: Vec<_> = content.lines().collect();

    let header: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    let session_id = header["id"].as_str().unwrap();
    let session_file_name = files[0].path().file_stem().unwrap().to_owned();
    assert_eq!(session_file_name, session_id);
}

// ---------------------------------------------------------------------------
// Image tests
// ---------------------------------------------------------------------------

struct ImageInspectApi;

#[async_trait]
impl LlmApi for ImageInspectApi {
    async fn stream(&self, request: llm::LlmRequest<'_>) -> Result<llm::LlmStream, LlmError> {
        let parts_summary = request
            .messages
            .iter()
            .rev()
            .find_map(|m| m.content_parts.as_ref())
            .map(|parts| {
                let mut has_text = false;
                let mut image_count = 0;
                for part in parts {
                    match part {
                        llm::ContentPart::Text { .. } => has_text = true,
                        llm::ContentPart::Image { .. } => image_count += 1,
                    }
                }
                format!("text={has_text},images={image_count}")
            })
            .unwrap_or_default();

        let response = LlmResponse {
            content: vec![ContentBlock::Text(parts_summary.clone())],
            stop_reason: StopReason::Stop,
            usage: None,
            model: Some(request.model_id.to_owned()),
            reasoning: None,
            reasoning_details: Vec::new(),
            output_items: Vec::new(),
        };
        let text = response.text();
        let model = response.model.clone();
        Ok(Box::pin(futures_util::stream::iter([
            Ok(llm::LlmEvent::TextDelta { text }),
            Ok(llm::LlmEvent::Done {
                stop_reason: StopReason::Stop,
                usage: None,
                model,
            }),
        ])))
    }
}

#[tokio::test]
async fn prompt_with_images_sends_content_parts() {
    let api = Arc::new(ImageInspectApi);
    let a = Arc::new(Agent::builder(model_with_api(api)).build().unwrap());

    let images = vec![llm::ImageUrl {
        url: "data:image/png;base64,abc123".into(),
    }];
    let response = a
        .ask(a.prompt().content("describe this").images(images))
        .unwrap()
        .into_response()
        .await
        .unwrap();
    assert_eq!(response.text(), "text=true,images=1");
}

#[tokio::test]
async fn prompt_with_images_persists_images_in_session() {
    let root =
        std::env::temp_dir().join(format!("alan-plan5-img-persist-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let manager = Arc::new(SessionManager::new(&root));
    let api = Arc::new(ImageInspectApi);
    let a = Arc::new(
        Agent::builder(model_with_api(api))
            .session_manager(manager.clone())
            .build()
            .unwrap(),
    );

    let images = vec![
        llm::ImageUrl {
            url: "data:image/png;base64,abc".into(),
        },
        llm::ImageUrl {
            url: "https://example.com/photo.jpg".into(),
        },
    ];
    let _response = a
        .ask(a.prompt().content("describe these").images(images.clone()))
        .unwrap()
        .into_response()
        .await
        .unwrap();

    let entries: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    let pwd_dir = entries[0].path();
    let files: Vec<_> = std::fs::read_dir(pwd_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    let content = std::fs::read_to_string(files[0].path()).unwrap();
    let lines: Vec<_> = content.lines().collect();

    let user_record: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
    let msg = &user_record["message"];
    assert_eq!(msg["kind"], "user");
    assert_eq!(msg["content"], "describe these");
    let persisted_images = msg["images"].as_array().unwrap();
    assert_eq!(persisted_images.len(), 2);
    assert_eq!(persisted_images[0]["url"], "data:image/png;base64,abc");
    assert_eq!(persisted_images[1]["url"], "https://example.com/photo.jpg");
}

#[tokio::test]
async fn session_images_roundtrip_through_reload() {
    let root =
        std::env::temp_dir().join(format!("alan-plan5-img-roundtrip-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let manager = Arc::new(SessionManager::new(&root));

    let session = manager
        .create(&root, "openrouter", "test", ReasoningEffort::None, None)
        .await
        .expect("create session");
    let images = vec![llm::ImageUrl {
        url: "https://example.com/pic.png".into(),
    }];
    manager
        .append_message(
            &session.id,
            &session.pwd,
            &AgentMessage::user_with_images("look at this", images),
        )
        .await
        .expect("append image message");

    let loaded = manager
        .get_session(&session.id, &root)
        .await
        .expect("reload session");
    assert_eq!(loaded.messages.len(), 1);
    match &loaded.messages[0] {
        AgentMessage::User { text, images } => {
            assert_eq!(text, "look at this");
            assert_eq!(images.len(), 1);
            assert_eq!(images[0].url, "https://example.com/pic.png");
        }
        other => panic!("expected User message, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Message / serialization tests
// ---------------------------------------------------------------------------

#[test]
fn legacy_session_without_images_field_loads() {
    let legacy = r#"{"kind":"user","content":"hello"}"#;
    let msg: AgentMessage = serde_json::from_str(legacy).expect("legacy format deserializes");
    match msg {
        AgentMessage::User { text, images } => {
            assert_eq!(text, "hello");
            assert!(images.is_empty());
        }
        other => panic!("expected User, got {other:?}"),
    }
}

#[test]
fn legacy_tool_result_without_content_parts_loads() {
    let legacy = r#"{"kind":"tool_result","tool_call_id":"call-1","content":"output"}"#;
    let msg: AgentMessage = serde_json::from_str(legacy).expect("legacy format deserializes");
    match msg {
        AgentMessage::ToolResult {
            tool_call_id,
            content,
            content_parts,
        } => {
            assert_eq!(tool_call_id, "call-1");
            assert_eq!(content, "output");
            assert!(content_parts.is_empty());
        }
        other => panic!("expected ToolResult, got {other:?}"),
    }
}

#[test]
fn to_llm_user_with_no_images_is_plain_user_message() {
    let msg = AgentMessage::user("hello");
    let llm_msg = msg.to_llm();
    assert_eq!(llm_msg.role, llm::Role::User);
    assert_eq!(llm_msg.content.as_deref(), Some("hello"));
    assert!(llm_msg.content_parts.is_none());
}

#[test]
fn to_llm_user_with_images_uses_content_parts() {
    let msg = AgentMessage::user_with_images(
        "describe",
        vec![llm::ImageUrl {
            url: "https://example.com/img.png".into(),
        }],
    );
    let llm_msg = msg.to_llm();
    assert_eq!(llm_msg.role, llm::Role::User);
    assert!(llm_msg.content.is_none());
    let parts = llm_msg.content_parts.unwrap();
    assert_eq!(parts.len(), 2);
    assert!(matches!(&parts[0], llm::ContentPart::Text { text } if text == "describe"));
    assert!(
        matches!(&parts[1], llm::ContentPart::Image { image_url } if image_url.url == "https://example.com/img.png")
    );
}

#[test]
fn user_constructor_has_empty_images() {
    let msg = AgentMessage::user("text");
    match msg {
        AgentMessage::User { text, images } => {
            assert_eq!(text, "text");
            assert!(images.is_empty());
        }
        _ => panic!("expected User"),
    }
}

#[test]
fn to_llm_tool_result_with_parts_uses_content_parts() {
    use llm::ContentPart;
    let msg = AgentMessage::tool_result_with_parts(
        "call-1",
        "[image/png image, 100 bytes base64]",
        vec![ContentPart::Image {
            image_url: llm::ImageUrl {
                url: "data:image/png;base64,iVBOR".into(),
            },
        }],
    );
    let llm_msg = msg.to_llm();
    assert_eq!(llm_msg.role, llm::Role::Tool);
    assert_eq!(llm_msg.tool_call_id.as_deref(), Some("call-1"));
    assert!(llm_msg.content.is_none());
    let parts = llm_msg.content_parts.unwrap();
    assert_eq!(parts.len(), 1);
    assert!(
        matches!(&parts[0], ContentPart::Image { image_url } if image_url.url == "data:image/png;base64,iVBOR")
    );
}

#[test]
fn to_llm_tool_result_without_parts_uses_plain_content() {
    let msg = AgentMessage::ToolResult {
        tool_call_id: "call-2".into(),
        content: "all good".into(),
        content_parts: vec![],
    };
    let llm_msg = msg.to_llm();
    assert_eq!(llm_msg.role, llm::Role::Tool);
    assert_eq!(llm_msg.tool_call_id.as_deref(), Some("call-2"));
    assert_eq!(llm_msg.content.as_deref(), Some("all good"));
    assert!(llm_msg.content_parts.is_none());
}

async fn first_user_text(a: &Arc<Agent>) -> String {
    match a.messages().await.first() {
        Some(AgentMessage::User { text, .. }) => text.clone(),
        other => panic!("expected user message, got {other:?}"),
    }
}

#[tokio::test]
async fn review_mode_appends_guidelines_to_first_message_only() {
    let a = agent(model());
    a.set_mode(Mode::Review);

    a.ask(a.prompt().content("review this"))
        .unwrap()
        .into_response()
        .await
        .unwrap();
    let first = first_user_text(&a).await;
    assert!(first.starts_with("review this"));
    assert!(first.contains("Review mode is on, do not edit any files."));
    assert!(first.contains("3. Language best practices"));
    assert!(first.contains("10. Future scoping"));

    // The guidelines attach only to the first message of the review session.
    a.ask(a.prompt().content("second"))
        .unwrap()
        .into_response()
        .await
        .unwrap();
    match &a.messages().await[2] {
        AgentMessage::User { text, .. } => assert_eq!(text, "second"),
        other => panic!("expected user message, got {other:?}"),
    }
}

#[tokio::test]
async fn reentering_review_mode_rearms_the_guidelines() {
    let a = agent(model());
    a.set_mode(Mode::Review);
    a.ask(a.prompt().content("first review pass"))
        .unwrap()
        .into_response()
        .await
        .unwrap();
    assert!(first_user_text(&a).await.contains("Review mode is on"));

    a.set_mode(Mode::Normal);
    a.ask(a.prompt().content("normal"))
        .unwrap()
        .into_response()
        .await
        .unwrap();
    match &a.messages().await[2] {
        AgentMessage::User { text, .. } => assert_eq!(text, "normal"),
        other => panic!("expected user message, got {other:?}"),
    }

    a.set_mode(Mode::Review);
    a.ask(a.prompt().content("second review pass"))
        .unwrap()
        .into_response()
        .await
        .unwrap();
    match &a.messages().await[4] {
        AgentMessage::User { text, .. } => {
            assert!(text.contains("Review mode is on"))
        }
        other => panic!("expected user message, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// `<attached_context>` block: working directory + mode instruction
// ---------------------------------------------------------------------------

/// The working directory and the active mode's instruction must ride in the
/// single machine-appended block on the first user message, so the transcript
/// can strip them at one marker.
#[tokio::test]
async fn plan_mode_first_message_carries_working_dir_and_intro_in_block() {
    let a = Arc::new(
        Agent::builder(model())
            .with_directory("/tmp/attached-ctx")
            .build()
            .unwrap(),
    );
    a.set_mode(Mode::Plan);

    a.ask(a.prompt().content("plan this"))
        .unwrap()
        .into_response()
        .await
        .unwrap();

    let first = first_user_text(&a).await;
    assert!(first.starts_with("plan this"));
    assert!(
        first.contains("<attached_context>"),
        "mode text must be inside the block, got {first:?}"
    );
    assert!(first.contains("/tmp/attached-ctx\n\nPlan mode is on — do not edit any files."));
    // The block is appended last, after the user text.
    assert!(first.rfind("<attached_context>").unwrap() > first.rfind("plan this").unwrap());
}

/// The working directory attaches only once — the first user message of the
/// conversation — and in normal mode no block is appended at all.
#[tokio::test]
async fn working_dir_attaches_only_to_the_first_message() {
    let a = Arc::new(
        Agent::builder(model())
            .with_directory("/tmp/attached-ctx")
            .build()
            .unwrap(),
    );

    a.ask(a.prompt().content("first"))
        .unwrap()
        .into_response()
        .await
        .unwrap();
    a.ask(a.prompt().content("second"))
        .unwrap()
        .into_response()
        .await
        .unwrap();

    let messages = a.messages().await;
    assert!(matches!(
        &messages[0],
        AgentMessage::User { text, .. } if text.contains("/tmp/attached-ctx")
    ));
    assert!(matches!(
        &messages[2],
        AgentMessage::User { text, .. } if text == "second"
    ));
}

/// Plan mode keeps re-attaching: the intro rides on the first plan message,
/// the short reminder on every later one — always inside the block.
#[tokio::test]
async fn plan_mode_reminder_uses_the_block_on_later_messages() {
    let a = agent(model());
    a.set_mode(Mode::Plan);

    a.ask(a.prompt().content("first"))
        .unwrap()
        .into_response()
        .await
        .unwrap();
    a.ask(a.prompt().content("second"))
        .unwrap()
        .into_response()
        .await
        .unwrap();

    let messages = a.messages().await;
    match &messages[2] {
        AgentMessage::User { text, .. } => {
            assert!(text.starts_with("second"));
            assert!(
                text.contains("<attached_context>") && text.contains("Plan mode is still on"),
                "later plan messages must carry the reminder in the block, got {text:?}"
            );
        }
        other => panic!("expected user message, got {other:?}"),
    }
}

/// Review mode guidelines attach through the block too, including the
/// re-arm path (normal → review mid-conversation).
#[tokio::test]
async fn review_mode_guidelines_use_the_block() {
    let a = agent(model());
    a.set_mode(Mode::Review);

    a.ask(a.prompt().content("review this"))
        .unwrap()
        .into_response()
        .await
        .unwrap();
    match &a.messages().await[0] {
        AgentMessage::User { text, .. } => {
            assert!(text.contains("<attached_context>"));
            assert!(text.contains("Review mode is on, do not edit any files."));
        }
        other => panic!("expected user message, got {other:?}"),
    }
}

/// A session file that stores the block (as plan-mode prompts do) must
/// resume byte-identically, and stripping must recover the user's raw text.
#[tokio::test]
async fn stored_attached_context_round_trips_through_a_session_file() {
    use crate::{attach_context_tag, strip_attached_context};

    let root = std::env::temp_dir().join(format!("alan-attach-ctx-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let manager = Arc::new(SessionManager::new(&root));

    // What `attach_context` produces for the first plan-mode message.
    let stored_text = format!(
        "plan this\n\n{}",
        attach_context_tag("/tmp/attached-ctx\n\nPlan mode is on — do not edit any files.")
            .unwrap()
    );

    let session = manager
        .create(&root, "openrouter", "test", ReasoningEffort::None, None)
        .await
        .expect("create session");
    manager
        .append_message(
            &session.id,
            &session.pwd,
            &AgentMessage::user(stored_text.clone()),
        )
        .await
        .expect("append message");
    let session = manager
        .get_session(&session.id, &root)
        .await
        .expect("load session");

    let m = model();
    let resumed = Arc::new(
        Agent::builder(m)
            .session_manager(manager)
            .resume_session(session)
            .build()
            .unwrap(),
    );
    match &resumed.messages().await[0] {
        AgentMessage::User { text, .. } => assert_eq!(text, &stored_text),
        other => panic!("expected user message, got {other:?}"),
    }
    // The whole point: stripping recovers the user's raw text.
    assert_eq!(strip_attached_context(&stored_text), "plan this");
}

// ---------------------------------------------------------------------------
// Tool output tailing: the display event and the stored result diverge on
// purpose — the UI sees a tail, the LLM context keeps the full output.
// ---------------------------------------------------------------------------

struct LongOutputApi {
    calls: AtomicUsize,
}

#[async_trait]
impl LlmApi for LongOutputApi {
    async fn stream(&self, request: llm::LlmRequest<'_>) -> Result<llm::LlmStream, LlmError> {
        let call_count = self.calls.fetch_add(1, Ordering::SeqCst);
        if call_count == 0 {
            Ok(Box::pin(futures_util::stream::iter([
                Ok(LlmEvent::ToolCallDelta {
                    index: 0,
                    id: Some("call-long".into()),
                    name: Some("long".into()),
                    arguments: "{}".into(),
                    signature: None,
                }),
                Ok(LlmEvent::Done {
                    stop_reason: StopReason::ToolUse,
                    usage: None,
                    model: Some(request.model_id.to_owned()),
                }),
            ])))
        } else {
            Ok(Box::pin(futures_util::stream::iter([
                Ok(LlmEvent::TextDelta {
                    text: "done".into(),
                }),
                Ok(LlmEvent::Done {
                    stop_reason: StopReason::Stop,
                    usage: None,
                    model: Some(request.model_id.to_owned()),
                }),
            ])))
        }
    }
}

struct LongOutputExecutor;

#[async_trait]
impl tools::ToolExecutor for LongOutputExecutor {
    async fn execute(&self, _call: &llm::ToolCall) -> Result<tools::ToolOutput, tools::ToolError> {
        let output = (1..=9)
            .map(|n| format!("l{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(tools::ToolOutput::Text(output))
    }
}

/// The live event stream shows only the trailing lines, while the stored
/// tool result keeps the full output for the model. Restored transcripts
/// must reproduce the event's tail (asserted in the alan crate).
#[tokio::test]
async fn tool_call_finished_event_carries_only_the_output_tail() {
    let a = Arc::new(
        Agent::builder(model_with_api(Arc::new(LongOutputApi {
            calls: AtomicUsize::new(0),
        })))
        .with_tools(vec![AgentTool::new(
            llm::ToolDefinition {
                name: "long".into(),
                description: "Produce a long output".into(),
                parameters: serde_json::json!({"type": "object"}),
            },
            LongOutputExecutor,
        )])
        .build()
        .unwrap(),
    );

    let mut stream = a.ask(a.prompt().content("run long").stream(true)).unwrap();
    let mut finished_output = None;
    while let Some(result) = stream.recv().await {
        match result {
            Ok(AgentEvent::ToolCallFinished { output, .. }) => finished_output = Some(output),
            Ok(AgentEvent::Finished { .. }) => break,
            Ok(_) => {}
            Err(error) => panic!("stream failed: {error}"),
        }
    }

    assert_eq!(
        finished_output.as_deref(),
        Some("l5\nl6\nl7\nl8\nl9"),
        "the display event must carry the tail, not the full output"
    );

    let full_output = (1..=9)
        .map(|n| format!("l{n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let messages = a.messages().await;
    let stored = messages
        .iter()
        .find_map(|message| match message {
            AgentMessage::ToolResult { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .expect("tool result must be recorded");
    assert_eq!(
        stored, full_output,
        "the stored result must keep the full output"
    );
}

/// Issues one titled call, then finishes. Records every request it is sent.
#[derive(Default)]
struct TitledCallApi {
    tools: std::sync::Mutex<Vec<Vec<llm::ToolSpec>>>,
    sent_arguments: std::sync::Mutex<Vec<String>>,
}

const TITLED_ARGUMENTS: &str = r#"{"call_title":"saying hi","command":"echo hi","kind":"read"}"#;

#[async_trait]
impl LlmApi for TitledCallApi {
    async fn stream(&self, request: llm::LlmRequest<'_>) -> Result<llm::LlmStream, LlmError> {
        self.tools.lock().unwrap().push(request.tools.to_vec());
        let sent: Vec<String> = request
            .messages
            .iter()
            .filter_map(|message| message.tool_calls.as_ref())
            .flatten()
            .map(|call| call.arguments.clone())
            .collect();
        let first_round = sent.is_empty();
        self.sent_arguments.lock().unwrap().extend(sent);

        let (event, stop_reason) = if first_round {
            (
                LlmEvent::ToolCallDelta {
                    index: 0,
                    id: Some("call-1".into()),
                    name: Some("bash".into()),
                    arguments: TITLED_ARGUMENTS.into(),
                    signature: None,
                },
                StopReason::ToolUse,
            )
        } else {
            (
                LlmEvent::TextDelta {
                    text: "done".into(),
                },
                StopReason::Stop,
            )
        };
        Ok(Box::pin(futures_util::stream::iter([
            Ok(event),
            Ok(LlmEvent::Done {
                stop_reason,
                usage: None,
                model: Some(request.model_id.to_owned()),
            }),
        ])))
    }
}

/// Records the arguments the tool was run with.
struct ArgumentRecorder(Arc<std::sync::Mutex<Vec<String>>>);

#[async_trait]
impl tools::ToolExecutor for ArgumentRecorder {
    async fn execute(&self, call: &llm::ToolCall) -> Result<tools::ToolOutput, tools::ToolError> {
        self.0.lock().unwrap().push(call.arguments.clone());
        Ok(tools::ToolOutput::Text("hi".into()))
    }
}

/// The title is for people: the UI event and the permission prompt get it, the
/// tool and the permission grant do not, and history keeps the model's own
/// arguments so a resumed session can show it again.
#[tokio::test]
async fn a_call_title_reaches_the_ui_but_not_the_tool() {
    let api = Arc::new(TitledCallApi::default());
    let pm = Arc::new(RecordingPermissionManager {
        allow: true,
        ..RecordingPermissionManager::default()
    });
    let executed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let a = Arc::new(
        Agent::builder(model_with_api(api.clone()))
            .with_tools([AgentTool::new(
                tools::bash_definition(),
                ArgumentRecorder(executed.clone()),
            )])
            .permission_manager(pm.clone())
            .build()
            .unwrap(),
    );

    let mut stream = a.ask(a.prompt().content("hi").stream(true)).unwrap();
    let mut started = None;
    while let Some(event) = stream.recv().await {
        if let AgentEvent::ToolCallStarted {
            title, arguments, ..
        } = event.unwrap()
        {
            started = Some((title, arguments));
        }
    }

    let bare = r#"{"command":"echo hi","kind":"read"}"#.to_owned();
    assert_eq!(started, Some((Some("saying hi".into()), bare.clone())));
    assert_eq!(*pm.titles.lock().unwrap(), [Some("saying hi".to_owned())]);
    assert_eq!(
        *pm.seen.lock().unwrap(),
        [("bash".to_owned(), bare.clone())]
    );
    assert_eq!(*executed.lock().unwrap(), [bare]);
    assert_eq!(*api.sent_arguments.lock().unwrap(), [TITLED_ARGUMENTS]);
}

#[tokio::test]
async fn every_request_asks_for_a_title_with_the_same_tools() {
    let api = Arc::new(TitledCallApi::default());
    let a = Arc::new(
        Agent::builder(model_with_api(api.clone()))
            .with_tools(crate::default_tools())
            .build()
            .unwrap(),
    );
    a.ask(a.prompt().content("hi"))
        .unwrap()
        .into_response()
        .await
        .unwrap();

    let requests = api.tools.lock().unwrap();
    assert_eq!(requests.len(), 2);
    // An unchanged tool list is what keeps the provider's prompt cache warm.
    assert_eq!(requests[0], requests[1]);
    for tool in &requests[0] {
        let llm::ToolSpec::Function(definition) = tool else {
            panic!("the default tools are all functions");
        };
        let required = definition.parameters["required"].as_array().unwrap();
        assert!(
            required.iter().any(|field| field == "call_title"),
            "{} does not ask for a title",
            definition.name
        );
    }
}

#[tokio::test]
async fn model_tools_switch_atomically_and_preserve_base_tools() {
    let a = Agent::builder(model())
        .with_tools(crate::default_tools())
        .with_model_tools(vec![AgentTool::new(
            tools::bash_definition(),
            tools::BashExecutor,
        )])
        .build()
        .unwrap();
    assert_eq!(
        a.context.lock().await.tools.len(),
        4,
        "base tools win collisions"
    );
    let mut definition = tools::bash_definition();
    definition.name = "web_search".into();
    let scoped = || vec![AgentTool::new(definition.clone(), tools::BashExecutor).read_only()];
    let lock = a.model.lock().await;
    assert!(a.set_model(model(), Some(scoped())).await.is_err());
    assert_eq!(a.context.lock().await.tools.len(), 4);
    drop(lock);
    a.set_model(model(), Some(scoped())).await.unwrap();
    assert_eq!(a.context.lock().await.tool_indexes["web_search"], 4);
    a.set_model(model(), None).await.unwrap();
    assert_eq!(
        a.context.lock().await.tools.len(),
        5,
        "a None-tools switch preserves tools"
    );
    a.set_model(model(), Some(Vec::new())).await.unwrap();
    let context = a.context.lock().await;
    assert_eq!(context.tools.len(), 4);
    assert!(!context.tool_indexes.contains_key("web_search"));
    assert_eq!(context.tool_indexes["bash"], 3);
}

/// Server tools must reach the provider as typed server items while local tools
/// go as functions, regardless of which layer produced them.
#[tokio::test]
async fn server_and_local_tools_are_sent_with_the_right_spec() {
    struct SpecCheckingApi;
    #[async_trait]
    impl LlmApi for SpecCheckingApi {
        async fn stream(&self, request: llm::LlmRequest<'_>) -> Result<llm::LlmStream, LlmError> {
            let specs: Vec<String> = request
                .tools
                .iter()
                .map(|tool| match tool {
                    llm::ToolSpec::Function(definition) => format!("function:{}", definition.name),
                    llm::ToolSpec::Server(server) => format!("server:{}", server.kind),
                })
                .collect();
            assert!(
                specs.contains(&"server:openrouter:web_search".to_owned()),
                "{specs:?}"
            );
            assert!(specs.contains(&"function:bash".to_owned()), "{specs:?}");
            Ok(Box::pin(futures_util::stream::iter([
                Ok(LlmEvent::TextDelta { text: "ok".into() }),
                Ok(LlmEvent::Done {
                    stop_reason: StopReason::Stop,
                    usage: None,
                    model: Some(request.model_id.to_owned()),
                }),
            ])))
        }
    }

    let agent = Arc::new(
        Agent::builder(model_with_api(Arc::new(SpecCheckingApi)))
            .with_tools(crate::default_tools())
            .with_model_tools(vec![AgentTool::server(
                "openrouter:web_search",
                "Search the web",
            )])
            .build()
            .unwrap(),
    );

    let response = agent
        .ask(agent.prompt().content("hi"))
        .unwrap()
        .into_response()
        .await
        .unwrap();
    assert_eq!(response.text(), "ok");
}

#[tokio::test]
async fn set_model_updates_info() {
    let a = agent(model());
    let new_model = model_with_api(Arc::new(FakeApi));
    a.set_model(new_model, None).await.unwrap();
    assert_eq!(a.info().await.id, "test");
}

#[tokio::test]
async fn set_model_switches_next_prompt() {
    let a = agent(model());
    let new_model = model_with_api(Arc::new(FakeApi));
    a.set_model(new_model, None).await.unwrap();
    let response = a
        .ask(a.prompt().content("hello"))
        .unwrap()
        .into_response()
        .await
        .unwrap();
    assert_eq!(response.text(), "echo: hello");
}

#[tokio::test]
async fn set_model_fails_while_prompt_runs() {
    let a = agent(model());
    let lock = a.model.lock().await;
    let result = a.set_model(model(), None).await;
    assert!(matches!(result, Err(AgentError::Model(_))));
    drop(lock);
    a.set_model(model(), None).await.unwrap();
}

#[tokio::test]
async fn set_model_persists_switch_in_session() {
    let root = std::env::temp_dir().join(format!("alan-plan4-set-model-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let manager = Arc::new(SessionManager::new(&root));
    let m = model();

    // Create a session first so there's something to switch on.
    let session = manager
        .create(
            &root,
            "openrouter",
            "test",
            ReasoningEffort::None,
            Some("018e".to_owned()),
        )
        .await
        .expect("create session");
    let session_id = session.id.clone();

    let a = Arc::new(
        Agent::builder(m)
            .session_manager(manager.clone())
            .resume_session(session)
            .build()
            .unwrap(),
    );

    let new_model = model_with_api(Arc::new(FakeApi));
    a.set_model(new_model, None).await.unwrap();

    let loaded = manager
        .get_session(&session_id, &root)
        .await
        .expect("load session");
    assert_eq!(loaded.model, "test");
    assert_eq!(loaded.provider, "openrouter");
}

#[tokio::test]
async fn set_reasoning_effort_updates_the_cached_value() {
    let a = agent(model_with_reasoning(ReasoningEffort::Low));
    assert_eq!(a.reasoning_effort(), ReasoningEffort::Low);
    a.set_reasoning_effort(ReasoningEffort::High).await.unwrap();
    assert_eq!(a.reasoning_effort(), ReasoningEffort::High);
}

#[tokio::test]
async fn set_reasoning_effort_can_disable_reasoning() {
    let a = agent(model_with_reasoning(ReasoningEffort::Max));
    a.set_reasoning_effort(ReasoningEffort::None).await.unwrap();
    assert_eq!(a.reasoning_effort(), ReasoningEffort::None);
}

#[tokio::test]
async fn set_reasoning_effort_fails_while_a_run_is_streaming() {
    let a = agent(model_with_reasoning(ReasoningEffort::Low));
    let _guard = a.model.lock().await;
    let result = a.set_reasoning_effort(ReasoningEffort::High).await;
    assert!(result.is_err());
    // The cached value is untouched: the store happens after the lock.
    assert_eq!(a.reasoning_effort(), ReasoningEffort::Low);
}
