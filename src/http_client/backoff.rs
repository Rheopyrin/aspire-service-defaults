use std::time::{Duration, SystemTime};

use http::HeaderMap;
use http::header::RETRY_AFTER;

/// Exponential waits with decorrelated jitter: `RetryHelper.DecorrelatedJitterBackoffV2` of Polly.
pub(super) struct Backoff {
    base: Duration,
    retry: f64,
    previous: f64,
}

impl Backoff {
    pub(super) fn new(base: Duration) -> Self {
        Self {
            base,
            retry: 0.0,
            previous: 0.0,
        }
    }

    /// The next wait; `random` is uniform in `0.0..1.0`.
    pub(super) fn next_delay(&mut self, random: f64) -> Duration {
        /// Smooths the first wait.
        const P_FACTOR: f64 = 4.0;
        /// Brings the medians close to 1, 2, 4... times the base.
        const SCALE: f64 = 1.0 / 1.4;

        if self.base.is_zero() {
            return Duration::ZERO;
        }
        let t = self.retry + random;
        let next = t.exp2() * (P_FACTOR * t).sqrt().tanh();
        let factor = (next - self.previous) * SCALE;
        self.previous = next;
        self.retry += 1.0;
        // Fails only after about a thousand retries, when the wait outgrows `Duration`.
        Duration::try_from_secs_f64(factor * self.base.as_secs_f64()).unwrap_or(Duration::MAX)
    }
}

/// The wait a `Retry-After` header asks for, in seconds or as a date. Not capped, as in .NET; a
/// date in the past means no wait.
pub(super) fn retry_after(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(seconds) = value.parse::<u32>() {
        return Some(Duration::from_secs(seconds.into()));
    }
    let date = httpdate::parse_http_date(value).ok()?;
    Some(date.duration_since(now).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delays(base: Duration, random: f64) -> Vec<f64> {
        let mut backoff = Backoff::new(base);
        (0..4)
            .map(|_| backoff.next_delay(random).as_secs_f64())
            .collect()
    }

    fn assert_close(actual: &[f64], expected: [f64; 4]) {
        for (actual, expected) in actual.iter().zip(expected) {
            assert!((actual - expected).abs() < 1e-3, "{actual} != {expected}");
        }
    }

    // The expected values were computed apart from this code, from the formula in Polly's source.
    #[test]
    fn follows_the_formula_of_polly() {
        let base = Duration::from_secs(2);
        assert_close(&delays(base, 0.0), [0.0, 2.7544, 2.9201, 5.7317]);
        assert_close(&delays(base, 0.5), [1.7948, 2.186, 4.0715, 8.092]);
        assert_close(&delays(base, 0.999), [2.7523, 2.9183, 5.7278, 11.4277]);
    }

    #[test]
    fn a_zero_base_never_waits() {
        assert_eq!(delays(Duration::ZERO, 0.5), [0.0; 4]);
    }

    #[test]
    fn many_retries_do_not_overflow() {
        let mut backoff = Backoff::new(Duration::from_secs(2));
        let last = (0..2000).map(|_| backoff.next_delay(0.5)).last();
        assert_eq!(last, Some(Duration::MAX));
    }

    #[test]
    fn reads_retry_after() {
        // 1994-11-06 08:49:37 UTC, the date used in RFC 9110.
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(784_111_777);
        for (value, expected) in [
            ("120", Some(120)),
            ("0", Some(0)),
            ("Sun, 06 Nov 1994 08:50:07 GMT", Some(30)),
            ("Sunday, 06-Nov-94 08:50:07 GMT", Some(30)),
            ("Sun Nov  6 08:50:07 1994", Some(30)),
            ("Sun, 06 Nov 1994 08:49:07 GMT", Some(0)),
            ("-1", None),
            ("1.5", None),
            ("99999999999", None),
            ("soon", None),
            ("", None),
        ] {
            let headers = HeaderMap::from_iter([(RETRY_AFTER, value.parse().unwrap())]);
            let expected = expected.map(Duration::from_secs);
            assert_eq!(retry_after(&headers, now), expected, "{value:?}");
        }
        assert_eq!(retry_after(&HeaderMap::new(), now), None);
    }
}
