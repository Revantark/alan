mod builder;
mod event;
mod mode;
mod permissions;
mod persistence;
mod prompt;
mod prompt_builder;
mod tool_loop;

#[cfg(test)]
mod tests;

pub use permissions::{
    AllowAllPermissionManager, Permission, ToolAuthorization, ToolPermissionManager,
};

use crate::context::AgentContext;
use crate::session::{Session, SessionManager};
use crate::subagent::Subagents;
use crate::{AgentError, AgentMessage, Skill, SubagentStatus};
use llm::{ReasoningEffort, Usage};
use providers::{Model, ModelInfo, ModelOptions};
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU8, Ordering},
};
use tokio::sync::{Mutex, watch};

pub use builder::AgentBuilder;
pub use event::{AgentEvent, AgentStream};
pub use mode::Mode;
pub use prompt_builder::PromptBuilder;

pub(crate) const AGENT_EVENT_CAPACITY: usize = 128;

/// Mapping between [`ReasoningEffort`] and the `u8` stored in
/// [`Agent::reasoning`]. Mirrors [`Mode::as_u8`]/[`Mode::from_u8`] in
/// `mode.rs`: 0 means `None`, otherwise the variant index + 1.
pub(super) fn reasoning_to_u8(effort: ReasoningEffort) -> u8 {
    match effort {
        ReasoningEffort::None => 0,
        ReasoningEffort::Minimal => 1,
        ReasoningEffort::Low => 2,
        ReasoningEffort::Medium => 3,
        ReasoningEffort::High => 4,
        ReasoningEffort::XHigh => 5,
        ReasoningEffort::Max => 6,
    }
}

fn reasoning_from_u8(value: u8) -> ReasoningEffort {
    match value {
        1 => ReasoningEffort::Minimal,
        2 => ReasoningEffort::Low,
        3 => ReasoningEffort::Medium,
        4 => ReasoningEffort::High,
        5 => ReasoningEffort::XHigh,
        6 => ReasoningEffort::Max,
        _ => ReasoningEffort::None,
    }
}

/// Build a [`SessionError`] for the "no session" case, since `SessionError`
/// has no dedicated variant for it.
fn no_session_error(reason: &str) -> AgentError {
    AgentError::Session(crate::session::SessionError::MalformedRecord {
        path: PathBuf::from("<agent>"),
        reason: reason.to_owned(),
    })
}

#[derive(Debug, Clone)]
pub struct PendingSteer {
    pub text: String,
    pub skills: Vec<Skill>,
}

/// What makes an agent a subagent.
pub(crate) struct SubagentIdentity {
    pub name: String,
    pub main_session: String,
}

pub struct Agent {
    pub(super) model: Mutex<Model>,
    pub(super) context: Mutex<AgentContext>,
    pub(super) mode: AtomicU8,
    pub(super) review_intro_pending: AtomicBool,
    pub(super) plan_intro_pending: AtomicBool,
    pub(super) max_tool_rounds: usize,
    /// Stable identifier used for LLM prompt caching.
    /// When no session manager is configured this is a random UUID;
    /// once a session is created it matches `active_session.id`.
    pub(super) session_id: Mutex<String>,
    pub(super) session_manager: Option<Arc<SessionManager>>,
    pub(super) active_session: Mutex<Option<Session>>,
    /// Working directory reported in the conversation's first message.
    pub(super) working_directory: Option<PathBuf>,
    pub(super) model_info: Mutex<ModelInfo>,
    /// Watched, so that a run waiting for subagents notices a new message.
    steering: watch::Sender<Option<PendingSteer>>,
    /// Reasoning effort configured on the bound model, cached as an atomic so
    /// the status line can read it synchronously from the UI thread without
    /// contending with the model mutex. 0 means `None`; otherwise the variant
    /// index + 1 (see [`reasoning_to_u8`]). Updated in `set_model` and at
    /// construction time.
    reasoning: AtomicU8,
    /// ToolCall Permission manager for the current agent
    pm: Arc<dyn ToolPermissionManager>,
    /// The subagents of this agent, if it may start any.
    pub(super) subagents: Option<Arc<Subagents>>,
    /// Set when this agent is a subagent itself.
    pub(super) identity: Option<SubagentIdentity>,
}

