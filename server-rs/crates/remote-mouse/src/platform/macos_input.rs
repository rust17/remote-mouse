use std::ffi::c_void;
use std::thread;
use std::time::Duration;

use crate::protocol::InputPacket;

use super::input::InputBackend;

#[repr(C)]
#[derive(Clone, Copy)]
struct CGPoint {
    x: f64,
    y: f64,
}

type CGEventRef = *mut c_void;
type CGEventSourceRef = *mut c_void;

const K_CG_HID_EVENT_TAP: u32 = 0;
const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
const K_CG_MOUSE_BUTTON_LEFT: u32 = 0;
const K_CG_MOUSE_BUTTON_RIGHT: u32 = 1;
const K_CG_MOUSE_EVENT_CLICK_STATE: u32 = 1;
const K_CG_SCROLL_EVENT_UNIT_LINE: u32 = 1;

const FLAG_SHIFT: u64 = 0x0002_0000;
const FLAG_CONTROL: u64 = 0x0004_0000;
const FLAG_ALTERNATE: u64 = 0x0008_0000;
const FLAG_COMMAND: u64 = 0x0010_0000;

extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn CGEventCreate(source: CGEventSourceRef) -> CGEventRef;
    fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    fn CGEventCreateMouseEvent(
        source: CGEventSourceRef,
        mouse_type: u32,
        mouse_cursor_position: CGPoint,
        mouse_button: u32,
    ) -> CGEventRef;
    fn CGEventCreateScrollWheelEvent(
        source: CGEventSourceRef,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        ...
    ) -> CGEventRef;
    fn CGEventCreateKeyboardEvent(
        source: CGEventSourceRef,
        virtual_key: u16,
        key_down: bool,
    ) -> CGEventRef;
    fn CGEventKeyboardSetUnicodeString(
        event: CGEventRef,
        string_length: usize,
        unicode_string: *const u16,
    );
    fn CGEventSetFlags(event: CGEventRef, flags: u64);
    fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
    fn CGEventPost(tap: u32, event: CGEventRef);
    fn CFRelease(cf: *const c_void);
}

fn current_cursor() -> Option<CGPoint> {
    unsafe {
        let ev = CGEventCreate(std::ptr::null_mut());
        if ev.is_null() {
            return None;
        }
        let pos = CGEventGetLocation(ev);
        CFRelease(ev.cast());
        Some(pos)
    }
}

fn modifier_flags(mask: u8) -> u64 {
    let mut flags = 0u64;
    if (mask & 1) != 0 {
        flags |= FLAG_CONTROL;
    }
    if (mask & 2) != 0 {
        flags |= FLAG_SHIFT;
    }
    if (mask & 4) != 0 {
        flags |= FLAG_ALTERNATE;
    }
    if (mask & 8) != 0 {
        flags |= FLAG_COMMAND;
    }
    flags
}

fn mac_keycode(key: &str) -> Option<(u16, bool)> {
    let lower = key.to_ascii_lowercase();
    let code = match lower.as_str() {
        "a" => 0x00,
        "s" => 0x01,
        "d" => 0x02,
        "f" => 0x03,
        "h" => 0x04,
        "g" => 0x05,
        "z" => 0x06,
        "x" => 0x07,
        "c" => 0x08,
        "v" => 0x09,
        "b" => 0x0B,
        "q" => 0x0C,
        "w" => 0x0D,
        "e" => 0x0E,
        "r" => 0x0F,
        "y" => 0x10,
        "t" => 0x11,
        "1" => 0x12,
        "2" => 0x13,
        "3" => 0x14,
        "4" => 0x15,
        "6" => 0x16,
        "5" => 0x17,
        "=" => 0x18,
        "9" => 0x19,
        "7" => 0x1A,
        "-" => 0x1B,
        "8" => 0x1C,
        "0" => 0x1D,
        "]" => 0x1E,
        "o" => 0x1F,
        "u" => 0x20,
        "[" => 0x21,
        "i" => 0x22,
        "p" => 0x23,
        "enter" | "return" => 0x24,
        "l" => 0x25,
        "j" => 0x26,
        "'" => 0x27,
        "k" => 0x28,
        ";" => 0x29,
        "\\" => 0x2A,
        "," => 0x2B,
        "/" => 0x2C,
        "n" => 0x2D,
        "m" => 0x2E,
        "." => 0x2F,
        "tab" => 0x30,
        "space" | " " => 0x31,
        "`" => 0x32,
        "backspace" => 0x33,
        "esc" | "escape" => 0x35,
        "win" | "cmd" | "command" | "meta" => 0x37,
        "shift" => 0x38,
        "capslock" => 0x39,
        "alt" | "option" => 0x3A,
        "ctrl" | "control" => 0x3B,
        "f1" => 0x7A,
        "f2" => 0x78,
        "f3" => 0x63,
        "f4" => 0x76,
        "f5" => 0x60,
        "f6" => 0x61,
        "f7" => 0x62,
        "f8" => 0x64,
        "f9" => 0x65,
        "f10" => 0x6D,
        "f11" => 0x67,
        "f12" => 0x6F,
        "home" => 0x73,
        "pageup" => 0x74,
        "delete" => 0x75,
        "end" => 0x77,
        "pagedown" => 0x79,
        "left" => 0x7B,
        "right" => 0x7C,
        "down" => 0x7D,
        "up" => 0x7E,
        _ => return None,
    };
    let need_shift = key.len() == 1 && key.bytes().next().is_some_and(|b| b.is_ascii_uppercase());
    Some((code, need_shift))
}

