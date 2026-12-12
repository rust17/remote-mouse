use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioState { pub volume: f64, pub muted: bool }

impl AudioState {
    pub fn new(volume: f64, muted: bool) -> Result<Self, AudioError> {
        if !volume.is_finite() || volume < 0.0 { return Err(AudioError::Unavailable("Invalid system volume".into())); }
        Ok(Self { volume, muted })
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum AudioError { Dependency(String), Permission(String), NoDevice(String), Unavailable(String) }

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self { Self::Dependency(s) | Self::Permission(s) | Self::NoDevice(s) | Self::Unavailable(s) => f.write_str(s) }
    }
}
impl std::error::Error for AudioError {}

pub trait AudioBackend: Send {
    fn read(&mut self) -> Result<AudioState, AudioError>;
    fn set_volume(&mut self, volume: f64) -> Result<(), AudioError>;
    fn set_muted(&mut self, muted: bool) -> Result<(), AudioError>;
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn run_audio_cmd(program: &str, args: &[&str]) -> Result<String, AudioError> {
    let out = std::process::Command::new(program).args(args).env("LC_ALL", "C").output().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => AudioError::Dependency(e.to_string()),
        std::io::ErrorKind::PermissionDenied => AudioError::Permission(e.to_string()),
        _ => AudioError::Unavailable(e.to_string()),
    })?;
    if !out.status.success() { return Err(AudioError::Unavailable(String::from_utf8_lossy(&out.stderr).trim().into())); }
    Ok(String::from_utf8_lossy(&out.stdout).trim().into())
}

#[cfg(target_os = "macos")]
mod os {
    use super::*;
    use std::ffi::c_void;
    #[repr(C)] struct AudioObjectPropertyAddress { selector: u32, scope: u32, element: u32 }
    extern "C" {
        fn AudioObjectGetPropertyData(id: u32, addr: *const AudioObjectPropertyAddress, qs: u32, qd: *const c_void, sz: *mut u32, out: *mut c_void) -> i32;
    }
    pub struct Backend;
    impl AudioBackend for Backend {
        fn read(&mut self) -> Result<AudioState, AudioError> {
            let addr = AudioObjectPropertyAddress { selector: u32::from_be_bytes(*b"dOut"), scope: u32::from_be_bytes(*b"glob"), element: 0 };
            let (mut dev, mut sz) = (0u32, 4u32);
            if unsafe { AudioObjectGetPropertyData(1, &addr, 0, std::ptr::null(), &mut sz, (&mut dev as *mut u32).cast()) } != 0 || dev == 0 {
                return Err(AudioError::NoDevice("No default audio output".into()));
            }
            let raw = run_audio_cmd("/usr/bin/osascript", &["-e", "set s to get volume settings\nreturn ((output volume of s) as text) & \",\" & ((output muted of s) as text)"])?;
            let (v, m) = raw.split_once(',').ok_or_else(|| AudioError::Unavailable("Invalid volume settings output".into()))?;
            let vol: f64 = v.trim().parse().map_err(|_| AudioError::Unavailable("Invalid system volume".into()))?;
            let muted = match m.trim() { "true" => true, "false" => false, _ => return Err(AudioError::Unavailable("Invalid system mute state".into())) };
            AudioState::new(vol, muted)
        }
        fn set_volume(&mut self, volume: f64) -> Result<(), AudioError> {
            run_audio_cmd("/usr/bin/osascript", &["-e", &format!("set volume output volume {}", volume.round() as i32)])?;
            Ok(())
        }
        fn set_muted(&mut self, muted: bool) -> Result<(), AudioError> {
            run_audio_cmd("/usr/bin/osascript", &["-e", &format!("set volume output muted {muted}")])?;
            Ok(())
        }
    }
}

