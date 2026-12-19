//! The closed set of x402 v2 wire types.
//!
//! Field names follow the core specification exactly. Serialisation never
//! emits `null`: absent optional fields are omitted. Deserialisation reads
//! `null` as absent for optional fields, rejects wrongly typed fields and
//! ignores unknown fields; extension data is carried verbatim. Scheme
//! specific data (`extra`, `payload`) stays a JSON object at this layer and
//! is parsed by the mechanism that owns it.
//!
//! Every message decodes through [`Message::from_json`], which bounds the
//! input size and nesting depth, rejects any `x402Version` other than the
//! number `2` with `invalid_x402_version`, and checks the field limits of
//! [`crate::limits`] and the invariants of each type.

use std::collections::BTreeMap;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::amount::Amount;
use crate::error::{ErrorCode, Rejection};
use crate::limits::{
    MAX_ACCEPTS, MAX_DISPLAY_NAME_CHARS, MAX_EXTENSIONS, MAX_ICON_URL_CHARS, MAX_ID_BYTES,
    MAX_JSON_BYTES, MAX_JSON_DEPTH, MAX_KINDS, MAX_TAGS, MAX_TEXT_BYTES, MAX_URL_BYTES,
};
use crate::network::{Network, NetworkPattern};
use crate::scheme::Scheme;
use crate::version::X402Version;

/// A JSON object of scheme-specific data.
pub type Object = Map<String, Value>;

/// Why a message could not be decoded, with the wire code a facilitator or
/// resource server answers it with.
#[derive(Debug, thiserror::Error)]
#[error("{reason}")]
pub struct DecodeError {
    code: ErrorCode,
    reason: Reason,
}

impl DecodeError {
    pub(crate) const fn new(code: ErrorCode, reason: Reason) -> Self {
        Self { code, reason }
    }

