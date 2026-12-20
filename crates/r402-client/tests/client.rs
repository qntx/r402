//! Client engine tests.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "integration test file")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::missing_assert_message,
    clippy::clone_on_ref_ptr,
    clippy::shadow_unrelated,
    clippy::excessive_nesting,
    clippy::cognitive_complexity,
    clippy::too_many_lines,
    clippy::redundant_clone,
    reason = "test assertions"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use r402_client::{AssetKey, Budget, BuildError, Client, PayError, Policy, Refusal};
use r402_core::BoxFuture;
use r402_core::flow::PaymentFlow;
use r402_core::mechanism::{ClientMechanism, CreatePayloadError, PayloadContext, SchemePayload};
use r402_core::scheme::Scheme;
use r402_core::settle::Spawn;
use r402_core::time::{Clock, UnixTime};
use r402_core::version::X402Version;
use r402_core::wire::{
    Extensions, Message as _, Object, PaymentRequired, PaymentRequirements, ResourceInfo,
};
use r402_testkit::fake::{FakeClient, NETWORK};
use r402_testkit::runtime::{ManualRuntime, yield_now};
use r402_testkit::time::ManualClock;
use serde_json::{Value, json};

const START: UnixTime = UnixTime::from_secs(1_000);

fn network() -> r402_core::network::Network {
    NETWORK.parse().unwrap()
}

fn scheme() -> Scheme {
    "fake".parse().unwrap()
}

fn resource() -> ResourceInfo {
    ResourceInfo {
        url: "https://example.test/resource".to_owned(),
        description: None,
        mime_type: None,
        service_name: None,
        tags: None,
        icon_url: None,
    }
}

fn requirements(amount: &str) -> PaymentRequirements {
    PaymentRequirements {
        scheme: scheme(),
        network: network(),
        amount: amount.parse().unwrap(),
        asset: "FAKE".to_owned(),
        pay_to: "merchant".to_owned(),
        max_timeout_seconds: 60,
        extra: None,
    }
}

fn make_required(accepts: Vec<PaymentRequirements>) -> PaymentRequired {
    PaymentRequired {
        x402_version: X402Version,
        error: None,
        resource: resource(),
        accepts,
        extensions: None,
    }
}

fn key() -> AssetKey {
    AssetKey {
        network: network(),
        asset: "FAKE".to_owned(),
    }
}

fn make_client(policy: Policy) -> (Client, Arc<ManualClock>, Arc<ManualRuntime>) {
    client_with_mechanism(policy, Arc::new(FakeClient::new().unwrap()))
}

fn client_with_mechanism(
    policy: Policy,
    mechanism: Arc<dyn ClientMechanism>,
) -> (Client, Arc<ManualClock>, Arc<ManualRuntime>) {
    let clock = Arc::new(ManualClock::new(START));
    let runtime = ManualRuntime::new(clock.clone());
    let client = Client::builder(clock.clone())
        .mechanism(mechanism)
        .policy(policy)
        .build()
        .unwrap();
    (client, clock, runtime)
}

fn payment_error(client: &Client, runtime: &ManualRuntime, required: &PaymentRequired) -> PayError {
    let client = client.clone();
    let required = required.clone();
    runtime
        .block_on(async move { client.pay("host", &required).await })
        .unwrap_err()
}

struct YieldClient {
    inner: FakeClient,
}

impl ClientMechanism for YieldClient {
    fn scheme(&self) -> &Scheme {
        self.inner.scheme()
    }

    fn supports(&self, requirements: &PaymentRequirements) -> bool {
        self.inner.supports(requirements)
    }

    fn create_payload<'a>(
        &'a self,
        requirements: &'a PaymentRequirements,
        ctx: &'a PayloadContext<'a>,
    ) -> BoxFuture<'a, Result<SchemePayload, CreatePayloadError>> {
        Box::pin(async move {
            yield_now().await;
            self.inner.create_payload(requirements, ctx).await
        })
    }
}

struct NamedClient {
    inner: FakeClient,
    scheme: Scheme,
}

