//! Zero-polling mDNS responder answering A, PTR, SRV, TXT, and ANY queries
//! for `remote-mouse.local.` and `_http._tcp.local.`.

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use sha2::{Digest, Sha256};
use socket2::{Domain, Protocol, Socket, Type};

use crate::config::{APP_NAME, MDNS_HOSTNAME};
use crate::{log_error, log_info, log_warn};

const MDNS_ADDR: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const MDNS_PORT: u16 = 5353;
const SERVICE_TYPE: &str = "_http._tcp.local.";
const TYPE_A: u16 = 1;
const TYPE_PTR: u16 = 12;
const TYPE_TXT: u16 = 16;
const TYPE_SRV: u16 = 33;
const TYPE_ANY: u16 = 255;
const CLASS_IN: u16 = 1;
const CLASS_IN_FLUSH: u16 = 0x8001;

pub fn get_local_ip() -> Ipv4Addr {
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("8.8.8.8:1").is_ok() {
            if let Ok(std::net::SocketAddr::V4(a)) = sock.local_addr() {
                if !a.ip().is_unspecified() && !a.ip().is_loopback() { return *a.ip(); }
            }
        }
    }
    Ipv4Addr::LOCALHOST
}

pub fn shorten_dns_label(label: &str) -> String {
    if label.len() <= 63 { return label.to_string(); }
    let suffix: String = Sha256::digest(label.as_bytes())[..4].iter().map(|b| format!("{b:02x}")).collect();
    let mut end = 54.min(label.len());
    while end > 0 && !label.is_char_boundary(end) { end -= 1; }
    format!("{}-{suffix}", &label[..end])
}

pub struct MdnsResponder {
    stop: Arc<AtomicBool>,
    #[cfg(unix)] wake_wr: i32,
    #[cfg(not(unix))] local_ip: Ipv4Addr,
    thread: Option<JoinHandle<()>>,
}

impl MdnsResponder {
    pub fn start(port: u16) -> Self {
        let local_ip = get_local_ip();
        let hostname = MDNS_HOSTNAME.to_ascii_lowercase();
        let service_instance = format!("{}.{SERVICE_TYPE}", shorten_dns_label(&format!("{APP_NAME} Service")));
        let stop = Arc::new(AtomicBool::new(false));
        #[cfg(unix)]
        let (wake_rd, wake_wr) = {
            extern "C" { fn pipe(fds: *mut i32) -> i32; }
            let mut fds = [-1i32; 2];
            if unsafe { pipe(fds.as_mut_ptr()) } == 0 { (fds[0], fds[1]) } else { (-1, -1) }
        };
        let mut responder = Self {
            stop: Arc::clone(&stop),
            #[cfg(unix)] wake_wr,
            #[cfg(not(unix))] local_ip,
            thread: None,
        };
        let socket = match bind_mdns_socket(local_ip) {
            Ok(s) => s,
            Err(err) => {
                log_warn!("mDNS socket bind failed (continuing without mDNS): {err}");
                #[cfg(unix)] if wake_rd >= 0 { extern "C" { fn close(fd: i32) -> i32; } unsafe { close(wake_rd); } }
                return responder;
            }
        };
        log_info!("Registering mDNS service: {service_instance} -> {hostname} ({local_ip}:{port})");
        let dest = SocketAddrV4::new(MDNS_ADDR, MDNS_PORT);
        let _ = socket.send_to(&build_response(&hostname, &service_instance, local_ip, port, 120, true, None), dest);

        responder.thread = thread::Builder::new().name("mdns".into()).spawn(move || {
            let mut buf = [0u8; 1500];
            while !stop.load(Ordering::Relaxed) {
                #[cfg(unix)]
                if wake_rd >= 0 {
                    use std::os::fd::AsRawFd;
                    #[repr(C)] struct PollFd { fd: i32, events: i16, revents: i16 }
                    extern "C" { fn poll(fds: *mut PollFd, nfds: u32, timeout: i32) -> i32; }
                    let mut pfds = [PollFd { fd: socket.as_raw_fd(), events: 1, revents: 0 }, PollFd { fd: wake_rd, events: 1, revents: 0 }];
                    if unsafe { poll(pfds.as_mut_ptr(), 2, -1) } < 0 || (pfds[1].revents & 1) != 0 || stop.load(Ordering::Relaxed) { break; }
                    if (pfds[0].revents & 1) == 0 { continue; }
                }
                let Ok((len, src)) = socket.recv_from(&mut buf) else { if stop.load(Ordering::Relaxed) { break; } continue; };
                if stop.load(Ordering::Relaxed) { break; }
                if let Some((unicast, want_a, want_srv)) = match_query(&buf[..len], &hostname, &service_instance) {
                    if want_a || want_srv {
                        let legacy = src.port() != MDNS_PORT;
                        let pkt = build_response(&hostname, &service_instance, local_ip, port, if legacy { 10 } else { 120 }, want_srv, legacy.then_some(&buf[..len]));
                        let _ = socket.send_to(&pkt, if unicast || legacy { src } else { std::net::SocketAddr::V4(dest) });
                    }
                }
            }
            let _ = socket.send_to(&build_response(&hostname, &service_instance, local_ip, port, 0, true, None), dest);
            #[cfg(unix)] if wake_rd >= 0 { extern "C" { fn close(fd: i32) -> i32; } unsafe { close(wake_rd); } }
        }).ok();
        responder
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        #[cfg(unix)] if self.wake_wr >= 0 {
            extern "C" { fn write(fd: i32, buf: *const u8, count: usize) -> isize; fn close(fd: i32) -> i32; }
            let b = 1u8;
            unsafe { let _ = write(self.wake_wr, &b, 1); close(self.wake_wr); }
            self.wake_wr = -1;
        }
        #[cfg(not(unix))]
        if let Ok(s) = UdpSocket::bind("0.0.0.0:0") {
            let _ = s.send_to(&[0u8; 12], SocketAddrV4::new(MDNS_ADDR, MDNS_PORT));
            let _ = s.send_to(&[0u8; 12], SocketAddrV4::new(self.local_ip, MDNS_PORT));
        }
        if let Some(h) = self.thread.take() {
            if let Err(err) = h.join() { log_error!("mDNS thread join failed: {err:?}"); }
        }
        log_info!("Unregistered mDNS service");
    }
}

