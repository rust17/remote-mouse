//! Ordered serial input worker and independent serial system audio worker.
//! Both workers block on `mpsc::channel` with zero idle polling.

use std::collections::BTreeMap;
use std::sync::mpsc::{self, Sender};
use std::sync::Mutex;
use std::thread::{self, JoinHandle};

use crate::platform::audio::{AudioBackend, AudioError, AudioState};
use crate::platform::input::InputBackend;
use crate::protocol::{
    decode_input_packet, InputPacket, MediaAction, MediaResultJson, MediaSnapshotJson,
    MediaStateJson,
};
use crate::{log_error, log_warn};

pub type OwnerId = u64;

enum InputJob {
    Execute {
        owner: OwnerId,
        data: Vec<u8>,
        reply: Sender<bool>,
    },
    Capabilities {
        reprobe: bool,
        reply: Sender<BTreeMap<MediaAction, String>>,
    },
    Media {
        action: MediaAction,
        reply: Sender<Option<String>>,
    },
    Disconnect {
        owner: OwnerId,
        reply: Sender<()>,
    },
    Shutdown,
}

#[derive(Debug, Clone)]
pub struct AudioObservation {
    pub revision: u64,
    pub state: Option<AudioState>,
    pub errors: BTreeMap<MediaAction, String>,
}

enum AudioJob {
    Observe {
        reprobe: bool,
        reply: Sender<AudioObservation>,
    },
    Media {
        action: MediaAction,
        reply: Sender<(Option<String>, AudioObservation)>,
    },
    Shutdown,
}

struct InputWorkerState {
    backend: Box<dyn InputBackend>,
    drag_owner: Option<OwnerId>,
    failed_actions: BTreeMap<MediaAction, String>,
}

impl InputWorkerState {
    fn new(backend: Box<dyn InputBackend>) -> Self {
        Self {
            backend,
            drag_owner: None,
            failed_actions: BTreeMap::new(),
        }
    }

    fn capabilities(&mut self, reprobe: bool) -> BTreeMap<MediaAction, String> {
        if reprobe {
            self.failed_actions.clear();
        }
        let mut errors = if let Some(err) = self.backend.probe_unavailable() {
            MediaAction::INPUT_ACTIONS
                .into_iter()
                .map(|a| (a, err.to_string()))
                .collect()
        } else {
            self.failed_actions.clone()
        };
        if self.drag_owner.is_some() {
            errors.insert(MediaAction::Fullscreen, "drag_busy".to_string());
        }
        errors
    }

    fn execute(&mut self, owner: OwnerId, data: &[u8]) -> bool {
        let Some(packet) = decode_input_packet(data) else {
            return false;
        };
        match packet {
            InputPacket::Drag { pressed } => {
                if pressed {
                    if let Some(current) = self.drag_owner {
                        return current == owner;
                    }
                    // Retain ownership even if mouseDown partially succeeds or fails.
                    self.drag_owner = Some(owner);
                    self.backend.execute(InputPacket::Drag { pressed: true })
                } else if self.drag_owner == Some(owner) {
                    self.release(owner)
                } else {
                    false
                }
            }
            InputPacket::Click { .. } | InputPacket::Scroll { .. }
                if self.drag_owner.is_some() =>
            {
                false
            }
            InputPacket::Move { .. }
                if self.drag_owner.is_some() && self.drag_owner != Some(owner) =>
            {
                false
            }
            other => self.backend.execute(other),
        }
    }

    fn release(&mut self, owner: OwnerId) -> bool {
        if self.drag_owner != Some(owner) {
            return true;
        }
        if !self.backend.execute(InputPacket::Drag { pressed: false }) {
            log_warn!("Failed to release drag; retaining owner for shutdown retry");
            return false;
        }
        self.drag_owner = None;
        true
    }

    fn disconnect(&mut self, owner: OwnerId) {
        self.release(owner);
        if self.drag_owner.is_none() {
            self.backend.disconnect();
        }
    }

    fn shutdown(&mut self) {
        if let Some(owner) = self.drag_owner {
            self.release(owner);
        }
        self.backend.disconnect();
    }

    fn media(&mut self, action: MediaAction) -> Option<String> {
        if let Some(err) = self.capabilities(false).get(&action).cloned() {
            return Some(err);
        }
        let ok = match action {
            MediaAction::Fullscreen => self.backend.double_click(),
            MediaAction::Rewind => self.backend.media_key("left"),
            MediaAction::PlayPause => self.backend.media_key("space"),
            MediaAction::Forward => self.backend.media_key("right"),
            _ => false,
        };
        if !ok {
            log_error!("Media input failed: {:?}", action);
            self.failed_actions
                .insert(action, "input_failed".to_string());
            return Some("input_failed".to_string());
        }
        None
    }
}

