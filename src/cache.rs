//! Bounded caches with TTL, idle expiry, a memory budget and singleflight.
//!
//! They hold a thousand entries at most and are asked a few times per track,
//! so each is one map behind a lock. An empty one owns no heap, and `sweep`
//! returns that of what has expired.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

#[cfg(any(feature = "youtube", feature = "bilibili", feature = "soundcloud"))]
use serde_json::Value;

use crate::config::CacheSettings;
use crate::error::Result;

type Weigh<K, V> = fn(&K, &V) -> usize;
type Lifetime<V> = fn(&V) -> Option<Duration>;

/// A cache that may be disabled, in which case it stores nothing.
pub struct Bounded<K, V> {
    limits: Option<Limits<K, V>>,
    state: Mutex<State<K, V>>,
}

struct Limits<K, V> {
    ttl: Duration,
    idle: Option<Duration>,
    /// What all entries may weigh together.
    weight: u64,
    /// The least one entry is charged. With a memory budget it is the share of
    /// one entry, so that the one bound enforces the entry limit as well.
    floor: u64,
    weigh: Option<Weigh<K, V>>,
    lifetime: Option<Lifetime<V>>,
}

struct State<K, V> {
    entries: HashMap<K, Entry<V>>,
    weight: u64,
    /// Counts uses, to tell which entry was used last.
    uses: u64,
    loading: HashMap<K, Arc<Load<V>>>,
}

struct Entry<V> {
    value: V,
    weight: u64,
    expires: Instant,
    used: Instant,
    last_use: u64,
}

/// One load for all who asked meanwhile: the holder of the lock runs it, and
/// the others find its result there.
type Load<V> = tokio::sync::Mutex<Option<Result<V>>>;

impl<V> Entry<V> {
    fn is_over(&self, now: Instant, idle: Option<Duration>) -> bool {
        now >= self.expires || idle.is_some_and(|idle| now >= self.used + idle)
    }
}

impl<K: Hash + Eq + Clone, V> State<K, V> {
    fn remove(&mut self, key: &K) {
        if let Some(entry) = self.entries.remove(key) {
            self.weight -= entry.weight;
        }
    }

    fn sweep(&mut self, now: Instant, idle: Option<Duration>) {
        let mut weight = 0;
        self.entries.retain(|_, entry| {
            let keep = !entry.is_over(now, idle);
            weight += if keep { entry.weight } else { 0 };
            keep
        });
        self.weight = weight;
    }
}

