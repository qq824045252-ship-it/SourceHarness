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
