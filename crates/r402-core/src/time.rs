//! Time as an input: [`UnixTime`] values, the [`Clock`] that produces them
//! and the [`Sleeper`] that waits.
//!
//! Core never reads the system clock and never sleeps by itself; engines
//! hold a system clock and a runtime timer in production and the manual
//! ones of `r402-testkit` in tests.

use std::time::Duration;

use crate::BoxFuture;

/// An instant as the duration since the Unix epoch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct UnixTime(Duration);

impl UnixTime {
    /// The instant `secs` seconds after the epoch.
    #[must_use]
    pub const fn from_secs(secs: u64) -> Self {
        Self(Duration::from_secs(secs))
    }

    /// The instant `since_epoch` after the epoch.
    #[must_use]
    pub const fn from_duration(since_epoch: Duration) -> Self {
        Self(since_epoch)
    }

    /// Whole seconds since the epoch.
    #[must_use]
    pub const fn as_secs(self) -> u64 {
        self.0.as_secs()
    }

    /// The duration since the epoch.
    #[must_use]
    pub const fn since_epoch(self) -> Duration {
        self.0
    }

    /// `self + duration`, saturating at the largest representable instant.
    #[must_use]
    pub const fn saturating_add(self, duration: Duration) -> Self {
        Self(self.0.saturating_add(duration))
    }

    /// `self - earlier`, or zero when `earlier` is later.
    #[must_use]
    pub const fn saturating_since(self, earlier: Self) -> Duration {
        self.0.saturating_sub(earlier.0)
    }
}

/// A source of the current time.
pub trait Clock: Send + Sync {
    /// The current instant.
    fn now(&self) -> UnixTime;
}

/// A timer: completes its future after at least `duration`.
pub trait Sleeper: Send + Sync {
    /// Waits for `duration`.
    fn sleep(&self, duration: Duration) -> BoxFuture<'_, ()>;
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::UnixTime;

    #[test]
    fn arithmetic_saturates() {
        let t = UnixTime::from_secs(100);
        assert_eq!(t.saturating_add(Duration::from_secs(5)).as_secs(), 105);
        assert_eq!(t.saturating_since(UnixTime::from_secs(160)), Duration::ZERO);
        assert_eq!(
            UnixTime::from_secs(160).saturating_since(t),
            Duration::from_secs(60)
        );
        assert_eq!(
            UnixTime::from_duration(Duration::MAX)
                .saturating_add(Duration::from_secs(1))
                .since_epoch(),
            Duration::MAX
        );
    }
}
