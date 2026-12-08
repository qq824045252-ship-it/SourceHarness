use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::mpsc;

use source_harness::config::{init_config_dir, init_global_config, load_gateway_config_with_profile};
use source_harness::session::{
    self, Commands, EventSink, ExportFormat, JsonlObserver, MetaPatch, Options, OrchestratePlan,
    PruneOptions, Session, SessionSummary,
};
use source_harness::transport::{GatewayConfig, ResponsesClient, RunObserver, ToolCallTrace, TurnMetrics};

fn main() {
    if let Err(err) = run_cli() {
        eprintln!("Error: {err}");
        process::exit(1);
    }
}

fn parse_new_flag(args: &[String]) -> Option<Option<String>> {
    let pos = args.iter().position(|a| a == "--new")?;
    let next = args.get(pos + 1).filter(|a| !a.starts_with('-')).cloned();
    Some(next)
}

fn open_session(args: &[String]) -> Result<(PathBuf, String, Session), String> {
    let root = PathBuf::from(parse_flag(args, "--root")?.unwrap_or_else(|| ".".to_owned()));
    let explicit = parse_flag(args, "--session")?;
    let create_new = parse_new_flag(args);
    let name = session::resolve_session_target(
        &root,
        explicit.as_deref(),
        create_new.as_ref().map(|o| o.as_deref()),
        false,
    )?;
    let commands = match parse_flag(args, "--checks")? {
        Some(path) => Commands::from_compact_file(Path::new(&path), &root)?,
        None => Commands::default(),
    };
    let session = Session::open(&root, &name, Options { commands })?;
    let _ = session::write_last_session(&root, &name);
    Ok((root, name, session))
}

