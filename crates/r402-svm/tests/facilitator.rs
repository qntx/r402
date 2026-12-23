//! Facilitator mechanism surface and end-to-end behaviour.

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
    clippy::shadow_unrelated,
    reason = "test assertions and builders"
)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{Ctx, FakeProvider, FakeSubmitter, devnet, requirements};
use r402_core::ledger::MemoryLedger;
use r402_core::mechanism::{
    ClientMechanism, FacilitatorMechanism, PayloadContext, ServerMechanism,
};
use r402_core::settle::{self, Backoff};
use r402_core::settlement::{ClaimantKey, SettlementLedger};
use r402_core::time::{Clock, UnixTime};
use r402_core::version::X402Version;
use r402_core::wire::{PaymentPayload, PaymentRequest, SupportedKind};
use r402_svm::client::{ClientConfig, ExactSvmClient};
use r402_svm::facilitator::{ConfigError, ExactSvmFacilitator, FacilitatorConfig};
use r402_svm::inspect::{InstructionIdentity, InstructionTuple};
use r402_svm::networks::SOLANA_TESTNET;
use r402_svm::provider::{Commitment, LatestBlockhash, Provider, Sent, SignatureStatus, Submitter};
use r402_svm::server::ExactSvmServer;
use r402_svm::signer::LocalSigner;
use r402_svm::verify::SmartWalletPolicy;
use r402_testkit::runtime::ManualRuntime;
use r402_testkit::time::ManualClock;
use serde_json::json;
use solana_address::Address;
use solana_hash::Hash;
use solana_signature::Signature;

struct EndToEnd {
    ctx: Ctx,
    provider: Arc<FakeProvider>,
    submitter: Arc<FakeSubmitter>,
    clock: Arc<ManualClock>,
}

fn make_facilitator(config: FacilitatorConfig) -> (EndToEnd, Arc<dyn FacilitatorMechanism>) {
    let ctx = Ctx::new();
    let provider = FakeProvider::new(LatestBlockhash {
        blockhash: Hash::new_from_array([9; 32]),
        last_valid_block_height: 100,
    });
    provider.add_happy_accounts(&ctx);
    let provider = Arc::new(provider);
    let submitter = Arc::new(FakeSubmitter::new(ctx.fee.insecure_clone()));
    let clock = Arc::new(ManualClock::new(UnixTime::from_secs(1_000)));
    let provider_trait: Arc<dyn Provider> = Arc::<FakeProvider>::clone(&provider);
    let submitter_trait: Arc<dyn Submitter> = Arc::<FakeSubmitter>::clone(&submitter);
    let clock_trait: Arc<dyn Clock> = Arc::<ManualClock>::clone(&clock);
    let facilitator = Arc::new(
        ExactSvmFacilitator::new(
            devnet(),
            provider_trait,
            submitter_trait,
            clock_trait,
            config,
        )
        .unwrap(),
    );
    let mechanism: Arc<dyn FacilitatorMechanism> = Arc::<ExactSvmFacilitator>::clone(&facilitator);
    (
        EndToEnd {
            ctx,
            provider,
            submitter,
            clock,
        },
        mechanism,
    )
}

/// req: SCHEME-EXACT-SVM-022
/// req: SCHEME-EXACT-SVM-041
/// req: SCHEME-EXACT-SVM-054
/// req: SCHEME-EXACT-SVM-195
#[test]
fn facilitator_scheme_family_kind_extra_and_signers() {
    let mut config = FacilitatorConfig::default();
    config.policy.max_splits = 3;
    config.policy.ata_creation_sponsored = true;
    let (end, mechanism) = make_facilitator(config);
    assert_eq!(mechanism.scheme().as_str(), "exact");
    assert_eq!(mechanism.family().to_string(), "solana:*");
    let extra = mechanism.kind_extra(&devnet()).unwrap();
    assert_eq!(
        extra.get("feePayer"),
        Some(&json!(end.ctx.fee_address().to_string()))
    );
    assert_eq!(extra.get("transactionVersions"), Some(&json!([0])));
    assert_eq!(extra.get("maxSplits"), Some(&json!(3)));
    assert_eq!(extra.get("ataCreationSponsored"), Some(&json!(true)));
    let other: r402_core::network::Network = SOLANA_TESTNET.parse().unwrap();
    assert!(mechanism.kind_extra(&other).is_none());
    assert_eq!(
        mechanism.signers(&devnet()),
        vec![end.ctx.fee_address().to_string()]
    );
}

