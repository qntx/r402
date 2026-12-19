//! Differential settlement test of the real upto-EVM Permit2 facilitator.

#![cfg(all(feature = "facilitator", feature = "client", feature = "local-signer"))]
#![allow(
    unused_crate_dependencies,
    clippy::tests_outside_test_module,
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::missing_assert_message,
    clippy::unwrap_in_result,
    clippy::redundant_clone,
    clippy::clone_on_ref_ptr,
    clippy::unnecessary_wraps,
    clippy::items_after_statements,
    clippy::significant_drop_tightening,
    clippy::map_unwrap_or,
    clippy::missing_const_for_fn,
    clippy::excessive_nesting,
    reason = "integration property test"
)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use alloy_primitives::{Address, B256, Bytes, U256, address, keccak256};
use alloy_sol_types::SolValue;
use futures_executor::block_on;
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;
use r402_core::BoxFuture;
use r402_core::error::{Fault, FaultKind};
use r402_core::ledger::MemoryLedger;
use r402_core::mechanism::FacilitatorMechanism;
use r402_core::time::{Clock, UnixTime};
use r402_core::wire::{DecodeError, Message as _, PaymentRequest};
use r402_evm::client::{LocalSigner, Signer};
use r402_evm::eip712::TypedData;
use r402_evm::networks::UPTO_PERMIT2_PROXY;
use r402_evm::provider::{
    CallOutcome, CallRequest, FeeData, Log, Provider, Receipt, SendOutcome, SendRejection,
};
use r402_evm::submitter::{AccountSubmitter, FacilitatorAccount, FeePolicy};
use r402_evm::upto::verify::UptoEvmFacilitator;
use r402_evm::verify::ChainConfig;
use r402_evm::wire::{
    TokenPermissions, UptoPermit2Authorization, UptoPermit2Payload, UptoPermit2Witness,
};
use r402_testkit::differential::{ScriptedChain, Summary, run_clocked, scenarios, schedules};
use r402_testkit::fake::{ChainScript, ObserveStep, PrepareStep, SubmitStep};
use serde_json::{Value, json};

const NETWORK: &str = "eip155:84532";
const ASSET: Address = address!("036CbD53842c5426634e7929541eC2318f3dCF7e");
const PAY_TO: Address = address!("209693Bc6afc0C5328bA36FaF03C514EF312287C");
const AMOUNT: u64 = 10_000;

fn key32(n: u64) -> [u8; 32] {
    let mut key = [0_u8; 32];
    key[24..].copy_from_slice(&n.to_be_bytes());
    key
}

fn payer_signer(index: usize) -> LocalSigner {
    LocalSigner::from_bytes(key32(index as u64 + 2)).unwrap()
}

fn payer_index_from_input(input: &Bytes, payers: &[Address]) -> Option<usize> {
    let bytes = input.get(16..36)?;
    let payer = Address::from(<[u8; 20]>::try_from(bytes).ok()?);
    payers.iter().position(|candidate| *candidate == payer)
}

#[derive(Default)]
struct ChainState {
    submits: BTreeMap<usize, usize>,
    observes: BTreeMap<B256, usize>,
    landed: BTreeMap<B256, (usize, Bytes)>,
    accepted: u64,
    fee_generation: u128,
}

struct EvmChainProvider {
    scripts: Vec<ChainScript>,
    payers: Vec<Address>,
    facilitator: Address,
    clock: Arc<dyn Clock>,
    state: Mutex<ChainState>,
}

fn settle_amount_and_deadline(input: &Bytes) -> Option<(U256, U256)> {
    type Params = (
        ((Address, U256), U256, U256),
        U256,
        Address,
        (Address, Address, U256),
        Bytes,
    );
    let (((_, _), _, deadline), amount, _, _, _): Params =
        SolValue::abi_decode_params(input.get(4..)?).ok()?;
    Some((amount, deadline))
}

fn settle_amount_of_input(input: &Bytes) -> Option<U256> {
    settle_amount_and_deadline(input).map(|(amount, _)| amount)
}