fn run_cli() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        print_usage();
        return Ok(());
    };
    match cmd {
        "agent" => {
            let (root, name, mut session) = open_session(&args[1..])?;
            let cfg = load_cli_gateway_config(&root, &args[1..])?;
            let prompt = parse_flag(&args[1..], "--prompt")?;
            let resume = args[1..].iter().any(|a| a == "--resume");
            let cont = args[1..].iter().any(|a| a == "--continue");
            let sink = parse_events_sink(&args[1..])?;
            if (resume && (cont || prompt.is_some())) || (!resume && !cont && prompt.is_none()) {
                return Err("Supply --prompt, --resume, or --continue with an optional --prompt correction.".to_owned());
            }
            let client = ResponsesClient::new(cfg.clone());
            let started = std::time::Instant::now();
            let res = if let Some(sink) = sink {
                let mut obs = JsonlObserver::new(sink, None);
                obs.emit_run_start(&name, &cfg.model, cfg.context_window);
                let r = if cont {
                    session.continue_pending_observed(&client, prompt.as_deref(), &mut obs)
                } else {
                    session.run_observed(&client, prompt.as_deref(), &mut obs, &mut || None)
                };
                match &r {
                    Ok(_) => obs.emit_run_end("ok", None, started.elapsed().as_millis()),
                    Err(e) => obs.emit_run_end("error", Some(e), started.elapsed().as_millis()),
                }
                r
            } else if cont {
                session.continue_pending(&client, prompt.as_deref())
            } else {
                session.run(&client, prompt.as_deref())
            };
            let out = res?;
            println!("{out}");
            Ok(())
        }
        "chat" => {
            let (root, _, session) = open_session(&args[1..])?;
            let cfg = load_cli_gateway_config(&root, &args[1..])?;
            run_session_chat(session, ResponsesClient::new(cfg))
        }
        "serve" => {
            if !args[1..].iter().any(|a| a == "--stdio") {
                return Err("Use `source_harness serve --stdio --root <dir> [--session <name> | --new [<prefix>]] ...` for headless JSONL piping, or launch `source_harness-tui` directly.".to_owned());
            }
            let root = PathBuf::from(parse_flag(&args[1..], "--root")?.unwrap_or_else(|| ".".to_owned()));
            let explicit = parse_flag(&args[1..], "--session")?;
            let create_new = parse_new_flag(&args[1..]);
            let name = session::resolve_session_target(
                &root,
                explicit.as_deref(),
                create_new.as_ref().map(|o| o.as_deref()),
                false,
            )?;
            let commands = match parse_flag(&args[1..], "--checks")? {
                Some(path) => Commands::from_compact_file(Path::new(&path), &root)?,
                None => Commands::default(),
            };
            let cfg = load_cli_gateway_config(&root, &args[1..])?;
            session::serve_stdio(&root, &name, commands, &cfg)
        }
        "session" => run_session_subcommand(&args[1..]),
        "history" => {
            let root = PathBuf::from(parse_flag(&args[1..], "--root")?.unwrap_or_else(|| ".".to_owned()));
            let explicit = parse_flag(&args[1..], "--session")?;
            let name = session::resolve_session_target(&root, explicit.as_deref(), None, true)?;
            if args[1..].iter().any(|a| a == "--timeline") {
                let epochs = session::project_timeline_on_disk(&root, &name)?;
                println!("{}", serde_json::to_string_pretty(&epochs).map_err(|e| e.to_string())?);
                return Ok(());
            }
            let reference = parse_flag(&args[1..], "--ref")?;
            let event = parse_flag(&args[1..], "--event")?.map(|r| r.parse()).transpose().map_err(|_| "Invalid --event number".to_owned())?;
            print!("{}", session::inspect(&root, &name, reference.as_deref(), event)?);
            Ok(())
        }
        "fork" => {
            let root = PathBuf::from(parse_flag(&args[1..], "--root")?.unwrap_or_else(|| ".".to_owned()));
            let explicit = parse_flag(&args[1..], "--session")?;
            let name = session::resolve_session_target(&root, explicit.as_deref(), None, true)?;
            let manifest = parse_flag(&args[1..], "--revision")?.ok_or("Missing --revision <workspace_revision>")?;
            let dest = parse_flag(&args[1..], "--to")?.ok_or("Missing --to <new-directory>")?;
            session::fork_snapshot(&root, &name, &manifest, &PathBuf::from(&dest))?;
            println!("Restored snapshot {manifest} to {dest}");
            Ok(())
        }
        "branch" => {
            let root = PathBuf::from(parse_flag(&args[1..], "--root")?.unwrap_or_else(|| ".".to_owned()));
            let explicit_from = parse_flag(&args[1..], "--from")?;
            let from = session::resolve_session_target(&root, explicit_from.as_deref(), None, true)?;
            let to = parse_flag(&args[1..], "--to")?.ok_or("Missing --to <new-session>")?;
            let event: usize = parse_flag(&args[1..], "--event")?
                .ok_or("Missing --event <seq>")?
                .parse()
                .map_err(|_| "Invalid --event number".to_owned())?;
            let lesson = parse_flag(&args[1..], "--lesson")?;
            let restore = !args[1..].iter().any(|a| a == "--no-restore");
            let info = session::branch_session(&root, &from, &to, event, lesson.as_deref(), restore)?;
            println!("{}", serde_json::to_string_pretty(&info).map_err(|e| e.to_string())?);
            Ok(())
        }
        "handoff" => {
            let root = PathBuf::from(parse_flag(&args[1..], "--root")?.unwrap_or_else(|| ".".to_owned()));
            let explicit = parse_flag(&args[1..], "--session")?;
            let name = session::resolve_session_target(&root, explicit.as_deref(), None, true)?;
            let note = parse_flag(&args[1..], "--note")?;
            let info = session::handoff_session(&root, &name, note.as_deref())?;
            println!("{}", serde_json::to_string_pretty(&info).map_err(|e| e.to_string())?);
            Ok(())
        }
        "orchestrate" => {
            let root = PathBuf::from(parse_flag(&args[1..], "--root")?.unwrap_or_else(|| ".".to_owned()));
            let plan_arg = parse_flag(&args[1..], "--plan")?.ok_or("Missing --plan <file | ->")?;
            let raw_plan = if plan_arg == "-" {
                let mut buf = String::new();
                io::Read::read_to_string(&mut io::stdin(), &mut buf).map_err(|e| e.to_string())?;
                buf
            } else {
                std::fs::read_to_string(&plan_arg).map_err(|e| format!("Failed to read plan `{plan_arg}`: {e}"))?
            };
            let plan = OrchestratePlan::from_json_str(&raw_plan)?;
            let commands = match parse_flag(&args[1..], "--checks")? {
                Some(path) => Commands::from_compact_file(Path::new(&path), &root)?,
                None => Commands::default(),
            };
            let main_sess = parse_flag(&args[1..], "--session")?;
            let cfg = load_cli_gateway_config(&root, &args[1..])?;
            let sink = parse_events_sink(&args[1..])?;
            let report = session::orchestrate(&root, &plan, &commands, main_sess.as_deref(), &cfg, sink)?;
            println!("{}", serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?);
            if report.status != "ok" {
                return Err(format!("Orchestrate finished with status `{}`.", report.status));
            }
            Ok(())
        }
        "worker" => match args.get(1).map(String::as_str) {
            Some("spawn") => {
                let root = PathBuf::from(parse_flag(&args[2..], "--root")?.unwrap_or_else(|| ".".to_owned()));
                let name = parse_flag(&args[2..], "--name")?.ok_or("Missing --name <worker>")?;
                let dest = parse_flag(&args[2..], "--to")?.ok_or("Missing --to <worker-dir>")?;
                let info = session::spawn_worker(&root, &name, &PathBuf::from(&dest))?;
                println!("{}", serde_json::to_string_pretty(&info).map_err(|e| e.to_string())?);
                Ok(())
            }
            Some("merge") => {
                let root = PathBuf::from(parse_flag(&args[2..], "--root")?.unwrap_or_else(|| ".".to_owned()));
                let from = parse_flag(&args[2..], "--from")?.ok_or("Missing --from <worker-dir>")?;
                let main_sess = parse_flag(&args[2..], "--session")?;
                let commands = match parse_flag(&args[2..], "--checks")? {
                    Some(path) => Commands::from_compact_file(Path::new(&path), &root)?,
                    None => Commands::default(),
                };
                let report = session::merge_worker(&root, &PathBuf::from(&from), &commands, main_sess.as_deref())?;
                println!("{}", serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?);
                if report.status != "ok" {
                    return Err(format!("Merge rejected ({}): {:?}", report.status, report.code));
                }
                Ok(())
            }
            Some("rebase") => {
                let root = PathBuf::from(parse_flag(&args[2..], "--root")?.unwrap_or_else(|| ".".to_owned()));
                let worker = match parse_flag(&args[2..], "--worker")? {
                    Some(w) => w,
                    None => parse_flag(&args[2..], "--from")?.ok_or("Missing --worker <worker-dir>")?,
                };
                let report = session::rebase_worker(&root, &PathBuf::from(&worker))?;
                println!("{}", serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?);
                if report.status != "ok" {
                    return Err(format!("Rebase rejected ({}): {:?}", report.status, report.code));
                }
                Ok(())
            }
            _ => Err("Use `source_harness worker spawn ...`, `source_harness worker rebase ...`, or `source_harness worker merge ...`.".to_owned()),
        },
        "init" => {
            let report = match parse_flag(&args[1..], "--root")? {
                Some(root) => init_config_dir(&PathBuf::from(root).join(".sourceharness"))?,
                None => init_global_config()?,
            };
            println!("{}", serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?);
            Ok(())
        }
        "-h" | "--help" | "help" => {
            print_usage();
            Ok(())
        }
        other => Err(format!("Unknown subcommand: {other}")),
    }
}

