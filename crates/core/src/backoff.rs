//! Exponential backoff with "equal jitter": `rand(0.5, 1.0) * min(cap, base * 2^(attempt-1))`.

/// Pure form. `jitter` is clamped to `[0.5, 1.0]`. `attempt` is the attempt that just failed (1-based).
pub fn delay_secs(attempt: u32, base_secs: u32, cap_secs: u32, jitter: f64) -> f64 {
    let exp = f64::from(base_secs) * 2f64.powi(attempt.saturating_sub(1).min(30) as i32);
    exp.min(f64::from(cap_secs)) * jitter.clamp(0.5, 1.0)
}

/// Random jitter from the thread RNG.
pub fn delay_secs_random(attempt: u32, base_secs: u32, cap_secs: u32) -> f64 {
    delay_secs(attempt, base_secs, cap_secs, rand::random_range(0.5..=1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doubles_until_cap() {
        assert_eq!(delay_secs(1, 10, 3600, 1.0), 10.0);
        assert_eq!(delay_secs(2, 10, 3600, 1.0), 20.0);
        assert_eq!(delay_secs(4, 10, 3600, 1.0), 80.0);
        assert_eq!(delay_secs(20, 10, 3600, 1.0), 3600.0);
    }

    #[test]
    fn jitter_is_bounded() {
        assert_eq!(delay_secs(3, 10, 3600, 0.0), 20.0); // clamped to 0.5
        assert_eq!(delay_secs(3, 10, 3600, 9.0), 40.0); // clamped to 1.0
    }

    #[test]
    fn huge_attempt_does_not_overflow() {
        assert_eq!(delay_secs(u32::MAX, 10, 60, 1.0), 60.0);
    }

    #[test]
    fn random_stays_in_range() {
        for a in 1..10 {
            let d = delay_secs_random(a, 10, 3600);
            let full = delay_secs(a, 10, 3600, 1.0);
            assert!(d >= full * 0.5 && d <= full);
        }
    }
}