impl EvmChainProvider {
    fn new(
        scripts: &[ChainScript],
        payers: Vec<Address>,
        facilitator: Address,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            scripts: scripts.to_vec(),
            payers,
            facilitator,
            clock,
            state: Mutex::new(ChainState::default()),
        }
    }

    fn fault() -> Fault {
        Fault::bare(FaultKind::Network)
    }

    fn payment_for_owner(&self, data: &Bytes) -> Option<usize> {
        payer_index_from_input(data, &self.payers)
    }

    fn receipt_for(&self, hash: B256) -> Result<Option<Receipt>, Fault> {
        let mut state = self.state.lock().unwrap();
        let Some((payment, _input)) = state.landed.get(&hash).cloned() else {
            return Ok(None);
        };
        let step_index = *state.observes.get(&hash).unwrap_or(&0);
        *state.observes.entry(hash).or_insert(0) += 1;
        let steps = &self.scripts[payment].observe;
        let step = if steps.is_empty() {
            ObserveStep::Confirmed
        } else {
            steps[step_index.min(steps.len() - 1)]
        };
        drop(state);
        match step {
            ObserveStep::NotYet => Ok(None),
            ObserveStep::Fault => Err(Self::fault()),
            ObserveStep::Hang => Err(Fault::bare(FaultKind::Timeout)),
            ObserveStep::Failed => Ok(Some(Receipt {
                status: false,
                from: self.facilitator,
                to: Some(UPTO_PERMIT2_PROXY),
                block_number: 10,
                logs: vec![],
            })),
            ObserveStep::Confirmed => {
                let payer = self.payers[payment];
                let topic = |address: Address| {
                    let mut word = [0_u8; 32];
                    word[12..].copy_from_slice(address.as_slice());
                    B256::from(word)
                };
                let (_, input) = self
                    .state
                    .lock()
                    .unwrap()
                    .landed
                    .get(&hash)
                    .cloned()
                    .unwrap_or_default();
                let amount = settle_amount_of_input(&input).unwrap_or(U256::ZERO);
                Ok(Some(Receipt {
                    status: true,
                    from: self.facilitator,
                    to: Some(UPTO_PERMIT2_PROXY),
                    block_number: 10,
                    logs: vec![
                        Log {
                            address: UPTO_PERMIT2_PROXY,
                            topics: vec![keccak256(b"Settled()")],
                            data: Bytes::new(),
                        },
                        Log {
                            address: ASSET,
                            topics: vec![
                                keccak256("Transfer(address,address,uint256)".as_bytes()),
                                topic(payer),
                                topic(PAY_TO),
                            ],
                            data: Bytes::from(amount.to_be_bytes::<32>().to_vec()),
                        },
                    ],
                }))
            }
        }
    }
}

/// The calldata length of an upto `settle` call with a 65-byte signature:
/// 4 selector bytes, a 10-word static head and the dynamic signature tail.
const UPTO_INPUT_LEN: usize = 4 + 320 + 128;

fn upto_input_of_raw(raw: &Bytes) -> Bytes {
    let selector = keccak256(
        "settle(((address,uint256),uint256,uint256),uint256,address,(address,address,uint256),bytes)"
            .as_bytes(),
    );
    let input = raw
        .windows(4)
        .position(|w| w == &selector[..4])
        .and_then(|pos| raw.get(pos..pos + UPTO_INPUT_LEN))
        .map(Bytes::copy_from_slice)
        .unwrap_or_default();
    if settle_amount_of_input(&input).is_none() {
        return Bytes::new();
    }
    input
}

