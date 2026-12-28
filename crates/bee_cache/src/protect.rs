// Copyright (c) 2026 erik <erik@erik.xyz> — https://erik.xyz
use std::collections::HashMap;
use std::collections::hash_map::{DefaultHasher, RandomState};
use std::future::Future;
use std::hash::{BuildHasher, Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::{Mutex as AsyncMutex, Notify};

use crate::{Cache, CacheError};

const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_secs(30);
const DEFAULT_TTL_JITTER: f64 = 0.10;
/// Stripes serialize cache stores and `invalidate` deletes per key; distinct
/// keys only share a lock on a hash collision.
const STRIPE_COUNT: usize = 64;

/// Reserved key namespace: values live at `bee:protect:val:<key>` and negative
/// markers at `bee:protect:neg:<key>`. Prefixing both sides keeps any user key
/// (including one ending in `:__bee_neg__`) collision-free and leaves raw cache
/// keys owned by sessions/latency untouched.
const VALUE_KEY_PREFIX: &str = "bee:protect:val:";
const NEG_KEY_PREFIX: &str = "bee:protect:neg:";

fn value_key(key: &str) -> String {
    format!("{VALUE_KEY_PREFIX}{key}")
}

fn negative_key(key: &str) -> String {
    format!("{NEG_KEY_PREFIX}{key}")
}

static JITTER_COUNTER: AtomicU64 = AtomicU64::new(0);

fn jitter_unit() -> f64 {
    // RandomState is freshly keyed per call, so hashing varying input yields uniform bits.
    let counter = JITTER_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos =
        SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos() as u64).unwrap_or(0);
    let mut hasher = RandomState::new().build_hasher();
    counter.hash(&mut hasher);
    nanos.hash(&mut hasher);
    // 53 bits is the exact integer precision of f64.
    (hasher.finish() >> 11) as f64 / (1u64 << 53) as f64
}

/// Whole seconds (min 1) with relative jitter in `[-ratio, +ratio]`, clamped to 1s min.
fn jittered_ttl(ttl: Duration, ratio: f64) -> u64 {
    let base = ttl.as_secs().max(1);
    if ratio == 0.0 {
        return base;
    }
    let factor = 1.0 + (jitter_unit() * 2.0 - 1.0) * ratio;
    // f64 -> u64 casts saturate, so huge TTLs cannot wrap or go negative.
    let jittered = (base as f64 * factor).round();
    (jittered as u64).max(1)
}

#[derive(Clone)]
enum FlightOutcome {
    Done(Result<Option<Vec<u8>>, CacheError>),
    Cancelled,
}

struct Inflight {
    outcome: Mutex<Option<FlightOutcome>>,
    done: Notify,
}

impl Inflight {
    fn new() -> Self {
        Self { outcome: Mutex::new(None), done: Notify::new() }
    }
}

enum Slot {
    Leader(Arc<Inflight>),
    Waiter(Arc<Inflight>),
}

/// Clears the singleflight slot when the leader future is dropped unfinished
/// (e.g. request cancellation), waking waiters so they retry.
struct LeaderGuard<'a> {
    cache: &'a ProtectedCache,
    key: &'a str,
    flight: Arc<Inflight>,
    finished: bool,
}

impl Drop for LeaderGuard<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        // Record cancellation in the shared outcome so a waiter that grabbed the
        // flight before this notification can still observe it (no lost wakeup).
        self.cache.remove_if_current(self.key, &self.flight);
        *self.flight.outcome.lock().unwrap() = Some(FlightOutcome::Cancelled);
        self.flight.done.notify_waiters();
    }
}

/// Cache-aside wrapper adding singleflight coalescing, negative caching and TTL jitter.
pub struct ProtectedCache {
    cache: Arc<dyn Cache>,
    negative_ttl: Duration,
    ttl_jitter: f64,
    inflight: Mutex<HashMap<String, Arc<Inflight>>>,
    stripes: Vec<AsyncMutex<()>>,
}

impl ProtectedCache {
    pub fn new(cache: Arc<dyn Cache>) -> Self {
        Self {
            cache,
            negative_ttl: DEFAULT_NEGATIVE_TTL,
            ttl_jitter: DEFAULT_TTL_JITTER,
            inflight: Mutex::new(HashMap::new()),
            stripes: (0..STRIPE_COUNT).map(|_| AsyncMutex::new(())).collect(),
        }
    }

    /// Default 30s. Panics if zero. Applies to negative cache markers.
    pub fn negative_ttl(mut self, ttl: Duration) -> Self {
        assert!(!ttl.is_zero(), "negative_ttl must be non-zero");
        self.negative_ttl = ttl;
        self
    }

    /// Relative TTL jitter in [0.0, 1.0], default 0.10 (±10%). Panics if out of range or NaN.
    pub fn ttl_jitter(mut self, ratio: f64) -> Self {
        assert!(
            ratio.is_finite() && (0.0..=1.0).contains(&ratio),
            "ttl_jitter must be within [0.0, 1.0]"
        );
        self.ttl_jitter = ratio;
        self
    }

