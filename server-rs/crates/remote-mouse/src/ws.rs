//! Minimal, full-duplex, zero-polling RFC6455 WebSocket server framing.

use std::io::{self, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::Mutex;

const WS_GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_FRAME_LEN: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsFrame { Binary(Vec<u8>), Text(String), Ping(Vec<u8>), Pong(Vec<u8>), Close }

pub fn derive_accept_key(client_key: &str) -> String {
    let mut input = Vec::with_capacity(client_key.len() + WS_GUID.len());
    input.extend_from_slice(client_key.trim().as_bytes());
    input.extend_from_slice(WS_GUID);
    base64_encode(&sha1(&input))
}

pub fn split_websocket(stream: TcpStream) -> io::Result<(WsReader, WsWriter)> {
    let write_stream = stream.try_clone()?;
    Ok((WsReader(BufReader::new(stream)), WsWriter(Mutex::new(write_stream))))
}

fn bad_data(msg: &str) -> io::Error { io::Error::new(io::ErrorKind::InvalidData, msg) }

pub struct WsReader(BufReader<TcpStream>);

impl WsReader {
    pub fn read_message(&mut self) -> io::Result<WsFrame> {
        let (mut frag_op, mut frag_buf) = (None, Vec::new());
        loop {
            let mut head = [0u8; 2];
            self.0.read_exact(&mut head)?;
            let (fin, opcode, masked, len7) = ((head[0] & 0x80) != 0, head[0] & 0x0F, (head[1] & 0x80) != 0, head[1] & 0x7F);
            let len: usize = match len7 {
                0..=125 => len7 as usize,
                126 => { let mut b = [0u8; 2]; self.0.read_exact(&mut b)?; u16::from_be_bytes(b) as usize }
                127 => {
                    let mut b = [0u8; 8];
                    self.0.read_exact(&mut b)?;
                    let v = u64::from_be_bytes(b);
                    if v > MAX_FRAME_LEN as u64 { return Err(bad_data("WebSocket frame too large")); }
                    v as usize
                }
                _ => unreachable!(),
            };
            if len > MAX_FRAME_LEN { return Err(bad_data("WebSocket frame too large")); }
            let mask = if masked { let mut k = [0u8; 4]; self.0.read_exact(&mut k)?; Some(k) } else { None };
            let mut payload = vec![0u8; len];
            if len > 0 {
                self.0.read_exact(&mut payload)?;
                if let Some(k) = mask { for (i, b) in payload.iter_mut().enumerate() { *b ^= k[i & 3]; } }
            }
            let finish = |op: u8, data: Vec<u8>| -> io::Result<WsFrame> {
                if op == 0x2 { Ok(WsFrame::Binary(data)) }
                else { String::from_utf8(data).map(WsFrame::Text).map_err(|_| bad_data("Invalid UTF-8 text frame")) }
            };
            match opcode {
                0x8 => return Ok(WsFrame::Close),
                0x9 => return Ok(WsFrame::Ping(payload)),
                0xA => return Ok(WsFrame::Pong(payload)),
                0x1 | 0x2 if fin => return finish(opcode, payload),
                0x1 | 0x2 => { frag_op = Some(opcode); frag_buf = payload; }
                0x0 => {
                    let op = frag_op.ok_or_else(|| bad_data("Unexpected continuation frame"))?;
                    if frag_buf.len() + payload.len() > MAX_FRAME_LEN { return Err(bad_data("Fragmented WebSocket message too large")); }
                    frag_buf.extend_from_slice(&payload);
                    if fin { return finish(op, std::mem::take(&mut frag_buf)); }
                }
                _ => return Err(bad_data("Unsupported WebSocket opcode")),
            }
        }
    }
}

pub struct WsWriter(Mutex<TcpStream>);

impl WsWriter {
    pub fn send_text(&self, text: &str) -> io::Result<()> { self.send_frame(0x1, text.as_bytes()) }
    pub fn send_pong(&self, payload: &[u8]) -> io::Result<()> { self.send_frame(0xA, payload) }
    pub fn send_close(&self) -> io::Result<()> { self.send_frame(0x8, &[]) }

    fn send_frame(&self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        let mut hdr = Vec::with_capacity(10);
        hdr.push(0x80 | (opcode & 0x0F));
        match payload.len() {
            n if n < 126 => hdr.push(n as u8),
            n if n <= u16::MAX as usize => { hdr.push(126); hdr.extend_from_slice(&(n as u16).to_be_bytes()); }
            n => { hdr.push(127); hdr.extend_from_slice(&(n as u64).to_be_bytes()); }
        }
        let mut g = self.0.lock().unwrap();
        g.write_all(&hdr)?;
        if !payload.is_empty() { g.write_all(payload)?; }
        g.flush()
    }
}

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h = [0x6745_2301u32, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 { msg.push(0); }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    let mut w = [0u32; 80];
    for chunk in msg.chunks_exact(64) {
        for (i, b) in chunk.chunks_exact(4).enumerate() { w[i] = u32::from_be_bytes([b[0], b[1], b[2], b[3]]); }
        for i in 16..80 { w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1); }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(wi);
            (e, d, c, b, a) = (d, c, b.rotate_left(30), a, t);
        }
        for (hi, v) in h.iter_mut().zip([a, b, c, d, e]) { *hi = hi.wrapping_add(v); }
    }
    let mut out = [0u8; 20];
    for (i, v) in h.iter().enumerate() { out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes()); }
    out
}

fn base64_encode(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for c in input.chunks(3) {
        let (b0, b1, b2) = (c[0], c.get(1).copied().unwrap_or(0), c.get(2).copied().unwrap_or(0));
        out.push(T[(b0 >> 2) as usize] as char);
        out.push(T[(((b0 & 3) << 4) | (b1 >> 4)) as usize] as char);
        out.push(if c.len() > 1 { T[(((b1 & 15) << 2) | (b2 >> 6)) as usize] as char } else { '=' });
        out.push(if c.len() > 2 { T[(b2 & 63) as usize] as char } else { '=' });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rfc6455_example_accept_key() {
        assert_eq!(derive_accept_key("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }
}
