//! Differential run of the SVM facilitator against the settlement model.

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
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test assertions and scripted-chain builders"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use base64::Engine;
use common::{Ctx, devnet, requirements};
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;
use r402_core::error::{Fault, FaultKind};
use r402_core::ledger::MemoryLedger;
use r402_core::mechanism::FacilitatorMechanism;
use r402_core::settlement::TxRef;
use r402_core::time::{Clock, UnixTime};
use r402_core::version::X402Version;
use r402_core::wire::{DecodeError, PaymentPayload, PaymentRequest};
use r402_svm::facilitator::{ExactSvmFacilitator, FacilitatorConfig};
use r402_svm::programs::{
    MEMO_PROGRAM, TOKEN_PROGRAM, encode_compute_unit_limit, encode_compute_unit_price,
};
use r402_svm::provider::{
    Account, ChainError, Commitment, ConfirmedTransactionEvidence, LatestBlockhash, Provider, Sent,
    SignatureStatus, Simulation, Submitter,
};
use r402_svm::wire::ExactSvmPayload;
use r402_testkit::differential::{ScriptedChain, Summary, run_clocked, scenarios, schedules};
use r402_testkit::fake::{ChainScript, ObserveStep, PrepareStep, SubmitStep};
use solana_address::Address;
use solana_hash::Hash;
use solana_keypair::Signer as _;
use solana_message::VersionedMessage;
use solana_signature::Signature;
use solana_transaction::Instruction;
use solana_transaction::versioned::VersionedTransaction;

mod common;

#[derive(Debug, Default)]
struct SharedState {
    blockhashes: Mutex<BTreeMap<Hash, (usize, UnixTime)>>,
    submits: Mutex<BTreeMap<usize, usize>>,
    landed: Mutex<BTreeMap<Signature, usize>>,
    rejected: Mutex<BTreeSet<Signature>>,
    observed: Mutex<BTreeMap<Signature, usize>>,
}

struct ChainProvider {
    shared: Arc<SharedState>,
    scripts: Vec<ChainScript>,
    clock: Arc<dyn Clock>,
    ctx: Ctx,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn mark_landed(shared: &SharedState, signature: Signature, index: usize, expired: bool) {
    if !expired {
        lock(&shared.landed).insert(signature, index);
    }
}

const fn fault() -> Fault {
    Fault::bare(FaultKind::Network)
}

fn decode_wire(wire: &[u8]) -> Option<VersionedTransaction> {
    wincode::deserialize(wire).ok()
}

const fn height(now: UnixTime) -> u64 {
    now.as_secs()
        .saturating_sub(r402_testkit::differential::START.as_secs())
        .saturating_mul(6)
}

impl ChainProvider {
    fn payment(&self, transaction: &[u8]) -> Option<(usize, bool, VersionedTransaction)> {
        let decoded = decode_wire(transaction)?;
        let (index, valid_until) = lock(&self.shared.blockhashes)
            .get(decoded.message.recent_blockhash())
            .copied()?;
        Some((index, self.clock.now() >= valid_until, decoded))
    }

