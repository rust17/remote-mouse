//! Native Windows input backend with foreground-elevation caching and
//! optional Overlapped Named Pipe routing to `RemoteMouseInput.exe` for UAC / admin windows.

use std::io;
use std::ptr;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use windows_input_proto::win::{
    abs_cursor_after_delta, image_path, install_directory, make_key, make_mouse,
    open_input_desktop_name, process_sid, resolve_vk, send_inputs, session_id, to_wide,
    token_ui_access, OwnedHandle,
};
use windows_input_proto::{
    encode, pipe_name, requires_privileged_input, PipeCommand, FAILED, HANDLED, MODIFIER_VK_CODES,
    NORMAL, VERSION,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows_sys::Win32::System::StationsAndDesktops::CloseDesktop;
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, GetCurrentProcessId, GetExitCodeProcess, OpenProcess,
    OpenProcessToken, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
};
use windows_sys::Win32::UI::Shell::{
    ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SEE_MASK_NO_CONSOLE, SHELLEXECUTEINFOW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetCursorInfo, GetForegroundWindow, GetWindowThreadProcessId, CURSORINFO, CURSOR_SHOWING,
    SW_HIDE,
};

use crate::protocol::InputPacket;
use crate::{log_debug, log_warn};

use super::input::InputBackend;

const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;

fn pipe_transfer(pipe: HANDLE, buf: &mut [u8], is_write: bool) -> io::Result<usize> {
    unsafe {
        let event = CreateEventW(ptr::null(), 1, 0, ptr::null());
        if event.is_null() { return Err(io::Error::last_os_error()); }
        let _ev = OwnedHandle(event);
        let mut ov: OVERLAPPED = std::mem::zeroed();
        ov.hEvent = event;
        let mut count = 0u32;
        let ok = if is_write {
            WriteFile(pipe, buf.as_ptr(), buf.len() as u32, &mut count, &mut ov)
        } else {
            ReadFile(pipe, buf.as_mut_ptr(), buf.len() as u32, &mut count, &mut ov)
        };
        if ok == 0 {
            if GetLastError() != ERROR_IO_PENDING { return Err(io::Error::last_os_error()); }
            if WaitForSingleObject(event, 250) != WAIT_OBJECT_0 {
                CancelIoEx(pipe, &ov);
                GetOverlappedResult(pipe, &ov, &mut count, 1);
                return Err(io::Error::new(io::ErrorKind::TimedOut, "Input service timed out"));
            }
            if GetOverlappedResult(pipe, &ov, &mut count, 0) == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(count as usize)
    }
}

struct PipeClient {
    pipe: Option<HANDLE>,
    retry_at: Option<Instant>,
    last_error: Option<String>,
}
unsafe impl Send for PipeClient {}

impl PipeClient {
    fn close(&mut self) {
        if let Some(h) = self.pipe.take() { unsafe { CloseHandle(h) }; }
    }

    fn request(&mut self, cmd: &PipeCommand) -> u8 {
        match self.request_raw(&encode(cmd)) {
            Ok(code) => {
                self.last_error = (code == FAILED).then(|| "Input service rejected command".into());
                code
            }
            Err(err) => {
                let msg = err.to_string();
                if self.last_error.as_deref() != Some(&msg) { log_warn!("UAC input connection failed: {msg}"); }
                self.last_error = Some(msg);
                self.close();
                self.retry_at = Some(Instant::now() + Duration::from_secs(1));
                FAILED
            }
        }
    }

    fn request_raw(&mut self, data: &[u8]) -> io::Result<u8> {
        if self.pipe.is_none() {
            if self.retry_at.is_some_and(|t| Instant::now() < t) { return Ok(FAILED); }
            let (sid, sess) = (process_sid(None)?, session_id(None)?);
            let pipe = unsafe {
                CreateFileW(
                    to_wide(&pipe_name(&sid, sess)).as_ptr(),
                    GENERIC_READ | GENERIC_WRITE, 0, ptr::null(), OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    ptr::null_mut(),
                )
            };
            if pipe == INVALID_HANDLE_VALUE || pipe.is_null() { return Err(io::Error::last_os_error()); }
            self.pipe = Some(pipe);

            let mut server_pid = 0u32;
            if unsafe { GetNamedPipeServerProcessId(pipe, &mut server_pid) } == 0 { return Err(io::Error::last_os_error()); }
            let proc_h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, server_pid) };
            if proc_h.is_null() { return Err(io::Error::last_os_error()); }
            let _pg = OwnedHandle(proc_h);
            let expected_raw = install_directory(&sid)?.join("RemoteMouseInput.exe");
            let expected = std::fs::canonicalize(&expected_raw).unwrap_or(expected_raw);
            if image_path(proc_h)? != expected || session_id(Some(server_pid))? != sess {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "Unexpected input service"));
            }
        }
        let pipe = self.pipe.unwrap();
        let mut send_buf = data.to_vec();
        if pipe_transfer(pipe, &mut send_buf, true)? != data.len() { return Err(io::Error::other("Incomplete input command")); }
        let mut reply = [0u8; 2];
        if pipe_transfer(pipe, &mut reply, false)? != 2 { return Err(io::Error::other("Incomplete input response")); }
        if reply[0] != VERSION || !matches!(reply[1], NORMAL | HANDLED | FAILED) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Incompatible input service"));
        }
        Ok(reply[1])
    }
}

