//! Plain-text fitting by display width, shared by the chat components.

use ratatui::text::Line;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// The first line of `text`, cut with an ellipsis to fit `max_width` cells.
pub(super) fn truncate_single_line(text: &str, max_width: usize) -> String {
    let text = text.lines().next().unwrap_or(text);
    if Line::from(text).width() <= max_width {
        return text.to_owned();
    }
    let budget = max_width.saturating_sub(1);
    let mut out = String::new();
    for ch in text.chars() {
        let w = ch.width().unwrap_or(0);
        if out.width() + w > budget {
            break;
        }
        out.push(ch);
    }
    format!("{out}…")
}

/// Hard-wrap `text` at `width` cells, keeping its own line breaks.
pub(super) fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let mut wrapped = Vec::new();
    for source_line in text.lines() {
        if source_line.is_empty() {
            wrapped.push(String::new());
            continue;
        }

        let mut current = String::new();
        let mut current_width = 0;
        for character in source_line.chars() {
            let character_width = character.width().unwrap_or(0);
            if current_width > 0 && current_width + character_width > width {
                wrapped.push(std::mem::take(&mut current));
                current_width = 0;
            }
            current.push(character);
            current_width += character_width;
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

    #[test]
    fn truncates_by_display_width() {
        assert_eq!(truncate_single_line("abcdef", 6), "abcdef");
        assert_eq!(truncate_single_line("abcdef", 4), "abc…");
        assert_eq!(truncate_single_line("界界界", 5), "界界…");
        assert_eq!(truncate_single_line("one\ntwo", 10), "one");
    }
}
