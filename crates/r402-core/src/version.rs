//! The protocol version marker.
//!
//! Every v2 message carries `x402Version: 2`. Version 1 is not
//! implemented, so the version is a unit type: it serialises as the JSON
//! number `2` and rejects every other value, including the string `"2"`.

use std::fmt;

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The `x402Version` field of a v2 message; always the number `2`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct X402Version;

impl X402Version {
    /// The numeric value on the wire.
    pub const NUMBER: u64 = 2;
}

impl fmt::Display for X402Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", Self::NUMBER)
    }
}

impl Serialize for X402Version {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(Self::NUMBER)
    }
}

impl<'de> Deserialize<'de> for X402Version {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(VersionVisitor)
    }
}

struct VersionVisitor;

impl Visitor<'_> for VersionVisitor {
    type Value = X402Version;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the number 2")
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<X402Version, E> {
        if v == X402Version::NUMBER {
            Ok(X402Version)
        } else {
            Err(E::invalid_value(de::Unexpected::Unsigned(v), &self))
        }
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<X402Version, E> {
        Err(E::invalid_value(de::Unexpected::Signed(v), &self))
    }
}

#[cfg(test)]
mod tests {
    use super::X402Version;

    /// req: CORE-019
    /// req: CORE-045
    #[test]
    fn serialises_as_the_number_two() {
        assert_eq!(serde_json::to_string(&X402Version).unwrap(), "2");
        assert_eq!(
            serde_json::from_str::<X402Version>("2").unwrap(),
            X402Version
        );
    }

    #[test]
    fn rejects_every_other_value() {
        for bad in ["1", "3", "\"2\"", "2.0", "-2", "null", "[]"] {
            assert!(
                serde_json::from_str::<X402Version>(bad).is_err(),
                "{bad} must be rejected"
            );
        }
    }
}
