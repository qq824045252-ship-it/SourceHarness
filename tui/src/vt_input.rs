//! Protocol-level Virtual Terminal (VT) input parser and Windows `CONIN$` reader.
//!
//! On Windows, `crossterm` reads legacy Win32 `KEY_EVENT_RECORD`s via
//! `ReadConsoleInputW` and never emits `Event::Paste`, causing multi-line pastes
//! to arrive as raw `Enter` keystrokes. Enabling `ENABLE_VIRTUAL_TERMINAL_INPUT`
//! on `CONIN$` makes Windows Terminal deliver standard VT sequences—including
//! deterministic `\x1b[200~ ... \x1b[201~` bracketed paste, SGR mouse events,
//! and UTF-16/UTF-8 text—without timing heuristics.

use crate::protocol::AppEvent;
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
#[cfg(windows)]
use std::sync::mpsc::Sender;

const PASTE_END: &str = "\x1b[201~";

#[derive(Debug, Default)]
enum ParseState {
    #[default]
    Normal,
    Esc,
    Ss3,
    Csi(String),
    InPaste(String),
}

#[derive(Debug, Default)]
pub struct VtParser {
    state: ParseState,
}

impl VtParser {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(any(windows, test))]
    pub fn has_pending_esc(&self) -> bool {
        matches!(self.state, ParseState::Esc)
    }

    #[cfg(any(windows, test))]
    pub fn flush_pending_esc(&mut self, out: &mut Vec<AppEvent>) {
        if matches!(self.state, ParseState::Esc) {
            self.state = ParseState::Normal;
            out.push(key_event(KeyCode::Esc, KeyModifiers::NONE));
        }
    }

    pub fn push_str(&mut self, chunk: &str, out: &mut Vec<AppEvent>) {
        for ch in chunk.chars() {
            self.push_char(ch, out);
        }
    }

    fn push_char(&mut self, ch: char, out: &mut Vec<AppEvent>) {
        match &mut self.state {
            ParseState::InPaste(buf) => {
                buf.push(ch);
                if buf.ends_with(PASTE_END) {
                    let keep = buf.len() - PASTE_END.len();
                    buf.truncate(keep);
                    let content = std::mem::take(buf);
                    self.state = ParseState::Normal;
                    if !content.is_empty() {
                        out.push(AppEvent::Paste(content));
                    }
                }
            }
            ParseState::Normal => match ch {
                '\x1b' => self.state = ParseState::Esc,
                '\r' | '\n' => out.push(key_event(KeyCode::Enter, KeyModifiers::NONE)),
                '\t' => out.push(key_event(KeyCode::Tab, KeyModifiers::NONE)),
                '\x7f' | '\x08' => out.push(key_event(KeyCode::Backspace, KeyModifiers::NONE)),
                c if (c as u32) >= 1 && (c as u32) <= 26 => {
                    let letter = (b'a' + (c as u8) - 1) as char;
                    out.push(key_event(KeyCode::Char(letter), KeyModifiers::CONTROL));
                }
                c if !c.is_control() => out.push(key_event(KeyCode::Char(c), KeyModifiers::NONE)),
                _ => {}
            },
            ParseState::Esc => match ch {
                '[' => self.state = ParseState::Csi(String::new()),
                'O' => self.state = ParseState::Ss3,
                '\x1b' => {
                    out.push(key_event(KeyCode::Esc, KeyModifiers::NONE));
                }
                '\r' | '\n' => {
                    self.state = ParseState::Normal;
                    out.push(key_event(KeyCode::Enter, KeyModifiers::ALT));
                }
                c if !c.is_control() => {
                    self.state = ParseState::Normal;
                    out.push(key_event(KeyCode::Char(c), KeyModifiers::ALT));
                }
                _ => {
                    self.state = ParseState::Normal;
                }
            },
            ParseState::Ss3 => {
                self.state = ParseState::Normal;
                let code = match ch {
                    'A' => Some(KeyCode::Up),
                    'B' => Some(KeyCode::Down),
                    'C' => Some(KeyCode::Right),
                    'D' => Some(KeyCode::Left),
                    'H' => Some(KeyCode::Home),
                    'F' => Some(KeyCode::End),
                    _ => None,
                };
                if let Some(code) = code {
                    out.push(key_event(code, KeyModifiers::NONE));
                }
            }
            ParseState::Csi(buf) => {
                if ('@'..='~').contains(&ch) {
                    let params = std::mem::take(buf);
                    self.state = ParseState::Normal;
                    self.dispatch_csi(&params, ch, out);
                } else if buf.len() < 64 {
                    buf.push(ch);
                } else {
                    self.state = ParseState::Normal;
                }
            }
        }
    }

    fn dispatch_csi(&mut self, params: &str, final_ch: char, out: &mut Vec<AppEvent>) {
        if params == "200" && final_ch == '~' {
            self.state = ParseState::InPaste(String::new());
            return;
        }
        if let Some(rest) = params.strip_prefix('<') {
            if matches!(final_ch, 'M' | 'm') {
                if let Some(ev) = parse_sgr_mouse(rest, final_ch == 'm') {
                    out.push(AppEvent::Mouse(ev));
                }
            }
            return;
        }

        let parts: Vec<&str> = params.split(';').collect();
        let mods = parts
            .get(1)
            .and_then(|s| s.parse::<u8>().ok())
            .map(decode_csi_modifiers)
            .unwrap_or(KeyModifiers::NONE);

        match final_ch {
            'A' => out.push(key_event(KeyCode::Up, mods)),
            'B' => out.push(key_event(KeyCode::Down, mods)),
            'C' => out.push(key_event(KeyCode::Right, mods)),
            'D' => out.push(key_event(KeyCode::Left, mods)),
            'H' => out.push(key_event(KeyCode::Home, mods)),
            'F' => out.push(key_event(KeyCode::End, mods)),
            'Z' => out.push(key_event(KeyCode::BackTab, KeyModifiers::SHIFT)),
            'u' => {
                // Kitty / xterm CSI-u keyboard protocol (e.g. Shift+Enter = `13;2u`)
                if parts.first() == Some(&"13") {
                    out.push(key_event(KeyCode::Enter, mods));
                } else if parts.first() == Some(&"27") {
                    out.push(key_event(KeyCode::Esc, mods));
                }
            }
            '~' => {
                // xterm modifyOtherKeys Enter: `27;<mod>;13~`
                if parts.first() == Some(&"27") && parts.get(2) == Some(&"13") {
                    out.push(key_event(KeyCode::Enter, mods));
                    return;
                }
                let code = match parts.first().copied() {
                    Some("1" | "7") => Some(KeyCode::Home),
                    Some("3") => Some(KeyCode::Delete),
                    Some("4" | "8") => Some(KeyCode::End),
                    Some("5") => Some(KeyCode::PageUp),
                    Some("6") => Some(KeyCode::PageDown),
                    _ => None,
                };
                if let Some(code) = code {
                    out.push(key_event(code, mods));
                }
            }
            _ => {}
        }
    }
}

