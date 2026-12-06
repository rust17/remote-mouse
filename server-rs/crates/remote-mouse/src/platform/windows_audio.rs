//! Direct Windows Core Audio (IMMDeviceEnumerator + IAudioEndpointVolume) via COM vtables.
//! Zero Python/comtypes/pycaw overhead.

use std::ffi::c_void;
use std::ptr;

use windows_sys::core::{GUID, HRESULT};
use windows_sys::Win32::Foundation::S_OK;
use windows_sys::Win32::Media::Audio::{eConsole, eRender};
use windows_sys::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
};

use super::audio::{AudioBackend, AudioError, AudioState};

const CLSID_MM_DEVICE_ENUMERATOR: GUID = GUID {
    data1: 0xBCDE_0395,
    data2: 0xE52F,
    data3: 0x467C,
    data4: [0x8E, 0x3D, 0xC4, 0x57, 0x92, 0x91, 0x69, 0x2E],
};

const IID_IMM_DEVICE_ENUMERATOR: GUID = GUID {
    data1: 0xA956_64D2,
    data2: 0x9614,
    data3: 0x4F35,
    data4: [0xA7, 0x46, 0xDE, 0x8D, 0xB6, 0x36, 0x17, 0xE6],
};

const IID_IAUDIO_ENDPOINT_VOLUME: GUID = GUID {
    data1: 0x5CDF_2C82,
    data2: 0x841E,
    data3: 0x4546,
    data4: [0x97, 0x22, 0x0C, 0xF7, 0x40, 0x78, 0x22, 0x9A],
};

const ERROR_NOT_FOUND_HR: HRESULT = 0x8007_0490u32 as i32;
const RPC_E_CHANGED_MODE: HRESULT = 0x8001_0106u32 as i32;

#[repr(C)]
struct IUnknownVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

#[repr(C)]
struct IMMDeviceEnumeratorVtbl {
    base: IUnknownVtbl,
    enum_audio_endpoints: *const c_void,
    get_default_audio_endpoint:
        unsafe extern "system" fn(*mut c_void, i32, i32, *mut *mut c_void) -> HRESULT,
}

#[repr(C)]
struct IMMDeviceVtbl {
    base: IUnknownVtbl,
    activate: unsafe extern "system" fn(
        *mut c_void,
        *const GUID,
        u32,
        *mut c_void,
        *mut *mut c_void,
    ) -> HRESULT,
}

#[repr(C)]
struct IAudioEndpointVolumeVtbl {
    base: IUnknownVtbl,
    register_control_change_notify: *const c_void,
    unregister_control_change_notify: *const c_void,
    get_channel_count: *const c_void,
    set_master_volume_level: *const c_void,
    set_master_volume_level_scalar:
        unsafe extern "system" fn(*mut c_void, f32, *const GUID) -> HRESULT,
    get_master_volume_level: *const c_void,
    get_master_volume_level_scalar: unsafe extern "system" fn(*mut c_void, *mut f32) -> HRESULT,
    set_channel_volume_level: *const c_void,
    set_channel_volume_level_scalar: *const c_void,
    get_channel_volume_level: *const c_void,
    get_channel_volume_level_scalar: *const c_void,
    set_mute: unsafe extern "system" fn(*mut c_void, i32, *const GUID) -> HRESULT,
    get_mute: unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT,
}

struct ComPtr(*mut c_void);

impl Drop for ComPtr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let vtbl = *(self.0 as *const *const IUnknownVtbl);
                ((*vtbl).release)(self.0);
            }
        }
    }
}

struct ComScope(bool);

impl ComScope {
    fn enter() -> Result<Self, AudioError> {
        let hr = unsafe { CoInitializeEx(ptr::null(), COINIT_MULTITHREADED as u32) };
        if hr == S_OK || hr == 1 {
            Ok(Self(true))
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self(false))
        } else {
            Err(AudioError::Unavailable(format!(
                "CoInitializeEx failed: 0x{:08x}",
                hr as u32
            )))
        }
    }
}

