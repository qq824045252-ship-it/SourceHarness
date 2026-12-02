#![cfg_attr(windows, windows_subsystem = "windows")]

use source_harness::session::{self, Commands};
use source_harness::transport::GatewayConfig;
use std::path::PathBuf;
#[cfg(windows)]
use std::process::{Child, Command};
use std::sync::atomic::AtomicBool;
#[cfg(windows)]
use std::sync::atomic::Ordering;
use std::sync::Arc;
#[cfg(windows)]
use std::sync::{Mutex, OnceLock};
#[cfg(windows)]
use std::thread;

#[cfg(windows)]
const ICON_ICO: &[u8] = include_bytes!("../../assets/sourceharness.ico");

struct TrayOpts {
    root: PathBuf,
    session: String,
    checks: Option<PathBuf>,
    open_tui_on_start: bool,
    forwarded_tui_args: Vec<String>,
    cfg: GatewayConfig,
}

fn parse_opts() -> Result<TrayOpts, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut root = PathBuf::from(".");
    let mut session = "default".to_owned();
    let mut checks: Option<PathBuf> = None;
    let mut open_tui_on_start = false;
    let mut forwarded_tui_args = Vec::new();
    let mut cfg = GatewayConfig::from_env();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--root" => {
                let val = args.get(i + 1).ok_or("Missing value for --root")?;
                root = PathBuf::from(val);
                forwarded_tui_args.push("--root".to_owned());
                forwarded_tui_args.push(val.clone());
                i += 2;
            }
            "--session" => {
                let val = args.get(i + 1).ok_or("Missing value for --session")?;
                session = val.clone();
                forwarded_tui_args.push("--session".to_owned());
                forwarded_tui_args.push(val.clone());
                i += 2;
            }
            "--checks" => {
                let val = args.get(i + 1).ok_or("Missing value for --checks")?;
                checks = Some(PathBuf::from(val));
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
                cfg.max_turns = val
                    .parse()
                    .map_err(|_| format!("Invalid --max-turns `{val}`"))?;
                i += 2;
            }
            "--context-window" => {
                let val = args
                    .get(i + 1)
                    .ok_or("Missing value for --context-window")?;
                cfg.context_window = val
                    .parse()
                    .map_err(|_| format!("Invalid --context-window `{val}`"))?;
                i += 2;
            }
            "--max-handoffs" => {
                let val = args.get(i + 1).ok_or("Missing value for --max-handoffs")?;
                cfg.max_handoffs_per_run = val
                    .parse()
                    .map_err(|_| format!("Invalid --max-handoffs `{val}`"))?;
                i += 2;
            }
            "--rot-gc-pct" => {
                let val = args.get(i + 1).ok_or("Missing value for --rot-gc-pct")?;
                cfg.rot_gc_pct = val
                    .parse()
                    .map_err(|_| format!("Invalid --rot-gc-pct `{val}`"))?;
                i += 2;
            }
            "--open-tui" => {
                open_tui_on_start = true;
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }

    let root = root.canonicalize().unwrap_or(root);
    if !forwarded_tui_args.iter().any(|a| a == "--root") {
        forwarded_tui_args.push("--root".to_owned());
        forwarded_tui_args.push(root.to_string_lossy().into_owned());
    }
    if !forwarded_tui_args.iter().any(|a| a == "--session") {
        forwarded_tui_args.push("--session".to_owned());
        forwarded_tui_args.push(session.clone());
    }

    Ok(TrayOpts {
        root,
        session,
        checks,
        open_tui_on_start,
        forwarded_tui_args,
        cfg,
    })
}

