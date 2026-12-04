//! Bounded caches with TTL, idle expiry, a memory budget and singleflight.

use std::future::Future;
use std::hash::Hash;
use std::sync::Arc;
use std::time::Duration;

use moka::future::Cache;
use moka::policy::Expiry;

use crate::config::CacheSettings;
use crate::error::{Error, Result};

type Weigh<V> = fn(&V) -> usize;
type Lifetime<V> = fn(&V) -> Option<Duration>;

struct ValueExpiry<V>(Lifetime<V>, Duration);

impl<K, V> Expiry<K, V> for ValueExpiry<V> {
    fn expire_after_create(&self, _: &K, value: &V, _: std::time::Instant) -> Option<Duration> {
        Some((self.0)(value).map_or(self.1, |limit| limit.min(self.1)))
    }

    fn expire_after_update(
        &self,
        key: &K,
        value: &V,
        now: std::time::Instant,
        _: Option<Duration>,
    ) -> Option<Duration> {
        self.expire_after_create(key, value, now)
    }
}

/// A cache that may be disabled, in which case it allocates nothing.
#[derive(Clone)]
pub struct Bounded<K, V> {
    inner: Option<Cache<K, V>>,
}

impl<K, V> Bounded<K, V>
where
    K: Hash + Eq + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    pub fn new(settings: CacheSettings, weigh: Weigh<V>) -> Self {
        Self::build(settings, weigh, None)
    }

    /// `lifetime` may shorten, never extend, the configured TTL per value.
    pub fn with_lifetime(settings: CacheSettings, weigh: Weigh<V>, lifetime: Lifetime<V>) -> Self {
        Self::build(settings, weigh, Some(lifetime))
    }

    fn build(settings: CacheSettings, weigh: Weigh<V>, lifetime: Option<Lifetime<V>>) -> Self {
        if settings.capacity == 0 || settings.ttl_seconds == 0 {
            return Self { inner: None };
        }
        let ttl = Duration::from_secs(settings.ttl_seconds);
        let mut builder = Cache::builder();
        builder = if settings.memory_budget_bytes == 0 {
            builder.max_capacity(settings.capacity)
        } else {
            // Charging at least budget/capacity per entry enforces both the
            // entry limit and the byte budget with one weighted bound.
            let floor = (settings.memory_budget_bytes / settings.capacity).max(1);
            builder
                .max_capacity(settings.memory_budget_bytes)
                .weigher(move |_: &K, v: &V| {
                    u32::try_from((weigh(v) as u64).max(floor)).unwrap_or(u32::MAX)
                })
        };
        if settings.idle_seconds > 0 {
            builder = builder.time_to_idle(Duration::from_secs(settings.idle_seconds));
        }
        builder = match lifetime {
            Some(lifetime) => builder.expire_after(ValueExpiry(lifetime, ttl)),
            None => builder.time_to_live(ttl),
        };
        Self {
            inner: Some(builder.build()),
        }
    }

    pub async fn get(&self, key: &K) -> Option<V> {
        self.inner.as_ref()?.get(key).await
    }

    pub async fn insert(&self, key: K, value: V) {
        if let Some(cache) = &self.inner {
            cache.insert(key, value).await;
        }
    }

    pub async fn invalidate(&self, key: &K) {
        if let Some(cache) = &self.inner {
            cache.invalidate(key).await;
        }
    }

    pub fn clear(&self) {
        if let Some(cache) = &self.inner {
            cache.invalidate_all();
        }
    }

    // Async and for diagnostics; an `is_empty` would have no caller.
    #[allow(clippy::len_without_is_empty)]
    /// Entry count after pending maintenance.
    pub async fn len(&self) -> u64 {
        match &self.inner {
            Some(cache) => {
                cache.run_pending_tasks().await;
                cache.entry_count()
            }
            None => 0,
        }
    }

    /// Returns the cached value or runs `init` once for all concurrent callers.
    /// Failures are shared with the waiting callers but not cached.
    pub async fn get_or_try(&self, key: K, init: impl Future<Output = Result<V>>) -> Result<V> {
        match &self.inner {
            Some(cache) => cache
                .try_get_with(key, init)
                .await
                .map_err(|e: Arc<Error>| (*e).clone()),
            None => init.await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn concurrent_loads_run_once() {
        let cache: Bounded<u8, u8> = Bounded::new(CacheSettings::new(60, 4), |_| 1);
        let calls = AtomicUsize::new(0);
        let load = || {
            cache.get_or_try(1, async {
                calls.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(20)).await;
                Ok(7)
            })
        };
        let (a, b, c) = tokio::join!(load(), load(), load());
        assert_eq!((a.unwrap(), b.unwrap(), c.unwrap()), (7, 7, 7));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn failures_are_not_cached_and_disabled_cache_stores_nothing() {
        let cache: Bounded<u8, u8> = Bounded::new(CacheSettings::new(60, 4), |_| 1);
        assert!(
            cache
                .get_or_try(1, async { Err(Error::Timeout) })
                .await
                .is_err()
        );
        assert_eq!(cache.get_or_try(1, async { Ok(2) }).await.unwrap(), 2);

        let off: Bounded<u8, u8> = Bounded::new(CacheSettings::new(60, 0), |_| 1);
        off.insert(1, 1).await;
        assert_eq!(off.get(&1).await, None);
    }

    #[tokio::test]
    async fn memory_budget_bounds_entries() {
        let settings = CacheSettings {
            memory_budget_bytes: 100,
            ..CacheSettings::new(60, 1000)
        };
        let cache: Bounded<u32, u32> = Bounded::new(settings, |_| 25);
        for i in 0..50 {
            cache.insert(i, i).await;
        }
        assert!(cache.len().await <= 4);
    }
}
