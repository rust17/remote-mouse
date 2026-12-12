//! Zero-polling Windows SYSTEM input helper (`RemoteMouseInput.exe`).
//! Supports `install`, `remove`, `service`, and `worker` modes (protocol VERSION = 3).

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use windows_input_proto::win::{
    abs_cursor_after_delta, image_path, install_directory, make_key, make_mouse,
    open_input_desktop_name, process_sid, resolve_vk, send_inputs, session_id, to_wide, token_sid,
    token_ui_access, OwnedHandle,
};
use windows_input_proto::{
    decode, identity, is_valid_sid, pipe_name, sha256_hex, PipeCommand, FAILED, HANDLED,
    MAX_TEXT_PACKET_SIZE, MODIFIER_VK_CODES, NORMAL, VERSION,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_BROKEN_PIPE, ERROR_IO_PENDING,
    ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE, WAIT_ABANDONED_0, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows_sys::Win32::Security::{
    DuplicateTokenEx, GetTokenInformation, RevertToSelf, SecurityImpersonation,
    SetKernelObjectSecurity, SetTokenInformation, TokenElevation, TokenPrimary, TokenSessionId,
    DACL_SECURITY_INFORMATION, SECURITY_ATTRIBUTES, TOKEN_ALL_ACCESS, TOKEN_DUPLICATE,
    TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows_sys::Win32::Storage::FileSystem::{
    ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
    SYNCHRONIZE,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    ImpersonateNamedPipeClient, PIPE_READMODE_MESSAGE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_MESSAGE, PIPE_WAIT,
};
use windows_sys::Win32::System::RemoteDesktop::{
    WTSEnumerateSessionsW, WTSFreeMemory, WTSQueryUserToken, WTSActive, WTS_SESSION_INFOW,
};
use windows_sys::Win32::System::Services::{
    RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
    SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP,
    SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
    SERVICE_RUNNING, SERVICE_STATUS, SERVICE_STATUS_HANDLE, SERVICE_STOPPED, SERVICE_STOP_PENDING,
    SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetThreadDesktop, SetThreadDesktop, HDESK,
};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, CreateProcessAsUserW, GetCurrentProcess, GetCurrentProcessId,
    GetCurrentThread, GetCurrentThreadId, OpenEventW, OpenProcess, OpenProcessToken,
    OpenThreadToken, ReleaseMutex, SetEvent, TerminateProcess, WaitForMultipleObjects,
    WaitForSingleObject, CREATE_NO_WINDOW, INFINITE, PROCESS_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowThreadProcessId, MessageBoxW, SetProcessDPIAware, MB_ICONERROR,
};

const SYSTEM_SID: &str = "S-1-5-18";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Registration {
    version: u8,
    sid: String,
    client: String,
    sha256: String,
}

fn load_registration(path: &Path) -> Result<Registration, String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let reg: Registration = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    if reg.version != VERSION { return Err("Incompatible service registration".into()); }
    Ok(reg)
}

fn last_err() -> String { std::io::Error::last_os_error().to_string() }

struct SecurityDescriptorGuard { attrs: SECURITY_ATTRIBUTES }
impl SecurityDescriptorGuard {
    fn new(sid: &str, access: &str) -> Result<Self, String> {
        let sddl = to_wide(&format!("D:P(A;;GA;;;SY)(A;;{access};;;{sid})"));
        let mut sd = ptr::null_mut();
        if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), 1, &mut sd, ptr::null_mut()) } == 0 {
            return Err(format!("ConvertStringSecurityDescriptor failed: {}", last_err()));
        }
        Ok(Self { attrs: SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd, bInheritHandle: 0 } })
    }
}
impl Drop for SecurityDescriptorGuard {
    fn drop(&mut self) {
        if !self.attrs.lpSecurityDescriptor.is_null() { unsafe { LocalFree(self.attrs.lpSecurityDescriptor) }; }
    }
}

fn system_directory() -> Result<PathBuf, String> {
    let mut buf = vec![0u16; 4096];
    let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 { return Err(last_err()); }
    Ok(PathBuf::from(OsString::from_wide(&buf[..len as usize])))
}

fn file_sha256(path: &Path) -> Result<String, String> {
    Ok(sha256_hex(&fs::read(path).map_err(|e| format!("Read {} failed: {e}", path.display()))?))
}

