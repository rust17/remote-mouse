//! Zero-polling HTTP/1.1 + RFC6455 WebSocket server built directly on `std::net::TcpListener`
//! and synchronous `tungstenite`. Idle memory is minimal and idle CPU wakeups are 0/sec.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::media::MediaService;
use crate::metrics::metrics;
use crate::protocol::{
    decode_media_command, MediaPacket, MediaProtocolErrorJson, OP_MEDIA, OP_MEDIA_QUERY,
};
use crate::ws::{derive_accept_key, split_websocket, WsFrame, WsWriter};
use crate::{log_error, log_info, log_warn};

#[allow(dead_code)]
pub mod embedded {
    include!(concat!(env!("OUT_DIR"), "/embedded_web.rs"));
}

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
    pub fn start(
        port: u16,
        static_dir: Option<PathBuf>,
        media: Arc<MediaService>,
        on_rate_toggle: RateToggleCallback,
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind(("0.0.0.0", port))?;
        let actual_port = listener.local_addr()?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let ctx = Arc::new(ServerContext {
            media: Arc::clone(&media),
            static_dir,
            on_rate_toggle,
            next_owner: AtomicU64::new(1),
            stop: Arc::clone(&stop),
        });

        let stop_flag = Arc::clone(&stop);
        let accept_thread = thread::Builder::new()
            .name("http-accept".into())
            .spawn(move || {
                for incoming in listener.incoming() {
                    if stop_flag.load(Ordering::SeqCst) {
                        break;
                    }
                    match incoming {
                        Ok(stream) => {
                            let _ = stream.set_nodelay(true);
                            let peer = stream.peer_addr().ok();
                            let ctx = Arc::clone(&ctx);
                            let _ = thread::Builder::new()
                                .name("http-conn".into())
                                .spawn(move || handle_connection(stream, peer, ctx));
                        }
                        Err(err) => {
                            if stop_flag.load(Ordering::SeqCst) {
                                break;
                            }
                            log_warn!("Accept failed: {err}");
                        }
                    }
                }
            })?;

        log_info!("HTTP/WebSocket server listening on 0.0.0.0:{actual_port}");
        Ok(Self {
            port: actual_port,
            stop,
            media,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Self-connect wakes the blocking `accept()` immediately without polling.
        let _ = TcpStream::connect_timeout(
            &SocketAddr::from(([127, 0, 0, 1], self.port)),
            Duration::from_millis(200),
        );
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        self.media.close();
    }
}

impl Drop for WebServer {
    fn drop(&mut self) {
        if self.accept_thread.is_some() {
            self.stop();
        }
    }
}

struct HttpRequest {
    method: String,
    target: String,
    headers: HashMap<String, String>,
}

fn read_http_request<R: BufRead>(reader: &mut R) -> std::io::Result<Option<HttpRequest>> {
    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line)?;
    if n == 0 {
        return Ok(None);
    }
    let trimmed = request_line.trim_end_matches(['\r', '\n']);
    let mut parts = trimmed.split_whitespace();
    let Some(method) = parts.next() else {
        return Ok(None);
    };
    let Some(target) = parts.next() else {
        return Ok(None);
    };
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            break;
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((name, val)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), val.trim().to_string());
        }
    }
    Ok(Some(HttpRequest {
        method: method.to_string(),
        target: target.to_string(),
        headers,
    }))
}