impl ClientMechanism for NamedClient {
    fn scheme(&self) -> &Scheme {
        &self.scheme
    }

    fn supports(&self, requirements: &PaymentRequirements) -> bool {
        self.inner.supports(requirements)
    }

    fn create_payload<'a>(
        &'a self,
        requirements: &'a PaymentRequirements,
        ctx: &'a PayloadContext<'a>,
    ) -> BoxFuture<'a, Result<SchemePayload, CreatePayloadError>> {
        self.inner.create_payload(requirements, ctx)
    }
}

struct MarkerClient<const N: usize> {
    inner: FakeClient,
}

impl<const N: usize> ClientMechanism for MarkerClient<N> {
    fn scheme(&self) -> &Scheme {
        self.inner.scheme()
    }

    fn supports(&self, requirements: &PaymentRequirements) -> bool {
        self.inner.supports(requirements)
    }

    fn create_payload<'a>(
        &'a self,
        requirements: &'a PaymentRequirements,
        ctx: &'a PayloadContext<'a>,
    ) -> BoxFuture<'a, Result<SchemePayload, CreatePayloadError>> {
        Box::pin(async move {
            let mut created = self.inner.create_payload(requirements, ctx).await?;
            created
                .payload
                .insert("mechanism".to_owned(), Value::from(format!("marker-{N}")));
            Ok(created)
        })
    }
}

struct InstanceClient {
    inner: FakeClient,
    label: &'static str,
}

impl ClientMechanism for InstanceClient {
    fn scheme(&self) -> &Scheme {
        self.inner.scheme()
    }

    fn supports(&self, requirements: &PaymentRequirements) -> bool {
        self.inner.supports(requirements)
    }

    fn create_payload<'a>(
        &'a self,
        requirements: &'a PaymentRequirements,
        ctx: &'a PayloadContext<'a>,
    ) -> BoxFuture<'a, Result<SchemePayload, CreatePayloadError>> {
        Box::pin(async move {
            let mut created = self.inner.create_payload(requirements, ctx).await?;
            created
                .payload
                .insert("instance".to_owned(), Value::from(self.label));
            Ok(created)
        })
    }
}

struct EscrowClient {
    inner: FakeClient,
}

impl ClientMechanism for EscrowClient {
    fn scheme(&self) -> &Scheme {
        self.inner.scheme()
    }

    fn supports(&self, requirements: &PaymentRequirements) -> bool {
        self.inner.supports(requirements)
            || (requirements.scheme.as_str() == self.scheme().as_str()
                && requirements.network.as_str() == NETWORK
                && requirements.payment_flow() == Ok(PaymentFlow::Escrow))
    }

    fn create_payload<'a>(
        &'a self,
        requirements: &'a PaymentRequirements,
        ctx: &'a PayloadContext<'a>,
    ) -> BoxFuture<'a, Result<SchemePayload, CreatePayloadError>> {
        if requirements.payment_flow() == Ok(PaymentFlow::Escrow) {
            return Box::pin(std::future::ready(Ok(SchemePayload {
                payload: Object::from_iter([("nonce".to_owned(), Value::from("escrow"))]),
                extensions: None,
            })));
        }
        self.inner.create_payload(requirements, ctx)
    }
}

#[test]
fn builder_rejects_empty_and_zero_budget_bounds() {
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(START));
    assert!(matches!(
        Client::builder(clock.clone()).build(),
        Err(BuildError::Empty)
    ));
    let one: Arc<dyn ClientMechanism> = Arc::new(FakeClient::new().unwrap());
    for (window, max_hosts, expected) in [
        (Duration::ZERO, 10, BuildError::ZeroWindow),
        (Duration::from_secs(1), 0, BuildError::ZeroHostLimit),
    ] {
        let policy = Policy {
            budget: Some(Budget {
                window,
                limits: BTreeMap::new(),
                max_hosts,
            }),
            ..Policy::default()
        };
        assert_eq!(
            Client::builder(clock.clone())
                .mechanism(one.clone())
                .policy(policy)
                .build()
                .unwrap_err(),
            expected
        );
    }
}