fn post_key(keycode: u16, flags: u64) -> bool {
    unsafe {
        let down = CGEventCreateKeyboardEvent(std::ptr::null_mut(), keycode, true);
        let up = CGEventCreateKeyboardEvent(std::ptr::null_mut(), keycode, false);
        if down.is_null() || up.is_null() {
            if !down.is_null() {
                CFRelease(down.cast());
            }
            if !up.is_null() {
                CFRelease(up.cast());
            }
            return false;
        }
        if flags != 0 {
            CGEventSetFlags(down, flags);
            CGEventSetFlags(up, flags);
        }
        CGEventPost(K_CG_HID_EVENT_TAP, down);
        CGEventPost(K_CG_HID_EVENT_TAP, up);
        CFRelease(down.cast());
        CFRelease(up.cast());
        true
    }
}

fn post_unicode_text(text: &str) -> bool {
    let utf16: Vec<u16> = text.encode_utf16().collect();
    if utf16.is_empty() {
        return true;
    }
    // CoreGraphics reliably handles up to ~20 UTF-16 code units per synthetic event.
    for chunk in utf16.chunks(16) {
        unsafe {
            let down = CGEventCreateKeyboardEvent(std::ptr::null_mut(), 0, true);
            let up = CGEventCreateKeyboardEvent(std::ptr::null_mut(), 0, false);
            if down.is_null() || up.is_null() {
                if !down.is_null() {
                    CFRelease(down.cast());
                }
                if !up.is_null() {
                    CFRelease(up.cast());
                }
                return false;
            }
            CGEventKeyboardSetUnicodeString(down, chunk.len(), chunk.as_ptr());
            CGEventKeyboardSetUnicodeString(up, chunk.len(), chunk.as_ptr());
            CGEventPost(K_CG_HID_EVENT_TAP, down);
            CGEventPost(K_CG_HID_EVENT_TAP, up);
            CFRelease(down.cast());
            CFRelease(up.cast());
        }
    }
    true
}

pub struct MacInput {
    left_held: bool,
}

impl MacInput {
    pub fn new() -> Self {
        Self { left_held: false }
    }
}

