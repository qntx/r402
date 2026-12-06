//! Asset transfer methods, payment flows and the `accepted` equality
//! check (core specification §6.1).
//!
//! `extra.assetTransferMethod` and `extra.paymentFlow` are protocol
//! reserved keys. A server mechanism declares, per asset transfer method,
//! the flows it supports and the default, plus a default method;
//! [`resolve_flow`] applies that declaration to requirements. The flow
//! fixes which of `/verify` and `/settle` run around the resource, in what
//! order ([`PaymentFlow::phases`]).

use std::fmt;
use std::str::FromStr;

use serde_json::Value;

use crate::error::{AsErrorCode, ErrorCode};
use crate::wire::PaymentRequirements;

const ASSET_TRANSFER_METHOD: &str = "assetTransferMethod";
const PAYMENT_FLOW: &str = "paymentFlow";

/// When settlement happens relative to the resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PaymentFlow {
    /// verify → resource → settle; the default.
    Authorization,
    /// settle → resource.
    Upfront,
    /// settle → resource → settle.
    Escrow,
}

/// One step of a flow's ordering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Phase {
    /// The facilitator's read-only `/verify`.
    Verify,
    /// The facilitator's state-committing `/settle`.
    Settle,
    /// The resource server executes the protected request.
    Resource,
}

impl PaymentFlow {
    /// Every flow the specification defines.
    pub const ALL: [Self; 3] = [Self::Authorization, Self::Upfront, Self::Escrow];

    /// The flow's name on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Authorization => "authorization",
            Self::Upfront => "upfront",
            Self::Escrow => "escrow",
        }
    }

    /// The fixed ordering of the flow (§6.1), ending before the response.
    #[must_use]
    pub const fn phases(self) -> &'static [Phase] {
        match self {
            Self::Authorization => &[Phase::Verify, Phase::Resource, Phase::Settle],
            Self::Upfront => &[Phase::Settle, Phase::Resource],
            Self::Escrow => &[Phase::Settle, Phase::Resource, Phase::Settle],
        }
    }
}

impl fmt::Display for PaymentFlow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PaymentFlow {
    type Err = FlowError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|f| f.as_str() == s)
            .ok_or(FlowError::UnknownFlow)
    }
}

/// Why requirements or a declaration do not resolve to a flow.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FlowError {
    /// `extra.paymentFlow` is not a flow this implementation knows.
    #[error("unknown paymentFlow")]
    UnknownFlow,
    /// A reserved key holds something other than a string.
    #[error("reserved extra key is not a string")]
    NotAString,
    /// The asset transfer method is not declared by the mechanism.
    #[error("unsupported assetTransferMethod")]
    UnsupportedMethod,
    /// The flow is not supported for the asset transfer method.
    #[error("unsupported assetTransferMethod / paymentFlow combination")]
    UnsupportedFlow,
    /// A declaration whose default method is missing, or whose default
    /// flow is not among the method's supported flows.
    #[error("inconsistent flow declaration")]
    Declaration,
}

impl AsErrorCode for FlowError {
    fn error_code(&self) -> &'static str {
        ErrorCode::InvalidPaymentRequirements.as_str()
    }
}

/// The flows one asset transfer method supports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MethodFlows {
    /// The method's name, e.g. `eip3009`.
    pub method: &'static str,
    /// Supported flows.
    pub supported: &'static [PaymentFlow],
    /// The flow used when `extra.paymentFlow` is omitted.
    pub default: PaymentFlow,
}

/// A server mechanism's flow table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlowDeclaration {
    default_method: &'static str,
    methods: Vec<MethodFlows>,
}

impl FlowDeclaration {
    /// A declaration with `default_method` used when
    /// `extra.assetTransferMethod` is omitted.
    ///
    /// # Errors
    ///
    /// [`FlowError::Declaration`] when `default_method` is not among
    /// `methods`, or a method's default flow is not among its supported
    /// flows.
    pub fn new(default_method: &'static str, methods: Vec<MethodFlows>) -> Result<Self, FlowError> {
        let consistent = methods.iter().any(|m| m.method == default_method)
            && methods.iter().all(|m| m.supported.contains(&m.default));
        if consistent {
            Ok(Self {
                default_method,
                methods,
            })
        } else {
            Err(FlowError::Declaration)
        }
    }

    fn method(&self, name: &str) -> Option<&MethodFlows> {
        self.methods.iter().find(|m| m.method == name)
    }
}

/// The method and flow requirements resolve to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedFlow {
    /// The asset transfer method.
    pub method: &'static str,
    /// The payment flow.
    pub flow: PaymentFlow,
}

impl ResolvedFlow {
    /// Writes the reserved keys a `PaymentRequired` entry must carry:
    /// `paymentFlow` whenever the flow is not `authorization` (§6.1); an
    /// `authorization` flow is left implicit.
    pub fn apply(&self, requirements: &mut PaymentRequirements) {
        if self.flow != PaymentFlow::Authorization {
            requirements
                .extra
                .get_or_insert_default()
                .insert(PAYMENT_FLOW.to_owned(), Value::from(self.flow.as_str()));
        }
    }
}