/// req: SCHEME-EXACT-SVM-043
/// req: SCHEME-EXACT-SVM-196
#[test]
fn kind_extra_omits_fail_closed_defaults() {
    let (_end, mechanism) = make_facilitator(FacilitatorConfig::default());
    let extra = mechanism.kind_extra(&devnet()).unwrap();
    assert!(!extra.contains_key("maxSplits"));
    assert!(!extra.contains_key("ataCreationSponsored"));
    assert!(!extra.contains_key("features"));
}

#[test]
fn smart_wallet_feature_is_advertised_only_when_enabled() {
    let mut config = FacilitatorConfig::default();
    config.policy.smart_wallet = Some(SmartWalletPolicy::default());
    let (_end, mechanism) = make_facilitator(config);
    let extra = mechanism.kind_extra(&devnet()).unwrap();
    assert_eq!(
        extra.get("features"),
        Some(&json!({"smartWalletSupported": true}))
    );
}

/// req: SCHEME-EXACT-SVM-100
#[test]
fn smart_wallet_capability_is_compile_time_and_config_is_validated() {
    let (_end, disabled) = make_facilitator(FacilitatorConfig::default());
    assert!(
        !disabled
            .kind_extra(&devnet())
            .unwrap()
            .contains_key("features")
    );

    let mut config = FacilitatorConfig::default();
    config.policy.smart_wallet = Some(SmartWalletPolicy::default());
    let (_end, enabled) = make_facilitator(config);
    assert_eq!(
        enabled.kind_extra(&devnet()).unwrap().get("features"),
        Some(&json!({"smartWalletSupported": true}))
    );

    let mut config = FacilitatorConfig::default();
    config.policy.max_compute_units = Some(0);
    assert_eq!(
        facilitator_error(config, "solana:EtWTRABZaYq6iMfeYKouRu166VU2xqa1"),
        ConfigError::ZeroComputeUnits
    );

    let mut config = FacilitatorConfig::default();
    config.policy.smart_wallet = Some(SmartWalletPolicy {
        max_compute_units: 0,
        ..SmartWalletPolicy::default()
    });
    assert_eq!(
        facilitator_error(config, "solana:EtWTRABZaYq6iMfeYKouRu166VU2xqa1"),
        ConfigError::ZeroComputeUnits
    );
}

#[test]
fn smart_wallet_policy_defaults_to_the_specification_allowlist() {
    let policy = SmartWalletPolicy::default();
    assert_eq!(policy.max_compute_units, 400_000);
    assert_eq!(policy.max_priority_fee_micro_lamports, 50_000);
    let expected = [
        "SQDS4ep65T869zMMBKyuUq6aD6EgTu8psMjkvj52pCf",
        "SMRTzfY6DfH5ik3TKiyLFfXexV8uSG3d2UksSCYdunG",
        "SWiGmQedKzMz1tiTqoJCWeGDnGXfNBp2PkXLkpCAtQo",
        "swigypWHEksbC64pWKwah1WTeh9JXwx8H1rJHLdbQMB",
        "GovER5Lthms3bLBqWub97yVrMmEogzX7xNjdXpPPCVZw",
        "CoREENxT6tW1HoK8ypY1SxRMZTcVPm7R94rH4PZNhX7d",
        &r402_svm::programs::LIGHTHOUSE_PROGRAM.to_string(),
    ]
    .map(|text| text.parse().unwrap());
    assert_eq!(policy.allowed_programs, expected);
}