pub fn report_error(err: &str) {
    let args: Vec<String> = std::env::args().collect();
    if matches!(args.get(1).map(String::as_str), Some("install" | "remove")) {
        unsafe { MessageBoxW(ptr::null_mut(), to_wide(err).as_ptr(), to_wide("Remote Mouse UAC setup").as_ptr(), MB_ICONERROR); }
    } else {
        eprintln!("RemoteMouseInput failed: {err}");
    }
}

pub fn run_cli() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = args.first().map(String::as_str).ok_or("Missing mode")?;
    let flag = |name: &str| args.windows(2).find(|w| w[0] == name).map(|w| w[1].clone());

    match mode {
        "install" => {
            let sid = flag("--sid").ok_or("Missing --sid")?;
            let client = flag("--client").ok_or("Missing --client")?;
            with_management_lock(&sid, || install(&sid, &client))
        }
        "remove" => {
            let sid = flag("--sid").ok_or("Missing --sid")?;
            with_management_lock(&sid, || remove(&sid))
        }
        "service" => {
            if process_sid(None).map_err(|e| e.to_string())? != SYSTEM_SID { return Err("SYSTEM identity required".into()); }
            run_service(&PathBuf::from(flag("--config").ok_or("Missing --config")?))
        }
        "worker" => {
            if process_sid(None).map_err(|e| e.to_string())? != SYSTEM_SID || session_id(None).map_err(|e| e.to_string())? == 0 {
                return Err("SYSTEM interactive session required".into());
            }
            let cfg = PathBuf::from(flag("--config").ok_or("Missing --config")?);
            let stop = flag("--stop").ok_or("Missing --stop")?;
            let parent: u32 = flag("--parent").ok_or("Missing --parent")?.parse().map_err(|_| "Invalid --parent")?;
            run_worker(&cfg, &stop, parent)
        }
        _ => Err(format!("Unknown mode: {mode}")),
    }
}

fn with_management_lock<T>(sid: &str, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let mutex = unsafe { CreateMutexW(ptr::null(), 0, to_wide(&format!("Global\\{}-Setup", identity(sid))).as_ptr()) };
    if mutex.is_null() { return Err(last_err()); }
    let _g = OwnedHandle(mutex);
    let w = unsafe { WaitForSingleObject(mutex, 20_000) };
    if w != WAIT_OBJECT_0 && w != WAIT_ABANDONED_0 { return Err("Another input service setup is still running".into()); }
    let res = f();
    unsafe { ReleaseMutex(mutex) };
    res
}

fn run_sc(args: &[&str], allowed: &[i32]) -> Result<i32, String> {
    let out = Command::new(system_directory()?.join("sc.exe"))
        .args(args).creation_flags(CREATE_NO_WINDOW).output().map_err(|e| format!("sc.exe failed: {e}"))?;
    let code = out.status.code().unwrap_or(1);
    if code != 0 && !allowed.contains(&code) { return Err(format!("Service operation failed ({code})")); }
    Ok(code)
}

fn wait_service_stopped(name: &str) -> Result<(), String> {
    let sc = system_directory()?.join("sc.exe");
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        let out = Command::new(&sc).args(["query", name]).creation_flags(CREATE_NO_WINDOW).output().map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&out.stdout);
        if out.status.code() == Some(1060) || text.contains("STOPPED") || text.contains(": 1 ") { return Ok(()); }
        thread::sleep(Duration::from_millis(200));
    }
    Err("Input service did not stop".into())
}

fn retry_fs(timeout_secs: u64, mut op: impl FnMut() -> std::io::Result<()>) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        match op() {
            Ok(()) => return Ok(()),
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(200)),
            Err(e) => return Err(e.to_string()),
        }
    }
}

