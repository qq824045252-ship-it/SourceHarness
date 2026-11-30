mod protocol;
mod state;
mod ui;

use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
    MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use protocol::{AppEvent, BackendClient};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use state::{ActivityMode, AppState, FocusPane};
use std::io;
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

fn parse_cli() -> Result<(PathBuf, Vec<String>), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "Usage:\n  source_harness-tui [--exe <path-to-source_harness>] [--root <dir>] [--session <name>] [--checks <file>] [--model <m>] [--effort <e>] [--max-turns <n>] [--context-window <n>] [--max-handoffs <n>] [--rot-gc-pct <n>]"
        );
        std::process::exit(0);
    }
    let mut exe_override: Option<PathBuf> = None;
    let mut forwarded = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--exe" {
            let val = args.get(i + 1).ok_or("Missing value for --exe")?;
            exe_override = Some(PathBuf::from(val));
            i += 2;
        } else {
            forwarded.push(args[i].clone());
            i += 1;
        }
    }
    let exe = exe_override.unwrap_or_else(default_backend_exe);
    Ok((exe, forwarded))
}

fn default_backend_exe() -> PathBuf {
    let bin_name = if cfg!(windows) {
        "source_harness.exe"
    } else {
        "source_harness"
    };
    if let Ok(cur) = std::env::current_exe() {
        if let Some(dir) = cur.parent() {
            let sibling = dir.join(bin_name);
            if sibling.is_file() {
                return sibling;
            }
        }
    }
    PathBuf::from(bin_name)
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    let mut stdout = io::stdout();
    let _ = execute!(stdout, LeaveAlternateScreen, DisableMouseCapture);
}

fn run() -> Result<(), String> {
    let (exe, forwarded) = parse_cli()?;
    let (tx, rx) = mpsc::channel::<AppEvent>();
    let mut backend = BackendClient::spawn(&exe, &forwarded, tx.clone())?;

    // Install panic hook so terminal raw mode is always restored on crash.
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        prev_hook(info);
    }));

    enable_raw_mode().map_err(|e| e.to_string())?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture).map_err(|e| e.to_string())?;
    let backend_term = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend_term).map_err(|e| e.to_string())?;

    let mut state = AppState::new();
    if let Ok((cols, _)) = crossterm::terminal::size() {
        state.on_resize(cols);
    }

    // Input reader thread
    let tx_input = tx.clone();
    thread::spawn(move || loop {
        match event::poll(Duration::from_millis(50)) {
            Ok(true) => match event::read() {
                Ok(Event::Key(k)) => {
                    if tx_input.send(AppEvent::Key(k)).is_err() {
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

    // 100ms tick thread for Thinking timer & streaming tok/s refresh
    let tx_tick = tx;
    thread::spawn(move || loop {
        thread::sleep(Duration::from_millis(100));
        if tx_tick.send(AppEvent::Tick).is_err() {
            break;
        }
    });

    let mut should_quit = false;
    while !should_quit {
        terminal
            .draw(|f| ui::draw(f, &state))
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
            AppEvent::Mouse(m) => match m.kind {
                MouseEventKind::ScrollUp => {
                    state.scroll_from_bottom = state.scroll_from_bottom.saturating_add(3);
                }
                MouseEventKind::ScrollDown => {
                    state.scroll_from_bottom = state.scroll_from_bottom.saturating_sub(3);
                }
                _ => {}
            },
            AppEvent::Key(key) => {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                if handle_key(&mut state, &mut backend, key) {
                    should_quit = true;
                }
            }
        }
    }

    backend.send_quit();
    drop(terminal);
    restore_terminal();
    Ok(())
}

fn handle_key(
    state: &mut AppState,
    backend: &mut BackendClient,
    key: crossterm::event::KeyEvent,
) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    if ctrl && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C')) {
        return true;
    }
    if ctrl && matches!(key.code, KeyCode::Char('b') | KeyCode::Char('B')) {
        state.toggle_sidebar();
        return false;
    }
    if ctrl && matches!(key.code, KeyCode::Char('t') | KeyCode::Char('T')) {
        if !state.sidebar_open {
            state.toggle_sidebar();
        }
        state.focus = if state.focus == FocusPane::Timeline {
            FocusPane::Input
        } else {
            FocusPane::Timeline
        };
        return false;
    }
    if ctrl && matches!(key.code, KeyCode::Char('o') | KeyCode::Char('O')) {
        if let Some(reference) = state.toggle_selected_tool_detail() {
            let _ = backend.send_inspect(&reference);
        }
        return false;
    }
    if ctrl && matches!(key.code, KeyCode::Char('k') | KeyCode::Char('K')) {
        state.toggle_latest_thinking();
        return false;
    }
    if key.code == KeyCode::PageUp {
        state.scroll_from_bottom = state.scroll_from_bottom.saturating_add(10);
        return false;
    }
    if key.code == KeyCode::PageDown {
        state.scroll_from_bottom = state.scroll_from_bottom.saturating_sub(10);
        return false;
    }
    if key.code == KeyCode::Tab && !ctrl && !alt {
        state.toggle_latest_tool_group();
        return false;
    }

    if state.focus == FocusPane::Timeline {
        match key.code {
            KeyCode::Esc => state.focus = FocusPane::Input,
            KeyCode::Up => state.move_timeline_selection(-1),
            KeyCode::Down => state.move_timeline_selection(1),
            KeyCode::Char('r') => {
                if let Some((_, node)) = state.selected_timeline_node() {
                    if let Some(target) = node.target_seq.or(node.seq) {
                        if let Err(err) = backend.send_rollback(target) {
                            state.push_system(format!("✗ rollback failed: {err}"));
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
        return false;
    }

    // Input pane keys
    match key.code {
        KeyCode::Up if alt => state.cycle_selected_tool(-1),
        KeyCode::Down if alt => state.cycle_selected_tool(1),
        KeyCode::Enter if shift || alt => state.insert_char('\n'),
        KeyCode::Enter => {
            let text = state.take_input();
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return false;
            }
            if trimmed == ":resume" {
                let _ = backend.send_resume();
                state.push_system("Resuming session...".to_owned());
                return false;
            }
            if trimmed == ":handoff" {
                let _ = backend.send_handoff(None);
                return false;
            }
            if trimmed == ":quit" || trimmed == ":exit" {
                return true;
            }
            if state.is_running() {
                state.push_steer(trimmed.to_owned());
                if let Err(err) = backend.send_steer(trimmed) {
                    state.push_system(format!("✗ steer failed: {err}"));
                }
            } else {
                state.push_user_prompt(trimmed.to_owned());
                if let Err(err) = backend.send_prompt(trimmed) {
                    state.push_system(format!("✗ prompt failed: {err}"));
                    state.activity = ActivityMode::Idle;
                }
            }
        }
        KeyCode::Backspace => state.backspace(),
        KeyCode::Left => state.move_cursor_left(),
        KeyCode::Right => state.move_cursor_right(),
        KeyCode::Home => state.cursor_byte = 0,
        KeyCode::End => state.cursor_byte = state.input.len(),
        KeyCode::Char(c) if !ctrl => state.insert_char(c),
        _ => {}
    }
    false
}
