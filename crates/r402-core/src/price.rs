//! Seller prices and their conversion to atomic amounts.
//!
//! A seller writes a price as a decimal money string (`$0.01`, `0.01`,
//! `10`) or as an explicit [`AssetAmount`]. [`Money`] keeps the decimal
//! exactly (an integer mantissa and a scale, no floating point) and
//! [`Money::to_atomic`] converts it with checked arithmetic: a price that
//! does not fit, or that has more fractional digits than the asset can
//! represent with non-zero digits beyond, is an error, never rounded.

use std::fmt;
use std::str::FromStr;

use crate::amount::Amount;
use crate::limits::MAX_PRICE_BYTES;

/// Why a price cannot be parsed or converted.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PriceError {
    /// The string is not a plain decimal with an optional leading `$`.
    #[error("price must be a decimal such as 0.01 or $0.01")]
    Syntax,
    /// The string is longer than [`MAX_PRICE_BYTES`].
    #[error("price is longer than {MAX_PRICE_BYTES} bytes")]
    TooLong,
    /// The value does not fit 128-bit arithmetic.
    #[error("price is out of range")]
    Overflow,
    /// The price has non-zero digits below the asset's smallest unit.
    #[error("price has more precision than the asset's {decimals} decimals")]
    TooPrecise {
        /// Decimals of the asset.
        decimals: u8,
    },
    /// The mechanism has no default asset for this network or price form.
    #[error("no asset for this network: {reason}")]
    Unsupported {
        /// Why the price cannot be served.
        reason: String,
    },
}

/// An exact non-negative decimal: `mantissa / 10^scale`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Money {
    mantissa: u128,
    scale: u8,
}

impl Money {
    /// Converts to atomic units of an asset with `decimals` decimals.
    ///
    /// # Errors
    ///
    /// [`PriceError::TooPrecise`] when non-zero digits fall below the
    /// smallest unit, [`PriceError::Overflow`] when the result exceeds
    /// `u128`.
    pub fn to_atomic(self, decimals: u8) -> Result<Amount, PriceError> {
        let value = if decimals >= self.scale {
            let factor = pow10(decimals - self.scale)?;
            self.mantissa
                .checked_mul(factor)
                .ok_or(PriceError::Overflow)?
        } else {
            let divisor = pow10(self.scale - decimals)?;
            if !self.mantissa.is_multiple_of(divisor) {
                return Err(PriceError::TooPrecise { decimals });
            }
            self.mantissa / divisor
        };
        Ok(Amount::from(value))
    }
}

fn pow10(exponent: u8) -> Result<u128, PriceError> {
    10_u128
        .checked_pow(u32::from(exponent))
        .ok_or(PriceError::Overflow)
}

impl FromStr for Money {
    type Err = PriceError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.len() > MAX_PRICE_BYTES {
            return Err(PriceError::TooLong);
        }
        let digits = s.strip_prefix('$').unwrap_or(s);
        let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
        let well_formed = !whole.is_empty()
            && whole.bytes().all(|b| b.is_ascii_digit())
            && fraction.bytes().all(|b| b.is_ascii_digit())
            && (fraction.is_empty() != digits.contains('.'));
        if !well_formed {
            return Err(PriceError::Syntax);
        }
        let scale = u8::try_from(fraction.len()).map_err(|_| PriceError::Overflow)?;
        let mut mantissa: u128 = 0;
        for b in whole.bytes().chain(fraction.bytes()) {
            mantissa = mantissa
                .checked_mul(10)
                .and_then(|m| m.checked_add(u128::from(b - b'0')))
                .ok_or(PriceError::Overflow)?;
        }
        Ok(Self { mantissa, scale })
    }
}

impl fmt::Display for Money {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let digits = self.mantissa.to_string();
        let scale = usize::from(self.scale);
        if scale == 0 {
            return f.write_str(&digits);
        }
        let padded = format!("{digits:0>width$}", width = scale + 1);
        let (whole, fraction) = padded
            .split_at_checked(padded.len().saturating_sub(scale))
            .ok_or(fmt::Error)?;
        write!(f, "{whole}.{fraction}")
    }
}

/// An amount of one specific asset, already in atomic units.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetAmount {
    /// Asset identifier as it appears in `PaymentRequirements.asset`.
    pub asset: String,
    /// Amount in the asset's atomic units.
    pub amount: Amount,
}

/// A seller's price for a resource.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Price {
    /// A money amount the mechanism converts using its default asset.
    Money(Money),
    /// An explicit asset and atomic amount, passed through unchanged.
    Asset(AssetAmount),
}

impl FromStr for Price {
    type Err = PriceError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.parse().map(Self::Money)
    }
}

#[cfg(test)]
mod tests {
    use super::{Money, Price, PriceError};

    fn atomic(price: &str, decimals: u8) -> Result<String, PriceError> {
        price
            .parse::<Money>()?
            .to_atomic(decimals)
            .map(|a| a.as_str().to_owned())
    }

    #[test]
    fn converts_dollars_to_atomic_units() {
        assert_eq!(atomic("$0.01", 6).unwrap(), "10000");
        assert_eq!(atomic("0.01", 6).unwrap(), "10000");
        assert_eq!(atomic("10", 6).unwrap(), "10000000");
        assert_eq!(
            atomic("1.5", 0),
            Err(PriceError::TooPrecise { decimals: 0 })
        );
        assert_eq!(atomic("1.50", 1).unwrap(), "15");
        assert_eq!(atomic("0", 18).unwrap(), "0");
        assert_eq!(atomic("0.000001", 6).unwrap(), "1");
        assert_eq!(
            atomic("0.0000001", 6),
            Err(PriceError::TooPrecise { decimals: 6 })
        );
    }

    #[test]
    fn rejects_lossy_or_ambiguous_strings() {
        for bad in [
            "", "$", ".5", "5.", "1e3", "-1", "+1", " 1", "1,000.00", "1.234,56", "$$1", "0x1",
            "1.2.3", "NaN",
        ] {
            assert_eq!(bad.parse::<Money>(), Err(PriceError::Syntax), "{bad:?}");
        }
        assert_eq!("1".repeat(65).parse::<Money>(), Err(PriceError::TooLong));
        assert_eq!("9".repeat(40).parse::<Money>(), Err(PriceError::Overflow));
    }

    #[test]
    fn detects_overflow_in_conversion() {
        let max = u128::MAX.to_string();
        assert_eq!(atomic(&max, 0).unwrap(), max);
        assert_eq!(atomic(&max, 1), Err(PriceError::Overflow));
        assert_eq!(atomic("1", 39), Err(PriceError::Overflow));
    }

    #[test]
    fn a_price_string_is_money() {
        assert_eq!(
            "$0.01".parse::<Price>(),
            Ok(Price::Money("0.01".parse().unwrap()))
        );
        assert_eq!("free".parse::<Price>(), Err(PriceError::Syntax));
    }

    #[test]
    fn displays_the_exact_decimal() {
        for s in ["0.01", "10", "1.50", "0.000001"] {
            assert_eq!(s.parse::<Money>().unwrap().to_string(), s);
        }
        assert_eq!("$0.01".parse::<Money>().unwrap().to_string(), "0.01");
    }
}