fn handle_connection(stream: TcpStream, peer: Option<SocketAddr>, ctx: Arc<ServerContext>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let mut reader = BufReader::new(stream);

    loop {
        if ctx.stop.load(Ordering::Relaxed) {
            return;
        }
        let req = match read_http_request(&mut reader) {
            Ok(Some(req)) => req,
            Ok(None) | Err(_) => return,
        };

        let (path, query) = req
            .target
            .split_once('?')
            .map(|(p, q)| (p, Some(q)))
            .unwrap_or((req.target.as_str(), None));

        // Discard optional request body for HTTP endpoints.
        if let Some(len) = req
            .headers
            .get("content-length")
            .and_then(|v| v.parse::<usize>().ok())
        {
            if len > 0 && len <= 65536 {
                let mut discard = vec![0u8; len];
                if reader.read_exact(&mut discard).is_err() {
                    return;
                }
            }
        }

        if path == "/ws"
            && req
                .headers
                .get("upgrade")
                .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
        {
            if let Some(key) = req.headers.get("sec-websocket-key") {
                let accept = derive_accept_key(key);
                let mut stream = reader.into_inner();
                let response = format!(
                    "HTTP/1.1 101 Switching Protocols\r\n\
                     Upgrade: websocket\r\n\
                     Connection: Upgrade\r\n\
                     Sec-WebSocket-Accept: {accept}\r\n\r\n"
                );
                if stream.write_all(response.as_bytes()).is_ok() && stream.flush().is_ok() {
                    let _ = stream.set_read_timeout(None);
                    // Enable OS-level TCP keepalive so dead sockets from locked phones are reaped
                    // in the kernel with zero userspace wakeups.
                    let sock_ref = socket2::SockRef::from(&stream);
                    let ka = socket2::TcpKeepalive::new()
                        .with_time(Duration::from_secs(20))
                        .with_interval(Duration::from_secs(5));
                    let _ = sock_ref.set_tcp_keepalive(&ka);
                    handle_websocket(stream, peer, ctx);
                }
            }
            return;
        }

        let keep_alive = !req
            .headers
            .get("connection")
            .is_some_and(|v| v.eq_ignore_ascii_case("close"));

        if path == "/api/settings/tray/rate" && req.method.eq_ignore_ascii_case("POST") {
            let enabled = parse_bool_query(query, "enabled");
            match enabled {
                Some(val) => {
                    (ctx.on_rate_toggle)(val);
                    let body = br#"{"status":"ok"}"#;
                    if write_http_response(
                        reader.get_mut(),
                        "200 OK",
                        "application/json",
                        body,
                        keep_alive,
                    )
                    .is_err()
                    {
                        return;
                    }
                }
                None => {
                    let body = br#"{"detail":"Missing or invalid enabled query parameter"}"#;
                    if write_http_response(
                        reader.get_mut(),
                        "422 Unprocessable Entity",
                        "application/json",
                        body,
                        keep_alive,
                    )
                    .is_err()
                    {
                        return;
                    }
                }
            }
            if !keep_alive {
                return;
            }
            continue;
        }

        if req.method.eq_ignore_ascii_case("GET") || req.method.eq_ignore_ascii_case("HEAD") {
            let is_head = req.method.eq_ignore_ascii_case("HEAD");
            match load_static_file(ctx.static_dir.as_deref(), path) {
                Some((content_type, bytes)) => {
                    let res = if is_head {
                        write_http_head(reader.get_mut(), "200 OK", content_type, bytes.len(), keep_alive)
                    } else {
                        write_http_response(
                            reader.get_mut(),
                            "200 OK",
                            content_type,
                            &bytes,
                            keep_alive,
                        )
                    };
                    if res.is_err() {
                        return;
                    }
                }
                None => {
                    if write_http_response(
                        reader.get_mut(),
                        "404 Not Found",
                        "text/plain; charset=utf-8",
                        b"Not Found",
                        keep_alive,
                    )
                    .is_err()
                    {
                        return;
                    }
                }
            }
            if !keep_alive {
                return;
            }
            continue;
        }

        let _ = write_http_response(
            reader.get_mut(),
            "405 Method Not Allowed",
            "text/plain; charset=utf-8",
            b"Method Not Allowed",
            false,
        );
        return;
    }
}

