//! Zero-polling native system tray UI (Windows Win32 / macOS NSStatusBar / Linux headless).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

#[allow(dead_code)]
pub struct TrayCallbacks {
    pub port: u16,
    pub ip_address: String,
    pub initial_logging: bool,
    pub on_restart: Arc<dyn Fn() + Send + Sync>,
    pub on_exit: Arc<dyn Fn() + Send + Sync>,
    pub on_toggle_logging: Arc<dyn Fn(bool) + Send + Sync>,
}

pub struct TrayHandle {
    show_rate: Arc<AtomicBool>,
    #[cfg(windows)] hwnd: Arc<Mutex<isize>>,
    pub(crate) headless_stop: Arc<(Mutex<bool>, Condvar)>,
}

impl TrayHandle {
    pub fn set_show_rate(&self, enabled: bool) {
        if self.show_rate.swap(enabled, Ordering::SeqCst) == enabled { return; }
        #[cfg(windows)]
        if let raw @ 1.. | raw @ ..=-1 = *self.hwnd.lock().unwrap() {
            unsafe { windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(raw as _, windows_tray::WM_APP_RATE_TOGGLE, usize::from(enabled), 0); }
        }
        #[cfg(target_os = "macos")]
        super::macos_tray::set_show_rate(enabled);
    }

    #[allow(dead_code)]
    pub fn request_quit(&self) {
        #[cfg(windows)]
        if let raw @ 1.. | raw @ ..=-1 = *self.hwnd.lock().unwrap() {
            unsafe { windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(raw as _, windows_sys::Win32::UI::WindowsAndMessaging::WM_CLOSE, 0, 0); }
        }
        #[cfg(target_os = "macos")]
        super::macos_tray::request_quit();
        *self.headless_stop.0.lock().unwrap() = true;
        self.headless_stop.1.notify_all();
    }
}

pub fn create_tray_handle() -> Arc<TrayHandle> {
    Arc::new(TrayHandle {
        show_rate: Arc::new(AtomicBool::new(false)),
        #[cfg(windows)] hwnd: Arc::new(Mutex::new(0)),
        headless_stop: Arc::new((Mutex::new(false), Condvar::new())),
    })
}

pub fn run_headless(handle: Arc<TrayHandle>, callbacks: TrayCallbacks) {
    let mut stopped = handle.headless_stop.0.lock().unwrap();
    while !*stopped { stopped = handle.headless_stop.1.wait(stopped).unwrap(); }
    (callbacks.on_exit)();
}

pub fn run_tray(handle: Arc<TrayHandle>, callbacks: TrayCallbacks) {
    #[cfg(windows)] { windows_tray::run(handle, callbacks); }
    #[cfg(target_os = "macos")] { super::macos_tray::run(handle, callbacks); }
    #[cfg(not(any(windows, target_os = "macos")))] { run_headless(handle, callbacks); }
}