fn install(sid: &str, client_arg: &str) -> Result<(), String> {
    if !is_valid_sid(sid) { return Err("Expected a user SID".into()); }
    let client_path = fs::canonicalize(client_arg).map_err(|e| format!("Client executable not found: {e}"))?;
    if !client_path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("remotemouse.exe")) {
        return Err("Unexpected client executable".into());
    }
    let dir = install_directory(sid).map_err(|e| e.to_string())?;
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let status = Command::new(system_directory()?.join("icacls.exe"))
        .args([dir.to_string_lossy().as_ref(), "/inheritance:r", "/grant:r", "*S-1-5-18:(OI)(CI)F", "*S-1-5-32-544:(OI)(CI)F", &format!("*{sid}:(OI)(CI)RX")])
        .creation_flags(CREATE_NO_WINDOW).status().map_err(|e| format!("icacls failed: {e}"))?;
    if !status.success() { return Err("Failed to secure install directory".into()); }

    let svc = identity(sid);
    let existed = run_sc(&["query", &svc], &[1060])? == 0;
    if existed {
        run_sc(&["stop", &svc], &[1062])?;
        wait_service_stopped(&svc)?;
    }
    let (executable, config_path, staged) = (dir.join("RemoteMouseInput.exe"), dir.join("registration.json"), dir.join("update.exe"));
    fs::copy(std::env::current_exe().map_err(|e| e.to_string())?, &staged).map_err(|e| e.to_string())?;
    retry_fs(15, || { let _ = fs::remove_file(&executable); fs::rename(&staged, &executable) })?;

    let reg = Registration { version: VERSION, sid: sid.to_string(), client: client_path.to_string_lossy().into_owned(), sha256: file_sha256(&client_path)? };
    fs::write(&config_path, serde_json::to_string(&reg).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;

    let bin_path = format!("\"{}\" service --config \"{}\"", executable.display(), config_path.display());
    run_sc(&[if existed { "config" } else { "create" }, &svc, "binPath=", &bin_path, "start=", "auto", "obj=", "LocalSystem", "DisplayName=", "Remote Mouse UAC Input"], &[])?;
    run_sc(&["start", &svc], &[])?;
    Ok(())
}

fn remove(sid: &str) -> Result<(), String> {
    if !is_valid_sid(sid) { return Err("Expected a user SID".into()); }
    let svc = identity(sid);
    if run_sc(&["query", &svc], &[1060])? == 0 {
        run_sc(&["stop", &svc], &[1062])?;
        wait_service_stopped(&svc)?;
        run_sc(&["delete", &svc], &[])?;
    }
    let dir = install_directory(sid).map_err(|e| e.to_string())?;
    if dir.exists() { retry_fs(15, || fs::remove_dir_all(&dir))?; }
    Ok(())
}

// --- Event-driven SCM Service (Session 0) ---

struct ServiceContext { config_path: PathBuf, reg: Registration, stop_event: HANDLE, session_event: HANDLE }
unsafe impl Send for ServiceContext {}
unsafe impl Sync for ServiceContext {}
static SERVICE_CTX: OnceLock<ServiceContext> = OnceLock::new();

fn active_user_sessions(target_sid: &str) -> HashSet<u32> {
    let mut result = HashSet::new();
    unsafe {
        let (mut ptr_s, mut count): (*mut WTS_SESSION_INFOW, u32) = (ptr::null_mut(), 0);
        if WTSEnumerateSessionsW(ptr::null_mut(), 0, 1, &mut ptr_s, &mut count) == 0 { return result; }
        for entry in std::slice::from_raw_parts(ptr_s, count as usize) {
            if entry.SessionId == 0 || entry.State != WTSActive { continue; }
            let mut token: HANDLE = ptr::null_mut();
            if WTSQueryUserToken(entry.SessionId, &mut token) != 0 {
                let _g = OwnedHandle(token);
                if token_sid(token).is_ok_and(|s| s == target_sid) { result.insert(entry.SessionId); }
            }
        }
        WTSFreeMemory(ptr_s.cast());
    }
    result
}