#[test]
fn same_type_registrations_build_and_registration_order_wins() {
    let clock = Arc::new(ManualClock::new(START));
    let runtime = ManualRuntime::new(clock.clone());
    let first: Arc<dyn ClientMechanism> = Arc::new(InstanceClient {
        inner: FakeClient::new().unwrap(),
        label: "first",
    });
    let second: Arc<dyn ClientMechanism> = Arc::new(InstanceClient {
        inner: FakeClient::new().unwrap(),
        label: "second",
    });
    assert!(
        Client::builder(clock.clone())
            .mechanism(first.clone())
            .mechanism(first.clone())
            .build()
            .is_ok(),
        "registering the same mechanism twice is valid"
    );
    let client = Client::builder(clock.clone())
        .mechanism(first)
        .mechanism(second)
        .build()
        .unwrap();
    let required = make_required(vec![requirements("10")]);
    let client2 = client.clone();
    let required2 = required.clone();
    let payment = runtime.block_on(async move { client2.pay("host", &required2).await.unwrap() });
    assert_eq!(
        payment
            .payload
            .payload
            .get("instance")
            .and_then(Value::as_str),
        Some("first")
    );
}

#[test]
fn registration_order_decides_between_two_supporting_mechanisms() {
    for reverse in [false, true] {
        let clock = Arc::new(ManualClock::new(START));
        let runtime = ManualRuntime::new(clock.clone());
        let one: Arc<dyn ClientMechanism> = Arc::new(MarkerClient::<1> {
            inner: FakeClient::new().unwrap(),
        });
        let two: Arc<dyn ClientMechanism> = Arc::new(MarkerClient::<2> {
            inner: FakeClient::new().unwrap(),
        });
        let (first, second, expected) = if reverse {
            (two.clone(), one.clone(), "marker-2")
        } else {
            (one.clone(), two.clone(), "marker-1")
        };
        let client = Client::builder(clock.clone())
            .mechanism(first)
            .mechanism(second)
            .build()
            .unwrap();
        let required = make_required(vec![requirements("10")]);
        let client2 = client.clone();
        let required2 = required.clone();
        let payment =
            runtime.block_on(async move { client2.pay("host", &required2).await.unwrap() });
        assert_eq!(
            payment
                .payload
                .payload
                .get("mechanism")
                .and_then(Value::as_str),
            Some(expected)
        );
    }
}

#[test]
fn refusals_follow_the_fixed_evaluation_order() {
    let mut unknown = requirements("10");
    unknown.extra = Some(Object::from_iter([(
        "paymentFlow".to_owned(),
        Value::from("mystery"),
    )]));
    let mut unregistered = requirements("10");
    unregistered.scheme = "other".parse().unwrap();
    let mut scheme_blocked = requirements("10");
    scheme_blocked.scheme = "blocked".parse().unwrap();
    let network_blocked = requirements("10");
    let mut asset_blocked = requirements("10");
    asset_blocked.asset = "OTHER".to_owned();
    let above = requirements("100");
    let bad = requirements(&"9".repeat(78));
    let required = make_required(vec![
        unknown,
        unregistered,
        scheme_blocked.clone(),
        network_blocked,
        asset_blocked,
        above,
        bad,
    ]);
    let policy = Policy {
        schemes: Some(BTreeSet::from([scheme(), "other".parse().unwrap()])),
        networks: Some(BTreeSet::from(["fake:2".parse().unwrap()])),
        assets: Some(BTreeSet::from([key()])),
        max_amount: BTreeMap::from([(key(), "50".parse().unwrap())]),
        ..Policy::default()
    };
    let clock = Arc::new(ManualClock::new(START));
    let runtime = ManualRuntime::new(clock.clone());
    let client = Client::builder(clock.clone())
        .mechanism(Arc::new(FakeClient::new().unwrap()))
        .mechanism(Arc::new(NamedClient {
            inner: FakeClient::new().unwrap(),
            scheme: "blocked".parse().unwrap(),
        }))
        .policy(policy)
        .build()
        .unwrap();
    let error = payment_error(&client, &runtime, &required);
    let PayError::NothingAcceptable(refusals) = error else {
        panic!("expected NothingAcceptable");
    };
    assert_eq!(
        refusals,
        vec![
            Refusal::UnknownFlow,
            Refusal::UnregisteredScheme,
            Refusal::SchemeNotAllowed,
            Refusal::NetworkNotAllowed,
            Refusal::NetworkNotAllowed,
            Refusal::NetworkNotAllowed,
            Refusal::NetworkNotAllowed,
        ]
    );
}