fn key_event(code: KeyCode, modifiers: KeyModifiers) -> AppEvent {
    AppEvent::Key(KeyEvent {
        code,
        modifiers,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    })
}

fn decode_csi_modifiers(code: u8) -> KeyModifiers {
    let bits = code.saturating_sub(1);
    let mut mods = KeyModifiers::NONE;
    if bits & 1 != 0 {
        mods |= KeyModifiers::SHIFT;
    }
    if bits & 2 != 0 {
        mods |= KeyModifiers::ALT;
    }
    if bits & 4 != 0 {
        mods |= KeyModifiers::CONTROL;
    }
    mods
}

fn parse_sgr_mouse(params: &str, is_release: bool) -> Option<MouseEvent> {
    let mut it = params.split(';');
    let cb: u16 = it.next()?.parse().ok()?;
    let cx: u16 = it.next()?.parse().ok()?;
    let cy: u16 = it.next()?.parse().ok()?;
    let column = cx.saturating_sub(1);
    let row = cy.saturating_sub(1);

    let mut modifiers = KeyModifiers::NONE;
    if cb & 4 != 0 {
        modifiers |= KeyModifiers::SHIFT;
    }
    if cb & 8 != 0 {
        modifiers |= KeyModifiers::ALT;
    }
    if cb & 16 != 0 {
        modifiers |= KeyModifiers::CONTROL;
    }

    let button_bits = cb & 3;
    let kind = if cb & 64 != 0 {
        match button_bits {
            0 => MouseEventKind::ScrollUp,
            1 => MouseEventKind::ScrollDown,
            _ => return None,
        }
    } else if cb & 32 != 0 {
        // Button field 3 with the motion bit set means "moved with no button held", which is the
        // pure hover the conversation scroll column raises its card for.
        match button_bits {
            0 => MouseEventKind::Drag(MouseButton::Left),
            1 => MouseEventKind::Drag(MouseButton::Middle),
            2 => MouseEventKind::Drag(MouseButton::Right),
            _ => MouseEventKind::Moved,
        }
    } else {
        let btn = match button_bits {
            0 => MouseButton::Left,
            1 => MouseButton::Middle,
            2 => MouseButton::Right,
            _ => return None,
        };
        if is_release {
            MouseEventKind::Up(btn)
        } else {
            MouseEventKind::Down(btn)
        }
    };

    Some(MouseEvent {
        kind,
        column,
        row,
        modifiers,
    })
}

