//! Port of `github.com/juju/ratelimit` as v2node uses it (`common/rate/writer.go`):
//! `NewBucketWithQuantum(time.Second, rate, rate)`, one bucket per user, shared by both
//! directions of all of the user's connections, callers `Wait(n)` before each write.
//!
//! The bucket is tick based: `rate` tokens appear once per second, not continuously. A caller
//! that overdraws is told how long to sleep until the tick that repays its debt.

use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use parking_lot::Mutex;

const FILL_INTERVAL: Duration = Duration::from_secs(1);

struct State {
    available: i64,
    latest_tick: i64,
}

pub struct Bucket {
    start: Instant,
    capacity: i64,
    quantum: i64,
    state: Mutex<State>,
}

impl Bucket {
    /// `ratelimit.NewBucketWithQuantum(time.Second, rate, rate)`: starts full.
    pub fn new(rate: i64) -> Self {
        Self::new_at(rate, Instant::now())
    }

    fn new_at(rate: i64, start: Instant) -> Self {
        Self {
            start,
            capacity: rate,
            quantum: rate,
            state: Mutex::new(State {
                available: rate,
                latest_tick: 0,
            }),
        }
    }

    /// `Bucket.Take`: removes `count` tokens and returns how long the caller must wait for them.
    pub fn take(&self, count: i64) -> Duration {
        self.take_at(Instant::now(), count)
    }

    fn take_at(&self, now: Instant, count: i64) -> Duration {
        if count <= 0 {
            return Duration::ZERO;
        }
        let elapsed = now.saturating_duration_since(self.start);
        let tick = (elapsed.as_nanos() / FILL_INTERVAL.as_nanos()) as i64;
        let mut state = self.state.lock();
        // adjustavailableTokens
        let last_tick = state.latest_tick;
        state.latest_tick = tick;
        if state.available < self.capacity {
            state.available = state
                .available
                .saturating_add((tick - last_tick).saturating_mul(self.quantum));
            if state.available > self.capacity {
                state.available = self.capacity;
            }
        }
        let available = state.available - count;
        state.available = available;
        if available >= 0 {
            return Duration::ZERO;
        }
        // Round up the missing tokens to the nearest multiple of quantum: the tokens are not
        // there until that tick.
        let end_tick = tick + (-available + self.quantum - 1) / self.quantum;
        let end = FILL_INTERVAL.saturating_mul(end_tick.clamp(0, u32::MAX as i64) as u32);
        end.saturating_sub(elapsed)
    }
}

/// `rate.DynamicBucket`: writers keep the handle; `Update` swaps the bucket under them.
pub struct DynamicBucket {
    bucket: Mutex<Arc<Bucket>>,
}

impl DynamicBucket {
    pub fn new(rate: i64) -> Self {
        Self {
            bucket: Mutex::new(Arc::new(Bucket::new(rate))),
        }
    }

    pub fn update(&self, rate: i64) {
        *self.bucket.lock() = Arc::new(Bucket::new(rate));
    }

    /// `limiter.Get().Wait(n)` without the sleep: the caller sleeps.
    pub fn take(&self, count: i64) -> Duration {
        let bucket = self.bucket.lock().clone();
        bucket.take(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_full_and_refills_one_quantum_per_second() {
        let start = Instant::now();
        let bucket = Bucket::new_at(1000, start);
        // The initial capacity is free.
        assert_eq!(bucket.take_at(start, 1000), Duration::ZERO);
        // Overdrawing by one token waits for the next tick.
        assert_eq!(bucket.take_at(start, 1), Duration::from_secs(1));
        // A further full quantum is only there one tick later.
        assert_eq!(bucket.take_at(start, 1000), Duration::from_secs(2));
        // Mid-tick, the wait is what is left of the tick that repays the debt.
        let later = start + Duration::from_millis(2500);
        assert_eq!(bucket.take_at(later, 999), Duration::ZERO);
        assert_eq!(bucket.take_at(later, 1), Duration::from_millis(500));
    }

    #[test]
    fn idle_time_never_accumulates_more_than_the_capacity() {
        let start = Instant::now();
        let bucket = Bucket::new_at(10, start);
        let later = start + Duration::from_secs(100);
        assert_eq!(bucket.take_at(later, 10), Duration::ZERO);
        assert_eq!(bucket.take_at(later, 10), Duration::from_secs(1));
    }

    #[test]
    fn long_run_rate_is_the_configured_rate() {
        let start = Instant::now();
        let bucket = Bucket::new_at(1_250_000, start);
        let mut now = start;
        let mut sent = 0i64;
        while now < start + Duration::from_secs(20) {
            now += bucket.take_at(now, 16_384);
            sent += 16_384;
        }
        let rate = sent as f64 / (now - start).as_secs_f64();
        assert!((rate - 1_250_000.0).abs() < 1_250_000.0 * 0.1, "{rate}");
    }
}