impl Drop for PipeClient { fn drop(&mut self) { self.close(); } }

static SHARED_PIPE: OnceLock<Mutex<PipeClient>> = OnceLock::new();
fn pipe_client() -> &'static Mutex<PipeClient> {
    SHARED_PIPE.get_or_init(|| Mutex::new(PipeClient { pipe: None, retry_at: None, last_error: None }))
}

pub fn ensure_uac_enabled() {
    let Ok(exe) = std::env::current_exe() else { return };
    let is_app = exe.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("remotemouse.exe"));
    let has_helper = exe.parent().is_some_and(|d| d.join("RemoteMouseInput.exe").is_file());
    if !is_app || !has_helper || pipe_client().lock().unwrap().request(&PipeCommand::Ping) == HANDLED { return; }
    if let Err(err) = change_uac(true) { log_warn!("Default UAC mouse setup did not finish: {err}"); }
}

pub fn change_uac(enable: bool) -> io::Result<()> {
    let sid = process_sid(None)?;
    if !enable && !install_directory(&sid)?.exists() { return Ok(()); }
    let exe = std::env::current_exe()?;
    let helper = exe.parent().ok_or_else(|| io::Error::other("Missing executable parent"))?.join("RemoteMouseInput.exe");
    if !helper.exists() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "RemoteMouseInput.exe not found next to RemoteMouse.exe"));
    }
    let params = if enable {
        format!("install --sid \"{sid}\" --client \"{}\"", exe.canonicalize().unwrap_or(exe).display())
    } else {
        format!("remove --sid \"{sid}\"")
    };
    let (verb, file, parameters) = (to_wide("runas"), to_wide(&helper.to_string_lossy()), to_wide(&params));
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NO_CONSOLE;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = parameters.as_ptr();
    info.nShow = SW_HIDE;
    if unsafe { ShellExecuteExW(&mut info) } == 0 { return Err(io::Error::last_os_error()); }
    let _proc = OwnedHandle(info.hProcess);
    if unsafe { WaitForSingleObject(info.hProcess, 60_000) } != WAIT_OBJECT_0 {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "Input service setup has not finished"));
    }
    let mut code = 0u32;
    if unsafe { GetExitCodeProcess(info.hProcess, &mut code) } == 0 { return Err(io::Error::last_os_error()); }
    if code != 0 { return Err(io::Error::other(format!("Input service setup failed ({code})"))); }
    let mut guard = pipe_client().lock().unwrap();
    guard.close();
    guard.retry_at = None;
    Ok(())
}

unsafe fn token_privilege(token: HANDLE) -> Option<(u32, bool)> {
    let mut size = 0u32;
    GetTokenInformation(token, TokenIntegrityLevel, ptr::null_mut(), 0, &mut size);
    if size < std::mem::size_of::<TOKEN_MANDATORY_LABEL>() as u32 { return None; }
    let mut buf = vec![0u8; size as usize];
    if GetTokenInformation(token, TokenIntegrityLevel, buf.as_mut_ptr().cast(), size, &mut size) == 0 { return None; }
    let label = &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL);
    let cnt = (!label.Label.Sid.is_null()).then(|| GetSidSubAuthorityCount(label.Label.Sid))?;
    if cnt.is_null() || *cnt == 0 { return None; }
    let rid = GetSidSubAuthority(label.Label.Sid, (*cnt - 1) as u32);
    if rid.is_null() { return None; }
    Some((*rid, token_ui_access(token)?))
}

