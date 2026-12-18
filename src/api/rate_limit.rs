//! Small in-memory sliding-window rate limiter for the public API.
//!
//! The limiter is deliberately independent of `auth::LoginThrottle`: login
//! throttling records failures and has global lockout semantics, while the
//! public endpoints count every request and never turn a denied request into
//! extra penalty time.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;

/// Required public-endpoint budget: 60 requests per IP per minute.
pub const PUBLIC_RATE_LIMIT_PER_MINUTE: usize = 60;
pub const PUBLIC_RATE_WINDOW_MILLIS: i64 = 60_000;

/// Number of checks between full sweeps of idle per-IP entries. Entries are
/// also pruned whenever their owning IP makes another request; this periodic
/// sweep bounds memory use by distinct one-off clients.
const SWEEP_EVERY_CHECKS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimitDecision {
    pub allowed: bool,
    /// Minimum whole seconds the client should wait before retrying. Zero for
    /// allowed requests.
    pub retry_after_secs: u64,
}

impl RateLimitDecision {
    fn allow() -> Self {
        Self {
            allowed: true,
            retry_after_secs: 0,
        }
    }

    fn deny(retry_after_secs: u64) -> Self {
        Self {
            allowed: false,
            retry_after_secs: retry_after_secs.max(1),
        }
    }
}

/// Per-IP sliding-window counter. Timestamps are caller-supplied unix
/// milliseconds, keeping the implementation deterministic in tests.
pub struct PublicRateLimiter {
    per_ip: HashMap<IpAddr, VecDeque<i64>>,
    limit: usize,
    checks_since_sweep: usize,
}

impl PublicRateLimiter {
    pub fn new(limit: usize) -> Self {
        Self {
            per_ip: HashMap::new(),
            limit,
            checks_since_sweep: 0,
        }
    }

    /// Check one request and record it when it is inside the budget. Denied
    /// requests are not appended: doing so would make a burst self-penalizing
    /// for a full extra window.
    pub fn check_and_record(&mut self, ip: IpAddr, now_millis: i64) -> RateLimitDecision {
        self.sweep_if_due();
        prune(self.per_ip.entry(ip).or_default(), now_millis);
        let queue = self
            .per_ip
            .get_mut(&ip)
            .expect("entry inserted immediately above");

        if queue.len() >= self.limit {
            let oldest = queue.front().copied().unwrap_or(now_millis);
            let retry_millis = (oldest + PUBLIC_RATE_WINDOW_MILLIS - now_millis).max(1);
            return RateLimitDecision::deny(((retry_millis + 999) / 1000) as u64);
        }

        queue.push_back(now_millis);
        RateLimitDecision::allow()
    }

    fn sweep_if_due(&mut self) {
        self.checks_since_sweep += 1;
        if self.checks_since_sweep < SWEEP_EVERY_CHECKS {
            return;
        }
        self.checks_since_sweep = 0;
        let now = current_unix_millis();
        self.per_ip.retain(|_, queue| {
            prune(queue, now);
            !queue.is_empty()
        });
    }
}

impl Default for PublicRateLimiter {
    fn default() -> Self {
        Self::new(PUBLIC_RATE_LIMIT_PER_MINUTE)
    }
}

fn prune(queue: &mut VecDeque<i64>, now_millis: i64) {
    while let Some(oldest) = queue.front().copied() {
        if oldest <= now_millis - PUBLIC_RATE_WINDOW_MILLIS {
            queue.pop_front();
        } else {
            break;
        }
    }
}

fn current_unix_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn ip() -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10))
    }

    #[test]
    fn allows_sixty_and_denies_sixty_first_within_window() {
        let mut limiter = PublicRateLimiter::new(60);
        for _ in 0..60 {
            assert!(limiter.check_and_record(ip(), 100_000).allowed);
        }
        let denied = limiter.check_and_record(ip(), 100_999);
        assert!(!denied.allowed);
        assert!(denied.retry_after_secs >= 1);
    }

    #[test]
    fn oldest_request_ages_out_after_exactly_one_minute() {
        let mut limiter = PublicRateLimiter::new(1);
        assert!(limiter.check_and_record(ip(), 100_000).allowed);
        assert!(!limiter.check_and_record(ip(), 159_999).allowed);
        assert!(limiter.check_and_record(ip(), 160_000).allowed);
    }

    #[test]
    fn denied_requests_do_not_extend_the_wait() {
        let mut limiter = PublicRateLimiter::new(1);
        assert!(limiter.check_and_record(ip(), 100_000).allowed);
        assert!(!limiter.check_and_record(ip(), 130_000).allowed);
        assert!(limiter.check_and_record(ip(), 160_000).allowed);
    }

    #[test]
    fn budgets_are_per_ip() {
        let mut limiter = PublicRateLimiter::new(1);
        let other = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 11));
        assert!(limiter.check_and_record(ip(), 100_000).allowed);
        assert!(limiter.check_and_record(other, 100_000).allowed);
        assert!(!limiter.check_and_record(ip(), 100_001).allowed);
    }
}