struct AudioWorkerState {
    backend: Box<dyn AudioBackend>,
    revision: u64,
    failed_actions: BTreeMap<MediaAction, String>,
    last_error: Option<(String, String)>,
}

impl AudioWorkerState {
    fn new(backend: Box<dyn AudioBackend>) -> Self {
        Self {
            backend,
            revision: 0,
            failed_actions: BTreeMap::new(),
            last_error: None,
        }
    }

    fn error_code(err: &AudioError) -> &'static str {
        match err {
            AudioError::Dependency(_) => "audio_dependency",
            AudioError::Permission(_) => "audio_permission",
            AudioError::NoDevice(_) => "audio_no_device",
            AudioError::Unavailable(_) => "audio_unavailable",
        }
    }

    fn observe(&mut self, reprobe: bool) -> AudioObservation {
        if reprobe {
            self.failed_actions.clear();
        }
        self.revision += 1;
        match self.backend.read() {
            Ok(state) => {
                self.last_error = None;
                AudioObservation {
                    revision: self.revision,
                    state: Some(state),
                    errors: self.failed_actions.clone(),
                }
            }
            Err(err) => {
                let code = Self::error_code(&err).to_string();
                let detail = err.to_string();
                if self.last_error.as_ref() != Some(&(code.clone(), detail.clone())) {
                    log_warn!("System audio query failed ({code}): {detail}");
                    self.last_error = Some((code.clone(), detail));
                }
                let errors = MediaAction::AUDIO_ACTIONS
                    .into_iter()
                    .map(|a| (a, code.clone()))
                    .collect();
                AudioObservation {
                    revision: self.revision,
                    state: None,
                    errors,
                }
            }
        }
    }

    fn media(&mut self, action: MediaAction) -> (Option<String>, AudioObservation) {
        let before = self.observe(false);
        if let Some(err) = before.errors.get(&action).cloned() {
            return (Some(err), before);
        }
        let Some(before_state) = before.state else {
            return (Some("audio_unavailable".to_string()), before);
        };

        let (target_volume, target_mute, op_result) = match action {
            MediaAction::Mute => {
                let target_mute = !before_state.muted;
                (None, target_mute, self.backend.set_muted(target_mute))
            }
            MediaAction::VolumeUp | MediaAction::VolumeDown => {
                let delta = if action == MediaAction::VolumeUp {
                    5.0
                } else {
                    -5.0
                };
                let target_volume = (before_state.volume + delta).clamp(0.0, 100.0);
                let res = self
                    .backend
                    .set_volume(target_volume)
                    .and_then(|_| self.backend.set_muted(false));
                (Some(target_volume), false, res)
            }
            _ => return (Some("audio_unavailable".to_string()), before),
        };

        if let Err(err) = op_result {
            log_error!("System audio operation failed ({:?}): {err}", action);
            let mut code = Self::error_code(&err);
            if code == "audio_unavailable" {
                code = "audio_failed";
            }
            self.failed_actions.insert(action, code.to_string());
            return (Some(code.to_string()), self.observe(false));
        }

        let after = self.observe(false);
        let Some(after_state) = after.state else {
            return (Some("audio_unavailable".to_string()), after);
        };
        let verified = after_state.muted == target_mute
            && target_volume
                .map(|target| (after_state.volume - target).abs() <= 1.0)
                .unwrap_or(true);
        if !verified {
            self.failed_actions
                .insert(action, "audio_not_verified".to_string());
            return (Some("audio_not_verified".to_string()), self.observe(false));
        }
        (None, after)
    }
}

pub struct MediaService {
    input_tx: Sender<InputJob>,
    audio_tx: Sender<AudioJob>,
    handles: Mutex<Vec<JoinHandle<()>>>,
}

impl MediaService {
    pub fn new(input_backend: Box<dyn InputBackend>, audio_backend: Box<dyn AudioBackend>) -> Self {
        let (input_tx, input_rx) = mpsc::channel::<InputJob>();
        let (audio_tx, audio_rx) = mpsc::channel::<AudioJob>();

        let input_thread = thread::Builder::new()
            .name("remote-input".into())
            .spawn(move || {
                let mut state = InputWorkerState::new(input_backend);
                while let Ok(job) = input_rx.recv() {
                    match job {
                        InputJob::Execute { owner, data, reply } => {
                            let _ = reply.send(state.execute(owner, &data));
                        }
                        InputJob::Capabilities { reprobe, reply } => {
                            let _ = reply.send(state.capabilities(reprobe));
                        }
                        InputJob::Media { action, reply } => {
                            let _ = reply.send(state.media(action));
                        }
                        InputJob::Disconnect { owner, reply } => {
                            state.disconnect(owner);
                            let _ = reply.send(());
                        }
                        InputJob::Shutdown => {
                            state.shutdown();
                            break;
                        }
                    }
                }
            })
            .expect("spawn remote-input thread");

        let audio_thread = thread::Builder::new()
            .name("remote-audio".into())
            .spawn(move || {
                let mut state = AudioWorkerState::new(audio_backend);
                while let Ok(job) = audio_rx.recv() {
                    match job {
                        AudioJob::Observe { reprobe, reply } => {
                            let _ = reply.send(state.observe(reprobe));
                        }
                        AudioJob::Media { action, reply } => {
                            let _ = reply.send(state.media(action));
                        }
                        AudioJob::Shutdown => break,
                    }
                }
            })
            .expect("spawn remote-audio thread");

        Self {
            input_tx,
            audio_tx,
            handles: Mutex::new(vec![input_thread, audio_thread]),
        }
    }

