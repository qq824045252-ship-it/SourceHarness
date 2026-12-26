//! Process execution shared by `exec` and `validate`.
//!
//! Every child is owned by a [`ChildGuard`] that terminates the whole process
//! tree when it drops: a job object with `KILL_ON_JOB_CLOSE` on Windows, and a
//! dedicated process group on Unix. A shell that exits successfully therefore
//! cannot leave a background grandchild behind.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub(super) const SCRUB_ENV_KEYS: &[&str] = &["OPENAI_API_KEY", "ANTHROPIC_API_KEY"];
pub(super) const NON_INTERACTIVE_ENV: &[(&str, &str)] = &[
    ("GIT_TERMINAL_PROMPT", "0"),
    ("CI", "true"),
    ("NO_COLOR", "1"),
    ("PYTHONUTF8", "1"),
    ("PYTHONIOENCODING", "utf-8"),
    // A redirected stdin can still look interactive to Python 3.14 on Windows
    // (see `empty_stdin`); the basic REPL never waits for a terminator.
    ("PYTHON_BASIC_REPL", "1"),
    ("MSYS_NO_PATHCONV", "1"),
    ("MSYS2_ARG_CONV_EXCL", "*"),
    // ChildGuard kills the process tree on exit (KILL_ON_JOB_CLOSE / process group),
    // which terminates officecli's background resident before flush (resident_died_dirty).
    ("OFFICECLI_NO_AUTO_RESIDENT", "1"),
    // Signal non-interactive AI agent execution to CLIs that support agent-friendly output (e.g. DuckDB 2.0).
    ("AI_AGENT", "1"),
];

/// An empty stdin that a child can read to EOF and that is not a terminal.
///
/// `Stdio::null()` opens the Windows `NUL` device, whose file type is
/// `FILE_TYPE_CHAR`: `isatty(0)` then reports true, so Python 3.14 starts its
/// new `_pyrepl` REPL and waits for input until the exec timeout (the 300 s
/// empty-heredoc burns). A zero-length disk file reads as EOF and is not a
/// tty; Unix `/dev/null` already is that.
pub(super) fn empty_stdin() -> io::Result<Stdio> {
    #[cfg(windows)]
    {
        Ok(Stdio::from(tempfile::tempfile()?))
    }
    #[cfg(not(windows))]
    {
        Ok(Stdio::null())
    }
}

#[derive(Clone, Copy)]
pub(super) enum Launch<'a> {
    Shell(&'a str),
    Direct { program: &'a Path, args: &'a [String] },
}

/// Unwraps standard POSIX shell wrappers (`bash`/`sh` with `-c`/`-lc`/`-cl`)
/// into their inner script so `runner::run` routes every shell invocation
/// through one dispatch boundary (`mini_shell` -> Git Bash -> `cmd` on Windows,
/// `bash`/`/bin/sh` on Unix) instead of letting `Launch::Direct` bypass `mini_shell`
/// or fall into Windows' WSL2 `System32\bash.exe` shim.
pub(super) fn unwrap_posix_shell_launch<'a>(program: &Path, args: &'a [String]) -> Option<&'a str> {
    if args.len() != 2 {
        return None;
    }
    let raw = program.to_str()?;
    let norm = raw.replace('\\', "/");
    let is_posix_shell = matches!(
        norm.to_ascii_lowercase().as_str(),
        "bash" | "sh" | "bash.exe" | "sh.exe" | "/bin/bash" | "/bin/sh" | "/usr/bin/bash" | "/usr/bin/sh"
    );
    if !is_posix_shell {
        return None;
    }
    let flags = args[0].as_bytes();
    if flags.len() < 2 || flags[0] != b'-' {
        return None;
    }
    let body = &flags[1..];
    if body.contains(&b'c') && body.iter().all(|b| matches!(b, b'c' | b'l')) {
        Some(args[1].as_str())
    } else {
        None
    }
}

pub(super) type ProgressCallback<'a> = &'a mut dyn FnMut(u128, &str);

pub(super) const PROGRESS_INTERVAL: Duration = Duration::from_millis(1500);

pub(super) struct RunSpec<'a> {
    pub launch: Launch<'a>,
    pub cwd: &'a Path,
    pub timeout: Duration,
    pub poll_interval: Duration,
    pub stdin: Option<&'a [u8]>,
    pub stream_limit: u64,
    pub env_overrides: &'a [(String, String)],
    pub cancel: Option<&'a AtomicBool>,
    pub on_progress: Option<ProgressCallback<'a>>,
}

pub(super) struct RunOutcome {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub launch_error: Option<String>,
    pub stdout: Vec<u8>,
    pub stdout_clipped: bool,
    pub stderr: Vec<u8>,
    pub stderr_clipped: bool,
    pub elapsed_ms: u128,
    pub backend: &'static str,
    /// Non-last pipeline stages that failed while the final exit code was 0.
    /// Only the synchronous `mini_shell` backend can observe per-stage exits;
    /// background jobs and the Git Bash / cmd / sh fallbacks leave this empty.
    pub stage_failures: Vec<StageFailure>,
}

/// A pipeline stage whose failure was masked by a later stage exiting 0
/// (POSIX pipelines report the last stage's exit code). Informational only:
/// it never changes the receipt's `status` or the loop guard's verdict.
#[derive(Debug, Clone)]
pub(super) struct StageFailure {
    pub command: String,
    pub exit_code: Option<i32>,
}

