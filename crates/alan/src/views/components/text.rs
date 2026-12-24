//! Plain-text fitting by display width, shared by the chat components.
//!
//! Widths are those of whole graphemes, as the terminal draws them. Adding up
//! characters gives less for some emoji, and the rest of the line is cut off.

use ratatui::buffer::CellWidth;
use ratatui::style::Style;
use ratatui::text::Span;

/// The first line of `text`, cut with an ellipsis to fit `max_width` cells.
pub(super) fn truncate_single_line(text: &str, max_width: usize) -> String {
    let line = Span::raw(text.lines().next().unwrap_or(text));
    let mut out = String::new();
    let mut width = 0;
    // Where to cut so that the ellipsis still fits.
    let mut cut = 0;

    for grapheme in line.styled_graphemes(Style::new()) {
        width += usize::from(grapheme.symbol.cell_width());
        if width > max_width {
            out.truncate(cut);
            out.push('…');
            return out;
        }
        out.push_str(grapheme.symbol);
        if width < max_width {
            cut = out.len();
        }
    }
    out
}

/// Hard-wrap `text` at `width` cells, keeping its own line breaks.
pub(super) fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let mut wrapped = Vec::new();
    for source_line in text.lines() {
        let source_line = Span::raw(source_line);
        let mut current = String::new();
        let mut current_width = 0;
        for grapheme in source_line.styled_graphemes(Style::new()) {
            let grapheme_width = usize::from(grapheme.symbol.cell_width());
            if current_width > 0 && current_width + grapheme_width > width {
                wrapped.push(std::mem::take(&mut current));
                current_width = 0;
            }
            current.push_str(grapheme.symbol);
            current_width += grapheme_width;
        }
        wrapped.push(current);
    }
    if wrapped.is_empty() {
        wrapped.push(String::new());
    }
    wrapped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_by_display_width_without_splitting_utf8() {
        assert_eq!(wrap_text("abcdef", 3), ["abc", "def"]);
        assert_eq!(wrap_text("界界界", 4), ["界界", "界"]);
    }

    fn drawn_width(text: &str) -> usize {
        Span::raw(text)
            .styled_graphemes(Style::new())
            .map(|grapheme| usize::from(grapheme.symbol.cell_width()))
            .sum()
    }

    /// Regression: widths were added up per character, but the terminal draws
    /// `1` + U+FE0F two cells wide, so the end of such a line was cut off
    /// without a trace. A permission prompt must never do that.
    #[test]
    fn no_line_is_drawn_wider_than_the_limit() {
        for piece in [
            "1\u{fe0f}",
            "👨\u{200d}👩\u{200d}👧",
            "e\u{301}",
            "界",
            "ab",
        ] {
            let text = format!("echo {}; rm -rf ~", piece.repeat(44));
            for width in [2, 7, 40, 92] {
                let lines = wrap_text(&text, width);

                assert_eq!(lines.concat(), text, "nothing may be lost");
                for line in &lines {
                    assert!(drawn_width(line) <= width, "{line:?} at {width}");
                }
                let cut = truncate_single_line(&text, width);
                assert!(drawn_width(&cut) <= width, "{cut:?} at {width}");
            }
        }
    }

    #[test]
    fn truncates_by_display_width() {
        assert_eq!(truncate_single_line("abcdef", 6), "abcdef");
        assert_eq!(truncate_single_line("abcdef", 4), "abc…");
        assert_eq!(truncate_single_line("界界界", 5), "界界…");
        assert_eq!(truncate_single_line("one\ntwo", 10), "one");
    }
}
