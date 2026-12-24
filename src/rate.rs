//! Speed limiting and speed measurement.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// A token bucket shared by all connections. A rate of 0 means no limit.
pub struct Limiter {
    rate: AtomicU64,
    state: Mutex<(f64, Instant)>,
}

impl Limiter {
    pub fn new(rate: u64) -> Self {
        Limiter { rate: rate.into(), state: Mutex::new((0.0, Instant::now())) }
    }
    pub fn set(&self, rate: u64) {
        self.rate.store(rate, Relaxed);
        *self.state.lock().unwrap() = (0.0, Instant::now());
    }
    pub fn get(&self) -> u64 {
        self.rate.load(Relaxed)
    }

    /// Account for `n` bytes and wait until they fit the limit.
    pub async fn take(&self, n: usize) {
        let rate = self.get() as f64;
        if rate == 0.0 {
            return;
        }
        let wait = {
            let mut s = self.state.lock().unwrap();
            let now = Instant::now();
            // Allow a tenth of a second of burst.
            s.0 = (s.0 + now.duration_since(s.1).as_secs_f64() * rate).min(rate / 10.0) - n as f64;
            s.1 = now;
            -s.0 / rate
        };
        if wait > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(wait)).await;
        }
    }
}

/// Counts bytes and reports a smoothed speed.
#[derive(Default)]
pub struct Meter {
    total: AtomicU64,
    seen: AtomicU64,
    speed: AtomicU64,
}

impl Meter {
    pub fn add(&self, n: u64) {
        self.total.fetch_add(n, Relaxed);
    }
    pub fn total(&self) -> u64 {
        self.total.load(Relaxed)
    }
    pub fn speed(&self) -> u64 {
        self.speed.load(Relaxed)
    }
    /// Call at a steady interval.
    pub fn sample(&self, dt: Duration) {
        let total = self.total();
        let now = (total - self.seen.swap(total, Relaxed)) as f64 / dt.as_secs_f64();
        let old = self.speed() as f64;
        let new = old * 0.7 + now * 0.3;
        self.speed.store(if new < 1024.0 && now == 0.0 { 0 } else { new as u64 }, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn limiter_holds_the_rate_across_tasks() {
        let l = std::sync::Arc::new(Limiter::new(10_000_000));
        let t = Instant::now();
        let tasks: Vec<_> = (0..4)
            .map(|_| {
                let l = l.clone();
                tokio::spawn(async move {
                    for _ in 0..50 {
                        l.take(50_000).await;
                    }
                })
            })
            .collect();
        for x in tasks {
            x.await.unwrap();
        }
        let secs = t.elapsed().as_secs_f64();
        assert!((0.85..1.3).contains(&secs), "10 MB at 10 MB/s took {secs:.2}s");
    }
}