impl Agent {
    pub fn builder(model: Model) -> AgentBuilder {
        AgentBuilder {
            model,
            system_prompt: None,
            tools: Vec::new(),
            model_tools: Vec::new(),
            max_tool_rounds: 200,
            session_manager: None,
            resumed_session: None,
            working_directory: None,
            permissions: None,
            subagents: None,
            identity: None,
        }
    }

    /// Start building a prompt request.
    ///
    /// Returns a [`PromptBuilder`] that can be configured with chained
    /// setter calls, then passed to [`ask`](Self::ask) to execute.
    pub fn prompt(&self) -> PromptBuilder {
        PromptBuilder::new()
    }

    /// Execute a prompt request and return an [`AgentStream`] for
    /// receiving events.
    ///
    /// The agent runs the full prompt lifecycle (including tool-call
    /// rounds) in a background task. Events are streamed through the
    /// returned channel.
    ///
    /// Use [`AgentStream::into_response`] to drain the stream and
    /// extract the final [`LlmResponse`](llm::LlmResponse).
    pub fn ask(self: &Arc<Self>, builder: PromptBuilder) -> Result<AgentStream, AgentError> {
        let content = builder.content.ok_or_else(|| {
            AgentError::Model(providers::ModelError::Llm(llm::LlmError::Configuration(
                "empty prompt".into(),
            )))
        })?;
        prompt::validate_prompt(&content, &builder.images)?;
        Ok(prompt::spawn_prompt_task(
            self,
            content,
            builder.images,
            builder.skills,
            builder.stream,
        ))
    }

    /// Queue `text` as a steering message for the in-flight run.
    pub fn steer(&self, text: String, skills: Vec<Skill>) {
        if text.trim().is_empty() {
            return;
        }
        self.steering
            .send_replace(Some(PendingSteer { text, skills }));
    }

    /// Take the pending steering message, if any.
    pub fn take_pending_steer(&self) -> Option<PendingSteer> {
        self.steering.send_replace(None)
    }

    /// Resolves once a steering message is waiting to be taken.
    pub(super) async fn steered(&self) {
        // Only fails once the sender is gone, and `self` holds it.
        let _ = self.steering.subscribe().wait_for(Option::is_some).await;
    }

    /// The subagents at work right now. Sync, so a frontend can call it while
    /// drawing.
    pub fn running_subagents(&self) -> Vec<SubagentStatus> {
        self.subagents
            .as_ref()
            .map_or_else(Vec::new, |subagents| subagents.running())
    }

    /// Subagents belong to the conversation they were started in.
    async fn forget_subagents(&self) {
        if let Some(subagents) = &self.subagents {
            subagents.clear().await;
        }
    }

    /// Reset to a brand-new, empty session in place.
    pub async fn reset_session(&self) -> Result<(), AgentError> {
        let model = self.model.lock().await;
        self.clear_conversation().await;
        persistence::ensure_session(self, &model, None).await
    }

    /// Produce a summary of the current conversation, optionally focused.
    ///
    /// Runs one tool-less round over the context as-is plus a summarization
    /// instruction; the caller decides whether to persist the result.
    pub async fn summarize(&self, focus: Option<&str>) -> Result<String, AgentError> {
        let model = self.model.lock().await;
        let context = self.context.lock().await;
        prompt::summarize(&model, &context, &prompt::summary_instruction(focus)).await
    }

    /// Reset to a fresh session seeded with `seed` messages.
    ///
    /// Captures the current session id first and records it as the `parent` of
    /// the new session, so a summarized session stays traceable to its origin.
    /// Then clears state, creates the new session file, and appends the seed
    /// (persisted to the new session file).
    pub async fn reset_session_with(&self, seed: Vec<AgentMessage>) -> Result<(), AgentError> {
        // Capture before `clear_conversation` overwrites the id.
        let parent = self.session_id.lock().await.clone();
        let model = self.model.lock().await;
        self.clear_conversation().await;
        persistence::ensure_session(self, &model, Some(parent)).await?;
        if seed.is_empty() {
            return Ok(());
        }
        let mut context = self.context.lock().await;
        for message in seed {
            persistence::append_context_message(self, &mut context, message).await?;
        }
        Ok(())
    }

