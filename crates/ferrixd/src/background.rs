//! Timing for the optional background requests ([`crate::update`],
//! [`crate::reporting`]): jitter, so a restarted fleet does not ask at the
//! same second, and exponential backoff after failures.

use std::time::Duration;

/// A random fraction in `0.0..1.0` (0.5 should the system have no entropy:
/// the timing then only loses its jitter).
fn random_unit() -> f64 {
    let mut bytes = [0u8; 4];
    if getrandom::fill(&mut bytes).is_err() {
        return 0.5;
    }
    f64::from(u32::from_le_bytes(bytes)) / (f64::from(u32::MAX) + 1.0)
}

/// A random duration in `from..to`.
#[must_use]
pub fn between(from: Duration, to: Duration) -> Duration {
    from + to.saturating_sub(from).mul_f64(random_unit())
}

/// `base` moved by up to 10 % either way.
#[must_use]
pub fn jitter(base: Duration) -> Duration {
    base.mul_f64(0.9 + 0.2 * random_unit())
}

/// The wait after `failures` failures in a row (1 = the first): `base`,
/// doubled each time, never more than `cap`.
#[must_use]
pub fn backoff(failures: u32, base: Duration, cap: Duration) -> Duration {
    let factor = 1u32 << failures.saturating_sub(1).min(16);
    base.saturating_mul(factor).min(cap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_up_to_the_cap() {
        let (base, cap) = (Duration::from_secs(60), Duration::from_secs(1000));
        let waits: Vec<u64> = (1..=6).map(|n| backoff(n, base, cap).as_secs()).collect();
        assert_eq!(waits, [60, 120, 240, 480, 960, 1000]);
        assert_eq!(backoff(u32::MAX, base, cap), cap);
    }

    #[test]
    fn jitter_stays_within_a_tenth() {
        let base = Duration::from_secs(1000);
        for _ in 0..200 {
            let wait = jitter(base).as_secs_f64();
            assert!((900.0..=1100.0).contains(&wait), "{wait}");
            let wait = between(Duration::from_secs(5), Duration::from_secs(60));
            assert!((5.0..60.0).contains(&wait.as_secs_f64()), "{wait:?}");
        }
    }
}