#[test]
fn unregistered_asset_above_maximum_and_bad_amount_are_reported() {
    let mut unregistered = requirements("10");
    unregistered.scheme = "other".parse().unwrap();
    let mut asset_blocked = requirements("10");
    asset_blocked.asset = "OTHER".to_owned();
    let above = requirements("100");
    let bad = requirements(&"9".repeat(78));
    let required = make_required(vec![unregistered, asset_blocked, above, bad]);
    let policy = Policy {
        assets: Some(BTreeSet::from([key()])),
        max_amount: BTreeMap::from([(key(), "50".parse().unwrap())]),
        ..Policy::default()
    };
    let (client, _, runtime) = make_client(policy);
    let error = payment_error(&client, &runtime, &required);
    let PayError::NothingAcceptable(refusals) = error else {
        panic!("expected NothingAcceptable");
    };
    assert_eq!(
        refusals,
        vec![
            Refusal::UnregisteredScheme,
            Refusal::AssetNotAllowed,
            Refusal::AboveMaximum,
            Refusal::BadAmount,
        ]
    );
}

/// req: CORE-144
#[test]
fn unknown_payment_flow_entry_is_skipped() {
    let mut unknown = requirements("10");
    unknown.pay_to = "unknown".to_owned();
    unknown.extra = Some(Object::from_iter([(
        "paymentFlow".to_owned(),
        Value::from("mystery"),
    )]));
    let mut supported = requirements("10");
    supported.pay_to = "supported".to_owned();
    let required = make_required(vec![unknown, supported.clone()]);
    let (client, _, runtime) = make_client(Policy::default());
    let client2 = client.clone();
    let required2 = required.clone();
    let payment = runtime.block_on(async move { client2.pay("host", &required2).await.unwrap() });
    assert_eq!(payment.requirements, supported);
}

/// req: CORE-144
#[test]
fn unsupported_entry_reserves_no_budget() {
    let mut unsupported = requirements("10");
    unsupported.extra = Some(Object::from_iter([(
        "assetTransferMethod".to_owned(),
        Value::from("not-fake"),
    )]));
    let required = make_required(vec![unsupported]);
    let (client, _, runtime) = make_client(budget_policy("10", 16));
    let error = payment_error(&client, &runtime, &required);
    assert!(matches!(
        error,
        PayError::NothingAcceptable(refusals) if refusals == vec![Refusal::Unsupported]
    ));

    let supported = make_required(vec![requirements("10")]);
    let client2 = client.clone();
    let required2 = supported.clone();
    assert!(
        runtime
            .block_on(async move { client2.pay("host", &required2).await })
            .is_ok(),
        "the unsupported entry must not have spent the budget"
    );
}

/// req: CORE-095
#[test]
fn tie_break_prefers_authorization_then_upfront_then_accept_order() {
    let mut upfront = requirements("10");
    upfront.extra = Some(Object::from_iter([(
        "paymentFlow".to_owned(),
        Value::from("upfront"),
    )]));
    let authorization_later = requirements("20");
    let required = make_required(vec![upfront.clone(), authorization_later.clone()]);
    let (client, _, runtime) = make_client(Policy::default());
    let client2 = client.clone();
    let required2 = required.clone();
    let payment = runtime.block_on(async move { client2.pay("host", &required2).await.unwrap() });
    assert_eq!(payment.requirements, authorization_later);

    let mut first_auth = requirements("30");
    first_auth.pay_to = "first".to_owned();
    let mut second_auth = first_auth.clone();
    second_auth.pay_to = "second".to_owned();
    let required2build = make_required(vec![first_auth.clone(), second_auth]);
    let client2 = client.clone();
    let required2 = required2build.clone();
    let payment = runtime.block_on(async move { client2.pay("host", &required2).await.unwrap() });
    assert_eq!(payment.requirements, first_auth);
}

