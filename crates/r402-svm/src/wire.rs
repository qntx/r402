//! Scheme-specific JSON wire types for Solana `exact`.

use std::str::FromStr;

use r402_core::error::{ErrorCode, Rejection};
use r402_core::wire::Object;
use serde_json::{Map, Value, json};
use solana_address::Address;

use crate::error::SvmErrorCode;

/// Maximum byte length of a seller memo.
pub const MAX_MEMO_BYTES: usize = 256;
/// Maximum number of split recipients.
pub const MAX_SPLITS: usize = 8;
/// Maximum byte length of a split display memo.
pub const MAX_SPLIT_MEMO_BYTES: usize = 566;
/// Maximum base64 length accepted before version inspection.
///
/// This is the base64 length of a 4096-byte version-1 transaction so an oversized v1 can
/// still reach the version rule; legacy and v0 are later capped at 1232 bytes.
pub const MAX_TRANSACTION_BASE64: usize = 5464;
/// Maximum serialized size of legacy and version-0 transactions.
pub const MAX_LEGACY_V0_BYTES: usize = 1232;

fn rejection(code: SvmErrorCode) -> Rejection {
    Rejection::new(&code)
}

fn invalid_requirements() -> Rejection {
    Rejection::new(&ErrorCode::InvalidPaymentRequirements)
}

fn string_field<'a>(object: &'a Object, key: &str) -> Option<&'a str> {
    object.get(key).and_then(Value::as_str)
}

/// The payload object of an exact SVM payment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExactSvmPayload {
    /// Base64 serialized partially signed transaction.
    pub transaction: String,
}

impl ExactSvmPayload {
    /// Parses the buyer payload object. Unknown fields are ignored.
    ///
    /// # Errors
    /// Returns `transaction_could_not_be_decoded` for a missing, non-string or oversized field.
    pub fn from_object(object: &Object) -> Result<Self, Rejection> {
        let transaction = string_field(object, "transaction")
            .filter(|value| value.len() <= MAX_TRANSACTION_BASE64)
            .ok_or_else(|| rejection(SvmErrorCode::TransactionCouldNotBeDecoded))?;
        Ok(Self {
            transaction: transaction.to_owned(),
        })
    }

    /// Serializes the payload object.
    #[must_use]
    pub fn to_object(&self) -> Object {
        let mut out = Map::new();
        out.insert(
            "transaction".to_owned(),
            Value::String(self.transaction.clone()),
        );
        out
    }
}

/// A declared split recipient.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Split {
    /// Recipient wallet owner.
    pub pay_to: Address,
    /// Exact carve-out amount.
    pub amount: u64,
    /// Display label; never emitted on chain.
    pub memo: Option<String>,
    /// Whether the fee payer may fund this recipient's ATA.
    pub ata_creation_required: bool,
}

/// One payment leg, primary first and then splits in requirements order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Leg {
    /// Recipient wallet owner.
    pub owner: Address,
    /// Required amount in base units.
    pub amount: u64,
    /// Whether this is the primary merchant leg.
    pub primary: bool,
    /// Whether ATA creation may be sponsor-funded.
    pub ata_creation_required: bool,
}

/// The set of transaction message versions advertised or accepted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TransactionVersions {
    v0: bool,
    v1: bool,
}

impl TransactionVersions {
    /// Version 0 only.
    pub const V0: Self = Self {
        v0: true,
        v1: false,
    };

    /// Whether the set contains `version`.
    #[must_use]
    pub const fn contains(self, version: u8) -> bool {
        (version == 0 && self.v0) || (version == 1 && self.v1)
    }

    /// Parses a JSON array of integer versions 0 and 1.
    ///
    /// # Errors
    /// Returns `unsupported_transaction_version` for malformed or empty input.
    pub fn parse(value: &Value) -> Result<Self, Rejection> {
        let items = value
            .as_array()
            .ok_or_else(|| rejection(SvmErrorCode::UnsupportedTransactionVersion))?;
        let mut out = Self::default();
        for item in items {
            match item.as_u64() {
                Some(0) => out.v0 = true,
                Some(1) => out.v1 = true,
                _ => return Err(rejection(SvmErrorCode::UnsupportedTransactionVersion)),
            }
        }
        if out == Self::default() {
            return Err(rejection(SvmErrorCode::UnsupportedTransactionVersion));
        }
        Ok(out)
    }