    /// The wire code for this failure: `invalid_x402_version` for a wrong
    /// version, `invalid_payment_requirements` for malformed requirements,
    /// `invalid_payload` otherwise.
    #[must_use]
    pub const fn code(&self) -> ErrorCode {
        self.code
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Reason {
    #[error("input is {len} bytes, more than the limit of {max}")]
    TooLarge { len: usize, max: usize },
    #[error("header value is not standard base64")]
    Base64,
    #[error("malformed JSON: {0}")]
    Syntax(serde_json::Error),
    #[error("JSON nesting is deeper than {MAX_JSON_DEPTH}")]
    TooDeep,
    #[error("x402Version must be the number 2")]
    Version,
    #[error("invalid message: {0}")]
    Shape(serde_json::Error),
    #[error("{field} exceeds its limit of {max}")]
    Limit { field: &'static str, max: usize },
    #[error("{field} must not be empty")]
    Empty { field: &'static str },
    #[error("{0}")]
    Invariant(&'static str),
}

mod sealed {
    use serde_json::Value;

    use super::DecodeError;
    use crate::error::ErrorCode;

    #[allow(unreachable_pub, reason = "sealed trait: public in a private module")]
    pub trait Sealed: Sized {
        const MALFORMED: ErrorCode;
        const VERSION_PATHS: &'static [&'static [&'static str]];

        fn malformed_code(_value: &Value) -> ErrorCode {
            Self::MALFORMED
        }

        fn check(&self) -> Result<(), DecodeError>;
    }
}

/// A top-level x402 message that can be decoded from untrusted JSON.
pub trait Message: Serialize + DeserializeOwned + sealed::Sealed {
    /// Decodes and validates a message.
    ///
    /// # Errors
    ///
    /// A [`DecodeError`] whose [`code`](DecodeError::code) is the wire code
    /// to answer the sender with.
    fn from_json(bytes: &[u8]) -> Result<Self, DecodeError> {
        if bytes.len() > MAX_JSON_BYTES {
            return Err(DecodeError::new(
                Self::MALFORMED,
                Reason::TooLarge {
                    len: bytes.len(),
                    max: MAX_JSON_BYTES,
                },
            ));
        }
        let value: Value = serde_json::from_slice(bytes)
            .map_err(|e| DecodeError::new(Self::MALFORMED, Reason::Syntax(e)))?;
        if depth(&value) > MAX_JSON_DEPTH {
            return Err(DecodeError::new(Self::MALFORMED, Reason::TooDeep));
        }
        for path in Self::VERSION_PATHS {
            let found = path.iter().try_fold(&value, |v, key| v.get(key));
            if found.is_some_and(|v| v.as_u64() != Some(X402Version::NUMBER)) {
                return Err(DecodeError::new(
                    ErrorCode::InvalidX402Version,
                    Reason::Version,
                ));
            }
        }
        let message = Self::deserialize(&value)
            .map_err(|e| DecodeError::new(Self::malformed_code(&value), Reason::Shape(e)))?;
        message.check()?;
        Ok(message)
    }
}

fn depth(value: &Value) -> usize {
    let mut deepest = 0;
    let mut stack = vec![(value, 1_usize)];
    while let Some((v, level)) = stack.pop() {
        deepest = deepest.max(level);
        match v {
            Value::Array(items) => stack.extend(items.iter().map(|i| (i, level + 1))),
            Value::Object(map) => stack.extend(map.values().map(|i| (i, level + 1))),
            _ => {}
        }
    }
    deepest
}

struct Checker(ErrorCode);

impl Checker {
    const fn fail(&self, reason: Reason) -> DecodeError {
        DecodeError::new(self.0, reason)
    }

    const fn text(&self, field: &'static str, value: &str, max: usize) -> Result<(), DecodeError> {
        if value.len() > max {
            Err(self.fail(Reason::Limit { field, max }))
        } else {
            Ok(())
        }
    }

    const fn id(&self, field: &'static str, value: &str) -> Result<(), DecodeError> {
        if value.is_empty() {
            return Err(self.fail(Reason::Empty { field }));
        }
        self.text(field, value, MAX_ID_BYTES)
    }

    fn opt_text(
        &self,
        field: &'static str,
        value: Option<&str>,
        max: usize,
    ) -> Result<(), DecodeError> {
        value.map_or(Ok(()), |v| self.text(field, v, max))
    }

    const fn count(&self, field: &'static str, len: usize, max: usize) -> Result<(), DecodeError> {
        if len > max {
            Err(self.fail(Reason::Limit { field, max }))
        } else {
            Ok(())
        }
    }

    fn extensions(&self, extensions: Option<&Extensions>) -> Result<(), DecodeError> {
        let Some(extensions) = extensions else {
            return Ok(());
        };
        self.count("extensions", extensions.0.len(), MAX_EXTENSIONS)?;
        extensions
            .0
            .keys()
            .try_for_each(|key| self.id("extensions key", key))
    }
}

/// Protocol extension data keyed by extension identifier.
///
/// In a [`PaymentRequired`] every value is a declaration `{info, schema}`
/// with both members objects; elsewhere the values are carried verbatim.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Extensions(pub Object);

/// Facilitator-side extension outcomes, carried in the
/// `EXTENSION-RESPONSES` sidechannel and never forwarded to buyers.
///
/// No other wire type has a field for this data, so it cannot be
/// serialised into a buyer-facing message by accident.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ExtensionResponses(pub Object);

/// Describes the protected resource.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceInfo {
    /// URL of the protected resource.
    pub url: String,
    /// Human-readable description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// MIME type of the response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    /// Name of the hosting service; printable ASCII, at most 32 characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_name: Option<String>,
    /// Discovery tags; at most 5, each printable ASCII of at most 32
    /// characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    /// Absolute `http`/`https` icon URL of at most 2048 characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_url: Option<String>,
}

/// Why a [`ResourceInfo`] breaks the display rules of the core
/// specification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ResourceInfoError {
    /// `serviceName` is empty, longer than 32 characters or not printable
    /// ASCII.
    #[error("serviceName must be 1-32 printable ASCII characters")]
    ServiceName,
    /// More than five tags, or a tag that is empty, longer than 32
    /// characters or not printable ASCII.
    #[error("tags must be at most 5 entries of 1-32 printable ASCII characters")]
    Tags,
    /// `iconUrl` is longer than 2048 characters or not an absolute
    /// `http`/`https` URL.
    #[error("iconUrl must be an absolute http or https URL of at most 2048 characters")]
    IconUrl,
}

fn printable_name(s: &str) -> bool {
    (1..=MAX_DISPLAY_NAME_CHARS).contains(&s.len()) && s.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

impl ResourceInfo {
    /// Checks the display rules of the core specification (`serviceName`,
    /// `tags`, `iconUrl`).
    ///
    /// Decoding does not apply these rules: a client must not refuse to pay
    /// because of out-of-spec display metadata. Resource servers call this
    /// when they build their configuration.
    ///
    /// # Errors
    ///
    /// The first rule the resource breaks.
    pub fn validate(&self) -> Result<(), ResourceInfoError> {
        if self
            .service_name
            .as_deref()
            .is_some_and(|name| !printable_name(name))
        {
            return Err(ResourceInfoError::ServiceName);
        }
        if self
            .tags
            .as_ref()
            .is_some_and(|tags| tags.len() > MAX_TAGS || !tags.iter().all(|t| printable_name(t)))
        {
            return Err(ResourceInfoError::Tags);
        }
        if let Some(icon) = &self.icon_url {
            let absolute = ["https://", "http://"].iter().any(|scheme| {
                icon.get(..scheme.len())
                    .is_some_and(|p| p.eq_ignore_ascii_case(scheme))
                    && icon.len() > scheme.len()
            });
            if icon.chars().count() > MAX_ICON_URL_CHARS || !absolute {
                return Err(ResourceInfoError::IconUrl);
            }
        }
        Ok(())
    }

    fn check(&self, c: &Checker) -> Result<(), DecodeError> {
        if self.url.is_empty() {
            return Err(c.fail(Reason::Empty {
                field: "resource.url",
            }));
        }
        c.text("resource.url", &self.url, MAX_URL_BYTES)?;
        c.opt_text(
            "resource.description",
            self.description.as_deref(),
            MAX_TEXT_BYTES,
        )?;
        c.opt_text(
            "resource.mimeType",
            self.mime_type.as_deref(),
            MAX_TEXT_BYTES,
        )?;
        c.opt_text(
            "resource.serviceName",
            self.service_name.as_deref(),
            MAX_TEXT_BYTES,
        )?;
        c.opt_text("resource.iconUrl", self.icon_url.as_deref(), MAX_URL_BYTES)?;
        if let Some(tags) = &self.tags {
            c.count("resource.tags", tags.len(), MAX_EXTENSIONS)?;
            tags.iter()
                .try_for_each(|t| c.text("resource.tags", t, MAX_TEXT_BYTES))?;
        }
        Ok(())
    }
}

/// One acceptable way to pay: an entry of `accepts`, the `accepted` echo
/// of a payload, or the requirements a resource server sends to its
/// facilitator.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaymentRequirements {
    /// Payment scheme.
    pub scheme: Scheme,
    /// CAIP-2 network.
    pub network: Network,
    /// Amount in atomic units of `asset`.
    pub amount: Amount,
    /// Asset identifier (token address, mint, currency code).
    pub asset: String,
    /// Recipient.
    pub pay_to: String,
    /// Maximum time in seconds allowed for completing the payment; at
    /// least 1.
    pub max_timeout_seconds: u64,
    /// Scheme-specific data; `assetTransferMethod` and `paymentFlow` are
    /// reserved protocol keys (see [`crate::flow`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<Object>,
}

impl PaymentRequirements {
    fn check(&self, c: &Checker) -> Result<(), DecodeError> {
        c.id("asset", &self.asset)?;
        c.id("payTo", &self.pay_to)?;
        if self.max_timeout_seconds == 0 {
            return Err(c.fail(Reason::Invariant("maxTimeoutSeconds must be at least 1")));
        }
        Ok(())
    }
}

/// The 402 answer: what the resource costs and how it can be paid.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaymentRequired {
    /// Always `2`.
    pub x402_version: X402Version,
    /// Why payment is required. Resource servers put the failing wire code
    /// here after a rejected payment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The protected resource.
    pub resource: ResourceInfo,
    /// Acceptable payment requirements; non-empty.
    pub accepts: Vec<PaymentRequirements>,
    /// Extension declarations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extensions: Option<Extensions>,
}

impl sealed::Sealed for PaymentRequired {
    const MALFORMED: ErrorCode = ErrorCode::InvalidPayload;
    const VERSION_PATHS: &'static [&'static [&'static str]] = &[&["x402Version"]];

    fn check(&self) -> Result<(), DecodeError> {
        let c = Checker(Self::MALFORMED);
        c.opt_text("error", self.error.as_deref(), MAX_TEXT_BYTES)?;
        self.resource.check(&c)?;
        if self.accepts.is_empty() {
            return Err(c.fail(Reason::Empty { field: "accepts" }));
        }
        c.count("accepts", self.accepts.len(), MAX_ACCEPTS)?;
        self.accepts.iter().try_for_each(|r| r.check(&c))?;
        c.extensions(self.extensions.as_ref())?;
        let declarations_ok =
            self.extensions
                .iter()
                .flat_map(|e| e.0.values())
                .all(|declaration| {
                    declaration.get("info").is_some_and(Value::is_object)
                        && declaration.get("schema").is_some_and(Value::is_object)
                });
        if declarations_ok {
            Ok(())
        } else {
            Err(c.fail(Reason::Invariant(
                "each extension declaration needs object info and schema",
            )))
        }
    }
}

impl Message for PaymentRequired {}

/// The buyer's payment: the chosen requirements and the scheme payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaymentPayload {
    /// Always `2`.
    pub x402_version: X402Version,
    /// The resource being paid for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<ResourceInfo>,
    /// The requirements the buyer chose, echoed verbatim.
    pub accepted: PaymentRequirements,
    /// Scheme-specific payment data.
    pub payload: Object,
    /// Extension data echoed from the server, plus client additions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extensions: Option<Extensions>,
}

impl PaymentPayload {
    fn check_with(&self, c: &Checker) -> Result<(), DecodeError> {
        if let Some(resource) = &self.resource {
            resource.check(c)?;
        }
        self.accepted.check(c)?;
        c.extensions(self.extensions.as_ref())
    }
}

impl sealed::Sealed for PaymentPayload {
    const MALFORMED: ErrorCode = ErrorCode::InvalidPayload;
    const VERSION_PATHS: &'static [&'static [&'static str]] = &[&["x402Version"]];

    fn check(&self) -> Result<(), DecodeError> {
        self.check_with(&Checker(Self::MALFORMED))
    }
}

impl Message for PaymentPayload {}

/// The body of `POST /verify` and `POST /settle`: the buyer's payload and
/// the resource server's own requirements, which are authoritative.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaymentRequest {
    /// Always `2`; must equal `paymentPayload.x402Version`.
    pub x402_version: X402Version,
    /// The buyer's payment.
    pub payment_payload: PaymentPayload,
    /// The requirements the resource server matched the payment against.
    pub payment_requirements: PaymentRequirements,
}

impl sealed::Sealed for PaymentRequest {
    const MALFORMED: ErrorCode = ErrorCode::InvalidPayload;
    const VERSION_PATHS: &'static [&'static [&'static str]] =
        &[&["x402Version"], &["paymentPayload", "x402Version"]];

    fn malformed_code(value: &Value) -> ErrorCode {
        let requirements_ok = value
            .get("paymentRequirements")
            .is_some_and(|r| PaymentRequirements::deserialize(r).is_ok());
        if requirements_ok {
            ErrorCode::InvalidPayload
        } else {
            ErrorCode::InvalidPaymentRequirements
        }
    }

    fn check(&self) -> Result<(), DecodeError> {
        self.payment_requirements
            .check(&Checker(ErrorCode::InvalidPaymentRequirements))?;
        self.payment_payload
            .check_with(&Checker(ErrorCode::InvalidPayload))
    }
}

impl Message for PaymentRequest {}

/// The facilitator's answer to `POST /verify`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyResponse {
    /// Whether the payment is valid.
    pub is_valid: bool,
    /// Wire code when invalid; absent when valid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalid_reason: Option<String>,
    /// Diagnostic for operators; clients must not match on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalid_message: Option<String>,
    /// Payer address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payer: Option<String>,
    /// Extension data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extensions: Option<Extensions>,
    /// Scheme-specific data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<Object>,
}

impl VerifyResponse {
    /// The answer for a rejected payment.
    #[must_use]
    pub fn invalid(rejection: &Rejection) -> Self {
        Self {
            is_valid: false,
            invalid_reason: Some(rejection.code().to_owned()),
            invalid_message: rejection.message().map(str::to_owned),
            payer: rejection.payer().map(str::to_owned),
            extensions: None,
            extra: None,
        }
    }
}

impl sealed::Sealed for VerifyResponse {
    const MALFORMED: ErrorCode = ErrorCode::InvalidPayload;
    const VERSION_PATHS: &'static [&'static [&'static str]] = &[];

    fn check(&self) -> Result<(), DecodeError> {
        let c = Checker(Self::MALFORMED);
        if self.is_valid && self.invalid_reason.is_some() {
            return Err(c.fail(Reason::Invariant("a valid result carries no invalidReason")));
        }
        c.opt_text(
            "invalidReason",
            self.invalid_reason.as_deref(),
            MAX_ID_BYTES,
        )?;
        c.opt_text(
            "invalidMessage",
            self.invalid_message.as_deref(),
            MAX_TEXT_BYTES,
        )?;
        c.opt_text("payer", self.payer.as_deref(), MAX_ID_BYTES)?;
        c.extensions(self.extensions.as_ref())
    }
}

impl Message for VerifyResponse {}

/// The result of a settlement: the facilitator's answer to
/// `POST /settle` and the value of the `PAYMENT-RESPONSE` header.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettleResponse {
    /// Whether the settlement succeeded.
    pub success: bool,
    /// Wire code when the settlement failed; absent on success.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_reason: Option<String>,
    /// Diagnostic for operators; clients must not match on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// Payer address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payer: Option<String>,
    /// Transaction reference; empty when nothing was broadcast, never empty
    /// with `settlement_pending`.
    pub transaction: String,
    /// CAIP-2 network.
    pub network: Network,
    /// Amount actually settled, in atomic units, where applicable. An
    /// empty string, as some scheme bindings send, reads as absent.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "empty_as_absent"
    )]
    pub amount: Option<Amount>,
    /// Extension data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extensions: Option<Extensions>,
    /// Scheme-specific data. Not in the core field table, but used by the
    /// batch-settlement bindings and modelled by every SDK.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<Object>,
}

impl SettleResponse {
    /// A successful zero charge: validation succeeded and nothing was
    /// broadcast. This is the only success constructor with an empty
    /// transaction reference.
    #[must_use]
    pub fn no_charge(network: Network, payer: Option<String>) -> Self {
        Self {
            success: true,
            error_reason: None,
            error_message: None,
            payer,
            transaction: String::new(),
            network,
            amount: Some(Amount::from(0_u64)),
            extensions: None,
            extra: None,
        }
    }

