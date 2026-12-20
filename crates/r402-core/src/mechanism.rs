//! The three mechanism traits, one per role, and their contexts.
//!
//! A mechanism is a scheme on a family of networks. Each role has exactly
//! one object-safe trait returning [`BoxFuture`]; engines store them as
//! trait objects. Facilitator mechanisms implement only the chain steps of
//! settlement ([`Settlement`]); the state machine around them is
//! [`crate::settle`].

use crate::BoxFuture;
use crate::error::{Fault, Rejection};
use crate::flow::FlowDeclaration;
use crate::network::{Network, NetworkPattern};
use crate::price::{AssetAmount, Price, PriceError};
use crate::scheme::Scheme;
use crate::settlement::Settlement;
use crate::time::UnixTime;
use crate::wire::{Extensions, Object, PaymentRequest, PaymentRequirements, SupportedKind};

/// What a client mechanism produces: the scheme payload of a
/// `PaymentPayload`. The engine wraps it with `accepted`, `resource` and
/// the merged extensions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SchemePayload {
    /// The scheme-specific `payload` object.
    pub payload: Object,
    /// Extension data the mechanism populated, keyed by extension
    /// identifier: an overlay onto the server's declarations. The engine
    /// merges it with [`crate::extension::merge`], so server leaves win
    /// and the mechanism may only add keys. `None` — by far the common
    /// case — leaves the echo unchanged.
    pub extensions: Option<Extensions>,
}

/// Inputs of [`ClientMechanism::create_payload`] beyond the requirements.
#[derive(Clone, Copy, Debug)]
pub struct PayloadContext<'a> {
    /// The current time, for validity windows.
    pub now: UnixTime,
    /// The server's extension declarations, if any.
    pub extensions: Option<&'a Extensions>,
}

/// Why a client mechanism could not build a payload.
#[derive(Debug, thiserror::Error)]
pub enum CreatePayloadError {
    /// The requirements are not ones this mechanism can pay.
    #[error("cannot pay these requirements: {reason}")]
    Unsupported {
        /// What is unsupported.
        reason: String,
    },
    /// The signer failed.
    #[error("signer failed")]
    Signer(#[source] Box<dyn std::error::Error + Send + Sync>),
}

/// The buyer side of a mechanism.
pub trait ClientMechanism: Send + Sync {
    /// The scheme this mechanism pays.
    fn scheme(&self) -> &Scheme;

    /// Whether this mechanism can build a payload for these requirements.
    ///
    /// This predicate is pure and synchronous: it checks the network,
    /// `extra.assetTransferMethod` and `extra.paymentFlow` without signing,
    /// performing I/O or consulting chain state.
    fn supports(&self, requirements: &PaymentRequirements) -> bool;

    /// Builds the scheme payload for the requirements the engine selected.
    fn create_payload<'a>(
        &'a self,
        requirements: &'a PaymentRequirements,
        ctx: &'a PayloadContext<'a>,
    ) -> BoxFuture<'a, Result<SchemePayload, CreatePayloadError>>;
}

/// Why a server mechanism could not finish requirements.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RequirementsError {
    /// The `/supported` kind lacks data the mechanism needs.
    #[error("supported kind is missing {field}")]
    MissingKindData {
        /// The missing `extra` field.
        field: &'static str,
    },
    /// The draft or the kind data is invalid for this mechanism.
    #[error("invalid requirements: {reason}")]
    Invalid {
        /// What is invalid.
        reason: String,
    },
}

/// How the settled amount of a mechanism is determined.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AmountRule {
    /// The requirements amount is the exact charge.
    Fixed,
    /// The requirements amount is a maximum; the server chooses the actual
    /// charge, at most that maximum, when settling.
    UpTo,
}

/// The resource-server side of a mechanism.
pub trait ServerMechanism: Send + Sync {
    /// The scheme this mechanism serves.
    fn scheme(&self) -> &Scheme;

    /// The flows the mechanism supports per asset transfer method.
    fn flows(&self) -> &FlowDeclaration;

    /// Converts a seller price into an asset amount on `network`.
    ///
    /// # Errors
    ///
    /// A [`PriceError`] when the price cannot be represented.
    fn parse_price(&self, price: &Price, network: &Network) -> Result<AssetAmount, PriceError>;

    /// How the settled amount is determined.
    ///
    /// Engines must use this rule rather than branching on scheme names.
    /// Mechanisms whose scheme has one exact charge use the default.
    fn amount_rule(&self) -> AmountRule {
        AmountRule::Fixed
    }

    /// Adds facilitator-provided data (fee payer, domain, ...) from the
    /// matching `/supported` kind.
    ///
    /// # Errors
    ///
    /// A [`RequirementsError`] when the kind does not carry what the
    /// mechanism needs.
    fn finish_requirements(
        &self,
        draft: PaymentRequirements,
        kind: &SupportedKind,
    ) -> Result<PaymentRequirements, RequirementsError>;
}

/// A successful verification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verified {
    /// The payer address, when the mechanism knows it.
    pub payer: Option<String>,
}

/// Inputs of [`FacilitatorMechanism::verify`] beyond the request.
#[derive(Clone, Copy, Debug)]
pub struct VerifyContext {
    /// The current time, for validity windows.
    pub now: UnixTime,
}

/// The facilitator side of a mechanism.
pub trait FacilitatorMechanism: Send + Sync {
    /// The scheme this mechanism serves.
    fn scheme(&self) -> &Scheme;

    /// The CAIP-2 namespace pattern its signers are grouped under in
    /// `/supported.signers`, e.g. `eip155:*`.
    fn family(&self) -> &NetworkPattern;

    /// The `extra` of the `/supported` kind for `network`.
    fn kind_extra(&self, network: &Network) -> Option<Object>;

    /// The facilitator's signer addresses on `network`.
    fn signers(&self, network: &Network) -> Vec<String>;

    /// Verifies a payment. Read-only: must not sign with a fee payer,
    /// broadcast or write any state.
    fn verify<'a>(
        &'a self,
        request: &'a PaymentRequest,
        ctx: &'a VerifyContext,
    ) -> BoxFuture<'a, Result<Result<Verified, Rejection>, Fault>>;

    /// The chain-specific half of settlement, driven by
    /// [`crate::settle::settle`].
    fn settlement(&self) -> &dyn Settlement;
}