fn parse_events_sink(args: &[String]) -> Result<Option<EventSink>, String> {
    let mode = parse_flag(args, "--events")?;
    let log_path = parse_flag(args, "--event-log")?;
    match (mode.as_deref(), log_path.as_deref()) {
        (None, None) => Ok(None),
        (Some("jsonl"), None) => Ok(Some(EventSink::stderr())),
        (Some("jsonl") | None, Some(path)) => Ok(Some(EventSink::file(Path::new(path))?)),
        (Some(other), _) => Err(format!("Unsupported --events format `{other}`. Use `jsonl`.")),
    }
}

fn parse_flag(args: &[String], flag: &str) -> Result<Option<String>, String> {
    args.iter()
        .position(|a| a == flag)
        .map(|i| args.get(i + 1).cloned().ok_or_else(|| format!("Missing value for {flag}")))
        .transpose()
}

fn load_cli_gateway_config(root: &Path, args: &[String]) -> Result<GatewayConfig, String> {
    let profile = parse_flag(args, "--profile")?;
    let cfg = load_gateway_config_with_profile(root, profile.as_deref())?;
    apply_gateway_flags(cfg, args)
}

fn apply_gateway_flags(mut cfg: GatewayConfig, args: &[String]) -> Result<GatewayConfig, String> {
    if let Some(base_url) = parse_flag(args, "--base-url")? {
        cfg.base_url = base_url;
    }
    if let Some(model) = parse_flag(args, "--model")? {
        cfg.model = model;
    }
    if let Some(effort) = parse_flag(args, "--effort")? {
        cfg.reasoning_effort = Some(effort);
    }
    if let Some(raw) = parse_flag(args, "--max-turns")? {
        cfg.max_turns = raw.parse().map_err(|_| format!("Invalid --max-turns `{raw}`"))?;
    }
    if let Some(raw) = parse_flag(args, "--timeout-secs")? {
        let parsed: u64 = raw.parse().map_err(|_| format!("Invalid --timeout-secs `{raw}`"))?;
        if parsed == 0 {
            return Err("--timeout-secs must be >= 1".to_owned());
        }
        cfg.timeout_secs = parsed;
    }
    if let Some(raw) = parse_flag(args, "--context-window")? {
        cfg.context_window = raw.parse().map_err(|_| format!("Invalid --context-window `{raw}`"))?;
    }
    if let Some(raw) = parse_flag(args, "--max-handoffs")? {
        cfg.max_handoffs_per_run = raw.parse().map_err(|_| format!("Invalid --max-handoffs `{raw}`"))?;
    }
    if let Some(raw) = parse_flag(args, "--rot-gc-pct")? {
        let parsed: usize = raw.parse().map_err(|_| format!("Invalid --rot-gc-pct `{raw}`"))?;
        if parsed > 100 {
            return Err("--rot-gc-pct must be in 0..=100".to_owned());
        }
        cfg.rot_gc_pct = parsed;
    }
    Ok(cfg)
}

