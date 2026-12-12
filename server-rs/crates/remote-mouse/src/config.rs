use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub const APP_NAME: &str = "Remote Mouse";
pub const DEFAULT_PORT: u16 = 9997;
pub const MDNS_HOSTNAME: &str = "remote-mouse.local.";

pub fn get_share_dir() -> PathBuf {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    let dir = home.join(".remote-mouse");
    let _ = fs::create_dir_all(&dir);
    dir
}

struct Logger { debug: AtomicBool, file: Mutex<Option<File>> }
static LOGGER: OnceLock<Logger> = OnceLock::new();
fn logger() -> &'static Logger { LOGGER.get_or_init(|| Logger { debug: AtomicBool::new(false), file: Mutex::new(None) }) }

pub fn configure_logging(debug: bool) {
    let log = logger();
    log.debug.store(debug, Ordering::Relaxed);
    let mut guard = log.file.lock().unwrap();
    *guard = if debug {
        let dir = get_share_dir().join("logs");
        let _ = fs::create_dir_all(&dir);
        OpenOptions::new().create(true).append(true).open(dir.join("server.log")).ok()
    } else {
        None
    };
}

#[allow(dead_code)]
pub fn is_debug() -> bool { logger().debug.load(Ordering::Relaxed) }

pub fn write_log(level: &str, msg: &str) {
    let log = logger();
    if level == "DEBUG" && !log.debug.load(Ordering::Relaxed) { return; }
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let line = format!("[{ts}] [{level}] {msg}\n");
    let _ = std::io::stderr().write_all(line.as_bytes());
    if let Ok(mut g) = log.file.lock() {
        if let Some(ref mut f) = *g { let _ = f.write_all(line.as_bytes()); }
    }
}

#[macro_export] macro_rules! log_info  { ($($a:tt)*) => { $crate::config::write_log("INFO",  &format!($($a)*)) }; }
#[macro_export] macro_rules! log_warn  { ($($a:tt)*) => { $crate::config::write_log("WARN",  &format!($($a)*)) }; }
#[macro_export] macro_rules! log_error { ($($a:tt)*) => { $crate::config::write_log("ERROR", &format!($($a)*)) }; }
#[macro_export] macro_rules! log_debug { ($($a:tt)*) => { if $crate::config::is_debug() { $crate::config::write_log("DEBUG", &format!($($a)*)) } }; }

struct MetricsInner { packets: u64, bytes: u64, last_reset: Instant, pps: u64, bps: u64 }
pub struct Metrics(Mutex<MetricsInner>);

impl Metrics {
    fn tick(m: &mut MetricsInner) {
        let now = Instant::now();
        let dt = now.duration_since(m.last_reset).as_secs_f64();
        if dt >= 1.0 {
            m.pps = (m.packets as f64 / dt) as u64;
            m.bps = (m.bytes as f64 / dt) as u64;
            m.packets = 0;
            m.bytes = 0;
            m.last_reset = now;
        }
    }
    pub fn add(&self, num_bytes: usize) {
        let mut m = self.0.lock().unwrap();
        Self::tick(&mut m);
        m.packets += 1;
        m.bytes += num_bytes as u64;
    }
    #[allow(dead_code)]
    pub fn get_current(&self) -> (u64, u64) {
        let mut m = self.0.lock().unwrap();
        Self::tick(&mut m);
        (m.pps, m.bps)
    }
}

static GLOBAL_METRICS: OnceLock<Metrics> = OnceLock::new();
pub fn metrics() -> &'static Metrics {
    GLOBAL_METRICS.get_or_init(|| Metrics(Mutex::new(MetricsInner { packets: 0, bytes: 0, last_reset: Instant::now(), pps: 0, bps: 0 })))
}

#[allow(dead_code)]
pub fn format_bps(bps: u64) -> String {
    if bps < 1024 { format!("{bps}B") }
    else if bps < 1024 * 1024 { format!("{:.0}K", bps as f64 / 1024.0) }
    else { format!("{:.1}M", bps as f64 / (1024.0 * 1024.0)) }
}
