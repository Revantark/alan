//! Transcript layout cache and line-wrapping helpers.
//!
//! `TranscriptLayout` incrementally turns the controller's [`Entry`] list into
//! wrapped [`Line`]s, reusing unchanged prefixes across renders. The wrapping
//! helpers are pure functions over an entry plus the theme, with no dependency
//! on the `ChatHistory` component or its view state.

use std::ops::Range;

use super::text::wrap_text;
use super::tool_run::{draw_spinner, report_lines, run_lines};
use crate::core::Entry;
use crate::core::tool_display::{ToolRun, run_length};
use crate::views::theme;
use ratatui::buffer::CellWidth;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

/// Everything besides the entries that decides how the transcript is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LayoutInputs {
    pub revision: u64,
    pub width: u16,
    /// The agent is working, so a run at the end may still grow.
    pub live: bool,
    /// Tool calls are listed under their run.
    pub open: bool,
}

/// Entries drawn together: a whole run of tool calls, or one other entry.
#[derive(Debug, Clone, Copy)]
struct Block {
    first_entry: usize,
    entry_count: usize,
    first_line: usize,
    is_run: bool,
}

/// A place in the transcript that survives lines moving around it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Anchor {
    entry: usize,
    offset: usize,
}

#[derive(Debug, Default)]
pub(super) struct TranscriptLayout {
    inputs: Option<LayoutInputs>,
    entries: Vec<Entry>,
    blocks: Vec<Block>,
    lines: Vec<Line<'static>>,
    /// Lines with a spinner, which turns without wrapping anything again.
    spinning: Vec<usize>,
}

impl Block {
    /// Whether the block would come out the same now that only the first
    /// `unchanged` entries are known to be. A run also depends on the entry
    /// after it, which may join it.
    fn is_current(&self, unchanged: usize) -> bool {
        let end = self.first_entry + self.entry_count;
        end + usize::from(self.is_run) <= unchanged
    }
}

impl TranscriptLayout {
    pub(super) fn sync(&mut self, entries: &[Entry], inputs: LayoutInputs) {
        if self.inputs == Some(inputs) {
            return;
        }
        let same_shape = self
            .inputs
            .is_some_and(|old| old.width == inputs.width && old.open == inputs.open);
        self.inputs = Some(inputs);

        let unchanged = if same_shape {
            self.entries
                .iter()
                .zip(entries)
                .take_while(|(cached, entry)| cached == entry)
                .count()
        } else {
            0
        };
        let current = self
            .blocks
            .iter()
            .take_while(|block| block.is_current(unchanged))
            .count();
        self.keep_blocks(current);
        self.append(entries, inputs);
    }

    fn keep_blocks(&mut self, count: usize) {
        let Some(dropped) = self.blocks.get(count).copied() else {
            return;
        };
        self.blocks.truncate(count);
        self.entries.truncate(dropped.first_entry);
        self.lines.truncate(dropped.first_line);
        self.spinning.retain(|line| *line < dropped.first_line);
    }

    /// Draw the entries that are not cached yet.
    fn append(&mut self, entries: &[Entry], inputs: LayoutInputs) {
        let width = usize::from(inputs.width.max(1));
        let content_width = width.saturating_sub(theme::CHAT_PADDING * 2).max(1);

        while self.entries.len() < entries.len() {
            let first_entry = self.entries.len();
            let first_line = self.lines.len();
            let run = run_length(&entries[first_entry..]);
            let entry_count = run.max(1);

            if run == 0 {
                let lines = wrap_entry(&entries[first_entry], width, content_width, inputs.open);
                self.lines.extend(lines);
            } else {
                self.append_run(entries, first_entry..first_entry + run, inputs);
            }

            self.entries
                .extend_from_slice(&entries[first_entry..first_entry + entry_count]);
            self.blocks.push(Block {
                first_entry,
                entry_count,
                first_line,
                is_run: run > 0,
            });
        }
    }

    fn append_run(&mut self, entries: &[Entry], range: Range<usize>, inputs: LayoutInputs) {
        let before = range.start.checked_sub(1).map(|index| &entries[index]);
        let after = entries.get(range.end);
        let run = ToolRun::new(&entries[range], inputs.live && after.is_none());
        let drawn = run_lines(&run, inputs.open, usize::from(inputs.width.max(1)));

        if !has_own_gap(before) {
            self.lines.push(Line::default());
        }
        let first_line = self.lines.len();
        self.spinning
            .extend(drawn.spinning.iter().map(|line| first_line + line));
        self.lines.extend(drawn.lines);
        if !has_own_gap(after) {
            self.lines.push(Line::default());
        }
    }

