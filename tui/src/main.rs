mod clipboard;
mod events;
mod protocol;
mod scrollbar;
mod state;
mod ui;
#[cfg(any(windows, test))]
mod vt_input;

#[cfg(not(windows))]
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event,
};
use crossterm::event::{KeyEventKind, MouseEventKind};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use events::{handle_key, handle_mouse, KeyOutcome};
use protocol::{AppEvent, BackendClient};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use source_harness::config::load_gateway_config_with_profile;
use source_harness::session::{resolve_session_target, Commands};
use source_harness::transport::GatewayConfig;
use state::{ActivityMode, AppState, FocusPane};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

fn main() {
    if let Err(err) = run() {
        eprintln!("Error: {err}");
        std::process::exit(1);
    }
}

struct CliOpts {
    root: PathBuf,
    session: String,
    checks: Option<PathBuf>,
    cfg: GatewayConfig,
}

fn parse_cli() -> Result<CliOpts, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "Usage:\n  source_harness-tui [--root <dir>] [--session <name> | --new [<prefix>]] [--checks <file>] [--profile <name>] [--model <m>] [--effort <e>] [--max-turns <n>] [--context-window <n>] [--max-handoffs <n>] [--rot-gc-pct <n>]"
        );
        std::process::exit(0);
    }
    let mut root = PathBuf::from(".");
    if let Some(pos) = args.iter().position(|a| a == "--root") {
        let val = args.get(pos + 1).ok_or("Missing value for --root")?;
        root = PathBuf::from(val);
    }
    let mut profile: Option<String> = None;
    if let Some(pos) = args.iter().position(|a| a == "--profile") {
        let val = args.get(pos + 1).ok_or("Missing value for --profile")?;
        profile = Some(val.clone());
    }
    let mut explicit_session: Option<String> = None;
    let mut create_new: Option<Option<String>> = None;
    let mut checks: Option<PathBuf> = None;
    let mut cfg = load_gateway_config_with_profile(&root, profile.as_deref())?;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--root" => {
                let val = args.get(i + 1).ok_or("Missing value for --root")?;
                root = PathBuf::from(val);
                i += 2;
            }
            "--session" => {
                let val = args.get(i + 1).ok_or("Missing value for --session")?;
                explicit_session = Some(val.clone());
                i += 2;
            }
            "--new" => {
                let next = args.get(i + 1).filter(|a| !a.starts_with('-')).cloned();
                let step = if next.is_some() { 2 } else { 1 };
                create_new = Some(next);
                i += step;
            }
            "--checks" => {
                let val = args.get(i + 1).ok_or("Missing value for --checks")?;
                checks = Some(PathBuf::from(val));
                i += 2;
            }
            "--profile" => {
                i += 2;
            }
            "--base-url" => {
                let val = args.get(i + 1).ok_or("Missing value for --base-url")?;
                cfg.base_url = val.clone();
                i += 2;
            }
            "--model" => {
                let val = args.get(i + 1).ok_or("Missing value for --model")?;
                cfg.model = val.clone();
                i += 2;
            }
            "--effort" => {
                let val = args.get(i + 1).ok_or("Missing value for --effort")?;
                cfg.reasoning_effort = Some(val.clone());
                i += 2;
            }
            "--max-turns" => {
                let val = args.get(i + 1).ok_or("Missing value for --max-turns")?;
                cfg.max_turns = val.parse().map_err(|_| format!("Invalid --max-turns `{val}`"))?;
                i += 2;
            }
            "--timeout-secs" => {
                let val = args.get(i + 1).ok_or("Missing value for --timeout-secs")?;
                let parsed: u64 = val.parse().map_err(|_| format!("Invalid --timeout-secs `{val}`"))?;
                if parsed == 0 {
                    return Err("--timeout-secs must be >= 1".to_owned());
                }
                cfg.timeout_secs = parsed;
                i += 2;
            }
            "--context-window" => {
                let val = args.get(i + 1).ok_or("Missing value for --context-window")?;
                cfg.context_window = val.parse().map_err(|_| format!("Invalid --context-window `{val}`"))?;
                i += 2;
            }
            "--max-handoffs" => {
                let val = args.get(i + 1).ok_or("Missing value for --max-handoffs")?;
                cfg.max_handoffs_per_run = val.parse().map_err(|_| format!("Invalid --max-handoffs `{val}`"))?;
                i += 2;
            }
            "--rot-gc-pct" => {
                let val = args.get(i + 1).ok_or("Missing value for --rot-gc-pct")?;
                let parsed: usize = val.parse().map_err(|_| format!("Invalid --rot-gc-pct `{val}`"))?;
                if parsed > 100 {
                    return Err("--rot-gc-pct must be 0..=100".to_owned());
                }
                cfg.rot_gc_pct = parsed;
                i += 2;
            }
            _ => {
                i += 1;
            }
        }
    }
    let session = resolve_session_target(
        &root,
        explicit_session.as_deref(),
        create_new.as_ref().map(|o| o.as_deref()),
        false,
    )?;
    Ok(CliOpts {
        root,
        session,
        checks,
        cfg,
    })
}

