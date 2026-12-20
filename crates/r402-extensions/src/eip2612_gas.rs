//! The `eip2612GasSponsoring` extension: gasless Permit2 approval for
//! EIP-2612 tokens.
//!
//! A payer with zero native gas signs an off-chain EIP-2612 permit granting
//! the canonical Permit2 contract an allowance; the facilitator submits the
//! permit inside the proxy's `settleWithPermit` call, so approval and
//! settlement land atomically in one transaction. This crate carries only
//! the wire shape, extraction, pure validation and the server declaration;
//! all chain behaviour lives in r402-evm.
//!
//! Extraction mirrors upstream `extractEip2612GasSponsoringInfo`: the info
//! counts as data only when every client-populated field is present as a
//! non-empty string. A bare echo of the server declaration is never data.

use r402_core::error::AsErrorCode;
use r402_core::extension::Extension;
use r402_core::wire::Extensions;
use serde_json::{Value, json};

/// The extension key on the wire.
pub const EIP2612_GAS_SPONSORING_KEY: &str = "eip2612GasSponsoring";

/// The canonical Permit2 contract address, lowercased for comparison.
pub const CANONICAL_PERMIT2: &str = "0x000000000022d473030f116ddee9f6b43ac78ba3";

/// The schema version this implementation understands.
pub const VERSION: &str = "1";

macro_rules! eip2612_gas_errors {
    ($($(#[$doc:meta])* $variant:ident = $code:literal,)+) => {
        /// A wire error code emitted by the `eip2612GasSponsoring` extension.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum Eip2612GasError {
            $($(#[$doc])* $variant,)+
        }

        impl Eip2612GasError {
            /// Every code in the table, in table order.
            pub const ALL: &'static [Self] = &[$(Self::$variant,)+];

            /// The code as written on the wire.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $code,)+
                }
            }
        }
    };
}

eip2612_gas_errors! {
    /// A required info field is missing, has the wrong shape or the schema
    /// version is unsupported.
    InvalidExtensionFormat = "invalid_eip2612_extension_format",
    /// The info `from` differs from the payload's payer.
    FromMismatch = "eip2612_from_mismatch",
    /// The info `asset` differs from the accepted asset.
    AssetMismatch = "eip2612_asset_mismatch",
    /// The info `spender` is not the canonical Permit2 contract.
    SpenderNotPermit2 = "eip2612_spender_not_permit2",
    /// The permit deadline has expired or expires before propagation.
    DeadlineExpired = "eip2612_deadline_expired",
    /// The permit amount differs from the payment amount.
    AmountMismatch = "permit2_2612_amount_mismatch",
}

impl AsErrorCode for Eip2612GasError {
    fn error_code(&self) -> &'static str {
        self.as_str()
    }
}

/// Client-populated `eip2612GasSponsoring` info, as written on the wire.
///
/// Every field is a string exactly as transmitted; chain-typed parsing
/// happens in the mechanism crate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Eip2612GasSponsoringInfo {
    /// The address of the sender (token owner).
    pub from: String,
    /// The address of the ERC-20 token contract.
    pub asset: String,
    /// The spender, always the canonical Permit2 contract.
    pub spender: String,
    /// The amount to approve, a decimal uint256.
    pub amount: String,
    /// The EIP-2612 nonce of the sender, a decimal uint256.
    pub nonce: String,
    /// The unix timestamp the permit expires at, a decimal uint256.
    pub deadline: String,
    /// The 65-byte permit signature (r, s, v), hex.
    pub signature: String,
    /// The schema version, exactly [`VERSION`].
    pub version: String,
}

impl Eip2612GasSponsoringInfo {
    const FIELDS: [&'static str; 8] = [
        "from",
        "asset",
        "spender",
        "amount",
        "nonce",
        "deadline",
        "signature",
        "version",
    ];
}

/// Extracts the extension info from a payload's extensions.
///
/// Returns `Some` only when the extension key holds an object whose `info`
/// carries all eight client-populated fields as non-empty strings. Any other
/// shape — absent key, absent `info`, missing or empty or non-string fields —
/// is not data, so the payload takes the plain settlement path.
#[must_use]
pub fn extract(extensions: &Extensions) -> Option<Eip2612GasSponsoringInfo> {
    let info = extensions
        .0
        .get(EIP2612_GAS_SPONSORING_KEY)?
        .as_object()?
        .get("info")?
        .as_object()?;
    let field = |name: &str| match info.get(name) {
        Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
        _ => None,
    };
    Some(Eip2612GasSponsoringInfo {
        from: field("from")?,
        asset: field("asset")?,
        spender: field("spender")?,
        amount: field("amount")?,
        nonce: field("nonce")?,
        deadline: field("deadline")?,
        signature: field("signature")?,
        version: field("version")?,
    })
}

