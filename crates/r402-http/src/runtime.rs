//! Tokio and system-time adapters for the runtime-free engines.

#[cfg(feature = "tokio")]
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(feature = "tokio")]
use r402_core::BoxFuture;
#[cfg(feature = "tokio")]
use r402_core::settle::Spawn;
#[cfg(feature = "tokio")]
use r402_core::time::{Clock, Sleeper, UnixTime};

#[cfg(feature = "tokio")]
/// A task runtime backed by `tokio::spawn`.
#[derive(Clone, Copy, Debug, Default)]
pub struct TokioRuntime;

#[cfg(feature = "tokio")]
impl Spawn for TokioRuntime {
    fn spawn(&self, task: BoxFuture<'static, ()>) {
        tokio::spawn(task);
    }
}

#[cfg(feature = "tokio")]
impl Sleeper for TokioRuntime {
    fn sleep(&self, duration: Duration) -> BoxFuture<'_, ()> {
        Box::pin(tokio::time::sleep(duration))
    }
}

#[cfg(feature = "tokio")]
/// A clock backed by `SystemTime`; a pre-epoch clock reads as zero.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

#[cfg(feature = "tokio")]
impl Clock for SystemClock {
    fn now(&self) -> UnixTime {
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_secs();
        UnixTime::from_secs(seconds)
    }
}