#[test]
fn payload_echoes_accepted_extensions_and_resource_verbatim() {
    let selected = requirements("10");
    let mut extensions_object = Object::new();
    extensions_object.insert(
        "demo".to_owned(),
        json!({"info":{"x":1},"schema":{"type":"object"}}),
    );
    let extensions = Extensions(extensions_object);
    let mut required = make_required(vec![selected.clone()]);
    required.extensions = Some(extensions.clone());
    let (client, _, runtime) = make_client(Policy::default());
    let client2 = client.clone();
    let required2 = required.clone();
    let payment = runtime.block_on(async move { client2.pay("host", &required2).await.unwrap() });
    assert_eq!(payment.payload.accepted, selected);
    assert_eq!(payment.payload.extensions, Some(extensions));
    assert_eq!(payment.payload.resource, Some(required.resource));
    assert!(payment.payload.payload.contains_key("nonce"));
}

struct OverlayClient {
    inner: FakeClient,
    overlay: Extensions,
}

impl ClientMechanism for OverlayClient {
    fn scheme(&self) -> &Scheme {
        self.inner.scheme()
    }

    fn supports(&self, requirements: &PaymentRequirements) -> bool {
        self.inner.supports(requirements)
    }

    fn create_payload<'a>(
        &'a self,
        requirements: &'a PaymentRequirements,
        ctx: &'a PayloadContext<'a>,
    ) -> BoxFuture<'a, Result<SchemePayload, CreatePayloadError>> {
        Box::pin(async move {
            let mut created = self.inner.create_payload(requirements, ctx).await?;
            created.extensions = Some(self.overlay.clone());
            Ok(created)
        })
    }
}

fn overlay_client(overlay: Extensions) -> Arc<dyn ClientMechanism> {
    Arc::new(OverlayClient {
        inner: FakeClient::new().unwrap(),
        overlay,
    })
}

fn pay_with(
    client: &Client,
    runtime: &ManualRuntime,
    required: &PaymentRequired,
) -> r402_core::wire::PaymentPayload {
    let client = client.clone();
    let required = required.clone();
    runtime
        .block_on(async move { client.pay("host", &required).await.unwrap() })
        .payload
}

#[test]
fn mechanism_extension_overlay_merges_into_the_echo() {
    let mut required = make_required(vec![requirements("10")]);
    required.extensions = Some(Extensions(Object::from_iter([(
        "demo".to_owned(),
        json!({"info":{"version":"1","serverLeaf":true},"schema":{"type":"object"}}),
    )])));
    let overlay = Extensions(Object::from_iter([(
        "demo".to_owned(),
        json!({"info":{"version":"client-attack","signature":"0xabc"}}),
    )]));
    let (client, _, runtime) = client_with_mechanism(Policy::default(), overlay_client(overlay));
    let payload = pay_with(&client, &runtime, &required);
    let merged = payload.extensions.expect("merged extensions");
    let info = &merged.0["demo"]["info"];
    // The mechanism's addition lands; the server leaf wins the collision.
    assert_eq!(info["signature"], json!("0xabc"));
    assert_eq!(info["version"], json!("1"));
    assert_eq!(info["serverLeaf"], json!(true));
    assert_eq!(merged.0["demo"]["schema"], json!({"type":"object"}));
}

#[test]
fn mechanism_overlay_without_server_declarations_passes_through() {
    let required = make_required(vec![requirements("10")]);
    let overlay = Extensions(Object::from_iter([(
        "demo".to_owned(),
        json!({"info":{"signature":"0xabc"}}),
    )]));
    let (client, _, runtime) = client_with_mechanism(
        Policy::default(),
        overlay_client(overlay.clone()),
    );
    let payload = pay_with(&client, &runtime, &required);
    assert_eq!(payload.extensions, Some(overlay));
}

