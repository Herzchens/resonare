//! Process counters: a fixed slot per provider and per cache, so nothing grows
//! with traffic and no label comes from user input.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::types::ProviderId;

#[derive(Debug, Default)]
pub(crate) struct Counter(AtomicU64);

impl Counter {
    pub fn add(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }

    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

#[derive(Debug, Default)]
pub(crate) struct Slot {
    pub requests: Counter,
    pub rejected: Counter,
    pub throttled: Counter,
    pub unreachable: Counter,
}

/// HTTP traffic of every provider sharing one client.
#[derive(Debug, Default)]
pub(crate) struct Traffic([Slot; ProviderId::EVERY.len()]);

impl Traffic {
    pub fn slot(&self, id: ProviderId) -> &Slot {
        // The discriminants index `EVERY`, which a test pins.
        &self.0[id as usize]
    }

    pub fn snapshot(&self, id: ProviderId) -> RequestCounts {
        let slot = self.slot(id);
        RequestCounts {
            requests: slot.requests.get(),
            rejected: slot.rejected.get(),
            throttled: slot.throttled.get(),
            unreachable: slot.unreachable.get(),
        }
    }
}

/// HTTP traffic of one provider.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RequestCounts {
    /// Requests sent.
    pub requests: u64,
    /// Answered with a status other than success.
    pub rejected: u64,
    /// Of those, refused for asking too often.
    pub throttled: u64,
    /// No answer: transport failure or timeout.
    pub unreachable: u64,
}

/// Lookups of one cache and how many had to be loaded.
#[derive(Debug, Default)]
pub(crate) struct Lookups {
    pub total: Counter,
    pub loaded: Counter,
}

impl Lookups {
    pub fn snapshot(&self) -> CacheCounts {
        CacheCounts {
            lookups: self.total.get(),
            loads: self.loaded.get(),
        }
    }
}

/// Use of one cache.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct CacheCounts {
    /// Times it was asked.
    pub lookups: u64,
    /// Of those, times it did not have the answer.
    pub loads: u64,
}

/// A point in time view of the counters.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Metrics {
    /// Providers that have sent something.
    pub providers: Vec<(ProviderId, RequestCounts)>,
    /// The cache of text queries.
    pub search: CacheCounts,
    /// The cache of tracks.
    pub metadata: CacheCounts,
    /// The cache of audio addresses.
    pub stream: CacheCounts,
}

impl std::fmt::Display for Metrics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (id, c) in &self.providers {
            write!(
                f,
                "{}={}/{}/{}/{} ",
                id.key(),
                c.requests,
                c.rejected,
                c.throttled,
                c.unreachable
            )?;
        }
        write!(
            f,
            "cache search={}/{} metadata={}/{} stream={}/{}",
            self.search.loads,
            self.search.lookups,
            self.metadata.loads,
            self.metadata.lookups,
            self.stream.loads,
            self.stream.lookups
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_provider_has_its_own_slot() {
        for (index, id) in ProviderId::EVERY.iter().enumerate() {
            assert_eq!(*id as usize, index);
        }
    }
}
