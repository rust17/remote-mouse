//! Lightweight, zero-polling mDNS responder.
//! Answers A, PTR, SRV, TXT, and ANY queries for `remote-mouse.local.` and `_http._tcp.local.`
//! using a single blocking UDP socket with zero timers and zero cache tables.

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
    if let Ok(socket) = UdpSocket::bind("0.0.0.0:0") {
        if socket.connect("8.8.8.8:1").is_ok() {
            if let Ok(std::net::SocketAddr::V4(addr)) = socket.local_addr() {
                if !addr.ip().is_unspecified() && !addr.ip().is_loopback() {
                    return *addr.ip();
                }
            }
        }
    }
    Ipv4Addr::LOCALHOST
}

pub fn shorten_dns_label(label: &str) -> String {
    let encoded = label.as_bytes();
    if encoded.len() <= 63 {
        return label.to_string();
    }
    let digest = Sha256::digest(encoded);
    let mut suffix = String::with_capacity(8);
    for b in &digest[..4] {
        use std::fmt::Write;
        let _ = write!(&mut suffix, "{b:02x}");
    }
    let mut end = 54.min(encoded.len());
    while end > 0 && !label.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}-{suffix}", &label[..end])
}

pub struct MdnsResponder {
    stop: Arc<AtomicBool>,
    #[cfg(unix)]
    wake_wr: i32,
    #[cfg(not(unix))]
    local_ip: Ipv4Addr,
    thread: Option<JoinHandle<()>>,
}

impl MdnsResponder {
    pub fn start(port: u16) -> Self {
        let local_ip = get_local_ip();
        let hostname = MDNS_HOSTNAME.to_ascii_lowercase();
        let instance_label = shorten_dns_label(&format!("{APP_NAME} Service"));
        let service_instance = format!("{instance_label}.{SERVICE_TYPE}");
        let stop = Arc::new(AtomicBool::new(false));

        #[cfg(unix)]
        let (wake_rd, wake_wr) = {
            let mut fds = [-1i32; 2];
            extern "C" {
                fn pipe(fds: *mut i32) -> i32;
            }
            if unsafe { pipe(fds.as_mut_ptr()) } == 0 {
                (fds[0], fds[1])
            } else {
                (-1, -1)
            }
        };

        let mut responder = Self {
            stop: Arc::clone(&stop),
            #[cfg(unix)]
            wake_wr,
            #[cfg(not(unix))]
            local_ip,
            thread: None,
        };

        let socket = match bind_mdns_socket(local_ip) {
            Ok(sock) => sock,
            Err(err) => {
                log_warn!("mDNS socket bind failed (continuing without mDNS): {err}");
                #[cfg(unix)]
                unsafe {
                    extern "C" {
                        fn close(fd: i32) -> i32;
                    }
                    if wake_rd >= 0 {
                        close(wake_rd);
                    }
                }
                return responder;
            }
        };

        log_info!(
            "Registering mDNS service: {service_instance} -> {hostname} ({local_ip}:{port})"
        );

        let dest = SocketAddrV4::new(MDNS_ADDR, MDNS_PORT);
        let announce = build_response(&hostname, &service_instance, local_ip, port, 120, true);
        let _ = socket.send_to(&announce, dest);

        let handle = thread::Builder::new()
            .name("mdns".into())
            .spawn(move || {
                let mut buf = [0u8; 1500];
                while !stop.load(Ordering::Relaxed) {
                    #[cfg(unix)]
                    if wake_rd >= 0 {
                        use std::os::fd::AsRawFd;
                        #[repr(C)]
                        struct PollFd {
                            fd: i32,
                            events: i16,
                            revents: i16,
                        }
                        extern "C" {
                            fn poll(fds: *mut PollFd, nfds: u32, timeout: i32) -> i32;
                        }
                        const POLLIN: i16 = 0x0001;
                        let mut pfds = [
                            PollFd {
                                fd: socket.as_raw_fd(),
                                events: POLLIN,
                                revents: 0,
                            },
                            PollFd {
                                fd: wake_rd,
                                events: POLLIN,
                                revents: 0,
                            },
                        ];
                        let ready = unsafe { poll(pfds.as_mut_ptr(), 2, -1) };
                        if ready < 0 || (pfds[1].revents & POLLIN) != 0 || stop.load(Ordering::Relaxed)
                        {
                            break;
                        }
                        if (pfds[0].revents & POLLIN) == 0 {
                            continue;
                        }
                    }

                    let (len, src) = match socket.recv_from(&mut buf) {
                        Ok(pair) => pair,
                        Err(_) => {
                            if stop.load(Ordering::Relaxed) {
                                break;
                            }
                            continue;
                        }
                    };
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Some((unicast, want_a, want_srv)) =
                        match_query(&buf[..len], &hostname, &service_instance)
                    {
                        if want_a || want_srv {
                            let is_legacy_unicast = src.port() != MDNS_PORT;
                            let packet = if is_legacy_unicast {
                                build_legacy_unicast_response(
                                    &buf[..len],
                                    &hostname,
                                    &service_instance,
                                    local_ip,
                                    port,
                                    want_srv,
                                )
                            } else {
                                build_response(
                                    &hostname,
                                    &service_instance,
                                    local_ip,
                                    port,
                                    120,
                                    want_srv,
                                )
                            };
                            if unicast || is_legacy_unicast {
                                let _ = socket.send_to(&packet, src);
                            } else {
                                let _ = socket.send_to(&packet, dest);
                            }
                        }
                    }
                }
                let goodbye = build_response(&hostname, &service_instance, local_ip, port, 0, true);
                let _ = socket.send_to(&goodbye, dest);
                #[cfg(unix)]
                if wake_rd >= 0 {
                    extern "C" {
                        fn close(fd: i32) -> i32;
                    }
                    unsafe { close(wake_rd) };
                }
            })
            .ok();

        responder.thread = handle;
        responder
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        #[cfg(unix)]
        if self.wake_wr >= 0 {
            extern "C" {
                fn write(fd: i32, buf: *const u8, count: usize) -> isize;
                fn close(fd: i32) -> i32;
            }
            let b = 1u8;
            unsafe {
                let _ = write(self.wake_wr, &b, 1);
                close(self.wake_wr);
            }
            self.wake_wr = -1;
        }
        #[cfg(not(unix))]
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
            let _ = sock.send_to(&[0u8; 12], SocketAddrV4::new(MDNS_ADDR, MDNS_PORT));
            let _ = sock.send_to(&[0u8; 12], SocketAddrV4::new(self.local_ip, MDNS_PORT));
        }
        if let Some(handle) = self.thread.take() {
            if let Err(err) = handle.join() {
                log_error!("mDNS thread join failed: {err:?}");
            }
        }
        log_info!("Unregistered mDNS service");
    }
}

