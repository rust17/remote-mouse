//! Versioned local named-pipe protocol shared between RemoteMouse and RemoteMouseInput.
//! Wire-compatible with Python `server.windows.input` (VERSION = 3).

use sha2::{Digest, Sha256};

pub const VERSION: u8 = 3;

pub const NORMAL: u8 = 0;
pub const HANDLED: u8 = 1;
pub const FAILED: u8 = 2;

pub const MOVE: u8 = 1;
pub const CLICK: u8 = 2;
pub const SCROLL: u8 = 3;
pub const DRAG: u8 = 4;
pub const DOUBLE_CLICK: u8 = 5;
pub const RELEASE: u8 = 6;
pub const PING: u8 = 7;
pub const TEXT: u8 = 8;
pub const KEY: u8 = 9;

pub const FIXED_PACKET_SIZE: usize = 8;
pub const MAX_TEXT_PACKET_SIZE: usize = 4099;

pub const MOD_CTRL: u8 = 1 << 0;
pub const MOD_SHIFT: u8 = 1 << 1;
pub const MOD_ALT: u8 = 1 << 2;
pub const MOD_WIN: u8 = 1 << 3;

pub const MODIFIER_VK_CODES: [u16; 4] = [0x11, 0x10, 0x12, 0x5B];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipeCommand {
    Move { dx: i16, dy: i16 },
    Click { button: u8, modifiers: u8 },
    Scroll { sx: i16, sy: i16 },
    Drag { pressed: bool },
    DoubleClick,
    Release { modifiers: u8 },
    Ping,
    Text { text: String },
    Key { key: String, modifiers: u8 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolError(pub &'static str);

impl std::fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ProtocolError {}

/// Lookup Windows virtual-key code for named keys.
pub fn key_code(name: &str) -> Option<u16> {
    match name {
        "enter" | "return" => Some(0x0D),
        "tab" => Some(0x09),
        "esc" | "escape" => Some(0x1B),
        "backspace" => Some(0x08),
        "delete" => Some(0x2E),
        "insert" => Some(0x2D),
        "home" => Some(0x24),
        "end" => Some(0x23),
        "pageup" => Some(0x21),
        "pagedown" => Some(0x22),
        "left" => Some(0x25),
        "up" => Some(0x26),
        "right" => Some(0x27),
        "down" => Some(0x28),
        "space" => Some(0x20),
        "win" | "cmd" | "meta" => Some(0x5B),
        "ctrl" => Some(0x11),
        "shift" => Some(0x10),
        "alt" => Some(0x12),
        "capslock" => Some(0x14),
        _ => {
            if let Some(rest) = name.strip_prefix('f') {
                if let Ok(n) = rest.parse::<u16>() {
                    if (1..=24).contains(&n) {
                        return Some(0x6F + n);
                    }
                }
            }
            None
        }
    }
}

pub fn identity(sid: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(sid.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    format!("RemoteMouseInput-{hex}")
}

pub fn pipe_name(sid: &str, session_id: u32) -> String {
    format!(r"\\.\pipe\{}-{session_id}", identity(sid))
}

pub fn is_valid_sid(sid: &str) -> bool {
    let Some(rest) = sid.strip_prefix("S-1-") else {
        return false;
    };
    let mut parts = rest.split('-');
    let mut count = 0usize;
    for part in &mut parts {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        count += 1;
    }
    count >= 2
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

pub fn encode(cmd: &PipeCommand) -> Vec<u8> {
    match cmd {
        PipeCommand::Move { dx, dy } => pack_fixed(MOVE, *dx, *dy, 0, 0),
        PipeCommand::Click { button, modifiers } => pack_fixed(CLICK, 0, 0, *button, *modifiers),
        PipeCommand::Scroll { sx, sy } => pack_fixed(SCROLL, *sx, *sy, 0, 0),
        PipeCommand::Drag { pressed } => pack_fixed(DRAG, 0, 0, u8::from(*pressed), 0),
        PipeCommand::DoubleClick => pack_fixed(DOUBLE_CLICK, 0, 0, 0, 0),
        PipeCommand::Release { modifiers } => pack_fixed(RELEASE, 0, 0, 0, *modifiers),
        PipeCommand::Ping => pack_fixed(PING, 0, 0, 0, 0),
        PipeCommand::Text { text } => {
            let mut buf = Vec::with_capacity(3 + text.len());
            buf.extend_from_slice(&[VERSION, TEXT, 0]);
            buf.extend_from_slice(text.as_bytes());
            buf
        }
        PipeCommand::Key { key, modifiers } => {
            let mut buf = Vec::with_capacity(3 + key.len());
            buf.extend_from_slice(&[VERSION, KEY, *modifiers]);
            buf.extend_from_slice(key.as_bytes());
            buf
        }
    }
}

fn pack_fixed(action: u8, x: i16, y: i16, button: u8, modifiers: u8) -> Vec<u8> {
    let x_bytes = x.to_le_bytes();
    let y_bytes = y.to_le_bytes();
    vec![
        VERSION, action, x_bytes[0], x_bytes[1], y_bytes[0], y_bytes[1], button, modifiers,
    ]
}

pub fn decode(data: &[u8]) -> Result<PipeCommand, ProtocolError> {
    if data.len() >= 3 && data[0] == VERSION && matches!(data[1], TEXT | KEY) {
        let action = data[1];
        let modifiers = data[2];
        if data.len() > MAX_TEXT_PACKET_SIZE || modifiers > 15 || (action == TEXT && modifiers != 0)
        {
            return Err(ProtocolError("Invalid keyboard command"));
        }
        let text = std::str::from_utf8(&data[3..])
            .map_err(|_| ProtocolError("Invalid UTF-8 in keyboard command"))?;
        if action == TEXT {
            return Ok(PipeCommand::Text {
                text: text.to_string(),
            });
        }
        let is_single_printable_ascii = text.len() == 1
            && text
                .bytes()
                .next()
                .is_some_and(|b| (0x20..=0x7E).contains(&b));
        if key_code(text).is_none() && text != "select_all" && !is_single_printable_ascii {
            return Err(ProtocolError("Unsupported key"));
        }
        return Ok(PipeCommand::Key {
            key: text.to_string(),
            modifiers,
        });
    }

    if data.len() != FIXED_PACKET_SIZE {
        return Err(ProtocolError("Invalid mouse command size"));
    }

    let version = data[0];
    let action = data[1];
    let x = i16::from_le_bytes([data[2], data[3]]);
    let y = i16::from_le_bytes([data[4], data[5]]);
    let button = data[6];
    let modifiers = data[7];

    if version != VERSION || !(MOVE..=PING).contains(&action) || modifiers > 15 {
        return Err(ProtocolError("Unsupported mouse command"));
    }
    if action == CLICK && !matches!(button, 1 | 2) {
        return Err(ProtocolError("Invalid button"));
    }
    if !matches!(action, CLICK | DRAG) && button != 0 {
        return Err(ProtocolError("Unexpected mouse button"));
    }
    if action == DRAG && !matches!(button, 0 | 1) {
        return Err(ProtocolError("Invalid drag state"));
    }
    if !matches!(action, MOVE | SCROLL) && (x != 0 || y != 0) {
        return Err(ProtocolError("Unexpected mouse coordinates"));
    }
    if !matches!(action, CLICK | RELEASE) && modifiers != 0 {
        return Err(ProtocolError("Unexpected modifiers"));
    }

    Ok(match action {
        MOVE => PipeCommand::Move { dx: x, dy: y },
        CLICK => PipeCommand::Click { button, modifiers },
        SCROLL => PipeCommand::Scroll { sx: x, sy: y },
        DRAG => PipeCommand::Drag {
            pressed: button == 1,
        },
        DOUBLE_CLICK => PipeCommand::DoubleClick,
        RELEASE => PipeCommand::Release { modifiers },
        PING => PipeCommand::Ping,
        _ => unreachable!(),
    })
}

/// Returns whether Windows UIPI blocks the current process from injecting input
/// into a foreground window on the default desktop, requiring the SYSTEM helper.
pub fn requires_privileged_input(
    current_il: u32,
    current_ui_access: bool,
    target_il: u32,
    target_ui_access: bool,
) -> bool {
    target_il > current_il || (target_il == current_il && target_ui_access && !current_ui_access)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_mouse_and_keyboard() {
        let cases = [
            PipeCommand::Move { dx: -12, dy: 34 },
            PipeCommand::Click {
                button: 2,
                modifiers: MOD_CTRL | MOD_ALT,
            },
            PipeCommand::Scroll { sx: 1, sy: -3 },
            PipeCommand::Drag { pressed: true },
            PipeCommand::DoubleClick,
            PipeCommand::Release {
                modifiers: MOD_SHIFT,
            },
            PipeCommand::Ping,
            PipeCommand::Text {
                text: "你好世界".to_string(),
            },
            PipeCommand::Key {
                key: "select_all".to_string(),
                modifiers: 0,
            },
            PipeCommand::Key {
                key: "f12".to_string(),
                modifiers: MOD_WIN,
            },
        ];
        for case in cases {
            let wire = encode(&case);
            assert_eq!(decode(&wire).unwrap(), case);
        }
    }

    #[test]
    fn rejects_invalid_packets() {
        assert!(decode(&[]).is_err());
        assert!(decode(&[VERSION, CLICK, 0, 0, 0, 0, 3, 0]).is_err());
        assert!(decode(&[VERSION, MOVE, 1, 0, 0, 0, 0, 1]).is_err());
        assert!(decode(&[VERSION, TEXT, 1, b'a']).is_err());
        assert!(decode(&[VERSION, KEY, 0, b'b', b'a', b'd']).is_err());
    }

    #[test]
    fn sid_validation_and_identity() {
        assert!(is_valid_sid("S-1-5-21-100-200-1001"));
        assert!(!is_valid_sid("S-1-5"));
        assert!(!is_valid_sid("not-a-sid"));
        assert!(identity("S-1-5-21-100-200-1001").starts_with("RemoteMouseInput-"));
        assert_eq!(identity("S-1-5-21-100-200-1001").len(), 17 + 16);
    }

    #[test]
    fn uipi_privilege_comparison() {
        const MEDIUM: u32 = 0x2000;
        const HIGH: u32 = 0x3000;
        const SYSTEM: u32 = 0x4000;

        // Medium process: ordinary OK; High / UIAccess / System require helper.
        assert!(!requires_privileged_input(MEDIUM, false, MEDIUM, false));
        assert!(requires_privileged_input(MEDIUM, false, HIGH, false));
        assert!(requires_privileged_input(MEDIUM, false, MEDIUM, true));
        assert!(requires_privileged_input(MEDIUM, false, SYSTEM, false));

        // Elevated (High) process: ordinary and High windows OK directly; UIAccess / System require helper.
        assert!(!requires_privileged_input(HIGH, false, MEDIUM, false));
        assert!(!requires_privileged_input(HIGH, false, HIGH, false));
        assert!(requires_privileged_input(HIGH, false, HIGH, true));
        assert!(requires_privileged_input(HIGH, false, SYSTEM, false));
    }
}
