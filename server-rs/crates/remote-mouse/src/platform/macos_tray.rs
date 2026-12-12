//! Zero-dependency native macOS menu bar tray (`NSStatusBar`) via Objective-C runtime FFI.

use std::ffi::{c_char, c_void, CString};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use crate::config::{format_bps, metrics, APP_NAME};
use crate::log_info;
use crate::web::embedded::TRAY_ICON_PNG;

use super::tray::{run_headless, TrayCallbacks, TrayHandle};

type Id = *mut c_void;
type Sel = *mut c_void;
type Class = *mut c_void;
#[repr(C)] #[derive(Clone, Copy)] struct NSSize { width: f64, height: f64 }
#[repr(C)] #[derive(Clone, Copy)] struct NSPoint { x: f64, y: f64 }

extern "C" {
    fn objc_getClass(name: *const c_char) -> Class;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_allocateClassPair(superclass: Class, name: *const c_char, extra_bytes: usize) -> Class;
    fn objc_registerClassPair(cls: Class);
    fn class_addMethod(cls: Class, name: Sel, imp: *const c_void, types: *const c_char) -> bool;
    fn objc_msgSend();
    static _dispatch_main_q: c_void;
    fn dispatch_async_f(queue: *const c_void, context: *mut c_void, work: extern "C" fn(*mut c_void));
}

macro_rules! msg {
    ($obj:expr, $sel:expr => $ret:ty $(, ($arg:expr, $ty:ty))*) => {{
        let f: unsafe extern "C" fn(Id, Sel $(, $ty)*) -> $ret = std::mem::transmute(objc_msgSend as *const c_void);
        f($obj, sel($sel) $(, $arg)*)
    }};
}

