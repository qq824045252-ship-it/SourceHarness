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
/// Base hard byte ceiling (1.5 MiB) for non-image `cp.input` items when upstream
/// token counts are unavailable (`last_input_tokens == 0`) or as a floor for smaller
/// context windows, without intercepting freshly read inline images (which are
/// separately bounded by `MAX_ACTIVE_INLINE_IMAGES` and `MAX_IMAGE_BYTES`).
const HARD_INPUT_BYTES: usize = 1_572_864;
/// Byte-per-token safety multiplier applied to `context_window` when upstream reports
/// `last_input_tokens > 0`, so large-window models (e.g. 500k–1M tokens) do not hit
/// the fixed 1.5 MiB floor while well below `handoff_hard_pct`.
const HARD_INPUT_BYTES_PER_TOKEN: usize = 5;
/// Conservative token estimate per inline `input_image` block when `last_input_tokens` is absent.
const ESTIMATED_TOKENS_PER_IMAGE: u64 = 1_200;

/// Computes `(non_image_json_bytes, inline_image_count)` across `cp.input`, excluding `input_image`
/// `image_url` base64 payloads so a newly read screenshot (up to 10 MiB raw / 20 MiB batch) is never
/// wiped by `maybe_handoff` before the model sees it.
fn non_image_input_footprint(input: &[serde_json::Value]) -> (usize, usize) {
    if input.is_empty() {
        return (2, 0);
    }
    let mut bytes = 2usize; // `[` and `]`
    let mut images = 0usize;
    for (idx, item) in input.iter().enumerate() {
        if idx > 0 {
            bytes = bytes.saturating_add(1);
        }
        if crate::transport::is_image_tool_output(item) {
            let mut item_bytes = 40usize;
            if let Some(cid) = item.get("call_id") {
                item_bytes = item_bytes.saturating_add(crate::budget::json_byte_len(cid));
            }
            if let Some(parts) = item.get("output").and_then(serde_json::Value::as_array) {
                for part in parts {
                    if part.get("type").and_then(serde_json::Value::as_str) == Some("input_image") {
                        images = images.saturating_add(1);
                    } else {
                        item_bytes = item_bytes.saturating_add(crate::budget::json_byte_len(part));
                    }
                }
            }
            bytes = bytes.saturating_add(item_bytes);
        } else {
            bytes = bytes.saturating_add(crate::budget::json_byte_len(item));
        }
    }
    (bytes, images)
}

pub(super) fn rot_pct(cp: &Checkpoint) -> u64 {
    if cp.epoch_tool_output_bytes == 0 {
        return 0;
    }
    let rot = cp.stale_read_bytes;
    rot.saturating_mul(100) / cp.epoch_tool_output_bytes
}

