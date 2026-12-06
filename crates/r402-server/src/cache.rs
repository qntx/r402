//! The single-value `/supported` cache.

use std::future::Future;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard};

use r402_core::error::{Fault, FaultKind};
use r402_core::time::{Clock, Sleeper, UnixTime};
use r402_core::wire::SupportedResponse;
use tokio::sync::Notify;

use crate::{CacheConfig, FacilitatorPort};

/// One fetched `/supported` value.
#[derive(Clone, Debug)]
pub(crate) struct Snapshot {
    /// The fetched value.
    pub(crate) value: SupportedResponse,
    /// When it was fetched.
    pub(crate) fetched_at: UnixTime,
    /// The cache generation.
    pub(crate) generation: u64,
}

#[derive(Debug, Default)]
struct State {
    snapshot: Option<Snapshot>,
    refreshing: bool,
    invalidated: bool,
    next_generation: u64,
}

/// The single-flight cache of one `/supported` response.
pub(crate) struct SupportedCache {
    port: Arc<dyn FacilitatorPort>,
    clock: Arc<dyn Clock>,
    sleeper: Arc<dyn Sleeper>,
    config: CacheConfig,
    state: Mutex<State>,
    notify: Notify,
}

enum Decision {
    Ready(Snapshot),
    Refresh(Option<Snapshot>),
    Wait,
}

impl std::fmt::Debug for SupportedCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SupportedCache").finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) enum Either<L, R> {
    Left(L),
    Right(R),
}

pub(crate) async fn race<L: Future, R: Future>(left: L, right: R) -> Either<L::Output, R::Output> {
    let mut left = pin!(left);
    let mut right = pin!(right);
    std::future::poll_fn(|cx| {
        if let std::task::Poll::Ready(value) = left.as_mut().poll(cx) {
            return std::task::Poll::Ready(Either::Left(value));
        }
        right.as_mut().poll(cx).map(Either::Right)
    })
    .await
}

impl SupportedCache {
    /// A cache using `port`, time services and `config`.
    pub(crate) fn new(
        port: Arc<dyn FacilitatorPort>,
        clock: Arc<dyn Clock>,
        sleeper: Arc<dyn Sleeper>,
        config: CacheConfig,
    ) -> Self {
        Self {
            port,
            clock,
            sleeper,
            config,
            state: Mutex::new(State::default()),
            notify: Notify::new(),
        }
    }

    /// Marks the current value stale without discarding it.
    pub(crate) fn invalidate(&self) {
        lock(&self.state).invalidated = true;
    }

    /// Returns a usable snapshot, refreshing at most once at a time.
    #[allow(
        clippy::excessive_nesting,
        reason = "the cache decision state machine is clearer as one loop"
    )]
    pub(crate) async fn get(&self) -> Result<Snapshot, Fault> {
        loop {
            match self.decide() {
                Decision::Ready(snapshot) => return Ok(snapshot),
                Decision::Refresh(stale) => return self.refresh(stale).await,
                Decision::Wait => {
                    let completed = self.wait_for_refresh().await;
                    if !completed {
                        return Err(Fault::bare(FaultKind::Timeout));
                    }
                }
            }
        }
    }

    fn decide(&self) -> Decision {
        let mut state = lock(&self.state);
        let now = self.clock.now();
        let mut decision = None;
        if let Some(snapshot) = &state.snapshot {
            let age = now.saturating_since(snapshot.fetched_at);
            let fresh = !state.invalidated && age < self.config.ttl;
            let usable = age < self.config.max_stale;
            if fresh || (usable && state.refreshing) {
                decision = Some(Decision::Ready(snapshot.clone()));
            } else if usable {
                let stale = snapshot.clone();
                state.refreshing = true;
                decision = Some(Decision::Refresh(Some(stale)));
            }
        }
        let decision = decision.unwrap_or_else(|| {
            if state.refreshing {
                Decision::Wait
            } else {
                state.refreshing = true;
                Decision::Refresh(None)
            }
        });
        drop(state);
        decision
    }

    async fn wait_for_refresh(&self) -> bool {
        let notified = self.notify.notified();
        let mut notified = pin!(notified);
        notified.as_mut().enable();
        if !self.still_waiting() {
            return true;
        }
        let timeout = self.sleeper.sleep(self.config.wait);
        matches!(race(notified, timeout).await, Either::Left(()))
    }

    fn still_waiting(&self) -> bool {
        let state = lock(&self.state);
        let waiting = if !state.refreshing {
            false
        } else if let Some(snapshot) = &state.snapshot {
            let age = self.clock.now().saturating_since(snapshot.fetched_at);
            let fresh = !state.invalidated && age < self.config.ttl;
            let usable = age < self.config.max_stale;
            !fresh && !usable
        } else {
            true
        };
        drop(state);
        waiting
    }

    async fn refresh(&self, stale: Option<Snapshot>) -> Result<Snapshot, Fault> {
        let guard = RefreshGuard { cache: self };
        let result = self.port.supported().await;
        match result {
            Ok(value) => {
                let snapshot = {
                    let mut state = lock(&self.state);
                    let generation = state.next_generation;
                    state.next_generation = state.next_generation.wrapping_add(1);
                    let snapshot = Snapshot {
                        value,
                        fetched_at: self.clock.now(),
                        generation,
                    };
                    state.snapshot = Some(snapshot.clone());
                    state.invalidated = false;
                    snapshot
                };
                drop(guard);
                Ok(snapshot)
            }
            Err(fault) => {
                drop(guard);
                stale.map_or_else(|| Err(fault), Ok)
            }
        }
    }
}

struct RefreshGuard<'a> {
    cache: &'a SupportedCache,
}

impl Drop for RefreshGuard<'_> {
    fn drop(&mut self) {
        lock(&self.cache.state).refreshing = false;
        self.cache.notify.notify_waiters();
    }
}
