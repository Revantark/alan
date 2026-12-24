//! Display-only helpers shared by the event stream and transcript restoration.
//!
//! Live tool output reaches the UI via `ToolCallFinished`, which already
//! carries a tail; restored transcripts must reproduce that same tail, so
//! both paths share the helper and its line budget here.

/// How many trailing output lines a tool call shows in the transcript.
pub const TOOL_OUTPUT_TAIL_LINES: usize = 5;

/// Keep only the last `count` lines of `output`.
pub fn tail_lines(output: &str, count: usize) -> String {
    let mut lines: Vec<_> = output.lines().rev().take(count).collect();
    lines.reverse();
    lines.join("\n")
}

/// Whether a terminal draws `c` as nothing, or lets it reorder the text around
/// it. Model output must not use these to look like something it is not.
///
/// Joiners (U+200C, U+200D) are left out: emoji and several scripts need them.
pub fn is_invisible(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{ad}'
                | '\u{61c}'
                | '\u{180e}'
                | '\u{200b}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{2069}'
                | '\u{3164}'
                | '\u{feff}'
                | '\u{e0000}'..='\u{e007f}'
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_keeps_the_last_n_lines_in_order() {
        assert_eq!(tail_lines("a\nb\nc", 2), "b\nc");
    }

    #[test]
    fn tail_is_unchanged_when_output_fits() {
        let output = "l1\nl2\nl3";
        assert_eq!(tail_lines(output, TOOL_OUTPUT_TAIL_LINES), output);
    }
}
