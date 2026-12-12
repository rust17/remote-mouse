#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod config;
mod manager;
mod mdns;
mod media;
mod platform;
mod protocol;
mod web;
mod ws;

use std::path::PathBuf;
use std::sync::Arc;

use config::{configure_logging, DEFAULT_PORT};
use manager::ServiceManager;
use mdns::get_local_ip;
use platform::tray::{create_tray_handle, run_headless, run_tray, TrayCallbacks};

struct CliArgs {
    port: u16,
    log: bool,
    enable_uac: bool,
    disable_uac: bool,
    no_tray: bool,
    no_mdns: bool,
    static_dir: Option<PathBuf>,
}

fn parse_args() -> CliArgs {
    let mut a = CliArgs { port: DEFAULT_PORT, log: false, enable_uac: false, disable_uac: false, no_tray: false, no_mdns: false, static_dir: None };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--port" => if let Some(p) = it.next().and_then(|v| v.parse().ok()) { a.port = p; },
            "--log" => a.log = true,
            "--enable-uac" => a.enable_uac = true,
            "--disable-uac" => a.disable_uac = true,
            "--no-tray" => a.no_tray = true,
            "--no-mdns" => a.no_mdns = true,
            "--static-dir" => a.static_dir = it.next().map(PathBuf::from),
            "--help" | "-h" => {
                println!("Remote Mouse Server (Native Rust)\nUsage: RemoteMouse [--port N] [--log] [--static-dir PATH] [--no-tray] [--no-mdns] [--enable-uac | --disable-uac]");
                std::process::exit(0);
            }
            _ => {}
        }
    }
    a
}

#[cfg(unix)]
fn install_signal_handlers(tray_handle: Arc<platform::tray::TrayHandle>) {
    use std::sync::atomic::{AtomicI32, Ordering};
    static SIG_WR: AtomicI32 = AtomicI32::new(-1);
    extern "C" {
        fn pipe(fds: *mut i32) -> i32;
        fn read(fd: i32, buf: *mut u8, count: usize) -> isize;
        fn write(fd: i32, buf: *const u8, count: usize) -> isize;
        fn close(fd: i32) -> i32;
        fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    }
    extern "C" fn handle_sig(_: i32) {
        let fd = SIG_WR.load(Ordering::Relaxed);
        if fd >= 0 { let b = 1u8; unsafe { let _ = write(fd, &b, 1); } }
    }
    let mut fds = [-1i32; 2];
    if unsafe { pipe(fds.as_mut_ptr()) } == 0 {
        let [rd, wr] = fds;
        SIG_WR.store(wr, Ordering::SeqCst);
        let _ = std::thread::Builder::new().name("sig-wait".into()).spawn(move || {
            let mut b = 0u8;
            let _ = unsafe { read(rd, &mut b, 1) };
            tray_handle.request_quit();
            unsafe { close(rd); close(wr); }
        });
        unsafe { signal(2, handle_sig); signal(15, handle_sig); }
    }
}

fn main() {
    #[cfg(windows)]
    unsafe { windows_sys::Win32::UI::WindowsAndMessaging::SetProcessDPIAware(); }

    let args = parse_args();
    if args.enable_uac || args.disable_uac {
        #[cfg(windows)]
        if let Err(err) = platform::windows_input::change_uac(args.enable_uac) {
            eprintln!("UAC change failed: {err}");
            std::process::exit(1);
        }
        #[cfg(not(windows))]
        { eprintln!("UAC options are only supported on Windows"); std::process::exit(1); }
        #[cfg(windows)]
        return;
    }

    configure_logging(args.log);
    log_info!("Remote Mouse native server starting (Port: {}, Log: {})", args.port, args.log);

    let tray_handle = create_tray_handle();
    let tray_rate = Arc::clone(&tray_handle);
    let mgr = Arc::new(ServiceManager::new(args.port, args.static_dir, !args.no_mdns, Arc::new(move |on| tray_rate.set_show_rate(on))));
    let bound_port = mgr.start().unwrap_or_else(|err| { log_error!("Failed to start services: {err}"); std::process::exit(1); });

    #[cfg(unix)]
    install_signal_handlers(Arc::clone(&tray_handle));

    let local_ip = get_local_ip().to_string();
    log_info!("Ready at http://{local_ip}:{bound_port}");

    #[cfg(windows)]
    let _ = std::thread::Builder::new().name("uac-setup".into()).spawn(platform::windows_input::ensure_uac_enabled);

    let (m_restart, m_exit) = (Arc::clone(&mgr), Arc::clone(&mgr));
    let callbacks = TrayCallbacks {
        port: bound_port,
        ip_address: local_ip,
        initial_logging: args.log,
        on_restart: Arc::new(move || m_restart.restart()),
        on_exit: Arc::new(move || m_exit.stop()),
        on_toggle_logging: Arc::new(configure_logging),
    };
    if args.no_tray { run_headless(tray_handle, callbacks); } else { run_tray(tray_handle, callbacks); }
    mgr.stop();
    log_info!("Application exited gracefully.");
}
