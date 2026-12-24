use super::journal::Journal;
use super::output;
use super::tools::{parse, rejected, Reply};
use crate::config::RuntimeLimits;
use crate::transport::RunObserver;
use crate::workspace::WorkspaceContext;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

pub(super) const MAX_COMMAND_BYTES: usize = 131_072;
pub(super) const MAX_STDIN_BYTES: usize = 1_048_576;

/// Read-only commands still run next to background jobs and parallel siblings,
/// so two of them can refresh the `git` index stat cache at the same time and
/// race on `.git/index.lock`. `GIT_OPTIONAL_LOCKS=0` only drops that optional
/// refresh lock; mandatory write locks (`git add`, `commit`, `checkout`) stay
/// untouched, so a read-only exec keeps the same guarantees.
fn exec_env(read_only: bool) -> Vec<(String, String)> {
    if read_only {
        vec![("GIT_OPTIONAL_LOCKS".to_owned(), "0".to_owned())]
    } else {
        Vec::new()
    }
}

/// Detect the distiller family the same way for serial, parallel, and
/// background execs: unwrap a `sh -c` / `bash -c` wrapper first so the shell
/// does not hide `cargo` / `pytest` / `npm` behind a generic program name.
fn detect_tool_family_for_argv(program: &Path, argv: &[String]) -> output::ToolFamily {
    match super::runner::unwrap_posix_shell_launch(program, argv.get(1..).unwrap_or_default()) {
        Some(script) => output::detect_tool_from_command(script),
        None => output::detect_tool_from_argv(argv),
    }
}

/// Quote-aware splitter for POSIX shell command chains (`;`, `\n`, `|`, `||`, `&`, `&&`).
/// Shared by `exec` (search-command detection) and `output` (tool-family detection) so
/// both agree on quoted metacharacters and redirections like `2>&1`.
pub(super) fn split_shell_segments(command: &str) -> Vec<&str> {
    split_shell_segments_with_pipe(command)
        .into_iter()
        .map(|(segment, _)| segment)
        .collect()
}

/// Same split as `split_shell_segments`, plus whether each segment follows a
/// single pipe (so it reads stdin) rather than `||`, `&&`, `;`, or a newline.
fn split_shell_segments_with_pipe(command: &str) -> Vec<(&str, bool)> {
    let bytes = command.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut start = 0usize;
    let mut segments = Vec::new();
    let mut from_pipe = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if b == b'\\' {
            escaped = true;
            i += 1;
            continue;
        }
        if in_double {
            if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' => in_single = true,
            b'"' => in_double = true,
            b';' | b'\n' => {
                let seg = command[start..i].trim();
                if !seg.is_empty() {
                    segments.push((seg, from_pipe));
                }
                start = i + 1;
                from_pipe = false;
            }
            b'|' => {
                let seg = command[start..i].trim();
                if !seg.is_empty() {
                    segments.push((seg, from_pipe));
                }
                let double = bytes.get(i + 1) == Some(&b'|');
                if double {
                    i += 1;
                }
                start = i + 1;
                from_pipe = !double;
            }
            b'&' => {
                let is_and = bytes.get(i + 1) == Some(&b'&');
                let is_redir = !is_and
                    && ((i > 0 && matches!(bytes[i - 1], b'>' | b'<'))
                        || bytes.get(i + 1) == Some(&b'>'));
                if !is_redir {
                    let seg = command[start..i].trim();
                    if !seg.is_empty() {
                        segments.push((seg, from_pipe));
                    }
                    if is_and {
                        i += 1;
                    }
                    start = i + 1;
                    from_pipe = false;
                }
            }
            _ => {}
        }
        i += 1;
    }
    let tail = command[start..].trim();
    if !tail.is_empty() {
        segments.push((tail, from_pipe));
    }
    segments
}

fn last_shell_segment(command: &str) -> &str {
    split_shell_segments(command).last().copied().unwrap_or("")
}

fn normalize_prog_stem(raw: &str) -> String {
    let trimmed = raw.trim_matches(['"', '\'']);
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    let lower = base.to_ascii_lowercase();
    for ext in [".exe", ".cmd", ".bat", ".com", ".ps1"] {
        if let Some(stripped) = lower.strip_suffix(ext) {
            return stripped.to_owned();
        }
    }
    lower
}

fn is_search_tokens<'a>(tokens: impl IntoIterator<Item = &'a str>) -> bool {
    let mut iter = tokens.into_iter().skip_while(|t| {
        t.contains('=')
            && !t.starts_with('=')
            && !t.starts_with('-')
            && !t.starts_with('"')
            && !t.starts_with('\'')
    });
    let Some(first) = iter.next() else {
        return false;
    };
    match normalize_prog_stem(first).as_str() {
        "grep" | "egrep" | "fgrep" | "rg" => true,
        "git" => {
            while let Some(tok) = iter.next() {
                let tok = tok.trim_matches(['"', '\'']);
                if matches!(tok, "-C" | "-c" | "--git-dir" | "--work-tree") {
                    let _ = iter.next();
                    continue;
                }
                if tok.starts_with('-') {
                    continue;
                }
                return tok == "grep";
            }
            false
        }
        _ => false,
    }
}

fn is_search_command(command: &str) -> bool {
    is_search_tokens(last_shell_segment(command).split_ascii_whitespace())
}

fn is_search_argv(program: &Path, args: &[String]) -> bool {
    if let Some(script) = super::runner::unwrap_posix_shell_launch(program, args) {
        return is_search_command(script);
    }
    let prog = program.to_string_lossy();
    is_search_tokens(std::iter::once(prog.as_ref()).chain(args.iter().map(String::as_str)))
}

#[derive(Deserialize)]
struct Args {
    command: Option<String>,
    argv: Option<Vec<String>>,
    timeout_seconds: Option<u64>,
    stdin: Option<String>,
    #[serde(default)]
    background: bool,
}

/// Catch the two field names models actually type instead of the schema's
/// `timeout_seconds` / `command`; permissive unknown fields stay ignored otherwise.
fn miswritten_exec_arg(args: &Value) -> Option<Value> {
    if !args["timeout_ms"].is_null() && args["timeout_seconds"].is_null() {
        return Some(rejected(
            "INVALID_ARGUMENT",
            "Use `timeout_seconds` (not `timeout_ms`); `timeout_ms` was ignored and the default timeout would apply.",
        ));
    }
    if !args["input"].is_null() && args["command"].is_null() && args["argv"].is_null() {
        return Some(rejected(
            "INVALID_ARGUMENT",
            "Use `command` (shell string) instead of `input`.",
        ));
    }
    None
}

/// True for a command segment that runs a test suite with aggregate summary
/// lines: `cargo test` / `cargo nextest`, pytest (incl. `python -m pytest`),
/// unittest. Other cargo subcommands (`check`/`build`/`tree`/`metadata`/
/// `clippy`) are deliberately excluded — piping them into `head` to read the
/// first errors or a dependency tree is legitimate, and they have no
/// `test result:` aggregates to lose.
fn is_suite_segment(segment: &str) -> bool {
    // `pytest --version | head` prints one line and exits; there is no
    // `test result:` aggregate to truncate.
    if is_help_or_version_probe(segment) {
        return false;
    }
    match output::detect_tool_from_command(segment) {
        output::ToolFamily::Pytest => return true,
        output::ToolFamily::Cargo => {
            let mut tokens = segment.split_ascii_whitespace().map(|t| t.trim_matches(['"', '\'']));
            // Skip inline KEY=VAL assignments, then the cargo program itself.
            for token in tokens.by_ref() {
                let base = token.rsplit(['/', '\\']).next().unwrap_or(token).to_ascii_lowercase();
                if base == "cargo" || base == "cargo.exe" {
                    break;
                }
                if !token.contains('=') {
                    return false;
                }
            }
            // First non-flag word is the subcommand (`+toolchain` pins skipped).
            let subcommand = tokens.find(|t| !t.starts_with('-') && !t.starts_with('+'));
            return matches!(subcommand, Some("test") | Some("nextest"));
        }
        _ => {}
    }
    let mut tokens = segment.split_ascii_whitespace().map(|t| t.trim_matches(['"', '\'']));
    let Some(program) = tokens.next() else { return false; };
    let base = program.rsplit(['/', '\\']).next().unwrap_or(program).to_ascii_lowercase();
    if !matches!(base.as_str(), "python" | "python3" | "python.exe" | "python3.exe" | "py" | "py.exe") {
        return false;
    }
    let rest: Vec<&str> = tokens.collect();
    rest.windows(2).any(|w| w[0] == "-m" && w[1] == "unittest")
}

