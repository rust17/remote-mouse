//! Versioned local named-pipe protocol (VERSION = 3) shared between RemoteMouse and RemoteMouseInput.

use sha2::{Digest, Sha256};

#[cfg(windows)]
pub mod win;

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
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(self.0) }
}
impl std::error::Error for ProtocolError {}

pub fn key_code(name: &str) -> Option<u16> {
    Some(match name {
        "enter" | "return" => 0x0D, "tab" => 0x09, "esc" | "escape" => 0x1B,
        "backspace" => 0x08, "delete" => 0x2E, "insert" => 0x2D, "home" => 0x24,
        "end" => 0x23, "pageup" => 0x21, "pagedown" => 0x22, "left" => 0x25,
        "up" => 0x26, "right" => 0x27, "down" => 0x28, "space" => 0x20,
        "win" | "cmd" | "meta" => 0x5B, "ctrl" => 0x11, "shift" => 0x10,
        "alt" => 0x12, "capslock" => 0x14,
        _ => {
            let n = name.strip_prefix('f')?.parse::<u16>().ok()?;
            return (1..=24).contains(&n).then_some(0x6F + n);
        }
    })
}

fn hex_of(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn sha256_hex(bytes: &[u8]) -> String { hex_of(&Sha256::digest(bytes)) }
pub fn identity(sid: &str) -> String { format!("RemoteMouseInput-{}", hex_of(&Sha256::digest(sid.as_bytes())[..8])) }
pub fn pipe_name(sid: &str, session_id: u32) -> String { format!(r"\\.\pipe\{}-{session_id}", identity(sid)) }

pub fn is_valid_sid(sid: &str) -> bool {
    let Some(rest) = sid.strip_prefix("S-1-") else { return false };
    let parts: Vec<&str> = rest.split('-').collect();
    parts.len() >= 2 && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn pack_fixed(action: u8, x: i16, y: i16, button: u8, modifiers: u8) -> Vec<u8> {
    let ([x0, x1], [y0, y1]) = (x.to_le_bytes(), y.to_le_bytes());
    vec![VERSION, action, x0, x1, y0, y1, button, modifiers]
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
        PipeCommand::Text { text } => [&[VERSION, TEXT, 0], text.as_bytes()].concat(),
        PipeCommand::Key { key, modifiers } => [&[VERSION, KEY, *modifiers], key.as_bytes()].concat(),
    }
}

pub fn decode(data: &[u8]) -> Result<PipeCommand, ProtocolError> {
    if data.len() >= 3 && data[0] == VERSION && matches!(data[1], TEXT | KEY) {
        let (action, modifiers) = (data[1], data[2]);
        if data.len() > MAX_TEXT_PACKET_SIZE || modifiers > 15 || (action == TEXT && modifiers != 0) {
            return Err(ProtocolError("Invalid keyboard command"));
        }
        let text = std::str::from_utf8(&data[3..]).map_err(|_| ProtocolError("Invalid UTF-8 in keyboard command"))?;
        if action == TEXT {
            return Ok(PipeCommand::Text { text: text.to_string() });
        }
        let printable_ascii = text.len() == 1 && (0x20..=0x7E).contains(&text.as_bytes()[0]);
        if key_code(text).is_none() && text != "select_all" && !printable_ascii {
            return Err(ProtocolError("Unsupported key"));
        }
        return Ok(PipeCommand::Key { key: text.to_string(), modifiers });
    }
    if data.len() != FIXED_PACKET_SIZE {
        return Err(ProtocolError("Invalid mouse command size"));
    }
    let (version, action, button, modifiers) = (data[0], data[1], data[6], data[7]);
    let (x, y) = (i16::from_le_bytes([data[2], data[3]]), i16::from_le_bytes([data[4], data[5]]));
    if version != VERSION || !(MOVE..=PING).contains(&action) || modifiers > 15 {
        return Err(ProtocolError("Unsupported mouse command"));
    }
    if (action == CLICK && !matches!(button, 1 | 2))
        || (action == DRAG && !matches!(button, 0 | 1))
        || (!matches!(action, CLICK | DRAG) && button != 0)
        || (!matches!(action, MOVE | SCROLL) && (x != 0 || y != 0))
        || (!matches!(action, CLICK | RELEASE) && modifiers != 0)
    {
        return Err(ProtocolError("Invalid mouse command fields"));
    }
    Ok(match action {
        MOVE => PipeCommand::Move { dx: x, dy: y },
        CLICK => PipeCommand::Click { button, modifiers },
        SCROLL => PipeCommand::Scroll { sx: x, sy: y },
        DRAG => PipeCommand::Drag { pressed: button == 1 },
        DOUBLE_CLICK => PipeCommand::DoubleClick,
        RELEASE => PipeCommand::Release { modifiers },
        PING => PipeCommand::Ping,
        _ => unreachable!(),
    })
}

pub fn requires_privileged_input(cur_il: u32, cur_ui: bool, tgt_il: u32, tgt_ui: bool) -> bool {
    tgt_il > cur_il || (tgt_il == cur_il && tgt_ui && !cur_ui)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_mouse_and_keyboard() {
        let cases = [
            PipeCommand::Move { dx: -12, dy: 34 },
            PipeCommand::Click { button: 2, modifiers: MOD_CTRL | MOD_ALT },
            PipeCommand::Scroll { sx: 1, sy: -3 },
            PipeCommand::Drag { pressed: true },
            PipeCommand::DoubleClick,
            PipeCommand::Release { modifiers: MOD_SHIFT },
            PipeCommand::Ping,
            PipeCommand::Text { text: "你好世界".to_string() },
            PipeCommand::Key { key: "select_all".to_string(), modifiers: 0 },
            PipeCommand::Key { key: "f12".to_string(), modifiers: MOD_WIN },
        ];
        for case in cases {
            assert_eq!(decode(&encode(&case)).unwrap(), case);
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
        assert!(!is_valid_sid("S-1-5") && !is_valid_sid("not-a-sid"));
        let id = identity("S-1-5-21-100-200-1001");
        assert!(id.starts_with("RemoteMouseInput-") && id.len() == 33);
    }

    #[test]
    fn uipi_privilege_comparison() {
        const M: u32 = 0x2000;
        const H: u32 = 0x3000;
        const S: u32 = 0x4000;
        assert!(!requires_privileged_input(M, false, M, false));
        assert!(requires_privileged_input(M, false, H, false));
        assert!(requires_privileged_input(M, false, M, true));
        assert!(requires_privileged_input(M, false, S, false));
        assert!(!requires_privileged_input(H, false, M, false));
        assert!(!requires_privileged_input(H, false, H, false));
        assert!(requires_privileged_input(H, false, H, true));
        assert!(requires_privileged_input(H, false, S, false));
    }
}
