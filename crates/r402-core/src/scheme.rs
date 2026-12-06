//! Payment scheme identifiers.
//!
//! The specification names schemes with short words (`exact`, `upto`,
//! `batch-settlement`) and gives no grammar. Core accepts 1 to
//! [`MAX_SCHEME_BYTES`] visible ASCII characters, so an unknown scheme
//! still decodes and is answered with `unsupported_scheme` instead of a
//! parse failure, while empty, whitespace-bearing or oversized names are
//! rejected.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::limits::MAX_SCHEME_BYTES;

/// Why a string is not a scheme identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("scheme must be 1-{MAX_SCHEME_BYTES} visible ASCII characters")]
pub struct SchemeError;

/// A payment scheme identifier such as `exact`.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Scheme(String);

impl Scheme {
    /// The identifier as written on the wire.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for Scheme {
    type Err = SchemeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let valid =
            !s.is_empty() && s.len() <= MAX_SCHEME_BYTES && s.bytes().all(|b| b.is_ascii_graphic());
        if valid {
            Ok(Self(s.to_owned()))
        } else {
            Err(SchemeError)
        }
    }
}

impl fmt::Display for Scheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for Scheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Scheme({})", self.0)
    }
}

impl Serialize for Scheme {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Scheme {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = <std::borrow::Cow<'de, str>>::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::Scheme;

    /// req: CORE-025
    #[test]
    fn accepts_visible_ascii_names() {
        for ok in ["exact", "upto", "batch-settlement", "auth-capture"] {
            assert_eq!(ok.parse::<Scheme>().unwrap().as_str(), ok);
        }
        for bad in ["", " exact", "ex act", "exact\n", &"x".repeat(65)] {
            assert!(bad.parse::<Scheme>().is_err(), "{bad:?}");
        }
    }
}
