//! Zero-dependency native macOS menu bar tray (`NSStatusBar`) via Objective-C runtime FFI.
//! Zero polling when idle; optional rate display updates title on main queue only while enabled.

use std::ffi::{c_char, c_void, CString};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use crate::config::APP_NAME;
use crate::log_info;
use crate::metrics::{format_bps, metrics};
use crate::web::embedded::TRAY_ICON_PNG;

use super::tray::{run_headless, TrayCallbacks, TrayHandle};

type Id = *mut c_void;
type Sel = *mut c_void;
type Class = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct NSSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NSPoint {
    x: f64,
    y: f64,
}

extern "C" {
    fn objc_getClass(name: *const c_char) -> Class;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_allocateClassPair(superclass: Class, name: *const c_char, extra_bytes: usize) -> Class;
    fn objc_registerClassPair(cls: Class);
    fn class_addMethod(
        cls: Class,
        name: Sel,
        imp: *const c_void,
        types: *const c_char,
    ) -> bool;
    fn objc_msgSend();

    static _dispatch_main_q: c_void;
    fn dispatch_async_f(
        queue: *const c_void,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
}

#[inline]
unsafe fn cls(name: &str) -> Class {
    let c = CString::new(name).unwrap();
    objc_getClass(c.as_ptr())
}

#[inline]
unsafe fn sel(name: &str) -> Sel {
    let c = CString::new(name).unwrap();
    sel_registerName(c.as_ptr())
}

#[inline]
unsafe fn msg0(obj: Id, s: Sel) -> Id {
    let f: unsafe extern "C" fn(Id, Sel) -> Id = std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, s)
}

#[inline]
unsafe fn msg1_id(obj: Id, s: Sel, a1: Id) -> Id {
    let f: unsafe extern "C" fn(Id, Sel, Id) -> Id =
        std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, s, a1)
}

#[inline]
unsafe fn msg1_bool(obj: Id, s: Sel, a1: bool) {
    let f: unsafe extern "C" fn(Id, Sel, bool) = std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, s, a1);
}

#[inline]
unsafe fn msg1_isize(obj: Id, s: Sel, a1: isize) -> bool {
    let f: unsafe extern "C" fn(Id, Sel, isize) -> bool =
        std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, s, a1)
}

#[inline]
unsafe fn msg1_f64(obj: Id, s: Sel, a1: f64) -> Id {
    let f: unsafe extern "C" fn(Id, Sel, f64) -> Id =
        std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, s, a1)
}

#[inline]
unsafe fn msg1_size(obj: Id, s: Sel, a1: NSSize) {
    let f: unsafe extern "C" fn(Id, Sel, NSSize) =
        std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, s, a1);
}

#[inline]
unsafe fn msg2_bytes(obj: Id, s: Sel, bytes: *const c_void, len: usize) -> Id {
    let f: unsafe extern "C" fn(Id, Sel, *const c_void, usize) -> Id =
        std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, s, bytes, len)
}

#[inline]
unsafe fn msg3_menuitem(obj: Id, s: Sel, title: Id, action: Sel, key: Id) -> Id {
    let f: unsafe extern "C" fn(Id, Sel, Id, Sel, Id) -> Id =
        std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, s, title, action, key)
}

#[inline]
unsafe fn msg2_id_bool(obj: Id, s: Sel, a1: Id, a2: bool) {
    let f: unsafe extern "C" fn(Id, Sel, Id, bool) =
        std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, s, a1, a2);
}

unsafe fn nsstring(text: &str) -> Id {
    let c = CString::new(text).unwrap_or_else(|_| CString::new("").unwrap());
    let f: unsafe extern "C" fn(Class, Sel, *const c_char) -> Id =
        std::mem::transmute(objc_msgSend as *const c_void);
    f(cls("NSString"), sel("stringWithUTF8String:"), c.as_ptr())
}

struct MacTrayState {
    callbacks: TrayCallbacks,
    logging_enabled: bool,
    app: Id,
    status_item: Id,
    log_item: Id,
    rate_stop: Arc<(Mutex<bool>, Condvar)>,
}

unsafe impl Send for MacTrayState {}

static MAC_TRAY: OnceLock<Mutex<Option<MacTrayState>>> = OnceLock::new();
static RUNNING: AtomicBool = AtomicBool::new(false);

fn state_cell() -> &'static Mutex<Option<MacTrayState>> {
    MAC_TRAY.get_or_init(|| Mutex::new(None))
}

extern "C" fn on_toggle_logs(_this: Id, _cmd: Sel, _sender: Id) {
    let action = {
        let mut guard = state_cell().lock().unwrap();
        guard.as_mut().map(|st| {
            st.logging_enabled = !st.logging_enabled;
            let next_title = if st.logging_enabled {
                "Disable Logs"
            } else {
                "Enable Logs"
            };
            unsafe {
                msg1_id(st.log_item, sel("setTitle:"), nsstring(next_title));
            }
            (Arc::clone(&st.callbacks.on_toggle_logging), st.logging_enabled)
        })
    };
    if let Some((cb, enabled)) = action {
        log_info!("Tray toggled logging to {enabled}");
        cb(enabled);
    }
}