unsafe fn cls(name: &str) -> Class { objc_getClass(CString::new(name).unwrap().as_ptr()) }
unsafe fn sel(name: &str) -> Sel { sel_registerName(CString::new(name).unwrap().as_ptr()) }
unsafe fn nsstring(text: &str) -> Id {
    let c = CString::new(text).unwrap_or_else(|_| CString::new("").unwrap());
    msg!(cls("NSString"), "stringWithUTF8String:" => Id, (c.as_ptr(), *const c_char))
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
fn state_cell() -> &'static Mutex<Option<MacTrayState>> { MAC_TRAY.get_or_init(|| Mutex::new(None)) }

extern "C" fn on_toggle_logs(_: Id, _: Sel, _: Id) {
    let action = state_cell().lock().unwrap().as_mut().map(|st| {
        st.logging_enabled = !st.logging_enabled;
        let title = if st.logging_enabled { "Disable Logs" } else { "Enable Logs" };
        unsafe { msg!(st.log_item, "setTitle:" => Id, (nsstring(title), Id)); }
        (Arc::clone(&st.callbacks.on_toggle_logging), st.logging_enabled)
    });
    if let Some((cb, on)) = action { log_info!("Tray toggled logging to {on}"); cb(on); }
}

extern "C" fn on_restart(_: Id, _: Sel, _: Id) {
    if let Some(cb) = state_cell().lock().unwrap().as_ref().map(|st| Arc::clone(&st.callbacks.on_restart)) {
        log_info!("Restart requested from tray icon");
        thread::spawn(move || cb());
    }
}

extern "C" fn on_quit(_: Id, _: Sel, _: Id) { log_info!("Stopping from tray icon..."); stop_app_on_main_thread(); }
extern "C" fn stop_main_work(_: *mut c_void) { stop_app_on_main_thread(); }

fn stop_app_on_main_thread() {
    let app = state_cell().lock().unwrap().as_ref().map(|st| {
        *st.rate_stop.0.lock().unwrap() = true;
        st.rate_stop.1.notify_all();
        st.app
    });
    if let Some(app) = app {
        unsafe {
            msg!(app, "stop:" => Id, (ptr::null_mut(), Id));
            let dummy = msg!(
                cls("NSEvent"),
                "otherEventWithType:location:modifierFlags:timestamp:windowNumber:context:subtype:data1:data2:" => Id,
                (15u64, u64), (NSPoint { x: 0.0, y: 0.0 }, NSPoint), (0u64, u64), (0.0f64, f64),
                (0isize, isize), (ptr::null_mut(), Id), (0i16, i16), (0isize, isize), (0isize, isize)
            );
            if !dummy.is_null() { msg!(app, "postEvent:atStart:" => (), (dummy, Id), (true, bool)); }
        }
    }
}

extern "C" fn set_title_work(ctx: *mut c_void) {
    let text = unsafe { Box::from_raw(ctx as *mut String) };
    let btn = state_cell().lock().unwrap().as_ref().map(|st| unsafe { msg!(st.status_item, "button" => Id) });
    if let Some(btn) = btn.filter(|b| !b.is_null()) { unsafe { msg!(btn, "setTitle:" => Id, (nsstring(&text), Id)); } }
}

fn dispatch_title(text: String) {
    unsafe { dispatch_async_f(ptr::addr_of!(_dispatch_main_q), Box::into_raw(Box::new(text)).cast(), set_title_work); }
}

pub fn set_show_rate(enabled: bool) {
    if !RUNNING.load(Ordering::Relaxed) { return; }
    let Some(rate_stop) = state_cell().lock().unwrap().as_ref().map(|st| Arc::clone(&st.rate_stop)) else { return };
    if enabled {
        *rate_stop.0.lock().unwrap() = false;
        let _ = thread::Builder::new().name("tray-rate".into()).spawn(move || {
            let mut prev = None;
            let mut stopped = rate_stop.0.lock().unwrap();
            while !*stopped {
                let (pps, bps) = metrics().get_current();
                let bps_s = format_bps(bps);
                let cur = (pps, bps_s.clone());
                if prev.as_ref() != Some(&cur) { prev = Some(cur); dispatch_title(format!(" {pps} {bps_s}")); }
                stopped = rate_stop.1.wait_timeout(stopped, Duration::from_secs(1)).unwrap().0;
            }
        });
    } else {
        *rate_stop.0.lock().unwrap() = true;
        rate_stop.1.notify_all();
        dispatch_title(String::new());
    }
}

pub fn request_quit() {
    if RUNNING.load(Ordering::Relaxed) {
        unsafe { dispatch_async_f(ptr::addr_of!(_dispatch_main_q), ptr::null_mut(), stop_main_work); }
    }
}

fn target_class() -> Class {
    static INIT: OnceLock<usize> = OnceLock::new();
    *INIT.get_or_init(|| unsafe {
        let name = CString::new("RemoteMouseMenuTarget").unwrap();
        let existing = objc_getClass(name.as_ptr());
        if !existing.is_null() { return existing as usize; }
        let new_cls = objc_allocateClassPair(cls("NSObject"), name.as_ptr(), 0);
        let sig = c"v@:@".as_ptr();
        for (s, f) in [("onToggleLogs:", on_toggle_logs as *const c_void), ("onRestart:", on_restart as *const c_void), ("onQuit:", on_quit as *const c_void)] {
            class_addMethod(new_cls, sel(s), f, sig);
        }
        objc_registerClassPair(new_cls);
        new_cls as usize
    }) as Class
}

unsafe fn add_item(menu: Id, title: &str, action: Option<&str>, target: Id) -> Id {
    let act = action.map(|a| sel(a)).unwrap_or(ptr::null_mut());
    let item = msg!(msg!(cls("NSMenuItem"), "alloc" => Id), "initWithTitle:action:keyEquivalent:" => Id, (nsstring(title), Id), (act, Sel), (nsstring(""), Id));
    if action.is_some() { msg!(item, "setTarget:" => Id, (target, Id)); } else { msg!(item, "setEnabled:" => (), (false, bool)); }
    msg!(menu, "addItem:" => Id, (item, Id));
    item
}

pub fn run(handle: Arc<TrayHandle>, callbacks: TrayCallbacks) {
    unsafe {
        let pool = msg!(msg!(cls("NSAutoreleasePool"), "alloc" => Id), "init" => Id);
        let app = msg!(cls("NSApplication"), "sharedApplication" => Id);
        if app.is_null() { msg!(pool, "drain" => Id); run_headless(handle, callbacks); return; }
        let _ = msg!(app, "setActivationPolicy:" => bool, (1isize, isize));
        let status_bar = msg!(cls("NSStatusBar"), "systemStatusBar" => Id);
        let status_item = msg!(status_bar, "statusItemWithLength:" => Id, (-1.0f64, f64));
        if status_item.is_null() { msg!(pool, "drain" => Id); run_headless(handle, callbacks); return; }
        let _ = msg!(status_item, "retain" => Id);

        let button = msg!(status_item, "button" => Id);
        if !button.is_null() {
            let data = msg!(cls("NSData"), "dataWithBytes:length:" => Id, (TRAY_ICON_PNG.as_ptr().cast(), *const c_void), (TRAY_ICON_PNG.len(), usize));
            let img = msg!(msg!(cls("NSImage"), "alloc" => Id), "initWithData:" => Id, (data, Id));
            if !img.is_null() {
                msg!(img, "setSize:" => (), (NSSize { width: 18.0, height: 18.0 }, NSSize));
                msg!(button, "setImage:" => Id, (img, Id));
                msg!(button, "setToolTip:" => Id, (nsstring(APP_NAME), Id));
            }
        }

        let target = msg!(msg!(target_class(), "alloc" => Id), "init" => Id);
        let menu = msg!(msg!(cls("NSMenu"), "alloc" => Id), "initWithTitle:" => Id, (nsstring(APP_NAME), Id));
        msg!(menu, "setAutoenablesItems:" => (), (false, bool));
        add_item(menu, &format!("Address: http://{}:{}", callbacks.ip_address, callbacks.port), None, target);
        let log_item = add_item(menu, if callbacks.initial_logging { "Disable Logs" } else { "Enable Logs" }, Some("onToggleLogs:"), target);
        add_item(menu, "Restart", Some("onRestart:"), target);
        add_item(menu, "Exit", Some("onQuit:"), target);
        msg!(status_item, "setMenu:" => Id, (menu, Id));

        let initial_logging = callbacks.initial_logging;
        *state_cell().lock().unwrap() = Some(MacTrayState {
            callbacks, logging_enabled: initial_logging, app, status_item, log_item,
            rate_stop: Arc::new((Mutex::new(true), Condvar::new())),
        });
        RUNNING.store(true, Ordering::SeqCst);
        if *handle.headless_stop.0.lock().unwrap() {
            stop_app_on_main_thread();
        } else {
            log_info!("Application minimized to macOS menu bar.");
            msg!(app, "run" => Id);
        }

        RUNNING.store(false, Ordering::SeqCst);
        if let Some(st) = state_cell().lock().unwrap().take() {
            *st.rate_stop.0.lock().unwrap() = true;
            st.rate_stop.1.notify_all();
            msg!(status_bar, "removeStatusItem:" => Id, (st.status_item, Id));
            (st.callbacks.on_exit)();
        }
        msg!(pool, "drain" => Id);
    }
}