impl Drop for MdnsResponder {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.stop();
        }
    }
}

fn bind_mdns_socket(local_ip: Ipv4Addr) -> std::io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(not(windows))]
    {
        let _ = socket.set_reuse_port(true);
    }
    socket.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, MDNS_PORT).into())?;
    socket.set_multicast_loop_v4(true)?;
    socket.set_multicast_ttl_v4(255)?;
    let _ = socket.join_multicast_v4(&MDNS_ADDR, &local_ip);
    if local_ip != Ipv4Addr::UNSPECIFIED {
        let _ = socket.join_multicast_v4(&MDNS_ADDR, &Ipv4Addr::UNSPECIFIED);
    }
    Ok(socket.into())
}

fn encode_name(out: &mut Vec<u8>, name: &str) {
    for label in name.trim_end_matches('.').split('.') {
        if label.is_empty() {
            continue;
        }
        let bytes = label.as_bytes();
        let len = bytes.len().min(63);
        out.push(len as u8);
        out.extend_from_slice(&bytes[..len]);
    }
    out.push(0);
}

fn decode_name(packet: &[u8], mut offset: usize) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut jumped = false;
    let mut end_offset = offset;
    let mut hops = 0;

    while offset < packet.len() {
        hops += 1;
        if hops > 64 {
            return None;
        }
        let len = packet[offset];
        if len == 0 {
            if !jumped {
                end_offset = offset + 1;
            }
            break;
        }
        if (len & 0xC0) == 0xC0 {
            if offset + 1 >= packet.len() {
                return None;
            }
            let ptr = (((len & 0x3F) as usize) << 8) | (packet[offset + 1] as usize);
            if !jumped {
                end_offset = offset + 2;
                jumped = true;
            }
            offset = ptr;
            continue;
        }
        offset += 1;
        let end = offset.checked_add(len as usize)?;
        if end > packet.len() {
            return None;
        }
        let label = std::str::from_utf8(&packet[offset..end]).ok()?;
        labels.push(label.to_ascii_lowercase());
        offset = end;
    }

    if labels.is_empty() {
        return Some((".".to_string(), end_offset));
    }
    Some((format!("{}.", labels.join(".")), end_offset))
}

