//! Static Path 1 inspection of decoded standard-wallet transactions.

use std::collections::BTreeSet;

use r402_core::error::Rejection;
use solana_address::Address;
use solana_signature::Signature;

use crate::error::SvmErrorCode;
use crate::programs::{
    ATA_PROGRAM, COMPUTE_BUDGET_PROGRAM, COMPUTE_LIMIT_DISCRIMINATOR, COMPUTE_PRICE_DISCRIMINATOR,
    CREATE_IDEMPOTENT_DISCRIMINATOR, LIGHTHOUSE_PROGRAM, MEMO_PROGRAM, SYSTEM_PROGRAM,
    TOKEN_2022_PROGRAM, TOKEN_PROGRAM, TRANSFER_CHECKED_DISCRIMINATOR, associated_token_address,
    decode_compute_unit_limit, decode_compute_unit_price, decode_transfer_checked,
};
use crate::transaction::{DecodedTransaction, MessageVersion};
use crate::wire::{Leg, MAX_LEGACY_V0_BYTES};

/// One instruction identity in a preflight or postflight tuple.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstructionIdentity {
    /// Program id.
    pub program: Address,
    /// Instruction-data discriminator prefix.
    pub discriminator: Vec<u8>,
}

/// One ordered tuple of instruction identities.
pub type InstructionTuple = Vec<InstructionIdentity>;

/// Static facilitation terms against which a transaction is inspected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Terms {
    /// Seller's total amount in base units.
    pub amount: u64,
    /// Payment legs, primary first.
    pub legs: Vec<Leg>,
    /// Payment mint.
    pub asset: Address,
    /// Required memo, when present.
    pub memo: Option<Vec<u8>>,
    /// The one fee payer named by requirements.
    pub fee_payer: Address,
    /// Every facilitator fee-payer key; membership is a self-spend marker.
    pub signers: Vec<Address>,
    /// Sponsor priority-fee cap in micro-lamports per compute unit.
    pub max_priority_fee_micro_lamports: u64,
    /// Sponsor compute-unit ceiling.
    pub max_compute_units: u32,
    /// Maximum accepted required-signature count.
    pub max_required_signatures: u8,
    /// Advertised maximum split count.
    pub max_splits: u8,
    /// Whether the sponsor funds recipient ATA creation.
    pub ata_creation_sponsored: bool,
    /// Optional preflight instruction tuple.
    pub preflight: Vec<InstructionTuple>,
    /// Optional postflight instruction tuple.
    pub postflight: Vec<InstructionTuple>,
}

/// The facts learned by successful static inspection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inspection {
    /// Ordered protocol positions after the admitted tuples and guards are removed.
    pub layout: Vec<u8>,
    /// Requested compute budget.
    pub compute_units: u32,
    /// Authority of the primary transfer.
    pub payer: Address,
    /// Token program used by every payment leg.
    pub token_program: Address,
    /// Mint decimals carried by the transfers.
    pub decimals: u8,
    /// ATA of the primary transfer.
    pub recipient_ata: Address,
    /// All destination ATAs in payment-leg order.
    pub destination_atas: Vec<Address>,
    /// The transaction blockhash.
    pub blockhash: solana_hash::Hash,
    /// Message index of the primary transfer.
    pub transfer_index: u8,
    /// ATAs whose sponsor-funded creation instructions were authorized.
    pub created_atas: Vec<Address>,
}

/// A static-inspection rejection with structural path-selection metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectionFailure {
    rejection: Rejection,
    recoverable_layout: bool,
}

impl InspectionFailure {
    /// The payment rejection.
    #[must_use]
    pub const fn rejection(&self) -> &Rejection {
        &self.rejection
    }

    /// Consumes the failure into its payment rejection.
    #[must_use]
    pub fn into_rejection(self) -> Rejection {
        self.rejection
    }

    /// Whether the failure describes layout rather than payment semantics.
    #[must_use]
    pub const fn is_recoverable_layout(&self) -> bool {
        self.recoverable_layout
    }
}

fn terminal(code: SvmErrorCode) -> InspectionFailure {
    InspectionFailure {
        rejection: Rejection::new(&code),
        recoverable_layout: false,
    }
}

fn recoverable(code: SvmErrorCode) -> InspectionFailure {
    InspectionFailure {
        rejection: Rejection::new(&code),
        recoverable_layout: true,
    }
}

