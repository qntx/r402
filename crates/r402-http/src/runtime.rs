//! Tokio and system-time adapters for the runtime-free engines.

#[cfg(feature = "tokio")]
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(feature = "tokio")]
use r402_core::BoxFuture;
#[cfg(feature = "server")]
use r402_core::error::{Fault, FaultKind};
#[cfg(feature = "tokio")]
use r402_core::settle::Spawn;
#[cfg(feature = "tokio")]
use r402_core::time::{Clock, Sleeper, UnixTime};
#[cfg(feature = "server")]
use r402_server::Randomness;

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

/// Cryptographically secure system randomness for settlement claimant keys.
#[cfg(feature = "server")]
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemRandom;

#[cfg(feature = "server")]
impl Randomness for SystemRandom {
    fn random_128(&self) -> Result<[u8; 16], Fault> {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(|error| Fault::new(FaultKind::Randomness, error))?;
        Ok(bytes)
    }
}
