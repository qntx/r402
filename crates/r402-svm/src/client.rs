//! Buyer-side Solana `exact` payload construction.

use std::fmt::Write as _;
use std::str::FromStr;
use std::sync::Arc;

use base64::Engine as _;
use r402_core::entropy::Entropy;
use r402_core::flow::PaymentFlow;
use r402_core::mechanism::{ClientMechanism, CreatePayloadError, PayloadContext, SchemePayload};
use r402_core::scheme::Scheme;
use r402_core::wire::PaymentRequirements;
use serde_json::Value;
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

fn supported_method(requirements: &PaymentRequirements) -> bool {
    match requirements
        .extra
        .as_ref()
        .and_then(|extra| extra.get("assetTransferMethod"))
    {
        None => true,
        Some(Value::String(method)) => method == "default",
        Some(_) => false,
    }
}

fn supported_flow(requirements: &PaymentRequirements) -> bool {
    requirements
        .payment_flow()
        .is_ok_and(|flow| matches!(flow, PaymentFlow::Authorization | PaymentFlow::Upfront))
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
    entropy: Arc<dyn Entropy>,
    config: ClientConfig,
}

/// Invalid client-mechanism configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// The compute-unit price exceeds the sponsor ceiling.
    #[error("compute unit price exceeds the sponsor ceiling")]
    ComputeUnitPriceTooHigh,
    /// The fixed scheme literal failed core validation.
    #[error("invalid exact scheme literal")]
    Scheme,
}

struct PaymentTerms {
    extra: ExactSvmExtra,
    fee_payer: Address,
    asset: Address,
    legs: Vec<crate::wire::Leg>,
}

impl ExactSvmClient {
    /// Creates a client mechanism.
    ///
    /// # Errors
    /// Returns [`ConfigError`] if the compute-unit price is above the sponsor
    /// ceiling or the fixed scheme literal is invalid.
    pub fn new(
        signer: Arc<dyn Signer>,
        provider: Arc<dyn Provider>,
        entropy: Arc<dyn Entropy>,
        config: ClientConfig,
    ) -> Result<Self, ConfigError> {
        if config.compute_unit_price > crate::MAX_SPONSORED_COMPUTE_UNIT_PRICE {
            return Err(ConfigError::ComputeUnitPriceTooHigh);
        }
        Ok(Self {
            scheme: "exact".parse().map_err(|_| ConfigError::Scheme)?,
            signer,
            provider,
            entropy,
            config,
        })
    }

