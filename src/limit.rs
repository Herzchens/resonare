//! Request paces, one per provider and optionally one for all of them
//! together: a short burst, then a steady rate, and silence while a provider
//! has asked for it. Nothing runs in the background.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

use crate::config::RequestRates;
use crate::types::ProviderId;

/// The longest pause taken from a `Retry-After`.
const LONGEST_HOLD: Duration = Duration::from_secs(300);

#[derive(Debug, Default, Clone, Copy)]
struct Turns {
    /// When it would be idle again if requests came evenly.
    busy_until: Option<Instant>,
    held_until: Option<Instant>,
}

impl Turns {
    fn hold_left(&self, now: Instant) -> Option<Duration> {
        self.held_until
            .and_then(|until| until.checked_duration_since(now))
            .filter(|left| !left.is_zero())
    }
}

/// Turns at a steady rate after a burst of one second's worth.
#[derive(Debug, Default)]
struct Pace {
    /// Requests a second; zero is no limit.
    rate: u32,
    /// Whoever holds it is the next to get a turn; the others wait in line.
    line: tokio::sync::Mutex<()>,
    turns: Mutex<Turns>,
}

impl Pace {
    fn new(rate: u32) -> Self {
        Self {
            rate,
            ..Self::default()
        }
    }

    fn turns(&self) -> MutexGuard<'_, Turns> {
        self.turns.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Time left on a hold, if one is in place.
    fn held(&self) -> Option<Duration> {
        self.turns().hold_left(Instant::now())
    }

    /// Waits in line until a turn is free. It stays free for as long as the
    /// place in line is kept, and is used up by [`take`](Self::take) alone.
    async fn wait(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        if self.rate == 0 {
            return None;
        }
        let place = self.line.lock().await;
        let spread = Duration::from_secs(1) / self.rate * (self.rate - 1);
        let busy = self.turns().busy_until;
        if let Some(free) = busy.and_then(|busy| busy.checked_sub(spread)) {
            tokio::time::sleep_until(free).await;
        }
        Some(place)
    }

    fn take(&self) {
        if self.rate > 0 {
            let mut turns = self.turns();
            let now = Instant::now();
            let from = turns.busy_until.map_or(now, |busy| busy.max(now));
            turns.busy_until = Some(from + Duration::from_secs(1) / self.rate);
        }
    }
}

#[derive(Debug)]
pub(crate) struct Limiter {
    providers: [Pace; ProviderId::EVERY.len()],
    together: Pace,
}

impl Limiter {
    pub fn new(rates: &RequestRates) -> Self {
        Self {
            providers: ProviderId::EVERY.map(|id| Pace::new(rates.of(id))),
            together: Pace::new(rates.together),
        }
    }

    fn pace(&self, id: ProviderId) -> &Pace {
        &self.providers[id as usize]
    }

    /// Waits for a turn. `Err` carries the time left on a hold, during which
    /// nothing may be sent. A wait that is abandoned uses no turn.
    pub async fn turn(&self, id: ProviderId) -> Result<(), Duration> {
        let own = self.pace(id);
        let refused = || own.held().map_or(Ok(()), Err);
        refused()?;
        // The provider's first, so that one waiting for its own turn keeps
        // nobody from the shared ones. Both are taken at the moment the
        // request goes out, which keeps the distance either of them asks for.
        let _own = own.wait().await;
        refused()?;
        let _shared = self.together.wait().await;
        refused()?;
        own.take();
        self.together.take();
        Ok(())
    }

    /// Time left on a hold, if one is in place.
    pub fn held(&self, id: ProviderId) -> Option<Duration> {
        self.pace(id).held()
    }

