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

/// A local Ed25519 keypair signer.
#[cfg(feature = "keypair")]
pub struct LocalSigner {
    keypair: solana_keypair::Keypair,
    address: Address,
}

#[cfg(feature = "keypair")]
impl LocalSigner {
    /// Creates a signer from 64 keypair bytes and zeroizes the caller's copy.
    ///
    /// # Errors
    /// Returns [`SignerError`] when the bytes are not a consistent keypair.
    pub fn from_keypair_bytes(bytes: &mut [u8; 64]) -> Result<Self, SignerError> {
        use zeroize::Zeroize;
        let keypair = solana_keypair::Keypair::try_from(&bytes[..])
            .map_err(|_| SignerError::new("invalid keypair bytes"));
        bytes.zeroize();
        let keypair = keypair?;
        Ok(Self::new(keypair))
    }

    /// Creates a signer from a base58-encoded 64-byte keypair.
    ///
    /// # Errors
    /// Returns [`SignerError`] when the string is malformed.
    pub fn from_base58(text: &str) -> Result<Self, SignerError> {
        solana_keypair::Keypair::try_from_base58_string(text)
            .map(Self::new)
            .map_err(|_| SignerError::new("invalid base58 keypair"))
    }

    fn new(keypair: solana_keypair::Keypair) -> Self {
        use solana_keypair::Signer as _;
        let address = keypair.pubkey();
        Self { keypair, address }
    }
}

#[cfg(feature = "keypair")]
impl std::fmt::Debug for LocalSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalSigner")
            .field("address", &self.address)
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "keypair")]
impl Signer for LocalSigner {
    fn address(&self) -> &Address {
        &self.address
    }

    fn sign_message<'a>(
        &'a self,
        message: &'a [u8],
    ) -> BoxFuture<'a, Result<Signature, SignerError>> {
        use solana_keypair::Signer as _;
        Box::pin(async move { Ok(self.keypair.sign_message(message)) })
    }
}
