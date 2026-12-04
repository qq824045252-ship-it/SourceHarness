use super::AppState;

impl AppState {
    pub fn scroll_input(&mut self, delta_down: isize) {
        let base = if self.input_follow_tail {
            self.input_max_scroll
        } else {
            self.input_scroll.min(self.input_max_scroll)
        } as isize;
        let next = (base + delta_down).clamp(0, self.input_max_scroll as isize) as u16;
        self.input_scroll = next;
        self.input_follow_tail = next >= self.input_max_scroll;
    }

    pub fn input_selection_range(&self) -> Option<(usize, usize)> {
        let anchor = self.input_sel_anchor?.min(self.input.len());
        let cursor = self.cursor_byte.min(self.input.len());
        if anchor == cursor {
            None
        } else if anchor < cursor {
            Some((anchor, cursor))
        } else {
            Some((cursor, anchor))
        }
    }

    pub fn delete_input_selection(&mut self) -> bool {
        let Some((start, end)) = self.input_selection_range() else {
            self.input_sel_anchor = None;
            return false;
        };
        self.input.drain(start..end);
        self.cursor_byte = start;
        self.input_sel_anchor = None;
        self.input_follow_tail = true;
        true
    }

    pub fn input_byte_at(&self, col: u16, row: u16) -> usize {
        if self.input_row_cols.is_empty() {
            return 0;
        }
        let first_text_y = self.input_area.y.saturating_add(1);
        let vrow = if row <= first_text_y {
            0
        } else {
            ((row - first_text_y) as usize).min(self.input_row_cols.len() - 1)
        };
        let target_col = col.saturating_sub(self.input_area.x.saturating_add(self.input_label_width));
        let cols = &self.input_row_cols[vrow];
        let mut best = cols.first().map_or(0, |&(_, b)| b);
        for &(c, b) in cols {
            if c <= target_col {
                best = b;
            } else {
                break;
            }
        }
        best.min(self.input.len())
    }

    pub fn select_all_input(&mut self) {
        if !self.input.is_empty() {
            self.input_sel_anchor = Some(0);
            self.cursor_byte = self.input.len();
        }
    }

    pub fn clear_input(&mut self) {
        self.input.clear();
        self.cursor_byte = 0;
        self.input_sel_anchor = None;
        self.input_scroll = 0;
        self.input_max_scroll = 0;
        self.input_follow_tail = true;
    }

    pub fn delete_prev_word(&mut self) {
        if self.delete_input_selection() || self.cursor_byte == 0 {
            return;
        }
        let prefix = &self.input[..self.cursor_byte];
        let mut cut = 0usize;
        let mut seen_non_ws = false;
        for (idx, ch) in prefix.char_indices().rev() {
            if ch.is_whitespace() {
                if seen_non_ws {
                    cut = idx + ch.len_utf8();
                    break;
                }
            } else {
                seen_non_ws = true;
            }
        }
        self.input.drain(cut..self.cursor_byte);
        self.cursor_byte = cut;
        self.input_follow_tail = true;
    }

    pub fn insert_char(&mut self, c: char) {
        self.delete_input_selection();
        self.input.insert(self.cursor_byte, c);
        self.cursor_byte += c.len_utf8();
        self.input_follow_tail = true;
    }

    pub fn insert_str(&mut self, raw: &str) {
        self.delete_input_selection();
        let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
        self.input.insert_str(self.cursor_byte, &normalized);
        self.cursor_byte += normalized.len();
        self.input_follow_tail = true;
    }

    pub fn backspace(&mut self) {
        if self.delete_input_selection() || self.cursor_byte == 0 {
            return;
        }
        if let Some((idx, _)) = self.input[..self.cursor_byte].char_indices().last() {
            self.input.remove(idx);
            self.cursor_byte = idx;
            self.input_follow_tail = true;
        }
    }

    pub fn delete_forward(&mut self) {
        if self.delete_input_selection() || self.cursor_byte >= self.input.len() {
            return;
        }
        self.input.remove(self.cursor_byte);
        self.input_follow_tail = true;
    }

    pub fn move_cursor_left(&mut self, extend_selection: bool) {
        if extend_selection {
            if self.input_sel_anchor.is_none() {
                self.input_sel_anchor = Some(self.cursor_byte);
            }
        } else {
            self.input_sel_anchor = None;
        }
        if let Some((idx, _)) = self.input[..self.cursor_byte].char_indices().last() {
            self.cursor_byte = idx;
        }
    }

    pub fn move_cursor_right(&mut self, extend_selection: bool) {
        if extend_selection {
            if self.input_sel_anchor.is_none() {
                self.input_sel_anchor = Some(self.cursor_byte);
            }
        } else {
            self.input_sel_anchor = None;
        }
        if self.cursor_byte < self.input.len() {
            if let Some(ch) = self.input[self.cursor_byte..].chars().next() {
                self.cursor_byte += ch.len_utf8();
            }
        }
    }

    pub fn move_cursor_home(&mut self, extend_selection: bool) {
        if extend_selection {
            if self.input_sel_anchor.is_none() {
                self.input_sel_anchor = Some(self.cursor_byte);
            }
        } else {
            self.input_sel_anchor = None;
        }
        self.cursor_byte = 0;
        self.input_scroll = 0;
        self.input_follow_tail = false;
    }

    pub fn move_cursor_end(&mut self, extend_selection: bool) {
        if extend_selection {
            if self.input_sel_anchor.is_none() {
                self.input_sel_anchor = Some(self.cursor_byte);
            }
        } else {
            self.input_sel_anchor = None;
        }
        self.cursor_byte = self.input.len();
        self.input_follow_tail = true;
    }

    pub fn take_input(&mut self) -> String {
        self.cursor_byte = 0;
        self.input_sel_anchor = None;
        self.input_scroll = 0;
        self.input_max_scroll = 0;
        self.input_follow_tail = true;
        std::mem::take(&mut self.input)
    }
}
