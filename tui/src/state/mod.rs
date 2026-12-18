mod conversation;
mod format;
mod input;
mod timeline;
mod wire;
#[cfg(test)]
mod tests;

use crate::scrollbar::{ScrollbarDrag, ScrollbarGeometry};
pub use format::{format_compact_tokens, slice_by_display_cols, summarize_tool_group};

use source_harness::session::{order_session_tree, SessionSummary, SessionTreeRow};
use std::collections::{BTreeMap, HashSet, VecDeque};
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
    /// Conversation entry this node describes, so selecting the node can scroll the log to it.
    pub entry_idx: Option<usize>,
}

/// Optional read-only summary of a child branch, projected from its `branch.json` / `meta.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BranchMeta {
    pub name: String,
    pub steps: usize,
    pub lesson: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RollbackPreview {
    pub to_event: usize,
    pub paths: Vec<String>,
}

/// What a marker on the conversation scroll column stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollMarkerKind {
    Prompt,
    Pass,
    Edit,
    Handoff,
    Fail,
}

impl ScrollMarkerKind {
    /// A long log compresses several steps onto one track cell; the worst outcome has to survive
    /// the collision, so a red failure never hides under a green pass.
    pub fn priority(self) -> u8 {
        match self {
            Self::Prompt => 1,
            Self::Pass => 2,
            Self::Edit => 3,
            Self::Handoff => 4,
            Self::Fail => 5,
        }
    }
}

/// Every `:` command the input line understands, with the argument rule the completion uses.
///
/// One table feeds both the popup and the `?` cheat sheet, so a new command cannot appear in one
/// place and be forgotten in the other.
pub const COMMAND_TABLE: [(&str, &str, bool); 12] = [
    (":resume", "resume a paused run", false),
    (":stop", "stop the running turn", false),
    (":handoff", "hand the context to a fresh run", false),
    (":copy", "copy the last answer", false),
    (":sessions", "open the session picker", false),
    (":new", "start a new session", true),
    (":switch", "switch to another session", true),
    (":rename", "rename this session", true),
    (":title", "set the session title", true),
    (":archive", "archive this session", false),
    (":delete", "delete this session", false),
    (":quit", "leave the TUI", false),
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

/// One color-coded stop on the conversation scroll column, drawn where its entry sits.
#[derive(Debug, Clone)]
pub struct ScrollMarker {
    /// Absolute visual row of the entry that owns this marker.
    pub visual_row: usize,
    /// Screen row on the scroll column, filled in by the renderer once the track is laid out.
    pub track_row: u16,
    pub kind: ScrollMarkerKind,
    pub title: String,
    pub summary: String,
    /// Conversation entry this marker came from, used to reach the timeline node for the step.
    pub entry_idx: Option<usize>,
    /// Flat timeline-node index for that step, resolved by the renderer when one exists.
    pub timeline_flat_idx: Option<usize>,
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

/// One rendered row of the right-hand branch exploration tree.
///
/// The projection keeps `flat_idx` values pointing at the original `epochs` storage: only the
/// visible shape changes when a discarded rollback attempt folds or unfolds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimelineTreeRow {
    EpochHeader {
        epoch_idx: usize,
    },
    /// Active trunk node (always aligned in the leftmost main column).
    TrunkNode {
        epoch_idx: usize,
        flat_idx: usize,
        is_last_in_epoch: bool,
        has_forks_below: bool,
    },
    /// Collapsed/expanded header for an abandoned attempt folded by a rollback.
    DiscardedGroupHeader {
        rollback_seq: usize,
        rollback_flat_idx: usize,
        target_seq: usize,
        step_count: usize,
        expanded: bool,
        continues_trunk: bool,
    },
    /// Individual step inside an expanded discarded attempt.
    DiscardedChildNode {
        flat_idx: usize,
        is_last_in_group: bool,
        continues_trunk: bool,
    },
    /// Child session forked via `b` / `B` from `parent_flat_idx`.
    BranchLeaf {
        parent_flat_idx: usize,
        branch_idx: usize,
        name: String,
        is_last_branch: bool,
        continues_trunk: bool,
    },
}

/// Tracks a left-button press that landed on a scrollbar marker overlapping the thumb.
/// If released without dragging to another row, it executes as a marker jump instead of a no-op grab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingMarkerClick {
    pub press_row: u16,
    pub visual_row: usize,
    pub entry_idx: Option<usize>,
    pub timeline_flat_idx: Option<usize>,
}

