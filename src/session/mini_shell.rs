//! Pure-synchronous, zero-dependency POSIX mini-shell for `exec` on Windows.
//!
//! Parses and executes the high-frequency POSIX command subset directly via
//! `Command::new` + [`super::runner::ChildGuard`] without spawning `cmd.exe` or
//! PowerShell:
//! - single/double quotes and backslash escapes
//! - `$VAR` / `${VAR}` expansion and inline `KEY=VAL` assignments
//! - `&&`, `||`, `;` sequencing and `|` pipelines
//! - `<`, `>`, `>>`, `2>`, `2>>`, `2>&1` redirections (`/dev/null` and `nul`)
//! - builtins: `cd`, `export`, `unset`, `pwd`, `echo`, `true`, `false`
//!
//! Also handles `~` home expansion, zero-dependency path globs (`*`, `?`, `**`),
//! and MSYS `/<drive>/...` path normalization on Windows while keeping `$PWD`
//! synchronized to native OS paths.
//!
//! Commands outside this subset return a typed [`Fallback`] so `runner::run`
//! routes Windows `cmd` constructs (`%VAR%`, `start`, `dir`, ...) to `cmd.exe`
//! and complex POSIX constructs (`for`/`if`, `$(...)`, `<<`, subshells, `&`)
//! to Git Bash.

use super::runner::{
    read_stream, resolve_program_in_env, wait_all_with_progress, ChildGuard, ProgressCallback,
    RunOutcome, RunSpec, WaitOutcome, NON_INTERACTIVE_ENV, SCRUB_ENV_KEYS,
};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Fallback {
    /// Native Windows `cmd.exe` construct (`%VAR%`, `start`, `dir`, ...).
    Cmd,
    /// Complex POSIX construct (`for`/`if`, `$(...)`, globs, streaming pipes, ...).
    Posix,
}