#[cfg(windows)]
mod windows_tray {
    use std::ptr;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex, OnceLock};
    use std::thread;

    use windows_input_proto::win::to_wide;
    use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        CreateBitmap, CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject,
        DrawTextW, SelectObject, SetBkMode, SetTextColor, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
        DIB_RGB_COLORS, DT_LEFT, DT_NOCLIP, DT_RIGHT, DT_SINGLELINE, DT_TOP, HDC, TRANSPARENT,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
        DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
        KillTimer, LoadIconW, PostMessageW, PostQuitMessage, RegisterClassW, SetForegroundWindow,
        SetTimer, TrackPopupMenu, TranslateMessage, HICON, ICONINFO, IDI_APPLICATION, MF_GRAYED,
        MF_STRING, MSG, TPM_BOTTOMALIGN, TPM_LEFTALIGN, WM_APP, WM_CLOSE, WM_COMMAND, WM_DESTROY,
        WM_NULL, WM_RBUTTONUP, WM_TIMER, WNDCLASSW,
    };

    use crate::config::{format_bps, metrics, APP_NAME};
    use crate::log_info;
    use crate::web::embedded::TRAY_ICON_PNG;
    use super::{TrayCallbacks, TrayHandle};

    const WM_TRAY_ICON: u32 = WM_APP + 1;
    pub const WM_APP_RATE_TOGGLE: u32 = WM_APP + 2;
    const RATE_TIMER_ID: usize = 1;
    const CMD_TOGGLE_LOG: usize = 1001;
    const CMD_RESTART: usize = 1004;
    const CMD_EXIT: usize = 1005;

    struct TrayState {
        handle: Arc<TrayHandle>,
        callbacks: TrayCallbacks,
        logging_enabled: bool,
        base_rgba: Option<(u32, u32, Vec<u8>)>,
        base_icon: HICON,
        current_icon: HICON,
        last_rate: Option<(u64, String)>,
    }
    unsafe impl Send for TrayState {}

    static TRAY_STATE: OnceLock<Mutex<Option<TrayState>>> = OnceLock::new();
    fn state_cell() -> &'static Mutex<Option<TrayState>> { TRAY_STATE.get_or_init(|| Mutex::new(None)) }

    fn decode_base_png() -> Option<(u32, u32, Vec<u8>)> {
        let mut dec = png::Decoder::new(TRAY_ICON_PNG);
        dec.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
        let mut r = dec.read_info().ok()?;
        let mut buf = vec![0u8; r.output_buffer_size()];
        let info = r.next_frame(&mut buf).ok()?;
        buf.truncate(info.buffer_size());
        Some((info.width, info.height, buf))
    }

    unsafe fn draw_outlined_text(hdc: HDC, text: &str, rect: &mut RECT, color: COLORREF, flags: u32) {
        let wide = to_wide(text);
        let len = (wide.len() - 1) as i32;
        SetTextColor(hdc, 0);
        for dx in -1..=1 {
            for dy in -1..=1 {
                if dx != 0 || dy != 0 {
                    let mut r = RECT { left: rect.left + dx, top: rect.top + dy, right: rect.right + dx, bottom: rect.bottom + dy };
                    DrawTextW(hdc, wide.as_ptr(), len, &mut r, flags | DT_SINGLELINE | DT_NOCLIP);
                }
            }
        }
        SetTextColor(hdc, color);
        DrawTextW(hdc, wide.as_ptr(), len, rect, flags | DT_SINGLELINE | DT_NOCLIP);
    }

    unsafe fn create_hicon(w: u32, h: u32, rgba: &[u8], overlay: Option<(&str, &str)>) -> HICON {
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader = BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: w as i32, biHeight: -(h as i32), biPlanes: 1, biBitCount: 32, biCompression: BI_RGB, ..std::mem::zeroed() };
        let mut bits = ptr::null_mut();
        let hdc = CreateCompatibleDC(ptr::null_mut());
        let hbm_color = CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
        if hbm_color.is_null() || bits.is_null() { DeleteDC(hdc); return LoadIconW(ptr::null_mut(), IDI_APPLICATION); }

        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
        for (s, d) in rgba.chunks_exact(4).zip(dst.chunks_exact_mut(4)) { d.copy_from_slice(&[s[2], s[1], s[0], s[3]]); }

        if let Some((pps, bps)) = overlay {
            let old_bm = SelectObject(hdc, hbm_color);
            let font = CreateFontW(-((h as i32) * 2 / 5).max(12), 0, 0, 0, 700, 0, 0, 0, 0, 0, 0, 0, 0, to_wide("Segoe UI").as_ptr());
            let old_font = SelectObject(hdc, font);
            SetBkMode(hdc, TRANSPARENT as i32);
            let pad = (h as i32 / 20).max(1);
            draw_outlined_text(hdc, pps, &mut RECT { left: pad, top: pad, right: w as i32 - pad, bottom: h as i32 }, 0x00FF_FFFF, DT_LEFT | DT_TOP);
            draw_outlined_text(hdc, bps, &mut RECT { left: pad, top: h as i32 / 2, right: w as i32 - pad, bottom: h as i32 - pad }, 0x0000_FF00, DT_RIGHT | DT_TOP);
            for px in dst.chunks_exact_mut(4) { if (px[0] | px[1] | px[2]) != 0 && px[3] == 0 { px[3] = 255; } }
            SelectObject(hdc, old_font); DeleteObject(font); SelectObject(hdc, old_bm);
        }

        let mask = vec![0u8; ((w + 7) / 8 * h) as usize];
        let hbm_mask = CreateBitmap(w as i32, h as i32, 1, 1, mask.as_ptr().cast());
        let icon = CreateIconIndirect(&ICONINFO { fIcon: 1, xHotspot: 0, yHotspot: 0, hbmMask: hbm_mask, hbmColor: hbm_color });
        DeleteObject(hbm_mask); DeleteObject(hbm_color); DeleteDC(hdc);
        if icon.is_null() { LoadIconW(ptr::null_mut(), IDI_APPLICATION) } else { icon }
    }

    unsafe fn update_icon(hwnd: HWND, icon: HICON, action: u32) {
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd; nid.uID = 1; nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY_ICON; nid.hIcon = icon;
        for (d, &s) in nid.szTip.iter_mut().zip(to_wide(APP_NAME).iter()) { *d = s; }
        Shell_NotifyIconW(action, &nid);
    }

    unsafe fn show_menu(hwnd: HWND) {
        let Some((addr, log_txt)) = state_cell().lock().unwrap().as_ref().map(|st| (
            format!("Address: http://{}:{}", st.callbacks.ip_address, st.callbacks.port),
            if st.logging_enabled { "Disable Logs" } else { "Enable Logs" },
        )) else { return };
        let menu = CreatePopupMenu();
        AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, to_wide(&addr).as_ptr());
        AppendMenuW(menu, MF_STRING, CMD_TOGGLE_LOG, to_wide(log_txt).as_ptr());
        AppendMenuW(menu, MF_STRING, CMD_RESTART, to_wide("Restart").as_ptr());
        AppendMenuW(menu, MF_STRING, CMD_EXIT, to_wide("Exit").as_ptr());
        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        TrackPopupMenu(menu, TPM_LEFTALIGN | TPM_BOTTOMALIGN, pt.x, pt.y, 0, hwnd, ptr::null());
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
    }

    unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            WM_TRAY_ICON => { if (lparam as u32) == WM_RBUTTONUP { show_menu(hwnd); } 0 }
            WM_APP_RATE_TOGGLE => {
                if wparam != 0 {
                    if let Some(st) = state_cell().lock().unwrap().as_mut() { if st.base_rgba.is_none() { st.base_rgba = decode_base_png(); } }
                    SetTimer(hwnd, RATE_TIMER_ID, 1000, None);
                } else {
                    KillTimer(hwnd, RATE_TIMER_ID);
                    if let Some(st) = state_cell().lock().unwrap().as_mut() {
                        st.last_rate = None; st.base_rgba = None;
                        if st.current_icon != st.base_icon { DestroyIcon(st.current_icon); st.current_icon = st.base_icon; update_icon(hwnd, st.base_icon, NIM_MODIFY); }
                    }
                }
                0
            }
            WM_TIMER if wparam == RATE_TIMER_ID => {
                if let Some(st) = state_cell().lock().unwrap().as_mut().filter(|s| s.handle.show_rate.load(Ordering::Relaxed)) {
                    let (pps, bps) = metrics().get_current();
                    let bps_s = format_bps(bps);
                    let cur = (pps, bps_s.clone());
                    if st.last_rate.as_ref() != Some(&cur) {
                        st.last_rate = Some(cur);
                        if let Some((w, h, ref rgba)) = st.base_rgba {
                            let next = create_hicon(w, h, rgba, Some((&pps.to_string(), &bps_s)));
                            if st.current_icon != st.base_icon { DestroyIcon(st.current_icon); }
                            st.current_icon = next;
                            update_icon(hwnd, next, NIM_MODIFY);
                        }
                    }
                }
                0
            }
            WM_COMMAND => {
                match wparam & 0xFFFF {
                    CMD_TOGGLE_LOG => {
                        let act = state_cell().lock().unwrap().as_mut().map(|st| { st.logging_enabled = !st.logging_enabled; (Arc::clone(&st.callbacks.on_toggle_logging), st.logging_enabled) });
                        if let Some((cb, on)) = act { log_info!("Tray toggled logging to {on}"); cb(on); }
                    }
                    CMD_RESTART => if let Some(cb) = state_cell().lock().unwrap().as_ref().map(|st| Arc::clone(&st.callbacks.on_restart)) {
                        log_info!("Restart requested from tray icon");
                        thread::spawn(move || cb());
                    },
                    CMD_EXIT => { DestroyWindow(hwnd); }
                    _ => {}
                }
                0
            }
            WM_CLOSE => { DestroyWindow(hwnd); 0 }
            WM_DESTROY => {
                KillTimer(hwnd, RATE_TIMER_ID);
                let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
                nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32; nid.hWnd = hwnd; nid.uID = 1;
                Shell_NotifyIconW(NIM_DELETE, &nid);
                if let Some(cb) = state_cell().lock().unwrap().take().map(|st| {
                    if st.current_icon != st.base_icon { DestroyIcon(st.current_icon); }
                    DestroyIcon(st.base_icon);
                    st.callbacks.on_exit
                }) { cb(); }
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    pub fn run(handle: Arc<TrayHandle>, callbacks: TrayCallbacks) {
        unsafe {
            let hinst = GetModuleHandleW(ptr::null());
            let cls = to_wide("RemoteMouseTrayWindow");
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(wnd_proc), hInstance: hinst, lpszClassName: cls.as_ptr(), ..std::mem::zeroed() });
            let hwnd = CreateWindowExW(0, cls.as_ptr(), to_wide(APP_NAME).as_ptr(), 0, 0, 0, 0, 0, ptr::null_mut(), ptr::null_mut(), hinst, ptr::null());
            if hwnd.is_null() { super::run_headless(handle, callbacks); return; }
            *handle.hwnd.lock().unwrap() = hwnd as isize;
            let base_icon = decode_base_png().map(|(w, h, ref r)| create_hicon(w, h, r, None)).unwrap_or_else(|| LoadIconW(ptr::null_mut(), IDI_APPLICATION));
            let logging_enabled = callbacks.initial_logging;
            *state_cell().lock().unwrap() = Some(TrayState { handle, callbacks, logging_enabled, base_rgba: None, base_icon, current_icon: base_icon, last_rate: None });
            update_icon(hwnd, base_icon, NIM_ADD);
            log_info!("Application minimized to tray.");
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 { TranslateMessage(&msg); DispatchMessageW(&msg); }
        }
    }
}
