#![allow(
    clippy::excessive_nesting,
    reason = "settlement steps mirror the protocol state order"
)]

//! The chain-specific settlement steps for Solana `exact`.

use std::collections::VecDeque;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use r402_core::error::{ErrorCode, Fault, FaultKind, Rejection};
use r402_core::settlement::{Broadcast, Observation, Prepared, Settlement, SettlementKey, TxRef};
use r402_core::time::{Clock, UnixTime};
use r402_core::wire::PaymentRequest;
use solana_signature::Signature;

use crate::error::SvmErrorCode;
use crate::provider::{Commitment, Provider, Sent, Submitter};
use crate::transaction::decode;
use crate::verify::{Verifier, chain_error_name};
use crate::wire::ExactSvmPayload;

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
    entries: VecDeque<(Signature, u64)>,
}

impl ExpiryBook {
    fn insert(&mut self, signature: Signature, bound: u64) {
        if self.entries.len() == EXPIRY_CAPACITY {
            self.entries.pop_front();
        }
        self.entries.retain(|(known, _)| *known != signature);
        self.entries.push_back((signature, bound));
    }

    fn bound(&self, signature: &Signature) -> Option<u64> {
        self.entries
            .iter()
            .find(|(known, _)| known == signature)
            .map(|(_, bound)| *bound)
    }

    fn remove(&mut self, signature: &Signature) {
        self.entries.retain(|(known, _)| known != signature);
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
                entries: VecDeque::new(),
            }),
        }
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
    ) -> r402_core::BoxFuture<'a, Result<Result<Prepared, Rejection>, Fault>> {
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
            let simulation = self.provider.simulate(&wire, true).await?;
            if let Some(error) = simulation.error {
                let rejection = if error
                    == (crate::provider::ChainError::InstructionError {
                        index: checked.inspection.transfer_index,
                        custom: Some(1),
                    }) {
                    Rejection::new(&ErrorCode::InsufficientFunds)
                } else {
                    SvmErrorCode::TransactionSimulationFailed
                        .rejection()
                        .with_message(chain_error_name(error))
                };
                return Ok(Err(rejection.with_payer(checked.payer.to_string())));
            }
            let latest = self.provider.latest_blockhash().await?;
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
            Ok(Ok(prepared))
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
                if status.commitment >= self.commitment {
                    if let Ok(mut expiries) = self.expiries.lock() {
                        expiries.remove(&signature);
                    }
                    return Ok(status.error.map_or(
                        Observation::Confirmed { amount: None },
                        |error| {
                            Observation::Failed(
                                Self::failed(chain_error_name(error))
                                    .with_message(chain_error_name(error)),
                            )
                        },
                    ));
                }
                return Ok(Observation::NotYet);
            }
            if let (Some(bound), Some(height)) = (bound, height)
                && height > bound
            {
                if let Ok(mut expiries) = self.expiries.lock() {
                    expiries.remove(&signature);
                }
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
