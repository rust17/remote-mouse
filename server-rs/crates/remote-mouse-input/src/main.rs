#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(windows)]
mod win;

#[cfg(windows)]
fn main() {
    if let Err(err) = win::run_cli() {
        win::report_error(&err);
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("RemoteMouseInput is only supported on Windows.");
    std::process::exit(1);
}
