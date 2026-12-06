use std::sync::{Mutex, OnceLock};
use std::time::Instant;

struct MetricsInner {
    packets_count: u64,
    bytes_count: u64,
    last_reset: Instant,
    current_pps: u64,
    current_bps: u64,
}

pub struct Metrics {
    inner: Mutex<MetricsInner>,
}

impl Metrics {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(MetricsInner {
                packets_count: 0,
                bytes_count: 0,
                last_reset: Instant::now(),
                current_pps: 0,
                current_bps: 0,
            }),
        }
    }

    pub fn add(&self, num_bytes: usize) {
        let mut inner = self.inner.lock().unwrap();
        Self::update_if_needed(&mut inner);
        inner.packets_count += 1;
        inner.bytes_count += num_bytes as u64;
    }

    #[allow(dead_code)]
    pub fn get_current(&self) -> (u64, u64) {
        let mut inner = self.inner.lock().unwrap();
        Self::update_if_needed(&mut inner);
        (inner.current_pps, inner.current_bps)
    }

    fn update_if_needed(inner: &mut MetricsInner) {
        let now = Instant::now();
        let dt = now.duration_since(inner.last_reset).as_secs_f64();
        if dt >= 1.0 {
            inner.current_pps = (inner.packets_count as f64 / dt) as u64;
            inner.current_bps = (inner.bytes_count as f64 / dt) as u64;
            inner.packets_count = 0;
            inner.bytes_count = 0;
            inner.last_reset = now;
        }
    }
}

static GLOBAL_METRICS: OnceLock<Metrics> = OnceLock::new();

pub fn metrics() -> &'static Metrics {
    GLOBAL_METRICS.get_or_init(Metrics::new)
}

#[allow(dead_code)]
pub fn format_bps(bps: u64) -> String {
    if bps < 1024 {
        format!("{bps}B")
    } else if bps < 1024 * 1024 {
        format!("{:.0}K", bps as f64 / 1024.0)
    } else {
        format!("{:.1}M", bps as f64 / (1024.0 * 1024.0))
    }
}