fn run_session_chat(mut session: Session, client: ResponsesClient) -> Result<(), String> {
    let (sender, input) = mpsc::channel();
    let inbox = session.input_inbox();
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else {
                let _ = sender.send(Err("Failed reading stdin".to_owned()));
                break;
            };
            let text = line.trim();
            let signal = match text {
                "" => continue,
                ":quit" | ":exit" => {
                    let _ = sender.send(Ok(ChatSignal::Exit));
                    break;
                }
                ":resume" => ChatSignal::Resume,
                ":steer" => {
                    eprintln!("Supply the instruction after :steer.");
                    continue;
                }
                _ => {
                    let correction = steer_text(text);
                    if let Err(err) = inbox.accept(correction.unwrap_or(text).to_owned(), correction.is_some()) {
                        let _ = sender.send(Err(err));
                        break;
                    }
                    eprintln!("{}", if correction.is_some() { "Correction received." } else { "Message received." });
                    if correction.is_some() { ChatSignal::Correction } else { ChatSignal::Prompt }
                }
            };
            if sender.send(Ok(signal)).is_err() {
                break;
            }
        }
    });
    eprintln!("Use :steer <instruction> to redirect an active run, :resume to resume, or :quit to exit.");
    if session.is_pending()? && (!session.is_loop_paused()? || session.has_inbox_steering()?) {
        run_chat_turn(&mut session, &client, None);
    }
    loop {
        if let Some(id) = session.next_inbox_prompt()? {
            run_chat_turn(&mut session, &client, Some(id));
            continue;
        }
        let Ok(signal) = input.recv() else { break };
        match signal? {
            ChatSignal::Exit => break,
            ChatSignal::Resume => run_chat_turn(&mut session, &client, None),
            ChatSignal::Correction if session.has_inbox_steering()? => run_chat_turn(&mut session, &client, None),
            ChatSignal::Prompt | ChatSignal::Correction => {}
        }
    }
    Ok(())
}

