#![allow(
    dead_code,
    reason = "shared harness items are used by different test binaries"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use base64::Engine;
use r402_core::amount::Amount;
use r402_core::error::{Fault, FaultKind};
use r402_core::network::Network;
use r402_core::version::X402Version;
use r402_core::wire::{PaymentPayload, PaymentRequest, PaymentRequirements};
use r402_svm::inspect::{Terms, inspect};
use r402_svm::networks::SOLANA_DEVNET;
use r402_svm::programs::{
    ATA_PROGRAM, COMPUTE_BUDGET_PROGRAM, CREATE_IDEMPOTENT_DISCRIMINATOR, LOOKUP_TABLE_PROGRAM,
    MEMO_PROGRAM, SYSTEM_PROGRAM, TOKEN_PROGRAM, associated_token_address,
    encode_compute_unit_limit, encode_compute_unit_price, encode_transfer_checked,
};
use r402_svm::provider::{
    Account, Commitment, ConfirmedTokenBalance, ConfirmedTransactionEvidence, InnerInstruction,
    InnerInstructionGroup, LatestBlockhash, ParsedTransferChecked, Provider, Sent, SignatureStatus,
    Simulation, Submitter,
};
use r402_svm::transaction::{DecodedTransaction, decode};
use r402_svm::wire::{ExactSvmExtra, ExactSvmPayload, Leg};
use solana_address::Address;
use solana_hash::Hash;
use solana_keypair::Keypair;
use solana_keypair::Signer;
use solana_message::VersionedMessage;
use solana_signature::Signature;
use solana_transaction::versioned::VersionedTransaction;
use solana_transaction::{AccountMeta, Instruction};

pub(crate) const fn unique(byte: u8) -> Address {
    Address::new_from_array([byte; 32])
}

pub(crate) struct Ctx {
    pub(crate) fee: Keypair,
    pub(crate) payer: Keypair,
    pub(crate) merchant: Address,
    pub(crate) mint: Address,
    pub(crate) hash: Hash,
    pub(crate) amount: u64,
    pub(crate) decimals: u8,
    pub(crate) memo: &'static [u8],
}

impl Ctx {
    pub(crate) fn new() -> Self {
        Self {
            fee: Keypair::new(),
            payer: Keypair::new(),
            merchant: unique(11),
            mint: unique(22),
            hash: Hash::new_from_array([7; 32]),
            amount: 1_000_000,
            decimals: 6,
            memo: b"invoice-1",
        }
    }

    pub(crate) fn fee_address(&self) -> Address {
        self.fee.pubkey()
    }

    pub(crate) fn payer_address(&self) -> Address {
        self.payer.pubkey()
    }

    pub(crate) fn merchant_ata(&self) -> Address {
        associated_token_address(&self.merchant, &self.mint, &TOKEN_PROGRAM).unwrap()
    }

    pub(crate) fn payer_ata(&self) -> Address {
        associated_token_address(&self.payer_address(), &self.mint, &TOKEN_PROGRAM).unwrap()
    }

    pub(crate) fn terms(&self) -> Terms {
        Terms {
            amount: self.amount,
            legs: vec![Leg {
                owner: self.merchant,
                amount: self.amount,
                primary: true,
                ata_creation_required: false,
            }],
            asset: self.mint,
            memo: Some(self.memo.to_vec()),
            fee_payer: self.fee_address(),
            signers: vec![self.fee_address()],
            max_priority_fee_micro_lamports: 10_000,
            max_compute_units: 400_000,
            max_required_signatures: 4,
            max_splits: 0,
            ata_creation_sponsored: false,
            preflight: Vec::new(),
            postflight: Vec::new(),
        }
    }

    pub(crate) fn transfer(&self, amount: u64, decimals: u8) -> Instruction {
        self.transfer_to(
            self.merchant_ata(),
            amount,
            decimals,
            self.payer_address(),
            self.mint,
            TOKEN_PROGRAM,
        )
    }

    pub(crate) fn transfer_to(
        &self,
        destination: Address,
        amount: u64,
        decimals: u8,
        authority: Address,
        mint: Address,
        program: Address,
    ) -> Instruction {
        Instruction {
            program_id: program,
            accounts: vec![
                AccountMeta::new(self.payer_ata(), false),
                AccountMeta::new_readonly(mint, false),
                AccountMeta::new(destination, false),
                AccountMeta::new_readonly(authority, true),
            ],
            data: encode_transfer_checked(amount, decimals).to_vec(),
        }
    }