fn current_process_privilege() -> Option<(u32, bool)> {
    static SELF_PRIV: OnceLock<Option<(u32, bool)>> = OnceLock::new();
    *SELF_PRIV.get_or_init(|| unsafe {
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 { return None; }
        let _t = OwnedHandle(token);
        token_privilege(token)
    })
}

fn foreground_elevated() -> bool {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(GetForegroundWindow(), &mut pid);
        // Never route input for our own windows (e.g. tray context menu) through the UAC helper.
        if pid == 0 || pid == GetCurrentProcessId() { return false; }
        let proc_h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if proc_h.is_null() { return true; }
        let _p = OwnedHandle(proc_h);
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(proc_h, TOKEN_QUERY, &mut token) == 0 { return true; }
        let _t = OwnedHandle(token);
        let (Some((ci, cu)), Some((ti, tu))) = (current_process_privilege(), token_privilege(token)) else { return true; };
        requires_privileged_input(ci, cu, ti, tu)
    }
}

fn is_protected_desktop() -> bool {
    let Ok((desktop, name)) = open_input_desktop_name(1) else { return true };
    unsafe { CloseDesktop(desktop) };
    !name.eq_ignore_ascii_case("default") || foreground_elevated()
}

pub struct WindowsInput {
    ordinary_drag: bool,
    secure_active: bool,
    cached_hwnd: isize,
    cached_checked_at: Option<Instant>,
    cached_ordinary_ok: bool,
}

impl WindowsInput {
    pub fn new() -> Self {
        Self { ordinary_drag: false, secure_active: false, cached_hwnd: 0, cached_checked_at: None, cached_ordinary_ok: false }
    }

    fn is_protected_cached(&mut self, allow_cache: bool) -> bool {
        let hwnd = unsafe { GetForegroundWindow() } as isize;
        let now = Instant::now();
        if allow_cache && !self.secure_active && self.cached_ordinary_ok && hwnd != 0 && hwnd == self.cached_hwnd
            && self.cached_checked_at.is_some_and(|t| now.duration_since(t) < Duration::from_millis(50))
        {
            return false;
        }
        let protected = is_protected_desktop();
        self.cached_hwnd = hwnd;
        self.cached_checked_at = Some(now);
        self.cached_ordinary_ok = !protected;
        protected
    }

    fn route_if_protected(&mut self, cmd: PipeCommand, allow_cache: bool) -> Option<bool> {
        if !self.is_protected_cached(allow_cache) {
            if self.secure_active && !is_protected_desktop() {
                self.disconnect();
            }
            if let PipeCommand::Drag { pressed } = cmd { self.ordinary_drag = pressed; }
            return None;
        }
        let mut guard = pipe_client().lock().unwrap();
        if self.ordinary_drag {
            if guard.request(&PipeCommand::Release { modifiers: 0 }) != HANDLED { return Some(false); }
            self.ordinary_drag = false;
        }
        self.secure_active = true;
        if let PipeCommand::Text { text } = cmd {
            let mut start = 0;
            while start < text.len() {
                let mut end = (start + 1024).min(text.len());
                while end > start && !text.is_char_boundary(end) { end -= 1; }
                if guard.request(&PipeCommand::Text { text: text[start..end].to_string() }) != HANDLED { return Some(false); }
                start = end;
            }
            return Some(true);
        }
        let res = guard.request(&cmd);
        if res != HANDLED { log_debug!("UAC input returned {res}"); }
        Some(res == HANDLED)
    }

    fn press_with_modifiers(&mut self, mask: u8, action: impl FnOnce() -> bool) -> bool {
        let mut held = Vec::new();
        for (bit, &vk) in MODIFIER_VK_CODES.iter().enumerate() {
            if (mask & (1 << bit)) != 0 && send_inputs(&[make_key(vk, 0, 0)]) { held.push(vk); }
        }
        let ok = action();
        for vk in held.into_iter().rev() { let _ = send_inputs(&[make_key(vk, 0, KEYEVENTF_KEYUP)]); }
        if mask != 0 && is_protected_desktop() {
            self.secure_active = true;
            let _ = pipe_client().lock().unwrap().request(&PipeCommand::Release { modifiers: mask });
        }
        ok
    }
}

