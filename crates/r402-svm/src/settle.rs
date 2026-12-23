//! The chain-specific settlement steps for Solana `exact`.

use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use r402_core::error::{ErrorCode, Fault, FaultKind, Rejection};
use r402_core::settlement::Reconciliation;
use r402_core::settlement::{
    Broadcast, Observation, Prepare, Prepared, Settlement, SettlementKey, TxRef,
};
use r402_core::time::{Clock, UnixTime};
use r402_core::wire::PaymentRequest;
use solana_address::Address;
use solana_signature::Signature;

use crate::error::SvmErrorCode;
use crate::provider::{ChainError, Commitment, Provider, Sent, Submitter};
use crate::transaction::decode;
use crate::verify::{VerificationEvidence, Verifier, chain_error_name, simulation_rejection};
use crate::wire::{ExactSvmExtra, ExactSvmPayload};

/// A fully signed transaction carried from prepare to submit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedTx {
    /// Canonical signed transaction wire bytes.
    pub wire: Vec<u8>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Admission {
    keys: [u8; 32],
    managed: Vec<u8>,
    static_layout: Option<Vec<u8>>,
    commitment: Commitment,
}

const fn ledger_fault() -> Fault {
    Fault::bare(FaultKind::Ledger)
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    solana_message::VersionedMessage::hash_raw_message(bytes).to_bytes()
}

fn keys_digest(keys: &[Address]) -> [u8; 32] {
    digest(&keys.iter().flat_map(Address::to_bytes).collect::<Vec<_>>())
}

fn binding(request: &PaymentRequest, wire: &[u8]) -> Result<[u8; 32], Fault> {
    let mut data = serde_json::to_value((
        "r402/svm/exact/v1",
        &request.payment_requirements,
        &request.payment_payload.accepted,
    ))
    .map_err(|_| ledger_fault())?;
    data.sort_all_objects();
    let mut bytes = serde_json::to_vec(&data).map_err(|_| ledger_fault())?;
    bytes.extend_from_slice(wire);
    Ok(digest(&bytes))
}

fn smart_wallet_preflight_rejection(error: ChainError) -> Rejection {
    SvmErrorCode::SmartWalletSimulationFailed
        .rejection()
        .with_message(chain_error_name(error))
}

fn preflight_rejection(error: ChainError, evidence: &VerificationEvidence) -> Rejection {
    match evidence {
        VerificationEvidence::Static(inspection) => {
            simulation_rejection(error, inspection.transfer_index)
        }
        VerificationEvidence::SmartWallet(_) => smart_wallet_preflight_rejection(error),
    }
}

/// Solana exact settlement steps driven by core's settlement machine.
pub struct ExactSvmSettlement {
    verifier: Arc<Verifier>,
    provider: Arc<dyn Provider>,
    submitter: Arc<dyn Submitter>,
    clock: Arc<dyn Clock>,
    commitment: Commitment,
    sponsor_budget: Option<Arc<dyn crate::sponsor::SponsorBudget>>,
    sponsor_observer: Option<Arc<dyn crate::sponsor::SponsorObserver>>,
}

impl ExactSvmSettlement {
    /// Creates settlement steps from a verifier and chain authority.
    #[must_use]
    pub fn new(
        verifier: Arc<Verifier>,
        provider: Arc<dyn Provider>,
        submitter: Arc<dyn Submitter>,
        clock: Arc<dyn Clock>,
        commitment: Commitment,
    ) -> Self {
        Self {
            verifier,
            provider,
            submitter,
            clock,
            commitment,
            sponsor_budget: None,
            sponsor_observer: None,
        }
    }

    pub(crate) fn set_sponsor_budget(&mut self, budget: Arc<dyn crate::sponsor::SponsorBudget>) {
        self.sponsor_budget = Some(budget);
    }

    pub(crate) fn set_sponsor_observer(
        &mut self,
        observer: Arc<dyn crate::sponsor::SponsorObserver>,
    ) {
        self.sponsor_observer = Some(observer);
    }

    /// Charges the sponsored creations to the payer when a budget is
    /// configured and reports the decision to the observer. Answers whether
    /// the sponsorship is granted.
    async fn charge_sponsorship(&self, payer: &Address, accounts: usize) -> Result<bool, Fault> {
        let network = &self.verifier.network;
        let granted = match &self.sponsor_budget {
            Some(budget) => budget.charge(network, payer, accounts).await?,
            None => true,
        };
        if let Some(observer) = &self.sponsor_observer {
            let decision = if granted {
                crate::sponsor::Sponsorship::Granted
            } else {
                crate::sponsor::Sponsorship::Refused
            };
            observer.sponsorship(network, accounts, decision);
        }
        Ok(granted)
    }