fn budget_policy(limit: &str, max_hosts: usize) -> Policy {
    Policy {
        budget: Some(Budget {
            window: Duration::from_secs(60),
            limits: BTreeMap::from([(key(), limit.parse().unwrap())]),
            max_hosts,
        }),
        ..Policy::default()
    }
}

#[test]
fn concurrent_budget_reservations_allow_exactly_the_limit() {
    let mechanism: Arc<dyn ClientMechanism> = Arc::new(YieldClient {
        inner: FakeClient::new().unwrap(),
    });
    let (client, _, runtime) = client_with_mechanism(budget_policy("20", 16), mechanism);
    let required = make_required(vec![requirements("10")]);
    let outcomes = Arc::new(Mutex::new(Vec::new()));
    for _ in 0..3 {
        let client = client.clone();
        let required = required.clone();
        let outcomes = outcomes.clone();
        runtime.spawn(Box::pin(async move {
            let ok = client.pay("host", &required).await.is_ok();
            outcomes.lock().unwrap().push(ok);
        }));
    }
    runtime.run_until_idle();
    assert_eq!(outcomes.lock().unwrap().iter().filter(|ok| **ok).count(), 2);
}

#[test]
fn mechanism_failure_releases_and_payment_release_returns_budget() {
    let (client, _, runtime) = make_client(budget_policy("10", 16));
    let required = make_required(vec![requirements("10")]);
    let failing: Arc<dyn ClientMechanism> = Arc::new(FakeClient::failing().unwrap());
    let (failing_client, _, failing_runtime) =
        client_with_mechanism(budget_policy("10", 16), failing);
    let error = payment_error(&failing_client, &failing_runtime, &required);
    assert!(matches!(error, PayError::Mechanism(_)));
    let error = payment_error(&failing_client, &failing_runtime, &required);
    assert!(matches!(error, PayError::Mechanism(_)));

    let client2 = client.clone();
    let required2 = required.clone();
    let payment = runtime.block_on(async move { client2.pay("host", &required2).await.unwrap() });
    payment.release();
    let client2 = client.clone();
    let required2 = required.clone();
    let payment = runtime.block_on(async move { client2.pay("host", &required2).await.unwrap() });
    let _payload = payment.into_payload();
    let error = payment_error(&client, &runtime, &required);
    assert!(matches!(
        error,
        PayError::NothingAcceptable(refusals) if refusals == vec![Refusal::BudgetExhausted]
    ));
}

#[test]
fn dropping_pay_before_completion_releases_the_reservation() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    let mechanism: Arc<dyn ClientMechanism> = Arc::new(YieldClient {
        inner: FakeClient::new().unwrap(),
    });
    let (client, _, runtime) = client_with_mechanism(budget_policy("10", 16), mechanism);
    let required = make_required(vec![requirements("10")]);
    let client2 = client.clone();
    let required2 = required.clone();
    let mut pending = Box::pin(async move { client2.pay("host", &required2).await });
    let waker = Waker::noop().clone();
    let mut cx = Context::from_waker(&waker);
    assert!(matches!(pending.as_mut().poll(&mut cx), Poll::Pending));
    drop(pending);

    let client2 = client.clone();
    let required2 = required.clone();
    assert!(
        runtime
            .block_on(async move { client2.pay("host", &required2).await })
            .is_ok()
    );
}

#[test]
fn budget_window_rolls_and_old_release_does_not_subtract_the_new_window() {
    let (client, clock, runtime) = make_client(budget_policy("10", 16));
    let required = make_required(vec![requirements("10")]);
    let client2 = client.clone();
    let required2 = required.clone();
    let first = runtime.block_on(async move { client2.pay("host", &required2).await.unwrap() });
    clock.advance(Duration::from_secs(61));
    let client2 = client.clone();
    let required2 = required.clone();
    let second = runtime.block_on(async move { client2.pay("host", &required2).await.unwrap() });
    first.release();
    second.release();
    let client2 = client.clone();
    let required2 = required.clone();
    assert!(
        runtime
            .block_on(async move { client2.pay("host", &required2).await })
            .is_ok()
    );
}

