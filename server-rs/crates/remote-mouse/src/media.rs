//! Ordered serial input worker and independent serial system audio worker.

use std::collections::BTreeMap;
use std::sync::mpsc::{self, Sender};
use std::sync::Mutex;
use std::thread::{self, JoinHandle};

use crate::platform::audio::{AudioBackend, AudioError, AudioState};
use crate::platform::input::InputBackend;
use crate::protocol::{decode_input_packet, InputPacket, MediaAction, MediaResultJson, MediaSnapshotJson, MediaStateJson};
use crate::{log_error, log_warn};

pub type OwnerId = u64;

enum InputJob {
    Execute { owner: OwnerId, data: Vec<u8>, reply: Sender<bool> },
    Capabilities { reprobe: bool, reply: Sender<BTreeMap<MediaAction, String>> },
    Media { action: MediaAction, reply: Sender<Option<String>> },
    Disconnect { owner: OwnerId, reply: Sender<()> },
    Shutdown,
}

#[derive(Debug, Clone)]
pub struct AudioObservation {
    pub revision: u64,
    pub state: Option<AudioState>,
    pub errors: BTreeMap<MediaAction, String>,
}

enum AudioJob {
    Observe { reprobe: bool, reply: Sender<AudioObservation> },
    Media { action: MediaAction, reply: Sender<(Option<String>, AudioObservation)> },
    Shutdown,
}

struct InputWorker {
    backend: Box<dyn InputBackend>,
    drag_owner: Option<OwnerId>,
    failed: BTreeMap<MediaAction, String>,
}

impl InputWorker {
    fn capabilities(&mut self, reprobe: bool) -> BTreeMap<MediaAction, String> {
        if reprobe { self.failed.clear(); }
        let mut errors = match self.backend.probe_unavailable() {
            Some(err) => MediaAction::INPUT_ACTIONS.into_iter().map(|a| (a, err.to_string())).collect(),
            None => self.failed.clone(),
        };
        if self.drag_owner.is_some() { errors.insert(MediaAction::Fullscreen, "drag_busy".into()); }
        errors
    }

    fn execute(&mut self, owner: OwnerId, data: &[u8]) -> bool {
        let Some(pkt) = decode_input_packet(data) else { return false };
        match pkt {
            InputPacket::Drag { pressed: true } => match self.drag_owner {
                Some(cur) => cur == owner,
                None => { self.drag_owner = Some(owner); self.backend.execute(InputPacket::Drag { pressed: true }) }
            },
            InputPacket::Drag { pressed: false } => self.drag_owner == Some(owner) && self.release(owner),
            InputPacket::Click { .. } | InputPacket::Scroll { .. } if self.drag_owner.is_some() => false,
            InputPacket::Move { .. } if self.drag_owner.is_some() && self.drag_owner != Some(owner) => false,
            other => self.backend.execute(other),
        }
    }

    fn release(&mut self, owner: OwnerId) -> bool {
        if self.drag_owner != Some(owner) { return true; }
        if !self.backend.execute(InputPacket::Drag { pressed: false }) {
            log_warn!("Failed to release drag; retaining owner for shutdown retry");
            return false;
        }
        self.drag_owner = None;
        true
    }

    fn media(&mut self, action: MediaAction) -> Option<String> {
        if let Some(err) = self.capabilities(false).get(&action).cloned() { return Some(err); }
        let ok = match action {
            MediaAction::Fullscreen => self.backend.double_click(),
            MediaAction::Rewind => self.backend.media_key("left"),
            MediaAction::PlayPause => self.backend.media_key("space"),
            MediaAction::Forward => self.backend.media_key("right"),
            _ => false,
        };
        if !ok {
            log_error!("Media input failed: {:?}", action);
            self.failed.insert(action, "input_failed".into());
            return Some("input_failed".into());
        }
        None
    }
}

struct AudioWorker {
    backend: Box<dyn AudioBackend>,
    revision: u64,
    failed: BTreeMap<MediaAction, String>,
    last_error: Option<(String, String)>,
}

