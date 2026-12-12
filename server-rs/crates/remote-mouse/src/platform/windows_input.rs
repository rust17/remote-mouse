//! Native Windows input backend with fast foreground-elevation caching and
//! optional bounded Overlapped Named Pipe routing to `RemoteMouseInput.exe` for UAC / admin windows.

use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::ptr;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use windows_input_proto::{
    encode, identity, key_code, pipe_name, requires_privileged_input, PipeCommand, FAILED, HANDLED,
    MODIFIER_VK_CODES, NORMAL, VERSION,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE, POINT, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
    TokenUIAccess, TokenUser, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ,
    KEY_WOW64_64KEY,
};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, GetCurrentProcessId, GetExitCodeProcess, OpenProcess,
    OpenProcessToken, QueryFullProcessImageNameW, WaitForSingleObject,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, VkKeyScanW, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT,
};
use windows_sys::Win32::UI::Shell::{
    ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SEE_MASK_NO_CONSOLE, SHELLEXECUTEINFOW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetCursorInfo, GetCursorPos, GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId,
    CURSORINFO, CURSOR_SHOWING, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SW_HIDE,
};

use crate::protocol::InputPacket;
use crate::{log_debug, log_warn};

use super::input::InputBackend;

const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;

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

pub fn current_process_sid() -> std::io::Result<String> {
    unsafe {
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let _token_guard = OwnedHandle(token);
        let mut size: u32 = 0;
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
            return Err(std::io::Error::last_os_error());
        }
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut wide_sid: *mut u16 = ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut wide_sid) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut len = 0usize;
        while *wide_sid.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(wide_sid, len);
        let sid = OsString::from_wide(slice).to_string_lossy().into_owned();
        LocalFree(wide_sid.cast());
        Ok(sid)
    }
}

pub fn session_id_for(pid: u32) -> std::io::Result<u32> {
    let mut session = 0u32;
    if unsafe { ProcessIdToSessionId(pid, &mut session) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(session)
}

pub fn current_session_id() -> std::io::Result<u32> {
    session_id_for(unsafe { GetCurrentProcessId() })
}

fn process_image_path(process: HANDLE) -> std::io::Result<PathBuf> {
    let mut buf = vec![0u16; 32768];
    let mut len = buf.len() as u32;
    if unsafe { QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut len) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let path = PathBuf::from(OsString::from_wide(&buf[..len as usize]));
    Ok(std::fs::canonicalize(&path).unwrap_or(path))
}

pub fn install_directory(sid: &str) -> std::io::Result<PathBuf> {
    unsafe {
        let subkey = to_wide(r"SOFTWARE\Microsoft\Windows\CurrentVersion");
        let mut hkey: HKEY = ptr::null_mut();
        let status = RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            0,
            KEY_READ | KEY_WOW64_64KEY,
            &mut hkey,
        );
        if status != 0 {
            return Err(std::io::Error::from_raw_os_error(status as i32));
        }
        let value_name = to_wide("ProgramFilesDir");
        let mut buf = vec![0u16; 1024];
        let mut byte_len = (buf.len() * 2) as u32;
        let query_status = RegQueryValueExW(
            hkey,
            value_name.as_ptr(),
            ptr::null(),
            ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut byte_len,
        );
        RegCloseKey(hkey);
        if query_status != 0 {
            return Err(std::io::Error::from_raw_os_error(query_status as i32));
        }
        let u16_len = (byte_len as usize) / 2;
        let trimmed = buf[..u16_len]
            .iter()
            .copied()
            .take_while(|&c| c != 0)
            .collect::<Vec<_>>();
        let program_files = PathBuf::from(OsString::from_wide(&trimmed));
        Ok(program_files.join("RemoteMouseInput").join(identity(sid)))
    }
}

