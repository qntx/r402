//! Canonical Solana transaction decoding and sanitisation.

use base64::Engine as _;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use r402_core::error::Rejection;
use solana_hash::Hash;
use solana_message::VersionedMessage;
use solana_transaction::versioned::VersionedTransaction;

use crate::error::SvmErrorCode;
use crate::wire::MAX_TRANSACTION_BASE64;

const DECODER: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// The message format version of a decoded transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MessageVersion {
    /// Legacy unversioned message.
    Legacy,
    /// Version 0 message.
    V0,
    /// Version 1 message.
    V1,
}

/// A canonically encoded, sanitised versioned transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedTransaction {
    tx: VersionedTransaction,
    wire: Vec<u8>,
    message: Vec<u8>,
    version: MessageVersion,
}

impl DecodedTransaction {
    /// The decoded transaction.
    #[must_use]
    pub const fn transaction(&self) -> &VersionedTransaction {
        &self.tx
    }

    /// The canonical serialized transaction bytes.
    #[must_use]
    pub fn wire(&self) -> &[u8] {
        &self.wire
    }

    /// The exact raw message bytes covered by the signatures.
    #[must_use]
    pub fn message_bytes(&self) -> &[u8] {
        &self.message
    }

    /// The message format version.
    #[must_use]
    pub const fn version(&self) -> MessageVersion {
        self.version
    }

    /// Solana's hash of the raw message bytes.
    #[must_use]
    pub fn message_hash(&self) -> Hash {
        VersionedMessage::hash_raw_message(&self.message)
    }
}

fn reject(code: SvmErrorCode) -> Rejection {
    Rejection::new(&code)
}

/// Decodes standard-alphabet base64 into a sanitised canonical transaction.
///
/// Padding is optional; URL-safe input, trailing bytes, non-canonical vector
/// lengths and unsanitised account or program indexes are rejected before any
/// later inspection can index through them.
///
/// # Errors
/// Returns size or decode rejections; no input can panic this function.
pub fn decode(base64_text: &str) -> Result<DecodedTransaction, Rejection> {
    if base64_text.len() > MAX_TRANSACTION_BASE64 {
        return Err(reject(SvmErrorCode::TransactionSizeExceeded));
    }
    let wire = DECODER
        .decode(base64_text)
        .map_err(|_| reject(SvmErrorCode::TransactionCouldNotBeDecoded))?;
    let tx: VersionedTransaction = wincode::deserialize_exact(&wire)
        .map_err(|_| reject(SvmErrorCode::TransactionCouldNotBeDecoded))?;
    let canonical =
        wincode::serialize(&tx).map_err(|_| reject(SvmErrorCode::TransactionCouldNotBeDecoded))?;
    if canonical != wire {
        return Err(reject(SvmErrorCode::TransactionCouldNotBeDecoded));
    }
    tx.sanitize()
        .map_err(|_| reject(SvmErrorCode::TransactionCouldNotBeDecoded))?;
    let version = match tx.message {
        VersionedMessage::Legacy(_) => MessageVersion::Legacy,
        VersionedMessage::V0(_) => MessageVersion::V0,
        VersionedMessage::V1(_) => MessageVersion::V1,
    };
    let message = tx.message.serialize();
    Ok(DecodedTransaction {
        tx,
        wire,
        message,
        version,
    })
}

#[cfg(test)]
mod tests {
    use solana_message::VersionedMessage;

    use super::*;

    fn empty_legacy() -> VersionedTransaction {
        let mut message = solana_message::Message::default();
        message.header.num_required_signatures = 1;
        message.header.num_readonly_signed_accounts = 0;
        message.header.num_readonly_unsigned_accounts = 0;
        message
            .account_keys
            .push(solana_address::Address::from_str_const(
                "11111111111111111111111111111111",
            ));
        VersionedTransaction::new_unsigned(VersionedMessage::Legacy(message))
    }

    #[test]
    fn decode_rejects_bad_base64_and_oversize() {
        assert!(
            decode("____")
                .unwrap_err()
                .is(&SvmErrorCode::TransactionCouldNotBeDecoded)
        );
        assert!(
            decode(&"A".repeat(MAX_TRANSACTION_BASE64 + 1))
                .unwrap_err()
                .is(&SvmErrorCode::TransactionSizeExceeded)
        );
    }

    #[test]
    fn decode_rejects_trailing_bytes() {
        let tx = empty_legacy();
        let mut wire = wincode::serialize(&tx).unwrap();
        wire.push(0);
        let text = base64::engine::general_purpose::STANDARD.encode(wire);
        assert!(
            decode(&text)
                .unwrap_err()
                .is(&SvmErrorCode::TransactionCouldNotBeDecoded)
        );
    }
}
