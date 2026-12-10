use super::parser::{
    build_base_env, expand_argv, expand_glob, lookup_env, normalize_path_str, open_redir_file,
    parse_script, remove_env, set_env, Cond, Redir, Script, SimpleCmd, Word,
};
use super::super::runner::{
    read_stream, resolve_program_in_env, wait_all_with_progress, ChildGuard, ProgressCallback,
    RunOutcome, RunSpec, WaitOutcome,
};
use super::{ExecAttempt, Fallback};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

pub(in crate::session) fn try_run(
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

pub(super) fn arg_triggers_msys_quote_bug(arg: &str) -> bool {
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
pub(super) fn script_needs_msys_posix_fallback(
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