    fn decoded(
        request: &PaymentRequest,
    ) -> Result<crate::transaction::DecodedTransaction, Rejection> {
        let payload = ExactSvmPayload::from_object(&request.payment_payload.payload)?;
        decode(&payload.transaction)
    }

    fn tx_ref(text: String) -> Result<TxRef, Fault> {
        TxRef::new(text).map_err(|_| Fault::bare(FaultKind::Network))
    }

    fn failed(message: &'static str) -> Rejection {
        SvmErrorCode::TransactionFailed
            .rejection()
            .with_message(message)
    }

    async fn confirmed_observation(
        &self,
        signature: &Signature,
        request: &PaymentRequest,
        admission: &Admission,
        broadcast: &Broadcast,
        slot: u64,
    ) -> Result<Observation, Fault> {
        let decoded = Self::decoded(request).map_err(|_| ledger_fault())?;
        let message = &decoded.transaction().message;
        let success = Observation::Confirmed { amount: None };
        if let Some(layout) = &admission.static_layout
            && message.address_table_lookups().is_none_or(<[_]>::is_empty)
        {
            crate::inspect::replay_static(&decoded, message.static_account_keys(), layout)
                .map_err(|_| ledger_fault())?;
            return Ok(success);
        }
        let Some(evidence) = self
            .provider
            .confirmed_transaction(signature, admission.commitment)
            .await?
        else {
            return Ok(Observation::NotYet);
        };
        if evidence.slot != slot
            || evidence.message_hash != decoded.message_hash()
            || keys_digest(&evidence.account_keys) != admission.keys
        {
            return Err(Fault::bare(FaultKind::Network));
        }
        if let Some(layout) = &admission.static_layout {
            crate::inspect::replay_static(&decoded, &evidence.account_keys, layout)
                .map_err(|_| ledger_fault())?;
            return Ok(success);
        }
        if evidence.inner_instructions.is_none()
            && (evidence.pre_token_balances.is_none() || evidence.post_token_balances.is_none())
        {
            return Ok(Observation::NotYet);
        }
        let signers = admission
            .managed
            .iter()
            .map(|i| {
                evidence
                    .account_keys
                    .get(usize::from(*i))
                    .copied()
                    .ok_or_else(ledger_fault)
            })
            .collect::<Result<_, _>>()?;
        let requirements = &request.payment_requirements;
        let extra =
            ExactSvmExtra::parse(requirements.extra.as_ref()).map_err(|_| ledger_fault())?;
        let payment = crate::verify::Payment::parse(requirements, &extra, signers)
            .map_err(|_| ledger_fault())?;
        let payer = broadcast.payer.as_deref().ok_or_else(ledger_fault)?;
        Ok(
            crate::smart_wallet::verify_post_settlement(&decoded, &evidence, &payment, payer)
                .unwrap_or_else(Observation::Failed),
        )
    }
}

impl Settlement for ExactSvmSettlement {
    fn key(&self, request: &PaymentRequest) -> Result<SettlementKey, Rejection> {
        let decoded = Self::decoded(request)?;
        Ok(SettlementKey::new(format!(
            "exact:{}:{}",
            self.verifier.network,
            decoded.message_hash()
        )))
    }

    fn valid_until(&self, request: &PaymentRequest) -> Result<UnixTime, Rejection> {
        if Self::decoded(request)?.transaction().uses_durable_nonce() {
            return Err(SvmErrorCode::UnknownInstruction.rejection());
        }
        Ok(self.clock.now().saturating_add(Duration::from_secs(
            request.payment_requirements.max_timeout_seconds,
        )))
    }

    fn matches_request(
        &self,
        request: &PaymentRequest,
        broadcast: &Broadcast,
    ) -> Result<bool, Fault> {
        let context = broadcast.context.as_ref().ok_or_else(ledger_fault)?;
        let Ok(decoded) = Self::decoded(request) else {
            return Ok(false);
        };
        Ok(context.binding == binding(request, decoded.wire())?)
    }

