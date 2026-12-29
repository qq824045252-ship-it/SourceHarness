use super::super::journal::Journal;
use super::seed::SemanticNote;
use serde::{Deserialize, Serialize};

/// Maximum rendered UTF-8 bytes for active ledger entries (excluding section headers).
pub(super) const MAX_LEDGER_BYTES: usize = 32 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum LedgerKind {
    Decision,
    DeadEnd,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct LedgerEntry {
    pub id: String,
    pub kind: LedgerKind,
    pub text: String,
    pub epoch: usize,
}

fn default_next_ledger_id() -> usize {
    1
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Ledger {
    #[serde(default = "default_next_ledger_id")]
    pub next_decision_id: usize,
    #[serde(default = "default_next_ledger_id")]
    pub next_dead_end_id: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<LedgerEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored_supersedes: Vec<String>,
}

impl Default for Ledger {
    fn default() -> Self {
        Self {
            next_decision_id: 1,
            next_dead_end_id: 1,
            entries: Vec::new(),
            ignored_supersedes: Vec::new(),
        }
    }
}

pub(super) fn ledger_summary_tag(ledger: &Ledger) -> Option<String> {
    let d = ledger.entries.iter().filter(|e| e.kind == LedgerKind::Decision).count();
    let x = ledger.entries.iter().filter(|e| e.kind == LedgerKind::DeadEnd).count();
    (d > 0 || x > 0).then(|| format!("D{d}/X{x}"))
}

fn ledger_kind_rank(kind: &LedgerKind) -> u8 {
    match kind {
        LedgerKind::Decision => 0,
        LedgerKind::DeadEnd => 1,
    }
}

fn ledger_entry_seq(id: &str) -> usize {
    id.get(1..).and_then(|num| num.parse::<usize>().ok()).unwrap_or(usize::MAX)
}

pub(super) fn ledger_entry_line(entry: &LedgerEntry) -> String {
    format!("- [{}] {}\n", entry.id, entry.text.trim())
}

pub(super) fn rendered_ledger_bytes(entries: &[LedgerEntry]) -> usize {
    entries.iter().map(|entry| ledger_entry_line(entry).len()).sum()
}

pub(super) fn evict_oldest_ledger_entry(entries: &mut Vec<LedgerEntry>) {
    if let Some((idx, _)) = entries
        .iter()
        .enumerate()
        .min_by_key(|(_, entry)| (entry.epoch, ledger_entry_seq(&entry.id), ledger_kind_rank(&entry.kind)))
    {
        entries.remove(idx);
    }
}

pub(super) fn sort_ledger_entries(entries: &mut [LedgerEntry]) {
    entries.sort_by_key(|entry| (ledger_kind_rank(&entry.kind), ledger_entry_seq(&entry.id)));
}

pub(super) fn previous_ledger(journal: &Journal, run: usize) -> Ledger {
    let Some(event) = journal.events.iter().rev().find(|e| e.run == run && e.kind == "handoff") else {
        return Ledger::default();
    };
    let Ok(packet_val) = journal.load_json(&event.data["packet"]) else {
        return Ledger::default();
    };
    let mut ledger: Ledger = serde_json::from_value(packet_val["ledger"].clone()).unwrap_or_default();
    if ledger.next_decision_id == 0 {
        ledger.next_decision_id = 1;
    }
    if ledger.next_dead_end_id == 0 {
        ledger.next_dead_end_id = 1;
    }
    ledger.ignored_supersedes.clear();
    ledger
}

/// The note turn often echoes an id it saw in the seed ("D3: ..."). The kernel
/// owns the ids, so drop a leading label before assigning a fresh one.
fn strip_ledger_label(text: &str, marker: char) -> &str {
    let trimmed = text.trim();
    let (body, bracketed) = match trimmed.strip_prefix('[') {
        Some(rest) => (rest, true),
        None => (trimmed, false),
    };
    match body.chars().next() {
        Some(c) if c.eq_ignore_ascii_case(&marker) => {}
        _ => return trimmed,
    }
    let rest = &body[marker.len_utf8()..];
    let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    if digits == 0 {
        return trimmed;
    }
    let mut tail = &rest[digits..];
    if bracketed {
        let Some(after) = tail.strip_prefix(']') else { return trimmed; };
        tail = after;
    }
    let tail = tail.trim_start();
    if bracketed {
        return tail;
    }
    if let Some(after) = tail.strip_prefix(':').or_else(|| tail.strip_prefix('.')) {
        return after.trim_start();
    }
    trimmed
}

pub(super) fn merge_ledger(mut ledger: Ledger, semantics: Option<&SemanticNote>, epoch: usize) -> Ledger {
    ledger.ignored_supersedes.clear();
    if let Some(note) = semantics {
        // 1. Apply supersedes first so retired entries free budget before eviction.
        for raw in &note.supersedes {
            let target = raw.trim().to_ascii_uppercase();
            if target.is_empty() {
                continue;
            }
            if let Some(pos) = ledger.entries.iter().position(|e| e.id.eq_ignore_ascii_case(&target)) {
                ledger.entries.remove(pos);
            } else if !ledger.ignored_supersedes.contains(&target) {
                ledger.ignored_supersedes.push(target);
            }
        }
        // 2. Append new decisions and dead ends with kernel-assigned D*/X* IDs.
        for raw in &note.decisions {
            let text = strip_ledger_label(raw, 'D');
            if text.is_empty() || ledger.entries.iter().any(|e| e.kind == LedgerKind::Decision && e.text == text) {
                continue;
            }
            let id = format!("D{}", ledger.next_decision_id);
            ledger.next_decision_id += 1;
            ledger.entries.push(LedgerEntry { id, kind: LedgerKind::Decision, text: text.to_owned(), epoch });
        }
        for raw in &note.dead_ends {
            let text = strip_ledger_label(raw, 'X');
            if text.is_empty() || ledger.entries.iter().any(|e| e.kind == LedgerKind::DeadEnd && e.text == text) {
                continue;
            }
            let id = format!("X{}", ledger.next_dead_end_id);
            ledger.next_dead_end_id += 1;
            ledger.entries.push(LedgerEntry { id, kind: LedgerKind::DeadEnd, text: text.to_owned(), epoch });
        }
    }
    // 3. Enforce rendered UTF-8 byte ceiling (excluding section headers) by evicting smallest/oldest IDs.
    while rendered_ledger_bytes(&ledger.entries) > MAX_LEDGER_BYTES && !ledger.entries.is_empty() {
        evict_oldest_ledger_entry(&mut ledger.entries);
    }
    sort_ledger_entries(&mut ledger.entries);
    ledger
}