    /// The place drawn at `line`, to find it again after a redraw.
    pub(super) fn anchor_at(&self, line: usize) -> Option<Anchor> {
        let after = self.blocks.partition_point(|b| b.first_line <= line);
        let block = self.blocks.get(after.checked_sub(1)?)?;
        Some(Anchor {
            entry: block.first_entry,
            offset: line - block.first_line,
        })
    }

    /// Where `anchor` is drawn now, or the last line of its block when the
    /// block has become shorter.
    pub(super) fn line_of(&self, anchor: Anchor) -> usize {
        let after = self
            .blocks
            .partition_point(|b| b.first_entry <= anchor.entry);
        let Some(block) = after.checked_sub(1).and_then(|i| self.blocks.get(i)) else {
            return 0;
        };
        let end = self
            .blocks
            .get(after)
            .map_or(self.lines.len(), |next| next.first_line);
        (block.first_line + anchor.offset).min(end.saturating_sub(1))
    }

    pub(super) fn height(&self) -> usize {
        self.lines.len()
    }

    pub(super) fn lines(&self) -> &[Line<'static>] {
        &self.lines
    }

    /// The visible lines, with every spinner showing `spinner`.
    pub(super) fn viewport(
        &self,
        scroll: usize,
        height: usize,
        spinner: &'static str,
    ) -> Vec<Line<'static>> {
        let end = scroll.saturating_add(height).min(self.lines.len());
        let start = scroll.min(end);
        let mut visible = self.lines[start..end].to_vec();
        for line in self.spinning.iter().filter(|l| (start..end).contains(l)) {
            draw_spinner(&mut visible[line - start], spinner);
        }
        visible
    }
}

/// Whether an entry already draws a blank line towards its neighbours. A
/// prompt does not, and neither does the edge of the transcript.
fn has_own_gap(entry: Option<&Entry>) -> bool {
    matches!(
        entry,
        Some(
            Entry::Response(_)
                | Entry::Reasoning(_)
                | Entry::Info(_)
                | Entry::SubagentReport(_)
                | Entry::Error(_)
        )
    )
}

pub(super) fn scrollbar_position(scroll: usize, max_scroll: usize, content_height: usize) -> usize {
    if max_scroll == 0 || content_height <= 1 {
        return 0;
    }
    scroll
        .saturating_mul(content_height - 1)
        .saturating_add(max_scroll / 2)
        / max_scroll
}

/// `open` shows what is otherwise left out, like the text of a report.
fn wrap_entry(entry: &Entry, width: usize, content_width: usize, open: bool) -> Vec<Line<'static>> {
    match entry {
        Entry::Prompt(text) => {
            let mut lines = Vec::new();
            lines.push(background_line("", width, theme::USER_FG, theme::USER_BG));
            if text.is_empty() {
                // Image-only submission: no text accompanied the attachment.
                lines.push(indented_line("(attachment)", theme::MUTED_FG));
            } else {
                for line in wrap_text(text, content_width) {
                    lines.push(background_line(
                        &line,
                        width,
                        theme::USER_FG,
                        theme::USER_BG,
                    ));
                }
            }
            lines.push(background_line("", width, theme::USER_FG, theme::USER_BG));
            lines
        }
        Entry::Response(text) => {
            let mut lines = vec![Line::default()];
            if text.is_empty() {
                lines.push(indented_line("(empty response)", theme::MUTED_FG));
            } else {
                lines.extend(wrap_markdown(text, content_width));
            }
            lines.push(Line::default());
            lines
        }
        Entry::Reasoning(text) => {
            let mut lines = vec![Line::default()];
            if text.is_empty() {
                lines.push(indented_line("(reasoning)", theme::MUTED_FG));
            } else {
                for line in wrap_text(text, content_width) {
                    lines.push(indented_line(&line, theme::REASONING_FG));
                }
            }
            lines.push(Line::default());
            lines
        }
        // Rendered as markdown so command output keeps its formatting.
        Entry::Info(text) => {
            let mut lines = vec![Line::default()];
            lines.extend(wrap_markdown(text, content_width));
            lines.push(Line::default());
            lines
        }
        // Drawn as part of its run.
        Entry::ToolCall { .. } => {
            let run = ToolRun::new(std::slice::from_ref(entry), false);
            run_lines(&run, false, width).lines
        }
        Entry::SubagentReport(report) => {
            let mut lines = vec![Line::default()];
            lines.extend(report_lines(report, open, width));
            lines.push(Line::default());
            lines
        }
        Entry::Error(text) => {
            let mut lines = vec![Line::default()];
            for line in wrap_text(text, content_width) {
                lines.push(indented_line(&line, Color::Red));
            }
            lines.push(Line::default());
            lines
        }
    }
}

