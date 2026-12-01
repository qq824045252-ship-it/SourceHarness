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
//! Commands outside this subset return a typed [`Fallback`] so `runner::run`
//! routes Windows `cmd` constructs (`%VAR%`, `start`, `dir`, ...) to `cmd.exe`
//! and complex POSIX constructs (`for`/`if`, `$(...)`, `<<`, globs, streaming
//! pipes when Git Bash is installed) to Git Bash.

use super::runner::{
    read_stream, resolve_program_in_env, ChildGuard, RunOutcome, RunSpec, NON_INTERACTIVE_ENV,
    SCRUB_ENV_KEYS,
};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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
}

impl Word {
    fn expand(&self, env: &BTreeMap<String, String>) -> String {
        let mut out = String::new();
        for seg in &self.segments {
            match seg {
                Segment::Lit(s) => out.push_str(s),
                Segment::Var(name) => {
                    if let Some(val) = lookup_env(env, name) {
                        out.push_str(val);
                    }
                }
            }
        }
        out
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
    if word.was_quoted || word.segments.is_empty() {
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
            was_quoted: false,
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
            cur_lit.push(ch);
            i += 1;
        }
        flush_lit(&mut cur_lit, &mut segments);
        tokens.push(Token::Word(Word {
            segments,
            was_quoted,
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

fn parse_script(input: &str, prefer_streaming_pipe: bool) -> Result<Script, Fallback> {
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
                if prefer_streaming_pipe || cmd.argv.is_empty() {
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
                            "if" | "for" | "while" | "until" | "case" | "function"
                        ) {
                            return Err(Fallback::Posix);
                        }
                    }
                }
                if !word.was_quoted
                    && matches!(
                        word.segments.first(),
                        Some(Segment::Lit(l)) if l == "~" || l.starts_with("~/") || l.starts_with("~\\")
                    )
                {
                    return Err(Fallback::Posix);
                }
                if !word.was_quoted
                    && word
                        .segments
                        .iter()
                        .any(|s| matches!(s, Segment::Lit(l) if l.contains('*') || l.contains('?')))
                {
                    return Err(Fallback::Posix);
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

fn open_redir_file(cwd: &Path, path: &str, read: bool, append: bool) -> io::Result<Option<File>> {
    if is_null_device(path) {
        return Ok(None);
    }
    let full = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        cwd.join(path)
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
    spec: &RunSpec<'_>,
    command: &str,
    prefer_streaming_pipe: bool,
) -> Result<ExecAttempt, String> {
    let script = match parse_script(command, prefer_streaming_pipe) {
        Ok(script) => script,
        Err(fallback) => return Ok(ExecAttempt::Fallback(fallback)),
    };

    let started = Instant::now();
    let deadline = started + spec.timeout;
    let mut stdout_file = tempfile::tempfile().map_err(|e| e.to_string())?;
    let mut stderr_file = tempfile::tempfile().map_err(|e| e.to_string())?;
    let mut cwd = spec.cwd.to_path_buf();
    let mut env = build_base_env(spec.env_overrides);
    let mut last_exit: Option<i32> = Some(0);
    let mut timed_out = false;
    let mut launch_error: Option<String> = None;
    let mut stdin_remaining = spec.stdin;

    for (cond, pipeline) in script {
        let prev_ok = last_exit == Some(0);
        match cond {
            Cond::And if !prev_ok => continue,
            Cond::Or if prev_ok => continue,
            _ => {}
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
            let argv: Vec<String> = cmd.argv.iter().map(|w| w.expand(&env)).collect();
            if let Some(code) = try_builtin(
                &argv,
                &cmd.redirs,
                &mut cwd,
                &mut env,
                &mut stdout_file,
                &mut stderr_file,
            )? {
                last_exit = Some(code);
                continue;
            }
        }

        match run_pipeline(
            &pipeline,
            &cwd,
            &env,
            stage_stdin,
            &mut stdout_file,
            &mut stderr_file,
            deadline,
            spec.poll_interval,
        )? {
            PipeOutcome::Finished(code) => last_exit = code,
            PipeOutcome::TimedOut => {
                timed_out = true;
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
        read_stream(&mut stdout_file, spec.stream_limit).map_err(|e| e.to_string())?;
    let (stderr, stderr_clipped) =
        read_stream(&mut stderr_file, spec.stream_limit).map_err(|e| e.to_string())?;
    Ok(ExecAttempt::Ran(RunOutcome {
        exit_code: last_exit,
        timed_out,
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
    stdout_file: &mut File,
    stderr_file: &mut File,
) -> Result<Option<i32>, String> {
    let prog = argv[0].as_str();
    match prog {
        "true" => Ok(Some(0)),
        "false" => Ok(Some(1)),
        "cd" => {
            let target = argv.get(1).map_or(".", String::as_str);
            let next = if Path::new(target).is_absolute() {
                PathBuf::from(target)
            } else {
                cwd.join(target)
            };
            match next.canonicalize() {
                Ok(dir) if dir.is_dir() => {
                    *cwd = dir;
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
            write_builtin_output(cwd, env, redirs, stdout_file, line.as_bytes())?;
            Ok(Some(0))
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
            write_builtin_output(cwd, env, redirs, stdout_file, text.as_bytes())?;
            Ok(Some(0))
        }
        _ => Ok(None),
    }
}

fn write_builtin_output(
    cwd: &Path,
    env: &BTreeMap<String, String>,
    redirs: &[Redir],
    stdout_file: &mut File,
    bytes: &[u8],
) -> Result<(), String> {
    let mut target_file: Option<Option<File>> = None;
    for r in redirs {
        match r {
            Redir::StdoutTrunc(w) => {
                target_file = Some(
                    open_redir_file(cwd, &w.expand(env), false, false)
                        .map_err(|e| e.to_string())?,
                );
            }
            Redir::StdoutAppend(w) => {
                target_file = Some(
                    open_redir_file(cwd, &w.expand(env), false, true)
                        .map_err(|e| e.to_string())?,
                );
            }
            _ => {}
        }
    }
    match target_file {
        Some(Some(mut f)) => f.write_all(bytes).map_err(|e| e.to_string()),
        Some(None) => Ok(()),
        None => stdout_file.write_all(bytes).map_err(|e| e.to_string()),
    }
}

enum PipeOutcome {
    Finished(Option<i32>),
    TimedOut,
    LaunchError(String),
}

#[allow(clippy::too_many_arguments)]
fn run_pipeline(
    pipeline: &[SimpleCmd],
    cwd: &Path,
    base_env: &BTreeMap<String, String>,
    initial_stdin: Option<&[u8]>,
    stdout_file: &mut File,
    stderr_file: &mut File,
    deadline: Instant,
    poll_interval: std::time::Duration,
) -> Result<PipeOutcome, String> {
    let mut pipe_in: Option<File> = match initial_stdin {
        Some(bytes) => {
            let mut f = tempfile::tempfile().map_err(|e| e.to_string())?;
            f.write_all(bytes).map_err(|e| e.to_string())?;
            f.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
            Some(f)
        }
        None => None,
    };

    let mut last_code: Option<i32> = Some(0);
    for (stage_idx, stage) in pipeline.iter().enumerate() {
        let is_last = stage_idx + 1 == pipeline.len();
        let mut stage_env = base_env.clone();
        for (k, v) in &stage.env {
            let expanded = v.expand(&stage_env);
            set_env(&mut stage_env, k.clone(), expanded);
        }
        let argv: Vec<String> = stage.argv.iter().map(|w| w.expand(&stage_env)).collect();
        if argv.is_empty() {
            continue;
        }

        let mut next_pipe_buf = if is_last {
            None
        } else {
            Some(tempfile::tempfile().map_err(|e| e.to_string())?)
        };

        if matches!(argv[0].as_str(), "echo" | "pwd" | "true" | "false") {
            let mut temp_cwd = cwd.to_path_buf();
            let out_dest = next_pipe_buf.as_mut().unwrap_or(stdout_file);
            if let Some(code) = try_builtin(
                &argv,
                &stage.redirs,
                &mut temp_cwd,
                &mut stage_env,
                out_dest,
                stderr_file,
            )? {
                last_code = Some(code);
                if let Some(mut buf) = next_pipe_buf {
                    buf.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
                    pipe_in = Some(buf);
                } else {
                    pipe_in = None;
                }
                continue;
            }
        }

        let program = resolve_program_in_env(
            &argv[0],
            cwd,
            lookup_env(&stage_env, "PATH"),
            lookup_env(&stage_env, "PATHEXT"),
        );
        let mut cmd = Command::new(&program);
        cmd.args(&argv[1..]).current_dir(cwd).env_clear();
        for (k, v) in &stage_env {
            cmd.env(k, v);
        }

        let mut stdin_stdio = pipe_in.take().map_or_else(Stdio::null, Stdio::from);
        let mut stdout_handle: Option<File> = Some(match next_pipe_buf.as_ref() {
            Some(buf) => buf.try_clone().map_err(|e| e.to_string())?,
            None => stdout_file.try_clone().map_err(|e| e.to_string())?,
        });
        let mut stderr_handle: Option<File> =
            Some(stderr_file.try_clone().map_err(|e| e.to_string())?);

        for r in &stage.redirs {
            match r {
                Redir::Stdin(w) => {
                    let f = open_redir_file(cwd, &w.expand(&stage_env), true, false)
                        .map_err(|e| e.to_string())?;
                    stdin_stdio = f.map_or_else(Stdio::null, Stdio::from);
                }
                Redir::StdoutTrunc(w) => {
                    stdout_handle = open_redir_file(cwd, &w.expand(&stage_env), false, false)
                        .map_err(|e| e.to_string())?;
                }
                Redir::StdoutAppend(w) => {
                    stdout_handle = open_redir_file(cwd, &w.expand(&stage_env), false, true)
                        .map_err(|e| e.to_string())?;
                }
                Redir::StderrTrunc(w) => {
                    stderr_handle = open_redir_file(cwd, &w.expand(&stage_env), false, false)
                        .map_err(|e| e.to_string())?;
                }
                Redir::StderrAppend(w) => {
                    stderr_handle = open_redir_file(cwd, &w.expand(&stage_env), false, true)
                        .map_err(|e| e.to_string())?;
                }
                Redir::StderrToStdout => {
                    stderr_handle = stdout_handle
                        .as_ref()
                        .map(|f| f.try_clone().map_err(|e| e.to_string()))
                        .transpose()?;
                }
            }
        }

        cmd.stdin(stdin_stdio)
            .stdout(stdout_handle.map_or_else(Stdio::null, Stdio::from))
            .stderr(stderr_handle.map_or_else(Stdio::null, Stdio::from));

        match ChildGuard::spawn(cmd) {
            Ok(mut guard) => {
                let outcome = loop {
                    match guard.try_wait() {
                        Ok(Some(code)) => break PipeOutcome::Finished(code),
                        Ok(None) if Instant::now() < deadline => std::thread::sleep(poll_interval),
                        Ok(None) => break PipeOutcome::TimedOut,
                        Err(err) => return Err(err.to_string()),
                    }
                };
                drop(guard);
                match outcome {
                    PipeOutcome::Finished(code) => last_code = code,
                    other => return Ok(other),
                }
            }
            Err(err) => return Ok(PipeOutcome::LaunchError(format!("{}: {err}", argv[0]))),
        }

        if let Some(mut buf) = next_pipe_buf {
            buf.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
            pipe_in = Some(buf);
        }
    }

    Ok(PipeOutcome::Finished(last_code))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn routes_posix_vs_cmd_fallbacks_cleanly() {
        assert!(parse_script("FOO=1 python -c 'print(\"hi\")' && echo ok", false).is_ok());
        assert!(parse_script("cd sub && npm run build 2>&1", false).is_ok());
        assert_eq!(
            parse_script("start /B ping -n 5 127.0.0.1 & echo done", true).unwrap_err(),
            Fallback::Cmd
        );
        assert_eq!(
            parse_script("echo %CI%", true).unwrap_err(),
            Fallback::Cmd
        );
        assert_eq!(
            parse_script("for f in a b; do echo $f; done", true).unwrap_err(),
            Fallback::Posix
        );
        assert_eq!(
            parse_script("echo hi | cat", true).unwrap_err(),
            Fallback::Posix
        );
    }

    #[test]
    fn executes_builtins_env_cd_and_redirections_without_host_shell() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        let ExecAttempt::Ran(out) = try_run(
            &RunSpec {
                launch: super::super::runner::Launch::Shell(""),
                cwd: dir.path(),
                timeout: Duration::from_secs(5),
                poll_interval: Duration::from_millis(10),
                stdin: None,
                stream_limit: 64 * 1024,
                env_overrides: &[],
            },
            "export GREET='hello world' && cd sub && echo \"$GREET\" > out.txt && echo done",
            false,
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
            &RunSpec {
                launch: super::super::runner::Launch::Shell(""),
                cwd: dir.path(),
                timeout: Duration::from_secs(5),
                poll_interval: Duration::from_millis(10),
                stdin: None,
                stream_limit: 64 * 1024,
                env_overrides: &[],
            },
            "false && echo skipped || echo recovered",
            false,
        )
        .unwrap() else {
            panic!("should execute inside mini_shell");
        };
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "recovered\n");
    }
}