impl Provider for EvmChainProvider {
    fn chain_id(&self) -> BoxFuture<'_, Result<u64, Fault>> {
        Box::pin(async { Ok(1) })
    }
    fn balance(&self, _: Address) -> BoxFuture<'_, Result<U256, Fault>> {
        Box::pin(async { Ok(U256::ZERO) })
    }
    fn code(&self, address: Address) -> BoxFuture<'_, Result<Bytes, Fault>> {
        Box::pin(async move {
            if address == ASSET || address == UPTO_PERMIT2_PROXY {
                Ok(Bytes::from_static(&[1]))
            } else {
                Ok(Bytes::new())
            }
        })
    }

    fn call<'a>(&'a self, request: &'a CallRequest) -> BoxFuture<'a, Result<CallOutcome, Fault>> {
        Box::pin(async move {
            let payment = self.payment_for_owner(&request.data);
            if let Some(index) = payment
                && self.scripts[index].prepare == PrepareStep::Fault
            {
                return Err(Self::fault());
            }
            let selector = request.data.get(..4).unwrap_or(&[]);
            const BALANCE_OF: [u8; 4] = [0x70, 0xa0, 0x82, 0x31];
            const ALLOWANCE: [u8; 4] = [0xdd, 0x62, 0xed, 0x3e];
            let word = if selector == BALANCE_OF {
                let insufficient =
                    payment.is_some_and(|i| self.scripts[i].prepare == PrepareStep::Reject);
                let balance = if insufficient { 0 } else { 1_000_000_000_u64 };
                U256::from(balance)
            } else if selector == ALLOWANCE {
                U256::from(1_000_000_000_u64)
            } else {
                U256::ZERO
            };
            Ok(CallOutcome::Success(Bytes::from(
                word.to_be_bytes::<32>().to_vec(),
            )))
        })
    }

    fn estimate_gas<'a>(
        &'a self,
        _request: &'a CallRequest,
    ) -> BoxFuture<'a, Result<Result<u64, Bytes>, Fault>> {
        Box::pin(async move { Ok(Ok(50_000)) })
    }

    fn fees(&self) -> BoxFuture<'_, Result<FeeData, Fault>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            state.fee_generation += 1;
            Ok(FeeData {
                base_fee: Some(1),
                priority_fee: state.fee_generation,
                gas_price: 2,
            })
        })
    }

    fn nonce(&self, _account: Address, _pending: bool) -> BoxFuture<'_, Result<u64, Fault>> {
        Box::pin(async move { Ok(self.state.lock().unwrap().accepted) })
    }

    fn send_raw<'a>(&'a self, raw: &'a Bytes) -> BoxFuture<'a, Result<SendOutcome, Fault>> {
        Box::pin(async move {
            let hash = keccak256(raw);
            // The raw transaction is opaque here, but its upto proxy calldata is
            // at the end of the signed RLP payload in these small test
            // transactions. Find any scripted payer in the full bytes.
            let payment = self
                .payers
                .iter()
                .position(|payer| raw.windows(20).any(|w| w == payer.as_slice()))
                .ok_or_else(Self::fault)?;
            let input = upto_input_of_raw(raw);
            if settle_amount_and_deadline(&input)
                .is_some_and(|(_, deadline)| deadline < U256::from(self.clock.now().as_secs()))
            {
                return Ok(SendOutcome::Rejected(SendRejection::ReplacementUnderpriced));
            }
            let mut state = self.state.lock().unwrap();
            let attempt = *state.submits.get(&payment).unwrap_or(&0);
            *state.submits.entry(payment).or_insert(0) += 1;
            let steps = &self.scripts[payment].submit;
            let step = if steps.is_empty() {
                SubmitStep::Accept
            } else {
                steps[attempt.min(steps.len() - 1)]
            };
            match step {
                SubmitStep::Accept => {
                    state.accepted += 1;
                    state.landed.insert(hash, (payment, input));
                    Ok(SendOutcome::Accepted)
                }
                SubmitStep::Reject => {
                    Ok(SendOutcome::Rejected(SendRejection::ReplacementUnderpriced))
                }
                SubmitStep::FaultLanded => {
                    state.accepted += 1;
                    state.landed.insert(hash, (payment, input));
                    Err(Self::fault())
                }
                SubmitStep::FaultLost => Err(Self::fault()),
            }
        })
    }

    fn transaction_input(
        &self,
        hash: B256,
    ) -> BoxFuture<'_, Result<Option<(Address, Bytes)>, Fault>> {
        Box::pin(async move {
            Ok(self
                .state
                .lock()
                .unwrap()
                .landed
                .get(&hash)
                .map(|(_, input)| (UPTO_PERMIT2_PROXY, input.clone())))
        })
    }

    fn receipt(&self, hash: B256) -> BoxFuture<'_, Result<Option<Receipt>, Fault>> {
        let answer = self.receipt_for(hash);
        Box::pin(async move {
            if answer
                .as_ref()
                .is_err_and(|fault| fault.kind() == FaultKind::Timeout)
            {
                std::future::pending().await
            } else {
                answer
            }
        })
    }

    fn block_number(&self) -> BoxFuture<'_, Result<u64, Fault>> {
        Box::pin(async move { Ok(11) })
    }
}

struct EvmChain {
    facilitator: UptoEvmFacilitator,
    provider: Arc<EvmChainProvider>,
}

fn facilitator_account() -> FacilitatorAccount {
    FacilitatorAccount::from_bytes(key32(1)).unwrap()
}

