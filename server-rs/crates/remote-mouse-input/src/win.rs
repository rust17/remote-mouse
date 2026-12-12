//! Minimal, zero-polling Windows SYSTEM input helper (`RemoteMouseInput.exe`).
//! Supports `install`, `remove`, `service`, and `worker` modes, wire-compatible with
//! `windows-input-proto` VERSION = 3.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use windows_input_proto::{
    decode, identity, is_valid_sid, key_code, pipe_name, sha256_hex, PipeCommand, FAILED, HANDLED,
    MAX_TEXT_PACKET_SIZE, MODIFIER_VK_CODES, NORMAL, VERSION,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_BROKEN_PIPE, ERROR_IO_PENDING,
    ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE, POINT, WAIT_ABANDONED_0, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
};
use windows_sys::Win32::Security::{
    DuplicateTokenEx, GetTokenInformation, RevertToSelf,
    SecurityImpersonation, SetKernelObjectSecurity, SetTokenInformation, TokenElevation,
    TokenPrimary, TokenSessionId, TokenUIAccess, TokenUser, DACL_SECURITY_INFORMATION,
    SECURITY_ATTRIBUTES, TOKEN_ALL_ACCESS, TOKEN_DUPLICATE, TOKEN_ELEVATION, TOKEN_QUERY,
    TOKEN_USER,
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
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ,
    KEY_WOW64_64KEY,
};
use windows_sys::Win32::System::RemoteDesktop::{
    ProcessIdToSessionId, WTSEnumerateSessionsW, WTSFreeMemory, WTSQueryUserToken, WTSActive,
    WTS_SESSION_INFOW,
};
use windows_sys::Win32::System::Services::{
    RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
    SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP,
    SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
    SERVICE_RUNNING, SERVICE_STATUS, SERVICE_STATUS_HANDLE, SERVICE_STOPPED, SERVICE_STOP_PENDING,
    SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop,
    HDESK, UOI_NAME,
};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, CreateProcessAsUserW, GetCurrentProcess, GetCurrentProcessId,
    GetCurrentThread, GetCurrentThreadId, OpenEventW, OpenProcess, OpenProcessToken,
    OpenThreadToken, QueryFullProcessImageNameW, ReleaseMutex, SetEvent,
    TerminateProcess, WaitForMultipleObjects, WaitForSingleObject, CREATE_NO_WINDOW, INFINITE,
    PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, VkKeyScanW, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId, MessageBoxW,
    SetProcessDPIAware, MB_ICONERROR, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN,
};

const SYSTEM_SID: &str = "S-1-5-18";

#[derive(Debug, Clone)]
struct Registration {
    version: u8,
    sid: String,
    client: String,
    sha256: String,
}

impl Registration {
    fn to_json(&self) -> String {
        format!(
            "{{\"version\":{},\"sid\":\"{}\",\"client\":\"{}\",\"sha256\":\"{}\"}}",
            self.version,
            json_escape(&self.sid),
            json_escape(&self.client),
            json_escape(&self.sha256)
        )
    }

    fn parse(text: &str) -> Result<Self, String> {
        let version = extract_json_u8(text, "version")?;
        let sid = extract_json_str(text, "sid")?;
        let client = extract_json_str(text, "client")?;
        let sha256 = extract_json_str(text, "sha256")?;
        Ok(Self {
            version,
            sid,
            client,
            sha256,
        })
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

fn extract_json_u8(json: &str, key: &str) -> Result<u8, String> {
    let needle = format!("\"{key}\"");
    let pos = json.find(&needle).ok_or_else(|| format!("Missing {key}"))?;
    let rest = &json[pos + needle.len()..];
    let colon = rest.find(':').ok_or_else(|| format!("Invalid {key}"))?;
    let after = rest[colon + 1..].trim_start();
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u8>().map_err(|_| format!("Invalid {key}"))
}

fn extract_json_str(json: &str, key: &str) -> Result<String, String> {
    let needle = format!("\"{key}\"");
    let pos = json.find(&needle).ok_or_else(|| format!("Missing {key}"))?;
    let rest = &json[pos + needle.len()..];
    let colon = rest.find(':').ok_or_else(|| format!("Invalid {key}"))?;
    let after = rest[colon + 1..].trim_start();
    let mut chars = after.chars();
    if chars.next() != Some('"') {
        return Err(format!("Expected string for {key}"));
    }
    let mut out = String::new();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Ok(out),
            '\\' => match chars.next() {
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(other) => out.push(other),
                None => return Err(format!("Unterminated escape in {key}")),
            },
            other => out.push(other),
        }
    }
    Err(format!("Unterminated string for {key}"))
}

fn to_wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.0) };
        }
    }
}

struct SecurityDescriptorGuard {
    attrs: SECURITY_ATTRIBUTES,
}

impl SecurityDescriptorGuard {
    fn new(sid: &str, access: &str) -> Result<Self, String> {
        let sddl = to_wide(&format!("D:P(A;;GA;;;SY)(A;;{access};;;{sid})"));
        let mut sd = ptr::null_mut();
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut sd,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(format!(
                "ConvertStringSecurityDescriptor failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(Self {
            attrs: SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd,
                bInheritHandle: 0,
            },
        })
    }
}

impl Drop for SecurityDescriptorGuard {
    fn drop(&mut self) {
        if !self.attrs.lpSecurityDescriptor.is_null() {
            unsafe { LocalFree(self.attrs.lpSecurityDescriptor) };
        }
    }
}

