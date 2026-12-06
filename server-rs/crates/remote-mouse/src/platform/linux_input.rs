//! Dynamically loaded X11 + XTest backend for Linux (zero compile-time X11 header dependency).

use std::ffi::{c_char, c_int, c_uint, c_ulong, c_void, CString};
use std::thread;
use std::time::Duration;

use crate::protocol::InputPacket;

use super::input::InputBackend;

type Display = *mut c_void;
type KeySym = c_ulong;

type XOpenDisplayFn = unsafe extern "C" fn(*const c_char) -> Display;
type XCloseDisplayFn = unsafe extern "C" fn(Display) -> c_int;
type XFlushFn = unsafe extern "C" fn(Display) -> c_int;
type XStringToKeysymFn = unsafe extern "C" fn(*const c_char) -> KeySym;
type XKeysymToKeycodeFn = unsafe extern "C" fn(Display, KeySym) -> u8;
type XTestFakeRelativeMotionEventFn =
    unsafe extern "C" fn(Display, c_int, c_int, c_ulong) -> c_int;
type XTestFakeButtonEventFn = unsafe extern "C" fn(Display, c_uint, c_int, c_ulong) -> c_int;
type XTestFakeKeyEventFn = unsafe extern "C" fn(Display, c_uint, c_int, c_ulong) -> c_int;

struct X11Api {
    _x11_lib: *mut c_void,
    _xtst_lib: *mut c_void,
    display: Display,
    close_display: XCloseDisplayFn,
    flush: XFlushFn,
    string_to_keysym: XStringToKeysymFn,
    keysym_to_keycode: XKeysymToKeycodeFn,
    fake_rel_motion: XTestFakeRelativeMotionEventFn,
    fake_button: XTestFakeButtonEventFn,
    fake_key: XTestFakeKeyEventFn,
}

unsafe impl Send for X11Api {}

impl X11Api {
    fn open() -> Option<Self> {
        unsafe {
            let x11 = libc::dlopen(c"libX11.so.6".as_ptr(), libc::RTLD_LAZY);
            let xtst = libc::dlopen(c"libXtst.so.6".as_ptr(), libc::RTLD_LAZY);
            if x11.is_null() || xtst.is_null() {
                if !x11.is_null() {
                    libc::dlclose(x11);
                }
                if !xtst.is_null() {
                    libc::dlclose(xtst);
                }
                return None;
            }
            let open_display: XOpenDisplayFn =
                std::mem::transmute(libc::dlsym(x11, c"XOpenDisplay".as_ptr()));
            let close_display: XCloseDisplayFn =
                std::mem::transmute(libc::dlsym(x11, c"XCloseDisplay".as_ptr()));
            let flush: XFlushFn = std::mem::transmute(libc::dlsym(x11, c"XFlush".as_ptr()));
            let string_to_keysym: XStringToKeysymFn =
                std::mem::transmute(libc::dlsym(x11, c"XStringToKeysym".as_ptr()));
            let keysym_to_keycode: XKeysymToKeycodeFn =
                std::mem::transmute(libc::dlsym(x11, c"XKeysymToKeycode".as_ptr()));
            let fake_rel_motion: XTestFakeRelativeMotionEventFn =
                std::mem::transmute(libc::dlsym(xtst, c"XTestFakeRelativeMotionEvent".as_ptr()));
            let fake_button: XTestFakeButtonEventFn =
                std::mem::transmute(libc::dlsym(xtst, c"XTestFakeButtonEvent".as_ptr()));
            let fake_key: XTestFakeKeyEventFn =
                std::mem::transmute(libc::dlsym(xtst, c"XTestFakeKeyEvent".as_ptr()));

            let display = open_display(std::ptr::null());
            if display.is_null() {
                libc::dlclose(xtst);
                libc::dlclose(x11);
                return None;
            }
            Some(Self {
                _x11_lib: x11,
                _xtst_lib: xtst,
                display,
                close_display,
                flush,
                string_to_keysym,
                keysym_to_keycode,
                fake_rel_motion,
                fake_button,
                fake_key,
            })
        }
    }

    fn keycode_for(&self, name: &str) -> Option<u8> {
        let sym_name = match name.to_ascii_lowercase().as_str() {
            "enter" | "return" => "Return",
            "tab" => "Tab",
            "esc" | "escape" => "Escape",
            "backspace" => "BackSpace",
            "delete" => "Delete",
            "insert" => "Insert",
            "home" => "Home",
            "end" => "End",
            "pageup" => "Page_Up",
            "pagedown" => "Page_Down",
            "left" => "Left",
            "right" => "Right",
            "up" => "Up",
            "down" => "Down",
            "space" | " " => "space",
            "ctrl" => "Control_L",
            "shift" => "Shift_L",
            "alt" => "Alt_L",
            "win" | "cmd" | "meta" => "Super_L",
            "capslock" => "Caps_Lock",
            _ => name,
        };
        let cstr = CString::new(sym_name).ok()?;
        unsafe {
            let sym = (self.string_to_keysym)(cstr.as_ptr());
            if sym == 0 {
                return None;
            }
            let code = (self.keysym_to_keycode)(self.display, sym);
            if code == 0 {
                None
            } else {
                Some(code)
            }
        }
    }

