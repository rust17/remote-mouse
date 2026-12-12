use std::collections::BTreeMap;
use serde::Serialize;

pub const OP_MOVE: u8 = 0x01;
pub const OP_CLICK: u8 = 0x02;
pub const OP_SCROLL: u8 = 0x03;
pub const OP_DRAG: u8 = 0x04;
pub const OP_TEXT: u8 = 0x05;
pub const OP_KEY_ACTION: u8 = 0x06;
pub const OP_MEDIA: u8 = 0x07;
pub const OP_MEDIA_QUERY: u8 = 0x08;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum MediaAction {
    Rewind = 1, PlayPause = 2, Forward = 3,
    VolumeDown = 4, Mute = 5, VolumeUp = 6, Fullscreen = 7,
}

impl MediaAction {
    pub const ALL: [Self; 7] = [Self::Rewind, Self::PlayPause, Self::Forward, Self::VolumeDown, Self::Mute, Self::VolumeUp, Self::Fullscreen];
    pub const INPUT_ACTIONS: [Self; 4] = [Self::Rewind, Self::PlayPause, Self::Forward, Self::Fullscreen];
    pub const AUDIO_ACTIONS: [Self; 3] = [Self::VolumeDown, Self::Mute, Self::VolumeUp];

    pub fn from_u8(v: u8) -> Option<Self> {
        Self::ALL.get((v as usize).wrapping_sub(1)).copied()
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rewind => "rewind", Self::PlayPause => "play_pause", Self::Forward => "forward",
            Self::VolumeDown => "volume_down", Self::Mute => "mute", Self::VolumeUp => "volume_up", Self::Fullscreen => "fullscreen",
        }
    }

    pub fn is_input(self) -> bool {
        matches!(self, Self::Rewind | Self::PlayPause | Self::Forward | Self::Fullscreen)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaPacket { Command { action: MediaAction, request_id: u32 }, Query }

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputPacket {
    Move { dx: i16, dy: i16 },
    Click { button: u8, modifiers: u8 },
    Scroll { sx: i16, sy: i16 },
    Drag { pressed: bool },
    Text { text: String },
    KeyAction { modifiers: u8, key: String },
}

pub fn decode_media_command(data: &[u8]) -> Result<MediaPacket, &'static str> {
    if data == [OP_MEDIA_QUERY] { return Ok(MediaPacket::Query); }
    if data.len() != 6 || data[0] != OP_MEDIA { return Err("Invalid media packet length or opcode"); }
    let action = MediaAction::from_u8(data[1]).ok_or("Invalid media action")?;
    Ok(MediaPacket::Command { action, request_id: u32::from_be_bytes([data[2], data[3], data[4], data[5]]) })
}

pub fn decode_input_packet(data: &[u8]) -> Option<InputPacket> {
    match *data.first()? {
        OP_MOVE if data.len() >= 5 => Some(InputPacket::Move { dx: i16::from_be_bytes([data[1], data[2]]), dy: i16::from_be_bytes([data[3], data[4]]) }),
        OP_CLICK if data.len() >= 2 => Some(InputPacket::Click { button: data[1], modifiers: data.get(2).copied().unwrap_or(0) }),
        OP_SCROLL if data.len() >= 5 => Some(InputPacket::Scroll { sx: i16::from_be_bytes([data[1], data[2]]), sy: i16::from_be_bytes([data[3], data[4]]) }),
        OP_DRAG if data.len() == 2 && data[1] <= 1 => Some(InputPacket::Drag { pressed: data[1] == 1 }),
        OP_TEXT => Some(InputPacket::Text { text: std::str::from_utf8(&data[1..]).ok()?.to_string() }),
        OP_KEY_ACTION if data.len() >= 2 => Some(InputPacket::KeyAction { modifiers: data[1], key: std::str::from_utf8(&data[2..]).ok()?.to_string() }),
        _ => None,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MediaStateJson { pub volume: Option<f64>, pub muted: Option<bool>, pub playing: Option<bool>, pub fullscreen: Option<bool> }

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaSnapshotJson {
    #[serde(rename = "type")] pub kind: &'static str,
    pub version: u8,
    pub revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")] pub request_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")] pub query_id: Option<u64>,
    pub capabilities: Vec<&'static str>,
    pub unavailable: BTreeMap<&'static str, String>,
    pub state: MediaStateJson,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaResultJson {
    #[serde(rename = "type")] pub kind: &'static str,
    pub version: u8,
    pub request_id: u32,
    pub action: &'static str,
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")] pub error_code: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaProtocolErrorJson {
    #[serde(rename = "type")] pub kind: &'static str,
    pub version: u8,
    pub error_code: &'static str,
}

impl MediaProtocolErrorJson {
    pub fn invalid_packet() -> Self { Self { kind: "media_protocol_error", version: 1, error_code: "invalid_packet" } }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_media_packets() {
        assert_eq!(decode_media_command(&[OP_MEDIA_QUERY]), Ok(MediaPacket::Query));
        assert_eq!(decode_media_command(&[OP_MEDIA, 6, 0, 0, 0, 42]), Ok(MediaPacket::Command { action: MediaAction::VolumeUp, request_id: 42 }));
        assert!(decode_media_command(&[OP_MEDIA, 99, 0, 0, 0, 1]).is_err());
        assert!(decode_media_command(&[OP_MEDIA, 1, 0]).is_err());
    }

    #[test]
    fn decode_input_packets() {
        assert_eq!(decode_input_packet(&[OP_MOVE, 0xFF, 0xF6, 0x00, 0x14]), Some(InputPacket::Move { dx: -10, dy: 20 }));
        assert_eq!(decode_input_packet(&[OP_CLICK, 1, 5]), Some(InputPacket::Click { button: 1, modifiers: 5 }));
        assert_eq!(decode_input_packet(&[OP_DRAG, 1]), Some(InputPacket::Drag { pressed: true }));
        assert_eq!(decode_input_packet(&[OP_DRAG, 2]), None);
    }
}