impl InputBackend for MacInput {
    fn probe_unavailable(&self) -> Option<&'static str> {
        if unsafe { !AXIsProcessTrusted() } {
            Some("input_permission")
        } else {
            None
        }
    }

    fn execute(&mut self, packet: InputPacket) -> bool {
        match packet {
            InputPacket::Move { dx, dy } => {
                let Some(pos) = current_cursor() else {
                    return false;
                };
                let next = CGPoint {
                    x: pos.x + dx as f64,
                    y: pos.y + dy as f64,
                };
                let ev_type = if self.left_held {
                    K_CG_EVENT_LEFT_MOUSE_DRAGGED
                } else {
                    K_CG_EVENT_MOUSE_MOVED
                };
                unsafe {
                    let ev = CGEventCreateMouseEvent(
                        std::ptr::null_mut(),
                        ev_type,
                        next,
                        K_CG_MOUSE_BUTTON_LEFT,
                    );
                    if ev.is_null() {
                        return false;
                    }
                    CGEventPost(K_CG_HID_EVENT_TAP, ev);
                    CFRelease(ev.cast());
                }
                true
            }
            InputPacket::Click { button, modifiers } => {
                let Some(pos) = current_cursor() else {
                    return false;
                };
                let (down_ty, up_ty, btn) = if button == 1 {
                    (
                        K_CG_EVENT_LEFT_MOUSE_DOWN,
                        K_CG_EVENT_LEFT_MOUSE_UP,
                        K_CG_MOUSE_BUTTON_LEFT,
                    )
                } else {
                    (
                        K_CG_EVENT_RIGHT_MOUSE_DOWN,
                        K_CG_EVENT_RIGHT_MOUSE_UP,
                        K_CG_MOUSE_BUTTON_RIGHT,
                    )
                };
                let flags = modifier_flags(modifiers);
                unsafe {
                    let down = CGEventCreateMouseEvent(std::ptr::null_mut(), down_ty, pos, btn);
                    let up = CGEventCreateMouseEvent(std::ptr::null_mut(), up_ty, pos, btn);
                    if down.is_null() || up.is_null() {
                        if !down.is_null() {
                            CFRelease(down.cast());
                        }
                        if !up.is_null() {
                            CFRelease(up.cast());
                        }
                        return false;
                    }
                    if flags != 0 {
                        CGEventSetFlags(down, flags);
                        CGEventSetFlags(up, flags);
                    }
                    CGEventPost(K_CG_HID_EVENT_TAP, down);
                    CGEventPost(K_CG_HID_EVENT_TAP, up);
                    CFRelease(down.cast());
                    CFRelease(up.cast());
                }
                true
            }
            InputPacket::Scroll { sx, sy } => {
                if sx == 0 && sy == 0 {
                    return true;
                }
                unsafe {
                    let ev = CGEventCreateScrollWheelEvent(
                        std::ptr::null_mut(),
                        K_CG_SCROLL_EVENT_UNIT_LINE,
                        2,
                        sy as i32,
                        sx as i32,
                    );
                    if ev.is_null() {
                        return false;
                    }
                    CGEventPost(K_CG_HID_EVENT_TAP, ev);
                    CFRelease(ev.cast());
                }
                true
            }
            InputPacket::Drag { pressed } => {
                let Some(pos) = current_cursor() else {
                    return false;
                };
                let ev_type = if pressed {
                    self.left_held = true;
                    K_CG_EVENT_LEFT_MOUSE_DOWN
                } else {
                    K_CG_EVENT_LEFT_MOUSE_UP
                };
                unsafe {
                    let ev = CGEventCreateMouseEvent(
                        std::ptr::null_mut(),
                        ev_type,
                        pos,
                        K_CG_MOUSE_BUTTON_LEFT,
                    );
                    if ev.is_null() {
                        return false;
                    }
                    CGEventPost(K_CG_HID_EVENT_TAP, ev);
                    CFRelease(ev.cast());
                }
                if !pressed {
                    self.left_held = false;
                }
                true
            }
            InputPacket::Text { text } => post_unicode_text(&text),
            InputPacket::KeyAction { modifiers, key } => {
                if key == "select_all" {
                    return post_key(0x00, FLAG_COMMAND);
                }
                if let Some((code, shift)) = mac_keycode(&key) {
                    let mut flags = modifier_flags(modifiers);
                    if shift {
                        flags |= FLAG_SHIFT;
                    }
                    return post_key(code, flags);
                }
                if key.chars().count() == 1 && modifiers == 0 {
                    return post_unicode_text(&key);
                }
                false
            }
        }
    }

    fn double_click(&mut self) -> bool {
        let Some(pos) = current_cursor() else {
            return false;
        };
        for count in [1i64, 2i64] {
            unsafe {
                let down = CGEventCreateMouseEvent(
                    std::ptr::null_mut(),
                    K_CG_EVENT_LEFT_MOUSE_DOWN,
                    pos,
                    K_CG_MOUSE_BUTTON_LEFT,
                );
                let up = CGEventCreateMouseEvent(
                    std::ptr::null_mut(),
                    K_CG_EVENT_LEFT_MOUSE_UP,
                    pos,
                    K_CG_MOUSE_BUTTON_LEFT,
                );
                if down.is_null() || up.is_null() {
                    if !down.is_null() {
                        CFRelease(down.cast());
                    }
                    if !up.is_null() {
                        CFRelease(up.cast());
                    }
                    return false;
                }
                CGEventSetIntegerValueField(down, K_CG_MOUSE_EVENT_CLICK_STATE, count);
                CGEventSetIntegerValueField(up, K_CG_MOUSE_EVENT_CLICK_STATE, count);
                CGEventPost(K_CG_HID_EVENT_TAP, down);
                CGEventPost(K_CG_HID_EVENT_TAP, up);
                CFRelease(down.cast());
                CFRelease(up.cast());
            }
            if count == 1 {
                thread::sleep(Duration::from_millis(120));
            }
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
