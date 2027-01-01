//! Admission for RPC calls and attachment downloads.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

use board_core::AgentId;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

const MAX_DOWNLOADS_PER_CALLER: usize = 8;

/// Configuration for the per-agent token bucket.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RpcLimitsConfig {
    /// Token bucket capacity (burst ceiling).
    pub(crate) burst: u32,
    /// Token refill rate, in tokens per second.
    pub(crate) refill_per_sec: f64,
    /// Maximum tracked agents. When the ceiling is full of depleted
    /// buckets a new agent is refused; fully replenished buckets are
    /// evicted first to make room.
    pub(crate) max_agents: usize,
    /// Maximum serialized reply body byte size for `/api/v1/rpc`.
    /// A reply that exceeds this size is refused as `unavailable`.
    pub(crate) max_response_bytes: usize,
}

impl Default for RpcLimitsConfig {
    fn default() -> Self {
        Self {
            burst: 600,
            refill_per_sec: 120.0,
            max_agents: 10_000,
            max_response_bytes: board_core::limits::MAX_RPC_RESPONSE_BYTES,
        }
    }
}

#[derive(Debug)]
struct Bucket {
    tokens: f64,
    last_refill: Instant,
}

impl Bucket {
    fn full_at(capacity: f64, now: Instant) -> Self {
        Self {
            tokens: capacity,
            last_refill: now,
        }
    }

    fn try_take_at(&mut self, capacity: f64, rate: f64, now: Instant) -> Result<(), Duration> {
        let effective = now.max(self.last_refill);
        let elapsed = effective
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        self.tokens = (self.tokens + elapsed * rate).min(capacity);
        self.last_refill = effective;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            Ok(())
        } else {
            // Guard against zero or negative rate to avoid division by zero.
            if rate <= 0.0 {
                return Err(Duration::from_secs(1));
            }
            let secs = ((1.0 - self.tokens) / rate).max(0.001);
            Err(Duration::from_secs_f64(secs))
        }
    }

    fn is_full_at(&self, capacity: f64, rate: f64, now: Instant) -> bool {
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        (self.tokens + elapsed * rate) >= capacity
    }
}

/// Limits shared by the HTTP listeners.
#[derive(Debug)]
pub struct RpcLimits {
    config: RpcLimitsConfig,
    buckets: Mutex<HashMap<AgentId, Bucket>>,
    caller_downloads: Mutex<HashMap<Option<AgentId>, Weak<Semaphore>>>,
}

impl RpcLimits {
    /// Creates a limiter with `config`.
    pub(crate) fn new(config: RpcLimitsConfig) -> Self {
        Self {
            config,
            buckets: Mutex::new(HashMap::new()),
            caller_downloads: Mutex::default(),
        }
    }

    /// Waits for a download permit for this caller.
    pub(crate) async fn download_permit(
        &self,
        agent: Option<AgentId>,
        shutdown: watch::Receiver<bool>,
    ) -> Option<OwnedSemaphorePermit> {
        let caller = {
            let mut callers = self
                .caller_downloads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(caller) = callers.get(&agent).and_then(Weak::upgrade) {
                caller
            } else {
                callers.retain(|_, caller| caller.strong_count() > 0);
                let caller = Arc::new(Semaphore::new(MAX_DOWNLOADS_PER_CALLER));
                callers.insert(agent, Arc::downgrade(&caller));
                caller
            }
        };
        tokio::select! {
            biased;
            () = super::wait_shutdown(shutdown) => None,
            () = tokio::time::sleep(Duration::from_secs(5)) => None,
            permit = caller.acquire_owned() => permit.ok(),
        }
    }

    /// Maximum serialized reply byte size for `/api/v1/rpc`.
    pub(crate) fn max_response_bytes(&self) -> usize {
        self.config.max_response_bytes
    }

    /// Checks whether `agent` may make one RPC call.
    ///
    /// Returns `Ok(())` when a token is available, or `Err(wait)` when
    /// the bucket is empty: `wait` is how long until the next token.
    pub(crate) fn check(&self, agent: AgentId) -> Result<(), Duration> {
        self.check_at(agent, Instant::now())
    }

    /// Checks admission for `agent` at a caller-supplied monotonic `now`.
    pub(crate) fn check_at(&self, agent: AgentId, now: Instant) -> Result<(), Duration> {
        let capacity = f64::from(self.config.burst);
        let rate = self.config.refill_per_sec;
        let max = self.config.max_agents;
        let mut buckets = self
            .buckets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(bucket) = buckets.get_mut(&agent) {
            return bucket.try_take_at(capacity, rate, now);
        }
        // Evict fully replenished buckets when at the agent ceiling.
        if buckets.len() >= max {
            buckets.retain(|_, b| !b.is_full_at(capacity, rate, now));
        }
        // When the ceiling remains full after removing replenished buckets,
        // refuse the new agent so depleted buckets keep their admission state.
        if buckets.len() >= max {
            return Err(Duration::from_secs(1));
        }
        let mut bucket = Bucket::full_at(capacity, now);
        // Propagate the result: if burst == 0 the bucket starts empty and
        // the first call is refused just like any subsequent call would be.
        let result = bucket.try_take_at(capacity, rate, now);
        buckets.insert(agent, bucket);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_replenishes_after_refill_interval() {
        let limits = RpcLimits::new(RpcLimitsConfig {
            burst: 1,
            refill_per_sec: 100.0,
            max_agents: 4,
            max_response_bytes: 1024,
        });
        let a = AgentId::new();
        let t0 = Instant::now();
        assert!(limits.check_at(a, t0).is_ok());
        assert!(
            limits.check_at(a, t0).is_err(),
            "depleted bucket must refuse"
        );
        assert!(
            limits.check_at(a, t0 + Duration::from_millis(20)).is_ok(),
            "bucket must replenish after wait"
        );
    }

    #[test]
    fn full_buckets_are_reclaimed_while_depleted_buckets_fail_closed() {
        let limits = RpcLimits::new(RpcLimitsConfig {
            burst: 1,
            refill_per_sec: 100.0,
            max_agents: 1,
            max_response_bytes: 1024,
        });
        let first = AgentId::new();
        let second = AgentId::new();
        let t0 = Instant::now();
        assert!(limits.check_at(first, t0).is_ok());
        // Slot holds a depleted bucket: second agent is refused.
        assert!(
            limits.check_at(second, t0).is_err(),
            "depleted slot must not be evicted"
        );
        // Once the first bucket fully replenishes, it is reclaimed for second.
        assert!(
            limits
                .check_at(second, t0 + Duration::from_millis(20))
                .is_ok(),
            "replenished slot must be reclaimed for a new agent"
        );
    }

    #[test]
    fn out_of_order_timestamps_never_double_credit_refill() {
        let limits = RpcLimits::new(RpcLimitsConfig {
            burst: 1,
            refill_per_sec: 100.0,
            max_agents: 4,
            max_response_bytes: 1024,
        });
        let a = AgentId::new();
        let t0 = Instant::now();
        let t10 = t0 + Duration::from_millis(10);
        assert!(limits.check_at(a, t0).is_ok(), "initial burst admitted");
        assert!(limits.check_at(a, t10).is_ok(), "refill at 10ms admitted");
        assert!(
            limits.check_at(a, t0).is_err(),
            "out-of-order earlier timestamp must refuse and not rewind last_refill"
        );
        assert!(
            limits.check_at(a, t10).is_err(),
            "same 10ms interval must not be credited a second time"
        );
    }
}
