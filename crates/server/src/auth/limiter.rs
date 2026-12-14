//! Per-app token bucket. In memory: there is one server process.
//! Burst is twice the sustained rate. Keyed by the authenticated app, not by IP.

use std::{collections::HashMap, sync::Mutex, time::Instant};

use uuid::Uuid;

#[derive(Default)]
pub struct RateLimiter {
    buckets: Mutex<HashMap<Uuid, (f64, Instant)>>,
}

impl RateLimiter {
    /// True if the request may proceed.
    pub fn allow(&self, key: Uuid, per_sec: i32) -> bool {
        self.allow_at(key, per_sec, Instant::now())
    }

    /// True if the bucket is empty now. Takes nothing from it.
    pub fn exhausted(&self, key: Uuid, per_sec: i32) -> bool {
        let rate = f64::from(per_sec.max(1));
        let m = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        m.get(&key)
            .is_some_and(|(t, last)| t + last.elapsed().as_secs_f64() * rate < 1.0)
    }

    fn allow_at(&self, key: Uuid, per_sec: i32, now: Instant) -> bool {
        let rate = f64::from(per_sec.max(1));
        let cap = rate * 2.0;
        let mut m = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let (tokens, last) = m.entry(key).or_insert((cap, now));
        *tokens = (*tokens + now.saturating_duration_since(*last).as_secs_f64() * rate).min(cap);
        *last = now;
        if *tokens >= 1.0 {
            *tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn burst_then_refill() {
        let l = RateLimiter::default();
        let (k, t0) = (Uuid::new_v4(), Instant::now());
        let allowed = (0..10).filter(|_| l.allow_at(k, 2, t0)).count();
        assert_eq!(allowed, 4, "burst = 2 x rate");
        assert!(!l.allow_at(k, 2, t0));
        assert!(
            l.allow_at(k, 2, t0 + Duration::from_millis(600)),
            "0.6 s at 2/s refills one token"
        );
        assert!(
            l.allow_at(Uuid::new_v4(), 2, t0),
            "other keys are independent"
        );
    }
}