    /// Serializes the set as a JSON array.
    #[must_use]
    pub fn to_value(self) -> Value {
        let mut values = Vec::new();
        if self.v0 {
            values.push(json!(0));
        }
        if self.v1 {
            values.push(json!(1));
        }
        Value::Array(values)
    }
}

/// Split-related terms parsed without requiring a fee payer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SplitTerms {
    /// Declared split recipients.
    pub splits: Vec<Split>,
    /// Whether the primary recipient's ATA may be sponsor-funded.
    pub ata_creation_required: bool,
}

/// Parses split fields from one requirements-extra object.
///
/// # Errors
/// Returns `splits_invalid` for malformed split or ATA-creation fields.
pub fn parse_split_terms(object: &Object) -> Result<SplitTerms, Rejection> {
    let ata_creation_required = match object.get("ataCreationRequired") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(rejection(SvmErrorCode::SplitsInvalid)),
    };
    Ok(SplitTerms {
        splits: parse_splits(object.get("splits"))?,
        ata_creation_required,
    })
}

/// The requirements `extra` object owned by the exact SVM scheme.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExactSvmExtra {
    /// Raw fee-payer address string.
    pub fee_payer: String,
    /// Seller-required on-chain memo.
    ///
    /// The memo is a reconciliation reference: every payment carrying the
    /// same reference settles the same obligation, so the seller must
    /// deduplicate repeated references itself instead of treating each
    /// settled transaction as a distinct payment.
    pub memo: Option<String>,
    /// Raw blockhash construction hint.
    pub recent_blockhash: Option<String>,
    /// Raw last-valid-height construction hint.
    pub last_valid_block_height: Option<String>,
    /// Declared split recipients.
    pub splits: Vec<Split>,
    /// Whether the primary recipient's ATA may be sponsor-funded.
    pub ata_creation_required: bool,
    /// Advertised transaction versions, when present on the wire.
    pub transaction_versions: Option<TransactionVersions>,
}

impl ExactSvmExtra {
    /// Parses requirements `extra`, failing closed on malformed payment terms.
    ///
    /// # Errors
    /// Returns the mechanism or core code for the first malformed payment term.
    pub fn parse(object: Option<&Object>) -> Result<Self, Rejection> {
        let object = object.ok_or_else(|| rejection(SvmErrorCode::MissingFeePayer))?;
        let fee_payer = string_field(object, "feePayer")
            .ok_or_else(|| rejection(SvmErrorCode::MissingFeePayer))?
            .to_owned();
        let memo = match object.get("memo") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) if value.len() <= MAX_MEMO_BYTES => Some(value.clone()),
            Some(_) => return Err(invalid_requirements()),
        };
        let recent_blockhash = string_field(object, "recentBlockhash").map(str::to_owned);
        let last_valid_block_height =
            string_field(object, "lastValidBlockHeight").map(str::to_owned);
        let split_terms = parse_split_terms(object)?;
        let transaction_versions = match object.get("transactionVersions") {
            None | Some(Value::Null) => None,
            Some(value) => Some(TransactionVersions::parse(value)?),
        };
        Ok(Self {
            fee_payer,
            memo,
            recent_blockhash,
            last_valid_block_height,
            splits: split_terms.splits,
            ata_creation_required: split_terms.ata_creation_required,
            transaction_versions,
        })
    }

    /// Serializes the extra object without null fields.
    #[must_use]
    pub fn to_object(&self) -> Object {
        let mut out = Map::new();
        out.insert("feePayer".to_owned(), Value::String(self.fee_payer.clone()));
        if let Some(memo) = &self.memo {
            out.insert("memo".to_owned(), Value::String(memo.clone()));
        }
        if let Some(value) = &self.recent_blockhash {
            out.insert("recentBlockhash".to_owned(), Value::String(value.clone()));
        }
        if let Some(value) = &self.last_valid_block_height {
            out.insert(
                "lastValidBlockHeight".to_owned(),
                Value::String(value.clone()),
            );
        }
        if !self.splits.is_empty() {
            out.insert(
                "splits".to_owned(),
                Value::Array(self.splits.iter().map(split_to_value).collect()),
            );
        }
        if self.ata_creation_required {
            out.insert("ataCreationRequired".to_owned(), Value::Bool(true));
        }
        if let Some(versions) = self.transaction_versions {
            out.insert("transactionVersions".to_owned(), versions.to_value());
        }
        out
    }
}