pub(super) enum WaitOutcome {
    Finished {
        code: Option<i32>,
        /// Per-stage exit codes, read by the `mini_shell` pipeline backend that
        /// only runs on Windows. Unix still records the vector (the shared
        /// waiter fills it) but has no reader, so `-D warnings` must not treat
        /// it as dead code there.
        #[cfg_attr(not(windows), allow(dead_code))]
        stage_codes: Vec<Option<i32>>,
    },
    TimedOut,
    Cancelled,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn wait_with_progress(
    guard: &mut ChildGuard,
    started: Instant,
    deadline: Instant,
    poll_interval: Duration,
    cancel: Option<&AtomicBool>,
    on_progress: &mut Option<ProgressCallback<'_>>,
    last_progress: &mut Instant,
    stdout_path: &Path,
    stderr_path: &Path,
    last_lens: &mut (u64, u64),
) -> Result<WaitOutcome, String> {
    wait_all_with_progress(
        std::slice::from_mut(guard),
        started,
        deadline,
        poll_interval,
        cancel,
        on_progress,
        last_progress,
        stdout_path,
        stderr_path,
        last_lens,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn wait_all_with_progress(
    guards: &mut [ChildGuard],
    started: Instant,
    deadline: Instant,
    poll_interval: Duration,
    cancel: Option<&AtomicBool>,
    on_progress: &mut Option<ProgressCallback<'_>>,
    last_progress: &mut Instant,
    stdout_path: &Path,
    stderr_path: &Path,
    last_lens: &mut (u64, u64),
) -> Result<WaitOutcome, String> {
    if guards.is_empty() {
        return Ok(WaitOutcome::Finished { code: Some(0), stage_codes: Vec::new() });
    }
    let mut exit_codes: Vec<Option<Option<i32>>> = vec![None; guards.len()];
    loop {
        let mut all_done = true;
        for (idx, guard) in guards.iter_mut().enumerate() {
            if exit_codes[idx].is_some() {
                continue;
            }
            match guard.try_wait() {
                Ok(Some(code)) => exit_codes[idx] = Some(code),
                Ok(None) => all_done = false,
                Err(err) => return Err(err.to_string()),
            }
        }
        if all_done {
            let stage_codes: Vec<Option<i32>> =
                exit_codes.iter().map(|c| c.flatten()).collect();
            return Ok(WaitOutcome::Finished {
                code: stage_codes.last().copied().flatten(),
                stage_codes,
            });
        }
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Ok(WaitOutcome::Cancelled);
        }
        if Instant::now() >= deadline {
            return Ok(WaitOutcome::TimedOut);
        }
        if on_progress.is_some() && last_progress.elapsed() >= PROGRESS_INTERVAL {
            *last_progress = Instant::now();
            let preview = read_latest_line(stdout_path, stderr_path, last_lens);
            if let Some(cb) = on_progress.as_deref_mut() {
                cb(started.elapsed().as_millis(), &preview);
            }
        }
        std::thread::sleep(poll_interval);
    }
}

fn read_latest_line(stdout_path: &Path, stderr_path: &Path, last_lens: &mut (u64, u64)) -> String {
    let out_len = std::fs::metadata(stdout_path).map(|m| m.len()).unwrap_or(0);
    let err_len = std::fs::metadata(stderr_path).map(|m| m.len()).unwrap_or(0);
    let (primary, secondary) = if err_len > last_lens.1 {
        (stderr_path, stdout_path)
    } else if out_len > last_lens.0 {
        (stdout_path, stderr_path)
    } else if err_len > 0 {
        (stderr_path, stdout_path)
    } else {
        (stdout_path, stderr_path)
    };
    *last_lens = (out_len, err_len);
    let first = read_tail_line(primary);
    if !first.is_empty() {
        first
    } else {
        read_tail_line(secondary)
    }
}

fn read_tail_line(path: &Path) -> String {
    let Ok(mut file) = File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len == 0 {
        return String::new();
    }
    let start = len.saturating_sub(4096);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut buf = Vec::with_capacity((len - start) as usize);
    if file.take(4096).read_to_end(&mut buf).is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&buf);
    for raw in text.split(['\n', '\r']).rev() {
        let cleaned = strip_ansi_csi(raw);
        let trimmed = cleaned.trim();
        if !trimmed.is_empty() {
            return crate::budget::truncate_utf8_bytes(trimmed, 160).0.to_owned();
        }
    }
    String::new()
}

fn strip_ansi_csi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

pub(super) fn run(spec: &mut RunSpec<'_>) -> Result<RunOutcome, String> {
    let launch = match spec.launch {
        Launch::Direct { program, args } => match unwrap_posix_shell_launch(program, args) {
            Some(script) => Launch::Shell(script),
            None => spec.launch,
        },
        other => other,
    };

    #[cfg(windows)]
    let git_bash = matches!(launch, Launch::Shell(_)).then(find_git_bash).flatten();
    #[cfg(windows)]
    let mut force_cmd_fallback = false;
    #[cfg(windows)]
    if let Launch::Shell(command) = launch {
        match super::mini_shell::try_run(spec, command)? {
            super::mini_shell::ExecAttempt::Ran(outcome) => return Ok(outcome),
            super::mini_shell::ExecAttempt::Fallback(super::mini_shell::Fallback::Cmd) => {
                force_cmd_fallback = true;
            }
            super::mini_shell::ExecAttempt::Fallback(super::mini_shell::Fallback::Posix) => {}
        }
    }

    let started = Instant::now();
    let mut stdout_tmp = tempfile::NamedTempFile::new().map_err(|e| e.to_string())?;
    let mut stderr_tmp = tempfile::NamedTempFile::new().map_err(|e| e.to_string())?;

    let stdin_cfg = match spec.stdin {
        Some(input) => {
            let mut input_file = tempfile::tempfile().map_err(|e| e.to_string())?;
            input_file.write_all(input).map_err(|e| e.to_string())?;
            input_file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
            Stdio::from(input_file)
        }
        None => empty_stdin().map_err(|e| e.to_string())?,
    };

    let (mut cmd, backend) = match launch {
        Launch::Shell(command) => {
            #[cfg(windows)]
            {
                match (!force_cmd_fallback).then_some(git_bash.as_deref()).flatten() {
                    Some(bash) => (git_bash_command(bash, command), "git_bash"),
                    None => (shell_command(command), "cmd"),
                }
            }
            #[cfg(not(windows))]
            {
                unix_shell_command(command)
            }
        }
        Launch::Direct { program, args } => {
            let resolved = resolve_direct_program(program, spec.cwd);
            let mut cmd = Command::new(resolved);
            cmd.args(args);
            (cmd, "direct")
        }
    };
    cmd.current_dir(spec.cwd)
        .stdin(stdin_cfg)
        .stdout(stdout_tmp.as_file().try_clone().map_err(|e| e.to_string())?)
        .stderr(stderr_tmp.as_file().try_clone().map_err(|e| e.to_string())?);
    for key in SCRUB_ENV_KEYS {
        cmd.env_remove(key);
    }
    for (key, value) in NON_INTERACTIVE_ENV {
        cmd.env(key, value);
    }
    for (key, value) in spec.env_overrides {
        cmd.env(key, value);
    }

    let (exit_code, timed_out, cancelled, launch_error) = match ChildGuard::spawn(cmd) {
        Ok(mut guard) => {
            let deadline = Instant::now() + spec.timeout;
            let mut last_progress = started;
            let mut last_lens = (0u64, 0u64);
            let outcome = match wait_with_progress(
                &mut guard,
                started,
                deadline,
                spec.poll_interval,
                spec.cancel,
                &mut spec.on_progress,
                &mut last_progress,
                stdout_tmp.path(),
                stderr_tmp.path(),
                &mut last_lens,
            )? {
                WaitOutcome::Finished { code, .. } => (code, false, false, None),
                WaitOutcome::TimedOut => (None, true, false, None),
                WaitOutcome::Cancelled => (None, false, true, None),
            };
            // Kill and reap the whole tree before reading the streams, so no
            // surviving grandchild can write into them while we copy.
            drop(guard);
            outcome
        }
        Err(err) => (None, false, false, Some(err.to_string())),
    };

    let (stdout, stdout_clipped) = read_stream(stdout_tmp.as_file_mut(), spec.stream_limit).map_err(|e| e.to_string())?;
    let (stderr, stderr_clipped) = read_stream(stderr_tmp.as_file_mut(), spec.stream_limit).map_err(|e| e.to_string())?;
    Ok(RunOutcome {
        exit_code,
        timed_out,
        cancelled,
        launch_error,
        stdout,
        stdout_clipped,
        stderr,
        stderr_clipped,
        elapsed_ms: started.elapsed().as_millis(),
        backend,
        stage_failures: Vec::new(),
    })
}

/// A long-running command whose process tree stays owned by the session until
/// the model polls it, waits on it, or kills it. Unlike [`run`], this bypasses
/// `mini_shell` (which is synchronous) and always uses the shell backend, so the
/// child outlives the tool call while `ChildGuard` still guarantees no orphan.
pub(super) struct BackgroundJob {
    guard: ChildGuard,
    stdout_tmp: tempfile::NamedTempFile,
    stderr_tmp: tempfile::NamedTempFile,
    started: Instant,
    backend: &'static str,
    stream_limit: u64,
    last_lens: (u64, u64),
}

impl BackgroundJob {
    pub(super) fn elapsed_ms(&self) -> u128 { self.started.elapsed().as_millis() }

