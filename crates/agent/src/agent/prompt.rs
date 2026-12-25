use super::event::{AgentEvent, cancelled, emit_event};
use super::{Agent, Mode};
use crate::AgentMessage;
use crate::Skill;
use crate::agent::persistence;
use crate::context::AgentContext;
use crate::subagent::MainAgent;
use crate::tool_title::request_title;
use crate::{AgentError, AgentStream};
use futures_util::StreamExt;
use llm::{
    CompletionInput, LlmEvent, LlmResponse, LlmResponseBuilder, Message, PromptCacheControl,
    RequestOptions, Usage,
};
use providers::{Model, ModelError};
use std::sync::Arc;
use tokio::sync::{mpsc::Sender, watch};

/// Mutable state threaded through the entire prompt lifecycle.
pub(super) struct PromptCx<'a> {
    pub events: Option<&'a Sender<Result<AgentEvent, AgentError>>>,
    pub cancellation: &'a mut watch::Receiver<bool>,
    pub partial: &'a mut String,
    pub stream: bool,
    /// Latest usage snapshot observed in the current provider round.
    pub round_usage: Option<Usage>,
    /// Whether the current round's usage has already been added to context.
    pub round_usage_applied: bool,
}

impl<'a> PromptCx<'a> {
    /// Return `Err(Aborted)` if cancellation has been signalled.
    pub(super) fn check_cancelled(&self) -> Result<(), AgentError> {
        if *self.cancellation.borrow() {
            Err(AgentError::Aborted)
        } else {
            Ok(())
        }
    }
}

pub(super) fn spawn_prompt_task(
    agent: &Arc<Agent>,
    content: String,
    images: Vec<llm::ImageUrl>,
    skills: Vec<Skill>,
    stream: bool,
) -> AgentStream {
    let (tx, receiver) = tokio::sync::mpsc::channel(super::AGENT_EVENT_CAPACITY);
    let (cancellation, mut cancellation_receiver) = watch::channel(false);
    let agent = agent.clone();

    tokio::spawn(async move {
        let user_msg = build_user_message(content, images);
        let mut partial = String::new();
        let mut cx = PromptCx {
            events: Some(&tx),
            cancellation: &mut cancellation_receiver,
            partial: &mut partial,
            stream,
            round_usage: None,
            round_usage_applied: false,
        };
        let result = run_prompt_with_message(&agent, user_msg, skills, &mut cx).await;
        if let Err(error) = result {
            let _ = tx.send(Err(error)).await;
        }
    });

    AgentStream {
        receiver,
        cancellation,
    }
}

/// Attach everything the terminal appends at send time — skills, working
/// directory, mode instruction — inside one `<attached_context>` block.
fn attach_context(
    agent: &Agent,
    context: &AgentContext,
    skills: Vec<Skill>,
    user_msg: AgentMessage,
) -> AgentMessage {
    let first_message = context.messages.is_empty();
    let mode_instruction = match agent.mode() {
        // The plan and review instructions are about talking to the user, which
        // a subagent does not do.
        Mode::Plan | Mode::Review if agent.identity.is_some() => Some(SUBAGENT_READ_ONLY),
        Mode::Plan => {
            if agent.take_plan_intro() {
                Some(PLAN_INTRO)
            } else {
                Some(PLAN_REMINDER)
            }
        }
        Mode::Review => agent.take_review_intro().then_some(REVIEW_GUIDELINES),
        Mode::Normal => None,
    };

    let working_dir = if first_message && let Some(dir) = agent.working_directory.as_ref() {
        Some(dir.display().to_string())
    } else {
        None
    };

    let mut parts: Vec<String> = Vec::new();

    if let Some(skills) = crate::format_inline_skills(&skills) {
        parts.push(skills);
    }
    if let Some(dir) = working_dir {
        parts.push(dir);
    }
    if let Some(mode) = mode_instruction {
        parts.push(mode.to_owned());
    }

    let Some(block) = crate::attach_context_tag(&parts.join("\n\n")) else {
        return user_msg;
    };

    let AgentMessage::User { text, images } = user_msg else {
        return user_msg;
    };

    AgentMessage::user_with_images(format!("{text}\n\n{block}"), images)
}