fn launch_session_worker(target_session: u32, config_path: &Path, sid: &str) -> Result<(HANDLE, HANDLE), String> {
    let event_name = format!("Global\\RemoteMouseStop-{}-{target_session}", unsafe { GetCurrentProcessId() });
    let sd_sys = SecurityDescriptorGuard::new(SYSTEM_SID, "GA")?;
    let stop_event = unsafe { CreateEventW(&sd_sys.attrs, 1, 0, to_wide(&event_name).as_ptr()) };
    if stop_event.is_null() { return Err(last_err()); }

    let res = (|| -> Result<HANDLE, String> {
        unsafe {
            let (mut src, mut primary): (HANDLE, HANDLE) = (ptr::null_mut(), ptr::null_mut());
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY | TOKEN_DUPLICATE | 0x0001, &mut src) == 0 { return Err(last_err()); }
            let _sg = OwnedHandle(src);
            if DuplicateTokenEx(src, TOKEN_ALL_ACCESS, ptr::null(), SecurityImpersonation, TokenPrimary, &mut primary) == 0 { return Err(last_err()); }
            let _pg = OwnedHandle(primary);
            if SetTokenInformation(primary, TokenSessionId, (&target_session as *const u32).cast(), 4) == 0 { return Err(last_err()); }

            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let exe_w = to_wide(&exe.to_string_lossy());
            let mut cmd_w = to_wide(&format!("\"{}\" worker --config \"{}\" --stop \"{}\" --parent {}", exe.display(), config_path.display(), event_name, GetCurrentProcessId()));
            let mut desk_w = to_wide("winsta0\\default");
            let cwd_w = to_wide(&config_path.parent().unwrap_or(Path::new(".")).to_string_lossy());
            let mut si: STARTUPINFOW = std::mem::zeroed();
            si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
            si.lpDesktop = desk_w.as_mut_ptr();
            let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
            let proc_sd = SecurityDescriptorGuard::new(sid, "0x1000")?;
            if CreateProcessAsUserW(primary, exe_w.as_ptr(), cmd_w.as_mut_ptr(), &proc_sd.attrs, ptr::null(), 0, CREATE_NO_WINDOW, ptr::null(), cwd_w.as_ptr(), &si, &mut pi) == 0 {
                return Err(last_err());
            }
            CloseHandle(pi.hThread);
            Ok(pi.hProcess)
        }
    })();
    res.map(|p| (p, stop_event)).map_err(|e| { unsafe { CloseHandle(stop_event) }; e })
}

fn stop_session_worker(proc_h: HANDLE, stop_ev: HANDLE) {
    unsafe {
        SetEvent(stop_ev);
        if WaitForSingleObject(proc_h, 5000) != WAIT_OBJECT_0 {
            TerminateProcess(proc_h, 1);
            WaitForSingleObject(proc_h, 1000);
        }
        CloseHandle(stop_ev);
        CloseHandle(proc_h);
    }
}

unsafe extern "system" fn service_ctrl_handler(control: u32, _: u32, _: *mut std::ffi::c_void, _: *mut std::ffi::c_void) -> u32 {
    if let Some(ctx) = SERVICE_CTX.get() {
        match control {
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => { SetEvent(ctx.stop_event); }
            SERVICE_CONTROL_SESSIONCHANGE => { SetEvent(ctx.session_event); }
            _ => {}
        }
    }
    0
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
    let Some(ctx) = SERVICE_CTX.get() else { return };
    let h: SERVICE_STATUS_HANDLE = RegisterServiceCtrlHandlerExW(to_wide(&identity(&ctx.reg.sid)).as_ptr(), Some(service_ctrl_handler), ptr::null_mut());
    if h.is_null() { return; }
    let mut status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS, dwCurrentState: SERVICE_RUNNING,
        dwControlsAccepted: SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE,
        dwWin32ExitCode: 0, dwServiceSpecificExitCode: 0, dwCheckPoint: 0, dwWaitHint: 0,
    };
    SetServiceStatus(h, &status);

    let log_path = ctx.config_path.parent().unwrap_or(Path::new(".")).join("service-0.log");
    let mut workers: HashMap<u32, (HANDLE, HANDLE)> = HashMap::new();
    while WaitForSingleObject(ctx.stop_event, 0) != WAIT_OBJECT_0 {
        let active = active_user_sessions(&ctx.reg.sid);
        let stale: Vec<u32> = workers.iter().filter(|(s, (p, _))| !active.contains(s) || WaitForSingleObject(*p, 0) == WAIT_OBJECT_0).map(|(&s, _)| s).collect();
        for s in stale { if let Some((p, e)) = workers.remove(&s) { stop_session_worker(p, e); } }
        for s in active {
            if !workers.contains_key(&s) {
                match launch_session_worker(s, &ctx.config_path, &ctx.reg.sid) {
                    Ok(pair) => { workers.insert(s, pair); }
                    Err(err) => if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&log_path) {
                        let _ = writeln!(f, "launch worker session {s} failed: {err}");
                    },
                }
            }
        }
        let mut handles = Vec::with_capacity(2 + workers.len());
        handles.extend([ctx.stop_event, ctx.session_event]);
        handles.extend(workers.values().map(|(p, _)| *p));
        WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, INFINITE);
    }

    status.dwCurrentState = SERVICE_STOP_PENDING;
    status.dwControlsAccepted = 0;
    status.dwWaitHint = 15_000;
    SetServiceStatus(h, &status);
    for (_, (p, e)) in workers.drain() { stop_session_worker(p, e); }
    status.dwCurrentState = SERVICE_STOPPED;
    status.dwWaitHint = 0;
    SetServiceStatus(h, &status);
}