fn is_help_or_version_probe(segment: &str) -> bool {
    segment
        .split_ascii_whitespace()
        .map(|token| token.trim_matches(['"', '\'']))
        .any(|token| matches!(token, "--version" | "-V" | "--help" | "-h"))
}

/// Strip a trailing `| ... | tail/head` pipeline from a test-suite segment
/// (`cargo test`/`nextest`, `pytest`, `unittest`) so exec can distill the full
/// aggregate summary without rejecting compound commands. Surrounding `&&`/`||`/`;`
/// segments and non-suite pipelines stay intact.
fn rewrite_suite_pipe(command: &str) -> Option<(String, String)> {
    let segments = split_shell_segments(command);
    if segments.len() < 2 {
        return None;
    }
    let base_ptr = command.as_ptr() as usize;
    let span = |seg: &str| -> (usize, usize) {
        let start = seg.as_ptr() as usize - base_ptr;
        (start, start + seg.len())
    };
    let mut strips: Vec<(usize, usize)> = Vec::new();
    let mut check_chain = |chain: &[&str]| {
        if chain.len() < 2 || !is_suite_segment(chain[0]) {
            return;
        }
        let truncates = chain[1..].iter().any(|segment| {
            let Some(consumer) = segment.split_ascii_whitespace().next() else { return false; };
            let consumer = consumer.trim_matches(['"', '\'']);
            let base = consumer.rsplit(['/', '\\']).next().unwrap_or(consumer).to_ascii_lowercase();
            matches!(base.as_str(), "tail" | "tail.exe" | "head" | "head.exe")
        });
        if truncates {
            let (_, first_end) = span(chain[0]);
            let (_, last_end) = span(chain[chain.len() - 1]);
            strips.push((first_end, last_end));
        }
    };
    let mut chain: Vec<&str> = vec![segments[0]];
    for i in 1..segments.len() {
        let (_, prev_end) = span(segments[i - 1]);
        let (next_start, _) = span(segments[i]);
        if command[prev_end..next_start].trim() == "|" {
            chain.push(segments[i]);
        } else {
            check_chain(&chain);
            chain = vec![segments[i]];
        }
    }
    check_chain(&chain);
    if strips.is_empty() {
        return None;
    }
    let mut rewritten = String::with_capacity(command.len());
    let mut stripped_parts = Vec::with_capacity(strips.len());
    let mut cursor = 0usize;
    for (start, end) in strips {
        rewritten.push_str(&command[cursor..start]);
        stripped_parts.push(command[start..end].trim());
        cursor = end;
    }
    rewritten.push_str(&command[cursor..]);
    Some((rewritten, stripped_parts.join("; ")))
}

/// A heredoc operator found on a command line: the delimiter the shell waits
/// for, and whether the closing line may be indented with tabs (`<<-`).
struct HeredocOperator {
    delimiter: String,
    strip_tabs: bool,
}

/// Static check for a heredoc whose closing delimiter line never appears.
///
/// The shell does not treat this as a syntax error: it warns once and hands
/// the rest of the script to the heredoc body, so every command after the
/// open ended up in the script text instead of running. Rejecting before the
/// spawn keeps the script the model wrote and the script that runs identical.
fn unterminated_heredoc(command: &str) -> Option<String> {
    let mut pending: VecDeque<HeredocOperator> = VecDeque::new();
    // A quoted string (or an escape) may span lines, so the scanner state
    // survives the line loop; heredoc bodies are literal and are skipped whole.
    let mut quote: Option<u8> = None;
    let mut depth = 0usize;
    for raw in command.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(operator) = pending.front() {
            let candidate = if operator.strip_tabs { line.trim_start_matches('\t') } else { line };
            if candidate == operator.delimiter {
                pending.pop_front();
            }
            continue;
        }
        let bytes = line.as_bytes();
        let mut escaped = false;
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            if escaped {
                escaped = false;
                i += 1;
                continue;
            }
            if let Some(open) = quote {
                if b == b'\\' && open == b'"' { escaped = true; }
                else if b == open { quote = None; }
                i += 1;
                continue;
            }
            match b {
                b'\\' => { escaped = true; i += 1; }
                b'\'' | b'"' => { quote = Some(b); i += 1; }
                // `((` / `$((` hold arithmetic, where `<<` is a shift.
                b'(' => { depth += 1; i += 1; }
                b')' => { depth = depth.saturating_sub(1); i += 1; }
                b'#' if i == 0 || is_shell_boundary(bytes[i - 1]) => break,
                b'<' if depth == 0 && bytes.get(i + 1) == Some(&b'<') => {
                    // `<<<` is a here-string and `<<=` an arithmetic
                    // assignment: neither waits for a delimiter line.
                    if matches!(bytes.get(i + 2), Some(b'<') | Some(b'=')) { i += 3; continue; }
                    match heredoc_operator(line, i) {
                        Some((operator, next)) => { pending.push_back(operator); i = next; }
                        None => i += 2,
                    }
                }
                _ => i += 1,
            }
        }
    }
    pending.front().map(|operator| operator.delimiter.clone())
}

/// Parses `<<DELIM`, `<<-DELIM`, `<< 'DELIM'` and `<<\DELIM` at `start`,
/// returning the operator and the index just past its delimiter.
fn heredoc_operator(line: &str, start: usize) -> Option<(HeredocOperator, usize)> {
    let bytes = line.as_bytes();
    let mut i = start + 2;
    let strip_tabs = bytes.get(i) == Some(&b'-');
    if strip_tabs { i += 1; }
    while matches!(bytes.get(i), Some(b' ') | Some(b'\t')) { i += 1; }
    let (delimiter, next) = match *bytes.get(i)? {
        open @ (b'\'' | b'"') => {
            let end = line[i + 1..].find(open as char)?;
            (line[i + 1..i + 1 + end].to_owned(), i + end + 2)
        }
        b'\\' => {
            let len = line[i + 1..]
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .unwrap_or(line.len() - i - 1);
            (line[i + 1..i + 1 + len].to_owned(), i + 1 + len)
        }
        _ => {
            let len = line[i..]
                .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')))
                .unwrap_or(line.len() - i);
            (line[i..i + len].to_owned(), i + len)
        }
    };
    // A delimiter that starts with a digit or a dash is a shift expression
    // (`x << 2`) far more often than a heredoc nobody writes.
    let first = *delimiter.as_bytes().first()?;
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    Some((HeredocOperator { delimiter, strip_tabs }, next))
}

fn unterminated_heredoc_reply(delimiter: &str) -> Value {
    json!({
        "status": "error",
        "code": "INVALID_ARGUMENT",
        "reason": format!(
            "Unterminated heredoc `<<{delimiter}` (no closing `{delimiter}` line). The shell would feed the rest of the script to the heredoc body instead of running it. Add the closing delimiter line, or pass the script through the `stdin` parameter."
        ),
    })
}

/// Rejections that must happen before a process exists: the ignored-directory
/// scan guard, the suite-pipe guard, and the static heredoc check. Every exec
/// entry point shares them, so a shape cannot pass one door and fail another.
fn preflight_command(args: &Args) -> Option<Value> {
    if let Some(delimiter) = args.command.as_deref().and_then(unterminated_heredoc) {
        return Some(unterminated_heredoc_reply(&delimiter));
    }
    None
}

fn is_shell_boundary(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b';' | b'|' | b'&' | b'(' | b')')
}

fn match_harmless_redirection(rest: &str) -> Option<usize> {
    const PATS: &[&str] = &[
        "2>&1", "1>&2", "2>/dev/null", "2> /dev/null", "2>nul", "2> nul",
        "</dev/null", "< /dev/null", "<nul", "< nul",
    ];
    let bytes = rest.as_bytes();
    for pat in PATS {
        let n = pat.len();
        if bytes.len() >= n
            && rest.is_char_boundary(n)
            && rest[..n].eq_ignore_ascii_case(pat)
            && (bytes.len() == n || is_shell_boundary(bytes[n]))
        {
            return Some(n);
        }
    }
    None
}

