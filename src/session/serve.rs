use super::branch::branch_session_with_held_lock;
use super::events_out::{EventSink, JsonlObserver};
use super::handoff;
use super::rollback;
use super::{inspect, Commands, Options, Session};
use crate::transport::{GatewayConfig, ResponsesClient};
use serde::Deserialize;
use serde_json::json;
use std::io::{self, BufRead};
use std::path::Path;
use std::sync::mpsc;
use std::time::Instant;

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum ServeCommand {
    Prompt { text: String },
    Steer { text: String },
    Resume,
    Handoff { note: Option<String> },
    Rollback { to_event: usize },
    Branch {
        from_event: usize,
        name: String,
        #[serde(default)]
        lesson: Option<String>,
        #[serde(default)]
        no_restore: bool,
    },
    Inspect { result_ref: String },
    Quit,
}

enum LoopSignal {
    Prompt,
    Correction,
    Resume,
    Handoff(Option<String>),
    Rollback(usize),
    Branch {
        from_event: usize,
        name: String,
        lesson: Option<String>,
        restore: bool,
    },
    Exit,
}

/// Runs a headless stdio JSONL server: reads single-line JSON commands from stdin and
/// emits `sh.event.v1` JSONL events (including streaming deltas) to stdout.
pub fn serve_stdio(
    root: &Path,
    name: &str,
    commands: Commands,
    cfg: &GatewayConfig,
) -> Result<(), String> {
    let mut session = Session::open(root, name, Options { commands })?;
    let client = ResponsesClient::new(cfg.clone());
    let sink = EventSink::stdout();
    let mut observer = JsonlObserver::with_streaming(sink.clone(), None);
    let cwd_display = session.ctx.root().to_string_lossy().into_owned();
    observer.emit_session_ready(
        name,
        &cwd_display,
        &cfg.model,
        cfg.context_window,
        cfg.max_turns,
        cfg.rot_gc_pct,
    );

    let (sender, input) = mpsc::channel();
    let inbox = session.input_inbox();
    let inspect_root = root.to_path_buf();
    let inspect_name = name.to_owned();
    let reader_sink = sink.clone();

    std::thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else {
                let _ = sender.send(Ok(LoopSignal::Exit));
                break;
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let cmd: ServeCommand = match serde_json::from_str(trimmed) {
                Ok(cmd) => cmd,
                Err(err) => {
                    let obs = JsonlObserver::new(reader_sink.clone(), None);
                    obs.emit_timeline_action(
                        "parse",
                        "error",
                        json!({"error": format!("Invalid command JSON: {err}")}),
                    );
                    continue;
                }
            };
            let signal = match cmd {
                ServeCommand::Quit => {
                    let _ = sender.send(Ok(LoopSignal::Exit));
                    break;
                }
                ServeCommand::Inspect { result_ref } => {
                    let obs = JsonlObserver::new(reader_sink.clone(), None);
                    let res = inspect(&inspect_root, &inspect_name, Some(&result_ref), None);
                    obs.emit_inspect_result(&result_ref, res);
                    continue;
                }
                ServeCommand::Prompt { text } => {
                    if text.trim().is_empty() {
                        continue;
                    }
                    if let Err(err) = inbox.accept(text, false) {
                        let _ = sender.send(Err(err));
                        break;
                    }
                    LoopSignal::Prompt
                }
                ServeCommand::Steer { text } => {
                    if text.trim().is_empty() {
                        continue;
                    }
                    if let Err(err) = inbox.accept(text, true) {
                        let _ = sender.send(Err(err));
                        break;
                    }
                    LoopSignal::Correction
                }
                ServeCommand::Resume => LoopSignal::Resume,
                ServeCommand::Handoff { note } => LoopSignal::Handoff(note),
                ServeCommand::Rollback { to_event } => LoopSignal::Rollback(to_event),
                ServeCommand::Branch {
                    from_event,
                    name,
                    lesson,
                    no_restore,
                } => LoopSignal::Branch {
                    from_event,
                    name,
                    lesson,
                    restore: !no_restore,
                },
            };
            if sender.send(Ok(signal)).is_err() {
                break;
            }
        }
    });

    if session.is_pending()? && (!session.is_loop_paused()? || session.has_inbox_steering()?) {
        run_observed_turn(&mut session, &client, name, cfg, None, &mut observer);
    }

    loop {
        if let Some(id) = session.next_inbox_prompt()? {
            run_observed_turn(&mut session, &client, name, cfg, Some(id), &mut observer);
            continue;
        }
        let Ok(signal) = input.recv() else { break };
        match signal? {
            LoopSignal::Exit => break,
            LoopSignal::Resume => {
                run_observed_turn(&mut session, &client, name, cfg, None, &mut observer);
            }
            LoopSignal::Correction if session.has_inbox_steering()? => {
                run_observed_turn(&mut session, &client, name, cfg, None, &mut observer);
            }
            LoopSignal::Prompt | LoopSignal::Correction => {}
            LoopSignal::Handoff(note) => match handoff::perform_manual(&mut session, note.as_deref()) {
                Ok(info) => {
                    observer.emit_timeline_action(
                        "handoff",
                        "ok",
                        serde_json::to_value(&info).unwrap_or_else(|_| json!({})),
                    );
                }
                Err(err) => {
                    observer.emit_timeline_action("handoff", "error", json!({"error": err}));
                }
            },
            LoopSignal::Rollback(to_event) => {
                let run = session.checkpoint().map(|cp| cp.run.max(1)).unwrap_or(1);
                let op = format!("{run}.0.rb{to_event}");
                match rollback::run(
                    &session.ctx,
                    &mut session.journal,
                    run,
                    &op,
                    &json!({"to_event": to_event}),
                ) {
                    Ok(res) => {
                        let status = if res["status"] == "ok" { "ok" } else { "error" };
                        observer.emit_timeline_action("rollback", status, res);
                    }
                    Err(err) => {
                        observer.emit_timeline_action("rollback", "error", json!({"error": err}));
                    }
                }
            }
            LoopSignal::Branch {
                from_event,
                name: branch_name,
                lesson,
                restore,
            } => {
                match branch_session_with_held_lock(root, name, &branch_name, from_event, lesson.as_deref(), restore) {
                    Ok(info) => {
                        observer.emit_timeline_action(
                            "branch",
                            "ok",
                            serde_json::to_value(&info).unwrap_or_else(|_| json!({})),
                        );
                    }
                    Err(err) => {
                        observer.emit_timeline_action("branch", "error", json!({"error": err}));
                    }
                }
            }
        }
    }
    Ok(())
}

