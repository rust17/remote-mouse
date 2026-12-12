use std::ffi::c_void;
use std::ptr::null_mut;
use std::thread;
use std::time::Duration;

use crate::protocol::InputPacket;
use super::input::InputBackend;

#[repr(C)]
#[derive(Clone, Copy)]
struct CGPoint { x: f64, y: f64 }
type CGEventRef = *mut c_void;

const TAP: u32 = 0;
const LEFT_DOWN: u32 = 1;
const LEFT_UP: u32 = 2;
const RIGHT_DOWN: u32 = 3;
const RIGHT_UP: u32 = 4;
const MOVED: u32 = 5;
const LEFT_DRAGGED: u32 = 6;
const BTN_LEFT: u32 = 0;
const BTN_RIGHT: u32 = 1;
const CLICK_STATE: u32 = 1;
const SCROLL_LINE: u32 = 1;

const FLAG_SHIFT: u64 = 0x0002_0000;
const FLAG_CTRL: u64 = 0x0004_0000;
const FLAG_ALT: u64 = 0x0008_0000;
const FLAG_CMD: u64 = 0x0010_0000;

extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn CGEventCreate(src: *mut c_void) -> CGEventRef;
    fn CGEventGetLocation(ev: CGEventRef) -> CGPoint;
    fn CGEventCreateMouseEvent(src: *mut c_void, ty: u32, pos: CGPoint, btn: u32) -> CGEventRef;
    fn CGEventCreateScrollWheelEvent(src: *mut c_void, units: u32, count: u32, w1: i32, ...) -> CGEventRef;
    fn CGEventCreateKeyboardEvent(src: *mut c_void, vk: u16, down: bool) -> CGEventRef;
    fn CGEventKeyboardSetUnicodeString(ev: CGEventRef, len: usize, s: *const u16);
    fn CGEventSetFlags(ev: CGEventRef, flags: u64);
    fn CGEventSetIntegerValueField(ev: CGEventRef, field: u32, value: i64);
    fn CGEventPost(tap: u32, ev: CGEventRef);
    fn CFRelease(cf: *const c_void);
}

fn current_cursor() -> Option<CGPoint> {
    unsafe {
        let ev = CGEventCreate(null_mut());
        if ev.is_null() { return None; }
        let pos = CGEventGetLocation(ev);
        CFRelease(ev.cast());
        Some(pos)
    }
}

fn post_one(ev: CGEventRef) -> bool {
    if ev.is_null() { return false; }
    unsafe { CGEventPost(TAP, ev); CFRelease(ev.cast()); }
    true
}

fn post_pair(down: CGEventRef, up: CGEventRef, flags: u64, click_state: Option<i64>) -> bool {
    unsafe {
        if down.is_null() || up.is_null() {
            if !down.is_null() { CFRelease(down.cast()); }
            if !up.is_null() { CFRelease(up.cast()); }
            return false;
        }
        if flags != 0 { CGEventSetFlags(down, flags); CGEventSetFlags(up, flags); }
        if let Some(c) = click_state { CGEventSetIntegerValueField(down, CLICK_STATE, c); CGEventSetIntegerValueField(up, CLICK_STATE, c); }
        CGEventPost(TAP, down); CGEventPost(TAP, up);
        CFRelease(down.cast()); CFRelease(up.cast());
    }
    true
}

fn modifier_flags(mask: u8) -> u64 {
    [FLAG_CTRL, FLAG_SHIFT, FLAG_ALT, FLAG_CMD].iter().enumerate().fold(0, |acc, (i, &f)| if mask & (1 << i) != 0 { acc | f } else { acc })
}

fn mac_keycode(key: &str) -> Option<(u16, bool)> {
    let code = match key.to_ascii_lowercase().as_str() {
        "a" => 0x00, "s" => 0x01, "d" => 0x02, "f" => 0x03, "h" => 0x04, "g" => 0x05, "z" => 0x06,
        "x" => 0x07, "c" => 0x08, "v" => 0x09, "b" => 0x0B, "q" => 0x0C, "w" => 0x0D, "e" => 0x0E,
        "r" => 0x0F, "y" => 0x10, "t" => 0x11, "1" => 0x12, "2" => 0x13, "3" => 0x14, "4" => 0x15,
        "6" => 0x16, "5" => 0x17, "=" => 0x18, "9" => 0x19, "7" => 0x1A, "-" => 0x1B, "8" => 0x1C,
        "0" => 0x1D, "]" => 0x1E, "o" => 0x1F, "u" => 0x20, "[" => 0x21, "i" => 0x22, "p" => 0x23,
        "enter" | "return" => 0x24, "l" => 0x25, "j" => 0x26, "'" => 0x27, "k" => 0x28, ";" => 0x29,
        "\\" => 0x2A, "," => 0x2B, "/" => 0x2C, "n" => 0x2D, "m" => 0x2E, "." => 0x2F, "tab" => 0x30,
        "space" | " " => 0x31, "`" => 0x32, "backspace" => 0x33, "esc" | "escape" => 0x35,
        "win" | "cmd" | "command" | "meta" => 0x37, "shift" => 0x38, "capslock" => 0x39,
        "alt" | "option" => 0x3A, "ctrl" | "control" => 0x3B,
        "f1" => 0x7A, "f2" => 0x78, "f3" => 0x63, "f4" => 0x76, "f5" => 0x60, "f6" => 0x61,
        "f7" => 0x62, "f8" => 0x64, "f9" => 0x65, "f10" => 0x6D, "f11" => 0x67, "f12" => 0x6F,
        "home" => 0x73, "pageup" => 0x74, "delete" => 0x75, "end" => 0x77, "pagedown" => 0x79,
        "left" => 0x7B, "right" => 0x7C, "down" => 0x7D, "up" => 0x7E,
        _ => return None,
    };
    Some((code, key.len() == 1 && key.as_bytes()[0].is_ascii_uppercase()))
}