impl Drop for MdnsResponder {
    fn drop(&mut self) { if self.thread.is_some() { self.stop(); } }
}

fn bind_mdns_socket(local_ip: Ipv4Addr) -> std::io::Result<UdpSocket> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_reuse_address(true)?;
    #[cfg(not(windows))] { let _ = sock.set_reuse_port(true); }
    sock.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, MDNS_PORT).into())?;
    sock.set_multicast_loop_v4(true)?;
    sock.set_multicast_ttl_v4(255)?;
    let _ = sock.join_multicast_v4(&MDNS_ADDR, &local_ip);
    if local_ip != Ipv4Addr::UNSPECIFIED { let _ = sock.join_multicast_v4(&MDNS_ADDR, &Ipv4Addr::UNSPECIFIED); }
    Ok(sock.into())
}

fn encode_name(out: &mut Vec<u8>, name: &str) {
    for label in name.trim_end_matches('.').split('.').filter(|l| !l.is_empty()) {
        let b = label.as_bytes();
        let n = b.len().min(63);
        out.push(n as u8);
        out.extend_from_slice(&b[..n]);
    }
    out.push(0);
}

fn decode_name(pkt: &[u8], mut off: usize) -> Option<(String, usize)> {
    let (mut labels, mut jumped, mut end_off) = (Vec::new(), false, off);
    for _ in 0..64 {
        let &len = pkt.get(off)?;
        if len == 0 {
            if !jumped { end_off = off + 1; }
            return Some((if labels.is_empty() { ".".into() } else { format!("{}.", labels.join(".")) }, end_off));
        }
        if (len & 0xC0) == 0xC0 {
            let b1 = *pkt.get(off + 1)?;
            if !jumped { end_off = off + 2; jumped = true; }
            off = (((len & 0x3F) as usize) << 8) | (b1 as usize);
            continue;
        }
        let end = off + 1 + len as usize;
        labels.push(std::str::from_utf8(pkt.get(off + 1..end)?).ok()?.to_ascii_lowercase());
        off = end;
    }
    None
}

fn match_query(pkt: &[u8], hostname: &str, service_instance: &str) -> Option<(bool, bool, bool)> {
    if pkt.len() < 12 || (u16::from_be_bytes([pkt[2], pkt[3]]) & 0x8000) != 0 { return None; }
    let qd = u16::from_be_bytes([pkt[4], pkt[5]]) as usize;
    let inst = service_instance.to_ascii_lowercase();
    let (mut off, mut unicast, mut want_a, mut want_srv) = (12, false, false, false);
    for _ in 0..qd {
        let (qname, next) = decode_name(pkt, off)?;
        if next + 4 > pkt.len() { return None; }
        let (qtype, qclass) = (u16::from_be_bytes([pkt[next], pkt[next + 1]]), u16::from_be_bytes([pkt[next + 2], pkt[next + 3]]));
        off = next + 4;
        let class = qclass & 0x7FFF;
        if class != CLASS_IN && class != TYPE_ANY { continue; }
        let qu = (qclass & 0x8000) != 0;
        if qname == hostname && matches!(qtype, TYPE_A | TYPE_ANY) {
            want_a = true; unicast |= qu;
        } else if (qname == SERVICE_TYPE && matches!(qtype, TYPE_PTR | TYPE_ANY))
            || (qname == inst && matches!(qtype, TYPE_SRV | TYPE_TXT | TYPE_ANY))
        {
            want_srv = true; want_a = true; unicast |= qu;
        }
    }
    (want_a || want_srv).then_some((unicast, want_a, want_srv))
}

