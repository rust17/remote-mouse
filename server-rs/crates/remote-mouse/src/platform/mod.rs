pub mod audio;
pub mod input;
pub mod tray;

#[cfg(target_os = "macos")]
mod macos_input;
#[cfg(target_os = "macos")]
pub mod macos_tray;

#[cfg(windows)]
pub mod windows_input;

#[cfg(target_os = "linux")]
mod linux_input;