pub(super) enum ExecAttempt {
    Ran(RunOutcome),
    // The reason is matched only by the Windows dispatch in `runner::run`; on unix
    // `mini_shell` is compiled for its own unit tests, which never inspect it.
    #[cfg_attr(not(windows), allow(dead_code))]
    Fallback(Fallback),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Segment {
    Lit(String),
    Var(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Word {
    segments: Vec<Segment>,
    was_quoted: bool,
    leading_quoted: bool,
}

impl Word {
    fn expand(&self, env: &BTreeMap<String, String>) -> String {
        let mut out = String::new();
        for (idx, seg) in self.segments.iter().enumerate() {
            match seg {
                Segment::Lit(s) => {
                    if idx == 0
                        && !self.was_quoted
                        && (s == "~" || s.starts_with("~/") || s.starts_with("~\\"))
                    {
                        if let Some(home) =
                            lookup_env(env, "HOME").or_else(|| lookup_env(env, "USERPROFILE"))
                        {
                            if s == "~" {
                                out.push_str(home);
                            } else {
                                out.push_str(home.trim_end_matches(['/', '\\']));
                                out.push_str(&s[1..]);
                            }
                            continue;
                        }
                    }
                    out.push_str(s);
                }
                Segment::Var(name) => {
                    if let Some(val) = lookup_env(env, name) {
                        out.push_str(val);
                    }
                }
            }
        }
        out
    }

    fn has_unquoted_glob(&self) -> bool {
        !self.was_quoted
            && self
                .segments
                .iter()
                .any(|s| matches!(s, Segment::Lit(l) if l.contains('*') || l.contains('?')))
    }

    fn as_plain_literal(&self) -> Option<&str> {
        if self.was_quoted || self.segments.len() != 1 {
            return None;
        }
        match &self.segments[0] {
            Segment::Lit(s) => Some(s.as_str()),
            Segment::Var(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Word(Word),
    And,       // &&
    Or,        // ||
    Semi,      // ;
    Pipe,      // |
    In,        // <
    OutTrunc,  // >
    OutAppend, // >>
    ErrTrunc,  // 2>
    ErrAppend, // 2>>
    ErrToOut,  // 2>&1
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cond {
    Always,
    And,
    Or,
}

#[derive(Debug, Clone)]
enum Redir {
    Stdin(Word),
    StdoutTrunc(Word),
    StdoutAppend(Word),
    StderrTrunc(Word),
    StderrAppend(Word),
    StderrToStdout,
}

#[derive(Debug, Clone)]
struct SimpleCmd {
    env: Vec<(String, Word)>,
    argv: Vec<Word>,
    redirs: Vec<Redir>,
}

type Pipeline = Vec<SimpleCmd>;
type Script = Vec<(Cond, Pipeline)>;

fn lookup_env<'a>(env: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    if let Some(v) = env.get(key) {
        return Some(v.as_str());
    }
    #[cfg(windows)]
    {
        for (k, v) in env {
            if k.eq_ignore_ascii_case(key) {
                return Some(v.as_str());
            }
        }
    }
    None
}

fn set_env(env: &mut BTreeMap<String, String>, key: String, val: String) {
    #[cfg(windows)]
    {
        let existing = env
            .keys()
            .find(|k| k.eq_ignore_ascii_case(&key))
            .cloned();
        if let Some(old_k) = existing {
            env.remove(&old_k);
        }
    }
    env.insert(key, val);
}

fn remove_env(env: &mut BTreeMap<String, String>, key: &str) {
    #[cfg(windows)]
    {
        let existing: Vec<String> = env
            .keys()
            .filter(|k| k.eq_ignore_ascii_case(key))
            .cloned()
            .collect();
        for k in existing {
            env.remove(&k);
        }
    }
    #[cfg(not(windows))]
    {
        env.remove(key);
    }
}

fn is_var_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn is_var_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn split_assignment(word: &Word) -> Option<(String, Word)> {
    if word.leading_quoted || word.segments.is_empty() {
        return None;
    }
    let Segment::Lit(first) = &word.segments[0] else {
        return None;
    };
    let eq = first.find('=')?;
    let name = &first[..eq];
    if name.is_empty()
        || !name.chars().next().is_some_and(is_var_start)
        || !name.chars().all(is_var_char)
    {
        return None;
    }
    let mut rest_segments = Vec::new();
    let tail = &first[eq + 1..];
    if !tail.is_empty() {
        rest_segments.push(Segment::Lit(tail.to_owned()));
    }
    rest_segments.extend(word.segments[1..].iter().cloned());
    Some((
        name.to_owned(),
        Word {
            segments: rest_segments,
            was_quoted: word.was_quoted,
            leading_quoted: word.was_quoted,
        },
    ))
}

fn tokenize(input: &str) -> Result<Vec<Token>, Fallback> {
    let chars: Vec<char> = input.chars().collect();
    let n = chars.len();
    let mut i = 0;
    let mut tokens = Vec::new();

    while i < n {
        let c = chars[i];
        if c.is_ascii_whitespace() {
            if c == '\n'
                && !matches!(
                    tokens.last(),
                    None | Some(Token::Semi | Token::And | Token::Or | Token::Pipe)
                )
            {
                tokens.push(Token::Semi);
            }
            i += 1;
            continue;
        }
        if c == '#' {
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if matches!(c, '`' | '(' | ')' | '{' | '}') {
            return Err(Fallback::Posix);
        }
        if c == '&' {
            if i + 1 < n && chars[i + 1] == '&' {
                tokens.push(Token::And);
                i += 2;
                continue;
            }
            // In cmd.exe `a & b` is sequential chaining (e.g. `start /B ... & echo done`).
            if matches!(
                tokens.first(),
                Some(Token::Word(w)) if w.as_plain_literal().is_some_and(is_windows_cmd_builtin)
            ) {
                return Err(Fallback::Cmd);
            }
            return Err(Fallback::Posix);
        }
        if c == '|' {
            if i + 1 < n && chars[i + 1] == '|' {
                tokens.push(Token::Or);
                i += 2;
            } else {
                tokens.push(Token::Pipe);
                i += 1;
            }
            continue;
        }
        if c == ';' {
            tokens.push(Token::Semi);
            i += 1;
            continue;
        }
        if c == '<' {
            if i + 1 < n && matches!(chars[i + 1], '<' | '(' | '&') {
                return Err(Fallback::Posix);
            }
            tokens.push(Token::In);
            i += 1;
            continue;
        }
        if c == '>' {
            if i + 1 < n && chars[i + 1] == '>' {
                tokens.push(Token::OutAppend);
                i += 2;
            } else if i + 1 < n && matches!(chars[i + 1], '(' | '&') {
                return Err(Fallback::Posix);
            } else {
                tokens.push(Token::OutTrunc);
                i += 1;
            }
            continue;
        }
        if c == '2' && i + 1 < n && chars[i + 1] == '>' {
            if i + 3 < n && chars[i + 2] == '&' && chars[i + 3] == '1' {
                tokens.push(Token::ErrToOut);
                i += 4;
                continue;
            }
            if i + 2 < n && chars[i + 2] == '>' {
                tokens.push(Token::ErrAppend);
                i += 3;
                continue;
            }
            tokens.push(Token::ErrTrunc);
            i += 2;
            continue;
        }
        if c.is_ascii_digit() && i + 1 < n && matches!(chars[i + 1], '>' | '<') {
            return Err(Fallback::Posix);
        }

        let mut segments: Vec<Segment> = Vec::new();
        let mut cur_lit = String::new();
        let mut was_quoted = false;
        let mut leading_quoted = false;
        let mut saw_unquoted_eq = false;
        let flush_lit = |lit: &mut String, segs: &mut Vec<Segment>| {
            if !lit.is_empty() {
                segs.push(Segment::Lit(std::mem::take(lit)));
            }
        };

        while i < n {
            let ch = chars[i];
            if ch.is_ascii_whitespace() || matches!(ch, '|' | '&' | ';' | '<' | '>') {
                break;
            }
            if matches!(ch, '`' | '(' | ')') {
                return Err(Fallback::Posix);
            }
            if ch == '\'' {
                was_quoted = true;
                if !saw_unquoted_eq {
                    leading_quoted = true;
                }
                i += 1;
                while i < n && chars[i] != '\'' {
                    cur_lit.push(chars[i]);
                    i += 1;
                }
                if i >= n {
                    return Err(Fallback::Posix);
                }
                i += 1;
                continue;
            }
            if ch == '"' {
                was_quoted = true;
                if !saw_unquoted_eq {
                    leading_quoted = true;
                }
                i += 1;
                while i < n && chars[i] != '"' {
                    let dc = chars[i];
                    if dc == '\\' && i + 1 < n {
                        let next = chars[i + 1];
                        if matches!(next, '"' | '\\' | '$' | '`') {
                            cur_lit.push(next);
                            i += 2;
                            continue;
                        }
                    }
                    if dc == '$' {
                        if let Some((var, next_i)) = parse_var(&chars, i)? {
                            flush_lit(&mut cur_lit, &mut segments);
                            segments.push(Segment::Var(var));
                            i = next_i;
                            continue;
                        }
                    }
                    if dc == '`' {
                        return Err(Fallback::Posix);
                    }
                    cur_lit.push(dc);
                    i += 1;
                }
                if i >= n {
                    return Err(Fallback::Posix);
                }
                i += 1;
                continue;
            }
            if ch == '\\' && i + 1 < n {
                cur_lit.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if ch == '$' {
                if let Some((var, next_i)) = parse_var(&chars, i)? {
                    flush_lit(&mut cur_lit, &mut segments);
                    segments.push(Segment::Var(var));
                    i = next_i;
                    continue;
                }
            }
            if ch == '%' && i + 2 < n && is_var_start(chars[i + 1]) {
                let mut j = i + 2;
                while j < n && is_var_char(chars[j]) {
                    j += 1;
                }
                if j < n && chars[j] == '%' {
                    return Err(Fallback::Cmd);
                }
            }
            if ch == '=' {
                saw_unquoted_eq = true;
            }
            cur_lit.push(ch);
            i += 1;
        }
        flush_lit(&mut cur_lit, &mut segments);
        tokens.push(Token::Word(Word {
            segments,
            was_quoted,
            leading_quoted,
        }));
    }

    if matches!(tokens.last(), Some(Token::Semi)) {
        tokens.pop();
    }
    Ok(tokens)
}

fn parse_var(chars: &[char], idx: usize) -> Result<Option<(String, usize)>, Fallback> {
    let n = chars.len();
    if idx + 1 >= n {
        return Ok(None);
    }
    let next = chars[idx + 1];
    if next == '(' {
        return Err(Fallback::Posix);
    }
    if next == '{' {
        let mut j = idx + 2;
        if j >= n || !is_var_start(chars[j]) {
            return Err(Fallback::Posix);
        }
        let mut name = String::new();
        while j < n && is_var_char(chars[j]) {
            name.push(chars[j]);
            j += 1;
        }
        if j >= n || chars[j] != '}' {
            return Err(Fallback::Posix);
        }
        return Ok(Some((name, j + 1)));
    }
    if is_var_start(next) {
        let mut j = idx + 1;
        let mut name = String::new();
        while j < n && is_var_char(chars[j]) {
            name.push(chars[j]);
            j += 1;
        }
        return Ok(Some((name, j)));
    }
    if matches!(next, '?' | '!' | '$' | '#' | '@' | '*' | '0'..='9') {
        return Err(Fallback::Posix);
    }
    Ok(None)
}

fn parse_script(input: &str) -> Result<Script, Fallback> {
    let tokens = tokenize(input)?;
    if tokens.is_empty() {
        return Err(Fallback::Posix);
    }
    let mut script: Script = Vec::new();
    let mut cond = Cond::Always;
    let mut pipeline: Pipeline = Vec::new();
    let mut cmd = SimpleCmd {
        env: Vec::new(),
        argv: Vec::new(),
        redirs: Vec::new(),
    };
    let mut idx = 0;

    while idx < tokens.len() {
        match &tokens[idx] {
            Token::And | Token::Or | Token::Semi => {
                if cmd.argv.is_empty() && cmd.env.is_empty() {
                    return Err(Fallback::Posix);
                }
                pipeline.push(cmd);
                script.push((cond, pipeline));
                cond = match &tokens[idx] {
                    Token::And => Cond::And,
                    Token::Or => Cond::Or,
                    _ => Cond::Always,
                };
                pipeline = Vec::new();
                cmd = SimpleCmd {
                    env: Vec::new(),
                    argv: Vec::new(),
                    redirs: Vec::new(),
                };
                idx += 1;
            }
            Token::Pipe => {
                if cmd.argv.is_empty() {
                    return Err(Fallback::Posix);
                }
                pipeline.push(cmd);
                cmd = SimpleCmd {
                    env: Vec::new(),
                    argv: Vec::new(),
                    redirs: Vec::new(),
                };
                idx += 1;
            }
            Token::ErrToOut => {
                cmd.redirs.push(Redir::StderrToStdout);
                idx += 1;
            }
            Token::In | Token::OutTrunc | Token::OutAppend | Token::ErrTrunc | Token::ErrAppend => {
                let op = tokens[idx].clone();
                let Some(Token::Word(target)) = tokens.get(idx + 1) else {
                    return Err(Fallback::Posix);
                };
                let redir = match op {
                    Token::In => Redir::Stdin(target.clone()),
                    Token::OutTrunc => Redir::StdoutTrunc(target.clone()),
                    Token::OutAppend => Redir::StdoutAppend(target.clone()),
                    Token::ErrTrunc => Redir::StderrTrunc(target.clone()),
                    Token::ErrAppend => Redir::StderrAppend(target.clone()),
                    _ => unreachable!(),
                };
                cmd.redirs.push(redir);
                idx += 2;
            }
            Token::Word(word) => {
                if cmd.argv.is_empty() {
                    if let Some((k, v)) = split_assignment(word) {
                        cmd.env.push((k, v));
                        idx += 1;
                        continue;
                    }
                    if let Some(lit) = word.as_plain_literal() {
                        if is_windows_cmd_builtin(lit) {
                            return Err(Fallback::Cmd);
                        }
                        if matches!(
                            lit,
                            "if" | "for"
                                | "while"
                                | "until"
                                | "case"
                                | "function"
                                | "time"
                                | "!"
                                | "["
                                | "[["
                                | "test"
                                | "source"
                                | "."
                                | "eval"
                                | "exec"
                                | "local"
                                | "readonly"
                                | "trap"
                                | "wait"
                                | "read"
                                | "printf"
                                | "alias"
                                | "command"
                                | "builtin"
                                | "shopt"
                                | "ulimit"
                                | "umask"
                                | "hash"
                                | "shift"
                                | "return"
                                | "exit"
                        ) {
                            return Err(Fallback::Posix);
                        }
                    }
                }
                cmd.argv.push(word.clone());
                idx += 1;
            }
        }
    }

    if cmd.argv.is_empty() && cmd.env.is_empty() {
        return Err(Fallback::Posix);
    }
    pipeline.push(cmd);
    script.push((cond, pipeline));
    Ok(script)
}

fn is_windows_cmd_builtin(lit: &str) -> bool {
    matches!(
        lit.to_ascii_lowercase().as_str(),
        "start"
            | "dir"
            | "type"
            | "copy"
            | "move"
            | "del"
            | "erase"
            | "rd"
            | "rmdir"
            | "md"
            | "ren"
            | "rename"
            | "cls"
            | "set"
            | "ver"
            | "vol"
            | "mklink"
            | "pushd"
            | "popd"
    )
}

fn is_null_device(path: &str) -> bool {
    path == "/dev/null" || path.eq_ignore_ascii_case("nul")
}

const MAX_GLOB_MATCHES: usize = 2048;

fn normalize_msys_drive_path(path: &str) -> Option<String> {
    let bytes = path.as_bytes();
    if bytes.len() >= 2
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && (bytes.len() == 2 || bytes[2] == b'/')
    {
        let drive = (bytes[1] as char).to_ascii_uppercase();
        let rest = if bytes.len() > 3 { &path[3..] } else { "" };
        let rest_win = rest.replace('/', "\\");
        return Some(format!("{drive}:\\{rest_win}"));
    }
    None
}

fn normalize_tmp_path(path: &str, temp_dir: &Path) -> Option<String> {
    let rest = if path == "/tmp" {
        ""
    } else {
        path.strip_prefix("/tmp/")?
    };
    let mut full = crate::workspace::strip_verbatim_prefix(temp_dir.to_path_buf());
    for part in rest.split(['/', '\\']).filter(|p| !p.is_empty()) {
        full.push(part);
    }
    Some(full.display().to_string())
}

fn normalize_path_str(path: &str) -> String {
    #[cfg(windows)]
    {
        normalize_msys_drive_path(path)
            .or_else(|| normalize_tmp_path(path, &std::env::temp_dir()))
            .unwrap_or_else(|| path.to_owned())
    }
    #[cfg(not(windows))]
    {
        path.to_owned()
    }
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = if cfg!(windows) {
        pattern.to_lowercase().chars().collect()
    } else {
        pattern.chars().collect()
    };
    let txt: Vec<char> = if cfg!(windows) {
        text.to_lowercase().chars().collect()
    } else {
        text.chars().collect()
    };
    let (mut p, mut t) = (0usize, 0usize);
    let mut star_p: Option<usize> = None;
    let mut match_t = 0usize;
    while t < txt.len() {
        if p < pat.len() && (pat[p] == '?' || pat[p] == txt[t]) {
            p += 1;
            t += 1;
        } else if p < pat.len() && pat[p] == '*' {
            star_p = Some(p);
            match_t = t;
            p += 1;
        } else if let Some(sp) = star_p {
            p = sp + 1;
            match_t += 1;
            t = match_t;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == '*' {
        p += 1;
    }
    p == pat.len()
}

fn join_display(prefix: &str, seg: &str) -> String {
    if prefix.is_empty() {
        seg.to_owned()
    } else if prefix.ends_with('/') || prefix.ends_with('\\') {
        format!("{prefix}{seg}")
    } else {
        format!("{prefix}/{seg}")
    }
}

fn collect_recursive_dirs(
    dir: &Path,
    disp: &str,
    out: &mut Vec<(PathBuf, String)>,
    limit: usize,
) {
    if out.len() >= limit {
        return;
    }
    out.push((dir.to_path_buf(), disp.to_owned()));
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut subdirs: Vec<(String, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_owned();
            if name.starts_with('.') {
                return None;
            }
            let p = e.path();
            p.is_dir().then_some((name, p))
        })
        .collect();
    subdirs.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, path) in subdirs {
        if out.len() >= limit {
            break;
        }
        let next_disp = join_display(disp, &name);
        collect_recursive_dirs(&path, &next_disp, out, limit);
    }
}

fn expand_glob(cwd: &Path, pattern: &str) -> Vec<String> {
    let norm = normalize_path_str(pattern);
    let bytes = norm.as_bytes();
    let (base_dir, display_prefix, segments): (PathBuf, String, Vec<&str>) =
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            let drive = &norm[..2];
            let rest = norm[2..].trim_start_matches(['/', '\\']);
            (
                PathBuf::from(format!("{drive}\\")),
                format!("{drive}/"),
                rest.split(['/', '\\']).filter(|s| !s.is_empty()).collect(),
            )
        } else if let Some(rest) = norm.strip_prefix('/') {
            (
                PathBuf::from("/"),
                "/".to_owned(),
                rest.split('/').filter(|s| !s.is_empty()).collect(),
            )
        } else {
            (
                cwd.to_path_buf(),
                String::new(),
                norm.split(['/', '\\']).filter(|s| !s.is_empty()).collect(),
            )
        };

    if segments.is_empty() {
        return vec![pattern.to_owned()];
    }

    let mut candidates = vec![(base_dir, display_prefix)];
    for seg in segments {
        let mut next = Vec::new();
        if seg == "**" {
            for (dir, disp) in &candidates {
                collect_recursive_dirs(dir, disp, &mut next, MAX_GLOB_MATCHES);
                if next.len() >= MAX_GLOB_MATCHES {
                    break;
                }
            }
        } else if seg.contains('*') || seg.contains('?') {
            let match_hidden = seg.starts_with('.');
            for (dir, disp) in &candidates {
                let Ok(rd) = std::fs::read_dir(dir) else {
                    continue;
                };
                let mut matched: Vec<(String, PathBuf)> = rd
                    .flatten()
                    .filter_map(|e| {
                        let name = e.file_name().to_str()?.to_owned();
                        if !match_hidden && name.starts_with('.') {
                            return None;
                        }
                        glob_match(seg, &name).then(|| (name, e.path()))
                    })
                    .collect();
                matched.sort_by(|a, b| a.0.cmp(&b.0));
                for (name, path) in matched {
                    if next.len() >= MAX_GLOB_MATCHES {
                        break;
                    }
                    next.push((path, join_display(disp, &name)));
                }
            }
        } else {
            for (dir, disp) in &candidates {
                let p = dir.join(seg);
                if seg == "." || seg == ".." || p.exists() {
                    next.push((p, join_display(disp, seg)));
                }
            }
        }
        if next.is_empty() {
            return vec![pattern.to_owned()];
        }
        candidates = next;
    }

    let mut results: Vec<String> = candidates.into_iter().map(|(_, disp)| disp).collect();
    results.sort();
    results.dedup();
    if results.is_empty() {
        vec![pattern.to_owned()]
    } else {
        results
    }
}

fn expand_argv(words: &[Word], cwd: &Path, env: &BTreeMap<String, String>) -> Vec<String> {
    let mut out = Vec::with_capacity(words.len());
    for w in words {
        let expanded = w.expand(env);
        if w.has_unquoted_glob() {
            out.extend(expand_glob(cwd, &expanded));
        } else {
            out.push(expanded);
        }
    }
    out
}

fn open_redir_file(cwd: &Path, path: &str, read: bool, append: bool) -> io::Result<Option<File>> {
    if is_null_device(path) {
        return Ok(None);
    }
    let norm = normalize_path_str(path);
    let full = if Path::new(&norm).is_absolute() {
        PathBuf::from(&norm)
    } else {
        cwd.join(&norm)
    };
    let file = if read {
        File::open(full)?
    } else if append {
        OpenOptions::new().create(true).append(true).open(full)?
    } else {
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(full)?
    };
    Ok(Some(file))
}

fn build_base_env(overrides: &[(String, String)]) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for (k, v) in std::env::vars() {
        if SCRUB_ENV_KEYS.iter().any(|s| k.eq_ignore_ascii_case(s)) {
            continue;
        }
        env.insert(k, v);
    }
    for (k, v) in NON_INTERACTIVE_ENV {
        set_env(&mut env, (*k).to_owned(), (*v).to_owned());
    }
    for (k, v) in overrides {
        set_env(&mut env, k.clone(), v.clone());
    }
    env
}

pub(super) fn try_run(
    spec: &mut RunSpec<'_>,
    command: &str,
) -> Result<ExecAttempt, String> {
    let script = match parse_script(command) {
        Ok(script) => script,
        Err(fallback) => return Ok(ExecAttempt::Fallback(fallback)),
    };

    let started = Instant::now();
    let deadline = started + spec.timeout;
    let mut last_progress = started;
    let mut last_lens = (0u64, 0u64);
    let mut stdout_tmp = tempfile::NamedTempFile::new().map_err(|e| e.to_string())?;
    let mut stderr_tmp = tempfile::NamedTempFile::new().map_err(|e| e.to_string())?;
    let mut cwd = crate::workspace::strip_verbatim_prefix(spec.cwd.to_path_buf());
    let mut env = build_base_env(spec.env_overrides);
    set_env(&mut env, "PWD".to_owned(), cwd.display().to_string());
    if script_needs_msys_posix_fallback(&script, &cwd, &env) {
        return Ok(ExecAttempt::Fallback(Fallback::Posix));
    }
    let mut last_exit: Option<i32> = Some(0);
    let mut timed_out = false;
    let mut cancelled = false;
    let mut launch_error: Option<String> = None;
    let mut stdin_remaining = spec.stdin;

    for (cond, pipeline) in script {
        let prev_ok = last_exit == Some(0);
        match cond {
            Cond::And if !prev_ok => continue,
            Cond::Or if prev_ok => continue,
            _ => {}
        }
        if spec.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            cancelled = true;
            last_exit = None;
            break;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            last_exit = None;
            break;
        }
        let stage_stdin = stdin_remaining.take();
        if pipeline.len() == 1 {
            let cmd = &pipeline[0];
            if cmd.argv.is_empty() {
                for (k, v) in &cmd.env {
                    let expanded = v.expand(&env);
                    set_env(&mut env, k.clone(), expanded);
                }
                last_exit = Some(0);
                continue;
            }
            let stage_env = if cmd.env.is_empty() {
                None
            } else {
                let mut scoped = env.clone();
                for (k, v) in &cmd.env {
                    let expanded = v.expand(&scoped);
                    set_env(&mut scoped, k.clone(), expanded);
                }
                Some(scoped)
            };
            let expand_env = stage_env.as_ref().unwrap_or(&env);
            let argv = expand_argv(&cmd.argv, &cwd, expand_env);
            if let Some(code) = try_builtin(
                &argv,
                &cmd.redirs,
                &mut cwd,
                &mut env,
                stage_env.as_ref(),
                stdout_tmp.as_file_mut(),
                stderr_tmp.as_file_mut(),
            )? {
                last_exit = Some(code);
                continue;
            }
        }

        let stdout_path = stdout_tmp.path().to_path_buf();
        let stderr_path = stderr_tmp.path().to_path_buf();
        match run_pipeline(
            &pipeline,
            &cwd,
            &env,
            stage_stdin,
            stdout_tmp.as_file_mut(),
            stderr_tmp.as_file_mut(),
            &stdout_path,
            &stderr_path,
            started,
            deadline,
            spec.poll_interval,
            spec.cancel,
            &mut spec.on_progress,
            &mut last_progress,
            &mut last_lens,
        )? {
            PipeOutcome::Finished(code) => last_exit = code,
            PipeOutcome::TimedOut => {
                timed_out = true;
                last_exit = None;
                break;
            }
            PipeOutcome::Cancelled => {
                cancelled = true;
                last_exit = None;
                break;
            }
            PipeOutcome::LaunchError(err) => {
                launch_error = Some(err);
                last_exit = None;
                break;
            }
        }
    }

    let (stdout, stdout_clipped) =
        read_stream(stdout_tmp.as_file_mut(), spec.stream_limit).map_err(|e| e.to_string())?;
    let (stderr, stderr_clipped) =
        read_stream(stderr_tmp.as_file_mut(), spec.stream_limit).map_err(|e| e.to_string())?;
    Ok(ExecAttempt::Ran(RunOutcome {
        exit_code: last_exit,
        timed_out,
        cancelled,
        launch_error,
        stdout,
        stdout_clipped,
        stderr,
        stderr_clipped,
        elapsed_ms: started.elapsed().as_millis(),
        backend: "mini_shell",
    }))
}

fn try_builtin(
    argv: &[String],
    redirs: &[Redir],
    cwd: &mut PathBuf,
    env: &mut BTreeMap<String, String>,
    redir_env: Option<&BTreeMap<String, String>>,
    stdout_file: &mut File,
    stderr_file: &mut File,
) -> Result<Option<i32>, String> {
    let prog = argv[0].as_str();
    let active_env = redir_env.unwrap_or(env);
    match prog {
        "true" => Ok(Some(0)),
        "false" => Ok(Some(1)),
        "cd" => {
            let target = argv.get(1).map_or(".", String::as_str);
            let norm = normalize_path_str(target);
            let next = if Path::new(&norm).is_absolute() {
                PathBuf::from(&norm)
            } else {
                cwd.join(&norm)
            };
            match crate::workspace::canonicalize_clean(&next) {
                Ok(dir) if dir.is_dir() => {
                    *cwd = dir;
                    set_env(env, "PWD".to_owned(), cwd.display().to_string());
                    Ok(Some(0))
                }
                Ok(_) => {
                    let _ = writeln!(stderr_file, "cd: not a directory: {target}");
                    Ok(Some(1))
                }
                Err(e) => {
                    let _ = writeln!(stderr_file, "cd: {target}: {e}");
                    Ok(Some(1))
                }
            }
        }
        "export" => {
            for arg in &argv[1..] {
                if let Some((k, v)) = arg.split_once('=').filter(|(k, _)| !k.is_empty()) {
                    set_env(env, k.to_owned(), v.to_owned());
                }
            }
            Ok(Some(0))
        }
        "unset" => {
            for arg in &argv[1..] {
                remove_env(env, arg);
            }
            Ok(Some(0))
        }
        "pwd" => {
            let line = format!("{}\n", cwd.display());
            let code =
                write_builtin_output(cwd, active_env, redirs, stdout_file, stderr_file, line.as_bytes())?;
            Ok(Some(code))
        }
        "echo" => {
            let mut no_newline = false;
            let mut start = 1;
            if argv.get(1).is_some_and(|s| s == "-n") {
                no_newline = true;
                start = 2;
            }
            let mut text = argv[start..].join(" ");
            if !no_newline {
                text.push('\n');
            }
            let code =
                write_builtin_output(cwd, active_env, redirs, stdout_file, stderr_file, text.as_bytes())?;
            Ok(Some(code))
        }
        _ => Ok(None),
    }
}

fn write_builtin_output(
    cwd: &Path,
    env: &BTreeMap<String, String>,
    redirs: &[Redir],
    stdout_file: &mut File,
    stderr_file: &mut File,
    bytes: &[u8],
) -> Result<i32, String> {
    let mut target_file: Option<(String, Option<File>)> = None;
    for r in redirs {
        match r {
            Redir::StdoutTrunc(w) => {
                let target = w.expand(env);
                match open_redir_file(cwd, &target, false, false) {
                    Ok(f) => target_file = Some((target, f)),
                    Err(e) => {
                        let _ = writeln!(stderr_file, "{target}: {e}");
                        return Ok(1);
                    }
                }
            }
            Redir::StdoutAppend(w) => {
                let target = w.expand(env);
                match open_redir_file(cwd, &target, false, true) {
                    Ok(f) => target_file = Some((target, f)),
                    Err(e) => {
                        let _ = writeln!(stderr_file, "{target}: {e}");
                        return Ok(1);
                    }
                }
            }
            _ => {}
        }
    }
    match target_file {
        Some((target, Some(mut f))) => {
            if let Err(e) = f.write_all(bytes) {
                let _ = writeln!(stderr_file, "{target}: {e}");
                return Ok(1);
            }
            Ok(0)
        }
        Some((_, None)) => Ok(0),
        None => {
            stdout_file.write_all(bytes).map_err(|e| e.to_string())?;
            Ok(0)
        }
    }
}

fn arg_triggers_msys_quote_bug(arg: &str) -> bool {
    arg.contains('"') || arg.ends_with('\\')
}

/// Quoted wildcard patterns (`"*.md"`, `'*.rs'`, `"[a-z]*"`) lose their outer
/// shell quotes once `mini_shell` builds a plain `argv` slice. When spawned via
/// Win32 `CreateProcessW`, MSYS2's `globify` runtime sees an unquoted wildcard
/// on the command line from a non-MSYS parent and expands it against the
/// working directory — breaking commands like `find . -name "*.md"`.
fn word_triggers_msys_glob_bug(word: &Word, expanded: &str) -> bool {
    word.was_quoted && expanded.contains(['*', '?', '['])
}

fn is_msys_binary(program: &Path) -> bool {
    program.parent().is_some_and(|dir| {
        dir.join("msys-2.0.dll").is_file() || dir.join("cygwin1.dll").is_file()
    })
}

fn is_builtin_name(name: &str) -> bool {
    matches!(
        name,
        "true" | "false" | "cd" | "export" | "unset" | "pwd" | "echo"
    )
}

/// Pre-flight check before any side effects: on Windows, passing arguments containing
/// literal `"`, trailing `\`, or quoted glob metacharacters (`*`, `?`, `[`) from a
/// native Win32 process (MSVC `CreateProcessW` quoting) to an MSYS2/Cygwin binary
/// (`msys-2.0.dll`, e.g. Git's `/usr/bin/grep` or `/usr/bin/find`) causes MSYS2
/// `build_argv`/`globify` to misparse quote boundaries or expand quoted patterns.
/// Routing such commands to `Fallback::Posix` (`git_bash`) lets MSYS2 pass native
/// shared-memory `argv` directly between parent and child.
fn script_needs_msys_posix_fallback(
    script: &Script,
    cwd: &Path,
    env: &BTreeMap<String, String>,
) -> bool {
    let path_env = lookup_env(env, "PATH");
    let pathext_env = lookup_env(env, "PATHEXT");
    for (_, pipeline) in script {
        for stage in pipeline {
            if stage.argv.is_empty() {
                continue;
            }
            let mut stage_env = env.clone();
            for (k, v) in &stage.env {
                let expanded = v.expand(&stage_env);
                set_env(&mut stage_env, k.clone(), expanded);
            }
            let prog_expanded = stage.argv[0].expand(&stage_env);
            if is_builtin_name(&prog_expanded) {
                continue;
            }
            let has_risky_arg = stage.argv[1..].iter().any(|word| {
                let expanded = word.expand(&stage_env);
                if word_triggers_msys_glob_bug(word, &expanded) {
                    return true;
                }
                if word.has_unquoted_glob() {
                    expand_glob(cwd, &expanded)
                        .iter()
                        .any(|a| arg_triggers_msys_quote_bug(a))
                } else {
                    arg_triggers_msys_quote_bug(&expanded)
                }
            });
            if !has_risky_arg {
                continue;
            }
            let prog_str = normalize_path_str(&prog_expanded);
            let resolved = resolve_program_in_env(
                &prog_str,
                cwd,
                lookup_env(&stage_env, "PATH").or(path_env),
                lookup_env(&stage_env, "PATHEXT").or(pathext_env),
            );
            if is_msys_binary(&resolved) {
                return true;
            }
        }
    }
    false
}

enum PipeOutcome {
    Finished(Option<i32>),
    TimedOut,
    Cancelled,
    LaunchError(String),
}

enum OutputDest {
    File(File),
    Pipe(io::PipeWriter),
}

impl OutputDest {
    fn try_clone(&self) -> io::Result<Self> {
        match self {
            Self::File(f) => f.try_clone().map(Self::File),
            Self::Pipe(p) => p.try_clone().map(Self::Pipe),
        }
    }

    fn into_stdio(self) -> Stdio {
        match self {
            Self::File(f) => Stdio::from(f),
            Self::Pipe(p) => Stdio::from(p),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_pipeline(
    pipeline: &[SimpleCmd],
    cwd: &Path,
    base_env: &BTreeMap<String, String>,
    initial_stdin: Option<&[u8]>,
    stdout_file: &mut File,
    stderr_file: &mut File,
    stdout_path: &Path,
    stderr_path: &Path,
    started: Instant,
    deadline: Instant,
    poll_interval: std::time::Duration,
    cancel: Option<&AtomicBool>,
    on_progress: &mut Option<ProgressCallback<'_>>,
    last_progress: &mut Instant,
    last_lens: &mut (u64, u64),
) -> Result<PipeOutcome, String> {
    let mut prev_stdin: Option<Stdio> = match initial_stdin {
        Some(bytes) => {
            let mut f = tempfile::tempfile().map_err(|e| e.to_string())?;
            f.write_all(bytes).map_err(|e| e.to_string())?;
            f.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
            Some(Stdio::from(f))
        }
        None => None,
    };

    let mut guards: Vec<ChildGuard> = Vec::with_capacity(pipeline.len());
    let mut builtin_last_code: Option<i32> = None;

    for (stage_idx, stage) in pipeline.iter().enumerate() {
        let is_last = stage_idx + 1 == pipeline.len();
        let mut stage_env = base_env.clone();
        for (k, v) in &stage.env {
            let expanded = v.expand(&stage_env);
            set_env(&mut stage_env, k.clone(), expanded);
        }
        let argv = expand_argv(&stage.argv, cwd, &stage_env);
        if argv.is_empty() {
            continue;
        }

        if matches!(argv[0].as_str(), "echo" | "pwd" | "true" | "false") {
            // Drop any incoming pipe reader immediately so upstream producers see BROKEN_PIPE.
            prev_stdin = None;
            let mut temp_cwd = cwd.to_path_buf();
            let mut next_buf = if is_last {
                None
            } else {
                Some(tempfile::tempfile().map_err(|e| e.to_string())?)
            };
            let out_dest = next_buf.as_mut().unwrap_or(stdout_file);
            if let Some(code) = try_builtin(
                &argv,
                &stage.redirs,
                &mut temp_cwd,
                &mut stage_env,
                None,
                out_dest,
                stderr_file,
            )? {
                if let Some(mut buf) = next_buf {
                    buf.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
                    prev_stdin = Some(Stdio::from(buf));
                } else {
                    builtin_last_code = Some(code);
                }
                continue;
            }
        }

        let (next_reader, mut stdout_dest): (Option<io::PipeReader>, Option<OutputDest>) =
            if is_last {
                (
                    None,
                    Some(OutputDest::File(
                        stdout_file.try_clone().map_err(|e| e.to_string())?,
                    )),
                )
            } else {
                let (reader, writer) = io::pipe().map_err(|e| e.to_string())?;
                (Some(reader), Some(OutputDest::Pipe(writer)))
            };

        let prog_str = normalize_path_str(&argv[0]);
        let program = resolve_program_in_env(
            &prog_str,
            cwd,
            lookup_env(&stage_env, "PATH"),
            lookup_env(&stage_env, "PATHEXT"),
        );
        let mut cmd = Command::new(&program);
        cmd.args(&argv[1..]).current_dir(cwd).env_clear();
        for (k, v) in &stage_env {
            cmd.env(k, v);
        }

        let mut stdin_stdio = prev_stdin.take().unwrap_or_else(Stdio::null);
        let mut stderr_dest: Option<OutputDest> = Some(OutputDest::File(
            stderr_file.try_clone().map_err(|e| e.to_string())?,
        ));

        for r in &stage.redirs {
            let opened = match r {
                Redir::Stdin(w) => {
                    let target = w.expand(&stage_env);
                    open_redir_file(cwd, &target, true, false)
                        .map(|f| {
                            stdin_stdio = f.map_or_else(Stdio::null, Stdio::from);
                        })
                        .map_err(|e| (target, e))
                }
                Redir::StdoutTrunc(w) => {
                    let target = w.expand(&stage_env);
                    open_redir_file(cwd, &target, false, false)
                        .map(|f| {
                            stdout_dest = f.map(OutputDest::File);
                        })
                        .map_err(|e| (target, e))
                }
                Redir::StdoutAppend(w) => {
                    let target = w.expand(&stage_env);
                    open_redir_file(cwd, &target, false, true)
                        .map(|f| {
                            stdout_dest = f.map(OutputDest::File);
                        })
                        .map_err(|e| (target, e))
                }
                Redir::StderrTrunc(w) => {
                    let target = w.expand(&stage_env);
                    open_redir_file(cwd, &target, false, false)
                        .map(|f| {
                            stderr_dest = f.map(OutputDest::File);
                        })
                        .map_err(|e| (target, e))
                }
                Redir::StderrAppend(w) => {
                    let target = w.expand(&stage_env);
                    open_redir_file(cwd, &target, false, true)
                        .map(|f| {
                            stderr_dest = f.map(OutputDest::File);
                        })
                        .map_err(|e| (target, e))
                }
                Redir::StderrToStdout => {
                    stderr_dest = stdout_dest
                        .as_ref()
                        .map(|d| d.try_clone().map_err(|e| e.to_string()))
                        .transpose()?;
                    Ok(())
                }
            };
            if let Err((target, e)) = opened {
                let _ = writeln!(stderr_file, "{target}: {e}");
                drop(guards);
                return Ok(PipeOutcome::Finished(Some(1)));
            }
        }

        cmd.stdin(stdin_stdio)
            .stdout(stdout_dest.map_or_else(Stdio::null, OutputDest::into_stdio))
            .stderr(stderr_dest.map_or_else(Stdio::null, OutputDest::into_stdio));

        match ChildGuard::spawn(cmd) {
            Ok(guard) => {
                guards.push(guard);
                prev_stdin = next_reader.map(Stdio::from);
            }
            Err(err) => {
                // Dropping `guards` kills any upstream stages already spawned.
                drop(guards);
                return Ok(PipeOutcome::LaunchError(format!("{}: {err}", argv[0])));
            }
        }
    }

    // Ensure parent holds no pipe read-end while waiting.
    drop(prev_stdin);

    let outcome = match wait_all_with_progress(
        &mut guards,
        started,
        deadline,
        poll_interval,
        cancel,
        on_progress,
        last_progress,
        stdout_path,
        stderr_path,
        last_lens,
    )? {
        WaitOutcome::Finished(code) => {
            PipeOutcome::Finished(builtin_last_code.or(code))
        }
        WaitOutcome::TimedOut => PipeOutcome::TimedOut,
        WaitOutcome::Cancelled => PipeOutcome::Cancelled,
    };
    drop(guards);
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn routes_posix_vs_cmd_fallbacks_cleanly() {
        assert!(parse_script("FOO=1 python -c 'print(\"hi\")' && echo ok").is_ok());
        assert!(parse_script("cd sub && npm run build 2>&1").is_ok());
        assert!(parse_script("echo hi | cat").is_ok());
        assert!(parse_script("PATH=~/.cargo/bin:$PATH cargo check 2>&1 | tail -n 20").is_ok());
        assert!(parse_script("ls src/*.rs").is_ok());
        assert_eq!(
            parse_script("start /B ping -n 5 127.0.0.1 & echo done").unwrap_err(),
            Fallback::Cmd
        );
        assert_eq!(
            parse_script("echo %CI%").unwrap_err(),
            Fallback::Cmd
        );
        assert_eq!(
            parse_script("for f in a b; do echo $f; done").unwrap_err(),
            Fallback::Posix
        );
        assert_eq!(
            parse_script("echo $(pwd)").unwrap_err(),
            Fallback::Posix
        );
    }

    #[test]
    fn executes_builtins_env_cd_and_redirections_without_host_shell() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        let ExecAttempt::Ran(out) = try_run(
            &mut RunSpec {
                launch: super::super::runner::Launch::Shell(""),
                cwd: dir.path(),
                timeout: Duration::from_secs(5),
                poll_interval: Duration::from_millis(10),
                stdin: None,
                stream_limit: 64 * 1024,
                env_overrides: &[],
                cancel: None,
                on_progress: None,
            },
            "export GREET='hello world' && cd sub && echo \"$GREET\" > out.txt && echo done",
        )
        .unwrap() else {
            panic!("should execute inside mini_shell");
        };
        assert_eq!(out.backend, "mini_shell");
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "done\n");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("sub/out.txt")).unwrap(),
            "hello world\n"
        );
    }

    #[test]
    fn respects_and_or_short_circuit_semantics() {
        let dir = tempfile::tempdir().unwrap();
        let ExecAttempt::Ran(out) = try_run(
            &mut RunSpec {
                launch: super::super::runner::Launch::Shell(""),
                cwd: dir.path(),
                timeout: Duration::from_secs(5),
                poll_interval: Duration::from_millis(10),
                stdin: None,
                stream_limit: 64 * 1024,
                env_overrides: &[],
                cancel: None,
                on_progress: None,
            },
            "false && echo skipped || echo recovered",
        )
        .unwrap() else {
            panic!("should execute inside mini_shell");
        };
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "recovered\n");
    }

    #[test]
    fn expands_tilde_globs_and_keeps_pwd_synced() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/b.rs"), "").unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "").unwrap();
        std::fs::write(dir.path().join("src/.hidden.rs"), "").unwrap();

        let home_override = vec![("HOME".to_owned(), "/fake/home".to_owned())];
        let ExecAttempt::Ran(out) = try_run(
            &mut RunSpec {
                launch: super::super::runner::Launch::Shell(""),
                cwd: dir.path(),
                timeout: Duration::from_secs(5),
                poll_interval: Duration::from_millis(10),
                stdin: None,
                stream_limit: 64 * 1024,
                env_overrides: &home_override,
                cancel: None,
                on_progress: None,
            },
            "echo ~/.cargo/bin && echo '~' && echo src/*.rs && echo src/*.missing && cd src && echo $PWD",
        )
        .unwrap() else {
            panic!("should execute inside mini_shell");
        };
        assert_eq!(out.exit_code, Some(0));
        let lines: Vec<&str> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
        assert_eq!(lines[0], "/fake/home/.cargo/bin");
        assert_eq!(lines[1], "~");
        assert_eq!(lines[2], "src/a.rs src/b.rs");
        assert_eq!(lines[3], "src/*.missing");
        assert!(lines[4].ends_with("src"), "PWD should track cd: {}", lines[4]);
    }

    #[test]
    fn normalizes_msys_drive_paths() {
        assert_eq!(normalize_msys_drive_path("/c/Users/dev/repo").as_deref(), Some("C:\\Users\\dev\\repo"));
        assert_eq!(normalize_msys_drive_path("/d/").as_deref(), Some("D:\\"));
        assert_eq!(normalize_msys_drive_path("/c").as_deref(), Some("C:\\"));
        assert_eq!(normalize_msys_drive_path("/usr/bin/env"), None);
        assert_eq!(normalize_msys_drive_path("relative/path"), None);
    }

    #[test]
    fn normalizes_tmp_paths_into_temp_dir() {
        let base = Path::new("C:\\Users\\dev\\AppData\\Local\\Temp");
        assert_eq!(
            normalize_tmp_path("/tmp", base).as_deref(),
            Some(base.to_string_lossy().as_ref())
        );
        assert_eq!(
            normalize_tmp_path("/tmp/", base).as_deref(),
            Some(base.to_string_lossy().as_ref())
        );
        assert_eq!(
            normalize_tmp_path("/tmp/an.py", base),
            Some(base.join("an.py").display().to_string())
        );
        assert_eq!(
            normalize_tmp_path("/tmp/sub/a.txt", base),
            Some(base.join("sub").join("a.txt").display().to_string())
        );
        assert_eq!(normalize_tmp_path("/tmpfoo", base), None);
        assert_eq!(normalize_tmp_path("/var/tmp/a.txt", base), None);
        assert_eq!(normalize_tmp_path("tmp/a.txt", base), None);
    }

    #[test]
    fn redirection_open_failure_returns_exit_1_instead_of_bubbling_err() {
        let dir = tempfile::tempdir().unwrap();
        let make_spec = || RunSpec {
            launch: super::super::runner::Launch::Shell(""),
            cwd: dir.path(),
            timeout: Duration::from_secs(5),
            poll_interval: Duration::from_millis(10),
            stdin: None,
            stream_limit: 64 * 1024,
            env_overrides: &[],
            cancel: None,
            on_progress: None,
        };

        // Builtin redirection to a missing parent directory returns exit 1 + stderr.
        let ExecAttempt::Ran(builtin_fail) =
            try_run(&mut make_spec(), "echo hi > no_such_dir/out.txt").unwrap()
        else {
            panic!("builtin redir failure should run inside mini_shell");
        };
        assert_eq!(builtin_fail.exit_code, Some(1));
        assert!(
            String::from_utf8_lossy(&builtin_fail.stderr).contains("no_such_dir/out.txt"),
            "stderr={}",
            String::from_utf8_lossy(&builtin_fail.stderr)
        );

        // Short-circuit `||` recovers after a failed builtin redirection.
        let ExecAttempt::Ran(recovered) =
            try_run(&mut make_spec(), "echo hi > no_such_dir/out.txt || echo recovered").unwrap()
        else {
            panic!("builtin redir fallback should run inside mini_shell");
        };
        assert_eq!(recovered.exit_code, Some(0));
        assert_eq!(String::from_utf8_lossy(&recovered.stdout), "recovered\n");
        assert!(!recovered.stderr.is_empty());

        // Pipeline external command redirection failure also returns exit 1 + stderr.
        let py = if cfg!(windows) { "python" } else { "python3" };
        let ExecAttempt::Ran(pipe_out_fail) = try_run(
            &mut make_spec(),
            &format!("{py} -c 'print(1)' > no_such_dir/out.txt"),
        )
        .unwrap()
        else {
            panic!("pipeline redir failure should run inside mini_shell");
        };
        assert_eq!(pipe_out_fail.exit_code, Some(1));
        assert!(
            String::from_utf8_lossy(&pipe_out_fail.stderr).contains("no_such_dir/out.txt"),
            "stderr={}",
            String::from_utf8_lossy(&pipe_out_fail.stderr)
        );

        let ExecAttempt::Ran(pipe_in_fail) = try_run(
            &mut make_spec(),
            &format!("{py} -c 'print(1)' < missing_input_file.txt"),
        )
        .unwrap()
        else {
            panic!("pipeline stdin redir failure should run inside mini_shell");
        };
        assert_eq!(pipe_in_fail.exit_code, Some(1));
        assert!(
            String::from_utf8_lossy(&pipe_in_fail.stderr).contains("missing_input_file.txt"),
            "stderr={}",
            String::from_utf8_lossy(&pipe_in_fail.stderr)
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_tmp_redirection_targets_system_temp_dir() {
        let dir = tempfile::tempdir().unwrap();
        let unique = format!(
            "sh_mini_shell_tmp_{}_{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let expected_path = crate::workspace::strip_verbatim_prefix(std::env::temp_dir()).join(&unique);
        let ExecAttempt::Ran(out) = try_run(
            &mut RunSpec {
                launch: super::super::runner::Launch::Shell(""),
                cwd: dir.path(),
                timeout: Duration::from_secs(5),
                poll_interval: Duration::from_millis(10),
                stdin: None,
                stream_limit: 64 * 1024,
                env_overrides: &[],
                cancel: None,
                on_progress: None,
            },
            &format!("echo ok > /tmp/{unique}"),
        )
        .unwrap()
        else {
            panic!("tmp redirection should execute inside mini_shell");
        };
        assert_eq!(out.exit_code, Some(0), "stderr={}", String::from_utf8_lossy(&out.stderr));
        let content = std::fs::read_to_string(&expected_path).unwrap();
        let _ = std::fs::remove_file(&expected_path);
        assert_eq!(content, "ok\n");
    }

    #[test]
    fn detects_msys_quote_fallback_before_side_effects() {
        assert!(arg_triggers_msys_quote_bug(r#"temp_dir()\|join("ws\|fixed"#));
        assert!(arg_triggers_msys_quote_bug(r#"session.lock\|\.lock""#));
        assert!(arg_triggers_msys_quote_bug(r#"Path::new("\.")"#));
        assert!(arg_triggers_msys_quote_bug(r#"trailing\"#));
        assert!(!arg_triggers_msys_quote_bug(r#"cfg(windows)\|cfg(unix)"#));
        assert!(!arg_triggers_msys_quote_bug("--include=*.rs"));

        // Simulate an MSYS2 usr/bin directory with msys-2.0.dll + grep binary.
        let dir = tempfile::tempdir().unwrap();
        let msys_bin = dir.path().join("usr").join("bin");
        std::fs::create_dir_all(&msys_bin).unwrap();
        std::fs::write(msys_bin.join("msys-2.0.dll"), b"").unwrap();
        let fake_grep = if cfg!(windows) {
            msys_bin.join("grep.exe")
        } else {
            msys_bin.join("grep")
        };
        std::fs::write(&fake_grep, b"").unwrap();

        let mut env = BTreeMap::new();
        env.insert("PATH".to_owned(), msys_bin.display().to_string());
        if cfg!(windows) {
            env.insert("PATHEXT".to_owned(), ".EXE;.CMD;.BAT".to_owned());
        }

        let grep_rel = if cfg!(windows) {
            "usr/bin/grep.exe"
        } else {
            "usr/bin/grep"
        };
        let risky = parse_script(&format!(
            "cd . && {grep_rel} -rn 'Path::new(\"\\.\")' --include=*.rs src/ | head -20"
        ))
        .unwrap();
        assert!(script_needs_msys_posix_fallback(&risky, dir.path(), &env));

        let safe = parse_script(&format!(
            "cd . && {grep_rel} -rn 'cfg(windows)' --include=*.rs src/ | head -20"
        ))
        .unwrap();
        assert!(!script_needs_msys_posix_fallback(&safe, dir.path(), &env));

        // Quoted wildcard passed to MSYS2 binary must fall back to git_bash so
        // MSYS2 runtime globify does not expand `"*.md"` against cwd.
        let fake_find = if cfg!(windows) {
            msys_bin.join("find.exe")
        } else {
            msys_bin.join("find")
        };
        std::fs::write(&fake_find, b"").unwrap();
        let find_rel = if cfg!(windows) {
            "usr/bin/find.exe"
        } else {
            "usr/bin/find"
        };
        let quoted_glob = parse_script(&format!(
            "{find_rel} . -maxdepth 2 -name \"*.md\" -not -path \"./.git/*\""
        ))
        .unwrap();
        assert!(script_needs_msys_posix_fallback(&quoted_glob, dir.path(), &env));
    }

    #[test]
    fn falls_back_to_posix_for_shell_keywords_and_builtins_like_time() {
        for cmd in [
            "time echo hi",
            "cd . ; time cargo --version",
            "printf '%s\\n' ok",
            "test -f Cargo.toml && echo yes",
            "[ -f Cargo.toml ] && echo yes",
            "[[ -f Cargo.toml ]] && echo yes",
            "command -v python",
            "builtin echo ok",
        ] {
            assert_eq!(
                parse_script(cmd).unwrap_err(),
                Fallback::Posix,
                "expected POSIX fallback for `{cmd}`"
            );
        }
    }

    #[test]
    fn streams_pipelines_concurrently_and_short_circuits_on_broken_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let py = if cfg!(windows) { "python" } else { "python3" };
        // Upstream produces 100_000 lines; downstream reads only 3 lines and exits immediately.
        let cmd = format!(
            "{py} -c 'import sys\ntry:\n for i in range(100000): print(i, flush=True)\nexcept (BrokenPipeError, OSError):\n pass' | {py} -c 'import sys\nfor _ in range(3): print(sys.stdin.readline().strip())'"
        );
        let ExecAttempt::Ran(out) = try_run(
            &mut RunSpec {
                launch: super::super::runner::Launch::Shell(""),
                cwd: dir.path(),
                timeout: Duration::from_secs(10),
                poll_interval: Duration::from_millis(10),
                stdin: None,
                stream_limit: 64 * 1024,
                env_overrides: &[],
                cancel: None,
                on_progress: None,
            },
            &cmd,
        )
        .unwrap() else {
            panic!("should execute streaming pipeline inside mini_shell");
        };
        assert_eq!(out.backend, "mini_shell");
        assert_eq!(out.exit_code, Some(0));
        assert!(!out.timed_out);
        let lines: Vec<&str> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
        assert_eq!(lines, vec!["0", "1", "2"]);
    }

    #[test]
    fn single_builtin_honors_prefix_env_without_leaking_to_outer_env() {
        let dir = tempfile::tempdir().unwrap();
        let ExecAttempt::Ran(out) = try_run(
            &mut RunSpec {
                launch: super::super::runner::Launch::Shell(""),
                cwd: dir.path(),
                timeout: Duration::from_secs(10),
                poll_interval: Duration::from_millis(10),
                stdin: None,
                stream_limit: 64 * 1024,
                env_overrides: &[],
                cancel: None,
                on_progress: None,
            },
            "FOO=hello echo $FOO && echo after:$FOO",
        )
        .unwrap() else {
            panic!("should execute inside mini_shell");
        };
        assert_eq!(out.backend, "mini_shell");
        assert_eq!(out.exit_code, Some(0));
        let lines: Vec<&str> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
        assert_eq!(lines, vec!["hello", "after:"]);
    }
}
