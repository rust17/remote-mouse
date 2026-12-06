//! Zero-polling native system tray UI.
//! - Windows: pure Win32 `Shell_NotifyIconW` + hidden message window + on-demand `WM_TIMER`
//!   (timer only runs while rate overlay is enabled; 0 wakeups/sec when idle).
//! - macOS: native `NSStatusBar` menu bar icon via minimal Objective-C runtime FFI.
//! - Headless (`--no-tray` / Linux): blocks on condvar until SIGINT/SIGTERM.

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
    #[cfg(windows)]
    hwnd: Arc<Mutex<isize>>,
    pub(crate) headless_stop: Arc<(Mutex<bool>, Condvar)>,
}

impl TrayHandle {
    pub fn set_show_rate(&self, enabled: bool) {
        let prev = self.show_rate.swap(enabled, Ordering::SeqCst);
        if prev == enabled {
            return;
        }
        #[cfg(windows)]
        {
            let raw = *self.hwnd.lock().unwrap();
            if raw != 0 {
                unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                        raw as windows_sys::Win32::Foundation::HWND,
                        windows_tray::WM_APP_RATE_TOGGLE,
                        usize::from(enabled),
                        0,
                    );
                }
            }
        }
        #[cfg(target_os = "macos")]
        {
            super::macos_tray::set_show_rate(enabled);
        }
    }

    #[allow(dead_code)]
    pub fn request_quit(&self) {
        #[cfg(windows)]
        {
            let raw = *self.hwnd.lock().unwrap();
            if raw != 0 {
                unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                        raw as windows_sys::Win32::Foundation::HWND,
                        windows_sys::Win32::UI::WindowsAndMessaging::WM_CLOSE,
                        0,
                        0,
                    );
                }
            }
        }
        #[cfg(target_os = "macos")]
        {
            super::macos_tray::request_quit();
        }
        let (lock, cvar) = &*self.headless_stop;
        let mut stopped = lock.lock().unwrap();
        *stopped = true;
        cvar.notify_all();
    }
}

pub fn create_tray_handle() -> Arc<TrayHandle> {
    Arc::new(TrayHandle {
        show_rate: Arc::new(AtomicBool::new(false)),
        #[cfg(windows)]
        hwnd: Arc::new(Mutex::new(0)),
        headless_stop: Arc::new((Mutex::new(false), Condvar::new())),
    })
}

pub fn run_headless(handle: Arc<TrayHandle>, callbacks: TrayCallbacks) {
    let (lock, cvar) = &*handle.headless_stop;
    let mut stopped = lock.lock().unwrap();
    while !*stopped {
        stopped = cvar.wait(stopped).unwrap();
    }
    (callbacks.on_exit)();
}

pub fn run_tray(handle: Arc<TrayHandle>, callbacks: TrayCallbacks) {
    #[cfg(windows)]
    {
        windows_tray::run(handle, callbacks);
    }
    #[cfg(target_os = "macos")]
    {
        super::macos_tray::run(handle, callbacks);
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        run_headless(handle, callbacks);
    }
}