impl<K, V> Bounded<K, V>
where
    K: Hash + Eq + Clone,
    V: Clone,
{
    pub fn new(settings: CacheSettings, weigh: Weigh<K, V>) -> Self {
        Self::build(settings, weigh, None)
    }

    /// `lifetime` may shorten, never extend, the configured TTL per value.
    pub fn with_lifetime(
        settings: CacheSettings,
        weigh: Weigh<K, V>,
        lifetime: Lifetime<V>,
    ) -> Self {
        Self::build(settings, weigh, Some(lifetime))
    }

    fn build(settings: CacheSettings, weigh: Weigh<K, V>, lifetime: Option<Lifetime<V>>) -> Self {
        let budget = settings.memory_budget_bytes;
        let limits = (settings.capacity > 0 && settings.ttl_seconds > 0).then(|| Limits {
            ttl: Duration::from_secs(settings.ttl_seconds),
            idle: (settings.idle_seconds > 0).then(|| Duration::from_secs(settings.idle_seconds)),
            weight: if budget == 0 {
                settings.capacity
            } else {
                budget
            },
            floor: (budget / settings.capacity).max(1),
            weigh: (budget > 0).then_some(weigh),
            lifetime,
        });
        Self {
            limits,
            state: Mutex::new(State {
                entries: HashMap::new(),
                weight: 0,
                uses: 0,
                loading: HashMap::new(),
            }),
        }
    }

    fn state(&self) -> MutexGuard<'_, State<K, V>> {
        // No code of a caller but `Hash`, `Eq` and `Clone` runs under the lock.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn get(&self, key: &K) -> Option<V> {
        let limits = self.limits.as_ref()?;
        Self::find(&mut self.state(), limits, key)
    }

    fn find(state: &mut State<K, V>, limits: &Limits<K, V>, key: &K) -> Option<V> {
        let now = Instant::now();
        if state.entries.get(key)?.is_over(now, limits.idle) {
            state.remove(key);
            return None;
        }
        state.uses += 1;
        let entry = state.entries.get_mut(key)?;
        entry.used = now;
        entry.last_use = state.uses;
        Some(entry.value.clone())
    }

    pub fn insert(&self, key: K, value: V) {
        let Some(limits) = &self.limits else { return };
        let weight = limits
            .weigh
            .map_or(1, |weigh| (weigh(&key, &value) as u64).max(limits.floor));
        let life = limits
            .lifetime
            .and_then(|lifetime| lifetime(&value))
            .map_or(limits.ttl, |life| life.min(limits.ttl));
        let now = Instant::now();
        let mut state = self.state();
        state.remove(&key);
        if weight > limits.weight || life.is_zero() {
            return;
        }
        if state.weight + weight > limits.weight {
            state.sweep(now, limits.idle);
        }
        while state.weight + weight > limits.weight {
            let oldest = state.entries.iter().min_by_key(|(_, e)| e.last_use);
            let Some(oldest) = oldest.map(|(key, _)| key.clone()) else {
                break;
            };
            state.remove(&oldest);
        }
        state.uses += 1;
        state.weight += weight;
        let entry = Entry {
            value,
            weight,
            expires: now + life,
            used: now,
            last_use: state.uses,
        };
        state.entries.insert(key, entry);
    }

    /// Gives the value away, for one that is good for a single use.
    #[cfg(any(
        feature = "archive",
        feature = "audius",
        feature = "bandcamp",
        feature = "facebook",
        feature = "gdrive",
        feature = "hearthis",
        feature = "jamendo",
        feature = "niconico",
        feature = "qqmusic",
        feature = "soundcloud",
        feature = "tiktok",
        feature = "youtube"
    ))]
    pub fn take(&self, key: &K) -> Option<V> {
        let value = self.get(key);
        self.invalidate(key);
        value
    }

    pub fn invalidate(&self, key: &K) {
        self.state().remove(key);
    }

    pub fn clear(&self) {
        let mut state = self.state();
        state.entries = HashMap::new();
        state.weight = 0;
    }

    /// Drops what has expired, and gives its room back.
    pub fn sweep(&self) {
        let Some(limits) = &self.limits else { return };
        let mut state = self.state();
        state.sweep(Instant::now(), limits.idle);
        state.entries.shrink_to_fit();
        state.loading.shrink_to_fit();
    }

    /// How many entries have not expired.
    pub fn len(&self) -> u64 {
        self.sweep();
        self.state().entries.len() as u64
    }

    /// Returns the cached value or runs `init` once for all concurrent callers.
    /// Failures are shared with the waiting callers but not cached. When the
    /// caller that runs its `init` goes away, a waiting one runs its own.
    pub async fn get_or_try(&self, key: K, init: impl Future<Output = Result<V>>) -> Result<V> {
        let Some(limits) = &self.limits else {
            return init.await;
        };
        let load = {
            let mut state = self.state();
            if let Some(value) = Self::find(&mut state, limits, &key) {
                return Ok(value);
            }
            state.loading.entry(key.clone()).or_default().clone()
        };
        let asked = Asked {
            cache: self,
            key,
            load,
        };
        let mut result = asked.load.lock().await;
        if let Some(result) = &*result {
            return result.clone();
        }
        let loaded = init.await;
        if let Ok(value) = &loaded {
            self.insert(asked.key.clone(), value.clone());
        }
        // Whoever asks from here on finds the value, or loads anew.
        asked.finish();
        *result = Some(loaded.clone());
        loaded
    }
}

