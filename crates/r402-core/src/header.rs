//! The base64 codec for the four x402 header values.
//!
//! `PAYMENT-REQUIRED`, `PAYMENT-SIGNATURE`, `PAYMENT-RESPONSE` and
//! `EXTENSION-RESPONSES` carry base64 of UTF-8 JSON. Encoding emits the
//! RFC 4648 §4 standard alphabet with padding; decoding also accepts
//! unpadded input and rejects the URL-safe alphabet, whitespace and
//! non-canonical trailing bits with `invalid_payload`. Only values are
//! handled here; header names are constants for the transports.

use base64::Engine as _;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};

use crate::error::ErrorCode;
use crate::limits::MAX_HEADER_BYTES;
use crate::wire::{
    DecodeError, ExtensionResponses, Message, PaymentPayload, PaymentRequired, Reason,
    SettleResponse,
};

const ENCODER: GeneralPurpose =
    GeneralPurpose::new(&alphabet::STANDARD, GeneralPurposeConfig::new());
const DECODER: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// A message carried in an x402 HTTP header.
pub trait HeaderValue: Message {
    /// The header name as the HTTP transport specification writes it.
    const NAME: &'static str;
}

impl HeaderValue for PaymentRequired {
    const NAME: &'static str = "PAYMENT-REQUIRED";
}

impl HeaderValue for PaymentPayload {
    const NAME: &'static str = "PAYMENT-SIGNATURE";
}

impl HeaderValue for SettleResponse {
    const NAME: &'static str = "PAYMENT-RESPONSE";
}

impl HeaderValue for ExtensionResponses {
    const NAME: &'static str = "EXTENSION-RESPONSES";
}

/// Encodes `value` as a header value.
///
/// # Errors
///
/// Only if serialisation fails, which the wire types of this crate never
/// do.
pub fn encode<T: HeaderValue>(value: &T) -> Result<String, serde_json::Error> {
    serde_json::to_vec(value).map(|json| ENCODER.encode(json))
}

/// Decodes and validates a header value.
///
/// # Errors
///
/// A [`DecodeError`] with code `invalid_payload` for oversized or non
/// standard base64 input, and the codes of [`Message::from_json`] for the
/// JSON inside.
pub fn decode<T: HeaderValue>(value: &str) -> Result<T, DecodeError> {
    if value.len() > MAX_HEADER_BYTES {
        return Err(DecodeError::new(
            ErrorCode::InvalidPayload,
            Reason::TooLarge {
                len: value.len(),
                max: MAX_HEADER_BYTES,
            },
        ));
    }
    let json = DECODER
        .decode(value)
        .map_err(|_| DecodeError::new(ErrorCode::InvalidPayload, Reason::Base64))?;
    T::from_json(&json)
}