    pub(crate) fn memo(&self) -> Instruction {
        Instruction {
            program_id: MEMO_PROGRAM,
            accounts: Vec::new(),
            data: self.memo.to_vec(),
        }
    }
}

pub(crate) fn limit(units: u32) -> Instruction {
    Instruction {
        program_id: COMPUTE_BUDGET_PROGRAM,
        accounts: Vec::new(),
        data: encode_compute_unit_limit(units).to_vec(),
    }
}

pub(crate) fn price(price: u64) -> Instruction {
    Instruction {
        program_id: COMPUTE_BUDGET_PROGRAM,
        accounts: Vec::new(),
        data: encode_compute_unit_price(price).to_vec(),
    }
}

/// An opaque wallet-wrapper instruction carrying the accounts a CPI payment
/// would need in a real compiled transaction.
pub(crate) fn wrapper_instruction(ctx: &Ctx, program: Address) -> Instruction {
    Instruction {
        program_id: program,
        accounts: vec![
            AccountMeta::new_readonly(ctx.payer_address(), true),
            AccountMeta::new(ctx.payer_ata(), false),
            AccountMeta::new_readonly(ctx.mint, false),
            AccountMeta::new(ctx.merchant_ata(), false),
            AccountMeta::new_readonly(TOKEN_PROGRAM, false),
        ],
        data: vec![2],
    }
}

/// The exact six-account `CreateIdempotent` shape.
pub(crate) fn create_idempotent(
    funding: Address,
    owner: Address,
    mint: Address,
    token_program: Address,
) -> Instruction {
    let ata = associated_token_address(&owner, &mint, &token_program).unwrap();
    Instruction {
        program_id: ATA_PROGRAM,
        accounts: vec![
            AccountMeta::new(funding, true),
            AccountMeta::new(ata, false),
            AccountMeta::new_readonly(owner, false),
            AccountMeta::new_readonly(mint, false),
            AccountMeta::new_readonly(SYSTEM_PROGRAM, false),
            AccountMeta::new_readonly(token_program, false),
        ],
        data: vec![CREATE_IDEMPOTENT_DISCRIMINATOR],
    }
}

/// A normalized parsed `TransferChecked` CPI instruction.
pub(crate) fn parsed_transfer(
    program: Address,
    source: Address,
    mint: Address,
    destination: Address,
    authority: Address,
    amount: u64,
) -> InnerInstruction {
    InnerInstruction::Parsed {
        program_id: Some(program),
        accounts: vec![source, mint, destination, authority],
        transfer_checked: Some(ParsedTransferChecked {
            source,
            amount,
            mint,
            destination,
            authority,
        }),
    }
}

/// A one-instruction CPI group containing a parsed `TransferChecked`.
pub(crate) fn parsed_transfer_group(
    index: u8,
    program: Address,
    source: Address,
    mint: Address,
    destination: Address,
    authority: Address,
    amount: u64,
) -> InnerInstructionGroup {
    InnerInstructionGroup {
        index,
        instructions: vec![parsed_transfer(
            program,
            source,
            mint,
            destination,
            authority,
            amount,
        )],
    }
}

/// A successful simulation with the supplied CPI evidence.
pub(crate) const fn successful_simulation(
    inner_instructions: Vec<InnerInstructionGroup>,
) -> Simulation {
    Simulation {
        units_consumed: 1,
        error: None,
        inner_instructions: Some(inner_instructions),
    }
}

pub(crate) fn good_instructions(ctx: &Ctx) -> Vec<Instruction> {
    vec![
        limit(100_000),
        price(1),
        ctx.transfer(ctx.amount, ctx.decimals),
        ctx.memo(),
    ]
}

pub(crate) fn assemble(ctx: &Ctx, instructions: &[Instruction], v0: bool) -> VersionedTransaction {
    assemble_with(ctx, instructions, v0, &[])
}

