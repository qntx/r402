//! Signing abstraction used by clients and facilitator submitters.

use r402_core::BoxFuture;
use solana_address::Address;
use solana_signature::Signature;

/// A signing failure that never carries key material.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct SignerError {
    message: String,
}

impl SignerError {
    /// Creates an error from safe diagnostic text.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// The diagnostic text.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

/// A message signer.
pub trait Signer: Send + Sync {
    /// The signer's public address.
    fn address(&self) -> &Address;

    /// Signs the exact raw message bytes.
    fn sign_message<'a>(
        &'a self,
        message: &'a [u8],
    ) -> BoxFuture<'a, Result<Signature, SignerError>>;
}
