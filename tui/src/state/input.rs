use super::{AppState, Completion, CompletionItem, CompletionKind, COMMAND_TABLE};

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

    /// Recomputes the `:` completion popup from the input line.
    ///
    /// Only the command word of a single-line input counts: once a space starts the arguments,
    /// or the word is already a complete command, the list closes instead of narrowing to
    /// nothing. Called after every input edit so the popup can never lag the text.
    pub fn sync_completion(&mut self) {
        let cursor = self.cursor_byte.min(self.input.len());
        if self.sync_command_completion(cursor) {
            return;
        }
        self.sync_file_completion(cursor);
    }

    /// Offers the `/` commands; returns whether the input is a command line at all.
    fn sync_command_completion(&mut self, cursor: usize) -> bool {
        let head = &self.input[..cursor];
        if !head.starts_with('/') || head.contains(char::is_whitespace) || head[1..].contains('/') {
            return false;
        }
        // A command typed out in full is not a query for a list of one.
        if COMMAND_TABLE.iter().any(|(name, _, _)| *name == head) {
            self.completion = None;
            return true;
        }
        let prefix = head.to_ascii_lowercase();
        let items: Vec<CompletionItem> = COMMAND_TABLE
            .iter()
            .filter(|(name, _, _)| name.starts_with(&prefix))
            .map(|(name, detail, needs_arg)| CompletionItem {
                insert: (*name).to_owned(),
                detail: (*detail).to_owned(),
                needs_arg: *needs_arg,
            })
            .collect();
        self.install_completion(items, (0, cursor), CompletionKind::Command);
        true
    }

    /// Offers workspace paths for the `@` token the cursor sits in.
    fn sync_file_completion(&mut self, cursor: usize) {
        let Some((start, end, query)) = self.file_token(cursor) else {
            self.completion = None;
            return;
        };
        if self.workspace_files.is_empty() {
            self.completion = None;
            return;
        }
        let query = query.to_ascii_lowercase();
        let mut scored: Vec<(i32, &String)> = self
            .workspace_files
            .iter()
            .filter_map(|path| file_score(path, &query).map(|score| (score, path)))
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.len().cmp(&b.1.len())));
        let items: Vec<CompletionItem> = scored
            .into_iter()
            .take(8)
            .map(|(_, path)| CompletionItem {
                insert: format!("@{path}"),
                detail: path
                    .rsplit_once('/')
                    .map(|(dir, _)| dir.to_owned())
                    .unwrap_or_default(),
                needs_arg: true,
            })
            .collect();
        self.install_completion(items, (start, end), CompletionKind::File);
    }

    /// The `@` token under the cursor as `(start, end, query)` byte offsets.
    fn file_token(&self, cursor: usize) -> Option<(usize, usize, String)> {
        let before = &self.input[..cursor];
        let start = before.rfind(char::is_whitespace).map_or(0, |idx| idx + 1);
        let query = before[start..].strip_prefix('@')?;
        Some((start, cursor, query.to_owned()))
    }

    fn install_completion(
        &mut self,
        items: Vec<CompletionItem>,
        span: (usize, usize),
        kind: CompletionKind,
    ) {
        if items.is_empty() {
            self.completion = None;
            return;
        }
        let selected = self
            .completion
            .as_ref()
            .map_or(0, |completion| completion.selected)
            .min(items.len() - 1);
        self.completion = Some(Completion {
            kind,
            items,
            selected,
            span,
        });
    }

    /// Moves the popup selection, clamped to the list.
    pub fn move_completion(&mut self, delta: isize) {
        let Some(completion) = self.completion.as_mut() else {
            return;
        };
        let last = completion.items.len().saturating_sub(1) as isize;
        completion.selected = (completion.selected as isize + delta).clamp(0, last) as usize;
    }

    /// Accepts the selected row into the input, closing the popup.
    ///
    /// Returns whether the command still wants an argument: the caller runs a no-argument
    /// command straight away and leaves the cursor waiting for the rest otherwise.
    pub fn accept_completion(&mut self) -> bool {
        let Some(completion) = self.completion.take() else {
            return true;
        };
        let Some(item) = completion.items.get(completion.selected).cloned() else {
            return true;
        };
        let (start, end) = completion.span;
        let start = start.min(self.input.len());
        let end = end.min(self.input.len()).max(start);
        // Do not double the space when the text after the token already opens with one.
        let needs_separator = !self.input[end..].starts_with(' ');
        let mut text = item.insert;
        if item.needs_arg && needs_separator {
            text.push(' ');
        }
        self.input.replace_range(start..end, &text);
        self.cursor_byte = start + text.len();
        self.input_sel_anchor = None;
        self.input_follow_tail = true;
        item.needs_arg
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

/// Subsequence score for `@` completion.
///
/// The query has to appear in order, and a hit on the file name outweighs a hit on the
/// directory, so `ev` prefers `tui/src/events.rs` over a long path that merely contains both
/// letters. Shorter and shallower paths break ties, which keeps the list feeling local.
fn file_score(path: &str, query: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    let mut rest = path.chars().map(|c| c.to_ascii_lowercase());
    for want in query.chars() {
        loop {
            match rest.next() {
                Some(c) if c == want => break,
                Some(_) => continue,
                None => return None,
            }
        }
    }
    let lower = path.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    let mut score = 0;
    if name.starts_with(query) {
        score += 60;
    } else if name.contains(query) {
        score += 40;
    } else if lower.contains(query) {
        score += 20;
    }
    Some(score - (lower.matches('/').count() as i32) * 2 - (lower.len() / 8) as i32)
}