fn post_key(vk: u16, flags: u64) -> bool {
    unsafe { post_pair(CGEventCreateKeyboardEvent(null_mut(), vk, true), CGEventCreateKeyboardEvent(null_mut(), vk, false), flags, None) }
}

fn post_unicode_text(text: &str) -> bool {
    let utf16: Vec<u16> = text.encode_utf16().collect();
    utf16.chunks(16).all(|chunk| unsafe {
        let (down, up) = (CGEventCreateKeyboardEvent(null_mut(), 0, true), CGEventCreateKeyboardEvent(null_mut(), 0, false));
        if !down.is_null() && !up.is_null() {
            CGEventKeyboardSetUnicodeString(down, chunk.len(), chunk.as_ptr());
            CGEventKeyboardSetUnicodeString(up, chunk.len(), chunk.as_ptr());
        }
        post_pair(down, up, 0, None)
    })
}

pub struct MacInput { left_held: bool }
impl MacInput { pub fn new() -> Self { Self { left_held: false } } }

impl InputBackend for MacInput {
    fn probe_unavailable(&self) -> Option<&'static str> {
        unsafe { (!AXIsProcessTrusted()).then_some("input_permission") }
    }

    fn execute(&mut self, packet: InputPacket) -> bool {
        match packet {
            InputPacket::Move { dx, dy } => {
                let Some(pos) = current_cursor() else { return false };
                let next = CGPoint { x: pos.x + dx as f64, y: pos.y + dy as f64 };
                post_one(unsafe { CGEventCreateMouseEvent(null_mut(), if self.left_held { LEFT_DRAGGED } else { MOVED }, next, BTN_LEFT) })
            }
            InputPacket::Click { button, modifiers } => {
                let Some(pos) = current_cursor() else { return false };
                let (dt, ut, btn) = if button == 1 { (LEFT_DOWN, LEFT_UP, BTN_LEFT) } else { (RIGHT_DOWN, RIGHT_UP, BTN_RIGHT) };
                unsafe { post_pair(CGEventCreateMouseEvent(null_mut(), dt, pos, btn), CGEventCreateMouseEvent(null_mut(), ut, pos, btn), modifier_flags(modifiers), None) }
            }
            InputPacket::Scroll { sx, sy } => {
                (sx == 0 && sy == 0) || post_one(unsafe { CGEventCreateScrollWheelEvent(null_mut(), SCROLL_LINE, 2, sy as i32, sx as i32) })
            }
            InputPacket::Drag { pressed } => {
                let Some(pos) = current_cursor() else { return false };
                if pressed { self.left_held = true; }
                let ok = post_one(unsafe { CGEventCreateMouseEvent(null_mut(), if pressed { LEFT_DOWN } else { LEFT_UP }, pos, BTN_LEFT) });
                if !pressed && ok { self.left_held = false; }
                ok
            }
            InputPacket::Text { text } => post_unicode_text(&text),
            InputPacket::KeyAction { modifiers, key } => {
                if key == "select_all" { return post_key(0x00, FLAG_CMD); }
                if let Some((code, shift)) = mac_keycode(&key) {
                    return post_key(code, modifier_flags(modifiers) | if shift { FLAG_SHIFT } else { 0 });
                }
                key.chars().count() == 1 && modifiers == 0 && post_unicode_text(&key)
            }
        }
    }

    fn double_click(&mut self) -> bool {
        let Some(pos) = current_cursor() else { return false };
        for count in [1i64, 2i64] {
            let ok = unsafe {
                post_pair(
                    CGEventCreateMouseEvent(null_mut(), LEFT_DOWN, pos, BTN_LEFT),
                    CGEventCreateMouseEvent(null_mut(), LEFT_UP, pos, BTN_LEFT),
                    0, Some(count),
                )
            };
            if !ok { return false; }
            if count == 1 { thread::sleep(Duration::from_millis(120)); }
        }
        true
    }

    fn media_key(&mut self, key: &str) -> bool {
        self.execute(InputPacket::KeyAction { modifiers: 0, key: key.to_string() })
    }
}