fn token_sid(token: HANDLE) -> Result<String, String> {
    unsafe {
        let mut size = 0u32;
        GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut size);
        let mut buf = vec![0u8; size as usize];
        if GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            size,
            &mut size,
        ) == 0
        {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut wide: *mut u16 = ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut wide) == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let mut len = 0usize;
        while *wide.add(len) != 0 {
            len += 1;
        }
        let s = OsString::from_wide(std::slice::from_raw_parts(wide, len))
            .to_string_lossy()
            .into_owned();
        LocalFree(wide.cast());
        Ok(s)
    }
}

fn process_sid(process: Option<HANDLE>) -> Result<String, String> {
    unsafe {
        let h = process.unwrap_or_else(|| GetCurrentProcess());
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(h, TOKEN_QUERY, &mut token) == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let _guard = OwnedHandle(token);
        token_sid(token)
    }
}

fn session_id(pid: Option<u32>) -> Result<u32, String> {
    let mut sid = 0u32;
    let id = pid.unwrap_or_else(|| unsafe { GetCurrentProcessId() });
    if unsafe { ProcessIdToSessionId(id, &mut sid) } == 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(sid)
}

fn image_path(process: HANDLE) -> Result<PathBuf, String> {
    let mut buf = vec![0u16; 32768];
    let mut len = buf.len() as u32;
    if unsafe { QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut len) } == 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let p = PathBuf::from(OsString::from_wide(&buf[..len as usize]));
    Ok(fs::canonicalize(&p).unwrap_or(p))
}

fn system_directory() -> Result<PathBuf, String> {
    let mut buf = vec![0u16; 4096];
    let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(PathBuf::from(OsString::from_wide(&buf[..len as usize])))
}

fn install_directory(sid: &str) -> Result<PathBuf, String> {
    unsafe {
        let subkey = to_wide(r"SOFTWARE\Microsoft\Windows\CurrentVersion");
        let mut hkey: HKEY = ptr::null_mut();
        let st = RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            0,
            KEY_READ | KEY_WOW64_64KEY,
            &mut hkey,
        );
        if st != 0 {
            return Err(format!("RegOpenKeyExW failed ({st})"));
        }
        let val = to_wide("ProgramFilesDir");
        let mut buf = vec![0u16; 1024];
        let mut bytes = (buf.len() * 2) as u32;
        let q = RegQueryValueExW(
            hkey,
            val.as_ptr(),
            ptr::null(),
            ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut bytes,
        );
        RegCloseKey(hkey);
        if q != 0 {
            return Err(format!("RegQueryValueExW failed ({q})"));
        }
        let trimmed: Vec<u16> = buf[..(bytes as usize / 2)]
            .iter()
            .copied()
            .take_while(|&c| c != 0)
            .collect();
        Ok(PathBuf::from(OsString::from_wide(&trimmed))
            .join("RemoteMouseInput")
            .join(identity(sid)))
    }
}

fn file_sha256(path: &Path) -> Result<String, String> {
    let bytes = fs::read(path).map_err(|e| format!("Read {} failed: {e}", path.display()))?;
    Ok(sha256_hex(&bytes))
}

fn log_line(log_path: &Path, msg: &str) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_path) {
        let _ = writeln!(f, "{msg}");
    }
}

pub fn report_error(err: &str) {
    let args: Vec<String> = std::env::args().collect();
    if matches!(args.get(1).map(String::as_str), Some("install" | "remove")) {
        let text = to_wide(err);
        let title = to_wide("Remote Mouse UAC setup");
        unsafe {
            MessageBoxW(ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_ICONERROR);
        }
    } else {
        eprintln!("RemoteMouseInput failed: {err}");
    }
}

pub fn run_cli() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = args.first().map(String::as_str).ok_or("Missing mode")?;

    let mut sid: Option<String> = None;
    let mut client: Option<String> = None;
    let mut config: Option<PathBuf> = None;
    let mut stop_name: Option<String> = None;
    let mut parent_pid: Option<u32> = None;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--sid" if i + 1 < args.len() => {
                sid = Some(args[i + 1].clone());
                i += 2;
            }
            "--client" if i + 1 < args.len() => {
                client = Some(args[i + 1].clone());
                i += 2;
            }
            "--config" if i + 1 < args.len() => {
                config = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--stop" if i + 1 < args.len() => {
                stop_name = Some(args[i + 1].clone());
                i += 2;
            }
            "--parent" if i + 1 < args.len() => {
                parent_pid = args[i + 1].parse().ok();
                i += 2;
            }
            _ => i += 1,
        }
    }

    match mode {
        "install" => {
            let sid = sid.ok_or("Missing --sid")?;
            let client = client.ok_or("Missing --client")?;
            with_management_lock(&sid, || install(&sid, &client))
        }
        "remove" => {
            let sid = sid.ok_or("Missing --sid")?;
            with_management_lock(&sid, || remove(&sid))
        }
        "service" => {
            if process_sid(None)? != SYSTEM_SID {
                return Err("SYSTEM identity required".into());
            }
            let config_path = config.ok_or("Missing --config")?;
            run_service(&config_path)
        }
        "worker" => {
            if process_sid(None)? != SYSTEM_SID || session_id(None)? == 0 {
                return Err("SYSTEM interactive session required".into());
            }
            let config_path = config.ok_or("Missing --config")?;
            let stop_name = stop_name.ok_or("Missing --stop")?;
            let parent_pid = parent_pid.ok_or("Missing --parent")?;
            run_worker(&config_path, &stop_name, parent_pid)
        }
        _ => Err(format!("Unknown mode: {mode}")),
    }
}

// ---------------------------------------------------------------------------
// Install / Remove (compatible with Python manage.py)
// ---------------------------------------------------------------------------