impl AudioWorker {
    fn err_code(err: &AudioError) -> &'static str {
        match err {
            AudioError::Dependency(_) => "audio_dependency",
            AudioError::Permission(_) => "audio_permission",
            AudioError::NoDevice(_) => "audio_no_device",
            AudioError::Unavailable(_) => "audio_unavailable",
        }
    }

    fn observe(&mut self, reprobe: bool) -> AudioObservation {
        if reprobe { self.failed.clear(); }
        self.revision += 1;
        match self.backend.read() {
            Ok(state) => {
                self.last_error = None;
                AudioObservation { revision: self.revision, state: Some(state), errors: self.failed.clone() }
            }
            Err(err) => {
                let (code, detail) = (Self::err_code(&err).to_string(), err.to_string());
                if self.last_error.as_ref() != Some(&(code.clone(), detail.clone())) {
                    log_warn!("System audio query failed ({code}): {detail}");
                    self.last_error = Some((code.clone(), detail));
                }
                let errors = MediaAction::AUDIO_ACTIONS.into_iter().map(|a| (a, code.clone())).collect();
                AudioObservation { revision: self.revision, state: None, errors }
            }
        }
    }

    fn media(&mut self, action: MediaAction) -> (Option<String>, AudioObservation) {
        let before = self.observe(false);
        if let Some(err) = before.errors.get(&action).cloned() { return (Some(err), before); }
        let Some(bs) = before.state else { return (Some("audio_unavailable".into()), before); };
        let (target_vol, target_mute, res) = match action {
            MediaAction::Mute => (None, !bs.muted, self.backend.set_muted(!bs.muted)),
            MediaAction::VolumeUp | MediaAction::VolumeDown => {
                let tv = (bs.volume + if action == MediaAction::VolumeUp { 5.0 } else { -5.0 }).clamp(0.0, 100.0);
                (Some(tv), false, self.backend.set_volume(tv).and_then(|_| self.backend.set_muted(false)))
            }
            _ => return (Some("audio_unavailable".into()), before),
        };
        if let Err(err) = res {
            log_error!("System audio operation failed ({:?}): {err}", action);
            let code = match Self::err_code(&err) { "audio_unavailable" => "audio_failed", c => c }.to_string();
            self.failed.insert(action, code.clone());
            return (Some(code), self.observe(false));
        }
        let after = self.observe(false);
        let Some(as_) = after.state else { return (Some("audio_unavailable".into()), after); };
        if as_.muted != target_mute || target_vol.is_some_and(|t| (as_.volume - t).abs() > 1.0) {
            self.failed.insert(action, "audio_not_verified".into());
            return (Some("audio_not_verified".into()), self.observe(false));
        }
        (None, after)
    }
}

fn call_worker<J, R>(tx: &Sender<J>, make: impl FnOnce(Sender<R>) -> J) -> Option<R> {
    let (rtx, rrx) = mpsc::channel();
    tx.send(make(rtx)).ok()?;
    rrx.recv().ok()
}

pub struct MediaService {
    input_tx: Sender<InputJob>,
    audio_tx: Sender<AudioJob>,
    handles: Mutex<Vec<JoinHandle<()>>>,
}