extern "C" fn on_restart(_this: Id, _cmd: Sel, _sender: Id) {
    let cb = {
        let guard = state_cell().lock().unwrap();
        guard.as_ref().map(|st| Arc::clone(&st.callbacks.on_restart))
    };
    if let Some(cb) = cb {
        log_info!("Restart requested from tray icon");
        thread::spawn(move || cb());
    }
}

extern "C" fn on_quit(_this: Id, _cmd: Sel, _sender: Id) {
    log_info!("Stopping from tray icon...");
    stop_app_on_main_thread();
}

extern "C" fn stop_main_work(_ctx: *mut c_void) {
    stop_app_on_main_thread();
}

fn stop_app_on_main_thread() {
    let app = {
        let guard = state_cell().lock().unwrap();
        guard.as_ref().map(|st| {
            let (lock, cvar) = &*st.rate_stop;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
            st.app
        })
    };
    if let Some(app) = app {
        unsafe {
            msg1_id(app, sel("stop:"), ptr::null_mut());
            // Post a dummy application-defined event so [NSApp run] exits immediately.
            let ev_cls = cls("NSEvent");
            let make_ev: unsafe extern "C" fn(
                Class,
                Sel,
                u64,
                NSPoint,
                u64,
                f64,
                isize,
                Id,
                i16,
                isize,
                isize,
            ) -> Id = std::mem::transmute(objc_msgSend as *const c_void);
            let dummy = make_ev(
                ev_cls,
                sel("otherEventWithType:location:modifierFlags:timestamp:windowNumber:context:subtype:data1:data2:"),
                15, // NSEventTypeApplicationDefined
                NSPoint { x: 0.0, y: 0.0 },
                0,
                0.0,
                0,
                ptr::null_mut(),
                0,
                0,
                0,
            );
            if !dummy.is_null() {
                msg2_id_bool(app, sel("postEvent:atStart:"), dummy, true);
            }
        }
    }
}

extern "C" fn set_title_work(ctx: *mut c_void) {
    let text = unsafe { Box::from_raw(ctx as *mut String) };
    let button = {
        let guard = state_cell().lock().unwrap();
        guard
            .as_ref()
            .map(|st| unsafe { msg0(st.status_item, sel("button")) })
    };
    if let Some(btn) = button {
        if !btn.is_null() {
            unsafe {
                msg1_id(btn, sel("setTitle:"), nsstring(&text));
            }
        }
    }
}

fn dispatch_title(text: String) {
    let boxed = Box::into_raw(Box::new(text)) as *mut c_void;
    unsafe {
        dispatch_async_f(ptr::addr_of!(_dispatch_main_q), boxed, set_title_work);
    }
}

pub fn set_show_rate(enabled: bool) {
    if !RUNNING.load(Ordering::Relaxed) {
        return;
    }
    let rate_stop = {
        let guard = state_cell().lock().unwrap();
        guard.as_ref().map(|st| Arc::clone(&st.rate_stop))
    };
    let Some(rate_stop) = rate_stop else {
        return;
    };

    if enabled {
        let (lock, _) = &*rate_stop;
        *lock.lock().unwrap() = false;
        let stop_clone = Arc::clone(&rate_stop);
        let _ = thread::Builder::new()
            .name("tray-rate".into())
            .spawn(move || {
                let mut prev: Option<(u64, String)> = None;
                let (lock, cvar) = &*stop_clone;
                let mut stopped = lock.lock().unwrap();
                while !*stopped {
                    let (pps, bps) = metrics().get_current();
                    let bps_s = format_bps(bps);
                    let cur = (pps, bps_s.clone());
                    if prev.as_ref() != Some(&cur) {
                        prev = Some(cur);
                        dispatch_title(format!(" {pps} {bps_s}"));
                    }
                    let (next, _) = cvar.wait_timeout(stopped, Duration::from_secs(1)).unwrap();
                    stopped = next;
                }
            });
    } else {
        let (lock, cvar) = &*rate_stop;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
        dispatch_title(String::new());
    }
}

pub fn request_quit() {
    if RUNNING.load(Ordering::Relaxed) {
        unsafe {
            dispatch_async_f(ptr::addr_of!(_dispatch_main_q), ptr::null_mut(), stop_main_work);
        }
    }
}

fn target_class() -> Class {
    static CLASS_INIT: OnceLock<usize> = OnceLock::new();
    let ptr_val = *CLASS_INIT.get_or_init(|| unsafe {
        let name = CString::new("RemoteMouseMenuTarget").unwrap();
        let existing = objc_getClass(name.as_ptr());
        if !existing.is_null() {
            return existing as usize;
        }
        let superclass = cls("NSObject");
        let new_cls = objc_allocateClassPair(superclass, name.as_ptr(), 0);
        let sig = CString::new("v@:@").unwrap();
        class_addMethod(
            new_cls,
            sel("onToggleLogs:"),
            on_toggle_logs as *const c_void,
            sig.as_ptr(),
        );
        class_addMethod(
            new_cls,
            sel("onRestart:"),
            on_restart as *const c_void,
            sig.as_ptr(),
        );
        class_addMethod(
            new_cls,
            sel("onQuit:"),
            on_quit as *const c_void,
            sig.as_ptr(),
        );
        objc_registerClassPair(new_cls);
        new_cls as usize
    });
    ptr_val as Class
}

