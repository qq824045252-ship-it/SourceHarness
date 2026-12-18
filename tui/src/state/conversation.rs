use super::{AppState, ConvoRowFlash, FocusPane};
use crate::scrollbar::ScrollbarDrag;
use std::time::{Duration, Instant};

impl AppState {
    /// Scrolls the conversation by `delta_from_bottom` lines, where a positive delta moves
    /// towards the head of the log and a negative delta moves towards the tail.
    ///
    /// The offset is clamped to the last measured `convo_max_scroll`, so repeated wheel
    /// ticks at the head no longer accumulate an invisible backlog, and
    /// `convo_scroll_start` stays in sync for document-space selection.
    pub fn scroll_convo(&mut self, delta_from_bottom: isize) {
        self.convo_row_flash = None;
        let cur = (self.scroll_from_bottom as usize).min(self.convo_max_scroll);
        let next = if delta_from_bottom >= 0 {
            cur.saturating_add(delta_from_bottom as usize)
        } else {
            cur.saturating_sub(delta_from_bottom.unsigned_abs())
        }
        .min(self.convo_max_scroll);
        self.scroll_from_bottom = next.min(u16::MAX as usize) as u16;
        self.convo_scroll_start = self.convo_max_scroll.saturating_sub(next);
    }

    /// Jumps the viewport to the previous (`-1`) or next (`1`) own-prompt band so the log can be
    /// walked without a wheel. A prompt is brought to the top of the viewport, which keeps its
    /// whole block readable while the following answer stays visible underneath.
    ///
    /// `convo_user_rows` is recorded by the render pass, so a jump before the first frame is a
    /// no-op rather than a jump to nowhere.
    pub fn jump_to_prompt(&mut self, direction: isize) {
        if self.convo_user_rows.is_empty() {
            return;
        }
        self.convo_row_flash = None;
        let first = self.convo_scroll_start;
        let target = if direction < 0 {
            self.convo_user_rows.iter().rev().copied().find(|r| *r < first)
        } else {
            self.convo_user_rows.iter().copied().find(|r| *r > first)
        };
        let Some(row) = target else {
            return;
        };
        self.convo_scroll_start = row.min(self.convo_max_scroll);
        self.scroll_from_bottom = self
            .convo_max_scroll
            .saturating_sub(self.convo_scroll_start)
            .min(u16::MAX as usize) as u16;
    }

    /// Maps a terminal `(col, row)` to a clamped conversation `(display_col, visual_line_idx)`
    /// in document space, so the selection survives scrolling.
    pub fn convo_doc_pos(&self, col: u16, row: u16) -> Option<(u16, usize)> {
        if self.convo_area.width == 0 || self.convo_area.height == 0 {
            return None;
        }
        let area = self.convo_area;
        let last_col = area.x.saturating_add(area.width);
        let last_row = area.y.saturating_add(area.height.saturating_sub(1));
        let rel_col = col.clamp(area.x, last_col) - area.x;
        let rel_row = row.clamp(area.y, last_row) - area.y;
        Some((
            rel_col,
            self.convo_scroll_start.saturating_add(rel_row as usize),
        ))
    }

    /// Starts a scroll-column drag when `(col, row)` lands on the column drawn by the last
    /// frame.
    ///
    /// A press on the thumb keeps the grabbed point under the pointer; a press on the bare
    /// track snaps the thumb top to the pointer, which doubles as a jump to that part of the
    /// log and gives the drag an immediate anchor.
    pub fn begin_convo_scrollbar_drag(&mut self, col: u16, row: u16) -> bool {
        let Some(geometry) = self.convo_scrollbar else {
            return false;
        };
        if !geometry.contains(col, row) {
            return false;
        }
        self.convo_row_flash = None;
        let drag = ScrollbarDrag::new(geometry, row);
        let jump = (!drag.on_thumb()).then(|| drag.scroll_start(row, self.convo_max_scroll));
        self.selection = None;
        self.convo_scrollbar_drag = Some(drag);
        // Grabbing the thumb leaves the log where it is; only a bare-track press jumps, so
        // picking the thumb up cannot nudge the viewport by a rounding row.
        if let Some(start) = jump {
            self.set_convo_scroll_start(start);
        }
        true
    }

