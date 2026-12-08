use super::format::compact_path_label;
use super::{
    AppState, FocusPane, TimelineChildNode, TimelineEpoch, TimelineNodeKind,
};

impl AppState {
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

    pub(super) fn has_timeline_seq(&self, seq: usize) -> bool {
        self.epochs
            .iter()
            .any(|ep| ep.children.iter().any(|n| n.seq == Some(seq)))
    }

    pub(super) fn select_latest_timeline_if_unfocused(&mut self) {
        if self.focus != FocusPane::Timeline {
            let len = self.flat_timeline_nodes().len();
            if len > 0 {
                self.selected_timeline_idx = len - 1;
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
                    children.push(TimelineChildNode {
                        kind,
                        label: ch["label"].as_str().unwrap_or("").to_owned(),
                        seq: ch["seq"].as_u64().map(|n| n as usize),
                        target_seq: ch["target_seq"].as_u64().map(|n| n as usize),
                        detail: ch["detail"].as_str().unwrap_or("").to_owned(),
                        branches,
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

}
