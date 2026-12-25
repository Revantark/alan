//! What the main agent gets back from a subagent.

use serde::{Deserialize, Serialize};

/// How a subagent's work ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentOutcome {
    Finished,
    /// It used up its tool rounds. A message lets it continue.
    Unfinished,
    Failed(String),
    Stopped,
}

/// The last words of a subagent, delivered to the main agent by itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentReport {
    pub name: String,
    pub outcome: SubagentOutcome,
    /// What the subagent wrote. After anything but `Finished` this is only as
    /// far as it got, and it may be empty.
    pub text: String,
}

impl SubagentReport {
    /// The report as the main agent's model reads it.
    pub(crate) fn to_prompt(&self) -> String {
        let status = match &self.outcome {
            SubagentOutcome::Finished => "finished".to_owned(),
            SubagentOutcome::Unfinished => {
                "not finished: it used up its tool rounds. Message it to let it continue."
                    .to_owned()
            }
            SubagentOutcome::Failed(error) => format!("failed: {error}"),
            SubagentOutcome::Stopped => "stopped before it finished".to_owned(),
        };
        let text = match self.text.trim() {
            "" => "(it wrote nothing)",
            text => text,
        };
        format!(
            "<subagent_report name=\"{}\">\nStatus: {status}\n\n{text}\n</subagent_report>",
            self.name
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(outcome: SubagentOutcome, text: &str) -> String {
        SubagentReport {
            name: "scout".into(),
            outcome,
            text: text.into(),
        }
        .to_prompt()
    }

    #[test]
    fn a_report_names_the_subagent_and_says_how_it_went() {
        assert_eq!(
            report(SubagentOutcome::Finished, "Three callers.\n"),
            "<subagent_report name=\"scout\">\nStatus: finished\n\nThree callers.\n</subagent_report>"
        );
        assert!(report(SubagentOutcome::Unfinished, "").contains("Message it to let it continue"));
        assert!(
            report(SubagentOutcome::Failed("HTTP 500".into()), "").contains("failed: HTTP 500")
        );
        assert!(report(SubagentOutcome::Stopped, "").contains("stopped before it finished"));
    }

    #[test]
    fn a_report_without_text_says_so() {
        assert!(report(SubagentOutcome::Finished, " \n").contains("(it wrote nothing)"));
    }
}