    pub fn execute_input(&self, owner: OwnerId, data: Vec<u8>) -> bool {
        let (tx, rx) = mpsc::channel();
        if self
            .input_tx
            .send(InputJob::Execute {
                owner,
                data,
                reply: tx,
            })
            .is_err()
        {
            return false;
        }
        rx.recv().unwrap_or(false)
    }

    pub fn release(&self, owner: OwnerId) {
        let (tx, rx) = mpsc::channel();
        if self
            .input_tx
            .send(InputJob::Disconnect { owner, reply: tx })
            .is_ok()
        {
            let _ = rx.recv();
        }
    }

    pub fn snapshot(
        &self,
        existing_obs: Option<AudioObservation>,
        reprobe: bool,
        request_id: Option<u32>,
        query_id: Option<u64>,
    ) -> MediaSnapshotJson {
        let (in_tx, in_rx) = mpsc::channel();
        let _ = self
            .input_tx
            .send(InputJob::Capabilities { reprobe, reply: in_tx });

        let obs = match existing_obs {
            Some(obs) => obs,
            None => {
                let (au_tx, au_rx) = mpsc::channel();
                let _ = self
                    .audio_tx
                    .send(AudioJob::Observe { reprobe, reply: au_tx });
                au_rx.recv().unwrap_or_else(|_| AudioObservation {
                    revision: 0,
                    state: None,
                    errors: MediaAction::AUDIO_ACTIONS
                        .into_iter()
                        .map(|a| (a, "audio_unavailable".to_string()))
                        .collect(),
                })
            }
        };

        let input_errors = in_rx.recv().unwrap_or_default();
        let mut combined_errors = input_errors;
        for (k, v) in obs.errors {
            combined_errors.insert(k, v);
        }

        let capabilities = MediaAction::ALL
            .into_iter()
            .filter(|a| !combined_errors.contains_key(a))
            .map(MediaAction::as_str)
            .collect();
        let unavailable = combined_errors
            .into_iter()
            .map(|(k, v)| (k.as_str(), v))
            .collect();

        MediaSnapshotJson {
            kind: "media_snapshot",
            version: 1,
            revision: obs.revision,
            request_id,
            query_id,
            capabilities,
            unavailable,
            state: MediaStateJson {
                volume: obs.state.map(|s| s.volume),
                muted: obs.state.map(|s| s.muted),
                playing: None,
                fullscreen: None,
            },
        }
    }

    pub fn execute_media(
        &self,
        action: MediaAction,
        request_id: u32,
    ) -> (MediaResultJson, MediaSnapshotJson) {
        let (error, status, observation) = if action.is_input() {
            let (tx, rx) = mpsc::channel();
            let _ = self.input_tx.send(InputJob::Media { action, reply: tx });
            let err = rx
                .recv()
                .unwrap_or_else(|_| Some("input_failed".to_string()));
            (err, "issued", None)
        } else {
            let (tx, rx) = mpsc::channel();
            let _ = self.audio_tx.send(AudioJob::Media { action, reply: tx });
            match rx.recv() {
                Ok((err, obs)) => (err, "verified", Some(obs)),
                Err(_) => (Some("audio_unavailable".to_string()), "verified", None),
            }
        };

        let result = MediaResultJson {
            kind: "media_result",
            version: 1,
            request_id,
            action: action.as_str(),
            status: if error.is_some() { "error" } else { status },
            error_code: error,
        };
        let snapshot = self.snapshot(observation, false, Some(request_id), None);
        (result, snapshot)
    }

    pub fn close(&self) {
        let _ = self.input_tx.send(InputJob::Shutdown);
        let _ = self.audio_tx.send(AudioJob::Shutdown);
        let handles = std::mem::take(&mut *self.handles.lock().unwrap());
        for handle in handles {
            let _ = handle.join();
        }
    }
}

impl Drop for MediaService {
    fn drop(&mut self) {
        self.close();
    }
}