fn match_query(packet: &[u8], hostname: &str, service_instance: &str) -> Option<(bool, bool, bool)> {
    if packet.len() < 12 {
        return None;
    }
    let flags = u16::from_be_bytes([packet[2], packet[3]]);
    // Ignore responses (QR bit set).
    if (flags & 0x8000) != 0 {
        return None;
    }
    let qdcount = u16::from_be_bytes([packet[4], packet[5]]) as usize;
    if qdcount == 0 {
        return None;
    }

    let instance_lower = service_instance.to_ascii_lowercase();
    let mut offset = 12usize;
    let mut unicast = false;
    let mut want_a = false;
    let mut want_srv = false;

    for _ in 0..qdcount {
        let (qname, next) = decode_name(packet, offset)?;
        if next + 4 > packet.len() {
            return None;
        }
        let qtype = u16::from_be_bytes([packet[next], packet[next + 1]]);
        let qclass = u16::from_be_bytes([packet[next + 2], packet[next + 3]]);
        offset = next + 4;

        let qu = (qclass & 0x8000) != 0;
        let class = qclass & 0x7FFF;
        if class != CLASS_IN && class != TYPE_ANY {
            continue;
        }

        if qname == hostname && matches!(qtype, TYPE_A | TYPE_ANY) {
            want_a = true;
            unicast |= qu;
        } else if (qname == SERVICE_TYPE && matches!(qtype, TYPE_PTR | TYPE_ANY))
            || (qname == instance_lower && matches!(qtype, TYPE_SRV | TYPE_TXT | TYPE_ANY))
        {
            want_srv = true;
            want_a = true;
            unicast |= qu;
        }
    }

    if want_a || want_srv {
        Some((unicast, want_a, want_srv))
    } else {
        None
    }
}

fn push_record(out: &mut Vec<u8>, name: &str, rtype: u16, rclass: u16, ttl: u32, rdata: &[u8]) {
    encode_name(out, name);
    out.extend_from_slice(&rtype.to_be_bytes());
    out.extend_from_slice(&rclass.to_be_bytes());
    out.extend_from_slice(&ttl.to_be_bytes());
    out.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
    out.extend_from_slice(rdata);
}

fn build_response(
    hostname: &str,
    service_instance: &str,
    ip: Ipv4Addr,
    port: u16,
    ttl: u32,
    include_service: bool,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    let ancount: u16 = if include_service { 4 } else { 1 };
    // Header: ID=0, Flags=0x8400 (Response + Authoritative), QD=0, AN=ancount, NS=0, AR=0
    out.extend_from_slice(&[0, 0, 0x84, 0x00, 0, 0]);
    out.extend_from_slice(&ancount.to_be_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);

    // A record: remote-mouse.local. -> ip
    push_record(&mut out, hostname, TYPE_A, CLASS_IN_FLUSH, ttl, &ip.octets());

    if include_service {
        // PTR: _http._tcp.local. -> Remote Mouse Service._http._tcp.local.
        let mut ptr_data = Vec::new();
        encode_name(&mut ptr_data, service_instance);
        push_record(&mut out, SERVICE_TYPE, TYPE_PTR, CLASS_IN, ttl, &ptr_data);

        // SRV: instance -> priority=0, weight=0, port, target=hostname
        let mut srv_data = Vec::new();
        srv_data.extend_from_slice(&0u16.to_be_bytes());
        srv_data.extend_from_slice(&0u16.to_be_bytes());
        srv_data.extend_from_slice(&port.to_be_bytes());
        encode_name(&mut srv_data, hostname);
        push_record(
            &mut out,
            service_instance,
            TYPE_SRV,
            CLASS_IN_FLUSH,
            ttl,
            &srv_data,
        );

        // TXT: path=/
        let txt = b"\x06path=/";
        push_record(&mut out, service_instance, TYPE_TXT, CLASS_IN_FLUSH, ttl, txt);
    }

    out
}