/// Validates the wire format of an extracted info: address shapes, decimal
/// shapes, the exact 65-byte signature length and the schema version.
///
/// # Errors
///
/// [`Eip2612GasError::InvalidExtensionFormat`] when any field violates its
/// shape.
pub fn validate_format(info: &Eip2612GasSponsoringInfo) -> Result<(), Eip2612GasError> {
    let address = |value: &str| {
        value.len() == 42
            && value.starts_with("0x")
            && value[2..].chars().all(|c| c.is_ascii_hexdigit())
    };
    let decimal = |value: &str| !value.is_empty() && value.chars().all(|c| c.is_ascii_digit());
    let valid = address(&info.from)
        && address(&info.asset)
        && address(&info.spender)
        && decimal(&info.amount)
        && decimal(&info.nonce)
        && decimal(&info.deadline)
        && info.signature.len() == 132
        && info.signature.starts_with("0x")
        && info.signature[2..].chars().all(|c| c.is_ascii_hexdigit())
        && info.version == VERSION;
    if valid {
        Ok(())
    } else {
        Err(Eip2612GasError::InvalidExtensionFormat)
    }
}

/// Address equality, case-insensitive: the wire carries no checksum
/// requirement, so casing never distinguishes addresses.
#[must_use]
pub fn address_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.chars()
            .zip(b.chars())
            .all(|(x, y)| x.eq_ignore_ascii_case(&y))
}

/// Parses a decimal uint256 string as `u64`, saturating at `u64::MAX` when
/// the value is too large: a saturated deadline still satisfies any
/// lower-bound check.
#[must_use]
pub fn decimal_u64_saturating(digits: &str) -> u64 {
    let normalized = digits.trim_start_matches('0');
    let normalized = if normalized.is_empty() {
        "0"
    } else {
        normalized
    };
    if normalized.len() > 20 {
        return u64::MAX;
    }
    normalized.parse().unwrap_or(u64::MAX)
}

/// Validates the extracted info against the settlement context.
///
/// - `payer` and `asset` are the payload's payer and the accepted asset,
///   compared case-insensitively.
/// - `not_before` is the earliest unix instant at which the deadline is
///   still acceptable; r402-evm passes `now + PROPAGATION_MARGIN_SECS`.
///
/// The permit amount is not compared here: it is a uint256, and the
/// mechanism crate compares it typed after parsing.
///
/// # Errors
///
/// The mismatch variant for the first failing field.
pub fn validate_fields(
    info: &Eip2612GasSponsoringInfo,
    payer: &str,
    asset: &str,
    not_before: u64,
) -> Result<(), Eip2612GasError> {
    if !address_eq(&info.from, payer) {
        return Err(Eip2612GasError::FromMismatch);
    }
    if !address_eq(&info.asset, asset) {
        return Err(Eip2612GasError::AssetMismatch);
    }
    if !address_eq(&info.spender, CANONICAL_PERMIT2) {
        return Err(Eip2612GasError::SpenderNotPermit2);
    }
    if decimal_u64_saturating(&info.deadline) < not_before {
        return Err(Eip2612GasError::DeadlineExpired);
    }
    Ok(())
}

/// The canonical server declaration, value-identical to the extension
/// specification's JSON (`specs/extensions/eip2612_gas_sponsoring.md`).
#[must_use]
pub fn declaration() -> Value {
    json!({
        "info": {
            "description": "The facilitator accepts EIP-2612 gasless Permit to `Permit2` canonical contract.",
            "version": "1"
        },
        "schema": {
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {
                "from": {
                    "type": "string",
                    "pattern": "^0x[a-fA-F0-9]{40}$",
                    "description": "The address of the sender."
                },
                "asset": {
                    "type": "string",
                    "pattern": "^0x[a-fA-F0-9]{40}$",
                    "description": "The address of the ERC-20 token contract."
                },
                "spender": {
                    "type": "string",
                    "pattern": "^0x[a-fA-F0-9]{40}$",
                    "description": "The address of the spender (Canonical Permit2)."
                },
                "amount": {
                    "type": "string",
                    "pattern": "^[0-9]+$",
                    "description": "The amount to approve (uint256). Typically MaxUint."
                },
                "nonce": {
                    "type": "string",
                    "pattern": "^[0-9]+$",
                    "description": "The current nonce of the sender."
                },
                "deadline": {
                    "type": "string",
                    "pattern": "^[0-9]+$",
                    "description": "The timestamp at which the signature expires."
                },
                "signature": {
                    "type": "string",
                    "pattern": "^0x[a-fA-F0-9]+$",
                    "description": "The 65-byte concatenated signature (r, s, v) as a hex string."
                },
                "version": {
                    "type": "string",
                    "pattern": "^[0-9]+(\\.[0-9]+)*$",
                    "description": "Schema version identifier."
                }
            },
            "required": ["from", "asset", "spender", "amount", "nonce", "deadline", "signature", "version"]
        }
    })
}