fn pipe_transfer(pipe: HANDLE, buf: &mut [u8], is_write: bool) -> std::io::Result<usize> {
    unsafe {
        let event = CreateEventW(ptr::null(), 1, 0, ptr::null());
        if event.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let _event_guard = OwnedHandle(event);
        let mut overlapped: OVERLAPPED = std::mem::zeroed();
        overlapped.hEvent = event;
        let mut count: u32 = 0;

        let ok = if is_write {
            WriteFile(
                pipe,
                buf.as_ptr(),
                buf.len() as u32,
                &mut count,
                &mut overlapped,
            )
        } else {
            ReadFile(
                pipe,
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut count,
                &mut overlapped,
            )
        };

        if ok == 0 {
            if GetLastError() != ERROR_IO_PENDING {
                return Err(std::io::Error::last_os_error());
            }
            if WaitForSingleObject(event, 250) != WAIT_OBJECT_0 {
                CancelIoEx(pipe, &overlapped);
                GetOverlappedResult(pipe, &overlapped, &mut count, 1);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "Input service timed out",
                ));
            }
            if GetOverlappedResult(pipe, &overlapped, &mut count, 0) == 0 {
                return Err(std::io::Error::last_os_error());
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

// SAFETY: Pipe HANDLE is guarded by a Mutex.
unsafe impl Send for PipeClient {}

impl PipeClient {
    fn new() -> Self {
        Self {
            pipe: None,
            retry_at: None,
            last_error: None,
        }
    }

    fn close(&mut self) {
        if let Some(h) = self.pipe.take() {
            unsafe { CloseHandle(h) };
        }
    }

    fn request(&mut self, cmd: &PipeCommand) -> u8 {
        let data = encode(cmd);
        match self.request_raw(&data) {
            Ok(code) => {
                self.last_error = if code == FAILED {
                    Some("Input service rejected command".into())
                } else {
                    None
                };
                code
            }
            Err(err) => {
                let msg = err.to_string();
                if self.last_error.as_deref() != Some(&msg) {
                    log_warn!("UAC input connection failed: {msg}");
                }
                self.last_error = Some(msg);
                self.close();
                self.retry_at = Some(Instant::now() + Duration::from_secs(1));
                FAILED
            }
        }
    }

    fn request_raw(&mut self, data: &[u8]) -> std::io::Result<u8> {
        if self.pipe.is_none() {
            if self.retry_at.is_some_and(|t| Instant::now() < t) {
                return Ok(FAILED);
            }
            let sid = current_process_sid()?;
            let session = current_session_id()?;
            let name = to_wide(&pipe_name(&sid, session));
            let pipe = unsafe {
                CreateFileW(
                    name.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    ptr::null_mut(),
                )
            };
            if pipe == INVALID_HANDLE_VALUE || pipe.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            self.pipe = Some(pipe);

            // Verify server image path and session id.
            let mut server_pid: u32 = 0;
            if unsafe { GetNamedPipeServerProcessId(pipe, &mut server_pid) } == 0 {
                return Err(std::io::Error::last_os_error());
            }
            let proc_handle =
                unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, server_pid) };
            if proc_handle.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let _proc_guard = OwnedHandle(proc_handle);
            let actual = process_image_path(proc_handle)?;
            let expected_raw = install_directory(&sid)?.join("RemoteMouseInput.exe");
            let expected = std::fs::canonicalize(&expected_raw).unwrap_or(expected_raw);
            if actual != expected || session_id_for(server_pid)? != session {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Unexpected input service",
                ));
            }
        }

        let pipe = self.pipe.unwrap();
        let mut send_buf = data.to_vec();
        if pipe_transfer(pipe, &mut send_buf, true)? != data.len() {
            return Err(std::io::Error::other("Incomplete input command"));
        }
        let mut reply = [0u8; 2];
        if pipe_transfer(pipe, &mut reply, false)? != 2 {
            return Err(std::io::Error::other("Incomplete input response"));
        }
        if reply[0] != VERSION || !matches!(reply[1], NORMAL | HANDLED | FAILED) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Incompatible input service",
            ));
        }
        Ok(reply[1])
    }
}

impl Drop for PipeClient {
    fn drop(&mut self) {
        self.close();
    }
}

static SHARED_PIPE: OnceLock<Mutex<PipeClient>> = OnceLock::new();

fn pipe_client() -> &'static Mutex<PipeClient> {
    SHARED_PIPE.get_or_init(|| Mutex::new(PipeClient::new()))
}

pub fn uac_status() -> &'static str {
    let mut guard = pipe_client().lock().unwrap();
    if guard.request(&PipeCommand::Ping) == HANDLED {
        "enabled"
    } else {
        "unavailable"
    }
}

pub fn ensure_uac_enabled() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let is_app = exe
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("remotemouse.exe"));
    let has_helper = exe
        .parent()
        .is_some_and(|dir| dir.join("RemoteMouseInput.exe").is_file());
    if !is_app || !has_helper || uac_status() == "enabled" {
        return;
    }
    if let Err(err) = change_uac(true) {
        log_warn!("Default UAC mouse setup did not finish: {err}");
    }
}