pub(crate) fn assemble_with(
    ctx: &Ctx,
    instructions: &[Instruction],
    v0: bool,
    extra_signers: &[&Keypair],
) -> VersionedTransaction {
    let message = if v0 {
        VersionedMessage::V0(
            solana_message::v0::Message::try_compile(
                &ctx.fee_address(),
                instructions,
                &[],
                ctx.hash.clone(),
            )
            .unwrap(),
        )
    } else {
        VersionedMessage::Legacy(solana_message::Message::new_with_blockhash(
            instructions,
            Some(&ctx.fee_address()),
            &ctx.hash,
        ))
    };
    let mut signers = vec![&ctx.fee, &ctx.payer];
    signers.extend_from_slice(extra_signers);
    VersionedTransaction::try_new(message, &signers).unwrap()
}

pub(crate) fn encoded(ctx: &Ctx, instructions: &[Instruction], v0: bool) -> String {
    base64::engine::general_purpose::STANDARD
        .encode(wincode::serialize(&assemble(ctx, instructions, v0)).unwrap())
}

/// Packed address lookup-table account data: the 56-byte runtime header
/// followed by 32-byte addresses.
pub(crate) fn lookup_account_data(addresses: &[Address]) -> Vec<u8> {
    let mut data = vec![0_u8; 56];
    for address in addresses {
        data.extend_from_slice(address.as_ref());
    }
    data
}

pub(crate) fn decode_good(ctx: &Ctx, instructions: &[Instruction], v0: bool) -> DecodedTransaction {
    decode(&encoded(ctx, instructions, v0)).unwrap()
}

pub(crate) fn inspect_static(
    tx: &DecodedTransaction,
    terms: &Terms,
) -> Result<r402_svm::inspect::Inspection, r402_svm::inspect::InspectionFailure> {
    inspect(tx, tx.transaction().message.static_account_keys(), terms)
}

pub(crate) fn run(
    ctx: &Ctx,
    instructions: &[Instruction],
    terms: &Terms,
) -> Result<r402_svm::inspect::Inspection, r402_svm::inspect::InspectionFailure> {
    inspect_static(&decode_good(ctx, instructions, true), terms)
}

pub(crate) fn assert_rejection(
    result: Result<r402_svm::inspect::Inspection, r402_svm::inspect::InspectionFailure>,
    code: r402_svm::error::SvmErrorCode,
) {
    let err = result.unwrap_err();
    assert!(err.rejection().is(&code), "got {}", err.rejection().code());
}

#[derive(Debug)]
struct ProviderScripts {
    accounts: BTreeMap<Address, Account>,
    account_faults: BTreeSet<Address>,
    unsigned_simulation: Simulation,
    signed_simulation: Simulation,
    latest: LatestBlockhash,
    heights: BTreeMap<Commitment, u64>,
    statuses: BTreeMap<Signature, Option<SignatureStatus>>,
    default_status: Option<SignatureStatus>,
    confirmed: BTreeMap<Signature, Option<ConfirmedTransactionEvidence>>,
    default_confirmed: Option<ConfirmedTransactionEvidence>,
    hang_status: bool,
    interleave: bool,
}

/// Scripted provider answers for behaviour tests.
pub(crate) struct FakeProvider {
    scripts: Mutex<ProviderScripts>,
    calls: Mutex<Vec<String>>,
}