#[cfg(target_os = "linux")]
mod os {
    use super::*;
    pub struct Backend;
    impl AudioBackend for Backend {
        fn read(&mut self) -> Result<AudioState, AudioError> {
            let vols: Vec<f64> = run_audio_cmd("pactl", &["get-sink-volume", "@DEFAULT_SINK@"])?
                .split_whitespace().filter_map(|t| t.strip_suffix('%')?.parse().ok()).collect();
            let muted = match run_audio_cmd("pactl", &["get-sink-mute", "@DEFAULT_SINK@"])?.strip_prefix("Mute:").map(str::trim) {
                Some("yes") => true, Some("no") => false, _ => return Err(AudioError::Unavailable("Unrecognized pactl response".into())),
            };
            if vols.is_empty() { return Err(AudioError::Unavailable("Unrecognized pactl volume".into())); }
            AudioState::new(((vols.iter().sum::<f64>() / vols.len() as f64) * 100.0).round() / 100.0, muted)
        }
        fn set_volume(&mut self, v: f64) -> Result<(), AudioError> {
            run_audio_cmd("pactl", &["set-sink-volume", "@DEFAULT_SINK@", &format!("{}%", v.round() as i32)])?;
            Ok(())
        }
        fn set_muted(&mut self, m: bool) -> Result<(), AudioError> {
            run_audio_cmd("pactl", &["set-sink-mute", "@DEFAULT_SINK@", if m { "1" } else { "0" }])?;
            Ok(())
        }
    }
}

