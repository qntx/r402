#![allow(
    clippy::excessive_nesting,
    clippy::too_many_lines,
    reason = "transaction construction is one ordered builder pipeline"
)]

//! Buyer-side Solana `exact` payload construction.

use std::fmt::Write as _;
use std::str::FromStr;
use std::sync::Arc;

use base64::Engine as _;
use r402_core::mechanism::{ClientMechanism, CreatePayloadError, PayloadContext, SchemePayload};
use r402_core::scheme::Scheme;
use r402_core::wire::PaymentRequirements;
use solana_address::Address;
use solana_hash::Hash;
use solana_message::VersionedMessage;
use solana_signature::Signature;
use solana_transaction::{AccountMeta, Instruction};

use crate::programs::{
    ATA_PROGRAM, COMPUTE_BUDGET_PROGRAM, MEMO_PROGRAM, SYSTEM_PROGRAM, TOKEN_2022_PROGRAM,
    TOKEN_PROGRAM, associated_token_address, encode_compute_unit_limit, encode_compute_unit_price,
    encode_transfer_checked, parse_mint,
};
use crate::provider::Provider;
use crate::signer::Signer;
use crate::wire::{ExactSvmExtra, ExactSvmPayload, TransactionVersions, legs};

fn unsupported(reason: impl Into<String>) -> CreatePayloadError {
    CreatePayloadError::Unsupported {
        reason: reason.into(),
    }
}

/// Client transaction-cost configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClientConfig {
    /// Micro-lamports per compute unit.
    pub compute_unit_price: u64,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            compute_unit_price: 1,
        }
    }
}

/// Solana exact client mechanism.
pub struct ExactSvmClient {
    scheme: Scheme,
    signer: Arc<dyn Signer>,
    provider: Arc<dyn Provider>,
    config: ClientConfig,
}

impl ExactSvmClient {
    /// Creates a client mechanism.
    ///
    /// # Errors
    /// This constructor is infallible for valid string constants.
    pub fn new(signer: Arc<dyn Signer>, provider: Arc<dyn Provider>, config: ClientConfig) -> Self {
        let scheme = "exact".parse().unwrap_or_else(|_| {
            Scheme::from_str("exact")
                .ok()
                .unwrap_or_else(|| unreachable!())
        });
        Self {
            scheme,
            signer,
            provider,
            config,
        }
    }
}

impl ClientMechanism for ExactSvmClient {
    fn scheme(&self) -> &Scheme {
        &self.scheme
    }