fn facilitator_error(config: FacilitatorConfig, network: &str) -> ConfigError {
    let ctx = Ctx::new();
    let provider = Arc::new(FakeProvider::new(LatestBlockhash {
        blockhash: Hash::new_from_array([9; 32]),
        last_valid_block_height: 100,
    }));
    let submitter = Arc::new(FakeSubmitter::new(ctx.fee.insecure_clone()));
    let clock = Arc::new(ManualClock::new(UnixTime::from_secs(1_000)));
    ExactSvmFacilitator::new(network.parse().unwrap(), provider, submitter, clock, config)
        .unwrap_err()
}

#[test]
fn every_config_error_case_is_returned() {
    let mut config = FacilitatorConfig::default();
    config.policy.max_splits = 9;
    assert_eq!(
        facilitator_error(config, "solana:EtWTRABZaYq6iMfeYKouRu166VU2xqa1"),
        ConfigError::MaxSplits
    );

    let mut config = FacilitatorConfig::default();
    config.policy.max_compute_units = Some(0);
    assert_eq!(
        facilitator_error(config, "solana:EtWTRABZaYq6iMfeYKouRu166VU2xqa1"),
        ConfigError::ZeroComputeUnits
    );

    let mut config = FacilitatorConfig::default();
    config.policy.smart_wallet = Some(SmartWalletPolicy {
        max_compute_units: 0,
        ..SmartWalletPolicy::default()
    });
    assert_eq!(
        facilitator_error(config, "solana:EtWTRABZaYq6iMfeYKouRu166VU2xqa1"),
        ConfigError::ZeroComputeUnits
    );

    let mut config = FacilitatorConfig::default();
    config.policy.preflight = vec![InstructionTuple::new()];
    assert_eq!(
        facilitator_error(config, "solana:EtWTRABZaYq6iMfeYKouRu166VU2xqa1"),
        ConfigError::EmptyTuple
    );

    let mut config = FacilitatorConfig::default();
    config.policy.preflight = vec![vec![InstructionIdentity {
        program: common::unique(1),
        discriminator: Vec::new(),
    }]];
    assert_eq!(
        facilitator_error(config, "solana:EtWTRABZaYq6iMfeYKouRu166VU2xqa1"),
        ConfigError::EmptyDiscriminator
    );

    assert_eq!(
        facilitator_error(FacilitatorConfig::default(), "eip155:1"),
        ConfigError::NotSolana
    );
}

struct EmptySubmitter;

impl Submitter for EmptySubmitter {
    fn fee_payers(&self) -> &[Address] {
        &[]
    }

    fn sign<'a>(
        &'a self,
        _fee_payer: &'a Address,
        _message: &'a [u8],
    ) -> r402_core::BoxFuture<'a, Result<Signature, r402_core::error::Fault>> {
        Box::pin(async {
            Err(r402_core::error::Fault::bare(
                r402_core::error::FaultKind::Network,
            ))
        })
    }

    fn send<'a>(
        &'a self,
        _transaction: &'a [u8],
    ) -> r402_core::BoxFuture<'a, Result<Sent, r402_core::error::Fault>> {
        Box::pin(async {
            Err(r402_core::error::Fault::bare(
                r402_core::error::FaultKind::Network,
            ))
        })
    }
}

#[test]
fn no_fee_payers_is_a_config_error() {
    let provider = Arc::new(FakeProvider::new(LatestBlockhash {
        blockhash: Hash::new_from_array([9; 32]),
        last_valid_block_height: 100,
    }));
    let submitter = Arc::new(EmptySubmitter);
    let clock = Arc::new(ManualClock::new(UnixTime::from_secs(1_000)));
    let error = ExactSvmFacilitator::new(
        devnet(),
        provider,
        submitter,
        clock,
        FacilitatorConfig::default(),
    )
    .unwrap_err();
    assert_eq!(error, ConfigError::NoFeePayers);
}