    pub(super) fn preview(&mut self) -> String {
        read_latest_line(self.stdout_tmp.path(), self.stderr_tmp.path(), &mut self.last_lens)
    }

    /// `Ok(None)` means still running; `Ok(Some(outcome))` is terminal.
    pub(super) fn poll(&mut self) -> Result<Option<RunOutcome>, String> {
        match self.guard.try_wait().map_err(|e| e.to_string())? {
            None => Ok(None),
            Some(code) => {
                // Kill and reap the whole tree before reading the streams, so no
                // surviving grandchild can keep writing while we copy.
                self.guard.terminate();
                Ok(Some(self.collect(code, false, false)?))
            }
        }
    }

    pub(super) fn kill_and_collect(&mut self) -> Result<RunOutcome, String> {
        self.guard.terminate();
        self.collect(None, false, true)
    }

    pub(super) fn timeout_and_collect(&mut self) -> Result<RunOutcome, String> {
        self.guard.terminate();
        self.collect(None, true, false)
    }

    fn collect(&mut self, exit_code: Option<i32>, timed_out: bool, cancelled: bool) -> Result<RunOutcome, String> {
        let (stdout, stdout_clipped) = read_stream(self.stdout_tmp.as_file_mut(), self.stream_limit).map_err(|e| e.to_string())?;
        let (stderr, stderr_clipped) = read_stream(self.stderr_tmp.as_file_mut(), self.stream_limit).map_err(|e| e.to_string())?;
        Ok(RunOutcome {
            exit_code,
            timed_out,
            cancelled,
            launch_error: None,
            stdout,
            stdout_clipped,
            stderr,
            stderr_clipped,
            elapsed_ms: self.started.elapsed().as_millis(),
            backend: self.backend,
            stage_failures: Vec::new(),
        })
    }
}

pub(super) fn start(spec: &mut RunSpec<'_>) -> Result<BackgroundJob, String> {
    let launch = match spec.launch {
        Launch::Direct { program, args } => match unwrap_posix_shell_launch(program, args) {
            Some(script) => Launch::Shell(script),
            None => spec.launch,
        },
        other => other,
    };
    let stdin_cfg = match spec.stdin {
        Some(input) => {
            let mut input_file = tempfile::tempfile().map_err(|e| e.to_string())?;
            input_file.write_all(input).map_err(|e| e.to_string())?;
            input_file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
            Stdio::from(input_file)
        }
        None => empty_stdin().map_err(|e| e.to_string())?,
    };
    let stdout_tmp = tempfile::NamedTempFile::new().map_err(|e| e.to_string())?;
    let stderr_tmp = tempfile::NamedTempFile::new().map_err(|e| e.to_string())?;
    let (mut cmd, backend) = match launch {
        Launch::Shell(command) => {
            #[cfg(windows)]
            {
                match find_git_bash() {
                    Some(bash) => (git_bash_command(&bash, command), "git_bash"),
                    None => (shell_command(command), "cmd"),
                }
            }
            #[cfg(not(windows))]
            {
                unix_shell_command(command)
            }
        }
        Launch::Direct { program, args } => {
            let resolved = resolve_direct_program(program, spec.cwd);
            let mut cmd = Command::new(resolved);
            cmd.args(args);
            (cmd, "direct")
        }
    };
    cmd.current_dir(spec.cwd)
        .stdin(stdin_cfg)
        .stdout(stdout_tmp.as_file().try_clone().map_err(|e| e.to_string())?)
        .stderr(stderr_tmp.as_file().try_clone().map_err(|e| e.to_string())?);
    for key in SCRUB_ENV_KEYS {
        cmd.env_remove(key);
    }
    for (key, value) in NON_INTERACTIVE_ENV {
        cmd.env(key, value);
    }
    for (key, value) in spec.env_overrides {
        cmd.env(key, value);
    }
    let guard = ChildGuard::spawn(cmd).map_err(|e| e.to_string())?;
    Ok(BackgroundJob {
        guard,
        stdout_tmp,
        stderr_tmp,
        started: Instant::now(),
        backend,
        stream_limit: spec.stream_limit,
        last_lens: (0, 0),
    })
}

#[cfg(unix)]
fn unix_shell_command(command: &str) -> (Command, &'static str) {
    for path in ["/bin/bash", "/usr/bin/bash"] {
        if Path::new(path).is_file() {
            let mut cmd = Command::new(path);
            cmd.args(["-c", command]);
            return (cmd, "bash");
        }
    }
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", command]);
    (cmd, "sh")
}

#[cfg(windows)]
fn shell_command(command: &str) -> Command {
    use std::os::windows::process::CommandExt;
    let mut cmd = Command::new("cmd.exe");
    cmd.args(["/D", "/S", "/C"]);
    cmd.raw_arg(format!("\"{command}\""));
    cmd
}

#[cfg(windows)]
fn git_bash_command(bash: &Path, command: &str) -> Command {
    let mut cmd = Command::new(bash);
    cmd.args(["-c", command]);
    cmd.env("MSYS_NO_PATHCONV", "1");
    cmd.env("MSYS2_ARG_CONV_EXCL", "*");
    cmd
}

#[cfg(windows)]
pub(super) fn find_git_bash() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("SOURCE_HARNESS_SHELL") {
        let p = PathBuf::from(explicit);
        if !p.as_os_str().is_empty() && p.is_file() {
            return Some(p);
        }
    }
    static CACHED: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    CACHED
        .get_or_init(|| {
            if let Some(path_var) = std::env::var_os("PATH") {
                for dir in std::env::split_paths(&path_var) {
                    if !dir.join("git.exe").is_file() {
                        continue;
                    }
                    if let Some(root) = dir.parent() {
                        for rel in [r"bin\bash.exe", r"usr\bin\bash.exe"] {
                            let cand = root.join(rel);
                            if cand.is_file() {
                                return Some(cand);
                            }
                        }
                    }
                }
            }
            for fixed in [
                r"C:\Program Files\Git\bin\bash.exe",
                r"C:\Program Files\Git\usr\bin\bash.exe",
                r"C:\Program Files (x86)\Git\bin\bash.exe",
            ] {
                let cand = PathBuf::from(fixed);
                if cand.is_file() {
                    return Some(cand);
                }
            }
            None
        })
        .clone()
}

