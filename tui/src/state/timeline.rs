use super::format::compact_path_label;
use super::{
    AppState, BranchMeta, ConvoRowFlash, FocusPane, TimelineChildNode, TimelineEpoch,
    TimelineNodeKind, TimelineTreeRow,
};
use crate::scrollbar::ScrollbarDrag;
use std::collections::BTreeMap;
use std::time::Instant;

#[derive(Debug, Clone)]
struct DiscardedAttempt {
    rollback_idx: usize,
    rollback_seq: usize,
    target_seq: usize,
    member_indices: Vec<usize>,
}

/// Splits one epoch's linear children into the active trunk plus the abandoned attempts folded
/// by rollbacks. `base_flat_idx` is the global flat index of the epoch's first child, used only
/// as a stable fallback key when a rollback receipt has no journal sequence number.
fn split_epoch_attempts(
    children: &[TimelineChildNode],
    base_flat_idx: usize,
) -> (Vec<usize>, BTreeMap<usize, Vec<DiscardedAttempt>>) {
    let mut trunk: Vec<usize> = Vec::new();
    let mut discarded_after: BTreeMap<usize, Vec<DiscardedAttempt>> = BTreeMap::new();
    for (node_idx, node) in children.iter().enumerate() {
        if node.kind != TimelineNodeKind::Rollback {
            trunk.push(node_idx);
            continue;
        }
        let Some(target) = node.target_seq else {
            trunk.push(node_idx);
            continue;
        };
        // Prefer an exact seq match; if the target is an internal event not shown in the
        // timeline, fall back to the nearest visible checkpoint below it.
        let anchor_pos = trunk
            .iter()
            .rposition(|&idx| children[idx].seq == Some(target))
            .or_else(|| {
                trunk
                    .iter()
                    .rposition(|&idx| children[idx].seq.is_some_and(|seq| seq < target))
            });
        let Some(anchor_pos) = anchor_pos else {
            // Cross-epoch rollback or a target that is not on this trunk: keep it inline and
            // never hide a node.
            trunk.push(node_idx);
            continue;
        };
        if anchor_pos + 1 >= trunk.len() {
            // Nothing was abandoned between the anchor and the rollback.
            trunk.push(node_idx);
            continue;
        }
        let abandoned = trunk.split_off(anchor_pos + 1);
        let anchor = trunk[anchor_pos];
        discarded_after
            .entry(anchor)
            .or_default()
            .push(DiscardedAttempt {
                rollback_idx: node_idx,
                rollback_seq: node.seq.unwrap_or(base_flat_idx + node_idx),
                target_seq: target,
                member_indices: abandoned,
            });
    }
    (trunk, discarded_after)
}

impl AppState {
    pub fn toggle_epoch_collapsed(&mut self, epoch_idx: usize) {
        if let Some(ep) = self.epochs.get_mut(epoch_idx) {
            ep.collapsed = !ep.collapsed;
        }
        self.ensure_timeline_selection_visible();
    }