impl InputBackend for WindowsInput {
    fn probe_unavailable(&self) -> Option<&'static str> { None }

    fn execute(&mut self, packet: InputPacket) -> bool {
        match packet {
            InputPacket::Move { dx, dy } => {
                if let Some(h) = self.route_if_protected(PipeCommand::Move { dx, dy }, true) { return h; }
                if dx == 0 && dy == 0 { return true; }
                let mut ci: CURSORINFO = unsafe { std::mem::zeroed() };
                ci.cbSize = std::mem::size_of::<CURSORINFO>() as u32;
                let hidden = unsafe { GetCursorInfo(&mut ci) != 0 && (ci.flags & CURSOR_SHOWING) == 0 };
                let Ok((abs_x, abs_y)) = abs_cursor_after_delta(dx, dy) else { return false };
                if hidden { let _ = send_inputs(&[make_mouse(0, 0, 0, MOUSEEVENTF_MOVE)]); }
                send_inputs(&[make_mouse(abs_x, abs_y, 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK)])
            }
            InputPacket::Click { button, modifiers } => {
                if let Some(h) = self.route_if_protected(PipeCommand::Click { button, modifiers }, false) { return h; }
                let (d, u) = if button == 2 { (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP) } else { (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP) };
                self.press_with_modifiers(modifiers, || send_inputs(&[make_mouse(0, 0, 0, d), make_mouse(0, 0, 0, u)]))
            }
            InputPacket::Scroll { sx, sy } => {
                if let Some(h) = self.route_if_protected(PipeCommand::Scroll { sx, sy }, true) { return h; }
                let mut ok = true;
                if sy != 0 { ok &= send_inputs(&[make_mouse(0, 0, (sy as i32) as u32, MOUSEEVENTF_WHEEL)]); }
                if sx != 0 { ok &= send_inputs(&[make_mouse(0, 0, (sx as i32) as u32, MOUSEEVENTF_HWHEEL)]); }
                ok
            }
            InputPacket::Drag { pressed } => {
                if let Some(h) = self.route_if_protected(PipeCommand::Drag { pressed }, false) { return h; }
                send_inputs(&[make_mouse(0, 0, 0, if pressed { MOUSEEVENTF_LEFTDOWN } else { MOUSEEVENTF_LEFTUP })])
            }
            InputPacket::Text { text } => {
                if let Some(h) = self.route_if_protected(PipeCommand::Text { text: text.clone() }, false) { return h; }
                let utf16: Vec<u16> = text.encode_utf16().collect();
                utf16.chunks(64).all(|chunk| {
                    let evs: Vec<_> = chunk.iter().flat_map(|&u| [make_key(0, u, KEYEVENTF_UNICODE), make_key(0, u, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP)]).collect();
                    send_inputs(&evs)
                })
            }
            InputPacket::KeyAction { modifiers, key } => {
                let norm = if key.len() == 1 { key } else { key.to_ascii_lowercase() };
                if let Some(h) = self.route_if_protected(PipeCommand::Key { key: norm.clone(), modifiers }, false) { return h; }
                let Some((vk, eff_mods)) = resolve_vk(&norm, modifiers) else { return false };
                self.press_with_modifiers(eff_mods, || send_inputs(&[make_key(vk, 0, 0), make_key(vk, 0, KEYEVENTF_KEYUP)]))
            }
        }
    }

    fn double_click(&mut self) -> bool {
        if let Some(h) = self.route_if_protected(PipeCommand::DoubleClick, false) { return h; }
        let click = || send_inputs(&[make_mouse(0, 0, 0, MOUSEEVENTF_LEFTDOWN), make_mouse(0, 0, 0, MOUSEEVENTF_LEFTUP)]);
        if !click() { return false; }
        thread::sleep(Duration::from_millis(120));
        click()
    }

    fn media_key(&mut self, key: &str) -> bool {
        self.execute(InputPacket::KeyAction { modifiers: 0, key: key.to_string() })
    }

    fn disconnect(&mut self) {
        let mut guard = pipe_client().lock().unwrap();
        if guard.pipe.is_some() {
            let _ = guard.request(&PipeCommand::Release { modifiers: 0 });
            guard.close();
        }
        self.secure_active = false;
        self.ordinary_drag = false;
    }
}