fn run_service(config_path: &Path) -> Result<(), String> {
    let reg = load_registration(config_path)?;
    let (stop_event, session_event) = unsafe { (CreateEventW(ptr::null(), 1, 0, ptr::null()), CreateEventW(ptr::null(), 0, 0, ptr::null())) };
    if stop_event.is_null() || session_event.is_null() { return Err(last_err()); }
    let _ = SERVICE_CTX.set(ServiceContext { config_path: config_path.to_path_buf(), reg: reg.clone(), stop_event, session_event });
    let mut svc_name = to_wide(&identity(&reg.sid));
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: svc_name.as_mut_ptr(), lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW { lpServiceName: ptr::null_mut(), lpServiceProc: None },
    ];
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 { return Err(last_err()); }
    Ok(())
}

// --- Zero-polling Interactive Session Worker ---

fn foreground_elevated() -> bool {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(GetForegroundWindow(), &mut pid);
        if pid == 0 { return false; }
        let proc_h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if proc_h.is_null() { return true; }
        let _p = OwnedHandle(proc_h);
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(proc_h, TOKEN_QUERY, &mut token) == 0 { return true; }
        let _t = OwnedHandle(token);
        let (mut elev, mut size) = (TOKEN_ELEVATION { TokenIsElevated: 0 }, 0u32);
        if GetTokenInformation(token, TokenElevation, (&mut elev as *mut TOKEN_ELEVATION).cast(), std::mem::size_of::<TOKEN_ELEVATION>() as u32, &mut size) == 0 {
            return true;
        }
        elev.TokenIsElevated != 0 || token_ui_access(token).unwrap_or(true)
    }
}

struct DesktopMouse { original: HDESK, desktop: HDESK, name: String, held: Vec<INPUT> }

impl DesktopMouse {
    fn new() -> Self {
        Self { original: unsafe { GetThreadDesktop(GetCurrentThreadId()) }, desktop: ptr::null_mut(), name: String::new(), held: Vec::new() }
    }

    fn send(&self, events: &[INPUT]) -> Result<(), String> {
        if !send_inputs(events) { return Err(format!("SendInput failed ({})", last_err())); }
        Ok(())
    }

    fn release(&mut self) -> Result<(), String> {
        if !self.held.is_empty() {
            let mut rev = self.held.clone();
            rev.reverse();
            self.send(&rev)?;
            self.held.clear();
        }
        Ok(())
    }

    fn refresh(&mut self) -> Result<(), String> {
        let (desktop, next_name) = open_input_desktop_name(0x1FF).map_err(|e| e.to_string())?;
        unsafe {
            if next_name != self.name {
                let _ = self.release();
                if SetThreadDesktop(desktop) == 0 { CloseDesktop(desktop); return Err(last_err()); }
                if !self.desktop.is_null() { CloseDesktop(self.desktop); }
                self.desktop = desktop;
                self.name = next_name;
                let _ = self.release();
            } else {
                CloseDesktop(desktop);
            }
        }
        Ok(())
    }

    fn is_consent_uac(&self) -> bool {
        if !self.name.eq_ignore_ascii_case("winlogon") { return false; }
        unsafe {
            let mut pid = 0u32;
            GetWindowThreadProcessId(GetForegroundWindow(), &mut pid);
            if pid == 0 || session_id(Some(pid)).ok() != session_id(None).ok() { return false; }
            let proc_h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if proc_h.is_null() { return false; }
            let _g = OwnedHandle(proc_h);
            let (Ok(actual), Ok(sys)) = (image_path(proc_h), system_directory()) else { return false };
            let exp = sys.join("consent.exe");
            actual == fs::canonicalize(&exp).unwrap_or(exp)
        }
    }

    fn allowed(&self) -> bool {
        if self.name.eq_ignore_ascii_case("default") { foreground_elevated() } else { self.is_consent_uac() }
    }

    fn hold_modifiers(&mut self, modifiers: u8) -> Result<(), String> {
        for (bit, &vk) in MODIFIER_VK_CODES.iter().enumerate() {
            if (modifiers & (1 << bit)) != 0 {
                self.held.push(make_key(vk, 0, KEYEVENTF_KEYUP));
                self.send(&[make_key(vk, 0, 0)])?;
            }
        }
        Ok(())
    }

