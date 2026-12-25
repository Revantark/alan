//! How tool calls are presented, independent of any frontend.
//!
//! Consecutive tool calls form a [`ToolRun`], which a frontend shows as one
//! line instead of listing the calls. The transcript's entries stay the single
//! source of truth; a run is only a view over them.

use super::chat::{Entry, ToolStatus};
use serde_json::Value;

/// One tool call inside a run.
#[derive(Debug, Clone, Copy)]
pub struct ToolStep<'a> {
    title: Option<&'a str>,
    name: &'a str,
    arguments: &'a str,
    pub output: &'a str,
    pub status: &'a ToolStatus,
}

/// One or more tool calls with nothing to read between them.
#[derive(Debug, Clone)]
pub struct ToolRun<'a> {
    steps: Vec<ToolStep<'a>>,
    live: bool,
}

impl ToolStep<'_> {
    /// What this call is for: the model's title, or the start of the command
    /// when it wrote none.
    pub fn label(&self) -> String {
        match self.title {
            Some(title) => title.to_owned(),
            None => first_line(&self.command()).to_owned(),
        }
    }

    /// What this call really runs. May span several lines.
    pub fn command(&self) -> String {
        describe_call(self.name, self.arguments)
    }
}

impl<'a> ToolRun<'a> {
    /// `entries` is one run, as measured by [`run_length`]. A run is `live`
    /// while the agent may still add calls to it.
    pub fn new(entries: &'a [Entry], live: bool) -> Self {
        let steps = entries.iter().filter_map(step).collect();
        Self { steps, live }
    }

    pub fn steps(&self) -> &[ToolStep<'a>] {
        &self.steps
    }

    /// The latest call while the run is live, then how many there were. A
    /// single call keeps its label, which says more than "Ran 1 tool".
    pub fn headline(&self) -> String {
        match self.steps.as_slice() {
            [.., last] if self.live || self.steps.len() == 1 => last.label(),
            steps => format!("Ran {} tools", steps.len()),
        }
    }

    /// How the latest call went, which is how the run is going.
    pub fn status(&self) -> Option<&'a ToolStatus> {
        self.steps.last().map(|step| step.status)
    }
}

/// How many of the leading `entries` belong to one run; zero when they do not
/// start with a tool call.
pub fn run_length(entries: &[Entry]) -> usize {
    if !matches!(entries.first(), Some(Entry::ToolCall { .. })) {
        return 0;
    }
    entries
        .iter()
        .take_while(|entry| matches!(entry, Entry::ToolCall { .. }) || is_blank(entry))
        .count()
}

/// Model output with nothing to read in it. An empty response is not blank: it
/// is shown as "(empty response)".
fn is_blank(entry: &Entry) -> bool {
    match entry {
        Entry::Reasoning(text) | Entry::Response(text) => {
            !text.is_empty() && text.trim().is_empty()
        }
        _ => false,
    }
}

fn step(entry: &Entry) -> Option<ToolStep<'_>> {
    let Entry::ToolCall {
        name,
        title,
        arguments,
        output,
        status,
        ..
    } = entry
    else {
        return None;
    };
    Some(ToolStep {
        title: title.as_deref(),
        name,
        arguments,
        output,
        status,
    })
}

/// A call as text a person can check before allowing it, so nothing is left
/// out: arguments that do not have the expected shape are shown as they are,
/// and characters a terminal would drop are spelled out.
pub fn describe_call(name: &str, arguments: &str) -> String {
    let call =
        describe_known_call(name, arguments).unwrap_or_else(|| format!("{name}: {arguments}"));
    spell_out_invisible(&call)
}

fn spell_out_invisible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' => out.push(c),
            '\t' => out.push_str("    "),
            c if agent::is_invisible(c) => out.extend(c.escape_unicode()),
            c => out.push(c),
        }
    }
    out
}