fn with_management_lock<T>(sid: &str, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let name = to_wide(&format!("Global\\{}-Setup", identity(sid)));
    let mutex = unsafe { CreateMutexW(ptr::null(), 0, name.as_ptr()) };
    if mutex.is_null() {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let _guard = OwnedHandle(mutex);
    let w = unsafe { WaitForSingleObject(mutex, 20_000) };
    if w != WAIT_OBJECT_0 && w != WAIT_ABANDONED_0 {
        return Err("Another input service setup is still running".into());
    }
    let res = f();
    unsafe { ReleaseMutex(mutex) };
    res
}

fn run_sc(args: &[&str], allowed: &[i32]) -> Result<i32, String> {
    let sc = system_directory()?.join("sc.exe");
    let out = Command::new(sc)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("sc.exe failed: {e}"))?;
    let code = out.status.code().unwrap_or(1);
    if code != 0 && !allowed.contains(&code) {
        return Err(format!("Service operation failed ({code})"));
    }
    Ok(code)
}

fn wait_service_stopped(name: &str) -> Result<(), String> {
    let sc = system_directory()?.join("sc.exe");
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        let out = Command::new(&sc)
            .args(["query", name])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&out.stdout);
        if out.status.code() == Some(1060) || text.contains("STOPPED") || text.contains(": 1 ") {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(200));
    }
    Err("Input service did not stop".into())
}

fn replace_executable(src: &Path, dst: &Path) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if dst.exists() {
            let _ = fs::remove_file(dst);
        }
        match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(e) if Instant::now() < deadline => {
                let _ = e;
                thread::sleep(Duration::from_millis(200));
            }
            Err(e) => return Err(format!("Replace executable failed: {e}")),
        }
    }
}

