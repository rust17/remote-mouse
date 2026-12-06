use std::ffi::c_void;
use std::process::Command;

use super::audio::{AudioBackend, AudioError, AudioState};

#[repr(C)]
struct AudioObjectPropertyAddress {
    selector: u32,
    scope: u32,
    element: u32,
}

extern "C" {
    fn AudioObjectGetPropertyData(
        object_id: u32,
        address: *const AudioObjectPropertyAddress,
        qualifier_data_size: u32,
        qualifier_data: *const c_void,
        io_data_size: *mut u32,
        out_data: *mut c_void,
    ) -> i32;
}

fn check_default_output() -> Result<(), AudioError> {
    let addr = AudioObjectPropertyAddress {
        selector: u32::from_be_bytes(*b"dOut"),
        scope: u32::from_be_bytes(*b"glob"),
        element: 0,
    };
    let mut device: u32 = 0;
    let mut size: u32 = 4;
    let status = unsafe {
        AudioObjectGetPropertyData(
            1,
            &addr,
            0,
            std::ptr::null(),
            &mut size,
            (&mut device as *mut u32).cast(),
        )
    };
    if status != 0 || device == 0 {
        return Err(AudioError::NoDevice("No default audio output".into()));
    }
    Ok(())
}

fn run_osascript(script: &str) -> Result<String, AudioError> {
    let output = Command::new("/usr/bin/osascript")
        .arg("-e")
        .arg(script)
        .env("LC_ALL", "C")
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                AudioError::Dependency(e.to_string())
            } else if e.kind() == std::io::ErrorKind::PermissionDenied {
                AudioError::Permission(e.to_string())
            } else {
                AudioError::Unavailable(e.to_string())
            }
        })?;
    if !output.status.success() {
        return Err(AudioError::Unavailable(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub struct MacAudio;

impl AudioBackend for MacAudio {
    fn read(&mut self) -> Result<AudioState, AudioError> {
        check_default_output()?;
        let script = "set s to get volume settings\nreturn ((output volume of s) as text) & \",\" & ((output muted of s) as text)";
        let raw = run_osascript(script)?;
        let (vol_s, mute_s) = raw
            .split_once(',')
            .ok_or_else(|| AudioError::Unavailable("Invalid volume settings output".into()))?;
        let volume: f64 = vol_s
            .trim()
            .parse()
            .map_err(|_| AudioError::Unavailable("Invalid system volume".into()))?;
        let muted = match mute_s.trim() {
            "true" => true,
            "false" => false,
            _ => return Err(AudioError::Unavailable("Invalid system mute state".into())),
        };
        AudioState::new(volume, muted)
    }

    fn set_volume(&mut self, volume: f64) -> Result<(), AudioError> {
        let rounded = volume.round() as i32;
        run_osascript(&format!("set volume output volume {rounded}"))?;
        Ok(())
    }

    fn set_muted(&mut self, muted: bool) -> Result<(), AudioError> {
        let val = if muted { "true" } else { "false" };
        run_osascript(&format!("set volume output muted {val}"))?;
        Ok(())
    }
}
