use super::tool_run::spinner_frame;
use super::transcript::{Anchor, LayoutInputs, TranscriptLayout, scrollbar_position};
use crate::core::{ChatController, Entry};
use crate::root::AlanAction;
use crate::views::theme;
use alan_tui::component::{ActionStatus, Component, RenderContext};
use alan_tui::context::Context;
use alan_tui::selection;
use alan_tui::selection::{Selection, SelectionMode, TextPosition};
use alan_tui::{Subscription, SubscriptionEvent};
use crossterm::event::{
    Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use futures_util::Stream;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::Text;
use ratatui::widgets::{Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState};
use std::cell::RefCell;
use std::time::{Duration, Instant};

/// Lines moved per mouse-wheel notch.
const WHEEL_LINES_PER_NOTCH: isize = 1;

/// Hard bound on accumulated wheel notches.
const MAX_PENDING_WHEEL: isize = 48;

const MOMENTUM_IDLE_TICKS: u16 = 16;

/// Keeps track of entries
pub struct ChatHistory {
    view: RefCell<View>,
    /// for scrolling
    momentum: Option<Subscription>,
    momentum_idle: u16,
    /// Spinners turn with the time since here. The chat view already repaints
    /// at a fixed rate while the agent works, so they need no timer.
    started: Instant,
}

struct View {
    layout: TranscriptLayout,
    /// Current rendered top line.
    scroll_offset: usize,
    /// Desired top line. Kept equal to `scroll_offset` for immediate input response.
    scroll_target: usize,
    /// Keep viewport pinned to newest content while true.
    follow_output: bool,
    /// Last rendered viewport height. Input events use it before the next
    /// render clamps it again.
    viewport_height: usize,
    max_scroll: usize,
    /// Active text selection in the transcript.
    selection: Option<Selection>,
    /// Wheel notches accumulated since the last flush. Trackpad swipes emit
    /// hundreds of events; they are coalesced and applied once per tick
    /// instead of one redraw per event.
    pending_wheel: isize,
    /// Last click timestamp, position and consecutive click count for
    /// double/triple-click detection.
    last_click: Option<(Instant, u16, u16, u8)>,
    /// Whether tool calls are listed under their run.
    details_open: bool,
    /// The place to scroll back to once the toggled transcript is laid out.
    anchor: Option<Anchor>,
}

impl Default for View {
    fn default() -> Self {
        Self {
            layout: TranscriptLayout::default(),
            scroll_offset: 0,
            scroll_target: 0,
            follow_output: true,
            viewport_height: 0,
            max_scroll: 0,
            selection: None,
            pending_wheel: 0,
            last_click: None,
            details_open: false,
            anchor: None,
        }
    }
}

impl ChatHistory {
    pub fn new() -> Self {
        Self {
            view: RefCell::new(View::default()),
            momentum: None,
            momentum_idle: 0,
            started: Instant::now(),
        }
    }

    /// List the tool calls under each run, or go back to one line per run.
    pub fn toggle_details(&mut self) {
        self.view.borrow_mut().toggle_details();
    }

    /// Whether wheel notches are queued and need a flush this tick.
    pub fn has_pending_wheel(&self) -> bool {
        self.view.borrow().pending_wheel != 0
    }

    fn tick(&mut self) -> bool {
        self.view.borrow_mut().flush_wheel()
    }

    /// Start the momentum ticker if wheel notches are queued and it is not
    /// already running. The ticker applies one capped flush step per
    /// `MOMENTUM_TICK_INTERVAL`, requests a redraw only when the viewport
    /// actually moved, and cancels itself after `MOMENTUM_IDLE_TICKS` idle
    /// ticks — so no timer runs once scrolling settles.
    fn ensure_momentum(&mut self, cx: &mut Context<'_, Self, AlanAction>) {
        if self.momentum.is_some() || self.view.borrow().pending_wheel == 0 {
            return;
        }
        self.momentum_idle = 0;
        self.momentum = Some(cx.subscribe_stream(momentum_ticks(), |event, chat, cx| {
            match event {
                SubscriptionEvent::Item(()) => {}
                SubscriptionEvent::Closed => {
                    chat.momentum = None;
                    return;
                }
            }
            if chat.tick() {
                cx.notify();
            }
            if chat.has_pending_wheel() {
                chat.momentum_idle = 0;
            } else {
                chat.momentum_idle += 1;
                if chat.momentum_idle >= MOMENTUM_IDLE_TICKS {
                    chat.momentum = None;
                }
            }
        }));
    }

    pub fn stick_to_bottom(&self) {
        let mut view = self.view.borrow_mut();
        view.follow_output = true;
        view.scroll_target = view.max_scroll;
        view.scroll_offset = view.max_scroll;
        view.pending_wheel = 0;
    }

    /// Whether there is a non-empty selection active.
    pub fn has_active_selection(&self) -> bool {
        self.view
            .borrow()
            .selection
            .as_ref()
            .is_some_and(|s| !s.is_empty())
    }

    /// Clear the active selection (used by Esc in the parent).
    pub fn clear_selection(&mut self) {
        self.view.borrow_mut().selection = None;
    }

    fn push_wheel(&mut self, delta: isize) {
        let mut view = self.view.borrow_mut();
        view.pending_wheel =
            (view.pending_wheel + delta).clamp(-MAX_PENDING_WHEEL, MAX_PENDING_WHEEL);
    }
}

impl View {
    /// Toggling moves every line below a run, so whoever is reading older text
    /// keeps their place and a selection, which is a range of lines, is dropped.
    fn toggle_details(&mut self) {
        self.anchor = if self.follow_output {
            None
        } else {
            self.layout.anchor_at(self.scroll_offset)
        };
        self.details_open = !self.details_open;
        self.selection = None;
    }

    fn sync_layout(&mut self, entries: &[Entry], revision: u64, width: u16, live: bool) {
        self.layout.sync(
            entries,
            LayoutInputs {
                revision,
                width,
                live,
                open: self.details_open,
            },
        );
        if let Some(anchor) = self.anchor.take() {
            self.scroll_offset = self.layout.line_of(anchor);
            self.scroll_target = self.scroll_offset;
        }
    }

    fn scroll_by(&mut self, delta: isize) -> bool {
        let current = if self.follow_output {
            self.max_scroll
        } else {
            self.scroll_target
        };
        let target = if delta.is_negative() {
            current.saturating_sub(delta.unsigned_abs())
        } else {
            current.saturating_add(delta as usize).min(self.max_scroll)
        };
        if target == self.scroll_offset && target == self.scroll_target {
            return false;
        }
        self.scroll_target = target;
        self.scroll_offset = self.scroll_target;
        self.follow_output = self.scroll_offset == self.max_scroll;
        true
    }

    /// Synchronize scroll bounds with the current content/viewport size.
    /// Called during render.
    fn sync_scroll(&mut self, content_height: usize, viewport_height: usize) -> usize {
        self.viewport_height = viewport_height;
        self.max_scroll = content_height.saturating_sub(viewport_height);
        if self.follow_output {
            self.scroll_offset = self.max_scroll;
            self.scroll_target = self.max_scroll;
        } else {
            self.scroll_target = self.scroll_target.min(self.max_scroll);
            self.scroll_offset = self.scroll_offset.min(self.max_scroll);
            if self.scroll_offset == self.scroll_target && self.scroll_target == self.max_scroll {
                self.follow_output = true;
            }
        }
        self.scroll_offset
    }

    /// Apply queued wheel notches, capped per flush so one swipe can't fling
    /// across the whole transcript. Returns true if the viewport moved.
    fn flush_wheel(&mut self) -> bool {
        let pending = std::mem::take(&mut self.pending_wheel);
        if pending == 0 {
            return false;
        }
        let cap = self.viewport_height.clamp(1, 12) as isize;
        let (now, rest) = if pending.abs() > cap {
            (pending.signum() * cap, pending - pending.signum() * cap)
        } else {
            (pending, 0)
        };
        if self.scroll_by(now) {
            self.pending_wheel = rest.clamp(-MAX_PENDING_WHEEL, MAX_PENDING_WHEEL);
            true
        } else {
            false
        }
    }

    fn handle_mouse(&mut self, mouse: &MouseEvent, area: &Rect) -> bool {
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let now = Instant::now();
                let click_count = match self.last_click {
                    Some((t, c, r, n))
                        if c == mouse.column
                            && r == mouse.row
                            && now.duration_since(t).as_millis() <= 500 =>
                    {
                        n + 1
                    }
                    _ => 1,
                };

                let Some(pos) = self.screen_to_text_pos(mouse.column, mouse.row, area) else {
                    return false;
                };
                let lines = self.layout.lines();

                let extend = mouse.modifiers.contains(KeyModifiers::SHIFT)
                    && self
                        .selection
                        .is_some_and(|s| !s.is_dragging && !s.is_empty());
                if extend {
                    if let Some(sel) = &mut self.selection {
                        sel.mode = SelectionMode::Character;
                        sel.word_anchor = None;
                        sel.is_dragging = true;
                        sel.update_cursor(pos, lines);
                    }
                    self.last_click = None;
                    return true;
                }

                if click_count >= 3 {
                    self.selection = Some(Selection::new_line(pos));
                    self.last_click = Some((now, mouse.column, mouse.row, 3));
                    self.copy_selection();
                } else if click_count == 2 && pos.line < lines.len() {
                    let (start_col, end_col) =
                        selection::find_word_bounds_at(&lines[pos.line], pos.col);
                    self.selection = Some(Selection::new_word(pos, start_col, end_col));
                    self.last_click = Some((now, mouse.column, mouse.row, 2));
                    self.copy_selection();
                } else {
                    self.selection = Some(Selection::new(pos));
                    self.last_click = Some((now, mouse.column, mouse.row, click_count));
                }
                true
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let is_dragging = self.selection.as_ref().is_some_and(|s| s.is_dragging);
                if is_dragging {
                    if mouse.row < area.top() {
                        self.scroll_by(-1);
                    } else if mouse.row >= area.bottom() {
                        self.scroll_by(1);
                    }

                    let pos = self.screen_to_text_pos(mouse.column, mouse.row, area);
                    if let (Some(sel), Some(pos)) = (&mut self.selection, pos) {
                        sel.update_cursor(pos, self.layout.lines());
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(sel) = &mut self.selection {
                    sel.is_dragging = false;
                    if sel.is_empty() {
                        self.selection = None;
                    } else {
                        self.copy_selection();
                    }
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    fn screen_to_text_pos(&self, column: u16, row: u16, area: &Rect) -> Option<TextPosition> {
        let rel_row = row.saturating_sub(area.top()) as usize;
        let line = self.scroll_offset.saturating_add(rel_row);
        let col = column.saturating_sub(area.left()) as usize;
        Some(TextPosition::new(line, col))
    }

    fn copy_selection(&mut self) {
        let Some(sel) = &self.selection else {
            return;
        };
        let text = selection::extract_selected_text(self.layout.lines(), sel);
        if text.is_empty() {
            return;
        }

        match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(&text)) {
            Ok(()) => {}
            Err(error) => {
                tracing::debug!(%error, "clipboard: system copy failed, trying OSC 52");
                if let Err(error) = copy_via_osc52(&text) {
                    tracing::debug!(%error, "clipboard: OSC 52 copy failed");
                }
            }
        }
    }
}

impl Component<AlanAction> for ChatHistory {
    fn handle_mouse(
        &mut self,
        mouse: MouseEvent,
        area: Rect,
        cx: &mut Context<'_, Self, AlanAction>,
    ) -> ActionStatus {
        if mouse.kind == MouseEventKind::ScrollUp {
            self.push_wheel(-WHEEL_LINES_PER_NOTCH);
            self.ensure_momentum(cx);
            return ActionStatus::Handled;
        } else if mouse.kind == MouseEventKind::ScrollDown {
            self.push_wheel(WHEEL_LINES_PER_NOTCH);
            self.ensure_momentum(cx);
            return ActionStatus::Handled;
        }
        let changed = self.view.borrow_mut().handle_mouse(&mouse, &area);
        if changed {
            cx.notify();
        }
        ActionStatus::Handled
    }

    fn handle_action(
        &mut self,
        action: &AlanAction,
        cx: &mut Context<'_, Self, AlanAction>,
    ) -> ActionStatus {
        match action {
            AlanAction::Raw(event) => match event {
                // Esc clears an active transcript selection (the editor gets
                // first refusal and pops attachments).
                Event::Key(key)
                    if key.code == KeyCode::Esc
                        && key.kind == KeyEventKind::Press
                        && self.has_active_selection() =>
                {
                    self.clear_selection();
                    cx.notify();
                    ActionStatus::Handled
                }
                _ => ActionStatus::Continue,
            },
            _ => ActionStatus::Continue,
        }
    }

    fn render(&self, frame: &mut Frame, area: Rect, cx: &RenderContext<'_, '_, AlanAction>) {
        let controller = cx.expect_state::<ChatController>();
        let (entries, revision) = (controller.entries(), controller.revision());
        let mut view = self.view.borrow_mut();

        let [content_area, scrollbar_area] =
            Layout::horizontal([Constraint::Min(1), Constraint::Length(1)]).areas(area);
        view.sync_layout(
            entries,
            revision,
            content_area.width.max(1),
            controller.is_busy(),
        );

        let content_height = view.layout.height();
        let viewport_height = usize::from(content_area.height.max(1));
        let scroll = view.sync_scroll(content_height, viewport_height);

        let highlighted_lines = selection::apply_selection_to_lines(
            view.layout.viewport(
                scroll,
                viewport_height,
                spinner_frame(self.started.elapsed()),
            ),
            scroll,
            view.selection.as_ref(),
            theme::SELECTION_BG,
            theme::SELECTION_FG,
        );

        frame.render_widget(Paragraph::new(Text::from(highlighted_lines)), content_area);

        if view.max_scroll > 0 {
            let scrollbar_position = scrollbar_position(scroll, view.max_scroll, content_height);
            let mut scrollbar = ScrollbarState::new(content_height)
                .viewport_content_length(viewport_height)
                .position(scrollbar_position);
            let scrollbar_widget = Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .track_symbol(None)
                .thumb_symbol("▌")
                .thumb_style(Style::default().fg(Color::DarkGray));
            frame.render_stateful_widget(scrollbar_widget, scrollbar_area, &mut scrollbar);
        }
    }
}

fn copy_via_osc52(text: &str) -> std::io::Result<()> {
    write_osc52(&mut std::io::stdout().lock(), text)
}

fn write_osc52<W: std::io::Write>(out: &mut W, text: &str) -> std::io::Result<()> {
    use base64::Engine;
    let payload = base64::engine::general_purpose::STANDARD.encode(text);
    write!(out, "\x1b]52;c;{payload}\x07")?;
    out.flush()
}

fn momentum_ticks() -> impl Stream<Item = ()> + Send + 'static {
    futures_util::stream::unfold(true, |first| async move {
        if !first {
            tokio::time::sleep(Duration::from_millis(16)).await;
        }
        Some(((), false))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::chat::ToolStatus;

    const ROWS: usize = 6;

    fn entries() -> Vec<Entry> {
        let tool = |title: &str| Entry::ToolCall {
            id: title.into(),
            name: "bash".into(),
            title: Some(title.into()),
            arguments: r#"{"command":"ls"}"#.into(),
            output: "a.txt".into(),
            status: ToolStatus::Completed,
        };
        let mut entries = vec![Entry::Prompt("go".into())];
        for n in 0..6 {
            entries.push(tool(&format!("first {n}")));
            entries.push(tool(&format!("second {n}")));
            entries.push(Entry::Response(format!("answer {n}")));
        }
        entries
    }

    fn drawn(view: &mut View, entries: &[Entry]) -> Vec<String> {
        view.sync_layout(entries, 1, 80, false);
        let height = view.layout.height();
        let scroll = view.sync_scroll(height, ROWS);
        view.layout
            .viewport(scroll, ROWS, "⠋")
            .iter()
            .map(|line| line.to_string().trim().to_owned())
            .collect()
    }

    #[test]
    fn opening_and_closing_details_adds_and_removes_the_calls() {
        let entries = entries();
        let mut view = View::default();
        let closed = drawn(&mut view, &entries);
        let closed_height = view.layout.height();

        view.toggle_details();
        drawn(&mut view, &entries);
        assert!(view.layout.height() > closed_height);

        view.toggle_details();
        assert_eq!(drawn(&mut view, &entries), closed);
    }

    #[test]
    fn toggling_while_reading_older_text_keeps_it_in_place() {
        let entries = entries();
        let mut view = View::default();
        drawn(&mut view, &entries);
        while drawn(&mut view, &entries)[0] != "answer 2" {
            assert!(view.scroll_by(-1), "answer 2 is never at the top");
        }

        view.toggle_details();
        assert_eq!(drawn(&mut view, &entries)[0], "answer 2");
        view.toggle_details();
        assert_eq!(drawn(&mut view, &entries)[0], "answer 2");
    }

    #[test]
    fn toggling_at_the_bottom_stays_at_the_bottom() {
        let entries = entries();
        let mut view = View::default();
        drawn(&mut view, &entries);

        view.toggle_details();
        assert!(drawn(&mut view, &entries).contains(&"answer 5".to_owned()));
        assert!(view.follow_output);
    }

    /// A selection is a range of lines, which toggling moves.
    #[test]
    fn toggling_drops_the_selection() {
        let mut view = View {
            selection: Some(Selection::new_line(TextPosition::new(1, 0))),
            ..View::default()
        };
        view.toggle_details();
        assert!(view.selection.is_none());
    }
}