/// What it takes to play the tracks that were described and not yet played, so
/// that a link is looked up once and not twice. Each is good for one use: who
/// asks again found that it did not work.
#[cfg(any(
    feature = "archive",
    feature = "audius",
    feature = "bandcamp",
    feature = "facebook",
    feature = "gdrive",
    feature = "hearthis",
    feature = "jamendo",
    feature = "niconico",
    feature = "qqmusic",
    feature = "tiktok"
))]
pub struct Described<T>(Bounded<String, T>);

#[cfg(any(
    feature = "archive",
    feature = "audius",
    feature = "bandcamp",
    feature = "facebook",
    feature = "gdrive",
    feature = "hearthis",
    feature = "jamendo",
    feature = "niconico",
    feature = "qqmusic",
    feature = "tiktok"
))]
impl<T: Clone> Described<T> {
    pub fn new() -> Self {
        Self(Bounded::new(CacheSettings::new(120, 32), |_, _| 1))
    }

    /// Keeps `found` for the track. What cannot be played is not kept: it is
    /// looked up again, and says why then.
    pub fn keep(&self, id: &str, found: Result<T>) {
        if let Ok(found) = found {
            self.0.insert(id.to_owned(), found);
        }
    }

    pub fn take(&self, id: &str) -> Option<T> {
        self.0.take(&id.to_owned())
    }

    pub fn sweep(&self) {
        self.0.sweep();
    }
}

/// A caller of `get_or_try`. The last one to leave takes the load along, which
/// is still there when every caller was cancelled.
struct Asked<'a, K: Hash + Eq, V> {
    cache: &'a Bounded<K, V>,
    key: K,
    load: Arc<Load<V>>,
}

impl<K: Hash + Eq, V> Asked<'_, K, V> {
    fn forget_if(&self, over: impl FnOnce(&Arc<Load<V>>) -> bool) {
        let state = self.cache.state.lock();
        let loading = &mut state.unwrap_or_else(PoisonError::into_inner).loading;
        if loading
            .get(&self.key)
            .is_some_and(|load| Arc::ptr_eq(load, &self.load) && over(load))
        {
            loading.remove(&self.key);
        }
    }

    fn finish(&self) {
        self.forget_if(|_| true);
    }
}

impl<K: Hash + Eq, V> Drop for Asked<'_, K, V> {
    fn drop(&mut self) {
        // The map's and this one. New ones are only made under the lock.
        self.forget_if(|load| Arc::strong_count(load) <= 2);
    }
}

