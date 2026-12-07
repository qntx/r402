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

fn reject(code: SvmErrorCode) -> Rejection {
    Rejection::new(&code)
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

fn role(ix: &Ix<'_>) -> Result<Option<Role>, Rejection> {
    if ix.program == &COMPUTE_BUDGET_PROGRAM {
        return match ix.data.first().copied() {
            Some(COMPUTE_LIMIT_DISCRIMINATOR) => Ok(Some(Role::Limit)),
            Some(COMPUTE_PRICE_DISCRIMINATOR) => Ok(Some(Role::Price)),
            _ => Err(reject(SvmErrorCode::UnknownInstruction)),
        };
    }
    if is_token_program(ix.program) {
        return if ix.data.first().copied() == Some(TRANSFER_CHECKED_DISCRIMINATOR) {
            Ok(Some(Role::Transfer))
        } else {
            Err(reject(SvmErrorCode::UnknownInstruction))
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
    Err(reject(SvmErrorCode::UnknownInstruction))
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
) -> Result<Vec<&'a Ix<'a>>, Rejection> {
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
                return Err(reject(SvmErrorCode::PreflightPostflightTransferNotAllowed));
            }
            if ix.program == fee_payer || ix.accounts.iter().any(|account| **account == *fee_payer)
            {
                return Err(reject(SvmErrorCode::PreflightPostflightFeePayerNotIsolated));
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
/// Returns the first policy violation in specification order.
#[allow(
    clippy::too_many_lines,
    reason = "the static policy is one ordered fail-fast pipeline"
)]
pub fn inspect(tx: &DecodedTransaction, terms: &Terms) -> Result<Inspection, Rejection> {
    match tx.version() {
        MessageVersion::Legacy | MessageVersion::V0 => {}
        MessageVersion::V1 => return Err(reject(SvmErrorCode::UnsupportedTransactionVersion)),
    }
    if tx.wire().len() > MAX_LEGACY_V0_BYTES {
        return Err(reject(SvmErrorCode::TransactionSizeExceeded));
    }
    if let Some(lookups) = tx.transaction().message.address_table_lookups()
        && !lookups.is_empty()
    {
        return Err(reject(SvmErrorCode::SmartWalletAltResolutionNotAvailable));
    }
    if terms.legs.len().saturating_sub(1) > usize::from(terms.max_splits) {
        return Err(reject(SvmErrorCode::SplitCountExceeded));
    }

    let keys = tx.transaction().message.static_account_keys();
    if keys.first() != Some(&terms.fee_payer) {
        return Err(reject(SvmErrorCode::FeePayerMismatch));
    }
    let header = tx.transaction().message.header();
    if header.num_required_signatures > terms.max_required_signatures {
        return Err(reject(SvmErrorCode::ExcessiveSigners));
    }

    let signatures = &tx.transaction().signatures;
    if signatures.len() != usize::from(header.num_required_signatures) {
        return Err(reject(SvmErrorCode::SignatureInvalid));
    }
    for (index, signature) in signatures.iter().enumerate().skip(1) {
        let Some(key) = keys.get(index) else {
            return Err(reject(SvmErrorCode::SignatureInvalid));
        };
        if signature == &Signature::default() || !signature.verify(key.as_ref(), tx.message_bytes())
        {
            return Err(reject(SvmErrorCode::SignatureInvalid));
        }
    }

    let compiled = tx.transaction().message.instructions();
    let mut resolved = Vec::with_capacity(compiled.len());
    for (original, compiled_ix) in compiled.iter().enumerate() {
        let program = keys
            .get(usize::from(compiled_ix.program_id_index))
            .ok_or_else(|| reject(SvmErrorCode::TransactionCouldNotBeDecoded))?;
        let mut accounts = Vec::with_capacity(compiled_ix.accounts.len());
        for account_index in &compiled_ix.accounts {
            accounts.push(
                keys.get(usize::from(*account_index))
                    .ok_or_else(|| reject(SvmErrorCode::TransactionCouldNotBeDecoded))?,
            );
        }
        resolved.push(Ix {
            original,
            program,
            accounts,
            data: &compiled_ix.data,
        });
    }

    for ix in &resolved {
        if ix.program != &LIGHTHOUSE_PROGRAM {
            continue;
        }
        match ix.data.first().copied() {
            Some(2..=17) => {}
            _ => return Err(reject(SvmErrorCode::InvalidLighthouseInstruction)),
        }
        if ix
            .accounts
            .iter()
            .any(|account| **account == terms.fee_payer)
        {
            return Err(reject(SvmErrorCode::FeePayerTransferringFunds));
        }
    }

    let no_guards: Vec<&Ix<'_>> = resolved
        .iter()
        .filter(|ix| ix.program != &LIGHTHOUSE_PROGRAM)
        .collect();
    let mut tuple_indexes = tuple_positions(&no_guards, &terms.preflight, true);
    tuple_indexes.extend(tuple_positions(&no_guards, &terms.postflight, false));
    for ix in &resolved {
        if ix.program == &ATA_PROGRAM || tuple_indexes.contains(&ix.original) {
            continue;
        }
        if ix.program == &terms.fee_payer
            || ix
                .accounts
                .iter()
                .any(|account| **account == terms.fee_payer)
        {
            return Err(reject(SvmErrorCode::FeePayerTransferringFunds));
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

    let mut phase = Phase::Start;
    let mut roles = Vec::with_capacity(middle.len());
    for ix in middle {
        let next = role(ix)?.ok_or_else(|| reject(SvmErrorCode::UnknownInstruction))?;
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
            return Err(reject(SvmErrorCode::InstructionsOrder));
        }
        roles.push((ix, next));
    }

    let mut compute_units = None;
    let mut unit_price = None;
    let mut creates = Vec::new();
    let mut transfers = Vec::new();
    let mut memos = Vec::new();
    for (ix, role_value) in roles {
        match role_value {
            Role::Limit => {
                let value = decode_compute_unit_limit(ix.data)
                    .ok_or_else(|| reject(SvmErrorCode::ComputeLimitInstruction))?;
                if value > terms.max_compute_units {
                    return Err(reject(SvmErrorCode::ComputeLimitInstructionTooHigh));
                }
                compute_units = Some(value);
            }
            Role::Price => {
                let value = decode_compute_unit_price(ix.data)
                    .ok_or_else(|| reject(SvmErrorCode::ComputePriceInstruction))?;
                unit_price = Some(value);
            }
            Role::Create => creates.push(ix),
            Role::Transfer => transfers.push(ix),
            Role::Memo => memos.push(ix),
        }
    }
    if transfers.is_empty() {
        return Err(reject(SvmErrorCode::NoTransferInstruction));
    }
    if compute_units.is_none() {
        return Err(reject(SvmErrorCode::ComputeLimitInstruction));
    }
    let price = unit_price.ok_or_else(|| reject(SvmErrorCode::ComputePriceInstruction))?;
    if price > terms.max_priority_fee_micro_lamports {
        return Err(reject(SvmErrorCode::ComputePriceInstructionTooHigh));
    }
    if transfers.len() < terms.legs.len() {
        return Err(reject(SvmErrorCode::SplitLegUnmatched));
    }
    if transfers.len() > terms.legs.len() {
        let code = if terms.legs.len() == 1 {
            SvmErrorCode::InstructionsOrder
        } else {
            SvmErrorCode::SplitUnexpectedTransfer
        };
        return Err(reject(code));
    }

    let first_transfer = transfers
        .first()
        .ok_or_else(|| reject(SvmErrorCode::NoTransferInstruction))?;
    let token_program = *first_transfer.program;
    let mut authority = None;
    let mut payer = None;
    let mut decimals = None;
    let mut destination_atas = Vec::with_capacity(terms.legs.len());
    for (ix, leg) in transfers.iter().zip(&terms.legs) {
        if ix.data.len() != 10 || ix.accounts.len() != 4 {
            return Err(reject(SvmErrorCode::NoTransferInstruction));
        }
        let data = decode_transfer_checked(ix.data)
            .ok_or_else(|| reject(SvmErrorCode::NoTransferInstruction))?;
        let mint = ix
            .accounts
            .get(1)
            .ok_or_else(|| reject(SvmErrorCode::NoTransferInstruction))?;
        let destination = ix
            .accounts
            .get(2)
            .ok_or_else(|| reject(SvmErrorCode::NoTransferInstruction))?;
        let ix_authority = ix
            .accounts
            .get(3)
            .ok_or_else(|| reject(SvmErrorCode::NoTransferInstruction))?;
        if terms.signers.iter().any(|signer| *signer == **ix_authority) {
            return Err(reject(SvmErrorCode::FeePayerTransferringFunds));
        }
        if let Some(previous) = &authority {
            if previous != ix_authority {
                return Err(reject(SvmErrorCode::SplitAuthorityMismatch));
            }
        } else {
            authority = Some(*ix_authority);
        }
        if ix.program != &token_program {
            return Err(reject(SvmErrorCode::SplitLegUnmatched));
        }
        if **mint != terms.asset {
            return Err(reject(SvmErrorCode::MintMismatch));
        }
        let expected_ata = associated_token_address(&leg.owner, &terms.asset, ix.program)
            .ok_or_else(|| reject(SvmErrorCode::RecipientMismatch))?;
        if **destination != expected_ata {
            return Err(reject(SvmErrorCode::RecipientMismatch));
        }
        let bad_amount = if leg.primary {
            data.amount < leg.amount
        } else {
            data.amount != leg.amount
        };
        if bad_amount {
            return Err(reject(SvmErrorCode::AmountMismatch));
        }
        if let Some(previous) = decimals {
            if previous != data.decimals {
                return Err(reject(SvmErrorCode::NoTransferInstruction));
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
            return Err(reject(SvmErrorCode::SplitAtaCreationNotAuthorized));
        }
        let funding = ix
            .accounts
            .first()
            .ok_or_else(|| reject(SvmErrorCode::SplitAtaCreationNotAuthorized))?;
        let created_ata = ix
            .accounts
            .get(1)
            .ok_or_else(|| reject(SvmErrorCode::SplitAtaCreationNotAuthorized))?;
        let owner = ix
            .accounts
            .get(2)
            .ok_or_else(|| reject(SvmErrorCode::SplitAtaCreationNotAuthorized))?;
        let mint = ix
            .accounts
            .get(3)
            .ok_or_else(|| reject(SvmErrorCode::SplitAtaCreationNotAuthorized))?;
        let system = ix
            .accounts
            .get(4)
            .ok_or_else(|| reject(SvmErrorCode::SplitAtaCreationNotAuthorized))?;
        let token_program_account = ix
            .accounts
            .get(5)
            .ok_or_else(|| reject(SvmErrorCode::SplitAtaCreationNotAuthorized))?;
        let Some(leg) = terms.legs.iter().find(|leg| leg.owner == **owner) else {
            return Err(reject(SvmErrorCode::SplitAtaCreationNotAuthorized));
        };
        let expected = associated_token_address(&leg.owner, &terms.asset, &token_program)
            .ok_or_else(|| reject(SvmErrorCode::SplitAtaCreationNotAuthorized))?;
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
            return Err(reject(SvmErrorCode::SplitAtaCreationNotAuthorized));
        }
        created_atas.push(expected);
    }

    if let Some(want) = &terms.memo {
        if memos.len() != 1 {
            return Err(reject(SvmErrorCode::MemoCount));
        }
        let memo = memos
            .first()
            .ok_or_else(|| reject(SvmErrorCode::MemoCount))?;
        if memo.data != want.as_slice() {
            return Err(reject(SvmErrorCode::MemoMismatch));
        }
    }

    let transfer_index = transfers
        .first()
        .and_then(|ix| u8::try_from(ix.original).ok())
        .ok_or_else(|| reject(SvmErrorCode::NoTransferInstruction))?;
    Ok(Inspection {
        payer: payer.ok_or_else(|| reject(SvmErrorCode::NoTransferInstruction))?,
        token_program,
        decimals: decimals.ok_or_else(|| reject(SvmErrorCode::NoTransferInstruction))?,
        recipient_ata: destination_atas
            .first()
            .copied()
            .ok_or_else(|| reject(SvmErrorCode::NoTransferInstruction))?,
        destination_atas,
        created_atas,
        blockhash: tx.transaction().message.recent_blockhash().clone(),
        transfer_index,
    })
}
