//! Injected randomness.

/// Randomness used for replay nonces and retry jitter, injected for deterministic tests.
pub trait Entropy: Send + Sync {
    /// Fills `out` with random bytes.
    ///
    /// # Errors
    /// Any operating-system randomness failure.
    fn fill(&self, out: &mut [u8]) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;
}
