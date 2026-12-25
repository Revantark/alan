//! The band above the status line with one line per subagent at work.

use crate::views::components::text::truncate_single_line;
use crate::views::components::tool_run::spinner_frame;
use crate::views::theme;
use agent::SubagentStatus;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use std::time::Duration;

/// The part of the screen the band may take at most, so that a short terminal
/// keeps its chat.
const MAX_SHARE: u16 = 4;

/// Rows for `count` subagents on a screen `screen_height` rows high.
pub(super) fn band_height(count: usize, screen_height: u16) -> u16 {
    let wanted = u16::try_from(count).unwrap_or(u16::MAX);
    wanted.min(screen_height / MAX_SHARE)
}

pub(super) fn render_subagents(frame: &mut Frame, area: Rect, running: &[SubagentStatus]) {
    let lines = band_lines(running, usize::from(area.width), usize::from(area.height));
    frame.render_widget(Paragraph::new(lines), area);
}

fn band_lines(running: &[SubagentStatus], width: usize, rows: usize) -> Vec<Line<'static>> {
    if running.len() <= rows {
        return running.iter().map(|s| status_line(s, width)).collect();
    }
    // The last row says how many do not fit.
    let shown = rows.saturating_sub(1);
    let mut lines: Vec<_> = running[..shown]
        .iter()
        .map(|status| status_line(status, width))
        .collect();
    if rows > 0 {
        let more = format!("… {} more subagents", running.len() - shown);
        lines.push(text_line(None, &more, width));
    }
    lines
}

fn status_line(status: &SubagentStatus, width: usize) -> Line<'static> {
    let step = status.step.as_deref().unwrap_or("thinking");
    let text = format!(
        "{} · {} · {} · {step}",
        status.name,
        format_elapsed(status.elapsed),
        short_model(&status.model),
    );
    text_line(Some(spinner_frame(status.elapsed)), &text, width)
}

fn text_line(mark: Option<&'static str>, text: &str, width: usize) -> Line<'static> {
    let mark = mark.map_or(String::new(), |mark| format!("{mark} "));
    let room = width.saturating_sub(theme::CHAT_PADDING * 2 + mark.chars().count());
    Line::from(vec![
        Span::raw(" ".repeat(theme::CHAT_PADDING)),
        Span::styled(mark, Style::default().fg(theme::TOOL_RUNNING_FG)),
        Span::styled(
            truncate_single_line(text, room.max(1)),
            Style::default().fg(theme::TOOL_FG),
        ),
    ])
}

/// The model without its vendor, which the line has no room for.
fn short_model(id: &str) -> &str {
    id.rsplit('/').next().unwrap_or(id)
}

fn format_elapsed(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    match (seconds / 3600, seconds / 60 % 60, seconds % 60) {
        (0, 0, seconds) => format!("{seconds}s"),
        (0, minutes, seconds) => format!("{minutes}m {seconds:02}s"),
        (hours, minutes, _) => format!("{hours}h {minutes:02}m"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(name: &str, step: Option<&str>) -> SubagentStatus {
        SubagentStatus {
            name: name.into(),
            model: "~deepseek/deepseek-flash-latest".into(),
            step: step.map(str::to_owned),
            elapsed: Duration::from_secs(72),
        }
    }

    fn band(running: &[SubagentStatus], width: usize, rows: usize) -> Vec<String> {
        band_lines(running, width, rows)
            .iter()
            .map(|line| line.to_string().trim().to_owned())
            .collect()
    }

    #[test]
    fn a_line_names_the_subagent_its_model_and_its_step() {
        let running = [
            status("scout", Some("listing files")),
            status("fixer", None),
        ];

        assert_eq!(
            band(&running, 100, 5),
            [
                "⠋ scout · 1m 12s · deepseek-flash-latest · listing files",
                "⠋ fixer · 1m 12s · deepseek-flash-latest · thinking",
            ]
        );
    }

    #[test]
    fn lines_never_run_off_the_screen() {
        let long = "a very long step title ".repeat(10);
        for width in [10, 24, 40, 80] {
            for line in band_lines(&[status("scout", Some(&long))], width, 5) {
                assert!(line.width() <= width, "{line:?} at {width}");
            }
        }
    }

    #[test]
    fn a_short_terminal_says_how_many_are_left_out() {
        let running = ["a", "b", "c", "d", "e"].map(|name| status(name, None));

        assert_eq!(band_height(5, 24), 5);
        assert_eq!(band_height(5, 12), 3);
        assert_eq!(band_height(5, 3), 0);
        let band = band(&running, 100, 3);
        assert_eq!(band.len(), 3);
        assert_eq!(band[2], "… 3 more subagents");
    }

    #[test]
    fn times_stay_short() {
        for (seconds, expected) in [(5, "5s"), (65, "1m 05s"), (3725, "1h 02m")] {
            assert_eq!(format_elapsed(Duration::from_secs(seconds)), expected);
        }
    }
}
