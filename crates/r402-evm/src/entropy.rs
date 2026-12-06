//! Injected randomness.

/// Randomness used for replay nonces and retry jitter, injected for deterministic tests.
pub trait Entropy: Send + Sync {
    /// Fills `out` with random bytes.
    ///
    /// # Errors
    /// Any operating-system randomness failure.
    fn fill(&self, out: &mut [u8]) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;
}

/// Operating-system entropy.
#[cfg(any(feature = "client", feature = "facilitator"))]
#[derive(Clone, Copy, Debug, Default)]
pub struct OsEntropy;

#[cfg(any(feature = "client", feature = "facilitator"))]
impl Entropy for OsEntropy {
    fn fill(&self, out: &mut [u8]) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        getrandom::fill(out)
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })
    }
}
