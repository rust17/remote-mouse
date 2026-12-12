//! Dynamically loaded X11 + XTest backend for Linux.

use std::ffi::{c_char, c_int, c_uint, c_ulong, c_void, CString};
use std::thread;
use std::time::Duration;

use crate::protocol::InputPacket;
use super::input::InputBackend;

type Display = *mut c_void;

struct X11Api {
    x11: *mut c_void,
    xtst: *mut c_void,
    display: Display,
    close_display: unsafe extern "C" fn(Display) -> c_int,
    flush: unsafe extern "C" fn(Display) -> c_int,
    str_to_sym: unsafe extern "C" fn(*const c_char) -> c_ulong,
    sym_to_code: unsafe extern "C" fn(Display, c_ulong) -> u8,
    rel_motion: unsafe extern "C" fn(Display, c_int, c_int, c_ulong) -> c_int,
    fake_button: unsafe extern "C" fn(Display, c_uint, c_int, c_ulong) -> c_int,
    fake_key: unsafe extern "C" fn(Display, c_uint, c_int, c_ulong) -> c_int,
}
unsafe impl Send for X11Api {}

impl X11Api {
    fn open() -> Option<Self> {
        unsafe {
            let x11 = libc::dlopen(c"libX11.so.6".as_ptr(), libc::RTLD_LAZY);
            let xtst = libc::dlopen(c"libXtst.so.6".as_ptr(), libc::RTLD_LAZY);
            if x11.is_null() || xtst.is_null() {
                if !x11.is_null() { libc::dlclose(x11); }
                if !xtst.is_null() { libc::dlclose(xtst); }
                return None;
            }
            macro_rules! sym { ($lib:expr, $name:literal) => { std::mem::transmute(libc::dlsym($lib, $name.as_ptr())) }; }
            let open_display: unsafe extern "C" fn(*const c_char) -> Display = sym!(x11, c"XOpenDisplay");
            let display = open_display(std::ptr::null());
            if display.is_null() { libc::dlclose(xtst); libc::dlclose(x11); return None; }
            Some(Self {
                x11, xtst, display,
                close_display: sym!(x11, c"XCloseDisplay"),
                flush: sym!(x11, c"XFlush"),
                str_to_sym: sym!(x11, c"XStringToKeysym"),
                sym_to_code: sym!(x11, c"XKeysymToKeycode"),
                rel_motion: sym!(xtst, c"XTestFakeRelativeMotionEvent"),
                fake_button: sym!(xtst, c"XTestFakeButtonEvent"),
                fake_key: sym!(xtst, c"XTestFakeKeyEvent"),
            })
        }
    }

    fn keycode_for(&self, name: &str) -> Option<u8> {
        let sym_name = match name.to_ascii_lowercase().as_str() {
            "enter" | "return" => "Return", "tab" => "Tab", "esc" | "escape" => "Escape",
            "backspace" => "BackSpace", "delete" => "Delete", "insert" => "Insert",
            "home" => "Home", "end" => "End", "pageup" => "Page_Up", "pagedown" => "Page_Down",
            "left" => "Left", "right" => "Right", "up" => "Up", "down" => "Down",
            "space" | " " => "space", "ctrl" => "Control_L", "shift" => "Shift_L",
            "alt" => "Alt_L", "win" | "cmd" | "meta" => "Super_L", "capslock" => "Caps_Lock",
            _ => name,
        };
        let cstr = CString::new(sym_name).ok()?;
        unsafe {
            let sym = (self.str_to_sym)(cstr.as_ptr());
            let code = if sym != 0 { (self.sym_to_code)(self.display, sym) } else { 0 };
            (code != 0).then_some(code)
        }
    }

    fn tap_btn(&self, btn: c_uint) {
        unsafe { (self.fake_button)(self.display, btn, 1, 0); (self.fake_button)(self.display, btn, 0, 0); }
    }

    fn tap_key(&self, code: u8) {
        unsafe { (self.fake_key)(self.display, code as c_uint, 1, 0); (self.fake_key)(self.display, code as c_uint, 0, 0); }
    }

    fn with_modifiers(&self, mask: u8, action: impl FnOnce(&Self)) {
        let mut held = Vec::new();
        for (bit, name) in ["ctrl", "shift", "alt", "win"].iter().enumerate() {
            if mask & (1 << bit) != 0 {
                if let Some(code) = self.keycode_for(name) {
                    unsafe { (self.fake_key)(self.display, code as c_uint, 1, 0); }
                    held.push(code);
                }
            }
        }
        action(self);
        for code in held.into_iter().rev() { unsafe { (self.fake_key)(self.display, code as c_uint, 0, 0); } }
        unsafe { (self.flush)(self.display); }
    }
}

impl Drop for X11Api {
    fn drop(&mut self) { unsafe { (self.close_display)(self.display); libc::dlclose(self.xtst); libc::dlclose(self.x11); } }
}

pub struct LinuxInput { x11: Option<X11Api> }
impl LinuxInput {
    pub fn new() -> Self { Self { x11: None } }
    fn api(&mut self) -> Option<&X11Api> {
        if self.x11.is_none() { self.x11 = X11Api::open(); }
        self.x11.as_ref()
    }
}

impl InputBackend for LinuxInput {
    fn probe_unavailable(&self) -> Option<&'static str> {
        std::env::var("XDG_SESSION_TYPE").ok().is_some_and(|v| v == "wayland").then_some("input_unsupported")
    }

    fn execute(&mut self, packet: InputPacket) -> bool {
        let Some(api) = self.api() else { return false };
        match packet {
            InputPacket::Move { dx, dy } => unsafe { (api.rel_motion)(api.display, dx as c_int, dy as c_int, 0); (api.flush)(api.display); true },
            InputPacket::Click { button, modifiers } => {
                api.with_modifiers(modifiers, |a| a.tap_btn(if button == 1 { 1 } else { 3 }));
                true
            }
            InputPacket::Scroll { sx, sy } => {
                for _ in 0..sy.unsigned_abs() { api.tap_btn(if sy > 0 { 4 } else { 5 }); }
                for _ in 0..sx.unsigned_abs() { api.tap_btn(if sx > 0 { 7 } else { 6 }); }
                unsafe { (api.flush)(api.display); }
                true
            }
            InputPacket::Drag { pressed } => unsafe { (api.fake_button)(api.display, 1, i32::from(pressed), 0); (api.flush)(api.display); true },
            InputPacket::Text { text } => {
                for ch in text.chars() { if let Some(code) = api.keycode_for(&ch.to_string()) { api.tap_key(code); } }
                unsafe { (api.flush)(api.display); }
                true
            }
            InputPacket::KeyAction { modifiers, key } => {
                let (m, k) = if key == "select_all" { (modifiers | 1, "a") } else { (modifiers, key.as_str()) };
                let Some(code) = api.keycode_for(k) else { return false };
                api.with_modifiers(m, |a| a.tap_key(code));
                true
            }
        }
    }

    fn double_click(&mut self) -> bool {
        let Some(api) = self.api() else { return false };
        api.tap_btn(1);
        unsafe { (api.flush)(api.display); }
        thread::sleep(Duration::from_millis(120));
        api.tap_btn(1);
        unsafe { (api.flush)(api.display); }
        true
    }

    fn media_key(&mut self, key: &str) -> bool {
        self.execute(InputPacket::KeyAction { modifiers: 0, key: key.to_string() })
    }
}