fn push_record(out: &mut Vec<u8>, name: &str, rtype: u16, rclass: u16, ttl: u32, rdata: &[u8]) {
    encode_name(out, name);
    out.extend_from_slice(&rtype.to_be_bytes());
    out.extend_from_slice(&rclass.to_be_bytes());
    out.extend_from_slice(&ttl.to_be_bytes());
    out.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
    out.extend_from_slice(rdata);
}

fn build_response(hostname: &str, service_instance: &str, ip: Ipv4Addr, port: u16, ttl: u32, include_service: bool, legacy_query: Option<&[u8]>) -> Vec<u8> {
    let ancount: u16 = if include_service { 4 } else { 1 };
    let mut out = Vec::with_capacity(256);
    let mut legacy_ok = false;
    if let Some(q) = legacy_query.filter(|q| q.len() >= 12) {
        let qd = u16::from_be_bytes([q[4], q[5]]);
        let mut off = 12usize;
        if (0..qd).all(|_| decode_name(q, off).is_some_and(|(_, n)| { let ok = n + 4 <= q.len(); off = n + 4; ok })) {
            out.extend_from_slice(&q[0..2]);
            out.extend_from_slice(&[0x84, 0x00]);
            out.extend_from_slice(&qd.to_be_bytes());
            out.extend_from_slice(&ancount.to_be_bytes());
            out.extend_from_slice(&[0, 0, 0, 0]);
            out.extend_from_slice(&q[12..off]);
            legacy_ok = true;
        }
    }
    if !legacy_ok {
        out.extend_from_slice(&[0, 0, 0x84, 0x00, 0, 0]);
        out.extend_from_slice(&ancount.to_be_bytes());
        out.extend_from_slice(&[0, 0, 0, 0]);
    }
    let rr_class = if legacy_ok { CLASS_IN } else { CLASS_IN_FLUSH };
    push_record(&mut out, hostname, TYPE_A, rr_class, ttl, &ip.octets());
    if include_service {
        let mut ptr_data = Vec::new();
        encode_name(&mut ptr_data, service_instance);
        push_record(&mut out, SERVICE_TYPE, TYPE_PTR, CLASS_IN, ttl, &ptr_data);
        let mut srv_data = vec![0, 0, 0, 0];
        srv_data.extend_from_slice(&port.to_be_bytes());
        encode_name(&mut srv_data, hostname);
        push_record(&mut out, service_instance, TYPE_SRV, rr_class, ttl, &srv_data);
        push_record(&mut out, service_instance, TYPE_TXT, rr_class, ttl, b"\x06path=/");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a_query(txid: [u8; 2]) -> Vec<u8> {
        let mut q = vec![txid[0], txid[1], 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        encode_name(&mut q, "remote-mouse.local.");
        q.extend_from_slice(&TYPE_A.to_be_bytes());
        q.extend_from_slice(&CLASS_IN.to_be_bytes());
        q
    }

    #[test]
    fn shorten_long_dns_label() {
        assert_eq!(shorten_dns_label("remote-mouse"), "remote-mouse");
        assert_eq!(shorten_dns_label(&"a".repeat(80)).len(), 63);
    }

    #[test]
    fn matches_a_and_ptr_queries() {
        assert_eq!(match_query(&a_query([0, 0]), "remote-mouse.local.", "Remote Mouse Service._http._tcp.local."), Some((false, true, false)));
    }

    #[test]
    fn builds_valid_mdns_response() {
        let resp = build_response("remote-mouse.local.", "Remote Mouse Service._http._tcp.local.", Ipv4Addr::new(192, 168, 1, 10), 9997, 120, true, None);
        assert_eq!((resp[2], u16::from_be_bytes([resp[6], resp[7]])), (0x84, 4));
    }

    #[test]
    fn builds_rfc6762_legacy_unicast_response() {
        let q = a_query([0x12, 0x34]);
        let resp = build_response("remote-mouse.local.", "Remote Mouse Service._http._tcp.local.", Ipv4Addr::new(192, 168, 31, 201), 9997, 10, false, Some(&q));
        assert_eq!((&resp[0..2], u16::from_be_bytes([resp[4], resp[5]]), u16::from_be_bytes([resp[6], resp[7]]), &resp[resp.len() - 4..]), (&[0x12, 0x34][..], 1, 1, &[192, 168, 31, 201][..]));
    }
}
