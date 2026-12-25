use super::replay::{ReplayItem, assistant_items, portable_item, verbatim_item};
use crate::apis::stream::WireError;
use crate::{
    ContentPart, LlmApiCodec, LlmError, LlmRequest, LlmStreamDecoder, Message, ReasoningEffort,
    Role, StopReason, ToolSpec, Usage,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Requested on every call so reasoning items carry `encrypted_content` and
/// can be replayed in later turns.
pub(crate) const REASONING_INCLUDE: &str = "reasoning.encrypted_content";

/// Codec for the canonical `/responses` protocol.
pub struct DefaultResponsesCodec;

impl LlmApiCodec for DefaultResponsesCodec {
    fn request(&self, request: &LlmRequest<'_>) -> Result<String, LlmError> {
        serialize_request(request)
    }

    fn decoder(&self) -> Box<dyn LlmStreamDecoder> {
        Box::new(super::ResponsesDecoder::default())
    }
}

/// Canonical `POST {base}/responses` body. Providers whose gateway accepts
/// extra fields embed it via `#[serde(flatten)]` and add their own.
///
/// The backend requires stateless requests: `store` must be `false`,
/// `previous_response_id`/`conversation` must be absent, and the full history
/// is resent every turn.
#[derive(Serialize)]
pub struct BaseRequest<'a> {
    model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
    input: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<serde_json::Value>,
    stream: bool,
    store: bool,
    include: Vec<&'static str>,
    /// Omitted entirely when the effort is `None`.
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ReasoningConfig>,
}

impl<'a> BaseRequest<'a> {
    /// Build the request body, rejecting tool outputs without a matching
    /// `call_id` in the history. Earlier output is sent back in the form any
    /// Responses provider accepts.
    pub fn new(request: &'a LlmRequest<'a>) -> Result<Self, LlmError> {
        Self::with_replay(request, portable_item)
    }

    /// Like [`Self::new`], but sends earlier output back exactly as it was
    /// received, for a provider that accepts every item it may have produced.
    pub fn with_verbatim_history(request: &'a LlmRequest<'a>) -> Result<Self, LlmError> {
        Self::with_replay(request, verbatim_item)
    }

    fn with_replay(request: &'a LlmRequest<'a>, replay: ReplayItem) -> Result<Self, LlmError> {
        let instructions = instructions(request.messages);
        let call_ids: HashSet<&str> = request
            .messages
            .iter()
            .filter_map(|message| message.tool_calls.as_ref())
            .flatten()
            .map(|call| call.id.as_str())
            .collect();
        let mut input = Vec::new();
        for message in request.messages {
            input.extend(message_items(message, &call_ids, replay)?);
        }
        let tools = request
            .tools
            .iter()
            .map(wire_tool)
            .collect::<Result<Vec<_>, LlmError>>()?;
        Ok(Self {
            model: request.model_id,
            instructions,
            input,
            tools,
            stream: true,
            store: false,
            include: vec![REASONING_INCLUDE],
            reasoning: reasoning_config(request.reasoning_effort),
        })
    }

    /// Send `effort` as it is, for a provider that knows which levels the
    /// model accepts. `None` leaves the model on its default.
    pub fn with_effort(mut self, effort: Option<ReasoningEffort>) -> Self {
        self.reasoning = effort.map(|effort| ReasoningConfig {
            effort: effort.as_str(),
        });
        self
    }
}