fn split_to_value(split: &Split) -> Value {
    let mut out = Map::new();
    out.insert("payTo".to_owned(), Value::String(split.pay_to.to_string()));
    out.insert("amount".to_owned(), Value::String(split.amount.to_string()));
    if let Some(memo) = &split.memo {
        out.insert("memo".to_owned(), Value::String(memo.clone()));
    }
    if split.ata_creation_required {
        out.insert("ataCreationRequired".to_owned(), Value::Bool(true));
    }
    Value::Object(out)
}

fn valid_amount(text: &str) -> Option<u64> {
    if text.is_empty()
        || text.len() > 20
        || text.starts_with('0')
        || !text.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    text.parse().ok().filter(|value| *value > 0)
}

fn parse_split(value: &Value) -> Result<Split, Rejection> {
    let object = value
        .as_object()
        .ok_or_else(|| rejection(SvmErrorCode::SplitsInvalid))?;
    let pay_to_text =
        string_field(object, "payTo").ok_or_else(|| rejection(SvmErrorCode::SplitsInvalid))?;
    let pay_to =
        Address::from_str(pay_to_text).map_err(|_| rejection(SvmErrorCode::SplitsInvalid))?;
    let amount_text =
        string_field(object, "amount").ok_or_else(|| rejection(SvmErrorCode::SplitsInvalid))?;
    let amount = valid_amount(amount_text).ok_or_else(|| rejection(SvmErrorCode::SplitsInvalid))?;
    let memo = match object.get("memo") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.len() <= MAX_SPLIT_MEMO_BYTES => Some(text.clone()),
        Some(_) => return Err(rejection(SvmErrorCode::SplitsInvalid)),
    };
    let ata_creation_required = match object.get("ataCreationRequired") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(rejection(SvmErrorCode::SplitsInvalid)),
    };
    Ok(Split {
        pay_to,
        amount,
        memo,
        ata_creation_required,
    })
}

fn parse_splits(value: Option<&Value>) -> Result<Vec<Split>, Rejection> {
    let items = match value {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(items)) if items.len() <= MAX_SPLITS => items,
        Some(_) => return Err(rejection(SvmErrorCode::SplitsInvalid)),
    };
    items.iter().map(parse_split).collect()
}

/// Computes the payment legs from the total amount and split terms.
///
/// # Errors
/// Returns the split schema or remainder code when the terms are impossible.
pub fn legs(pay_to: &Address, amount: u64, extra: &ExactSvmExtra) -> Result<Vec<Leg>, Rejection> {
    let mut total = 0_u64;
    let mut owners = Vec::new();
    for split in &extra.splits {
        if split.pay_to == *pay_to || owners.contains(&split.pay_to) {
            return Err(rejection(SvmErrorCode::SplitsInvalid));
        }
        owners.push(split.pay_to);
        total = total
            .checked_add(split.amount)
            .ok_or_else(|| rejection(SvmErrorCode::SplitRemainderNotPositive))?;
    }
    let primary_amount = amount
        .checked_sub(total)
        .filter(|rest| *rest > 0)
        .ok_or_else(|| rejection(SvmErrorCode::SplitRemainderNotPositive))?;
    let mut out = Vec::with_capacity(extra.splits.len().saturating_add(1));
    out.push(Leg {
        owner: *pay_to,
        amount: primary_amount,
        primary: true,
        ata_creation_required: extra.ata_creation_required,
    });
    out.extend(extra.splits.iter().map(|split| Leg {
        owner: split.pay_to,
        amount: split.amount,
        primary: false,
        ata_creation_required: split.ata_creation_required,
    }));
    Ok(out)
}

/// Facilitator capability data advertised in `kinds[].extra`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KindExtra {
    /// Facilitator fee payer.
    pub fee_payer: Address,
    /// Accepted transaction versions.
    pub transaction_versions: TransactionVersions,
    /// Maximum accepted split count.
    pub max_splits: u8,
    /// Whether recipient ATA creation is sponsor-funded.
    pub ata_creation_sponsored: bool,
    /// Whether simulation-based smart-wallet verification is enabled.
    pub smart_wallet_supported: bool,
}

