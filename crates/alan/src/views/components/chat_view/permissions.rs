//! Tool-permission prompt band shown while an `authorize` call waits.
use crate::core::permissions::{Answer, PermissionRequest};
use crate::core::tool_display::describe_call;
use crate::root::AlanAction;
use crate::views::components::text::{truncate_single_line, wrap_text};
use crate::views::theme;
use alan_tui::ActionStatus;
use alan_tui::Component;
use alan_tui::RenderContext;
use alan_tui::context::Context;
use crossterm::event::Event;
use crossterm::event::KeyCode;
use crossterm::event::KeyEventKind;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::widgets::Block;
use ratatui::widgets::Padding;
use ratatui::widgets::Paragraph;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How long the request of a subagent, or one that takes the place of another, is
/// on the screen before keys answer it. These come up at any moment, and a key
/// meant for the message being typed or for the previous request must not answer
/// one that nobody has read.
const MIN_READING_TIME: Duration = Duration::from_millis(400);

/// Rows of the command shown before the rest is left to Ctrl+O.
const MAX_COMMAND_ROWS: usize = 6;

/// Padding left and right of the band's text.
const BAND_PADDING: u16 = 4;

const OPTIONS: [&str; 6] = [
    "Allow once[1]",
    "Allow session[2]",
    "Allow always[3]",
    "Deny[8]",
    "Deny session[9]",
    "Stop[0]",
];

/// Lay out the band in `max_rows` rows. When they do not suffice the options and
/// the command stay, and the heading goes.
fn band_lines(
    heading: &str,
    command: &[String],
    text_width: usize,
    max_rows: u16,
) -> Vec<Line<'static>> {
    let options = wrap_options(text_width);
    let room = usize::from(max_rows).saturating_sub(options.len());
    let wanted = command.len().min(MAX_COMMAND_ROWS + 1);
    let has_heading = room > wanted.min(2);
    let has_gap = room > wanted.min(2) + 1;
    let command_rows = room
        .saturating_sub(usize::from(has_heading) + usize::from(has_gap))
        .clamp(1, wanted.max(1));
    // The last row says what is hidden, if anything is.
    let shown = if command.len() <= command_rows {
        command.len()
    } else {
        command_rows - 1
    };
    let hidden = command.len() - shown;

    let key_style = Style::default().fg(theme::PROMPT_FG);
    let mut lines = Vec::new();
    if has_gap {
        lines.push(Line::default());
    }
    if has_heading {
        lines.push(Line::styled(
            truncate_single_line(heading, text_width),
            key_style.bold(),
        ));
    }
    lines.extend(
        command[..shown]
            .iter()
            .map(|line| Line::styled(line.clone(), Style::default().fg(theme::EDITOR_FG))),
    );
    if hidden > 0 {
        let more = format!("… {hidden} more lines, Ctrl+O shows all");
        lines.push(Line::styled(
            truncate_single_line(&more, text_width),
            Style::default().fg(theme::MUTED_FG),
        ));
    }
    lines.extend(
        options
            .into_iter()
            .map(|line| Line::styled(line, key_style)),
    );
    lines
}

/// Who asks, for what, and how many more are waiting behind this request.
fn heading(request: &PermissionRequest, waiting: usize) -> String {
    let mut heading = match &request.subagent {
        Some(name) => format!("Permission required for {name}"),
        None => "Permission required".to_owned(),
    };
    if waiting > 0 {
        heading.push_str(&format!(" (+{waiting} waiting)"));
    }
    heading.push(':');
    if let Some(title) = &request.title {
        heading.push(' ');
        heading.push_str(title);
    }
    heading
}

/// The options on as many lines as they need, never cut in the middle.
fn wrap_options(width: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for option in OPTIONS {
        match lines.last_mut() {
            Some(line) if line.len() + 2 + option.len() <= width => {
                line.push_str("  ");
                line.push_str(option);
            }
            _ => lines.push(option.to_owned()),
        }
    }
    lines
}