fn describe_known_call(name: &str, arguments: &str) -> Option<String> {
    let arguments: Value = serde_json::from_str(arguments).ok()?;
    let text = |field: &str| arguments.get(field).and_then(Value::as_str);

    match name {
        "bash" => Some(format!("$ {}", text("command")?)),
        "read" => Some(format!("read: {}", text("path")?)),
        "write" => {
            let mut lines = vec![format!("write: {}", text("path")?)];
            lines.extend(text("content")?.lines().map(|line| format!("+ {line}")));
            Some(lines.join("\n"))
        }
        "edit" => {
            let mut lines = vec![format!("edit: {}", text("path")?)];
            lines.extend(text("old_text")?.lines().map(|line| format!("- {line}")));
            lines.extend(text("new_text")?.lines().map(|line| format!("+ {line}")));
            Some(lines.join("\n"))
        }
        _ => None,
    }
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool(title: Option<&str>, status: ToolStatus) -> Entry {
        Entry::ToolCall {
            id: "call".into(),
            name: "bash".into(),
            title: title.map(str::to_owned),
            arguments: json!({"command": "docker ps", "kind": "read"}).to_string(),
            output: String::new(),
            status,
        }
    }

    fn done(title: &str) -> Entry {
        tool(Some(title), ToolStatus::Completed)
    }

    #[test]
    fn consecutive_calls_form_one_run() {
        let entries = [done("one"), done("two"), Entry::Response("text".into())];

        assert_eq!(run_length(&entries), 2);
        assert_eq!(run_length(&entries[2..]), 0);
        assert_eq!(run_length(&[]), 0);
    }

    #[test]
    fn anything_readable_ends_a_run() {
        for next in [
            Entry::Reasoning("thinking".into()),
            Entry::Response("text".into()),
            Entry::Prompt("steer".into()),
            Entry::Info("switched model".into()),
            Entry::Error("boom".into()),
            Entry::SubagentReport(agent::SubagentReport {
                name: "scout".into(),
                outcome: agent::SubagentOutcome::Finished,
                text: "done".into(),
            }),
            // Rendered as "(empty response)".
            Entry::Response(String::new()),
        ] {
            let entries = [done("one"), next.clone(), done("two")];
            assert_eq!(run_length(&entries), 1, "{next:?}");
        }
    }

    /// Several models emit a bare newline before each tool call.
    #[test]
    fn whitespace_between_calls_does_not_split_a_run() {
        let entries = [
            done("one"),
            Entry::Reasoning("\n".into()),
            Entry::Response("\n\n".into()),
            done("two"),
        ];

        assert_eq!(run_length(&entries), 4);
        assert_eq!(ToolRun::new(&entries, false).steps().len(), 2);
    }

    #[test]
    fn a_live_run_shows_what_its_latest_call_is_doing() {
        let entries = [done("one"), tool(Some("two"), ToolStatus::Running)];

        assert_eq!(ToolRun::new(&entries[..1], true).headline(), "one");
        assert_eq!(ToolRun::new(&entries, true).headline(), "two");
    }

    #[test]
    fn a_finished_run_of_several_calls_shows_only_the_count() {
        let entries = [
            done("one"),
            tool(Some("two"), ToolStatus::Failed("no".into())),
            done("three"),
        ];

        assert_eq!(ToolRun::new(&entries, false).headline(), "Ran 3 tools");
    }

    #[test]
    fn a_finished_single_call_keeps_its_title() {
        assert_eq!(ToolRun::new(&[done("one")], false).headline(), "one");
    }

    #[test]
    fn a_call_without_a_title_is_labelled_by_its_command() {
        let entry = [tool(None, ToolStatus::Completed)];
        assert_eq!(ToolRun::new(&entry, false).headline(), "$ docker ps");
    }

    #[test]
    fn a_fallback_label_is_only_the_first_line_of_the_command() {
        let entry = [Entry::ToolCall {
            id: "call".into(),
            name: "bash".into(),
            title: None,
            arguments: json!({"command": "cd web\nnpm test"}).to_string(),
            output: String::new(),
            status: ToolStatus::Completed,
        }];
        let run = ToolRun::new(&entry, false);

        assert_eq!(run.steps()[0].label(), "$ cd web");
        assert_eq!(run.steps()[0].command(), "$ cd web\nnpm test");
    }

    #[test]
    fn calls_are_described_by_what_they_act_on() {
        let bash = json!({"command": "ls -a", "kind": "read"}).to_string();
        assert_eq!(describe_call("bash", &bash), "$ ls -a");

        let path = json!({"path": "src/main.rs", "content": "x"}).to_string();
        assert_eq!(describe_call("read", &path), "read: src/main.rs");

        let query = json!({"query": "rust"}).to_string();
        assert_eq!(
            describe_call("web_search", &query),
            r#"web_search: {"query":"rust"}"#
        );
    }

    /// Writes and edits are approved from this text, so they name the file first
    /// and then show everything that will end up in it.
    #[test]
    fn a_write_shows_the_file_and_its_content() {
        let write = json!({"path": "~/.zshrc", "content": "one\n\ntwo\n"});

        assert_eq!(
            describe_call("write", &write.to_string()),
            "write: ~/.zshrc\n+ one\n+ \n+ two"
        );
    }

    /// The terminal would drop these characters, and what is shown would not
    /// be what runs.
    #[test]
    fn invisible_characters_are_shown() {
        let bash = |command: &str| describe_call("bash", &json!({"command": command}).to_string());

        assert_eq!(bash("rm\t-rf\t/tmp/x"), "$ rm    -rf    /tmp/x");
        assert_eq!(bash("echo a\rb"), "$ echo a\\u{d}b");
        assert_eq!(bash("echo \u{1b}[8mhidden"), "$ echo \\u{1b}[8mhidden");
        assert_eq!(bash("echo \u{202e}fdp.exe"), "$ echo \\u{202e}fdp.exe");
        assert_eq!(bash("ls\u{200b} -a\npwd"), "$ ls\\u{200b} -a\npwd");
        assert_eq!(bash("echo é 界 👩\u{200d}👧"), "$ echo é 界 👩\u{200d}👧");
    }

    #[test]
    fn an_edit_shows_the_file_and_the_change() {
        let edit = json!({"path": "a.rs", "old_text": "one\ntwo", "new_text": "three"});

        assert_eq!(
            describe_call("edit", &edit.to_string()),
            "edit: a.rs\n- one\n- two\n+ three"
        );
    }

    /// Something always has to be shown: a permission prompt with nothing in
    /// it would be approved blind.
    #[test]
    fn unexpected_arguments_are_shown_as_they_are() {
        assert_eq!(describe_call("bash", "{oops"), "bash: {oops");
        assert_eq!(describe_call("bash", "{}"), "bash: {}");
        assert_eq!(
            describe_call("read", r#"{"path":1}"#),
            r#"read: {"path":1}"#
        );
        assert_eq!(
            describe_call("edit", r#"{"path":"a.rs"}"#),
            r#"edit: {"path":"a.rs"}"#
        );
    }
}
