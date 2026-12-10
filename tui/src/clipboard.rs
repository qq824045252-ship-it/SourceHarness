use crate::state::AppState;
use std::io::{self, Write};
use std::process::{Command, Stdio};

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

pub(crate) fn copy_and_report(state: &mut AppState, text: &str) {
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
    use super::base64_encode;

    #[test]
    fn base64_encoding_matches_rfc4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"a"), "YQ==");
        assert_eq!(base64_encode(b"ab"), "YWI=");
        assert_eq!(base64_encode(b"abc"), "YWJj");
        assert_eq!(base64_encode(b"abcd"), "YWJjZA==");
        assert_eq!(base64_encode("你好".as_bytes()), "5L2g5aW9");
    }
}