impl FakeProvider {
    /// A provider with successful defaults.
    pub(crate) const fn new(latest: LatestBlockhash) -> Self {
        Self {
            scripts: Mutex::new(ProviderScripts {
                accounts: BTreeMap::new(),
                account_faults: BTreeSet::new(),
                unsigned_simulation: Simulation {
                    units_consumed: 1,
                    error: None,
                    inner_instructions: None,
                },
                signed_simulation: Simulation {
                    units_consumed: 1,
                    error: None,
                    inner_instructions: None,
                },
                latest,
                heights: BTreeMap::new(),
                statuses: BTreeMap::new(),
                default_status: None,
                confirmed: BTreeMap::new(),
                default_confirmed: None,
                hang_status: false,
                interleave: false,
            }),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn scripts(&self) -> std::sync::MutexGuard<'_, ProviderScripts> {
        self.scripts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Ordered call log.
    pub(crate) fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn record(&self, call: impl Into<String>) {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(call.into());
    }

    /// Adds the accounts needed by a happy primary payment.
    pub(crate) fn add_happy_accounts(&self, ctx: &Ctx) {
        let mut mint_data = vec![0_u8; 82];
        *mint_data.get_mut(44).unwrap() = ctx.decimals;
        *mint_data.get_mut(45).unwrap() = 1;
        let mut scripts = self.scripts();
        scripts.accounts.insert(
            ctx.mint,
            Account {
                owner: TOKEN_PROGRAM,
                lamports: 1,
                data: mint_data,
            },
        );
        scripts.accounts.insert(
            ctx.merchant_ata(),
            Account {
                owner: TOKEN_PROGRAM,
                lamports: 1,
                data: vec![0_u8; 165],
            },
        );
    }

    /// Makes one account read fail with a transport-style fault.
    pub(crate) fn fail_account(&self, address: Address) {
        self.scripts().account_faults.insert(address);
    }

    /// Adds or replaces one account.
    pub(crate) fn set_account(&self, address: Address, account: Account) {
        self.scripts().accounts.insert(address, account);
    }

    /// Removes one account.
    pub(crate) fn remove_account(&self, address: &Address) {
        self.scripts().accounts.remove(address);
    }

    /// Mutates one scripted account.
    pub(crate) fn update_account(&self, address: &Address, update: impl FnOnce(&mut Account)) {
        if let Some(account) = self.scripts().accounts.get_mut(address) {
            update(account);
        }
    }

    /// Sets the unsigned-simulation answer.
    pub(crate) fn set_unsigned_simulation(&self, simulation: Simulation) {
        self.scripts().unsigned_simulation = simulation;
    }

    /// Sets the signed-simulation answer.
    pub(crate) fn set_signed_simulation(&self, simulation: Simulation) {
        self.scripts().signed_simulation = simulation;
    }

    /// Sets a scripted block height.
    pub(crate) fn set_height(&self, commitment: Commitment, height: u64) {
        self.scripts().heights.insert(commitment, height);
    }

    /// Sets a scripted signature status.
    pub(crate) fn set_status(&self, signature: Signature, status: Option<SignatureStatus>) {
        self.scripts().statuses.insert(signature, status);
    }

    /// Makes every status call hang.
    pub(crate) fn set_hang_status(&self, hang: bool) {
        self.scripts().hang_status = hang;
    }

    /// Sets the answer for a signature with no specific script entry.
    pub(crate) fn set_default_status(&self, status: Option<SignatureStatus>) {
        self.scripts().default_status = status;
    }

    /// Sets confirmed-transaction evidence for one signature.
    pub(crate) fn set_confirmed(
        &self,
        signature: Signature,
        evidence: Option<ConfirmedTransactionEvidence>,
    ) {
        self.scripts().confirmed.insert(signature, evidence);
    }

    /// Sets confirmed-transaction evidence for a signature with no specific entry.
    pub(crate) fn set_default_confirmed(&self, evidence: Option<ConfirmedTransactionEvidence>) {
        self.scripts().default_confirmed = evidence;
    }

    /// Adds one scheduling point to every provider answer.
    pub(crate) fn set_interleave(&self, interleave: bool) {
        self.scripts().interleave = interleave;
    }
}

impl Provider for FakeProvider {
    fn minimum_balance(&self, _space: u64) -> r402_core::BoxFuture<'_, Result<u64, Fault>> {
        Box::pin(async { Ok(2_039_280) })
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
        self.record(format!("account:{address}"));
        let (account, fault, interleave) = {
            let scripts = self.scripts();
            (
                scripts.accounts.get(address).cloned(),
                scripts.account_faults.contains(address),
                scripts.interleave,
            )
        };
        if account
            .as_ref()
            .is_some_and(|account| account.owner == LOOKUP_TABLE_PROGRAM)
        {
            self.record(format!("lookup:{address}"));
        }
        Box::pin(async move {
            if interleave {
                r402_testkit::runtime::yield_now().await;
            }
            if fault {
                Err(Fault::bare(FaultKind::Network))
            } else {
                Ok(account)
            }
        })
    }

    fn latest_blockhash(&self) -> r402_core::BoxFuture<'_, Result<LatestBlockhash, Fault>> {
        self.record("latest_blockhash");
        let (latest, interleave) = {
            let scripts = self.scripts();
            (scripts.latest.clone(), scripts.interleave)
        };
        Box::pin(async move {
            if interleave {
                r402_testkit::runtime::yield_now().await;
            }
            Ok(latest)
        })
    }

