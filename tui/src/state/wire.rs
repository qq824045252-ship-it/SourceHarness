use super::format::{
    compact_cwd, estimate_tokens, extract_tool_target, short_tool_name, summarize_tool_call,
};
use super::{
    ActivityMode, AppState, BranchMeta, ConversationEntry, RollbackPreview, RunOutcome,
    TimelineChildNode, TimelineEpoch, TimelineNodeKind, ToolCardItem,
};
use crate::protocol::WireEvent;
use std::time::Instant;

impl AppState {
    pub fn apply_wire(&mut self, event: WireEvent) {
        match event {
            WireEvent::SessionReady {
                session,
                cwd,
                model,
                context_window,
                max_turns,
                rot_gc_pct,
                title,
                parent_session,
                renamed_from,
            } => {
                let is_rename = renamed_from
                    .as_deref()
                    .is_some_and(|old| old == self.metrics.task_name);
                if self.session_initialized && self.metrics.task_name != session && !is_rename {
                    self.reset_for_session_switch();
                }
                self.session_initialized = true;
                self.metrics.task_name = session;
                self.metrics.workspace_dir = compact_cwd(&cwd);
                self.metrics.model = model;
                self.metrics.ctx_window = context_window.max(1);
                self.metrics.max_turns = max_turns;
                self.metrics.rot_gc_pct = rot_gc_pct;
                self.metrics.session_title = title;
                self.metrics.parent_session = parent_session;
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
                            collapsed: true,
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
                        entry_idx: None,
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
                // The group the card landed in is the entry this step lives in, so a timeline
                // node can scroll the log back to its own row.
                let entry_idx = self.entries.len().saturating_sub(1);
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
                    entry_idx,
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
            // Session-level warnings (a degraded workspace, for one) belong in
            // the transcript, not on the kernel's stderr where the user never
            // sees them.
            WireEvent::Notice { level, text } => {
                let glyph = if level == "warn" { "⚠" } else { "·" };
                self.push_system(format!("{glyph} {text}"));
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
                        entry_idx: None,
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
                                // The system line below is the entry this node points at.
                                let entry_idx = self.entries.len();
                                if let Some(ep) = self.epochs.iter_mut().find(|e| e.active) {
                                    ep.children.push(TimelineChildNode {
                                        kind: TimelineNodeKind::Rollback,
                                        label: "↺ rollback".to_owned(),
                                        seq: receipt_seq,
                                        target_seq: target,
                                        detail: format!("Restored workspace to #{}.", target.unwrap_or(0)),
                                        branches: Vec::new(),
                                        expanded: false,
                                        entry_idx: Some(entry_idx),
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
                            self.branch_meta.insert(
                                bname.to_owned(),
                                BranchMeta {
                                    name: bname.to_owned(),
                                    steps: 0,
                                    lesson: detail["lesson"].as_str().map(str::to_owned),
                                },
                            );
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
            WireEvent::SessionList { active, sessions } => {
                self.session_picker.sessions = sessions;
                let visible = self.visible_session_rows();
                if let Some(pos) = visible.iter().position(|r| r.summary.name == active) {
                    if self.session_picker.selected_idx >= visible.len()
                        || self.session_picker.filter.is_empty()
                    {
                        self.session_picker.selected_idx = pos;
                    }
                } else if !visible.is_empty() {
                    self.session_picker.selected_idx =
                        self.session_picker.selected_idx.min(visible.len() - 1);
                } else {
                    self.session_picker.selected_idx = 0;
                }
            }
            WireEvent::SessionAction {
                action,
                status,
                detail,
            } => {
                if status == "ok" {
                    match action.as_str() {
                        "switch" => {
                            let s = detail["session"].as_str().unwrap_or(&self.metrics.task_name);
                            if detail["unchanged"].as_bool() != Some(true) {
                                self.push_system(format!("⇄ Switched to session `{s}`"));
                            }
                        }
                        "new" => {
                            let s = detail["session"].as_str().unwrap_or(&self.metrics.task_name);
                            self.push_system(format!("＋ Created & switched to session `{s}`"));
                        }
                        "rename" => {
                            let old = detail["old_name"].as_str().unwrap_or("?");
                            let new_n = detail["new_name"].as_str().unwrap_or("?");
                            self.push_system(format!("✎ Renamed session `{old}` → `{new_n}`"));
                        }
                        "delete" => {
                            let del = detail["deleted"].as_str().unwrap_or("?");
                            self.push_system(format!("⌫ Deleted session `{del}`"));
                        }
                        "update" => {
                            let n = detail["name"].as_str().unwrap_or(&self.metrics.task_name);
                            self.set_copy_toast(format!("Updated session `{n}`"));
                        }
                        _ => {}
                    }
                } else {
                    let err = detail["error"]
                        .as_str()
                        .or_else(|| detail["reason"].as_str())
                        .unwrap_or("failed");
                    self.push_system(format!("✗ session {action}: {err}"));
                }
            }
        }
    }

}