/// Console mouse modes the Windows path switches on itself, instead of going through
/// crossterm's `EnableMouseCapture`.
///
/// 1000 reports presses, 1002 reports drags, and 1003 reports motion with no button held: the
/// conversation scroll column raises its hover card from those reports, so leaving 1003 out
/// makes hovering silently dead. 1006 selects the SGR encoding the VT parser reads, and 2004
/// turns on bracketed paste. The two strings are kept side by side because a mode that is
/// switched on but never off keeps the terminal reporting mouse motion after the TUI exits.
#[cfg(windows)]
const CONSOLE_MODES_ON: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h\x1b[?2004h";
#[cfg(windows)]
const CONSOLE_MODES_OFF: &str = "\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?2004l";

/// DEC private mode 2026 (synchronized output). The terminal holds the frame back until the
/// closing sequence, so a long log or a streaming append is drawn in one piece instead of
/// tearing; terminals that do not know the mode ignore both writes.
const SYNC_FRAME_ON: &str = "\x1b[?2026h";
const SYNC_FRAME_OFF: &str = "\x1b[?2026l";

/// Indexes the workspace for `@` completion without blocking the first frame.
fn spawn_workspace_index(root: std::path::PathBuf, tx: mpsc::Sender<AppEvent>) {
    std::thread::spawn(move || {
        let files = workspace_files(&root);
        let _ = tx.send(AppEvent::WorkspaceFiles(files));
    });
}

/// Tracked files of the workspace, preferring git so `.gitignore` is honoured for free.
fn workspace_files(root: &std::path::Path) -> Vec<String> {
    if let Some(files) = git_files(root) {
        if !files.is_empty() {
            return files;
        }
    }
    walk_files(root, 6, 10_000)
}

fn git_files(root: &std::path::Path) -> Option<Vec<String>> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "--cached", "--others", "--exclude-standard"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Some(
        text.lines()
            .filter(|line| !line.is_empty())
            .take(10_000)
            .map(|line| line.replace('\\', "/"))
            .collect(),
    )
}

/// Bounded walk for a workspace that is not a git checkout.
fn walk_files(root: &std::path::Path, max_depth: usize, cap: usize) -> Vec<String> {
    const SKIP: [&str; 4] = [".git", "target", "node_modules", ".hg"];
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if SKIP.contains(&name.as_str()) {
                continue;
            }
            let path = entry.path();
            if path.is_dir() {
                if depth < max_depth {
                    stack.push((path, depth + 1));
                }
            } else if let Ok(relative) = path.strip_prefix(root) {
                out.push(relative.to_string_lossy().replace('\\', "/"));
                if out.len() >= cap {
                    return out;
                }
            }
        }
    }
    out
}

fn restore_terminal() {
    #[cfg(windows)]
    vt_input::restore_windows_vt_input();
    let _ = disable_raw_mode();
    let mut stdout = io::stdout();
    #[cfg(windows)]
    {
        let _ = write!(stdout, "{CONSOLE_MODES_OFF}");
        let _ = stdout.flush();
        let _ = execute!(stdout, LeaveAlternateScreen);
    }
    #[cfg(not(windows))]
    {
        let _ = execute!(stdout, LeaveAlternateScreen, DisableMouseCapture, DisableBracketedPaste);
    }
}