fn strip_harmless_redirections(command: &str) -> String {
    let bytes = command.as_bytes();
    let mut out = String::with_capacity(command.len());
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if !escaped && !in_single && !in_double && (i == 0 || is_shell_boundary(bytes[i - 1])) {
            if let Some(len) = match_harmless_redirection(&command[i..]) {
                out.push(' ');
                i += len;
                continue;
            }
        }
        let ch = command[i..].chars().next().unwrap();
        if escaped {
            escaped = false;
        } else if in_single {
            if b == b'\'' { in_single = false; }
        } else if b == b'\\' {
            escaped = true;
        } else if in_double {
            if b == b'"' { in_double = false; }
        } else if b == b'\'' {
            in_single = true;
        } else if b == b'"' {
            in_double = true;
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Conservative read-only classifier. It is used to skip the expensive
/// before/after workspace snapshots and to allow parallel execution. Any shell
/// metacharacter that can write (`>`, `<`, `$(...)`, backticks) disqualifies the
/// command (after stripping harmless stderr/null redirections like `2>&1` and
/// `2>/dev/null`); unknown programs are treated as mutators.
pub(super) fn is_read_only_command(command: &str) -> bool {
    let cleaned = strip_harmless_redirections(command);
    if cleaned.contains(['>', '<', '`']) || cleaned.contains("$(") { return false; }
    split_shell_segments(&cleaned).iter().all(|segment| {
        if is_posix_for_header(segment) { return true; }
        let mut words = command_tokens(segment);
        let Some(first) = words.next() else { return true; };
        is_read_only_program(first, words)
    })
}

/// `for name in words...` is a loop header, not a command. The body is split
/// into its own `do ...` segments and validated separately. Requiring `in`
/// keeps implicit-`$@` headers on the conservative side.
fn is_posix_for_header(segment: &str) -> bool {
    let mut words = segment.split_ascii_whitespace();
    if words.next() != Some("for") { return false; }
    let Some(name) = words.next() else { return false; };
    let mut chars = name.chars();
    let valid_name = chars.next().is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric());
    valid_name && words.next() == Some("in")
}

/// Skip leading shell structure (`do`, `then`, `{`, ...) and `VAR=value`
/// assignments so the first token is the program the segment runs. Used by the
/// read-only classifier and the ignored-directory scan guard alike; keeping one
/// parser means a loop body cannot be classified one way and scanned another.
fn command_tokens(segment: &str) -> impl Iterator<Item = &str> {
    segment.split_ascii_whitespace().filter(|word| !word.is_empty()).skip_while(|token| {
        matches!(
            *token,
            "do" | "then" | "else" | "elif" | "fi" | "done" | "esac" | "{" | "}" | "(" | ")" | "!"
                | "time" | "command" | "exec"
        ) || (token.contains('=')
            && !token.starts_with('=')
            && !token.starts_with('-')
            && !token.starts_with('"')
            && !token.starts_with('\''))
    })
}

fn is_read_only_program<'a>(program: &str, args: impl Iterator<Item = &'a str>) -> bool {
    let args: Vec<&str> = args.collect();
    let name = normalize_prog_stem(program);
    match name.as_str() {
        "cd" | "pwd" | "true" | "echo" | "printf" => args.iter().all(|arg| !arg.contains(['>', '<'])),
        "grep" | "egrep" | "fgrep" | "rg" | "cat" | "head" | "tail" | "wc" | "ls" | "du" | "df"
        | "stat" | "file" | "cut" | "tr" | "which" | "where"
        | "realpath" | "readlink" | "basename" | "dirname" | "uname" | "paste" | "column" | "expr" => true,
        "sort" => !args.iter().any(|arg| {
            *arg == "-o"
                || *arg == "--output"
                || arg.starts_with("--output=")
                || *arg == "--compress-program"
                || arg.starts_with("--compress-program=")
                || (arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('o'))
        }),
        "uniq" => {
            let mut positionals = 0usize;
            let mut i = 0;
            let mut after_dd = false;
            while i < args.len() {
                let tok = args[i];
                if !after_dd {
                    if tok == "--" { after_dd = true; i += 1; continue; }
                    if matches!(tok, "-f" | "-s" | "-w" | "--skip-fields" | "--skip-chars" | "--check-chars") {
                        i += 2;
                        continue;
                    }
                    if tok.starts_with('-') && tok != "-" { i += 1; continue; }
                }
                positionals += 1;
                i += 1;
            }
            // `uniq [INPUT [OUTPUT]]`: a 2nd positional argument writes OUTPUT.
            positionals <= 1
        }
        "diff" => !args.iter().any(|arg| arg.starts_with("--output")),
        "env" => {
            let mut i = 0;
            while i < args.len() {
                let tok = args[i];
                if tok == "-S"
                    || tok == "--split-string"
                    || tok.starts_with("--split-string=")
                    || (tok.starts_with('-') && !tok.starts_with("--") && tok[1..].contains('S'))
                {
                    return false;
                }
                if matches!(tok, "-u" | "-C" | "--unset" | "--chdir") {
                    i += 2;
                    continue;
                }
                if tok == "--" {
                    i += 1;
                    break;
                }
                if tok.starts_with('-')
                    || (tok.contains('=') && !tok.starts_with('='))
                {
                    i += 1;
                    continue;
                }
                break;
            }
            if i >= args.len() {
                // Bare `env` prints the environment without running a subcommand.
                true
            } else {
                is_read_only_program(args[i], args[i + 1..].iter().copied())
            }
        }
        "sed" => !args.iter().any(|arg| {
            *arg == "-i"
                || arg.starts_with("--in-place")
                || (arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('i'))
        }),
        "find" => !args.iter().any(|arg| matches!(*arg, "-delete" | "-exec" | "-execdir" | "-ok" | "-okdir" | "-fprint" | "-fprintf")),
        "xargs" => xargs_is_read_only(&args),
        "git" => {
            if args.iter().any(|arg| arg.starts_with("--output")) { return false; }
            let mut index = 0usize;
            while index < args.len() {
                let tok = args[index].trim_matches(['"', '\'']);
                if matches!(tok, "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace") {
                    index += 2;
                    continue;
                }
                if tok.starts_with('-') { index += 1; continue; }
                let rest = &args[index + 1..];
                return match tok {
                    "status" | "log" | "diff" | "show" | "rev-parse" | "ls-files" | "grep" | "blame"
                    | "for-each-ref" | "rev-list" | "shortlog" | "describe" | "ls-tree" | "cat-file" | "name-rev" => true,
                    "branch" => git_branch_is_read_only(rest),
                    "tag" => git_tag_is_read_only(rest),
                    _ => false,
                };
            }
            false
        }
        _ => false,
    }
}

/// `xargs` recurses into the program it will run. Options that consume a value
/// are skipped; `--` ends option parsing. With no program, xargs defaults to
/// echoing its input, which is read-only.
fn xargs_is_read_only(args: &[&str]) -> bool {
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].trim_matches(['"', '\'']);
        if arg == "--" { index += 1; break; }
        if !arg.starts_with('-') || arg == "-" { break; }
        match arg {
            // Required arguments accept a separate word. `--replace` and
            // `--eof` are the two optional-argument long options: their value
            // must be attached with `=`, so the next word is the command.
            "-I" | "-n" | "--max-args" | "-P" | "--max-procs" | "-L" | "--max-lines"
            | "-s" | "--max-chars" | "-E" | "-d" | "--delimiter" | "-a" | "--arg-file" => index += 2,
            _ => index += 1,
        }
    }
    match args.get(index) {
        Some(program) => is_read_only_program(program, args[index + 1..].iter().copied()),
        None => true,
    }
}

