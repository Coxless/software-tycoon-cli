use std::time::Instant;

use crate::domain::RateLimitSnapshot;

#[derive(Debug, Clone)]
pub struct RateLimiter {
    tokens: f64,
    max_tokens: f64,
    refill_per_sec: f64,
    last_refill: Instant,
}

impl RateLimiter {
    pub fn new(max_tokens: f64, refill_per_sec: f64) -> Self {
        let max = if max_tokens.is_finite() {
            max_tokens.max(1.0)
        } else {
            15.0
        };
        let refill = if refill_per_sec.is_finite() {
            refill_per_sec.max(0.0)
        } else {
            5.0
        };
        Self {
            tokens: max,
            max_tokens: max,
            refill_per_sec: refill,
            last_refill: Instant::now(),
        }
    }

    pub fn default_factory() -> Self {
        Self::new(15.0, 5.0)
    }

    fn refill_at(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.last_refill).as_secs_f64();
        self.last_refill = now;
        if elapsed.is_finite() && elapsed > 0.0 {
            let next = self.tokens + elapsed * self.refill_per_sec;
            if next.is_finite() {
                self.tokens = next.clamp(0.0, self.max_tokens);
            } else {
                self.tokens = self.max_tokens;
            }
        }
    }

    pub fn try_consume(&mut self, cost: f64) -> bool {
        self.try_consume_at(cost, Instant::now())
    }

    pub fn try_consume_at(&mut self, cost: f64, now: Instant) -> bool {
        self.refill_at(now);
        if !cost.is_finite() || cost < 0.0 {
            return false;
        }
        if self.tokens + 1e-9 >= cost {
            self.tokens = (self.tokens - cost).clamp(0.0, self.max_tokens);
            true
        } else {
            false
        }
    }

    pub fn snapshot(&mut self) -> RateLimitSnapshot {
        self.refill_at(Instant::now());
        RateLimitSnapshot {
            tokens: self.tokens.floor().max(0.0) as u32,
            max_tokens: self.max_tokens.floor().max(1.0) as u32,
            refill_per_sec: self.refill_per_sec.floor().max(0.0) as u32,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn token_bucket_consumes_exhausts_and_refills() {
        let mut limiter = RateLimiter::new(2.0, 1.0);
        let t0 = Instant::now();
        assert!(limiter.try_consume_at(1.0, t0));
        assert!(limiter.try_consume_at(1.0, t0));
        assert!(!limiter.try_consume_at(1.0, t0));
        assert!(limiter.try_consume_at(1.0, t0 + Duration::from_millis(1050)));
    }
}