#[cfg(windows)]
fn find_git_usr_bin() -> Option<PathBuf> {
    let bash = find_git_bash()?;
    let parent = bash.parent()?;
    if parent.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("bin")) {
        if let Some(grand) = parent.parent() {
            if grand.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("usr")) {
                return Some(parent.to_path_buf());
            }
            let usr_bin = grand.join("usr").join("bin");
            if usr_bin.is_dir() {
                return Some(usr_bin);
            }
        }
    }
    None
}

#[cfg(any(windows, test))]
fn is_wsl_bash_shim(path: &Path) -> bool {
    let norm = path.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
    norm.ends_with(r"\windows\system32\bash.exe")
        || norm.ends_with(r"\windows\sysnative\bash.exe")
        || norm.ends_with(r"\microsoft\windowsapps\bash.exe")
}

fn resolve_direct_program(program: &Path, cwd: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(raw) = program.to_str() {
            let norm = raw.replace('\\', "/");
            if matches!(
                norm.to_ascii_lowercase().as_str(),
                "/bin/bash" | "/bin/sh" | "/usr/bin/bash" | "/usr/bin/sh"
            ) {
                if let Some(bash) = find_git_bash() {
                    return bash;
                }
            }
        }
        if program.components().count() == 1 && !program.is_absolute() {
            if let Some(name) = program.to_str() {
                let path_var = std::env::var("PATH").ok();
                let pathext = std::env::var("PATHEXT").ok();
                return resolve_program_in_env_with_mode(
                    name,
                    cwd,
                    path_var.as_deref(),
                    pathext.as_deref(),
                    false,
                );
            }
        }
    }
    #[cfg(not(windows))]
    let _ = cwd;
    program.to_path_buf()
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(super) fn resolve_program_in_env(
    prog: &str,
    cwd: &Path,
    path_var: Option<&str>,
    pathext: Option<&str>,
) -> PathBuf {
    resolve_program_in_env_with_mode(prog, cwd, path_var, pathext, true)
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn resolve_program_in_env_with_mode(
    prog: &str,
    cwd: &Path,
    path_var: Option<&str>,
    pathext: Option<&str>,
    posix_shell_mode: bool,
) -> PathBuf {
    let p = Path::new(prog);
    if p.components().count() > 1 || p.is_absolute() {
        #[cfg(windows)]
        {
            let norm = prog.replace('\\', "/").to_ascii_lowercase();
            if matches!(norm.as_str(), "/bin/bash" | "/bin/sh" | "/usr/bin/bash" | "/usr/bin/sh") {
                if let Some(bash) = find_git_bash() {
                    return bash;
                }
            }
        }
        return if p.is_absolute() {
            p.to_path_buf()
        } else {
            cwd.join(p)
        };
    }
    #[cfg(windows)]
    {
        let stem = p
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(prog)
            .to_ascii_lowercase();
        let is_posix_shell_name = matches!(stem.as_str(), "bash" | "sh");
        if is_posix_shell_name {
            if let Some(bash) = find_git_bash() {
                return bash;
            }
        }
        // Inside mini_shell (POSIX mode), avoid Windows System32's DOS-syntax
        // `find.exe` and `sort.exe` when Git's GNU coreutils are available.
        if posix_shell_mode && matches!(stem.as_str(), "find" | "sort") {
            if let Some(usr_bin) = find_git_usr_bin() {
                let cand = usr_bin.join(format!("{stem}.exe"));
                if cand.is_file() {
                    return cand;
                }
            }
        }
        let pathext = pathext.unwrap_or(".EXE;.CMD;.BAT;.COM");
        let exts: Vec<&str> = pathext.split(';').filter(|e| !e.is_empty()).collect();
        let has_ext = p.extension().is_some();
        if let Some(path_var) = path_var {
            for dir in std::env::split_paths(path_var) {
                if has_ext {
                    let cand = dir.join(prog);
                    if cand.is_file() && !(is_posix_shell_name && is_wsl_bash_shim(&cand)) {
                        return cand;
                    }
                } else {
                    for ext in &exts {
                        let cand = dir.join(format!("{prog}{ext}"));
                        if cand.is_file() && !(is_posix_shell_name && is_wsl_bash_shim(&cand)) {
                            return cand;
                        }
                    }
                }
            }
        }
        // Lowest-priority fallback for POSIX utilities (ls, grep, tail, sed, ...)
        // inside mini_shell when Git's usr/bin is not explicitly on Windows PATH.
        if posix_shell_mode {
            if let Some(usr_bin) = find_git_usr_bin() {
                if has_ext {
                    let cand = usr_bin.join(prog);
                    if cand.is_file() {
                        return cand;
                    }
                } else {
                    for ext in &exts {
                        let cand = usr_bin.join(format!("{prog}{ext}"));
                        if cand.is_file() {
                            return cand;
                        }
                    }
                }
            }
        }
    }
    #[cfg(not(windows))]
    let _ = (path_var, pathext, posix_shell_mode);
    PathBuf::from(prog)
}

pub(super) fn read_stream(file: &mut File, limit: u64) -> io::Result<(Vec<u8>, bool)> {
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    let clipped = bytes.len() > limit as usize;
    bytes.truncate(limit as usize);
    Ok((bytes, clipped))
}

pub(super) struct ChildGuard {
    child: Child,
    exited: bool,
    #[cfg(windows)]
    job: windows_sys::Win32::Foundation::HANDLE,
}

// A Windows HANDLE is an owned resource, not shared state: the `Session` that
// owns the job is moved between the serve worker and its creator, never used
// from two threads at once. The raw pointer blocks the automatic `Send` impl.
#[cfg(windows)]
unsafe impl Send for ChildGuard {}

impl ChildGuard {
    #[cfg_attr(unix, allow(unused_mut))]
    pub(super) fn spawn(mut cmd: Command) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
            #[cfg(target_os = "linux")]
            unsafe {
                cmd.pre_exec(|| {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let child = cmd.spawn()?;
            Ok(Self { child, exited: false })
        }

        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use std::os::windows::process::CommandExt;
            use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
            use windows_sys::Win32::System::JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
                SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            };
            use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};

            let job: HANDLE = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if job.is_null() {
                return Err(io::Error::last_os_error());
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = unsafe {
                SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    std::ptr::addr_of!(info).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                let err = io::Error::last_os_error();
                unsafe { CloseHandle(job) };
                return Err(err);
            }

            // A suspended child cannot fork before it joins the job, so the
            // tree is owned from the first instruction.
            cmd.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW);
            let mut child = match cmd.spawn() {
                Ok(child) => child,
                Err(err) => {
                    unsafe { CloseHandle(job) };
                    return Err(err);
                }
            };
            let assigned = unsafe { AssignProcessToJobObject(job, child.as_raw_handle() as HANDLE) };
            if assigned == 0 {
                let err = io::Error::last_os_error();
                let _ = child.kill();
                let _ = child.wait();
                unsafe { CloseHandle(job) };
                return Err(err);
            }
            if let Err(err) = resume_process_threads(child.id()) {
                let _ = child.kill();
                let _ = child.wait();
                unsafe { CloseHandle(job) };
                return Err(err);
            }
            Ok(Self { child, exited: false, job })
        }
    }

    pub(super) fn try_wait(&mut self) -> io::Result<Option<Option<i32>>> {
        match self.child.try_wait()? {
            Some(status) => {
                self.exited = true;
                Ok(Some(status.code()))
            }
            None => Ok(None),
        }
    }

    pub(super) fn terminate(&mut self) {
        #[cfg(unix)]
        {
            let pgid = self.child.id() as libc::pid_t;
            if pgid > 0 {
                unsafe { libc::kill(-pgid, libc::SIGKILL) };
            }
        }
        if !self.exited {
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.exited = true;
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::CloseHandle;
            if !self.job.is_null() {
                unsafe { CloseHandle(self.job) };
                self.job = std::ptr::null_mut();
            }
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            let pgid = self.child.id() as libc::pid_t;
            if pgid > 0 {
                // The shell may have exited long ago; the group still owns any
                // background children it started.
                unsafe { libc::kill(-pgid, libc::SIGKILL) };
            }
            if !self.exited {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::CloseHandle;
            if !self.job.is_null() {
                // Closing the last handle to the job terminates every process
                // still in it, including grandchildren.
                unsafe { CloseHandle(self.job) };
                self.job = std::ptr::null_mut();
            }
            if !self.exited {
                let _ = self.child.wait();
            }
        }
    }
}

