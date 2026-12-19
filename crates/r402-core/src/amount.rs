//! Atomic token amounts as they appear in `amount` fields.
//!
//! The core specification defines `amount` as a string of atomic token
//! units. Core accepts only a non-empty string of ASCII digits (no sign, no
//! `+`, no whitespace, no exponent, no hexadecimal, no fraction) of at most
//! [`MAX_AMOUNT_DIGITS`] digits; each mechanism converts it to its own
//! integer type with checked parsing.

use std::cmp::Ordering;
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

    /// Whether the numeric value is zero, however many digits the string
    /// carries: `"0"` and `"000"` are both zero.
    ///
    /// This is a property of the numeric value, unlike equality, which is
    /// on the string form.
    #[must_use]
    pub fn is_zero(&self) -> bool {
        self.0.bytes().all(|digit| digit == b'0')
    }

    /// Compares the numeric values of two amounts of any length up to
    /// [`MAX_AMOUNT_DIGITS`] digits: leading zeros are stripped, then the
    /// longer digit string is the larger value, then equal-length strings
    /// compare lexicographically (digits sort in numeric order).
    ///
    /// `Amount` deliberately does not implement `Ord`/`PartialOrd`:
    /// equality is on the string form (`"010" != "10"`), so the numeric
    /// ordering disagrees with `Eq`, and an `Ord` that disagrees with `Eq`
    /// is wrong.
    #[must_use]
    pub fn cmp_value(&self, other: &Self) -> Ordering {
        let (own, other) = (significant(self), significant(other));
        own.len().cmp(&other.len()).then_with(|| own.cmp(other))
    }
}

/// The digit string without leading zeros; zero in any form is `"0"`.
fn significant(amount: &Amount) -> &str {
    let digits = amount.0.trim_start_matches('0');
    if digits.is_empty() { "0" } else { digits }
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
    use std::cmp::Ordering;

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

    #[test]
    fn zero_is_numeric() {
        for zero in ["0", "00", "000", &"0".repeat(78)] {
            assert!(zero.parse::<Amount>().unwrap().is_zero(), "{zero:?}");
        }
        for nonzero in ["1", "01", "010", "10000", &"9".repeat(78)] {
            assert!(!nonzero.parse::<Amount>().unwrap().is_zero(), "{nonzero:?}");
        }
    }

    #[test]
    fn cmp_value_is_numeric_where_equality_is_on_the_string() {
        let padded: Amount = "0010".parse().unwrap();
        let plain: Amount = "10".parse().unwrap();
        assert_ne!(padded, plain, "equality is on the string form");
        assert_eq!(padded.cmp_value(&plain), Ordering::Equal);
        assert_eq!(plain.cmp_value(&padded), Ordering::Equal);

        let zero: Amount = "0".parse().unwrap();
        let zeros: Amount = "000".parse().unwrap();
        assert_ne!(zero, zeros);
        assert_eq!(zero.cmp_value(&zeros), Ordering::Equal);
        assert_eq!(zeros.cmp_value(&zero), Ordering::Equal);
    }

    #[test]
    fn cmp_value_orders_both_ways() {
        let nine: Amount = "9".parse().unwrap();
        let ten: Amount = "010".parse().unwrap();
        assert_eq!(nine.cmp_value(&ten), Ordering::Less);
        assert_eq!(ten.cmp_value(&nine), Ordering::Greater);

        let low: Amount = "19999".parse().unwrap();
        let high: Amount = "20000".parse().unwrap();
        assert_eq!(low.cmp_value(&high), Ordering::Less);
        assert_eq!(high.cmp_value(&low), Ordering::Greater);

        let zero: Amount = "0".parse().unwrap();
        let one: Amount = "1".parse().unwrap();
        assert_eq!(zero.cmp_value(&one), Ordering::Less);
        assert_eq!(one.cmp_value(&zero), Ordering::Greater);
        assert_eq!(one.cmp_value(&one), Ordering::Equal);
    }

    #[test]
    fn cmp_value_covers_values_above_u128() {
        // `u128::MAX` and one above it: 39 digits each, so length alone
        // cannot decide and the digit comparison must.
        let max: Amount = u128::MAX.into();
        let above: Amount = "340282366920938463463374607431768211456".parse().unwrap();
        assert_eq!(max.cmp_value(&above), Ordering::Less);
        assert_eq!(above.cmp_value(&max), Ordering::Greater);

        // Values at the 78-digit cap: length decides across lengths, the
        // lexicographic digit order decides inside one length.
        let low: Amount = "1".parse().unwrap();
        let high: Amount = format!("1{}", "0".repeat(77)).parse().unwrap();
        let nines: Amount = "9".repeat(78).parse().unwrap();
        assert_eq!(high.as_str().len(), 78);
        assert_eq!(low.cmp_value(&high), Ordering::Less);
        assert_eq!(high.cmp_value(&low), Ordering::Greater);
        assert_eq!(high.cmp_value(&nines), Ordering::Less);
        assert_eq!(nines.cmp_value(&high), Ordering::Greater);

        // Leading zeros at the cap: `"0"` followed by 77 nines is the
        // 77-nine value in a 78-digit string.
        let seventy_seven: Amount = "9".repeat(77).parse().unwrap();
        let padded: Amount = format!("0{}", "9".repeat(77)).parse().unwrap();
        assert_eq!(padded.as_str().len(), 78);
        assert_ne!(seventy_seven, padded);
        assert_eq!(seventy_seven.cmp_value(&padded), Ordering::Equal);
        assert_eq!(padded.cmp_value(&seventy_seven), Ordering::Equal);
        assert_eq!(seventy_seven.cmp_value(&high), Ordering::Less);
        assert_eq!(high.cmp_value(&seventy_seven), Ordering::Greater);
    }
}
