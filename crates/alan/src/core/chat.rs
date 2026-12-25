//! Chat feature state and agent stream coordination.

use super::action::ImageAttachment;

use agent::{Agent, AgentEvent, AgentMessage, AgentStream, SubagentReport, SubagentStatus};
use llm::{ReasoningEffort, StopReason, Usage};
use providers::{AuthError, ModelError};
use std::sync::Arc;

/// What the prompt is doing, and so what Enter does to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Activity {
    /// Streaming a response.
    Thinking,

    /// The agent has nothing left to do until one of this many subagents
    /// reports, or the user writes something.
    WaitingForSubagents(usize),

    /// A blocking, non-agent operation is in flight (for example
    /// `/summarize-new`); the string is the label shown in the status line.
    Loading(String),

    /// Waiting on a prompt.
    Idle,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Prompt(String),
    Response(String),
    Reasoning(String),
    Info(String),
    ToolCall {
        id: String,
        name: String,
        /// The model's one-line description of the call, if it wrote one.
        title: Option<String>,
        arguments: String,
        output: String,
        status: ToolStatus,
    },
    /// What a subagent told the main agent.
    SubagentReport(SubagentReport),
    Error(String),
}

const REFUSED_NOTICE: &str = "The model declined to answer, or a content filter stopped it.";

const CUT_OFF_NOTICE: &str =
    "The answer was cut off because the model reached a limit. Ask it to continue.";