#[derive(Serialize)]
struct ReasoningConfig {
    effort: &'static str,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WireEvent {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    #[serde(default)]
    pub(crate) message: Option<String>,
    #[serde(default)]
    pub(crate) delta: Option<String>,
    #[serde(default)]
    pub(crate) arguments: Option<String>,
    #[serde(default)]
    pub(crate) output_index: Option<usize>,
    #[serde(default)]
    pub(crate) item: Option<serde_json::Value>,
    #[serde(default)]
    pub(crate) response: Option<WireResponse>,
    #[serde(default)]
    pub(crate) error: Option<WireError>,
    #[serde(default)]
    pub(crate) code: Option<serde_json::Value>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct WireResponse {
    #[serde(default)]
    pub(crate) model: Option<String>,
    #[serde(default)]
    pub(crate) usage: Option<serde_json::Value>,
    #[serde(default)]
    pub(crate) output: Vec<serde_json::Value>,
    #[serde(default)]
    pub(crate) error: Option<WireError>,
    /// OpenRouter's own classification, more precise than `error.code`.
    #[serde(default)]
    pub(crate) error_type: Option<String>,
    #[serde(default)]
    incomplete_details: Option<IncompleteDetails>,
}

#[derive(Debug, Default, Deserialize)]
struct IncompleteDetails {
    #[serde(default)]
    reason: Option<String>,
}

impl WireResponse {
    /// Why an incomplete response stopped. Every reason but the filter is a
    /// limit of some kind: output tokens, or time to reason.
    pub(crate) fn incomplete_reason(&self) -> StopReason {
        let details = self.incomplete_details.as_ref();
        match details.and_then(|details| details.reason.as_deref()) {
            Some("content_filter") => StopReason::ContentFilter,
            _ => StopReason::Length,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct WireUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    total_tokens: Option<u64>,
    input_tokens_details: Option<InputTokensDetails>,
    output_tokens_details: Option<OutputTokensDetails>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct InputTokensDetails {
    cached_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct OutputTokensDetails {
    reasoning_tokens: Option<u64>,
}

fn serialize_request(request: &LlmRequest<'_>) -> Result<String, LlmError> {
    serde_json::to_string(&BaseRequest::new(request)?).map_err(LlmError::Serialization)
}

pub(crate) fn deserialize_stream_event(body: &str) -> Result<WireEvent, LlmError> {
    serde_json::from_str(body).map_err(LlmError::Serialization)
}

/// Decode canonical Responses usage, ignoring provider-specific fields.
pub fn decode_usage(value: &serde_json::Value) -> Result<Usage, LlmError> {
    let usage: WireUsage =
        serde_json::from_value(value.clone()).map_err(LlmError::Serialization)?;
    Ok(usage_from_wire(&usage))
}

fn usage_from_wire(usage: &WireUsage) -> Usage {
    Usage {
        input_tokens: usage.input_tokens.unwrap_or(0),
        output_tokens: usage.output_tokens.unwrap_or(0),
        total_tokens: usage.total_tokens,
        cached_tokens: usage
            .input_tokens_details
            .as_ref()
            .and_then(|details| details.cached_tokens),
        cache_write_tokens: usage
            .input_tokens_details
            .as_ref()
            .and_then(|details| details.cache_write_tokens),
        reasoning_tokens: usage
            .output_tokens_details
            .as_ref()
            .and_then(|details| details.reasoning_tokens),
        ..Usage::default()
    }
}

/// Levels above `high` collapse onto it; which levels the backend accepts is
/// unconfirmed.
fn reasoning_config(effort: ReasoningEffort) -> Option<ReasoningConfig> {
    let effort = match effort {
        ReasoningEffort::None => return None,
        ReasoningEffort::Minimal => "minimal",
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High | ReasoningEffort::XHigh | ReasoningEffort::Max => "high",
    };
    Some(ReasoningConfig { effort })
}

fn instructions(messages: &[Message]) -> Option<String> {
    let joined = messages
        .iter()
        .filter(|message| message.role == Role::System)
        .filter_map(|message| message.content.as_deref())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    (!joined.is_empty()).then_some(joined)
}

fn message_items(
    message: &Message,
    call_ids: &HashSet<&str>,
    replay: ReplayItem,
) -> Result<Vec<serde_json::Value>, LlmError> {
    match message.role {
        Role::System => Ok(Vec::new()),
        Role::User => Ok(vec![user_item(message)?]),
        Role::Assistant => Ok(assistant_items(message, replay)),
        Role::Tool => tool_output_item(message, call_ids).map(|item| vec![item]),
    }
}

fn user_item(message: &Message) -> Result<serde_json::Value, LlmError> {
    let mut content = Vec::new();
    if let Some(parts) = &message.content_parts {
        for part in parts {
            match part {
                ContentPart::Text { text } => content.push(input_text(text)),
                ContentPart::Image { image_url } => {
                    content.push(input_image(&image_url.url));
                }
            }
        }
    }
    if content.is_empty() {
        let text = message.content.as_deref().unwrap_or_default();
        content.push(input_text(text));
    }
    Ok(serde_json::json!({
        "type": "message",
        "role": "user",
        "content": content,
    }))
}

fn input_text(text: &str) -> serde_json::Value {
    serde_json::json!({ "type": "input_text", "text": text })
}

/// Base64 data URIs and direct URLs both serialize as `input_image` items.
fn input_image(url: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "input_image",
        "image_url": url,
    })
}

fn tool_output_item(
    message: &Message,
    call_ids: &HashSet<&str>,
) -> Result<serde_json::Value, LlmError> {
    let call_id = message
        .tool_call_id
        .as_deref()
        .ok_or_else(|| LlmError::InvalidResponse("tool result is missing tool_call_id".into()))?;
    if !call_ids.contains(call_id) {
        return Err(LlmError::InvalidResponse(format!(
            "tool result references unknown tool call {call_id}"
        )));
    }
    // Responses accepts a string or structured input content for tool output.
    // Keep plain-text results unchanged; image results must carry their bytes
    // (or URL) rather than the agent's display-only placeholder.
    let output = match message
        .content_parts
        .as_deref()
        .filter(|parts| !parts.is_empty())
    {
        Some(parts) => serde_json::Value::Array(
            parts
                .iter()
                .map(|part| match part {
                    ContentPart::Text { text } => input_text(text),
                    ContentPart::Image { image_url } => input_image(&image_url.url),
                })
                .collect(),
        ),
        None => serde_json::Value::String(message.content.clone().unwrap_or_default()),
    };
    Ok(serde_json::json!({
        "type": "function_call_output",
        "call_id": call_id,
        "output": output,
    }))
}

fn wire_tool(tool: &ToolSpec) -> Result<serde_json::Value, LlmError> {
    match tool {
        ToolSpec::Function(tool) => Ok(serde_json::json!({
            "type": "function",
            "name": tool.name,
            "description": tool.description,
            "parameters": tool.parameters,
            "strict": false,
        })),
        ToolSpec::Server(tool) => Ok(serde_json::json!({
            "type": tool.kind,
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Message, RequestOptions, ToolCall, ToolDefinition};

    fn body_for(messages: &[Message]) -> serde_json::Value {
        let options = RequestOptions::default();
        let request = LlmRequest {
            model_id: "gpt-test",
            messages,
            tools: &[],
            options: &options,
            credential: None,
            reasoning_effort: ReasoningEffort::None,
            extensions: crate::Extensions::default(),
        };
        let json = serialize_request(&request).unwrap();
        serde_json::from_str(&json).unwrap()
    }

    fn request_with(
        messages: &[Message],
        tools: &[ToolSpec],
        effort: ReasoningEffort,
    ) -> Result<String, LlmError> {
        let options = RequestOptions::default();
        let request = LlmRequest {
            model_id: "gpt-test",
            messages,
            tools,
            options: &options,
            credential: None,
            reasoning_effort: effort,
            extensions: crate::Extensions::default(),
        };
        serialize_request(&request)
    }

    fn reasoning_item(id: &str, encrypted: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "reasoning",
            "id": id,
            "summary": [],
            "encrypted_content": encrypted,
        })
    }

    #[test]
    fn body_requires_stateless_shape() {
        let messages = [Message::user("hello")];
        let body = body_for(&messages);

        assert_eq!(body["model"], "gpt-test");
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], true);
        assert_eq!(
            body["include"],
            serde_json::json!(["reasoning.encrypted_content"])
        );
        // Stateless requests must not reference prior server-side turns.
        assert!(body.get("previous_response_id").is_none());
        assert!(body.get("conversation").is_none());
        // `tools` is omitted entirely when there are none.
        assert!(body.get("tools").is_none());
        // Effort `None` omits the reasoning block entirely.
        assert!(body.get("reasoning").is_none());
    }

    #[test]
    fn system_prompt_maps_to_instructions() {
        let messages = [Message::system("be terse"), Message::user("hello")];
        let body = body_for(&messages);

        assert_eq!(body["instructions"], "be terse");
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 1);
        assert_eq!(input[0]["type"], "message");
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[0]["content"][0]["type"], "input_text");
        assert_eq!(input[0]["content"][0]["text"], "hello");
    }

