use crate::protocol::WireEvent;
use ratatui::text::Span;
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

pub const BRAILLE_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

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
    Timeline,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimelineNodeKind {
    RunStart,
    Edit,
    ExecChanged,
    ExecOk,
    ExecFail,
    ValidPass,
    ValidFail,
    Rollback,
    Merge,
}

#[derive(Debug, Clone)]
pub struct TimelineChildNode {
    pub kind: TimelineNodeKind,
    pub label: String,
    pub seq: Option<usize>,
    pub target_seq: Option<usize>,
    pub detail: String,
    pub branches: Vec<String>,
    pub expanded: bool,
}

#[derive(Debug, Clone)]
pub struct RollbackPreview {
    pub to_event: usize,
    pub paths: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct TimelineEpoch {
    pub epoch: usize,
    pub icon: &'static str,
    pub turns: usize,
    pub steps: usize,
    pub ledger_tag: Option<String>,
    pub active: bool,
    pub children: Vec<TimelineChildNode>,
    pub collapsed: bool,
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
    ThinkingHeader(usize),
    ToolGroupHeader(usize),
    ToolItem { entry_idx: usize, tool_idx: usize },
    TimelineEpoch(usize),
    TimelineNode(usize),
}

/// Which pane owns a pointer position, in screen coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerPane {
    Sidebar,
    Conversation,
    Input,
    Outside,
}

impl AppState {
    pub fn pointer_pane(&self, col: u16, row: u16) -> PointerPane {
        if self.sidebar_pane_area.contains(col, row) {
            PointerPane::Sidebar
        } else if self.input_area.contains(col, row) {
            PointerPane::Input
        } else if self.convo_area.contains(col, row) {
            PointerPane::Conversation
        } else {
            PointerPane::Outside
        }
    }

    /// The hit target under the pointer, translating screen rows into the pane's own rows.
    /// Only the pane viewports carry targets, so clicks on the sidebar header or footer fall
    /// through to pane focus instead of a row.
    pub fn hit_at(&self, col: u16, row: u16) -> Option<HitTarget> {
        if self.sidebar_area.contains(col, row) {
            self.sidebar_hits
                .get((row - self.sidebar_area.y) as usize)
                .copied()
                .flatten()
        } else if self.convo_area.contains(col, row) {
            self.convo_hits
                .get((row - self.convo_area.y) as usize)
                .copied()
                .flatten()
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextSelection {
    /// Coordinates relative to `convo_area` as `(col, row)`.
    pub anchor: (u16, u16),
    pub cursor: (u16, u16),
    pub dragging: bool,
}

impl TextSelection {
    pub fn normalized(&self) -> ((u16, u16), (u16, u16)) {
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
    pub epoch: usize,
    pub turn: usize,
    pub max_turns: usize,
    pub total_steps: usize,
    pub active_ledger: Option<String>,
    pub rot_gc_pct: usize,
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
            epoch: 0,
            turn: 0,
            max_turns: 50,
            total_steps: 0,
            active_ledger: None,
            rot_gc_pct: 0,
            in_tokens: 0,
            cache_tokens: 0,
            out_tokens: 0,
            ctx_tokens: 0,
            ctx_window: 128_000,
            tok_per_sec: 0.0,
            tok_calibrated: false,
            ttft_sec: None,
        }
    }
}

pub struct AppState {
    pub metrics: StatusMetrics,
    pub entries: Vec<ConversationEntry>,
    pub epochs: Vec<TimelineEpoch>,
    pub activity: ActivityMode,
    pub focus: FocusPane,
    pub sidebar_open: bool,
    pub sidebar_user_override: Option<bool>,
    pub spinner_idx: usize,
    pub phase_started: Option<Instant>,
    pub turn_started: Option<Instant>,
    pub running_tool_label: String,
    pub running_tool_progress: Option<String>,
    pub scroll_from_bottom: u16,
    pub input: String,
    pub cursor_byte: usize,
    pub input_sel_anchor: Option<usize>,
    pub selected_timeline_idx: usize,
    pub pending_rollback: Option<RollbackPreview>,
    pub inspect_cache: BTreeMap<String, Vec<String>>,
    pub step_in_turn: usize,
    pub convo_area: PaneRect,
    pub input_area: PaneRect,
    pub input_scroll: u16,
    pub input_max_scroll: u16,
    pub input_follow_tail: bool,
    pub input_label_width: u16,
    pub input_row_cols: Vec<Vec<(u16, usize)>>,
    pub input_dragging: bool,
    pub sidebar_pane_area: PaneRect,
    pub sidebar_area: PaneRect,
    pub convo_hits: Vec<Option<HitTarget>>,
    pub convo_visible_lines: Vec<String>,
    pub sidebar_hits: Vec<Option<HitTarget>>,
    pub timeline_scroll_from_bottom: u16,
    pub timeline_max_scroll: u16,
    pub timeline_follow_selection: bool,
    pub selection: Option<TextSelection>,
    pub copy_toast: Option<(String, Instant)>,
    pub last_run_outcome: Option<RunOutcome>,
    run_start_turns: usize,
    run_start_steps: usize,
    run_counter: usize,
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
            epochs: vec![TimelineEpoch {
                epoch: 0,
                icon: "◉",
                turns: 0,
                steps: 0,
                ledger_tag: None,
                active: true,
                children: Vec::new(),
                collapsed: false,
            }],
            activity: ActivityMode::Idle,
            focus: FocusPane::Input,
            sidebar_open: true,
            sidebar_user_override: None,
            spinner_idx: 0,
            phase_started: None,
            turn_started: None,
            running_tool_label: String::new(),
            running_tool_progress: None,
            scroll_from_bottom: 0,
            input: String::new(),
            cursor_byte: 0,
            input_sel_anchor: None,
            selected_timeline_idx: 0,
            pending_rollback: None,
            inspect_cache: BTreeMap::new(),
            step_in_turn: 0,
            convo_area: PaneRect::default(),
            input_area: PaneRect::default(),
            input_scroll: 0,
            input_max_scroll: 0,
            input_follow_tail: true,
            input_label_width: 0,
            input_row_cols: Vec::new(),
            input_dragging: false,
            sidebar_pane_area: PaneRect::default(),
            sidebar_area: PaneRect::default(),
            convo_hits: Vec::new(),
            convo_visible_lines: Vec::new(),
            sidebar_hits: Vec::new(),
            timeline_scroll_from_bottom: 0,
            timeline_max_scroll: 0,
            timeline_follow_selection: false,
            selection: None,
            copy_toast: None,
            last_run_outcome: None,
            run_start_turns: 0,
            run_start_steps: 0,
            run_counter: 0,
            stream_samples: VecDeque::new(),
        }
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
        BRAILLE_FRAMES[self.spinner_idx % BRAILLE_FRAMES.len()]
    }