fn run() -> Result<(), String> {
    let opts = parse_cli()?;
    let commands = match &opts.checks {
        Some(path) => Commands::from_compact_file(path, &opts.root)?,
        None => Commands::default(),
    };
    let (tx, rx) = mpsc::channel::<AppEvent>();
    // Index the workspace off the UI thread: `git ls-files` is quick but not free, and the
    // fallback walk over a large tree would otherwise stall the first frame.
    spawn_workspace_index(opts.root.clone(), tx.clone());
    let mut backend = BackendClient::start(opts.root, opts.session, commands, opts.cfg, tx.clone())?;

    // Install panic hook so terminal raw mode is always restored on crash.
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        prev_hook(info);
    }));

    enable_raw_mode().map_err(|e| e.to_string())?;
    let mut stdout = io::stdout();
    #[cfg(windows)]
    {
        execute!(stdout, EnterAlternateScreen).map_err(|e| e.to_string())?;
        write!(stdout, "{CONSOLE_MODES_ON}").map_err(|e| e.to_string())?;
        stdout.flush().map_err(|e| e.to_string())?;
        vt_input::enable_windows_vt_input()?;
    }
    #[cfg(not(windows))]
    {
        execute!(stdout, EnterAlternateScreen, EnableMouseCapture, EnableBracketedPaste).map_err(|e| e.to_string())?;
    }
    let backend_term = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend_term).map_err(|e| e.to_string())?;

    let mut state = AppState::new();
    if let Ok((cols, _)) = crossterm::terminal::size() {
        state.on_resize(cols);
    }

    // Input reader thread: Windows uses protocol-level VT input (`ENABLE_VIRTUAL_TERMINAL_INPUT`)
    // for deterministic `ESC[200~...ESC[201~` bracketed paste; Unix uses crossterm natively.
    #[cfg(windows)]
    vt_input::spawn_windows_vt_reader(tx.clone());

    #[cfg(not(windows))]
    {
        let tx_input = tx.clone();
        thread::spawn(move || loop {
            match event::poll(Duration::from_millis(50)) {
                Ok(true) => match event::read() {
                    Ok(Event::Key(k)) => {
                        if tx_input.send(AppEvent::Key(k)).is_err() {
                            break;
                        }
                    }
                    Ok(Event::Paste(text)) => {
                        if tx_input.send(AppEvent::Paste(text)).is_err() {
                            break;
                        }
                    }
                    Ok(Event::Mouse(m)) => {
                        if tx_input.send(AppEvent::Mouse(m)).is_err() {
                            break;
                        }
                    }
                    Ok(Event::Resize(w, _h)) => {
                        if tx_input.send(AppEvent::Resize(w)).is_err() {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => break,
                },
                Ok(false) => {}
                Err(_) => break,
            }
        });
    }

    // 100ms tick thread for Thinking timer, streaming tok/s refresh, and Windows VT resize polling
    let tx_tick = tx.clone();
    thread::spawn(move || {
        #[cfg(windows)]
        let mut last_cols = crossterm::terminal::size().map(|(c, _)| c).unwrap_or(0);
        loop {
            thread::sleep(Duration::from_millis(100));
            #[cfg(windows)]
            if let Ok((cols, _)) = crossterm::terminal::size() {
                if cols != last_cols {
                    last_cols = cols;
                    if tx_tick.send(AppEvent::Resize(cols)).is_err() {
                        break;
                    }
                }
            }
            if tx_tick.send(AppEvent::Tick).is_err() {
                break;
            }
        }
    });

    let mut last_title = String::new();
    let mut should_quit = false;
    // Pointer motion arrives far faster than the log is worth rebuilding: a frame is only
    // redrawn when the hover card under the pointer actually changed, or for any other event.
    let mut needs_draw = true;
    while !should_quit {
        let title = window_title_for_state(&state);
        if title != last_title {
            let mut out = io::stdout();
            let _ = write!(out, "\x1b]0;{title}\x07");
            let _ = out.flush();
            last_title = title;
        }
        if needs_draw {
            let mut out = io::stdout();
            let _ = write!(out, "{SYNC_FRAME_ON}");
            let _ = out.flush();
            terminal
                .draw(|f| ui::draw(f, &mut state))
                .map_err(|e| e.to_string())?;
            let mut out = io::stdout();
            let _ = write!(out, "{SYNC_FRAME_OFF}");
            let _ = out.flush();
        }
        needs_draw = true;

        let Ok(ev) = rx.recv() else { break };
        match ev {
            AppEvent::Tick => state.on_tick(),
            AppEvent::WorkspaceFiles(files) => state.workspace_files = files,
            AppEvent::Resize(w) => state.on_resize(w),
            AppEvent::Wire(wire) => state.apply_wire(wire),
            AppEvent::BackendClosed => {
                state.activity = ActivityMode::Exited;
                state.push_system("Session worker closed. Press Ctrl+C to exit.".to_owned());
            }
            AppEvent::Paste(text) => {
                state.focus = FocusPane::Input;
                state.insert_str(&text);
            }
            AppEvent::Mouse(m) => {
                handle_mouse(&mut state, &mut backend, m);
                // Pointer motion alone changes nothing on screen now that the log has no
                // hover card, so it must not force a repaint of the whole frame.
                needs_draw = m.kind != MouseEventKind::Moved;
            }
            AppEvent::Key(key) => {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                match handle_key(&mut state, &mut backend, key) {
                    KeyOutcome::Continue => {}
                    KeyOutcome::Quit => should_quit = true,
                }
            }
        }
    }

    backend.shutdown();
    drop(terminal);
    restore_terminal();
    Ok(())
}

fn window_title_for_state(state: &AppState) -> String {
    match state.activity {
        ActivityMode::Thinking | ActivityMode::Streaming => {
            format!("⏳ SourceHarness · Running ({})", state.metrics.task_name)
        }
        ActivityMode::Exited => "✗ SourceHarness · Disconnected".to_owned(),
        ActivityMode::Idle => match &state.last_run_outcome {
            Some(state::RunOutcome::Done { .. }) => {
                format!("✓ SourceHarness · Done ({})", state.metrics.task_name)
            }
            Some(state::RunOutcome::Failed { .. }) => {
                format!("✗ SourceHarness · Failed ({})", state.metrics.task_name)
            }
            Some(state::RunOutcome::Paused { .. }) => {
                format!("⏸ SourceHarness · Paused ({})", state.metrics.task_name)
            }
            None => format!("SourceHarness · {}", state.metrics.task_name),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::window_title_for_state;
    use crate::state::{ActivityMode, AppState, RunOutcome};

    #[cfg(windows)]
    #[test]
    fn console_mouse_modes_are_paired_and_include_hover_motion() {
        // Every mode switched on has to be switched back off, or the terminal keeps reporting
        // mouse motion after the TUI exits.
        fn modes(seq: &str) -> Vec<String> {
            seq.split("\x1b[?")
                .skip(1)
                .filter_map(|part| part.strip_suffix('h').or_else(|| part.strip_suffix('l')))
                .map(str::to_owned)
                .collect()
        }

        assert_eq!(modes(super::CONSOLE_MODES_ON), modes(super::CONSOLE_MODES_OFF));
        assert!(
            modes(super::CONSOLE_MODES_ON)
                .iter()
                .any(|mode| mode == "1003"),
            "hover motion needs DECSET 1003, which 1002 alone does not report"
        );
    }

    #[test]
    fn synchronized_output_modes_open_and_close_the_frame() {
        assert!(super::SYNC_FRAME_ON.ends_with("2026h"), "a frame opens with 2026h");
        assert!(super::SYNC_FRAME_OFF.ends_with("2026l"), "a frame closes with 2026l");
    }

    fn titled(outcome: Option<RunOutcome>, activity: ActivityMode) -> String {
        let mut state = AppState::new();
        state.metrics.task_name = "nightly".to_owned();
        state.activity = activity;
        state.last_run_outcome = outcome;
        window_title_for_state(&state)
    }

    #[test]
    fn window_title_states_the_run_status_a_window_switcher_can_show() {
        assert_eq!(titled(None, ActivityMode::Idle), "SourceHarness · nightly");
        assert_eq!(
            titled(None, ActivityMode::Thinking),
            "⏳ SourceHarness · Running (nightly)"
        );
        assert_eq!(
            titled(None, ActivityMode::Streaming),
            "⏳ SourceHarness · Running (nightly)"
        );
        assert_eq!(
            titled(None, ActivityMode::Exited),
            "✗ SourceHarness · Disconnected"
        );
        assert_eq!(
            titled(
                Some(RunOutcome::Done { wall_ms: 1_200, turns: 2, steps: 5 }),
                ActivityMode::Idle
            ),
            "✓ SourceHarness · Done (nightly)"
        );
        assert_eq!(
            titled(Some(RunOutcome::Failed { wall_ms: 900 }), ActivityMode::Idle),
            "✗ SourceHarness · Failed (nightly)"
        );
        assert_eq!(
            titled(Some(RunOutcome::Paused { round: 3 }), ActivityMode::Idle),
            "⏸ SourceHarness · Paused (nightly)"
        );
    }
}