    fn block_height(&self, commitment: Commitment) -> r402_core::BoxFuture<'_, Result<u64, Fault>> {
        self.record(format!("height:{commitment:?}"));
        let height = self
            .scripts()
            .heights
            .get(&commitment)
            .copied()
            .unwrap_or(0);
        Box::pin(async move { Ok(height) })
    }

    fn simulate<'a>(
        &'a self,
        _transaction: &'a [u8],
        sig_verify: bool,
        inner_instructions: bool,
    ) -> r402_core::BoxFuture<'a, Result<Simulation, Fault>> {
        self.record(format!("simulate:{sig_verify}:{inner_instructions}"));
        let scripts = self.scripts();
        let (simulation, interleave) = if sig_verify {
            (scripts.signed_simulation.clone(), scripts.interleave)
        } else {
            (scripts.unsigned_simulation.clone(), scripts.interleave)
        };
        Box::pin(async move {
            if interleave {
                r402_testkit::runtime::yield_now().await;
            }
            Ok(simulation)
        })
    }

    fn confirmed_transaction<'a>(
        &'a self,
        signature: &'a Signature,
        _commitment: Commitment,
    ) -> r402_core::BoxFuture<'a, Result<Option<ConfirmedTransactionEvidence>, Fault>> {
        self.record(format!("evidence:{signature}"));
        let evidence = {
            let scripts = self.scripts();
            scripts
                .confirmed
                .get(signature)
                .cloned()
                .flatten()
                .or_else(|| scripts.default_confirmed.clone())
        };
        Box::pin(async move { Ok(evidence) })
    }

    fn signature_status<'a>(
        &'a self,
        signature: &'a Signature,
    ) -> r402_core::BoxFuture<'a, Result<Option<SignatureStatus>, Fault>> {
        self.record(format!("status:{signature}"));
        let (status, hang) = {
            let scripts = self.scripts();
            (
                scripts
                    .statuses
                    .get(signature)
                    .copied()
                    .flatten()
                    .or(scripts.default_status),
                scripts.hang_status,
            )
        };
        Box::pin(async move {
            if hang {
                std::future::pending::<()>().await;
            }
            Ok(status)
        })
    }
}

/// Scripted send result; the fault carries no transport detail because no
/// behaviour test depends on its source text.
#[derive(Clone, Copy)]
pub(crate) enum SendAnswer {
    /// The node accepted the transaction.
    Accepted,
    /// The node refused it before acceptance.
    Refused,
    /// The send outcome is unknown.
    Fault,
}

impl SendAnswer {
    const fn result(self) -> Result<Sent, Fault> {
        match self {
            Self::Accepted => Ok(Sent::Accepted),
            Self::Refused => Ok(Sent::Refused),
            Self::Fault => Err(Fault::bare(FaultKind::Network)),
        }
    }
}

/// Fee-payer submitter with real Ed25519 signing and scripted sends.
pub(crate) struct FakeSubmitter {
    keypair: Keypair,
    fee_payers: Vec<Address>,
    /// Scripted send answer.
    pub(crate) send: SendAnswer,
    sign_calls: Mutex<usize>,
    send_calls: Mutex<usize>,
}

impl FakeSubmitter {
    /// A submitter owning `keypair`.
    pub(crate) fn new(keypair: Keypair) -> Self {
        let address = keypair.pubkey();
        Self {
            keypair,
            fee_payers: vec![address],
            send: SendAnswer::Accepted,
            sign_calls: Mutex::new(0),
            send_calls: Mutex::new(0),
        }
    }

