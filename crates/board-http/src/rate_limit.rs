//! Per-agent token-bucket admission for `/api/v1/rpc`.

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use board_core::AgentId;

/// Configuration for the per-agent token bucket.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RpcLimitsConfig {
    /// Token bucket capacity (burst ceiling).
    pub(crate) burst: u32,
    /// Token refill rate, in tokens per second.
    pub(crate) refill_per_sec: f64,
    /// Maximum tracked agents; excess entries are evicted on each
    /// refusal after full buckets are removed first.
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
    fn full(capacity: f64) -> Self {
        Self {
            tokens: capacity,
            last_refill: Instant::now(),
        }
    }

    fn try_take(&mut self, capacity: f64, rate: f64) -> Result<(), Duration> {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.tokens = (self.tokens + elapsed * rate).min(capacity);
        self.last_refill = now;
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

    fn is_full(&self, capacity: f64, rate: f64) -> bool {
        let elapsed = self.last_refill.elapsed().as_secs_f64();
        (self.tokens + elapsed * rate) >= capacity
    }
}

/// Per-agent token bucket gating `/api/v1/rpc` on the TCP listener.
#[derive(Debug)]
pub struct RpcLimits {
    config: RpcLimitsConfig,
    buckets: Mutex<HashMap<AgentId, Bucket>>,
}

impl RpcLimits {
    /// Creates a limiter with `config`.
    pub(crate) fn new(config: RpcLimitsConfig) -> Self {
        Self {
            config,
            buckets: Mutex::new(HashMap::new()),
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
        let capacity = f64::from(self.config.burst);
        let rate = self.config.refill_per_sec;
        let max = self.config.max_agents;
        let mut buckets = self
            .buckets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(bucket) = buckets.get_mut(&agent) {
            return bucket.try_take(capacity, rate);
        }
        // Evict full buckets when at the agent ceiling.
        if buckets.len() >= max {
            buckets.retain(|_, b| !b.is_full(capacity, rate));
        }
        // If still at the ceiling after evicting full buckets, evict the
        // entry with the oldest last_refill to make room. Never fail-open:
        // a new agent must always consume from its own bucket.
        if buckets.len() >= max {
            if max == 0 {
                // A zero ceiling means no agents may be tracked; refuse.
                return Err(Duration::from_secs(1));
            }
            let oldest = buckets
                .iter()
                .min_by_key(|(_, b)| b.last_refill)
                .map(|(id, _)| *id);
            if let Some(id) = oldest {
                buckets.remove(&id);
            }
        }
        let mut bucket = Bucket::full(capacity);
        // Propagate the result: if burst == 0 the bucket starts empty and
        // the first call is refused just like any subsequent call would be.
        let result = bucket.try_take(capacity, rate);
        buckets.insert(agent, bucket);
        result
    }
}