impl KindExtra {
    /// Parses capability data, failing closed for absent capabilities.
    ///
    /// # Errors
    /// Returns a mechanism code for malformed fee-payer or version data.
    pub fn parse(object: Option<&Object>) -> Result<Self, Rejection> {
        let object = object.ok_or_else(|| rejection(SvmErrorCode::MissingFeePayer))?;
        let fee_payer_text = string_field(object, "feePayer")
            .ok_or_else(|| rejection(SvmErrorCode::MissingFeePayer))?;
        let fee_payer = Address::from_str(fee_payer_text)
            .map_err(|_| rejection(SvmErrorCode::MissingFeePayer))?;
        let transaction_versions = match object.get("transactionVersions") {
            None | Some(Value::Null) => TransactionVersions::V0,
            Some(value) => TransactionVersions::parse(value)?,
        };
        let max_splits = object
            .get("maxSplits")
            .and_then(Value::as_u64)
            .and_then(|value| u8::try_from(value).ok())
            .filter(|value| usize::from(*value) <= MAX_SPLITS)
            .unwrap_or(0);
        let ata_creation_sponsored = object.get("ataCreationSponsored") == Some(&Value::Bool(true));
        let smart_wallet_supported = object
            .get("features")
            .and_then(|features| features.get("smartWalletSupported"))
            == Some(&Value::Bool(true));
        Ok(Self {
            fee_payer,
            transaction_versions,
            max_splits,
            ata_creation_sponsored,
            smart_wallet_supported,
        })
    }