#[test]
fn too_many_hosts_after_pruning_and_unbudgeted_assets() {
    let (client, clock, runtime) = make_client(budget_policy("10", 1));
    let required = make_required(vec![requirements("10")]);
    let client2 = client.clone();
    let required2 = required.clone();
    assert!(
        runtime
            .block_on(async move { client2.pay("one", &required2).await })
            .is_ok()
    );
    let error = payment_error(&client, &runtime, &required);
    assert!(matches!(error, PayError::TooManyHosts));
    clock.advance(Duration::from_secs(61));
    let client2 = client.clone();
    let required2 = required.clone();
    assert!(
        runtime
            .block_on(async move { client2.pay("two", &required2).await })
            .is_ok()
    );

    let mut unbudgeted = Policy {
        budget: Some(Budget {
            window: Duration::from_secs(60),
            limits: BTreeMap::new(),
            max_hosts: 1,
        }),
        ..Policy::default()
    };
    unbudgeted.budget.as_mut().unwrap().limits.clear();
    let (unbudgeted_client, _, unbudgeted_runtime) = make_client(unbudgeted);
    for host in ["one", "two", "three"] {
        let client2 = unbudgeted_client.clone();
        let required2 = required.clone();
        assert!(
            unbudgeted_runtime
                .block_on(async move { client2.pay(host, &required2).await })
                .is_ok()
        );
    }
}

#[test]
fn tie_break_prefers_upfront_over_escrow() {
    let mut upfront = requirements("10");
    upfront.extra = Some(Object::from_iter([(
        "paymentFlow".to_owned(),
        Value::from("upfront"),
    )]));
    let mut escrow = requirements("10");
    escrow.extra = Some(Object::from_iter([(
        "paymentFlow".to_owned(),
        Value::from("escrow"),
    )]));
    let required = make_required(vec![upfront.clone(), escrow]);
    let mechanism: Arc<dyn ClientMechanism> = Arc::new(EscrowClient {
        inner: FakeClient::new().unwrap(),
    });
    let (client, _, runtime) = client_with_mechanism(Policy::default(), mechanism);
    let client2 = client.clone();
    let required2 = required.clone();
    let payment = runtime.block_on(async move { client2.pay("host", &required2).await.unwrap() });
    assert_eq!(payment.requirements, upfront);
}

#[test]
fn budget_failure_falls_through_to_the_next_acceptable_entry() {
    let mut first = requirements("10");
    first.asset = "A".to_owned();
    let mut second = requirements("10");
    second.asset = "B".to_owned();
    let first_key = AssetKey {
        network: network(),
        asset: "A".to_owned(),
    };
    let second_key = AssetKey {
        network: network(),
        asset: "B".to_owned(),
    };
    let policy = Policy {
        budget: Some(Budget {
            window: Duration::from_secs(60),
            limits: BTreeMap::from([
                (first_key, "0".parse().unwrap()),
                (second_key, "10".parse().unwrap()),
            ]),
            max_hosts: 8,
        }),
        ..Policy::default()
    };
    let required = make_required(vec![first, second.clone()]);
    let (client, _, runtime) = make_client(policy);
    let client2 = client.clone();
    let required2 = required.clone();
    let payment = runtime.block_on(async move { client2.pay("host", &required2).await.unwrap() });
    assert_eq!(payment.requirements, second);
}

#[test]
fn payment_required_version_one_fails_to_decode() {
    let body = json!({
        "x402Version": 1,
        "resource": {"url":"https://example.test"},
        "accepts": [{"scheme":"fake","network":"fake:1","amount":"1","asset":"FAKE","payTo":"x","maxTimeoutSeconds":1}]
    });
    let error = PaymentRequired::from_json(body.to_string().as_bytes()).unwrap_err();
    assert_eq!(
        error.code(),
        r402_core::error::ErrorCode::InvalidX402Version
    );
}
