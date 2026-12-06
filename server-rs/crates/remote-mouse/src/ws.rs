//! Minimal, full-duplex, zero-polling RFC6455 WebSocket server framing.
//! Splits `TcpStream` into independent blocking `WsReader` and thread-safe `WsWriter`
//! so media replies never block waiting on the read loop.

use std::io::{self, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::Mutex;

const WS_GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_FRAME_LEN: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsFrame {
    Binary(Vec<u8>),
    Text(String),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close,
}

pub fn derive_accept_key(client_key: &str) -> String {
    let mut input = Vec::with_capacity(client_key.len() + WS_GUID.len());
    input.extend_from_slice(client_key.trim().as_bytes());
    input.extend_from_slice(WS_GUID);
    let digest = sha1(&input);
    base64_encode(&digest)
}

pub fn split_websocket(stream: TcpStream) -> io::Result<(WsReader, WsWriter)> {
    let write_stream = stream.try_clone()?;
    Ok((
        WsReader {
            reader: BufReader::new(stream),
        },
        WsWriter {
            writer: Mutex::new(write_stream),
        },
    ))
}

pub struct WsReader {
    reader: BufReader<TcpStream>,
}

impl WsReader {
    pub fn read_message(&mut self) -> io::Result<WsFrame> {
        let mut fragmented_opcode: Option<u8> = None;
        let mut fragmented_payload = Vec::new();

        loop {
            let mut head = [0u8; 2];
            self.reader.read_exact(&mut head)?;
            let fin = (head[0] & 0x80) != 0;
            let opcode = head[0] & 0x0F;
            let masked = (head[1] & 0x80) != 0;
            let len7 = head[1] & 0x7F;

            let payload_len: usize = match len7 {
                0..=125 => len7 as usize,
                126 => {
                    let mut ext = [0u8; 2];
                    self.reader.read_exact(&mut ext)?;
                    u16::from_be_bytes(ext) as usize
                }
                127 => {
                    let mut ext = [0u8; 8];
                    self.reader.read_exact(&mut ext)?;
                    let v = u64::from_be_bytes(ext);
                    if v > MAX_FRAME_LEN as u64 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "WebSocket frame too large",
                        ));
                    }
                    v as usize
                }
                _ => unreachable!(),
            };

            if payload_len > MAX_FRAME_LEN {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "WebSocket frame too large",
                ));
            }

            let mask_key = if masked {
                let mut key = [0u8; 4];
                self.reader.read_exact(&mut key)?;
                Some(key)
            } else {
                None
            };

            let mut payload = vec![0u8; payload_len];
            if payload_len > 0 {
                self.reader.read_exact(&mut payload)?;
                if let Some(key) = mask_key {
                    for (idx, byte) in payload.iter_mut().enumerate() {
                        *byte ^= key[idx & 3];
                    }
                }
            }

            // Control frames may be interleaved inside fragmented messages.
            match opcode {
                0x8 => return Ok(WsFrame::Close),
                0x9 => return Ok(WsFrame::Ping(payload)),
                0xA => return Ok(WsFrame::Pong(payload)),
                0x1 | 0x2 => {
                    if fin {
                        if opcode == 0x2 {
                            return Ok(WsFrame::Binary(payload));
                        }
                        let text = String::from_utf8(payload).map_err(|_| {
                            io::Error::new(io::ErrorKind::InvalidData, "Invalid UTF-8 text frame")
                        })?;
                        return Ok(WsFrame::Text(text));
                    }
                    fragmented_opcode = Some(opcode);
                    fragmented_payload = payload;
                }
                0x0 => {
                    let Some(first_op) = fragmented_opcode else {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "Unexpected continuation frame",
                        ));
                    };
                    if fragmented_payload.len() + payload.len() > MAX_FRAME_LEN {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "Fragmented WebSocket message too large",
                        ));
                    }
                    fragmented_payload.extend_from_slice(&payload);
                    if fin {
                        let data = std::mem::take(&mut fragmented_payload);
                        if first_op == 0x2 {
                            return Ok(WsFrame::Binary(data));
                        }
                        let text = String::from_utf8(data).map_err(|_| {
                            io::Error::new(io::ErrorKind::InvalidData, "Invalid UTF-8 text frame")
                        })?;
                        return Ok(WsFrame::Text(text));
                    }
                }
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Unsupported WebSocket opcode",
                    ));
                }
            }
        }
    }
}

pub struct WsWriter {
    writer: Mutex<TcpStream>,
}

impl WsWriter {
    pub fn send_text(&self, text: &str) -> io::Result<()> {
        self.send_frame(0x1, text.as_bytes())
    }

    pub fn send_pong(&self, payload: &[u8]) -> io::Result<()> {
        self.send_frame(0xA, payload)
    }

    pub fn send_close(&self) -> io::Result<()> {
        self.send_frame(0x8, &[])
    }

    fn send_frame(&self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        let mut header = Vec::with_capacity(10);
        header.push(0x80 | (opcode & 0x0F));
        let len = payload.len();
        if len < 126 {
            header.push(len as u8);
        } else if len <= u16::MAX as usize {
            header.push(126);
            header.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            header.push(127);
            header.extend_from_slice(&(len as u64).to_be_bytes());
        }

        let mut guard = self.writer.lock().unwrap();
        guard.write_all(&header)?;
        if !payload.is_empty() {
            guard.write_all(payload)?;
        }
        guard.flush()
    }
}

/// Minimal RFC 3174 SHA-1 used exclusively for RFC6455 Sec-WebSocket-Accept handshake.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64) * 8;
    let mut msg = Vec::with_capacity((data.len() + 9 + 63) & !63);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in msg.chunks_exact(64) {
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0F) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6455_example_accept_key() {
        // Official RFC 6455 Section 4.2.2 test vector.
        assert_eq!(
            derive_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }
}