    fn script(&self, index: usize) -> ChainScript {
        self.scripts
            .get(index)
            .cloned()
            .unwrap_or_else(ChainScript::confirmed)
    }
}

impl Provider for ChainProvider {
    fn minimum_balance(&self, _space: u64) -> r402_core::BoxFuture<'_, Result<u64, Fault>> {
        Box::pin(async { Err(Fault::bare(FaultKind::Network)) })
    }
    fn genesis_hash(&self) -> r402_core::BoxFuture<'_, Result<Hash, Fault>> {
        Box::pin(async { Ok(Hash::new_from_array([7; 32])) })
    }

    fn balance<'a>(&'a self, _: &'a Address) -> r402_core::BoxFuture<'a, Result<u64, Fault>> {
        Box::pin(async { Ok(0) })
    }

    fn account<'a>(
        &'a self,
        address: &'a Address,
    ) -> r402_core::BoxFuture<'a, Result<Option<Account>, Fault>> {
        let account = if *address == self.ctx.mint {
            let mut data = vec![0_u8; 82];
            data[44] = self.ctx.decimals;
            data[45] = 1;
            Some(Account {
                owner: TOKEN_PROGRAM,
                lamports: 1,
                data,
            })
        } else if *address == self.ctx.merchant_ata() {
            Some(Account {
                owner: TOKEN_PROGRAM,
                lamports: 1,
                data: vec![0_u8; 165],
            })
        } else {
            None
        };
        Box::pin(async move { Ok(account) })
    }

    fn latest_blockhash(&self) -> r402_core::BoxFuture<'_, Result<LatestBlockhash, Fault>> {
        let height = height(self.clock.now());
        let mut bytes = [0_u8; 32];
        bytes[..8].copy_from_slice(&height.to_le_bytes());
        bytes[8] = 99;
        Box::pin(async move {
            Ok(LatestBlockhash {
                blockhash: Hash::new_from_array(bytes),
                last_valid_block_height: height.saturating_add(150),
            })
        })
    }

    fn block_height(
        &self,
        _commitment: Commitment,
    ) -> r402_core::BoxFuture<'_, Result<u64, Fault>> {
        let height = height(self.clock.now());
        Box::pin(async move { Ok(height) })
    }

    fn simulate<'a>(
        &'a self,
        transaction: &'a [u8],
        _sig_verify: bool,
        _inner_instructions: bool,
    ) -> r402_core::BoxFuture<'a, Result<Simulation, Fault>> {
        let answer = self.payment(transaction).map(|(index, expired, _)| {
            if expired {
                return Ok(Simulation {
                    units_consumed: 1,
                    error: Some(ChainError::BlockhashNotFound),
                    inner_instructions: None,
                });
            }
            match self.script(index).prepare {
                PrepareStep::Sign => Ok(Simulation {
                    units_consumed: 1,
                    error: None,
                    inner_instructions: None,
                }),
                PrepareStep::Reject => Ok(Simulation {
                    units_consumed: 1,
                    error: Some(ChainError::InstructionError {
                        index: 2,
                        custom: Some(1),
                    }),
                    inner_instructions: None,
                }),
                PrepareStep::Fault => Err(fault()),
            }
        });
        Box::pin(async move { answer.unwrap_or_else(|| Err(fault())) })
    }

    fn confirmed_transaction<'a>(
        &'a self,
        _signature: &'a Signature,
        _commitment: Commitment,
    ) -> r402_core::BoxFuture<'a, Result<Option<ConfirmedTransactionEvidence>, Fault>> {
        Box::pin(async { Ok(None) })
    }

    fn signature_status<'a>(
        &'a self,
        signature: &'a Signature,
    ) -> r402_core::BoxFuture<'a, Result<Option<SignatureStatus>, Fault>> {
        let step = {
            let landed = lock(&self.shared.landed);
            landed.get(signature).copied().map(|index| {
                drop(landed);
                let script = self.script(index);
                let mut observed = lock(&self.shared.observed);
                let position = observed.entry(*signature).or_default();
                let step = script
                    .observe
                    .get(*position)
                    .or_else(|| script.observe.last())
                    .copied()
                    .unwrap_or(ObserveStep::Confirmed);
                *position = position.saturating_add(1);
                drop(observed);
                step
            })
        };
        Box::pin(async move {
            match step {
                None | Some(ObserveStep::NotYet) => Ok(None),
                Some(ObserveStep::Fault) => Err(fault()),
                Some(ObserveStep::Confirmed) => Ok(Some(SignatureStatus {
                    slot: 7,
                    commitment: Commitment::Confirmed,
                    error: None,
                })),
                Some(ObserveStep::Failed) => Ok(Some(SignatureStatus {
                    slot: 7,
                    commitment: Commitment::Confirmed,
                    error: Some(ChainError::Other),
                })),
                Some(ObserveStep::Hang) => std::future::pending().await,
            }
        })
    }
}

struct ChainSubmitter {
    shared: Arc<SharedState>,
    scripts: Vec<ChainScript>,
    clock: Arc<dyn Clock>,
    fee: solana_keypair::Keypair,
    fee_payers: Vec<Address>,
}

impl ChainSubmitter {
    fn script(&self, index: usize) -> ChainScript {
        self.scripts
            .get(index)
            .cloned()
            .unwrap_or_else(ChainScript::confirmed)
    }