impl EvmChain {
    #[allow(
        clippy::needless_pass_by_value,
        clippy::unnecessary_wraps,
        clippy::panic_in_result_fn,
        reason = "run_clocked requires this exact fallible constructor shape"
    )]
    fn new(scripts: &[ChainScript], clock: Arc<dyn Clock>) -> Result<Self, DecodeError> {
        let payers: Vec<_> = (0..scripts.len().max(1))
            .map(|i| payer_signer(i).address())
            .collect();
        let account = facilitator_account();
        let provider = Arc::new(EvmChainProvider::new(
            scripts,
            payers.clone(),
            account.address(),
            clock,
        ));
        let submitter = AccountSubmitter::new(
            vec![account],
            provider.clone(),
            FeePolicy {
                max_fee_per_gas: 1_000,
                max_priority_fee_per_gas: 100,
                legacy: false,
            },
            &NETWORK.parse().unwrap(),
        )
        .unwrap();
        let submitter = Arc::new(submitter);
        let facilitator = UptoEvmFacilitator::new(
            NETWORK.parse().unwrap(),
            ChainConfig {
                provider: provider.clone(),
                confirmations: 2,
                legacy: false,
                max_fee_per_gas: 1_000,
                max_priority_fee_per_gas: 100,
                gas_cap: 500_000,
            },
            submitter,
        )
        .unwrap();
        Ok(Self {
            facilitator,
            provider,
        })
    }
}

impl ScriptedChain for EvmChain {
    fn mechanism(&self) -> &dyn FacilitatorMechanism {
        &self.facilitator
    }

    fn request(
        &self,
        index: usize,
        valid_until: UnixTime,
        settle_amount: Option<u64>,
    ) -> Result<PaymentRequest, DecodeError> {
        let signer = payer_signer(index);
        let facilitator = facilitator_account().address();
        let authorization = UptoPermit2Authorization {
            permitted: TokenPermissions {
                token: ASSET,
                amount: U256::from(AMOUNT),
            },
            from: signer.address(),
            spender: UPTO_PERMIT2_PROXY,
            nonce: U256::from(index as u64 + 1000),
            deadline: U256::from(valid_until.as_secs()),
            witness: UptoPermit2Witness {
                to: PAY_TO,
                facilitator,
                valid_after: U256::ZERO,
            },
        };
        let typed = TypedData::upto_permit2(84532, &authorization);
        let signature = block_on(signer.sign_typed_data(&typed)).unwrap();
        let payload = UptoPermit2Payload {
            signature: Bytes::copy_from_slice(&signature),
            permit2_authorization: authorization,
        }
        .to_object();
        let accepted = json!({
            "scheme": "upto",
            "network": NETWORK,
            "amount": AMOUNT.to_string(),
            "asset": ASSET.to_string(),
            "payTo": PAY_TO.to_string(),
            "maxTimeoutSeconds": 60,
            "extra": {"assetTransferMethod":"permit2","facilitatorAddress":facilitator.to_string()}
        });
        let mut requirements = accepted.clone();
        requirements["amount"] = Value::String(settle_amount.unwrap_or(AMOUNT).to_string());
        let payment_payload = json!({
            "x402Version": 2,
            "accepted": accepted,
            "payload": Value::Object(payload)
        });
        let body = json!({"x402Version":2,"paymentPayload":payment_payload,"paymentRequirements":requirements});
        PaymentRequest::from_json(body.to_string().as_bytes())
    }

    fn landed(&self, tx: &r402_core::settlement::TxRef) -> bool {
        let hash: B256 = tx.as_str().parse().unwrap();
        self.provider
            .state
            .lock()
            .unwrap()
            .landed
            .contains_key(&hash)
    }
}

fn cases() -> u32 {
    std::env::var("R402_DIFF_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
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
    fn upto_evm_driver_matches_the_model(scenario in scenarios(), schedule in schedules()) {
        let summary = run_clocked(
            &scenario,
            &schedule,
            |clock| MemoryLedger::new(1024, clock),
            EvmChain::new,
        );
        let summary = match summary {
            Ok(summary) => summary,
            Err(error) => panic!("{error}\nscenario: {scenario:?}\nschedule: {schedule:?}"),
        };
        TOTAL.lock().unwrap().get_or_insert_with(Summary::default).add(&summary);
    }
}

#[test]
fn zz_report_coverage() {
    upto_evm_driver_matches_the_model();
    let total = TOTAL.lock().unwrap().clone().unwrap_or_default();
    println!(
        "upto EVM differential coverage over {} schedules: {total}",
        cases()
    );
    assert!(total.missing().is_empty(), "missing: {:?}", total.missing());
}