enum ChatSignal { Prompt, Correction, Resume, Exit }

fn steer_text(text: &str) -> Option<&str> {
    let (cmd, rest) = text.split_once(char::is_whitespace)?;
    let rest = rest.trim();
    (cmd == ":steer" && !rest.is_empty()).then_some(rest)
}

fn run_chat_turn(session: &mut Session, client: &ResponsesClient, prompt: Option<usize>) {
    let mut observer = StreamingTerminalObserver::default();
    let res = match prompt {
        Some(id) => session.run_inbox_prompt(client, id, &mut observer),
        None => session.run_observed(client, None, &mut observer, &mut || None),
    };
    match res {
        Ok(text) if !observer.streamed => println!("{text}"),
        Ok(_) => {}
        Err(err) => {
            if observer.printed {
                println!();
            }
            eprintln!("Error: {err}");
        }
    }
}

#[derive(Default)]
struct StreamingTerminalObserver { printed: bool, streamed: bool }

impl RunObserver for StreamingTerminalObserver {
    fn on_turn_start(&mut self, _turn: usize) { self.printed = false; self.streamed = false; }

    fn on_text_delta(&mut self, delta: &str) {
        print!("{delta}");
        let _ = io::stdout().flush();
        self.printed = true;
        self.streamed = true;
    }

    fn on_tool_call(&mut self, t: &ToolCallTrace) {
        if self.printed { println!(); self.printed = false; }
        eprintln!(
            "[tool] turn={} name={} status={} delivery={} ref={} err={} bytes={} {}ms",
            t.turn, t.name, t.status, t.delivery.as_deref().unwrap_or("-"),
            t.result_ref.as_deref().unwrap_or("-"), t.error_code.as_deref().unwrap_or("-"),
            t.response_bytes, t.duration_ms
        );
    }

    fn on_turn_complete(&mut self, m: &TurnMetrics) {
        if self.printed { println!(); self.printed = false; }
        eprintln!(
            "[turn] turn={} reasoning_items={} tools={:?} tokens(in={}, out={}, reason={}, total={}) {}ms",
            m.turn, m.reasoning_item_count, m.function_calls,
            m.usage.input_tokens, m.usage.output_tokens, m.usage.reasoning_tokens, m.usage.total_tokens, m.latency_ms
        );
    }
}

fn positional_args(args: &[String], value_flags: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if value_flags.contains(&a) {
            i += 2;
            continue;
        }
        if a.starts_with('-') {
            i += 1;
            continue;
        }
        out.push(args[i].clone());
        i += 1;
    }
    out
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_048_576 {
        format!("{:.1}M", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1}K", bytes as f64 / 1024.0)
    } else {
        format!("{bytes}B")
    }
}

fn format_age(updated_ms: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let secs = now.saturating_sub(updated_ms) / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86_400)
    }
}

fn print_session_row(prefix: &str, s: &SessionSummary) {
    let cur = if s.is_current { "*" } else { " " };
    let pin = if s.pinned { "★" } else { " " };
    let arch = if s.archived { " [archived]" } else { "" };
    let model = s.last_model.as_deref().unwrap_or("-");
    println!(
        "{cur}{pin} {prefix}{:<22} {:<11} E{}·R{:<2} {:>6} {:>5}  {}{arch}  ({model})",
        s.name,
        s.status.as_str(),
        s.epoch_count,
        s.run_count,
        format_bytes(s.disk_bytes),
        format_age(s.updated_ms),
        s.display_title,
    );
}

