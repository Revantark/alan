use super::event::{AgentEvent, emit_event};
use super::prompt::PromptCx;
use super::{Agent, Mode};
use crate::AgentError;
use crate::AgentMessage;
use crate::agent::permissions::Permission;
use crate::agent::persistence;
use crate::agent::prompt;
use crate::context::AgentContext;
use crate::display::{TOOL_OUTPUT_TAIL_LINES, tail_lines};
use crate::tool_title::split_title;
use llm::LlmResponse;
use providers::Model;
use tools::ToolOutput;

/// Core agent loop: stream LLM responses and execute tool calls until the
/// model produces a final answer or `max_tool_rounds` is reached.
pub(super) async fn run_with(
    agent: &Agent,
    model: &Model,
    context: &mut AgentContext,
    cx: &mut PromptCx<'_>,
) -> Result<LlmResponse, AgentError> {
    let mode = agent.mode();

    for _ in 0..agent.max_tool_rounds {
        cx.check_cancelled()?;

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
        }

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
            return finish_with_response(agent, context, response, cx).await;
        }

        // Persist the assistant message that declares the tool calls.
        persistence::append_context_message(agent, context, AgentMessage::Assistant(response))
            .await?;

        handle_tool_calls(agent, calls, context, cx, mode).await?;
    }

    Err(AgentError::MaxToolRounds)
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
        let call_id = call.id.clone();

        emit_event(
            cx.events,
            AgentEvent::ToolCallStarted {
                id: call_id.clone(),
                name: call.name.clone(),
                title: title.clone(),
                arguments: call.arguments.clone(),
            },
            cx.cancellation,
        )
        .await?;

        let tool_index = context
            .tool_indexes
            .get(&call.name)
            .copied()
            .ok_or_else(|| AgentError::ToolNotFound(call.name.clone()))?;

        let decision = agent.pm.authorize(&call, title.as_deref()).await;

        if decision == Permission::Denied {
            let denial = format!("permission denied for tool \"{}\" by user", call.name);
            super::persistence::append_context_message(
                agent,
                context,
                AgentMessage::ToolResult {
                    tool_call_id: call.id.clone(),
                    content: denial.clone(),
                    content_parts: vec![],
                },
            )
            .await?;
            emit_event(
                cx.events,
                AgentEvent::ToolCallFailed {
                    id: call_id,
                    error: denial,
                },
                cx.cancellation,
            )
            .await?;
            continue;
        }

        // Sole guard against edits in plan/review mode. The full tool list is
        // always sent to the model (for a stable cache prefix), so this
        // runtime block is what actually prevents non-read-only tools from
        // running outside Normal mode.
        if mode != Mode::Normal && !context.tools[tool_index].is_read_only() && call.name != "bash"
        {
            return Err(AgentError::ToolNotFound(call.name.clone()));
        }

        let executor = context.tools[tool_index].executor();
        let result = {
            tokio::select! {
                biased;
                changed = cx.cancellation.changed() => {
                    report_cancelled_tool_call(cx.events, &call_id).await;
                    changed.map_err(|_| AgentError::Aborted)?;
                    append_cancelled_results(agent, context, &calls[index..]).await?;
                    return Err(AgentError::Aborted);
                }
                result = executor.execute(&call) => result,
            }
        };

        match result {
            Ok(output) => {
                let (output_text, content_parts) = match output {
                    ToolOutput::Text(text) => (text, vec![]),
                    ToolOutput::Image { mime_type, data } => {
                        let description =
                            format!("[{mime_type} image, {} bytes base64]", data.len());
                        let data_uri = format!("data:{mime_type};base64,{data}");
                        (
                            description,
                            vec![llm::ContentPart::Image {
                                image_url: llm::ImageUrl { url: data_uri },
                            }],
                        )
                    }
                };
                super::persistence::append_context_message(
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
                .await?;
            }
            Err(error) => {
                let error = error.to_string();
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
                .await?;
            }
        }

        if cx.check_cancelled().is_err() {
            append_cancelled_results(agent, context, &calls[index + 1..]).await?;
            return Err(AgentError::Aborted);
        }
    }

    Ok(())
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
