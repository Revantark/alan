//! The one-line title the model writes for each tool call.
//!
//! The UI shows this title instead of the call itself. Tools do not know it
//! exists: [`request_title`] adds the field to every function tool's schema on
//! the way to the model, and [`split_title`] takes it out of the arguments on
//! the way back, before the call is authorized or run.

use crate::display::is_invisible;
use llm::{ToolCall, ToolSpec};
use serde_json::{Value, json};

/// Reserved argument name; no tool may use it for its own arguments.
const TITLE_FIELD: &str = "call_title";

const TITLE_DESCRIPTION: &str = "One short sentence telling the user what this call is for, \
     in the present tense, e.g. \"checking if docker is installed\". Describe the purpose, \
     not the command.";

/// Make the title a required argument of a function tool. A server tool has no
/// schema to extend, so it is returned as it is.
pub(crate) fn request_title(tool: ToolSpec) -> ToolSpec {
    let ToolSpec::Function(mut definition) = tool else {
        return tool;
    };
    if let Value::Object(schema) = &mut definition.parameters {
        if let Value::Object(properties) = schema.entry("properties").or_insert_with(|| json!({})) {
            properties.insert(
                TITLE_FIELD.to_owned(),
                json!({"type": "string", "description": TITLE_DESCRIPTION}),
            );
        }
        if let Value::Array(required) = schema.entry("required").or_insert_with(|| json!([])) {
            required.push(json!(TITLE_FIELD));
        }
    }
    ToolSpec::Function(definition)
}

/// Separate the model's title from the call a tool should run.
///
/// The arguments come back untouched when they carry no title: models may skip
/// the field, and sessions saved before it existed never had it.
pub fn split_title(call: &ToolCall) -> (Option<String>, ToolCall) {
    let mut call = call.clone();
    let Ok(Value::Object(mut arguments)) = serde_json::from_str(&call.arguments) else {
        return (None, call);
    };
    let Some(title) = arguments.remove(TITLE_FIELD) else {
        return (None, call);
    };
    call.arguments = Value::Object(arguments).to_string();
    (title.as_str().and_then(clean_title), call)
}

/// Titles are model output shown in a terminal, so keep them to one line of
/// visible text. One without a letter or digit says nothing about the call.
fn clean_title(title: &str) -> Option<String> {
    let line = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let line: String = line.chars().filter(|c| !is_invisible(*c)).collect();
    line.contains(char::is_alphanumeric).then_some(line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use llm::{ServerTool, ToolDefinition};

    fn call(arguments: &str) -> ToolCall {
        ToolCall {
            id: "call-1".into(),
            name: "bash".into(),
            arguments: arguments.into(),
            signature: Some("sig".into()),
        }
    }

    fn requested(parameters: Value) -> Value {
        let spec = request_title(ToolSpec::Function(ToolDefinition {
            name: "bash".into(),
            description: "Run a command".into(),
            parameters,
        }));
        match spec {
            ToolSpec::Function(definition) => definition.parameters,
            ToolSpec::Server(_) => panic!("a function tool must stay one"),
        }
    }

    #[test]
    fn a_function_tool_must_supply_a_title() {
        let schema = requested(json!({
            "type": "object",
            "properties": {"command": {"type": "string"}},
            "required": ["command"]
        }));

        assert_eq!(schema["properties"]["command"], json!({"type": "string"}));
        assert_eq!(schema["properties"][TITLE_FIELD]["type"], "string");
        assert_eq!(schema["required"], json!(["command", TITLE_FIELD]));
    }

    #[test]
    fn a_tool_without_parameters_still_gets_the_title() {
        let schema = requested(json!({"type": "object"}));

        assert_eq!(schema["properties"][TITLE_FIELD]["type"], "string");
        assert_eq!(schema["required"], json!([TITLE_FIELD]));
    }

    #[test]
    fn a_server_tool_is_left_alone() {
        let tool = ToolSpec::Server(ServerTool {
            kind: "web_search".into(),
        });

        assert_eq!(request_title(tool.clone()), tool);
    }

    /// The field name is reserved: a tool that used it for its own argument
    /// would lose that argument before it ran.
    #[test]
    fn no_built_in_tool_uses_the_reserved_field() {
        for tool in crate::default_tools() {
            let ToolSpec::Function(definition) = tool.spec() else {
                continue;
            };
            assert!(
                definition.parameters["properties"][TITLE_FIELD].is_null(),
                "{} uses {TITLE_FIELD}",
                definition.name
            );
        }
    }

    #[test]
    fn splitting_separates_the_title_from_the_tool_arguments() {
        let (title, call) = split_title(&call(
            r#"{"call_title":"listing files","command":"ls","kind":"read"}"#,
        ));

        assert_eq!(title.as_deref(), Some("listing files"));
        assert_eq!(
            serde_json::from_str::<Value>(&call.arguments).unwrap(),
            json!({"command": "ls", "kind": "read"})
        );
        assert_eq!(call.id, "call-1");
        assert_eq!(call.name, "bash");
        assert_eq!(call.signature.as_deref(), Some("sig"));
    }

    /// Old sessions and models that skip the field. Byte-for-byte, so grants
    /// saved for these arguments keep matching.
    #[test]
    fn arguments_without_a_title_are_returned_untouched() {
        for arguments in [r#"{ "command" : "ls" }"#, "{not json", "[1]", ""] {
            let (title, split) = split_title(&call(arguments));

            assert_eq!(title, None, "{arguments:?}");
            assert_eq!(split.arguments, arguments);
        }
    }

    #[test]
    fn an_unusable_title_is_dropped_but_never_reaches_the_tool() {
        for title in [json!(""), json!("  \n "), json!(42), json!(null)] {
            let arguments = json!({"call_title": title, "command": "ls"}).to_string();
            let (title, split) = split_title(&call(&arguments));

            assert_eq!(title, None, "{arguments}");
            assert_eq!(split.arguments, r#"{"command":"ls"}"#);
        }
    }

    #[test]
    fn a_title_becomes_one_clean_line() {
        let arguments = json!({"call_title": " reading\n\tthe \u{1b}[31mlogs\u{7} "}).to_string();
        let (title, _) = split_title(&call(&arguments));

        assert_eq!(title.as_deref(), Some("reading the [31mlogs"));

        // Invisible and text-reordering characters.
        let arguments = json!({"call_title": "\u{202e}reading\u{200b} logs\u{feff}"}).to_string();
        let (title, _) = split_title(&call(&arguments));
        assert_eq!(title.as_deref(), Some("reading logs"));
    }

    #[test]
    fn a_title_with_nothing_to_read_counts_as_missing() {
        for title in ["\u{200b}", "\u{200d}", "...", "\u{1b}"] {
            let arguments = json!({"call_title": title}).to_string();
            assert_eq!(split_title(&call(&arguments)).0, None, "{title:?}");
        }
        let arguments = json!({"call_title": "検査中"}).to_string();
        let (title, _) = split_title(&call(&arguments));
        assert_eq!(title.as_deref(), Some("検査中"));
    }
}
