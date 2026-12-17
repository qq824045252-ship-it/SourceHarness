use super::super::journal::Journal;
use super::super::{output, Checkpoint};
use super::HandoffTrigger;
use crate::transport::GatewayConfig;

/// Soft handoffs wait this many rounds after the previous handoff; hard handoffs never wait.
const MIN_ROUNDS_BETWEEN_HANDOFFS: usize = 3;
/// Minimum input token utilization (%) before timeline-based ContextRotGc can trigger.
const ROT_GC_MIN_INPUT_PCT: usize = 35;
/// Minimum epoch tool output bytes before ratio-based ContextRotGc can trigger.
const ROT_GC_MIN_TOOL_BYTES: u64 = 1024;
/// Single-rollback byte delta that can trigger ContextRotGc directly.
const ROT_GC_ROLLBACK_BYTES: u64 = 4096;
/// Hard byte ceiling (1.5 MiB) for `cp.input` to guard against multimodal/large payloads even when vision token counts stay low.
const HARD_INPUT_BYTES: usize = 1_572_864;

pub(super) fn rot_pct(cp: &Checkpoint) -> u64 {
    if cp.epoch_tool_output_bytes == 0 {
        return 0;
    }
    let rot = cp.stale_read_bytes.saturating_add(cp.rolled_back_bytes);
    rot.saturating_mul(100) / cp.epoch_tool_output_bytes
}

pub(super) fn invalidate_path(cp: &mut Checkpoint, path: &str) {
    if let Some(reads) = cp.epoch_reads.remove(path) {
        for (seq, bytes) in reads {
            if !cp.rolled_back_seqs.contains(&seq) && cp.stale_read_seqs.insert(seq) {
                cp.stale_read_bytes = cp.stale_read_bytes.saturating_add(bytes);
            }
        }
    }
}

/// Decides whether the active run needs a new epoch at this turn boundary.
/// Trigger precedence: HardBudget -> SoftMilestone -> ContextRotGc.
pub(super) fn should_handoff(config: &GatewayConfig, cp: &Checkpoint, journal: &Journal) -> Option<HandoffTrigger> {
    let window = config.context_window;
    if window == 0 || (cp.round == 0 && cp.input.len() <= 1) || !cp.pending.is_empty() {
        return None;
    }
    let tokens = effective_input_tokens(cp);
    let hard = (window.saturating_mul(config.handoff_hard_pct) / 100) as u64;
    if tokens >= hard || crate::budget::json_byte_len(&cp.input) >= HARD_INPUT_BYTES {
        return Some(HandoffTrigger::HardBudget);
    }
    let cooldown_met = cp.round.saturating_sub(cp.last_handoff_round) >= MIN_ROUNDS_BETWEEN_HANDOFFS;
    let soft = (window.saturating_mul(config.handoff_soft_pct) / 100) as u64;
    if tokens >= soft && cooldown_met && green_since_last_request(journal, cp.run) {
        return Some(HandoffTrigger::SoftMilestone);
    }
    let rot_min_input = (window.saturating_mul(ROT_GC_MIN_INPUT_PCT) / 100) as u64;
    if config.rot_gc_pct > 0
        && tokens >= rot_min_input
        && cooldown_met
        && cp.epoch_tool_output_bytes >= ROT_GC_MIN_TOOL_BYTES
    {
        let rot_bytes = cp.stale_read_bytes.saturating_add(cp.rolled_back_bytes);
        let ratio_hit = rot_bytes.saturating_mul(100)
            >= (config.rot_gc_pct as u64).saturating_mul(cp.epoch_tool_output_bytes);
        if ratio_hit || cp.max_rollback_bytes >= ROT_GC_ROLLBACK_BYTES {
            return Some(HandoffTrigger::ContextRotGc);
        }
    }
    None
}

fn effective_input_tokens(cp: &Checkpoint) -> u64 {
    if cp.last_input_tokens > 0 {
        return cp.last_input_tokens;
    }
    (crate::budget::json_byte_len(&cp.input) as u64) / 3
}

fn is_verification_exec(journal: &Journal, run: usize, operation: &str) -> bool {
    let Some(intent) = journal.events.iter().rev().find(|e| {
        e.run == run && e.kind == "exec_intent" && e.data["operation"].as_str() == Some(operation)
    }) else {
        return false;
    };
    let family = if let Some(cmd) = intent.data["command"].as_str() {
        output::detect_tool_from_command(cmd)
    } else if let Some(argv) = intent.data["argv"].as_array() {
        let args: Vec<String> = argv.iter().filter_map(serde_json::Value::as_str).map(str::to_owned).collect();
        output::detect_tool_from_argv(&args)
    } else {
        output::ToolFamily::Generic
    };
    matches!(
        family,
        output::ToolFamily::Cargo | output::ToolFamily::Pytest | output::ToolFamily::NodeJs
    ) || intent.data["command"].as_str().is_some_and(|cmd| {
        let low = cmd.to_ascii_lowercase();
        low.contains("go test") || low.contains("unittest") || low.contains("ctest") || low.contains("make test")
    })
}

fn green_since_last_request(journal: &Journal, run: usize) -> bool {
    for event in journal.events.iter().rev() {
        if event.run != run {
            continue;
        }
        if event.kind == "model_request" {
            return false;
        }
        if event.kind == "validation_receipt"
            && event.data["passed"] == true
            && event.data["workspace_changed_during_check"] == false
        {
            return true;
        }
        if event.kind == "exec_receipt"
            && event.data["status"] == "ok"
            && event.data["exit_code"] == 0
            && event.data["timed_out"] != true
            && event.data["operation"]
                .as_str()
                .is_some_and(|op| is_verification_exec(journal, run, op))
        {
            return true;
        }
    }
    false
}