#[cfg(windows)]
mod os {
    use super::*;
    use std::ffi::c_void;
    use std::ptr;
    use windows_sys::core::{GUID, HRESULT};
    use windows_sys::Win32::Foundation::S_OK;
    use windows_sys::Win32::Media::Audio::{eConsole, eRender};
    use windows_sys::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED};

    const CLSID_ENUM: GUID = GUID { data1: 0xBCDE_0395, data2: 0xE52F, data3: 0x467C, data4: [0x8E, 0x3D, 0xC4, 0x57, 0x92, 0x91, 0x69, 0x2E] };
    const IID_ENUM: GUID = GUID { data1: 0xA956_64D2, data2: 0x9614, data3: 0x4F35, data4: [0xA7, 0x46, 0xDE, 0x8D, 0xB6, 0x36, 0x17, 0xE6] };
    const IID_VOL: GUID = GUID { data1: 0x5CDF_2C82, data2: 0x841E, data3: 0x4546, data4: [0x97, 0x22, 0x0C, 0xF7, 0x40, 0x78, 0x22, 0x9A] };
    const ERR_NOT_FOUND: HRESULT = 0x8007_0490u32 as i32;
    const RPC_E_CHANGED_MODE: HRESULT = 0x8001_0106u32 as i32;

    #[repr(C)] struct IUnknownVtbl { _qi: *const c_void, _ar: *const c_void, release: unsafe extern "system" fn(*mut c_void) -> u32 }
    #[repr(C)] struct EnumVtbl { _b: IUnknownVtbl, _e: *const c_void, get_default: unsafe extern "system" fn(*mut c_void, i32, i32, *mut *mut c_void) -> HRESULT }
    #[repr(C)] struct DevVtbl { _b: IUnknownVtbl, activate: unsafe extern "system" fn(*mut c_void, *const GUID, u32, *mut c_void, *mut *mut c_void) -> HRESULT }
    #[repr(C)] struct VolVtbl {
        _b: IUnknownVtbl, _r: *const c_void, _u: *const c_void, _cc: *const c_void, _sl: *const c_void,
        set_scalar: unsafe extern "system" fn(*mut c_void, f32, *const GUID) -> HRESULT, _gl: *const c_void,
        get_scalar: unsafe extern "system" fn(*mut c_void, *mut f32) -> HRESULT,
        _p: [*const c_void; 4],
        set_mute: unsafe extern "system" fn(*mut c_void, i32, *const GUID) -> HRESULT,
        get_mute: unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT,
    }

    struct ComPtr(*mut c_void);
    impl Drop for ComPtr {
        fn drop(&mut self) { if !self.0.is_null() { unsafe { ((**(self.0 as *const *const IUnknownVtbl)).release)(self.0) }; } }
    }
    struct ComScope(bool);
    impl Drop for ComScope { fn drop(&mut self) { if self.0 { unsafe { CoUninitialize() }; } } }

    fn hr_err(msg: &str, hr: HRESULT) -> AudioError { AudioError::Unavailable(format!("{msg}: 0x{:08x}", hr as u32)) }

    fn with_endpoint<T>(f: impl FnOnce(*mut c_void, &VolVtbl) -> Result<T, AudioError>) -> Result<T, AudioError> {
        let hr = unsafe { CoInitializeEx(ptr::null(), COINIT_MULTITHREADED as u32) };
        let _com = match hr { S_OK | 1 => ComScope(true), RPC_E_CHANGED_MODE => ComScope(false), _ => return Err(hr_err("CoInitializeEx", hr)) };
        let mut raw = ptr::null_mut();
        let hr = unsafe { CoCreateInstance(&CLSID_ENUM, ptr::null_mut(), CLSCTX_ALL, &IID_ENUM, &mut raw) };
        if hr < 0 || raw.is_null() { return Err(hr_err("CoCreateInstance", hr)); }
        let enumerator = ComPtr(raw);
        let mut dev_raw = ptr::null_mut();
        let hr = unsafe { ((**(enumerator.0 as *const *const EnumVtbl)).get_default)(enumerator.0, eRender, eConsole, &mut dev_raw) };
        if hr == ERR_NOT_FOUND || dev_raw.is_null() { return Err(AudioError::NoDevice("No default audio output".into())); }
        if hr < 0 { return Err(hr_err("GetDefaultAudioEndpoint", hr)); }
        let dev = ComPtr(dev_raw);
        let mut ep_raw = ptr::null_mut();
        let hr = unsafe { ((**(dev.0 as *const *const DevVtbl)).activate)(dev.0, &IID_VOL, CLSCTX_ALL, ptr::null_mut(), &mut ep_raw) };
        if hr < 0 || ep_raw.is_null() { return Err(hr_err("Activate", hr)); }
        let ep = ComPtr(ep_raw);
        f(ep.0, unsafe { &**(ep.0 as *const *const VolVtbl) })
    }

    pub struct Backend;
    impl AudioBackend for Backend {
        fn read(&mut self) -> Result<AudioState, AudioError> {
            with_endpoint(|p, v| {
                let (mut s, mut m) = (0.0f32, 0i32);
                let (h1, h2) = unsafe { ((v.get_scalar)(p, &mut s), (v.get_mute)(p, &mut m)) };
                if h1 < 0 || h2 < 0 { return Err(hr_err("Audio endpoint query", if h1 < 0 { h1 } else { h2 })); }
                AudioState::new((s as f64) * 100.0, m != 0)
            })
        }
        fn set_volume(&mut self, vol: f64) -> Result<(), AudioError> {
            with_endpoint(|p, v| {
                let hr = unsafe { (v.set_scalar)(p, (vol / 100.0).clamp(0.0, 1.0) as f32, ptr::null()) };
                if hr < 0 { Err(hr_err("SetMasterVolumeLevelScalar", hr)) } else { Ok(()) }
            })
        }
        fn set_muted(&mut self, muted: bool) -> Result<(), AudioError> {
            with_endpoint(|p, v| {
                let hr = unsafe { (v.set_mute)(p, i32::from(muted), ptr::null()) };
                if hr < 0 { Err(hr_err("SetMute", hr)) } else { Ok(()) }
            })
        }
    }
}

pub fn create_audio_backend() -> Box<dyn AudioBackend> {
    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
    { Box::new(os::Backend) }
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    {
        struct Unsupported;
        impl AudioBackend for Unsupported {
            fn read(&mut self) -> Result<AudioState, AudioError> { Err(AudioError::Unavailable("Unsupported".into())) }
            fn set_volume(&mut self, _: f64) -> Result<(), AudioError> { Err(AudioError::Unavailable("Unsupported".into())) }
            fn set_muted(&mut self, _: bool) -> Result<(), AudioError> { Err(AudioError::Unavailable("Unsupported".into())) }
        }
        Box::new(Unsupported)
    }
}
