//! Retry policy for provider requests.
//!
//! The shape follows the Codex client: a small policy object decides whether a
//! failure is retryable and how long to wait. Server advice (`Retry-After`) is
//! honored but never extends the configured attempt budget.

use std::time::Duration;

use tilde_core::ProviderError;
use tokio_util::sync::CancellationToken;

/// Sleeps for `delay`, returning immediately if the request is cancelled.
pub(crate) async fn wait_or_cancel(
    delay: Duration,
    cancel: &CancellationToken,
) -> Result<(), ProviderError> {
    tokio::select! {
        _ = cancel.cancelled() => Err(ProviderError::Cancelled),
        _ = tokio::time::sleep(delay) => Ok(()),
    }
}

/// Which failures are worth another attempt.
#[derive(Debug, Clone, Copy)]
pub struct RetryOn {
    pub rate_limit: bool,
    pub server_error: bool,
    pub transport: bool,
}

impl Default for RetryOn {
    fn default() -> Self {
        Self {
            rate_limit: true,
            server_error: true,
            transport: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RetryPolicy {
    /// Total attempts, including the first one. 1 disables retries.
    pub max_attempts: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
    pub retry_on: RetryOn,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            // One retry inside the provider plus the agent's own two attempts.
            // A transport retry here lets non-agent callers (catalog refresh,
            // tests) survive a transient failure, and the agent's loop still
            // owns the turn-level retry budget.
            max_attempts: 3,
            base_delay: Duration::from_millis(400),
            max_delay: Duration::from_secs(8),
            retry_on: RetryOn::default(),
        }
    }
}

impl RetryPolicy {
    /// Whether a response status is retryable under this policy.
    pub fn retry_status(&self, status: u16) -> bool {
        (status == 429 && self.retry_on.rate_limit)
            || ((500..=599).contains(&status) && self.retry_on.server_error)
    }

    /// Whether a transport-level failure (connect error, truncated body) is retryable.
    pub fn retry_transport(&self) -> bool {
        self.retry_on.transport
    }

    /// Exponential backoff with ±10% jitter, capped at `max_delay`.
    ///
    /// `attempt` is 1-based; attempt 1 is the first retry after the initial try.
    pub fn delay(&self, attempt: u32) -> Duration {
        let factor = 2u32.saturating_pow(attempt.saturating_sub(1)).min(16);
        let raw = self.base_delay.saturating_mul(factor);
        let jitter = jitter_factor();
        let millis = (raw.as_millis() as f64 * jitter) as u64;
        Duration::from_millis(millis).min(self.max_delay)
    }

    /// Delay to wait before `attempt`, honoring a server-provided `Retry-After`
    /// (capped at `max_delay`). Server advice replaces the local backoff.
    pub fn wait_before(&self, attempt: u32, retry_after: Option<Duration>) -> Duration {
        let backoff = self.delay(attempt);
        match retry_after {
            Some(advice) => advice.min(self.max_delay),
            None => backoff,
        }
    }
}

/// ±10% jitter without a random number generator dependency.
fn jitter_factor() -> f64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or(0);
    0.9 + (nanos % 200) as f64 / 1_000.0
}

/// Parses a `Retry-After` header value: delta seconds or an HTTP date.
pub fn parse_retry_after(value: &str) -> Option<Duration> {
    let value = value.trim();
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        return value.parse::<u64>().ok().map(Duration::from_secs);
    }
    let target = parse_http_date(value)?;
    Some(
        target
            .duration_since(std::time::SystemTime::now())
            .unwrap_or(Duration::ZERO),
    )
}