    #[test]
    fn assistant_history_replays_with_reasoning_first() {
        let messages = [
            Message::user("hi"),
            Message::assistant_with_reasoning(
                Some("done".into()),
                None,
                vec![reasoning_item("rs_1", "ENC")],
            ),
            Message::user("more"),
        ];
        let body = body_for(&messages);
        let input = body["input"].as_array().unwrap();

        assert_eq!(input.len(), 4);
        assert_eq!(input[1]["type"], "reasoning");
        assert_eq!(input[1]["id"], "rs_1");
        assert_eq!(input[1]["encrypted_content"], "ENC");
        assert_eq!(input[1]["summary"], serde_json::json!([]));
        assert_eq!(input[2]["type"], "message");
        assert_eq!(input[2]["role"], "assistant");
        assert_eq!(input[2]["content"][0]["type"], "output_text");
        assert_eq!(input[2]["content"][0]["text"], "done");
        assert_eq!(input[3]["type"], "message");
        assert_eq!(input[3]["role"], "user");
    }

    #[test]
    fn reasoning_is_dropped_when_it_would_precede_a_user_message() {
        let messages = [
            Message::user("hi"),
            Message::assistant_with_reasoning(None, None, vec![reasoning_item("rs_1", "ENC")]),
            Message::user("more"),
        ];
        let body = body_for(&messages);
        let input = body["input"].as_array().unwrap();

        assert_eq!(input.len(), 2);
        assert_eq!(input[0]["type"], "message");
        assert_eq!(input[1]["type"], "message");
    }

