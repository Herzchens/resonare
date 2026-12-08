//! A shared request pace per provider: a short burst, then a steady rate, and
//! silence while a provider has asked for it. Nothing runs in the background.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

use crate::types::ProviderId;

/// Ten requests a second per provider after a burst of the same size, well
/// above what playback needs and below what a runaway loop would send.
const INTERVAL: Duration = Duration::from_millis(100);
const BURST: u32 = 10;
/// The longest pause taken from a `Retry-After`.
const LONGEST_HOLD: Duration = Duration::from_secs(300);

#[derive(Debug, Default, Clone, Copy)]
struct Pace {
    /// When the provider would be idle again if requests came evenly.
    busy_until: Option<Instant>,
    held_until: Option<Instant>,
}

impl Pace {
    fn hold_left(&self, now: Instant) -> Option<Duration> {
        self.held_until
            .and_then(|until| until.checked_duration_since(now))
            .filter(|left| !left.is_zero())
    }
}

/// A turn that was waited for and not yet taken.
struct Reserved<'a> {
    limiter: &'a Limiter,
    id: ProviderId,
    used: bool,
}

impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        if !self.used {
            let mut pace = self.limiter.pace(self.id);
            pace.busy_until = pace.busy_until.and_then(|busy| busy.checked_sub(INTERVAL));
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Limiter([Mutex<Pace>; ProviderId::ALL.len()]);

impl Limiter {
    fn pace(&self, id: ProviderId) -> std::sync::MutexGuard<'_, Pace> {
        self.0[id as usize]
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits for a turn. `Err` carries the time left on a hold, during which
    /// nothing may be sent. A wait that is abandoned gives its turn back.
    pub async fn turn(&self, id: ProviderId) -> Result<(), Duration> {
        let wait = {
            let mut pace = self.pace(id);
            let now = Instant::now();
            if let Some(left) = pace.hold_left(now) {
                return Err(left);
            }
            let from = pace.busy_until.map_or(now, |busy| busy.max(now));
            pace.busy_until = Some(from + INTERVAL);
            from.saturating_duration_since(now)
                .saturating_sub(INTERVAL * (BURST - 1))
        };
        if wait.is_zero() {
            return Ok(());
        }
        let mut reserved = Reserved {
            limiter: self,
            id,
            used: false,
        };
        tokio::time::sleep(wait).await;
        // Another request may have been told to back off meanwhile.
        if let Some(left) = self.pace(id).hold_left(Instant::now()) {
            return Err(left);
        }
        reserved.used = true;
        Ok(())
    }

    /// Time left on a hold, if one is in place.
    pub fn held(&self, id: ProviderId) -> Option<Duration> {
        self.pace(id).hold_left(Instant::now())
    }

    pub fn hold(&self, id: ProviderId, requested: Duration) {
        let mut pace = self.pace(id);
        // `None` is the least: a longer hold already in place stays.
        pace.held_until = pace
            .held_until
            .max(Some(Instant::now() + requested.min(LONGEST_HOLD)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: ProviderId = ProviderId::YouTube;
    const B: ProviderId = ProviderId::Bilibili;

    #[tokio::test(start_paused = true)]
    async fn a_shorter_hold_does_not_cut_a_longer_one() {
        let limiter = Limiter::default();
        limiter.hold(A, Duration::from_secs(60));
        limiter.hold(A, Duration::from_secs(1));
        assert!(limiter.turn(A).await.unwrap_err() > Duration::from_secs(50));
    }

    #[tokio::test(start_paused = true)]
    async fn an_abandoned_wait_gives_its_turn_back() {
        let limiter = Limiter::default();
        for _ in 0..BURST {
            limiter.turn(A).await.unwrap();
        }
        for _ in 0..50 {
            assert!(
                tokio::time::timeout(Duration::from_millis(1), limiter.turn(A))
                    .await
                    .is_err()
            );
        }
        let start = Instant::now();
        limiter.turn(A).await.unwrap();
        assert!(start.elapsed() <= INTERVAL, "{:?}", start.elapsed());
    }

    #[tokio::test(start_paused = true)]
    async fn a_hold_placed_during_a_wait_is_obeyed() {
        let limiter = std::sync::Arc::new(Limiter::default());
        for _ in 0..BURST {
            limiter.turn(A).await.unwrap();
        }
        let waiting = limiter.clone();
        let waiting = tokio::spawn(async move { waiting.turn(A).await });
        tokio::task::yield_now().await;
        limiter.hold(A, Duration::from_secs(30));
        assert!(waiting.await.unwrap().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_passes_and_the_rest_is_spaced() {
        let limiter = Limiter::default();
        let start = Instant::now();
        for _ in 0..BURST {
            limiter.turn(A).await.unwrap();
        }
        assert_eq!(start.elapsed(), Duration::ZERO);
        limiter.turn(A).await.unwrap();
        limiter.turn(A).await.unwrap();
        assert_eq!(start.elapsed(), INTERVAL * 2);
        // Another provider is not slowed.
        limiter.turn(B).await.unwrap();
        assert_eq!(start.elapsed(), INTERVAL * 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_hold_refuses_only_its_provider_until_it_ends() {
        let limiter = Limiter::default();
        limiter.hold(A, Duration::from_secs(30));
        assert_eq!(limiter.turn(A).await, Err(Duration::from_secs(30)));
        limiter.turn(B).await.unwrap();
        tokio::time::advance(Duration::from_secs(30)).await;
        limiter.turn(A).await.unwrap();
    }
}
