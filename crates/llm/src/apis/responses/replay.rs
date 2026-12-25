//! Turns a stored assistant turn back into request input.

use crate::{ContentPart, Message};
use serde_json::{Value, json};

/// The form in which an output item is sent back, or `None` to leave it out.
pub(super) type ReplayItem = fn(&Value) -> Option<Value>;

/// Input items for an assistant turn: its output items as they were received,
/// or a reconstruction when there are none to rely on.
pub(super) fn assistant_items(message: &Message, replay: ReplayItem) -> Vec<Value> {
    let mut items: Vec<Value> = match &message.output_items {
        Some(items) if cover_turn(items, message) => items
            .iter()
            .filter(|item| !is_blank_message(item))
            .filter_map(replay)
            .collect(),
        _ => rebuilt_items(message),
    };
    // The backend rejects (HTTP 400) a reasoning item directly before the next
    // user message. Nothing follows these, so there is nothing to keep them for.
    while items.last().is_some_and(|item| is_kind(item, "reasoning")) {
        items.pop();
    }
    items
}

pub(super) fn verbatim_item(item: &Value) -> Option<Value> {
    Some(item.clone())
}

/// An item any Responses provider accepts. A session can move between
/// providers, so this leaves out what only the sender understands: ids of
/// messages and calls, and the results of hosted tools. Reasoning stays as it
/// is, `encrypted_content` included.
pub(super) fn portable_item(item: &Value) -> Option<Value> {
    match item["type"].as_str()? {
        "reasoning" => Some(item.clone()),
        "message" => Some(portable_message(item)),
        "function_call" => Some(json!({
            "type": "function_call",
            "call_id": item["call_id"],
            "name": item["name"],
            "arguments": item["arguments"],
        })),
        _ => None,
    }
}

fn portable_message(item: &Value) -> Value {
    let content: Vec<Value> = parts(item)
        .filter_map(|part| match part["type"].as_str()? {
            "output_text" => Some(&part["text"]),
            // Not every provider knows this content part.
            "refusal" => Some(&part["refusal"]),
            _ => None,
        })
        .map(|text| json!({"type": "output_text", "text": text}))
        .collect();
    let mut message = json!({
        "type": "message",
        "role": "assistant",
        "content": content,
    });
    if let Some(phase) = item["phase"].as_str() {
        message["phase"] = phase.into();
    }
    message
}

/// Whether `items` hold everything the turn is known to contain. A server may
/// leave out some items, and a call without its item would orphan its output.
fn cover_turn(items: &[Value], message: &Message) -> bool {
    let calls = message.tool_calls.as_deref().unwrap_or_default();
    let has_call = |id: &str| {
        items.iter().any(|item| {
            is_kind(item, "function_call")
                && item["call_id"] == id
                && item["name"].is_string()
                && item["arguments"].is_string()
        })
    };
    let call_items = items
        .iter()
        .filter(|item| is_kind(item, "function_call"))
        .count();
    let has_message = items
        .iter()
        .any(|item| is_kind(item, "message") && !is_blank_message(item));

    call_items == calls.len()
        && calls.iter().all(|call| has_call(&call.id))
        && (has_message || message_text(message).is_none())
}

/// Reasoning items, then the text as one message, then function calls.
/// Reasoning entries that are not Responses items (e.g. summaries captured
/// from other providers) are skipped.
fn rebuilt_items(message: &Message) -> Vec<Value> {
    let mut items: Vec<Value> = message
        .reasoning_details
        .iter()
        .chain(&message.output_items)
        .flatten()
        .filter(|item| is_kind(item, "reasoning"))
        .cloned()
        .collect();
    if let Some(text) = message_text(message) {
        items.push(json!({
            "type": "message",
            "role": "assistant",
            "content": [{ "type": "output_text", "text": text }],
        }));
    }
    for call in message.tool_calls.as_deref().unwrap_or_default() {
        items.push(json!({
            "type": "function_call",
            "call_id": call.id,
            "name": call.name,
            "arguments": call.arguments,
        }));
    }
    items
}

fn message_text(message: &Message) -> Option<String> {
    if let Some(parts) = &message.content_parts {
        let joined = parts
            .iter()
            .filter_map(|part| match part {
                ContentPart::Text { text } => Some(text.as_str()),
                ContentPart::Image { .. } => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        return (!joined.is_empty()).then_some(joined);
    }
    message
        .content
        .as_deref()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// A message without any text. Some backends reject empty text.
fn is_blank_message(item: &Value) -> bool {
    let has_text = |value: &Value| value.as_str().is_some_and(|text| !text.is_empty());
    is_kind(item, "message")
        && !parts(item).any(|part| has_text(&part["text"]) || has_text(&part["refusal"]))
}

fn parts(item: &Value) -> impl Iterator<Item = &Value> {
    item["content"].as_array().into_iter().flatten()
}

fn is_kind(item: &Value, kind: &str) -> bool {
    item["type"] == kind
}
