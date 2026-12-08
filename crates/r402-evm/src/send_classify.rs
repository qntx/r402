//! JSON-RPC send error message classification.

use crate::provider::SendRejection;

/// Outcome of classifying one JSON-RPC error message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendMessage {
    /// The transaction is in the node's pool.
    Accepted,
    /// Certainly not accepted and cannot land.
    Rejected(SendRejection),
    /// Unknown outcome.
    Unknown,
}

/// Classifies a JSON-RPC send error message case-insensitively by substring.
/// Error code alone is deliberately not trusted; unknown text stays unknown.
#[must_use]
pub fn classify_send_message(message: &str) -> SendMessage {
    let m = message.to_ascii_lowercase();
    if m.contains("already known") || m.contains("known transaction") {
        return SendMessage::Accepted;
    }
    let rejection = if m.contains("nonce too low") {
        Some(SendRejection::NonceTooLow)
    } else if m.contains("replacement transaction underpriced") {
        Some(SendRejection::ReplacementUnderpriced)
    } else if m.contains("insufficient funds for gas * price + value") {
        Some(SendRejection::InsufficientFunds)
    } else if m.contains("intrinsic gas too low") {
        Some(SendRejection::IntrinsicGasTooLow)
    } else if m.contains("exceeds block gas limit") {
        Some(SendRejection::ExceedsBlockGasLimit)
    } else if m.contains("max fee per gas less than block base fee")
        || m.contains("fee cap less than block base fee")
        || m.contains("transaction underpriced")
    {
        Some(SendRejection::Underpriced)
    } else if m.contains("invalid sender") || m.contains("invalid signature") {
        Some(SendRejection::InvalidSender)
    } else if m.contains("tx type not supported") || m.contains("transaction type not supported") {
        Some(SendRejection::UnsupportedType)
    } else if m.contains("gas limit reached") {
        Some(SendRejection::GasLimitReached)
    } else {
        None
    };
    rejection.map_or(SendMessage::Unknown, SendMessage::Rejected)
}
