//! Shared Win32 handle, token, desktop, registry, and SendInput helpers.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, INVALID_HANDLE_VALUE, POINT};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{GetTokenInformation, TokenUIAccess, TokenUser, TOKEN_QUERY, TOKEN_USER};
use windows_sys::Win32::System::Registry::{RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::StationsAndDesktops::{CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, HDESK, UOI_NAME};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId, OpenProcessToken, QueryFullProcessImageNameW};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{SendInput, VkKeyScanW, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, MOUSEINPUT};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN};

use crate::{identity, key_code};

pub fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

pub struct OwnedHandle(pub HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.0) };
        }
    }
}

pub fn token_sid(token: HANDLE) -> io::Result<String> {
    unsafe {
        let mut size = 0u32;
        GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut size);
        let mut buf = vec![0u8; size as usize];
        if GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), size, &mut size) == 0 {
            return Err(io::Error::last_os_error());
        }
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut wide: *mut u16 = ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut wide) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut len = 0;
        while *wide.add(len) != 0 { len += 1; }
        let sid = OsString::from_wide(std::slice::from_raw_parts(wide, len)).to_string_lossy().into_owned();
        LocalFree(wide.cast());
        Ok(sid)
    }
}

pub fn process_sid(process: Option<HANDLE>) -> io::Result<String> {
    unsafe {
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(process.unwrap_or_else(|| GetCurrentProcess()), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let _g = OwnedHandle(token);
        token_sid(token)
    }
}

pub fn token_ui_access(token: HANDLE) -> Option<bool> {
    let (mut val, mut size) = (0u32, 0u32);
    let ok = unsafe { GetTokenInformation(token, TokenUIAccess, (&mut val as *mut u32).cast(), 4, &mut size) };
    (ok != 0).then_some(val != 0)
}

pub fn session_id(pid: Option<u32>) -> io::Result<u32> {
    let mut sid = 0u32;
    let id = pid.unwrap_or_else(|| unsafe { GetCurrentProcessId() });
    if unsafe { ProcessIdToSessionId(id, &mut sid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(sid)
}

pub fn image_path(process: HANDLE) -> io::Result<PathBuf> {
    let mut buf = vec![0u16; 32768];
    let mut len = buf.len() as u32;
    if unsafe { QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut len) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let p = PathBuf::from(OsString::from_wide(&buf[..len as usize]));
    Ok(std::fs::canonicalize(&p).unwrap_or(p))
}

pub fn install_directory(sid: &str) -> io::Result<PathBuf> {
    unsafe {
        let mut hkey: HKEY = ptr::null_mut();
        let st = RegOpenKeyExW(HKEY_LOCAL_MACHINE, to_wide(r"SOFTWARE\Microsoft\Windows\CurrentVersion").as_ptr(), 0, KEY_READ | KEY_WOW64_64KEY, &mut hkey);
        if st != 0 { return Err(io::Error::from_raw_os_error(st as i32)); }
        let mut buf = vec![0u16; 1024];
        let mut bytes = (buf.len() * 2) as u32;
        let q = RegQueryValueExW(hkey, to_wide("ProgramFilesDir").as_ptr(), ptr::null(), ptr::null_mut(), buf.as_mut_ptr().cast(), &mut bytes);
        RegCloseKey(hkey);
        if q != 0 { return Err(io::Error::from_raw_os_error(q as i32)); }
        let trimmed: Vec<u16> = buf[..(bytes as usize / 2)].iter().copied().take_while(|&c| c != 0).collect();
        Ok(PathBuf::from(OsString::from_wide(&trimmed)).join("RemoteMouseInput").join(identity(sid)))
    }
}

pub fn open_input_desktop_name(access: u32) -> io::Result<(HDESK, String)> {
    unsafe {
        let desktop = OpenInputDesktop(0, 0, access);
        if desktop.is_null() { return Err(io::Error::last_os_error()); }
        let mut buf = [0u16; 64];
        let mut needed = 0u32;
        if GetUserObjectInformationW(desktop as _, UOI_NAME as i32, buf.as_mut_ptr().cast(), (buf.len() * 2) as u32, &mut needed) == 0 {
            CloseDesktop(desktop);
            return Err(io::Error::last_os_error());
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Ok((desktop, OsString::from_wide(&buf[..len]).to_string_lossy().into_owned()))
    }
}

pub fn make_mouse(dx: i32, dy: i32, data: u32, flags: u32) -> INPUT {
    INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dy, mouseData: data, dwFlags: flags, time: 0, dwExtraInfo: 0 } } }
}

pub fn make_key(vk: u16, scan: u16, flags: u32) -> INPUT {
    INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 } } }
}

pub fn send_inputs(events: &[INPUT]) -> bool {
    events.is_empty() || unsafe { SendInput(events.len() as u32, events.as_ptr(), std::mem::size_of::<INPUT>() as i32) as usize == events.len() }
}

pub fn abs_cursor_after_delta(dx: i16, dy: i16) -> io::Result<(i32, i32)> {
    unsafe {
        let mut pt = POINT { x: 0, y: 0 };
        if GetCursorPos(&mut pt) == 0 { return Err(io::Error::last_os_error()); }
        let (left, top) = (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN));
        let (w, h) = (GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2), GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2));
        let px = (pt.x + dx as i32 - left).clamp(0, w - 1);
        let py = (pt.y + dy as i32 - top).clamp(0, h - 1);
        Ok(((px * 65535 + (w - 1) / 2) / (w - 1), (py * 65535 + (h - 1) / 2) / (h - 1)))
    }
}

pub fn resolve_vk(key: &str, modifiers: u8) -> Option<(u16, u8)> {
    let (key_str, mut eff_mods) = if key == "select_all" { ("a", modifiers | 1) } else { (key, modifiers) };
    if let Some(code) = key_code(key_str) {
        return Some((code, eff_mods));
    }
    if key_str.chars().count() == 1 {
        let scan = unsafe { VkKeyScanW(key_str.encode_utf16().next().unwrap_or(0)) };
        if scan != -1 {
            eff_mods |= ((scan >> 8) & 0x07) as u8;
            return Some(((scan & 0xFF) as u16, eff_mods));
        }
    }
    None
}
