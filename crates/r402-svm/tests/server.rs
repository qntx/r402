//! Resource-server requirements behaviour.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "single test file")]
#![allow(
    clippy::unwrap_used,
    clippy::missing_assert_message,
    clippy::expect_used,
    clippy::panic,
    reason = "test assertions and builders"
)]

mod common;

use common::{Ctx, requirements, unique};
use r402_core::flow::{PaymentFlow, resolve_flow};
use r402_core::mechanism::{RequirementsError, ServerMechanism};
use r402_core::network::Network;
use r402_core::price::{AssetAmount, Price};
use r402_core::version::X402Version;
use r402_core::wire::SupportedKind;
use r402_svm::networks::{SOLANA_DEVNET, SOLANA_MAINNET, SOLANA_TESTNET, default_asset};
use r402_svm::server::ExactSvmServer;
use r402_svm::wire::{KindExtra, TransactionVersions};
use serde_json::{Map, Value, json};

fn server() -> ExactSvmServer {
    ExactSvmServer::new().unwrap()
}

fn network(text: &str) -> Network {
    text.parse().unwrap()
}

fn kind(extra: Option<Map<String, Value>>) -> SupportedKind {
    let ctx = Ctx::new();
    let draft = requirements(&ctx);
    SupportedKind {
        x402_version: X402Version,
        scheme: draft.scheme,
        network: draft.network,
        extra,
    }
}

fn valid_kind_extra() -> Map<String, Value> {
    KindExtra {
        fee_payer: unique(77),
        transaction_versions: TransactionVersions::V0,
        max_splits: 2,
        ata_creation_sponsored: true,
        smart_wallet_supported: false,
    }
    .to_object()
}

fn draft() -> r402_core::wire::PaymentRequirements {
    requirements(&Ctx::new())
}

fn finish(
    draft: r402_core::wire::PaymentRequirements,
    kind: &SupportedKind,
) -> Result<r402_core::wire::PaymentRequirements, RequirementsError> {
    server().finish_requirements(draft, kind)
}

#[test]
fn parse_price_dollar_cent_uses_usdc_on_each_network() {
    let price = "$0.01".parse::<Price>().unwrap();
    for network_text in [SOLANA_MAINNET, SOLANA_DEVNET, SOLANA_TESTNET] {
        let network = network(network_text);
        let parsed = server().parse_price(&price, &network).unwrap();
        let default = default_asset(&network).unwrap();
        assert_eq!(parsed.asset, default.mint);
        assert_eq!(parsed.amount.as_str(), "10000");
    }
}

#[test]
fn explicit_asset_amount_passes_through() {
    let asset = AssetAmount {
        asset: unique(78).to_string(),
        amount: 123_u64.into(),
    };
    let parsed = server()
        .parse_price(&Price::Asset(asset.clone()), &network(SOLANA_DEVNET))
        .unwrap();
    assert_eq!(parsed, asset);
}

#[test]
fn non_address_asset_is_unsupported() {
    let price = Price::Asset(AssetAmount {
        asset: "not-an-address".to_owned(),
        amount: 1_u64.into(),
    });
    assert!(
        server()
            .parse_price(&price, &network(SOLANA_DEVNET))
            .is_err()
    );
}

#[test]
fn unknown_solana_reference_is_unsupported() {
    let price = "$0.01".parse::<Price>().unwrap();
    let unknown = network("solana:unknown");
    assert!(server().parse_price(&price, &unknown).is_err());
}

/// req: SCHEME-EXACT-SVM-022
/// req: SCHEME-EXACT-SVM-041
/// req: SCHEME-EXACT-SVM-042
/// req: SCHEME-EXACT-SVM-054
#[test]
fn finish_requirements_sets_fee_payer_and_versions_from_kind() {
    let kind = kind(Some(valid_kind_extra()));
    let finished = finish(draft(), &kind).unwrap();
    let extra = finished.extra.unwrap();
    assert_eq!(extra.get("feePayer"), Some(&json!(unique(77).to_string())));
    assert_eq!(extra.get("transactionVersions"), Some(&json!([0])));
}

/// req: SCHEME-EXACT-SVM-031
#[test]
fn finish_requirements_does_not_invent_a_blockhash_hint() {
    let finished = finish(draft(), &kind(Some(valid_kind_extra()))).unwrap();
    let extra = finished.extra.unwrap();
    assert!(!extra.contains_key("recentBlockhash"));
    assert!(!extra.contains_key("lastValidBlockHeight"));
}