/// Focused while a tool-authorization request is pending, so `1`/`0` answer
/// the request instead of typing into the prompt editor. Several agents can ask
/// at once; their requests are shown one after the other.
pub struct PermissionPrompt {
    /// The one in front is on the screen.
    requests: VecDeque<PermissionRequest>,
    /// Keys before this moment were not meant for the shown request.
    answerable_from: Instant,
    /// The shown request's command wrapped at a width. The screen is drawn many times
    /// a second while the prompt is open, and a command can be very long.
    wrapped: RefCell<Option<(usize, Vec<String>)>>,
}

impl PermissionPrompt {
    pub fn new() -> Self {
        Self {
            requests: VecDeque::new(),
            answerable_from: Instant::now(),
            wrapped: RefCell::new(None),
        }
    }

    /// Whether there is a request to answer.
    pub fn is_open(&self) -> bool {
        !self.requests.is_empty()
    }

    /// Show `request`, after the ones that came before it.
    pub fn push(&mut self, request: PermissionRequest) {
        let reading_time = match request.subagent {
            Some(_) => MIN_READING_TIME,
            None => Duration::ZERO,
        };
        self.requests.push_back(request);
        if self.requests.len() == 1 {
            self.front_changed(reading_time);
        }
    }

    /// Drop a request that needs no answer any more.
    pub fn settle(&mut self, id: u64) {
        let was_shown = self.requests.front().is_some_and(|front| front.id == id);
        self.requests.retain(|request| request.id != id);
        if was_shown {
            self.front_changed(MIN_READING_TIME);
        }
    }

    fn front_changed(&mut self, reading_time: Duration) {
        self.answerable_from = Instant::now() + reading_time;
        self.wrapped.replace(None);
    }

    fn lines(&self, width: u16, max_rows: u16) -> Vec<Line<'static>> {
        let Some(request) = self.requests.front() else {
            return Vec::new();
        };
        let text_width = usize::from(width.saturating_sub(BAND_PADDING * 2)).max(1);

        let mut wrapped = self.wrapped.borrow_mut();
        if !matches!(&*wrapped, Some((width, _)) if *width == text_width) {
            let command = describe_call(&request.name, &request.arguments);
            *wrapped = Some((text_width, wrap_text(&command, text_width)));
        }
        let command = wrapped.as_ref().map_or(&[][..], |(_, lines)| lines);
        let heading = heading(request, self.requests.len() - 1);
        band_lines(&heading, command, text_width, max_rows)
    }

    /// Rows the band needs, at most `max_rows` unless the options alone take
    /// more.
    pub fn rows(&self, width: u16, max_rows: u16) -> u16 {
        u16::try_from(self.lines(width, max_rows).len()).unwrap_or(u16::MAX)
    }
}

fn answer_of(key: KeyCode) -> Option<Answer> {
    match key {
        KeyCode::Char('1') => Some(Answer::Allowed),
        KeyCode::Char('2') => Some(Answer::AllowedSession),
        KeyCode::Char('3') => Some(Answer::AllowedAlways),
        KeyCode::Char('8') => Some(Answer::Denied),
        KeyCode::Char('9') => Some(Answer::DeniedSession),
        KeyCode::Char('0') => Some(Answer::Stop),
        _ => None,
    }
}

impl Component<AlanAction> for PermissionPrompt {
    fn handle_action(
        &mut self,
        action: &AlanAction,
        cx: &mut Context<'_, Self, AlanAction>,
    ) -> ActionStatus {
        let Some(id) = self.requests.front().map(|request| request.id) else {
            return ActionStatus::Continue;
        };

        // The chat above opens, so the whole command can be read first.
        if matches!(action, AlanAction::ToggleToolDetails) {
            return ActionStatus::Continue;
        }

        let answer = match action {
            // Ctrl+C stops the run, as it does without a prompt.
            AlanAction::Quit => Some(Answer::Stop),
            AlanAction::Raw(Event::Key(key))
                if key.kind == KeyEventKind::Press && Instant::now() >= self.answerable_from =>
            {
                answer_of(key.code)
            }
            _ => None,
        };
        let Some(answer) = answer else {
            return ActionStatus::Handled;
        };

        if answer == Answer::Stop {
            // Every agent is stopped, so nobody waits for the others.
            self.requests.clear();
        } else {
            self.settle(id);
        }
        cx.dispatch_parent(&AlanAction::PermissionAnswered(id, answer));
        if !self.is_open() {
            cx.drop_focus();
        }
        cx.notify();

        ActionStatus::Handled
    }

