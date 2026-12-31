mod conversation;
mod format;
mod input;
mod process;
mod wire;
#[cfg(test)]
mod tests;

use crate::scrollbar::{ScrollbarDrag, ScrollbarGeometry};
pub use format::{
    format_compact_tokens, format_duration_ms, format_duration_secs, slice_by_display_cols,
    summarize_tool_group, ToolGroupSummary,
};
pub use process::ProcessGroup;

use source_harness::session::{order_session_tree, SessionSummary, SessionTreeRow};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

/// Half-filled circles sit on the font's midline, unlike Braille dots that read as superscripts.
pub const SPINNER_FRAMES: [&str; 4] = ["◐", "◓", "◑", "◒"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityMode {
    Idle,
    Thinking,
    Streaming,
    Exited,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    Done {
        wall_ms: u64,
        turns: usize,
        steps: usize,
    },
    Failed {
        wall_ms: u64,
    },
    Paused {
        round: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusPane {
    Input,
    Sessions,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionModalMode {
    Browse,
    NewInput(String),
    RenameInput { target: String, input: String },
    TitleInput { target: String, input: String },
    ConfirmDelete { target: String },
}

#[derive(Debug, Clone)]
pub struct SessionPickerState {
    pub sessions: Vec<SessionSummary>,
    pub include_archived: bool,
    pub filter: String,
    pub selected_idx: usize,
    pub scroll_offset: usize,
    pub mode: SessionModalMode,
    pub modal_area: PaneRect,
    pub list_area: PaneRect,
    pub row_hits: Vec<Option<usize>>,
    pub last_click: Option<(usize, Instant)>,
}

impl Default for SessionPickerState {
    fn default() -> Self {
        Self {
            sessions: Vec::new(),
            include_archived: false,
            filter: String::new(),
            selected_idx: 0,
            scroll_offset: 0,
            mode: SessionModalMode::Browse,
            modal_area: PaneRect::default(),
            list_area: PaneRect::default(),
            row_hits: Vec::new(),
            last_click: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ToolCardItem {
    pub turn_step: String,
    pub tool: String,
    pub target: String,
    pub summary: String,
    pub status: String,
    pub duration_ms: u64,
    pub result_ref: Option<String>,
    pub detail_lines: Option<Vec<String>>,
    pub expanded: bool,
}

#[derive(Debug, Clone)]
pub enum ConversationEntry {
    User { text: String },
    Thinking {
        text: String,
        duration_sec: f64,
        streaming: bool,
        collapsed: bool,
    },
    ToolGroup {
        tools: Vec<ToolCardItem>,
        expanded: bool,
        selected_tool: usize,
    },
    Assistant {
        text: String,
        streaming: bool,
    },
    Steer { text: String },
    System { text: String },
}

/// Every `/` command the input line understands, with the argument rule the completion uses.
///
/// One table feeds both the popup and the `?` cheat sheet, so a new command cannot appear in one
/// place and be forgotten in the other.
pub const COMMAND_TABLE: [(&str, &str, bool); 14] = [
    ("/compact", "compact context into a fresh seed", false),
    ("/clear", "start a fresh session", true),
    ("/new", "start a new session", true),
    ("/resume", "resume a paused run", false),
    ("/stop", "stop the running turn", false),
    ("/copy", "copy the last answer", false),
    ("/sessions", "open the session picker", false),
    ("/switch", "switch to another session", true),
    ("/rename", "rename this session", true),
    ("/title", "set the session title", true),
    ("/archive", "archive this session", false),
    ("/delete", "delete a session", true),
    ("/help", "show keys and commands", false),
    ("/quit", "leave the TUI", false),
];

/// One row of the completion popup.
#[derive(Debug, Clone)]
pub struct CompletionItem {
    /// Text put into the input when the row is accepted.
    pub insert: String,
    /// One-line explanation shown beside it.
    pub detail: String,
    /// Whether the command still wants an argument, which decides trailing space and Enter.
    pub needs_arg: bool,
}

/// Which kind of completion the popup is offering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionKind {
    Command,
    File,
}

/// The completion popup currently on screen.
#[derive(Debug, Clone)]
pub struct Completion {
    pub kind: CompletionKind,
    pub items: Vec<CompletionItem>,
    pub selected: usize,
    /// Byte range of the input text the accepted row replaces.
    pub span: (usize, usize),
}

impl Completion {
    /// Label the popup carries, which also tells the kinds apart at a glance.
    pub fn title(&self) -> &'static str {
        match self.kind {
            CompletionKind::Command => " commands ",
            CompletionKind::File => " files ",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PaneRect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl PaneRect {
    pub fn contains(self, col: u16, row: u16) -> bool {
        col >= self.x
            && col < self.x.saturating_add(self.width)
            && row >= self.y
            && row < self.y.saturating_add(self.height)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitTarget {
    /// Folded run of Thinking + tool steps; the payload is the group's first entry index.
    ProcessGroupHeader(usize),
    ThinkingHeader(usize),
    ToolGroupHeader(usize),
    ToolItem { entry_idx: usize, tool_idx: usize },
}

/// Which pane owns a pointer position, in screen coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerPane {
    TopBar,
    Conversation,
    Input,
    Outside,
}

impl AppState {
    pub fn pointer_pane(&self, col: u16, row: u16) -> PointerPane {
        if self.top_session_pill_area.contains(col, row) {
            PointerPane::TopBar
        } else if self.input_area.contains(col, row) {
            PointerPane::Input
        } else if self.convo_area.contains(col, row) {
            PointerPane::Conversation
        } else {
            PointerPane::Outside
        }
    }


}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextSelection {
    /// Document-space coordinates as `(display_col, visual_line_idx)`.
    pub anchor: (u16, usize),
    pub cursor: (u16, usize),
    pub dragging: bool,
}

impl TextSelection {
    pub fn normalized(&self) -> ((u16, usize), (u16, usize)) {
        if (self.anchor.1, self.anchor.0) <= (self.cursor.1, self.cursor.0) {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }

    pub fn is_empty(&self) -> bool {
        self.anchor == self.cursor
    }
}

#[derive(Debug, Clone)]
pub struct StatusMetrics {
    pub model: String,
    pub workspace_dir: String,
    pub task_name: String,
    pub session_title: Option<String>,
    pub parent_session: Option<String>,
    pub turn: usize,
    pub total_steps: usize,
    pub in_tokens: u64,
    pub cache_tokens: u64,
    pub out_tokens: u64,
    pub ctx_tokens: u64,
    pub ctx_window: usize,
    pub tok_per_sec: f64,
    pub tok_calibrated: bool,
    pub ttft_sec: Option<f64>,
}

impl Default for StatusMetrics {
    fn default() -> Self {
        Self {
            model: "connecting...".to_owned(),
            workspace_dir: ".".to_owned(),
            task_name: "default".to_owned(),
            session_title: None,
            parent_session: None,
            turn: 0,
            total_steps: 0,
            in_tokens: 0,
            cache_tokens: 0,
            out_tokens: 0,
            ctx_tokens: 0,
            ctx_window: 160_000,
            tok_per_sec: 0.0,
            tok_calibrated: false,
            ttft_sec: None,
        }
    }
}

pub struct AppState {
    pub metrics: StatusMetrics,
    pub entries: Vec<ConversationEntry>,
    pub activity: ActivityMode,
    pub focus: FocusPane,
    pub spinner_idx: usize,
    pub phase_started: Option<Instant>,
    pub turn_started: Option<Instant>,
    pub running_tool_progress: Option<String>,
    pub scroll_from_bottom: u16,
    pub input: String,
    pub cursor_byte: usize,
    pub input_sel_anchor: Option<usize>,
    pub inspect_cache: BTreeMap<String, Vec<String>>,
    pub step_in_turn: usize,
    pub convo_area: PaneRect,
    pub top_session_pill_area: PaneRect,
    pub input_area: PaneRect,
    pub input_scroll: u16,
    pub input_max_scroll: u16,
    pub input_follow_tail: bool,
    pub input_label_width: u16,
    pub input_row_cols: Vec<Vec<(u16, usize)>>,
    pub input_dragging: bool,
    pub convo_hits: Vec<Option<HitTarget>>,
    /// Plain text of every wrapped conversation line, used to copy across screenfuls.
    pub convo_lines: Vec<String>,
    /// Absolute visual-line index of the first line in the current viewport.
    pub convo_scroll_start: usize,
    /// Largest scroll offset from the bottom the current conversation allows.
    pub convo_max_scroll: usize,
    /// Absolute visual row of every own-prompt band, for Ctrl+Up / Ctrl+Down jumps.
    pub convo_user_rows: Vec<usize>,
    /// Start entry indices of the process groups the reader has opened. Absent means folded.
    pub expanded_process_groups: HashSet<usize>,
    /// The `?` cheat sheet, which swallows keys while it is up.
    pub help_open: bool,
    /// Command completion derived from the input line, recomputed after every edit.
    pub completion: Option<Completion>,
    /// Every tracked workspace path, indexed once in the background for `@` completion.
    pub workspace_files: Vec<String>,
    /// Geometry of the conversation scroll column drawn by the last frame, so the mouse
    /// handler can hit-test the exact thumb the reader sees.
    pub convo_scrollbar: Option<ScrollbarGeometry>,
    /// The conversation scroll-column drag in flight, if any.
    pub convo_scrollbar_drag: Option<ScrollbarDrag>,
    pub selection: Option<TextSelection>,
    pub copy_toast: Option<(String, Instant)>,
    pub last_run_outcome: Option<RunOutcome>,
    pub session_picker: SessionPickerState,
    pub(super) session_initialized: bool,
    run_start_turn: usize,
    run_start_steps: usize,
    stream_samples: VecDeque<(Instant, f64)>,
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

impl AppState {
    pub fn new() -> Self {
        Self {
            metrics: StatusMetrics::default(),
            entries: Vec::new(),
            activity: ActivityMode::Idle,
            focus: FocusPane::Input,
            spinner_idx: 0,
            phase_started: None,
            turn_started: None,
            running_tool_progress: None,
            scroll_from_bottom: 0,
            input: String::new(),
            cursor_byte: 0,
            input_sel_anchor: None,
            inspect_cache: BTreeMap::new(),
            step_in_turn: 0,
            convo_area: PaneRect::default(),
            top_session_pill_area: PaneRect::default(),
            input_area: PaneRect::default(),
            input_scroll: 0,
            input_max_scroll: 0,
            input_follow_tail: true,
            input_label_width: 0,
            input_row_cols: Vec::new(),
            input_dragging: false,
            convo_hits: Vec::new(),
            convo_lines: Vec::new(),
            convo_scroll_start: 0,
            convo_max_scroll: 0,
            convo_user_rows: Vec::new(),
            expanded_process_groups: HashSet::new(),
            help_open: false,
            completion: None,
            workspace_files: Vec::new(),
            convo_scrollbar: None,
            convo_scrollbar_drag: None,
            selection: None,
            copy_toast: None,
            last_run_outcome: None,
            session_picker: SessionPickerState::default(),
            session_initialized: false,
            run_start_turn: 0,
            run_start_steps: 0,
            stream_samples: VecDeque::new(),
        }
    }

    pub fn reset_for_session_switch(&mut self) {
        self.entries.clear();
        self.inspect_cache.clear();
        self.selection = None;
        self.last_run_outcome = None;
        self.activity = ActivityMode::Idle;
        self.phase_started = None;
        self.turn_started = None;
        self.running_tool_progress = None;
        self.scroll_from_bottom = 0;
        self.convo_lines.clear();
        self.convo_scroll_start = 0;
        self.convo_max_scroll = 0;
        self.convo_user_rows.clear();
        self.expanded_process_groups.clear();
        self.help_open = false;
        self.completion = None;
        self.workspace_files.clear();
        self.convo_scrollbar = None;
        self.convo_scrollbar_drag = None;
        self.step_in_turn = 0;
        self.run_start_turn = 0;
        self.run_start_steps = 0;
        self.stream_samples.clear();
        self.metrics.total_steps = 0;
        self.metrics.in_tokens = 0;
        self.metrics.cache_tokens = 0;
        self.metrics.out_tokens = 0;
        self.metrics.ctx_tokens = 0;
        self.metrics.tok_per_sec = 0.0;
        self.metrics.tok_calibrated = false;
        self.metrics.ttft_sec = None;
    }

    pub fn visible_session_rows(&self) -> Vec<SessionTreeRow> {
        let rows = order_session_tree(self.session_picker.sessions.clone());
        let q = self.session_picker.filter.trim().to_ascii_lowercase();
        if q.is_empty() {
            return rows;
        }
        rows.into_iter()
            .filter(|r| {
                let s = &r.summary;
                s.name.to_ascii_lowercase().contains(&q)
                    || s.display_title.to_ascii_lowercase().contains(&q)
                    || s.title
                        .as_deref()
                        .is_some_and(|t| t.to_ascii_lowercase().contains(&q))
                    || s.last_model
                        .as_deref()
                        .is_some_and(|m| m.to_ascii_lowercase().contains(&q))
            })
            .collect()
    }

    pub fn move_session_selection(&mut self, delta: isize) {
        let count = self.visible_session_rows().len();
        if count == 0 {
            self.session_picker.selected_idx = 0;
            return;
        }
        let cur = self.session_picker.selected_idx.min(count - 1) as isize;
        self.session_picker.selected_idx = (cur + delta).clamp(0, count as isize - 1) as usize;
    }

    pub fn is_running(&self) -> bool {
        matches!(
            self.activity,
            ActivityMode::Thinking | ActivityMode::Streaming
        )
    }

    pub fn elapsed_sec(&self) -> f64 {
        self.phase_started
            .map_or(0.0, |t| t.elapsed().as_secs_f64())
    }

    pub fn spinner(&self) -> &'static str {
        SPINNER_FRAMES[self.spinner_idx % SPINNER_FRAMES.len()]
    }

    pub fn on_resize(&mut self, _cols: u16) {
        // The track moves and the log rewraps; a drag started against the old layout cannot
        // map rows to content any more.
        self.convo_scrollbar_drag = None;
    }

    pub fn on_tick(&mut self) {
        if matches!(
            self.activity,
            ActivityMode::Thinking
        ) {
            self.spinner_idx = (self.spinner_idx + 1) % SPINNER_FRAMES.len();
        }
        if self.activity == ActivityMode::Thinking {
            let elapsed = self.elapsed_sec();
            if let Some(ConversationEntry::Thinking {
                duration_sec,
                streaming: true,
                ..
            }) = self.entries.last_mut()
            {
                *duration_sec = elapsed;
            }
        }
        if self.activity == ActivityMode::Streaming {
            self.refresh_live_tok_rate();
        }
        if let Some((_, since)) = &self.copy_toast {
            if since.elapsed() >= Duration::from_secs(3) {
                self.copy_toast = None;
            }
        }
    }

    fn refresh_live_tok_rate(&mut self) {
        let now = Instant::now();
        while let Some((ts, _)) = self.stream_samples.front() {
            if now.duration_since(*ts).as_secs_f64() > 1.5 {
                self.stream_samples.pop_front();
            } else {
                break;
            }
        }
        if self.stream_samples.is_empty() {
            return;
        }
        let total_est: f64 = self.stream_samples.iter().map(|(_, t)| *t).sum();
        let span = self
            .stream_samples
            .front()
            .map_or(0.15, |(ts, _)| now.duration_since(*ts).as_secs_f64().max(0.15));
        self.metrics.tok_per_sec = total_est / span;
        self.metrics.tok_calibrated = false;
    }

    pub fn push_user_prompt(&mut self, text: String) {
        self.finish_streaming_entries();
        self.entries.push(ConversationEntry::User { text });
        self.scroll_from_bottom = 0;
        self.last_run_outcome = None;
        self.run_start_turn = self.metrics.turn;
        self.run_start_steps = self.metrics.total_steps;
        self.activity = ActivityMode::Thinking;
        self.phase_started = Some(Instant::now());
        self.turn_started = Some(Instant::now());
    }

    pub fn push_steer(&mut self, text: String) {
        self.entries.push(ConversationEntry::Steer { text });
        self.scroll_from_bottom = 0;
    }

    pub fn push_system(&mut self, text: String) {
        self.entries.push(ConversationEntry::System { text });
        self.scroll_from_bottom = 0;
    }

    fn finish_streaming_entries(&mut self) {
        for entry in &mut self.entries {
            match entry {
                ConversationEntry::Thinking { streaming, .. }
                | ConversationEntry::Assistant { streaming, .. } => {
                    *streaming = false;
                }
                _ => {}
            }
        }
    }

    pub fn toggle_tool_group_at(&mut self, entry_idx: usize) {
        self.selection = None;
        if let Some(ConversationEntry::ToolGroup { expanded, .. }) = self.entries.get_mut(entry_idx)
        {
            *expanded = !*expanded;
        }
    }

    /// Toggles the newest Thought or tool-call step with one key, opening its enclosing
    /// folded process group first so the row that changes is actually on screen.
    pub fn toggle_latest_step(&mut self) {
        self.selection = None;
        let Some(entry_idx) = self.entries.iter().rposition(|e| {
            matches!(
                e,
                ConversationEntry::Thinking { .. } | ConversationEntry::ToolGroup { .. }
            )
        }) else {
            return;
        };
        self.expand_process_group_containing(entry_idx);
        match self.entries.get_mut(entry_idx) {
            Some(ConversationEntry::Thinking { collapsed, .. }) => *collapsed = !*collapsed,
            Some(ConversationEntry::ToolGroup { expanded, .. }) => *expanded = !*expanded,
            _ => {}
        }
    }

    pub fn toggle_thinking_at(&mut self, entry_idx: usize) {
        self.selection = None;
        if let Some(ConversationEntry::Thinking { collapsed, .. }) = self.entries.get_mut(entry_idx)
        {
            *collapsed = !*collapsed;
        }
    }

    /// Selects and toggles detail expansion on a specific tool inside a specific tool group,
    /// returning `Some(result_ref)` if an on-demand `inspect` request should be sent.
    pub fn toggle_tool_detail_at(&mut self, entry_idx: usize, tool_idx: usize) -> Option<String> {
        self.selection = None;
        let ConversationEntry::ToolGroup {
            tools,
            expanded,
            selected_tool,
        } = self.entries.get_mut(entry_idx)?
        else {
            return None;
        };
        *expanded = true;
        if tool_idx >= tools.len() {
            return None;
        }
        *selected_tool = tool_idx;
        let tool = tools.get_mut(tool_idx)?;
        tool.expanded = !tool.expanded;
        if tool.expanded && tool.detail_lines.is_none() {
            if let Some(reference) = &tool.result_ref {
                if let Some(cached) = self.inspect_cache.get(reference) {
                    tool.detail_lines = Some(cached.clone());
                    return None;
                }
                return Some(reference.clone());
            }
        }
        None
    }

    pub fn latest_assistant_text(&self) -> Option<&str> {
        self.entries.iter().rev().find_map(|e| match e {
            ConversationEntry::Assistant { text, .. } if !text.trim().is_empty() => {
                Some(text.as_str())
            }
            _ => None,
        })
    }

    pub fn set_copy_toast(&mut self, msg: String) {
        self.copy_toast = Some((msg, Instant::now()));
    }

    pub fn active_copy_toast(&self) -> Option<&str> {
        self.copy_toast
            .as_ref()
            .filter(|(_, since)| since.elapsed() < Duration::from_secs(3))
            .map(|(msg, _)| msg.as_str())
    }

    /// Extracts plain text covered by the active conversation selection using display columns.
    pub fn extract_selection_text(&self) -> Option<String> {
        let sel = self.selection?;
        if sel.is_empty() || self.convo_lines.is_empty() {
            return None;
        }
        let ((c0, r0), (c1, r1)) = sel.normalized();
        let last_row = self.convo_lines.len().saturating_sub(1);
        let start_row = r0.min(last_row);
        let mut end_row = r1.min(last_row);
        // Columns are exclusive; a release below the last rendered row covers that row whole,
        // instead of cutting it at a column that belongs to some other row.
        let end_col = if r1 > last_row { usize::MAX } else { c1 as usize };
        // Releasing at column 0 of the next row selects up to the end of the previous one;
        // dropping that empty trailing slice keeps a stray newline out of the copied text.
        let mut end_row_is_full = false;
        if end_col == 0 && r1 > r0 && end_row > start_row {
            end_row -= 1;
            end_row_is_full = true;
        }
        let mut out_lines = Vec::with_capacity(end_row - start_row + 1);
        let selected = self
            .convo_lines
            .iter()
            .enumerate()
            .take(end_row + 1)
            .skip(start_row);
        for (row, line) in selected {
            let col_start = if row == start_row { c0 as usize } else { 0 };
            let col_end = if row == end_row && !end_row_is_full {
                end_col
            } else {
                usize::MAX
            };
            out_lines.push(slice_by_display_cols(line, col_start, col_end));
        }
        let joined = out_lines.join("\n");
        if joined.trim().is_empty() {
            None
        } else {
            Some(joined)
        }
    }

    /// Toggles detail expansion on the selected tool of the latest expanded tool group,
    /// returning `Some(result_ref)` if an on-demand `inspect` request should be sent.
    pub fn toggle_selected_tool_detail(&mut self) -> Option<String> {
        self.selection = None;
        let entry_idx = self
            .entries
            .iter()
            .rposition(|e| matches!(e, ConversationEntry::ToolGroup { expanded: true, .. }))?;
        // A detail toggled inside a folded process group would change a row nobody can see.
        self.expand_process_group_containing(entry_idx);
        let ConversationEntry::ToolGroup {
            tools,
            selected_tool,
            ..
        } = self.entries.get_mut(entry_idx)?
        else {
            return None;
        };
        let idx = (*selected_tool).min(tools.len().saturating_sub(1));
        let tool = tools.get_mut(idx)?;
        tool.expanded = !tool.expanded;
        if tool.expanded && tool.detail_lines.is_none() {
            if let Some(reference) = &tool.result_ref {
                if let Some(cached) = self.inspect_cache.get(reference) {
                    tool.detail_lines = Some(cached.clone());
                    return None;
                }
                return Some(reference.clone());
            }
        }
        None
    }

    pub fn cycle_selected_tool(&mut self, delta: isize) {
        if let Some(ConversationEntry::ToolGroup {
            tools,
            selected_tool,
            ..
        }) = self
            .entries
            .iter_mut()
            .rev()
            .find(|e| matches!(e, ConversationEntry::ToolGroup { expanded: true, .. }))
        {
            if !tools.is_empty() {
                let len = tools.len() as isize;
                let next = (*selected_tool as isize + delta).rem_euclid(len) as usize;
                *selected_tool = next;
            }
        }
    }

}