    fn with_modifiers(&self, mask: u8, action: impl FnOnce(&Self)) {
        let mods = [
            (mask & 1 != 0, "ctrl"),
            (mask & 2 != 0, "shift"),
            (mask & 4 != 0, "alt"),
            (mask & 8 != 0, "win"),
        ];
        let mut held = Vec::new();
        for (active, name) in mods {
            if active {
                if let Some(code) = self.keycode_for(name) {
                    unsafe {
                        (self.fake_key)(self.display, code as c_uint, 1, 0);
                    }
                    held.push(code);
                }
            }
        }
        action(self);
        for code in held.into_iter().rev() {
            unsafe {
                (self.fake_key)(self.display, code as c_uint, 0, 0);
            }
        }
        unsafe {
            (self.flush)(self.display);
        }
    }
}

impl Drop for X11Api {
    fn drop(&mut self) {
        unsafe {
            (self.close_display)(self.display);
            libc::dlclose(self._xtst_lib);
            libc::dlclose(self._x11_lib);
        }
    }
}

pub struct LinuxInput {
    x11: Option<X11Api>,
}

impl LinuxInput {
    pub fn new() -> Self {
        Self { x11: None }
    }

    fn api(&mut self) -> Option<&X11Api> {
        if self.x11.is_none() {
            self.x11 = X11Api::open();
        }
        self.x11.as_ref()
    }
}

impl InputBackend for LinuxInput {
    fn probe_unavailable(&self) -> Option<&'static str> {
        if std::env::var("XDG_SESSION_TYPE")
            .ok()
            .is_some_and(|v| v == "wayland")
        {
            return Some("input_unsupported");
        }
        None
    }

    fn execute(&mut self, packet: InputPacket) -> bool {
        let Some(api) = self.api() else {
            return false;
        };
        match packet {
            InputPacket::Move { dx, dy } => unsafe {
                (api.fake_rel_motion)(api.display, dx as c_int, dy as c_int, 0);
                (api.flush)(api.display);
                true
            },
            InputPacket::Click { button, modifiers } => {
                let btn: c_uint = if button == 1 { 1 } else { 3 };
                api.with_modifiers(modifiers, |a| unsafe {
                    (a.fake_button)(a.display, btn, 1, 0);
                    (a.fake_button)(a.display, btn, 0, 0);
                });
                true
            }
            InputPacket::Scroll { sx, sy } => unsafe {
                if sy != 0 {
                    let btn: c_uint = if sy > 0 { 4 } else { 5 };
                    for _ in 0..sy.unsigned_abs() {
                        (api.fake_button)(api.display, btn, 1, 0);
                        (api.fake_button)(api.display, btn, 0, 0);
                    }
                }
                if sx != 0 {
                    let btn: c_uint = if sx > 0 { 7 } else { 6 };
                    for _ in 0..sx.unsigned_abs() {
                        (api.fake_button)(api.display, btn, 1, 0);
                        (api.fake_button)(api.display, btn, 0, 0);
                    }
                }
                (api.flush)(api.display);
                true
            },
            InputPacket::Drag { pressed } => unsafe {
                (api.fake_button)(api.display, 1, i32::from(pressed), 0);
                (api.flush)(api.display);
                true
            },
            InputPacket::Text { text } => {
                // Fallback ASCII typing via XTest; full Unicode can use clipboard if xclip exists.
                for ch in text.chars() {
                    let s = ch.to_string();
                    if let Some(code) = api.keycode_for(&s) {
                        unsafe {
                            (api.fake_key)(api.display, code as c_uint, 1, 0);
                            (api.fake_key)(api.display, code as c_uint, 0, 0);
                        }
                    }
                }
                unsafe {
                    (api.flush)(api.display);
                }
                true
            }
            InputPacket::KeyAction { modifiers, key } => {
                let (eff_mods, eff_key) = if key == "select_all" {
                    (modifiers | 1, "a")
                } else {
                    (modifiers, key.as_str())
                };
                let Some(code) = api.keycode_for(eff_key) else {
                    return false;
                };
                api.with_modifiers(eff_mods, |a| unsafe {
                    (a.fake_key)(a.display, code as c_uint, 1, 0);
                    (a.fake_key)(a.display, code as c_uint, 0, 0);
                });
                true
            }
        }
    }

    fn double_click(&mut self) -> bool {
        let Some(api) = self.api() else {
            return false;
        };
        unsafe {
            (api.fake_button)(api.display, 1, 1, 0);
            (api.fake_button)(api.display, 1, 0, 0);
            (api.flush)(api.display);
        }
        thread::sleep(Duration::from_millis(120));
        unsafe {
            (api.fake_button)(api.display, 1, 1, 0);
            (api.fake_button)(api.display, 1, 0, 0);
            (api.flush)(api.display);
        }
        true
    }

    fn media_key(&mut self, key: &str) -> bool {
        self.execute(InputPacket::KeyAction {
            modifiers: 0,
            key: key.to_string(),
        })
    }
}
