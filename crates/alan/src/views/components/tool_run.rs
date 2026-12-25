//! Draws a [`ToolRun`]: one line, plus every call underneath when opened.

use super::text::{truncate_single_line, wrap_text};
use crate::core::chat::ToolStatus;
use crate::core::tool_display::{ToolRun, ToolStep};
use crate::views::theme;
use agent::{SubagentOutcome, SubagentReport};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use std::time::Duration;

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SPINNER_FRAME: Duration = Duration::from_millis(80);

/// The span of a marked line that holds its spinner, tick or cross.
const MARK_SPAN: usize = 1;

/// A mark and the space after it; details line up with the text behind it.
const MARK_WIDTH: usize = 2;

/// The lines of one run. A spinner has to turn without wrapping anything
/// again, so its lines are listed for [`draw_spinner`] to repaint.
#[derive(Debug, Default)]
pub(super) struct RunLines {
    pub lines: Vec<Line<'static>>,
    pub spinning: Vec<usize>,
}

impl RunLines {
    /// A line with a mark in front, cut to fit. Returns the text it shows.
    fn push_marked(
        &mut self,
        status: &ToolStatus,
        text: &str,
        indent: usize,
        width: usize,
    ) -> String {
        let (mark, mark_color) = match status {
            ToolStatus::Running => (SPINNER[0], theme::TOOL_RUNNING_FG),
            ToolStatus::Completed => ("✓", theme::TOOL_DONE_FG),
            ToolStatus::Failed(_) => ("✗", theme::TOOL_ERROR_FG),
        };
        if matches!(status, ToolStatus::Running) {
            self.spinning.push(self.lines.len());
        }

        let shown = truncate_single_line(text, room(indent + MARK_WIDTH, width));
        self.lines.push(Line::from(vec![
            Span::raw(" ".repeat(theme::CHAT_PADDING + indent)),
            Span::styled(mark, Style::default().fg(mark_color)),
            Span::styled(format!(" {shown}"), Style::default().fg(theme::TOOL_FG)),
        ]));
        shown
    }

    fn push_text(&mut self, text: &str, color: Color, indent: usize, width: usize) {
        let padding = " ".repeat(theme::CHAT_PADDING + indent);
        for line in wrap_text(text, room(indent, width)) {
            self.lines.push(Line::from(Span::styled(
                format!("{padding}{line}"),
                Style::default().fg(color),
            )));
        }
    }

    /// What a call ran and what came back. The command is left out when
    /// `shown` already says all of it.
    fn push_details(&mut self, step: &ToolStep<'_>, shown: &str, indent: usize, width: usize) {
        let command = step.command();
        if command != shown {
            self.push_text(&command, theme::TOOL_FG, indent, width);
        }
        match step.status {
            ToolStatus::Running => {}
            ToolStatus::Failed(error) => {
                self.push_text(error, theme::TOOL_ERROR_FG, indent, width);
            }
            ToolStatus::Completed if step.output.is_empty() => {
                self.push_text("(no output)", theme::MUTED_FG, indent, width);
            }
            ToolStatus::Completed => {
                self.push_text(step.output, theme::MUTED_FG, indent, width);
            }
        }
    }
}

/// Cells left for text at `indent`, inside the chat's padding on both sides.
fn room(indent: usize, width: usize) -> usize {
    width
        .saturating_sub(theme::CHAT_PADDING * 2 + indent)
        .max(1)
}

pub(super) fn run_lines(run: &ToolRun<'_>, open: bool, width: usize) -> RunLines {
    let mut drawn = RunLines::default();
    let Some(status) = run.status() else {
        return drawn;
    };
    let headline = drawn.push_marked(status, &run.headline(), 0, width);
    if !open {
        return drawn;
    }

    match run.steps() {
        [only] => drawn.push_details(only, &headline, MARK_WIDTH, width),
        steps => {
            for step in steps {
                let label = drawn.push_marked(step.status, &step.label(), MARK_WIDTH, width);
                drawn.push_details(step, &label, MARK_WIDTH * 2, width);
            }
        }
    }
    drawn
}