#[cfg(windows)]
mod win_vt {
    use super::*;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::thread;
    use windows_sys::Win32::Foundation::{INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Console::{
        GetConsoleMode, GetStdHandle, PeekConsoleInputW, ReadConsoleInputW, ReadConsoleW,
        SetConsoleMode, ENABLE_ECHO_INPUT, ENABLE_EXTENDED_FLAGS, ENABLE_LINE_INPUT,
        ENABLE_MOUSE_INPUT, ENABLE_PROCESSED_INPUT, ENABLE_QUICK_EDIT_MODE,
        ENABLE_VIRTUAL_TERMINAL_INPUT, INPUT_RECORD, STD_INPUT_HANDLE,
    };
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    static SAVED_MODE_VALID: AtomicBool = AtomicBool::new(false);
    static SAVED_MODE: AtomicU32 = AtomicU32::new(0);

    pub fn enable_windows_vt_input() -> Result<(), String> {
        unsafe {
            let h = GetStdHandle(STD_INPUT_HANDLE);
            if h.is_null() || h == INVALID_HANDLE_VALUE {
                return Err("STD_INPUT_HANDLE unavailable".to_owned());
            }
            let mut orig: u32 = 0;
            if GetConsoleMode(h, &mut orig) == 0 {
                return Err(format!("GetConsoleMode failed: {}", std::io::Error::last_os_error()));
            }
            SAVED_MODE.store(orig, Ordering::SeqCst);
            SAVED_MODE_VALID.store(true, Ordering::SeqCst);
            let next = (orig
                & !(ENABLE_LINE_INPUT
                    | ENABLE_ECHO_INPUT
                    | ENABLE_PROCESSED_INPUT
                    | ENABLE_MOUSE_INPUT
                    | ENABLE_QUICK_EDIT_MODE))
                | ENABLE_VIRTUAL_TERMINAL_INPUT
                | ENABLE_EXTENDED_FLAGS;
            if SetConsoleMode(h, next) == 0 {
                return Err(format!("SetConsoleMode failed: {}", std::io::Error::last_os_error()));
            }
            Ok(())
        }
    }

    pub fn restore_windows_vt_input() {
        if SAVED_MODE_VALID.swap(false, Ordering::SeqCst) {
            unsafe {
                let h = GetStdHandle(STD_INPUT_HANDLE);
                if !h.is_null() && h != INVALID_HANDLE_VALUE {
                    let _ = SetConsoleMode(h, SAVED_MODE.load(Ordering::SeqCst));
                }
            }
        }
    }

    pub fn spawn_windows_vt_reader(tx: Sender<AppEvent>) {
        thread::spawn(move || {
            let h = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
            if h.is_null() || h == INVALID_HANDLE_VALUE {
                return;
            }
            let mut parser = VtParser::new();
            let mut events = Vec::new();
            let mut pending_high_surrogate: Option<u16> = None;
            let mut buf = [0u16; 1024];

            loop {
                let wait_ms = if parser.has_pending_esc() { 25 } else { 50 };
                let wait = unsafe { WaitForSingleObject(h, wait_ms) };
                if wait == WAIT_TIMEOUT {
                    if parser.has_pending_esc() {
                        parser.flush_pending_esc(&mut events);
                        for ev in events.drain(..) {
                            if tx.send(ev).is_err() {
                                return;
                            }
                        }
                    }
                    continue;
                }
                if wait != WAIT_OBJECT_0 {
                    break;
                }

                // Drain non-key or key-up records so ReadConsoleW never blocks on them.
                let mut rec: INPUT_RECORD = unsafe { std::mem::zeroed() };
                let mut peeked: u32 = 0;
                if unsafe { PeekConsoleInputW(h, &mut rec, 1, &mut peeked) } == 0 || peeked == 0 {
                    continue;
                }
                let is_key_down =
                    rec.EventType == 1 && unsafe { rec.Event.KeyEvent.bKeyDown != 0 };
                if !is_key_down {
                    let mut discarded: u32 = 0;
                    let _ = unsafe { ReadConsoleInputW(h, &mut rec, 1, &mut discarded) };
                    continue;
                }

                let mut read_units: u32 = 0;
                let ok = unsafe {
                    ReadConsoleW(
                        h,
                        buf.as_mut_ptr().cast(),
                        buf.len() as u32,
                        &mut read_units,
                        ptr::null(),
                    )
                };
                if ok == 0 {
                    break;
                }
                if read_units == 0 {
                    continue;
                }

                let mut units = Vec::with_capacity(read_units as usize + 1);
                if let Some(hi) = pending_high_surrogate.take() {
                    units.push(hi);
                }
                units.extend_from_slice(&buf[..read_units as usize]);
                if let Some(&last) = units.last() {
                    if (0xD800..=0xDBFF).contains(&last) {
                        pending_high_surrogate = units.pop();
                    }
                }
                let chunk = String::from_utf16_lossy(&units);
                parser.push_str(&chunk, &mut events);
                for ev in events.drain(..) {
                    if tx.send(ev).is_err() {
                        return;
                    }
                }
            }
        });
    }
}

#[cfg(windows)]
pub use win_vt::{enable_windows_vt_input, restore_windows_vt_input, spawn_windows_vt_reader};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bracketed_paste_keeps_multiline_chinese_and_embedded_esc_atomic() {
        let mut parser = VtParser::new();
        let mut out = Vec::new();
        parser.push_str("\x1b[200~第一行\r\n第二行\n第三行", &mut out);
        assert!(out.is_empty(), "must buffer until end marker");
        parser.push_str("结尾\x1b[201~", &mut out);
        assert_eq!(out.len(), 1);
        match &out[0] {
            AppEvent::Paste(text) => assert_eq!(text, "第一行\r\n第二行\n第三行结尾"),
            other => panic!("expected Paste, got {other:?}"),
        }
    }