/// req: SCHEME-EXACT-SVM-001
/// req: SCHEME-EXACT-SVM-004
/// req: SCHEME-EXACT-SVM-005
/// req: SCHEME-EXACT-SVM-007
/// req: SCHEME-EXACT-SVM-011
/// req: SCHEME-EXACT-SVM-012
/// req: SCHEME-EXACT-SVM-013
/// req: SCHEME-EXACT-SVM-014
/// req: SCHEME-EXACT-SVM-015
/// req: SCHEME-EXACT-SVM-016
/// req: SCHEME-EXACT-SVM-017
/// req: SCHEME-EXACT-SVM-018
/// req: SCHEME-EXACT-SVM-020
/// req: SCHEME-EXACT-SVM-021
/// req: SCHEME-EXACT-SVM-022
/// req: SCHEME-EXACT-SVM-045
/// req: SCHEME-EXACT-SVM-046
/// req: SCHEME-EXACT-SVM-048
/// req: SCHEME-EXACT-SVM-089
#[tokio::test]
async fn end_to_end_client_server_verify_and_settle_succeeds() {
    let (end, mechanism) = make_facilitator(FacilitatorConfig::default());
    end.provider.set_default_status(Some(SignatureStatus {
        slot: 7,
        commitment: Commitment::Confirmed,
        error: None,
    }));

    let server = ExactSvmServer::new().unwrap();
    let kind_extra = mechanism.kind_extra(&devnet()).unwrap();
    let draft = requirements(&end.ctx);
    let kind = SupportedKind {
        x402_version: X402Version,
        scheme: draft.scheme.clone(),
        network: draft.network.clone(),
        extra: Some(kind_extra),
    };
    let finished = server.finish_requirements(draft, &kind).unwrap();

    let mut buyer_bytes = end.ctx.payer.insecure_clone().to_bytes();
    let buyer = Arc::new(LocalSigner::from_keypair_bytes(&mut buyer_bytes).unwrap());
    let provider: Arc<dyn Provider> = Arc::<FakeProvider>::clone(&end.provider);
    let client = ExactSvmClient::new(
        buyer,
        provider,
        Arc::new(r402_core::entropy::OsEntropy),
        ClientConfig::default(),
    )
    .unwrap();
    let context = PayloadContext {
        now: UnixTime::from_secs(1_000),
        extensions: None,
    };
    let payload = client.create_payload(&finished, &context).await.unwrap();
    let request = PaymentRequest {
        x402_version: X402Version,
        payment_payload: PaymentPayload {
            x402_version: X402Version,
            resource: None,
            accepted: finished.clone(),
            payload: payload.payload,
            extensions: None,
        },
        payment_requirements: finished,
    };

    let verify_context = r402_core::mechanism::VerifyContext {
        now: UnixTime::from_secs(1_000),
    };
    let verified = mechanism
        .verify(&request, &verify_context)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        verified.payer.as_deref(),
        Some(end.ctx.payer_address().to_string().as_str())
    );

    let clock_trait: Arc<dyn Clock> = Arc::<ManualClock>::clone(&end.clock);
    let ledger = Arc::new(MemoryLedger::new(8, clock_trait));
    let ledger_trait: Arc<dyn SettlementLedger> = Arc::<MemoryLedger>::clone(&ledger);
    let runtime = ManualRuntime::new(Arc::<ManualClock>::clone(&end.clock));
    let response = runtime.block_on({
        let request = request.clone();
        let mechanism = Arc::<dyn FacilitatorMechanism>::clone(&mechanism);
        let clock = Arc::<ManualClock>::clone(&end.clock);
        async move {
            let claimant = ClaimantKey::new("svm-facilitator-e2e").unwrap();
            settle::settle(
                &request,
                Some(&claimant),
                mechanism.settlement(),
                ledger_trait.as_ref(),
                clock.as_ref(),
                clock.as_ref(),
                UnixTime::from_secs(1_030),
                Backoff {
                    initial: Duration::from_secs(1),
                    max: Duration::from_secs(2),
                },
            )
            .await
            .unwrap()
        }
    });
    assert!(response.success, "{response:?}");
    assert_eq!(
        response.payer.as_deref(),
        Some(end.ctx.payer_address().to_string().as_str())
    );
    assert!(response.transaction.parse::<Signature>().is_ok());
    assert_eq!(end.submitter.send_calls(), 1);
}
