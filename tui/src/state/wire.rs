use super::format::{
    compact_cwd, estimate_tokens, extract_tool_target, format_duration_ms, short_tool_name,
    summarize_tool_call,
};
use super::{ActivityMode, AppState, ConversationEntry, RunOutcome, ToolCardItem};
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
                self.run_start_turn = self.metrics.turn;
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
            WireEvent::ToolProgress {
                name,
                target,
                elapsed_ms,
                preview,
            } => {
                let elapsed = format_duration_ms(elapsed_ms);
                // Keep the full target and preview here; the conversation renderer clips this
                // line against the live terminal width so a wide window is not wasted on a
                // fixed-length pre-clip and every shortened line still ends with an ellipsis.
                let target = target.trim();
                let mut label = if target.is_empty() {
                    format!("{name} · {elapsed}")
                } else {
                    format!("{name} {target} · {elapsed}")
                };
                let preview = preview.trim();
                if !preview.is_empty() {
                    label.push_str(" · ");
                    label.push_str(preview);
                }
                self.running_tool_progress = Some(label);
                self.activity = ActivityMode::Thinking;
            }
            WireEvent::ToolCall {
                turn,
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
                    turn_step,
                    tool: short_tool_name(&name).to_owned(),
                    target,
                    summary,
                    status: card_status,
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
                self.activity = ActivityMode::Thinking;
                self.phase_started = Some(Instant::now());
            }
            WireEvent::Handoff {
                epoch,
                trigger,
                degraded,
                seed_bytes,
                ledger_tag,
            } => {
                self.finish_streaming_entries();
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
                    let turns = self.metrics.turn.saturating_sub(self.run_start_turn).max(1);
                    let steps = self.metrics.total_steps.saturating_sub(self.run_start_steps);
                    self.last_run_outcome = Some(RunOutcome::Done {
                        wall_ms,
                        turns,
                        steps,
                    });
                    self.push_system(format!(
                        "✓ Done · {} · {turns}T · {steps}S",
                        format_duration_ms(wall_ms)
                    ));
                } else {
                    let msg = reason.unwrap_or_else(|| status.clone());
                    if !matches!(self.last_run_outcome, Some(RunOutcome::Paused { .. })) {
                        self.last_run_outcome = Some(RunOutcome::Failed { wall_ms });
                    }
                    self.push_system(format!(
                        "✗ Run ended ({status}, {}): {msg}",
                        format_duration_ms(wall_ms)
                    ));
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
                if status != "ok" {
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