    /// Serializes capabilities, omitting false/zero fail-closed defaults.
    #[must_use]
    pub fn to_object(self) -> Object {
        let mut out = Map::new();
        out.insert(
            "feePayer".to_owned(),
            Value::String(self.fee_payer.to_string()),
        );
        out.insert(
            "transactionVersions".to_owned(),
            self.transaction_versions.to_value(),
        );
        if self.max_splits > 0 {
            out.insert("maxSplits".to_owned(), json!(self.max_splits));
        }
        if self.ata_creation_sponsored {
            out.insert("ataCreationSponsored".to_owned(), Value::Bool(true));
        }
        if self.smart_wallet_supported {
            out.insert("features".to_owned(), json!({"smartWalletSupported": true}));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner() -> Address {
        Address::from_str_const("2wKupLR9q6wXYppw8Gr2NvWxKBUqm4PPJKkQfoxHDBg4")
    }

    #[test]
    fn payload_round_trip() {
        let payload = ExactSvmPayload {
            transaction: "abc".to_owned(),
        };
        assert_eq!(
            ExactSvmPayload::from_object(&payload.to_object()).unwrap(),
            payload
        );
    }

    /// req: SCHEME-EXACT-SVM-026
    #[test]
    fn memo_over_limit_is_invalid_requirements() {
        let mut object = Map::new();
        object.insert("feePayer".to_owned(), Value::String(owner().to_string()));
        object.insert(
            "memo".to_owned(),
            Value::String("x".repeat(MAX_MEMO_BYTES + 1)),
        );
        let err = ExactSvmExtra::parse(Some(&object)).unwrap_err();
        assert!(err.is(&ErrorCode::InvalidPaymentRequirements));
    }

    /// req: SCHEME-EXACT-SVM-161
    /// req: SCHEME-EXACT-SVM-200
    #[test]
    fn bad_split_is_splits_invalid() {
        let mut object = Map::new();
        object.insert("feePayer".to_owned(), Value::String(owner().to_string()));
        object.insert("splits".to_owned(), json!([{"payTo":"bad","amount":"1"}]));
        let err = ExactSvmExtra::parse(Some(&object)).unwrap_err();
        assert!(err.is(&SvmErrorCode::SplitsInvalid));
    }

    #[test]
    fn split_memo_stays_attached_to_the_leg_in_parsed_terms() {
        let mut object = Map::new();
        object.insert("feePayer".to_owned(), Value::String(owner().to_string()));
        object.insert(
            "splits".to_owned(),
            json!([{"payTo": owner().to_string(), "amount":"7", "memo":"platform fee"}]),
        );
        let parsed = ExactSvmExtra::parse(Some(&object)).unwrap();
        let split = parsed.splits.first().unwrap();
        assert_eq!(split.pay_to, owner());
        assert_eq!(split.amount, 7);
        assert_eq!(split.memo.as_deref(), Some("platform fee"));
    }

    /// req: SCHEME-EXACT-SVM-162
    /// req: SCHEME-EXACT-SVM-163
    /// req: SCHEME-EXACT-SVM-164
    /// req: SCHEME-EXACT-SVM-173
    /// req: SCHEME-EXACT-SVM-200
    #[test]
    fn malformed_split_field_values_are_splits_invalid() {
        let good = json!({"payTo": owner().to_string(), "amount":"1"});
        let long_memo = "x".repeat(567);
        for split in [
            json!({"payTo": owner().to_string(), "amount":"0"}),
            json!({"payTo": owner().to_string(), "amount":"01"}),
            json!({"payTo": owner().to_string(), "amount":"1.0"}),
            json!({"payTo": owner().to_string(), "amount":"1", "memo": long_memo}),
            json!({"payTo": owner().to_string(), "amount":"1", "ataCreationRequired": "true"}),
        ] {
            let mut object = Map::new();
            object.insert("feePayer".to_owned(), Value::String(owner().to_string()));
            object.insert("splits".to_owned(), json!([split]));
            assert!(
                ExactSvmExtra::parse(Some(&object))
                    .unwrap_err()
                    .is(&SvmErrorCode::SplitsInvalid)
            );
        }
        let mut object = Map::new();
        object.insert("feePayer".to_owned(), Value::String(owner().to_string()));
        object.insert("splits".to_owned(), json!([good]));
        assert!(ExactSvmExtra::parse(Some(&object)).is_ok());
    }

    /// req: SCHEME-EXACT-SVM-167
    #[test]
    fn duplicate_split_recipients_are_splits_invalid() {
        let split = Split {
            pay_to: owner(),
            amount: 1,
            memo: None,
            ata_creation_required: false,
        };
        let extra = ExactSvmExtra {
            fee_payer: owner().to_string(),
            memo: None,
            recent_blockhash: None,
            last_valid_block_height: None,
            splits: vec![split.clone(), split],
            ata_creation_required: false,
            transaction_versions: None,
        };
        let primary = Address::from_str_const("4uQeVj5tqViQh7yWWGStvkEG1Zmhx6uasJtWCJziofM");
        assert!(
            legs(&primary, 10, &extra)
                .unwrap_err()
                .is(&SvmErrorCode::SplitsInvalid)
        );
        assert!(
            legs(&owner(), 10, &extra)
                .unwrap_err()
                .is(&SvmErrorCode::SplitsInvalid)
        );
    }

    /// req: SCHEME-EXACT-SVM-055
    /// req: SCHEME-EXACT-SVM-056
    /// req: SCHEME-EXACT-SVM-057
    #[test]
    fn versions_fail_closed() {
        assert!(
            TransactionVersions::parse(&json!(["legacy"]))
                .unwrap_err()
                .is(&SvmErrorCode::UnsupportedTransactionVersion)
        );
        assert!(
            TransactionVersions::parse(&json!([0, 1]))
                .unwrap()
                .contains(1)
        );
    }
    /// req: SCHEME-EXACT-SVM-170
    /// req: SCHEME-EXACT-SVM-171
    /// req: SCHEME-EXACT-SVM-172
    /// req: SCHEME-EXACT-SVM-174
    #[test]
    fn non_positive_primary_remainder_is_rejected() {
        let pay_to = owner();
        let extra = ExactSvmExtra {
            fee_payer: owner().to_string(),
            memo: None,
            recent_blockhash: None,
            last_valid_block_height: None,
            splits: vec![Split {
                pay_to: Address::from_str_const("4uQeVj5tqViQh7yWWGStvkEG1Zmhx6uasJtWCJziofM"),
                amount: 10,
                memo: None,
                ata_creation_required: false,
            }],
            ata_creation_required: false,
            transaction_versions: None,
        };
        let err = legs(&pay_to, 10, &extra).unwrap_err();
        assert!(err.is(&SvmErrorCode::SplitRemainderNotPositive));
    }
}
