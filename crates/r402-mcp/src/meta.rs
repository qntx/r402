//! MCP metadata and tool-result wire shapes for x402 payment messages.

use r402_core::wire::{DecodeError, Message, PaymentPayload, PaymentRequired, SettleResponse};
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ContentBlock, MetaObject, RequestMetaObject,
};
use serde_json::Value;

/// Request-params meta key carrying the [`PaymentPayload`].
pub const PAYMENT_META_KEY: &str = "x402/payment";

/// Result meta key carrying the [`SettleResponse`].
pub const PAYMENT_RESPONSE_META_KEY: &str = "x402/payment-response";

/// The payment-required offer found in a tool result.
#[derive(Debug)]
pub enum RequiredProbe {
    /// The result does not carry a payment-required shape.
    Absent,
    /// A strict-decoded payment-required offer.
    Required(PaymentRequired),
    /// A payment-required shape that failed strict decoding.
    Malformed(DecodeError),
}

/// The settlement receipt found in a tool result.
#[derive(Debug)]
pub enum SettlementProbe {
    /// The result does not carry a settlement receipt.
    Absent,
    /// A strict-decoded settlement receipt.
    Receipt(SettleResponse),
    /// A settlement receipt that failed strict decoding.
    Malformed(DecodeError),
}

fn decode<T: Message>(value: &Value) -> Result<T, DecodeError> {
    T::from_json(value.to_string().as_bytes())
}

fn payment_required_shape(value: &Value) -> bool {
    value.get("x402Version").is_some() && value.get("accepts").is_some()
}

fn first_text(result: &CallToolResult) -> Option<&str> {
    match result.content.first() {
        Some(ContentBlock::Text(text)) => Some(text.text.as_str()),
        _ => None,
    }
}

/// Inserts or replaces `_meta["x402/payment"]`, preserving other meta keys.
///
/// # Errors
///
/// A [`serde_json::Error`] if the payload cannot be serialized as JSON.
pub fn attach_payment(
    params: &mut CallToolRequestParams,
    payload: &PaymentPayload,
) -> Result<(), serde_json::Error> {
    let value = serde_json::to_value(payload)?;
    params
        .meta
        .get_or_insert_with(RequestMetaObject::new)
        .insert(PAYMENT_META_KEY.to_owned(), value);
    Ok(())
}

/// Builds the payment-required tool result.
///
/// The offer is serialized once. That value becomes `structuredContent`, and
/// `content[0].text` is the same value's serialization, so the two forms are
/// byte-identical by construction. The result carries `isError: true`.
///
/// # Errors
///
/// A [`serde_json::Error`] if the offer cannot be serialized as JSON.
pub fn payment_required_result(
    required: &PaymentRequired,
) -> Result<CallToolResult, serde_json::Error> {
    let value = serde_json::to_value(required)?;
    let text = value.to_string();
    let mut result = CallToolResult::error(vec![ContentBlock::text(text)]);
    result.structured_content = Some(value);
    Ok(result)
}

/// Extracts a payment-required offer from a tool result.
///
/// Only results with `isError: true` are probed. A `structuredContent`
/// candidate is preferred over the fallback JSON in `content[0].text`;
/// candidates are detected by the presence of `x402Version` and `accepts`.
/// If neither candidate decodes but at least one candidate shape was present,
/// the probe is [`RequiredProbe::Malformed`] with the first decode error.
/// Non-JSON text and unrelated content are absent, never errors.
#[must_use]
pub fn payment_required(result: &CallToolResult) -> RequiredProbe {
    if result.is_error != Some(true) {
        return RequiredProbe::Absent;
    }

    let mut first_error = None;
    if let Some(structured) = result
        .structured_content
        .as_ref()
        .filter(|value| payment_required_shape(value))
    {
        match decode(structured) {
            Ok(required) => return RequiredProbe::Required(required),
            Err(error) => first_error = Some(error),
        }
    }

    if let Some(text) = first_text(result)
        && let Ok(value) = serde_json::from_str::<Value>(text)
        && payment_required_shape(&value)
    {
        match decode(&value) {
            Ok(required) => return RequiredProbe::Required(required),
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }

    first_error.map_or(RequiredProbe::Absent, RequiredProbe::Malformed)
}

/// Inserts or replaces `_meta["x402/payment-response"]`, preserving other
/// result meta keys.
///
/// # Errors
///
/// A [`serde_json::Error`] if the receipt cannot be serialized as JSON.
pub fn attach_settlement(
    result: &mut CallToolResult,
    settlement: &SettleResponse,
) -> Result<(), serde_json::Error> {
    let value = serde_json::to_value(settlement)?;
    result
        .meta
        .get_or_insert_with(MetaObject::new)
        .insert(PAYMENT_RESPONSE_META_KEY.to_owned(), value);
    Ok(())
}

/// Reads the settlement receipt out of a tool result's meta.
#[must_use]
pub fn settlement(result: &CallToolResult) -> SettlementProbe {
    let Some(value) = result
        .meta
        .as_ref()
        .and_then(|meta| meta.get(PAYMENT_RESPONSE_META_KEY))
    else {
        return SettlementProbe::Absent;
    };
    match decode(value) {
        Ok(receipt) => SettlementProbe::Receipt(receipt),
        Err(error) => SettlementProbe::Malformed(error),
    }
}

/// Reads `_meta["x402/payment"]` out of request meta for the server engine.
///
/// The value is re-serialized and strict-decoded through the bounded core
/// decoder. A decode failure is [`r402_server::Presented::Malformed`] with the
/// wire error code.
#[cfg(feature = "server")]
#[must_use]
pub fn presented_payment(meta: &RequestMetaObject) -> r402_server::Presented {
    let Some(value) = meta.get(PAYMENT_META_KEY) else {
        return r402_server::Presented::Missing;
    };
    match decode::<PaymentPayload>(value) {
        Ok(payload) => r402_server::Presented::Payload(payload),
        Err(error) => r402_server::Presented::Malformed(error.code()),
    }
}