fn parse_http_date(value: &str) -> Option<std::time::SystemTime> {
    let value = value.trim();
    let (day, month, year, time) = if let Some((_, rest)) = value.split_once(',') {
        let rest = rest.trim();
        let parts: Vec<&str> = rest.split_whitespace().collect();
        match parts.as_slice() {
            [date, time, zone] if zone.eq_ignore_ascii_case("GMT") && date.contains('-') => {
                let mut date_parts = date.split('-');
                let day = date_parts.next()?;
                let month = date_parts.next()?;
                let year = date_parts.next()?;
                if date_parts.next().is_some() {
                    return None;
                }
                let year = year.parse::<i64>().ok()?;
                let year = if year >= 100 {
                    year
                } else if year >= 70 {
                    1900 + year
                } else {
                    2000 + year
                };
                (day, month, year, *time)
            }
            [day, month, year, time, zone] if zone.eq_ignore_ascii_case("GMT") => {
                (*day, *month, year.parse::<i64>().ok()?, *time)
            }
            _ => return None,
        }
    } else {
        let parts: Vec<&str> = value.split_whitespace().collect();
        match parts.as_slice() {
            [_weekday, month, day, time, year] => (*day, *month, year.parse::<i64>().ok()?, *time),
            _ => return None,
        }
    };
    let month = month_number(month)?;
    let day = day.parse::<u32>().ok()?;
    if day == 0 || day > days_in_month(year, month) {
        return None;
    }
    let mut time_parts = time.split(':');
    let hour = time_parts.next()?.parse::<u32>().ok()?;
    let minute = time_parts.next()?.parse::<u32>().ok()?;
    let second = time_parts.next()?.parse::<u32>().ok()?;
    if time_parts.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let days = days_from_civil(year, month, i64::from(day));
    let seconds = days.checked_mul(86_400)?.checked_add(
        i64::from(hour) * 3_600 + i64::from(minute) * 60 + i64::from(second.min(59)),
    )?;
    if seconds < 0 {
        return Some(std::time::SystemTime::UNIX_EPOCH);
    }
    std::time::UNIX_EPOCH.checked_add(Duration::from_secs(seconds as u64))
}

fn month_number(month: &str) -> Option<i64> {
    Some(match month {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    })
}

fn days_in_month(year: i64, month: i64) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        _ => 0,
    }
}

/// Days since 1970-01-01 for a proleptic Gregorian civil date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = (month + 9) % 12;
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_retry_rate_limits_and_server_errors() {
        let policy = RetryPolicy::default();
        assert!(policy.retry_status(429));
        assert!(policy.retry_status(500));
        assert!(policy.retry_status(503));
        assert!(!policy.retry_status(400));
        assert!(!policy.retry_status(401));
        assert!(!policy.retry_status(404));
    }

    #[test]
    fn backoff_grows_exponentially_within_jitter() {
        let policy = RetryPolicy {
            max_attempts: 5,
            base_delay: Duration::from_millis(400),
            max_delay: Duration::from_secs(10),
            retry_on: RetryOn::default(),
        };
        let first = policy.delay(1).as_millis() as u64;
        let third = policy.delay(3).as_millis() as u64;
        assert!((360..=440).contains(&first), "first delay {first}");
        assert!((1440..=1760).contains(&third), "third delay {third}");
    }

    #[test]
    fn delay_is_capped() {
        let policy = RetryPolicy {
            max_attempts: 8,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(5),
            retry_on: RetryOn::default(),
        };
        assert_eq!(policy.delay(8), Duration::from_secs(5));
    }

    #[test]
    fn retry_after_is_capped_by_max_delay() {
        let policy = RetryPolicy {
            max_attempts: 4,
            base_delay: Duration::from_millis(100),
            max_delay: Duration::from_secs(2),
            retry_on: RetryOn::default(),
        };
        assert_eq!(
            policy.wait_before(1, Some(Duration::from_secs(60))),
            Duration::from_secs(2)
        );
        assert_eq!(
            policy.wait_before(1, Some(Duration::from_millis(1_500))),
            Duration::from_millis(1_500)
        );
    }

    #[test]
    fn parses_retry_after_seconds_and_http_dates() {
        assert_eq!(parse_retry_after("2"), Some(Duration::from_secs(2)));
        assert_eq!(parse_retry_after(" 0 "), Some(Duration::ZERO));
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT"),
            Some(Duration::ZERO)
        );
        assert_eq!(
            parse_retry_after("Sunday, 06-Nov-94 08:49:37 GMT"),
            Some(Duration::ZERO)
        );
        assert_eq!(
            parse_retry_after("Sun Nov  6 08:49:37 1994"),
            Some(Duration::ZERO)
        );
        assert!(
            parse_retry_after("Wed, 21 Oct 2099 07:28:00 GMT").unwrap()
                > Duration::from_secs(86_400)
        );
        assert!(parse_retry_after("not a date").is_none());
        assert!(parse_retry_after("32 Oct 2099 07:28:00 GMT").is_none());
    }
}
