//! A shared byte-rate limiter. A limit of zero means unlimited.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::Mutex;
use tokio::time::Instant;

#[derive(Debug, Default)]
pub struct Throttle {
    bytes_per_sec: AtomicU64,
    next_free: Mutex<Option<Instant>>,
}

impl Throttle {
    pub fn set_kib_per_sec(&self, kib: u64) {
        self.bytes_per_sec.store(kib * 1024, Ordering::Relaxed);
    }

    /// Bytes per second; 0 when unlimited.
    pub fn rate(&self) -> u64 {
        self.bytes_per_sec.load(Ordering::Relaxed)
    }

    /// Waits until `bytes` may be transferred.
    pub async fn take(&self, bytes: usize) {
        let rate = self.bytes_per_sec.load(Ordering::Relaxed);
        if rate == 0 {
            return;
        }
        let start = {
            let mut next = self.next_free.lock().await;
            let now = Instant::now();
            let start = next.map_or(now, |n| n.max(now));
            *next = Some(start + Duration::from_secs_f64(bytes as f64 / rate as f64));
            start
        };
        tokio::time::sleep_until(start).await;
    }
}
