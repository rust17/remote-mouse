use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioState {
    pub volume: f64,
    pub muted: bool,
}

impl AudioState {
    pub fn new(volume: f64, muted: bool) -> Result<Self, AudioError> {
        if !volume.is_finite() || volume < 0.0 {
            return Err(AudioError::Unavailable("Invalid system volume".into()));
        }
        Ok(Self { volume, muted })
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum AudioError {
    Dependency(String),
    Permission(String),
    NoDevice(String),
    Unavailable(String),
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dependency(s)
            | Self::Permission(s)
            | Self::NoDevice(s)
            | Self::Unavailable(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for AudioError {}

pub trait AudioBackend: Send {
    fn read(&mut self) -> Result<AudioState, AudioError>;
    fn set_volume(&mut self, volume: f64) -> Result<(), AudioError>;
    fn set_muted(&mut self, muted: bool) -> Result<(), AudioError>;
}

pub fn create_audio_backend() -> Box<dyn AudioBackend> {
    #[cfg(target_os = "macos")]
    {
        Box::new(super::macos_audio::MacAudio)
    }
    #[cfg(windows)]
    {
        Box::new(super::windows_audio::WindowsAudio)
    }
    #[cfg(target_os = "linux")]
    {
        Box::new(super::linux_audio::LinuxAudio)
    }
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    {
        struct UnsupportedAudio;
        impl AudioBackend for UnsupportedAudio {
            fn read(&mut self) -> Result<AudioState, AudioError> {
                Err(AudioError::Unavailable("Unsupported audio backend".into()))
            }
            fn set_volume(&mut self, _: f64) -> Result<(), AudioError> {
                Err(AudioError::Unavailable("Unsupported audio backend".into()))
            }
            fn set_muted(&mut self, _: bool) -> Result<(), AudioError> {
                Err(AudioError::Unavailable("Unsupported audio backend".into()))
            }
        }
        Box::new(UnsupportedAudio)
    }
}
