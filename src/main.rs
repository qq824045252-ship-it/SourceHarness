use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::mpsc;

use source_harness::config::{
    init_config_dir, init_global_config, load_gateway_config_with_profile, GatewayOverrides,
};
use source_harness::session::{
    self, Commands, EventSink, ExportFormat, JsonlObserver, MetaPatch, Options, OrchestratePlan,
    PruneOptions, Session, SessionSummary,
};
use source_harness::transport::{GatewayConfig, ResponsesClient, RunObserver, ToolCallTrace, TurnMetrics};

const EXIT_RUNTIME: i32 = 1;
const EXIT_USAGE: i32 = 2;
const EXIT_CONFIG: i32 = 3;
const EXIT_TRANSPORT: i32 = 4;
const EXIT_PAUSED: i32 = 5;

const STORAGE_WARN_BYTES: u64 = 100 * 1024 * 1024;

const GATEWAY_VALUE_FLAGS: &[&str] = &[
    "--profile",
    "--base-url",
    "--model",
    "--effort",
    "--max-turns",
    "--timeout-secs",
    "--context-window",
    "--max-handoffs",
    "--rot-gc-pct",
];

#[derive(Debug, PartialEq, Eq)]
struct CliError {
    code: i32,
    message: String,
}

impl CliError {
    fn usage(msg: impl Into<String>) -> Self {
        Self { code: EXIT_USAGE, message: msg.into() }
    }

    fn from_runtime(message: String) -> Self {
        let code = classify_error_exit_code(&message);
        Self { code, message }
    }
}

impl From<String> for CliError {
    fn from(message: String) -> Self {
        Self::from_runtime(message)
    }
}

impl From<&str> for CliError {
    fn from(message: &str) -> Self {
        Self::from_runtime(message.to_owned())
    }
}

fn classify_error_exit_code(msg: &str) -> i32 {
    if msg.starts_with("HTTP error:")
        || msg.starts_with("IO error:")
        || msg.starts_with("Upstream response error:")
        || msg.starts_with("SSE protocol error:")
    {
        return EXIT_TRANSPORT;
    }
    if msg.starts_with("Model turn limit reached")
        || msg.starts_with("Loop guard paused")
        || msg.starts_with("Run cancelled by user")
    {
        return EXIT_PAUSED;
    }
    if msg.starts_with("Invalid `")
        || msg.starts_with("Model profile `")
        || msg.starts_with("Multiple models defined")
        || msg.starts_with("Place the checks file outside")
        || msg.contains("requires an absolute path to a validation executable")
        || msg.starts_with("Environment variable `")
    {
        return EXIT_CONFIG;
    }
    EXIT_RUNTIME
}

fn main() {
    if let Err(err) = run_cli() {
        eprintln!("Error: {}", err.message);
        process::exit(err.code);
    }
}

fn validate_flags(
    args: &[String],
    value_flags: &[&str],
    bool_flags: &[&str],
    optional_value_flags: &[&str],
    allow_positional: bool,
) -> Result<(), CliError> {
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if value_flags.contains(&a) {
            if i + 1 >= args.len() {
                return Err(CliError::usage(format!("Missing value for {a}")));
            }
            i += 2;
            continue;
        }
        if optional_value_flags.contains(&a) {
            if args.get(i + 1).is_some_and(|next| !next.starts_with('-')) {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if bool_flags.contains(&a) {
            i += 1;
            continue;
        }
        if a.starts_with('-') {
            return Err(CliError::usage(format!("Unknown flag: {a}")));
        }
        if !allow_positional {
            return Err(CliError::usage(format!("Unexpected argument: {a}")));
        }
        i += 1;
    }
    Ok(())
}

/// Finds the first positional subcommand token even when flags (such as
/// `--root <dir>`) appear before the subcommand name.
fn extract_subcommand(args: &[String], value_flags: &[&str]) -> Option<(String, Vec<String>)> {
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
        let sub = args[i].clone();
        let mut rest = Vec::with_capacity(args.len().saturating_sub(1));
        rest.extend_from_slice(&args[..i]);
        rest.extend_from_slice(&args[i + 1..]);
        return Some((sub, rest));
    }
    None
}

fn with_gateway_flags<'a>(base: &[&'a str]) -> Vec<&'a str> {
    let mut out = base.to_vec();
    out.extend_from_slice(GATEWAY_VALUE_FLAGS);
    out
}