    fn payment_terms(
        requirements: &PaymentRequirements,
    ) -> Result<PaymentTerms, CreatePayloadError> {
        if requirements.scheme.as_str() != "exact" {
            return Err(unsupported("unsupported_scheme"));
        }
        if requirements.network.namespace() != "solana" {
            return Err(unsupported("unsupported_network"));
        }
        if !supported_method(requirements) {
            return Err(unsupported("unsupported_asset_transfer_method"));
        }
        if !supported_flow(requirements) {
            return Err(unsupported("unsupported_payment_flow"));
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
        let pay_to =
            Address::from_str(&requirements.pay_to).map_err(|_| unsupported("invalid payTo"))?;
        let amount = requirements
            .amount
            .as_str()
            .parse::<u64>()
            .map_err(|_| unsupported("invalid amount"))?;
        let payment_legs =
            legs(&pay_to, amount, &extra).map_err(|rejection| unsupported(rejection.code()))?;
        Ok(PaymentTerms {
            extra,
            fee_payer,
            asset,
            legs: payment_legs,
        })
    }

    async fn mint(
        &self,
        asset: &Address,
    ) -> Result<(crate::programs::Mint, Address), CreatePayloadError> {
        let account = self
            .provider
            .account(asset)
            .await
            .map_err(|_| unsupported("mint account unavailable"))?
            .ok_or_else(|| unsupported("mint account missing"))?;
        if account.owner != TOKEN_PROGRAM && account.owner != TOKEN_2022_PROGRAM {
            return Err(unsupported("mint is not a token mint"));
        }
        let mint = parse_mint(&account.data).ok_or_else(|| unsupported("invalid mint"))?;
        Ok((mint, account.owner))
    }

    fn create_instruction(
        fee_payer: Address,
        destination: Address,
        owner: Address,
        asset: Address,
        token_program: Address,
    ) -> Instruction {
        Instruction {
            program_id: ATA_PROGRAM,
            accounts: vec![
                AccountMeta::new(fee_payer, true),
                AccountMeta::new(destination, false),
                AccountMeta::new_readonly(owner, false),
                AccountMeta::new_readonly(asset, false),
                AccountMeta::new_readonly(SYSTEM_PROGRAM, false),
                AccountMeta::new_readonly(token_program, false),
            ],
            data: vec![1],
        }
    }

    async fn leg_instructions(
        &self,
        terms: &PaymentTerms,
        token_program: Address,
        decimals: u8,
    ) -> Result<(Vec<Instruction>, Vec<Instruction>), CreatePayloadError> {
        let buyer = *self.signer.address();
        let source = associated_token_address(&buyer, &terms.asset, &token_program)
            .ok_or_else(|| unsupported("cannot derive source ATA"))?;
        let mut creates = Vec::new();
        let mut transfers = Vec::new();
        for leg in &terms.legs {
            let destination = associated_token_address(&leg.owner, &terms.asset, &token_program)
                .ok_or_else(|| unsupported("cannot derive destination ATA"))?;
            let missing = self
                .provider
                .account(&destination)
                .await
                .map_err(|_| unsupported("recipient account unavailable"))?
                .is_none();
            if leg.ata_creation_required && missing {
                creates.push(Self::create_instruction(
                    terms.fee_payer,
                    destination,
                    leg.owner,
                    terms.asset,
                    token_program,
                ));
            }
            transfers.push(Instruction {
                program_id: token_program,
                accounts: vec![
                    AccountMeta::new(source, false),
                    AccountMeta::new_readonly(terms.asset, false),
                    AccountMeta::new(destination, false),
                    AccountMeta::new_readonly(buyer, true),
                ],
                data: encode_transfer_checked(leg.amount, decimals).to_vec(),
            });
        }
        Ok((creates, transfers))
    }

    async fn instructions(
        &self,
        terms: &PaymentTerms,
        token_program: Address,
        decimals: u8,
    ) -> Result<Vec<Instruction>, CreatePayloadError> {
        let (creates, transfers) = self
            .leg_instructions(terms, token_program, decimals)
            .await?;
        let splits = u32::try_from(terms.legs.len().saturating_sub(1))
            .map_err(|_| unsupported("too many splits"))?;
        let create_count =
            u32::try_from(creates.len()).map_err(|_| unsupported("too many creates"))?;
        let units = 20_000_u32
            .saturating_add(15_000_u32.saturating_mul(splits))
            .saturating_add(40_000_u32.saturating_mul(create_count))
            .min(400_000);
        let mut out = vec![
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
        out.extend(creates);
        out.extend(transfers);
        out.push(Instruction {
            program_id: MEMO_PROGRAM,
            accounts: Vec::new(),
            data: memo_bytes(&terms.extra, self.entropy.as_ref())?,
        });
        Ok(out)
    }

    async fn blockhash(&self, extra: &ExactSvmExtra) -> Result<Hash, CreatePayloadError> {
        if let Some(blockhash) = extra
            .recent_blockhash
            .as_deref()
            .and_then(|text| Hash::from_str(text).ok())
        {
            return Ok(blockhash);
        }
        Ok(self
            .provider
            .latest_blockhash()
            .await
            .map_err(|_| unsupported("latest blockhash unavailable"))?
            .blockhash)
    }

    async fn encode_transaction(
        &self,
        fee_payer: &Address,
        instructions: &[Instruction],
        blockhash: Hash,
    ) -> Result<Vec<u8>, CreatePayloadError> {
        let message =
            solana_message::v0::Message::try_compile(fee_payer, instructions, &[], blockhash)
                .map_err(|_| unsupported("transaction cannot be compiled"))?;
        let message = VersionedMessage::V0(message);
        let buyer_signature = self
            .signer
            .sign_message(&message.serialize())
            .await
            .map_err(|error| CreatePayloadError::Signer(Box::new(error)))?;
        let mut transaction =
            solana_transaction::versioned::VersionedTransaction::new_unsigned(message);
        let Some(slot) = transaction.signatures.get_mut(1) else {
            return Err(unsupported("buyer is not a required signer"));
        };
        *slot = buyer_signature;
        if transaction.signatures.first() != Some(&Signature::default()) {
            return Err(unsupported("fee-payer signature must be empty"));
        }
        let wire = wincode::serialize(&transaction)
            .map_err(|_| unsupported("transaction cannot be serialized"))?;
        if wire.len() > crate::wire::MAX_LEGACY_V0_BYTES {
            return Err(unsupported("transaction_size_exceeded"));
        }
        Ok(wire)
    }
}

fn memo_bytes(extra: &ExactSvmExtra, entropy: &dyn Entropy) -> Result<Vec<u8>, CreatePayloadError> {
    if let Some(memo) = &extra.memo {
        return Ok(memo.as_bytes().to_vec());
    }
    let mut bytes = [0_u8; 16];
    entropy
        .fill(&mut bytes)
        .map_err(|_| unsupported("randomness unavailable"))?;
    let mut text = String::with_capacity(32);
    for byte in bytes {
        let _written = write!(text, "{byte:02x}");
    }
    Ok(text.into_bytes())
}

impl ClientMechanism for ExactSvmClient {
    fn scheme(&self) -> &Scheme {
        &self.scheme
    }

    fn supports(&self, requirements: &PaymentRequirements) -> bool {
        if requirements.scheme.as_str() != self.scheme.as_str()
            || requirements.network.namespace() != "solana"
        {
            return false;
        }
        if !supported_method(requirements) || !supported_flow(requirements) {
            return false;
        }
        let Ok(extra) = ExactSvmExtra::parse(requirements.extra.as_ref()) else {
            return false;
        };
        extra
            .transaction_versions
            .unwrap_or(TransactionVersions::V0)
            .contains(0)
    }

    fn create_payload<'a>(
        &'a self,
        requirements: &'a PaymentRequirements,
        _ctx: &'a PayloadContext<'a>,
    ) -> r402_core::BoxFuture<'a, Result<SchemePayload, CreatePayloadError>> {
        Box::pin(async move {
            let terms = Self::payment_terms(requirements)?;
            let (mint, token_program) = self.mint(&terms.asset).await?;
            let instructions = self
                .instructions(&terms, token_program, mint.decimals)
                .await?;
            let blockhash = self.blockhash(&terms.extra).await?;
            let wire = self
                .encode_transaction(&terms.fee_payer, &instructions, blockhash)
                .await?;
            Ok(SchemePayload {
                payload: ExactSvmPayload {
                    transaction: base64::engine::general_purpose::STANDARD.encode(wire),
                }
                .to_object(),
                extensions: None,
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
