use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::mpsc;

use source_harness::session::{self, Commands, EventSink, JsonlObserver, Options, OrchestratePlan, Session};
use source_harness::transport::{GatewayConfig, ResponsesClient, RunObserver, ToolCallTrace, TurnMetrics};

fn main() {
    if let Err(err) = run_cli() {
        eprintln!("Error: {err}");
        process::exit(1);
    }
}

fn open_session(args: &[String], require_session: bool) -> Result<(PathBuf, String, Session), String> {
    let root = PathBuf::from(parse_flag(args, "--root")?.unwrap_or_else(|| ".".to_owned()));
    let name = match (parse_flag(args, "--session")?, require_session) {
        (Some(n), _) => n,
        (None, true) => return Err("Missing --session <name>".to_owned()),
        (None, false) => "default".to_owned(),
    };
    let commands = match parse_flag(args, "--checks")? {
        Some(path) => Commands::from_compact_file(Path::new(&path), &root)?,
        None => Commands::default(),
    };
    let session = Session::open(&root, &name, Options { commands })?;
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
            let (_, name, mut session) = open_session(&args[1..], false)?;
            let cfg = apply_gateway_flags(GatewayConfig::from_env(), &args[1..])?;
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
            let (_, _, session) = open_session(&args[1..], false)?;
            let cfg = apply_gateway_flags(GatewayConfig::from_env(), &args[1..])?;
            run_session_chat(session, ResponsesClient::new(cfg))
        }
        "serve" => {
            let sub = args.get(1).map(String::as_str);
            match sub {
                Some("status") => {
                    let root = PathBuf::from(parse_flag(&args[2..], "--root")?.unwrap_or_else(|| ".".to_owned()));
                    let report = session::serve_status(&root)?;
                    println!("{}", serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?);
                    Ok(())
                }
                Some("stop") => {
                    let root = PathBuf::from(parse_flag(&args[2..], "--root")?.unwrap_or_else(|| ".".to_owned()));
                    let report = session::serve_stop(&root)?;
                    println!("{}", serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?);
                    Ok(())
                }
                Some("start") => {
                    let root = PathBuf::from(parse_flag(&args[2..], "--root")?.unwrap_or_else(|| ".".to_owned()));
                    let report = session::serve_start(&root, &args[2..])?;
                    println!("{}", serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?);
                    Ok(())
                }
                Some("restart") => {
                    let root = PathBuf::from(parse_flag(&args[2..], "--root")?.unwrap_or_else(|| ".".to_owned()));
                    let report = session::serve_restart(&root, &args[2..])?;
                    println!("{}", serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?);
                    Ok(())
                }
                _ if args[1..].iter().any(|a| a == "--daemon") => {
                    let root = PathBuf::from(parse_flag(&args[1..], "--root")?.unwrap_or_else(|| ".".to_owned()));
                    let name = parse_flag(&args[1..], "--session")?.unwrap_or_else(|| "default".to_owned());
                    let commands = match parse_flag(&args[1..], "--checks")? {
                        Some(path) => Commands::from_compact_file(Path::new(&path), &root)?,
                        None => Commands::default(),
                    };
                    let idle_timeout: u64 = match parse_flag(&args[1..], "--idle-timeout")? {
                        Some(raw) => raw.parse().map_err(|_| format!("Invalid --idle-timeout `{raw}`"))?,
                        None => session::DEFAULT_IDLE_TIMEOUT_SECS,
                    };
                    let cfg = apply_gateway_flags(GatewayConfig::from_env(), &args[1..])?;
                    session::serve_daemon(&root, &name, commands, &cfg, idle_timeout)
                }
                _ if args[1..].iter().any(|a| a == "--stdio") => {
                    let root = PathBuf::from(parse_flag(&args[1..], "--root")?.unwrap_or_else(|| ".".to_owned()));
                    let name = parse_flag(&args[1..], "--session")?.unwrap_or_else(|| "default".to_owned());
                    let commands = match parse_flag(&args[1..], "--checks")? {
                        Some(path) => Commands::from_compact_file(Path::new(&path), &root)?,
                        None => Commands::default(),
                    };
                    let cfg = apply_gateway_flags(GatewayConfig::from_env(), &args[1..])?;
                    session::serve_stdio(&root, &name, commands, &cfg)
                }
                _ => Err("Use `source_harness serve (start | status | stop | restart | --daemon | --stdio) ...`.".to_owned()),
            }
        }
        "history" => {
            let root = PathBuf::from(parse_flag(&args[1..], "--root")?.unwrap_or_else(|| ".".to_owned()));
            let name = parse_flag(&args[1..], "--session")?.ok_or("Missing --session <name>")?;
            let reference = parse_flag(&args[1..], "--ref")?;
            let event = parse_flag(&args[1..], "--event")?.map(|r| r.parse()).transpose().map_err(|_| "Invalid --event number".to_owned())?;
            print!("{}", session::inspect(&root, &name, reference.as_deref(), event)?);
            Ok(())
        }
        "fork" => {
            let root = PathBuf::from(parse_flag(&args[1..], "--root")?.unwrap_or_else(|| ".".to_owned()));
            let name = parse_flag(&args[1..], "--session")?.ok_or("Missing --session <name>")?;
            let manifest = parse_flag(&args[1..], "--revision")?.ok_or("Missing --revision <workspace_revision>")?;
            let dest = parse_flag(&args[1..], "--to")?.ok_or("Missing --to <new-directory>")?;
            session::fork_snapshot(&root, &name, &manifest, &PathBuf::from(&dest))?;
            println!("Restored snapshot {manifest} to {dest}");
            Ok(())
        }
        "branch" => {
            let root = PathBuf::from(parse_flag(&args[1..], "--root")?.unwrap_or_else(|| ".".to_owned()));
            let from = parse_flag(&args[1..], "--from")?.ok_or("Missing --from <session>")?;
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
            let name = parse_flag(&args[1..], "--session")?.ok_or("Missing --session <name>")?;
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
            let cfg = apply_gateway_flags(GatewayConfig::from_env(), &args[1..])?;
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

fn apply_gateway_flags(mut cfg: GatewayConfig, args: &[String]) -> Result<GatewayConfig, String> {
    if let Some(model) = parse_flag(args, "--model")? {
        cfg.model = model;
    }
    if let Some(effort) = parse_flag(args, "--effort")? {
        cfg.reasoning_effort = Some(effort);
    }
    if let Some(raw) = parse_flag(args, "--max-turns")? {
        let parsed: usize = raw.parse().map_err(|_| format!("Invalid --max-turns `{raw}`"))?;
        if parsed == 0 {
            return Err("--max-turns must be >= 1".to_owned());
        }
        cfg.max_turns = parsed;
    }
    if let Some(raw) = parse_flag(args, "--context-window")? {
        cfg.context_window = raw.parse().map_err(|_| format!("Invalid --context-window `{raw}`"))?;
    }
    if let Some(raw) = parse_flag(args, "--max-handoffs")? {
        let parsed: usize = raw.parse().map_err(|_| format!("Invalid --max-handoffs `{raw}`"))?;
        if parsed == 0 {
            return Err("--max-handoffs must be >= 1".to_owned());
        }
        cfg.max_handoffs_per_run = parsed;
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

fn print_usage() {
    println!(
        "Usage:\n  \
         source_harness agent --root <dir> [--session <name>] (--prompt <text> | --resume | --continue [--prompt <correction>]) [--checks <file>] [--events jsonl] [--event-log <file>] [--model <m>] [--effort <e>] [--max-turns <n>] [--context-window <n>] [--max-handoffs <n>] [--rot-gc-pct <n>]\n  \
         source_harness orchestrate --root <dir> --plan <plan.json | -> [--checks <file>] [--session <main-session>] [--events jsonl] [--event-log <file>] [--model <m>] [--effort <e>] [--max-turns <n>] [--context-window <n>] [--max-handoffs <n>] [--rot-gc-pct <n>]\n  \
         source_harness chat --root <dir> [--session <name>] [--checks <file>] [--model <m>] [--effort <e>] [--max-turns <n>] [--context-window <n>] [--max-handoffs <n>] [--rot-gc-pct <n>]\n  \
         source_harness serve (start | status | stop | restart | --daemon [--idle-timeout <s>] | --stdio) --root <dir> [--session <name>] [--checks <file>] [--model <m>] [--effort <e>] [--max-turns <n>] [--context-window <n>] [--max-handoffs <n>] [--rot-gc-pct <n>]\n  \
         source_harness history --root <dir> --session <name> [--ref <result_ref> | --event <seq>]\n  \
         source_harness fork --root <dir> --session <name> --revision <workspace_revision> --to <new-directory>\n  \
         source_harness branch --root <dir> --from <session> --to <new-session> --event <seq> [--lesson <text>] [--no-restore]\n  \
         source_harness handoff --root <dir> --session <name> [--note <text>]\n  \
         source_harness worker spawn --root <main-dir> --name <worker> --to <worker-dir>\n  \
         source_harness worker rebase --root <main-dir> --worker <worker-dir>\n  \
         source_harness worker merge --root <main-dir> --from <worker-dir> [--checks <file>] [--session <main-session>]"
    );
}