fn background_line(
    text: &str,
    width: usize,
    foreground: Color,
    background: Color,
) -> Line<'static> {
    let content = format!("{}{}", " ".repeat(theme::CHAT_PADDING), text);
    let used_width = Line::from(content.as_str()).width();

    let trailing = " ".repeat(width.saturating_sub(used_width));
    Line::from(vec![
        Span::styled(content, Style::default().fg(foreground).bg(background)),
        Span::styled(trailing, Style::default().bg(background)),
    ])
}

fn indented_line(text: &str, foreground: Color) -> Line<'static> {
    Line::from(Span::styled(
        format!("{}{}", " ".repeat(theme::CHAT_PADDING), text),
        Style::default().fg(foreground),
    ))
}

#[derive(Clone, Copy, Debug, Default)]
struct MarkdownStyleSheet;

impl tui_markdown::StyleSheet for MarkdownStyleSheet {
    fn heading(&self, level: u8) -> Style {
        let style = Style::default().fg(theme::HEADING_FG);
        match level {
            1..=3 => style.bold(),
            _ => style,
        }
    }

    fn code(&self) -> Style {
        Style::default().fg(theme::RESPONSE_FG).bg(Color::Reset)
    }
}

/// Wraps markdown-rendered text into lines that fit `width` display cells.
///
/// The wrapping unit is a fragment: a word plus the whitespace that follows it.
/// Lines break between fragments, so a word is only split when it is wider than
/// a whole line, and then at grapheme boundaries. Fragments and styles are kept
/// as byte ranges over a per-line buffer, so wrapping allocates once per emitted
/// span instead of once per grapheme. `tests::reference_wrap` pins the behaviour.
fn wrap_markdown(text: &str, width: usize) -> Vec<Line<'static>> {
    let options = tui_markdown::Options::new(MarkdownStyleSheet);
    let markdown = tui_markdown::from_str_with_options(text, &options);
    let response_style = Style::default().fg(theme::RESPONSE_FG);
    let available = width.saturating_sub(theme::CHAT_PADDING).max(1);
    let prefix = " ".repeat(theme::CHAT_PADDING);
    let mut lines: Vec<Line<'static>> = Vec::new();

    let mut content = String::new();
    let mut graphemes: Vec<Grapheme> = Vec::new();
    let mut runs: Vec<(usize, Style)> = Vec::new();

    for source in markdown.lines {
        content.clear();
        graphemes.clear();
        runs.clear();

        let base = response_style.patch(source.style);
        let line_bytes: usize = source.spans.iter().map(|span| span.content.len()).sum();
        content.reserve(line_bytes);
        graphemes.reserve(line_bytes);

        for span in &source.spans {
            let style = base.patch(span.style);
            if runs.last().is_none_or(|(_, run_style)| *run_style != style) {
                runs.push((content.len(), style));
            }
            for grapheme in span.styled_graphemes(Style::new()) {
                let start = content.len();
                content.push_str(grapheme.symbol);
                graphemes.push(Grapheme {
                    start,
                    end: content.len(),
                    width: usize::from(grapheme.symbol.cell_width()),
                    whitespace: grapheme.is_whitespace(),
                });
            }
        }

        let fragments = split_fragments(&graphemes, available);
        for range in first_fit(&fragments, available) {
            let fragment_count = range.len();
            let mut spans: Vec<Span<'static>> = Vec::with_capacity(fragment_count + 1);
            for (index, fragment) in fragments[range].iter().enumerate() {
                push_styled_range(&mut spans, &content, &runs, fragment.word);
                if index + 1 != fragment_count {
                    push_styled_range(&mut spans, &content, &runs, fragment.whitespace);
                }
            }
            spans.insert(0, Span::styled(prefix.clone(), base));
            lines.push(Line {
                style: source.style,
                alignment: source.alignment,
                spans,
            });
        }
    }

    if lines.is_empty() {
        lines.push(indented_line("", theme::RESPONSE_FG));
    }
    lines
}

/// One source grapheme: its byte range in the line buffer plus its display width.
#[derive(Clone, Copy, Debug)]
struct Grapheme {
    start: usize,
    end: usize,
    width: usize,
    whitespace: bool,
}

/// A wrapping unit: one word and the whitespace that follows it, as byte ranges.
#[derive(Clone, Copy, Debug, Default)]
struct Fragment {
    word: (usize, usize),
    word_width: usize,
    whitespace: (usize, usize),
    whitespace_width: usize,
}

