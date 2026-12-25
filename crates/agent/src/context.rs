use crate::subagent::is_subagent_tool;
use crate::{AgentTool, SubagentReport};
use llm::{ContentPart, LlmResponse, Message, ToolCall, Usage};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq)]
pub enum AgentMessage {
    User {
        text: String,
        images: Vec<llm::ImageUrl>,
    },
    Assistant(LlmResponse),
    ToolResult {
        tool_call_id: String,
        content: String,
        content_parts: Vec<ContentPart>,
    },
    SubagentReport(SubagentReport),
}

/// Serde representation of [`AgentMessage`].
///
/// Tagged explicitly with `kind` so the on-disk format does not depend on
/// Rust enum variant names:
///
/// ```json
/// {"kind":"user","content":"hello"}
/// {"kind":"assistant","response":{...}}
/// {"kind":"tool_result","tool_call_id":"call-1","content":"..."}
/// {"kind":"subagent_report","report":{...}}
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SessionMessage {
    User {
        content: String,
        #[serde(default)]
        images: Vec<llm::ImageUrl>,
    },
    Assistant {
        response: LlmResponse,
    },
    ToolResult {
        tool_call_id: String,
        content: String,
        #[serde(default)]
        content_parts: Vec<ContentPart>,
    },
    SubagentReport {
        report: SubagentReport,
    },
}

impl From<&AgentMessage> for SessionMessage {
    fn from(message: &AgentMessage) -> Self {
        match message {
            AgentMessage::User { text, images } => Self::User {
                content: text.clone(),
                images: images.clone(),
            },
            AgentMessage::Assistant(response) => Self::Assistant {
                response: response.clone(),
            },
            AgentMessage::ToolResult {
                tool_call_id,
                content,
                content_parts,
            } => Self::ToolResult {
                tool_call_id: tool_call_id.clone(),
                content: content.clone(),
                content_parts: content_parts.clone(),
            },
            AgentMessage::SubagentReport(report) => Self::SubagentReport {
                report: report.clone(),
            },
        }
    }
}

impl From<SessionMessage> for AgentMessage {
    fn from(message: SessionMessage) -> Self {
        match message {
            SessionMessage::User { content, images } => Self::User {
                text: content,
                images,
            },
            SessionMessage::Assistant { response } => Self::Assistant(response),
            SessionMessage::ToolResult {
                tool_call_id,
                content,
                content_parts,
            } => Self::ToolResult {
                tool_call_id,
                content,
                content_parts,
            },
            SessionMessage::SubagentReport { report } => Self::SubagentReport(report),
        }
    }
}

impl Serialize for AgentMessage {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        SessionMessage::from(self).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for AgentMessage {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        SessionMessage::deserialize(deserializer).map(Self::from)
    }
}

impl AgentMessage {
    pub fn user(content: impl Into<String>) -> Self {
        Self::User {
            text: content.into(),
            images: Vec::new(),
        }
    }

    pub fn user_with_images(text: impl Into<String>, images: Vec<llm::ImageUrl>) -> Self {
        Self::User {
            text: text.into(),
            images,
        }
    }

    /// Create a tool result with structured content parts (e.g. images).
    pub fn tool_result_with_parts(
        tool_call_id: impl Into<String>,
        content: impl Into<String>,
        content_parts: Vec<ContentPart>,
    ) -> Self {
        Self::ToolResult {
            tool_call_id: tool_call_id.into(),
            content: content.into(),
            content_parts,
        }
    }