    /// Follows the pointer during a drag, clamped to the track.
    pub fn move_convo_scrollbar_to(&mut self, row: u16) {
        self.convo_row_flash = None;
        let Some(drag) = self.convo_scrollbar_drag else {
            return;
        };
        let start = drag.scroll_start(row, self.convo_max_scroll);
        self.set_convo_scroll_start(start);
    }

    /// Ends a drag, reporting whether one was in flight so the release is not also treated as
    /// the end of a text selection.
    pub fn end_convo_scrollbar_drag(&mut self) -> bool {
        self.convo_scrollbar_drag.take().is_some()
    }

    /// Moves the viewport to `start`, keeping the offset the renderer measures from in sync.
    fn set_convo_scroll_start(&mut self, start: usize) {
        let start = start.min(self.convo_max_scroll);
        self.convo_scroll_start = start;
        self.scroll_from_bottom = self
            .convo_max_scroll
            .saturating_sub(start)
            .min(u16::MAX as usize) as u16;
    }

    /// Puts `visual_row` at the top of the viewport, clamped like every other scroll path.
    pub fn jump_convo_to_row(&mut self, visual_row: usize) {
        self.set_convo_scroll_start(visual_row);
    }

    /// Jumps the log to a scrollbar marker and leaves a short-lived highlight on the target row.
    ///
    /// The marker's entry index is resolved against the latest rendered rows, so streaming output
    /// or a resize between press and release cannot make the jump land on a stale row. The
    /// timeline selection is kept in sync and any collapsed discarded group hiding the node is
    /// expanded, so the highlight can never point at an invisible node.
    pub fn jump_to_convo_marker(
        &mut self,
        visual_row: usize,
        entry_idx: Option<usize>,
        timeline_flat_idx: Option<usize>,
    ) {
        let target_row = entry_idx
            .and_then(|idx| self.convo_entry_rows.get(idx).copied())
            .unwrap_or(visual_row);
        self.selection = None;
        self.focus = FocusPane::Input;
        self.pending_rollback = None;
        self.jump_convo_to_row(target_row);
        self.convo_row_flash = Some(ConvoRowFlash {
            entry_idx,
            fallback_visual_row: target_row,
            started_at: Instant::now(),
        });
        if let Some(flat_idx) = timeline_flat_idx {
            self.reveal_timeline_node(flat_idx);
            self.selected_timeline_idx = flat_idx;
        }
    }

    /// Resolves the current row of the flash target while it is still alive.
    pub fn active_convo_flash_row(&self) -> Option<usize> {
        let flash = self
            .convo_row_flash
            .filter(|flash| flash.started_at.elapsed() < Duration::from_millis(1200))?;
        Some(
            flash
                .entry_idx
                .and_then(|idx| self.convo_entry_rows.get(idx).copied())
                .unwrap_or(flash.fallback_visual_row),
        )
    }

    /// Highest-priority marker painted on `(col, row)` of the conversation scroll column.
    ///
    /// The hit test runs against the geometry of the last drawn frame, exactly like the thumb
    /// drag does, so a click always lands on the cell the reader is pointing at.
    pub fn convo_marker_index_at(&self, col: u16, row: u16) -> Option<usize> {
        let geometry = self.convo_scrollbar?;
        if !geometry.contains(col, row) {
            return None;
        }
        self.convo_markers
            .iter()
            .enumerate()
            .filter(|(_, marker)| marker.track_row == row)
            .max_by_key(|(_, marker)| (marker.kind.priority(), marker.visual_row))
            .map(|(idx, _)| idx)
    }

    /// Tracks the marker under the pointer, reporting whether the hover changed.
    ///
    /// A drag owns the pointer, so the card is suppressed while one is in flight; returning
    /// `false` for an unchanged target keeps the caller from treating every motion as news.
    pub fn update_convo_marker_hover(&mut self, col: u16, row: u16) -> bool {
        let next = if self.convo_scrollbar_drag.is_some() {
            None
        } else {
            self.convo_marker_index_at(col, row)
        };
        if self.hovered_convo_marker == next {
            return false;
        }
        self.hovered_convo_marker = next;
        true
    }
}