    fn render(&self, frame: &mut Frame, area: Rect, _cx: &RenderContext<'_, '_, AlanAction>) {
        if !self.is_open() {
            return;
        }
        let lines = self.lines(area.width, area.height);
        let prompt = Paragraph::new(lines)
            .style(Style::default().bg(theme::EDITOR_BG))
            .block(Block::default().padding(Padding::horizontal(BAND_PADDING)));

        frame.render_widget(prompt, area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PLENTY: u16 = 50;

    fn request(title: Option<&str>, command: &str) -> PermissionRequest {
        PermissionRequest {
            id: 1,
            subagent: None,
            name: "bash".into(),
            title: title.map(str::to_owned),
            arguments: json!({"command": command, "kind": "write"}).to_string(),
        }
    }

    fn prompt(request: &PermissionRequest) -> PermissionPrompt {
        let mut prompt = PermissionPrompt::new();
        prompt.push(request.clone());
        prompt
    }

    fn band(request: &PermissionRequest, width: u16, max_rows: u16) -> Vec<String> {
        prompt(request)
            .lines(width, max_rows)
            .iter()
            .map(Line::to_string)
            .collect()
    }

    #[test]
    fn the_prompt_shows_the_title_and_the_real_command() {
        let request = request(Some("starting postgres"), "docker run -d postgres");

        assert_eq!(
            band(&request, 100, PLENTY),
            [
                "",
                "Permission required: starting postgres",
                "$ docker run -d postgres",
                "Allow once[1]  Allow session[2]  Allow always[3]  Deny[8]  Deny session[9]  Stop[0]",
            ]
        );
    }

    #[test]
    fn an_untitled_call_still_shows_its_command() {
        let band = band(&request(None, "ls"), 100, PLENTY);
        assert_eq!(band[1..3], ["Permission required:", "$ ls"]);
    }

    /// Regression: below 91 columns the last options ran off the screen.
    #[test]
    fn every_option_is_readable_at_any_width() {
        for width in [24, 40, 60, 80, 90, 91, 160] {
            let band = band(&request(Some("a title"), "ls"), width, PLENTY);

            for option in OPTIONS {
                assert!(
                    band.iter().any(|line| line.contains(option)),
                    "{option} is missing at {width}: {band:?}"
                );
            }
            for line in &band {
                let used = Line::from(line.as_str()).width();
                assert!(used <= usize::from(width - BAND_PADDING * 2), "{line:?}");
            }
        }
    }

    #[test]
    fn a_long_command_says_that_there_is_more() {
        let command = (1..=9).map(|n| format!("step{n}")).collect::<Vec<_>>();
        let band = band(&request(None, &command.join("\n")), 100, PLENTY);

        assert_eq!(band[2], "$ step1");
        assert_eq!(band[7], "step6");
        assert_eq!(band[8], "… 3 more lines, Ctrl+O shows all");
    }

    #[test]
    fn a_command_that_just_fits_is_shown_whole() {
        let command = (1..=6).map(|n| format!("step{n}")).collect::<Vec<_>>();
        let band = band(&request(None, &command.join("\n")), 100, PLENTY);

        assert_eq!(band[7], "step6");
        assert!(!band.iter().any(|line| line.contains("more line")));
    }

    /// The command gives way before the options do.
    #[test]
    fn a_short_terminal_keeps_the_options() {
        let command = (1..=9).map(|n| format!("step{n}")).collect::<Vec<_>>();
        let band = band(&request(None, &command.join("\n")), 100, 6);

        assert_eq!(band.len(), 6);
        assert_eq!(
            band[2..5],
            ["$ step1", "step2", "… 7 more lines, Ctrl+O shows all"]
        );
        assert!(band[5].contains("Stop[0]"));
    }

    /// Regression: 80x11 cut off "Stop" and 80x10 every option.
    #[test]
    fn a_very_short_terminal_drops_the_heading_before_the_options() {
        let command = (1..=9).map(|n| format!("step{n}")).collect::<Vec<_>>();
        let long = request(Some("a title"), &command.join("\n"));
        // At 80 columns the options take two rows.
        for (max_rows, expected) in [
            (
                5,
                vec![
                    "Permission required: a title",
                    "$ step1",
                    "… 8 more lines, Ctrl+O shows all",
                ],
            ),
            (4, vec!["$ step1", "… 8 more lines, Ctrl+O shows all"]),
            (3, vec!["… 9 more lines, Ctrl+O shows all"]),
        ] {
            let band = band(&long, 80, max_rows);
            assert_eq!(band.len(), usize::from(max_rows));
            assert_eq!(band[..band.len() - 2], expected);
            assert!(band.last().unwrap().ends_with("Stop[0]"), "{band:?}");
        }
    }

    #[test]
    fn a_new_request_or_width_is_wrapped_again() {
        let mut prompt = prompt(&request(None, "first command"));
        let shown = |prompt: &PermissionPrompt, width| prompt.lines(width, PLENTY)[2].to_string();
        assert_eq!(shown(&prompt, 100), "$ first command");
        assert_eq!(shown(&prompt, 16), "$ first ");

        prompt.settle(1);
        prompt.push(request(None, "second command"));
        assert_eq!(shown(&prompt, 16), "$ second");
    }

    fn from_subagent(id: u64, name: &str, command: &str) -> PermissionRequest {
        PermissionRequest {
            id,
            subagent: Some(name.into()),
            ..request(Some("a title"), command)
        }
    }

    #[test]
    fn requests_are_shown_one_after_the_other() {
        let mut prompt = PermissionPrompt::new();
        for (id, name) in [(1, "scout"), (2, "fixer"), (3, "tester")] {
            prompt.push(from_subagent(id, name, &format!("run {name}")));
        }
        let shown = |prompt: &PermissionPrompt| {
            let lines = prompt.lines(100, PLENTY);
            [lines[1].to_string(), lines[2].to_string()]
        };

        assert_eq!(
            shown(&prompt),
            [
                "Permission required for scout (+2 waiting): a title",
                "$ run scout"
            ]
        );
        // One that settles behind the shown one only changes the count.
        prompt.settle(2);
        assert_eq!(
            shown(&prompt),
            [
                "Permission required for scout (+1 waiting): a title",
                "$ run scout"
            ]
        );
        prompt.settle(1);
        assert_eq!(
            shown(&prompt),
            ["Permission required for tester: a title", "$ run tester"]
        );
        prompt.settle(3);
        assert!(!prompt.is_open());
        assert_eq!(prompt.rows(100, PLENTY), 0);
    }

    #[test]
    fn a_request_nobody_expected_cannot_be_answered_at_once() {
        let mut prompt = PermissionPrompt::new();
        let is_answerable = |prompt: &PermissionPrompt| Instant::now() >= prompt.answerable_from;

        // The main agent's own request comes when the user waits for it.
        prompt.push(request(None, "ls"));
        assert!(is_answerable(&prompt));
        prompt.push(from_subagent(2, "scout", "ls"));
        assert!(is_answerable(&prompt), "the first is still shown");

        prompt.settle(1);
        assert!(!is_answerable(&prompt), "the second took its place");
        prompt.settle(2);
        prompt.push(from_subagent(3, "scout", "ls"));
        assert!(!is_answerable(&prompt));
    }

    #[test]
    fn drawing_in_the_measured_rows_gives_the_same_band() {
        for lines in 1..=9 {
            let command = vec!["step"; lines].join("\n");
            let request = request(Some("a title"), &command);
            for width in [24, 60, 100] {
                for max_rows in 0..=20 {
                    let prompt = prompt(&request);
                    let measured = prompt.lines(width, max_rows);
                    let rows = prompt.rows(width, max_rows);
                    assert_eq!(prompt.lines(width, rows), measured);
                }
            }
        }
    }
}