/// Scans top-level compute-limit instructions independent of protocol order.
///
/// Path selection applies this pre-pass only after a recoverable static-layout
/// failure, mirroring the reference implementation's rule that a wrapper does
/// not escape an explicit static compute-unit ceiling merely because an unknown
/// instruction is classified first.
pub(crate) fn static_compute_limit_error(
    tx: &DecodedTransaction,
    account_keys: &[Address],
    terms: &Terms,
) -> Option<InspectionFailure> {
    for instruction in tx.transaction().message.instructions() {
        let Some(program) = account_keys.get(usize::from(instruction.program_id_index)) else {
            continue;
        };
        if program != &COMPUTE_BUDGET_PROGRAM
            || instruction.data.first().copied() != Some(COMPUTE_LIMIT_DISCRIMINATOR)
        {
            continue;
        }
        match decode_compute_unit_limit(&instruction.data) {
            None => return Some(recoverable(SvmErrorCode::ComputeLimitInstruction)),
            Some(units) if units > terms.max_compute_units => {
                return Some(terminal(SvmErrorCode::ComputeLimitInstructionTooHigh));
            }
            Some(_) => {}
        }
    }
    None
}

struct Ix<'a> {
    original: usize,
    program: &'a Address,
    accounts: Vec<&'a Address>,
    data: &'a [u8],
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Start,
    Price,
    Creates,
    Transfers,
    Memos,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Role {
    Limit,
    Price,
    Create,
    Transfer,
    Memo,
}

fn is_token_program(program: &Address) -> bool {
    *program == TOKEN_PROGRAM || *program == TOKEN_2022_PROGRAM
}

fn role(ix: &Ix<'_>) -> Result<Option<Role>, InspectionFailure> {
    if ix.program == &COMPUTE_BUDGET_PROGRAM {
        return match ix.data.first().copied() {
            Some(COMPUTE_LIMIT_DISCRIMINATOR) => Ok(Some(Role::Limit)),
            Some(COMPUTE_PRICE_DISCRIMINATOR) => Ok(Some(Role::Price)),
            _ => Err(recoverable(SvmErrorCode::UnknownInstruction)),
        };
    }
    if is_token_program(ix.program) {
        return if ix.data.first().copied() == Some(TRANSFER_CHECKED_DISCRIMINATOR) {
            Ok(Some(Role::Transfer))
        } else {
            Err(recoverable(SvmErrorCode::UnknownInstruction))
        };
    }
    if ix.program == &ATA_PROGRAM {
        return Ok(Some(Role::Create));
    }
    if ix.program == &MEMO_PROGRAM {
        return Ok(Some(Role::Memo));
    }
    if ix.program == &LIGHTHOUSE_PROGRAM {
        return Ok(None);
    }
    Err(recoverable(SvmErrorCode::UnknownInstruction))
}

fn tuple_match(ix: &Ix<'_>, expected: &InstructionIdentity) -> bool {
    !expected.discriminator.is_empty()
        && ix.program == &expected.program
        && ix.data.starts_with(&expected.discriminator)
}

fn matching_tuple<'a>(
    middle: &[&'a Ix<'a>],
    tuples: &[InstructionTuple],
    prefix: bool,
) -> Option<(usize, Vec<&'a Ix<'a>>)> {
    for (tuple_index, tuple) in tuples.iter().enumerate() {
        if tuple.is_empty()
            || tuple
                .iter()
                .any(|identity| identity.discriminator.is_empty())
            || middle.len() < tuple.len()
        {
            continue;
        }
        let window: Vec<&Ix<'a>> = if prefix {
            middle.iter().take(tuple.len()).copied().collect()
        } else {
            middle
                .iter()
                .skip(middle.len().saturating_sub(tuple.len()))
                .copied()
                .collect()
        };
        if window
            .iter()
            .zip(tuple)
            .all(|(ix, want)| tuple_match(ix, want))
        {
            return Some((tuple_index, window));
        }
    }
    None
}

