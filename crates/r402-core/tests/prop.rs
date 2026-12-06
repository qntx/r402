//! Property tests: CAIP-2 round trips, amount and price arithmetic, serde
//! round trips of every wire type and of the header codec.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(
    clippy::tests_outside_test_module,
    reason = "single property-test file"
)]
#![allow(
    clippy::unwrap_used,
    clippy::missing_assert_message,
    clippy::shadow_unrelated,
    clippy::expect_used,
    clippy::panic,
    reason = "test assertions"
)]

use std::collections::BTreeMap;

use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;
use r402_core::amount::Amount;
use r402_core::header;
use r402_core::network::{Network, NetworkPattern};
use r402_core::price::{Money, PriceError};
use r402_core::version::X402Version;
use r402_core::wire::{
    ExtensionResponses, Extensions, Message, Object, PaymentPayload, PaymentRequest,
    PaymentRequired, PaymentRequirements, ResourceInfo, SettleResponse, SupportedKind,
    SupportedResponse, VerifyResponse,
};
use serde_json::{Value, json};

fn config() -> ProptestConfig {
    ProptestConfig {
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    }
}

fn namespace() -> impl Strategy<Value = String> {
    "[-a-z0-9]{3,8}"
}

fn reference() -> impl Strategy<Value = String> {
    "[-_a-zA-Z0-9]{1,32}"
}

fn network() -> impl Strategy<Value = Network> {
    (namespace(), reference()).prop_map(|(n, r)| format!("{n}:{r}").parse().unwrap())
}

fn text() -> impl Strategy<Value = String> {
    "[ -~]{0,24}"
}

fn id() -> impl Strategy<Value = String> {
    "[0-9A-Za-z]{1,44}"
}

fn object() -> impl Strategy<Value = Object> {
    proptest::collection::btree_map(
        "[a-z]{1,8}",
        prop_oneof![
            any::<u32>().prop_map(Value::from),
            text().prop_map(Value::from),
            any::<bool>().prop_map(Value::from),
            Just(json!({"nested": [1, "two", null]})),
        ],
        0..4,
    )
    .prop_map(|m| m.into_iter().collect())
}

fn requirements() -> impl Strategy<Value = PaymentRequirements> {
    (
        "[a-z][a-z-]{0,15}",
        network(),
        any::<u128>(),
        id(),
        id(),
        1_u64..100_000,
        proptest::option::of(object()),
    )
        .prop_map(
            |(scheme, network, amount, asset, pay_to, max_timeout_seconds, extra)| {
                PaymentRequirements {
                    scheme: scheme.parse().unwrap(),
                    network,
                    amount: Amount::from(amount),
                    asset,
                    pay_to,
                    max_timeout_seconds,
                    extra,
                }
            },
        )
}

fn resource() -> impl Strategy<Value = ResourceInfo> {
    (
        "https://[a-z]{1,12}\\.example/[a-z]{0,8}",
        proptest::option::of(text()),
        proptest::option::of(text()),
        proptest::option::of(text()),
        proptest::option::of(proptest::collection::vec(text(), 0..6)),
        proptest::option::of(text()),
    )
        .prop_map(
            |(url, description, mime_type, service_name, tags, icon_url)| ResourceInfo {
                url,
                description,
                mime_type,
                service_name,
                tags,
                icon_url,
            },
        )
}

fn extensions() -> impl Strategy<Value = Extensions> {
    proptest::collection::btree_map("[a-z-]{1,12}", object(), 0..3).prop_map(|m| {
        Extensions(
            m.into_iter()
                .map(|(k, info)| (k, json!({"info": info, "schema": {"type": "object"}})))
                .collect(),
        )
    })
}

fn payment_required() -> impl Strategy<Value = PaymentRequired> {
    (
        proptest::option::of(text()),
        resource(),
        proptest::collection::vec(requirements(), 1..4),
        proptest::option::of(extensions()),
    )
        .prop_map(|(error, resource, accepts, extensions)| PaymentRequired {
            x402_version: X402Version,
            error,
            resource,
            accepts,
            extensions,
        })
}