    pub fn on_resize(&mut self, cols: u16) {
        if self.sidebar_user_override.is_none() {
            self.sidebar_open = cols >= 100;
        }
    }

    pub fn toggle_sidebar(&mut self) {
        self.sidebar_open = !self.sidebar_open;
        self.sidebar_user_override = Some(self.sidebar_open);
        if !self.sidebar_open && self.focus == FocusPane::Timeline {
            self.focus = FocusPane::Input;
            self.pending_rollback = None;
        }
    }

    pub fn on_tick(&mut self) {
        if matches!(
            self.activity,
            ActivityMode::Thinking
        ) {
            self.spinner_idx = (self.spinner_idx + 1) % BRAILLE_FRAMES.len();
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
        self.run_start_turns = self.epochs.iter().map(|e| e.turns).sum();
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

    pub fn toggle_latest_tool_group(&mut self) {
        if let Some(ConversationEntry::ToolGroup { expanded, .. }) = self
            .entries
            .iter_mut()
            .rev()
            .find(|e| matches!(e, ConversationEntry::ToolGroup { .. }))
        {
            *expanded = !*expanded;
        }
    }

    pub fn toggle_tool_group_at(&mut self, entry_idx: usize) {
        if let Some(ConversationEntry::ToolGroup { expanded, .. }) = self.entries.get_mut(entry_idx)
        {
            *expanded = !*expanded;
        }
    }

    pub fn toggle_latest_thinking(&mut self) {
        if let Some(ConversationEntry::Thinking { collapsed, .. }) = self
            .entries
            .iter_mut()
            .rev()
            .find(|e| matches!(e, ConversationEntry::Thinking { .. }))
        {
            *collapsed = !*collapsed;
        }
    }

    pub fn toggle_thinking_at(&mut self, entry_idx: usize) {
        if let Some(ConversationEntry::Thinking { collapsed, .. }) = self.entries.get_mut(entry_idx)
        {
            *collapsed = !*collapsed;
        }
    }

    /// Selects and toggles detail expansion on a specific tool inside a specific tool group,
    /// returning `Some(result_ref)` if an on-demand `inspect` request should be sent.
    pub fn toggle_tool_detail_at(&mut self, entry_idx: usize, tool_idx: usize) -> Option<String> {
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

    pub fn toggle_epoch_collapsed(&mut self, epoch_idx: usize) {
        if let Some(ep) = self.epochs.get_mut(epoch_idx) {
            ep.collapsed = !ep.collapsed;
        }
    }

    pub fn click_timeline_node(&mut self, flat_idx: usize) {
        let count = self.flat_timeline_nodes().len();
        if flat_idx >= count {
            return;
        }
        let already_selected =
            self.focus == FocusPane::Timeline && self.selected_timeline_idx == flat_idx;
        self.focus = FocusPane::Timeline;
        self.pending_rollback = None;
        self.selected_timeline_idx = flat_idx;
        let mut cursor = 0usize;
        for ep in &mut self.epochs {
            for node in &mut ep.children {
                if cursor == flat_idx {
                    node.expanded = if already_selected { !node.expanded } else { true };
                    return;
                }
                cursor += 1;
            }
        }
    }

    pub fn toggle_selected_timeline_node_expanded(&mut self) {
        let count = self.flat_timeline_nodes().len();
        if count == 0 {
            return;
        }
        let target = self.selected_timeline_idx.min(count - 1);
        let mut cursor = 0usize;
        for ep in &mut self.epochs {
            for node in &mut ep.children {
                if cursor == target {
                    node.expanded = !node.expanded;
                    return;
                }
                cursor += 1;
            }
        }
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
        if sel.is_empty() || self.convo_visible_lines.is_empty() {
            return None;
        }
        let ((c0, r0), (c1, r1)) = sel.normalized();
        let last_row = self.convo_visible_lines.len().saturating_sub(1);
        let start_row = (r0 as usize).min(last_row);
        let mut end_row = (r1 as usize).min(last_row);
        // Columns are exclusive; a release below the last rendered row covers that row whole,
        // instead of cutting it at a column that belongs to some other row.
        let end_col = if (r1 as usize) > last_row {
            usize::MAX
        } else {
            c1 as usize
        };
        // Releasing at column 0 of the next row selects up to the end of the previous one;
        // dropping that empty trailing slice keeps a stray newline out of the copied text.
        let mut end_row_is_full = false;
        if end_col == 0 && r1 > r0 && end_row > start_row {
            end_row -= 1;
            end_row_is_full = true;
        }
        let mut out_lines = Vec::with_capacity(end_row - start_row + 1);
        for row in start_row..=end_row {
            let line = &self.convo_visible_lines[row];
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
        let group = self
            .entries
            .iter_mut()
            .rev()
            .find(|e| matches!(e, ConversationEntry::ToolGroup { expanded: true, .. }))?;
        let ConversationEntry::ToolGroup {
            tools,
            selected_tool,
            ..
        } = group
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

    pub fn flat_timeline_nodes(&self) -> Vec<(usize, &TimelineChildNode)> {
        let mut out = Vec::new();
        for ep in &self.epochs {
            for node in &ep.children {
                out.push((ep.epoch, node));
            }
        }
        out
    }

    pub fn selected_timeline_node(&self) -> Option<(usize, &TimelineChildNode)> {
        let nodes = self.flat_timeline_nodes();
        if nodes.is_empty() {
            return None;
        }
        let idx = self.selected_timeline_idx.min(nodes.len() - 1);
        Some(nodes[idx])
    }

    pub fn move_timeline_selection(&mut self, delta: isize) {
        self.pending_rollback = None;
        self.timeline_follow_selection = true;
        let count = self.flat_timeline_nodes().len();
        if count == 0 {
            self.selected_timeline_idx = 0;
            return;
        }
        let cur = self.selected_timeline_idx.min(count - 1) as isize;
        self.selected_timeline_idx = (cur + delta).clamp(0, count as isize - 1) as usize;
    }

    pub fn scroll_timeline(&mut self, delta_up: isize) {
        self.timeline_follow_selection = false;
        let cur = self.timeline_scroll_from_bottom.min(self.timeline_max_scroll) as isize;
        let next = (cur + delta_up).clamp(0, self.timeline_max_scroll as isize) as u16;
        self.timeline_scroll_from_bottom = next;
    }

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

    pub fn apply_wire(&mut self, event: WireEvent) {
        match event {
            WireEvent::SessionReady {
                session,
                cwd,
                model,
                context_window,
                max_turns,
                rot_gc_pct,
            } => {
                self.metrics.task_name = session;
                self.metrics.workspace_dir = compact_cwd(&cwd);
                self.metrics.model = model;
                self.metrics.ctx_window = context_window.max(1);
                self.metrics.max_turns = max_turns.max(1);
                self.metrics.rot_gc_pct = rot_gc_pct;
            }
            WireEvent::RunStart {
                session,
                model,
                context_window,
            } => {
                self.metrics.task_name = session;
                self.metrics.model = model;
                if context_window > 0 {
                    self.metrics.ctx_window = context_window;
                }
                self.last_run_outcome = None;
                self.run_start_turns = self.epochs.iter().map(|e| e.turns).sum();
                self.run_start_steps = self.metrics.total_steps;
                self.activity = ActivityMode::Thinking;
                self.phase_started = Some(Instant::now());
            }
            WireEvent::TurnStart { turn } => {
                self.finish_streaming_entries();
                self.metrics.turn = turn;
                self.metrics.ttft_sec = None;
                self.metrics.tok_calibrated = false;
                self.step_in_turn = 0;
                self.stream_samples.clear();
                self.running_tool_progress = None;
                self.activity = ActivityMode::Thinking;
                self.phase_started = Some(Instant::now());
                self.turn_started = Some(Instant::now());
                if let Some(ep) = self.epochs.iter_mut().find(|e| e.active) {
                    ep.turns += 1;
                }
            }
            WireEvent::ReasoningDelta { delta } => {
                if delta.is_empty() {
                    return;
                }
                if self.metrics.ttft_sec.is_none() {
                    if let Some(started) = self.turn_started {
                        self.metrics.ttft_sec = Some(started.elapsed().as_secs_f64());
                    }
                }
                self.activity = ActivityMode::Thinking;
                let elapsed = self.elapsed_sec();
                match self.entries.last_mut() {
                    Some(ConversationEntry::Thinking {
                        text,
                        duration_sec,
                        streaming: true,
                        ..
                    }) => {
                        text.push_str(&delta);
                        *duration_sec = elapsed;
                    }
                    _ => {
                        self.entries.push(ConversationEntry::Thinking {
                            text: delta,
                            duration_sec: elapsed,
                            streaming: true,
                            collapsed: false,
                        });
                    }
                }
            }
            WireEvent::TextDelta { delta } => {
                if delta.is_empty() {
                    return;
                }
                if self.metrics.ttft_sec.is_none() {
                    if let Some(started) = self.turn_started {
                        self.metrics.ttft_sec = Some(started.elapsed().as_secs_f64());
                    }
                }
                self.running_tool_progress = None;
                self.activity = ActivityMode::Streaming;
                let est = estimate_tokens(&delta);
                self.stream_samples.push_back((Instant::now(), est));
                self.refresh_live_tok_rate();
                match self.entries.last_mut() {
                    Some(ConversationEntry::Assistant {
                        text,
                        streaming: true,
                    }) => {
                        text.push_str(&delta);
                    }
                    _ => {
                        self.finish_streaming_entries();
                        self.entries.push(ConversationEntry::Assistant {
                            text: delta,
                            streaming: true,
                        });
                    }
                }
            }
            WireEvent::TimelineSnapshot { epochs } => {
                self.hydrate_timeline(&epochs);
            }
            WireEvent::HistoryReplay { entries } => {
                for (role, text) in entries {
                    match role.as_str() {
                        "user" => self.entries.push(ConversationEntry::User { text }),
                        "steer" => self.entries.push(ConversationEntry::Steer { text }),
                        "assistant" => self.entries.push(ConversationEntry::Assistant {
                            text,
                            streaming: false,
                        }),
                        _ => {}
                    }
                }
            }
            WireEvent::UserCheckpoint {
                run,
                checkpoint_seq,
                summary,
            } => {
                if checkpoint_seq == 0 || self.has_timeline_seq(checkpoint_seq) {
                    return;
                }
                self.run_counter = self.run_counter.saturating_add(1);
                let run_num = self.run_counter;
                let short: String = summary.chars().take(20).collect();
                let label = if short.is_empty() {
                    format!("▶ Run #{run_num}")
                } else {
                    format!("▶ R{run_num} {short}")
                };
                if let Some(ep) = self.epochs.iter_mut().find(|e| e.active) {
                    ep.children.push(TimelineChildNode {
                        kind: TimelineNodeKind::RunStart,
                        label,
                        seq: Some(checkpoint_seq),
                        target_seq: None,
                        detail: format!("Run #{run_num} (id {run}) start checkpoint (#{checkpoint_seq})"),
                        branches: Vec::new(),
                        expanded: false,
                    });
                }
                self.select_latest_timeline_if_unfocused();
            }
            WireEvent::ToolProgress {
                name,
                target,
                elapsed_ms,
                preview,
            } => {
                let secs = elapsed_ms / 1000;
                let elapsed = if secs >= 60 {
                    format!("{}m{:02}s", secs / 60, secs % 60)
                } else {
                    format!("{secs}s")
                };
                let short_target: String = target.chars().take(42).collect();
                let mut label = if short_target.is_empty() {
                    format!("{name} · {elapsed}")
                } else {
                    format!("{name} {short_target} · {elapsed}")
                };
                let trimmed = preview.trim();
                if !trimmed.is_empty() {
                    let short_preview: String = trimmed.chars().take(72).collect();
                    label.push_str(" · ");
                    label.push_str(&short_preview);
                }
                self.running_tool_progress = Some(label);
                self.activity = ActivityMode::Thinking;
            }
            WireEvent::ToolCall {
                turn,
                event_seq,
                checkpoint_seq,
                workspace_changed,
                name,
                arguments,
                status,
                delivery,
                result_ref,
                error_code,
                response_bytes,
                duration_ms,
            } => {
                self.finish_streaming_entries();
                self.step_in_turn += 1;
                self.metrics.total_steps += 1;
                let turn_step = format!("T{turn}·S{}", self.step_in_turn);
                let target = extract_tool_target(&name, &arguments);
                let (card_status, summary) = summarize_tool_call(
                    &name,
                    &status,
                    delivery.as_deref(),
                    error_code.as_deref(),
                    response_bytes,
                );
                let card = ToolCardItem {
                    turn_step: turn_step.clone(),
                    tool: short_tool_name(&name).to_owned(),
                    target: target.clone(),
                    summary,
                    status: card_status.clone(),
                    duration_ms,
                    result_ref,
                    detail_lines: None,
                    expanded: false,
                };
                match self.entries.last_mut() {
                    Some(ConversationEntry::ToolGroup { tools, .. }) => {
                        tools.push(card);
                    }
                    _ => {
                        self.entries.push(ConversationEntry::ToolGroup {
                            tools: vec![card],
                            expanded: false,
                            selected_tool: 0,
                        });
                    }
                }
                self.running_tool_progress = None;
                self.running_tool_label = format!("[{turn_step}] {name} {target}");
                self.activity = ActivityMode::Thinking;
                self.phase_started = Some(Instant::now());
                self.record_timeline_tool(
                    &name,
                    &target,
                    &status,
                    &card_status,
                    checkpoint_seq,
                    workspace_changed,
                    event_seq,
                    duration_ms,
                );
            }
            WireEvent::Handoff {
                epoch,
                trigger,
                degraded,
                seed_bytes,
                ledger_tag,
            } => {
                self.finish_streaming_entries();
                for ep in &mut self.epochs {
                    if ep.active {
                        ep.active = false;
                        if ep.icon == "◉" {
                            ep.icon = "●";
                        }
                    }
                }
                if !self.epochs.iter().any(|e| e.epoch == epoch) {
                    self.epochs.push(TimelineEpoch {
                        epoch,
                        icon: "✂",
                        turns: 0,
                        steps: 0,
                        ledger_tag: ledger_tag.clone(),
                        active: true,
                        children: Vec::new(),
                        collapsed: false,
                    });
                } else if let Some(ep) = self.epochs.iter_mut().find(|e| e.epoch == epoch) {
                    ep.active = true;
                }
                self.metrics.epoch = epoch;
                self.metrics.active_ledger = ledger_tag.clone();
                // Approximate seed token occupancy immediately after epoch reset.
                self.metrics.ctx_tokens = (seed_bytes as u64 / 3).max(1);
                let tag = ledger_tag.as_deref().unwrap_or("empty");
                let deg = if degraded { " (degraded)" } else { "" };
                self.push_system(format!(
                    "✂ Handoff → E{epoch} [{trigger}]{deg} ({tag}) · seed {}B",
                    seed_bytes
                ));
            }
            WireEvent::TurnComplete {
                input_tokens,
                cached_input_tokens,
                output_tokens,
                latency_ms,
            } => {
                self.metrics.in_tokens = self.metrics.in_tokens.saturating_add(input_tokens);
                self.metrics.cache_tokens =
                    self.metrics.cache_tokens.saturating_add(cached_input_tokens);
                self.metrics.out_tokens = self.metrics.out_tokens.saturating_add(output_tokens);
                if input_tokens > 0 {
                    self.metrics.ctx_tokens = input_tokens;
                }
                if output_tokens > 0 && latency_ms > 0 {
                    let ttft_ms = self.metrics.ttft_sec.map_or(0.0, |s| s * 1000.0);
                    let decode_sec = ((latency_ms as f64 - ttft_ms).max(50.0)) / 1000.0;
                    self.metrics.tok_per_sec = output_tokens as f64 / decode_sec;
                    self.metrics.tok_calibrated = true;
                }
            }
            WireEvent::Paused { reason, round } => {
                self.finish_streaming_entries();
                self.running_tool_progress = None;
                self.activity = ActivityMode::Idle;
                self.last_run_outcome = Some(RunOutcome::Paused { round });
                self.push_system(format!("⏸ Paused at turn {round}: {reason}"));
            }
            WireEvent::WorkerMerge {
                worker,
                status,
                code,
            } => {
                let label = format!("⚡ merge {worker} {status}");
                let detail = match code {
                    Some(c) => format!("Worker {worker} merge {status} ({c})"),
                    None => format!("Worker {worker} merge {status}"),
                };
                if let Some(ep) = self.epochs.iter_mut().find(|e| e.active) {
                    ep.children.push(TimelineChildNode {
                        kind: TimelineNodeKind::Merge,
                        label,
                        seq: None,
                        target_seq: None,
                        detail,
                        branches: Vec::new(),
                        expanded: false,
                    });
                }
                self.select_latest_timeline_if_unfocused();
            }
            WireEvent::RunEnd {
                status,
                reason,
                wall_ms,
            } => {
                self.finish_streaming_entries();
                self.running_tool_progress = None;
                self.activity = ActivityMode::Idle;
                self.phase_started = None;
                if status == "ok" {
                    let total_turns: usize = self.epochs.iter().map(|e| e.turns).sum();
                    let turns = total_turns.saturating_sub(self.run_start_turns).max(1);
                    let steps = self.metrics.total_steps.saturating_sub(self.run_start_steps);
                    self.last_run_outcome = Some(RunOutcome::Done {
                        wall_ms,
                        turns,
                        steps,
                    });
                    self.push_system(format!(
                        "✓ Done · {:.1}s · {turns}T · {steps}S",
                        wall_ms as f64 / 1000.0
                    ));
                } else {
                    let msg = reason.unwrap_or_else(|| status.clone());
                    if !matches!(self.last_run_outcome, Some(RunOutcome::Paused { .. })) {
                        self.last_run_outcome = Some(RunOutcome::Failed { wall_ms });
                    }
                    self.push_system(format!("✗ Run ended ({status}, {}ms): {msg}", wall_ms));
                }
            }
            WireEvent::InspectResult {
                result_ref,
                status,
                content,
                error,
                truncated,
            } => {
                let lines = if status == "ok" {
                    let mut out: Vec<String> = content
                        .unwrap_or_default()
                        .lines()
                        .take(18)
                        .map(str::to_owned)
                        .collect();
                    if truncated {
                        out.push("... (truncated at 4 KiB preview)".to_owned());
                    }
                    out
                } else {
                    vec![format!(
                        "inspect error: {}",
                        error.unwrap_or_else(|| "unavailable".to_owned())
                    )]
                };
                self.inspect_cache.insert(result_ref.clone(), lines.clone());
                for entry in &mut self.entries {
                    if let ConversationEntry::ToolGroup { tools, .. } = entry {
                        for tool in tools {
                            if tool.result_ref.as_deref() == Some(result_ref.as_str()) {
                                tool.detail_lines = Some(lines.clone());
                            }
                        }
                    }
                }
            }
            WireEvent::TimelineAction {
                action,
                status,
                detail,
            } => {
                if status == "ok" {
                    match action.as_str() {
                        "handoff" => {
                            let epoch = detail["epoch"].as_u64().unwrap_or(self.metrics.epoch as u64 + 1) as usize;
                            let seed_bytes = detail["seed_bytes"].as_u64().unwrap_or(0) as usize;
                            self.apply_wire(WireEvent::Handoff {
                                epoch,
                                trigger: "manual".to_owned(),
                                degraded: false,
                                seed_bytes,
                                ledger_tag: self.metrics.active_ledger.clone(),
                            });
                        }
                        "rollback_preview" => {
                            let to_event = detail["checkpoint_event"].as_u64().unwrap_or(0) as usize;
                            let paths: Vec<String> = detail["paths"]
                                .as_array()
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(|v| v.as_str().map(str::to_owned))
                                        .collect()
                                })
                                .unwrap_or_default();
                            self.pending_rollback = Some(RollbackPreview { to_event, paths });
                        }
                        "rollback" => {
                            self.pending_rollback = None;
                            let target = detail["checkpoint_event"].as_u64().map(|n| n as usize);
                            let receipt_seq = detail["receipt_seq"].as_u64().map(|n| n as usize);
                            let dup = receipt_seq.is_some_and(|s| self.has_timeline_seq(s));
                            if !dup {
                                if let Some(ep) = self.epochs.iter_mut().find(|e| e.active) {
                                    ep.children.push(TimelineChildNode {
                                        kind: TimelineNodeKind::Rollback,
                                        label: "↺ rollback".to_owned(),
                                        seq: receipt_seq,
                                        target_seq: target,
                                        detail: format!("Restored workspace to #{}.", target.unwrap_or(0)),
                                        branches: Vec::new(),
                                        expanded: false,
                                    });
                                }
                                self.select_latest_timeline_if_unfocused();
                            }
                            self.push_system(format!(
                                "↺ Rolled back workspace to #{}",
                                target.unwrap_or(0)
                            ));
                        }
                        "branch" => {
                            let bname = detail["session"].as_str().unwrap_or("branch");
                            let fork_seq = detail["fork_event"].as_u64().map(|n| n as usize);
                            if let Some(seq) = fork_seq {
                                for ep in &mut self.epochs {
                                    for node in &mut ep.children {
                                        if node.seq == Some(seq)
                                            && !node.branches.iter().any(|b| b == bname)
                                        {
                                            node.branches.push(bname.to_owned());
                                        }
                                    }
                                }
                            }
                            self.push_system(format!(
                                "⎇ Forked branch `{bname}` (resume: source_harness-tui --session {bname})"
                            ));
                        }
                        _ => {}
                    }
                } else {
                    if action == "rollback_preview" || action == "rollback" {
                        self.pending_rollback = None;
                    }
                    let err = detail["error"]
                        .as_str()
                        .or_else(|| detail["reason"].as_str())
                        .unwrap_or("failed");
                    self.push_system(format!("✗ {action}: {err}"));
                }
            }
        }
    }

    fn has_timeline_seq(&self, seq: usize) -> bool {
        self.epochs
            .iter()
            .any(|ep| ep.children.iter().any(|n| n.seq == Some(seq)))
    }

    fn select_latest_timeline_if_unfocused(&mut self) {
        if self.focus != FocusPane::Timeline {
            let len = self.flat_timeline_nodes().len();
            if len > 0 {
                self.selected_timeline_idx = len - 1;
            }
        }
    }

    fn hydrate_timeline(&mut self, epochs_val: &serde_json::Value) {
        let Some(arr) = epochs_val.as_array() else {
            return;
        };
        if arr.is_empty() {
            return;
        }
        let mut hydrated = Vec::with_capacity(arr.len());
        let mut total_steps = 0usize;
        let mut run_starts = 0usize;
        for item in arr {
            let epoch = item["epoch"].as_u64().unwrap_or(0) as usize;
            let icon = match item["icon"].as_str().unwrap_or("◉") {
                "✂" => "✂",
                "●" => "●",
                _ => "◉",
            };
            let turns = item["turns"].as_u64().unwrap_or(0) as usize;
            let steps = item["steps"].as_u64().unwrap_or(0) as usize;
            total_steps = total_steps.saturating_add(steps);
            let ledger_tag = item["ledger_tag"].as_str().map(str::to_owned);
            let active = item["active"].as_bool().unwrap_or(false);
            let mut children = Vec::new();
            if let Some(ch_arr) = item["children"].as_array() {
                for ch in ch_arr {
                    let kind = match ch["kind"].as_str().unwrap_or("") {
                        "run_start" => {
                            run_starts += 1;
                            TimelineNodeKind::RunStart
                        }
                        "edit" => TimelineNodeKind::Edit,
                        "exec_changed" => TimelineNodeKind::ExecChanged,
                        "exec_ok" => TimelineNodeKind::ExecOk,
                        "exec_fail" => TimelineNodeKind::ExecFail,
                        "valid_pass" => TimelineNodeKind::ValidPass,
                        "valid_fail" => TimelineNodeKind::ValidFail,
                        "rollback" => TimelineNodeKind::Rollback,
                        "merge" => TimelineNodeKind::Merge,
                        _ => continue,
                    };
                    children.push(TimelineChildNode {
                        kind,
                        label: ch["label"].as_str().unwrap_or("").to_owned(),
                        seq: ch["seq"].as_u64().map(|n| n as usize),
                        target_seq: ch["target_seq"].as_u64().map(|n| n as usize),
                        detail: ch["detail"].as_str().unwrap_or("").to_owned(),
                        branches: Vec::new(),
                        expanded: false,
                    });
                }
            }
            hydrated.push(TimelineEpoch {
                epoch,
                icon,
                turns,
                steps,
                ledger_tag,
                active,
                children,
                collapsed: false,
            });
        }
        if !hydrated.iter().any(|e| e.active) {
            if let Some(last) = hydrated.last_mut() {
                last.active = true;
            }
        }
        if let Some(active_ep) = hydrated.iter().find(|e| e.active) {
            self.metrics.epoch = active_ep.epoch;
            self.metrics.active_ledger = active_ep.ledger_tag.clone();
        }
        self.metrics.total_steps = total_steps;
        self.run_counter = run_starts;
        self.epochs = hydrated;
        self.select_latest_timeline_if_unfocused();
    }

    #[allow(clippy::too_many_arguments)]
    fn record_timeline_tool(
        &mut self,
        name: &str,
        target: &str,
        raw_status: &str,
        card_status: &str,
        checkpoint_seq: Option<usize>,
        workspace_changed: bool,
        event_seq: usize,
        duration_ms: u64,
    ) {
        if let Some(seq) = checkpoint_seq {
            if self.has_timeline_seq(seq) {
                return;
            }
        }
        let Some(ep) = self.epochs.iter_mut().find(|e| e.active) else {
            return;
        };
        ep.steps += 1;
        let seq_tag = checkpoint_seq.unwrap_or(event_seq);
        match name {
            "edit" | "write" if raw_status == "ok" => {
                let short = compact_path_label(target);
                ep.children.push(TimelineChildNode {
                    kind: TimelineNodeKind::Edit,
                    label: format!("✎ {short}"),
                    seq: checkpoint_seq,
                    target_seq: None,
                    detail: format!("Modified {target} (#{seq_tag}, {duration_ms}ms)"),
                    branches: Vec::new(),
                    expanded: false,
                });
            }
            "exec" if checkpoint_seq.is_some() => {
                let short_cmd: String = target.chars().take(20).collect();
                if workspace_changed {
                    ep.children.push(TimelineChildNode {
                        kind: TimelineNodeKind::ExecChanged,
                        label: format!("⚡ {short_cmd}"),
                        seq: checkpoint_seq,
                        target_seq: None,
                        detail: format!(
                            "exec `{target}` [changed files] ({duration_ms}ms, #{seq_tag})"
                        ),
                        branches: Vec::new(),
                        expanded: false,
                    });
                } else if raw_status == "ok" {
                    let base = format!("› {short_cmd}");
                    let merged = if let Some(last) = ep.children.last_mut() {
                        if last.kind == TimelineNodeKind::ExecOk {
                            let prefix = format!("{base} ×");
                            if last.label == base {
                                last.label = format!("{base} ×2");
                                last.seq = checkpoint_seq;
                                last.detail = format!(
                                    "exec `{target}` ×2 ok ({duration_ms}ms, #{seq_tag})"
                                );
                                true
                            } else if let Some(rest) = last.label.strip_prefix(&prefix) {
                                let n = rest.parse::<usize>().unwrap_or(2) + 1;
                                last.label = format!("{base} ×{n}");
                                last.seq = checkpoint_seq;
                                last.detail = format!(
                                    "exec `{target}` ×{n} ok ({duration_ms}ms, #{seq_tag})"
                                );
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if !merged {
                        ep.children.push(TimelineChildNode {
                            kind: TimelineNodeKind::ExecOk,
                            label: base,
                            seq: checkpoint_seq,
                            target_seq: None,
                            detail: format!("exec `{target}` ok ({duration_ms}ms, #{seq_tag})"),
                            branches: Vec::new(),
                            expanded: false,
                        });
                    }
                } else {
                    ep.children.push(TimelineChildNode {
                        kind: TimelineNodeKind::ExecFail,
                        label: format!("✗ {short_cmd}"),
                        seq: checkpoint_seq,
                        target_seq: None,
                        detail: format!("exec `{target}` failed ({duration_ms}ms, #{seq_tag})"),
                        branches: Vec::new(),
                        expanded: false,
                    });
                }
            }
            "validate" => {
                let passed = card_status == "pass" || raw_status == "ok";
                ep.children.push(TimelineChildNode {
                    kind: if passed {
                        TimelineNodeKind::ValidPass
                    } else {
                        TimelineNodeKind::ValidFail
                    },
                    label: format!("{} {target}", if passed { "✓" } else { "✗" }),
                    seq: checkpoint_seq,
                    target_seq: None,
                    detail: format!(
                        "validate {target} {} ({duration_ms}ms, #{seq_tag})",
                        if passed { "PASS" } else { "FAIL" }
                    ),
                    branches: Vec::new(),
                    expanded: false,
                });
            }
            "rollback" if raw_status == "ok" => {
                ep.children.push(TimelineChildNode {
                    kind: TimelineNodeKind::Rollback,
                    label: "↺ rollback".to_owned(),
                    seq: checkpoint_seq,
                    target_seq: None,
                    detail: format!("workspace rollback ({duration_ms}ms, #{seq_tag})"),
                    branches: Vec::new(),
                    expanded: false,
                });
            }
            _ => {}
        }
        self.select_latest_timeline_if_unfocused();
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

pub fn summarize_tool_group(tools: &[ToolCardItem]) -> (String, u64, bool, bool) {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut total_ms = 0u64;
    let mut has_fail = false;
    let mut pass_count = 0usize;
    for t in tools {
        *counts.entry(t.tool.as_str()).or_insert(0) += 1;
        total_ms = total_ms.saturating_add(t.duration_ms);
        if t.status == "fail" {
            has_fail = true;
        } else if t.status == "pass" {
            pass_count += 1;
        }
    }
    let mut parts = Vec::new();
    for key in ["read", "edit", "write", "exec", "valid", "rb"] {
        if let Some(&n) = counts.get(key) {
            if key == "valid" {
                if has_fail {
                    parts.push(format!("{n} valid FAIL"));
                } else if pass_count > 0 {
                    parts.push(format!("{n} valid PASS"));
                } else {
                    parts.push(format!("{n} valid"));
                }
            } else {
                parts.push(format!("{n} {key}"));
            }
        }
    }
    (parts.join(" · "), total_ms, has_fail, !has_fail && pass_count > 0)
}

pub fn format_compact_tokens(n: u64) -> String {
    if n >= 100_000 {
        format!("{}K", (n + 500) / 1000)
    } else if n >= 1_000 {
        let k = n as f64 / 1000.0;
        let s = format!("{k:.1}");
        format!("{}K", s.strip_suffix(".0").unwrap_or(&s))
    } else {
        n.to_string()
    }
}

fn estimate_tokens(delta: &str) -> f64 {
    let mut est: f64 = 0.0;
    for ch in delta.chars() {
        if ch.is_ascii() {
            est += 0.25;
        } else {
            est += 0.7;
        }
    }
    est.max(0.25)
}

pub fn slice_by_display_cols(text: &str, col_start: usize, col_end: usize) -> String {
    if col_start >= col_end {
        return String::new();
    }
    let mut out = String::new();
    let mut col = 0usize;
    for ch in text.chars() {
        let mut buf = [0u8; 4];
        let encoded = ch.encode_utf8(&mut buf);
        let w = Span::raw(&*encoded).width().max(1);
        let ch_end = col + w;
        if ch_end > col_start && col < col_end {
            out.push(ch);
        }
        col = ch_end;
        if col >= col_end {
            break;
        }
    }
    out
}

fn compact_path_label(path: &str) -> String {
    let norm = path.replace('\\', "/");
    let parts: Vec<&str> = norm.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() <= 2 {
        norm
    } else {
        format!("…/{}", parts[parts.len() - 1])
    }
}

fn compact_cwd(cwd: &str) -> String {
    let norm = cwd.replace('\\', "/");
    let parts: Vec<&str> = norm.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() <= 2 {
        norm
    } else {
        format!("…/{}/{}", parts[parts.len() - 2], parts[parts.len() - 1])
    }
}

fn short_tool_name(name: &str) -> &str {
    match name {
        "validate" => "valid",
        "rollback" => "rb",
        other => other,
    }
}

fn extract_tool_target(name: &str, raw_args: &str) -> String {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw_args) else {
        return name.to_owned();
    };
    if let Some(p) = val["path"].as_str() {
        return p.to_owned();
    }
    if let Some(c) = val["check"].as_str() {
        return c.to_owned();
    }
    if let Some(cmd) = val["command"].as_str() {
        let short = cmd.lines().next().unwrap_or(cmd);
        return short.chars().take(36).collect();
    }
    if let Some(r) = val["result_ref"].as_str() {
        return r.to_owned();
    }
    if let Some(files) = val["files"].as_array() {
        return format!("{} files", files.len());
    }
    if let Some(paths) = val["paths"].as_array() {
        return format!("{} paths", paths.len());
    }
    name.to_owned()
}

fn summarize_tool_call(
    name: &str,
    status: &str,
    delivery: Option<&str>,
    error_code: Option<&str>,
    response_bytes: usize,
) -> (String, String) {
    if status != "ok" {
        return (
            "fail".to_owned(),
            error_code.unwrap_or("ERR").to_owned(),
        );
    }
    if name == "validate" {
        return ("pass".to_owned(), "PASS".to_owned());
    }
    if delivery == Some("folded") {
        return ("folded".to_owned(), format!("folded {}B", response_bytes));
    }
    ("ok".to_owned(), format!("{}B", response_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_consecutive_tools_and_updates_timeline() {
        let mut state = AppState::new();
        state.apply_wire(WireEvent::TurnStart { turn: 1 });
        state.apply_wire(WireEvent::ToolCall {
            turn: 1,
            event_seq: 10,
            checkpoint_seq: None,
            workspace_changed: false,
            name: "read".to_owned(),
            arguments: r#"{"path":"src/main.rs"}"#.to_owned(),
            status: "ok".to_owned(),
            delivery: Some("folded".to_owned()),
            result_ref: Some("r1".to_owned()),
            error_code: None,
            response_bytes: 2048,
            duration_ms: 12,
        });
        state.apply_wire(WireEvent::ToolCall {
            turn: 1,
            event_seq: 12,
            checkpoint_seq: Some(11),
            workspace_changed: false,
            name: "validate".to_owned(),
            arguments: r#"{"check":"unit"}"#.to_owned(),
            status: "ok".to_owned(),
            delivery: None,
            result_ref: Some("r2".to_owned()),
            error_code: None,
            response_bytes: 64,
            duration_ms: 120,
        });
        assert_eq!(state.entries.len(), 1);
        let ConversationEntry::ToolGroup { tools, expanded, .. } = &state.entries[0] else {
            panic!("expected tool group");
        };
        assert_eq!(tools.len(), 2);
        assert!(!expanded);
        let (breakdown, total_ms, has_fail, all_pass) = summarize_tool_group(tools);
        assert_eq!(breakdown, "1 read · 1 valid PASS");
        assert_eq!(total_ms, 132);
        assert!(!has_fail);
        assert!(all_pass);
        assert_eq!(state.epochs[0].steps, 2);
        assert_eq!(state.epochs[0].children.len(), 1);
        assert_eq!(state.epochs[0].children[0].seq, Some(11));
    }

    #[test]
    fn timeline_grows_across_edits_exec_and_attaches_branch_badges() {
        let mut state = AppState::new();
        state.apply_wire(WireEvent::UserCheckpoint {
            run: 1,
            checkpoint_seq: 1,
            summary: "Fix parser".to_owned(),
        });
        state.apply_wire(WireEvent::ToolCall {
            turn: 1,
            event_seq: 4,
            checkpoint_seq: Some(3),
            workspace_changed: true,
            name: "edit".to_owned(),
            arguments: r#"{"path":"src/a.rs"}"#.to_owned(),
            status: "ok".to_owned(),
            delivery: None,
            result_ref: None,
            error_code: None,
            response_bytes: 40,
            duration_ms: 5,
        });
        state.apply_wire(WireEvent::ToolCall {
            turn: 1,
            event_seq: 6,
            checkpoint_seq: Some(5),
            workspace_changed: true,
            name: "edit".to_owned(),
            arguments: r#"{"path":"src/b.rs"}"#.to_owned(),
            status: "ok".to_owned(),
            delivery: None,
            result_ref: None,
            error_code: None,
            response_bytes: 40,
            duration_ms: 5,
        });
        state.apply_wire(WireEvent::ToolCall {
            turn: 2,
            event_seq: 8,
            checkpoint_seq: Some(7),
            workspace_changed: false,
            name: "exec".to_owned(),
            arguments: r#"{"command":"cargo test"}"#.to_owned(),
            status: "ok".to_owned(),
            delivery: None,
            result_ref: Some("r1".to_owned()),
            error_code: None,
            response_bytes: 120,
            duration_ms: 200,
        });
        state.apply_wire(WireEvent::ToolCall {
            turn: 2,
            event_seq: 10,
            checkpoint_seq: Some(9),
            workspace_changed: false,
            name: "exec".to_owned(),
            arguments: r#"{"command":"cargo test"}"#.to_owned(),
            status: "ok".to_owned(),
            delivery: None,
            result_ref: Some("r2".to_owned()),
            error_code: None,
            response_bytes: 120,
            duration_ms: 180,
        });
        state.apply_wire(WireEvent::TimelineAction {
            action: "branch".to_owned(),
            status: "ok".to_owned(),
            detail: serde_json::json!({"session": "exp-from-5", "fork_event": 5}),
        });
        assert_eq!(state.epochs[0].children.len(), 4);
        assert_eq!(state.epochs[0].children[1].seq, Some(3));
        assert_eq!(state.epochs[0].children[2].seq, Some(5));
        assert_eq!(state.epochs[0].children[2].branches, vec!["exp-from-5".to_owned()]);
        assert_eq!(state.epochs[0].children[3].label, "› cargo test ×2");
        assert_eq!(state.epochs[0].children[3].seq, Some(9));
    }

    #[test]
    fn calibrates_tok_per_sec_on_turn_complete() {
        let mut state = AppState::new();
        state.apply_wire(WireEvent::TurnStart { turn: 1 });
        state.metrics.ttft_sec = Some(0.5);
        state.apply_wire(WireEvent::TurnComplete {
            input_tokens: 10_000,
            cached_input_tokens: 8_500,
            output_tokens: 200,
            latency_ms: 2_500,
        });
        assert!(state.metrics.tok_calibrated);
        assert!((state.metrics.tok_per_sec - 100.0).abs() < 0.1);
        assert_eq!(state.metrics.ctx_tokens, 10_000);
    }
}