fn parse_new_flag(args: &[String]) -> Option<Option<String>> {
    let pos = args.iter().position(|a| a == "--new")?;
    let next = args.get(pos + 1).filter(|a| !a.starts_with('-')).cloned();
    Some(next)
}

fn open_session(args: &[String]) -> Result<(PathBuf, String, Session), CliError> {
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
    for warning in session.startup_warnings() {
        eprintln!("[warn] {warning}");
    }
    let _ = session::write_last_session(&root, &name);
    Ok((root, name, session))
}

fn run_cli() -> Result<(), CliError> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        print_usage();
        return Ok(());
    };
    match cmd {
        "-V" | "--version" | "version" => {
            println!("source_harness {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "agent" => {
            let vflags = with_gateway_flags(&["--root", "--session", "--checks", "--prompt", "--events", "--event-log"]);
            validate_flags(&args[1..], &vflags, &["--resume", "--continue"], &["--new"], false)?;
            let (root, name, mut session) = open_session(&args[1..])?;
            let cfg = load_cli_gateway_config(&root, &args[1..])?;
            let prompt = parse_flag(&args[1..], "--prompt")?;
            let resume = args[1..].iter().any(|a| a == "--resume");
            let cont = args[1..].iter().any(|a| a == "--continue");
            let sink = parse_events_sink(&args[1..])?;
            if (resume && (cont || prompt.is_some())) || (!resume && !cont && prompt.is_none()) {
                return Err(CliError::usage("Supply --prompt, --resume, or --continue with an optional --prompt correction."));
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
            let vflags = with_gateway_flags(&["--root", "--session", "--checks"]);
            validate_flags(&args[1..], &vflags, &[], &["--new"], false)?;
            let (root, _, session) = open_session(&args[1..])?;
            let cfg = load_cli_gateway_config(&root, &args[1..])?;
            run_session_chat(session, ResponsesClient::new(cfg)).map_err(CliError::from)
        }
        "serve" => {
            let vflags = with_gateway_flags(&["--root", "--session", "--checks"]);
            validate_flags(&args[1..], &vflags, &["--stdio"], &["--new"], false)?;
            if !args[1..].iter().any(|a| a == "--stdio") {
                return Err(CliError::usage("Use `source_harness serve --stdio --root <dir> [--session <name> | --new [<prefix>]] ...` for headless JSONL piping, or launch `source_harness-tui` directly."));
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
            session::serve_stdio(&root, &name, commands, &cfg).map_err(CliError::from)
        }
        "acp" => {
            let vflags = with_gateway_flags(&["--api-key"]);
            validate_flags(&args[1..], &vflags, &[], &[], false)?;
            let options = session::AcpOptions {
                profile: parse_flag(&args[1..], "--profile")?,
                overrides: gateway_overrides(&args[1..])?,
            };
            session::serve_acp(options).map_err(CliError::from)
        }
        "session" => run_session_subcommand(&args[1..]),
        "history" => {
            validate_flags(&args[1..], &["--root", "--session", "--ref", "--event"], &["--timeline"], &[], false)?;
            let root = PathBuf::from(parse_flag(&args[1..], "--root")?.unwrap_or_else(|| ".".to_owned()));
            let explicit = parse_flag(&args[1..], "--session")?;
            let name = session::resolve_session_target(&root, explicit.as_deref(), None, true)?;
            if args[1..].iter().any(|a| a == "--timeline") {
                let epochs = session::project_timeline_on_disk(&root, &name)?;
                println!("{}", serde_json::to_string_pretty(&epochs).map_err(|e| e.to_string())?);
                return Ok(());
            }
            let reference = parse_flag(&args[1..], "--ref")?;
            let event = parse_flag(&args[1..], "--event")?
                .map(|r| r.parse())
                .transpose()
                .map_err(|_| CliError::usage("Invalid --event number"))?;
            print!("{}", session::inspect(&root, &name, reference.as_deref(), event)?);
            Ok(())
        }
        "fork" => {
            validate_flags(&args[1..], &["--root", "--session", "--revision", "--to"], &[], &[], false)?;
            let root = PathBuf::from(parse_flag(&args[1..], "--root")?.unwrap_or_else(|| ".".to_owned()));
            let explicit = parse_flag(&args[1..], "--session")?;
            let name = session::resolve_session_target(&root, explicit.as_deref(), None, true)?;
            let manifest = parse_flag(&args[1..], "--revision")?.ok_or_else(|| CliError::usage("Missing --revision <workspace_revision>"))?;
            let dest = parse_flag(&args[1..], "--to")?.ok_or_else(|| CliError::usage("Missing --to <new-directory>"))?;
            session::fork_snapshot(&root, &name, &manifest, &PathBuf::from(&dest))?;
            println!("Restored snapshot {manifest} to {dest}");
            Ok(())
        }
        "branch" => {
            validate_flags(&args[1..], &["--root", "--from", "--to", "--event", "--lesson"], &["--no-restore"], &[], false)?;
            let root = PathBuf::from(parse_flag(&args[1..], "--root")?.unwrap_or_else(|| ".".to_owned()));
            let explicit_from = parse_flag(&args[1..], "--from")?;
            let from = session::resolve_session_target(&root, explicit_from.as_deref(), None, true)?;
            let to = parse_flag(&args[1..], "--to")?.ok_or_else(|| CliError::usage("Missing --to <new-session>"))?;
            let event: usize = parse_flag(&args[1..], "--event")?
                .ok_or_else(|| CliError::usage("Missing --event <seq>"))?
                .parse()
                .map_err(|_| CliError::usage("Invalid --event number"))?;
            let lesson = parse_flag(&args[1..], "--lesson")?;
            let restore = !args[1..].iter().any(|a| a == "--no-restore");
            let info = session::branch_session(&root, &from, &to, event, lesson.as_deref(), restore)?;
            println!("{}", serde_json::to_string_pretty(&info).map_err(|e| e.to_string())?);
            Ok(())
        }
        "handoff" => {
            validate_flags(&args[1..], &["--root", "--session", "--note"], &[], &[], false)?;
            let root = PathBuf::from(parse_flag(&args[1..], "--root")?.unwrap_or_else(|| ".".to_owned()));
            let explicit = parse_flag(&args[1..], "--session")?;
            let name = session::resolve_session_target(&root, explicit.as_deref(), None, true)?;
            let note = parse_flag(&args[1..], "--note")?;
            let info = session::handoff_session(&root, &name, note.as_deref())?;
            println!("{}", serde_json::to_string_pretty(&info).map_err(|e| e.to_string())?);
            Ok(())
        }
        "orchestrate" => {
            let vflags = with_gateway_flags(&["--root", "--plan", "--checks", "--session", "--events", "--event-log"]);
            validate_flags(&args[1..], &vflags, &[], &[], false)?;
            let root = PathBuf::from(parse_flag(&args[1..], "--root")?.unwrap_or_else(|| ".".to_owned()));
            let plan_arg = parse_flag(&args[1..], "--plan")?.ok_or_else(|| CliError::usage("Missing --plan <file | ->"))?;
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
                return Err(CliError::from(format!("Orchestrate finished with status `{}`.", report.status)));
            }
            Ok(())
        }
        "worker" => {
            let Some((sub, rest)) = extract_subcommand(
                &args[1..],
                &["--root", "--name", "--to", "--from", "--session", "--checks", "--worker"],
            ) else {
                return Err(CliError::usage("Use `source_harness worker spawn ...`, `source_harness worker rebase ...`, or `source_harness worker merge ...`."));
            };
            match sub.as_str() {
                "spawn" => {
                    validate_flags(&rest, &["--root", "--name", "--to"], &[], &[], false)?;
                    let root = PathBuf::from(parse_flag(&rest, "--root")?.unwrap_or_else(|| ".".to_owned()));
                    let name = parse_flag(&rest, "--name")?.ok_or_else(|| CliError::usage("Missing --name <worker>"))?;
                    let dest = parse_flag(&rest, "--to")?.ok_or_else(|| CliError::usage("Missing --to <worker-dir>"))?;
                    let info = session::spawn_worker(&root, &name, &PathBuf::from(&dest))?;
                    println!("{}", serde_json::to_string_pretty(&info).map_err(|e| e.to_string())?);
                    Ok(())
                }
                "merge" => {
                    validate_flags(&rest, &["--root", "--from", "--session", "--checks"], &[], &[], false)?;
                    let root = PathBuf::from(parse_flag(&rest, "--root")?.unwrap_or_else(|| ".".to_owned()));
                    let from = parse_flag(&rest, "--from")?.ok_or_else(|| CliError::usage("Missing --from <worker-dir>"))?;
                    let main_sess = parse_flag(&rest, "--session")?;
                    let commands = match parse_flag(&rest, "--checks")? {
                        Some(path) => Commands::from_compact_file(Path::new(&path), &root)?,
                        None => Commands::default(),
                    };
                    let report = session::merge_worker(&root, &PathBuf::from(&from), &commands, main_sess.as_deref())?;
                    println!("{}", serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?);
                    if report.status != "ok" {
                        return Err(CliError::from(format!("Merge rejected ({}): {:?}", report.status, report.code)));
                    }
                    Ok(())
                }
                "rebase" => {
                    validate_flags(&rest, &["--root", "--worker", "--from"], &[], &[], false)?;
                    let root = PathBuf::from(parse_flag(&rest, "--root")?.unwrap_or_else(|| ".".to_owned()));
                    let worker = match parse_flag(&rest, "--worker")? {
                        Some(w) => w,
                        None => parse_flag(&rest, "--from")?.ok_or_else(|| CliError::usage("Missing --worker <worker-dir>"))?,
                    };
                    let report = session::rebase_worker(&root, &PathBuf::from(&worker))?;
                    println!("{}", serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?);
                    if report.status != "ok" {
                        return Err(CliError::from(format!("Rebase rejected ({}): {:?}", report.status, report.code)));
                    }
                    Ok(())
                }
                other => Err(CliError::usage(format!(
                    "Unknown worker subcommand: `{other}`. Use `spawn`, `rebase`, or `merge`."
                ))),
            }
        }
        "init" => {
            validate_flags(&args[1..], &["--root"], &[], &[], false)?;
            let report = match parse_flag(&args[1..], "--root")? {
                Some(root) => init_config_dir(&PathBuf::from(root).join(".sourceharness"))?,
                None => init_global_config()?,
            };
            println!("{}", serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?);
            Ok(())
        }
        "skills" => {
            let Some((sub, rest)) = extract_subcommand(&args[1..], &["--root"]) else {
                return Err(CliError::usage("Use `source_harness skills check [--root <dir>]`."));
            };
            match sub.as_str() {
                "check" => {
                    validate_flags(&rest, &["--root"], &[], &[], false)?;
                    let root = PathBuf::from(parse_flag(&rest, "--root")?.unwrap_or_else(|| ".".to_owned()));
                    let limits = source_harness::config::RuntimeLimits::load_for_workspace(&root)?;
                    let filter = source_harness::skills::SkillFilter::from_limits(&limits);
                    let registry = source_harness::skills::SkillRegistry::load_for_workspace_with_filter(&root, &filter);
                    if registry.warnings().is_empty() {
                        println!("skills check: ok ({} skill(s))", registry.len());
                        Ok(())
                    } else {
                        for warning in registry.warnings() {
                            eprintln!("warn: {warning}");
                        }
                        Err(CliError::from(format!(
                            "skills check found {} warning(s) across {} skill(s).",
                            registry.warnings().len(),
                            registry.len()
                        )))
                    }
                }
                other => Err(CliError::usage(format!(
                    "Unknown skills subcommand: `{other}`. Use `check`."
                ))),
            }
        }
        "-h" | "--help" | "help" => {
            print_usage();
            Ok(())
        }
        other => Err(CliError::usage(format!("Unknown subcommand: {other}"))),
    }
}

fn parse_events_sink(args: &[String]) -> Result<Option<EventSink>, CliError> {
    let mode = parse_flag(args, "--events")?;
    let log_path = parse_flag(args, "--event-log")?;
    match (mode.as_deref(), log_path.as_deref()) {
        (None, None) => Ok(None),
        (Some("jsonl"), None) => Ok(Some(EventSink::stderr())),
        (Some("jsonl") | None, Some(path)) => Ok(Some(EventSink::file(Path::new(path))?)),
        (Some(other), _) => Err(CliError::usage(format!("Unsupported --events format `{other}`. Use `jsonl`."))),
    }
}

fn parse_flag(args: &[String], flag: &str) -> Result<Option<String>, CliError> {
    args.iter()
        .position(|a| a == flag)
        .map(|i| args.get(i + 1).cloned().ok_or_else(|| CliError::usage(format!("Missing value for {flag}"))))
        .transpose()
}

fn load_cli_gateway_config(root: &Path, args: &[String]) -> Result<GatewayConfig, CliError> {
    let profile = parse_flag(args, "--profile")?;
    let cfg = load_gateway_config_with_profile(root, profile.as_deref())?;
    apply_gateway_flags(cfg, args)
}

fn gateway_overrides(args: &[String]) -> Result<GatewayOverrides, CliError> {
    let max_turns = match parse_flag(args, "--max-turns")? {
        Some(raw) => Some(raw.parse().map_err(|_| CliError::usage(format!("Invalid --max-turns `{raw}`")))?),
        None => None,
    };
    let timeout_secs = match parse_flag(args, "--timeout-secs")? {
        Some(raw) => {
        let parsed: u64 = raw.parse().map_err(|_| CliError::usage(format!("Invalid --timeout-secs `{raw}`")))?;
        if parsed == 0 {
            return Err(CliError::usage("--timeout-secs must be >= 1"));
        }
        Some(parsed)
        }
        None => None,
    };
    let context_window = match parse_flag(args, "--context-window")? {
        Some(raw) => Some(raw.parse().map_err(|_| CliError::usage(format!("Invalid --context-window `{raw}`")))?),
        None => None,
    };
    let max_handoffs_per_run = match parse_flag(args, "--max-handoffs")? {
        Some(raw) => Some(raw.parse().map_err(|_| CliError::usage(format!("Invalid --max-handoffs `{raw}`")))?),
        None => None,
    };
    let rot_gc_pct = match parse_flag(args, "--rot-gc-pct")? {
        Some(raw) => {
        let parsed: usize = raw.parse().map_err(|_| CliError::usage(format!("Invalid --rot-gc-pct `{raw}`")))?;
        if parsed > 100 {
            return Err(CliError::usage("--rot-gc-pct must be in 0..=100"));
        }
        Some(parsed)
        }
        None => None,
    };
    Ok(GatewayOverrides {
        api_key: parse_flag(args, "--api-key")?,
        base_url: parse_flag(args, "--base-url")?,
        model: parse_flag(args, "--model")?,
        reasoning_effort: parse_flag(args, "--effort")?,
        max_turns,
        timeout_secs,
        context_window,
        max_handoffs_per_run,
        rot_gc_pct,
    })
}

fn apply_gateway_flags(mut cfg: GatewayConfig, args: &[String]) -> Result<GatewayConfig, CliError> {
    gateway_overrides(args)?.apply(&mut cfg);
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

fn run_session_subcommand(args: &[String]) -> Result<(), CliError> {
    let Some((sub, rest_vec)) = extract_subcommand(
        args,
        &["--root", "--name", "--prefix", "--title", "--days", "--keep", "--format", "--out", "--session"],
    ) else {
        return Err(CliError::usage(
            "Use `source_harness session <list|new|show|switch|rename|title|pin|unpin|archive|unarchive|delete|prune|export> ...`.",
        ));
    };
    let rest = rest_vec.as_slice();
    let root = PathBuf::from(parse_flag(rest, "--root")?.unwrap_or_else(|| ".".to_owned()));
    let json_out = rest.iter().any(|a| a == "--json");

    match sub.as_str() {
        "list" | "ls" => {
            validate_flags(rest, &["--root"], &["--json", "--all", "--tree"], &[], false)?;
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
            validate_flags(rest, &["--root", "--name", "--prefix", "--title"], &["--json", "--no-switch"], &[], false)?;
            let name = parse_flag(rest, "--name")?;
            let prefix = parse_flag(rest, "--prefix")?;
            if name.is_some() && prefix.is_some() {
                return Err(CliError::usage("Cannot specify both --name and --prefix."));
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
                let total = session::storage_bytes(&root);
                if total >= STORAGE_WARN_BYTES {
                    eprintln!(
                        "Note: .sourceharness uses {}. Run `source_harness session prune --dry-run` to reclaim space.",
                        format_bytes(total)
                    );
                }
            }
            Ok(())
        }
        "show" => {
            validate_flags(rest, &["--root", "--session"], &["--json"], &[], true)?;
            let pos = positional_args(rest, &["--root", "--session"]);
            let explicit = parse_flag(rest, "--session")?;
            let target = explicit.as_deref().or_else(|| pos.first().map(String::as_str));
            let name = session::resolve_session_target(&root, target, None, true)?;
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
            validate_flags(rest, &["--root"], &["--create"], &[], true)?;
            let pos = positional_args(rest, &["--root"]);
            let name = pos
                .first()
                .ok_or_else(|| CliError::usage("Usage: source_harness session switch <name> [--root <dir>] [--create]"))?;
            let create = rest.iter().any(|a| a == "--create");
            session::validate_session_name(name)?;
            let exists = session::show_session(&root, name).is_ok();
            if !exists {
                if create {
                    session::create_session(&root, Some(name), None, None, true)?;
                } else {
                    return Err(CliError::from(format!(
                        "Session `{name}` does not exist. Pass --create to create it."
                    )));
                }
            } else {
                session::write_last_session(&root, name)?;
            }
            println!("Active session set to `{name}`.");
            Ok(())
        }
        "rename" => {
            validate_flags(rest, &["--root"], &[], &[], true)?;
            let pos = positional_args(rest, &["--root"]);
            let (old, new) = match pos.as_slice() {
                [new_name] => (
                    session::resolve_session_target(&root, None, None, true)?,
                    new_name.clone(),
                ),
                [old_name, new_name] => (old_name.clone(), new_name.clone()),
                _ => {
                    return Err(CliError::usage(
                        "Usage: source_harness session rename [<old>] <new> [--root <dir>]",
                    ))
                }
            };
            let summary = session::rename_session(&root, &old, &new)?;
            println!("Renamed session `{old}` -> `{}`.", summary.name);
            Ok(())
        }
        "title" => {
            validate_flags(rest, &["--root"], &[], &[], true)?;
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
                    return Err(CliError::usage(
                        "Usage: source_harness session title [<name>] <title> [--root <dir>]",
                    ))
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
            validate_flags(rest, &["--root"], &[], &[], true)?;
            let pos = positional_args(rest, &["--root"]);
            let name = session::resolve_session_target(
                &root,
                pos.first().map(String::as_str),
                None,
                true,
            )?;
            let patch = match sub.as_str() {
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
            validate_flags(rest, &["--root"], &["--force"], &[], true)?;
            let pos = positional_args(rest, &["--root"]);
            let name = pos
                .first()
                .ok_or_else(|| CliError::usage("Usage: source_harness session delete <name> [--root <dir>] [--force]"))?;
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
            validate_flags(
                rest,
                &["--root", "--days", "--keep"],
                &["--json", "--empty", "--archived-only", "--prune-requests", "--dry-run"],
                &[],
                false,
            )?;
            let older_than_days = parse_flag(rest, "--days")?
                .map(|v| v.parse::<u64>().map_err(|_| CliError::usage(format!("Invalid --days `{v}`"))))
                .transpose()?;
            let keep_recent = parse_flag(rest, "--keep")?
                .map(|v| v.parse::<usize>().map_err(|_| CliError::usage(format!("Invalid --keep `{v}`"))))
                .transpose()?;
            let empty_only = rest.iter().any(|a| a == "--empty");
            let archived_only = rest.iter().any(|a| a == "--archived-only");
            let prune_request_blobs = rest.iter().any(|a| a == "--prune-requests");
            let dry_run = rest.iter().any(|a| a == "--dry-run");
            let has_explicit = older_than_days.is_some()
                || keep_recent.is_some()
                || empty_only
                || archived_only
                || prune_request_blobs;
            let opts = if has_explicit {
                PruneOptions {
                    older_than_days,
                    keep_recent,
                    empty_only,
                    archived_only,
                    prune_request_blobs,
                    dry_run,
                }
            } else {
                if !json_out {
                    eprintln!("Using default prune policy: --days 14 --keep 10 --prune-requests");
                }
                PruneOptions::default_policy(dry_run)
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
                    "{verb} {} session(s) ({}), and {} request blob(s) ({}).",
                    report.deleted_sessions.len(),
                    format_bytes(report.freed_session_bytes),
                    report.pruned_request_blobs,
                    format_bytes(report.freed_request_blob_bytes),
                );
            }
            Ok(())
        }
        "export" => {
            validate_flags(rest, &["--root", "--format", "--out"], &[], &[], true)?;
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
                other => return Err(CliError::usage(format!("Unsupported --format `{other}`. Use `md` or `json`."))),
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
        other => Err(CliError::usage(format!("Unknown session subcommand: `{other}`"))),
    }
}

fn print_usage() {
    println!(
        "source_harness {}\nUsage:\n  \
         source_harness [--version | -V | --help | -h]\n  \
         source_harness agent --root <dir> [--session <name> | --new [<prefix>]] (--prompt <text> | --resume | --continue [--prompt <correction>]) [--checks <file>] [--events jsonl] [--event-log <file>] [--profile <name>] [--model <m>] [--effort <e>] [--max-turns <n>] [--context-window <n>] [--max-handoffs <n>] [--rot-gc-pct <n>]\n  \
         source_harness orchestrate --root <dir> --plan <plan.json | -> [--checks <file>] [--session <main-session>] [--events jsonl] [--event-log <file>] [--profile <name>] [--model <m>] [--effort <e>] [--max-turns <n>] [--context-window <n>] [--max-handoffs <n>] [--rot-gc-pct <n>]\n  \
         source_harness chat --root <dir> [--session <name> | --new [<prefix>]] [--checks <file>] [--profile <name>] [--model <m>] [--effort <e>] [--max-turns <n>] [--context-window <n>] [--max-handoffs <n>] [--rot-gc-pct <n>]\n  \
         source_harness serve --stdio --root <dir> [--session <name> | --new [<prefix>]] [--checks <file>] [--profile <name>] [--model <m>] [--effort <e>] [--max-turns <n>] [--context-window <n>] [--max-handoffs <n>] [--rot-gc-pct <n>]\n  \
         source_harness acp [--profile <name>] [--model <m>] [--base-url <url>] [--api-key <key>] [--effort <e>] [--max-turns <n>] [--context-window <n>] [--max-handoffs <n>] [--rot-gc-pct <n>]\n  \
         source_harness session <list|new|show|switch|rename|title|pin|unpin|archive|unarchive|delete|prune|export> [args...]\n  \
         source_harness history --root <dir> [--session <name>] [--ref <result_ref> | --event <seq> | --timeline]\n  \
         source_harness fork --root <dir> [--session <name>] --revision <workspace_revision> --to <new-directory>\n  \
         source_harness branch --root <dir> [--from <session>] --to <new-session> --event <seq> [--lesson <text>] [--no-restore]\n  \
         source_harness handoff --root <dir> [--session <name>] [--note <text>]\n  \
         source_harness worker spawn --root <main-dir> --name <worker> --to <worker-dir>\n  \
         source_harness worker rebase --root <main-dir> --worker <worker-dir>\n  \
         source_harness worker merge --root <main-dir> --from <worker-dir> [--checks <file>] [--session <main-session>]\n  \
         source_harness skills check [--root <dir>]\n  \
         source_harness init [--root <dir>]",
        env!("CARGO_PKG_VERSION")
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_owned()).collect()
    }

    #[test]
    fn validate_flags_rejects_unknown_flags_and_missing_values() {
        let err = validate_flags(&s(&["--propmt", "hi"]), &["--prompt"], &[], &[], false).unwrap_err();
        assert_eq!(err.code, EXIT_USAGE);
        assert!(err.message.contains("--propmt"));

        let err = validate_flags(&s(&["--root"]), &["--root"], &[], &[], false).unwrap_err();
        assert_eq!(err.code, EXIT_USAGE);
        assert!(err.message.contains("Missing value"));

        assert!(validate_flags(&s(&["--root", ".", "--new", "--resume"]), &["--root"], &["--resume"], &["--new"], false).is_ok());
        assert!(validate_flags(&s(&["--root", ".", "--new", "feat"]), &["--root"], &[], &["--new"], false).is_ok());
    }

    #[test]
    fn extract_subcommand_allows_flags_before_subcommand() {
        let (sub, rest) = extract_subcommand(&s(&["--root", "/tmp/ws", "list", "--json"]), &["--root"]).unwrap();
        assert_eq!(sub, "list");
        assert_eq!(rest, s(&["--root", "/tmp/ws", "--json"]));
    }

    #[test]
    fn classifies_exit_codes_for_scripting() {
        assert_eq!(classify_error_exit_code("HTTP error: HTTP 503: down"), EXIT_TRANSPORT);
        assert_eq!(classify_error_exit_code("IO error: connection reset"), EXIT_TRANSPORT);
        assert_eq!(classify_error_exit_code("Model turn limit reached. The run can be resumed."), EXIT_PAUSED);
        assert_eq!(classify_error_exit_code("Loop guard paused this run."), EXIT_PAUSED);
        assert_eq!(classify_error_exit_code("Place the checks file outside the workspace."), EXIT_CONFIG);
        assert_eq!(classify_error_exit_code("Something else"), EXIT_RUNTIME);
    }
}