    /// Number of signing calls.
    pub(crate) fn sign_calls(&self) -> usize {
        *self
            .sign_calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Number of send calls.
    pub(crate) fn send_calls(&self) -> usize {
        *self
            .send_calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Submitter for FakeSubmitter {
    fn fee_payers(&self) -> &[Address] {
        &self.fee_payers
    }

    fn sign<'a>(
        &'a self,
        fee_payer: &'a Address,
        message: &'a [u8],
    ) -> r402_core::BoxFuture<'a, Result<Signature, Fault>> {
        *self
            .sign_calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
        let result = if self.keypair.pubkey() == *fee_payer {
            Ok(self.keypair.sign_message(message))
        } else {
            Err(Fault::bare(FaultKind::Network))
        };
        Box::pin(async move { result })
    }

    fn send<'a>(&'a self, _transaction: &'a [u8]) -> r402_core::BoxFuture<'a, Result<Sent, Fault>> {
        *self
            .send_calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
        let result = self.send.result();
        Box::pin(async move { result })
    }
}

/// The canonical devnet CAIP-2 identifier used by the behaviour tests.
pub(crate) fn devnet() -> Network {
    SOLANA_DEVNET.parse().unwrap()
}

/// Requirements matching the primary `Ctx` payment.
pub(crate) fn requirements(ctx: &Ctx) -> PaymentRequirements {
    let extra = ExactSvmExtra {
        fee_payer: ctx.fee_address().to_string(),
        memo: Some(String::from_utf8(ctx.memo.to_vec()).unwrap()),
        recent_blockhash: None,
        last_valid_block_height: None,
        splits: Vec::new(),
        ata_creation_required: false,
        transaction_versions: None,
    };
    PaymentRequirements {
        scheme: "exact".parse().unwrap(),
        network: devnet(),
        amount: Amount::from(ctx.amount),
        asset: ctx.mint.to_string(),
        pay_to: ctx.merchant.to_string(),
        max_timeout_seconds: 60,
        extra: Some(extra.to_object()),
    }
}

/// A payment request from an encoded transaction and matching requirements.
pub(crate) fn payment_request(ctx: &Ctx, transaction: String) -> PaymentRequest {
    let accepted = requirements(ctx);
    PaymentRequest {
        x402_version: X402Version,
        payment_payload: PaymentPayload {
            x402_version: X402Version,
            resource: None,
            accepted: accepted.clone(),
            payload: ExactSvmPayload { transaction }.to_object(),
            extensions: None,
        },
        payment_requirements: accepted,
    }
}

/// The canonical happy payment request for `ctx`.
pub(crate) fn good_payment_request(ctx: &Ctx) -> PaymentRequest {
    payment_request(ctx, encoded(ctx, &good_instructions(ctx), true))
}

/// Mutates the exact-SVM extra object in both copies of the requirements.
pub(crate) fn mutate_extra(
    mut request: PaymentRequest,
    mutate: impl FnOnce(&mut ExactSvmExtra),
) -> PaymentRequest {
    let mut extra = ExactSvmExtra::parse(request.payment_requirements.extra.as_ref()).unwrap();
    mutate(&mut extra);
    request.payment_requirements.extra = Some(extra.to_object());
    request.payment_payload.accepted = request.payment_requirements.clone();
    request
}

/// Decodes the transaction carried by a payment request.
pub(crate) fn request_transaction(request: &PaymentRequest) -> DecodedTransaction {
    let payload = ExactSvmPayload::from_object(&request.payment_payload.payload).unwrap();
    decode(&payload.transaction).unwrap()
}

/// Confirmed-transaction evidence for a transaction without lookup tables.
pub(crate) fn no_lookup_evidence(
    decoded: &DecodedTransaction,
    inner_instructions: Option<Vec<InnerInstructionGroup>>,
) -> ConfirmedTransactionEvidence {
    ConfirmedTransactionEvidence {
        slot: 7,
        message_hash: decoded.message_hash(),
        pre_balances: None,
        account_keys: decoded.transaction().message.static_account_keys().to_vec(),
        inner_instructions,
        pre_token_balances: None,
        post_token_balances: None,
    }
}

/// One confirmed-token-balance row.
pub(crate) const fn token_balance(
    account_index: u16,
    mint: Address,
    owner: Option<Address>,
    program: Option<Address>,
    amount: u64,
) -> ConfirmedTokenBalance {
    ConfirmedTokenBalance {
        account_index,
        mint,
        owner,
        program,
        amount,
    }
}

/// The runtime account index of an address in confirmed evidence.
pub(crate) fn evidence_index(evidence: &ConfirmedTransactionEvidence, address: Address) -> u16 {
    u16::try_from(
        evidence
            .account_keys
            .iter()
            .position(|key| *key == address)
            .unwrap(),
    )
    .unwrap()
}

pub(crate) fn closed_url() -> String {
    let socket = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    format!("http://{}", socket.local_addr().unwrap())
}