fn git_branch_is_read_only(args: &[&str]) -> bool {
    let (mut list_mode, mut positionals, mut skip_next) = (false, 0usize, false);
    for raw in args {
        let arg = raw.trim_matches(['"', '\'']);
        if skip_next { skip_next = false; continue; }
        if arg.is_empty() { continue; }
        match arg {
            "-l" | "--list" | "--show-current" => list_mode = true,
            "--contains" | "--merged" | "--no-merged" | "--points-at" => { list_mode = true; skip_next = true; }
            "--sort" | "--format" | "--abbrev" | "--color" | "--column" => skip_next = true,
            "--all" | "--remotes" | "--verbose" | "--no-color" | "--no-column" | "--ignore-case" | "--omit-empty" => {}
            _ if arg.starts_with("--") => {
                if arg.starts_with("--contains=") || arg.starts_with("--merged=") || arg.starts_with("--no-merged=") || arg.starts_with("--points-at=") {
                    list_mode = true;
                } else if !(arg.starts_with("--sort=") || arg.starts_with("--format=") || arg.starts_with("--abbrev=")
                    || arg.starts_with("--color=") || arg.starts_with("--column="))
                {
                    return false;
                }
            }
            _ if arg.starts_with('-') => {
                // Short flags that create, move, copy, delete, force, track, or
                // change upstream all mutate refs or config.
                if arg[1..].chars().any(|c| matches!(c, 'd' | 'D' | 'm' | 'M' | 'c' | 'C' | 'f' | 't' | 'u')) {
                    return false;
                }
            }
            _ => positionals += 1,
        }
    }
    list_mode || positionals == 0
}

fn git_tag_is_read_only(args: &[&str]) -> bool {
    let (mut list_mode, mut positionals, mut skip_next) = (false, 0usize, false);
    for raw in args {
        let arg = raw.trim_matches(['"', '\'']);
        if skip_next { skip_next = false; continue; }
        if arg.is_empty() { continue; }
        match arg {
            "-l" | "--list" | "-v" | "--verify" => list_mode = true,
            "--contains" | "--no-contains" | "--points-at" | "--merged" | "--no-merged" => { list_mode = true; skip_next = true; }
            "--sort" | "--format" | "--color" | "--column" | "-n" => skip_next = true,
            "--no-color" | "--no-column" | "--ignore-case" | "-i" | "--omit-empty" => {}
            _ if arg.starts_with("--") => {
                if arg.starts_with("--contains=") || arg.starts_with("--no-contains=") || arg.starts_with("--points-at=")
                    || arg.starts_with("--merged=") || arg.starts_with("--no-merged=")
                {
                    list_mode = true;
                } else if !(arg.starts_with("--sort=") || arg.starts_with("--format=")
                    || arg.starts_with("--color=") || arg.starts_with("--column="))
                {
                    return false;
                }
            }
            _ if arg.starts_with('-') => {
                let short = &arg[1..];
                if short.chars().all(|c| c.is_ascii_digit()) { continue; }
                // -a/-s/-u/-f/-d/-m/-F/-e/-c all create, sign, delete, or edit tags.
                if short.chars().any(|c| matches!(c, 'a' | 's' | 'u' | 'f' | 'd' | 'm' | 'F' | 'e' | 'c')) {
                    return false;
                }
            }
            _ => positionals += 1,
        }
    }
    list_mode || positionals == 0
}