fn handle_websocket(stream: TcpStream, peer: Option<SocketAddr>, ctx: Arc<ServerContext>) {
    log_info!("WebSocket client connected: {:?}", peer);
    let owner = ctx.next_owner.fetch_add(1, Ordering::Relaxed);
    let Ok((mut reader, writer)) = split_websocket(stream) else {
        return;
    };
    let writer = Arc::new(writer);
    let mut query_id: u64 = 0;

    let (media_tx, media_rx) = std::sync::mpsc::channel::<(MediaPacket, u64)>();
    let ws_writer = Arc::clone(&writer);
    let media_svc = Arc::clone(&ctx.media);
    let media_reply_thread = thread::Builder::new()
        .name("ws-media".into())
        .spawn(move || {
            while let Ok((packet, qid)) = media_rx.recv() {
                match packet {
                    MediaPacket::Command { action, request_id } => {
                        let (result, snapshot) = media_svc.execute_media(action, request_id);
                        if send_json(&ws_writer, &result).is_err() {
                            break;
                        }
                        if send_json(&ws_writer, &snapshot).is_err() {
                            break;
                        }
                    }
                    MediaPacket::Query => {
                        let snapshot = media_svc.snapshot(None, qid == 1, None, Some(qid));
                        if send_json(&ws_writer, &snapshot).is_err() {
                            break;
                        }
                    }
                }
            }
        })
        .ok();

    loop {
        if ctx.stop.load(Ordering::Relaxed) {
            let _ = writer.send_close();
            break;
        }
        match reader.read_message() {
            Ok(WsFrame::Binary(data)) => {
                metrics().add(data.len());
                if matches!(data.first().copied(), Some(OP_MEDIA | OP_MEDIA_QUERY)) {
                    match decode_media_command(&data) {
                        Ok(packet) => {
                            if matches!(packet, MediaPacket::Query) {
                                query_id += 1;
                            }
                            let _ = media_tx.send((packet, query_id));
                        }
                        Err(_) => {
                            let _ = send_json(&writer, &MediaProtocolErrorJson::invalid_packet());
                        }
                    }
                } else {
                    ctx.media.execute_input(owner, data);
                }
            }
            Ok(WsFrame::Ping(payload)) => {
                let _ = writer.send_pong(&payload);
            }
            Ok(WsFrame::Close) => {
                let _ = writer.send_close();
                break;
            }
            Ok(_) => {}
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::BrokenPipe
                ) =>
            {
                break;
            }
            Err(err) => {
                log_error!("WebSocket error: {err}");
                break;
            }
        }
    }

    drop(media_tx);
    if let Some(handle) = media_reply_thread {
        let _ = handle.join();
    }
    ctx.media.release(owner);
    log_info!("WebSocket client disconnected: {:?}", peer);
}

fn send_json<T: serde::Serialize>(writer: &WsWriter, payload: &T) -> std::io::Result<()> {
    let text = serde_json::to_string(payload).unwrap_or_default();
    writer.send_text(&text)
}

fn parse_bool_query(query: Option<&str>, key: &str) -> Option<bool> {
    let query = query?;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=')?;
        if k == key {
            return match v.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" | "on" => Some(true),
                "false" | "0" | "no" | "off" => Some(false),
                _ => None,
            };
        }
    }
    None
}

fn write_http_response<W: Write>(
    writer: &mut W,
    status: &str,
    content_type: &str,
    body: &[u8],
    keep_alive: bool,
) -> std::io::Result<()> {
    let conn = if keep_alive { "keep-alive" } else { "close" };
    write!(
        writer,
        "HTTP/1.1 {status}\r\n\
         Server: RemoteMouse-Rust\r\n\
         Cache-Control: no-cache\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Connection: {conn}\r\n\r\n",
        body.len()
    )?;
    writer.write_all(body)?;
    writer.flush()
}

fn write_http_head<W: Write>(
    writer: &mut W,
    status: &str,
    content_type: &str,
    content_length: usize,
    keep_alive: bool,
) -> std::io::Result<()> {
    let conn = if keep_alive { "keep-alive" } else { "close" };
    write!(
        writer,
        "HTTP/1.1 {status}\r\n\
         Server: RemoteMouse-Rust\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {content_length}\r\n\
         Connection: {conn}\r\n\r\n"
    )?;
    writer.flush()
}

fn sanitize_rel_path(url_path: &str) -> Option<String> {
    let trimmed = url_path.trim_start_matches('/');
    let rel = if trimmed.is_empty() {
        "index.html"
    } else {
        trimmed
    };
    let mut parts = Vec::new();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(seg) => parts.push(seg.to_str()?),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if parts.is_empty() {
        Some("index.html".to_string())
    } else {
        Some(parts.join("/"))
    }
}