    /// A failed settlement on `network`, with the transaction reference
    /// when one was broadcast.
    #[must_use]
    pub fn failure(network: Network, rejection: &Rejection, transaction: Option<&str>) -> Self {
        Self {
            success: false,
            error_reason: Some(rejection.code().to_owned()),
            error_message: rejection.message().map(str::to_owned),
            payer: rejection.payer().map(str::to_owned),
            transaction: transaction.unwrap_or_default().to_owned(),
            network,
            amount: None,
            extensions: None,
            extra: None,
        }
    }
}

impl sealed::Sealed for SettleResponse {
    const MALFORMED: ErrorCode = ErrorCode::InvalidPayload;
    const VERSION_PATHS: &'static [&'static [&'static str]] = &[];

    fn check(&self) -> Result<(), DecodeError> {
        let c = Checker(Self::MALFORMED);
        if self.success && self.error_reason.is_some() {
            return Err(c.fail(Reason::Invariant(
                "a successful settlement carries no errorReason",
            )));
        }
        let pending = self.error_reason.as_deref() == Some(ErrorCode::SettlementPending.as_str());
        if pending && self.transaction.is_empty() {
            return Err(c.fail(Reason::Invariant(
                "settlement_pending requires a transaction",
            )));
        }
        c.opt_text("errorReason", self.error_reason.as_deref(), MAX_ID_BYTES)?;
        c.opt_text(
            "errorMessage",
            self.error_message.as_deref(),
            MAX_TEXT_BYTES,
        )?;
        c.opt_text("payer", self.payer.as_deref(), MAX_ID_BYTES)?;
        c.text("transaction", &self.transaction, MAX_ID_BYTES)?;
        c.extensions(self.extensions.as_ref())
    }
}

impl Message for SettleResponse {}

/// One scheme and network a facilitator serves.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupportedKind {
    /// Always `2`.
    pub x402_version: X402Version,
    /// Payment scheme.
    pub scheme: Scheme,
    /// CAIP-2 network.
    pub network: Network,
    /// Scheme-specific configuration (fee payer, domain, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<Object>,
}

/// The facilitator's answer to `GET /supported`.
///
/// Serialisation always emits `kinds`, `extensions` and `signers`.
/// Decoding is lenient where facilitators in the field differ: missing
/// `extensions` or `signers` read as empty, and kinds of other protocol
/// versions are skipped.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupportedResponse {
    /// Supported scheme and network pairs of protocol version 2.
    #[serde(deserialize_with = "v2_kinds")]
    pub kinds: Vec<SupportedKind>,
    /// Identifiers of the extensions the facilitator implements.
    #[serde(default)]
    pub extensions: Vec<String>,
    /// Signer addresses per CAIP-2 pattern; informational.
    #[serde(default)]
    pub signers: BTreeMap<NetworkPattern, Vec<String>>,
}

