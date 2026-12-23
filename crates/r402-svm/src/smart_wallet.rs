//! Simulation-based smart-wallet verification.
//!
//! Path 2 does not parse wallet-specific instruction formats. It validates the
//! sponsor-safety envelope locally, simulates the exact transaction with CPI
//! evidence enabled, and matches the payment legs against every observable
//! top-level or inner `TransferChecked`.

use std::collections::BTreeSet;

use r402_core::error::{Fault, Rejection};
use solana_address::Address;

use crate::error::SvmErrorCode;
use crate::inspect::Terms;
use crate::programs::{
    ATA_PROGRAM, COMPUTE_BUDGET_PROGRAM, CREATE_IDEMPOTENT_DISCRIMINATOR, MEMO_PROGRAM,
    SYSTEM_PROGRAM, TOKEN_2022_PROGRAM, TOKEN_PROGRAM, TRANSFER_CHECKED_DISCRIMINATOR,
    associated_token_address, decode_compute_unit_limit, decode_compute_unit_price,
};
use crate::provider::{
    ConfirmedTokenBalance, ConfirmedTransactionEvidence, InnerInstruction, InnerInstructionGroup,
    Provider,
};
use crate::transaction::DecodedTransaction;
use crate::verify::{SmartWalletPolicy, chain_error_name};
use crate::wire::Leg;

type ProgramAta = (Address, Address);
type LegDestinations = Vec<(Leg, Vec<ProgramAta>)>;

/// A `TransferChecked` observed at the top level or in the CPI trace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ObservedTransfer {
    /// Token program that executed the transfer.
    pub program: Address,
    /// Raw base-unit amount.
    pub amount: u64,
    /// Token mint.
    pub mint: Address,
    /// Destination token account.
    pub destination: Address,
    /// Transfer authority (the multisig authority for a multisig transfer).
    pub authority: Address,
}

/// The facts learned by successful simulation-based verification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SmartWalletInspection {
    /// Matched transfers in payment-leg order.
    pub matched: Vec<ObservedTransfer>,
    /// Recipient ATAs whose validated creation is sponsor-funded.
    pub created_atas: Vec<Address>,
    /// The transaction blockhash.
    pub blockhash: solana_hash::Hash,
}

fn rejection(code: SvmErrorCode) -> Rejection {
    Rejection::new(&code)
}

fn verification_unavailable() -> Rejection {
    rejection(SvmErrorCode::SmartWalletVerificationUnavailable)
}

fn is_token_program(program: Address) -> bool {
    program == TOKEN_PROGRAM || program == TOKEN_2022_PROGRAM
}

struct TopLevelInstruction<'a> {
    index: usize,
    program: Address,
    accounts: Vec<Address>,
    data: &'a [u8],
}