fn media_type_for(path: &str) -> &'static str {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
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
        let candidate = dir.join(&rel);
        let target = if candidate.is_dir() {
            candidate.join("index.html")
        } else {
            candidate
        };
        if target.is_file() {
            if let Ok(bytes) = fs::read(&target) {
                return Some((media_type_for(&target.to_string_lossy()), bytes));
            }
        }
    }
    let embedded_lookup = |key: &str| {
        embedded::EMBEDDED_WEB_FILES
            .binary_search_by_key(&key, |(k, _)| *k)
            .ok()
            .map(|idx| embedded::EMBEDDED_WEB_FILES[idx].1)
    };
    if let Some(bytes) = embedded_lookup(&rel) {
        return Some((media_type_for(&rel), bytes.to_vec()));
    }
    let index_rel = format!("{rel}/index.html");
    if let Some(bytes) = embedded_lookup(&index_rel) {
        return Some((media_type_for("index.html"), bytes.to_vec()));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::audio::{AudioBackend, AudioError, AudioState};
    use crate::platform::input::InputBackend;
    use crate::protocol::{
        InputPacket, MediaAction, OP_CLICK, OP_DRAG, OP_MEDIA, OP_MEDIA_QUERY, OP_MOVE,
    };
    use std::sync::Mutex;

    struct FakeInput {
        events: Arc<Mutex<Vec<String>>>,
    }

    impl InputBackend for FakeInput {
        fn probe_unavailable(&self) -> Option<&'static str> {
            None
        }
        fn execute(&mut self, packet: InputPacket) -> bool {
            self.events.lock().unwrap().push(format!("{packet:?}"));
            true
        }
        fn double_click(&mut self) -> bool {
            self.events.lock().unwrap().push("double_click".into());
            true
        }
        fn media_key(&mut self, key: &str) -> bool {
            self.events.lock().unwrap().push(format!("media_key:{key}"));
            true
        }
    }

    struct FakeAudio {
        volume: f64,
        muted: bool,
    }

    impl AudioBackend for FakeAudio {
        fn read(&mut self) -> Result<AudioState, AudioError> {
            AudioState::new(self.volume, self.muted)
        }
        fn set_volume(&mut self, volume: f64) -> Result<(), AudioError> {
            self.volume = volume;
            Ok(())
        }
        fn set_muted(&mut self, muted: bool) -> Result<(), AudioError> {
            self.muted = muted;
            Ok(())
        }
    }

    fn http_request(port: u16, raw: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(raw.as_bytes()).unwrap();
        s.flush().unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        resp
    }

    #[test]
    fn http_static_and_rate_toggle_endpoints() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let media = Arc::new(MediaService::new(
            Box::new(FakeInput {
                events: Arc::clone(&events),
            }),
            Box::new(FakeAudio {
                volume: 40.0,
                muted: false,
            }),
        ));
        let toggled = Arc::new(Mutex::new(Vec::new()));
        let toggled_cb = Arc::clone(&toggled);
        let mut server = WebServer::start(
            0,
            None,
            media,
            Arc::new(move |val| toggled_cb.lock().unwrap().push(val)),
        )
        .unwrap();
        let port = server.port();

        let index = http_request(
            port,
            "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(index.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(index.contains("Content-Type: text/html; charset=utf-8"));

        let manifest = http_request(
            port,
            "GET /manifest.webmanifest HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(manifest.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(manifest.contains("Content-Type: application/manifest+json"));

        let traversal = http_request(
            port,
            "GET /../Cargo.toml HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(traversal.starts_with("HTTP/1.1 404 Not Found\r\n"));

        let rate_ok = http_request(
            port,
            "POST /api/settings/tray/rate?enabled=true HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(rate_ok.starts_with("HTTP/1.1 200 OK\r\n"));
        assert_eq!(*toggled.lock().unwrap(), vec![true]);

        server.stop();
    }

    #[test]
    fn websocket_end_to_end_input_drag_and_media() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let media = Arc::new(MediaService::new(
            Box::new(FakeInput {
                events: Arc::clone(&events),
            }),
            Box::new(FakeAudio {
                volume: 50.0,
                muted: true,
            }),
        ));
        let mut server = WebServer::start(0, None, media, Arc::new(|_| {})).unwrap();
        let url = format!("ws://127.0.0.1:{}/ws", server.port());

        let (mut ws1, _) = tungstenite::connect(&url).unwrap();
        let (mut ws2, _) = tungstenite::connect(&url).unwrap();

        // 1. Media query returns snapshot with queryId=1
        ws1.send(tungstenite::Message::Binary(vec![OP_MEDIA_QUERY].into()))
            .unwrap();
        let snap_txt = ws1.read().unwrap().into_text().unwrap();
        let snap: serde_json::Value = serde_json::from_str(&snap_txt).unwrap();
        assert_eq!(snap["type"], "media_snapshot");
        assert_eq!(snap["queryId"], 1);
        assert_eq!(snap["state"]["volume"], 50.0);
        assert_eq!(snap["state"]["muted"], true);

        // 2. Volume up (+5 and unmutes) returns verified media_result + snapshot
        let vol_up = vec![OP_MEDIA, MediaAction::VolumeUp as u8, 0, 0, 0, 7];
        ws1.send(tungstenite::Message::Binary(vol_up.into()))
            .unwrap();
        let res_txt = ws1.read().unwrap().into_text().unwrap();
        let res: serde_json::Value = serde_json::from_str(&res_txt).unwrap();
        assert_eq!(res["type"], "media_result");
        assert_eq!(res["requestId"], 7);
        assert_eq!(res["status"], "verified");

        let snap2_txt = ws1.read().unwrap().into_text().unwrap();
        let snap2: serde_json::Value = serde_json::from_str(&snap2_txt).unwrap();
        assert_eq!(snap2["type"], "media_snapshot");
        assert_eq!(snap2["requestId"], 7);
        assert_eq!(snap2["state"]["volume"], 55.0);
        assert_eq!(snap2["state"]["muted"], false);

        // 3. Invalid media packet returns media_protocol_error
        ws1.send(tungstenite::Message::Binary(vec![OP_MEDIA, 99, 0].into()))
            .unwrap();
        let err_txt = ws1.read().unwrap().into_text().unwrap();
        let err: serde_json::Value = serde_json::from_str(&err_txt).unwrap();
        assert_eq!(err["type"], "media_protocol_error");
        assert_eq!(err["errorCode"], "invalid_packet");

        // 4. Drag ownership blocks second client clicks/moves & fullscreen, and releases on disconnect
        ws1.send(tungstenite::Message::Binary(vec![OP_DRAG, 1].into()))
            .unwrap();
        ws2.send(tungstenite::Message::Binary(vec![OP_CLICK, 1, 0].into()))
            .unwrap();
        ws2.send(tungstenite::Message::Binary(
            vec![OP_MOVE, 0, 5, 0, 5].into(),
        ))
        .unwrap();

        // Request fullscreen while dragging -> drag_busy
        let fs_cmd = vec![OP_MEDIA, MediaAction::Fullscreen as u8, 0, 0, 0, 9];
        ws1.send(tungstenite::Message::Binary(fs_cmd.into()))
            .unwrap();
        let fs_res: serde_json::Value =
            serde_json::from_str(&ws1.read().unwrap().into_text().unwrap()).unwrap();
        assert_eq!(fs_res["status"], "error");
        assert_eq!(fs_res["errorCode"], "drag_busy");
        let _ = ws1.read().unwrap(); // trailing snapshot

        // Disconnect ws1 -> drag must be released automatically
        ws1.close(None).unwrap();
        drop(ws1);
        thread::sleep(Duration::from_millis(80));

        // Now ws2 click succeeds
        ws2.send(tungstenite::Message::Binary(vec![OP_CLICK, 1, 0].into()))
            .unwrap();
        ws2.close(None).unwrap();
        drop(ws2);
        thread::sleep(Duration::from_millis(50));

        let recorded = events.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                "Drag { pressed: true }",
                "Drag { pressed: false }",
                "Click { button: 1, modifiers: 0 }",
            ]
        );

        server.stop();
    }
}
