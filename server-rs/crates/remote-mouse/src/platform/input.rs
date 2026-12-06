use crate::protocol::InputPacket;

pub trait InputBackend: Send {
    fn probe_unavailable(&self) -> Option<&'static str>;
    fn execute(&mut self, packet: InputPacket) -> bool;
    fn double_click(&mut self) -> bool;
    fn media_key(&mut self, key: &str) -> bool;
    fn disconnect(&mut self) {}
}

pub fn create_input_backend() -> Box<dyn InputBackend> {
    #[cfg(target_os = "macos")]
    {
        Box::new(super::macos_input::MacInput::new())
    }
    #[cfg(windows)]
    {
        Box::new(super::windows_input::WindowsInput::new())
    }
    #[cfg(target_os = "linux")]
    {
        Box::new(super::linux_input::LinuxInput::new())
    }
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    {
        struct UnsupportedInput;
        impl InputBackend for UnsupportedInput {
            fn probe_unavailable(&self) -> Option<&'static str> {
                Some("input_unsupported")
            }
            fn execute(&mut self, _: InputPacket) -> bool {
                false
            }
            fn double_click(&mut self) -> bool {
                false
            }
            fn media_key(&mut self, _: &str) -> bool {
                false
            }
        }
        Box::new(UnsupportedInput)
    }
}