    #[test]
    fn tool_calls_map_to_function_call_items() {
        let messages = [
            Message::user("run it"),
            Message::assistant_with_tool_calls_and_reasoning(
                None,
                vec![ToolCall {
                    id: "call_1".into(),
                    name: "bash".into(),
                    arguments: "{\"command\":\"ls\"}".into(),
                    signature: None,
                }],
                None,
                vec![reasoning_item("rs_1", "ENC")],
            ),
        ];
        let body = body_for(&messages);
        let input = body["input"].as_array().unwrap();

        assert_eq!(input.len(), 3);
        assert_eq!(input[1]["type"], "reasoning");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[2]["call_id"], "call_1");
        assert_eq!(input[2]["name"], "bash");
        // Arguments stay a JSON-encoded string, never parsed into an object.
        assert_eq!(input[2]["arguments"], "{\"command\":\"ls\"}");
    }

    #[test]
    fn tool_results_map_to_function_call_output_items() {
        let messages = [
            Message::user("run it"),
            Message::assistant_with_tool_calls_and_reasoning(
                None,
                vec![ToolCall {
                    id: "call_1".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                    signature: None,
                }],
                None,
                Vec::new(),
            ),
            Message::tool_result("output", "call_1"),
        ];
        let body = body_for(&messages);
        let input = body["input"].as_array().unwrap();

        assert_eq!(input.len(), 3);
        assert_eq!(input[2]["type"], "function_call_output");
        assert_eq!(input[2]["call_id"], "call_1");
        assert_eq!(input[2]["output"], "output");
    }

    #[test]
    fn tool_results_with_parts_preserve_text_and_images() {
        let data_uri = "data:image/png;base64,iVBORw0KGgo=";
        let text = ContentPart::Text {
            text: "Screenshot from the read tool".into(),
        };
        let image = ContentPart::Image {
            image_url: crate::ImageUrl {
                url: data_uri.into(),
            },
        };
        let remote_image = ContentPart::Image {
            image_url: crate::ImageUrl {
                url: "https://example.invalid/a.png".into(),
            },
        };
        for (parts, expected) in [
            (
                vec![image.clone()],
                serde_json::json!([{"type": "input_image", "image_url": data_uri}]),
            ),
            (
                vec![text.clone(), image, remote_image],
                serde_json::json!([
                    {"type": "input_text", "text": "Screenshot from the read tool"},
                    {"type": "input_image", "image_url": data_uri},
                    {"type": "input_image", "image_url": "https://example.invalid/a.png"},
                ]),
            ),
            (
                vec![text],
                serde_json::json!([{"type": "input_text", "text": "Screenshot from the read tool"}]),
            ),
        ] {
            let messages = [
                Message::assistant_with_tool_calls_and_reasoning(
                    None,
                    vec![ToolCall {
                        id: "call_image".into(),
                        name: "read".into(),
                        arguments: "{}".into(),
                        ..Default::default()
                    }],
                    None,
                    Vec::new(),
                ),
                Message::tool_result_with_parts(parts, "call_image"),
            ];
            let body = body_for(&messages);
            assert_eq!(
                body["input"][1],
                serde_json::json!({
                    "type": "function_call_output",
                    "call_id": "call_image",
                    "output": expected,
                })
            );
        }
    }

    #[test]
    fn empty_tool_result_parts_fall_back_to_plain_text() {
        let call_ids = HashSet::from(["call_1"]);
        for content in [Some("output".to_owned()), None] {
            let message = Message {
                content: content.clone(),
                content_parts: Some(Vec::new()),
                ..Message::tool_result("", "call_1")
            };
            let item = tool_output_item(&message, &call_ids).unwrap();
            assert_eq!(item["output"], content.unwrap_or_default());
        }
    }

    /// A tool-calling assistant turn with text must keep the function call
    /// immediately adjacent to its output, so the assistant message goes first.
    /// DeepSeek otherwise reports "No tool output found for tool call".
    #[test]
    fn assistant_text_precedes_calls_keeping_outputs_adjacent() {
        let messages = [
            Message::user("run it"),
            Message::assistant_with_tool_calls_and_reasoning(
                Some("Let me check.".into()),
                vec![ToolCall {
                    id: "call_1".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                    signature: None,
                }],
                None,
                Vec::new(),
            ),
            Message::tool_result("output", "call_1"),
        ];
        let body = body_for(&messages);
        let input = body["input"].as_array().unwrap();

        assert_eq!(input.len(), 4);
        assert_eq!(input[1]["type"], "message");
        assert_eq!(input[1]["role"], "assistant");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[2]["call_id"], "call_1");
        assert_eq!(input[3]["type"], "function_call_output");
        assert_eq!(input[3]["call_id"], "call_1");
    }

    fn text_item(id: &str, phase: &str, text: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "message",
            "id": id,
            "role": "assistant",
            "status": "completed",
            "phase": phase,
            "content": [{"type": "output_text", "text": text, "annotations": []}],
        })
    }

    fn call_item(call_id: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "function_call",
            "id": "fc_1",
            "call_id": call_id,
            "name": "bash",
            "arguments": "{}",
            "status": "completed",
        })
    }

    /// The input items sent for one assistant turn received as `items`.
    fn replayed(
        text: Option<&str>,
        calls: &[&str],
        items: Vec<serde_json::Value>,
    ) -> Vec<serde_json::Value> {
        let calls: Vec<_> = calls
            .iter()
            .map(|id| ToolCall {
                id: (*id).into(),
                name: "bash".into(),
                arguments: "{}".into(),
                signature: None,
            })
            .collect();
        let turn = if calls.is_empty() {
            Message::assistant_with_reasoning(text.map(str::to_owned), None, Vec::new())
        } else {
            Message::assistant_with_tool_calls_and_reasoning(
                text.map(str::to_owned),
                calls,
                None,
                Vec::new(),
            )
        };
        let body = body_for(&[turn.with_output_items(items)]);
        body["input"].as_array().unwrap().clone()
    }

    #[test]
    fn a_turn_replays_in_the_order_it_was_received() {
        let items = vec![
            reasoning_item("rs_1", "ENC1"),
            text_item("msg_1", "commentary", "Looking first."),
            reasoning_item("rs_2", "ENC2"),
            text_item("msg_2", "commentary", "Now editing."),
            call_item("call_1"),
        ];

        let message = |text: &str| {
            serde_json::json!({
                "type": "message",
                "role": "assistant",
                "phase": "commentary",
                "content": [{"type": "output_text", "text": text}],
            })
        };
        assert_eq!(
            replayed(Some("Looking first.Now editing."), &["call_1"], items),
            [
                reasoning_item("rs_1", "ENC1"),
                message("Looking first."),
                reasoning_item("rs_2", "ENC2"),
                message("Now editing."),
                serde_json::json!({
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "bash",
                    "arguments": "{}",
                }),
            ]
        );
    }

    /// Another provider may have run the hosted tool, so its result means
    /// nothing here.
    #[test]
    fn hosted_tool_results_are_left_out_by_default() {
        let items = vec![
            serde_json::json!({"type": "openrouter:web_search", "id": "ws_1", "status": "completed"}),
            text_item("msg_1", "final_answer", "Found it."),
        ];
        let input = replayed(Some("Found it."), &[], items);

        assert_eq!(input.len(), 1);
        assert_eq!(input[0]["phase"], "final_answer");
    }

    /// Not every provider knows the `refusal` content part.
    #[test]
    fn a_refusal_replays_as_plain_text() {
        let refusal = serde_json::json!({
            "type": "message", "id": "msg_1", "role": "assistant",
            "content": [{"type": "refusal", "refusal": "I can't help with that."}],
        });
        let input = replayed(Some("I can't help with that."), &[], vec![refusal]);

        assert_eq!(
            input[0]["content"],
            serde_json::json!([{"type": "output_text", "text": "I can't help with that."}])
        );
    }

    #[test]
    fn a_replayed_turn_never_ends_with_reasoning() {
        let cut_off = vec![
            text_item("msg_1", "commentary", "Looking."),
            reasoning_item("rs_1", "ENC"),
        ];
        let input = replayed(Some("Looking."), &[], cut_off);
        assert_eq!(input.len(), 1);
        assert_eq!(input[0]["type"], "message");

        assert!(replayed(None, &[], vec![reasoning_item("rs_1", "ENC")]).is_empty());
        // An empty message does not count as something to attach it to.
        let blank = vec![
            reasoning_item("rs_1", "ENC"),
            text_item("msg_1", "final_answer", ""),
        ];
        assert!(replayed(None, &[], blank).is_empty());
    }

    #[test]
    fn a_turn_is_rebuilt_when_its_items_do_not_cover_it() {
        let without_call_id = serde_json::json!({"type": "function_call", "id": "call_1", "name": "bash", "arguments": "{}"});
        for items in [
            vec![reasoning_item("rs_1", "ENC"), call_item("call_1")],
            vec![
                reasoning_item("rs_1", "ENC"),
                text_item("msg_1", "commentary", "Checking."),
            ],
            vec![
                reasoning_item("rs_1", "ENC"),
                text_item("msg_1", "commentary", "Checking."),
                without_call_id,
            ],
        ] {
            let input = replayed(Some("Checking."), &["call_1"], items);
            let kinds: Vec<_> = input
                .iter()
                .map(|item| item["type"].as_str().unwrap())
                .collect();

            assert_eq!(kinds, ["reasoning", "message", "function_call"]);
            assert_eq!(input[1]["content"][0]["text"], "Checking.");
            assert_eq!(input[2]["call_id"], "call_1");
        }
    }

    #[test]
    fn unpaired_tool_result_is_an_error() {
        let messages = [Message::tool_result("orphan", "missing_call")];
        let error = request_with(&messages, &[], ReasoningEffort::None).unwrap_err();

        assert!(error.to_string().contains("missing_call"));
    }

    #[test]
    fn function_tools_serialize_with_strict_false() {
        let tools = [ToolSpec::Function(ToolDefinition {
            name: "bash".into(),
            description: "run a command".into(),
            parameters: serde_json::json!({"type": "object"}),
        })];
        let messages = [Message::user("run it")];
        let json = request_with(&messages, &tools, ReasoningEffort::None).unwrap();
        let body: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["name"], "bash");
        assert_eq!(body["tools"][0]["strict"], false);
    }

    #[test]
    fn server_tools_serialize_as_typed_items() {
        let tools = [ToolSpec::Server(crate::ServerTool {
            kind: "openrouter:web_search".into(),
        })];
        let messages = [Message::user("run it")];
        let json = request_with(&messages, &tools, ReasoningEffort::None).unwrap();
        let body: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(body["tools"][0]["type"], "openrouter:web_search");
    }

    #[test]
    fn reasoning_effort_maps_to_reasoning_object() {
        let messages = [Message::user("hi")];
        let json = request_with(&messages, &[], ReasoningEffort::Medium).unwrap();
        let body: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(body["reasoning"]["effort"], "medium");
    }

    #[test]
    fn default_codec_keeps_gateway_fields_out_of_the_body() {
        // ChatGPT rejects OpenRouter-specific fields.
        let mut extensions = crate::Extensions::default();
        extensions.insert(crate::SessionId("s-1".into()));
        extensions.insert(crate::OpenRouterOptions {
            only: vec!["azure".into()],
        });
        let options = RequestOptions {
            temperature: Some(0.7),
            max_tokens: Some(256),
            cache_control: Some(crate::PromptCacheControl::one_hour()),
        };
        let request = LlmRequest {
            model_id: "gpt-test",
            messages: &[Message::user("hi")],
            tools: &[],
            options: &options,
            credential: None,
            reasoning_effort: ReasoningEffort::None,
            extensions,
        };
        let body: serde_json::Value =
            serde_json::from_str(&DefaultResponsesCodec.request(&request).unwrap()).unwrap();

        for field in [
            "provider",
            "session_id",
            "prompt_cache_key",
            "cache_control",
            "temperature",
            "max_output_tokens",
        ] {
            assert!(
                body.get(field).is_none(),
                "{field} must stay out of the canonical body"
            );
        }
    }

    #[test]
    fn user_images_serialize_as_input_image_items() {
        let data_uri = "data:image/png;base64,iVBORw0KGgo=";
        let messages = [Message::user_with_parts(vec![
            ContentPart::Text {
                text: "What's in this image?".into(),
            },
            ContentPart::Image {
                image_url: crate::ImageUrl {
                    url: "https://example.invalid/a.png".into(),
                },
            },
            ContentPart::Image {
                image_url: crate::ImageUrl {
                    url: data_uri.into(),
                },
            },
        ])];
        let body = body_for(&messages);
        let input = body["input"].as_array().unwrap();

        assert_eq!(input.len(), 1);
        let content = input[0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 3);
        assert_eq!(content[0]["type"], "input_text");
        assert_eq!(content[0]["text"], "What's in this image?");
        assert_eq!(content[1]["type"], "input_image");
        assert_eq!(content[1]["image_url"], "https://example.invalid/a.png");
        assert_eq!(content[2]["type"], "input_image");
        assert_eq!(content[2]["image_url"], data_uri);
    }
}