    fn prepare<'a>(
        &'a self,
        request: &'a PaymentRequest,
        _ctx: &'a r402_core::settlement::SettleContext,
    ) -> r402_core::BoxFuture<'a, Result<Result<Prepare, Rejection>, Fault>> {
        Box::pin(async move {
            let checked = match self.verifier.check(request).await? {
                Ok(checked) => checked,
                Err(rejection) => return Ok(Err(rejection)),
            };
            let fee_payer = checked
                .decoded
                .transaction()
                .message
                .static_account_keys()
                .first()
                .copied()
                .ok_or_else(|| Fault::bare(FaultKind::Network))?;
            let fee_signature = self
                .submitter
                .sign(&fee_payer, checked.decoded.message_bytes())
                .await?;
            let mut signed = checked.decoded.transaction().clone();
            let first = signed
                .signatures
                .first_mut()
                .ok_or_else(|| Fault::bare(FaultKind::Network))?;
            *first = fee_signature;
            let wire = wincode::serialize(&signed).map_err(|_| Fault::bare(FaultKind::Network))?;
            let simulation = self.provider.simulate(&wire, true, false).await?;
            if let Some(error) = simulation.error {
                let rejection = preflight_rejection(error, &checked.evidence);
                return Ok(Err(rejection.with_payer(checked.payer.to_string())));
            }
            let (units, code) = match &checked.evidence {
                VerificationEvidence::Static(i) => (
                    i.compute_units,
                    SvmErrorCode::ComputeLimitInstructionTooHigh,
                ),
                VerificationEvidence::SmartWallet(i) => (
                    i.compute_units,
                    SvmErrorCode::SmartWalletComputeUnitsTooHigh,
                ),
            };
            if simulation.units_consumed > u64::from(units) {
                return Ok(Err(code.rejection().with_payer(checked.payer.to_string())));
            }
            let created_atas = match &checked.evidence {
                VerificationEvidence::Static(inspection) => inspection.created_atas.as_slice(),
                VerificationEvidence::SmartWallet(inspection) => inspection.created_atas.as_slice(),
            };
            if !created_atas.is_empty()
                && !self
                    .charge_sponsorship(&checked.payer, created_atas.len())
                    .await?
            {
                return Ok(Err(SvmErrorCode::SplitAtaCreationNotAuthorized
                    .rejection()
                    .with_message("ata sponsorship allowance exhausted")
                    .with_payer(checked.payer.to_string())));
            }
            let admission = Admission {
                keys: keys_digest(&checked.account_keys),
                managed: checked
                    .account_keys
                    .iter()
                    .enumerate()
                    .filter(|(_, key)| self.verifier.fee_payers.contains(key))
                    .map(|(i, _)| u8::try_from(i).map_err(|_| ledger_fault()))
                    .collect::<Result<_, _>>()?,
                static_layout: match checked.evidence {
                    VerificationEvidence::Static(i) => Some(i.layout),
                    VerificationEvidence::SmartWallet(_) => None,
                },
                commitment: self.commitment,
            };
            let context = Reconciliation {
                binding: binding(request, checked.decoded.wire())?,
                evidence: serde_json::to_vec(&admission).map_err(|_| ledger_fault())?,
            };
            let tx = Self::tx_ref(fee_signature.to_string())?;
            let prepared = Prepared::new(
                Broadcast {
                    context: Some(Box::new(context)),
                    tx,
                    payer: Some(checked.payer.to_string()),
                },
                SignedTx { wire },
            );
            Ok(Ok(Prepare::Transaction(prepared)))
        })
    }

    fn submit<'a>(
        &'a self,
        prepared: &'a Prepared,
        _ctx: &'a r402_core::settlement::SettleContext,
    ) -> r402_core::BoxFuture<'a, Result<Result<(), Rejection>, Fault>> {
        Box::pin(async move {
            let Some(payload) = prepared.payload::<SignedTx>() else {
                return Ok(Err(Rejection::new(&ErrorCode::UnexpectedSettleError)));
            };
            match self.submitter.send(&payload.wire).await? {
                Sent::Accepted => Ok(Ok(())),
                Sent::Refused => Ok(Err(Self::failed(
                    "node refused the transaction before accepting it",
                ))),
            }
        })
    }

    fn observe<'a>(
        &'a self,
        broadcast: &'a Broadcast,
        request: &'a PaymentRequest,
        _ctx: &'a r402_core::settlement::SettleContext,
    ) -> r402_core::BoxFuture<'a, Result<Observation, Fault>> {
        Box::pin(async move {
            let Ok(signature) = Signature::from_str(broadcast.tx.as_str()) else {
                return Ok(Observation::NotYet);
            };
            let context = broadcast.context.as_ref().ok_or_else(ledger_fault)?;
            let admission: Admission =
                serde_json::from_slice(&context.evidence).map_err(|_| ledger_fault())?;
            let Some(status) = self.provider.signature_status(&signature).await? else {
                return Ok(Observation::NotYet);
            };
            if status.commitment < admission.commitment {
                return Ok(Observation::NotYet);
            }
            if let Some(error) = status.error {
                let failure = Self::failed(chain_error_name(error));
                return Ok(match status.commitment {
                    Commitment::Finalized => Observation::FinalizedFailure(failure),
                    _ => Observation::Failed(failure),
                });
            }
            self.confirmed_observation(&signature, request, &admission, broadcast, status.slot)
                .await
        })
    }
}

impl std::fmt::Debug for ExactSvmSettlement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExactSvmSettlement")
            .field("commitment", &self.commitment)
            .finish_non_exhaustive()
    }
}
