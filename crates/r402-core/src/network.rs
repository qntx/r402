//! CAIP-2 network identifiers and the `namespace:*` patterns that match
//! them.
//!
//! A network is `namespace:reference` with a namespace of 3–8 characters
//! from `[-a-z0-9]` and a reference of 1–32 characters from
//! `[-_a-zA-Z0-9]` (the CAIP-2 grammar, which the TypeScript SDK also
//! enforces). Anything else is rejected, including upper-case namespaces,
//! a second `:` and surrounding whitespace, so two spellings of one network
//! never coexist.

use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

const NAMESPACE_LEN: std::ops::RangeInclusive<usize> = 3..=8;
const REFERENCE_LEN: std::ops::RangeInclusive<usize> = 1..=32;

/// Why a string is not a CAIP-2 network or network pattern.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum NetworkError {
    /// There is no `:` separating namespace and reference.
    #[error("missing ':' between namespace and reference")]
    MissingSeparator,
    /// The namespace is not 3–8 characters from `[-a-z0-9]`.
    #[error("namespace must be 3-8 characters from [-a-z0-9]")]
    Namespace,
    /// The reference is not 1–32 characters from `[-_a-zA-Z0-9]`.
    #[error("reference must be 1-32 characters from [-_a-zA-Z0-9]")]
    Reference,
}

fn check_namespace(namespace: &str) -> Result<(), NetworkError> {
    let valid = NAMESPACE_LEN.contains(&namespace.len())
        && namespace
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if valid {
        Ok(())
    } else {
        Err(NetworkError::Namespace)
    }
}

fn check_reference(reference: &str) -> Result<(), NetworkError> {
    let valid = REFERENCE_LEN.contains(&reference.len())
        && reference
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if valid {
        Ok(())
    } else {
        Err(NetworkError::Reference)
    }
}

/// A validated CAIP-2 network identifier such as `eip155:8453`.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Network {
    value: String,
    split: usize,
}

impl Network {
    /// The namespace, e.g. `eip155`.
    #[must_use]
    pub fn namespace(&self) -> &str {
        self.value.get(..self.split).unwrap_or_default()
    }

    /// The reference, e.g. `8453`.
    #[must_use]
    pub fn reference(&self) -> &str {
        self.value.get(self.split + 1..).unwrap_or_default()
    }

    /// The identifier as written on the wire.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.value
    }
}

impl FromStr for Network {
    type Err = NetworkError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (namespace, reference) = s.split_once(':').ok_or(NetworkError::MissingSeparator)?;
        check_namespace(namespace)?;
        check_reference(reference)?;
        Ok(Self {
            value: s.to_owned(),
            split: namespace.len(),
        })
    }
}

impl fmt::Display for Network {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.value)
    }
}

impl fmt::Debug for Network {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Network({})", self.value)
    }
}

impl Ord for Network {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.namespace(), self.reference()).cmp(&(other.namespace(), other.reference()))
    }
}

impl PartialOrd for Network {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Serialize for Network {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.value)
    }
}

impl<'de> Deserialize<'de> for Network {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = <std::borrow::Cow<'de, str>>::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// A network or every network of one namespace (`eip155:*`).
///
/// Patterns sort by namespace, then the exact networks of a namespace
/// before its wildcard, so a registry kept in this order finds the most
/// specific match first.
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum NetworkPattern {
    /// Exactly one network.
    Exact(Network),
    /// Every network whose namespace is this one.
    Namespace(Namespace),
}

/// A validated CAIP-2 namespace, the part of a [`NetworkPattern`] before
/// `:*`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Namespace(String);

impl Namespace {
    /// The namespace as written, e.g. `eip155`.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for Namespace {
    type Err = NetworkError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        check_namespace(s)?;
        Ok(Self(s.to_owned()))
    }
}

impl NetworkPattern {
    /// The namespace this pattern belongs to.
    #[must_use]
    pub fn namespace(&self) -> &str {
        match self {
            Self::Exact(network) => network.namespace(),
            Self::Namespace(namespace) => namespace.as_str(),
        }
    }

    /// Whether `network` is matched by this pattern.
    #[must_use]
    pub fn matches(&self, network: &Network) -> bool {
        match self {
            Self::Exact(exact) => exact == network,
            Self::Namespace(namespace) => namespace.as_str() == network.namespace(),
        }
    }
}

