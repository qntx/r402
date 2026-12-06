//! Core specification §6.1: asset transfer methods, payment flows and the
//! check of `accepted` against the authoritative requirements.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(
    clippy::tests_outside_test_module,
    reason = "requirement-linked test file"
)]
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::shadow_unrelated,
    reason = "test assertions"
)]

mod common;

use r402_core::error::{AsErrorCode, ErrorCode};
use r402_core::flow::{
    AcceptedMismatch, FlowDeclaration, FlowError, MethodFlows, PaymentFlow, Phase, ResolvedFlow,
    check_accepted, resolve_flow,
};
use r402_core::wire::PaymentRequirements;
use serde_json::{Value, json};

fn requirements(extra: Value) -> PaymentRequirements {
    serde_json::from_value(common::with(common::requirements(), &["extra"], extra)).unwrap()
}

fn upto_like() -> FlowDeclaration {
    FlowDeclaration::new(
        "permit2",
        vec![
            MethodFlows {
                method: "permit2",
                supported: &[PaymentFlow::Authorization],
                default: PaymentFlow::Authorization,
            },
            MethodFlows {
                method: "channel",
                supported: &[PaymentFlow::Escrow, PaymentFlow::Upfront],
                default: PaymentFlow::Escrow,
            },
        ],
    )
    .unwrap()
}

/// req: CORE-006
/// req: CORE-007
/// req: CORE-086
/// req: CORE-088
/// req: CORE-096
/// req: CORE-097
/// req: CORE-098
#[test]
fn flows_have_the_fixed_phase_table() {
    use Phase::{Resource, Settle, Verify};
    assert_eq!(
        PaymentFlow::Authorization.phases(),
        [Verify, Resource, Settle]
    );
    assert_eq!(PaymentFlow::Upfront.phases(), [Settle, Resource]);
    assert_eq!(PaymentFlow::Escrow.phases(), [Settle, Resource, Settle]);
    for flow in PaymentFlow::ALL {
        assert_eq!(flow.as_str().parse::<PaymentFlow>(), Ok(flow));
    }
}

/// req: CORE-099
/// req: CORE-100
#[test]
fn every_flow_checks_before_the_resource() {
    for flow in PaymentFlow::ALL {
        let checked = flow
            .phases()
            .iter()
            .take_while(|p| **p != Phase::Resource)
            .count();
        assert!(checked > 0, "{flow} runs the resource with nothing checked");
        assert!(
            flow.phases().contains(&Phase::Resource),
            "{flow} never runs the resource"
        );
    }
}

/// req: CORE-080
/// req: CORE-082
/// req: CORE-083
/// req: CORE-087
/// req: CORE-090
#[test]
fn omitted_keys_resolve_to_the_declared_defaults() {
    let declaration = upto_like();
    let resolved = resolve_flow(&requirements(json!({})), &declaration).unwrap();
    assert_eq!(
        resolved,
        ResolvedFlow {
            method: "permit2",
            flow: PaymentFlow::Authorization
        }
    );
    let resolved = resolve_flow(
        &requirements(json!({"assetTransferMethod": "channel"})),
        &declaration,
    )
    .unwrap();
    assert_eq!(
        resolved,
        ResolvedFlow {
            method: "channel",
            flow: PaymentFlow::Escrow
        }
    );
    let explicit =
        json!({"assetTransferMethod": "channel", "paymentFlow": "upfront", "name": "USDC"});
    assert_eq!(
        resolve_flow(&requirements(explicit), &declaration)
            .unwrap()
            .flow,
        PaymentFlow::Upfront
    );
    let bad_declaration = FlowDeclaration::new("missing", vec![]);
    assert_eq!(bad_declaration, Err(FlowError::Declaration));
    let inconsistent = vec![MethodFlows {
        method: "m",
        supported: &[PaymentFlow::Upfront],
        default: PaymentFlow::Escrow,
    }];
    assert_eq!(
        FlowDeclaration::new("m", inconsistent),
        Err(FlowError::Declaration)
    );
}

/// req: CORE-085
/// req: CORE-093
#[test]
fn servers_reject_unsupported_combinations() {
    let declaration = upto_like();
    let cases = [
        (
            json!({"assetTransferMethod": "eip3009"}),
            FlowError::UnsupportedMethod,
        ),
        (
            json!({"assetTransferMethod": "permit2", "paymentFlow": "escrow"}),
            FlowError::UnsupportedFlow,
        ),
        (json!({"paymentFlow": "streaming"}), FlowError::UnknownFlow),
        (json!({"paymentFlow": 1}), FlowError::NotAString),
        (
            json!({"assetTransferMethod": ["channel"]}),
            FlowError::NotAString,
        ),
    ];
    for (extra, error) in cases {
        assert_eq!(
            resolve_flow(&requirements(extra.clone()), &declaration),
            Err(error),
            "{extra}"
        );
        assert_eq!(
            error.error_code(),
            ErrorCode::InvalidPaymentRequirements.as_str()
        );
    }
}

