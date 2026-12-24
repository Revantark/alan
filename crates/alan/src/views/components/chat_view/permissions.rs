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

/// The band for `request`, in at most `max_rows` rows unless even one row of the
/// command does not fit next to the options: those are always shown.
pub fn band_lines(request: &PermissionRequest, width: u16, max_rows: u16) -> Vec<Line<'static>> {
    let text_width = usize::from(width.saturating_sub(BAND_PADDING * 2)).max(1);
    let heading = match &request.title {
        Some(title) => format!("Permission required: {title}"),
        None => "Permission required:".to_owned(),
    };
    let options = wrap_options(text_width);
    let command = wrap_text(
        &describe_call(&request.name, &request.arguments),
        text_width,
    );

    let command_rows = usize::from(max_rows)
        .saturating_sub(2 + options.len())
        .clamp(2, MAX_COMMAND_ROWS + 1);
    let shown = if command.len() <= command_rows {
        command.len()
    } else {
        command_rows - 1
    };
    let hidden = command.len() - shown;

    let key_style = Style::default().fg(theme::PROMPT_FG);
    let mut lines = vec![
        Line::default(),
        Line::styled(truncate_single_line(&heading, text_width), key_style.bold()),
    ];
    lines.extend(
        command
            .into_iter()
            .take(shown)
            .map(|line| Line::styled(line, Style::default().fg(theme::EDITOR_FG))),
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
/// the request instead of typing into the prompt editor.
pub struct PermissionPrompt {
    request: Option<PermissionRequest>,
}

impl PermissionPrompt {
    pub fn new() -> Self {
        Self { request: None }
    }

    /// Show a pending request; the band renders and takes focus.
    pub fn show(&mut self, request: PermissionRequest) {
        self.request = Some(request);
    }
}

impl Component<AlanAction> for PermissionPrompt {
    fn handle_action(
        &mut self,
        action: &AlanAction,
        cx: &mut Context<'_, Self, AlanAction>,
    ) -> ActionStatus {
        let Some(_) = self.request else {
            return ActionStatus::Continue;
        };

        // The chat above opens, so the whole command can be read first.
        if matches!(action, AlanAction::ToggleToolDetails) {
            return ActionStatus::Continue;
        }

        let AlanAction::Raw(Event::Key(key)) = action else {
            return ActionStatus::Handled;
        };

        if key.kind != KeyEventKind::Press {
            return ActionStatus::Handled;
        }

        let decision = match key.code {
            KeyCode::Char('1') => Answer::Allowed,
            KeyCode::Char('2') => Answer::AllowedSession,
            KeyCode::Char('3') => Answer::AllowedAlways,
            KeyCode::Char('8') => Answer::Denied,
            KeyCode::Char('9') => Answer::DeniedSession,
            KeyCode::Char('0') => Answer::Stop,
            _ => return ActionStatus::Handled,
        };

        self.request = None;
        cx.dispatch_parent(&AlanAction::PermissionAnswered(decision));
        cx.drop_focus();

        ActionStatus::Handled
    }

    fn render(&self, frame: &mut Frame, area: Rect, _cx: &RenderContext<'_, '_, AlanAction>) {
        let Some(request) = &self.request else {
            return;
        };

        let lines = band_lines(request, area.width, area.height);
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
            name: "bash".into(),
            title: title.map(str::to_owned),
            arguments: json!({"command": command, "kind": "write"}).to_string(),
        }
    }

    fn band(request: &PermissionRequest, width: u16, max_rows: u16) -> Vec<String> {
        band_lines(request, width, max_rows)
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

    /// The band is measured before it is drawn into the rows it asked for.
    #[test]
    fn drawing_in_the_measured_rows_gives_the_same_band() {
        for lines in 1..=9 {
            let command = vec!["step"; lines].join("\n");
            let request = request(Some("a title"), &command);
            for width in [24, 60, 100] {
                for max_rows in 5..=20 {
                    let measured = band_lines(&request, width, max_rows);
                    let rows = u16::try_from(measured.len()).unwrap();
                    assert_eq!(band_lines(&request, width, rows), measured);
                }
            }
        }
    }
}
