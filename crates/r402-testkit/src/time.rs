//! Manual time: a clock that moves only when told and sleeps that end when
//! it passes their deadline.

use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use r402_core::BoxFuture;
use r402_core::time::{Clock, Sleeper, UnixTime};

#[derive(Debug, Default)]
struct State {
    now: UnixTime,
    sleepers: Vec<(UnixTime, Waker)>,
}

/// A [`Clock`] and [`Sleeper`] under test control.
#[derive(Debug, Default)]
pub struct ManualClock {
    state: Mutex<State>,
}

impl ManualClock {
    /// A clock reading `start`.
    #[must_use]
    pub const fn new(start: UnixTime) -> Self {
        Self {
            state: Mutex::new(State {
                now: start,
                sleepers: Vec::new(),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Moves the clock forward by `by` and wakes every sleep that ended.
    pub fn advance(&self, by: Duration) {
        let mut state = self.lock();
        let now = state.now.saturating_add(by);
        let due = Self::move_locked(&mut state, now);
        drop(state);
        Self::wake(due);
    }

    /// Moves the clock to `to` if that is later, waking every sleep that
    /// ended.
    pub fn advance_to(&self, to: UnixTime) {
        let mut state = self.lock();
        if to <= state.now {
            return;
        }
        let due = Self::move_locked(&mut state, to);
        drop(state);
        Self::wake(due);
    }

    /// Sets the clock reading under the lock and returns the wakers of
    /// the sleeps that ended; callers wake them after releasing the lock.
    fn move_locked(state: &mut State, now: UnixTime) -> Vec<Waker> {
        state.now = now;
        let (due, waiting): (Vec<_>, Vec<_>) =
            state.sleepers.drain(..).partition(|(at, _)| *at <= now);
        state.sleepers = waiting;
        due.into_iter().map(|(_, waker)| waker).collect()
    }

    fn wake(due: Vec<Waker>) {
        for waker in due {
            waker.wake();
        }
    }

    /// The earliest instant a pending sleep ends, if any.
    #[must_use]
    pub fn next_wake(&self) -> Option<UnixTime> {
        self.lock().sleepers.iter().map(|(at, _)| *at).min()
    }
}

impl Clock for ManualClock {
    fn now(&self) -> UnixTime {
        self.lock().now
    }
}

impl Sleeper for ManualClock {
    fn sleep(&self, duration: Duration) -> BoxFuture<'_, ()> {
        let until = self.now().saturating_add(duration);
        Box::pin(Sleep { clock: self, until })
    }
}

struct Sleep<'a> {
    clock: &'a ManualClock,
    until: UnixTime,
}

impl Future for Sleep<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let mut state = self.clock.lock();
        if state.now >= self.until {
            return Poll::Ready(());
        }
        state.sleepers.push((self.until, cx.waker().clone()));
        Poll::Pending
    }
}