/// req: CORE-091
#[test]
fn non_authorization_flows_are_written_into_accepts() {
    let declaration = upto_like();
    let mut escrow = requirements(json!({"assetTransferMethod": "channel"}));
    resolve_flow(&escrow, &declaration)
        .unwrap()
        .apply(&mut escrow);
    assert_eq!(
        escrow.extra.as_ref().unwrap()["paymentFlow"],
        json!("escrow")
    );
    assert_eq!(escrow.payment_flow(), Ok(PaymentFlow::Escrow));
    let mut authorization = requirements(json!({"name": "USDC"}));
    resolve_flow(&authorization, &declaration)
        .unwrap()
        .apply(&mut authorization);
    assert!(
        authorization
            .extra
            .as_ref()
            .unwrap()
            .get("paymentFlow")
            .is_none(),
        "authorization may stay implicit"
    );
    let mut no_extra: PaymentRequirements =
        serde_json::from_value(common::without(common::requirements(), &["extra"])).unwrap();
    ResolvedFlow {
        method: "channel",
        flow: PaymentFlow::Upfront,
    }
    .apply(&mut no_extra);
    assert_eq!(no_extra.extra.unwrap()["paymentFlow"], json!("upfront"));
}

/// req: CORE-094
#[test]
fn clients_detect_flows_they_do_not_know() {
    assert_eq!(
        requirements(json!({})).payment_flow(),
        Ok(PaymentFlow::Authorization)
    );
    assert_eq!(
        requirements(json!({"paymentFlow": "authorization"})).payment_flow(),
        Ok(PaymentFlow::Authorization)
    );
    assert_eq!(
        requirements(json!({"paymentFlow": "escrow"})).payment_flow(),
        Ok(PaymentFlow::Escrow)
    );
    assert_eq!(
        requirements(json!({"paymentFlow": "pay-later"})).payment_flow(),
        Err(FlowError::UnknownFlow)
    );
    assert_eq!(
        requirements(json!({"paymentFlow": "Escrow"})).payment_flow(),
        Err(FlowError::UnknownFlow)
    );
}

#[test]
fn accepted_must_match_the_authoritative_requirements() {
    type Mutation = (&'static dyn Fn(&mut Value), AcceptedMismatch);

    let server = requirements(json!({"name": "USDC", "assetTransferMethod": "eip3009"}));
    assert_eq!(check_accepted(&server, &server), Ok(()));
    let mut changed_extra = server.clone();
    changed_extra
        .extra
        .as_mut()
        .unwrap()
        .insert("name".to_owned(), json!("Other"));
    assert_eq!(
        check_accepted(&changed_extra, &server),
        Ok(()),
        "scheme-private extra is the mechanism's to check"
    );
    let mutate = |f: &dyn Fn(&mut Value)| {
        let mut value = serde_json::to_value(&server).unwrap();
        f(&mut value);
        serde_json::from_value::<PaymentRequirements>(value).unwrap()
    };
    let cases: [Mutation; 7] = [
        (&|v| v["scheme"] = json!("upto"), AcceptedMismatch::Scheme),
        (
            &|v| v["network"] = json!("eip155:8453"),
            AcceptedMismatch::Network,
        ),
        (&|v| v["asset"] = json!("0xother"), AcceptedMismatch::Asset),
        (
            &|v| v["payTo"] = json!("0xattacker"),
            AcceptedMismatch::PayTo,
        ),
        (&|v| v["amount"] = json!("1"), AcceptedMismatch::Amount),
        (
            &|v| v["extra"]["assetTransferMethod"] = json!("permit2"),
            AcceptedMismatch::AssetTransferMethod,
        ),
        (
            &|v| v["extra"]["paymentFlow"] = json!("authorization"),
            AcceptedMismatch::PaymentFlow,
        ),
    ];
    for (change, mismatch) in cases {
        assert_eq!(check_accepted(&mutate(change), &server), Err(mismatch));
    }
    assert_eq!(AcceptedMismatch::Scheme.error_code(), "unsupported_scheme");
    assert_eq!(
        AcceptedMismatch::PayTo.error_code(),
        "invalid_payment_requirements"
    );
}