    /// Fresh id, no active session, empty conversation and usage.
    async fn clear_conversation(&self) {
        self.forget_subagents().await;
        *self.session_id.lock().await = uuid::Uuid::new_v4().to_string();
        *self.active_session.lock().await = None;
        let mut context = self.context.lock().await;
        context.messages.clear();
        context.usage = llm::Usage::default();
    }

    pub async fn session_id(&self) -> Option<String> {
        self.active_session
            .lock()
            .await
            .as_ref()
            .map(|session| session.id.clone())
    }

    /// Fork the active session at a message index: create a new session file
    /// whose messages are `active.messages[..up_to]`, swap the agent's
    /// in-memory conversation and session identity to that fork, and return
    /// the new session. `parent` is set to the source session's id.
    pub async fn fork_session(&self, up_to: usize) -> Result<Session, AgentError> {
        let manager = self
            .session_manager
            .as_ref()
            .ok_or_else(|| no_session_error("no session manager configured"))?;
        let source = self.active_session.lock().await.clone();
        let Some(source) = source else {
            return Err(no_session_error("no active session to fork"));
        };

        let messages = self.context.lock().await.messages.clone();
        let forked = manager.fork(&source, &messages, up_to).await?;

        // Swap the agent's identity and in-memory conversation to the fork.
        self.forget_subagents().await;
        *self.session_id.lock().await = forked.id.clone();
        let mut context = self.context.lock().await;
        context.messages = messages[..up_to].to_vec();
        context.usage = Usage::default();
        drop(context);
        *self.active_session.lock().await = Some(forked.clone());

        Ok(forked)
    }

    /// Persist a copy of the entire active conversation to a new session
    /// file without switching the agent to it.
    pub async fn fork_session_new(&self) -> Result<Session, AgentError> {
        let manager = self
            .session_manager
            .as_ref()
            .ok_or_else(|| no_session_error("no session manager configured"))?;
        let source = self.active_session.lock().await.clone();
        let Some(source) = source else {
            return Err(no_session_error("no active session to fork"));
        };

        let context = self.context.lock().await;
        let (messages, usage) = (context.messages.clone(), context.usage.clone());
        drop(context);
        let forked = manager.fork(&source, &messages, messages.len()).await?;
        manager
            .append_usage(&forked.id, &forked.pwd, &usage)
            .await?;

        let mut forked = forked;
        forked.usage = usage;

        Ok(forked)
    }

    pub fn set_mode(&self, mode: Mode) {
        self.mode.store(mode.as_u8(), Ordering::Release);
        self.review_intro_pending
            .store(mode == Mode::Review, std::sync::atomic::Ordering::Release);
        self.plan_intro_pending
            .store(mode == Mode::Plan, std::sync::atomic::Ordering::Release);
    }

    pub fn mode(&self) -> Mode {
        Mode::from_u8(self.mode.load(Ordering::Acquire))
    }

    /// Take the pending review-guidelines flag. Returns true only for the
    /// first prompt after review mode was entered.
    pub(super) fn take_review_intro(&self) -> bool {
        self.review_intro_pending
            .swap(false, std::sync::atomic::Ordering::AcqRel)
    }

    /// Take the pending plan-intro flag. Returns true only for the first
    /// prompt after plan mode was entered, so the full plan instruction is
    /// sent once and later messages get only a short reminder.
    pub(super) fn take_plan_intro(&self) -> bool {
        self.plan_intro_pending
            .swap(false, std::sync::atomic::Ordering::AcqRel)
    }

    pub async fn messages(&self) -> Vec<AgentMessage> {
        self.context.lock().await.messages.clone()
    }

    pub async fn model_options(&self) -> ModelOptions {
        let model = self.model.lock().await.clone();
        ModelOptions::from(&model)
    }