/// The report of a subagent, drawn like a tool call: how it went, and what it
/// said when opened.
pub(super) fn report_lines(
    report: &SubagentReport,
    open: bool,
    width: usize,
) -> Vec<Line<'static>> {
    let name = &report.name;
    let failed = |reason: &str| ToolStatus::Failed(reason.to_owned());
    let (status, headline) = match &report.outcome {
        SubagentOutcome::Finished => (ToolStatus::Completed, format!("{name} finished")),
        SubagentOutcome::Unfinished => (
            failed("unfinished"),
            format!("{name} used up its tool rounds before it was finished"),
        ),
        SubagentOutcome::Failed(error) => (failed(error), format!("{name} failed: {error}")),
        SubagentOutcome::Stopped => (failed("stopped"), format!("{name} was stopped")),
    };
    let mut drawn = RunLines::default();
    drawn.push_marked(&status, &headline, 0, width);
    if open {
        let text = match report.text.trim() {
            "" => "(it wrote nothing)",
            text => text,
        };
        drawn.push_text(text, theme::MUTED_FG, MARK_WIDTH, width);
    }
    drawn.lines
}

/// The spinner after turning for `elapsed`.
pub(super) fn spinner_frame(elapsed: Duration) -> &'static str {
    let turns = elapsed.as_millis() / SPINNER_FRAME.as_millis();
    SPINNER[(turns % SPINNER.len() as u128) as usize]
}

