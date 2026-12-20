//! Randomness as an input.
//!
//! This is the only randomness seam in the workspace: core itself draws no
//! randomness. Engines and mechanism clients receive an [`Entropy`] implementation
//! from their embedder so production uses operating-system randomness and tests
//! can use fixed bytes or failures. When `OsEntropy` is built for
//! `wasm32-unknown-unknown`, the final binary selects `getrandom`'s backend
//! (for example its `wasm_js` feature); core never selects one.

use crate::error::Fault;
#[cfg(feature = "getrandom")]
use crate::error::FaultKind;

/// A cryptographically secure randomness source.
pub trait Entropy: Send + Sync {
    /// Fills `out` with random bytes.
    ///
    /// # Errors
    ///
    /// A [`Fault`] of kind [`crate::error::FaultKind::Randomness`] when the
    /// source failed.
    fn fill(&self, out: &mut [u8]) -> Result<(), Fault>;
}

/// Operating-system entropy.
#[cfg(feature = "getrandom")]
#[derive(Clone, Copy, Debug, Default)]
pub struct OsEntropy;

#[cfg(feature = "getrandom")]
impl Entropy for OsEntropy {
    fn fill(&self, out: &mut [u8]) -> Result<(), Fault> {
        getrandom::fill(out).map_err(|error| Fault::new(FaultKind::Randomness, error))
    }
}
