use super::AppState;

impl AppState {
    /// Scrolls the conversation by `delta_from_bottom` lines, where a positive delta moves
    /// towards the head of the log and a negative delta moves towards the tail.
    ///
    /// The offset is clamped to the last measured `convo_max_scroll`, so repeated wheel
    /// ticks at the head no longer accumulate an invisible backlog, and
    /// `convo_scroll_start` stays in sync for document-space selection.
    pub fn scroll_convo(&mut self, delta_from_bottom: isize) {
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
}