fn install(sid: &str, client_arg: &str) -> Result<(), String> {
    if !is_valid_sid(sid) {
        return Err("Expected a user SID".into());
    }
    let client_path = fs::canonicalize(client_arg)
        .map_err(|e| format!("Client executable not found: {e}"))?;
    let file_name = client_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    if !file_name.eq_ignore_ascii_case("remotemouse.exe") {
        return Err("Unexpected client executable".into());
    }

    let dir = install_directory(sid)?;
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

    let icacls = system_directory()?.join("icacls.exe");
    let status = Command::new(icacls)
        .args([
            dir.to_string_lossy().as_ref(),
            "/inheritance:r",
            "/grant:r",
            "*S-1-5-18:(OI)(CI)F",
            "*S-1-5-32-544:(OI)(CI)F",
            &format!("*{sid}:(OI)(CI)RX"),
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map_err(|e| format!("icacls failed: {e}"))?;
    if !status.success() {
        return Err("Failed to secure install directory".into());
    }

    let svc_name = identity(sid);
    let existed = run_sc(&["query", &svc_name], &[1060])? == 0;
    if existed {
        run_sc(&["stop", &svc_name], &[1062])?;
        wait_service_stopped(&svc_name)?;
    }

    let executable = dir.join("RemoteMouseInput.exe");
    let config_path = dir.join("registration.json");
    let staged = dir.join("update.exe");
    let current_exe = std::env::current_exe().map_err(|e| e.to_string())?;
    fs::copy(&current_exe, &staged).map_err(|e| e.to_string())?;
    replace_executable(&staged, &executable)?;

    let reg = Registration {
        version: VERSION,
        sid: sid.to_string(),
        client: client_path.to_string_lossy().into_owned(),
        sha256: file_sha256(&client_path)?,
    };
    fs::write(&config_path, reg.to_json()).map_err(|e| e.to_string())?;

    let bin_path = format!(
        "\"{}\" service --config \"{}\"",
        executable.display(),
        config_path.display()
    );
    let action = if existed { "config" } else { "create" };
    run_sc(
        &[
            action,
            &svc_name,
            "binPath=",
            &bin_path,
            "start=",
            "auto",
            "obj=",
            "LocalSystem",
            "DisplayName=",
            "Remote Mouse UAC Input",
        ],
        &[],
    )?;
    run_sc(&["start", &svc_name], &[])?;
    Ok(())
}

fn remove(sid: &str) -> Result<(), String> {
    if !is_valid_sid(sid) {
        return Err("Expected a user SID".into());
    }
    let svc_name = identity(sid);
    if run_sc(&["query", &svc_name], &[1060])? == 0 {
        run_sc(&["stop", &svc_name], &[1062])?;
        wait_service_stopped(&svc_name)?;
        run_sc(&["delete", &svc_name], &[])?;
    }
    let dir = install_directory(sid)?;
    if dir.exists() {
        let deadline = Instant::now() + Duration::from_secs(15);
        while let Err(e) = fs::remove_dir_all(&dir) {
            if Instant::now() >= deadline {
                return Err(e.to_string());
            }
            thread::sleep(Duration::from_millis(200));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Event-driven SCM Service (Session 0, 0 wakeups/sec when idle)
// ---------------------------------------------------------------------------

struct ServiceContext {
    config_path: PathBuf,
    reg: Registration,
    stop_event: HANDLE,
    session_event: HANDLE,
}

unsafe impl Send for ServiceContext {}
unsafe impl Sync for ServiceContext {}

static SERVICE_CTX: OnceLock<ServiceContext> = OnceLock::new();

fn active_user_sessions(target_sid: &str) -> HashSet<u32> {
    let mut result = HashSet::new();
    unsafe {
        let mut sessions_ptr: *mut WTS_SESSION_INFOW = ptr::null_mut();
        let mut count = 0u32;
        if WTSEnumerateSessionsW(ptr::null_mut(), 0, 1, &mut sessions_ptr, &mut count) == 0 {
            return result;
        }
        let entries = std::slice::from_raw_parts(sessions_ptr, count as usize);
        for entry in entries {
            if entry.SessionId == 0 || entry.State != WTSActive {
                continue;
            }
            let mut token: HANDLE = ptr::null_mut();
            if WTSQueryUserToken(entry.SessionId, &mut token) != 0 {
                let _guard = OwnedHandle(token);
                if token_sid(token).is_ok_and(|s| s == target_sid) {
                    result.insert(entry.SessionId);
                }
            }
        }
        WTSFreeMemory(sessions_ptr.cast());
    }
    result
}

fn launch_session_worker(
    target_session: u32,
    config_path: &Path,
    sid: &str,
) -> Result<(HANDLE, HANDLE), String> {
    let event_name = format!(
        "Global\\RemoteMouseStop-{}-{target_session}",
        unsafe { GetCurrentProcessId() }
    );
    let wide_event = to_wide(&event_name);
    let sd_sys = SecurityDescriptorGuard::new(SYSTEM_SID, "GA")?;
    let stop_event = unsafe { CreateEventW(&sd_sys.attrs, 1, 0, wide_event.as_ptr()) };
    if stop_event.is_null() {
        return Err(std::io::Error::last_os_error().to_string());
    }

    let result = (|| -> Result<HANDLE, String> {
        unsafe {
            let mut source: HANDLE = ptr::null_mut();
            if OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_QUERY | TOKEN_DUPLICATE | 0x0001, // TOKEN_ASSIGN_PRIMARY
                &mut source,
            ) == 0
            {
                return Err(std::io::Error::last_os_error().to_string());
            }
            let _src_guard = OwnedHandle(source);

            let mut primary: HANDLE = ptr::null_mut();
            if DuplicateTokenEx(
                source,
                TOKEN_ALL_ACCESS,
                ptr::null(),
                SecurityImpersonation,
                TokenPrimary,
                &mut primary,
            ) == 0
            {
                return Err(std::io::Error::last_os_error().to_string());
            }
            let _prim_guard = OwnedHandle(primary);

            let sess_val = target_session;
            if SetTokenInformation(
                primary,
                TokenSessionId,
                (&sess_val as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            ) == 0
            {
                return Err(std::io::Error::last_os_error().to_string());
            }

            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let exe_wide = to_wide(&exe.to_string_lossy());
            let mut cmd_wide = to_wide(&format!(
                "\"{}\" worker --config \"{}\" --stop \"{}\" --parent {}",
                exe.display(),
                config_path.display(),
                event_name,
                GetCurrentProcessId()
            ));
            let mut desktop_wide = to_wide("winsta0\\default");
            let cwd_wide = to_wide(
                &config_path
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .to_string_lossy(),
            );

            let mut si: STARTUPINFOW = std::mem::zeroed();
            si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
            si.lpDesktop = desktop_wide.as_mut_ptr();
            let mut pi: PROCESS_INFORMATION = std::mem::zeroed();

            // Allow client user to query worker image path via PROCESS_QUERY_LIMITED_INFORMATION.
            let proc_sd = SecurityDescriptorGuard::new(sid, "0x1000")?;
            if CreateProcessAsUserW(
                primary,
                exe_wide.as_ptr(),
                cmd_wide.as_mut_ptr(),
                &proc_sd.attrs,
                ptr::null(),
                0,
                CREATE_NO_WINDOW,
                ptr::null(),
                cwd_wide.as_ptr(),
                &si,
                &mut pi,
            ) == 0
            {
                return Err(std::io::Error::last_os_error().to_string());
            }
            CloseHandle(pi.hThread);
            Ok(pi.hProcess)
        }
    })();

    match result {
        Ok(proc_handle) => Ok((proc_handle, stop_event)),
        Err(e) => {
            unsafe { CloseHandle(stop_event) };
            Err(e)
        }
    }
}

fn stop_session_worker(proc_handle: HANDLE, stop_event: HANDLE) {
    unsafe {
        SetEvent(stop_event);
        if WaitForSingleObject(proc_handle, 5000) != WAIT_OBJECT_0 {
            TerminateProcess(proc_handle, 1);
            WaitForSingleObject(proc_handle, 1000);
        }
        CloseHandle(stop_event);
        CloseHandle(proc_handle);
    }
}

unsafe extern "system" fn service_ctrl_handler(
    control: u32,
    _event_type: u32,
    _event_data: *mut std::ffi::c_void,
    _context: *mut std::ffi::c_void,
) -> u32 {
    if let Some(ctx) = SERVICE_CTX.get() {
        match control {
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
                SetEvent(ctx.stop_event);
            }
            SERVICE_CONTROL_SESSIONCHANGE => {
                SetEvent(ctx.session_event);
            }
            _ => {}
        }
    }
    0
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
    let Some(ctx) = SERVICE_CTX.get() else {
        return;
    };
    let name_wide = to_wide(&identity(&ctx.reg.sid));
    let status_handle: SERVICE_STATUS_HANDLE =
        RegisterServiceCtrlHandlerExW(name_wide.as_ptr(), Some(service_ctrl_handler), ptr::null_mut());
    if status_handle.is_null() {
        return;
    }

    let mut status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: SERVICE_RUNNING,
        dwControlsAccepted: SERVICE_ACCEPT_STOP
            | SERVICE_ACCEPT_SHUTDOWN
            | SERVICE_ACCEPT_SESSIONCHANGE,
        dwWin32ExitCode: 0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: 0,
    };
    SetServiceStatus(status_handle, &status);

    let log_path = ctx
        .config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("service-0.log");

    let mut workers: HashMap<u32, (HANDLE, HANDLE)> = HashMap::new();

    loop {
        if WaitForSingleObject(ctx.stop_event, 0) == WAIT_OBJECT_0 {
            break;
        }
        let active = active_user_sessions(&ctx.reg.sid);
        let stale: Vec<u32> = workers
            .iter()
            .filter(|(sess, (proc_h, _))| {
                !active.contains(sess) || WaitForSingleObject(*proc_h, 0) == WAIT_OBJECT_0
            })
            .map(|(sess, _)| *sess)
            .collect();
        for sess in stale {
            if let Some((p, e)) = workers.remove(&sess) {
                stop_session_worker(p, e);
            }
        }
        for sess in active {
            if !workers.contains_key(&sess) {
                match launch_session_worker(sess, &ctx.config_path, &ctx.reg.sid) {
                    Ok(pair) => {
                        workers.insert(sess, pair);
                    }
                    Err(err) => {
                        log_line(&log_path, &format!("launch worker session {sess} failed: {err}"));
                    }
                }
            }
        }

        // Pure kernel-blocking wait: wake ONLY on stop, session change, or worker exit!
        let mut wait_handles = Vec::with_capacity(2 + workers.len());
        wait_handles.push(ctx.stop_event);
        wait_handles.push(ctx.session_event);
        for (proc_h, _) in workers.values() {
            wait_handles.push(*proc_h);
        }
        WaitForMultipleObjects(
            wait_handles.len() as u32,
            wait_handles.as_ptr(),
            0,
            INFINITE,
        );
    }

    status.dwCurrentState = SERVICE_STOP_PENDING;
    status.dwControlsAccepted = 0;
    status.dwWaitHint = 15_000;
    SetServiceStatus(status_handle, &status);

    for (_, (p, e)) in workers.drain() {
        stop_session_worker(p, e);
    }

    status.dwCurrentState = SERVICE_STOPPED;
    status.dwWaitHint = 0;
    SetServiceStatus(status_handle, &status);
}

fn run_service(config_path: &Path) -> Result<(), String> {
    let text = fs::read_to_string(config_path).map_err(|e| e.to_string())?;
    let reg = Registration::parse(&text)?;
    if reg.version != VERSION {
        return Err("Incompatible service registration".into());
    }
    let stop_event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    let session_event = unsafe { CreateEventW(ptr::null(), 0, 0, ptr::null()) }; // auto-reset
    if stop_event.is_null() || session_event.is_null() {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let _ = SERVICE_CTX.set(ServiceContext {
        config_path: config_path.to_path_buf(),
        reg: reg.clone(),
        stop_event,
        session_event,
    });

    let mut svc_name = to_wide(&identity(&reg.sid));
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: svc_name.as_mut_ptr(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: ptr::null_mut(),
            lpServiceProc: None,
        },
    ];
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Zero-polling Interactive Session Worker (Overlapped Named Pipe + WaitForMultipleObjects)
// ---------------------------------------------------------------------------

fn make_mouse(dx: i32, dy: i32, data: u32, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn make_key(vk: u16, scan: u16, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn foreground_elevated() -> bool {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(GetForegroundWindow(), &mut pid);
        if pid == 0 {
            return false;
        }
        let proc_h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if proc_h.is_null() {
            return true;
        }
        let _proc = OwnedHandle(proc_h);
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(proc_h, TOKEN_QUERY, &mut token) == 0 {
            return true;
        }
        let _tok = OwnedHandle(token);
        let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut size = 0u32;
        if GetTokenInformation(
            token,
            TokenElevation,
            (&mut elev as *mut TOKEN_ELEVATION).cast(),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut size,
        ) == 0
        {
            return true;
        }
        if elev.TokenIsElevated != 0 {
            return true;
        }
        let mut ui_access = 0u32;
        let mut ui_size = 0u32;
        if GetTokenInformation(
            token,
            TokenUIAccess,
            (&mut ui_access as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
            &mut ui_size,
        ) == 0
        {
            return true;
        }
        ui_access != 0
    }
}

struct DesktopMouse {
    original: HDESK,
    desktop: HDESK,
    name: String,
    held: Vec<INPUT>,
}

impl DesktopMouse {
    fn new() -> Self {
        let original = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
        Self {
            original,
            desktop: ptr::null_mut(),
            name: String::new(),
            held: Vec::new(),
        }
    }

    fn send(&self, events: &[INPUT]) -> Result<(), String> {
        if events.is_empty() {
            return Ok(());
        }
        let sent = unsafe {
            SendInput(
                events.len() as u32,
                events.as_ptr(),
                std::mem::size_of::<INPUT>() as i32,
            )
        };
        if sent as usize != events.len() {
            return Err(format!(
                "SendInput failed ({})",
                std::io::Error::last_os_error()
            ));
        }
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
        unsafe {
            let desktop = OpenInputDesktop(0, 0, 0x1FF);
            if desktop.is_null() {
                return Err(std::io::Error::last_os_error().to_string());
            }
            let mut buf = [0u16; 64];
            let mut needed = 0u32;
            let ok = GetUserObjectInformationW(
                desktop as _,
                UOI_NAME as i32,
                buf.as_mut_ptr().cast(),
                (buf.len() * 2) as u32,
                &mut needed,
            );
            if ok == 0 {
                CloseDesktop(desktop);
                return Err(std::io::Error::last_os_error().to_string());
            }
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            let next_name = OsString::from_wide(&buf[..len])
                .to_string_lossy()
                .into_owned();
            if next_name != self.name {
                let _ = self.release();
                if SetThreadDesktop(desktop) == 0 {
                    CloseDesktop(desktop);
                    return Err(std::io::Error::last_os_error().to_string());
                }
                if !self.desktop.is_null() {
                    CloseDesktop(self.desktop);
                }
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
        if !self.name.eq_ignore_ascii_case("winlogon") {
            return false;
        }
        unsafe {
            let mut pid = 0u32;
            GetWindowThreadProcessId(GetForegroundWindow(), &mut pid);
            if pid == 0 || session_id(Some(pid)).ok() != session_id(None).ok() {
                return false;
            }
            let proc_h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if proc_h.is_null() {
                return false;
            }
            let _guard = OwnedHandle(proc_h);
            let Ok(actual) = image_path(proc_h) else {
                return false;
            };
            let Ok(sys_dir) = system_directory() else {
                return false;
            };
            let expected = sys_dir.join("consent.exe");
            actual == fs::canonicalize(&expected).unwrap_or(expected)
        }
    }

    fn allowed(&self) -> bool {
        if self.name.eq_ignore_ascii_case("default") {
            foreground_elevated()
        } else {
            self.is_consent_uac()
        }
    }

    fn execute(&mut self, data: &[u8]) -> Result<u8, String> {
        let cmd = decode(data).map_err(|e| e.to_string())?;
        self.refresh()?;

        if matches!(cmd, PipeCommand::Ping) {
            return Ok(HANDLED);
        }
        if let PipeCommand::Release { modifiers } = cmd {
            self.release()?;
            if modifiers != 0 {
                for (bit, &vk) in MODIFIER_VK_CODES.iter().enumerate() {
                    if (modifiers & (1 << bit)) != 0 {
                        self.held.push(make_key(vk, 0, KEYEVENTF_KEYUP));
                    }
                }
                self.release()?;
            } else {
                self.send(&[make_mouse(0, 0, 0, MOUSEEVENTF_LEFTUP)])?;
            }
            return Ok(HANDLED);
        }

        if self.name.eq_ignore_ascii_case("default") {
            if !foreground_elevated() {
                self.release()?;
                return Ok(NORMAL);
            }
        } else if !self.is_consent_uac() {
            self.release()?;
            return Ok(FAILED);
        }

        match cmd {
            PipeCommand::Move { dx, dy } => {
                let mut pt = POINT { x: 0, y: 0 };
                if unsafe { GetCursorPos(&mut pt) } == 0 {
                    return Err(std::io::Error::last_os_error().to_string());
                }
                let left = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
                let top = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
                let width = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) }.max(2);
                let height = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) }.max(2);
                let px = (pt.x + dx as i32 - left).clamp(0, width - 1);
                let py = (pt.y + dy as i32 - top).clamp(0, height - 1);
                self.send(&[make_mouse(
                    (px * 65535 + (width - 1) / 2) / (width - 1),
                    (py * 65535 + (height - 1) / 2) / (height - 1),
                    0,
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                )])?;
            }
            PipeCommand::Scroll { sx, sy } => {
                if sy != 0 {
                    self.send(&[make_mouse(0, 0, (sy as i32) as u32, MOUSEEVENTF_WHEEL)])?;
                }
                if sx != 0 {
                    self.send(&[make_mouse(0, 0, (sx as i32) as u32, MOUSEEVENTF_HWHEEL)])?;
                }
            }
            PipeCommand::Drag { pressed } => {
                if pressed {
                    if self.held.is_empty() {
                        self.held.push(make_mouse(0, 0, 0, MOUSEEVENTF_LEFTUP));
                        self.send(&[make_mouse(0, 0, 0, MOUSEEVENTF_LEFTDOWN)])?;
                    }
                } else {
                    self.release()?;
                }
            }
            PipeCommand::Click { button, modifiers } => {
                if !self.held.is_empty() {
                    return Ok(FAILED);
                }
                let (down, up) = if button == 2 {
                    (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP)
                } else {
                    (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP)
                };
                let res = (|| -> Result<u8, String> {
                    for (bit, &vk) in MODIFIER_VK_CODES.iter().enumerate() {
                        if (modifiers & (1 << bit)) != 0 {
                            self.held.push(make_key(vk, 0, KEYEVENTF_KEYUP));
                            self.send(&[make_key(vk, 0, 0)])?;
                        }
                    }
                    self.refresh()?;
                    if !self.allowed() {
                        return Ok(FAILED);
                    }
                    self.held.push(make_mouse(0, 0, 0, up));
                    self.send(&[make_mouse(0, 0, 0, down), make_mouse(0, 0, 0, up)])?;
                    self.held.pop();
                    Ok(HANDLED)
                })();
                let _ = self.release();
                return res;
            }
            PipeCommand::DoubleClick => {
                if !self.held.is_empty() {
                    return Ok(FAILED);
                }
                let res = (|| -> Result<u8, String> {
                    for idx in 0..2 {
                        if idx == 1 {
                            thread::sleep(Duration::from_millis(120));
                        }
                        self.refresh()?;
                        if !self.allowed() {
                            return Ok(FAILED);
                        }
                        self.held.push(make_mouse(0, 0, 0, MOUSEEVENTF_LEFTUP));
                        self.send(&[
                            make_mouse(0, 0, 0, MOUSEEVENTF_LEFTDOWN),
                            make_mouse(0, 0, 0, MOUSEEVENTF_LEFTUP),
                        ])?;
                        self.held.pop();
                    }
                    Ok(HANDLED)
                })();
                let _ = self.release();
                return res;
            }
            PipeCommand::Text { text } => {
                if !self.name.eq_ignore_ascii_case("default") || !self.held.is_empty() {
                    return Ok(FAILED);
                }
                let utf16: Vec<u16> = text.encode_utf16().collect();
                let res = (|| -> Result<u8, String> {
                    for chunk in utf16.chunks(64) {
                        self.refresh()?;
                        if !self.name.eq_ignore_ascii_case("default") || !self.allowed() {
                            return Ok(FAILED);
                        }
                        let mut events = Vec::with_capacity(chunk.len() * 2);
                        for &u in chunk {
                            let down = make_key(0, u, KEYEVENTF_UNICODE);
                            let up = make_key(0, u, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP);
                            self.held.push(up);
                            events.push(down);
                            events.push(up);
                        }
                        self.send(&events)?;
                        self.held.clear();
                    }
                    Ok(HANDLED)
                })();
                let _ = self.release();
                return res;
            }
            PipeCommand::Key { key, mut modifiers } => {
                if !self.name.eq_ignore_ascii_case("default") || !self.held.is_empty() {
                    return Ok(FAILED);
                }
                let key_str = if key == "select_all" {
                    modifiers |= 1;
                    "a"
                } else {
                    key.as_str()
                };
                let vk = if let Some(code) = key_code(key_str) {
                    code
                } else if key_str.chars().count() == 1 {
                    let ch = key_str.encode_utf16().next().unwrap_or(0);
                    let scan = unsafe { VkKeyScanW(ch) };
                    if scan == -1 {
                        return Ok(FAILED);
                    }
                    modifiers |= ((scan >> 8) & 0x07) as u8;
                    (scan & 0xFF) as u16
                } else {
                    return Ok(FAILED);
                };
                let res = (|| -> Result<u8, String> {
                    for (bit, &m_vk) in MODIFIER_VK_CODES.iter().enumerate() {
                        if (modifiers & (1 << bit)) != 0 {
                            self.held.push(make_key(m_vk, 0, KEYEVENTF_KEYUP));
                            self.send(&[make_key(m_vk, 0, 0)])?;
                        }
                    }
                    self.refresh()?;
                    if !self.name.eq_ignore_ascii_case("default") || !self.allowed() {
                        return Ok(FAILED);
                    }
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

    fn close(&mut self) {
        let _ = self.release();
        unsafe {
            SetThreadDesktop(self.original);
            if !self.desktop.is_null() {
                CloseDesktop(self.desktop);
                self.desktop = ptr::null_mut();
            }
        }
    }
}

impl Drop for DesktopMouse {
    fn drop(&mut self) {
        self.close();
    }
}

fn authorize_client(pipe: HANDLE, reg: &Registration) -> bool {
    unsafe {
        let mut pid = 0u32;
        if GetNamedPipeClientProcessId(pipe, &mut pid) == 0 {
            return false;
        }
        if ImpersonateNamedPipeClient(pipe) == 0 {
            return false;
        }
        let imp_ok = (|| -> bool {
            let mut tok: HANDLE = ptr::null_mut();
            if OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut tok) == 0 {
                return false;
            }
            let _guard = OwnedHandle(tok);
            token_sid(tok).is_ok_and(|s| s == reg.sid)
        })();
        RevertToSelf();
        if !imp_ok {
            return false;
        }
        let proc_h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if proc_h.is_null() {
            return false;
        }
        let _guard = OwnedHandle(proc_h);
        let Ok(path) = image_path(proc_h) else {
            return false;
        };
        let expected = PathBuf::from(&reg.client);
        let expected_canon = fs::canonicalize(&expected).unwrap_or(expected);
        session_id(Some(pid)).ok() == session_id(None).ok()
            && process_sid(Some(proc_h)).is_ok_and(|s| s == reg.sid)
            && path.to_string_lossy().eq_ignore_ascii_case(&expected_canon.to_string_lossy())
            && file_sha256(&path).is_ok_and(|d| d == reg.sha256)
    }
}

enum WaitOutcome {
    IoReady,
    Shutdown,
    Timeout,
}

fn wait_overlapped(
    pipe: HANDLE,
    ov: &mut OVERLAPPED,
    io_event: HANDLE,
    stop_handle: HANDLE,
    parent_handle: HANDLE,
    timeout_ms: u32,
) -> WaitOutcome {
    let handles = [stop_handle, parent_handle, io_event];
    let w = unsafe { WaitForMultipleObjects(3, handles.as_ptr(), 0, timeout_ms) };
    if w == WAIT_OBJECT_0 + 2 {
        WaitOutcome::IoReady
    } else if w == WAIT_TIMEOUT {
        WaitOutcome::Timeout
    } else {
        unsafe {
            CancelIoEx(pipe, ov);
            let mut dummy = 0u32;
            GetOverlappedResult(pipe, ov, &mut dummy, 1);
        }
        WaitOutcome::Shutdown
    }
}

fn overlapped_read(
    pipe: HANDLE,
    buf: &mut [u8],
    io_event: HANDLE,
    stop_handle: HANDLE,
    parent_handle: HANDLE,
    desktop: &mut DesktopMouse,
) -> Result<Option<usize>, ()> {
    unsafe {
        let mut ov: OVERLAPPED = std::mem::zeroed();
        ov.hEvent = io_event;
        let mut count = 0u32;
        let ok = ReadFile(pipe, buf.as_mut_ptr(), buf.len() as u32, &mut count, &mut ov);
        if ok != 0 {
            return Ok(if count == 0 { None } else { Some(count as usize) });
        }
        let err = GetLastError();
        if err == ERROR_BROKEN_PIPE {
            return Ok(None);
        }
        if err != ERROR_IO_PENDING {
            return Ok(None);
        }
        loop {
            // Pure INFINITE block when idle; 50ms check only while a mouse/key drag is held.
            let timeout = if desktop.held.is_empty() { INFINITE } else { 50 };
            match wait_overlapped(pipe, &mut ov, io_event, stop_handle, parent_handle, timeout) {
                WaitOutcome::IoReady => {
                    if GetOverlappedResult(pipe, &ov, &mut count, 0) == 0 || count == 0 {
                        return Ok(None);
                    }
                    return Ok(Some(count as usize));
                }
                WaitOutcome::Timeout => {
                    let _ = desktop.refresh();
                }
                WaitOutcome::Shutdown => return Err(()),
            }
        }
    }
}

fn overlapped_write(
    pipe: HANDLE,
    data: &[u8],
    io_event: HANDLE,
    stop_handle: HANDLE,
    parent_handle: HANDLE,
) -> bool {
    unsafe {
        let mut ov: OVERLAPPED = std::mem::zeroed();
        ov.hEvent = io_event;
        let mut count = 0u32;
        let ok = WriteFile(pipe, data.as_ptr(), data.len() as u32, &mut count, &mut ov);
        if ok != 0 {
            return count as usize == data.len();
        }
        if GetLastError() != ERROR_IO_PENDING {
            return false;
        }
        matches!(
            wait_overlapped(pipe, &mut ov, io_event, stop_handle, parent_handle, 1000),
            WaitOutcome::IoReady
        ) && GetOverlappedResult(pipe, &ov, &mut count, 0) != 0
            && count as usize == data.len()
    }
}

fn run_worker(config_path: &Path, stop_event_name: &str, parent_pid: u32) -> Result<(), String> {
    let text = fs::read_to_string(config_path).map_err(|e| e.to_string())?;
    let reg = Registration::parse(&text)?;
    if reg.version != VERSION {
        return Err("Incompatible service registration".into());
    }

    unsafe {
        SetProcessDPIAware();
        let proc_sd = SecurityDescriptorGuard::new(&reg.sid, "0x1000")?;
        SetKernelObjectSecurity(
            GetCurrentProcess(),
            DACL_SECURITY_INFORMATION,
            proc_sd.attrs.lpSecurityDescriptor,
        );
    }

    let stop_wide = to_wide(stop_event_name);
    let stop_handle = unsafe { OpenEventW(SYNCHRONIZE, 0, stop_wide.as_ptr()) };
    if stop_handle.is_null() {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let _stop_guard = OwnedHandle(stop_handle);

    let parent_handle = unsafe { OpenProcess(SYNCHRONIZE, 0, parent_pid) };
    if parent_handle.is_null() {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let _parent_guard = OwnedHandle(parent_handle);

    let io_event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    if io_event.is_null() {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let _io_guard = OwnedHandle(io_event);

    let p_name = to_wide(&pipe_name(&reg.sid, session_id(None)?));
    let mut desktop = DesktopMouse::new();
    let mut first = true;
    let mut buf = vec![0u8; MAX_TEXT_PACKET_SIZE];

    loop {
        if unsafe { WaitForSingleObject(stop_handle, 0) } == WAIT_OBJECT_0
            || unsafe { WaitForSingleObject(parent_handle, 0) } == WAIT_OBJECT_0
        {
            break;
        }

        let sd = SecurityDescriptorGuard::new(&reg.sid, "GRGW")?;
        let open_mode = PIPE_ACCESS_DUPLEX
            | FILE_FLAG_OVERLAPPED
            | if first {
                FILE_FLAG_FIRST_PIPE_INSTANCE
            } else {
                0
            };
        let pipe = unsafe {
            CreateNamedPipeW(
                p_name.as_ptr(),
                open_mode,
                PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                64,
                64,
                0,
                &sd.attrs,
            )
        };
        if pipe == INVALID_HANDLE_VALUE || pipe.is_null() {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let _pipe_guard = OwnedHandle(pipe);
        first = false;

        // Wait for a client to connect (INFINITE kernel block = 0 idle CPU!).
        let connected = unsafe {
            let mut ov: OVERLAPPED = std::mem::zeroed();
            ov.hEvent = io_event;
            if ConnectNamedPipe(pipe, &mut ov) != 0 {
                true
            } else {
                match GetLastError() {
                    ERROR_PIPE_CONNECTED => true,
                    ERROR_IO_PENDING => match wait_overlapped(
                        pipe,
                        &mut ov,
                        io_event,
                        stop_handle,
                        parent_handle,
                        INFINITE,
                    ) {
                        WaitOutcome::IoReady => {
                            let mut dummy = 0u32;
                            GetOverlappedResult(pipe, &ov, &mut dummy, 0) != 0
                        }
                        WaitOutcome::Shutdown => break,
                        WaitOutcome::Timeout => false,
                    },
                    _ => false,
                }
            }
        };
        if !connected {
            continue;
        }

        // First read enables client impersonation & authorization.
        match overlapped_read(pipe, &mut buf, io_event, stop_handle, parent_handle, &mut desktop) {
            Ok(Some(mut n)) => {
                if authorize_client(pipe, &reg) {
                    loop {
                        let result = desktop.execute(&buf[..n]).unwrap_or(FAILED);
                        if !overlapped_write(
                            pipe,
                            &[VERSION, result],
                            io_event,
                            stop_handle,
                            parent_handle,
                        ) {
                            break;
                        }
                        match overlapped_read(
                            pipe,
                            &mut buf,
                            io_event,
                            stop_handle,
                            parent_handle,
                            &mut desktop,
                        ) {
                            Ok(Some(next_n)) => n = next_n,
                            Ok(None) => break,
                            Err(()) => {
                                let _ = desktop.release();
                                unsafe { DisconnectNamedPipe(pipe) };
                                return Ok(());
                            }
                        }
                    }
                }
            }
            Ok(None) => {}
            Err(()) => break,
        }

        let _ = desktop.release();
        unsafe { DisconnectNamedPipe(pipe) };
    }

    Ok(())
}