    fn payment(&self, transaction: &[u8]) -> Option<(usize, bool, Signature)> {
        let decoded = decode_wire(transaction)?;
        let (index, valid_until) = lock(&self.shared.blockhashes)
            .get(decoded.message.recent_blockhash())
            .copied()?;
        let signature = decoded.signatures.first().copied()?;
        Some((index, self.clock.now() >= valid_until, signature))
    }
}

impl Submitter for ChainSubmitter {
    fn fee_payers(&self) -> &[Address] {
        &self.fee_payers
    }

    fn sign<'a>(
        &'a self,
        fee_payer: &'a Address,
        message: &'a [u8],
    ) -> r402_core::BoxFuture<'a, Result<Signature, Fault>> {
        let result = if self.fee.pubkey() == *fee_payer {
            Ok(self.fee.sign_message(message))
        } else {
            Err(fault())
        };
        Box::pin(async move { result })
    }

    fn send<'a>(&'a self, transaction: &'a [u8]) -> r402_core::BoxFuture<'a, Result<Sent, Fault>> {
        let answer = self
            .payment(transaction)
            .map(|(index, expired, signature)| {
                let step = {
                    let mut submits = lock(&self.shared.submits);
                    let position = submits.entry(index).or_default();
                    let script = self.script(index);
                    let step = script
                        .submit
                        .get(*position)
                        .or_else(|| script.submit.last())
                        .copied()
                        .unwrap_or(SubmitStep::Accept);
                    *position = position.saturating_add(1);
                    drop(submits);
                    step
                };
                if lock(&self.shared.rejected).contains(&signature) {
                    return Ok(Sent::Refused);
                }
                match step {
                    SubmitStep::Accept => {
                        mark_landed(&self.shared, signature, index, expired);
                        Ok(Sent::Accepted)
                    }
                    SubmitStep::Reject => {
                        lock(&self.shared.rejected).insert(signature);
                        Ok(Sent::Refused)
                    }
                    SubmitStep::FaultLanded => {
                        mark_landed(&self.shared, signature, index, expired);
                        Err(fault())
                    }
                    SubmitStep::FaultLost => Err(fault()),
                }
            });
        Box::pin(async move { answer.unwrap_or_else(|| Err(fault())) })
    }
}

struct SvmChain {
    mechanism: ExactSvmFacilitator,
    shared: Arc<SharedState>,
    ctx: Ctx,
}

impl SvmChain {
    #[allow(
        clippy::needless_pass_by_value,
        clippy::unnecessary_wraps,
        clippy::panic_in_result_fn,
        reason = "run_clocked requires this exact fallible constructor shape"
    )]
    fn new(scripts: &[ChainScript], clock: Arc<dyn Clock>) -> Result<Self, DecodeError> {
        let ctx = Ctx::new();
        let shared = Arc::new(SharedState::default());
        let provider = Arc::new(ChainProvider {
            shared: Arc::clone(&shared),
            scripts: scripts.to_vec(),
            clock: Arc::clone(&clock),
            ctx: Ctx {
                fee: ctx.fee.insecure_clone(),
                payer: ctx.payer.insecure_clone(),
                merchant: ctx.merchant,
                mint: ctx.mint,
                hash: ctx.hash.clone(),
                amount: ctx.amount,
                decimals: ctx.decimals,
                memo: ctx.memo,
            },
        });
        let submitter = Arc::new(ChainSubmitter {
            shared: Arc::clone(&shared),
            scripts: scripts.to_vec(),
            clock: Arc::clone(&clock),
            fee: ctx.fee.insecure_clone(),
            fee_payers: vec![ctx.fee_address()],
        });
        let mechanism = ExactSvmFacilitator::new(
            devnet(),
            provider,
            submitter,
            Arc::clone(&clock),
            FacilitatorConfig::default(),
        )
        .unwrap_or_else(|error| panic!("fixed facilitator configuration is valid: {error}"));
        Ok(Self {
            mechanism,
            shared,
            ctx,
        })
    }

    fn blockhash(index: usize) -> Hash {
        let mut bytes = [0_u8; 32];
        bytes[..8].copy_from_slice(&u64::try_from(index).unwrap_or(u64::MAX).to_le_bytes());
        bytes[8] = 17;
        Hash::new_from_array(bytes)
    }

    fn payment_transaction(&self, index: usize, blockhash: Hash) -> String {
        let memo = format!("payment-{index}");
        let instructions = vec![
            Instruction {
                program_id: r402_svm::programs::COMPUTE_BUDGET_PROGRAM,
                accounts: Vec::new(),
                data: encode_compute_unit_limit(100_000).to_vec(),
            },
            Instruction {
                program_id: r402_svm::programs::COMPUTE_BUDGET_PROGRAM,
                accounts: Vec::new(),
                data: encode_compute_unit_price(1).to_vec(),
            },
            self.ctx.transfer(self.ctx.amount, self.ctx.decimals),
            Instruction {
                program_id: MEMO_PROGRAM,
                accounts: Vec::new(),
                data: memo.into_bytes(),
            },
        ];
        let message = VersionedMessage::V0(
            solana_message::v0::Message::try_compile(
                &self.ctx.fee_address(),
                &instructions,
                &[],
                blockhash,
            )
            .unwrap(),
        );
        let buyer_signature = self.ctx.payer.sign_message(&message.serialize());
        let mut transaction = VersionedTransaction::new_unsigned(message);
        transaction.signatures[1] = buyer_signature;
        base64::engine::general_purpose::STANDARD.encode(wincode::serialize(&transaction).unwrap())
    }
}