    fn execute(&mut self, data: &[u8]) -> Result<u8, String> {
        let cmd = decode(data).map_err(|e| e.to_string())?;
        self.refresh()?;
        if matches!(cmd, PipeCommand::Ping) { return Ok(HANDLED); }
        if let PipeCommand::Release { modifiers } = cmd {
            self.release()?;
            if modifiers != 0 {
                for (bit, &vk) in MODIFIER_VK_CODES.iter().enumerate() {
                    if (modifiers & (1 << bit)) != 0 { self.held.push(make_key(vk, 0, KEYEVENTF_KEYUP)); }
                }
                self.release()?;
            } else {
                self.send(&[make_mouse(0, 0, 0, MOUSEEVENTF_LEFTUP)])?;
            }
            return Ok(HANDLED);
        }
        let is_default = self.name.eq_ignore_ascii_case("default");
        if is_default && !foreground_elevated() { self.release()?; return Ok(NORMAL); }
        if !is_default && !self.is_consent_uac() { self.release()?; return Ok(FAILED); }

        match cmd {
            PipeCommand::Move { dx, dy } => {
                let (ax, ay) = abs_cursor_after_delta(dx, dy).map_err(|e| e.to_string())?;
                self.send(&[make_mouse(ax, ay, 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK)])?;
            }
            PipeCommand::Scroll { sx, sy } => {
                if sy != 0 { self.send(&[make_mouse(0, 0, (sy as i32) as u32, MOUSEEVENTF_WHEEL)])?; }
                if sx != 0 { self.send(&[make_mouse(0, 0, (sx as i32) as u32, MOUSEEVENTF_HWHEEL)])?; }
            }
            PipeCommand::Drag { pressed } => if pressed {
                if self.held.is_empty() {
                    self.held.push(make_mouse(0, 0, 0, MOUSEEVENTF_LEFTUP));
                    self.send(&[make_mouse(0, 0, 0, MOUSEEVENTF_LEFTDOWN)])?;
                }
            } else { self.release()?; },
            PipeCommand::Click { button, modifiers } => {
                if !self.held.is_empty() { return Ok(FAILED); }
                let (d, u) = if button == 2 { (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP) } else { (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP) };
                let res = (|| -> Result<u8, String> {
                    self.hold_modifiers(modifiers)?;
                    self.refresh()?;
                    if !self.allowed() { return Ok(FAILED); }
                    self.held.push(make_mouse(0, 0, 0, u));
                    self.send(&[make_mouse(0, 0, 0, d), make_mouse(0, 0, 0, u)])?;
                    self.held.pop();
                    Ok(HANDLED)
                })();
                let _ = self.release();
                return res;
            }
            PipeCommand::DoubleClick => {
                if !self.held.is_empty() { return Ok(FAILED); }
                let res = (|| -> Result<u8, String> {
                    for idx in 0..2 {
                        if idx == 1 { thread::sleep(Duration::from_millis(120)); }
                        self.refresh()?;
                        if !self.allowed() { return Ok(FAILED); }
                        self.held.push(make_mouse(0, 0, 0, MOUSEEVENTF_LEFTUP));
                        self.send(&[make_mouse(0, 0, 0, MOUSEEVENTF_LEFTDOWN), make_mouse(0, 0, 0, MOUSEEVENTF_LEFTUP)])?;
                        self.held.pop();
                    }
                    Ok(HANDLED)
                })();
                let _ = self.release();
                return res;
            }
            PipeCommand::Text { text } => {
                if !is_default || !self.held.is_empty() { return Ok(FAILED); }
                let utf16: Vec<u16> = text.encode_utf16().collect();
                let res = (|| -> Result<u8, String> {
                    for chunk in utf16.chunks(64) {
                        self.refresh()?;
                        if !self.name.eq_ignore_ascii_case("default") || !self.allowed() { return Ok(FAILED); }
                        let mut evs = Vec::with_capacity(chunk.len() * 2);
                        for &u in chunk {
                            let (down, up) = (make_key(0, u, KEYEVENTF_UNICODE), make_key(0, u, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
                            self.held.push(up);
                            evs.extend([down, up]);
                        }
                        self.send(&evs)?;
                        self.held.clear();
                    }
                    Ok(HANDLED)
                })();
                let _ = self.release();
                return res;
            }
            PipeCommand::Key { key, modifiers } => {
                if !is_default || !self.held.is_empty() { return Ok(FAILED); }
                let Some((vk, eff_mods)) = resolve_vk(&key, modifiers) else { return Ok(FAILED) };
                let res = (|| -> Result<u8, String> {
                    self.hold_modifiers(eff_mods)?;
                    self.refresh()?;
                    if !self.name.eq_ignore_ascii_case("default") || !self.allowed() { return Ok(FAILED); }
                    self.held.push(make_key(vk, 0, KEYEVENTF_KEYUP));
                    self.send(&[make_key(vk, 0, 0), make_key(vk, 0, KEYEVENTF_KEYUP)])?;
                    self.held.pop();
                    Ok(HANDLED)
                })();
                let _ = self.release();
                return res;
            }
            PipeCommand::Ping | PipeCommand::Release { .. } => unreachable!(),
        }
        Ok(HANDLED)
    }
}

impl Drop for DesktopMouse {
    fn drop(&mut self) {
        let _ = self.release();
        unsafe {
            SetThreadDesktop(self.original);
            if !self.desktop.is_null() { CloseDesktop(self.desktop); }
        }
    }
}

fn authorize_client(pipe: HANDLE, reg: &Registration) -> bool {
    unsafe {
        let mut pid = 0u32;
        if GetNamedPipeClientProcessId(pipe, &mut pid) == 0 || ImpersonateNamedPipeClient(pipe) == 0 { return false; }
        let imp_ok = (|| {
            let mut tok: HANDLE = ptr::null_mut();
            if OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut tok) == 0 { return false; }
            let _g = OwnedHandle(tok);
            token_sid(tok).is_ok_and(|s| s == reg.sid)
        })();
        RevertToSelf();
        if !imp_ok { return false; }
        let proc_h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if proc_h.is_null() { return false; }
        let _g = OwnedHandle(proc_h);
        let Ok(path) = image_path(proc_h) else { return false };
        let exp = PathBuf::from(&reg.client);
        let exp_canon = fs::canonicalize(&exp).unwrap_or(exp);
        session_id(Some(pid)).ok() == session_id(None).ok()
            && process_sid(Some(proc_h)).is_ok_and(|s| s == reg.sid)
            && path.to_string_lossy().eq_ignore_ascii_case(&exp_canon.to_string_lossy())
            && file_sha256(&path).is_ok_and(|d| d == reg.sha256)
    }
}

enum WaitOutcome { IoReady, Shutdown, Timeout }

fn wait_overlapped(pipe: HANDLE, ov: &mut OVERLAPPED, io_ev: HANDLE, stop_h: HANDLE, parent_h: HANDLE, timeout: u32) -> WaitOutcome {
    let handles = [stop_h, parent_h, io_ev];
    let w = unsafe { WaitForMultipleObjects(3, handles.as_ptr(), 0, timeout) };
    if w == WAIT_OBJECT_0 + 2 { WaitOutcome::IoReady }
    else if w == WAIT_TIMEOUT { WaitOutcome::Timeout }
    else {
        unsafe { CancelIoEx(pipe, ov); let mut d = 0u32; GetOverlappedResult(pipe, ov, &mut d, 1); }
        WaitOutcome::Shutdown
    }
}

fn overlapped_read(pipe: HANDLE, buf: &mut [u8], io_ev: HANDLE, stop_h: HANDLE, parent_h: HANDLE, desktop: &mut DesktopMouse) -> Result<Option<usize>, ()> {
    unsafe {
        let mut ov: OVERLAPPED = std::mem::zeroed();
        ov.hEvent = io_ev;
        let mut count = 0u32;
        if ReadFile(pipe, buf.as_mut_ptr(), buf.len() as u32, &mut count, &mut ov) != 0 {
            return Ok((count > 0).then_some(count as usize));
        }
        let err = GetLastError();
        if err == ERROR_BROKEN_PIPE || err != ERROR_IO_PENDING { return Ok(None); }
        loop {
            let timeout = if desktop.held.is_empty() { INFINITE } else { 50 };
            match wait_overlapped(pipe, &mut ov, io_ev, stop_h, parent_h, timeout) {
                WaitOutcome::IoReady => return Ok((GetOverlappedResult(pipe, &ov, &mut count, 0) != 0 && count > 0).then_some(count as usize)),
                WaitOutcome::Timeout => { let _ = desktop.refresh(); }
                WaitOutcome::Shutdown => return Err(()),
            }
        }
    }
}

fn overlapped_write(pipe: HANDLE, data: &[u8], io_ev: HANDLE, stop_h: HANDLE, parent_h: HANDLE) -> bool {
    unsafe {
        let mut ov: OVERLAPPED = std::mem::zeroed();
        ov.hEvent = io_ev;
        let mut count = 0u32;
        if WriteFile(pipe, data.as_ptr(), data.len() as u32, &mut count, &mut ov) != 0 {
            return count as usize == data.len();
        }
        GetLastError() == ERROR_IO_PENDING
            && matches!(wait_overlapped(pipe, &mut ov, io_ev, stop_h, parent_h, 1000), WaitOutcome::IoReady)
            && GetOverlappedResult(pipe, &ov, &mut count, 0) != 0
            && count as usize == data.len()
    }
}

fn run_worker(config_path: &Path, stop_event_name: &str, parent_pid: u32) -> Result<(), String> {
    let reg = load_registration(config_path)?;
    unsafe {
        SetProcessDPIAware();
        let proc_sd = SecurityDescriptorGuard::new(&reg.sid, "0x1000")?;
        SetKernelObjectSecurity(GetCurrentProcess(), DACL_SECURITY_INFORMATION, proc_sd.attrs.lpSecurityDescriptor);
    }
    let open = |h: HANDLE| if h.is_null() { Err(last_err()) } else { Ok(OwnedHandle(h)) };
    let stop_h = open(unsafe { OpenEventW(SYNCHRONIZE, 0, to_wide(stop_event_name).as_ptr()) })?;
    let parent_h = open(unsafe { OpenProcess(SYNCHRONIZE, 0, parent_pid) })?;
    let io_ev = open(unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) })?;

    let p_name = to_wide(&pipe_name(&reg.sid, session_id(None).map_err(|e| e.to_string())?));
    let mut desktop = DesktopMouse::new();
    let (mut first, mut buf) = (true, vec![0u8; MAX_TEXT_PACKET_SIZE]);

    while unsafe { WaitForSingleObject(stop_h.0, 0) != WAIT_OBJECT_0 && WaitForSingleObject(parent_h.0, 0) != WAIT_OBJECT_0 } {
        let sd = SecurityDescriptorGuard::new(&reg.sid, "GRGW")?;
        let mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 };
        let pipe = unsafe { CreateNamedPipeW(p_name.as_ptr(), mode, PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS, 1, 64, 64, 0, &sd.attrs) };
        if pipe == INVALID_HANDLE_VALUE || pipe.is_null() { return Err(last_err()); }
        let _pg = OwnedHandle(pipe);
        first = false;

        let connected = unsafe {
            let mut ov: OVERLAPPED = std::mem::zeroed();
            ov.hEvent = io_ev.0;
            if ConnectNamedPipe(pipe, &mut ov) != 0 || GetLastError() == ERROR_PIPE_CONNECTED { true }
            else if GetLastError() == ERROR_IO_PENDING {
                match wait_overlapped(pipe, &mut ov, io_ev.0, stop_h.0, parent_h.0, INFINITE) {
                    WaitOutcome::IoReady => { let mut d = 0u32; GetOverlappedResult(pipe, &ov, &mut d, 0) != 0 }
                    WaitOutcome::Shutdown => break,
                    WaitOutcome::Timeout => false,
                }
            } else { false }
        };
        if !connected { continue; }

        match overlapped_read(pipe, &mut buf, io_ev.0, stop_h.0, parent_h.0, &mut desktop) {
            Ok(Some(mut n)) if authorize_client(pipe, &reg) => loop {
                let res = desktop.execute(&buf[..n]).unwrap_or(FAILED);
                if !overlapped_write(pipe, &[VERSION, res], io_ev.0, stop_h.0, parent_h.0) { break; }
                match overlapped_read(pipe, &mut buf, io_ev.0, stop_h.0, parent_h.0, &mut desktop) {
                    Ok(Some(next_n)) => n = next_n,
                    Ok(None) => break,
                    Err(()) => { let _ = desktop.release(); unsafe { DisconnectNamedPipe(pipe) }; return Ok(()); }
                }
            },
            Err(()) => break,
            _ => {}
        }
        let _ = desktop.release();
        unsafe { DisconnectNamedPipe(pipe) };
    }
    Ok(())
}
