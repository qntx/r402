//! The buyer-side MCP peer wrapper.

use std::error::Error;
use std::fmt;
use std::sync::Arc;

use r402_core::wire::{DecodeError, SettleResponse};
use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::{Peer, RoleClient, ServiceError};

use crate::meta::{
    PAYMENT_META_KEY, RequiredProbe, SettlementProbe, attach_payment, payment_required, settlement,
};

/// Decodes the settlement receipt of a paid tool result.
///
/// A malformed receipt is treated like an absent one, mirroring the HTTP
/// buyer's treatment of an undecodable `PAYMENT-RESPONSE` header.
#[must_use]
pub fn receipt(result: &CallToolResult) -> Option<SettleResponse> {
    match settlement(result) {
        SettlementProbe::Receipt(receipt) => Some(receipt),
        SettlementProbe::Absent | SettlementProbe::Malformed(_) => None,
    }
}

/// Why a paid tool call failed.
#[derive(Debug)]
pub enum PayError {
    /// MCP transport or protocol failure.
    Mcp(ServiceError),
    /// No payment could be built.
    Payment(r402_client::PayError),
    /// The payment-required result did not strict-decode.
    InvalidPaymentRequired(DecodeError),
    /// The selected payment payload did not encode.
    Encode(serde_json::Error),
}

impl fmt::Display for PayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mcp(error) => write!(f, "MCP transport failed: {error}"),
            Self::Payment(error) => write!(f, "payment selection failed: {error}"),
            Self::InvalidPaymentRequired(error) => {
                write!(f, "payment-required tool result did not decode: {error}")
            }
            Self::Encode(error) => write!(f, "payment payload did not encode: {error}"),
        }
    }
}

impl Error for PayError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Mcp(error) => Some(error),
            Self::Payment(error) => Some(error),
            Self::InvalidPaymentRequired(error) => Some(error),
            Self::Encode(error) => Some(error),
        }
    }
}

/// An MCP peer wrapper that pays payment-required tool results and retries once.
///
/// MCP has no URL for budget scoping, so the embedding application chooses
/// the `host` label passed to the buyer engine.
#[derive(Debug)]
pub struct PayingClient {
    peer: Peer<RoleClient>,
    client: Arc<r402_client::Client>,
    host: String,
}

impl PayingClient {
    /// Creates the wrapper.
    #[must_use]
    pub fn new(
        peer: Peer<RoleClient>,
        client: Arc<r402_client::Client>,
        host: impl Into<String>,
    ) -> Self {
        Self {
            peer,
            client,
            host: host.into(),
        }
    }

    /// Calls a tool, paying exactly once when the answer is a valid
    /// payment-required result.
    ///
    /// A request that already carries `_meta["x402/payment"]` passes through
    /// untouched. Otherwise the wrapper probes once without payment, pays a
    /// strict-decoded offer through the buyer engine and retries once. A
    /// transport failure after the paid retry was sent does not release the
    /// budget: the payment may have reached the server. After an answered
    /// retry the budget is released only when the answer is again a valid
    /// payment-required result and its receipt is absent, or is unsuccessful
    /// with an empty transaction.
    ///
    /// # Errors
    ///
    /// A [`PayError`] for MCP transport or protocol failure, payment selection
    /// failure, a malformed payment-required result, or payload encoding
    /// failure.
    pub async fn call_tool(
        &self,
        mut params: CallToolRequestParams,
    ) -> Result<CallToolResult, PayError> {
        let prepaid = params
            .meta
            .as_ref()
            .is_some_and(|meta| meta.contains_key(PAYMENT_META_KEY));
        if prepaid {
            return self.peer.call_tool(params).await.map_err(PayError::Mcp);
        }

        let probe = self
            .peer
            .call_tool(params.clone())
            .await
            .map_err(PayError::Mcp)?;
        let required = match payment_required(&probe) {
            RequiredProbe::Absent => return Ok(probe),
            RequiredProbe::Malformed(error) => return Err(PayError::InvalidPaymentRequired(error)),
            RequiredProbe::Required(required) => required,
        };
        let payment = self
            .client
            .pay(&self.host, &required)
            .await
            .map_err(PayError::Payment)?;
        if let Err(error) = attach_payment(&mut params, &payment.payload) {
            payment.release();
            return Err(PayError::Encode(error));
        }
        let retry = self.peer.call_tool(params).await.map_err(PayError::Mcp)?;

        let payment_required_again = matches!(payment_required(&retry), RequiredProbe::Required(_));
        let not_consumed = match settlement(&retry) {
            SettlementProbe::Absent => true,
            SettlementProbe::Receipt(receipt) => !receipt.success && receipt.transaction.is_empty(),
            SettlementProbe::Malformed(_) => false,
        };
        if payment_required_again && not_consumed {
            payment.release();
        }
        Ok(retry)
    }
}
