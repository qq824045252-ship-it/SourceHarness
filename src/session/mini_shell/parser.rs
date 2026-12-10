use super::super::runner::{NON_INTERACTIVE_ENV, SCRUB_ENV_KEYS};
use super::Fallback;
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Segment {
    Lit(String),
    Var(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Word {
    segments: Vec<Segment>,
    pub(super) was_quoted: bool,
    leading_quoted: bool,
}

impl Word {
    pub(super) fn expand(&self, env: &BTreeMap<String, String>) -> String {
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

    pub(super) fn has_unquoted_glob(&self) -> bool {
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
pub(super) enum Cond {
    Always,
    And,
    Or,
}

#[derive(Debug, Clone)]
pub(super) enum Redir {
    Stdin(Word),
    StdoutTrunc(Word),
    StdoutAppend(Word),
    StderrTrunc(Word),
    StderrAppend(Word),
    StderrToStdout,
}

#[derive(Debug, Clone)]
pub(super) struct SimpleCmd {
    pub(super) env: Vec<(String, Word)>,
    pub(super) argv: Vec<Word>,
    pub(super) redirs: Vec<Redir>,
}

type Pipeline = Vec<SimpleCmd>;
pub(super) type Script = Vec<(Cond, Pipeline)>;

pub(super) fn lookup_env<'a>(env: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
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

pub(super) fn set_env(env: &mut BTreeMap<String, String>, key: String, val: String) {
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

pub(super) fn remove_env(env: &mut BTreeMap<String, String>, key: &str) {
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

pub(super) fn parse_script(input: &str) -> Result<Script, Fallback> {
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

pub(super) fn normalize_msys_drive_path(path: &str) -> Option<String> {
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

pub(super) fn normalize_tmp_path(path: &str, temp_dir: &Path) -> Option<String> {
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

pub(super) fn normalize_path_str(path: &str) -> String {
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

pub(super) fn expand_glob(cwd: &Path, pattern: &str) -> Vec<String> {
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

pub(super) fn expand_argv(words: &[Word], cwd: &Path, env: &BTreeMap<String, String>) -> Vec<String> {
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

pub(super) fn open_redir_file(
    cwd: &Path,
    path: &str,
    read: bool,
    append: bool,
) -> io::Result<Option<File>> {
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

pub(super) fn build_base_env(overrides: &[(String, String)]) -> BTreeMap<String, String> {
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
