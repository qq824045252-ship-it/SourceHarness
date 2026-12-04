mod protocol;
mod state;
mod ui;
#[cfg(any(windows, test))]
mod vt_input;

#[cfg(not(windows))]
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event,
};
use crossterm::event::{KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use protocol::{AppEvent, BackendClient};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use source_harness::config::load_gateway_config_with_profile;
use source_harness::session::Commands;
use source_harness::transport::GatewayConfig;
use state::{ActivityMode, AppState, FocusPane, HitTarget, PointerPane, TextSelection};
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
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
            "Usage:\n  source_harness-tui [--root <dir>] [--session <name>] [--checks <file>] [--profile <name>] [--model <m>] [--effort <e>] [--max-turns <n>] [--context-window <n>] [--max-handoffs <n>] [--rot-gc-pct <n>]"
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
    let mut session = "default".to_owned();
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
                session = val.clone();
                i += 2;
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
    Ok(CliOpts {
        root,
        session,
        checks,
        cfg,
    })
}

fn restore_terminal() {
    #[cfg(windows)]
    vt_input::restore_windows_vt_input();
    let _ = disable_raw_mode();
    let mut stdout = io::stdout();
    #[cfg(windows)]
    {
        let _ = write!(stdout, "\x1b[?1000l\x1b[?1002l\x1b[?1006l\x1b[?2004l");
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
        write!(stdout, "\x1b[?1000h\x1b[?1002h\x1b[?1006h\x1b[?2004h").map_err(|e| e.to_string())?;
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
    while !should_quit {
        let title = window_title_for_state(&state);
        if title != last_title {
            let mut out = io::stdout();
            let _ = write!(out, "\x1b]0;{title}\x07");
            let _ = out.flush();
            last_title = title;
        }
        terminal
            .draw(|f| ui::draw(f, &mut state))
            .map_err(|e| e.to_string())?;

        let Ok(ev) = rx.recv() else { break };
        match ev {
            AppEvent::Tick => state.on_tick(),
            AppEvent::Resize(w) => state.on_resize(w),
            AppEvent::Wire(wire) => state.apply_wire(wire),
            AppEvent::BackendClosed => {
                state.activity = ActivityMode::Exited;
                state.push_system("Backend process exited. Press Ctrl+C to close.".to_owned());
            }
            AppEvent::Paste(text) => {
                state.focus = FocusPane::Input;
                state.insert_str(&text);
            }
            AppEvent::Mouse(m) => handle_mouse(&mut state, &mut backend, m),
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

enum KeyOutcome {
    Continue,
    Quit,
}

fn handle_key(
    state: &mut AppState,
    backend: &mut BackendClient,
    key: crossterm::event::KeyEvent,
) -> KeyOutcome {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    if ctrl && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C')) {
        return KeyOutcome::Quit;
    }
    if ctrl && matches!(key.code, KeyCode::Char('b') | KeyCode::Char('B')) {
        state.toggle_sidebar();
        return KeyOutcome::Continue;
    }
    if ctrl && matches!(key.code, KeyCode::Char('t') | KeyCode::Char('T')) {
        if !state.sidebar_open {
            state.toggle_sidebar();
        }
        state.focus = if state.focus == FocusPane::Timeline {
            state.pending_rollback = None;
            FocusPane::Input
        } else {
            FocusPane::Timeline
        };
        // Reveal the selected node when the pane takes focus, not on the first arrow key.
        state.timeline_follow_selection = state.focus == FocusPane::Timeline;
        return KeyOutcome::Continue;
    }
    if ctrl && matches!(key.code, KeyCode::Char('o') | KeyCode::Char('O')) {
        if let Some(reference) = state.toggle_selected_tool_detail() {
            let _ = backend.send_inspect(&reference);
        }
        return KeyOutcome::Continue;
    }
    if ctrl && matches!(key.code, KeyCode::Char('k') | KeyCode::Char('K')) {
        state.toggle_latest_thinking();
        return KeyOutcome::Continue;
    }
    if ctrl && matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
        let to_copy = state
            .extract_selection_text()
            .or_else(|| state.latest_assistant_text().map(str::to_owned));
        if let Some(text) = to_copy {
            copy_and_report(state, &text);
        } else {
            state.set_copy_toast("Nothing to copy yet".to_owned());
        }
        return KeyOutcome::Continue;
    }
    if key.code == KeyCode::PageUp {
        state.scroll_from_bottom = state.scroll_from_bottom.saturating_add(10);
        return KeyOutcome::Continue;
    }
    if key.code == KeyCode::PageDown {
        state.scroll_from_bottom = state.scroll_from_bottom.saturating_sub(10);
        return KeyOutcome::Continue;
    }
    if key.code == KeyCode::Tab && !ctrl && !alt {
        state.toggle_latest_tool_group();
        return KeyOutcome::Continue;
    }

    if state.focus == FocusPane::Timeline {
        match key.code {
            KeyCode::Esc => {
                if state.pending_rollback.is_some() {
                    state.pending_rollback = None;
                } else {
                    state.focus = FocusPane::Input;
                }
            }
            KeyCode::Up => state.move_timeline_selection(-1),
            KeyCode::Down => state.move_timeline_selection(1),
            KeyCode::Enter | KeyCode::Char(' ') => state.toggle_selected_timeline_node_expanded(),
            KeyCode::Char('r') => {
                if let Some((_, node)) = state.selected_timeline_node() {
                    if let Some(target) = node.target_seq.or(node.seq) {
                        let confirmed = state
                            .pending_rollback
                            .as_ref()
                            .is_some_and(|p| p.to_event == target);
                        if confirmed {
                            state.pending_rollback = None;
                            if let Err(err) = backend.send_rollback(target) {
                                state.push_system(format!("✗ rollback failed: {err}"));
                            }
                        } else if let Err(err) = backend.send_rollback_preview(target) {
                            state.push_system(format!("✗ rollback preview failed: {err}"));
                        }
                    }
                }
            }
            KeyCode::Char('b') => {
                if let Some((_, node)) = state.selected_timeline_node() {
                    if let Some(seq) = node.seq {
                        let branch_name = format!("exp-from-{seq}");
                        if let Err(err) = backend.send_branch(seq, &branch_name) {
                            state.push_system(format!("✗ branch failed: {err}"));
                        }
                    }
                }
            }
            KeyCode::Char('h') => {
                if let Err(err) = backend.send_handoff(Some("Manual checkpoint from TUI")) {
                    state.push_system(format!("✗ handoff failed: {err}"));
                }
            }
            _ => {}
        }
        return KeyOutcome::Continue;
    }

    // Input pane keys
    match key.code {
        KeyCode::Esc => {
            if state.is_running() {
                if let Err(err) = backend.send_cancel() {
                    state.push_system(format!("✗ cancel failed: {err}"));
                } else {
                    state.push_system("⏹ Cancelling current run...".to_owned());
                }
            } else {
                state.selection = None;
            }
        }
        KeyCode::Up if alt => state.cycle_selected_tool(-1),
        KeyCode::Down if alt => state.cycle_selected_tool(1),
        KeyCode::Up => state.scroll_input(-1),
        KeyCode::Down => state.scroll_input(1),
        KeyCode::Enter if shift || alt => state.insert_char('\n'),
        KeyCode::Enter => {
            let text = state.take_input();
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return KeyOutcome::Continue;
            }
            if trimmed == ":resume" {
                let _ = backend.send_resume();
                state.push_system("Resuming session...".to_owned());
                return KeyOutcome::Continue;
            }
            if trimmed == ":stop" || trimmed == ":cancel" {
                if let Err(err) = backend.send_cancel() {
                    state.push_system(format!("✗ cancel failed: {err}"));
                } else {
                    state.push_system("⏹ Cancelling current run...".to_owned());
                }
                return KeyOutcome::Continue;
            }
            if trimmed == ":handoff" {
                let _ = backend.send_handoff(None);
                return KeyOutcome::Continue;
            }
            if trimmed == ":copy" {
                if let Some(text) = state.latest_assistant_text().map(str::to_owned) {
                    copy_and_report(state, &text);
                } else {
                    state.set_copy_toast("No assistant reply to copy".to_owned());
                }
                return KeyOutcome::Continue;
            }
            if trimmed == ":quit" || trimmed == ":exit" {
                return KeyOutcome::Quit;
            }
            if state.is_running()
                || matches!(state.last_run_outcome, Some(state::RunOutcome::Paused { .. }))
            {
                let resuming_pause = !state.is_running();
                state.push_steer(trimmed.to_owned());
                if resuming_pause {
                    state.last_run_outcome = None;
                    state.activity = ActivityMode::Thinking;
                    state.phase_started = Some(std::time::Instant::now());
                }
                if let Err(err) = backend.send_steer(trimmed) {
                    state.push_system(format!("✗ steer failed: {err}"));
                    if resuming_pause {
                        state.activity = ActivityMode::Idle;
                    }
                }
            } else {
                state.push_user_prompt(trimmed.to_owned());
                if let Err(err) = backend.send_prompt(trimmed) {
                    state.push_system(format!("✗ prompt failed: {err}"));
                    state.activity = ActivityMode::Idle;
                }
            }
        }
        KeyCode::Char('a' | 'A') if ctrl => state.select_all_input(),
        KeyCode::Char('u' | 'U') if ctrl => state.clear_input(),
        KeyCode::Char('w' | 'W') if ctrl => state.delete_prev_word(),
        KeyCode::Backspace => state.backspace(),
        KeyCode::Delete => state.delete_forward(),
        KeyCode::Left => state.move_cursor_left(shift),
        KeyCode::Right => state.move_cursor_right(shift),
        KeyCode::Home => state.move_cursor_home(shift),
        KeyCode::End => state.move_cursor_end(shift),
        KeyCode::Char(c) if !ctrl => state.insert_char(c),
        _ => {}
    }
    KeyOutcome::Continue
}

fn handle_mouse(
    state: &mut AppState,
    backend: &mut BackendClient,
    m: crossterm::event::MouseEvent,
) {
    match m.kind {
        MouseEventKind::ScrollUp => match state.pointer_pane(m.column, m.row) {
            PointerPane::Sidebar => state.scroll_timeline(3),
            PointerPane::Input => state.scroll_input(-2),
            _ => {
                state.selection = None;
                state.scroll_from_bottom = state.scroll_from_bottom.saturating_add(3);
            }
        },
        MouseEventKind::ScrollDown => match state.pointer_pane(m.column, m.row) {
            PointerPane::Sidebar => state.scroll_timeline(-3),
            PointerPane::Input => state.scroll_input(2),
            _ => {
                state.selection = None;
                state.scroll_from_bottom = state.scroll_from_bottom.saturating_sub(3);
            }
        },
        MouseEventKind::Down(MouseButton::Left) => {
            match state.pointer_pane(m.column, m.row) {
                PointerPane::Sidebar => {
                    state.selection = None;
                    match state.hit_at(m.column, m.row) {
                        Some(HitTarget::TimelineEpoch(ep_idx)) => {
                            state.focus = FocusPane::Timeline;
                            state.toggle_epoch_collapsed(ep_idx);
                        }
                        Some(HitTarget::TimelineNode(flat_idx)) => {
                            state.click_timeline_node(flat_idx);
                        }
                        _ => {
                            state.focus = FocusPane::Timeline;
                        }
                    }
                }
                PointerPane::Conversation => {
                    state.focus = FocusPane::Input;
                    state.pending_rollback = None;
                    let rel = (m.column - state.convo_area.x, m.row - state.convo_area.y);
                    state.selection = Some(TextSelection {
                        anchor: rel,
                        cursor: rel,
                        dragging: true,
                    });
                }
                PointerPane::Input => {
                    state.selection = None;
                    state.focus = FocusPane::Input;
                    state.pending_rollback = None;
                    let byte = state.input_byte_at(m.column, m.row);
                    state.cursor_byte = byte;
                    state.input_sel_anchor = Some(byte);
                    state.input_dragging = true;
                }
                PointerPane::Outside => {
                    state.selection = None;
                    state.input_dragging = false;
                    state.focus = FocusPane::Input;
                    state.pending_rollback = None;
                }
            }
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            if state.input_dragging {
                if m.row < state.input_area.y.saturating_add(1) {
                    state.scroll_input(-1);
                } else if m.row >= state.input_area.y.saturating_add(state.input_area.height) {
                    state.scroll_input(1);
                }
                state.cursor_byte = state.input_byte_at(m.column, m.row);
                return;
            }
            if let Some(sel) = &mut state.selection {
                if sel.dragging && state.convo_area.width > 0 && state.convo_area.height > 0 {
                    let clamped_col = m.column.clamp(
                        state.convo_area.x,
                        state.convo_area.x.saturating_add(state.convo_area.width),
                    ) - state.convo_area.x;
                    let clamped_row = m.row.clamp(
                        state.convo_area.y,
                        state.convo_area.y.saturating_add(state.convo_area.height.saturating_sub(1)),
                    ) - state.convo_area.y;
                    sel.cursor = (clamped_col, clamped_row);
                }
            }
        }
        MouseEventKind::Up(MouseButton::Left) => {
            if state.input_dragging {
                state.input_dragging = false;
                if state.input_sel_anchor == Some(state.cursor_byte) {
                    state.input_sel_anchor = None;
                }
                return;
            }
            let Some(mut sel) = state.selection else {
                return;
            };
            if !sel.dragging {
                return;
            }
            sel.dragging = false;
            if sel.is_empty() {
                state.selection = None;
                let rel_row = sel.anchor.1 as usize;
                match state.convo_hits.get(rel_row).copied().flatten() {
                    Some(HitTarget::ThinkingHeader(entry_idx)) => {
                        state.toggle_thinking_at(entry_idx);
                    }
                    Some(HitTarget::ToolGroupHeader(entry_idx)) => {
                        state.toggle_tool_group_at(entry_idx);
                    }
                    Some(HitTarget::ToolItem {
                        entry_idx,
                        tool_idx,
                    }) => {
                        if let Some(reference) = state.toggle_tool_detail_at(entry_idx, tool_idx) {
                            let _ = backend.send_inspect(&reference);
                        }
                    }
                    _ => {}
                }
            } else {
                state.selection = Some(sel);
                if let Some(text) = state.extract_selection_text() {
                    copy_and_report(state, &text);
                }
            }
        }
        _ => {}
    }
}

#[derive(Clone, Copy)]
enum CopySink {
    Native,
    Osc52,
}

impl CopySink {
    fn label(self) -> &'static str {
        match self {
            CopySink::Native => "clipboard",
            CopySink::Osc52 => "OSC 52",
        }
    }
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

fn copy_and_report(state: &mut AppState, text: &str) {
    let count = text.chars().count();
    match copy_to_clipboard(text) {
        Ok(sink) => state.set_copy_toast(format!("✓ Copied {count} chars via {}", sink.label())),
        Err(err) => state.set_copy_toast(format!("✗ copy failed: {err}")),
    }
}

fn copy_to_clipboard(text: &str) -> Result<CopySink, String> {
    // 1. Emit OSC 52 so modern terminals (Windows Terminal, iTerm2, WezTerm, Alacritty, tmux)
    //    update the clipboard even over SSH. Terminals acknowledge nothing, so a clean write
    //    only proves the escape sequence reached stdout.
    let encoded = base64_encode(text.as_bytes());
    let mut stdout = io::stdout();
    let osc_written = write!(stdout, "\x1b]52;c;{encoded}\x07").is_ok() && stdout.flush().is_ok();

    // 2. Also write via the native OS clipboard utility when available.
    let candidates: &[(&str, &[&str])] = if cfg!(windows) {
        &[("clip", &[])]
    } else if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    };
    for (prog, args) in candidates {
        let Ok(mut child) = Command::new(prog)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        let mut stdin_ok = true;
        if let Some(mut stdin) = child.stdin.take() {
            if cfg!(windows) {
                // Windows clip.exe reads UTF-16LE cleanly when prefixed with a BOM,
                // avoiding ACP/GBK mojibake on CJK text.
                let mut utf16_bytes = Vec::with_capacity(2 + text.len() * 2);
                utf16_bytes.extend_from_slice(&[0xFF, 0xFE]);
                for unit in text.encode_utf16() {
                    utf16_bytes.extend_from_slice(&unit.to_le_bytes());
                }
                stdin_ok = stdin.write_all(&utf16_bytes).is_ok();
            } else {
                stdin_ok = stdin.write_all(text.as_bytes()).is_ok();
            }
        }
        // Reap the child even when the write failed, so a broken pipe never leaves a zombie.
        let exited_ok = child.wait().is_ok_and(|status| status.success());
        if stdin_ok && exited_ok {
            return Ok(CopySink::Native);
        }
    }
    if osc_written {
        Ok(CopySink::Osc52)
    } else {
        Err("no clipboard tool succeeded and OSC 52 could not be written".to_owned())
    }
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{base64_encode, window_title_for_state};
    use crate::state::{ActivityMode, AppState, RunOutcome};

    #[test]
    fn base64_encoding_matches_rfc4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"a"), "YQ==");
        assert_eq!(base64_encode(b"ab"), "YWI=");
        assert_eq!(base64_encode(b"abc"), "YWJj");
        assert_eq!(base64_encode(b"abcd"), "YWJjZA==");
        assert_eq!(base64_encode("你好".as_bytes()), "5L2g5aW9");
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
