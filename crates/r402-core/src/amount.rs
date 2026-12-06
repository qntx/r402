//! Atomic token amounts as they appear in `amount` fields.
//!
//! The core specification defines `amount` as a string of atomic token
//! units. Core accepts only a non-empty string of ASCII digits (no sign, no
//! `+`, no whitespace, no exponent, no hexadecimal, no fraction) of at most
//! [`MAX_AMOUNT_DIGITS`] digits; each mechanism converts it to its own
//! integer type with checked parsing.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::limits::MAX_AMOUNT_DIGITS;

/// Why a string is not an atomic amount.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AmountError {
    /// The string is empty.
    #[error("amount is empty")]
    Empty,
    /// The string contains a character other than an ASCII digit.
    #[error("amount must contain only ASCII digits")]
    NotDigits,
    /// The string has more than [`MAX_AMOUNT_DIGITS`] digits.
    #[error("amount has more than {MAX_AMOUNT_DIGITS} digits")]
    TooLong,
    /// The value does not fit the requested integer type.
    #[error("amount does not fit the integer type")]
    Overflow,
}

/// A non-negative integer amount in atomic units, kept in its decimal
/// string form.
///
/// Equality is on the string form: `"010"` and `"10"` are different amounts,
/// which keeps the `accepted`-vs-requirements check strict.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Amount(String);

impl Amount {
    /// The decimal string as written on the wire.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The value as a `u128`.
    ///
    /// # Errors
    ///
    /// [`AmountError::Overflow`] when the value exceeds `u128::MAX`.
    pub fn to_u128(&self) -> Result<u128, AmountError> {
        self.0.parse().map_err(|_| AmountError::Overflow)
    }
}

impl From<u128> for Amount {
    fn from(value: u128) -> Self {
        Self(value.to_string())
    }
}

impl From<u64> for Amount {
    fn from(value: u64) -> Self {
        Self(value.to_string())
    }
}

impl FromStr for Amount {
    type Err = AmountError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.is_empty() {
            return Err(AmountError::Empty);
        }
        if !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(AmountError::NotDigits);
        }
        if s.len() > MAX_AMOUNT_DIGITS {
            return Err(AmountError::TooLong);
        }
        Ok(Self(s.to_owned()))
    }
}

impl fmt::Display for Amount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for Amount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Amount({})", self.0)
    }
}

impl Serialize for Amount {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Amount {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = <std::borrow::Cow<'de, str>>::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::{Amount, AmountError};

    /// req: CORE-027
    #[test]
    fn accepts_digit_strings() {
        for ok in ["0", "10000", "007", &"9".repeat(78)] {
            assert_eq!(ok.parse::<Amount>().unwrap().as_str(), ok);
        }
    }

    #[test]
    fn rejects_everything_else() {
        let cases = [
            ("", AmountError::Empty),
            ("+1", AmountError::NotDigits),
            ("-1", AmountError::NotDigits),
            (" 1", AmountError::NotDigits),
            ("1e3", AmountError::NotDigits),
            ("0x10", AmountError::NotDigits),
            ("10.5", AmountError::NotDigits),
            ("１", AmountError::NotDigits),
        ];
        for (input, error) in cases {
            assert_eq!(input.parse::<Amount>(), Err(error), "{input:?}");
        }
        assert_eq!("9".repeat(79).parse::<Amount>(), Err(AmountError::TooLong));
    }

    #[test]
    fn converts_with_checked_parsing() {
        assert_eq!(Amount::from(u128::MAX).to_u128(), Ok(u128::MAX));
        let too_big: Amount = "340282366920938463463374607431768211456".parse().unwrap();
        assert_eq!(too_big.to_u128(), Err(AmountError::Overflow));
        assert!(
            serde_json::from_str::<Amount>("10000").is_err(),
            "numbers are not amounts"
        );
    }
}