    pub fn hold(&self, id: ProviderId, requested: Duration) {
        let mut turns = self.pace(id).turns();
        // `None` is the least: a longer hold already in place stays.
        turns.held_until = turns
            .held_until
            .max(Some(Instant::now() + requested.min(LONGEST_HOLD)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: ProviderId = ProviderId::YouTube;
    const B: ProviderId = ProviderId::Bilibili;
    const BURST: u32 = 10;
    const INTERVAL: Duration = Duration::from_millis(100);

    /// A and B at ten a second each, and all of them at `together`.
    fn limiter(together: u32) -> Limiter {
        Limiter::new(&RequestRates {
            providers: [(A, BURST), (B, BURST)].into(),
            together,
        })
    }

    #[tokio::test(start_paused = true)]
    async fn a_shorter_hold_does_not_cut_a_longer_one() {
        let limiter = limiter(0);
        limiter.hold(A, Duration::from_secs(60));
        limiter.hold(A, Duration::from_secs(1));
        assert!(limiter.turn(A).await.unwrap_err() > Duration::from_secs(50));
    }

    #[tokio::test(start_paused = true)]
    async fn an_abandoned_wait_gives_its_turn_back() {
        let limiter = limiter(0);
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
        let limiter = std::sync::Arc::new(limiter(0));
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
        let limiter = limiter(0);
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
        let limiter = limiter(0);
        limiter.hold(A, Duration::from_secs(30));
        assert_eq!(limiter.turn(A).await, Err(Duration::from_secs(30)));
        limiter.turn(B).await.unwrap();
        tokio::time::advance(Duration::from_secs(30)).await;
        limiter.turn(A).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn only_youtube_is_paced_by_default() {
        let limiter = Limiter::new(&RequestRates::default());
        let start = Instant::now();
        for id in ProviderId::EVERY {
            if matches!(id, ProviderId::YouTube | ProviderId::YouTubeMusic) {
                continue;
            }
            for _ in 0..1000 {
                limiter.turn(id).await.unwrap();
            }
        }
        assert_eq!(start.elapsed(), Duration::ZERO);
        for _ in 0..=BURST {
            limiter.turn(ProviderId::YouTube).await.unwrap();
        }
        assert_eq!(start.elapsed(), INTERVAL);
    }

    #[tokio::test(start_paused = true)]
    async fn each_provider_has_its_own_rate() {
        let limiter = Limiter::new(&RequestRates {
            providers: [(A, 1), (B, 4)].into(),
            together: 0,
        });
        let start = Instant::now();
        for _ in 0..8 {
            limiter.turn(B).await.unwrap();
        }
        assert_eq!(start.elapsed(), Duration::from_secs(1));
        for _ in 0..3 {
            limiter.turn(A).await.unwrap();
        }
        assert_eq!(start.elapsed(), Duration::from_secs(3));
    }

    #[tokio::test(start_paused = true)]
    async fn the_rate_for_all_spaces_unpaced_providers_too() {
        let limiter = Limiter::new(&RequestRates {
            providers: [(A, BURST)].into(),
            together: 2,
        });
        let start = Instant::now();
        limiter.turn(A).await.unwrap();
        limiter.turn(B).await.unwrap();
        assert_eq!(start.elapsed(), Duration::ZERO);
        limiter.turn(ProviderId::Direct).await.unwrap();
        assert_eq!(start.elapsed(), Duration::from_millis(500));
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_abandoned_for_the_shared_rate_returns_both_turns() {
        let limiter = limiter(1);
        limiter.turn(A).await.unwrap();
        for _ in 0..50 {
            assert!(
                tokio::time::timeout(Duration::from_millis(1), limiter.turn(A))
                    .await
                    .is_err()
            );
        }
        let start = Instant::now();
        limiter.turn(A).await.unwrap();
        assert!(
            start.elapsed() <= Duration::from_secs(1),
            "{:?}",
            start.elapsed()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_provider_without_a_rate_still_obeys_a_hold() {
        let limiter = Limiter::new(&RequestRates::default());
        limiter.hold(B, Duration::from_secs(30));
        assert_eq!(limiter.turn(B).await, Err(Duration::from_secs(30)));
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_for_the_shared_rate_does_not_bring_requests_closer() {
        let limiter = std::sync::Arc::new(Limiter::new(&RequestRates {
            providers: [(A, 1)].into(),
            together: 2,
        }));
        for _ in 0..4 {
            let limiter = limiter.clone();
            tokio::spawn(async move { limiter.turn(B).await });
        }
        tokio::task::yield_now().await;
        let asked = [(); 2].map(|()| {
            let limiter = limiter.clone();
            tokio::spawn(async move {
                limiter.turn(A).await.unwrap();
                Instant::now()
            })
        });
        let mut sent = Vec::new();
        for request in asked {
            sent.push(request.await.unwrap());
        }
        assert!(sent[1] - sent[0] >= Duration::from_secs(1), "{sent:?}");
    }
}
