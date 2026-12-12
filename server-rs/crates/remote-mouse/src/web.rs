//! Zero-polling HTTP/1.1 + RFC6455 WebSocket server on `std::net::TcpListener`.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::config::metrics;
use crate::media::MediaService;
use crate::protocol::{decode_media_command, MediaPacket, MediaProtocolErrorJson, OP_MEDIA, OP_MEDIA_QUERY};
use crate::ws::{derive_accept_key, split_websocket, WsFrame, WsWriter};
use crate::{log_error, log_info, log_warn};

#[allow(dead_code)]
pub mod embedded { include!(concat!(env!("OUT_DIR"), "/embedded_web.rs")); }

pub type RateToggleCallback = Arc<dyn Fn(bool) + Send + Sync>;

pub struct WebServer {
    port: u16,
    stop: Arc<AtomicBool>,
    media: Arc<MediaService>,
    accept_thread: Option<JoinHandle<()>>,
}

struct ServerContext {
    media: Arc<MediaService>,
    static_dir: Option<PathBuf>,
    on_rate_toggle: RateToggleCallback,
    next_owner: AtomicU64,
    stop: Arc<AtomicBool>,
}

impl WebServer {
    pub fn start(port: u16, static_dir: Option<PathBuf>, media: Arc<MediaService>, on_rate_toggle: RateToggleCallback) -> std::io::Result<Self> {
        let listener = TcpListener::bind(("0.0.0.0", port))?;
        let actual_port = listener.local_addr()?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let ctx = Arc::new(ServerContext { media: Arc::clone(&media), static_dir, on_rate_toggle, next_owner: AtomicU64::new(1), stop: Arc::clone(&stop) });
        let stop_flag = Arc::clone(&stop);
        let accept_thread = thread::Builder::new().name("http-accept".into()).spawn(move || {
            for incoming in listener.incoming() {
                if stop_flag.load(Ordering::SeqCst) { break; }
                match incoming {
                    Ok(stream) => {
                        let _ = stream.set_nodelay(true);
                        let (peer, ctx) = (stream.peer_addr().ok(), Arc::clone(&ctx));
                        let _ = thread::Builder::new().name("http-conn".into()).spawn(move || handle_connection(stream, peer, ctx));
                    }
                    Err(err) if stop_flag.load(Ordering::SeqCst) => { let _ = err; break; }
                    Err(err) => log_warn!("Accept failed: {err}"),
                }
            }
        })?;
        log_info!("HTTP/WebSocket server listening on 0.0.0.0:{actual_port}");
        Ok(Self { port: actual_port, stop, media, accept_thread: Some(accept_thread) })
    }

    pub fn port(&self) -> u16 { self.port }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], self.port)), Duration::from_millis(200));
        if let Some(h) = self.accept_thread.take() { let _ = h.join(); }
        self.media.close();
    }
}

impl Drop for WebServer {
    fn drop(&mut self) { if self.accept_thread.is_some() { self.stop(); } }
}

fn read_http_request<R: BufRead>(reader: &mut R) -> std::io::Result<Option<(String, String, HashMap<String, String>)>> {
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 { return Ok(None); }
    let mut parts = line.trim_end_matches(['\r', '\n']).split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else { return Ok(None); };
    let mut headers = HashMap::new();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h)? == 0 { break; }
        let h = h.trim_end_matches(['\r', '\n']);
        if h.is_empty() { break; }
        if let Some((k, v)) = h.split_once(':') { headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string()); }
    }
    Ok(Some((method.to_string(), target.to_string(), headers)))
}

fn write_http<W: Write>(w: &mut W, status: &str, ct: &str, len: usize, body: Option<&[u8]>, keep_alive: bool) -> std::io::Result<()> {
    let conn = if keep_alive { "keep-alive" } else { "close" };
    write!(w, "HTTP/1.1 {status}\r\nServer: RemoteMouse-Rust\r\nCache-Control: no-cache\r\nContent-Type: {ct}\r\nContent-Length: {len}\r\nConnection: {conn}\r\n\r\n")?;
    if let Some(b) = body { w.write_all(b)?; }
    w.flush()
}