/// The extension as core's merge rule sees it. No field is additive: the
/// client may add the permit fields, never overwrite the server declaration.
#[derive(Clone, Copy, Debug, Default)]
pub struct Eip2612GasSponsoring;

impl Extension for Eip2612GasSponsoring {
    fn key(&self) -> &str {
        EIP2612_GAS_SPONSORING_KEY
    }
}

/// All info field names, for tests and documentation.
#[must_use]
pub const fn info_fields() -> [&'static str; 8] {
    Eip2612GasSponsoringInfo::FIELDS
}

#[cfg(test)]
mod tests {
    use super::*;
    use r402_core::wire::Extensions;

    const FROM: &str = "0x1111111111111111111111111111111111111111";
    const ASSET: &str = "0x2222222222222222222222222222222222222222";
    const SPENDER: &str = "0x000000000022D473030F116dDEE9F6B43aC78BA3";
    const SIG: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn info_json() -> serde_json::Map<String, Value> {
        let mut map = serde_json::Map::new();
        map.insert("from".into(), json!(FROM));
        map.insert("asset".into(), json!(ASSET));
        map.insert("spender".into(), json!(SPENDER));
        map.insert("amount".into(), json!("1000"));
        map.insert("nonce".into(), json!("0"));
        map.insert("deadline".into(), json!("9999999999"));
        map.insert("signature".into(), json!(SIG));
        map.insert("version".into(), json!("1"));
        map
    }

    fn extensions_with(info: Value) -> Extensions {
        let mut ext = serde_json::Map::new();
        let mut entry = serde_json::Map::new();
        entry.insert("info".into(), info);
        ext.insert(EIP2612_GAS_SPONSORING_KEY.into(), Value::Object(entry));
        Extensions(ext)
    }

    fn full_extensions() -> Extensions {
        extensions_with(Value::Object(info_json()))
    }

    #[test]
    fn extracts_complete_info() {
        let info = extract(&full_extensions()).expect("complete info extracts");
        assert_eq!(info.from, FROM);
        assert_eq!(info.amount, "1000");
        assert_eq!(info.version, "1");
    }

    #[test]
    fn bare_declaration_is_not_data() {
        // The server declaration carries only description and version; a
        // client echoing it verbatim must not trigger the extension path.
        let mut bare = serde_json::Map::new();
        bare.insert("description".into(), json!("..."));
        bare.insert("version".into(), json!("1"));
        assert_eq!(extract(&extensions_with(Value::Object(bare))), None);
    }

    #[test]
    fn absent_key_is_not_data() {
        assert_eq!(extract(&Extensions(serde_json::Map::new())), None);
    }

    #[test]
    fn missing_one_field_is_not_data() {
        let mut info = info_json();
        info.remove("signature");
        assert_eq!(extract(&extensions_with(Value::Object(info))), None);
    }

    #[test]
    fn empty_string_field_is_not_data() {
        let mut info = info_json();
        info.insert("nonce".into(), json!(""));
        assert_eq!(extract(&extensions_with(Value::Object(info))), None);
    }

    #[test]
    fn non_string_field_is_not_data() {
        let mut info = info_json();
        info.insert("amount".into(), json!(1000));
        assert_eq!(extract(&extensions_with(Value::Object(info))), None);
    }

    #[test]
    fn valid_format_passes() {
        let info = extract(&full_extensions()).expect("extract");
        validate_format(&info).expect("valid format");
    }