/// Short-lived row highlight after jumping from a scrollbar marker or timeline node.
#[derive(Debug, Clone, Copy)]
pub struct ConvoRowFlash {
    pub entry_idx: Option<usize>,
    pub fallback_visual_row: usize,
    pub started_at: Instant,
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
    TimelineDiscardedGroup(usize),
    TimelineBranch { flat_idx: usize, branch_idx: usize },
}

/// Which pane owns a pointer position, in screen coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerPane {
    TopBar,
    Sidebar,
    Conversation,
    Input,
    Outside,
}

impl AppState {
    pub fn pointer_pane(&self, col: u16, row: u16) -> PointerPane {
        if self.top_session_pill_area.contains(col, row) {
            PointerPane::TopBar
        } else if self.sidebar_pane_area.contains(col, row) {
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
            // The sidebar's last column is the scroll lane, never content.
            if col == self.sidebar_area.x.saturating_add(self.sidebar_area.width.saturating_sub(1)) {
                return None;
            }
            self.sidebar_hits
                .get((row - self.sidebar_area.y) as usize)
                .copied()
                .flatten()
        } else if self.convo_area.contains(col, row) {
            // The conversation's last column is the scroll lane, never content.
            if col == self.convo_area.x.saturating_add(self.convo_area.width.saturating_sub(1)) {
                return None;
            }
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
            session_title: None,
            parent_session: None,
            epoch: 0,
            turn: 0,
            max_turns: 0,
            total_steps: 0,
            active_ledger: None,
            rot_gc_pct: 0,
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
    pub top_session_pill_area: PaneRect,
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
    /// Plain text of every wrapped conversation line, used to copy across screenfuls.
    pub convo_lines: Vec<String>,
    /// Absolute visual-line index of the first line in the current viewport.
    pub convo_scroll_start: usize,
    /// Largest scroll offset from the bottom the current conversation allows.
    pub convo_max_scroll: usize,
    /// Absolute visual row of every own-prompt band, for Ctrl+Up / Ctrl+Down jumps.
    pub convo_user_rows: Vec<usize>,
    /// Absolute visual row of every conversation entry, so a timeline node can scroll to its step.
    pub convo_entry_rows: Vec<usize>,
    /// Color-coded steps drawn onto the conversation scroll column.
    pub convo_markers: Vec<ScrollMarker>,
    /// A marker press that must be distinguished from a thumb drag on release.
    pub pending_marker_click: Option<PendingMarkerClick>,
    /// A short-lived highlight on the conversation row a marker or timeline jump landed on.
    pub convo_row_flash: Option<ConvoRowFlash>,
    /// Index into `convo_markers` under the pointer, driving the hover card.
    pub hovered_convo_marker: Option<usize>,
    /// Rollback event `seq`s whose discarded-attempt branch is currently expanded.
    pub expanded_discarded_rollbacks: HashSet<usize>,
    /// Child branch summaries keyed by branch session name, shown beside branch leaves.
    pub branch_meta: BTreeMap<String, BranchMeta>,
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
    pub sidebar_hits: Vec<Option<HitTarget>>,
    pub timeline_scroll_from_bottom: u16,
    pub timeline_max_scroll: u16,
    /// Geometry of the sidebar scroll column drawn by the last frame.
    pub timeline_scrollbar: Option<ScrollbarGeometry>,
    /// The sidebar scroll-column drag in flight, if any.
    pub timeline_scrollbar_drag: Option<ScrollbarDrag>,
    pub timeline_follow_selection: bool,
    pub selection: Option<TextSelection>,
    pub copy_toast: Option<(String, Instant)>,
    pub last_run_outcome: Option<RunOutcome>,
    pub session_picker: SessionPickerState,
    pub(super) session_initialized: bool,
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
            top_session_pill_area: PaneRect::default(),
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
            convo_lines: Vec::new(),
            convo_scroll_start: 0,
            convo_max_scroll: 0,
            convo_user_rows: Vec::new(),
            convo_entry_rows: Vec::new(),
            convo_markers: Vec::new(),
            pending_marker_click: None,
            convo_row_flash: None,
            hovered_convo_marker: None,
            expanded_discarded_rollbacks: HashSet::new(),
            branch_meta: BTreeMap::new(),
            help_open: false,
            completion: None,
            workspace_files: Vec::new(),
            convo_scrollbar: None,
            convo_scrollbar_drag: None,
            sidebar_hits: Vec::new(),
            timeline_scroll_from_bottom: 0,
            timeline_max_scroll: 0,
            timeline_scrollbar: None,
            timeline_scrollbar_drag: None,
            timeline_follow_selection: false,
            selection: None,
            copy_toast: None,
            last_run_outcome: None,
            session_picker: SessionPickerState::default(),
            session_initialized: false,
            run_start_turns: 0,
            run_start_steps: 0,
            run_counter: 0,
            stream_samples: VecDeque::new(),
        }
    }

