//! The tools the main agent manages its subagents with.

use super::{Delivery, MAX_RUNNING_SUBAGENTS, NewSubagent, SubagentModel, Subagents};
use crate::AgentTool;
use async_trait::async_trait;
use llm::{ToolCall, ToolDefinition};
use serde_json::{Value, json};
use std::sync::Arc;
use tools::{ToolError, ToolExecutor, ToolOutput, parse, required_string};

const SPAWN: &str = "spawn_agent";
const MESSAGE: &str = "message_agent";
const STOP: &str = "stop_agent";

/// Whether `name` is one of the tools that manage subagents. They touch
/// nothing themselves: what a subagent does is authorized call by call.
pub fn is_subagent_tool(name: &str) -> bool {
    matches!(name, SPAWN | MESSAGE | STOP)
}

pub(super) fn subagent_tools(
    subagents: &Arc<Subagents>,
    models: &[SubagentModel],
) -> Vec<AgentTool> {
    vec![
        AgentTool::new(spawn_definition(models), SpawnAgent(Arc::clone(subagents))).read_only(),
        AgentTool::new(message_definition(), MessageAgent(Arc::clone(subagents))).read_only(),
        AgentTool::new(stop_definition(), StopAgent(Arc::clone(subagents))).read_only(),
    ]
}

fn spawn_definition(models: &[SubagentModel]) -> ToolDefinition {
    let mut properties = json!({
        "name": {
            "type": "string",
            "description": "A short name for it, e.g. \"parser-tests\". Letters, digits, dashes and underscores."
        },
        "system_prompt": {
            "type": "string",
            "description": "Its whole system prompt, written by you for this work: who it is, how it should work, what it must not do."
        },
        "task": {
            "type": "string",
            "description": "The task, with everything it needs to know."
        }
    });
    if !models.is_empty() {
        let ids: Vec<_> = models.iter().map(SubagentModel::id).collect();
        properties["model"] = json!({
            "type": "string",
            "enum": ids,
            "description": "The model it runs on. Leave it out to use your own model."
        });
    }
    ToolDefinition {
        name: SPAWN.into(),
        description: spawn_description(models),
        parameters: json!({
            "type": "object",
            "properties": properties,
            "required": ["name", "system_prompt", "task"]
        }),
    }
}

fn spawn_description(models: &[SubagentModel]) -> String {
    let mut text = format!(
        "\
Start a subagent: a separate agent with its own conversation and tool loop, working in the same \
project. This returns at once and the subagent works in the background for as long as it needs. \
Carry on with other work meanwhile. Its report reaches you by itself in a <subagent_report> \
message; that comes from your subagent, not from the user. Never sleep or poll for it. When you \
have nothing else to do, just end your turn: you are woken when a report arrives.

Use subagents for large, independent pieces of work that can run beside yours, or when the user \
asks for them. Do small steps yourself, and the step you need next. Each subagent costs as much as \
a conversation of its own.

A subagent knows only the system prompt and the task you write. It cannot see this conversation, \
so tell it:
- the goal, and how to tell that it is done
- which files to read, and which files it may change
- the project rules that matter for this work
- how to check the work
- what to report back, and how briefly

All agents share one working tree. Give agents that edit separate files, and leave those files \
alone until they report. Check what a subagent did before you build on it.

At most {MAX_RUNNING_SUBAGENTS} run at once, and they cannot start subagents of their own. \
{MESSAGE} gives one more work with its history intact; {STOP} stops one."
    );
    if !models.is_empty() {
        text.push_str(
            "\n\nLeave `model` out for work as hard as your own. For simpler work, or when the \
             user asks for one, these models are available:",
        );
        for model in models {
            text.push_str(&format!("\n- {}", model.id()));
            if !model.note.is_empty() {
                text.push_str(&format!(": {}", model.note));
            }
        }
    }
    text
}

fn message_definition() -> ToolDefinition {
    ToolDefinition {
        name: MESSAGE.into(),
        description: "Send a message to a subagent you started. One that is working reads it at \
             its next step. One that finished, failed or was stopped starts working again, with \
             everything it did so far still in its history, and reports back again."
            .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "The subagent's name."},
                "message": {"type": "string", "description": "What to tell it."}
            },
            "required": ["name", "message"]
        }),
    }
}

fn stop_definition() -> ToolDefinition {
    ToolDefinition {
        name: STOP.into(),
        description: "Stop a subagent you started, for example when its work is no longer needed. \
             It reports how far it got and can still be messaged afterwards."
            .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "The subagent's name."}
            },
            "required": ["name"]
        }),
    }
}

struct SpawnAgent(Arc<Subagents>);

struct MessageAgent(Arc<Subagents>);

struct StopAgent(Arc<Subagents>);

#[async_trait]
impl ToolExecutor for SpawnAgent {
    async fn execute(&self, call: &ToolCall) -> Result<ToolOutput, ToolError> {
        let arguments = parse(call)?;
        let name = required_string(&arguments, "name")?;
        let model = self.0.start(NewSubagent {
            name: name.clone(),
            system_prompt: required_text(&arguments, "system_prompt")?,
            task: required_text(&arguments, "task")?,
            model: optional_text(&arguments, "model")?,
        })?;
        Ok(ToolOutput::Text(format!(
            "Started \"{name}\" on {model}. It works in the background and its report will reach \
             you by itself."
        )))
    }
}

#[async_trait]
impl ToolExecutor for MessageAgent {
    async fn execute(&self, call: &ToolCall) -> Result<ToolOutput, ToolError> {
        let arguments = parse(call)?;
        let name = required_string(&arguments, "name")?;
        let delivery = self
            .0
            .message(&name, required_text(&arguments, "message")?)?;
        Ok(ToolOutput::Text(match delivery {
            Delivery::Queued => format!("\"{name}\" will read this at its next step."),
            Delivery::Woken => {
                format!("\"{name}\" is working again. Its report will reach you by itself.")
            }
        }))
    }
}

#[async_trait]
impl ToolExecutor for StopAgent {
    async fn execute(&self, call: &ToolCall) -> Result<ToolOutput, ToolError> {
        let name = required_string(&parse(call)?, "name")?;
        Ok(ToolOutput::Text(if self.0.stop(&name).await? {
            format!("Stopped \"{name}\".")
        } else {
            format!("\"{name}\" was not running.")
        }))
    }
}

fn required_text(arguments: &Value, field: &str) -> Result<String, ToolError> {
    let text = required_string(arguments, field)?;
    if text.trim().is_empty() {
        return Err(ToolError(format!("{field} must not be empty")));
    }
    Ok(text)
}

/// Models fill optional fields with null or an empty string as often as they
/// leave them out.
fn optional_text(arguments: &Value, field: &str) -> Result<Option<String>, ToolError> {
    match arguments.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => {
            let text = required_string(arguments, field)?;
            Ok(Some(text).filter(|text| !text.trim().is_empty()))
        }
    }
}