fn run_session_subcommand(args: &[String]) -> Result<(), String> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(
            "Use `source_harness session <list|new|show|switch|rename|title|pin|unpin|archive|unarchive|delete|prune|export> ...`."
                .to_owned(),
        );
    };
    let rest = &args[1..];
    let root = PathBuf::from(parse_flag(rest, "--root")?.unwrap_or_else(|| ".".to_owned()));
    let json_out = rest.iter().any(|a| a == "--json");

    match sub {
        "list" | "ls" => {
            let include_archived = rest.iter().any(|a| a == "--all");
            let tree = rest.iter().any(|a| a == "--tree");
            let sessions = session::list_sessions(&root, include_archived)?;
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&sessions).map_err(|e| e.to_string())?
                );
                return Ok(());
            }
            if sessions.is_empty() {
                println!("No sessions found.");
                return Ok(());
            }
            if tree {
                for row in session::order_session_tree(sessions) {
                    let prefix = if row.depth == 0 {
                        String::new()
                    } else {
                        let indent = "  ".repeat(row.depth.saturating_sub(1));
                        let branch = if row.is_last_sibling { "└─ ⎇ " } else { "├─ ⎇ " };
                        format!("{indent}{branch}")
                    };
                    print_session_row(&prefix, &row.summary);
                }
            } else {
                for s in &sessions {
                    print_session_row("", s);
                }
            }
            Ok(())
        }
        "new" => {
            let name = parse_flag(rest, "--name")?;
            let prefix = parse_flag(rest, "--prefix")?;
            if name.is_some() && prefix.is_some() {
                return Err("Cannot specify both --name and --prefix.".to_owned());
            }
            let title = parse_flag(rest, "--title")?;
            let no_switch = rest.iter().any(|a| a == "--no-switch");
            let summary = session::create_session(
                &root,
                name.as_deref(),
                prefix.as_deref(),
                title.as_deref(),
                !no_switch,
            )?;
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&summary).map_err(|e| e.to_string())?
                );
            } else {
                println!(
                    "Created session `{}`{}",
                    summary.name,
                    if no_switch { "" } else { " (active)" }
                );
            }
            Ok(())
        }
        "show" => {
            let pos = positional_args(rest, &["--root"]);
            let name = session::resolve_session_target(
                &root,
                pos.first().map(String::as_str),
                None,
                true,
            )?;
            let detail = session::show_session(&root, &name)?;
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&detail).map_err(|e| e.to_string())?
                );
                return Ok(());
            }
            let s = &detail.summary;
            println!("Session:  {} ({})", s.name, s.display_title);
            println!(
                "Status:   {}{}{}",
                s.status.as_str(),
                if s.is_current { " [active]" } else { "" },
                if s.pinned { " [pinned]" } else { "" }
            );
            if let Some(reason) = &s.pause_reason {
                println!("Paused:   {reason}");
            }
            if let Some(model) = &s.last_model {
                println!("Model:    {model}");
            }
            println!(
                "Activity: {} runs · {} epochs · {} events · {} ({} blobs / {})",
                s.run_count,
                s.epoch_count,
                s.event_count,
                format_bytes(s.disk_bytes),
                detail.blob_count,
                format_bytes(detail.blob_bytes),
            );
            if let Some(branch) = &s.branch {
                println!(
                    "Parent:   {} @ event #{}",
                    branch.parent_session, branch.fork_event
                );
            }
            if !s.children.is_empty() {
                println!("Branches: {}", s.children.join(", "));
            }
            for ep in &detail.epochs {
                let trig = ep.trigger.as_deref().unwrap_or("initial");
                println!("  E{}: {}T · {}S ({trig})", ep.epoch, ep.turns, ep.steps);
            }
            Ok(())
        }
        "switch" => {
            let pos = positional_args(rest, &["--root"]);
            let name = pos
                .first()
                .ok_or("Usage: source_harness session switch <name> [--root <dir>] [--create]")?;
            let create = rest.iter().any(|a| a == "--create");
            session::validate_session_name(name)?;
            let exists = session::show_session(&root, name).is_ok();
            if !exists {
                if create {
                    session::create_session(&root, Some(name), None, None, true)?;
                } else {
                    return Err(format!(
                        "Session `{name}` does not exist. Pass --create to create it."
                    ));
                }
            } else {
                session::write_last_session(&root, name)?;
            }
            println!("Active session set to `{name}`.");
            Ok(())
        }
        "rename" => {
            let pos = positional_args(rest, &["--root"]);
            let (old, new) = match pos.as_slice() {
                [new_name] => (
                    session::resolve_session_target(&root, None, None, true)?,
                    new_name.clone(),
                ),
                [old_name, new_name] => (old_name.clone(), new_name.clone()),
                _ => {
                    return Err(
                        "Usage: source_harness session rename [<old>] <new> [--root <dir>]"
                            .to_owned(),
                    )
                }
            };
            let summary = session::rename_session(&root, &old, &new)?;
            println!("Renamed session `{old}` -> `{}`.", summary.name);
            Ok(())
        }
        "title" => {
            let pos = positional_args(rest, &["--root"]);
            let (name, title) = match pos.as_slice() {
                [t] => (
                    session::resolve_session_target(&root, None, None, true)?,
                    t.clone(),
                ),
                [n, rest_title @ ..] if !rest_title.is_empty() => {
                    (n.clone(), rest_title.join(" "))
                }
                _ => {
                    return Err(
                        "Usage: source_harness session title [<name>] <title> [--root <dir>]"
                            .to_owned(),
                    )
                }
            };
            let summary = session::update_session_meta(
                &root,
                &name,
                MetaPatch {
                    title: Some(Some(title)),
                    ..Default::default()
                },
            )?;
            println!(
                "Updated title for `{}`: {}",
                summary.name, summary.display_title
            );
            Ok(())
        }
        "pin" | "unpin" | "archive" | "unarchive" => {
            let pos = positional_args(rest, &["--root"]);
            let name = session::resolve_session_target(
                &root,
                pos.first().map(String::as_str),
                None,
                true,
            )?;
            let patch = match sub {
                "pin" => MetaPatch {
                    pinned: Some(true),
                    ..Default::default()
                },
                "unpin" => MetaPatch {
                    pinned: Some(false),
                    ..Default::default()
                },
                "archive" => MetaPatch {
                    archived: Some(true),
                    ..Default::default()
                },
                _ => MetaPatch {
                    archived: Some(false),
                    ..Default::default()
                },
            };
            let summary = session::update_session_meta(&root, &name, patch)?;
            println!("Updated `{}` ({sub}).", summary.name);
            Ok(())
        }
        "delete" | "rm" => {
            let pos = positional_args(rest, &["--root"]);
            let name = pos
                .first()
                .ok_or("Usage: source_harness session delete <name> [--root <dir>] [--force]")?;
            let force = rest.iter().any(|a| a == "--force");
            let report = session::delete_session(&root, name, force)?;
            println!(
                "Deleted session `{}` (freed {}).{}",
                report.deleted,
                format_bytes(report.freed_bytes),
                report
                    .next_session
                    .as_deref()
                    .map(|n| format!(" Active session: `{n}`."))
                    .unwrap_or_default()
            );
            Ok(())
        }
        "prune" => {
            let older_than_days = parse_flag(rest, "--days")?
                .map(|v| v.parse::<u64>().map_err(|_| format!("Invalid --days `{v}`")))
                .transpose()?;
            let keep_recent = parse_flag(rest, "--keep")?
                .map(|v| v.parse::<usize>().map_err(|_| format!("Invalid --keep `{v}`")))
                .transpose()?;
            let opts = PruneOptions {
                older_than_days,
                keep_recent,
                empty_only: rest.iter().any(|a| a == "--empty"),
                archived_only: rest.iter().any(|a| a == "--archived-only"),
                gc_shared_blobs: rest.iter().any(|a| a == "--gc-blobs"),
                dry_run: rest.iter().any(|a| a == "--dry-run"),
            };
            let report = session::prune_sessions(&root, opts)?;
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
                );
            } else {
                let verb = if report.dry_run { "Would prune" } else { "Pruned" };
                println!(
                    "{verb} {} session(s) ({}) and {} shared blob(s) ({}).",
                    report.deleted_sessions.len(),
                    format_bytes(report.freed_session_bytes),
                    report.pruned_shared_blobs,
                    format_bytes(report.freed_shared_blob_bytes),
                );
            }
            Ok(())
        }
        "export" => {
            let pos = positional_args(rest, &["--root", "--format", "--out"]);
            let name = session::resolve_session_target(
                &root,
                pos.first().map(String::as_str),
                None,
                true,
            )?;
            let format = match parse_flag(rest, "--format")?.as_deref().unwrap_or("md") {
                "md" | "markdown" => ExportFormat::Markdown,
                "json" => ExportFormat::Json,
                other => return Err(format!("Unsupported --format `{other}`. Use `md` or `json`.")),
            };
            let rendered = session::export_session(&root, &name, format)?;
            if let Some(out_path) = parse_flag(rest, "--out")? {
                std::fs::write(&out_path, rendered)
                    .map_err(|e| format!("Failed to write `{out_path}`: {e}"))?;
                println!("Exported session `{name}` to `{out_path}`.");
            } else {
                print!("{rendered}");
            }
            Ok(())
        }
        other => Err(format!("Unknown session subcommand: `{other}`")),
    }
}