    pub async fn usage(&self) -> Usage {
        self.context.lock().await.usage.clone()
    }

    pub async fn context_tokens(&self) -> u64 {
        let u = self.context.lock().await.usage.clone();
        u.input_tokens + u.output_tokens
    }

    pub async fn info(&self) -> ModelInfo {
        self.model_info.lock().await.clone()
    }

    /// Reasoning effort configured on the bound model.
    ///
    /// Sync: reads an atomic cache rather than the model mutex, so it is safe
    /// to call from the UI thread while a run is streaming.
    pub fn reasoning_effort(&self) -> ReasoningEffort {
        let v = self.reasoning.load(Ordering::Acquire);
        if v == 0 {
            ReasoningEffort::None
        } else {
            reasoning_from_u8(v)
        }
    }

    /// Replace the bound model, optionally replacing its model-scoped tools at
    /// the same time. Pass `Some(tools)` on a model switch so runs cannot use
    /// stale executors; pass `None` to keep the current tools. The next prompt
    /// uses the new model and the reported model info is updated to match.
    pub async fn set_model(
        &self,
        model: Model,
        tools: Option<Vec<crate::AgentTool>>,
    ) -> Result<(), AgentError> {
        let mut current = self.model.try_lock().map_err(|_| {
            AgentError::Model(providers::ModelError::Llm(llm::LlmError::Configuration(
                "agent is busy: cannot switch models mid-run".into(),
            )))
        })?;
        let info = model.info().clone();
        let reasoning = model.reasoning_effort();
        if let Some(tools) = tools {
            self.context.lock().await.replace_model_tools(tools);
        }
        *current = model;
        *self.model_info.lock().await = info.clone();
        self.reasoning
            .store(reasoning_to_u8(reasoning), Ordering::Release);

        let mut active = self.active_session.lock().await;
        if let (Some(manager), Some(session)) = (&self.session_manager, &mut *active) {
            session.set_model(&info.provider.0, &info.id, reasoning);
            manager.update_header_model(session).await?;
        }
        Ok(())
    }

    /// Rename the active session. Only the in-memory copy changes;
    /// persisting is the caller's job (see [`SessionManager::rename_session`]).
    pub async fn rename_session(&self, name: &str) -> Result<(), AgentError> {
        let mut active = self.active_session.lock().await;
        if let (Some(manager), Some(session)) = (&self.session_manager, &mut *active) {
            session.set_name(name.to_owned());
            manager.rename_session(session).await?;
        }
        Ok(())
    }

    /// Update the reasoning effort on the bound model. The change takes
    /// effect on the next prompt; in-flight runs already hold the model and
    /// are unaffected. Fails only if another prompt currently holds the model
    /// lock (i.e. a run is streaming), in which case the effort is left
    /// untouched.
    pub async fn set_reasoning_effort(
        &self,
        reasoning_effort: ReasoningEffort,
    ) -> Result<(), AgentError> {
        let mut model = self.model.try_lock().map_err(|_| {
            AgentError::Model(providers::ModelError::Llm(llm::LlmError::Configuration(
                "agent is busy: cannot change reasoning effort mid-run".into(),
            )))
        })?;
        model.set_reasoning_effort(reasoning_effort);
        self.reasoning
            .store(reasoning_to_u8(reasoning_effort), Ordering::Release);

        let info = model.info().clone();
        let mut active = self.active_session.lock().await;
        if let (Some(manager), Some(session)) = (&self.session_manager, &mut *active) {
            session.set_model(&info.provider.0, &info.id, reasoning_effort);
            manager.update_header_model(session).await?;
        }
        Ok(())
    }

    pub async fn set_extensions(&self, extensions: llm::Extensions) -> Result<(), AgentError> {
        let mut model = self.model.try_lock().map_err(|_| {
            AgentError::Model(providers::ModelError::Llm(llm::LlmError::Configuration(
                "agent is busy: cannot change request extensions mid-run".into(),
            )))
        })?;
        model.set_extensions(extensions);
        Ok(())
    }
}