    #[test]
    fn format_rejections() {
        type Mutator = Box<dyn Fn(&mut Eip2612GasSponsoringInfo)>;

        let base = extract(&full_extensions()).expect("extract");
        let cases: Vec<Mutator> = vec![
            Box::new(|i| i.from = "0x1111".into()),
            Box::new(|i| i.from = "1111111111111111111111111111111111111111".into()),
            Box::new(|i| i.asset = "0xzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz".into()),
            Box::new(|i| i.spender = String::new()),
            Box::new(|i| i.amount = "0x10".into()),
            Box::new(|i| i.amount = "10a0".into()),
            Box::new(|i| i.nonce = "-1".into()),
            Box::new(|i| i.deadline = "1.5".into()),
            // 64 bytes instead of 65
            Box::new(|i| i.signature = i.signature[..130].into()),
            Box::new(|i| i.signature = "0xzz".repeat(66)),
            Box::new(|i| i.version = "2".into()),
            Box::new(|i| i.version = "1.0".into()),
        ];
        for (index, mutate) in cases.into_iter().enumerate() {
            let mut info = base.clone();
            mutate(&mut info);
            assert_eq!(
                validate_format(&info),
                Err(Eip2612GasError::InvalidExtensionFormat),
                "case {index}"
            );
        }
    }

    #[test]
    fn signature_of_exactly_65_bytes_passes() {
        let info = extract(&full_extensions()).expect("extract");
        assert_eq!(info.signature.len(), 132);
        validate_format(&info).expect("65-byte signature valid");
    }

    #[test]
    fn address_equality_is_case_insensitive() {
        assert!(address_eq(SPENDER, CANONICAL_PERMIT2));
        assert!(!address_eq(FROM, ASSET));
    }

    #[test]
    fn field_validation() {
        let info = extract(&full_extensions()).expect("extract");
        validate_fields(&info, FROM, ASSET, 100).expect("valid");

        assert_eq!(
            validate_fields(&info, ASSET, ASSET, 100),
            Err(Eip2612GasError::FromMismatch)
        );
        assert_eq!(
            validate_fields(&info, FROM, FROM, 100),
            Err(Eip2612GasError::AssetMismatch)
        );
        let mut wrong_spender = info.clone();
        wrong_spender.spender = FROM.into();
        assert_eq!(
            validate_fields(&wrong_spender, FROM, ASSET, 100),
            Err(Eip2612GasError::SpenderNotPermit2)
        );
        assert_eq!(
            validate_fields(&info, FROM, ASSET, 10_000_000_000),
            Err(Eip2612GasError::DeadlineExpired)
        );
        // The deadline boundary is inclusive: exactly not_before passes.
        validate_fields(&info, FROM, ASSET, 9_999_999_999).expect("boundary passes");
    }

    #[test]
    fn huge_deadline_saturates_and_passes() {
        let mut info = extract(&full_extensions()).expect("extract");
        info.deadline = "1".repeat(80);
        validate_fields(&info, FROM, ASSET, u64::MAX).expect("saturated deadline passes");
    }

    #[test]
    fn deadline_decimal_parsing() {
        assert_eq!(decimal_u64_saturating("0"), 0);
        assert_eq!(decimal_u64_saturating("007"), 7);
        assert_eq!(decimal_u64_saturating("18446744073709551615"), u64::MAX);
        assert_eq!(decimal_u64_saturating("18446744073709551616"), u64::MAX);
        assert_eq!(decimal_u64_saturating(&"9".repeat(78)), u64::MAX);
    }