#[cfg(windows)]
mod windows_tray {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, OnceLock};
    use std::thread;

    use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        CreateBitmap, CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject,
        DrawTextW, SelectObject, SetBkMode, SetTextColor, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
        DIB_RGB_COLORS, DT_LEFT, DT_NOCLIP, DT_RIGHT, DT_SINGLELINE, DT_TOP, TRANSPARENT,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
        NOTIFYICONDATAW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
        DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
        KillTimer, LoadIconW, PostQuitMessage, RegisterClassW, SetForegroundWindow, SetTimer,
        TrackPopupMenu, TranslateMessage, HICON, ICONINFO, IDI_APPLICATION, MF_GRAYED, MF_POPUP,
        MF_STRING, MSG, TPM_BOTTOMALIGN, TPM_LEFTALIGN, WM_APP, WM_CLOSE, WM_COMMAND, WM_DESTROY,
        WM_RBUTTONUP, WM_TIMER, WNDCLASSW,
    };

    use crate::config::APP_NAME;
    use crate::metrics::{format_bps, metrics};
    use crate::platform::windows_input::{change_uac, uac_status};
    use crate::web::embedded::TRAY_ICON_PNG;
    use crate::{log_info, log_warn};

    use super::{TrayCallbacks, TrayHandle};

    const WM_TRAY_ICON: u32 = WM_APP + 1;
    pub const WM_APP_RATE_TOGGLE: u32 = WM_APP + 2;
    const RATE_TIMER_ID: usize = 1;

    const CMD_TOGGLE_LOG: usize = 1001;
    const CMD_UAC_ENABLE: usize = 1002;
    const CMD_UAC_DISABLE: usize = 1003;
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

    // SAFETY: HICON handles in TrayState are only touched on the tray window thread under the mutex.
    unsafe impl Send for TrayState {}

    static TRAY_STATE: OnceLock<std::sync::Mutex<Option<TrayState>>> = OnceLock::new();

    fn state_cell() -> &'static std::sync::Mutex<Option<TrayState>> {
        TRAY_STATE.get_or_init(|| std::sync::Mutex::new(None))
    }

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn decode_base_png() -> Option<(u32, u32, Vec<u8>)> {
        let mut decoder = png::Decoder::new(TRAY_ICON_PNG);
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
        let mut reader = decoder.read_info().ok()?;
        let mut buf = vec![0u8; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buf).ok()?;
        buf.truncate(info.buffer_size());
        Some((info.width, info.height, buf))
    }

    unsafe fn create_hicon_from_rgba(
        width: u32,
        height: u32,
        rgba: &[u8],
        overlay: Option<(&str, &str)>,
    ) -> HICON {
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = width as i32;
        bmi.bmiHeader.biHeight = -(height as i32); // top-down DIB
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;

        let mut bits: *mut std::ffi::c_void = ptr::null_mut();
        let hdc = CreateCompatibleDC(ptr::null_mut());
        let hbm_color = CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
        if hbm_color.is_null() || bits.is_null() {
            DeleteDC(hdc);
            return LoadIconW(ptr::null_mut(), IDI_APPLICATION);
        }

        // Convert RGBA -> BGRA
        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, (width * height * 4) as usize);
        for (src_px, dst_px) in rgba.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
            dst_px[0] = src_px[2];
            dst_px[1] = src_px[1];
            dst_px[2] = src_px[0];
            dst_px[3] = src_px[3];
        }

        if let Some((pps_text, bps_text)) = overlay {
            let old_bm = SelectObject(hdc, hbm_color);
            let font_height = -((height as i32) * 2 / 5).max(12);
            let font_name = to_wide("Segoe UI");
            let font = CreateFontW(
                font_height,
                0,
                0,
                0,
                700,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                font_name.as_ptr(),
            );
            let old_font = SelectObject(hdc, font);
            SetBkMode(hdc, TRANSPARENT as i32);

            let pad = (height as i32 / 20).max(1);
            let mut top_rect = RECT {
                left: pad,
                top: pad,
                right: width as i32 - pad,
                bottom: height as i32,
            };
            draw_outlined_text(hdc, pps_text, &mut top_rect, 0x00FF_FFFF, DT_LEFT | DT_TOP);

            let mut bot_rect = RECT {
                left: pad,
                top: (height as i32) / 2,
                right: width as i32 - pad,
                bottom: height as i32 - pad,
            };
            draw_outlined_text(hdc, bps_text, &mut bot_rect, 0x0000_FF00, DT_RIGHT | DT_TOP);

            // Ensure GDI-drawn pixels have opaque alpha.
            for px in dst.chunks_exact_mut(4) {
                if (px[0] != 0 || px[1] != 0 || px[2] != 0) && px[3] == 0 {
                    px[3] = 255;
                }
            }

            SelectObject(hdc, old_font);
            DeleteObject(font);
            SelectObject(hdc, old_bm);
        }

        let mask_len = ((width + 7) / 8 * height) as usize;
        let mask_bits = vec![0u8; mask_len];
        let hbm_mask = CreateBitmap(width as i32, height as i32, 1, 1, mask_bits.as_ptr().cast());

        let ii = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let icon = CreateIconIndirect(&ii);
        DeleteObject(hbm_mask);
        DeleteObject(hbm_color);
        DeleteDC(hdc);
        if icon.is_null() {
            LoadIconW(ptr::null_mut(), IDI_APPLICATION)
        } else {
            icon
        }
    }

    unsafe fn draw_outlined_text(
        hdc: windows_sys::Win32::Graphics::Gdi::HDC,
        text: &str,
        rect: &mut RECT,
        color: COLORREF,
        flags: u32,
    ) {
        let wide = to_wide(text);
        let len = (wide.len() - 1) as i32;
        SetTextColor(hdc, 0x0000_0000);
        for dx in -1..=1 {
            for dy in -1..=1 {
                if dx == 0 && dy == 0 {
                    continue;
                }
                let mut r = RECT {
                    left: rect.left + dx,
                    top: rect.top + dy,
                    right: rect.right + dx,
                    bottom: rect.bottom + dy,
                };
                DrawTextW(hdc, wide.as_ptr(), len, &mut r, flags | DT_SINGLELINE | DT_NOCLIP);
            }
        }
        SetTextColor(hdc, color);
        DrawTextW(hdc, wide.as_ptr(), len, rect, flags | DT_SINGLELINE | DT_NOCLIP);
    }

    unsafe fn update_notify_icon(hwnd: HWND, icon: HICON, action: u32) {
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = 1;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY_ICON;
        nid.hIcon = icon;
        let tip = to_wide(APP_NAME);
        for (dst, &src) in nid.szTip.iter_mut().zip(tip.iter()) {
            *dst = src;
        }
        Shell_NotifyIconW(action, &nid);
    }

    unsafe fn show_context_menu(hwnd: HWND) {
        let (addr_text, log_text) = {
            let guard = state_cell().lock().unwrap();
            let Some(ref st) = *guard else { return };
            (
                format!("Address: http://{}:{}", st.callbacks.ip_address, st.callbacks.port),
                if st.logging_enabled {
                    "Disable Logs"
                } else {
                    "Enable Logs"
                },
            )
        };
        let uac_label = if uac_status() == "enabled" {
            "UAC Mouse: Enabled"
        } else {
            "UAC Mouse: Unavailable"
        };

        let menu = CreatePopupMenu();
        let uac_sub = CreatePopupMenu();
        AppendMenuW(uac_sub, MF_STRING, CMD_UAC_ENABLE, to_wide("Enable / Repair").as_ptr());
        AppendMenuW(uac_sub, MF_STRING, CMD_UAC_DISABLE, to_wide("Disable").as_ptr());

        AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, to_wide(&addr_text).as_ptr());
        AppendMenuW(menu, MF_STRING, CMD_TOGGLE_LOG, to_wide(log_text).as_ptr());
        AppendMenuW(menu, MF_POPUP, uac_sub as usize, to_wide(uac_label).as_ptr());
        AppendMenuW(menu, MF_STRING, CMD_RESTART, to_wide("Restart").as_ptr());
        AppendMenuW(menu, MF_STRING, CMD_EXIT, to_wide("Exit").as_ptr());

        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        TrackPopupMenu(menu, TPM_LEFTALIGN | TPM_BOTTOMALIGN, pt.x, pt.y, 0, hwnd, ptr::null());
        DestroyMenu(menu);
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_TRAY_ICON => {
                if (lparam as u32) == WM_RBUTTONUP {
                    show_context_menu(hwnd);
                }
                0
            }
            WM_APP_RATE_TOGGLE => {
                let enabled = wparam != 0;
                if enabled {
                    let mut guard = state_cell().lock().unwrap();
                    if let Some(ref mut st) = *guard {
                        if st.base_rgba.is_none() {
                            st.base_rgba = decode_base_png();
                        }
                    }
                    SetTimer(hwnd, RATE_TIMER_ID, 1000, None);
                } else {
                    KillTimer(hwnd, RATE_TIMER_ID);
                    let mut guard = state_cell().lock().unwrap();
                    if let Some(ref mut st) = *guard {
                        st.last_rate = None;
                        st.base_rgba = None;
                        if st.current_icon != st.base_icon {
                            DestroyIcon(st.current_icon);
                            st.current_icon = st.base_icon;
                            update_notify_icon(hwnd, st.base_icon, NIM_MODIFY);
                        }
                    }
                }
                0
            }
            WM_TIMER => {
                if wparam == RATE_TIMER_ID {
                    let mut guard = state_cell().lock().unwrap();
                    if let Some(ref mut st) = *guard {
                        if st.handle.show_rate.load(Ordering::Relaxed) {
                            let (pps, bps) = metrics().get_current();
                            let bps_str = format_bps(bps);
                            let current = (pps, bps_str.clone());
                            if st.last_rate.as_ref() != Some(&current) {
                                st.last_rate = Some(current);
                                if let Some((w, h, ref rgba)) = st.base_rgba {
                                    let pps_str = pps.to_string();
                                    let next_icon = create_hicon_from_rgba(
                                        w,
                                        h,
                                        rgba,
                                        Some((&pps_str, &bps_str)),
                                    );
                                    if st.current_icon != st.base_icon {
                                        DestroyIcon(st.current_icon);
                                    }
                                    st.current_icon = next_icon;
                                    update_notify_icon(hwnd, next_icon, NIM_MODIFY);
                                }
                            }
                        }
                    }
                }
                0
            }
            WM_COMMAND => {
                let cmd = wparam & 0xFFFF;
                match cmd {
                    CMD_TOGGLE_LOG => {
                        let cb_and_state = {
                            let mut guard = state_cell().lock().unwrap();
                            guard.as_mut().map(|st| {
                                st.logging_enabled = !st.logging_enabled;
                                (Arc::clone(&st.callbacks.on_toggle_logging), st.logging_enabled)
                            })
                        };
                        if let Some((cb, enabled)) = cb_and_state {
                            log_info!("Tray toggled logging to {enabled}");
                            cb(enabled);
                        }
                    }
                    CMD_UAC_ENABLE | CMD_UAC_DISABLE => {
                        let enable = cmd == CMD_UAC_ENABLE;
                        thread::spawn(move || {
                            if let Err(err) = change_uac(enable) {
                                log_warn!("UAC mouse setup failed: {err}");
                            }
                        });
                    }
                    CMD_RESTART => {
                        let cb = {
                            let guard = state_cell().lock().unwrap();
                            guard.as_ref().map(|st| Arc::clone(&st.callbacks.on_restart))
                        };
                        if let Some(cb) = cb {
                            log_info!("Restart requested from tray icon");
                            thread::spawn(move || cb());
                        }
                    }
                    CMD_EXIT => {
                        DestroyWindow(hwnd);
                    }
                    _ => {}
                }
                0
            }
            WM_CLOSE => {
                DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                KillTimer(hwnd, RATE_TIMER_ID);
                let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
                nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
                nid.hWnd = hwnd;
                nid.uID = 1;
                Shell_NotifyIconW(NIM_DELETE, &nid);

                let exit_cb = {
                    let mut guard = state_cell().lock().unwrap();
                    guard.take().map(|st| {
                        if st.current_icon != st.base_icon {
                            DestroyIcon(st.current_icon);
                        }
                        DestroyIcon(st.base_icon);
                        st.callbacks.on_exit
                    })
                };
                if let Some(cb) = exit_cb {
                    cb();
                }
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    pub fn run(handle: Arc<TrayHandle>, callbacks: TrayCallbacks) {
        unsafe {
            let hinstance = GetModuleHandleW(ptr::null());
            let class_name = to_wide("RemoteMouseTrayWindow");
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: ptr::null_mut(),
                hCursor: ptr::null_mut(),
                hbrBackground: ptr::null_mut(),
                lpszMenuName: ptr::null(),
                lpszClassName: class_name.as_ptr(),
            };
            RegisterClassW(&wc);

            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                to_wide(APP_NAME).as_ptr(),
                0,
                0,
                0,
                0,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                hinstance,
                ptr::null(),
            );
            if hwnd.is_null() {
                super::run_headless(handle, callbacks);
                return;
            }
            *handle.hwnd.lock().unwrap() = hwnd as isize;

            let base_icon = match decode_base_png() {
                Some((w, h, ref rgba)) => create_hicon_from_rgba(w, h, rgba, None),
                None => LoadIconW(ptr::null_mut(), IDI_APPLICATION),
            };
            let logging_enabled = callbacks.initial_logging;
            *state_cell().lock().unwrap() = Some(TrayState {
                handle,
                callbacks,
                logging_enabled,
                base_rgba: None,
                base_icon,
                current_icon: base_icon,
                last_rate: None,
            });

            update_notify_icon(hwnd, base_icon, NIM_ADD);
            log_info!("Application minimized to tray.");

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}
