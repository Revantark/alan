use super::event::{AgentEvent, cancelled, emit_event};
use super::prompt::PromptCx;
use super::{Agent, Mode, ToolAuthorization};
use crate::AgentError;
use crate::AgentMessage;
use crate::agent::permissions::Permission;
use crate::agent::persistence;
use crate::agent::prompt;
use crate::context::AgentContext;
use crate::display::{TOOL_OUTPUT_TAIL_LINES, tail_lines};
use crate::subagent::Subagents;
use crate::tool_title::split_title;
use llm::LlmResponse;
use providers::Model;
use tools::ToolOutput;

/// Core agent loop: stream LLM responses and execute tool calls until the
/// model produces a final answer or `max_tool_rounds` is reached. An answer is
/// final once no subagent is working and every report has been read.
pub(super) async fn run_with(
    agent: &Agent,
    model: &Model,
    context: &mut AgentContext,
    cx: &mut PromptCx<'_>,
) -> Result<LlmResponse, AgentError> {
    let mode = agent.mode();

    for _ in 0..agent.max_tool_rounds {
        cx.check_cancelled()?;
        take_news(agent, context, cx).await?;

        let session_id = agent.session_id.lock().await.clone();
        let (response, round_usage) = prompt::stream_round(session_id, model, context, cx).await?;

        // Usage is a per-round provider snapshot. Add it once to the
        // aggregate, regardless of how many usage events the provider sent.
        if let Some(usage) = round_usage.as_ref().or(response.usage.as_ref()) {
            context.usage.accumulate(usage);
            cx.round_usage_applied = true;
            persistence::persist_usage(agent, &context.usage).await?;
        }

        let calls: Vec<_> = response.tool_calls().cloned().collect();

        if calls.is_empty() {
            match &agent.subagents {
                Some(subagents) if subagents.is_active() => {
                    // An empty turn is not worth keeping, and some APIs reject it.
                    if !response.text().trim().is_empty() {
                        let message = AgentMessage::Assistant(response);
                        persistence::append_context_message(agent, context, message).await?;
                    }
                    wait_for_news(agent, subagents, context, cx).await?;
                    continue;
                }
                _ => return finish_with_response(agent, context, response, cx).await,
            }
        }

        // Persist the assistant message that declares the tool calls.
        persistence::append_context_message(agent, context, AgentMessage::Assistant(response))
            .await?;

        handle_tool_calls(agent, calls, context, cx, mode).await?;
    }

    Err(AgentError::MaxToolRounds)
}

/// Add what arrived since the last round to the conversation: a message from
/// the user and the reports of subagents. Returns whether there was anything.
async fn take_news(
    agent: &Agent,
    context: &mut AgentContext,
    cx: &mut PromptCx<'_>,
) -> Result<bool, AgentError> {
    let mut has_news = false;

    if let Some(steer) = agent.take_pending_steer() {
        emit_event(
            cx.events,
            AgentEvent::SteerConsumed {
                text: steer.text.clone(),
            },
            cx.cancellation,
        )
        .await?;
        let message = prompt::build_steer_message(steer.text, steer.skills);
        persistence::append_context_message(agent, context, message).await?;
        has_news = true;
    }

    let Some(subagents) = &agent.subagents else {
        return Ok(has_news);
    };
    // One at a time, so that a run that ends here leaves the rest for the next.
    while let Some(report) = subagents.take_report() {
        let message = AgentMessage::SubagentReport(report.clone());
        persistence::append_context_message(agent, context, message).await?;
        emit_event(
            cx.events,
            AgentEvent::SubagentReported(report),
            cx.cancellation,
        )
        .await?;
        has_news = true;
    }
    if bill_subagents(agent, context).await? && cx.stream {
        let usage = context.usage.clone();
        emit_event(cx.events, AgentEvent::Usage { usage }, cx.cancellation).await?;
    }
    Ok(has_news)
}

/// The agent has nothing left to do itself: wait until a subagent reports or
/// the user writes something.
async fn wait_for_news(
    agent: &Agent,
    subagents: &Subagents,
    context: &mut AgentContext,
    cx: &mut PromptCx<'_>,
) -> Result<(), AgentError> {
    emit_event(cx.events, AgentEvent::WaitingForSubagents, cx.cancellation).await?;
    // Checked again after waking: the user may take a message back.
    while !take_news(agent, context, cx).await? {
        tokio::select! {
            biased;
            () = cancelled(cx.cancellation) => return Err(AgentError::Aborted),
            () = agent.steered() => {}
            () = subagents.reported() => {}
        }
    }
    Ok(())
}

/// Add what subagents have cost to the session's total. Only the cost: the token
/// counts say how full this agent's own context is. Returns whether it changed.
pub(super) async fn bill_subagents(
    agent: &Agent,
    context: &mut AgentContext,
) -> Result<bool, AgentError> {
    let cost = agent.subagents.as_ref().map_or(0.0, |s| s.take_cost());
    if cost <= 0.0 {
        return Ok(false);
    }
    *context.usage.cost.get_or_insert(0.0) += cost;
    persistence::persist_usage(agent, &context.usage).await?;
    Ok(true)
}

/// Emit the `Finished` event and return the final response.
async fn finish_with_response(
    agent: &Agent,
    context: &mut AgentContext,
    response: LlmResponse,
    cx: &mut PromptCx<'_>,
) -> Result<LlmResponse, AgentError> {
    super::persistence::append_context_message(
        agent,
        context,
        AgentMessage::Assistant(response.clone()),
    )
    .await?;

    emit_event(
        cx.events,
        AgentEvent::Finished {
            usage: context.usage.clone(),
            response: Box::new(response.clone()),
        },
        cx.cancellation,
    )
    .await?;

    Ok(response)
}