/// Approximate heap footprint of parsed JSON.
#[cfg(any(feature = "youtube", feature = "bilibili", feature = "soundcloud"))]
pub fn json_weight(value: &Value) -> usize {
    size_of::<Value>()
        + match value {
            Value::String(text) => text.len(),
            Value::Array(items) => items.iter().map(json_weight).sum(),
            Value::Object(fields) => fields
                .iter()
                .map(|(name, value)| size_of::<String>() + name.len() + json_weight(value))
                .sum(),
            _ => 0,
        }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn small(ttl: u64, capacity: u64) -> Bounded<u32, u32> {
        Bounded::new(CacheSettings::new(ttl, capacity), |_, _| 1)
    }

    #[tokio::test]
    async fn concurrent_loads_run_once() {
        let cache = small(60, 4);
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
        assert!(cache.state().loading.is_empty());
    }

    #[tokio::test]
    async fn a_failure_is_shared_by_those_who_wait_and_not_cached() {
        let cache = small(60, 4);
        let calls = AtomicUsize::new(0);
        let load = || {
            cache.get_or_try(1, async {
                calls.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(5)).await;
                Err(Error::Timeout)
            })
        };
        let (a, b) = tokio::join!(load(), load());
        assert!(a.is_err() && b.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(cache.get_or_try(1, async { Ok(2) }).await.unwrap(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_load_that_is_given_up_passes_to_one_who_waits() {
        let cache = small(60, 4);
        let first = tokio::time::timeout(
            Duration::from_millis(10),
            cache.get_or_try(1, std::future::pending()),
        );
        let second = cache.get_or_try(1, async { Ok(5) });
        let (first, second) = tokio::join!(first, second);
        assert!(first.is_err());
        assert_eq!(second.unwrap(), 5);

        // With nobody waiting it leaves nothing behind.
        let alone = cache.get_or_try(2, std::future::pending());
        let gone = tokio::time::timeout(Duration::from_millis(10), alone).await;
        assert!(gone.is_err());
        assert!(cache.state().loading.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn entries_expire_by_age_by_disuse_and_by_their_own_lifetime() {
        let settings = CacheSettings {
            idle_seconds: 10,
            ..CacheSettings::new(25, 8)
        };
        // A value is its own lifetime in seconds.
        let cache: Bounded<u32, u32> = Bounded::with_lifetime(
            settings,
            |_, _| 1,
            |v| Some(Duration::from_secs((*v).into())),
        );
        let after = |s| tokio::time::advance(Duration::from_secs(s));
        for (key, life) in [(1, 100), (2, 5), (3, 100), (4, 0)] {
            cache.insert(key, life);
        }
        assert_eq!(cache.get(&4), None);
        after(5).await;
        assert_eq!((cache.get(&1), cache.get(&2)), (Some(100), None));
        after(9).await;
        // Used nine seconds ago, and fourteen.
        assert_eq!((cache.get(&1), cache.get(&3)), (Some(100), None));
        after(9).await;
        assert_eq!(cache.get(&1), Some(100));
        // Older than any may get, however much it is used.
        after(2).await;
        assert_eq!(cache.get(&1), None);
        assert_eq!(cache.state().weight, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_sweep_gives_the_room_of_expired_entries_back() {
        let cache = small(60, 1000);
        assert_eq!(cache.state().entries.capacity(), 0);
        (0..500).for_each(|i| cache.insert(i, i));
        tokio::time::advance(Duration::from_secs(30)).await;
        cache.insert(500, 7);
        tokio::time::advance(Duration::from_secs(30)).await;
        cache.sweep();
        assert_eq!(cache.get(&500), Some(7));
        assert!(cache.state().entries.capacity() < 10);
        tokio::time::advance(Duration::from_secs(30)).await;
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.state().entries.capacity(), 0);
        assert_eq!(cache.state().weight, 0);
    }

    #[test]
    fn the_entry_used_longest_ago_makes_room() {
        let cache = small(60, 3);
        (1..=3).for_each(|i| cache.insert(i, i));
        assert_eq!(cache.get(&1), Some(1));
        cache.insert(4, 4);
        assert_eq!(cache.get(&2), None);
        assert_eq!(cache.len(), 3);
        // One that is replaced makes its own room.
        cache.insert(4, 5);
        assert_eq!((cache.get(&4), cache.len()), (Some(5), 3));
        cache.invalidate(&4);
        assert_eq!((cache.get(&4), cache.len()), (None, 2));
        cache.clear();
        assert_eq!(cache.len(), 0);
    }

    #[tokio::test]
    async fn a_disabled_cache_stores_nothing() {
        for off in [small(60, 0), small(0, 4)] {
            off.insert(1, 1);
            assert_eq!(off.get(&1), None);
            assert_eq!(off.get_or_try(1, async { Ok(2) }).await.unwrap(), 2);
            assert_eq!(off.len(), 0);
        }
    }

    #[test]
    fn a_memory_budget_bounds_entries_by_weight_and_number() {
        let settings = CacheSettings {
            memory_budget_bytes: 100,
            ..CacheSettings::new(60, 10)
        };
        // A value is its own weight; none counts less than a tenth of all.
        let cache: Bounded<u32, u32> = Bounded::new(settings, |_, v| *v as usize);
        (0..50).for_each(|i| cache.insert(i, 25));
        assert_eq!(cache.len(), 4);
        (0..50).for_each(|i| cache.insert(i, 1));
        assert_eq!(cache.len(), 10);
        // Too heavy for the whole budget: the rest stays.
        cache.insert(99, 101);
        assert_eq!((cache.get(&99), cache.len()), (None, 10));
    }
}