    pub fn click_timeline_node(&mut self, flat_idx: usize) {
        let count = self.flat_timeline_nodes().len();
        if flat_idx >= count {
            return;
        }
        let already_selected =
            self.focus == FocusPane::Timeline && self.selected_timeline_idx == flat_idx;
        self.reveal_timeline_node(flat_idx);
        self.focus = FocusPane::Timeline;
        self.pending_rollback = None;
        self.selected_timeline_idx = flat_idx;
        // Selecting a step is also a location gesture: the log follows the tree to the same
        // step, so the reader can press `r` or `b` against what is now on screen.
        if let Some((entry_idx, row)) = self.timeline_node_convo_target(flat_idx) {
            // A node inside a folded process group would leave the reader pointing at one
            // summary row for every step, so the group is opened first.
            if self.expand_process_group_containing(entry_idx) {
                // Opening it reflows the log, so the row is only known after the next render
                // has laid it out again.
                self.pending_convo_entry = Some(entry_idx);
            } else {
                self.jump_convo_to_row(row);
            }
            self.convo_row_flash = Some(ConvoRowFlash {
                entry_idx: Some(entry_idx),
                fallback_visual_row: row,
                started_at: Instant::now(),
            });
        }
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

    /// Visual row of the conversation entry a timeline node points at, when the two are linked.
    fn timeline_node_convo_target(&self, flat_idx: usize) -> Option<(usize, usize)> {
        let nodes = self.flat_timeline_nodes();
        let (_, node) = nodes.get(flat_idx)?;
        let entry_idx = node.entry_idx?;
        Some((entry_idx, self.convo_entry_rows.get(entry_idx).copied()?))
    }

    /// Builds the visible branch-exploration tree without changing the flat storage or its
    /// indices. Rollback attempts are folded under the anchor they rewound to.
    pub fn build_timeline_tree_rows(&self) -> Vec<TimelineTreeRow> {
        let mut rows = Vec::new();
        let mut base_flat_idx = 0usize;
        for (epoch_idx, ep) in self.epochs.iter().enumerate() {
            rows.push(TimelineTreeRow::EpochHeader { epoch_idx });
            if !ep.collapsed {
                let (trunk, discarded_after) =
                    split_epoch_attempts(&ep.children, base_flat_idx);
                for (trunk_pos, &local_idx) in trunk.iter().enumerate() {
                    let flat_idx = base_flat_idx + local_idx;
                    let node = &ep.children[local_idx];
                    let groups = discarded_after.get(&local_idx);
                    let has_discarded = groups.is_some_and(|groups| !groups.is_empty());
                    let has_forks_below = !node.branches.is_empty() || has_discarded;
                    let is_last_in_epoch = trunk_pos + 1 == trunk.len() && !ep.active;
                    let continues_trunk = trunk_pos + 1 < trunk.len() || ep.active;
                    rows.push(TimelineTreeRow::TrunkNode {
                        epoch_idx,
                        flat_idx,
                        is_last_in_epoch,
                        has_forks_below,
                    });
                    for (branch_idx, name) in node.branches.iter().enumerate() {
                        rows.push(TimelineTreeRow::BranchLeaf {
                            parent_flat_idx: flat_idx,
                            branch_idx,
                            name: name.clone(),
                            is_last_branch: branch_idx + 1 == node.branches.len(),
                            continues_trunk,
                        });
                    }
                    let Some(groups) = groups else {
                        continue;
                    };
                    for attempt in groups {
                        let expanded = self
                            .expanded_discarded_rollbacks
                            .contains(&attempt.rollback_seq);
                        rows.push(TimelineTreeRow::DiscardedGroupHeader {
                            rollback_seq: attempt.rollback_seq,
                            rollback_flat_idx: base_flat_idx + attempt.rollback_idx,
                            target_seq: attempt.target_seq,
                            step_count: attempt.member_indices.len(),
                            expanded,
                            continues_trunk,
                        });
                        if !expanded {
                            continue;
                        }
                        for &member_local in &attempt.member_indices {
                            let member_flat_idx = base_flat_idx + member_local;
                            let member = &ep.children[member_local];
                            rows.push(TimelineTreeRow::DiscardedChildNode {
                                flat_idx: member_flat_idx,
                                is_last_in_group: false,
                                continues_trunk,
                            });
                            for (branch_idx, name) in member.branches.iter().enumerate() {
                                rows.push(TimelineTreeRow::BranchLeaf {
                                    parent_flat_idx: member_flat_idx,
                                    branch_idx,
                                    name: name.clone(),
                                    is_last_branch: branch_idx + 1 == member.branches.len(),
                                    continues_trunk,
                                });
                            }
                        }
                        let rollback_flat_idx = base_flat_idx + attempt.rollback_idx;
                        let rollback_node = &ep.children[attempt.rollback_idx];
                        rows.push(TimelineTreeRow::DiscardedChildNode {
                            flat_idx: rollback_flat_idx,
                            is_last_in_group: true,
                            continues_trunk,
                        });
                        for (branch_idx, name) in rollback_node.branches.iter().enumerate() {
                            rows.push(TimelineTreeRow::BranchLeaf {
                                parent_flat_idx: rollback_flat_idx,
                                branch_idx,
                                name: name.clone(),
                                is_last_branch: branch_idx + 1 == rollback_node.branches.len(),
                                continues_trunk,
                            });
                        }
                    }
                }
            }
            base_flat_idx += ep.children.len();
        }
        rows
    }

    /// Flat indices of the nodes the keyboard can currently land on.
    pub fn visible_timeline_flat_indices(&self) -> Vec<usize> {
        self.build_timeline_tree_rows()
            .into_iter()
            .filter_map(|row| match row {
                TimelineTreeRow::TrunkNode { flat_idx, .. }
                | TimelineTreeRow::DiscardedChildNode { flat_idx, .. } => Some(flat_idx),
                _ => None,
            })
            .collect()
    }

    /// Expands a collapsed discarded group so `flat_idx` becomes visible. Epoch folding is
    /// opened as well, because a timeline jump must never select a hidden node.
    pub fn reveal_timeline_node(&mut self, flat_idx: usize) {
        let total = self.flat_timeline_nodes().len();
        if flat_idx >= total {
            return;
        }
        let mut base_flat_idx = 0usize;
        for ep in &mut self.epochs {
            let len = ep.children.len();
            if flat_idx >= base_flat_idx && flat_idx < base_flat_idx + len {
                ep.collapsed = false;
                let local_idx = flat_idx - base_flat_idx;
                let (_, discarded_after) = split_epoch_attempts(&ep.children, base_flat_idx);
                for groups in discarded_after.values() {
                    for attempt in groups {
                        let inside = attempt.rollback_idx == local_idx
                            || attempt.member_indices.contains(&local_idx);
                        if inside {
                            self.expanded_discarded_rollbacks.insert(attempt.rollback_seq);
                        }
                    }
                }
                return;
            }
            base_flat_idx += len;
        }
    }

    /// Number of child sessions hanging off the nodes hidden by one folded rollback group.
    pub fn discarded_group_branch_count(&self, rollback_seq: usize) -> usize {
        let mut base_flat_idx = 0usize;
        for ep in &self.epochs {
            let (_, discarded_after) = split_epoch_attempts(&ep.children, base_flat_idx);
            for groups in discarded_after.values() {
                for attempt in groups {
                    if attempt.rollback_seq != rollback_seq {
                        continue;
                    }
                    let member_branches = attempt
                        .member_indices
                        .iter()
                        .map(|&idx| ep.children[idx].branches.len())
                        .sum::<usize>();
                    let rollback_branches = ep.children[attempt.rollback_idx].branches.len();
                    return member_branches + rollback_branches;
                }
            }
            base_flat_idx += ep.children.len();
        }
        0
    }

    /// Flips one discarded rollback attempt between folded and expanded.
    pub fn toggle_discarded_group(&mut self, rollback_seq: usize) {
        if !self.expanded_discarded_rollbacks.remove(&rollback_seq) {
            self.expanded_discarded_rollbacks.insert(rollback_seq);
        }
        self.ensure_timeline_selection_visible();
    }

    fn ensure_timeline_selection_visible(&mut self) {
        let visible = self.visible_timeline_flat_indices();
        if visible.contains(&self.selected_timeline_idx) {
            return;
        }
        let Some(nearest) = visible
            .iter()
            .copied()
            .min_by_key(|idx| idx.abs_diff(self.selected_timeline_idx))
        else {
            return;
        };
        self.selected_timeline_idx = nearest;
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
        let visible = self.visible_timeline_flat_indices();
        if visible.is_empty() {
            self.selected_timeline_idx = 0;
            return;
        }
        let current_pos = visible
            .iter()
            .position(|&idx| idx == self.selected_timeline_idx)
            .or_else(|| {
                visible
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, &idx)| idx.abs_diff(self.selected_timeline_idx))
                    .map(|(pos, _)| pos)
            })
            .unwrap_or(0);
        let next = (current_pos as isize + delta).clamp(0, visible.len() as isize - 1) as usize;
        self.selected_timeline_idx = visible[next];
    }

    pub fn scroll_timeline(&mut self, delta_up: isize) {
        self.timeline_follow_selection = false;
        let cur = self.timeline_scroll_from_bottom.min(self.timeline_max_scroll) as isize;
        let next = (cur + delta_up).clamp(0, self.timeline_max_scroll as isize) as u16;
        self.timeline_scroll_from_bottom = next;
    }

    /// Starts a sidebar scroll-column drag when `(col, row)` lands on the column drawn by the
    /// last frame.
    ///
    /// Dragging is a scrolling gesture, so focus stays where it is and the focused pane's
    /// "reveal the selection" pass must not snap the viewport back on the next frame.
    pub fn begin_timeline_scrollbar_drag(&mut self, col: u16, row: u16) -> bool {
        let Some(geometry) = self.timeline_scrollbar else {
            return false;
        };
        if !geometry.contains(col, row) {
            return false;
        }
        let drag = ScrollbarDrag::new(geometry, row);
        let max_scroll = self.timeline_max_scroll as usize;
        let jump = (!drag.on_thumb()).then(|| drag.scroll_start(row, max_scroll));
        self.selection = None;
        self.timeline_follow_selection = false;
        self.timeline_scrollbar_drag = Some(drag);
        if let Some(start) = jump {
            self.set_timeline_scroll_start(start);
        }
        true
    }

    /// Follows the pointer during a sidebar drag, clamped to the track.
    pub fn move_timeline_scrollbar_to(&mut self, row: u16) {
        let Some(drag) = self.timeline_scrollbar_drag else {
            return;
        };
        let start = drag.scroll_start(row, self.timeline_max_scroll as usize);
        self.set_timeline_scroll_start(start);
    }

    /// Ends a sidebar drag, reporting whether one was in flight.
    pub fn end_timeline_scrollbar_drag(&mut self) -> bool {
        self.timeline_scrollbar_drag.take().is_some()
    }

    /// Moves the sidebar viewport to `start`, keeping the offset the renderer measures from in
    /// sync.
    fn set_timeline_scroll_start(&mut self, start: usize) {
        let start = start.min(self.timeline_max_scroll as usize);
        self.timeline_scroll_from_bottom =
            self.timeline_max_scroll.saturating_sub(start as u16);
        self.timeline_follow_selection = false;
    }

    pub(super) fn has_timeline_seq(&self, seq: usize) -> bool {
        self.epochs
            .iter()
            .any(|ep| ep.children.iter().any(|n| n.seq == Some(seq)))
    }

    pub(super) fn select_latest_timeline_if_unfocused(&mut self) {
        if self.focus != FocusPane::Timeline {
            let visible = self.visible_timeline_flat_indices();
            if let Some(last) = visible.last() {
                self.selected_timeline_idx = *last;
            } else {
                let len = self.flat_timeline_nodes().len();
                if len > 0 {
                    self.selected_timeline_idx = len - 1;
                }
            }
        }
    }

    pub(super) fn hydrate_timeline(&mut self, epochs_val: &serde_json::Value) {
        let Some(arr) = epochs_val.as_array() else {
            return;
        };
        if arr.is_empty() {
            return;
        }
        let mut hydrated = Vec::with_capacity(arr.len());
        let mut branch_meta = BTreeMap::new();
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
                    let branches = ch["branches"]
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(str::to_owned))
                                .collect()
                        })
                        .unwrap_or_default();
                    if let Some(meta_arr) = ch["branch_meta"].as_array() {
                        for meta in meta_arr {
                            let Some(name) = meta["name"].as_str() else {
                                continue;
                            };
                            branch_meta.insert(
                                name.to_owned(),
                                BranchMeta {
                                    name: name.to_owned(),
                                    steps: meta["steps"].as_u64().unwrap_or(0) as usize,
                                    lesson: meta["lesson"].as_str().map(str::to_owned),
                                },
                            );
                        }
                    }
                    children.push(TimelineChildNode {
                        kind,
                        label: ch["label"].as_str().unwrap_or("").to_owned(),
                        seq: ch["seq"].as_u64().map(|n| n as usize),
                        target_seq: ch["target_seq"].as_u64().map(|n| n as usize),
                        detail: ch["detail"].as_str().unwrap_or("").to_owned(),
                        branches,
                        expanded: false,
                        // Hydrated nodes come from the journal with no live conversation to
                        // point at, so selecting one only selects it.
                        entry_idx: None,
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
        self.branch_meta = branch_meta;
        self.select_latest_timeline_if_unfocused();
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_timeline_tool(
        &mut self,
        name: &str,
        target: &str,
        raw_status: &str,
        card_status: &str,
        checkpoint_seq: Option<usize>,
        workspace_changed: bool,
        event_seq: usize,
        duration_ms: u64,
        entry_idx: usize,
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
                    entry_idx: Some(entry_idx),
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
                        entry_idx: Some(entry_idx),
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
                            entry_idx: Some(entry_idx),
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
                        entry_idx: Some(entry_idx),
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
                    entry_idx: Some(entry_idx),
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
                    entry_idx: Some(entry_idx),
                });
            }
            _ => {}
        }
        self.select_latest_timeline_if_unfocused();
    }

}
