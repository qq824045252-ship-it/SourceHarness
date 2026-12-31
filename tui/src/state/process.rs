use super::format::{summarize_tool_counts, ToolGroupSummary};
use super::{AppState, ConversationEntry, ToolCardItem};

/// A contiguous run of `Thinking` and `ToolGroup` entries that the log folds into one row.
///
/// The entries themselves are untouched: this is a view over them, recomputed from the log on
/// every frame, so `entries` and streaming writes keep their own indices.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessGroup {
    /// Entry index of the first member; also the key the expansion set stores.
    pub start: usize,
    /// Entry index of the last member, inclusive.
    pub end: usize,
    pub thought_count: usize,
    /// Wall time the member `Thinking` entries reported between their deltas.
    pub thought_sec: f64,
    pub tool_count: usize,
    /// Tally of what the tools did, including the actual failure count and a short preview.
    pub summary: ToolGroupSummary,
    pub total_ms: u64,
    pub has_fail: bool,
    pub all_pass: bool,
    /// Still producing output, so the summary row shows the spinner instead of a total.
    pub streaming: bool,
}

impl ProcessGroup {
    /// Entries the group covers, header included.
    pub fn member_count(&self) -> usize {
        self.end.saturating_sub(self.start).saturating_add(1)
    }

    /// Whether `entry_idx` is one of the group's members.
    pub fn contains(&self, entry_idx: usize) -> bool {
        entry_idx >= self.start && entry_idx <= self.end
    }

    /// Thinking plus tool time, in milliseconds, for the summary row.
    pub fn spent_ms(&self) -> f64 {
        self.total_ms as f64 + self.thought_sec * 1000.0
    }
}

fn is_process_member(entry: &ConversationEntry) -> bool {
    matches!(
        entry,
        ConversationEntry::Thinking { .. } | ConversationEntry::ToolGroup { .. }
    )
}

impl AppState {
    /// Every run of consecutive `Thinking`/`ToolGroup` entries, in log order.
    ///
    /// A single step is left out: collapsing one row into a one-row summary would only rename
    /// what the reader already sees, and the existing per-step header keeps its own toggle.
    pub fn process_groups(&self) -> Vec<ProcessGroup> {
        let mut groups = Vec::new();
        let mut idx = 0usize;
        while idx < self.entries.len() {
            if !is_process_member(&self.entries[idx]) {
                idx += 1;
                continue;
            }
            let start = idx;
            let mut end = idx;
            while end + 1 < self.entries.len() && is_process_member(&self.entries[end + 1]) {
                end += 1;
            }
            idx = end + 1;
            if end == start {
                continue;
            }
            groups.push(self.process_group(start, end));
        }
        groups
    }

    fn process_group(&self, start: usize, end: usize) -> ProcessGroup {
        let mut thought_count = 0usize;
        let mut thought_sec = 0.0f64;
        let mut streaming = false;
        let mut tool_slices: Vec<&[ToolCardItem]> = Vec::new();
        for entry in &self.entries[start..=end] {
            match entry {
                ConversationEntry::Thinking {
                    duration_sec,
                    streaming: live,
                    ..
                } => {
                    thought_count += 1;
                    thought_sec += duration_sec;
                    streaming |= *live;
                }
                ConversationEntry::ToolGroup { tools, .. } => tool_slices.push(tools.as_slice()),
                _ => {}
            }
        }
        let summary = summarize_tool_counts(tool_slices.iter().flat_map(|tools| tools.iter()));
        let tool_count = summary.total;
        let has_fail = summary.has_fail();
        let all_pass = summary.all_pass();
        let total_ms = summary.total_ms;
        // A live run whose newest step is a tool group has no streaming `Thinking` entry, yet
        // its group is still the one being worked on.
        streaming |= self.is_running() && end + 1 == self.entries.len();
        ProcessGroup {
            start,
            end,
            thought_count,
            thought_sec,
            tool_count,
            summary,
            total_ms,
            has_fail,
            all_pass,
            streaming,
        }
    }

    /// Start index of the process group that owns `entry_idx`, if the entry is folded.
    pub fn process_group_containing(&self, entry_idx: usize) -> Option<usize> {
        self.process_groups()
            .into_iter()
            .find(|group| group.contains(entry_idx))
            .map(|group| group.start)
    }

    pub fn is_process_group_expanded(&self, start: usize) -> bool {
        self.expanded_process_groups.contains(&start)
    }

    /// Folds or unfolds one group, reporting whether it is now open.
    ///
    /// Opening or closing reflows the log, so an absolute-index selection would afterwards
    /// point at unrelated rows and is dropped.
    pub fn toggle_process_group(&mut self, start: usize) -> bool {
        self.selection = None;
        if self.expanded_process_groups.remove(&start) {
            return false;
        }
        self.expanded_process_groups.insert(start);
        true
    }

    /// Folds or unfolds the newest group, which is the block the reader is looking at.
    pub fn toggle_latest_process_group(&mut self) -> Option<usize> {
        let start = self.process_groups().last()?.start;
        self.toggle_process_group(start);
        Some(start)
    }

    /// Opens the group that owns `entry_idx`, so a jump to that entry can land on its own row
    /// instead of the folded summary. Reports whether it had to open anything.
    pub fn expand_process_group_containing(&mut self, entry_idx: usize) -> bool {
        let Some(start) = self.process_group_containing(entry_idx) else {
            return false;
        };
        self.expanded_process_groups.insert(start)
    }

    /// Drops expansion keys that no longer name a group start.
    ///
    /// The key is an entry index, and the log can be cleared or rebuilt under it, so the set
    /// cannot be trusted because it was reset once: the render pass revalidates the keys
    /// against the groups it is about to draw, every frame.
    pub fn reconcile_process_groups(&mut self, groups: &[ProcessGroup]) {
        if self.expanded_process_groups.is_empty() {
            return;
        }
        self.expanded_process_groups
            .retain(|start| groups.iter().any(|group| group.start == *start));
    }
}
