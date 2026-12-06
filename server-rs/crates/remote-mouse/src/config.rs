use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

pub const APP_NAME: &str = "Remote Mouse";
pub const APP_DIR_NAME: &str = ".remote-mouse";
pub const DEFAULT_PORT: u16 = 9997;
pub const MDNS_HOSTNAME: &str = "remote-mouse.local.";

pub fn get_share_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let dir = home.join(APP_DIR_NAME);
    let _ = fs::create_dir_all(&dir);
    dir
}

pub struct Logger {
    debug: AtomicBool,
    file: Mutex<Option<File>>,
}

static LOGGER: OnceLock<Logger> = OnceLock::new();

fn logger() -> &'static Logger {
    LOGGER.get_or_init(|| Logger {
        debug: AtomicBool::new(false),
        file: Mutex::new(None),
    })
}

pub fn configure_logging(debug: bool) {
    let log = logger();
    log.debug.store(debug, Ordering::Relaxed);
    let mut guard = log.file.lock().unwrap();
    if debug {
        let log_dir = get_share_dir().join("logs");
        let _ = fs::create_dir_all(&log_dir);
        let path = log_dir.join("server.log");
        *guard = OpenOptions::new().create(true).append(true).open(path).ok();
    } else {
        *guard = None;
    }
}

#[allow(dead_code)]
pub fn is_debug() -> bool {
    logger().debug.load(Ordering::Relaxed)
}

pub fn write_log(level: &str, msg: &str) {
    let log = logger();
    if level == "DEBUG" && !log.debug.load(Ordering::Relaxed) {
        return;
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let line = format!("[{ts}] [{level}] {msg}\n");
    let _ = std::io::stderr().write_all(line.as_bytes());
    if let Ok(mut guard) = log.file.lock() {
        if let Some(ref mut file) = *guard {
            let _ = file.write_all(line.as_bytes());
        }
    }
}

#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => {
        $crate::config::write_log("INFO", &format!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => {
        $crate::config::write_log("WARN", &format!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => {
        $crate::config::write_log("ERROR", &format!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_debug {
    ($($arg:tt)*) => {
        if $crate::config::is_debug() {
            $crate::config::write_log("DEBUG", &format!($($arg)*))
        }
    };
}