fn top_level_instructions<'a>(
    tx: &'a DecodedTransaction,
    account_keys: &[Address],
) -> Result<Vec<TopLevelInstruction<'a>>, Rejection> {
    let mut out = Vec::with_capacity(tx.transaction().message.instructions().len());
    for (index, instruction) in tx.transaction().message.instructions().iter().enumerate() {
        let program = account_keys
            .get(usize::from(instruction.program_id_index))
            .copied()
            .ok_or_else(|| rejection(SvmErrorCode::TransactionCouldNotBeDecoded))?;
        let mut accounts = Vec::with_capacity(instruction.accounts.len());
        for account_index in &instruction.accounts {
            accounts.push(
                account_keys
                    .get(usize::from(*account_index))
                    .copied()
                    .ok_or_else(|| rejection(SvmErrorCode::TransactionCouldNotBeDecoded))?,
            );
        }
        out.push(TopLevelInstruction {
            index,
            program,
            accounts,
            data: &instruction.data,
        });
    }
    Ok(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AtaCreation {
    index: usize,
    owner: Address,
    ata: Address,
    token_program: Address,
}

fn invalid_creation() -> Rejection {
    rejection(SvmErrorCode::SplitAtaCreationNotAuthorized)
}

fn validate_ata_creation(
    instruction: &TopLevelInstruction<'_>,
    terms: &Terms,
    created_owners: &mut BTreeSet<Address>,
) -> Result<AtaCreation, Rejection> {
    if instruction.data != [CREATE_IDEMPOTENT_DISCRIMINATOR] || instruction.accounts.len() != 6 {
        return Err(invalid_creation());
    }
    let [funding, ata, owner, mint, system, token_program] = instruction.accounts.as_slice() else {
        return Err(invalid_creation());
    };
    let Some(leg) = terms
        .legs
        .iter()
        .find(|leg| leg.owner == *owner && leg.ata_creation_required)
    else {
        return Err(invalid_creation());
    };
    let valid_token_program = is_token_program(*token_program);
    let expected = associated_token_address(&leg.owner, &terms.asset, token_program);
    let positions_isolated = [*ata, *mint, *system, *token_program]
        .iter()
        .all(|account| *account != terms.fee_payer);
    if !terms.ata_creation_sponsored
        || *funding != terms.fee_payer
        || *mint != terms.asset
        || *system != SYSTEM_PROGRAM
        || !valid_token_program
        || expected != Some(*ata)
        || !positions_isolated
        || !created_owners.insert(*owner)
    {
        return Err(invalid_creation());
    }
    Ok(AtaCreation {
        index: instruction.index,
        owner: *owner,
        ata: *ata,
        token_program: *token_program,
    })
}

fn validate_top_level_isolation(
    instructions: &[TopLevelInstruction<'_>],
    terms: &Terms,
) -> Result<Vec<AtaCreation>, Rejection> {
    let mut created_owners = BTreeSet::new();
    let mut creations = Vec::new();
    for instruction in instructions {
        if instruction.program == terms.fee_payer {
            return Err(rejection(SvmErrorCode::SmartWalletFeePayerNotIsolated));
        }
        if instruction.program == ATA_PROGRAM {
            creations.push(validate_ata_creation(
                instruction,
                terms,
                &mut created_owners,
            )?);
        } else if instruction.accounts.contains(&terms.fee_payer) {
            return Err(rejection(SvmErrorCode::SmartWalletFeePayerNotIsolated));
        }
    }
    Ok(creations)
}

fn validate_compute_budget(
    instructions: &[TopLevelInstruction<'_>],
    policy: &SmartWalletPolicy,
) -> Result<(), Rejection> {
    for instruction in instructions
        .iter()
        .filter(|instruction| instruction.program == COMPUTE_BUDGET_PROGRAM)
    {
        let Some(discriminator) = instruction.data.first().copied() else {
            return Err(rejection(SvmErrorCode::SmartWalletMalformedComputeBudget));
        };
        match discriminator {
            crate::programs::COMPUTE_LIMIT_DISCRIMINATOR => {
                let Some(units) = decode_compute_unit_limit(instruction.data) else {
                    return Err(rejection(SvmErrorCode::SmartWalletMalformedComputeLimit));
                };
                if units > policy.max_compute_units {
                    return Err(rejection(SvmErrorCode::SmartWalletComputeUnitsTooHigh));
                }
            }
            crate::programs::COMPUTE_PRICE_DISCRIMINATOR => {
                let Some(price) = decode_compute_unit_price(instruction.data) else {
                    return Err(rejection(SvmErrorCode::SmartWalletMalformedComputePrice));
                };
                if price > policy.max_priority_fee_micro_lamports {
                    return Err(rejection(SvmErrorCode::SmartWalletPriorityFeeTooHigh));
                }
            }
            _ => {
                return Err(rejection(
                    SvmErrorCode::SmartWalletUnsupportedComputeBudgetInstruction,
                ));
            }
        }
    }
    Ok(())
}

fn validate_memo(instructions: &[TopLevelInstruction<'_>], terms: &Terms) -> Result<(), Rejection> {
    let Some(want) = &terms.memo else {
        return Ok(());
    };
    let memos: Vec<&TopLevelInstruction<'_>> = instructions
        .iter()
        .filter(|instruction| instruction.program == MEMO_PROGRAM)
        .collect();
    if memos.len() != 1 {
        return Err(rejection(SvmErrorCode::MemoCount));
    }
    let Some(memo) = memos.first() else {
        return Err(rejection(SvmErrorCode::MemoCount));
    };
    if memo.data != want.as_slice() {
        return Err(rejection(SvmErrorCode::MemoMismatch));
    }
    Ok(())
}

fn static_checks<'a>(
    tx: &'a DecodedTransaction,
    account_keys: &[Address],
    terms: &Terms,
    policy: &SmartWalletPolicy,
) -> Result<(Vec<TopLevelInstruction<'a>>, Vec<AtaCreation>), Rejection> {
    let instructions = top_level_instructions(tx, account_keys)?;
    let creations = validate_top_level_isolation(&instructions, terms)?;
    validate_compute_budget(&instructions, policy)?;
    validate_memo(&instructions, terms)?;
    Ok((instructions, creations))
}

fn validate_inner_group_shape(
    groups: &[InnerInstructionGroup],
    instruction_count: usize,
) -> Result<(), Rejection> {
    let mut seen = BTreeSet::new();
    for group in groups {
        if usize::from(group.index) >= instruction_count || !seen.insert(group.index) {
            return Err(verification_unavailable());
        }
    }
    Ok(())
}

fn compiled_key(account_keys: &[Address], index: u8) -> Result<Address, Rejection> {
    account_keys
        .get(usize::from(index))
        .copied()
        .ok_or_else(verification_unavailable)
}

fn compiled_inner_uses_fee_payer(
    account_keys: &[Address],
    program_id_index: u8,
    accounts: &[u8],
    fee_payer: &Address,
) -> Result<bool, Rejection> {
    if compiled_key(account_keys, program_id_index)? == *fee_payer {
        return Ok(true);
    }
    for account_index in accounts {
        if compiled_key(account_keys, *account_index)? == *fee_payer {
            return Ok(true);
        }
    }
    Ok(false)
}

fn parsed_inner_uses_fee_payer(
    program_id: Option<Address>,
    accounts: &[Address],
    fee_payer: &Address,
) -> bool {
    program_id == Some(*fee_payer) || accounts.contains(fee_payer)
}

fn validate_inner_isolation(
    groups: &[InnerInstructionGroup],
    account_keys: &[Address],
    creations: &[AtaCreation],
    terms: &Terms,
) -> Result<(), Rejection> {
    let creation_indexes: BTreeSet<usize> =
        creations.iter().map(|creation| creation.index).collect();
    for group in groups {
        if creation_indexes.contains(&usize::from(group.index)) {
            continue;
        }
        for instruction in &group.instructions {
            let uses_fee_payer = match instruction {
                InnerInstruction::Compiled {
                    program_id_index,
                    accounts,
                    ..
                } => compiled_inner_uses_fee_payer(
                    account_keys,
                    *program_id_index,
                    accounts,
                    &terms.fee_payer,
                )?,
                InnerInstruction::Parsed {
                    program_id,
                    accounts,
                    ..
                } => parsed_inner_uses_fee_payer(*program_id, accounts, &terms.fee_payer),
            };
            if uses_fee_payer {
                return Err(rejection(SvmErrorCode::SmartWalletFeePayerNotIsolated));
            }
        }
    }
    Ok(())
}

fn transfer_amount(data: &[u8]) -> Option<u64> {
    if data.first().copied() != Some(TRANSFER_CHECKED_DISCRIMINATOR) || data.len() < 9 {
        return None;
    }
    data.get(1..9)
        .and_then(|bytes| <[u8; 8]>::try_from(bytes).ok())
        .map(u64::from_le_bytes)
}

fn transfer_from_parts(
    program: Address,
    accounts: &[Address],
    data: &[u8],
) -> Option<ObservedTransfer> {
    if !is_token_program(program) || accounts.len() < 4 {
        return None;
    }
    Some(ObservedTransfer {
        program,
        amount: transfer_amount(data)?,
        mint: accounts.get(1).copied()?,
        destination: accounts.get(2).copied()?,
        authority: accounts.get(3).copied()?,
    })
}

fn extract_top_level(instructions: &[TopLevelInstruction<'_>]) -> Vec<ObservedTransfer> {
    instructions
        .iter()
        .filter_map(|instruction| {
            transfer_from_parts(instruction.program, &instruction.accounts, instruction.data)
        })
        .collect()
}

fn extract_compiled_inner(
    program_id_index: u8,
    account_indexes: &[u8],
    data: &[u8],
    account_keys: &[Address],
) -> Result<Option<ObservedTransfer>, Rejection> {
    let program = compiled_key(account_keys, program_id_index)?;
    if !is_token_program(program) || account_indexes.len() < 4 {
        return Ok(None);
    }
    let mut accounts = Vec::with_capacity(account_indexes.len());
    for index in account_indexes {
        accounts.push(compiled_key(account_keys, *index)?);
    }
    Ok(transfer_from_parts(program, &accounts, data))
}

fn extract_inner(
    groups: &[InnerInstructionGroup],
    account_keys: &[Address],
) -> Result<Vec<ObservedTransfer>, Rejection> {
    let mut out = Vec::new();
    for instruction in groups.iter().flat_map(|group| group.instructions.iter()) {
        match instruction {
            InnerInstruction::Compiled {
                program_id_index,
                accounts,
                data,
            } => {
                if let Some(transfer) =
                    extract_compiled_inner(*program_id_index, accounts, data, account_keys)?
                {
                    out.push(transfer);
                }
            }
            InnerInstruction::Parsed {
                program_id,
                transfer_checked: Some(transfer),
                ..
            } => {
                let Some(program) = program_id else {
                    return Err(verification_unavailable());
                };
                if is_token_program(*program) {
                    out.push(ObservedTransfer {
                        program: *program,
                        amount: transfer.amount,
                        mint: transfer.mint,
                        destination: transfer.destination,
                        authority: transfer.authority,
                    });
                }
            }
            InnerInstruction::Parsed {
                transfer_checked: None,
                ..
            } => {}
        }
    }
    Ok(out)
}

fn extract_transfers(
    instructions: &[TopLevelInstruction<'_>],
    groups: &[InnerInstructionGroup],
    account_keys: &[Address],
) -> Result<Vec<ObservedTransfer>, Rejection> {
    let mut out = extract_top_level(instructions);
    out.extend(extract_inner(groups, account_keys)?);
    Ok(out)
}

fn leg_destinations(legs: &[Leg], asset: &Address) -> Result<LegDestinations, Rejection> {
    let mut out = Vec::with_capacity(legs.len());
    for leg in legs {
        let mut destinations = Vec::with_capacity(2);
        for program in [TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            if let Some(ata) = associated_token_address(&leg.owner, asset, &program) {
                destinations.push((program, ata));
            }
        }
        if destinations.is_empty() {
            return Err(rejection(
                SvmErrorCode::SmartWalletCannotDeriveDestinationAta,
            ));
        }
        out.push((*leg, destinations));
    }
    Ok(out)
}

fn transfer_pays_leg(
    transfer: &ObservedTransfer,
    leg: &Leg,
    destinations: &[ProgramAta],
    asset: &Address,
) -> bool {
    if transfer.mint != *asset
        || !destinations
            .iter()
            .any(|(program, ata)| *program == transfer.program && *ata == transfer.destination)
    {
        return false;
    }
    if leg.primary {
        transfer.amount >= leg.amount
    } else {
        transfer.amount == leg.amount
    }
}

fn match_single_transfer(
    transfers: &[ObservedTransfer],
    leg: &Leg,
    destinations: &[ProgramAta],
    asset: &Address,
) -> Result<Vec<ObservedTransfer>, Rejection> {
    let matching: Vec<ObservedTransfer> = transfers
        .iter()
        .copied()
        .filter(|transfer| transfer_pays_leg(transfer, leg, destinations, asset))
        .collect();
    match matching.len() {
        0 => Err(rejection(SvmErrorCode::SmartWalletTransferMismatch)),
        1 => Ok(matching),
        _ => Err(rejection(
            SvmErrorCode::SmartWalletMultipleMatchingTransfers,
        )),
    }
}

fn match_split_transfers(
    transfers: &[ObservedTransfer],
    legs: &LegDestinations,
    asset: &Address,
) -> Result<Vec<ObservedTransfer>, Rejection> {
    let mut matched_indexes: Vec<Option<usize>> = vec![None; legs.len()];
    for (transfer_index, transfer) in transfers.iter().enumerate() {
        if transfer.mint != *asset {
            continue;
        }
        let matching_legs: Vec<usize> = legs
            .iter()
            .enumerate()
            .filter_map(|(leg_index, (leg, destinations))| {
                transfer_pays_leg(transfer, leg, destinations, asset).then_some(leg_index)
            })
            .collect();
        let leg_index = match matching_legs.len() {
            0 => return Err(rejection(SvmErrorCode::SplitUnexpectedTransfer)),
            1 => matching_legs.first().copied().unwrap_or(0),
            _ => {
                return Err(rejection(
                    SvmErrorCode::SmartWalletMultipleMatchingTransfers,
                ));
            }
        };
        let Some(slot) = matched_indexes.get_mut(leg_index) else {
            return Err(rejection(SvmErrorCode::SplitLegUnmatched));
        };
        if slot.is_some() {
            return Err(rejection(
                SvmErrorCode::SmartWalletMultipleMatchingTransfers,
            ));
        }
        *slot = Some(transfer_index);
    }

    let mut matched = Vec::with_capacity(legs.len());
    for transfer_index in matched_indexes {
        let Some(transfer_index) = transfer_index else {
            return Err(rejection(SvmErrorCode::SplitLegUnmatched));
        };
        let Some(transfer) = transfers.get(transfer_index).copied() else {
            return Err(rejection(SvmErrorCode::SplitLegUnmatched));
        };
        matched.push(transfer);
    }
    let Some(first) = matched.first() else {
        return Err(rejection(SvmErrorCode::SplitLegUnmatched));
    };
    if matched
        .iter()
        .any(|transfer| transfer.program != first.program)
    {
        return Err(rejection(SvmErrorCode::SplitLegUnmatched));
    }
    if matched
        .iter()
        .any(|transfer| transfer.authority != first.authority)
    {
        return Err(rejection(SvmErrorCode::SplitAuthorityMismatch));
    }
    Ok(matched)
}

/// Matches observed transfers to payment legs.
///
/// Transfers of other mints are ignored. A single-payee primary leg accepts
/// overpayment; split legs require exact amounts. In a split every asset
/// transfer must pay exactly one declared leg, every leg must be paid by a
/// distinct transfer, all matched transfers must use one token program, and
/// all authorities must agree.
///
/// # Errors
/// Returns the smart-wallet or split rejection that describes the first
/// matching violation. PDA derivation failure for every token program is a
/// payment rejection rather than a panic.
pub fn match_transfers(
    transfers: &[ObservedTransfer],
    legs: &[Leg],
    asset: &Address,
) -> Result<Vec<ObservedTransfer>, Rejection> {
    if legs.is_empty() {
        return Err(rejection(SvmErrorCode::SplitLegUnmatched));
    }
    let destinations = leg_destinations(legs, asset)?;
    if transfers.is_empty() {
        return Err(rejection(SvmErrorCode::SmartWalletNoTransferInSimulation));
    }
    if legs.len() == 1 {
        let Some((leg, leg_destinations)) = destinations.first() else {
            return Err(rejection(SvmErrorCode::SplitLegUnmatched));
        };
        return match_single_transfer(transfers, leg, leg_destinations, asset);
    }
    match_split_transfers(transfers, &destinations, asset)
}

fn reject_self_spend(transfers: &[ObservedTransfer], terms: &Terms) -> Result<(), Rejection> {
    if transfers
        .iter()
        .any(|transfer| terms.signers.contains(&transfer.authority))
    {
        return Err(rejection(SvmErrorCode::FeePayerTransferringFunds));
    }
    Ok(())
}

fn validate_creation_match_consistency(
    creations: &[AtaCreation],
    legs: &[Leg],
    matched: &[(Address, Address)],
    asset: &Address,
) -> Result<(), Rejection> {
    for creation in creations {
        let Some(leg_index) = legs.iter().position(|leg| leg.owner == creation.owner) else {
            return Err(invalid_creation());
        };
        let Some((program, destination)) = matched.get(leg_index).copied() else {
            return Err(invalid_creation());
        };
        let expected = associated_token_address(&creation.owner, asset, &program);
        if creation.token_program != program || expected != Some(destination) {
            return Err(invalid_creation());
        }
    }
    Ok(())
}

fn validate_creation_consistency(
    creations: &[AtaCreation],
    legs: &[Leg],
    matched: &[ObservedTransfer],
    asset: &Address,
) -> Result<(), Rejection> {
    let matches: Vec<(Address, Address)> = matched
        .iter()
        .map(|transfer| (transfer.program, transfer.destination))
        .collect();
    validate_creation_match_consistency(creations, legs, &matches, asset)
}

fn validated_creations(
    instructions: &[TopLevelInstruction<'_>],
    terms: &Terms,
) -> Vec<AtaCreation> {
    let mut created_owners = BTreeSet::new();
    let mut creations = Vec::new();
    for instruction in instructions {
        if instruction.program != ATA_PROGRAM {
            continue;
        }
        if let Ok(creation) = validate_ata_creation(instruction, terms, &mut created_owners) {
            creations.push(creation);
        }
    }
    creations
}

fn post_settlement_failure() -> Rejection {
    rejection(SvmErrorCode::PostSettlementTransferNotConfirmed)
}

fn balance_amount(
    rows: &[ConfirmedTokenBalance],
    account_index: u16,
    mint: &Address,
    owner: &Address,
    program: &Address,
) -> Result<u64, ()> {
    let mut amount = None;
    for row in rows.iter().filter(|row| {
        row.account_index == account_index
            && row.mint == *mint
            && row.owner.is_none_or(|row_owner| row_owner == *owner)
            && row
                .program
                .is_none_or(|row_program| row_program == *program)
    }) {
        if amount.replace(row.amount).is_some() {
            return Err(());
        }
    }
    Ok(amount.unwrap_or(0))
}

fn present_ata_indexes(
    account_keys: &[Address],
    candidates: &[(Address, Address)],
) -> Result<Vec<(Address, Address, u16)>, ()> {
    let mut present = Vec::new();
    for (program, ata) in candidates {
        let Some(index) = account_keys.iter().position(|key| key == ata) else {
            continue;
        };
        let Ok(account_index) = u16::try_from(index) else {
            return Err(());
        };
        present.push((*program, *ata, account_index));
    }
    Ok(present)
}

fn verify_balance_fallback(
    evidence: &ConfirmedTransactionEvidence,
    terms: &Terms,
    creations: &[AtaCreation],
) -> Result<(), Rejection> {
    let failure = post_settlement_failure();
    let (Some(pre_rows), Some(post_rows)) = (
        evidence.pre_token_balances.as_deref(),
        evidence.post_token_balances.as_deref(),
    ) else {
        return Err(failure);
    };
    let destinations = leg_destinations(&terms.legs, &terms.asset).map_err(|_| failure.clone())?;
    let mut matched = Vec::with_capacity(destinations.len());
    for (leg, candidates) in destinations {
        let present = present_ata_indexes(&evidence.account_keys, &candidates)
            .map_err(|()| failure.clone())?;
        if present.len() != 1 {
            return Err(failure);
        }
        let Some((program, destination, account_index)) = present.first().copied() else {
            return Err(failure);
        };
        let pre = balance_amount(pre_rows, account_index, &terms.asset, &leg.owner, &program)
            .map_err(|()| failure.clone())?;
        let post = balance_amount(post_rows, account_index, &terms.asset, &leg.owner, &program)
            .map_err(|()| failure.clone())?;
        let delta = i128::from(post) - i128::from(pre);
        let required = i128::from(leg.amount);
        let leg_passed = if leg.primary {
            delta >= required
        } else {
            delta == required
        };
        if !leg_passed {
            return Err(failure);
        }
        matched.push((program, destination));
    }
    validate_creation_match_consistency(creations, &terms.legs, &matched, &terms.asset)
        .map_err(|_| failure)
}

/// Verifies that confirmed execution evidence paid every payment leg.
///
/// Top-level and inner `TransferChecked` instructions share the same matcher
/// as verification. Inner evidence is authoritative when present, including
/// an empty vector. Balance metadata is used only when inner evidence is
/// unavailable; callers treat unavailable balance lists as [`Observation::NotYet`]
/// before invoking this terminal check.
///
/// [`Observation::NotYet`]: r402_core::settlement::Observation::NotYet
pub(crate) fn verify_post_settlement(
    tx: &DecodedTransaction,
    evidence: &ConfirmedTransactionEvidence,
    terms: &Terms,
) -> Result<(), Rejection> {
    let failure = post_settlement_failure();
    let instructions =
        top_level_instructions(tx, &evidence.account_keys).map_err(|_| failure.clone())?;
    let creations = validated_creations(&instructions, terms);
    let Some(groups) = evidence.inner_instructions.as_deref() else {
        return verify_balance_fallback(evidence, terms, &creations);
    };
    if validate_inner_group_shape(groups, instructions.len()).is_err() {
        return Err(failure);
    }
    let transfers = extract_transfers(&instructions, groups, &evidence.account_keys)
        .map_err(|_| failure.clone())?;
    if reject_self_spend(&transfers, terms).is_err() {
        return Err(failure);
    }
    let matched =
        match_transfers(&transfers, &terms.legs, &terms.asset).map_err(|_| failure.clone())?;
    validate_creation_consistency(&creations, &terms.legs, &matched, &terms.asset)
        .map_err(|_| failure)
}

fn validate_inner_evidence(
    groups: &[InnerInstructionGroup],
    account_keys: &[Address],
    instruction_count: usize,
    creations: &[AtaCreation],
    terms: &Terms,
) -> Result<(), Rejection> {
    validate_inner_group_shape(groups, instruction_count)?;
    validate_inner_isolation(groups, account_keys, creations, terms)
}

/// Verifies one transaction through the simulation-based smart-wallet path.
///
/// The outer error is chain/provider infrastructure failure only. The inner
/// result is the payment-visible verification outcome.
pub(crate) async fn verify(
    provider: &dyn Provider,
    tx: &DecodedTransaction,
    account_keys: &[Address],
    terms: &Terms,
    policy: &SmartWalletPolicy,
) -> Result<Result<SmartWalletInspection, Rejection>, Fault> {
    let (instructions, creations) = match static_checks(tx, account_keys, terms, policy) {
        Ok(checked) => checked,
        Err(rejection) => return Ok(Err(rejection)),
    };

    let simulation = provider.simulate(tx.wire(), false, true).await?;
    if let Some(error) = simulation.error {
        return Ok(Err(rejection(SvmErrorCode::SmartWalletSimulationFailed)
            .with_message(chain_error_name(error))));
    }
    let Some(groups) = simulation.inner_instructions else {
        return Ok(Err(verification_unavailable()));
    };
    if let Err(rejection) =
        validate_inner_evidence(&groups, account_keys, instructions.len(), &creations, terms)
    {
        return Ok(Err(rejection));
    }
    let transfers = match extract_transfers(&instructions, &groups, account_keys) {
        Ok(transfers) => transfers,
        Err(rejection) => return Ok(Err(rejection)),
    };
    if let Err(rejection) = reject_self_spend(&transfers, terms) {
        return Ok(Err(rejection));
    }
    let matched = match match_transfers(&transfers, &terms.legs, &terms.asset) {
        Ok(matched) => matched,
        Err(rejection) => return Ok(Err(rejection)),
    };
    if let Err(rejection) =
        validate_creation_consistency(&creations, &terms.legs, &matched, &terms.asset)
    {
        return Ok(Err(rejection));
    }
    Ok(Ok(SmartWalletInspection {
        matched,
        created_atas: creations.iter().map(|creation| creation.ata).collect(),
        blockhash: tx.transaction().message.recent_blockhash().clone(),
    }))
}
