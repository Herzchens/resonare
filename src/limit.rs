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

#[derive(Debug, Default)]
pub(crate) struct Limiter([Mutex<Pace>; ProviderId::ALL.len()]);

impl Limiter {
    fn pace(&self, id: ProviderId) -> std::sync::MutexGuard<'_, Pace> {
        self.0[id as usize]
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits for a turn. `Err` carries the time left on a hold, during which
    /// nothing may be sent.
    pub async fn turn(&self, id: ProviderId) -> Result<(), Duration> {
        let wait = {
            let mut pace = self.pace(id);
            let now = Instant::now();
            if let Some(left) = pace
                .held_until
                .and_then(|until| until.checked_duration_since(now))
                .filter(|left| !left.is_zero())
            {
                return Err(left);
            }
            let from = pace.busy_until.map_or(now, |busy| busy.max(now));
            pace.busy_until = Some(from + INTERVAL);
            from.saturating_duration_since(now)
                .saturating_sub(INTERVAL * (BURST - 1))
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        Ok(())
    }

    pub fn hold(&self, id: ProviderId, requested: Duration) {
        self.pace(id).held_until = Some(Instant::now() + requested.min(LONGEST_HOLD));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: ProviderId = ProviderId::YouTube;
    const B: ProviderId = ProviderId::Bilibili;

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