pub fn change_uac(enable: bool) -> std::io::Result<()> {
    let sid = current_process_sid()?;
    if !enable && !install_directory(&sid)?.exists() {
        return Ok(());
    }
    let exe = std::env::current_exe()?;
    let helper = exe
        .parent()
        .ok_or_else(|| std::io::Error::other("Missing executable parent"))?
        .join("RemoteMouseInput.exe");
    if !helper.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "RemoteMouseInput.exe not found next to RemoteMouse.exe",
        ));
    }

    let params = if enable {
        format!(
            "install --sid \"{}\" --client \"{}\"",
            sid,
            exe.canonicalize().unwrap_or(exe).display()
        )
    } else {
        format!("remove --sid \"{sid}\"")
    };

    let verb = to_wide("runas");
    let file = to_wide(&helper.to_string_lossy());
    let parameters = to_wide(&params);

    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NO_CONSOLE;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = parameters.as_ptr();
    info.nShow = SW_HIDE;

    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let _proc = OwnedHandle(info.hProcess);
    if unsafe { WaitForSingleObject(info.hProcess, 60_000) } != WAIT_OBJECT_0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "Input service setup has not finished",
        ));
    }
    let mut code = 0u32;
    if unsafe { GetExitCodeProcess(info.hProcess, &mut code) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    if code != 0 {
        return Err(std::io::Error::other(format!(
            "Input service setup failed ({code})"
        )));
    }

    let mut guard = pipe_client().lock().unwrap();
    guard.close();
    guard.retry_at = None;
    Ok(())
}

unsafe fn token_privilege(token: HANDLE) -> Option<(u32, bool)> {
    let mut size = 0u32;
    GetTokenInformation(token, TokenIntegrityLevel, ptr::null_mut(), 0, &mut size);
    if size < std::mem::size_of::<TOKEN_MANDATORY_LABEL>() as u32 {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    if GetTokenInformation(
        token,
        TokenIntegrityLevel,
        buf.as_mut_ptr().cast(),
        size,
        &mut size,
    ) == 0
    {
        return None;
    }
    let label = &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL);
    if label.Label.Sid.is_null() {
        return None;
    }
    let count_ptr = GetSidSubAuthorityCount(label.Label.Sid);
    if count_ptr.is_null() || *count_ptr == 0 {
        return None;
    }
    let rid_ptr = GetSidSubAuthority(label.Label.Sid, (*count_ptr - 1) as u32);
    if rid_ptr.is_null() {
        return None;
    }
    let integrity_rid = *rid_ptr;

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
        return None;
    }
    Some((integrity_rid, ui_access != 0))
}

fn current_process_privilege() -> Option<(u32, bool)> {
    static SELF_PRIV: OnceLock<Option<(u32, bool)>> = OnceLock::new();
    *SELF_PRIV.get_or_init(|| unsafe {
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let _tok = OwnedHandle(token);
        token_privilege(token)
    })
}