/// Execute a batch of tool calls, appending each result to the context
/// and emitting start/finish/fail events.
async fn handle_tool_calls(
    agent: &Agent,
    calls: Vec<llm::ToolCall>,
    context: &mut AgentContext,
    cx: &mut PromptCx<'_>,
    mode: Mode,
) -> Result<(), AgentError> {
    for (index, call) in calls.iter().enumerate() {
        if cx.check_cancelled().is_err() {
            append_cancelled_results(agent, context, &calls[index..]).await?;
            return Err(AgentError::Aborted);
        }

        let (title, call) = split_title(call);

        emit_event(
            cx.events,
            AgentEvent::ToolCallStarted {
                id: call.id.clone(),
                name: call.name.clone(),
                title: title.clone(),
                arguments: call.arguments.clone(),
            },
            cx.cancellation,
        )
        .await?;

        // Told to the model instead of ending the run: it can pick another tool,
        // and a declared call without a result would spoil the conversation.
        let Some(tool) = context.tool_indexes.get(&call.name) else {
            let error = format!("tool not found: {}", call.name);
            fail_tool_call(agent, context, cx, call.id, error).await?;
            continue;
        };
        let tool = &context.tools[*tool];

        // Sole guard against edits in plan/review mode. The full tool list is
        // always sent to the model (for a stable cache prefix), so this
        // runtime block is what actually prevents non-read-only tools from
        // running outside Normal mode.
        if mode != Mode::Normal && !tool.is_read_only() && call.name != "bash" {
            let error = format!(
                "\"{}\" is not available: plan or review mode is on, so no files may be changed",
                call.name
            );
            fail_tool_call(agent, context, cx, call.id, error).await?;
            continue;
        }

        let executor = tool.executor();
        let request = ToolAuthorization {
            call: &call,
            title: title.as_deref(),
            subagent: agent
                .identity
                .as_ref()
                .map(|identity| identity.name.as_str()),
        };
        let result = tokio::select! {
            biased;
            () = cancelled(cx.cancellation) => {
                report_cancelled_tool_call(cx.events, &call.id).await;
                append_cancelled_results(agent, context, &calls[index..]).await?;
                return Err(AgentError::Aborted);
            }
            result = async {
                match agent.pm.authorize(request).await {
                    Permission::Allowed => executor.execute(&call).await.map_err(|e| e.to_string()),
                    Permission::Denied => Err(format!(
                        "permission denied for tool \"{}\" by user",
                        call.name
                    )),
                }
            } => result,
        };

        match result {
            Ok(output) => finish_tool_call(agent, context, cx, call.id, output).await?,
            Err(error) => fail_tool_call(agent, context, cx, call.id, error).await?,
        }

        if cx.check_cancelled().is_err() {
            append_cancelled_results(agent, context, &calls[index + 1..]).await?;
            return Err(AgentError::Aborted);
        }
    }

    Ok(())
}

async fn finish_tool_call(
    agent: &Agent,
    context: &mut AgentContext,
    cx: &mut PromptCx<'_>,
    call_id: String,
    output: ToolOutput,
) -> Result<(), AgentError> {
    let (output_text, content_parts) = match output {
        ToolOutput::Text(text) => (text, vec![]),
        ToolOutput::Image { mime_type, data } => {
            let description = format!("[{mime_type} image, {} bytes base64]", data.len());
            let data_uri = format!("data:{mime_type};base64,{data}");
            (
                description,
                vec![llm::ContentPart::Image {
                    image_url: llm::ImageUrl { url: data_uri },
                }],
            )
        }
    };
    persistence::append_context_message(
        agent,
        context,
        AgentMessage::tool_result_with_parts(&call_id, &output_text, content_parts),
    )
    .await?;

    emit_event(
        cx.events,
        AgentEvent::ToolCallFinished {
            id: call_id,
            output: tail_lines(&output_text, TOOL_OUTPUT_TAIL_LINES),
        },
        cx.cancellation,
    )
    .await
}

/// Give the model `error` as the result of its call.
async fn fail_tool_call(
    agent: &Agent,
    context: &mut AgentContext,
    cx: &mut PromptCx<'_>,
    call_id: String,
    error: String,
) -> Result<(), AgentError> {
    persistence::append_context_message(
        agent,
        context,
        AgentMessage::ToolResult {
            tool_call_id: call_id.clone(),
            content: error.clone(),
            content_parts: vec![],
        },
    )
    .await?;

    emit_event(
        cx.events,
        AgentEvent::ToolCallFailed { id: call_id, error },
        cx.cancellation,
    )
    .await
}

/// Persist a placeholder tool result for each declared call that was cancelled
/// before it could produce real output. An aborted round otherwise leaves an
/// assistant turn whose tool calls have no matching outputs, which every
/// Responses/Chat Completions backend rejects on the next request (HTTP 400).
async fn append_cancelled_results(
    agent: &Agent,
    context: &mut AgentContext,
    cancelled: &[llm::ToolCall],
) -> Result<(), AgentError> {
    for call in cancelled {
        super::persistence::append_context_message(
            agent,
            context,
            AgentMessage::ToolResult {
                tool_call_id: call.id.clone(),
                content: "tool execution cancelled by user".into(),
                content_parts: vec![],
            },
        )
        .await?;
    }
    Ok(())
}

async fn report_cancelled_tool_call(
    events: Option<&tokio::sync::mpsc::Sender<Result<AgentEvent, AgentError>>>,
    call_id: &str,
) {
    if let Some(events) = events {
        let _ = events
            .send(Ok(AgentEvent::ToolCallFailed {
                id: call_id.to_owned(),
                error: "tool execution cancelled".into(),
            }))
            .await;
    }
}