    /// Cache-aside read through the loader: main-key or negative-marker hits return
    /// without calling the loader; concurrent same-key callers coalesce (singleflight,
    /// one loader run) and share the same Ok/Err outcome. `Ok(Some)` is stored with a
    /// jittered TTL (clearing the negative marker); `Ok(None)` stores a jittered
    /// negative marker; `Err` is not cached and propagates to leader and waiters.
    /// Dropping the leader future mid-load wakes waiters and clears in-flight state so
    /// waiters or the next caller retry rather than hang. `invalidate` retires any
    /// in-flight flight for the key and serializes with cache stores via a per-key
    /// stripe lock, so a load started before `invalidate` still returns its result to
    /// its own caller but never re-caches stale data, and callers arriving after
    /// `invalidate` start a fresh load instead of joining the stale flight.
    ///
    /// Backend errors are best-effort: get error is a miss, set/delete ignored; loader errors are Err.
    pub async fn get_or_load<F, Fut>(
        &self,
        key: &str,
        ttl: Duration,
        loader: F,
    ) -> Result<Option<Vec<u8>>, CacheError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Option<Vec<u8>>, CacheError>>,
    {
        // Waiters loop if the leader is cancelled so they retry instead of hanging.
        loop {
            if let Ok(Some(value)) = self.cache.get(&value_key(key)).await {
                return Ok(Some(value));
            }
            if self.cache.get(&negative_key(key)).await.unwrap_or(None).is_some() {
                return Ok(None);
            }

            let flight = match self.claim(key) {
                Slot::Leader(flight) => return self.lead(key, ttl, flight, loader).await,
                Slot::Waiter(flight) => flight,
            };

            let notified = flight.done.notified();
            tokio::pin!(notified);
            let _ = notified.as_mut().enable();
            match flight.outcome.lock().unwrap().clone() {
                Some(FlightOutcome::Done(outcome)) => return outcome,
                Some(FlightOutcome::Cancelled) => continue,
                None => {}
            }
            notified.await;
            match flight.outcome.lock().unwrap().clone() {
                Some(FlightOutcome::Done(outcome)) => return outcome,
                Some(FlightOutcome::Cancelled) | None => continue,
            }
        }
    }

    fn claim(&self, key: &str) -> Slot {
        let mut inflight = self.inflight.lock().unwrap();
        match inflight.get(key) {
            Some(existing) => Slot::Waiter(Arc::clone(existing)),
            None => {
                let flight = Arc::new(Inflight::new());
                inflight.insert(key.to_string(), Arc::clone(&flight));
                Slot::Leader(flight)
            }
        }
    }

    fn stripe(&self, key: &str) -> &AsyncMutex<()> {
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        &self.stripes[(hasher.finish() as usize) % self.stripes.len()]
    }

    fn remove_if_current(&self, key: &str, flight: &Arc<Inflight>) {
        let mut inflight = self.inflight.lock().unwrap();
        if inflight.get(key).is_some_and(|f| Arc::ptr_eq(f, flight)) {
            inflight.remove(key);
        }
    }

    async fn lead<F, Fut>(
        &self,
        key: &str,
        ttl: Duration,
        flight: Arc<Inflight>,
        loader: F,
    ) -> Result<Option<Vec<u8>>, CacheError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Option<Vec<u8>>, CacheError>>,
    {
        let mut guard =
            LeaderGuard { cache: self, key, flight: Arc::clone(&flight), finished: false };
        let result = loader().await;
        let stripe = self.stripe(key).lock().await;
        let current = {
            let inflight = self.inflight.lock().unwrap();
            inflight.get(key).is_some_and(|f| Arc::ptr_eq(f, &flight))
                && flight.outcome.lock().unwrap().is_none()
        };
        if !current {
            // Invalidated while loading: return our result without storing it or
            // touching the shared flight (a new flight may own the slot now).
            guard.finished = true;
            return result;
        }
        match &result {
            Ok(Some(value)) => {
                let ttl = jittered_ttl(ttl, self.ttl_jitter);
                let _ = self.cache.set(&value_key(key), value.clone(), Some(ttl)).await;
                let _ = self.cache.delete(&negative_key(key)).await;
            }
            Ok(None) => {
                let ttl = jittered_ttl(self.negative_ttl, self.ttl_jitter);
                let _ = self.cache.set(&negative_key(key), b"1".to_vec(), Some(ttl)).await;
            }
            Err(_) => {}
        }
        *flight.outcome.lock().unwrap() = Some(FlightOutcome::Done(result.clone()));
        self.remove_if_current(key, &flight);
        guard.finished = true;
        drop(stripe);
        flight.done.notify_waiters();
        result
    }

    /// Delete both the cached value and any negative marker; ignore CacheError::NotFound,
    /// propagate other errors. Also cancels any in-flight load for the key so its stale
    /// result is neither stored nor handed to callers arriving after this returns.
    pub async fn invalidate(&self, key: &str) -> Result<(), CacheError> {
        let stripe = self.stripe(key).lock().await;
        let retired = {
            let mut inflight = self.inflight.lock().unwrap();
            inflight.remove(key)
        };
        if let Some(flight) = retired {
            *flight.outcome.lock().unwrap() = Some(FlightOutcome::Cancelled);
            flight.done.notify_waiters();
        }
        let mut first_err = None;
        for k in [value_key(key), negative_key(key)] {
            match self.cache.delete(&k).await {
                Ok(()) | Err(CacheError::NotFound) => {}
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        drop(stripe);
        first_err.map_or(Ok(()), Err)
    }
}

#[cfg(test)]
mod tests;