/// Repaint the mark of a line listed in [`RunLines::spinning`].
pub(super) fn draw_spinner(line: &mut Line<'static>, frame: &'static str) {
    if let Some(mark) = line.spans.get_mut(MARK_SPAN) {
        mark.content = frame.into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::Entry;
    use serde_json::json;

    fn tool(title: Option<&str>, command: &str, output: &str, status: ToolStatus) -> Entry {
        Entry::ToolCall {
            id: "call".into(),
            name: "bash".into(),
            title: title.map(str::to_owned),
            arguments: json!({"command": command}).to_string(),
            output: output.into(),
            status,
        }
    }

    fn done(title: &str) -> Entry {
        tool(Some(title), "ls", "a.txt", ToolStatus::Completed)
    }

    fn failed(title: &str) -> Entry {
        tool(
            Some(title),
            "ls",
            "",
            ToolStatus::Failed("no such file".into()),
        )
    }

    fn running(title: &str) -> Entry {
        tool(Some(title), "ls", "", ToolStatus::Running)
    }

    fn text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    fn draw(entries: &[Entry], live: bool, open: bool, width: usize) -> Vec<String> {
        run_lines(&ToolRun::new(entries, live), open, width)
            .lines
            .iter()
            .map(text)
            .collect()
    }

    fn mark(entries: &[Entry], live: bool) -> (String, Option<Color>) {
        let drawn = run_lines(&ToolRun::new(entries, live), false, 80);
        let span = &drawn.lines[0].spans[MARK_SPAN];
        (span.content.to_string(), span.style.fg)
    }

    #[test]
    fn a_closed_run_is_one_line_however_many_calls_it_has() {
        let entries = [done("one"), done("two"), done("three")];

        assert_eq!(draw(&entries, true, false, 80), ["   ✓ three"]);
        assert_eq!(draw(&entries, false, false, 80), ["   ✓ Ran 3 tools"]);
    }

    #[test]
    fn the_mark_shows_how_the_latest_call_went() {
        let ok = ("✓".to_owned(), Some(theme::TOOL_DONE_FG));
        let bad = ("✗".to_owned(), Some(theme::TOOL_ERROR_FG));

        assert_eq!(mark(&[done("one")], false), ok);
        assert_eq!(mark(&[failed("one")], false), bad);
        assert_eq!(mark(&[failed("one"), done("two")], false), ok);
        assert_eq!(mark(&[done("one"), failed("two")], false), bad);
    }

    #[test]
    fn only_a_running_call_spins() {
        let drawn = run_lines(&ToolRun::new(&[done("a"), running("b")], true), false, 80);
        assert_eq!(drawn.spinning, [0]);

        let drawn = run_lines(&ToolRun::new(&[done("a")], true), false, 80);
        assert!(drawn.spinning.is_empty());
    }

    #[test]
    fn turning_the_spinner_changes_only_the_mark() {
        let entry = [running("listing files")];
        let mut line = run_lines(&ToolRun::new(&entry, true), false, 80)
            .lines
            .remove(0);
        let width = line.width();

        draw_spinner(&mut line, "⠧");

        assert_eq!(text(&line), "   ⠧ listing files");
        assert_eq!(line.width(), width);
    }

    #[test]
    fn the_spinner_keeps_turning() {
        assert_eq!(spinner_frame(Duration::ZERO), "⠋");
        assert_eq!(spinner_frame(Duration::from_millis(80)), "⠙");
        assert_eq!(spinner_frame(Duration::from_millis(800)), "⠋");
    }

    #[test]
    fn a_long_title_is_cut_to_one_line_inside_the_padding() {
        for title in ["checking every single file", "検査中のファイルを確認する"] {
            let lines = draw(&[done(title)], false, false, 20);

            assert_eq!(lines.len(), 1);
            assert!(lines[0].ends_with('…'), "{lines:?}");
            assert!(Line::from(lines[0].as_str()).width() <= 20 - theme::CHAT_PADDING);
        }
    }

    #[test]
    fn opening_a_run_lists_every_call_under_the_same_headline() {
        let entries = [
            tool(
                Some("one"),
                "ls\npwd",
                "a.txt\nb.txt",
                ToolStatus::Completed,
            ),
            failed("two"),
            tool(Some("three"), "true", "", ToolStatus::Completed),
        ];

        assert_eq!(
            draw(&entries, false, true, 80),
            [
                "   ✓ Ran 3 tools",
                "     ✓ one",
                "       $ ls",
                "       pwd",
                "       a.txt",
                "       b.txt",
                "     ✗ two",
                "       $ ls",
                "       no such file",
                "     ✓ three",
                "       $ true",
                "       (no output)",
            ]
        );
    }

    #[test]
    fn opening_a_single_call_does_not_repeat_its_title() {
        assert_eq!(
            draw(&[done("listing files")], false, true, 80),
            ["   ✓ listing files", "     $ ls", "     a.txt"]
        );
    }

    #[test]
    fn opening_an_untitled_call_does_not_repeat_its_command() {
        let entry = [tool(None, "ls", "a.txt", ToolStatus::Completed)];
        assert_eq!(draw(&entry, false, true, 80), ["   ✓ $ ls", "     a.txt"]);

        // Unless the headline could only show a part of it.
        let entry = [tool(None, "ls\npwd", "a.txt", ToolStatus::Completed)];
        assert_eq!(
            draw(&entry, false, true, 80),
            ["   ✓ $ ls", "     $ ls", "     pwd", "     a.txt"]
        );
        let entry = [tool(None, "ls --all", "a.txt", ToolStatus::Completed)];
        assert_eq!(
            draw(&entry, false, true, 17),
            ["   ✓ $ ls --a…", "     $ ls --al", "     l", "     a.txt"]
        );
    }

    #[test]
    fn a_running_call_has_no_output_to_report_yet() {
        let entries = [done("one"), running("two")];
        let drawn = run_lines(&ToolRun::new(&entries, true), true, 80);

        let last = drawn.lines.last().map(text);
        assert_eq!(last.as_deref(), Some("       $ ls"));
        // The headline and the step itself.
        assert_eq!(drawn.spinning, [0, 4]);
    }

    #[test]
    fn details_wrap_inside_a_narrow_terminal() {
        let entries = [tool(
            Some("one"),
            "a-very-long-command --with --flags",
            "and-a-very-long-line-of-output",
            ToolStatus::Completed,
        )];

        for line in draw(&entries, false, true, 16) {
            assert!(Line::from(line.as_str()).width() <= 16, "{line:?}");
        }
    }
}