fn strip_tuple<'a>(
    mut middle: Vec<&'a Ix<'a>>,
    tuples: &[InstructionTuple],
    prefix: bool,
    all: &[Ix<'a>],
    fee_payer: &Address,
) -> Result<Vec<&'a Ix<'a>>, InspectionFailure> {
    let Some((_tuple_index, window)) = matching_tuple(&middle, tuples, prefix) else {
        return Ok(middle);
    };
    let tuple_len = window.len();
    if let (Some(first), Some(last)) = (window.first(), window.last()) {
        for ix in all
            .iter()
            .filter(|ix| ix.original >= first.original && ix.original <= last.original)
        {
            if ix.program == &LIGHTHOUSE_PROGRAM {
                continue;
            }
            if ix.data.first().copied() == Some(TRANSFER_CHECKED_DISCRIMINATOR)
                && is_token_program(ix.program)
            {
                return Err(terminal(
                    SvmErrorCode::PreflightPostflightTransferNotAllowed,
                ));
            }
            if ix.program == fee_payer || ix.accounts.iter().any(|account| **account == *fee_payer)
            {
                return Err(terminal(
                    SvmErrorCode::PreflightPostflightFeePayerNotIsolated,
                ));
            }
        }
    }
    if prefix {
        middle.drain(..tuple_len);
    } else {
        let keep = middle.len().saturating_sub(tuple_len);
        middle.truncate(keep);
    }
    Ok(middle)
}

fn tuple_positions(
    middle: &[&Ix<'_>],
    tuples: &[InstructionTuple],
    prefix: bool,
) -> BTreeSet<usize> {
    let mut out = BTreeSet::new();
    if let Some((_tuple_index, window)) = matching_tuple(middle, tuples, prefix) {
        out.extend(window.iter().map(|ix| ix.original));
    }
    out
}

/// Statically inspects one canonical decoded transaction.
///
/// This is the complete Path 1 policy that does not need chain data. It
/// validates ordering, instruction layouts, fee-payer isolation, signatures,
/// transfer legs, memo enforcement, split ATA creation and sponsor limits.
///
/// # Errors
/// Returns the first policy violation in specification order, classified as
/// recoverable layout or semantic failure for verification path selection.
pub fn inspect(
    tx: &DecodedTransaction,
    account_keys: &[Address],
    terms: &Terms,
) -> Result<Inspection, InspectionFailure> {
    local_checks(tx, terms)?;
    inspect_resolved(tx, account_keys, terms)
}

pub(crate) fn local_checks(
    tx: &DecodedTransaction,
    terms: &Terms,
) -> Result<(), InspectionFailure> {
    if tx.transaction().uses_durable_nonce() {
        return Err(terminal(SvmErrorCode::UnknownInstruction));
    }
    match tx.version() {
        MessageVersion::Legacy | MessageVersion::V0 => {}
        MessageVersion::V1 => return Err(terminal(SvmErrorCode::UnsupportedTransactionVersion)),
    }
    if tx.wire().len() > MAX_LEGACY_V0_BYTES {
        return Err(terminal(SvmErrorCode::TransactionSizeExceeded));
    }
    if terms.legs.len().saturating_sub(1) > usize::from(terms.max_splits) {
        return Err(terminal(SvmErrorCode::SplitCountExceeded));
    }

    let static_keys = tx.transaction().message.static_account_keys();
    if static_keys.first() != Some(&terms.fee_payer) {
        return Err(terminal(SvmErrorCode::FeePayerMismatch));
    }
    let header = tx.transaction().message.header();
    if header.num_required_signatures > terms.max_required_signatures {
        return Err(terminal(SvmErrorCode::ExcessiveSigners));
    }

    let signatures = &tx.transaction().signatures;
    if signatures.len() != usize::from(header.num_required_signatures) {
        return Err(terminal(SvmErrorCode::SignatureInvalid));
    }
    for (index, signature) in signatures.iter().enumerate().skip(1) {
        let Some(key) = static_keys.get(index) else {
            return Err(terminal(SvmErrorCode::SignatureInvalid));
        };
        if signature == &Signature::default() || !signature.verify(key.as_ref(), tx.message_bytes())
        {
            return Err(terminal(SvmErrorCode::SignatureInvalid));
        }
    }

    Ok(())
}

fn resolve_instructions<'a>(
    tx: &'a DecodedTransaction,
    account_keys: &'a [Address],
) -> Result<Vec<Ix<'a>>, InspectionFailure> {
    let static_keys = tx.transaction().message.static_account_keys();
    let lookup_key_count = tx
        .transaction()
        .message
        .address_table_lookups()
        .map_or(0, |lookups| {
            lookups
                .iter()
                .map(|lookup| lookup.writable_indexes.len() + lookup.readonly_indexes.len())
                .sum()
        });
    if account_keys.len() != static_keys.len() + lookup_key_count
        || !account_keys.iter().zip(static_keys).all(|(a, b)| a == b)
    {
        return Err(terminal(SvmErrorCode::TransactionCouldNotBeDecoded));
    }
    let compiled = tx.transaction().message.instructions();
    let mut resolved = Vec::with_capacity(compiled.len());
    for (original, compiled_ix) in compiled.iter().enumerate() {
        let program = account_keys
            .get(usize::from(compiled_ix.program_id_index))
            .ok_or_else(|| terminal(SvmErrorCode::TransactionCouldNotBeDecoded))?;
        let mut accounts = Vec::with_capacity(compiled_ix.accounts.len());
        for account_index in &compiled_ix.accounts {
            accounts.push(
                account_keys
                    .get(usize::from(*account_index))
                    .ok_or_else(|| terminal(SvmErrorCode::TransactionCouldNotBeDecoded))?,
            );
        }
        resolved.push(Ix {
            original,
            program,
            accounts,
            data: &compiled_ix.data,
        });
    }

    Ok(resolved)
}