impl Drop for ComScope {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn with_endpoint<T>(
    f: impl FnOnce(*mut c_void, &IAudioEndpointVolumeVtbl) -> Result<T, AudioError>,
) -> Result<T, AudioError> {
    let _com = ComScope::enter()?;

    let mut enumerator_raw: *mut c_void = ptr::null_mut();
    let hr = unsafe {
        CoCreateInstance(
            &CLSID_MM_DEVICE_ENUMERATOR,
            ptr::null_mut(),
            CLSCTX_ALL,
            &IID_IMM_DEVICE_ENUMERATOR,
            &mut enumerator_raw,
        )
    };
    if hr < 0 || enumerator_raw.is_null() {
        return Err(AudioError::Unavailable(format!(
            "CoCreateInstance MMDeviceEnumerator failed: 0x{:08x}",
            hr as u32
        )));
    }
    let enumerator = ComPtr(enumerator_raw);

    let mut device_raw: *mut c_void = ptr::null_mut();
    let hr = unsafe {
        let vtbl = *(enumerator.0 as *const *const IMMDeviceEnumeratorVtbl);
        ((*vtbl).get_default_audio_endpoint)(enumerator.0, eRender, eConsole, &mut device_raw)
    };
    if hr == ERROR_NOT_FOUND_HR || device_raw.is_null() {
        return Err(AudioError::NoDevice("No default audio output".into()));
    }
    if hr < 0 {
        return Err(AudioError::Unavailable(format!(
            "GetDefaultAudioEndpoint failed: 0x{:08x}",
            hr as u32
        )));
    }
    let device = ComPtr(device_raw);

    let mut endpoint_raw: *mut c_void = ptr::null_mut();
    let hr = unsafe {
        let vtbl = *(device.0 as *const *const IMMDeviceVtbl);
        ((*vtbl).activate)(
            device.0,
            &IID_IAUDIO_ENDPOINT_VOLUME,
            CLSCTX_ALL,
            ptr::null_mut(),
            &mut endpoint_raw,
        )
    };
    if hr < 0 || endpoint_raw.is_null() {
        return Err(AudioError::Unavailable(format!(
            "Activate IAudioEndpointVolume failed: 0x{:08x}",
            hr as u32
        )));
    }
    let endpoint = ComPtr(endpoint_raw);
    let vtbl = unsafe { &**(endpoint.0 as *const *const IAudioEndpointVolumeVtbl) };
    f(endpoint.0, vtbl)
}

pub struct WindowsAudio;

impl AudioBackend for WindowsAudio {
    fn read(&mut self) -> Result<AudioState, AudioError> {
        with_endpoint(|ptr, vtbl| {
            let mut scalar: f32 = 0.0;
            let mut muted: i32 = 0;
            let hr1 = unsafe { (vtbl.get_master_volume_level_scalar)(ptr, &mut scalar) };
            let hr2 = unsafe { (vtbl.get_mute)(ptr, &mut muted) };
            if hr1 < 0 || hr2 < 0 {
                return Err(AudioError::Unavailable(format!(
                    "Audio endpoint query failed: 0x{:08x}, 0x{:08x}",
                    hr1 as u32, hr2 as u32
                )));
            }
            AudioState::new((scalar as f64) * 100.0, muted != 0)
        })
    }

    fn set_volume(&mut self, volume: f64) -> Result<(), AudioError> {
        with_endpoint(|ptr, vtbl| {
            let scalar = (volume / 100.0).clamp(0.0, 1.0) as f32;
            let hr = unsafe { (vtbl.set_master_volume_level_scalar)(ptr, scalar, ptr::null()) };
            if hr < 0 {
                return Err(AudioError::Unavailable(format!(
                    "SetMasterVolumeLevelScalar failed: 0x{:08x}",
                    hr as u32
                )));
            }
            Ok(())
        })
    }

    fn set_muted(&mut self, muted: bool) -> Result<(), AudioError> {
        with_endpoint(|ptr, vtbl| {
            let hr = unsafe { (vtbl.set_mute)(ptr, i32::from(muted), ptr::null()) };
            if hr < 0 {
                return Err(AudioError::Unavailable(format!(
                    "SetMute failed: 0x{:08x}",
                    hr as u32
                )));
            }
            Ok(())
        })
    }
}