fn print_usage() {
    println!(
        "Usage:\n  \
         source_harness agent --root <dir> [--session <name> | --new [<prefix>]] (--prompt <text> | --resume | --continue [--prompt <correction>]) [--checks <file>] [--events jsonl] [--event-log <file>] [--profile <name>] [--model <m>] [--effort <e>] [--max-turns <n>] [--context-window <n>] [--max-handoffs <n>] [--rot-gc-pct <n>]\n  \
         source_harness orchestrate --root <dir> --plan <plan.json | -> [--checks <file>] [--session <main-session>] [--events jsonl] [--event-log <file>] [--profile <name>] [--model <m>] [--effort <e>] [--max-turns <n>] [--context-window <n>] [--max-handoffs <n>] [--rot-gc-pct <n>]\n  \
         source_harness chat --root <dir> [--session <name> | --new [<prefix>]] [--checks <file>] [--profile <name>] [--model <m>] [--effort <e>] [--max-turns <n>] [--context-window <n>] [--max-handoffs <n>] [--rot-gc-pct <n>]\n  \
         source_harness serve --stdio --root <dir> [--session <name> | --new [<prefix>]] [--checks <file>] [--profile <name>] [--model <m>] [--effort <e>] [--max-turns <n>] [--context-window <n>] [--max-handoffs <n>] [--rot-gc-pct <n>]\n  \
         source_harness session <list|new|show|switch|rename|title|pin|unpin|archive|unarchive|delete|prune|export> [args...]\n  \
         source_harness history --root <dir> [--session <name>] [--ref <result_ref> | --event <seq> | --timeline]\n  \
         source_harness fork --root <dir> [--session <name>] --revision <workspace_revision> --to <new-directory>\n  \
         source_harness branch --root <dir> [--from <session>] --to <new-session> --event <seq> [--lesson <text>] [--no-restore]\n  \
         source_harness handoff --root <dir> [--session <name>] [--note <text>]\n  \
         source_harness worker spawn --root <main-dir> --name <worker> --to <worker-dir>\n  \
         source_harness worker rebase --root <main-dir> --worker <worker-dir>\n  \
         source_harness worker merge --root <main-dir> --from <worker-dir> [--checks <file>] [--session <main-session>]\n  \
         source_harness init [--root <dir>]"
    );
}