/// Run the full prompt lifecycle inside the spawned background task.
async fn run_prompt_with_message(
    agent: &Agent,
    user_msg: AgentMessage,
    skills: Vec<Skill>,
    cx: &mut PromptCx<'_>,
) -> Result<LlmResponse, AgentError> {
    validate_prompt_message(&user_msg)?;

    let model = agent.model.lock().await;
    let mut context = agent.context.lock().await;

    let user_msg_with_ctx = attach_context(agent, &context, skills, user_msg);

    persistence::ensure_session(agent, &model, None).await?;
    persistence::append_context_message(agent, &mut context, user_msg_with_ctx).await?;

    prepare_subagents(agent, &model, &mut context).await;
    let result = super::tool_loop::run_with(agent, &model, &mut context, cx).await;

    if result.is_err()
        && let Some(subagents) = &agent.subagents
    {
        // Nobody is left to read their reports. The next run gets them, and can
        // set them to work again.
        subagents.stop_all().await;
        super::tool_loop::bill_subagents(agent, &mut context).await?;
    }

    if result.is_err()
        && let Some(usage) = cx.round_usage.as_ref()
        && !cx.round_usage_applied
    {
        context.usage.accumulate(usage);
        persistence::persist_usage(agent, &context.usage).await?;
    }

    save_partial_on_error(agent, &mut context, &result, cx.partial).await?;
    result
}

/// Offer the subagent tools, with the models and the setup of this run.
async fn prepare_subagents(agent: &Agent, model: &Model, context: &mut AgentContext) {
    let Some(subagents) = &agent.subagents else {
        return;
    };
    let main = MainAgent {
        model: model.clone(),
        tools: context.tools.clone(),
        mode: agent.mode(),
        max_tool_rounds: agent.max_tool_rounds,
        working_directory: agent.working_directory.clone(),
        permissions: Arc::clone(&agent.pm),
        session_id: agent.session_id.lock().await.clone(),
    };
    context.replace_subagent_tools(subagents.begin_run(main).await);
}

/// If the prompt failed but produced partial output, persist it so the
/// conversation history remains coherent.
async fn save_partial_on_error(
    agent: &Agent,
    context: &mut AgentContext,
    result: &Result<LlmResponse, AgentError>,
    partial: &str,
) -> Result<(), AgentError> {
    if result.is_err() && !partial.is_empty() {
        super::persistence::append_context_message(
            agent,
            context,
            AgentMessage::Assistant(partial_response(partial)),
        )
        .await?;
    }
    Ok(())
}

/// Instruction sent alongside the conversation when asking for a summary.
///
/// Kept as a single constant so the wording is defined in one place and every
/// caller of [`summary_instruction`] inherits it.
const SUMMARY_INSTRUCTION: &str = "\
Summarize this coding session so another agent can continue the work without the \
original transcript. Keep it under about 2000 tokens. Preserve, with exact paths \
and names: the current task and goal; what has been done; what is in progress and \
the next step; files touched and why; decisions made and rejected approaches; open \
questions and constraints. Prefer concrete facts over prose.";

/// Build the summarization instruction, optionally augmented with a user focus.
///
/// With a focus, everything related to it is kept even at the expense of detail
/// elsewhere — the focus is a priority, not a filter.
pub(super) fn summary_instruction(focus: Option<&str>) -> String {
    match focus {
        Some(focus) if !focus.trim().is_empty() => format!(
            "{SUMMARY_INSTRUCTION}\n\nExtra focus requested by the user: {focus}\n\
             Keep everything related to that, even if it means less detail elsewhere."
        ),
        _ => SUMMARY_INSTRUCTION.to_owned(),
    }
}