fn foreground_elevated() -> bool {
    unsafe {
        let hwnd = GetForegroundWindow();
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        // Never route input for our own windows (e.g. tray context menu) through the UAC helper.
        if pid == 0 || pid == GetCurrentProcessId() {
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
        let (Some((cur_il, cur_ui)), Some((tgt_il, tgt_ui))) =
            (current_process_privilege(), token_privilege(token))
        else {
            return true;
        };
        requires_privileged_input(cur_il, cur_ui, tgt_il, tgt_ui)
    }
}

fn is_protected_desktop() -> bool {
    unsafe {
        let desktop = OpenInputDesktop(0, 0, 1);
        if desktop.is_null() {
            return true;
        }
        let mut name = [0u16; 64];
        let mut needed = 0u32;
        let ok = GetUserObjectInformationW(
            desktop as _,
            UOI_NAME as i32,
            name.as_mut_ptr().cast(),
            (name.len() * 2) as u32,
            &mut needed,
        );
        CloseDesktop(desktop);
        if ok == 0 {
            return true;
        }
        let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        let desktop_name = OsString::from_wide(&name[..len]).to_string_lossy().into_owned();
        !desktop_name.eq_ignore_ascii_case("default") || foreground_elevated()
    }
}

fn make_mouse_input(dx: i32, dy: i32, data: u32, flags: u32) -> INPUT {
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

fn make_key_input(vk: u16, scan: u16, flags: u32) -> INPUT {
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

fn send_inputs(events: &[INPUT]) -> bool {
    if events.is_empty() {
        return true;
    }
    let sent = unsafe {
        SendInput(
            events.len() as u32,
            events.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        )
    };
    sent as usize == events.len()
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
        Self {
            ordinary_drag: false,
            secure_active: false,
            cached_hwnd: 0,
            cached_checked_at: None,
            cached_ordinary_ok: false,
        }
    }

    fn is_protected_cached(&mut self, allow_cache: bool) -> bool {
        let hwnd = unsafe { GetForegroundWindow() } as isize;
        let now = Instant::now();
        if allow_cache
            && !self.secure_active
            && self.cached_ordinary_ok
            && hwnd != 0
            && hwnd == self.cached_hwnd
            && self
                .cached_checked_at
                .is_some_and(|t| now.duration_since(t) < Duration::from_millis(50))
        {
            return false;
        }
        let protected = is_protected_desktop();
        self.cached_hwnd = hwnd;
        self.cached_checked_at = Some(now);
        self.cached_ordinary_ok = !protected;
        protected
    }

    fn resume_ordinary_if_needed(&mut self) {
        if !self.secure_active {
            return;
        }
        if !is_protected_desktop() {
            let mut guard = pipe_client().lock().unwrap();
            if guard.pipe.is_some() {
                let _ = guard.request(&PipeCommand::Release { modifiers: 0 });
                guard.close();
            }
            self.secure_active = false;
            self.ordinary_drag = false;
        }
    }

    fn route_if_protected(&mut self, cmd: PipeCommand, allow_cache: bool) -> Option<bool> {
        if !self.is_protected_cached(allow_cache) {
            self.resume_ordinary_if_needed();
            if let PipeCommand::Drag { pressed } = cmd {
                self.ordinary_drag = pressed;
            }
            return None;
        }

        let mut guard = pipe_client().lock().unwrap();
        if self.ordinary_drag {
            if guard.request(&PipeCommand::Release { modifiers: 0 }) != HANDLED {
                return Some(false);
            }
            self.ordinary_drag = false;
        }
        self.secure_active = true;

        if let PipeCommand::Text { text } = cmd {
            // Chunk text in 1024-char segments matching Python protocol limits.
            let mut start = 0;
            while start < text.len() {
                let mut end = (start + 1024).min(text.len());
                while end > start && !text.is_char_boundary(end) {
                    end -= 1;
                }
                let chunk = &text[start..end];
                if guard.request(&PipeCommand::Text {
                    text: chunk.to_string(),
                }) != HANDLED
                {
                    return Some(false);
                }
                start = end;
            }
            return Some(true);
        }

        let res = guard.request(&cmd);
        if res != HANDLED {
            log_debug!("UAC input returned {res}");
        }
        Some(res == HANDLED)
    }

    fn release_modifiers_if_elevated(&mut self, mask: u8) {
        if mask != 0 && is_protected_desktop() {
            self.secure_active = true;
            let mut guard = pipe_client().lock().unwrap();
            let _ = guard.request(&PipeCommand::Release { modifiers: mask });
        }
    }

    fn ordinary_move(dx: i16, dy: i16) -> bool {
        if dx == 0 && dy == 0 {
            return true;
        }
        unsafe {
            let mut ci: CURSORINFO = std::mem::zeroed();
            ci.cbSize = std::mem::size_of::<CURSORINFO>() as u32;
            let hidden = GetCursorInfo(&mut ci) != 0 && (ci.flags & CURSOR_SHOWING) == 0;
            let mut pt = POINT { x: 0, y: 0 };
            if GetCursorPos(&mut pt) == 0 {
                return false;
            }
            let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let width = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2);
            let height = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2);
            let px = (pt.x + dx as i32 - left).clamp(0, width - 1);
            let py = (pt.y + dy as i32 - top).clamp(0, height - 1);
            let abs_x = (px * 65535 + (width - 1) / 2) / (width - 1);
            let abs_y = (py * 65535 + (height - 1) / 2) / (height - 1);
            if hidden {
                // Zero-delta relative move wakes a hidden cursor without triggering pointer acceleration.
                let _ = send_inputs(&[make_mouse_input(0, 0, 0, MOUSEEVENTF_MOVE)]);
            }
            send_inputs(&[make_mouse_input(
                abs_x,
                abs_y,
                0,
                MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
            )])
        }
    }

    fn press_with_modifiers(&mut self, mask: u8, action: impl FnOnce() -> bool) -> bool {
        let mut held = Vec::new();
        for (bit, &vk) in MODIFIER_VK_CODES.iter().enumerate() {
            if (mask & (1 << bit)) != 0 {
                if send_inputs(&[make_key_input(vk, 0, 0)]) {
                    held.push(vk);
                }
            }
        }
        let ok = action();
        for vk in held.into_iter().rev() {
            let _ = send_inputs(&[make_key_input(vk, 0, KEYEVENTF_KEYUP)]);
        }
        self.release_modifiers_if_elevated(mask);
        ok
    }
}