    pub fn reset_for_session_switch(&mut self) {
        self.entries.clear();
        self.epochs = vec![TimelineEpoch {
            epoch: 0,
            icon: "◉",
            turns: 0,
            steps: 0,
            ledger_tag: None,
            active: true,
            children: Vec::new(),
            collapsed: false,
        }];
        self.inspect_cache.clear();
        self.pending_rollback = None;
        self.selection = None;
        self.last_run_outcome = None;
        self.activity = ActivityMode::Idle;
        self.phase_started = None;
        self.turn_started = None;
        self.running_tool_label.clear();
        self.running_tool_progress = None;
        self.scroll_from_bottom = 0;
        self.convo_lines.clear();
        self.convo_scroll_start = 0;
        self.convo_max_scroll = 0;
        self.convo_user_rows.clear();
        self.convo_entry_rows.clear();
        self.convo_markers.clear();
        self.pending_marker_click = None;
        self.convo_row_flash = None;
        self.hovered_convo_marker = None;
        self.expanded_discarded_rollbacks.clear();
        self.branch_meta.clear();
        self.help_open = false;
        self.completion = None;
        self.workspace_files.clear();
        self.convo_scrollbar = None;
        self.convo_scrollbar_drag = None;
        self.selected_timeline_idx = 0;
        self.timeline_scroll_from_bottom = 0;
        self.timeline_scrollbar = None;
        self.timeline_scrollbar_drag = None;
        self.timeline_follow_selection = false;
        self.step_in_turn = 0;
        self.run_start_turns = 0;
        self.run_start_steps = 0;
        self.run_counter = 0;
        self.stream_samples.clear();
        self.metrics.epoch = 0;
        self.metrics.turn = 0;
        self.metrics.total_steps = 0;
        self.metrics.active_ledger = None;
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

    pub fn branch_name_at(&self, flat_idx: usize, branch_idx: usize) -> Option<String> {
        let nodes = self.flat_timeline_nodes();
        let (_, node) = nodes.get(flat_idx)?;
        node.branches.get(branch_idx).cloned()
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
        // The track moves and the log rewraps; a drag started against the old layout cannot
        // map rows to content any more.
        self.convo_scrollbar_drag = None;
        self.timeline_scrollbar_drag = None;
    }

    pub fn toggle_sidebar(&mut self) {
        self.sidebar_open = !self.sidebar_open;
        self.sidebar_user_override = Some(self.sidebar_open);
        self.timeline_scrollbar_drag = None;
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
        // Expanding or collapsing reflows the visual lines, so any absolute-index
        // selection would point at the wrong rows afterwards.
        self.selection = None;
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
        self.selection = None;
        if let Some(ConversationEntry::ToolGroup { expanded, .. }) = self.entries.get_mut(entry_idx)
        {
            *expanded = !*expanded;
        }
    }

    pub fn toggle_latest_thinking(&mut self) {
        self.selection = None;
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

}