/// req: SCHEME-EXACT-SVM-043
/// req: SCHEME-EXACT-SVM-054
#[test]
fn absent_kind_versions_default_to_v0() {
    let mut extra = valid_kind_extra();
    extra.remove("transactionVersions");
    let kind = kind(Some(extra));
    let finished = finish(draft(), &kind).unwrap();
    assert_eq!(
        finished.extra.unwrap().get("transactionVersions"),
        Some(&json!([0]))
    );
}

/// req: SCHEME-EXACT-SVM-055
/// req: SCHEME-EXACT-SVM-056
/// req: SCHEME-EXACT-SVM-057
#[test]
fn invalid_kind_transaction_versions_are_invalid() {
    let mut extra = valid_kind_extra();
    extra.insert("transactionVersions".to_owned(), json!(["1"]));
    let kind = kind(Some(extra));
    assert!(matches!(
        finish(draft(), &kind),
        Err(RequirementsError::Invalid { .. })
    ));
}

/// req: SCHEME-EXACT-SVM-195
/// req: SCHEME-EXACT-SVM-196
/// req: SCHEME-EXACT-SVM-197
#[test]
fn splits_beyond_kind_maximum_are_invalid() {
    let mut draft = draft();
    draft.extra.as_mut().unwrap().insert(
        "splits".to_owned(),
        json!([
            {"payTo": unique(80).to_string(), "amount":"1"},
            {"payTo": unique(81).to_string(), "amount":"1"},
            {"payTo": unique(82).to_string(), "amount":"1"}
        ]),
    );
    assert!(matches!(
        finish(draft, &kind(Some(valid_kind_extra()))),
        Err(RequirementsError::Invalid { .. })
    ));
}

/// req: SCHEME-EXACT-SVM-040
/// req: SCHEME-EXACT-SVM-164
/// req: SCHEME-EXACT-SVM-184
/// req: SCHEME-EXACT-SVM-196
/// req: SCHEME-EXACT-SVM-197
#[test]
fn ata_mark_without_sponsorship_is_invalid() {
    let mut extra = valid_kind_extra();
    extra.remove("ataCreationSponsored");
    let mut draft = draft();
    draft.extra.as_mut().unwrap().insert(
        "splits".to_owned(),
        json!([{ "payTo": unique(80).to_string(), "amount":"1", "ataCreationRequired": true }]),
    );
    assert!(matches!(
        finish(draft, &kind(Some(extra))),
        Err(RequirementsError::Invalid { .. })
    ));
}

/// req: SCHEME-EXACT-SVM-022
#[test]
fn kind_missing_fee_payer_is_missing_kind_data() {
    let kind = kind(Some(Map::new()));
    assert_eq!(
        finish(draft(), &kind).unwrap_err(),
        RequirementsError::MissingKindData { field: "feePayer" }
    );
}

#[test]
fn kind_scheme_or_network_mismatch_is_invalid() {
    for mutate_network in [false, true] {
        let mut kind = kind(Some(valid_kind_extra()));
        if mutate_network {
            kind.network = network(SOLANA_TESTNET);
        } else {
            kind.scheme = "upto".parse().unwrap();
        }
        assert!(matches!(
            finish(draft(), &kind),
            Err(RequirementsError::Invalid { .. })
        ));
    }
}

/// req: SCHEME-EXACT-SVM-019
#[test]
fn flows_declare_default_method_authorization_and_upfront() {
    let server = server();
    let mut draft = draft();
    let resolved = resolve_flow(&draft, server.flows()).unwrap();
    assert_eq!(resolved.method, "default");
    assert_eq!(resolved.flow, PaymentFlow::Authorization);
    draft.extra.as_mut().unwrap().insert(
        "assetTransferMethod".to_owned(),
        Value::String("default".to_owned()),
    );
    draft.extra.as_mut().unwrap().insert(
        "paymentFlow".to_owned(),
        Value::String("upfront".to_owned()),
    );
    assert_eq!(
        resolve_flow(&draft, server.flows()).unwrap().flow,
        PaymentFlow::Upfront
    );
}

#[test]
fn kind_extra_round_trips_the_nested_smart_wallet_feature() {
    let extra = KindExtra {
        fee_payer: unique(77),
        transaction_versions: TransactionVersions::V0,
        max_splits: 0,
        ata_creation_sponsored: false,
        smart_wallet_supported: true,
    };
    let object = extra.to_object();
    assert_eq!(
        object.get("features"),
        Some(&json!({"smartWalletSupported": true}))
    );
    let parsed = KindExtra::parse(Some(&object)).unwrap();
    assert!(parsed.smart_wallet_supported);
}