impl InputBackend for WindowsInput {
    fn probe_unavailable(&self) -> Option<&'static str> {
        None
    }

    fn execute(&mut self, packet: InputPacket) -> bool {
        match packet {
            InputPacket::Move { dx, dy } => {
                if let Some(handled) =
                    self.route_if_protected(PipeCommand::Move { dx, dy }, true)
                {
                    return handled;
                }
                Self::ordinary_move(dx, dy)
            }
            InputPacket::Click { button, modifiers } => {
                if let Some(handled) =
                    self.route_if_protected(PipeCommand::Click { button, modifiers }, false)
                {
                    return handled;
                }
                let (down, up) = if button == 2 {
                    (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP)
                } else {
                    (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP)
                };
                self.press_with_modifiers(modifiers, || {
                    send_inputs(&[
                        make_mouse_input(0, 0, 0, down),
                        make_mouse_input(0, 0, 0, up),
                    ])
                })
            }
            InputPacket::Scroll { sx, sy } => {
                if let Some(handled) =
                    self.route_if_protected(PipeCommand::Scroll { sx, sy }, true)
                {
                    return handled;
                }
                let mut ok = true;
                if sy != 0 {
                    // Match pyautogui._pyautogui_win._scroll: raw delta units (1/120 notch)
                    // so UI scroll sensitivity scales smoothly instead of saturating at 120x.
                    ok &= send_inputs(&[make_mouse_input(
                        0,
                        0,
                        (sy as i32) as u32,
                        MOUSEEVENTF_WHEEL,
                    )]);
                }
                if sx != 0 {
                    ok &= send_inputs(&[make_mouse_input(
                        0,
                        0,
                        (sx as i32) as u32,
                        MOUSEEVENTF_HWHEEL,
                    )]);
                }
                ok
            }
            InputPacket::Drag { pressed } => {
                if let Some(handled) =
                    self.route_if_protected(PipeCommand::Drag { pressed }, false)
                {
                    return handled;
                }
                let flag = if pressed {
                    MOUSEEVENTF_LEFTDOWN
                } else {
                    MOUSEEVENTF_LEFTUP
                };
                send_inputs(&[make_mouse_input(0, 0, 0, flag)])
            }
            InputPacket::Text { text } => {
                if let Some(handled) =
                    self.route_if_protected(PipeCommand::Text { text: text.clone() }, false)
                {
                    return handled;
                }
                let utf16: Vec<u16> = text.encode_utf16().collect();
                for chunk in utf16.chunks(64) {
                    let mut events = Vec::with_capacity(chunk.len() * 2);
                    for &unit in chunk {
                        events.push(make_key_input(0, unit, KEYEVENTF_UNICODE));
                        events.push(make_key_input(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
                    }
                    if !send_inputs(&events) {
                        return false;
                    }
                }
                true
            }
            InputPacket::KeyAction { modifiers, key } => {
                let normalized = if key.len() == 1 {
                    key.clone()
                } else {
                    key.to_ascii_lowercase()
                };
                if let Some(handled) = self.route_if_protected(
                    PipeCommand::Key {
                        key: normalized.clone(),
                        modifiers,
                    },
                    false,
                ) {
                    return handled;
                }
                let (key_str, mut eff_mods) = if normalized == "select_all" {
                    ("a".to_string(), modifiers | 1)
                } else {
                    (normalized, modifiers)
                };
                let vk = if let Some(code) = key_code(&key_str) {
                    code
                } else if key_str.chars().count() == 1 {
                    let ch = key_str.encode_utf16().next().unwrap_or(0);
                    let scan = unsafe { VkKeyScanW(ch) };
                    if scan == -1 {
                        return false;
                    }
                    eff_mods |= ((scan >> 8) & 0x07) as u8;
                    (scan & 0xFF) as u16
                } else {
                    return false;
                };
                self.press_with_modifiers(eff_mods, || {
                    send_inputs(&[
                        make_key_input(vk, 0, 0),
                        make_key_input(vk, 0, KEYEVENTF_KEYUP),
                    ])
                })
            }
        }
    }

    fn double_click(&mut self) -> bool {
        if let Some(handled) = self.route_if_protected(PipeCommand::DoubleClick, false) {
            return handled;
        }
        let click = || {
            send_inputs(&[
                make_mouse_input(0, 0, 0, MOUSEEVENTF_LEFTDOWN),
                make_mouse_input(0, 0, 0, MOUSEEVENTF_LEFTUP),
            ])
        };
        if !click() {
            return false;
        }
        thread::sleep(Duration::from_millis(120));
        click()
    }

    fn media_key(&mut self, key: &str) -> bool {
        self.execute(InputPacket::KeyAction {
            modifiers: 0,
            key: key.to_string(),
        })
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