fn is_read_only_argv(program: &Path, args: &[String]) -> bool {
    if let Some(script) = super::runner::unwrap_posix_shell_launch(program, args) {
        return is_read_only_command(script);
    }
    let name = program.to_string_lossy();
    is_read_only_program(&name, args.iter().map(String::as_str))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run(ctx: &WorkspaceContext, journal: &mut Journal, run: usize, operation: &str, args: &Value, observer: &mut dyn RunObserver, cancel: Option<&AtomicBool>, limits: &RuntimeLimits) -> Reply {
    if let Some(error) = miswritten_exec_arg(args) { return Ok(error); }
    let mut args: Args = match parse(args) { Ok(args) => args, Err(error) => return Ok(error) };
    if args.background {
        return Ok(rejected("INVALID_ARGUMENT", "Background exec is started through the session job dispatcher."));
    }
    let max_timeout = limits.exec_max_timeout_seconds.max(1);
    let default_timeout = limits.exec_default_timeout_seconds.clamp(1, max_timeout);
    let timeout = args.timeout_seconds.unwrap_or(default_timeout);
    let stdin_bytes = args.stdin.as_deref().map_or(0, str::len);
    if !(1..=max_timeout).contains(&timeout) {
        return Ok(rejected("INVALID_ARGUMENT", &format!("timeout_seconds={timeout} is outside the allowed range 1–{max_timeout}.")));
    }
    if stdin_bytes > MAX_STDIN_BYTES {
        return Ok(rejected("INVALID_ARGUMENT", &format!("stdin is {stdin_bytes} bytes, above the {MAX_STDIN_BYTES}-byte limit.")));
    }
    if let Some(rejection) = preflight_command(&args) {
        return Ok(rejection);
    }
    let rewritten_suite_pipe = args.command.as_deref().and_then(rewrite_suite_pipe).map(|(rewritten, stripped)| {
        args.command = Some(rewritten);
        stripped
    });
    let (launch_mode, tool_family, is_search_cmd) = match (&args.command, &args.argv) {
        (Some(cmd), None) => {
            if cmd.trim().is_empty() || cmd.len() > MAX_COMMAND_BYTES {
                return Ok(rejected("INVALID_ARGUMENT", &format!("Supply a non-empty command of at most {MAX_COMMAND_BYTES} bytes.")));
            }
            (
                super::runner::Launch::Shell(cmd.as_str()),
                output::detect_tool_from_command(cmd),
                is_search_command(cmd),
            )
        }
        (None, Some(argv)) => {
            let total_bytes: usize = argv.iter().map(String::len).sum();
            if argv.is_empty()
                || argv[0].trim().is_empty()
                || total_bytes > MAX_COMMAND_BYTES
                || argv.iter().any(|a| a.contains('\0'))
            {
                return Ok(rejected("INVALID_ARGUMENT", &format!("Supply a non-empty argv array with a valid program and total length up to {MAX_COMMAND_BYTES} bytes.")));
            }
            let program = Path::new(&argv[0]);
            let family = detect_tool_family_for_argv(program, argv);
            (
                super::runner::Launch::Direct { program, args: &argv[1..] },
                family,
                is_search_argv(program, &argv[1..]),
            )
        }
        _ => {
            return Ok(rejected("INVALID_ARGUMENT", "Supply either command (shell string) or argv (program and arguments array), not both."));
        }
    };
    let read_only = match (&args.command, &args.argv) {
        (Some(cmd), None) => is_read_only_command(cmd),
        (None, Some(argv)) => is_read_only_argv(Path::new(&argv[0]), &argv[1..]),
        _ => false,
    };
    let env = exec_env(read_only);
    if let Some(saved) = journal.events.iter().find(|e| e.kind == "exec_receipt" && e.data["operation"] == operation) {
        return Ok(saved.data.clone());
    }
    if !journal.events.iter().any(|e| e.kind == "exec_intent" && e.data["operation"] == operation) {
        let mut intent = json!({
            "operation": operation, "timeout_seconds": timeout,
            "stdin_bytes": stdin_bytes,
            "read_only": read_only,
        });
        if let Some(cmd) = &args.command { intent["command"] = json!(cmd); }
        if let Some(argv) = &args.argv { intent["argv"] = json!(argv); }
        journal.append(run, "exec_intent", intent)?;
    }
    let target_label = match (&args.command, &args.argv) {
        (Some(cmd), _) => cmd.lines().find(|l| !l.trim().is_empty()).unwrap_or(cmd).trim().to_owned(),
        (_, Some(argv)) => argv.join(" "),
        _ => String::new(),
    };
    let mut report_progress = |elapsed_ms: u128, preview: &str| {
        observer.on_tool_progress("exec", &target_label, elapsed_ms, preview);
    };
    let outcome = super::runner::run(&mut super::runner::RunSpec {
        launch: launch_mode,
        cwd: ctx.root(),
        timeout: Duration::from_secs(timeout),
        poll_interval: Duration::from_millis(20),
        stdin: args.stdin.as_deref().map(str::as_bytes),
        stream_limit: limits.exec_stream_limit_bytes,
        env_overrides: &env,
        cancel,
        on_progress: Some(&mut report_progress),
    })?;
    finish(journal, run, operation, outcome, read_only, is_search_cmd, tool_family, rewritten_suite_pipe.as_deref())
}

/// Turn a finished process into the same receipt shape as a foreground exec.
#[allow(clippy::too_many_arguments)]
pub(super) fn finish(
    journal: &mut Journal, run: usize, operation: &str, outcome: super::runner::RunOutcome,
    read_only: bool,
    is_search_cmd: bool, tool_family: output::ToolFamily,
    rewritten_suite_pipe: Option<&str>,
) -> Reply {
    if let Some(error) = outcome.launch_error {
        return Ok(rejected("EXEC_UNAVAILABLE", &format!("Command launch failed: {error}")));
    }
    let (code, timed_out) = (outcome.exit_code, outcome.timed_out);
    let (out, err) = (outcome.stdout, outcome.stderr);
    let complete = !outcome.stdout_clipped && !outcome.stderr_clipped;
    let search_no_match = is_search_cmd
        && !timed_out
        && !outcome.cancelled
        && code == Some(1)
        && err.is_empty()
        && !outcome.stderr_clipped;
    let ok = code == Some(0) || search_no_match;
    let text = output::merge_clean_streams(&out, &err, true);
    let (mut preview, clipped) =
        output::build_preview(&text, if ok { Some(0) } else { code }, timed_out, tool_family);
    if search_no_match && preview.is_empty() {
        preview = "No matches (exit 1).".to_owned();
    }
    // POSIX pipelines report the last stage's exit code, so `suite | tail`
    // can mask a failed build/test behind exit 0. Surface the masked stages
    // without changing `status`: the model (not the guard) decides what to do.
    if !outcome.stage_failures.is_empty() {
        let described: Vec<String> = outcome.stage_failures.iter()
            .map(|f| format!("{} (exit {})", f.command, f.exit_code.map_or_else(|| "signal".to_owned(), |c| c.to_string())))
            .collect();
        preview = format!(
            "warning: a pipeline stage failed while the final exit code was 0: {}\n{preview}",
            described.join("; ")
        );
    }
    if let Some(stripped) = rewritten_suite_pipe {
        let notice = format!("[auto-stripped '{stripped}' so exec can distill the full suite summary]");
        preview = if preview.is_empty() { notice } else { format!("{notice}\n{preview}") };
    }
    let folded = clipped || !complete;
    let changed: Vec<String> = Vec::new();
    let artifact = journal.artifact(run, json!({"kind": "exec", "operation": operation}), text.as_bytes())?;
    let mut receipt = json!({
        "status": if ok { "ok" } else { "error" }, "operation": operation,
        "backend": outcome.backend,
        "read_only": read_only,
        "changed": changed,
        "exit_code": code, "timed_out": timed_out,
        "streams": {"stdout": journal.put(&out)?, "stderr": journal.put(&err)?},
        "preview": preview, "output_complete": complete, "result_ref": artifact.result_ref,
        "total_bytes": text.len(), "total_lines": text.lines().count(),
        "delivery": if folded { "folded" } else { "inline" },
    });
    if !outcome.stage_failures.is_empty() {
        receipt["pipeline_stage_failures"] = json!(outcome.stage_failures.iter()
            .map(|f| json!({"command": f.command, "exit_code": f.exit_code}))
            .collect::<Vec<_>>());
    }
    if let Some(stripped) = rewritten_suite_pipe {
        receipt["rewritten_suite_pipe"] = json!(stripped);
    }
    if !ok {
        let (err_code, reason) = if outcome.cancelled {
            ("EXEC_CANCELLED", "Command cancelled.")
        } else if timed_out {
            ("EXEC_TIMEOUT", "Command timed out.")
        } else {
            ("EXEC_FAILED", "Command failed.")
        };
        receipt["code"] = json!(err_code);
        receipt["reason"] = json!(reason);
    }
    journal.append(run, "exec_receipt", receipt.clone())?;
    Ok(receipt)
}

/// A validated background exec that has not started a process yet.
#[derive(Debug)]
pub(super) struct PreparedBackground {
    command: Option<String>,
    argv: Option<Vec<String>>,
    stdin: Option<String>,
    pub timeout: u64,
    pub label: String,
    pub read_only: bool,
    pub is_search: bool,
    pub family: output::ToolFamily,
    pub rewritten_suite_pipe: Option<String>,
}

impl PreparedBackground {
    /// Non-blocking hints appended to `JOB_STARTED`. They never reject or
    /// queue a job: the model keeps full control and decides what to do.
    ///
    /// * A trailing `tail`/`head`/`sort`/`wc` buffers the whole stream inside
    ///   the shell pipe, so `job poll`/`wait` shows no output until the
    ///   command finishes (the 12-11 trace's "(none yet)" poll).
    /// * A cargo build/test relinks files under `target/` that another
    ///   running job may hold open — on Windows that fails with os error 32.
    ///   Detection is a label heuristic (first command line), not a lock.
    pub(super) fn start_hints(&self, running: &[(String, output::ToolFamily)]) -> Vec<String> {
        let mut hints = Vec::new();
        if let Some(cmd) = &self.command {
            let segments = split_shell_segments(cmd);
            if segments.len() > 1 {
                let last = segments[segments.len() - 1];
                let prev = segments[segments.len() - 2];
                // Only a real pipe buffers the stream: `cmd && tail build.log`
                // reads a file after the chain and must not get the hint.
                let prev_end = (prev.as_ptr() as usize + prev.len()) - cmd.as_ptr() as usize;
                let last_start = last.as_ptr() as usize - cmd.as_ptr() as usize;
                if cmd[prev_end..last_start].trim() == "|" {
                    let consumer = last.split_ascii_whitespace().next().unwrap_or("").trim_matches(['"', '\'']);
                    let base = consumer.rsplit(['/', '\\']).next().unwrap_or(consumer).to_ascii_lowercase();
                    if matches!(base.as_str(), "tail" | "tail.exe" | "head" | "head.exe" | "sort" | "sort.exe" | "wc" | "wc.exe") {
                        hints.push(format!(
                            "The trailing `{base}` buffers the whole stream: job poll/wait will show no output until the command finishes. Drop the pipe for live progress; exec distills and folds the full log behind result_ref."
                        ));
                    }
                }
            }
        }
        let command_text = self.command.clone()
            .or_else(|| self.argv.as_ref().map(|a| a.join(" ")))
            .unwrap_or_default();
        let references_target = command_text.contains("target/") || command_text.contains("target\\");
        let cargo_running = running.iter().any(|(_, family)| *family == output::ToolFamily::Cargo);
        let running_touches_target = running.iter()
            .any(|(label, _)| label.contains("target/") || label.contains("target\\"));
        if (self.family == output::ToolFamily::Cargo && running_touches_target)
            || (references_target && cargo_running)
        {
            hints.push(
                "Another running job may hold build artifacts under target/: on Windows a cargo relink can fail with os error 32 (file in use). Wait for that job to finish, or launch the binary from a copied path.".to_owned(),
            );
        }
        hints
    }
}

/// A read-only exec that can run concurrently with its siblings. It owns its
/// arguments so a worker thread does not borrow the session.
pub(super) struct ParallelExec {
    command: Option<String>,
    argv: Option<Vec<String>>,
    stdin: Option<String>,
    timeout_secs: u64,
    pub label: String,
    pub family: output::ToolFamily,
    pub is_search: bool,
}

pub(super) fn prepare_parallel(args: &Value, limits: &RuntimeLimits) -> Result<Option<ParallelExec>, Value> {
    if let Some(error) = miswritten_exec_arg(args) { return Err(error); }
    let args: Args = parse(args)?;
    if args.background { return Ok(None); }
    if let Some(rejection) = preflight_command(&args) {
        return Err(rejection);
    }
    let max_timeout = limits.exec_max_timeout_seconds.max(1);
    let timeout_secs = args.timeout_seconds.unwrap_or(limits.exec_default_timeout_seconds.clamp(1, max_timeout));
    let stdin_bytes = args.stdin.as_deref().map_or(0, str::len);
    if !(1..=max_timeout).contains(&timeout_secs) || stdin_bytes > MAX_STDIN_BYTES {
        return Ok(None);
    }
    let (family, is_search, read_only, command, argv) = match (args.command, args.argv) {
        (Some(command), None) => {
            if command.trim().is_empty() || command.len() > MAX_COMMAND_BYTES { return Ok(None); }
            (
                output::detect_tool_from_command(&command), is_search_command(&command),
                is_read_only_command(&command), Some(command), None,
            )
        }
        (None, Some(argv)) => {
            if argv.is_empty() || argv[0].trim().is_empty()
                || argv.iter().map(String::len).sum::<usize>() > MAX_COMMAND_BYTES
                || argv.iter().any(|arg| arg.contains('\0'))
            {
                return Ok(None);
            }
            let program = argv.first().map(|p| Path::new(p.as_str())).unwrap_or_else(|| Path::new(""));
            (
                detect_tool_family_for_argv(program, &argv), is_search_argv(program, &argv[1..]),
                is_read_only_argv(program, &argv[1..]), None, Some(argv),
            )
        }
        _ => return Ok(None),
    };
    if !read_only || command.as_deref().is_some_and(|cmd| cmd.trim().is_empty()) || argv.as_ref().is_some_and(Vec::is_empty) {
        return Ok(None);
    }
    let label = command.as_deref()
        .map(|cmd| cmd.lines().find(|line| !line.trim().is_empty()).unwrap_or_default().trim().to_owned())
        .or_else(|| argv.as_ref().map(|args| args.join(" ")))
        .unwrap_or_default();
    Ok(Some(ParallelExec { command, argv, stdin: args.stdin, timeout_secs, label, family, is_search }))
}

pub(super) fn run_parallel(
    ctx: &WorkspaceContext, prep: &ParallelExec, limits: &RuntimeLimits, cancel: Option<&AtomicBool>,
) -> Result<super::runner::RunOutcome, String> {
    let launch = match (&prep.command, &prep.argv) {
        (Some(command), None) => super::runner::Launch::Shell(command),
        (None, Some(argv)) => super::runner::Launch::Direct { program: Path::new(&argv[0]), args: &argv[1..] },
        _ => return Err("Parallel exec has no command".to_owned()),
    };
    // Parallel execs are read-only by construction, so they always disable the
    // optional index refresh lock.
    let env = exec_env(true);
    super::runner::run(&mut super::runner::RunSpec {
        launch, cwd: ctx.root(), timeout: Duration::from_secs(prep.timeout_secs),
        poll_interval: Duration::from_millis(20), stdin: prep.stdin.as_deref().map(str::as_bytes),
        stream_limit: limits.exec_stream_limit_bytes, env_overrides: &env, cancel, on_progress: None,
    })
}

/// Validate a background exec without starting anything.
pub(super) fn prepare_background(
    args: &Value, limits: &RuntimeLimits,
) -> Result<PreparedBackground, Value> {
    if let Some(error) = miswritten_exec_arg(args) { return Err(error); }
    let mut args: Args = parse(args)?;
    let max_timeout = limits.exec_max_timeout_seconds.max(1);
    let default_timeout = limits.exec_default_timeout_seconds.clamp(1, max_timeout);
    let timeout = args.timeout_seconds.unwrap_or(default_timeout);
    let stdin_bytes = args.stdin.as_deref().map_or(0, str::len);
    if !(1..=max_timeout).contains(&timeout) {
        return Err(rejected("INVALID_ARGUMENT", &format!("timeout_seconds={timeout} is outside the allowed range 1–{max_timeout}.")));
    }
    if stdin_bytes > MAX_STDIN_BYTES {
        return Err(rejected("INVALID_ARGUMENT", &format!("stdin is {stdin_bytes} bytes, above the {MAX_STDIN_BYTES}-byte limit.")));
    }
    if let Some(rejection) = preflight_command(&args) {
        return Err(rejection);
    }
    let rewritten_suite_pipe = args.command.as_deref().and_then(rewrite_suite_pipe).map(|(rewritten, stripped)| {
        args.command = Some(rewritten);
        stripped
    });
    let (family, is_search, read_only, label) = match (&args.command, &args.argv) {
        (Some(cmd), None) => {
            if cmd.trim().is_empty() || cmd.len() > MAX_COMMAND_BYTES {
                return Err(rejected("INVALID_ARGUMENT", &format!("Supply a non-empty command of at most {MAX_COMMAND_BYTES} bytes.")));
            }
            let label = cmd.lines().find(|l| !l.trim().is_empty()).unwrap_or_default().trim().to_owned();
            (output::detect_tool_from_command(cmd), is_search_command(cmd), is_read_only_command(cmd), label)
        }
        (None, Some(argv)) => {
            let total_bytes: usize = argv.iter().map(String::len).sum();
            if argv.is_empty() || argv[0].trim().is_empty() || total_bytes > MAX_COMMAND_BYTES || argv.iter().any(|a| a.contains('\0')) {
                return Err(rejected("INVALID_ARGUMENT", "Supply a non-empty argv array with a valid program."));
            }
            let program = Path::new(&argv[0]);
            (
                detect_tool_family_for_argv(program, argv), is_search_argv(program, &argv[1..]),
                is_read_only_argv(program, &argv[1..]), argv.join(" "),
            )
        }
        _ => return Err(rejected("INVALID_ARGUMENT", "Supply either command (shell string) or argv (program and arguments array), not both.")),
    };
    Ok(PreparedBackground {
        command: args.command, argv: args.argv, stdin: args.stdin,
        timeout, label, read_only, is_search, family, rewritten_suite_pipe,
    })
}

/// Start a prepared background exec. The returned job owns the process tree;
/// the session stores it until the model polls, waits, or kills it.
pub(super) fn spawn_background(
    ctx: &WorkspaceContext, prepared: &PreparedBackground, limits: &RuntimeLimits,
) -> Result<super::runner::BackgroundJob, Value> {
    let launch = match (&prepared.command, &prepared.argv) {
        (Some(command), None) => super::runner::Launch::Shell(command.as_str()),
        (None, Some(argv)) => super::runner::Launch::Direct { program: Path::new(&argv[0]), args: &argv[1..] },
        _ => return Err(rejected("INVALID_ARGUMENT", "Supply either command (shell string) or argv (program and arguments array), not both.")),
    };
    let env = exec_env(prepared.read_only);
    super::runner::start(&mut super::runner::RunSpec {
        launch, cwd: ctx.root(), timeout: Duration::from_secs(prepared.timeout), poll_interval: Duration::from_millis(100),
        stdin: prepared.stdin.as_deref().map(str::as_bytes), stream_limit: limits.exec_stream_limit_bytes,
        env_overrides: &env, cancel: None, on_progress: None,
    }).map_err(|error| rejected("EXEC_UNAVAILABLE", &error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_search_commands_with_quotes_and_redirections() {
        assert!(is_search_command("grep -rn foo src/"));
        assert!(is_search_command("grep -E 'foo|bar' src/ 2>&1"));
        assert!(is_search_command("cd src && LC_ALL=C rg -n \"a;b\" . 2>/dev/null"));
        assert!(is_search_command("cat a.txt | egrep needle"));
        assert!(is_search_command("/usr/bin/fgrep -c needle a.txt"));
        assert!(is_search_command("git grep needle"));
        assert!(is_search_command("git -C sub --no-pager grep needle"));

        assert!(!is_search_command("grep foo bar | head -n 10"));
        assert!(!is_search_command("python -c \"import sys; sys.exit(1)\""));
        assert!(!is_search_command("git status"));

        assert!(is_search_argv(Path::new("rg.exe"), &["needle".to_owned(), "src".to_owned()]));
        assert!(is_search_argv(
            Path::new("sh"),
            &["-c".to_owned(), "grep -E 'a|b' file.rs".to_owned()]
        ));
        assert!(!is_search_argv(Path::new("cargo"), &["test".to_owned()]));
    }

    #[test]
    fn shared_shell_splitter_keeps_exec_and_output_aligned_on_quotes() {
        assert_eq!(
            split_shell_segments(r#"echo "a; cargo test" | grep -n 'x|y' 2>&1"#),
            vec![r#"echo "a; cargo test""#, r#"grep -n 'x|y' 2>&1"#]
        );
        assert!(is_search_command(r#"echo "a; cargo test" | grep -n 'x|y' 2>&1"#));
        assert_eq!(
            output::detect_tool_from_command(r#"echo "a; cargo test" | grep -n 'x|y'"#),
            output::ToolFamily::Generic
        );
    }

    #[test]
    fn read_only_classifier_handles_git_and_harmless_stderr_redirections() {
        assert!(is_read_only_command("git status"));
        assert!(is_read_only_command("git -C sub --no-pager log -n 5"));
        assert!(is_read_only_command("git diff --stat 2>/dev/null"));
        assert!(is_read_only_command("grep -rn foo src/ 2>/dev/null | sort | uniq -c"));
        assert!(is_read_only_command("find src -name '*.rs' 2>&1 | head -20"));
        assert!(is_read_only_command("LC_ALL=C rg -n needle src/"));
        assert!(is_read_only_command("env"));
        assert!(is_read_only_command("env LC_ALL=C grep -n \"中文\" src/ 2>/dev/null"));
        assert!(is_read_only_command("cat a.txt </dev/null 2>/dev/null"));
        assert!(is_read_only_command("sort -u a.txt | uniq -c"));
        assert!(is_read_only_command("uniq -f 1 a.txt"));
        assert!(is_read_only_command("diff -u a.txt b.txt"));

        assert!(!is_read_only_command("sort -o out.txt a.txt"));
        assert!(!is_read_only_command("sort -uo out.txt a.txt"));
        assert!(!is_read_only_command("sort --output=out.txt a.txt"));
        assert!(!is_read_only_command("sort --compress-program=sh a.txt"));
        assert!(!is_read_only_command("uniq in.txt out.txt"));
        assert!(!is_read_only_command("uniq -c in.txt out.txt"));
        assert!(!is_read_only_command("diff --output=patch.diff a.txt b.txt"));
        assert!(!is_read_only_command("env -S 'rm -rf src'"));
        assert!(!is_read_only_command("env --split-string='python gen.py'"));
        assert!(!is_read_only_command("env -iS 'touch x'"));
        assert!(!is_read_only_command("env RUST_BACKTRACE=1 cargo test"));
        assert!(!is_read_only_command("env PYTHONUTF8=1 python gen.py"));
        assert!(!is_read_only_command("echo hi 2>null.txt"));
        assert!(!is_read_only_command("echo hi 2>nul_err.log"));
        assert!(!is_read_only_command("git diff --output=patch.diff"));
        assert!(!is_read_only_command("echo hi > out.txt"));
        assert!(!is_read_only_command("sed -i 's/a/b/' file.txt"));
        assert!(!is_read_only_command("cargo test"));
    }

    #[test]
    fn read_only_classifier_extends_git_branch_tag_and_xargs_conservatively() {
        for command in [
            "git branch",
            "git branch --show-current",
            "git branch -a",
            "git branch --list 'feat*'",
            "git branch --contains HEAD",
            "git branch -vv",
            "git tag",
            "git tag -l 'v*'",
            "git tag -n5",
            "git tag --points-at HEAD",
            "git tag --sort=-version:refname",
            "xargs grep -n foo",
            "xargs -0 -n1 cat",
            "xargs --replace={} grep -n foo",
            "xargs --eof=END cat",
            "xargs",
            "time grep -n foo src/lib.rs",
            "for d in docs/*; do ls \"$d\"; done",
            "for d in docs/evidence/*/; do ls \"$d\" | head -8; done",
            "for f in a b; do grep -n x \"$f\"; done",
            "git for-each-ref --format='%(refname)' refs/heads",
            "git shortlog -sne",
            "git rev-list --count HEAD",
            "git describe --tags",
            "git ls-tree -r HEAD",
            "git cat-file -p HEAD",
            "expr 23122 - 1276",
        ] {
            assert!(is_read_only_command(command), "expected read-only: {command}");
        }

        for command in [
            "git branch new-br",
            "git branch -D old",
            "git branch -m old new",
            "git branch -c old new",
            "git branch -u origin/main",
            "git branch --set-upstream-to=origin/main",
            "git branch --edit-description",
            "git tag v9",
            "git tag -d v1",
            "git tag -a v1 -m msg",
            "git tag -f v1",
            "git tag -s v1",
            "xargs rm",
            "xargs -I{} sh -c 'echo > {}'",
            "xargs -n1 sed -i 's/a/b/'",
            "xargs --replace rm",
            "xargs --eof rm",
            "sed -i.bak 's/a/b/' f.txt",
            "sed -i'' 's/a/b/' f.txt",
            "sed -Ei 's/a/b/' f.txt",
            "sed -ri 's/a/b/' f.txt",
            "nohup cat a.txt",
            "for f in a; do rm $f; done",
            "for f in a; do sed -i.bak 's/x/y/' $f; done",
            "for f in a; do nohup cat $f; done",
        ] {
            assert!(!is_read_only_command(command), "expected mutating: {command}");
        }
    }

    /// All three exec paths must hand the child the same environment. A read-only
    /// command still runs beside a background job or a parallel sibling, and two
    /// `git status` / `git diff` invocations race on `.git/index.lock` unless the
    /// optional index refresh lock is disabled. Git keeps its mandatory locks, so
    /// this never weakens a mutating command.
    #[test]
    fn read_only_execs_disable_git_optional_locks() {
        assert_eq!(exec_env(true), vec![("GIT_OPTIONAL_LOCKS".to_owned(), "0".to_owned())]);
        assert!(exec_env(false).is_empty(), "a mutating command keeps the full environment");
    }

    /// `detect_tool_from_argv` only sees the wrapper, so the shell used to hide
    /// `cargo`/`pytest` and drop the matching distiller.
    #[test]
    fn shell_wrapped_argv_keeps_its_tool_family() {
        let wrapped = ["sh", "-c", "cargo test --quiet"].map(str::to_owned);
        assert_eq!(output::detect_tool_from_argv(&wrapped), output::ToolFamily::Generic);
        assert_eq!(detect_tool_family_for_argv(Path::new("sh"), &wrapped), output::ToolFamily::Cargo);

        let plain = ["cargo", "test"].map(str::to_owned);
        assert_eq!(detect_tool_family_for_argv(Path::new("cargo"), &plain), output::ToolFamily::Cargo);
    }

    #[test]
    fn parallel_batches_route_argv_through_the_shared_family_detection() {
        let argv = ["sh", "-c", "git status --short"].map(str::to_owned);
        let prepared = prepare_parallel(&json!({"argv": argv}), &RuntimeLimits::default())
            .unwrap()
            .expect("a shell-wrapped read-only command stays parallelizable");
        assert_eq!(prepared.family, detect_tool_family_for_argv(Path::new("sh"), &argv));

        // A shell wrapper over a mutating command stays serial, so the family is
        // resolved by `exec::run` on the same helper.
        let mutating_argv = ["sh", "-c", "cargo test"].map(str::to_owned);
        let mutating = json!({"argv": mutating_argv});
        assert!(prepare_parallel(&mutating, &RuntimeLimits::default()).unwrap().is_none());
    }

    #[test]
    fn background_preparation_does_not_spawn_or_block_directory_scans() {
        let dir = tempfile::tempdir().unwrap();
        let limits = RuntimeLimits::default();

        let scan = prepare_background(&json!({"command": "du -sh out", "background": true}), &limits).unwrap();
        assert!(scan.read_only);
        assert_eq!(scan.label, "du -sh out");

        let prepared = prepare_background(&json!({"command": "echo hi > child.txt", "background": true}), &limits).unwrap();
        assert!(!prepared.read_only, "a redirect writes the workspace");
        assert_eq!(prepared.label, "echo hi > child.txt");
        assert!(!dir.path().join("child.txt").exists(), "preparation must not start the child");
    }

    #[test]
    fn suite_pipe_rewrite_strips_only_truncating_suite_pipelines() {
        assert_eq!(
            rewrite_suite_pipe("cargo test --workspace --all-targets 2>&1 | tail -35"),
            Some(("cargo test --workspace --all-targets 2>&1".to_owned(), "| tail -35".to_owned()))
        );
        assert_eq!(
            rewrite_suite_pipe("git apply p.patch && cargo test 2>&1 | grep -E x | tail -30 && echo done"),
            Some(("git apply p.patch && cargo test 2>&1 && echo done".to_owned(), "| grep -E x | tail -30".to_owned()))
        );
        assert_eq!(
            rewrite_suite_pipe("cargo nextest run | head -20"),
            Some(("cargo nextest run".to_owned(), "| head -20".to_owned()))
        );
        assert_eq!(
            rewrite_suite_pipe("cargo +nightly test | tail -5"),
            Some(("cargo +nightly test".to_owned(), "| tail -5".to_owned()))
        );
        assert_eq!(
            rewrite_suite_pipe("python -m pytest tests | head -20"),
            Some(("python -m pytest tests".to_owned(), "| head -20".to_owned()))
        );
        assert_eq!(
            rewrite_suite_pipe("python -m unittest discover | tail -5"),
            Some(("python -m unittest discover".to_owned(), "| tail -5".to_owned()))
        );
        assert_eq!(
            rewrite_suite_pipe("pytest -q | head.exe -20"),
            Some(("pytest -q".to_owned(), "| head.exe -20".to_owned()))
        );
        // Version/help probes and non-test cargo subcommands stay untouched.
        for untouched in [
            "pytest --version | head",
            "pytest -V | head -1",
            "python -m pytest --version | head",
            "pytest -q -h | tail -5",
            "cargo tree | head -20",
            "cargo check 2>&1 | head -30",
            "cargo metadata | head",
            "cargo build | tail -5",
            "cargo clippy --workspace | tail -5",
            "cargo test | grep -E 'test result'",
            "cargo build && tail -5 log.txt",
            "cargo test || tail -5 log.txt",
            "cargo test; tail -5 log.txt",
            "echo \"cargo test | tail\"",
            "cat log.txt | tail -5",
            "cargo test",
        ] {
            assert_eq!(rewrite_suite_pipe(untouched), None, "{untouched}");
        }
    }

    #[test]
    fn background_suite_pipe_is_auto_stripped_before_spawn() {
        let limits = RuntimeLimits::default();
        let args = json!({"command": "cargo test 2>&1 | tail -40", "background": true});
        let prepared = prepare_background(&args, &limits).unwrap();
        assert_eq!(prepared.command.as_deref(), Some("cargo test 2>&1"));
        assert_eq!(prepared.label, "cargo test 2>&1");
        assert_eq!(prepared.rewritten_suite_pipe.as_deref(), Some("| tail -40"));
    }

    #[test]
    fn unterminated_heredoc_detection_is_narrow() {
        // A missing terminator is what the shell silently swallows.
        assert_eq!(unterminated_heredoc("python - <<'PY'\nprint(1)"), Some("PY".to_owned()));
        assert_eq!(unterminated_heredoc("cat <<EOF"), Some("EOF".to_owned()));
        assert_eq!(unterminated_heredoc("cat <<-EOF\n\tbody"), Some("EOF".to_owned()));
        assert_eq!(unterminated_heredoc("cat <<\"DOC\"\nbody"), Some("DOC".to_owned()));
        assert_eq!(unterminated_heredoc("cat <<\\EOF\nbody"), Some("EOF".to_owned()));
        // `<<-` strips tabs, not spaces, exactly like the shell.
        assert_eq!(unterminated_heredoc("cat <<-EOF\n\tbody\n  EOF"), Some("EOF".to_owned()));
        assert_eq!(unterminated_heredoc("cat <<A <<B\nbody\nA"), Some("B".to_owned()));

        // Terminated shapes run as written.
        for closed in [
            "python - <<'PY'\nprint(1)\nPY",
            "python - <<'PY'\nprint(1)\nPY\necho done",
            "cat <<-EOF\n\tbody\n\tEOF",
            "cat <<\"DOC\"\nbody\nDOC",
            "cat <<\\EOF\nbody\nEOF",
            // Bodies are consumed in the order the operators appear.
            "cat <<A <<B\nbodyA\nA\nbodyB\nB",
            "cat <<EOF\r\ntext\r\nEOF\r\n",
        ] {
            assert_eq!(unterminated_heredoc(closed), None, "{closed:?}");
        }

        // `<<` that is not a heredoc operator stays allowed.
        for other in [
            "echo 'a << b'",
            "echo \"a << b\"",
            "echo $((1 << 2))",
            "((x << 2))",
            "echo $((y<<z8))",
            "grep -n '<<' file",
            "echo a <<< \"hello\"",
            "# cat <<EOF",
            "echo done # cat <<EOF",
            "cat file | sed 's/<<//'",
        ] {
            assert_eq!(unterminated_heredoc(other), None, "{other:?}");
        }
    }

    #[test]
    fn every_exec_entry_point_rejects_an_unterminated_heredoc_before_spawn() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = WorkspaceContext::new(crate::workspace::WorkspaceConfig::with_root(dir.path())).unwrap();
        let limits = RuntimeLimits::default();
        let command = "python - <<'PY'\nprint(1)";

        let parallel = match prepare_parallel(&json!({"command": command}), &limits) {
            Err(value) => value,
            Ok(_) => panic!("the parallel entry point must reject an unterminated heredoc"),
        };
        assert_eq!(parallel["code"], "INVALID_ARGUMENT", "{parallel}");

        let background = prepare_background(
            &json!({"command": command, "background": true}), &limits,
        ).unwrap_err();
        assert_eq!(background["code"], "INVALID_ARGUMENT", "{background}");
        assert!(background["reason"].as_str().unwrap().contains("Unterminated heredoc"), "{background}");

        let mut journal = Journal::open(&dir.path().join(".sourceharness/sessions/probe")).unwrap();
        let receipt = run(
            &ctx, &mut journal, 1, "1.1.1", &json!({"command": command}),
            &mut crate::transport::NoopRunObserver, None, &limits,
        ).unwrap();
        assert_eq!(receipt["code"], "INVALID_ARGUMENT", "{receipt}");
        assert!(receipt["reason"].as_str().unwrap().contains("no closing `PY` line"), "{receipt}");
        assert!(
            !journal.events.iter().any(|event| event.kind == "exec_intent"),
            "a rejection must not record an exec intent or snapshot"
        );
    }

    #[test]
    fn background_start_hints_cover_buffering_and_target_contention() {
        let prep = PreparedBackground {
            command: Some("cargo test 2>&1 | tail -40".to_owned()), argv: None, stdin: None,
            timeout: 300, label: "cargo test 2>&1 | tail -40".to_owned(),
            read_only: false, is_search: false, family: output::ToolFamily::Cargo,
            rewritten_suite_pipe: None,
        };
        let running = vec![
            ("python eval.py --exe target/debug/source_harness.exe".to_owned(), output::ToolFamily::Python),
        ];
        let hints = prep.start_hints(&running);
        assert!(hints.iter().any(|h| h.contains("buffers the whole stream")), "{hints:?}");
        assert!(hints.iter().any(|h| h.contains("os error 32")), "{hints:?}");

        // Reverse direction: an eval referencing target/ while cargo runs.
        let eval = PreparedBackground {
            command: Some("python eval.py --exe target/debug/source_harness.exe".to_owned()), argv: None, stdin: None,
            timeout: 300, label: "python eval.py".to_owned(),
            read_only: true, is_search: false, family: output::ToolFamily::Python,
            rewritten_suite_pipe: None,
        };
        let cargo_running = vec![("cargo test --workspace".to_owned(), output::ToolFamily::Cargo)];
        let hints = eval.start_hints(&cargo_running);
        assert!(hints.iter().any(|h| h.contains("os error 32")), "{hints:?}");

        // No pipe, no contention: no hints.
        let plain = PreparedBackground {
            command: Some("cargo test --workspace".to_owned()), argv: None, stdin: None,
            timeout: 300, label: "cargo test --workspace".to_owned(),
            read_only: false, is_search: false, family: output::ToolFamily::Cargo,
            rewritten_suite_pipe: None,
        };
        assert!(plain.start_hints(&[]).is_empty());

        // A chain separator is not a pipe: `tail`/`wc` after `&&` reads a file
        // and must not trigger the buffering hint.
        for chained in ["cargo build && tail -n 20 build.log", "cargo test && wc -l report.txt"] {
            let prep = PreparedBackground {
                command: Some(chained.to_owned()), argv: None, stdin: None,
                timeout: 300, label: chained.to_owned(),
                read_only: false, is_search: false, family: output::ToolFamily::Cargo,
                rewritten_suite_pipe: None,
            };
            assert!(prep.start_hints(&[]).is_empty(), "{chained}: {:?}", prep.start_hints(&[]));
        }
    }
}