    #[test]
    fn declaration_matches_spec() {
        // The spec's declaration JSON, copied verbatim from
        // specs/extensions/eip2612_gas_sponsoring.md at upstream pin
        // b2028c6a. Value equality is what matters; serde_json sorts keys.
        let spec: Value = serde_json::from_str(
            r#"{
              "info": {
                "description": "The facilitator accepts EIP-2612 gasless Permit to `Permit2` canonical contract.",
                "version": "1"
              },
              "schema": {
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object",
                "properties": {
                  "from": {
                    "type": "string",
                    "pattern": "^0x[a-fA-F0-9]{40}$",
                    "description": "The address of the sender."
                  },
                  "asset": {
                    "type": "string",
                    "pattern": "^0x[a-fA-F0-9]{40}$",
                    "description": "The address of the ERC-20 token contract."
                  },
                  "spender": {
                    "type": "string",
                    "pattern": "^0x[a-fA-F0-9]{40}$",
                    "description": "The address of the spender (Canonical Permit2)."
                  },
                  "amount": {
                    "type": "string",
                    "pattern": "^[0-9]+$",
                    "description": "The amount to approve (uint256). Typically MaxUint."
                  },
                  "nonce": {
                    "type": "string",
                    "pattern": "^[0-9]+$",
                    "description": "The current nonce of the sender."
                  },
                  "deadline": {
                    "type": "string",
                    "pattern": "^[0-9]+$",
                    "description": "The timestamp at which the signature expires."
                  },
                  "signature": {
                    "type": "string",
                    "pattern": "^0x[a-fA-F0-9]+$",
                    "description": "The 65-byte concatenated signature (r, s, v) as a hex string."
                  },
                  "version": {
                    "type": "string",
                    "pattern": "^[0-9]+(\\.[0-9]+)*$",
                    "description": "Schema version identifier."
                  }
                },
                "required": [
                  "from",
                  "asset",
                  "spender",
                  "amount",
                  "nonce",
                  "deadline",
                  "signature",
                  "version"
                ]
              }
            }"#,
        )
        .expect("spec JSON parses");
        assert_eq!(declaration(), spec);
    }

    #[test]
    fn error_codes_are_upstream_spellings() {
        let expected = [
            (
                Eip2612GasError::InvalidExtensionFormat,
                "invalid_eip2612_extension_format",
            ),
            (Eip2612GasError::FromMismatch, "eip2612_from_mismatch"),
            (Eip2612GasError::AssetMismatch, "eip2612_asset_mismatch"),
            (
                Eip2612GasError::SpenderNotPermit2,
                "eip2612_spender_not_permit2",
            ),
            (Eip2612GasError::DeadlineExpired, "eip2612_deadline_expired"),
            (
                Eip2612GasError::AmountMismatch,
                "permit2_2612_amount_mismatch",
            ),
        ];
        for (error, code) in expected {
            assert_eq!(error.error_code(), code);
        }
        assert_eq!(Eip2612GasError::ALL.len(), 6);
    }

    #[test]
    fn extension_trait_key() {
        assert_eq!(Eip2612GasSponsoring.key(), EIP2612_GAS_SPONSORING_KEY);
        assert_eq!(Eip2612GasSponsoring.additive_fields(), Vec::<&str>::new());
    }

    #[test]
    fn merge_participation() {
        use r402_core::extension::merge;
        let server = Extensions(
            serde_json::json!({
                EIP2612_GAS_SPONSORING_KEY: declaration()
            })
            .as_object()
            .expect("object")
            .clone(),
        );
        let client = Extensions(
            serde_json::json!({
                EIP2612_GAS_SPONSORING_KEY: {
                    "info": {
                        "from": FROM,
                        "version": "malicious-client-version"
                    }
                }
            })
            .as_object()
            .expect("object")
            .clone(),
        );
        let merged = merge(&server, &client, &[&Eip2612GasSponsoring]);
        let info = merged
            .0
            .get(EIP2612_GAS_SPONSORING_KEY)
            .and_then(|entry| entry.get("info"))
            .expect("merged info");
        let declaration = declaration();
        let declared = declaration
            .get("info")
            .and_then(|entry| entry.get("description"))
            .and_then(Value::as_str);
        // Client adds the missing field; the server leaf wins the collision.
        assert_eq!(info.get("from").and_then(Value::as_str), Some(FROM));
        assert_eq!(info.get("version").and_then(Value::as_str), Some("1"));
        assert_eq!(info.get("description").and_then(Value::as_str), declared);
    }
    mod proptest_arbitrary_json {
        use proptest::prelude::*;

        use super::*;

        fn arb_json() -> impl Strategy<Value = Value> {
            let leaf = prop_oneof![
                Just(Value::Null),
                any::<bool>().prop_map(Value::from),
                any::<i64>().prop_map(Value::from),
                any::<f64>()
                    .prop_filter("finite", |f| f.is_finite())
                    .prop_map(|f| json!(f)),
                ".*".prop_map(Value::from),
            ];
            leaf.prop_recursive(4, 32, 8, |inner| {
                prop_oneof![
                    prop::collection::vec(inner.clone(), 0..6).prop_map(Value::from),
                    prop::collection::btree_map(".*", inner, 0..6)
                        .prop_map(|map| { Value::Object(map.into_iter().collect()) }),
                ]
            })
        }

        proptest! {
            /// Extraction over arbitrary JSON never panics, and whatever it
            /// accepts always carries the exact string shape the specification
            /// requires: extraction implies presence, never validity.
            #[test]
            fn extraction_never_panics_and_presence_means_shape(
                key in "[a-zA-Z]{0,12}",
                value in arb_json(),
            ) {
                let mut outer = serde_json::Map::new();
                outer.insert(
                    "eip2612GasSponsoring".to_owned(),
                    json!({"info": value}),
                );
                if !key.is_empty() {
                    outer.insert(key, json!({"info": "noise"}));
                }
                let extensions = Extensions(outer);
                if let Some(info) = extract(&extensions) {
                    // Extraction implies presence: every required client field
                    // was found with its expected string shape. Running the
                    // validator on whatever was found must be total — a
                    // verdict, never a panic.
                    let _verdict = validate_format(&info);
                }
            }
        }
    }
}