fn reserved<'a>(
    requirements: &'a PaymentRequirements,
    key: &str,
) -> Result<Option<&'a str>, FlowError> {
    match requirements.extra.as_ref().and_then(|extra| extra.get(key)) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(FlowError::NotAString),
    }
}

/// Resolves the method and flow of `requirements` against a mechanism's
/// declaration; omitted keys mean the declared defaults.
///
/// # Errors
///
/// The [`FlowError`] for an unknown flow, a non-string reserved key, an
/// undeclared method or an unsupported method/flow combination; resource
/// servers reject such requirements.
pub fn resolve_flow(
    requirements: &PaymentRequirements,
    declaration: &FlowDeclaration,
) -> Result<ResolvedFlow, FlowError> {
    let method_name =
        reserved(requirements, ASSET_TRANSFER_METHOD)?.unwrap_or(declaration.default_method);
    let method = declaration
        .method(method_name)
        .ok_or(FlowError::UnsupportedMethod)?;
    let flow = match reserved(requirements, PAYMENT_FLOW)? {
        None => method.default,
        Some(name) => name.parse()?,
    };
    if method.supported.contains(&flow) {
        Ok(ResolvedFlow {
            method: method.method,
            flow,
        })
    } else {
        Err(FlowError::UnsupportedFlow)
    }
}

impl PaymentRequirements {
    /// The flow a buyer must assume for these requirements: the declared
    /// `extra.paymentFlow`, or `authorization` when omitted (any other flow
    /// must be explicit, §6.1).
    ///
    /// # Errors
    ///
    /// [`FlowError::UnknownFlow`] for a flow this implementation does not
    /// know; clients must not pay such requirements.
    pub fn payment_flow(&self) -> Result<PaymentFlow, FlowError> {
        reserved(self, PAYMENT_FLOW)?.map_or(Ok(PaymentFlow::Authorization), str::parse)
    }
}

/// A field on which a payload's `accepted` disagrees with the
/// requirements.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AcceptedMismatch {
    /// `scheme` differs.
    #[error("accepted.scheme differs from the requirements")]
    Scheme,
    /// `network` differs.
    #[error("accepted.network differs from the requirements")]
    Network,
    /// `asset` differs.
    #[error("accepted.asset differs from the requirements")]
    Asset,
    /// `payTo` differs.
    #[error("accepted.payTo differs from the requirements")]
    PayTo,
    /// `amount` differs.
    #[error("accepted.amount differs from the requirements")]
    Amount,
    /// `extra.assetTransferMethod` differs.
    #[error("accepted.extra.assetTransferMethod differs from the requirements")]
    AssetTransferMethod,
    /// `extra.paymentFlow` differs.
    #[error("accepted.extra.paymentFlow differs from the requirements")]
    PaymentFlow,
}

impl AsErrorCode for AcceptedMismatch {
    fn error_code(&self) -> &'static str {
        match self {
            Self::Scheme => ErrorCode::UnsupportedScheme.as_str(),
            _ => ErrorCode::InvalidPaymentRequirements.as_str(),
        }
    }
}

/// Checks that a payload's `accepted` agrees with the authoritative
/// requirements on scheme, network, asset, payTo, amount and the two
/// reserved `extra` keys, compared as written.
///
/// # Errors
///
/// The first [`AcceptedMismatch`]; the payment is rejected before any
/// facilitator call.
pub fn check_accepted(
    accepted: &PaymentRequirements,
    requirements: &PaymentRequirements,
) -> Result<(), AcceptedMismatch> {
    let extra =
        |r: &PaymentRequirements, key: &str| r.extra.as_ref().and_then(|e| e.get(key)).cloned();
    let checks = [
        (
            accepted.scheme == requirements.scheme,
            AcceptedMismatch::Scheme,
        ),
        (
            accepted.network == requirements.network,
            AcceptedMismatch::Network,
        ),
        (
            accepted.asset == requirements.asset,
            AcceptedMismatch::Asset,
        ),
        (
            accepted.pay_to == requirements.pay_to,
            AcceptedMismatch::PayTo,
        ),
        (
            accepted.amount == requirements.amount,
            AcceptedMismatch::Amount,
        ),
        (
            extra(accepted, ASSET_TRANSFER_METHOD) == extra(requirements, ASSET_TRANSFER_METHOD),
            AcceptedMismatch::AssetTransferMethod,
        ),
        (
            extra(accepted, PAYMENT_FLOW) == extra(requirements, PAYMENT_FLOW),
            AcceptedMismatch::PaymentFlow,
        ),
    ];
    checks
        .into_iter()
        .find(|(equal, _)| !equal)
        .map_or(Ok(()), |(_, mismatch)| Err(mismatch))
}