fn empty_as_absent<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Amount>, D::Error> {
    match Option::<String>::deserialize(deserializer)? {
        None => Ok(None),
        Some(s) if s.is_empty() => Ok(None),
        Some(s) => s.parse().map(Some).map_err(serde::de::Error::custom),
    }
}

fn v2_kinds<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<SupportedKind>, D::Error> {
    let raw = Vec::<Value>::deserialize(deserializer)?;
    raw.iter()
        .filter(|kind| {
            kind.get("x402Version")
                .and_then(Value::as_u64)
                .is_none_or(|v| v == X402Version::NUMBER)
        })
        .map(|kind| SupportedKind::deserialize(kind).map_err(serde::de::Error::custom))
        .collect()
}

impl sealed::Sealed for SupportedResponse {
    const MALFORMED: ErrorCode = ErrorCode::InvalidPayload;
    const VERSION_PATHS: &'static [&'static [&'static str]] = &[];

    fn check(&self) -> Result<(), DecodeError> {
        let c = Checker(Self::MALFORMED);
        c.count("kinds", self.kinds.len(), MAX_KINDS)?;
        c.count("extensions", self.extensions.len(), MAX_EXTENSIONS)?;
        self.extensions
            .iter()
            .try_for_each(|e| c.id("extensions", e))?;
        c.count("signers", self.signers.len(), MAX_KINDS)?;
        self.signers.values().try_for_each(|addresses| {
            c.count("signers", addresses.len(), MAX_KINDS)?;
            addresses.iter().try_for_each(|a| c.id("signers", a))
        })
    }
}

impl Message for SupportedResponse {}

impl sealed::Sealed for ExtensionResponses {
    const MALFORMED: ErrorCode = ErrorCode::InvalidPayload;
    const VERSION_PATHS: &'static [&'static [&'static str]] = &[];

    fn check(&self) -> Result<(), DecodeError> {
        let c = Checker(Self::MALFORMED);
        c.count("extension responses", self.0.len(), MAX_EXTENSIONS)?;
        self.0
            .keys()
            .try_for_each(|k| c.id("extension responses key", k))?;
        if self.0.values().all(Value::is_object) {
            Ok(())
        } else {
            Err(c.fail(Reason::Invariant("each extension response is an object")))
        }
    }
}

impl Message for ExtensionResponses {}
