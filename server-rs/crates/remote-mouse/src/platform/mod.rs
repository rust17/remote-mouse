pub mod audio;
pub mod input;
pub mod tray;

#[cfg(target_os = "macos")]
mod macos_audio;
#[cfg(target_os = "macos")]
mod macos_input;
#[cfg(target_os = "macos")]
pub mod macos_tray;

#[cfg(windows)]
mod windows_audio;
#[cfg(windows)]
pub mod windows_input;

#[cfg(target_os = "linux")]
mod linux_audio;
#[cfg(target_os = "linux")]
mod linux_input;