    pub fn to_llm(&self) -> Message {
        match self {
            Self::User { text, images } => {
                if images.is_empty() {
                    Message::user(text)
                } else {
                    let mut parts = vec![llm::ContentPart::Text { text: text.clone() }];
                    for image in images {
                        parts.push(llm::ContentPart::Image {
                            image_url: image.clone(),
                        });
                    }
                    Message::user_with_parts(parts)
                }
            }
            Self::Assistant(message) => {
                let text = message.text();
                let calls: Vec<ToolCall> = message.tool_calls().cloned().collect();
                let turn = if calls.is_empty() {
                    Message::assistant_with_reasoning(
                        (!text.is_empty()).then_some(text),
                        message.reasoning.clone(),
                        message.reasoning_details.clone(),
                    )
                } else {
                    Message::assistant_with_tool_calls_and_reasoning(
                        (!text.is_empty()).then_some(text),
                        calls,
                        message.reasoning.clone(),
                        message.reasoning_details.clone(),
                    )
                };
                turn.with_output_items(message.output_items.clone())
            }
            Self::ToolResult {
                tool_call_id,
                content,
                content_parts,
            } => {
                if content_parts.is_empty() {
                    Message::tool_result(content, tool_call_id)
                } else {
                    Message::tool_result_with_parts(content_parts.clone(), tool_call_id)
                }
            }
            Self::SubagentReport(report) => Message::user(report.to_prompt()),
        }
    }
}

pub struct AgentContext {
    pub system_prompt: Option<String>,
    pub messages: Vec<AgentMessage>,
    pub usage: Usage,
    pub tools: Vec<AgentTool>,
    pub tool_indexes: HashMap<String, usize>,
    base_tool_count: usize,
}

impl AgentContext {
    pub fn new(system_prompt: Option<String>, tools: Vec<AgentTool>) -> Self {
        let mut context = Self {
            system_prompt,
            messages: Vec::new(),
            usage: Usage::default(),
            base_tool_count: tools.len(),
            tools,
            tool_indexes: HashMap::new(),
        };
        context.index_tools();
        context
    }

    pub(crate) fn replace_model_tools(&mut self, tools: Vec<AgentTool>) {
        self.tools.truncate(self.base_tool_count);
        // Base tools win name collisions, matching construction-time indexing.
        for tool in tools {
            if !self.tools.iter().any(|base| base.id() == tool.id()) {
                self.tools.push(tool);
            }
        }
        self.index_tools();
    }

    /// Put `tools` in place of the subagent tools of the previous run. They stay
    /// last, so the tools before them keep their place in the prompt cache.
    pub(crate) fn replace_subagent_tools(&mut self, tools: Vec<AgentTool>) {
        self.tools.retain(|tool| !is_subagent_tool(tool.id()));
        self.tools.extend(tools);
        self.index_tools();
    }

    fn index_tools(&mut self) {
        self.tool_indexes.clear();
        for (index, tool) in self.tools.iter().enumerate() {
            self.tool_indexes
                .entry(tool.id().to_owned())
                .or_insert(index);
        }
    }

    /// Hydrate the persistent portions (`messages`, `usage`) of this
    /// runtime context from a session.
    ///
    /// Runtime-only state (tools, system prompt, tool indexes)
    /// remains untouched; a resumed agent must rebuild it from the current
    /// application configuration.
    pub fn hydrate(&mut self, messages: Vec<AgentMessage>, usage: Usage) {
        self.messages = messages;
        self.usage = usage;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use llm::{ContentBlock, StopReason};

    #[test]
    fn plain_assistant_message_omits_empty_tool_calls() {
        let assistant = LlmResponse {
            content: vec![ContentBlock::Text("hello".into())],
            stop_reason: StopReason::Stop,
            usage: None,
            model: None,
            reasoning: None,
            reasoning_details: Vec::new(),
            output_items: Vec::new(),
        };

        let message = AgentMessage::Assistant(assistant).to_llm();

        assert_eq!(
            message,
            Message::assistant_with_reasoning(Some("hello".into()), None, Vec::new())
        );
        assert!(message.tool_calls.is_none());
    }

    #[test]
    fn assistant_messages_carry_their_output_items() {
        let items = vec![serde_json::json!({"type": "message", "id": "msg_1"})];
        let call = ContentBlock::ToolCall(ToolCall::default());
        for content in [ContentBlock::Text("hello".into()), call] {
            let assistant = LlmResponse {
                content: vec![content],
                stop_reason: StopReason::Stop,
                usage: None,
                model: None,
                reasoning: None,
                reasoning_details: Vec::new(),
                output_items: items.clone(),
            };

            let message = AgentMessage::Assistant(assistant).to_llm();

            assert_eq!(message.output_items.as_ref(), Some(&items));
        }
    }
}