/// Accumulates the word and whitespace ranges of one [`Fragment`].
#[derive(Default)]
struct FragmentBuilder {
    word_start: Option<usize>,
    word_end: usize,
    word_width: usize,
    whitespace_start: Option<usize>,
    whitespace_end: usize,
    whitespace_width: usize,
}

impl FragmentBuilder {
    fn push_word(&mut self, grapheme: &Grapheme) {
        self.word_start.get_or_insert(grapheme.start);
        self.word_end = grapheme.end;
        self.word_width += grapheme.width;
    }

    fn push_whitespace(&mut self, grapheme: &Grapheme) {
        self.whitespace_start.get_or_insert(grapheme.start);
        self.whitespace_end = grapheme.end;
        self.whitespace_width += grapheme.width;
    }

    fn has_word(&self) -> bool {
        self.word_start.is_some()
    }

    fn has_whitespace(&self) -> bool {
        self.whitespace_start.is_some()
    }

    fn take(&mut self) -> Fragment {
        let fragment = Fragment {
            word: (self.word_start.unwrap_or(0), self.word_end),
            word_width: self.word_width,
            whitespace: (self.whitespace_start.unwrap_or(0), self.whitespace_end),
            whitespace_width: self.whitespace_width,
        };
        *self = Self::default();
        fragment
    }
}

/// Groups graphemes into word fragments, splitting any word wider than `available`.
fn split_fragments(graphemes: &[Grapheme], available: usize) -> Vec<Fragment> {
    let mut fragments: Vec<Fragment> = Vec::new();
    let mut builder = FragmentBuilder::default();

    for grapheme in graphemes {
        if grapheme.whitespace {
            builder.push_whitespace(grapheme);
            continue;
        }
        if builder.has_whitespace() {
            fragments.push(builder.take());
        }
        builder.push_word(grapheme);
    }
    if builder.has_word() || builder.has_whitespace() {
        fragments.push(builder.take());
    }

    let mut split: Vec<Fragment> = Vec::with_capacity(fragments.len());
    for fragment in fragments {
        if fragment.word_width <= available {
            split.push(fragment);
            continue;
        }
        let mut chunk = FragmentBuilder::default();
        let word = graphemes.iter().filter(|grapheme| {
            grapheme.start >= fragment.word.0 && grapheme.start < fragment.word.1
        });
        for grapheme in word {
            if grapheme.width > 0
                && chunk.has_word()
                && chunk.word_width + grapheme.width > available
            {
                split.push(chunk.take());
            }
            chunk.push_word(grapheme);
        }
        let mut tail = chunk.take();
        tail.whitespace = fragment.whitespace;
        tail.whitespace_width = fragment.whitespace_width;
        split.push(tail);
    }
    split
}

/// Greedy first fit: returns the fragment range placed on each output line.
fn first_fit(fragments: &[Fragment], available: usize) -> Vec<Range<usize>> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut width = 0;

    for (index, fragment) in fragments.iter().enumerate() {
        if width + fragment.word_width > available && index > start {
            lines.push(start..index);
            start = index;
            width = 0;
        }
        width += fragment.word_width + fragment.whitespace_width;
    }
    lines.push(start..fragments.len());
    lines
}