fn handle_connection(stream: TcpStream, peer: Option<SocketAddr>, ctx: Arc<ServerContext>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let mut reader = BufReader::new(stream);
    while !ctx.stop.load(Ordering::Relaxed) {
        let Ok(Some((method, target, headers))) = read_http_request(&mut reader) else { return };
        let (path, query) = target.split_once('?').map(|(p, q)| (p, Some(q))).unwrap_or((target.as_str(), None));
        if let Some(len) = headers.get("content-length").and_then(|v| v.parse::<usize>().ok()) {
            if len > 0 && len <= 65536 && reader.read_exact(&mut vec![0u8; len]).is_err() { return; }
        }
        if path == "/ws" && headers.get("upgrade").is_some_and(|v| v.eq_ignore_ascii_case("websocket")) {
            if let Some(key) = headers.get("sec-websocket-key") {
                let mut stream = reader.into_inner();
                let resp = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n", derive_accept_key(key));
                if stream.write_all(resp.as_bytes()).is_ok() && stream.flush().is_ok() {
                    let _ = stream.set_read_timeout(None);
                    let ka = socket2::TcpKeepalive::new().with_time(Duration::from_secs(20)).with_interval(Duration::from_secs(5));
                    let _ = socket2::SockRef::from(&stream).set_tcp_keepalive(&ka);
                    handle_websocket(stream, peer, ctx);
                }
            }
            return;
        }
        let keep_alive = !headers.get("connection").is_some_and(|v| v.eq_ignore_ascii_case("close"));
        let res = if path == "/api/settings/tray/rate" && method.eq_ignore_ascii_case("POST") {
            match parse_bool_query(query, "enabled") {
                Some(val) => {
                    (ctx.on_rate_toggle)(val);
                    write_http(reader.get_mut(), "200 OK", "application/json", 15, Some(br#"{"status":"ok"}"#), keep_alive)
                }
                None => {
                    let b = br#"{"detail":"Missing or invalid enabled query parameter"}"#;
                    write_http(reader.get_mut(), "422 Unprocessable Entity", "application/json", b.len(), Some(b), keep_alive)
                }
            }
        } else if method.eq_ignore_ascii_case("GET") || method.eq_ignore_ascii_case("HEAD") {
            let head = method.eq_ignore_ascii_case("HEAD");
            match load_static_file(ctx.static_dir.as_deref(), path) {
                Some((ct, bytes)) => write_http(reader.get_mut(), "200 OK", ct, bytes.len(), (!head).then_some(bytes.as_slice()), keep_alive),
                None => write_http(reader.get_mut(), "404 Not Found", "text/plain; charset=utf-8", 9, Some(b"Not Found"), keep_alive),
            }
        } else {
            let _ = write_http(reader.get_mut(), "405 Method Not Allowed", "text/plain; charset=utf-8", 18, Some(b"Method Not Allowed"), false);
            return;
        };
        if res.is_err() || !keep_alive { return; }
    }
}

fn send_json<T: serde::Serialize>(w: &WsWriter, payload: &T) -> std::io::Result<()> {
    w.send_text(&serde_json::to_string(payload).unwrap_or_default())
}

fn handle_websocket(stream: TcpStream, peer: Option<SocketAddr>, ctx: Arc<ServerContext>) {
    log_info!("WebSocket client connected: {:?}", peer);
    let owner = ctx.next_owner.fetch_add(1, Ordering::Relaxed);
    let Ok((mut reader, writer)) = split_websocket(stream) else { return };
    let writer = Arc::new(writer);
    let (media_tx, media_rx) = std::sync::mpsc::channel::<(MediaPacket, u64)>();
    let (ws_w, media_svc) = (Arc::clone(&writer), Arc::clone(&ctx.media));
    let reply_thread = thread::Builder::new().name("ws-media".into()).spawn(move || {
        while let Ok((pkt, qid)) = media_rx.recv() {
            let ok = match pkt {
                MediaPacket::Command { action, request_id } => {
                    let (res, snap) = media_svc.execute_media(action, request_id);
                    send_json(&ws_w, &res).is_ok() && send_json(&ws_w, &snap).is_ok()
                }
                MediaPacket::Query => send_json(&ws_w, &media_svc.snapshot(None, qid == 1, None, Some(qid))).is_ok(),
            };
            if !ok { break; }
        }
    }).ok();

    let mut query_id = 0u64;
    loop {
        if ctx.stop.load(Ordering::Relaxed) { let _ = writer.send_close(); break; }
        match reader.read_message() {
            Ok(WsFrame::Binary(data)) => {
                metrics().add(data.len());
                if matches!(data.first().copied(), Some(OP_MEDIA | OP_MEDIA_QUERY)) {
                    match decode_media_command(&data) {
                        Ok(pkt) => {
                            if matches!(pkt, MediaPacket::Query) { query_id += 1; }
                            let _ = media_tx.send((pkt, query_id));
                        }
                        Err(_) => { let _ = send_json(&writer, &MediaProtocolErrorJson::invalid_packet()); }
                    }
                } else {
                    ctx.media.execute_input(owner, data);
                }
            }
            Ok(WsFrame::Ping(p)) => { let _ = writer.send_pong(&p); }
            Ok(WsFrame::Close) => { let _ = writer.send_close(); break; }
            Ok(_) => {}
            Err(e) if matches!(e.kind(), std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe) => break,
            Err(e) => { log_error!("WebSocket error: {e}"); break; }
        }
    }
    drop(media_tx);
    if let Some(h) = reply_thread { let _ = h.join(); }
    ctx.media.release(owner);
    log_info!("WebSocket client disconnected: {:?}", peer);
}

fn parse_bool_query(query: Option<&str>, key: &str) -> Option<bool> {
    query?.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then(|| match v.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Some(true),
            "false" | "0" | "no" | "off" => Some(false),
            _ => None,
        })?
    })
}