pub(super) fn invalidate_path(cp: &mut Checkpoint, path: &str) {
    if let Some(reads) = cp.epoch_reads.remove(path) {
        for (seq, bytes) in reads {
            if cp.stale_read_seqs.insert(seq) {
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
    let (non_image_bytes, image_count) = non_image_input_footprint(&cp.input);
    let tokens = effective_input_tokens(cp, non_image_bytes, image_count);
    let hard = (window.saturating_mul(config.handoff_hard_pct) / 100) as u64;
    let hard_input_bytes = if cp.last_input_tokens == 0 {
        HARD_INPUT_BYTES
    } else {
        window
            .saturating_mul(HARD_INPUT_BYTES_PER_TOKEN)
            .max(HARD_INPUT_BYTES)
    };
    if tokens >= hard || non_image_bytes >= hard_input_bytes {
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
        let rot_bytes = cp.stale_read_bytes;
        let ratio_hit = rot_bytes.saturating_mul(100)
            >= (config.rot_gc_pct as u64).saturating_mul(cp.epoch_tool_output_bytes);
        if ratio_hit {
            return Some(HandoffTrigger::ContextRotGc);
        }
    }
    None
}

fn effective_input_tokens(cp: &Checkpoint, non_image_bytes: usize, image_count: usize) -> u64 {
    if cp.last_input_tokens > 0 {
        return cp.last_input_tokens;
    }
    ((non_image_bytes as u64) / 3)
        .saturating_add((image_count as u64).saturating_mul(ESTIMATED_TOKENS_PER_IMAGE))
}

pub(super) fn verification_exec_label(journal: &Journal, run: usize, operation: &str) -> Option<String> {
    let intent = journal.events.iter().rev().find(|e| {
        e.run == run && e.kind == "exec_intent" && e.data["operation"].as_str() == Some(operation)
    })?;
    let (family, raw_label) = if let Some(cmd) = intent.data["command"].as_str() {
        (output::detect_tool_from_command(cmd), cmd.trim().to_owned())
    } else if let Some(argv) = intent.data["argv"].as_array() {
        let args: Vec<String> = argv.iter().filter_map(serde_json::Value::as_str).map(str::to_owned).collect();
        (output::detect_tool_from_argv(&args), args.join(" "))
    } else {
        (output::ToolFamily::Generic, String::new())
    };
    let matched = matches!(
        family,
        output::ToolFamily::Cargo | output::ToolFamily::Pytest | output::ToolFamily::NodeJs
    ) || raw_label.to_ascii_lowercase().contains("go test")
        || raw_label.to_ascii_lowercase().contains("unittest")
        || raw_label.to_ascii_lowercase().contains("ctest")
        || raw_label.to_ascii_lowercase().contains("make test");
    if !matched {
        return None;
    }
    let single_line = raw_label.split_whitespace().collect::<Vec<_>>().join(" ");
    let compact = if single_line.len() > 80 {
        format!("{}...", crate::budget::truncate_utf8_bytes(&single_line, 77).0)
    } else if single_line.is_empty() {
        "verification".to_owned()
    } else {
        single_line
    };
    Some(compact)
}

fn is_verification_exec(journal: &Journal, run: usize, operation: &str) -> bool {
    verification_exec_label(journal, run, operation).is_some()
}

fn green_since_last_request(journal: &Journal, run: usize) -> bool {
    for event in journal.events.iter().rev() {
        if event.run != run {
            continue;
        }
        if event.kind == "model_request" {
            return false;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{Options, Session};
    use serde_json::json;

    fn cfg_with_window(context_window: usize) -> GatewayConfig {
        GatewayConfig {
            base_url: "http://127.0.0.1:1/v1".to_owned(),
            api_key: "fixture".to_owned(),
            model: "fixture".to_owned(),
            reasoning_effort: None,
            max_turns: 5,
            timeout_secs: 1,
            context_window,
            handoff_soft_pct: 65,
            handoff_hard_pct: 82,
            max_handoffs_per_run: 12,
            rot_gc_pct: 40,
            vision: true,
        }
    }

    #[test]
    fn large_window_with_reported_tokens_ignores_fixed_1_5mib_byte_cap() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::open(root.path(), "work", Options::default()).unwrap();
        let cfg = cfg_with_window(500_000);
        let two_mib = "A".repeat(2 * 1024 * 1024);

        let mut cp = Checkpoint {
            run: 1,
            round: 4,
            last_input_tokens: 120_000, // 24% of 500k context window
            input: vec![
                json!({"role": "user", "content": "Inspect multi-file codebase"}),
                json!({"role": "user", "content": two_mib}),
            ],
            ..Checkpoint::default()
        };
        assert_eq!(
            should_handoff(&cfg, &cp, &session.journal),
            None,
            "500k window at 120k reported tokens and 2 MiB non-image bytes must not trigger HardBudget early"
        );

        // When upstream omits token usage (last_input_tokens == 0), fixed 1.5 MiB fallback still triggers.
        cp.last_input_tokens = 0;
        assert_eq!(
            should_handoff(&cfg, &cp, &session.journal),
            Some(HandoffTrigger::HardBudget)
        );

        // Even with reported tokens, crossing the scaled window byte ceiling still triggers HardBudget.
        cp.last_input_tokens = 120_000;
        cp.input[1]["content"] = json!("A".repeat(500_000 * HARD_INPUT_BYTES_PER_TOKEN));
        assert_eq!(
            should_handoff(&cfg, &cp, &session.journal),
            Some(HandoffTrigger::HardBudget)
        );
    }
}
