//! The chain-specific settlement steps for Solana `exact`.

use std::collections::{BTreeMap, VecDeque};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use r402_core::error::{ErrorCode, Fault, FaultKind, Rejection};
use r402_core::flow::check_accepted;
use r402_core::settlement::{
    Broadcast, Observation, Prepare, Prepared, Settlement, SettlementKey, TxRef,
};
use r402_core::time::{Clock, UnixTime};
use r402_core::wire::PaymentRequest;
use solana_signature::Signature;

use crate::error::SvmErrorCode;
use crate::inspect::{Terms, inspect};
use crate::provider::{ChainError, Commitment, Provider, Sent, SignatureStatus, Submitter};
use crate::transaction::decode;
use crate::verify::{VerificationEvidence, Verifier, chain_error_name, simulation_rejection};
use crate::wire::{ExactSvmExtra, ExactSvmPayload};

/// Conservative duration in which a currently valid blockhash can land.
///
/// A blockhash is valid for at most 151 blocks including its own. At four
/// seconds per block this window is ten times Solana's slot target and
/// covers skip rates up to 90%. Durable nonces are rejected by inspection,
/// so the blockhash is always the transaction lifetime.
pub const LANDING_WINDOW: Duration = Duration::from_secs(604);
const EXPIRY_CAPACITY: usize = 16_384;

/// A fully signed transaction carried from prepare to submit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedTx {
    /// Canonical signed transaction wire bytes.
    pub wire: Vec<u8>,
}

#[derive(Debug)]
struct ExpiryBook {
    bounds: BTreeMap<Signature, u64>,
    fifo: VecDeque<Signature>,
}

impl ExpiryBook {
    fn insert(&mut self, signature: Signature, bound: u64) {
        if self.bounds.insert(signature, bound).is_none() {
            self.fifo.push_back(signature);
        }
        while self.fifo.len() > EXPIRY_CAPACITY {
            if let Some(evicted) = self.fifo.pop_front() {
                self.bounds.remove(&evicted);
            }
        }
    }

    fn bound(&self, signature: &Signature) -> Option<u64> {
        self.bounds.get(signature).copied()
    }

    fn remove(&mut self, signature: &Signature) {
        self.bounds.remove(signature);
        self.fifo.retain(|known| known != signature);
    }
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
    expiries: Mutex<ExpiryBook>,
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
            expiries: Mutex::new(ExpiryBook {
                bounds: BTreeMap::new(),
                fifo: VecDeque::new(),
            }),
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
    async fn charge_sponsorship(
        &self,
        payer: &solana_address::Address,
        accounts: usize,
    ) -> Result<bool, Fault> {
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

    fn remove_expiry(&self, signature: &Signature) {
        if let Ok(mut expiries) = self.expiries.lock() {
            expiries.remove(signature);
        }
    }

    fn status_observation(&self, signature: &Signature, status: SignatureStatus) -> Observation {
        if status.commitment < self.commitment {
            return Observation::NotYet;
        }
        self.remove_expiry(signature);
        status
            .error
            .map_or(Observation::Confirmed { amount: None }, |error| {
                Observation::Failed(Self::failed(chain_error_name(error)))
            })
    }

    async fn status_or_confirmed_observation(
        &self,
        signature: &Signature,
        status: SignatureStatus,
        request: &PaymentRequest,
    ) -> Result<Observation, Fault> {
        match self.status_observation(signature, status) {
            Observation::Confirmed { .. } => self.confirmed_observation(signature, request).await,
            observation => Ok(observation),
        }
    }

    fn post_settlement_failure() -> Rejection {
        SvmErrorCode::PostSettlementTransferNotConfirmed.rejection()
    }

    fn observation_context(
        &self,
        request: &PaymentRequest,
    ) -> Option<(crate::transaction::DecodedTransaction, Terms)> {
        let payload = &request.payment_payload;
        let requirements = &request.payment_requirements;
        if check_accepted(&payload.accepted, requirements).is_err()
            || requirements.network != self.verifier.network
            || requirements.scheme.as_str() != "exact"
        {
            return None;
        }
        let extra = ExactSvmExtra::parse(requirements.extra.as_ref()).ok()?;
        if !self
            .verifier
            .fee_payers
            .iter()
            .any(|fee_payer| fee_payer.to_string() == extra.fee_payer)
        {
            return None;
        }
        let terms = self.verifier.terms(requirements, &extra).ok()?;
        let decoded = Self::decoded(request).ok()?;
        Some((decoded, terms))
    }

    fn post_settlement_observation(rejection: Result<(), Rejection>) -> Observation {
        rejection.map_or_else(Observation::Failed, |()| Observation::Confirmed {
            amount: None,
        })
    }

    async fn confirmed_observation(
        &self,
        signature: &Signature,
        request: &PaymentRequest,
    ) -> Result<Observation, Fault> {
        let Some((decoded, terms)) = self.observation_context(request) else {
            return Ok(Observation::Failed(Self::post_settlement_failure()));
        };
        if decoded
            .transaction()
            .message
            .address_table_lookups()
            .is_none_or(<[solana_message::v0::MessageAddressTableLookup]>::is_empty)
        {
            let static_keys = decoded.transaction().message.static_account_keys().to_vec();
            if inspect(&decoded, &static_keys, &terms).is_ok() {
                return Ok(Observation::Confirmed { amount: None });
            }
        }
        let Some(evidence) = self.provider.confirmed_transaction(signature).await? else {
            return Ok(Observation::NotYet);
        };
        if inspect(&decoded, &evidence.account_keys, &terms).is_ok() {
            return Ok(Observation::Confirmed { amount: None });
        }
        if evidence.inner_instructions.is_none()
            && (evidence.pre_token_balances.is_none() || evidence.post_token_balances.is_none())
        {
            return Ok(Observation::NotYet);
        }
        Ok(Self::post_settlement_observation(
            crate::smart_wallet::verify_post_settlement(&decoded, &evidence, &terms),
        ))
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
        let _decoded = Self::decoded(request)?;
        Ok(self.clock.now().saturating_add(LANDING_WINDOW))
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
            let latest = self.provider.latest_blockhash().await?;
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
            let bound = latest.last_valid_block_height.saturating_add(150);
            if let Ok(mut expiries) = self.expiries.lock() {
                expiries.insert(fee_signature, bound);
            }
            let tx = Self::tx_ref(fee_signature.to_string())?;
            let prepared = Prepared::new(
                Broadcast {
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
        tx: &'a TxRef,
        request: &'a PaymentRequest,
        _ctx: &'a r402_core::settlement::SettleContext,
    ) -> r402_core::BoxFuture<'a, Result<Observation, Fault>> {
        Box::pin(async move {
            let Ok(signature) = Signature::from_str(tx.as_str()) else {
                return Ok(Observation::NotYet);
            };
            let bound = self
                .expiries
                .lock()
                .ok()
                .and_then(|expiries| expiries.bound(&signature));
            let height = if let Some(_bound) = bound {
                Some(self.provider.block_height(Commitment::Finalized).await?)
            } else {
                None
            };
            let status = self.provider.signature_status(&signature).await?;
            if let Some(status) = status {
                return self
                    .status_or_confirmed_observation(&signature, status, request)
                    .await;
            }
            if let (Some(bound), Some(height)) = (bound, height)
                && height > bound
            {
                self.remove_expiry(&signature);
                return Ok(Observation::Failed(Self::failed(
                    "blockhash expired before the transaction landed",
                )));
            }
            Ok(Observation::NotYet)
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