/// One buffered, tool-less round that returns the model's text.
///
/// Used by [`Agent::summarize`](super::Agent::summarize): the conversation is
/// sent as-is plus a final instruction, no tools are offered, and only the
/// text of the reply is returned.
pub(super) async fn summarize(
    model: &Model,
    context: &AgentContext,
    instruction: &str,
) -> Result<String, AgentError> {
    let mut messages = build_messages(context);
    messages.push(Message::user(instruction));

    let options = RequestOptions::default();
    let extensions = llm::Extensions::default();
    let mut stream_resp = model
        .stream(CompletionInput {
            messages: &messages,
            tools: &[],
            options: &options,
            extensions: &extensions,
        })
        .await?;

    let mut builder = LlmResponseBuilder::new();
    while let Some(event) = stream_resp.next().await {
        let event = event.map_err(ModelError::from)?;
        builder.apply(&event).map_err(ModelError::from)?;
    }

    let response = builder.finish().map_err(ModelError::from)?;
    Ok(response.text())
}

/// Stream a single LLM round: send messages, receive response events,
/// and build the final [`LlmResponse`].
pub(super) async fn stream_round(
    session_id: String,
    model: &Model,
    context: &mut AgentContext,
    cx: &mut PromptCx<'_>,
) -> Result<(LlmResponse, Option<Usage>), AgentError> {
    let tools: Vec<_> = context
        .tools
        .iter()
        .map(|tool| request_title(tool.spec()))
        .collect();

    let messages = build_messages(context);
    let mut extensions = llm::Extensions::default();
    extensions.insert(llm::SessionId(session_id));
    let options = RequestOptions {
        cache_control: Some(PromptCacheControl::one_hour()),
        ..RequestOptions::default()
    };

    let request = model.stream(CompletionInput {
        messages: &messages,
        tools: &tools,
        options: &options,
        extensions: &extensions,
    });
    // A slow server can take minutes to start answering.
    let mut stream_resp = tokio::select! {
        biased;
        () = cancelled(cx.cancellation) => return Err(AgentError::Aborted),
        response = request => response?,
    };

    let mut builder = LlmResponseBuilder::new();
    cx.round_usage = None;
    cx.round_usage_applied = false;
    // Usage is a provider snapshot. Keep the latest snapshot for this round;
    // providers may send it more than once (for example on a finish chunk and
    // in a separate usage-only chunk).
    let mut round_usage = None;

    loop {
        let next = tokio::select! {
            result = stream_resp.next() => result,
            changed = cx.cancellation.changed() => {
                changed.map_err(|_| AgentError::Aborted)?;
                if *cx.cancellation.borrow() {
                    return Err(AgentError::Aborted);
                }
                continue;
            }
        };

        let Some(event) = next else { break };
        let event = event.map_err(ModelError::from)?;
        builder.apply(&event).map_err(ModelError::from)?;

        if let LlmEvent::Usage { usage } = &event {
            round_usage = Some(usage.clone());
            cx.round_usage = round_usage.clone();

            if cx.stream {
                emit_event(
                    cx.events,
                    AgentEvent::Usage {
                        usage: aggregate_usage(&context.usage, usage),
                    },
                    cx.cancellation,
                )
                .await?;
            }
        }

        if cx.stream {
            match &event {
                LlmEvent::ReasoningDelta { reasoning, .. } => {
                    emit_event(
                        cx.events,
                        AgentEvent::ReasoningDelta(reasoning.clone()),
                        cx.cancellation,
                    )
                    .await?;
                }
                LlmEvent::TextDelta { text } => {
                    cx.partial.push_str(text);
                    emit_event(
                        cx.events,
                        AgentEvent::TextDelta(text.clone()),
                        cx.cancellation,
                    )
                    .await?;
                }
                _ => {}
            }
        } else if let LlmEvent::TextDelta { text } = &event {
            // Even in non-streaming mode we must track partial output for
            // error recovery, but we suppress the event itself.
            cx.partial.push_str(text);
        }
    }

    let response = builder.finish().map_err(ModelError::from)?;
    // The response is whole, so there is no partial output left to save.
    cx.partial.clear();
    Ok((response, round_usage))
}

fn aggregate_usage(current: &Usage, round: &Usage) -> Usage {
    let mut aggregate = current.clone();
    aggregate.accumulate(round);
    aggregate
}

fn build_messages(context: &AgentContext) -> Vec<Message> {
    let system = context.system_prompt.clone();
    let mut messages = Vec::with_capacity(context.messages.len() + usize::from(system.is_some()));
    if let Some(system) = system {
        messages.push(Message::system(system));
    }
    messages.extend(context.messages.iter().map(AgentMessage::to_llm));
    messages
}