fn payment_payload() -> impl Strategy<Value = PaymentPayload> {
    (
        proptest::option::of(resource()),
        requirements(),
        object(),
        proptest::option::of(extensions()),
    )
        .prop_map(|(resource, accepted, payload, extensions)| PaymentPayload {
            x402_version: X402Version,
            resource,
            accepted,
            payload,
            extensions,
        })
}

fn reason() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9_]{0,40}"
}

fn verify_response() -> impl Strategy<Value = VerifyResponse> {
    (
        any::<bool>(),
        reason(),
        proptest::option::of(text()),
        proptest::option::of(id()),
        proptest::option::of(object()),
    )
        .prop_map(
            |(is_valid, reason, invalid_message, payer, extra)| VerifyResponse {
                is_valid,
                invalid_reason: (!is_valid).then_some(reason),
                invalid_message,
                payer,
                extensions: None,
                extra,
            },
        )
}

fn settle_response() -> impl Strategy<Value = SettleResponse> {
    (
        any::<bool>(),
        reason(),
        proptest::option::of(text()),
        proptest::option::of(id()),
        id(),
        network(),
        proptest::option::of(any::<u64>()),
        proptest::option::of(object()),
    )
        .prop_map(
            |(success, reason, error_message, payer, transaction, network, amount, extra)| {
                SettleResponse {
                    success,
                    error_reason: (!success).then_some(reason),
                    error_message,
                    payer,
                    transaction,
                    network,
                    amount: amount.map(Amount::from),
                    extensions: None,
                    extra,
                }
            },
        )
}

fn supported() -> impl Strategy<Value = SupportedResponse> {
    (
        proptest::collection::vec(
            ("[a-z]{1,10}", network(), proptest::option::of(object())),
            0..5,
        ),
        proptest::collection::vec("[a-z-]{1,12}", 0..4),
        proptest::collection::btree_map(namespace(), proptest::collection::vec(id(), 1..3), 0..3),
    )
        .prop_map(|(kinds, extensions, signers)| SupportedResponse {
            kinds: kinds
                .into_iter()
                .map(|(scheme, network, extra)| SupportedKind {
                    x402_version: X402Version,
                    scheme: scheme.parse().unwrap(),
                    network,
                    extra,
                })
                .collect(),
            extensions,
            signers: signers
                .into_iter()
                .map(|(ns, addresses)| {
                    (
                        format!("{ns}:*").parse::<NetworkPattern>().unwrap(),
                        addresses,
                    )
                })
                .collect::<BTreeMap<_, _>>(),
        })
}