fn sanitize_rel_path(url_path: &str) -> Option<String> {
    let trimmed = url_path.trim_start_matches('/');
    let mut parts = Vec::new();
    for comp in Path::new(if trimmed.is_empty() { "index.html" } else { trimmed }).components() {
        match comp {
            Component::Normal(seg) => parts.push(seg.to_str()?),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(if parts.is_empty() { "index.html".into() } else { parts.join("/") })
}

fn media_type_for(path: &str) -> &'static str {
    match Path::new(path).extension().and_then(|e| e.to_str()).map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("webmanifest") => "application/manifest+json",
        Some("json") => "application/json",
        Some("png") => "image/png",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        Some("wasm") => "application/wasm",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn load_static_file(static_dir: Option<&Path>, url_path: &str) -> Option<(&'static str, Vec<u8>)> {
    let rel = sanitize_rel_path(url_path)?;
    if let Some(dir) = static_dir {
        let cand = dir.join(&rel);
        let target = if cand.is_dir() { cand.join("index.html") } else { cand };
        if target.is_file() {
            if let Ok(bytes) = fs::read(&target) { return Some((media_type_for(&target.to_string_lossy()), bytes)); }
        }
    }
    let lookup = |k: &str| embedded::EMBEDDED_WEB_FILES.binary_search_by_key(&k, |(p, _)| *p).ok().map(|i| embedded::EMBEDDED_WEB_FILES[i].1);
    if let Some(b) = lookup(&rel) { return Some((media_type_for(&rel), b.to_vec())); }
    lookup(&format!("{rel}/index.html")).map(|b| (media_type_for("index.html"), b.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{audio::{AudioBackend, AudioError, AudioState}, input::InputBackend};
    use crate::protocol::{InputPacket, MediaAction, OP_CLICK, OP_DRAG, OP_MEDIA, OP_MEDIA_QUERY, OP_MOVE};
    use std::sync::Mutex;

    struct FakeInput(Arc<Mutex<Vec<String>>>);
    impl InputBackend for FakeInput {
        fn probe_unavailable(&self) -> Option<&'static str> { None }
        fn execute(&mut self, p: InputPacket) -> bool { self.0.lock().unwrap().push(format!("{p:?}")); true }
        fn double_click(&mut self) -> bool { self.0.lock().unwrap().push("double_click".into()); true }
        fn media_key(&mut self, k: &str) -> bool { self.0.lock().unwrap().push(format!("media_key:{k}")); true }
    }

    struct FakeAudio { volume: f64, muted: bool }
    impl AudioBackend for FakeAudio {
        fn read(&mut self) -> Result<AudioState, AudioError> { AudioState::new(self.volume, self.muted) }
        fn set_volume(&mut self, v: f64) -> Result<(), AudioError> { self.volume = v; Ok(()) }
        fn set_muted(&mut self, m: bool) -> Result<(), AudioError> { self.muted = m; Ok(()) }
    }

    fn http_req(port: u16, raw: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(raw.as_bytes()).unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        resp
    }

    #[test]
    fn http_static_and_rate_toggle_endpoints() {
        let media = Arc::new(MediaService::new(Box::new(FakeInput(Arc::new(Mutex::new(vec![])))), Box::new(FakeAudio { volume: 40.0, muted: false })));
        let toggled = Arc::new(Mutex::new(Vec::new()));
        let cb_t = Arc::clone(&toggled);
        let mut server = WebServer::start(0, None, media, Arc::new(move |v| cb_t.lock().unwrap().push(v))).unwrap();
        let p = server.port();

        let index = http_req(p, "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        assert!(index.starts_with("HTTP/1.1 200 OK\r\n") && index.contains("Content-Type: text/html; charset=utf-8"));
        let manifest = http_req(p, "GET /manifest.webmanifest HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        assert!(manifest.starts_with("HTTP/1.1 200 OK\r\n") && manifest.contains("Content-Type: application/manifest+json"));
        assert!(http_req(p, "GET /../Cargo.toml HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").starts_with("HTTP/1.1 404 Not Found\r\n"));
        assert!(http_req(p, "POST /api/settings/tray/rate?enabled=true HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").starts_with("HTTP/1.1 200 OK\r\n"));
        assert_eq!(*toggled.lock().unwrap(), vec![true]);
        server.stop();
    }

    #[test]
    fn websocket_end_to_end_input_drag_and_media() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let media = Arc::new(MediaService::new(Box::new(FakeInput(Arc::clone(&events))), Box::new(FakeAudio { volume: 50.0, muted: true })));
        let mut server = WebServer::start(0, None, media, Arc::new(|_| {})).unwrap();
        let url = format!("ws://127.0.0.1:{}/ws", server.port());
        let ((mut ws1, _), (mut ws2, _)) = (tungstenite::connect(&url).unwrap(), tungstenite::connect(&url).unwrap());

        ws1.send(tungstenite::Message::Binary(vec![OP_MEDIA_QUERY].into())).unwrap();
        let snap: serde_json::Value = serde_json::from_str(&ws1.read().unwrap().into_text().unwrap()).unwrap();
        assert_eq!((snap["type"].as_str(), snap["queryId"].as_u64(), snap["state"]["volume"].as_f64(), snap["state"]["muted"].as_bool()), (Some("media_snapshot"), Some(1), Some(50.0), Some(true)));

        ws1.send(tungstenite::Message::Binary(vec![OP_MEDIA, MediaAction::VolumeUp as u8, 0, 0, 0, 7].into())).unwrap();
        let res: serde_json::Value = serde_json::from_str(&ws1.read().unwrap().into_text().unwrap()).unwrap();
        assert_eq!((res["type"].as_str(), res["requestId"].as_u64(), res["status"].as_str()), (Some("media_result"), Some(7), Some("verified")));
        let snap2: serde_json::Value = serde_json::from_str(&ws1.read().unwrap().into_text().unwrap()).unwrap();
        assert_eq!((snap2["requestId"].as_u64(), snap2["state"]["volume"].as_f64(), snap2["state"]["muted"].as_bool()), (Some(7), Some(55.0), Some(false)));

        ws1.send(tungstenite::Message::Binary(vec![OP_MEDIA, 99, 0].into())).unwrap();
        let err: serde_json::Value = serde_json::from_str(&ws1.read().unwrap().into_text().unwrap()).unwrap();
        assert_eq!((err["type"].as_str(), err["errorCode"].as_str()), (Some("media_protocol_error"), Some("invalid_packet")));

        ws1.send(tungstenite::Message::Binary(vec![OP_DRAG, 1].into())).unwrap();
        ws2.send(tungstenite::Message::Binary(vec![OP_CLICK, 1, 0].into())).unwrap();
        ws2.send(tungstenite::Message::Binary(vec![OP_MOVE, 0, 5, 0, 5].into())).unwrap();
        ws1.send(tungstenite::Message::Binary(vec![OP_MEDIA, MediaAction::Fullscreen as u8, 0, 0, 0, 9].into())).unwrap();
        let fs_res: serde_json::Value = serde_json::from_str(&ws1.read().unwrap().into_text().unwrap()).unwrap();
        assert_eq!((fs_res["status"].as_str(), fs_res["errorCode"].as_str()), (Some("error"), Some("drag_busy")));
        let _ = ws1.read().unwrap();

        ws1.close(None).unwrap(); drop(ws1);
        thread::sleep(Duration::from_millis(80));
        ws2.send(tungstenite::Message::Binary(vec![OP_CLICK, 1, 0].into())).unwrap();
        ws2.close(None).unwrap(); drop(ws2);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(*events.lock().unwrap(), vec!["Drag { pressed: true }", "Drag { pressed: false }", "Click { button: 1, modifiers: 0 }"]);
        server.stop();
    }
}