/// Build a user message with optional images. Skills and machine context are
/// attached later, in [`attach_context`].
pub(super) fn build_user_message(content: String, images: Vec<llm::ImageUrl>) -> AgentMessage {
    if images.is_empty() {
        AgentMessage::user(content)
    } else {
        AgentMessage::user_with_images(content, images)
    }
}

/// Build a steering message: the text plus its skills, wrapped in the
/// `<attached_context>` block so the transcript strips them like any other
/// machine-appended content.
pub(super) fn build_steer_message(text: String, skills: Vec<Skill>) -> AgentMessage {
    let text = match crate::format_inline_skills(&skills) {
        Some(block) => match crate::attach_context_tag(&block) {
            Some(context) => format!("{text}\n\n{context}"),
            None => text,
        },
        None => text,
    };
    AgentMessage::user(text)
}

const PLAN_INTRO: &str = "\
Plan mode is on — do not edit any files.

First, investigate with read-only tools and bash to understand the request. \
Then remove every uncertainty:
- If you can close a gap by exploring, do it — never assume.
- If only the user can decide, ask a specific question.
Do NOT present a plan yet. Only after the user has resolved every open \
question should you present the plan below.

When it is time, the plan must contain:
- Gaps: what was vague, and how each was resolved by investigation (or \
promoted to a question above).
- Goal: one crisp sentence, no hedging.
- Non-goals: explicitly out of scope.
- Scope: files involved, with absolute paths.
- Open questions: only what the user must decide; never assume.
- Options: at least two approaches, including one fundamentally different \
path; reject all but the recommended, with why.
- Recommendation: the chosen option plus ordered, concrete execution steps.
- Verification (mandatory): the exact tests/commands proving the core idea \
works. Implementation is not done until these pass; never claim success \
without them. UI is the only exception, which the user verifies manually.
- Impact: blast radius, backward-compat / public-API risk.
- Risks: what could go wrong, and follow-ups.
- Effort/Risk: S/M/L, low/med/high.

Note: Each point should have line break in between them and idea is to go from \
vague idea to implementable detailed idea";

const PLAN_REMINDER: &str = "\
Plan mode is still on — do not edit any files. Continue resolving open \
questions, or present the plan once all are settled.";

/// Attached to what a subagent is told while plan or review mode is on.
const SUBAGENT_READ_ONLY: &str = "\
This session is read-only for now: investigate and report, but do not change \
any files, with bash neither.";

/// Guidelines attached to the first user message after review mode is
/// entered.
const REVIEW_GUIDELINES: &str = "Review mode is on, do not edit any files.

Review the code in this project against:
1. Performance
2. SOLID, DRY, KISS
3. Language best practices
4. Edge cases
5. Security: input validation, secrets handling, injection, unsafe deserialization
6. Correctness: error handling, resource cleanup, concurrency and race conditions
7. Tests: coverage of the change, and do they fail when the code breaks
8. Readability: naming, function size, comments explain why not what
9. If something can be done in a better way, describe the best approach in two or three lines
10. Future scoping";

/// Validate that a prompt carries content: either non-empty text or at
/// least one attached image.
pub(super) fn validate_prompt(text: &str, images: &[llm::ImageUrl]) -> Result<(), AgentError> {
    if text.trim().is_empty() && images.is_empty() {
        return Err(AgentError::Model(ModelError::Llm(
            llm::LlmError::Configuration("empty prompt".into()),
        )));
    }
    Ok(())
}

/// Validate a user message (used by the streaming path after plan-mode suffix).
fn validate_prompt_message(message: &AgentMessage) -> Result<(), AgentError> {
    if let AgentMessage::User { text, images } = message {
        validate_prompt(text, images)?;
    }
    Ok(())
}

pub(super) fn partial_response(text: &str) -> LlmResponse {
    LlmResponse {
        content: vec![llm::ContentBlock::Text(text.to_owned())],
        stop_reason: llm::StopReason::Aborted,
        usage: None,
        model: None,
        reasoning: None,
        reasoning_details: Vec::new(),
        output_items: Vec::new(),
    }
}