impl FromStr for NetworkPattern {
    type Err = NetworkError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.split_once(':') {
            Some((namespace, "*")) => namespace.parse().map(Self::Namespace),
            _ => s.parse().map(Self::Exact),
        }
    }
}

impl From<Network> for NetworkPattern {
    fn from(network: Network) -> Self {
        Self::Exact(network)
    }
}

impl fmt::Display for NetworkPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exact(network) => network.fmt(f),
            Self::Namespace(namespace) => write!(f, "{}:*", namespace.as_str()),
        }
    }
}

impl fmt::Debug for NetworkPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "NetworkPattern({self})")
    }
}

impl Ord for NetworkPattern {
    fn cmp(&self, other: &Self) -> Ordering {
        let rank = |p: &Self| match p {
            Self::Exact(network) => (
                p.namespace().to_owned(),
                0_u8,
                network.reference().to_owned(),
            ),
            Self::Namespace(_) => (p.namespace().to_owned(), 1, String::new()),
        };
        rank(self).cmp(&rank(other))
    }
}

impl PartialOrd for NetworkPattern {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Serialize for NetworkPattern {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for NetworkPattern {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = <std::borrow::Cow<'de, str>>::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::{Network, NetworkError, NetworkPattern};

    #[test]
    fn splits_namespace_and_reference() {
        let network: Network = "solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp".parse().unwrap();
        assert_eq!(network.namespace(), "solana");
        assert_eq!(network.reference(), "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp");
        assert_eq!(
            network.to_string(),
            "solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp"
        );
    }

    #[test]
    fn rejects_non_caip2() {
        let cases = [
            ("base-sepolia", NetworkError::MissingSeparator),
            (":", NetworkError::Namespace),
            ("EIP155:1", NetworkError::Namespace),
            ("ab:1", NetworkError::Namespace),
            ("cloudflare:402", NetworkError::Namespace),
            ("eip155:", NetworkError::Reference),
            ("eip155:1:2", NetworkError::Reference),
            ("eip155:base.mainnet", NetworkError::Reference),
            (" eip155:1", NetworkError::Namespace),
            ("eip155:1 ", NetworkError::Reference),
            (
                "eip155:123456789012345678901234567890123",
                NetworkError::Reference,
            ),
        ];
        for (input, error) in cases {
            assert_eq!(input.parse::<Network>(), Err(error), "{input}");
        }
    }

    #[test]
    fn patterns_match_and_sort_most_specific_first() {
        let base: Network = "eip155:8453".parse().unwrap();
        let any_evm: NetworkPattern = "eip155:*".parse().unwrap();
        let exact: NetworkPattern = "eip155:8453".parse().unwrap();
        let svm: NetworkPattern = "solana:*".parse().unwrap();
        assert!(any_evm.matches(&base));
        assert!(exact.matches(&base));
        assert!(!svm.matches(&base));
        let mut patterns = vec![svm.clone(), any_evm.clone(), exact.clone()];
        patterns.sort();
        assert_eq!(patterns, vec![exact, any_evm, svm]);
        assert_eq!(
            "eip155:*".parse::<NetworkPattern>().unwrap().to_string(),
            "eip155:*"
        );
        assert!("EIP155:*".parse::<NetworkPattern>().is_err());
    }

    #[test]
    fn orders_by_namespace_then_reference() {
        let mut networks: Vec<Network> = ["abc1:x", "abc:y", "abc:x"]
            .iter()
            .map(|s| s.parse().unwrap())
            .collect();
        networks.sort();
        let names: Vec<String> = networks.iter().map(ToString::to_string).collect();
        assert_eq!(names, ["abc:x", "abc:y", "abc1:x"]);
    }

    #[test]
    fn serde_uses_the_string_form() {
        let network: Network = serde_json::from_str("\"eip155:84532\"").unwrap();
        assert_eq!(serde_json::to_string(&network).unwrap(), "\"eip155:84532\"");
        assert!(serde_json::from_str::<Network>("\"base-sepolia\"").is_err());
        assert!(serde_json::from_str::<Network>("8453").is_err());
    }
}