/// What to tell the user when `response` ended a turn without being a whole
/// answer. A response with tool calls did not end the turn.
fn stop_notice(response: &llm::LlmResponse) -> Option<&'static str> {
    if response.tool_calls().next().is_some() {
        return None;
    }
    match response.stop_reason {
        StopReason::ContentFilter => Some(REFUSED_NOTICE),
        StopReason::Length => Some(CUT_OFF_NOTICE),
        StopReason::Stop | StopReason::ToolUse | StopReason::Error | StopReason::Aborted => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolStatus {
    Running,
    Completed,
    Failed(String),
}

pub struct ChatController {
    agent: Arc<Agent>,
    entries: Vec<Entry>,
    busy: bool,
    /// The run goes on, but only subagents are working.
    waiting: bool,
    /// Blocking operation label in flight, e.g. `Some("summarizing")` during
    /// `/summarize-new`. While set, input is blocked and the status line shows
    /// the label in place of the idle indicator.
    loading: Option<String>,
    revision: u64,
    usage: Usage,
    model_name: String,

    steering: Option<String>,

    /// Maximum context window from the model catalog. `None` means unknown.
    max_context: Option<u64>,
    /// Reasoning effort configured on the bound model. Sync cache mirroring
    /// `model_name`/`max_context`, so the status line reads it without going
    /// through the agent.
    reasoning_effort: ReasoningEffort,
}

impl ChatController {
    pub fn new(agent: Agent, name: String) -> Self {
        let reasoning_effort = agent.reasoning_effort();
        Self {
            agent: Arc::new(agent),
            entries: Vec::new(),
            busy: false,
            waiting: false,
            loading: None,
            steering: None,
            revision: 0,
            usage: Usage::default(),
            model_name: name,
            max_context: Some(0),
            reasoning_effort,
        }
    }

    pub fn agent(&self) -> Arc<Agent> {
        Arc::clone(&self.agent)
    }

    pub async fn restore_session_history(&mut self) {
        let messages = self.agent.messages().await;
        let usage = self.agent.usage().await;
        let info = self.agent.info().await;
        self.apply_restored(messages, usage, info.name, info.context_length);
    }

    /// Sync half of [`restore_session_history`]: rebuild the visible
    /// transcript and cached metadata from a snapshot already in hand. Used by
    /// the fork completion path, which cannot `await` inside an update closure.
    pub fn apply_restored(
        &mut self,
        messages: Vec<AgentMessage>,
        usage: Usage,
        model_name: String,
        max_context: Option<u64>,
    ) {
        self.model_name = model_name;
        self.usage = usage;
        self.max_context = max_context;
        self.reasoning_effort = self.agent.reasoning_effort();
        self.entries.clear();

        for message in messages {
            match message {
                agent::AgentMessage::User { text, .. } => self.entries.push(Entry::Prompt(
                    agent::strip_attached_context(&text).to_owned(),
                )),
                agent::AgentMessage::Assistant(response) => {
                    if let Some(reasoning) = response.reasoning.as_deref()
                        && !reasoning.is_empty()
                    {
                        self.entries.push(Entry::Reasoning(reasoning.to_owned()));
                    }
                    // Text first, as it was streamed: the model writes it
                    // before it calls tools.
                    let text = response.text();
                    if !text.is_empty() {
                        self.entries.push(Entry::Response(text));
                    }
                    for call in response.tool_calls() {
                        let (title, call) = agent::split_title(call);
                        self.entries.push(Entry::ToolCall {
                            id: call.id,
                            name: call.name,
                            title,
                            arguments: call.arguments,
                            output: String::new(),
                            status: ToolStatus::Completed,
                        });
                    }
                    if let Some(notice) = stop_notice(&response) {
                        self.entries.push(Entry::Error(notice.into()));
                    }
                }
                agent::AgentMessage::ToolResult {
                    tool_call_id,
                    content,
                    ..
                } => {
                    if let Some(Entry::ToolCall { output, .. }) = self
                        .entries
                        .iter_mut()
                        .rev()
                        .find(|entry| {
                            matches!(entry, Entry::ToolCall { id, .. } if id == &tool_call_id)
                        })
                    {
                        *output = agent::tail_lines(&content, agent::TOOL_OUTPUT_TAIL_LINES);
                    }
                }
                agent::AgentMessage::SubagentReport(report) => {
                    self.entries.push(Entry::SubagentReport(report));
                }
            }
        }
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn is_busy(&self) -> bool {
        self.busy
    }

    /// The subagents at work right now.
    pub fn running_subagents(&self) -> Vec<SubagentStatus> {
        self.agent.running_subagents()
    }

    /// What the prompt is doing while `subagents` of them are at work.
    pub fn activity(&self, subagents: usize) -> Activity {
        match &self.loading {
            _ if self.busy && self.waiting && subagents > 0 => {
                Activity::WaitingForSubagents(subagents)
            }
            _ if self.busy => Activity::Thinking,
            Some(label) => Activity::Loading(label.clone()),
            None => Activity::Idle,
        }
    }

    /// The blocking-operation label, if one is in flight.
    pub fn loading(&self) -> Option<&str> {
        self.loading.as_deref()
    }

    /// Set (or clear) the blocking-operation label. Bumps the revision only
    /// when the value actually changes, so `refresh` rebuilds exactly once.
    pub fn set_loading(&mut self, loading: Option<String>) {
        if self.loading == loading {
            return;
        }
        self.loading = loading;
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn mode(&self) -> agent::Mode {
        self.agent.mode()
    }

    pub fn usage(&self) -> Usage {
        self.usage.clone()
    }

    pub fn model_name(&self) -> String {
        self.model_name.clone()
    }

    pub fn max_context(&self) -> Option<u64> {
        self.max_context
    }

    pub fn set_max_context(&mut self, max_context: Option<u64>) {
        if self.max_context == max_context {
            return;
        }
        self.max_context = max_context;
        self.revision = self.revision.wrapping_add(1);
    }

    /// Reasoning effort configured on the bound model. Sync: reads the cached
    /// value, never the agent.
    pub fn reasoning_effort(&self) -> ReasoningEffort {
        self.reasoning_effort
    }

    /// Update the cached reasoning effort after a model switch. Bumps the
    /// revision only when the value actually changes, so `refresh` rebuilds
    /// the status snapshot exactly once.
    pub fn set_reasoning_effort(&mut self, reasoning_effort: ReasoningEffort) {
        if self.reasoning_effort == reasoning_effort {
            return;
        }
        self.reasoning_effort = reasoning_effort;
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn toggle_mode(&mut self) {
        let next = match self.agent.mode() {
            agent::Mode::Normal => agent::Mode::Plan,
            agent::Mode::Plan => agent::Mode::Review,
            agent::Mode::Review => agent::Mode::Normal,
        };
        self.agent.set_mode(next);
    }

    pub fn set_mode(&mut self, mode: agent::Mode) {
        self.agent.set_mode(mode);
    }

    pub fn push_info(&mut self, text: impl Into<String>) {
        self.entries.push(Entry::Info(text.into()));
        self.revision = self.revision.wrapping_add(1);
    }

    /// Clear the visible transcript and reset the displayed usage total.
    pub fn clear_transcript(&mut self) {
        self.entries.clear();
        self.usage = Usage::default();
        self.revision = self.revision.wrapping_add(1);
    }

    /// The pending steering message, if one is queued for the in-flight run.
    pub fn steering(&self) -> Option<&str> {
        self.steering.as_deref()
    }

    /// Queue `text` as a steering message while a run is in flight.
    pub fn steer(&mut self, text: String, skills: Vec<agent::Skill>) {
        if text.trim().is_empty() {
            return;
        }
        self.steering = Some(text.clone());
        self.agent.steer(text, skills);
    }

    /// Take the pending steering message, clearing the mirror and agent
    /// slot. Used by cancel (Esc) to discard a queued steer.
    pub fn take_steering(&mut self) -> Option<agent::PendingSteer> {
        self.steering = None;
        self.agent.take_pending_steer()
    }

    /// Push the prompt and start the agent run, returning the stream of
    /// display events for the caller to feed back via [`apply_event`](Self::apply_event).
    ///
    /// Returns `None` when the prompt is empty, the controller is busy, or the
    /// agent rejects the request (in which case an error entry replaces the
    /// placeholder prompt).
    pub fn submit(
        &mut self,
        text: String,
        images: Vec<ImageAttachment>,
        skills: Vec<agent::Skill>,
    ) -> Option<AgentStream> {
        let text = text.trim();
        if (text.is_empty() && images.is_empty()) || self.busy || self.loading.is_some() {
            return None;
        }

        self.steering = None;
        let _ = self.agent.take_pending_steer();

        self.entries.push(Entry::Prompt(text.to_owned()));
        self.revision = self.revision.wrapping_add(1);
        let image_urls: Vec<llm::ImageUrl> = images
            .into_iter()
            .map(|img| llm::ImageUrl {
                url: format!("data:{};base64,{}", img.mime_type, img.base64_data),
            })
            .collect();
        let builder = self
            .agent
            .prompt()
            .content(text.to_owned())
            .images(image_urls)
            .skills(skills)
            .stream(true);

        match self.agent.ask(builder) {
            Ok(stream) => {
                self.busy = true;
                self.waiting = false;
                Some(stream)
            }
            Err(error) => {
                // Replace the placeholder prompt with the failure so a
                // validation mismatch between crates can never panic.
                self.entries.pop();
                self.entries.push(Entry::Error(error.to_string()));
                self.revision = self.revision.wrapping_add(1);
                None
            }
        }
    }

    /// Apply one display event from the agent stream, mutating the transcript
    /// and status. `Finished` and error events clear the busy state.
    pub fn apply_event(&mut self, result: Result<AgentEvent, agent::AgentError>) {
        let mut changed = false;
        // The cost of a subagent can come in while the agent still waits.
        if !matches!(result, Ok(AgentEvent::Usage { .. })) {
            self.waiting = matches!(result, Ok(AgentEvent::WaitingForSubagents));
        }
        match result {
            Ok(event) => match event {
                AgentEvent::WaitingForSubagents => {}
                AgentEvent::SubagentReported(report) => {
                    self.entries.push(Entry::SubagentReport(report));
                    changed = true;
                }
                AgentEvent::TextDelta(text) => {
                    changed |= Self::append_delta(&mut self.entries, &text);
                }
                AgentEvent::ReasoningDelta(reasoning) => {
                    changed |= Self::append_reasoning(&mut self.entries, &reasoning);
                }
                AgentEvent::SteerConsumed { text } => {
                    self.entries.push(Entry::Prompt(text));
                    self.steering = None;
                    changed = true;
                }
                AgentEvent::ToolCallStarted {
                    id,
                    name,
                    title,
                    arguments,
                } => {
                    self.entries.push(Entry::ToolCall {
                        id,
                        name,
                        title,
                        arguments,
                        output: String::new(),
                        status: ToolStatus::Running,
                    });
                    changed = true;
                }
                AgentEvent::ToolCallFinished { id, output } => {
                    changed |= Self::update_tool_call(
                        &mut self.entries,
                        &id,
                        output,
                        ToolStatus::Completed,
                    );
                }
                AgentEvent::ToolCallFailed { id, error } => {
                    changed |= Self::update_tool_call(
                        &mut self.entries,
                        &id,
                        String::new(),
                        ToolStatus::Failed(error),
                    );
                }
                AgentEvent::Usage { usage } => {
                    self.usage = usage;
                    changed = true;
                }
                AgentEvent::Finished { usage, response } => {
                    match stop_notice(&response) {
                        Some(notice) => self.entries.push(Entry::Error(notice.into())),
                        None => {
                            Self::ensure_response_entry(&mut self.entries);
                        }
                    }
                    self.usage = usage;
                    self.busy = false;
                    changed = true;
                }
            },
            Err(error) => {
                self.busy = false;
                // An aborted run (the stream was dropped) carries no message.
                if matches!(error, agent::AgentError::Aborted) {
                    Self::fail_running_tool_calls(&mut self.entries, "cancelled");
                    changed = true;
                } else {
                    let message = match error {
                        agent::AgentError::Model(ModelError::Auth(AuthError::Missing)) => {
                            "Please login to use the model".to_string()
                        }
                        _ => error.to_string(),
                    };

                    Self::fail_running_tool_calls(&mut self.entries, &message);
                    self.entries.push(Entry::Error(message));
                    changed = true;
                }
            }
        }

        if changed {
            self.revision = self.revision.wrapping_add(1);
        }
    }

    /// Clear the busy state without recording an error. Used when the run was
    /// intentionally cancelled (the stream subscription was dropped). No-op
    /// once `Finished`/error has already been applied.
    pub fn finish_stream(&mut self) {
        if self.busy {
            self.busy = false;
            Self::fail_running_tool_calls(&mut self.entries, "cancelled");
            self.revision = self.revision.wrapping_add(1);
        }
    }

    fn fail_running_tool_calls(entries: &mut [Entry], reason: &str) {
        for entry in entries {
            if let Entry::ToolCall { status, .. } = entry
                && *status == ToolStatus::Running
            {
                *status = ToolStatus::Failed(reason.to_owned());
            }
        }
    }

    /// Handle the event stream closing. If the run is still busy, the task
    /// ended without a terminal event (e.g. it panicked); record a disconnect
    /// error. A completed or errored run has already cleared `busy`.
    pub fn disconnect_stream(&mut self) {
        if self.busy {
            self.busy = false;
            let message = "agent stream disconnected";
            Self::fail_running_tool_calls(&mut self.entries, message);
            self.entries.push(Entry::Error(message.into()));
            self.revision = self.revision.wrapping_add(1);
        }
    }

    /// Apply a completed model switch: refresh the cached model name and
    /// record the change in the transcript.
    pub fn apply_model_switch(&mut self, model_name: String) {
        self.model_name = model_name.clone();
        self.entries
            .push(Entry::Info(format!("Switched to {model_name}")));
        self.revision = self.revision.wrapping_add(1);
    }

    /// Record a failed switch attempt in the transcript.
    pub fn apply_model_switch_failed(&mut self, error: String) {
        self.entries
            .push(Entry::Error(format!("Model switch failed: {error}")));
        self.revision = self.revision.wrapping_add(1);
    }

    fn append_delta(entries: &mut Vec<Entry>, delta: &str) -> bool {
        if delta.is_empty() {
            return false;
        }

        match entries.last_mut() {
            Some(Entry::Response(text)) => text.push_str(delta),
            _ => entries.push(Entry::Response(delta.to_owned())),
        }
        true
    }

    fn append_reasoning(entries: &mut Vec<Entry>, delta: &str) -> bool {
        if delta.is_empty() {
            return false;
        }

        match entries.last_mut() {
            Some(Entry::Reasoning(text)) => text.push_str(delta),
            _ => entries.push(Entry::Reasoning(delta.to_owned())),
        }
        true
    }

    fn ensure_response_entry(entries: &mut Vec<Entry>) -> bool {
        if matches!(entries.last(), Some(Entry::Response(_))) {
            return false;
        }
        entries.push(Entry::Response(String::new()));
        true
    }

    fn update_tool_call(
        entries: &mut [Entry],
        id: &str,
        output: String,
        status: ToolStatus,
    ) -> bool {
        let Some(entry) = entries
            .iter_mut()
            .rev()
            .find(|entry| matches!(entry, Entry::ToolCall { id: entry_id, .. } if entry_id == id))
        else {
            return false;
        };

        if let Entry::ToolCall {
            output: entry_output,
            status: entry_status,
            ..
        } = entry
        {
            *entry_output = output;
            *entry_status = status;
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use providers::{Model, ProviderId};

    fn test_model() -> Model {
        let provider = providers::OpenRouterProvider::builder("key")
            .with_models([providers::ModelInfo {
                provider: ProviderId::new("openrouter"),
                id: "test".into(),
                name: "Test".into(),
                pricing: None,
                context_length: None,
                reasoning: None,
            }])
            .with_api(std::sync::Arc::new(FakeApi))
            .build()
            .unwrap();
        providers::bind_model(&provider, "test", providers::ModelOptions::default()).unwrap()
    }

    struct FakeApi;

    #[async_trait::async_trait]
    impl llm::LlmApi for FakeApi {
        async fn stream(
            &self,
            _request: llm::LlmRequest<'_>,
        ) -> Result<llm::LlmStream, llm::LlmError> {
            Ok(Box::pin(futures_util::stream::iter([
                Ok(llm::LlmEvent::TextDelta {
                    text: "test".to_string(),
                }),
                Ok(llm::LlmEvent::Done {
                    stop_reason: llm::StopReason::Stop,
                    usage: None,
                    model: None,
                }),
            ])))
        }
    }

    fn make_controller(name: &str) -> ChatController {
        let agent = Agent::builder(test_model()).build().unwrap();
        ChatController::new(agent, name.to_string())
    }

    /// Restoring a stored session must look like the live transcript:
    /// machine-appended blocks are cut from prompts and tool output is
    /// clipped to the same tail the live `ToolCallFinished` event carries.
    #[test]
    fn apply_restored_strips_attached_blocks_and_tails_tool_output() {
        use agent::{attach_context_tag, format_inline_skills};

        // Skills ride inside the context block, as `attach_context` builds it.
        let skills = format_inline_skills(&[agent::Skill {
            name: "deploy".into(),
            description: "d".into(),
            instructions: "i".into(),
            directory: None,
        }])
        .unwrap();
        let body = format!("{skills}\n\n/tmp/project\n\nPlan mode is on");
        let context = attach_context_tag(&body).unwrap();
        let stored_prompt = format!("ship it #deploy\n\n{context}");

        let mut full_output = Vec::new();
        for n in 1..=9 {
            full_output.push(format!("l{n}"));
        }
        let full_output = full_output.join("\n");

        let mut controller = make_controller("m");
        controller.apply_restored(
            vec![
                agent::AgentMessage::user(stored_prompt.clone()),
                agent::AgentMessage::Assistant(llm::LlmResponse::from_message(
                    llm::Message::assistant_with_tool_calls_and_reasoning(
                        None,
                        vec![llm::ToolCall {
                            id: "call-1".into(),
                            name: "long".into(),
                            arguments: "{}".into(),
                            signature: None,
                        }],
                        None,
                        Vec::new(),
                    ),
                )),
                agent::AgentMessage::tool_result_with_parts("call-1", &full_output, Vec::new()),
            ],
            Default::default(),
            "m".to_string(),
            Some(1),
        );

        let entries = controller.entries().to_vec();
        assert_eq!(entries.len(), 2, "one prompt entry, one tool entry");
        match &entries[0] {
            Entry::Prompt(text) => {
                assert_eq!(text, "ship it #deploy", "blocks must be stripped");
                assert!(!text.contains("<attached_"));
            }
            other => panic!("expected prompt entry, got {other:?}"),
        }
        match &entries[1] {
            Entry::ToolCall { output, status, .. } => {
                assert_eq!(
                    output, "l5\nl6\nl7\nl8\nl9",
                    "restored output must match the live event's tail, got {output:?}"
                );
                assert!(matches!(status, ToolStatus::Completed));
            }
            other => panic!("expected tool entry, got {other:?}"),
        }
    }

    #[test]
    fn cancelling_stream_marks_running_tool_calls_failed() {
        let mut controller = make_controller("m");
        controller.busy = true;
        controller.apply_event(Ok(tool_started("call-1", None)));

        controller.finish_stream();

        assert!(!controller.is_busy());
        assert!(matches!(
            controller.entries().last(),
            Some(Entry::ToolCall {
                status: ToolStatus::Failed(error),
                ..
            }) if error == "cancelled"
        ));
    }

    fn tool_started(id: &str, title: Option<&str>) -> AgentEvent {
        AgentEvent::ToolCallStarted {
            id: id.into(),
            name: "bash".into(),
            title: title.map(str::to_owned),
            arguments: r#"{"command":"ls"}"#.into(),
        }
    }

    #[test]
    fn a_started_call_keeps_the_title_the_model_gave_it() {
        let mut controller = make_controller("m");
        controller.apply_event(Ok(tool_started("call-1", Some("listing files"))));

        assert!(matches!(
            controller.entries().last(),
            Some(Entry::ToolCall { title: Some(title), .. }) if title == "listing files"
        ));
    }

    /// Some servers number calls per message, so ids repeat across rounds.
    #[test]
    fn a_result_settles_the_latest_call_with_its_id() {
        let mut controller = make_controller("m");
        for output in ["first", "second"] {
            controller.apply_event(Ok(tool_started("call_0", None)));
            controller.apply_event(Ok(AgentEvent::ToolCallFinished {
                id: "call_0".into(),
                output: output.into(),
            }));
        }

        let outputs: Vec<_> = controller
            .entries()
            .iter()
            .map(|entry| match entry {
                Entry::ToolCall { output, status, .. } => (output.as_str(), status.clone()),
                other => panic!("expected a tool call, got {other:?}"),
            })
            .collect();
        assert_eq!(
            outputs,
            [
                ("first", ToolStatus::Completed),
                ("second", ToolStatus::Completed)
            ]
        );
    }

    /// A call left running after its run ended would show a spinner forever.
    #[test]
    fn a_failed_or_dropped_run_leaves_no_call_running() {
        let settled = |controller: &ChatController| {
            controller.entries().iter().all(|entry| {
                !matches!(
                    entry,
                    Entry::ToolCall {
                        status: ToolStatus::Running,
                        ..
                    }
                )
            })
        };

        let mut failed = make_controller("m");
        failed.busy = true;
        failed.apply_event(Ok(tool_started("call-1", None)));
        failed.apply_event(Err(agent::AgentError::MaxToolRounds));
        assert!(settled(&failed), "{:?}", failed.entries());

        let mut dropped = make_controller("m");
        dropped.busy = true;
        dropped.apply_event(Ok(tool_started("call-1", None)));
        dropped.disconnect_stream();
        assert!(settled(&dropped), "{:?}", dropped.entries());
    }

    /// Restoring must rebuild what the live run showed: the model writes its
    /// text before it calls tools, and titles live in the saved arguments.
    #[test]
    fn a_restored_turn_reads_like_the_live_one() {
        let mut message = llm::Message::assistant_with_tool_calls_and_reasoning(
            Some("Let me look.".into()),
            vec![llm::ToolCall {
                id: "call-1".into(),
                name: "bash".into(),
                arguments: r#"{"call_title":"listing files","command":"ls"}"#.into(),
                signature: None,
            }],
            None,
            Vec::new(),
        );
        message.reasoning = Some("hmm".into());

        let mut restored = make_controller("m");
        restored.apply_restored(
            vec![agent::AgentMessage::Assistant(
                llm::LlmResponse::from_message(message),
            )],
            Default::default(),
            "m".into(),
            None,
        );

        let mut live = make_controller("m");
        live.apply_event(Ok(AgentEvent::ReasoningDelta("hmm".into())));
        live.apply_event(Ok(AgentEvent::TextDelta("Let me look.".into())));
        live.apply_event(Ok(tool_started("call-1", Some("listing files"))));
        live.apply_event(Ok(AgentEvent::ToolCallFinished {
            id: "call-1".into(),
            output: String::new(),
        }));

        assert_eq!(restored.entries(), live.entries());
    }

    fn report(text: &str) -> SubagentReport {
        SubagentReport {
            name: "scout".into(),
            outcome: agent::SubagentOutcome::Finished,
            text: text.into(),
        }
    }

    #[test]
    fn the_agent_waits_until_a_report_or_a_message_arrives() {
        let steered = AgentEvent::SteerConsumed { text: "hi".into() };
        for wakes in [AgentEvent::SubagentReported(report("done")), steered] {
            let mut controller = make_controller("m");
            controller.busy = true;
            assert_eq!(controller.activity(2), Activity::Thinking);

            controller.apply_event(Ok(AgentEvent::WaitingForSubagents));
            assert_eq!(controller.activity(2), Activity::WaitingForSubagents(2));
            let usage = Usage::default();
            controller.apply_event(Ok(AgentEvent::Usage { usage }));
            assert_eq!(controller.activity(1), Activity::WaitingForSubagents(1));

            controller.apply_event(Ok(wakes));
            assert_eq!(controller.activity(1), Activity::Thinking);
        }
    }

    #[test]
    fn a_stopped_run_does_not_wait_any_more() {
        let mut controller = make_controller("m");
        controller.busy = true;
        controller.apply_event(Ok(AgentEvent::WaitingForSubagents));

        controller.finish_stream();

        assert_eq!(controller.activity(1), Activity::Idle);
    }

    #[test]
    fn a_restored_report_reads_like_the_live_one() {
        let mut live = make_controller("m");
        live.apply_event(Ok(AgentEvent::SubagentReported(report("done"))));

        let mut restored = make_controller("m");
        restored.apply_restored(
            vec![AgentMessage::SubagentReport(report("done"))],
            Usage::default(),
            "m".into(),
            None,
        );

        assert_eq!(live.entries(), [Entry::SubagentReport(report("done"))]);
        assert_eq!(restored.entries(), live.entries());
    }

    #[test]
    fn apply_model_switch_updates_name_and_logs() {
        let mut controller = make_controller("old-model");
        controller.entries.push(Entry::Prompt("test".to_string()));
        controller.apply_model_switch("new-model".to_string());
        assert_eq!(controller.model_name(), "new-model");
        assert_eq!(
            controller.entries().last(),
            Some(&Entry::Info("Switched to new-model".to_string()))
        );
        // revision incremented by the prompt entry
        assert_eq!(controller.revision(), 1);
    }

    #[test]
    fn steer_queues_without_entry() {
        let mut controller = make_controller("m");
        controller.busy = true;
        let len_before = controller.entries().len();
        controller.steer("go faster".into(), Vec::new());

        // steer() sets the mirror (band shows) and agent slot, but does
        // NOT push an entry — the tool loop emits SteerConsumed for that.
        assert_eq!(controller.steering(), Some("go faster"));
        assert_eq!(controller.entries().len(), len_before);
        assert_eq!(
            controller
                .agent()
                .take_pending_steer()
                .map(|steer| steer.text),
            Some("go faster".into())
        );
    }

    #[test]
    fn steer_consumed_emits_entry_and_clears_mirror() {
        let mut controller = make_controller("m");
        controller.busy = true;
        controller.steer("go faster".into(), Vec::new());
        assert!(controller.entries().is_empty());
        assert_eq!(controller.steering(), Some("go faster"));

        // Simulate the tool loop picking up the steer.
        controller.apply_event(Ok(AgentEvent::SteerConsumed {
            text: "go faster".into(),
        }));
        assert_eq!(
            controller.entries().last(),
            Some(&Entry::Prompt("go faster".to_string()))
        );
        // Mirror cleared — band disappears.
        assert_eq!(controller.steering(), None);
    }

    #[test]
    fn take_steering_drains_mirror_and_slot() {
        let mut controller = make_controller("m");
        controller.busy = true;
        controller.steer("pending".into(), Vec::new());
        assert_eq!(controller.steering(), Some("pending"));

        let taken = controller.take_steering().expect("the steer is pending");
        assert_eq!(taken.text, "pending");
        assert_eq!(controller.steering(), None);
        assert!(controller.agent().take_pending_steer().is_none());

        // Nothing pending: no revision bump, no agent slot churn.
        let revision = controller.revision();
        assert!(controller.take_steering().is_none());
        assert_eq!(controller.revision(), revision);
    }

    fn stopped_response(text: &str, stop_reason: llm::StopReason) -> llm::LlmResponse {
        llm::LlmResponse {
            stop_reason,
            ..llm::LlmResponse::from_message(llm::Message::assistant_with_reasoning(
                Some(text.into()),
                None,
                Vec::new(),
            ))
        }
    }

    /// A refused or cut off answer must not look finished, neither live nor
    /// in a resumed session.
    #[tokio::test]
    async fn an_answer_that_was_refused_or_cut_off_says_so() {
        for (text, stop_reason, notice) in [
            (
                "I can't help.",
                llm::StopReason::ContentFilter,
                REFUSED_NOTICE,
            ),
            ("", llm::StopReason::ContentFilter, REFUSED_NOTICE),
            ("Half an ans", llm::StopReason::Length, CUT_OFF_NOTICE),
        ] {
            let mut expected = vec![Entry::Prompt("hi".into())];
            if !text.is_empty() {
                expected.push(Entry::Response(text.into()));
            }
            expected.push(Entry::Error(notice.into()));
            let response = stopped_response(text, stop_reason);

            let mut live = make_controller("m");
            let _stream = live.submit("hi".into(), Vec::new(), Vec::new()).unwrap();
            live.apply_event(Ok(AgentEvent::TextDelta(text.into())));
            live.apply_event(Ok(AgentEvent::Finished {
                usage: Usage::default(),
                response: Box::new(response.clone()),
            }));
            assert_eq!(live.entries(), expected);
            assert!(!live.is_busy());

            let mut resumed = make_controller("m");
            resumed.apply_restored(
                vec![AgentMessage::user("hi"), AgentMessage::Assistant(response)],
                Usage::default(),
                "m".into(),
                None,
            );
            assert_eq!(resumed.entries(), expected);
        }
    }

    #[tokio::test]
    async fn a_finished_answer_has_no_notice() {
        let mut controller = make_controller("m");
        controller.apply_event(Ok(AgentEvent::Finished {
            usage: Usage::default(),
            response: Box::new(stopped_response("Done.", llm::StopReason::Stop)),
        }));
        assert!(
            !controller
                .entries()
                .iter()
                .any(|entry| matches!(entry, Entry::Error(_)))
        );
    }

    #[tokio::test]
    async fn steering_autosubmits_when_unconsumed_and_is_discarded_otherwise() {
        // Unconsumed at run end -> take_steering returns it for auto-submit.
        let mut controller = make_controller("m");
        let first = controller
            .submit("initial".into(), Vec::new(), Vec::new())
            .unwrap();
        assert!(controller.is_busy());
        controller.steer("steer text".into(), Vec::new());
        controller.apply_event(Ok(AgentEvent::Finished {
            usage: Default::default(),
            response: Box::new(llm::LlmResponse::from_message(llm::Message {
                role: llm::Role::Assistant,
                content: Some(String::new()),
                content_parts: None,
                tool_calls: None,
                tool_call_id: None,
                reasoning: None,
                reasoning_details: None,
                output_items: None,
            })),
        }));
        let steer = controller.take_steering().expect("the steer is pending");
        assert_eq!(steer.text, "steer text");
        let second = controller.submit(steer.text, Vec::new(), steer.skills);
        assert!(second.is_some());
        assert!(controller.is_busy());
        drop(second);
        drop(first);

        // Consumed by the tool loop -> dropped at run end (no duplicate).
        let mut controller = make_controller("m");
        let first = controller
            .submit("initial".into(), Vec::new(), Vec::new())
            .unwrap();
        controller.steer("steer text".into(), Vec::new());
        let _ = controller.agent().take_pending_steer();
        controller.apply_event(Ok(AgentEvent::SteerConsumed {
            text: "steer text".into(),
        }));
        controller.apply_event(Ok(AgentEvent::Finished {
            usage: Default::default(),
            response: Box::new(llm::LlmResponse::from_message(llm::Message {
                role: llm::Role::Assistant,
                content: Some(String::new()),
                content_parts: None,
                tool_calls: None,
                tool_call_id: None,
                reasoning: None,
                reasoning_details: None,
                output_items: None,
            })),
        }));
        assert!(controller.take_steering().is_none());
        drop(first);

        // submit() while a stale steer is queued discards it.
        let mut controller = make_controller("m");
        controller.busy = true;
        controller.steer("stale".into(), Vec::new());
        controller.busy = false;
        let stream = controller.submit("fresh".into(), Vec::new(), Vec::new());
        assert!(stream.is_some());
        assert!(controller.agent().take_pending_steer().is_none());
        drop(stream);
    }

    /// `/fork-command` end to end at the controller boundary: forking after a
    /// turn must leave the session untouched and put the exact
    /// `ALAN_SESSION=<new id> alan` resume command into the transcript.
    #[tokio::test]
    async fn fork_command_prints_resume_command_and_keeps_session() {
        use agent::SessionManager;

        let root = std::env::temp_dir().join(format!("alan-fork-cmd-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let manager = std::sync::Arc::new(SessionManager::new(&root));
        let agent = Agent::builder(test_model())
            .session_manager(manager)
            .build()
            .unwrap();
        let mut controller = ChatController::new(agent, "Test".to_string());

        // One real (fake-API) turn so a session exists to fork.
        let agent = controller.agent();
        agent
            .ask(agent.prompt().content("hello"))
            .unwrap()
            .into_response()
            .await
            .unwrap();
        let before = agent.session_id().await.unwrap();
        let before_messages = agent.messages().await;
        assert_eq!(before_messages.len(), 2);

        let forked = agent.fork_session_new().await.unwrap();
        assert_ne!(forked.id, before);

        // Same shape as the `request_fork_command` handler prints.
        controller.push_info(format!(
            "Forked the whole session into a new file. Open it in a new terminal:\n\nALAN_SESSION={id} alan",
            id = forked.id
        ));
        match controller.entries().last().expect("info entry") {
            Entry::Info(text) => {
                assert!(text.ends_with(&format!("ALAN_SESSION={} alan", forked.id)));
            }
            other => panic!("expected info entry, got {other:?}"),
        }

        // The controller's session must not have switched.
        assert_eq!(agent.session_id().await.as_deref(), Some(before.as_str()));
        assert_eq!(agent.messages().await, before_messages);
    }
}