fn roundtrip<T: Message + PartialEq + std::fmt::Debug>(value: &T) {
    let json = serde_json::to_vec(value).unwrap();
    assert!(
        !String::from_utf8_lossy(&json).contains(":null"),
        "null emitted"
    );
    assert_eq!(&T::from_json(&json).unwrap(), value);
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn caip2_round_trips(ns in namespace(), r in reference()) {
        let input = format!("{ns}:{r}");
        let network: Network = input.parse().unwrap();
        prop_assert_eq!(&network.to_string(), &input);
        prop_assert_eq!((network.namespace(), network.reference()), (ns.as_str(), r.as_str()));
        let exact: NetworkPattern = input.parse().unwrap();
        prop_assert!(exact.matches(&network));
        let wildcard: NetworkPattern = format!("{ns}:*").parse().unwrap();
        prop_assert!(wildcard.matches(&network));
        prop_assert_eq!(&wildcard.to_string().parse::<NetworkPattern>().unwrap(), &wildcard);
        prop_assert!(exact < wildcard, "exact patterns sort before their namespace wildcard");
        let json = serde_json::to_string(&network).unwrap();
        prop_assert_eq!(serde_json::from_str::<Network>(&json).unwrap(), network);
    }

    #[test]
    fn caip2_parsing_never_accepts_a_non_canonical_string(input in "\\PC{0,48}") {
        if let Ok(network) = input.parse::<Network>() {
            prop_assert_eq!(&network.to_string(), &input);
            prop_assert!(input.bytes().filter(|b| *b == b':').count() == 1);
        }
        if let Ok(pattern) = input.parse::<NetworkPattern>() {
            prop_assert_eq!(&pattern.to_string(), &input);
        }
    }

    #[test]
    fn amounts_round_trip(value in any::<u128>()) {
        let amount = Amount::from(value);
        prop_assert_eq!(amount.to_u128(), Ok(value));
        prop_assert_eq!(amount.as_str().parse::<Amount>().unwrap(), amount);
    }

    #[test]
    fn money_conversion_is_exact(mantissa in any::<u64>(), scale in 0_u32..=18, decimals in 0_u8..=38) {
        let digits = mantissa.to_string();
        let scale_usize = usize::try_from(scale).unwrap();
        let padded = format!("{digits:0>width$}", width = scale_usize + 1);
        let (whole, fraction) = padded.split_at(padded.len() - scale_usize);
        let text = if scale == 0 { whole.to_owned() } else { format!("{whole}.{fraction}") };
        let money: Money = text.parse().unwrap();
        prop_assert_eq!(money.to_string().parse::<Money>().unwrap(), money);
        let exact = u128::from(mantissa).checked_mul(10_u128.checked_pow(u32::from(decimals)).unwrap_or(0));
        match money.to_atomic(decimals) {
            Ok(atomic) => {
                let atomic = atomic.to_u128().unwrap();
                let scaled = atomic.checked_mul(10_u128.pow(scale));
                if let (Some(scaled), Some(exact)) = (scaled, exact) {
                    prop_assert_eq!(scaled, exact, "no precision lost");
                }
            }
            Err(PriceError::TooPrecise { .. }) => {
                prop_assert!(u32::from(decimals) < scale);
                prop_assert!(mantissa % 10_u64.pow(scale - u32::from(decimals)) != 0, "only non-zero digits are refused");
            }
            Err(PriceError::Overflow) => prop_assert!(u32::from(decimals) > scale),
            Err(other) => prop_assert!(false, "unexpected {other}"),
        }
    }

    #[test]
    fn money_conversion_is_monotonic(a in any::<u64>(), b in any::<u64>(), scale in 0_u32..=12, decimals in 0_u8..=30) {
        let (low, high) = (a.min(b), a.max(b));
        let render = |m: u64| {
            let s = format!("{m:0>width$}", width = usize::try_from(scale).unwrap() + 1);
            let (w, f) = s.split_at(s.len() - usize::try_from(scale).unwrap());
            if scale == 0 { w.to_owned() } else { format!("{w}.{f}") }
        };
        let low_atomic = render(low).parse::<Money>().unwrap().to_atomic(decimals).map(|a| a.to_u128().unwrap());
        let high_atomic = render(high).parse::<Money>().unwrap().to_atomic(decimals).map(|a| a.to_u128().unwrap());
        if let (Ok(l), Ok(h)) = (low_atomic, high_atomic) {
            prop_assert!(l <= h);
        }
    }

    #[test]
    fn payment_required_round_trips(value in payment_required()) {
        roundtrip(&value);
        prop_assert_eq!(header::decode::<PaymentRequired>(&header::encode(&value).unwrap()).unwrap(), value);
    }

    #[test]
    fn payment_payload_round_trips(value in payment_payload()) {
        roundtrip(&value);
        prop_assert_eq!(header::decode::<PaymentPayload>(&header::encode(&value).unwrap()).unwrap(), value);
    }

    #[test]
    fn payment_request_round_trips(payload in payment_payload(), requirements in requirements()) {
        roundtrip(&PaymentRequest { x402_version: X402Version, payment_payload: payload, payment_requirements: requirements });
    }

    #[test]
    fn verify_response_round_trips(value in verify_response()) {
        roundtrip(&value);
    }

    #[test]
    fn settle_response_round_trips(value in settle_response()) {
        roundtrip(&value);
        prop_assert_eq!(header::decode::<SettleResponse>(&header::encode(&value).unwrap()).unwrap(), value);
    }

    #[test]
    fn supported_response_round_trips(value in supported()) {
        roundtrip(&value);
    }

    #[test]
    fn extension_responses_round_trip(value in proptest::collection::btree_map("[a-z-]{1,12}", object(), 0..4)) {
        let value = ExtensionResponses(value.into_iter().map(|(k, v)| (k, Value::Object(v))).collect());
        roundtrip(&value);
        prop_assert_eq!(header::decode::<ExtensionResponses>(&header::encode(&value).unwrap()).unwrap(), value);
    }
}