#[cfg(windows)]
fn resume_process_threads(pid: u32) -> io::Result<()> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
    let mut resumed = 0usize;
    let mut next = unsafe { Thread32First(snapshot, std::ptr::addr_of_mut!(entry)) } != 0;
    while next {
        if entry.th32OwnerProcessID == pid {
            let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
            if !thread.is_null() {
                if unsafe { ResumeThread(thread) } != u32::MAX {
                    resumed += 1;
                }
                unsafe { CloseHandle(thread) };
            }
        }
        next = unsafe { Thread32Next(snapshot, std::ptr::addr_of_mut!(entry)) } != 0;
    }
    unsafe { CloseHandle(snapshot) };
    if resumed == 0 {
        return Err(io::Error::other("Failed to resume the suspended child thread"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_up_a_background_grandchild_after_a_clean_exit() {
        let dir = tempfile::tempdir().unwrap();
        let command = if cfg!(windows) {
            "start /B ping -n 30 127.0.0.1 > held.txt & echo done"
        } else {
            "sleep 30 > held.txt & echo pid=$!; echo done"
        };
        let out = run(&mut RunSpec {
            launch: Launch::Shell(command),
            cwd: dir.path(),
            timeout: Duration::from_secs(10),
            poll_interval: Duration::from_millis(20),
            stdin: None,
            stream_limit: 64 * 1024,
            env_overrides: &[],
            cancel: None,
            on_progress: None,
        })
        .unwrap();
        assert_eq!(out.launch_error, None);
        assert_eq!(out.exit_code, Some(0));
        assert!(!out.timed_out, "a clean exit must not report a timeout");
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(text.contains("done"), "{text}");
        #[cfg(unix)]
        {
            let pid = text
                .lines()
                .find_map(|line| line.strip_prefix("pid="))
                .and_then(|pid| pid.trim().parse::<i32>().ok())
                .expect("the shell reports the background pid");
            let mut alive = true;
            for _ in 0..40 {
                alive = unsafe { libc::kill(pid, 0) } == 0;
                if !alive {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            assert!(!alive, "the background grandchild must be dead");
        }
        // On Windows the background ping still holds held.txt open; removal
        // only succeeds once the job object terminated it.
        let path = dir.path().to_path_buf();
        dir.close()
            .unwrap_or_else(|err| panic!("workspace must be removable right after run: {err}"));
        assert!(!path.exists());
    }

    #[test]
    fn timeout_kills_the_tree_and_keeps_partial_output() {
        let dir = tempfile::tempdir().unwrap();
        let command = if cfg!(windows) {
            "echo before_hang && ping -n 30 127.0.0.1 > nul"
        } else {
            "echo before_hang; sleep 30"
        };
        let out = run(&mut RunSpec {
            launch: Launch::Shell(command),
            cwd: dir.path(),
            timeout: Duration::from_millis(600),
            poll_interval: Duration::from_millis(20),
            stdin: None,
            stream_limit: 64 * 1024,
            env_overrides: &[],
            cancel: None,
            on_progress: None,
        })
        .unwrap();
        assert!(out.timed_out);
        assert_eq!(out.exit_code, None);
        assert!(String::from_utf8_lossy(&out.stdout).contains("before_hang"));
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_background_grandchildren_in_the_same_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let out = run(&mut RunSpec {
            launch: Launch::Shell("sleep 30 & echo child=$!; sleep 30"),
            cwd: dir.path(),
            timeout: Duration::from_millis(500),
            poll_interval: Duration::from_millis(20),
            stdin: None,
            stream_limit: 64 * 1024,
            env_overrides: &[],
            cancel: None,
            on_progress: None,
        })
        .unwrap();
        assert!(out.timed_out);
        let text = String::from_utf8_lossy(&out.stdout);
        let child = text
            .lines()
            .find_map(|line| line.strip_prefix("child="))
            .and_then(|pid| pid.trim().parse::<i32>().ok())
            .expect("the shell reports the background child pid");
        let mut alive = true;
        for _ in 0..40 {
            alive = unsafe { libc::kill(child, 0) } == 0;
            if !alive {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!alive, "timeout must kill the whole process group, including background children");
    }

    #[test]
    fn background_job_survives_the_start_call_and_reports_later_output() {
        let dir = tempfile::tempdir().unwrap();
        let command = if cfg!(windows) {
            "echo started && ping -n 3 127.0.0.1 > nul && echo finished"
        } else {
            "echo started; sleep 0.3; echo finished"
        };
        let mut job = start(&mut RunSpec {
            launch: Launch::Shell(command),
            cwd: dir.path(),
            timeout: Duration::from_secs(10),
            poll_interval: Duration::from_millis(20),
            stdin: None,
            stream_limit: 64 * 1024,
            env_overrides: &[],
            cancel: None,
            on_progress: None,
        })
        .unwrap();
        let outcome = loop {
            if let Some(outcome) = job.poll().unwrap() {
                break outcome;
            }
            assert!(job.elapsed_ms() < 10_000, "background job did not finish");
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(outcome.exit_code, Some(0));
        let text = String::from_utf8_lossy(&outcome.stdout);
        assert!(text.contains("started") && text.contains("finished"), "{text}");
    }

    #[test]
    fn injects_a_non_interactive_env_and_scrubs_api_keys() {
        // Restore on drop, not at the end of the test: `run(...)` unwraps, and a
        // panic here used to leave `OPENAI_API_KEY=secret` set for the rest of
        // the process, silently changing what every later gateway-config load
        // in this test binary sees.
        struct RestoreEnv(&'static str, Option<std::ffi::OsString>);
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                match self.1.take() {
                    Some(value) => std::env::set_var(self.0, value),
                    None => std::env::remove_var(self.0),
                }
            }
        }
        let _restore = RestoreEnv("OPENAI_API_KEY", std::env::var_os("OPENAI_API_KEY"));

        let dir = tempfile::tempdir().unwrap();
        let command = if cfg!(windows) {
            "echo CI=%CI% GIT=%GIT_TERMINAL_PROMPT% NC=%NO_COLOR% AI=%AI_AGENT% OVER=%SH_TEST_VAR% KEY=%OPENAI_API_KEY%"
        } else {
            "printf 'CI=%s GIT=%s NC=%s AI=%s OVER=%s KEY=%s' \"$CI\" \"$GIT_TERMINAL_PROMPT\" \"$NO_COLOR\" \"$AI_AGENT\" \"$SH_TEST_VAR\" \"$OPENAI_API_KEY\""
        };
        std::env::set_var("OPENAI_API_KEY", "secret");
        let overrides = vec![("SH_TEST_VAR".to_owned(), "ok".to_owned())];
        let out = run(&mut RunSpec {
            launch: Launch::Shell(command),
            cwd: dir.path(),
            timeout: Duration::from_secs(10),
            poll_interval: Duration::from_millis(20),
            stdin: None,
            stream_limit: 64 * 1024,
            env_overrides: &overrides,
            cancel: None,
            on_progress: None,
        })
        .unwrap();
        assert_eq!(out.exit_code, Some(0));
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(text.contains("CI=true"), "{text}");
        assert!(text.contains("GIT=0"), "{text}");
        assert!(text.contains("NC=1"), "{text}");
        assert!(text.contains("AI=1"), "{text}");
        assert!(text.contains("OVER=ok"), "{text}");
        // The point of the assertion is that the secret never reaches the child.
        // What "scrubbed" looks like differs by platform: unix `printf` expands the
        // unset variable to the empty string (`KEY=`), while Windows `cmd` leaves an
        // unexpanded `%OPENAI_API_KEY%` literal (`KEY=%OPENAI_API_KEY%`). Both mean
        // the same thing, so assert on the absence of the value, not on the shape.
        assert!(!text.contains("secret"), "api key must be scrubbed: {text}");
        assert!(
            text.contains("KEY=%") || text.ends_with("KEY="),
            "api key must be scrubbed: {text}"
        );
    }

    /// `officecli` auto-starts a resident process on first write and flushes it
    /// lazily. `ChildGuard` kills the entire process tree when the exec ends, so
    /// an implicitly started resident dies with unflushed edits. The opt-out must
    /// reach every backend (`mini_shell`, the fallback shells, and direct argv),
    /// and an explicit assignment written inside the command must still win.
    #[test]
    fn non_interactive_env_disables_officecli_auto_resident() {
        let dir = tempfile::tempdir().unwrap();
        fn probe<'a>(cwd: &'a Path, launch: Launch<'a>) -> RunSpec<'a> {
            RunSpec {
                launch,
                cwd,
                timeout: Duration::from_secs(10),
                poll_interval: Duration::from_millis(20),
                stdin: None,
                stream_limit: 64 * 1024,
                env_overrides: &[],
                cancel: None,
                on_progress: None,
            }
        }

        let shell = "echo OFFICECLI_NO_AUTO_RESIDENT=$OFFICECLI_NO_AUTO_RESIDENT";
        let out = run(&mut probe(dir.path(), Launch::Shell(shell))).unwrap();
        assert_eq!(out.exit_code, Some(0), "{:?}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "OFFICECLI_NO_AUTO_RESIDENT=1");
        #[cfg(windows)]
        assert_eq!(out.backend, "mini_shell", "the shell probe must exercise mini_shell, not the cmd fallback");

        let overridden = "export OFFICECLI_NO_AUTO_RESIDENT=0; echo OFFICECLI_NO_AUTO_RESIDENT=$OFFICECLI_NO_AUTO_RESIDENT";
        let out = run(&mut probe(dir.path(), Launch::Shell(overridden))).unwrap();
        assert_eq!(out.exit_code, Some(0), "{:?}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "OFFICECLI_NO_AUTO_RESIDENT=0",
            "an explicit assignment inside the command must override the default"
        );

        #[cfg(windows)]
        {
            let args = ["-c".to_owned(), "import os; print(os.environ['OFFICECLI_NO_AUTO_RESIDENT'])".to_owned()];
            let out = run(&mut probe(dir.path(), Launch::Direct { program: Path::new("python"), args: &args })).unwrap();
            assert_eq!(out.backend, "direct");
            assert_eq!(out.exit_code, Some(0), "{:?}", String::from_utf8_lossy(&out.stderr));
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1");
        }
        #[cfg(not(windows))]
        {
            let args = ["OFFICECLI_NO_AUTO_RESIDENT".to_owned()];
            let out = run(&mut probe(dir.path(), Launch::Direct { program: Path::new("printenv"), args: &args })).unwrap();
            assert_eq!(out.backend, "direct");
            assert_eq!(out.exit_code, Some(0), "{:?}", String::from_utf8_lossy(&out.stderr));
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1");
        }
    }

    #[cfg(unix)]
    #[test]
    fn unix_shell_prefers_bash_over_posix_sh() {
        if !Path::new("/bin/bash").is_file() && !Path::new("/usr/bin/bash").is_file() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        // Process substitution `<(...)` fails under `/bin/sh` even when `/bin/sh` symlinks to bash (POSIX mode).
        let out = run(&mut RunSpec {
            launch: Launch::Shell("cat <(printf 'bash-ok')"),
            cwd: dir.path(),
            timeout: Duration::from_secs(10),
            poll_interval: Duration::from_millis(20),
            stdin: None,
            stream_limit: 64 * 1024,
            env_overrides: &[],
            cancel: None,
            on_progress: None,
        })
        .unwrap();
        assert_eq!(out.backend, "bash");
        assert_eq!(out.exit_code, Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "bash-ok");
    }

    #[test]
    fn runs_a_quoted_shell_command() {
        let dir = tempfile::tempdir().unwrap();
        let command = if cfg!(windows) {
            "echo \"hello world\" | findstr \"hello\""
        } else {
            "printf '%s\\n' \"hello world\" | grep \"hello\""
        };
        let out = run(&mut RunSpec {
            launch: Launch::Shell(command),
            cwd: dir.path(),
            timeout: Duration::from_secs(10),
            poll_interval: Duration::from_millis(20),
            stdin: None,
            stream_limit: 64 * 1024,
            env_overrides: &[],
            cancel: None,
            on_progress: None,
        })
        .unwrap();
        assert_eq!(out.exit_code, Some(0));
        assert!(String::from_utf8_lossy(&out.stdout).contains("hello world"));
    }

    #[test]
    fn cancel_flag_terminates_running_command_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let command = if cfg!(windows) {
            "ping -n 30 127.0.0.1 > nul"
        } else {
            "sleep 30"
        };
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let trigger = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            trigger.store(true, Ordering::Relaxed);
        });
        let out = run(&mut RunSpec {
            launch: Launch::Shell(command),
            cwd: dir.path(),
            timeout: Duration::from_secs(10),
            poll_interval: Duration::from_millis(20),
            stdin: None,
            stream_limit: 64 * 1024,
            env_overrides: &[],
            cancel: Some(&cancel),
            on_progress: None,
        })
        .unwrap();
        assert!(out.cancelled);
        assert!(!out.timed_out);
        assert_eq!(out.exit_code, None);
    }

    #[test]
    fn tail_line_strips_ansi_and_picks_latest_non_empty() {
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        write!(tmp, "first line\n\x1b[32m   Compiling\x1b[0m foo v0.1.0\r\n\n").unwrap();
        assert_eq!(read_tail_line(tmp.path()), "Compiling foo v0.1.0");
    }

    #[test]
    fn unwrap_posix_shell_launch_handles_wrappers_and_preserves_strict_flags() {
        let lc = ["-lc".to_owned(), "echo hi".to_owned()];
        assert_eq!(unwrap_posix_shell_launch(Path::new("bash"), &lc), Some("echo hi"));
        assert_eq!(unwrap_posix_shell_launch(Path::new("/bin/bash"), &lc), Some("echo hi"));
        let c = ["-c".to_owned(), "ls -la".to_owned()];
        assert_eq!(unwrap_posix_shell_launch(Path::new("sh"), &c), Some("ls -la"));
        let ec = ["-ec".to_owned(), "false; echo no".to_owned()];
        assert_eq!(unwrap_posix_shell_launch(Path::new("bash"), &ec), None);
        let py = ["-c".to_owned(), "print(1)".to_owned()];
        assert_eq!(unwrap_posix_shell_launch(Path::new("python3"), &py), None);
        let wsl = ["-e".to_owned(), "uname".to_owned()];
        assert_eq!(unwrap_posix_shell_launch(Path::new("wsl"), &wsl), None);
    }

    #[test]
    fn wsl_bash_shim_detection_catches_system32_and_windowsapps() {
        assert!(is_wsl_bash_shim(Path::new(r"C:\Windows\System32\bash.exe")));
        assert!(is_wsl_bash_shim(Path::new(r"C:\Users\dev\AppData\Local\Microsoft\WindowsApps\bash.exe")));
        assert!(!is_wsl_bash_shim(Path::new(r"C:\Program Files\Git\bin\bash.exe")));
    }

    #[test]
    fn direct_bash_lc_routes_through_unified_shell_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let args = ["-lc".to_owned(), "echo unified_shell_ok".to_owned()];
        let out = run(&mut RunSpec {
            launch: Launch::Direct { program: Path::new("bash"), args: &args },
            cwd: dir.path(),
            timeout: Duration::from_secs(10),
            poll_interval: Duration::from_millis(20),
            stdin: None,
            stream_limit: 64 * 1024,
            env_overrides: &[],
            cancel: None,
            on_progress: None,
        })
        .unwrap();
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "unified_shell_ok");
        #[cfg(windows)]
        assert_eq!(out.backend, "mini_shell");
    }

    #[test]
    fn background_job_preview_tracks_active_stderr_and_poll_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let py = if cfg!(windows) { "python" } else { "python3" };
        let script = format!(
            "{py} -c \"import sys, time; print('stdout-early', flush=True); time.sleep(0.15); print('stderr-progress', file=sys.stderr, flush=True); time.sleep(0.4)\""
        );
        let mut job = start(&mut RunSpec {
            launch: Launch::Shell(&script),
            cwd: dir.path(),
            timeout: Duration::from_secs(10),
            poll_interval: Duration::from_millis(20),
            stdin: None,
            stream_limit: 64 * 1024,
            env_overrides: &[],
            cancel: None,
            on_progress: None,
        })
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_stderr = false;
        let outcome = loop {
            if let Some(done) = job.poll().unwrap() {
                break done;
            }
            let preview = job.preview();
            if preview.contains("stderr-progress") {
                saw_stderr = true;
            }
            assert!(Instant::now() < deadline, "background job did not exit in time");
            std::thread::sleep(Duration::from_millis(40));
        };
        assert_eq!(outcome.exit_code, Some(0));
        assert!(saw_stderr, "preview should follow newly written stderr instead of sticking on stdout");
    }

    /// Windows `NUL` is a character device, so a child that only checks
    /// `isatty(0)` believes it owns a terminal: Python 3.14 then starts its new
    /// `_pyrepl` REPL and blocks until the exec timeout. Both probes below ran
    /// for 300 s before `empty_stdin` handed the child a disk file.
    #[test]
    #[cfg(windows)]
    fn windows_children_see_an_empty_stdin_instead_of_the_nul_terminal() {
        let dir = tempfile::tempdir().unwrap();
        fn spec<'a>(cwd: &'a Path, args: &'a [String], timeout: Duration) -> RunSpec<'a> {
            RunSpec {
                launch: Launch::Direct { program: Path::new("python"), args },
                cwd,
                timeout,
                poll_interval: Duration::from_millis(20),
                stdin: None,
                stream_limit: 64 * 1024,
                env_overrides: &[],
                cancel: None,
                on_progress: None,
            }
        }

        let isatty_args = ["-B".to_owned(), "-c".to_owned(), "import sys; print(sys.stdin.isatty())".to_owned()];
        let isatty = run(&mut spec(dir.path(), &isatty_args, Duration::from_secs(10))).unwrap();
        assert!(!isatty.timed_out, "the isatty probe must not wait for input");
        assert_eq!(String::from_utf8_lossy(&isatty.stdout).trim(), "False");

        // `python -` reads the script from stdin; with no script it must reach
        // EOF immediately rather than enter the REPL.
        let repl_args = ["-B".to_owned(), "-".to_owned()];
        let repl = run(&mut spec(dir.path(), &repl_args, Duration::from_secs(10))).unwrap();
        assert!(!repl.timed_out, "`python -` blocked instead of reading EOF: {:?}", String::from_utf8_lossy(&repl.stderr));
        assert_eq!(repl.exit_code, Some(0));
    }
}
