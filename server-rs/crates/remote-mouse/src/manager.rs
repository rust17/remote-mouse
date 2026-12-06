use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::mdns::MdnsResponder;
use crate::media::MediaService;
use crate::platform::audio::create_audio_backend;
use crate::platform::input::create_input_backend;
use crate::web::{RateToggleCallback, WebServer};
use crate::{log_error, log_info};

struct RunningServices {
    mdns: Option<MdnsResponder>,
    web: WebServer,
}

pub struct ServiceManager {
    port: u16,
    static_dir: Option<PathBuf>,
    enable_mdns: bool,
    on_rate_toggle: RateToggleCallback,
    running: Mutex<Option<RunningServices>>,
}

impl ServiceManager {
    pub fn new(
        port: u16,
        static_dir: Option<PathBuf>,
        enable_mdns: bool,
        on_rate_toggle: RateToggleCallback,
    ) -> Self {
        Self {
            port,
            static_dir,
            enable_mdns,
            on_rate_toggle,
            running: Mutex::new(None),
        }
    }

    pub fn start(&self) -> std::io::Result<u16> {
        let mut guard = self.running.lock().unwrap();
        if let Some(ref active) = *guard {
            return Ok(active.web.port());
        }
        log_info!("Starting services on port {}...", self.port);
        let media = Arc::new(MediaService::new(
            create_input_backend(),
            create_audio_backend(),
        ));
        let web = WebServer::start(
            self.port,
            self.static_dir.clone(),
            media,
            Arc::clone(&self.on_rate_toggle),
        )?;
        let actual_port = web.port();
        let mdns = if self.enable_mdns {
            Some(MdnsResponder::start(actual_port))
        } else {
            None
        };
        *guard = Some(RunningServices { mdns, web });
        Ok(actual_port)
    }

    pub fn stop(&self) {
        let active = self.running.lock().unwrap().take();
        if let Some(mut services) = active {
            log_info!("Stopping services...");
            if let Some(mut mdns) = services.mdns.take() {
                mdns.stop();
            }
            services.web.stop();
            log_info!("Services stopped.");
        }
    }

    pub fn restart(&self) {
        log_info!("Restarting services...");
        self.stop();
        if let Err(err) = self.start() {
            log_error!("Failed to restart services: {err}");
        }
    }
}