/// Appends one byte range, split into spans at style boundaries.
fn push_styled_range(
    spans: &mut Vec<Span<'static>>,
    content: &str,
    runs: &[(usize, Style)],
    range: (usize, usize),
) {
    if range.0 >= range.1 {
        return;
    }
    for (index, (start, style)) in runs.iter().enumerate() {
        let stop = runs.get(index + 1).map_or(content.len(), |(next, _)| *next);
        let from = (*start).max(range.0);
        let to = stop.min(range.1);
        if from >= to {
            continue;
        }
        if let Some(span) = spans.last_mut().filter(|span| span.style == *style) {
            span.content.to_mut().push_str(&content[from..to]);
        } else {
            spans.push(Span::styled(content[from..to].to_owned(), *style));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::chat::ToolStatus;
    use ratatui::layout::Alignment;

    /// Reference implementation: the `ratatui-textwrap` wrapper this module replaced,
    /// kept as an oracle. Pinned in `[dev-dependencies]` so its behaviour cannot drift.
    fn reference_wrap(text: &str, width: usize) -> Vec<Line<'static>> {
        let options = tui_markdown::Options::new(MarkdownStyleSheet);
        let markdown = tui_markdown::from_str_with_options(text, &options);
        let response_style = Style::default().fg(theme::RESPONSE_FG);
        let available =
            u16::try_from(width.saturating_sub(theme::CHAT_PADDING).max(1)).unwrap_or(u16::MAX);
        let wrapped = ratatui_textwrap::TextWrapper::new().wrap(markdown.lines, available);
        let prefix = " ".repeat(theme::CHAT_PADDING);
        let mut lines: Vec<Line<'static>> = wrapped
            .lines
            .into_iter()
            .map(|mut line| {
                let base = response_style.patch(line.style);
                for span in &mut line.spans {
                    span.style = base.patch(span.style);
                }
                line.spans.insert(0, Span::styled(prefix.clone(), base));
                line
            })
            .collect();
        if lines.is_empty() {
            lines.push(indented_line("", theme::RESPONSE_FG));
        }
        lines
    }

    /// One wrapped line: line style, alignment and per-cell span styles.
    type RenderedLine = (Style, Option<Alignment>, Vec<(char, Style)>);

    /// Line styles, alignment and per-cell span styles, for comparison.
    fn rendered(lines: &[Line<'static>]) -> Vec<RenderedLine> {
        lines
            .iter()
            .map(|line| {
                (
                    line.style,
                    line.alignment,
                    line.spans
                        .iter()
                        .flat_map(|span| span.content.chars().map(|c| (c, span.style)))
                        .collect(),
                )
            })
            .collect()
    }

    #[test]
    fn maps_scroll_endpoints_to_scrollbar_endpoints() {
        assert_eq!(scrollbar_position(0, 80, 100), 0);
        assert_eq!(scrollbar_position(40, 80, 100), 50);
        assert_eq!(scrollbar_position(80, 80, 100), 99);
    }

    fn tool(title: &str, status: ToolStatus) -> Entry {
        Entry::ToolCall {
            id: title.into(),
            name: "bash".into(),
            title: Some(title.into()),
            arguments: r#"{"command":"ls"}"#.into(),
            output: String::new(),
            status,
        }
    }

    fn done(title: &str) -> Entry {
        tool(title, ToolStatus::Completed)
    }

    fn running(title: &str) -> Entry {
        tool(title, ToolStatus::Running)
    }

    /// Settled, closed and 80 columns wide.
    fn inputs(revision: u64) -> LayoutInputs {
        LayoutInputs {
            revision,
            width: 80,
            live: false,
            open: false,
        }
    }

    fn live(revision: u64) -> LayoutInputs {
        LayoutInputs {
            live: true,
            ..inputs(revision)
        }
    }

    fn texts(layout: &TranscriptLayout) -> Vec<String> {
        layout
            .lines()
            .iter()
            .map(|line| {
                let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
                text.trim().to_owned()
            })
            .collect()
    }

    fn laid_out(entries: &[Entry], inputs: LayoutInputs) -> Vec<String> {
        let mut layout = TranscriptLayout::default();
        layout.sync(entries, inputs);
        texts(&layout)
    }

    /// Overwrite a cached line, to see later whether it was drawn again.
    fn plant(layout: &mut TranscriptLayout, text: &str) {
        let line = texts(layout)
            .iter()
            .position(|line| line == text)
            .unwrap_or_else(|| panic!("no line {text:?} in {:?}", texts(layout)));
        layout.lines[line] = Line::from("planted");
    }

    #[test]
    fn transcript_layout_reuses_unchanged_entries() {
        let mut entries = vec![Entry::Prompt("first".into()), done("one")];
        let mut layout = TranscriptLayout::default();
        layout.sync(&entries, inputs(1));
        plant(&mut layout, "first");

        entries.push(Entry::Response("second".into()));
        layout.sync(&entries, inputs(2));

        assert!(texts(&layout).contains(&"planted".to_owned()));
        assert_eq!(layout.entries, entries);
    }

    #[test]
    fn transcript_layout_rebuilds_on_width_change() {
        let entries = vec![Entry::Response("abcdefgh".into())];
        let mut layout = TranscriptLayout::default();
        let narrow = LayoutInputs {
            width: 12,
            ..inputs(1)
        };
        layout.sync(&entries, narrow);
        let narrow_height = layout.height();
        layout.sync(&entries, inputs(1));

        assert!(layout.height() < narrow_height);
    }

    #[test]
    fn calls_are_summed_up_between_the_things_to_read() {
        let entries = [
            done("one"),
            done("two"),
            Entry::Reasoning("The port is taken.".into()),
            done("checking the port"),
            Entry::Response("Postgres uses it.".into()),
        ];

        assert_eq!(
            laid_out(&entries, inputs(1)),
            [
                "",
                "✓ Ran 2 tools",
                "",
                "The port is taken.",
                "",
                "✓ checking the port",
                "",
                "Postgres uses it.",
                "",
            ]
        );
    }

    #[test]
    fn a_report_is_one_line_until_the_details_are_opened() {
        let report = |outcome, text: &str| {
            Entry::SubagentReport(agent::SubagentReport {
                name: "scout".into(),
                outcome,
                text: text.into(),
            })
        };
        let entries = [
            done("spawning"),
            report(
                agent::SubagentOutcome::Finished,
                "Three callers.\nAll in a.rs.",
            ),
            report(agent::SubagentOutcome::Failed("HTTP 500".into()), ""),
        ];

        assert_eq!(
            laid_out(&entries, inputs(1)),
            [
                "",
                "✓ spawning",
                "",
                "✓ scout finished",
                "",
                "",
                "✗ scout failed: HTTP 500",
                "",
            ]
        );
        let open = LayoutInputs {
            open: true,
            ..inputs(1)
        };
        let opened = laid_out(&entries[1..], open);
        assert_eq!(
            opened[1..4],
            ["✓ scout finished", "Three callers.", "All in a.rs."]
        );
    }

    /// A prompt brings no blank line of its own, unlike everything else.
    #[test]
    fn a_run_is_set_apart_from_the_prompts_around_it() {
        let entries = [
            Entry::Prompt("go".into()),
            done("one"),
            Entry::Prompt("stop".into()),
        ];

        assert_eq!(
            laid_out(&entries, inputs(1)),
            ["", "go", "", "", "✓ one", "", "", "stop", ""]
        );
    }

    #[test]
    fn the_next_call_replaces_the_line_of_a_live_run() {
        let mut entries = vec![Entry::Prompt("go".into()), running("one")];
        let mut layout = TranscriptLayout::default();
        layout.sync(&entries, live(1));
        let height = layout.height();

        entries[1] = done("one");
        entries.push(running("two"));
        layout.sync(&entries, live(2));

        assert_eq!(layout.height(), height, "the line must not move");
        assert!(texts(&layout).iter().any(|line| line.ends_with(" two")));
        assert!(!texts(&layout).iter().any(|line| line.ends_with(" one")));
    }

    /// A turn can end on a tool call, so nothing follows the run to close it.
    #[test]
    fn a_run_settles_when_the_agent_stops() {
        let entries = [done("one"), done("two")];
        let mut layout = TranscriptLayout::default();
        layout.sync(&entries, live(1));
        assert!(texts(&layout).contains(&"✓ two".to_owned()));

        layout.sync(&entries, inputs(1));
        assert!(texts(&layout).contains(&"✓ Ran 2 tools".to_owned()));
    }

    #[test]
    fn a_new_turn_does_not_reopen_an_earlier_run() {
        let entries = [done("one"), done("two"), Entry::Prompt("next".into())];
        assert!(laid_out(&entries, live(1)).contains(&"✓ Ran 2 tools".to_owned()));
    }

    #[test]
    fn a_spinner_tick_wraps_nothing_again() {
        let entries = [Entry::Prompt("go".into()), running("one")];
        let mut layout = TranscriptLayout::default();
        layout.sync(&entries, live(1));
        plant(&mut layout, "go");

        layout.sync(&entries, live(1));

        assert!(texts(&layout).contains(&"planted".to_owned()));
        let drawn = |frame| {
            let lines = layout.viewport(0, layout.height(), frame);
            let text: Vec<String> = lines.iter().map(Line::to_string).collect();
            text.join("\n")
        };
        assert!(drawn("⠙").contains("⠙ one"));
        assert!(drawn("⠹").contains("⠹ one"));
    }

    #[test]
    fn the_spinner_is_found_when_scrolled() {
        let entries = [Entry::Prompt("go".into()), running("one")];
        let mut layout = TranscriptLayout::default();
        layout.sync(&entries, live(1));

        let lines = layout.viewport(2, 3, "⠹");
        assert!(lines.iter().any(|line| line.to_string().contains("⠹ one")));
        // Scrolled past it.
        assert!(layout.viewport(5, 3, "⠹").len() <= 1);
    }

    #[test]
    fn a_change_in_one_run_leaves_earlier_runs_alone() {
        let mut entries = vec![done("one"), Entry::Reasoning("hmm".into()), running("two")];
        let mut layout = TranscriptLayout::default();
        layout.sync(&entries, live(1));
        plant(&mut layout, "✓ one");

        entries[2] = done("two");
        layout.sync(&entries, live(2));

        assert!(texts(&layout).contains(&"planted".to_owned()));
        assert!(texts(&layout).contains(&"✓ two".to_owned()));
    }

    /// The cache is only an optimisation: after every step of a turn it must
    /// hold exactly what drawing from scratch would give.
    #[test]
    fn updating_step_by_step_equals_drawing_from_scratch() {
        let steps: Vec<(Vec<Entry>, bool)> = {
            let prompt = Entry::Prompt("go".into());
            let blank = Entry::Reasoning("\n".into());
            let thought = Entry::Reasoning("\nhmm".into());
            let answer = Entry::Response("done".into());
            vec![
                (vec![prompt.clone()], true),
                (vec![prompt.clone(), running("a")], true),
                (vec![prompt.clone(), done("a")], true),
                (vec![prompt.clone(), done("a"), running("b")], true),
                (vec![prompt.clone(), done("a"), done("b"), blank], true),
                // The blank reasoning turns into something to read.
                (
                    vec![prompt.clone(), done("a"), done("b"), thought.clone()],
                    true,
                ),
                (
                    vec![
                        prompt.clone(),
                        done("a"),
                        done("b"),
                        thought.clone(),
                        running("c"),
                    ],
                    true,
                ),
                (
                    vec![
                        prompt.clone(),
                        done("a"),
                        done("b"),
                        thought.clone(),
                        done("c"),
                        answer.clone(),
                    ],
                    true,
                ),
                (
                    vec![
                        prompt.clone(),
                        done("a"),
                        done("b"),
                        thought,
                        done("c"),
                        answer,
                    ],
                    false,
                ),
                // A fresh session replaces everything.
                (vec![prompt], false),
                (vec![], false),
            ]
        };

        for open in [false, true] {
            let mut cached = TranscriptLayout::default();
            for (revision, (entries, live)) in steps.iter().enumerate() {
                let inputs = LayoutInputs {
                    revision: revision as u64,
                    width: 80,
                    live: *live,
                    open,
                };
                cached.sync(entries, inputs);
                let mut fresh = TranscriptLayout::default();
                fresh.sync(entries, inputs);

                assert!(entries.is_empty() || fresh.height() > 0);
                assert_eq!(cached.lines, fresh.lines, "step {revision}, open {open}");
                assert_eq!(cached.spinning, fresh.spinning, "step {revision}");
            }
        }
    }

    #[test]
    fn a_place_in_the_transcript_is_found_again_after_opening() {
        let entries = [
            Entry::Prompt("go".into()),
            done("one"),
            done("two"),
            Entry::Response("the answer".into()),
        ];
        let mut layout = TranscriptLayout::default();
        layout.sync(&entries, inputs(1));
        let answer = |layout: &TranscriptLayout| {
            texts(layout)
                .iter()
                .position(|line| line == "the answer")
                .expect("the answer is drawn")
        };
        let closed_line = answer(&layout);
        let anchor = layout.anchor_at(closed_line).expect("an anchor");

        layout.sync(
            &entries,
            LayoutInputs {
                open: true,
                ..inputs(1)
            },
        );

        assert!(answer(&layout) > closed_line, "opening adds lines above");
        assert_eq!(layout.line_of(anchor), answer(&layout));
    }

    #[test]
    fn a_place_inside_a_closed_run_falls_back_to_the_run() {
        let entries = [done("one"), done("two"), Entry::Response("x".into())];
        let mut layout = TranscriptLayout::default();
        let open = LayoutInputs {
            open: true,
            ..inputs(1)
        };
        layout.sync(&entries, open);
        let anchor = layout.anchor_at(5).expect("an anchor");

        layout.sync(&entries, inputs(1));

        assert!(layout.line_of(anchor) <= 1, "{}", layout.line_of(anchor));
    }

    #[test]
    fn wrap_markdown_breaks_at_word_boundaries() {
        let width = theme::CHAT_PADDING + 20;
        let lines = wrap_markdown("one two three four five six", width);
        let available = 20;
        for line in &lines {
            assert!(line.width() <= theme::CHAT_PADDING + available);
        }
        // No line may end mid-word: re-joining lines with a single space must
        // reproduce the original words (the wrapper trims the break space).
        let joined: Vec<String> = lines
            .iter()
            .map(|line| {
                let text: String = line
                    .spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect();
                text[theme::CHAT_PADDING..].to_string()
            })
            .collect();
        let rejoined = joined.join(" ");
        assert_eq!(
            rejoined.split_whitespace().collect::<Vec<_>>(),
            ["one", "two", "three", "four", "five", "six"]
        );
        assert_eq!(joined.len(), lines.len());
    }

    #[test]
    fn wrap_markdown_hard_splits_overlong_words() {
        let width = theme::CHAT_PADDING + 10;
        let lines = wrap_markdown("abcdefghijklmno", width);
        assert!(lines.len() > 1);
        for line in &lines {
            assert!(line.width() <= theme::CHAT_PADDING + 10);
        }
        let joined: String = lines
            .iter()
            .flat_map(|line| line.spans.iter().map(|span| span.content.as_ref()))
            .collect();
        // Overlong words are split at grapheme boundaries; collapse whitespace
        // before comparing so each line's leading padding is ignored.
        assert_eq!(
            joined.split_whitespace().collect::<String>(),
            "abcdefghijklmno"
        );
    }

    #[test]
    fn wrap_markdown_preserves_styles_across_wrap_point() {
        let width = theme::CHAT_PADDING + 12;
        let lines = wrap_markdown("plain **bold text here**", width);
        let bolds: Vec<bool> = lines
            .iter()
            .map(|line| {
                line.spans.iter().any(|span| {
                    span.style
                        .add_modifier
                        .contains(ratatui::style::Modifier::BOLD)
                })
            })
            .collect();
        // The bold run continues onto the second line, so both carry a bold span.
        assert!(bolds.iter().take(2).all(|bold| *bold), "{bolds:?}");
    }

    #[test]
    fn wrap_markdown_empty_input_yields_padded_line() {
        let lines = wrap_markdown("", theme::CHAT_PADDING + 10);
        assert_eq!(lines.len(), 1);
        let text: String = lines[0]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(text.trim().is_empty());
    }

    #[test]
    fn wrap_markdown_matches_reference_wrapper() {
        let cases = [
            "The quick brown fox jumps over the lazy dog and keeps going for a while.",
            "supercalifragilisticexpialidociousandthensomemoreletters",
            "prefix supercalifragilisticexpialidociousandmore suffix words here",
            "See https://example.com/a/very/long/path/that/never/ends/index.html now.",
            "alpha  beta   gamma    delta",
            "    indented text keeps its leading spaces",
            "trailing spaces here   ",
            "     ",
            "",
            "\n",
            "a\n\n\n\nb",
            "First paragraph.\n\nSecond paragraph with several more words.",
            "## Heading words here\nBody after the heading with more words.",
            "- first bullet item with words\n- second bullet item with more words",
            "> quoted text that is fairly long and wraps somewhere\n> next line",
            "Use `inline code` and **bold text that wraps somewhere** here.",
            "[link](https://example.com/docs) and more text after it",
            "日本語のテキストがここにあります。これは折り返しのテストです。",
            "abc 界界 def 界 ghi jkl",
            "hello 👍 world 🎉 done now",
            "family 👨‍👩‍👧 here and more words",
            "cafe\u{301} nai\u{776}ve text here",
            "non\u{a0}breaking and zero\u{200b}width space text",
            "a\tb\tc and more text here",
            "word, word. word! word? word; word: word--",
        ];
        for text in cases {
            for width in 1..=70 {
                assert_eq!(
                    rendered(&reference_wrap(text, width)),
                    rendered(&wrap_markdown(text, width)),
                    "{text:?} at width {width}"
                );
            }
        }
    }

    #[test]
    fn wrap_markdown_matches_reference_wrapper_on_generated_inputs() {
        let tokens = [
            "a",
            "b",
            "word",
            "longwordlongwordlong",
            " ",
            "  ",
            "\n",
            "\n\n",
            "*",
            "**",
            "_",
            "#",
            "-",
            "1.",
            ">",
            "|",
            "---",
            "日",
            "👍",
            "e\u{301}",
            "\u{a0}",
            "\u{200b}",
            ",",
            "!",
            "(",
        ];
        let mut state: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state as usize) % bound
        };

        for _ in 0..150 {
            let mut text = String::new();
            for _ in 0..1 + next(30) {
                text.push_str(tokens[next(tokens.len())]);
            }
            for width in [3, 5, 8, 12, 20, 34, 55, 89] {
                assert_eq!(
                    rendered(&reference_wrap(&text, width)),
                    rendered(&wrap_markdown(&text, width)),
                    "{text:?} at width {width}"
                );
            }
        }
    }

    #[test]
    fn wrap_markdown_keeps_graphemes_intact() {
        let width = theme::CHAT_PADDING + 8;
        let lines = wrap_markdown("界界 e\u{301}x 👨‍👩‍👧 done", width);
        let joined: String = lines
            .iter()
            .flat_map(|line| line.spans.iter().map(|span| span.content.as_ref()))
            .collect();
        assert!(joined.contains("界界"), "{joined:?}");
        assert!(joined.contains("e\u{301}"), "{joined:?}");
        assert!(joined.contains("👨‍👩‍👧"), "{joined:?}");
        for line in &lines {
            assert!(
                line.width() <= width,
                "{:?} exceeds the wrap width",
                line.width()
            );
        }
    }
}