#[cfg(windows)]
fn sibling_tui_exe() -> PathBuf {
    let name = if cfg!(windows) {
        "source_harness-tui.exe"
    } else {
        "source_harness-tui"
    };
    if let Ok(cur) = std::env::current_exe() {
        if let Some(dir) = cur.parent() {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from(name)
}

#[cfg(windows)]
struct HostContext {
    root: PathBuf,
    session: String,
    tui_args: Vec<String>,
    busy: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    tui_child: Mutex<Option<Child>>,
}

#[cfg(windows)]
static HOST_CTX: OnceLock<Arc<HostContext>> = OnceLock::new();

#[cfg(windows)]
impl HostContext {
    fn kill_tui(&self) {
        if let Ok(mut slot) = self.tui_child.lock() {
            if let Some(mut child) = slot.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    fn spawn_tui(&self) {
        let exe = sibling_tui_exe();
        let mut cmd = Command::new(&exe);
        cmd.args(&self.tui_args).current_dir(&self.root);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
            cmd.creation_flags(CREATE_NEW_CONSOLE);
        }
        if let Ok(child) = cmd.spawn() {
            if let Ok(mut slot) = self.tui_child.lock() {
                *slot = Some(child);
            }
        }
    }

    fn open_tui_if_needed(&self) {
        let alive = self
            .tui_child
            .lock()
            .ok()
            .map(|mut slot| {
                let is_running = slot
                    .as_mut()
                    .is_some_and(|c| matches!(c.try_wait(), Ok(None)));
                if !is_running {
                    slot.take();
                }
                is_running
            })
            .unwrap_or(false);
        if !alive {
            self.spawn_tui();
        }
    }

    fn restart_tui(&self) {
        self.kill_tui();
        self.spawn_tui();
    }
}

/// The tray runs as a `windows` subsystem binary, so it owns no console: `eprintln!`
/// either goes nowhere or faults when the process was started from Explorer. Diagnostics
/// go to `<root>/.sourceharness/tray.log` so a failed launch is still explainable.
fn log_failure(root: &std::path::Path, msg: &str) {
    let dir = root.join(".sourceharness");
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("tray.log"))
    {
        use std::io::Write as _;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(file, "[{stamp}] {msg}");
    }
}

/// First line of the tray menu: the only place the host's Running/Idle state is shown,
/// read from the same `busy` flag the TCP `status` command reports. Only the Windows
/// build draws a menu, so keep the helper there (and in tests) rather than leave it
/// unused on the platforms that run the host headless.
#[cfg(any(windows, test))]
fn status_label(busy: bool, session: &str) -> String {
    let glyph = if busy { "● Running" } else { "○ Idle" };
    format!("{glyph} ({session})")
}

fn main() {
    let opts = match parse_opts() {
        Ok(o) => o,
        Err(err) => {
            log_failure(std::path::Path::new("."), &format!("argument error: {err}"));
            std::process::exit(1);
        }
    };
    let commands = match &opts.checks {
        Some(path) => match Commands::from_compact_file(path, &opts.root) {
            Ok(c) => c,
            Err(err) => {
                log_failure(&opts.root, &format!("--checks error: {err}"));
                std::process::exit(1);
            }
        },
        None => Commands::default(),
    };

    let busy = Arc::new(AtomicBool::new(false));
    let cancel = Arc::new(AtomicBool::new(false));

    #[cfg(windows)]
    {
        let ctx = Arc::new(HostContext {
            root: opts.root.clone(),
            session: opts.session.clone(),
            tui_args: opts.forwarded_tui_args.clone(),
            busy: busy.clone(),
            cancel: cancel.clone(),
            tui_child: Mutex::new(None),
        });
        let _ = HOST_CTX.set(ctx.clone());
        run_windows_tray(ctx, commands, opts.cfg, opts.open_tui_on_start);
    }

    #[cfg(not(windows))]
    {
        let _ = (opts.open_tui_on_start, opts.forwarded_tui_args);
        if let Err(err) = session::serve_daemon_embedded(
            &opts.root,
            &opts.session,
            commands,
            &opts.cfg,
            0,
            busy,
            cancel,
            None,
        ) {
            eprintln!("Error: {err}");
            std::process::exit(1);
        }
    }
}

#[cfg(windows)]
fn run_windows_tray(
    ctx: Arc<HostContext>,
    commands: Commands,
    cfg: GatewayConfig,
    open_tui_on_start: bool,
) {
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::atomic::AtomicIsize;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
        DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, LoadImageW, PostMessageW,
        PostQuitMessage, RegisterClassW, SetForegroundWindow, TrackPopupMenu, TranslateMessage,
        HICON, IMAGE_ICON, LR_DEFAULTSIZE, LR_LOADFROMFILE, MF_GRAYED, MF_SEPARATOR, MF_STRING,
        MSG, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RETURNCMD, WM_CONTEXTMENU, WM_DESTROY,
        WM_LBUTTONDBLCLK, WM_RBUTTONUP, WM_USER, WNDCLASSW,
    };

    const WM_TRAYICON: u32 = WM_USER + 1;
    const WM_SHUTDOWN_HOST: u32 = WM_USER + 2;
    const WM_HOST_FAILED: u32 = WM_USER + 3;
    const TRAY_UID: u32 = 1;

    const CMD_STATUS: usize = 1001;
    const CMD_OPEN_TUI: usize = 1002;
    const CMD_RESTART_TUI: usize = 1003;
    const CMD_QUIT: usize = 1004;

    static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
    /// Why the embedded host gave up, handed from its worker thread to the window thread.
    static HOST_FAILURE: Mutex<Option<String>> = Mutex::new(None);

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn load_embedded_icon() -> HICON {
        let path = std::env::temp_dir().join("sourceharness-tray.ico");
        let needs_write = std::fs::metadata(&path)
            .map(|m| m.len() != ICON_ICO.len() as u64)
            .unwrap_or(true);
        if needs_write {
            let _ = std::fs::write(&path, ICON_ICO);
        }
        let wide = to_wide(&path.to_string_lossy());
        unsafe {
            LoadImageW(
                ptr::null_mut(),
                wide.as_ptr(),
                IMAGE_ICON,
                0,
                0,
                LR_LOADFROMFILE | LR_DEFAULTSIZE,
            ) as HICON
        }
    }

    unsafe fn remove_tray_icon(hwnd: HWND) {
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_UID;
        Shell_NotifyIconW(NIM_DELETE, &nid);
    }

    /// Tears the tray down and exits. `code` keeps a failed host start distinguishable
    /// from a deliberate Quit, so an automated launcher can tell the two apart.
    unsafe fn exit_host(hwnd: HWND, code: i32) -> ! {
        remove_tray_icon(hwnd);
        if let Some(ctx) = HOST_CTX.get() {
            ctx.cancel.store(true, Ordering::Relaxed);
            if ctx.busy.load(Ordering::Relaxed) {
                thread::sleep(std::time::Duration::from_millis(80));
            }
            session::remove_server_record(&ctx.root);
            ctx.kill_tui();
        }
        DestroyWindow(hwnd);
        PostQuitMessage(0);
        std::process::exit(code);
    }

    unsafe fn shutdown_now(hwnd: HWND) -> ! {
        exit_host(hwnd, 0)
    }

    unsafe fn fail_now(hwnd: HWND, reason: &str) -> ! {
        if let Some(ctx) = HOST_CTX.get() {
            log_failure(&ctx.root, reason);
        }
        exit_host(hwnd, 1)
    }

    unsafe fn show_context_menu(hwnd: HWND) {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        let status_label = if let Some(ctx) = HOST_CTX.get() {
            status_label(ctx.busy.load(Ordering::Relaxed), &ctx.session)
        } else {
            "SourceHarness".to_owned()
        };
        let s_status = to_wide(&status_label);
        let s_open = to_wide("Open TUI");
        let s_restart = to_wide("Restart TUI");
        let s_quit = to_wide("Quit SourceHarness");

        AppendMenuW(menu, MF_STRING | MF_GRAYED, CMD_STATUS, s_status.as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
        AppendMenuW(menu, MF_STRING, CMD_OPEN_TUI, s_open.as_ptr());
        AppendMenuW(menu, MF_STRING, CMD_RESTART_TUI, s_restart.as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
        AppendMenuW(menu, MF_STRING, CMD_QUIT, s_quit.as_ptr());

        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        let selected = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD,
            pt.x,
            pt.y,
            0,
            hwnd,
            ptr::null(),
        );
        DestroyMenu(menu);

        match selected as usize {
            CMD_OPEN_TUI => {
                if let Some(ctx) = HOST_CTX.get() {
                    ctx.open_tui_if_needed();
                }
            }
            CMD_RESTART_TUI => {
                if let Some(ctx) = HOST_CTX.get() {
                    ctx.restart_tui();
                }
            }
            CMD_QUIT => shutdown_now(hwnd),
            _ => {}
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_TRAYICON => {
                let ev = lparam as u32;
                if ev == WM_RBUTTONUP || ev == WM_CONTEXTMENU {
                    show_context_menu(hwnd);
                    return 0;
                }
                if ev == WM_LBUTTONDBLCLK {
                    if let Some(ctx) = HOST_CTX.get() {
                        ctx.open_tui_if_needed();
                    }
                    return 0;
                }
                0
            }
            WM_SHUTDOWN_HOST => shutdown_now(hwnd),
            WM_HOST_FAILED => {
                let reason = HOST_FAILURE
                    .lock()
                    .ok()
                    .and_then(|mut slot| slot.take())
                    .unwrap_or_else(|| "host ended".to_owned());
                fail_now(hwnd, &reason)
            }
            WM_DESTROY => {
                remove_tray_icon(hwnd);
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    unsafe {
        let hinstance = GetModuleHandleW(ptr::null());
        let class_name = to_wide("SourceHarnessTrayHostWindow");
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: ptr::null_mut(),
            hCursor: ptr::null_mut(),
            hbrBackground: ptr::null_mut(),
            lpszMenuName: ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            class_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            hinstance,
            ptr::null::<c_void>(),
        );
        if hwnd.is_null() {
            std::process::exit(1);
        }
        TRAY_HWND.store(hwnd as isize, Ordering::SeqCst);

        let hicon = load_embedded_icon();
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_UID;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAYICON;
        nid.hIcon = hicon;
        let tip = format!("SourceHarness · {}", ctx.session);
        let tip_u16: Vec<u16> = tip.encode_utf16().take(127).collect();
        nid.szTip[..tip_u16.len()].copy_from_slice(&tip_u16);
        Shell_NotifyIconW(NIM_ADD, &nid);

        // Start embedded TCP session host in a worker thread (no idle timeout:
        // the tray icon is the explicit owner of this host's lifetime).
        let host_ctx = ctx.clone();
        let on_shutdown: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            // Lexically inside the enclosing unsafe block that owns the window setup.
            let raw = TRAY_HWND.load(Ordering::SeqCst);
            if raw != 0 {
                PostMessageW(raw as HWND, WM_SHUTDOWN_HOST, 0, 0);
            }
        });
        thread::spawn(move || {
            let res = session::serve_daemon_embedded(
                &host_ctx.root,
                &host_ctx.session,
                commands,
                &cfg,
                0,
                host_ctx.busy.clone(),
                host_ctx.cancel.clone(),
                Some(on_shutdown),
            );
            // The host loop only returns when it could not serve (a duplicate workspace
            // host, a fatal open error) or when the session ended on its own. Either way
            // the icon must go; the failure case also has to exit non-zero, because a
            // launcher that spawned us cannot otherwise tell it apart from a clean Quit.
            let (msg, why) = match res {
                Ok(()) => (WM_SHUTDOWN_HOST, String::new()),
                Err(err) => (WM_HOST_FAILED, format!("host start failed: {err}")),
            };
            if !why.is_empty() {
                if let Ok(mut slot) = HOST_FAILURE.lock() {
                    *slot = Some(why);
                }
            }
            let raw = TRAY_HWND.load(Ordering::SeqCst);
            if raw != 0 {
                PostMessageW(raw as HWND, msg, 0, 0);
            }
        });

        if open_tui_on_start {
            let ctx_open = ctx.clone();
            thread::spawn(move || {
                thread::sleep(std::time::Duration::from_millis(250));
                ctx_open.open_tui_if_needed();
            });
        }

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        remove_tray_icon(hwnd);
        if !hicon.is_null() {
            DestroyIcon(hicon);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_status_label_tracks_the_busy_flag() {
        assert_eq!(status_label(true, "default"), "● Running (default)");
        assert_eq!(status_label(false, "default"), "○ Idle (default)");
        assert_eq!(status_label(false, "nightly"), "○ Idle (nightly)");
    }

    #[test]
    fn log_failure_writes_a_readable_line_because_a_windowless_tray_has_no_stderr() {
        let root = std::env::temp_dir().join(format!("sh-tray-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        log_failure(&root, "host start failed: already running (pid 7, port 9)");
        let logged = std::fs::read_to_string(root.join(".sourceharness").join("tray.log"))
            .expect("tray.log should exist after a failure");
        assert!(
            logged.contains("host start failed: already running (pid 7, port 9)"),
            "unexpected log contents: {logged}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