impl ScriptedChain for SvmChain {
    fn mechanism(&self) -> &dyn FacilitatorMechanism {
        &self.mechanism
    }

    fn request(
        &self,
        index: usize,
        valid_until: UnixTime,
        _settle_amount: Option<u64>,
    ) -> Result<PaymentRequest, DecodeError> {
        let blockhash = Self::blockhash(index);
        lock(&self.shared.blockhashes).insert(blockhash.clone(), (index, valid_until));
        let transaction = self.payment_transaction(index, blockhash);
        let mut accepted = requirements(&self.ctx);
        accepted.extra.as_mut().unwrap().insert(
            "memo".to_owned(),
            serde_json::json!(format!("payment-{index}")),
        );
        Ok(PaymentRequest {
            x402_version: X402Version,
            payment_payload: PaymentPayload {
                x402_version: X402Version,
                resource: None,
                accepted: accepted.clone(),
                payload: ExactSvmPayload { transaction }.to_object(),
                extensions: None,
            },
            payment_requirements: accepted,
        })
    }

    fn landed(&self, tx: &TxRef) -> bool {
        tx.as_str()
            .parse::<Signature>()
            .is_ok_and(|signature| lock(&self.shared.landed).contains_key(&signature))
    }
}

fn cases() -> u32 {
    std::env::var("R402_DIFF_CASES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(10_000)
}

static TOTAL: Mutex<Option<Summary>> = Mutex::new(None);

proptest! {
    #![proptest_config(ProptestConfig {
        cases: cases(),
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource("proptest-regressions"))),
        ..ProptestConfig::default()
    })]

    #[test]
    fn svm_facilitator_and_ledger_match_the_model(
        scenario in scenarios(),
        schedule in schedules()
    ) {
        let summary = run_clocked(
            &scenario,
            &schedule,
            |clock| MemoryLedger::new(1024, clock),
            SvmChain::new,
        );
        let summary = match summary {
            Ok(summary) => summary,
            Err(error) => panic!("{error}\nscenario: {scenario:?}\nschedule: {schedule:?}"),
        };
        let mut total = TOTAL.lock().unwrap();
        total.get_or_insert_with(Summary::default).add(&summary);
    }
}

#[test]
fn zz_report_coverage() {
    svm_facilitator_and_ledger_match_the_model();
    let total = TOTAL.lock().unwrap().clone().unwrap_or_default();
    println!(
        "svm differential coverage over {} schedules: {total}",
        cases()
    );
    assert!(
        total.missing().is_empty(),
        "no schedule produced these classes: {:?}",
        total
            .missing()
            .iter()
            .map(|class| class.name())
            .collect::<Vec<_>>()
    );
}