fn protocol_roles<'a>(
    middle: Vec<&'a Ix<'a>>,
) -> Result<Vec<(&'a Ix<'a>, Role)>, InspectionFailure> {
    let mut phase = Phase::Start;
    let mut roles = Vec::with_capacity(middle.len());
    for ix in middle {
        let next = role(ix)?.ok_or_else(|| recoverable(SvmErrorCode::UnknownInstruction))?;
        let valid = match (phase, next) {
            (Phase::Start, Role::Limit) => {
                phase = Phase::Price;
                true
            }
            (Phase::Price, Role::Price) => {
                phase = Phase::Creates;
                true
            }
            (Phase::Creates, Role::Create)
            | (Phase::Transfers, Role::Transfer)
            | (Phase::Memos, Role::Memo) => true,
            (Phase::Creates, Role::Transfer) => {
                phase = Phase::Transfers;
                true
            }
            (Phase::Transfers, Role::Memo) => {
                phase = Phase::Memos;
                true
            }
            _ => false,
        };
        if !valid {
            return Err(recoverable(SvmErrorCode::InstructionsOrder));
        }
        roles.push((ix, next));
    }

    Ok(roles)
}

/// Replay the tuple-aware projection of the bound message without consulting a new policy.
pub(crate) fn replay_static(
    tx: &DecodedTransaction,
    keys: &[Address],
    layout: &[u8],
) -> Result<(), InspectionFailure> {
    let resolved = resolve_instructions(tx, keys)?;
    let middle = layout
        .iter()
        .map(|i| {
            resolved
                .get(usize::from(*i))
                .ok_or_else(|| terminal(SvmErrorCode::TransactionCouldNotBeDecoded))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let roles = protocol_roles(middle)?;
    if !roles.iter().any(|(_, role)| matches!(role, Role::Transfer)) {
        return Err(terminal(SvmErrorCode::NoTransferInstruction));
    }
    Ok(())
}

#[allow(
    clippy::too_many_lines,
    reason = "the static policy is one ordered fail-fast pipeline"
)]
pub(crate) fn inspect_resolved(
    tx: &DecodedTransaction,
    account_keys: &[Address],
    terms: &Terms,
) -> Result<Inspection, InspectionFailure> {
    let resolved = resolve_instructions(tx, account_keys)?;
    for ix in &resolved {
        if ix.program != &LIGHTHOUSE_PROGRAM {
            continue;
        }
        match ix.data.first().copied() {
            Some(2..=17) => {}
            _ => return Err(terminal(SvmErrorCode::InvalidLighthouseInstruction)),
        }
        if ix
            .accounts
            .iter()
            .any(|account| **account == terms.fee_payer)
        {
            return Err(terminal(SvmErrorCode::FeePayerTransferringFunds));
        }
    }

    let no_guards: Vec<&Ix<'_>> = resolved
        .iter()
        .filter(|ix| ix.program != &LIGHTHOUSE_PROGRAM)
        .collect();
    let mut tuple_indexes = tuple_positions(&no_guards, &terms.preflight, true);
    tuple_indexes.extend(tuple_positions(&no_guards, &terms.postflight, false));
    for ix in &resolved {
        let protocol_program = ix.program == &COMPUTE_BUDGET_PROGRAM
            || ix.program == &MEMO_PROGRAM
            || ix.program == &LIGHTHOUSE_PROGRAM
            || is_token_program(ix.program);
        if ix.program == &ATA_PROGRAM || tuple_indexes.contains(&ix.original) || !protocol_program {
            continue;
        }
        if ix.program == &terms.fee_payer
            || ix
                .accounts
                .iter()
                .any(|account| **account == terms.fee_payer)
        {
            return Err(terminal(SvmErrorCode::FeePayerTransferringFunds));
        }
    }

    let no_guards = strip_tuple(
        no_guards,
        &terms.preflight,
        true,
        &resolved,
        &terms.fee_payer,
    )?;
    let middle = strip_tuple(
        no_guards,
        &terms.postflight,
        false,
        &resolved,
        &terms.fee_payer,
    )?;

    let roles = protocol_roles(middle)?;
    let layout = roles
        .iter()
        .map(|(ix, _)| {
            u8::try_from(ix.original)
                .map_err(|_| terminal(SvmErrorCode::TransactionCouldNotBeDecoded))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut compute_units = None;
    let mut unit_price = None;
    let mut creates = Vec::new();
    let mut transfers = Vec::new();
    let mut memos = Vec::new();
    for (ix, role_value) in roles {
        match role_value {
            Role::Limit => {
                let value = decode_compute_unit_limit(ix.data)
                    .ok_or_else(|| recoverable(SvmErrorCode::ComputeLimitInstruction))?;
                if value > terms.max_compute_units {
                    return Err(terminal(SvmErrorCode::ComputeLimitInstructionTooHigh));
                }
                compute_units = Some(value);
            }
            Role::Price => {
                let value = decode_compute_unit_price(ix.data)
                    .ok_or_else(|| recoverable(SvmErrorCode::ComputePriceInstruction))?;
                unit_price = Some(value);
            }
            Role::Create => creates.push(ix),
            Role::Transfer => transfers.push(ix),
            Role::Memo => memos.push(ix),
        }
    }
    if transfers.is_empty() {
        return Err(recoverable(SvmErrorCode::NoTransferInstruction));
    }
    let compute_units =
        compute_units.ok_or_else(|| recoverable(SvmErrorCode::ComputeLimitInstruction))?;
    let price = unit_price.ok_or_else(|| recoverable(SvmErrorCode::ComputePriceInstruction))?;
    if price > terms.max_priority_fee_micro_lamports {
        return Err(terminal(SvmErrorCode::ComputePriceInstructionTooHigh));
    }
    if transfers.len() < terms.legs.len() {
        return Err(recoverable(SvmErrorCode::SplitLegUnmatched));
    }
    if transfers.len() > terms.legs.len() {
        if terms.legs.len() == 1 {
            return Err(recoverable(SvmErrorCode::InstructionsOrder));
        }
        return Err(terminal(SvmErrorCode::SplitUnexpectedTransfer));
    }

    let first_transfer = transfers
        .first()
        .ok_or_else(|| recoverable(SvmErrorCode::NoTransferInstruction))?;
    let token_program = *first_transfer.program;
    let mut authority = None;
    let mut payer = None;
    let mut decimals = None;
    let mut destination_atas = Vec::with_capacity(terms.legs.len());
    for (ix, leg) in transfers.iter().zip(&terms.legs) {
        if ix.data.len() != 10 || ix.accounts.len() != 4 {
            return Err(recoverable(SvmErrorCode::NoTransferInstruction));
        }
        let data = decode_transfer_checked(ix.data)
            .ok_or_else(|| recoverable(SvmErrorCode::NoTransferInstruction))?;
        let mint = ix
            .accounts
            .get(1)
            .ok_or_else(|| recoverable(SvmErrorCode::NoTransferInstruction))?;
        let destination = ix
            .accounts
            .get(2)
            .ok_or_else(|| recoverable(SvmErrorCode::NoTransferInstruction))?;
        let ix_authority = ix
            .accounts
            .get(3)
            .ok_or_else(|| recoverable(SvmErrorCode::NoTransferInstruction))?;
        if terms.signers.iter().any(|signer| *signer == **ix_authority) {
            return Err(terminal(SvmErrorCode::FeePayerTransferringFunds));
        }
        if let Some(previous) = &authority {
            if previous != ix_authority {
                return Err(terminal(SvmErrorCode::SplitAuthorityMismatch));
            }
        } else {
            authority = Some(*ix_authority);
        }
        if ix.program != &token_program {
            return Err(terminal(SvmErrorCode::SplitLegUnmatched));
        }
        if **mint != terms.asset {
            return Err(terminal(SvmErrorCode::MintMismatch));
        }
        let expected_ata = associated_token_address(&leg.owner, &terms.asset, ix.program)
            .ok_or_else(|| terminal(SvmErrorCode::RecipientMismatch))?;
        if **destination != expected_ata {
            return Err(terminal(SvmErrorCode::RecipientMismatch));
        }
        let bad_amount = if leg.primary {
            data.amount < leg.amount
        } else {
            data.amount != leg.amount
        };
        if bad_amount {
            return Err(terminal(SvmErrorCode::AmountMismatch));
        }
        if let Some(previous) = decimals {
            if previous != data.decimals {
                return Err(terminal(SvmErrorCode::NoTransferInstruction));
            }
        } else {
            decimals = Some(data.decimals);
        }
        if leg.primary {
            payer = Some(**ix_authority);
        }
        destination_atas.push(expected_ata);
    }

    let mut created = BTreeSet::new();
    let mut created_atas = Vec::new();
    for ix in creates {
        if ix.data != [CREATE_IDEMPOTENT_DISCRIMINATOR] || ix.accounts.len() != 6 {
            return Err(terminal(SvmErrorCode::SplitAtaCreationNotAuthorized));
        }
        let funding = ix
            .accounts
            .first()
            .ok_or_else(|| terminal(SvmErrorCode::SplitAtaCreationNotAuthorized))?;
        let created_ata = ix
            .accounts
            .get(1)
            .ok_or_else(|| terminal(SvmErrorCode::SplitAtaCreationNotAuthorized))?;
        let owner = ix
            .accounts
            .get(2)
            .ok_or_else(|| terminal(SvmErrorCode::SplitAtaCreationNotAuthorized))?;
        let mint = ix
            .accounts
            .get(3)
            .ok_or_else(|| terminal(SvmErrorCode::SplitAtaCreationNotAuthorized))?;
        let system = ix
            .accounts
            .get(4)
            .ok_or_else(|| terminal(SvmErrorCode::SplitAtaCreationNotAuthorized))?;
        let token_program_account = ix
            .accounts
            .get(5)
            .ok_or_else(|| terminal(SvmErrorCode::SplitAtaCreationNotAuthorized))?;
        let Some(leg) = terms.legs.iter().find(|leg| leg.owner == **owner) else {
            return Err(terminal(SvmErrorCode::SplitAtaCreationNotAuthorized));
        };
        let expected = associated_token_address(&leg.owner, &terms.asset, &token_program)
            .ok_or_else(|| terminal(SvmErrorCode::SplitAtaCreationNotAuthorized))?;
        let positions_isolated = ![created_ata, mint, system, token_program_account]
            .iter()
            .any(|account| ***account == terms.fee_payer);
        if !terms.ata_creation_sponsored
            || !leg.ata_creation_required
            || **funding != terms.fee_payer
            || **mint != terms.asset
            || **system != SYSTEM_PROGRAM
            || **token_program_account != token_program
            || **created_ata != expected
            || !created.insert(**owner)
            || !positions_isolated
        {
            return Err(terminal(SvmErrorCode::SplitAtaCreationNotAuthorized));
        }
        created_atas.push(expected);
    }

    if let Some(want) = &terms.memo {
        if memos.len() != 1 {
            return Err(terminal(SvmErrorCode::MemoCount));
        }
        let memo = memos
            .first()
            .ok_or_else(|| terminal(SvmErrorCode::MemoCount))?;
        if memo.data != want.as_slice() {
            return Err(terminal(SvmErrorCode::MemoMismatch));
        }
    }

    let transfer_index = transfers
        .first()
        .and_then(|ix| u8::try_from(ix.original).ok())
        .ok_or_else(|| recoverable(SvmErrorCode::NoTransferInstruction))?;
    Ok(Inspection {
        layout,
        compute_units,
        payer: payer.ok_or_else(|| recoverable(SvmErrorCode::NoTransferInstruction))?,
        token_program,
        decimals: decimals.ok_or_else(|| recoverable(SvmErrorCode::NoTransferInstruction))?,
        recipient_ata: destination_atas
            .first()
            .copied()
            .ok_or_else(|| recoverable(SvmErrorCode::NoTransferInstruction))?,
        destination_atas,
        created_atas,
        blockhash: tx.transaction().message.recent_blockhash().clone(),
        transfer_index,
    })
}