    #[test]
    fn distinguishes_lone_esc_from_csi_arrows_and_ctrl_keys() {
        let mut parser = VtParser::new();
        let mut out = Vec::new();
        parser.push_str("\x1b", &mut out);
        assert!(parser.has_pending_esc());
        assert!(out.is_empty());
        parser.flush_pending_esc(&mut out);
        assert!(matches!(
            out[0],
            AppEvent::Key(KeyEvent { code: KeyCode::Esc, .. })
        ));

        out.clear();
        parser.push_str("\x1b[A\x1b[1;3B\x03\r", &mut out);
        assert_eq!(out.len(), 4);
        assert!(matches!(
            out[0],
            AppEvent::Key(KeyEvent { code: KeyCode::Up, modifiers: KeyModifiers::NONE, .. })
        ));
        assert!(matches!(
            out[1],
            AppEvent::Key(KeyEvent { code: KeyCode::Down, modifiers: KeyModifiers::ALT, .. })
        ));
        assert!(matches!(
            out[2],
            AppEvent::Key(KeyEvent { code: KeyCode::Char('c'), modifiers: KeyModifiers::CONTROL, .. })
        ));
        assert!(matches!(
            out[3],
            AppEvent::Key(KeyEvent { code: KeyCode::Enter, modifiers: KeyModifiers::NONE, .. })
        ));
    }

    #[test]
    fn parses_sgr_mouse_click_drag_and_scroll() {
        let mut parser = VtParser::new();
        let mut out = Vec::new();
        parser.push_str("\x1b[<0;10;5M\x1b[<32;12;5M\x1b[<0;12;5m\x1b[<64;10;5M", &mut out);
        assert_eq!(out.len(), 4);
        assert!(matches!(
            out[0],
            AppEvent::Mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: 9, row: 4, .. })
        ));
        assert!(matches!(
            out[1],
            AppEvent::Mouse(MouseEvent { kind: MouseEventKind::Drag(MouseButton::Left), column: 11, row: 4, .. })
        ));
        assert!(matches!(
            out[2],
            AppEvent::Mouse(MouseEvent { kind: MouseEventKind::Up(MouseButton::Left), column: 11, row: 4, .. })
        ));
        assert!(matches!(
            out[3],
            AppEvent::Mouse(MouseEvent { kind: MouseEventKind::ScrollUp, column: 9, row: 4, .. })
        ));
    }

    #[test]
    fn parses_hover_motion_without_a_button_as_moved() {
        let mut parser = VtParser::new();
        let mut out = Vec::new();
        // 35 is the motion bit (32) plus button field 3: the terminal's "pointer moved with no
        // button held", which is what the conversation scroll column hovers on.
        parser.push_str("\x1b[<35;20;7M", &mut out);
        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0],
            AppEvent::Mouse(MouseEvent { kind: MouseEventKind::Moved, column: 19, row: 6, .. })
        ));
    }
}