    fn create_payload<'a>(
        &'a self,
        requirements: &'a PaymentRequirements,
        _ctx: &'a PayloadContext<'a>,
    ) -> r402_core::BoxFuture<'a, Result<SchemePayload, CreatePayloadError>> {
        Box::pin(async move {
            if requirements.scheme.as_str() != "exact" {
                return Err(unsupported("unsupported_scheme"));
            }
            let extra = ExactSvmExtra::parse(requirements.extra.as_ref())
                .map_err(|rejection| unsupported(rejection.code()))?;
            let versions = extra
                .transaction_versions
                .unwrap_or(TransactionVersions::V0);
            if !versions.contains(0) {
                return Err(unsupported("unsupported_transaction_version"));
            }
            let fee_payer =
                Address::from_str(&extra.fee_payer).map_err(|_| unsupported("invalid feePayer"))?;
            let asset =
                Address::from_str(&requirements.asset).map_err(|_| unsupported("invalid asset"))?;
            let pay_to = Address::from_str(&requirements.pay_to)
                .map_err(|_| unsupported("invalid payTo"))?;
            let amount = requirements
                .amount
                .as_str()
                .parse::<u64>()
                .map_err(|_| unsupported("invalid amount"))?;
            let payment_legs =
                legs(&pay_to, amount, &extra).map_err(|rejection| unsupported(rejection.code()))?;
            let mint_account = self
                .provider
                .account(&asset)
                .await
                .map_err(|_| unsupported("mint account unavailable"))?
                .ok_or_else(|| unsupported("mint account missing"))?;
            if mint_account.owner != TOKEN_PROGRAM && mint_account.owner != TOKEN_2022_PROGRAM {
                return Err(unsupported("mint is not a token mint"));
            }
            let mint = parse_mint(&mint_account.data).ok_or_else(|| unsupported("invalid mint"))?;
            let token_program = mint_account.owner;
            let buyer = *self.signer.address();
            let source = associated_token_address(&buyer, &asset, &token_program)
                .ok_or_else(|| unsupported("cannot derive source ATA"))?;
            let splits = u32::try_from(payment_legs.len().saturating_sub(1))
                .map_err(|_| unsupported("too many splits"))?;
            let mut creates = 0_u32;
            let mut create_instructions = Vec::new();
            let mut transfer_instructions = Vec::new();
            for leg in &payment_legs {
                let destination = associated_token_address(&leg.owner, &asset, &token_program)
                    .ok_or_else(|| unsupported("cannot derive destination ATA"))?;
                if leg.ata_creation_required
                    && self
                        .provider
                        .account(&destination)
                        .await
                        .map_err(|_| unsupported("recipient account unavailable"))?
                        .is_none()
                {
                    creates = creates.saturating_add(1);
                    create_instructions.push(Instruction {
                        program_id: ATA_PROGRAM,
                        accounts: vec![
                            AccountMeta::new(fee_payer, true),
                            AccountMeta::new(destination, false),
                            AccountMeta::new_readonly(leg.owner, false),
                            AccountMeta::new_readonly(asset, false),
                            AccountMeta::new_readonly(SYSTEM_PROGRAM, false),
                            AccountMeta::new_readonly(token_program, false),
                        ],
                        data: vec![1],
                    });
                }
                transfer_instructions.push(Instruction {
                    program_id: token_program,
                    accounts: vec![
                        AccountMeta::new(source, false),
                        AccountMeta::new_readonly(asset, false),
                        AccountMeta::new(destination, false),
                        AccountMeta::new_readonly(buyer, true),
                    ],
                    data: encode_transfer_checked(leg.amount, mint.decimals).to_vec(),
                });
            }
            let units = 20_000_u32
                .saturating_add(15_000_u32.saturating_mul(splits))
                .saturating_add(40_000_u32.saturating_mul(creates))
                .min(400_000);
            let mut instructions = vec![
                Instruction {
                    program_id: COMPUTE_BUDGET_PROGRAM,
                    accounts: Vec::new(),
                    data: encode_compute_unit_limit(units).to_vec(),
                },
                Instruction {
                    program_id: COMPUTE_BUDGET_PROGRAM,
                    accounts: Vec::new(),
                    data: encode_compute_unit_price(self.config.compute_unit_price).to_vec(),
                },
            ];
            instructions.extend(create_instructions);
            instructions.extend(transfer_instructions);
            let memo_text = if let Some(memo) = &extra.memo {
                memo.clone()
            } else {
                let mut bytes = [0_u8; 16];
                getrandom::fill(&mut bytes).map_err(|_| unsupported("randomness unavailable"))?;
                let mut text = String::with_capacity(32);
                for byte in bytes {
                    let _written = write!(text, "{byte:02x}");
                }
                text
            };
            instructions.push(Instruction {
                program_id: MEMO_PROGRAM,
                accounts: Vec::new(),
                data: memo_text.into_bytes(),
            });
            let blockhash = extra
                .recent_blockhash
                .as_deref()
                .and_then(|text| Hash::from_str(text).ok());
            let blockhash = match blockhash {
                Some(blockhash) => blockhash,
                None => {
                    self.provider
                        .latest_blockhash()
                        .await
                        .map_err(|_| unsupported("latest blockhash unavailable"))?
                        .blockhash
                }
            };
            let message =
                solana_message::v0::Message::try_compile(&fee_payer, &instructions, &[], blockhash)
                    .map_err(|_| unsupported("transaction cannot be compiled"))?;
            let message = VersionedMessage::V0(message);
            let message_bytes = message.serialize();
            let buyer_signature = self
                .signer
                .sign_message(&message_bytes)
                .await
                .map_err(|error| CreatePayloadError::Signer(Box::new(error)))?;
            let mut transaction =
                solana_transaction::versioned::VersionedTransaction::new_unsigned(message);
            if let Some(slot) = transaction.signatures.get_mut(1) {
                *slot = buyer_signature;
            } else {
                return Err(unsupported("buyer is not a required signer"));
            }
            if transaction.signatures.first() != Some(&Signature::default()) {
                return Err(unsupported("fee-payer signature must be empty"));
            }
            let wire = wincode::serialize(&transaction)
                .map_err(|_| unsupported("transaction cannot be serialized"))?;
            if wire.len() > crate::wire::MAX_LEGACY_V0_BYTES {
                return Err(unsupported("transaction_size_exceeded"));
            }
            Ok(SchemePayload {
                payload: ExactSvmPayload {
                    transaction: base64::engine::general_purpose::STANDARD.encode(wire),
                }
                .to_object(),
            })
        })
    }
}

impl std::fmt::Debug for ExactSvmClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExactSvmClient")
            .field("scheme", &self.scheme)
            .field("signer", &self.signer.address())
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}