fn run_observed_turn(
    session: &mut Session,
    client: &ResponsesClient,
    name: &str,
    cfg: &GatewayConfig,
    prompt_id: Option<usize>,
    observer: &mut JsonlObserver,
) {
    let started = Instant::now();
    observer.emit_run_start(name, &cfg.model, cfg.context_window);
    let res = match prompt_id {
        Some(id) => session.run_inbox_prompt(client, id, observer),
        None => session.run_observed(client, None, observer, &mut || None),
    };
    let wall_ms = started.elapsed().as_millis();
    match res {
        Ok(_) => observer.emit_run_end("ok", None, wall_ms),
        Err(err) => observer.emit_run_end("error", Some(&err), wall_ms),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stdio_serve_commands() {
        let p: ServeCommand = serde_json::from_str(r#"{"cmd":"prompt","text":"hello"}"#).unwrap();
        assert!(matches!(p, ServeCommand::Prompt { ref text } if text == "hello"));
        let s: ServeCommand = serde_json::from_str(r#"{"cmd":"steer","text":"adjust"}"#).unwrap();
        assert!(matches!(s, ServeCommand::Steer { ref text } if text == "adjust"));
        let i: ServeCommand = serde_json::from_str(r#"{"cmd":"inspect","result_ref":"r9"}"#).unwrap();
        assert!(matches!(i, ServeCommand::Inspect { ref result_ref } if result_ref == "r9"));
        let r: ServeCommand = serde_json::from_str(r#"{"cmd":"rollback","to_event":18}"#).unwrap();
        assert!(matches!(r, ServeCommand::Rollback { to_event: 18 }));
        let b: ServeCommand =
            serde_json::from_str(r#"{"cmd":"branch","from_event":18,"name":"exp-1"}"#).unwrap();
        assert!(matches!(b, ServeCommand::Branch { from_event: 18, ref name, no_restore: false, .. } if name == "exp-1"));
        let q: ServeCommand = serde_json::from_str(r#"{"cmd":"quit"}"#).unwrap();
        assert!(matches!(q, ServeCommand::Quit));
    }
}