pub fn run(handle: Arc<TrayHandle>, callbacks: TrayCallbacks) {
    unsafe {
        let pool = msg0(msg0(cls("NSAutoreleasePool"), sel("alloc")), sel("init"));
        let app = msg0(cls("NSApplication"), sel("sharedApplication"));
        if app.is_null() {
            msg0(pool, sel("drain"));
            run_headless(handle, callbacks);
            return;
        }
        // Accessory policy: menu-bar app without a Dock icon.
        let _ = msg1_isize(app, sel("setActivationPolicy:"), 1);

        let status_bar = msg0(cls("NSStatusBar"), sel("systemStatusBar"));
        let status_item = msg1_f64(status_bar, sel("statusItemWithLength:"), -1.0);
        if status_item.is_null() {
            msg0(pool, sel("drain"));
            run_headless(handle, callbacks);
            return;
        }
        let _ = msg0(status_item, sel("retain"));

        let button = msg0(status_item, sel("button"));
        if !button.is_null() {
            let data = msg2_bytes(
                cls("NSData"),
                sel("dataWithBytes:length:"),
                TRAY_ICON_PNG.as_ptr().cast(),
                TRAY_ICON_PNG.len(),
            );
            let image = msg1_id(
                msg0(cls("NSImage"), sel("alloc")),
                sel("initWithData:"),
                data,
            );
            if !image.is_null() {
                msg1_size(
                    image,
                    sel("setSize:"),
                    NSSize {
                        width: 18.0,
                        height: 18.0,
                    },
                );
                msg1_id(button, sel("setImage:"), image);
                msg1_id(button, sel("setToolTip:"), nsstring(APP_NAME));
            }
        }

        let target = msg0(msg0(target_class(), sel("alloc")), sel("init"));
        let menu = msg1_id(
            msg0(cls("NSMenu"), sel("alloc")),
            sel("initWithTitle:"),
            nsstring(APP_NAME),
        );
        msg1_bool(menu, sel("setAutoenablesItems:"), false);

        let addr_text = format!("Address: http://{}:{}", callbacks.ip_address, callbacks.port);
        let addr_item = msg3_menuitem(
            msg0(cls("NSMenuItem"), sel("alloc")),
            sel("initWithTitle:action:keyEquivalent:"),
            nsstring(&addr_text),
            ptr::null_mut(),
            nsstring(""),
        );
        msg1_bool(addr_item, sel("setEnabled:"), false);
        msg1_id(menu, sel("addItem:"), addr_item);

        let log_title = if callbacks.initial_logging {
            "Disable Logs"
        } else {
            "Enable Logs"
        };
        let log_item = msg3_menuitem(
            msg0(cls("NSMenuItem"), sel("alloc")),
            sel("initWithTitle:action:keyEquivalent:"),
            nsstring(log_title),
            sel("onToggleLogs:"),
            nsstring(""),
        );
        msg1_id(log_item, sel("setTarget:"), target);
        msg1_id(menu, sel("addItem:"), log_item);

        let restart_item = msg3_menuitem(
            msg0(cls("NSMenuItem"), sel("alloc")),
            sel("initWithTitle:action:keyEquivalent:"),
            nsstring("Restart"),
            sel("onRestart:"),
            nsstring(""),
        );
        msg1_id(restart_item, sel("setTarget:"), target);
        msg1_id(menu, sel("addItem:"), restart_item);

        let quit_item = msg3_menuitem(
            msg0(cls("NSMenuItem"), sel("alloc")),
            sel("initWithTitle:action:keyEquivalent:"),
            nsstring("Exit"),
            sel("onQuit:"),
            nsstring(""),
        );
        msg1_id(quit_item, sel("setTarget:"), target);
        msg1_id(menu, sel("addItem:"), quit_item);

        msg1_id(status_item, sel("setMenu:"), menu);

        let initial_logging = callbacks.initial_logging;
        *state_cell().lock().unwrap() = Some(MacTrayState {
            callbacks,
            logging_enabled: initial_logging,
            app,
            status_item,
            log_item,
            rate_stop: Arc::new((Mutex::new(true), Condvar::new())),
        });
        RUNNING.store(true, Ordering::SeqCst);

        // If SIGTERM arrived before run() reached here, exit immediately.
        if *handle.headless_stop.0.lock().unwrap() {
            stop_app_on_main_thread();
        } else {
            log_info!("Application minimized to macOS menu bar.");
            msg0(app, sel("run"));
        }

        RUNNING.store(false, Ordering::SeqCst);
        let taken = state_cell().lock().unwrap().take();
        if let Some(st) = taken {
            let (lock, cvar) = &*st.rate_stop;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
            msg1_id(status_bar, sel("removeStatusItem:"), st.status_item);
            (st.callbacks.on_exit)();
        }
        msg0(pool, sel("drain"));
    }
}
