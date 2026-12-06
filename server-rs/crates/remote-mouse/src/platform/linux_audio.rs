use std::process::Command;

use super::audio::{AudioBackend, AudioError, AudioState};

fn run_pactl(args: &[&str]) -> Result<String, AudioError> {
    let output = Command::new("pactl")
        .args(args)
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

pub struct LinuxAudio;

impl AudioBackend for LinuxAudio {
    fn read(&mut self) -> Result<AudioState, AudioError> {
        let volume_text = run_pactl(&["get-sink-volume", "@DEFAULT_SINK@"])?;
        let mut volumes = Vec::new();
        for token in volume_text.split_whitespace() {
            if let Some(num) = token.strip_suffix('%') {
                if let Ok(v) = num.parse::<f64>() {
                    volumes.push(v);
                }
            }
        }
        let mute_text = run_pactl(&["get-sink-mute", "@DEFAULT_SINK@"])?;
        let muted = match mute_text.strip_prefix("Mute:").map(str::trim) {
            Some("yes") => true,
            Some("no") => false,
            _ => return Err(AudioError::Unavailable("Unrecognized pactl response".into())),
        };
        if volumes.is_empty() {
            return Err(AudioError::Unavailable("Unrecognized pactl volume".into()));
        }
        let avg = ((volumes.iter().sum::<f64>() / volumes.len() as f64) * 100.0).round() / 100.0;
        AudioState::new(avg, muted)
    }

    fn set_volume(&mut self, volume: f64) -> Result<(), AudioError> {
        run_pactl(&[
            "set-sink-volume",
            "@DEFAULT_SINK@",
            &format!("{}%", volume.round() as i32),
        ])?;
        Ok(())
    }

    fn set_muted(&mut self, muted: bool) -> Result<(), AudioError> {
        run_pactl(&[
            "set-sink-mute",
            "@DEFAULT_SINK@",
            if muted { "1" } else { "0" },
        ])?;
        Ok(())
    }
}