/// RFC 6762 Section 6.7: legacy unicast queries (source port != 5353) require
/// echoing the transaction ID and question section with TTL <= 10s.
fn build_legacy_unicast_response(
    query: &[u8],
    hostname: &str,
    service_instance: &str,
    ip: Ipv4Addr,
    port: u16,
    include_service: bool,
) -> Vec<u8> {
    let qdcount = if query.len() >= 12 {
        u16::from_be_bytes([query[4], query[5]])
    } else {
        0
    };
    let mut offset = 12usize;
    for _ in 0..qdcount {
        let Some((_, next)) = decode_name(query, offset) else {
            return build_response(hostname, service_instance, ip, port, 10, include_service);
        };
        if next + 4 > query.len() {
            return build_response(hostname, service_instance, ip, port, 10, include_service);
        }
        offset = next + 4;
    }

    let ancount: u16 = if include_service { 4 } else { 1 };
    let mut out = Vec::with_capacity(offset + 256);
    out.extend_from_slice(&query[0..2]); // echo Transaction ID
    out.extend_from_slice(&[0x84, 0x00]); // Response + Authoritative
    out.extend_from_slice(&qdcount.to_be_bytes());
    out.extend_from_slice(&ancount.to_be_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(&query[12..offset]); // echo Question section

    push_record(&mut out, hostname, TYPE_A, CLASS_IN, 10, &ip.octets());
    if include_service {
        let mut ptr_data = Vec::new();
        encode_name(&mut ptr_data, service_instance);
        push_record(&mut out, SERVICE_TYPE, TYPE_PTR, CLASS_IN, 10, &ptr_data);

        let mut srv_data = Vec::new();
        srv_data.extend_from_slice(&0u16.to_be_bytes());
        srv_data.extend_from_slice(&0u16.to_be_bytes());
        srv_data.extend_from_slice(&port.to_be_bytes());
        encode_name(&mut srv_data, hostname);
        push_record(&mut out, service_instance, TYPE_SRV, CLASS_IN, 10, &srv_data);

        let txt = b"\x06path=/";
        push_record(&mut out, service_instance, TYPE_TXT, CLASS_IN, 10, txt);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shorten_long_dns_label() {
        let short = "remote-mouse";
        assert_eq!(shorten_dns_label(short), short);
        let long = "a".repeat(80);
        let shortened = shorten_dns_label(&long);
        assert!(shortened.len() <= 63);
        assert_eq!(shortened.len(), 63);
    }

    #[test]
    fn matches_a_and_ptr_queries() {
        let mut query = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        encode_name(&mut query, "remote-mouse.local.");
        query.extend_from_slice(&TYPE_A.to_be_bytes());
        query.extend_from_slice(&CLASS_IN.to_be_bytes());

        let matched = match_query(
            &query,
            "remote-mouse.local.",
            "Remote Mouse Service._http._tcp.local.",
        );
        assert_eq!(matched, Some((false, true, false)));
    }

    #[test]
    fn builds_valid_mdns_response() {
        let resp = build_response(
            "remote-mouse.local.",
            "Remote Mouse Service._http._tcp.local.",
            Ipv4Addr::new(192, 168, 1, 10),
            9997,
            120,
            true,
        );
        assert_eq!(resp[2], 0x84);
        assert_eq!(u16::from_be_bytes([resp[6], resp[7]]), 4);
    }

    #[test]
    fn builds_rfc6762_legacy_unicast_response() {
        let mut query = vec![0x12, 0x34, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        encode_name(&mut query, "remote-mouse.local.");
        query.extend_from_slice(&TYPE_A.to_be_bytes());
        query.extend_from_slice(&CLASS_IN.to_be_bytes());

        let resp = build_legacy_unicast_response(
            &query,
            "remote-mouse.local.",
            "Remote Mouse Service._http._tcp.local.",
            Ipv4Addr::new(192, 168, 31, 201),
            9997,
            false,
        );
        assert_eq!(&resp[0..2], &[0x12, 0x34]); // echoed Transaction ID
        assert_eq!(u16::from_be_bytes([resp[4], resp[5]]), 1); // echoed QDCOUNT
        assert_eq!(u16::from_be_bytes([resp[6], resp[7]]), 1); // ANCOUNT
        assert_eq!(&resp[resp.len() - 4..], &[192, 168, 31, 201]);
    }
}