impl MediaService {
    pub fn new(input_backend: Box<dyn InputBackend>, audio_backend: Box<dyn AudioBackend>) -> Self {
        let ((input_tx, input_rx), (audio_tx, audio_rx)) = (mpsc::channel(), mpsc::channel());
        let in_t = thread::Builder::new().name("remote-input".into()).spawn(move || {
            let mut st = InputWorker { backend: input_backend, drag_owner: None, failed: BTreeMap::new() };
            while let Ok(job) = input_rx.recv() {
                match job {
                    InputJob::Execute { owner, data, reply } => { let _ = reply.send(st.execute(owner, &data)); }
                    InputJob::Capabilities { reprobe, reply } => { let _ = reply.send(st.capabilities(reprobe)); }
                    InputJob::Media { action, reply } => { let _ = reply.send(st.media(action)); }
                    InputJob::Disconnect { owner, reply } => {
                        st.release(owner);
                        if st.drag_owner.is_none() { st.backend.disconnect(); }
                        let _ = reply.send(());
                    }
                    InputJob::Shutdown => {
                        if let Some(o) = st.drag_owner { st.release(o); }
                        st.backend.disconnect();
                        break;
                    }
                }
            }
        }).expect("spawn remote-input thread");

        let au_t = thread::Builder::new().name("remote-audio".into()).spawn(move || {
            let mut st = AudioWorker { backend: audio_backend, revision: 0, failed: BTreeMap::new(), last_error: None };
            while let Ok(job) = audio_rx.recv() {
                match job {
                    AudioJob::Observe { reprobe, reply } => { let _ = reply.send(st.observe(reprobe)); }
                    AudioJob::Media { action, reply } => { let _ = reply.send(st.media(action)); }
                    AudioJob::Shutdown => break,
                }
            }
        }).expect("spawn remote-audio thread");

        Self { input_tx, audio_tx, handles: Mutex::new(vec![in_t, au_t]) }
    }

    pub fn execute_input(&self, owner: OwnerId, data: Vec<u8>) -> bool {
        call_worker(&self.input_tx, |reply| InputJob::Execute { owner, data, reply }).unwrap_or(false)
    }

    pub fn release(&self, owner: OwnerId) {
        let _ = call_worker(&self.input_tx, |reply| InputJob::Disconnect { owner, reply });
    }

    pub fn snapshot(&self, existing_obs: Option<AudioObservation>, reprobe: bool, request_id: Option<u32>, query_id: Option<u64>) -> MediaSnapshotJson {
        let (in_tx, in_rx) = mpsc::channel();
        let _ = self.input_tx.send(InputJob::Capabilities { reprobe, reply: in_tx });
        let obs = existing_obs.unwrap_or_else(|| {
            call_worker(&self.audio_tx, |reply| AudioJob::Observe { reprobe, reply }).unwrap_or_else(|| AudioObservation {
                revision: 0,
                state: None,
                errors: MediaAction::AUDIO_ACTIONS.into_iter().map(|a| (a, "audio_unavailable".into())).collect(),
            })
        });
        let mut errors = in_rx.recv().unwrap_or_default();
        errors.extend(obs.errors);
        MediaSnapshotJson {
            kind: "media_snapshot",
            version: 1,
            revision: obs.revision,
            request_id,
            query_id,
            capabilities: MediaAction::ALL.into_iter().filter(|a| !errors.contains_key(a)).map(MediaAction::as_str).collect(),
            unavailable: errors.into_iter().map(|(k, v)| (k.as_str(), v)).collect(),
            state: MediaStateJson { volume: obs.state.map(|s| s.volume), muted: obs.state.map(|s| s.muted), playing: None, fullscreen: None },
        }
    }

    pub fn execute_media(&self, action: MediaAction, request_id: u32) -> (MediaResultJson, MediaSnapshotJson) {
        let (error, status, obs) = if action.is_input() {
            (call_worker(&self.input_tx, |reply| InputJob::Media { action, reply }).unwrap_or_else(|| Some("input_failed".into())), "issued", None)
        } else {
            match call_worker(&self.audio_tx, |reply| AudioJob::Media { action, reply }) {
                Some((err, obs)) => (err, "verified", Some(obs)),
                None => (Some("audio_unavailable".into()), "verified", None),
            }
        };
        let result = MediaResultJson {
            kind: "media_result", version: 1, request_id, action: action.as_str(),
            status: if error.is_some() { "error" } else { status }, error_code: error,
        };
        (result, self.snapshot(obs, false, Some(request_id), None))
    }

    pub fn close(&self) {
        let _ = self.input_tx.send(InputJob::Shutdown);
        let _ = self.audio_tx.send(AudioJob::Shutdown);
        for h in std::mem::take(&mut *self.handles.lock().unwrap()) { let _ = h.join(); }
    }
}

impl Drop for MediaService { fn drop(&mut self) { self.close(); } }
