//! Simulation-based smart-wallet verification.
//!
//! Path 2 does not parse wallet-specific instruction formats. It validates the
//! sponsor-safety envelope locally, simulates the exact transaction with CPI
//! evidence enabled, and matches the payment legs against every observable
//! top-level or inner `TransferChecked`.

use std::collections::BTreeSet;

use r402_core::error::{Fault, Rejection};
use r402_core::settlement::Observation;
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
    /// Upper bound on the requested compute budget.
    pub compute_units: u32,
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
    terms: &crate::verify::Payment,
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
    if *funding != terms.fee_payer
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
    terms: &crate::verify::Payment,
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
) -> Result<u32, Rejection> {
    let mut limit = None;
    let mut unit_price = None;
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
                if limit.replace(units).is_some() {
                    return Err(rejection(SvmErrorCode::SmartWalletMalformedComputeLimit));
                }
                if units > policy.max_compute_units {
                    return Err(rejection(SvmErrorCode::SmartWalletComputeUnitsTooHigh));
                }
            }
            crate::programs::COMPUTE_PRICE_DISCRIMINATOR => {
                let Some(price) = decode_compute_unit_price(instruction.data) else {
                    return Err(rejection(SvmErrorCode::SmartWalletMalformedComputePrice));
                };
                if unit_price.replace(price).is_some() {
                    return Err(rejection(SvmErrorCode::SmartWalletMalformedComputePrice));
                }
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
    // Agave 4.4.2 compute_budget_instruction_details: count the budget
    // builtin at 3k, conservatively charge every other program as non-builtin.
    let units = limit.unwrap_or_else(|| {
        instructions
            .iter()
            .map(|ix| {
                if ix.program == COMPUTE_BUDGET_PROGRAM {
                    3_000
                } else {
                    200_000
                }
            })
            .sum::<u32>()
            .min(1_400_000)
    });
    if units > policy.max_compute_units {
        return Err(rejection(SvmErrorCode::SmartWalletComputeUnitsTooHigh));
    }
    Ok(units)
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
) -> Result<(Vec<TopLevelInstruction<'a>>, Vec<AtaCreation>, u32), Rejection> {
    let instructions = top_level_instructions(tx, account_keys)?;
    let creations = validate_top_level_isolation(&instructions, &terms.into())?;
    let units = validate_compute_budget(&instructions, policy)?;
    validate_memo(&instructions, terms)?;
    Ok((instructions, creations, units))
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

struct Rent {
    ata: Address,
    lamports: u64,
    space: u64,
    create: bool,
}

fn isolated() -> Rejection {
    rejection(SvmErrorCode::SmartWalletFeePayerNotIsolated)
}

fn word(data: &[u8], offset: usize) -> Result<u64, Rejection> {
    Ok(u64::from_le_bytes(
        data.get(offset..offset + 8)
            .and_then(|v| v.try_into().ok())
            .ok_or_else(isolated)?,
    ))
}

fn rent_payment(
    creation: &AtaCreation,
    accounts: &[Address],
    data: &[u8],
    fee: Address,
) -> Result<Rent, Rejection> {
    if accounts != [fee, creation.ata] {
        return Err(isolated());
    }
    let (space, create) = match data {
        [0, 0, 0, 0, ..]
            if data.len() == 52 && data.get(20..) == Some(creation.token_program.as_ref()) =>
        {
            (word(data, 12)?, true)
        }
        [2, 0, 0, 0, ..] if data.len() == 12 => (0, false),
        _ => return Err(isolated()),
    };
    Ok(Rent {
        ata: creation.ata,
        lamports: word(data, 4)?,
        space,
        create,
    })
}

fn check_allocation(
    data: &[u8],
    creation: &AtaCreation,
    allocated: &mut Option<u64>,
    assigned: &mut bool,
) -> Result<(), Rejection> {
    match data {
        [8, 0, 0, 0, ..] if data.len() == 12 => *allocated = Some(word(data, 4)?),
        [1, 0, 0, 0, ..] if data.get(4..) == Some(creation.token_program.as_ref()) => {
            *assigned = true;
        }
        _ => return Err(isolated()),
    }
    Ok(())
}

#[derive(Default)]
struct Trace {
    transfers: Vec<ObservedTransfer>,
    mints: Vec<(Address, Address)>,
    unchecked: Vec<(Address, Address)>,
    rents: Vec<Rent>,
}

impl Trace {
    fn checked(&mut self, source: Address, transfer: ObservedTransfer) {
        self.mints.extend([
            (source, transfer.mint),
            (transfer.destination, transfer.mint),
        ]);
        self.transfers.push(transfer);
    }

    fn token(
        &mut self,
        program: Address,
        accounts: &[Address],
        data: &[u8],
    ) -> Result<(), Rejection> {
        if !is_token_program(program) {
            return Ok(());
        }
        match data.first() {
            Some(&TRANSFER_CHECKED_DISCRIMINATOR) => {
                let [source, mint, destination, authority, ..] = accounts else {
                    return Err(verification_unavailable());
                };
                let checked = crate::programs::decode_transfer_checked(data)
                    .ok_or_else(verification_unavailable)?;
                self.checked(
                    *source,
                    ObservedTransfer {
                        program,
                        amount: checked.amount,
                        mint: *mint,
                        destination: *destination,
                        authority: *authority,
                    },
                );
            }
            Some(3) => {
                let [source, destination, _, ..] = accounts else {
                    return Err(verification_unavailable());
                };
                if data.len() != 9 {
                    return Err(verification_unavailable());
                }
                self.unchecked.push((*source, *destination));
            }
            Some(26) if program == TOKEN_2022_PROGRAM && data.get(1) == Some(&1) => {
                let [source, mint, destination, _, ..] = accounts else {
                    return Err(verification_unavailable());
                };
                self.mints.push((*source, *mint));
                self.unchecked.push((*source, *destination));
            }
            _ => {}
        }
        Ok(())
    }

    fn check_extra(&self, terms: &crate::verify::Payment) -> Result<(), Rejection> {
        if terms.legs.len() <= 1 {
            return Ok(());
        }
        for (source, destination) in &self.unchecked {
            let mut matching = self
                .mints
                .iter()
                .filter(|(key, _)| key == source || key == destination)
                .peekable();
            if matching.peek().is_none() {
                return Err(verification_unavailable());
            }
            if matching.any(|(_, mint)| *mint == terms.asset) {
                return Err(rejection(SvmErrorCode::SplitUnexpectedTransfer));
            }
        }
        Ok(())
    }

    fn inner(
        &mut self,
        group: &InnerInstructionGroup,
        keys: &[Address],
        creation: Option<&AtaCreation>,
        fee: Address,
    ) -> Result<(), Rejection> {
        let mut rent = None;
        let mut allocated = None;
        let mut assigned = false;
        for ix in &group.instructions {
            let resolved;
            let (program, accounts, data, checked) = match ix {
                InnerInstruction::Compiled {
                    program_id_index,
                    accounts,
                    data,
                } => {
                    resolved = accounts
                        .iter()
                        .map(|i| compiled_key(keys, *i))
                        .collect::<Result<Vec<_>, _>>()?;
                    (
                        compiled_key(keys, *program_id_index)?,
                        &resolved,
                        data.as_slice(),
                        None,
                    )
                }
                InnerInstruction::Resolved {
                    program_id,
                    accounts,
                    data,
                } => (*program_id, accounts, data.as_slice(), None),
                InnerInstruction::Parsed {
                    program_id,
                    accounts,
                    transfer_checked,
                } => (
                    program_id.ok_or_else(verification_unavailable)?,
                    accounts,
                    &[][..],
                    *transfer_checked,
                ),
            };
            if program == fee {
                return Err(isolated());
            }
            if program == ATA_PROGRAM && matches!(data, [] | [0 | 1]) {
                return Err(invalid_creation());
            }
            if accounts.contains(&fee) {
                let c = creation
                    .filter(|_| program == SYSTEM_PROGRAM && rent.is_none())
                    .ok_or_else(isolated)?;
                rent = Some(rent_payment(c, accounts, data, fee)?);
                continue;
            }
            if let Some(c) = creation
                && program == SYSTEM_PROGRAM
                && accounts.as_slice() == [c.ata]
            {
                check_allocation(data, c, &mut allocated, &mut assigned)?;
                continue;
            }
            if let Some(t) = checked
                && is_token_program(program)
            {
                self.checked(
                    t.source,
                    ObservedTransfer {
                        program,
                        amount: t.amount,
                        mint: t.mint,
                        destination: t.destination,
                        authority: t.authority,
                    },
                );
            } else {
                self.token(program, accounts, data)?;
            }
        }
        if let Some(mut payment) = rent {
            if !payment.create {
                payment.space = allocated.filter(|_| assigned).ok_or_else(isolated)?;
            }
            if creation.is_some_and(|c| c.token_program == TOKEN_PROGRAM) && payment.space != 165 {
                return Err(isolated());
            }
            self.rents.push(payment);
        }
        Ok(())
    }
}

async fn valid_rent(provider: &dyn Provider, rent: &Rent) -> Result<bool, Fault> {
    let existing = provider.account(&rent.ata).await?;
    let balance = match existing {
        Some(account) if account.owner == SYSTEM_PROGRAM && account.data.is_empty() => {
            account.lamports
        }
        Some(_) => return Ok(false),
        None => 0,
    };
    if rent.create != (balance == 0) || rent.space < 165 || rent.lamports == 0 {
        return Ok(false);
    }
    let minimum = provider.minimum_balance(rent.space).await?;
    Ok(minimum.checked_sub(balance) == Some(rent.lamports))
}

fn trace(
    instructions: &[TopLevelInstruction<'_>],
    groups: &[InnerInstructionGroup],
    keys: &[Address],
    creations: &[AtaCreation],
    terms: &crate::verify::Payment,
) -> Result<Trace, Rejection> {
    validate_inner_group_shape(groups, instructions.len())?;
    let mut trace = Trace::default();
    for ix in instructions {
        trace.token(ix.program, &ix.accounts, ix.data)?;
    }
    for group in groups {
        let creation = creations
            .iter()
            .find(|c| c.index == usize::from(group.index));
        trace.inner(group, keys, creation, terms.fee_payer)?;
    }
    reject_self_spend(&trace.transfers, terms)?;
    Ok(trace)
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

fn reject_self_spend(
    transfers: &[ObservedTransfer],
    terms: &crate::verify::Payment,
) -> Result<(), Rejection> {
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

fn post_settlement_failure() -> Rejection {
    rejection(SvmErrorCode::PostSettlementTransferNotConfirmed)
}

fn balance_amount(
    rows: &[ConfirmedTokenBalance],
    account_index: u16,
    mint: &Address,
    owner: &Address,
    program: &Address,
) -> Result<Option<u64>, Rejection> {
    let mut matching = rows.iter().filter(|row| row.account_index == account_index);
    let Some(row) = matching.next() else {
        return Ok(None);
    };
    if matching.next().is_some()
        || row.mint != *mint
        || row.owner.is_some_and(|actual| actual != *owner)
        || row.program.is_some_and(|actual| actual != *program)
    {
        return Err(post_settlement_failure());
    }
    Ok(Some(row.amount))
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
    terms: &crate::verify::Payment,
    creations: &[AtaCreation],
) -> Result<Observation, Rejection> {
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
        let mut paid = None;
        for (program, destination, index) in present {
            let pre = balance_amount(pre_rows, index, &terms.asset, &leg.owner, &program)?;
            let post = balance_amount(post_rows, index, &terms.asset, &leg.owner, &program)?;
            if pre.is_none() && post.is_none() {
                continue;
            }
            let Some(post) = post else {
                return Err(failure);
            };
            let pre = match pre {
                Some(amount) => amount,
                None if creations
                    .iter()
                    .any(|c| c.ata == destination && c.token_program == program)
                    && evidence
                        .pre_balances
                        .as_ref()
                        .and_then(|v| v.get(usize::from(index)))
                        == Some(&0) =>
                {
                    0
                }
                None => return Ok(Observation::NotYet),
            };
            if paid.replace((program, destination, pre, post)).is_some() {
                return Err(failure);
            }
        }
        let Some((program, destination, pre, post)) = paid else {
            return Err(failure);
        };
        if matched
            .iter()
            .any(|(p, ata)| *p != program || *ata == destination)
        {
            return Err(failure);
        }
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
        .map_err(|_| failure)?;
    Ok(Observation::Confirmed { amount: None })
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
    terms: &crate::verify::Payment,
    payer: &str,
) -> Result<Observation, Rejection> {
    let failure = post_settlement_failure();
    let instructions =
        top_level_instructions(tx, &evidence.account_keys).map_err(|_| failure.clone())?;
    let creations =
        validate_top_level_isolation(&instructions, terms).map_err(|_| failure.clone())?;
    let groups = evidence.inner_instructions.as_deref();
    let mut trace = trace(
        &instructions,
        groups.unwrap_or_default(),
        &evidence.account_keys,
        &creations,
        terms,
    )
    .map_err(|_| failure.clone())?;
    for row in evidence
        .pre_token_balances
        .iter()
        .chain(&evidence.post_token_balances)
        .flatten()
    {
        let key = evidence
            .account_keys
            .get(usize::from(row.account_index))
            .ok_or_else(|| failure.clone())?;
        trace.mints.push((*key, row.mint));
    }
    if let Err(error) = trace.check_extra(terms) {
        if error.is(&SvmErrorCode::SmartWalletVerificationUnavailable) {
            return Ok(Observation::NotYet);
        }
        return Err(failure);
    }
    if groups.is_none() {
        return verify_balance_fallback(evidence, terms, &creations);
    }
    let transfers = trace.transfers;
    let matched =
        match_transfers(&transfers, &terms.legs, &terms.asset).map_err(|_| failure.clone())?;
    if matched
        .first()
        .is_none_or(|m| m.authority.to_string() != payer)
    {
        return Err(failure);
    }
    validate_creation_consistency(&creations, &terms.legs, &matched, &terms.asset)
        .map_err(|_| failure)?;
    Ok(Observation::Confirmed { amount: None })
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
    let (instructions, creations, units) = match static_checks(tx, account_keys, terms, policy) {
        Ok(checked) => checked,
        Err(rejection) => return Ok(Err(rejection)),
    };

    let terms = &crate::verify::Payment::from(terms);
    let simulation = provider.simulate(tx.wire(), false, true).await?;
    if let Some(error) = simulation.error {
        return Ok(Err(rejection(SvmErrorCode::SmartWalletSimulationFailed)
            .with_message(chain_error_name(error))));
    }
    if simulation.units_consumed > u64::from(units) {
        return Ok(Err(rejection(SvmErrorCode::SmartWalletComputeUnitsTooHigh)));
    }
    let Some(groups) = simulation.inner_instructions else {
        return Ok(Err(verification_unavailable()));
    };
    let trace = match trace(&instructions, &groups, account_keys, &creations, terms) {
        Ok(trace) => trace,
        Err(error) => return Ok(Err(error)),
    };
    if let Err(error) = trace.check_extra(terms) {
        return Ok(Err(error));
    }
    for rent in &trace.rents {
        if !valid_rent(provider, rent).await? {
            return Ok(Err(isolated()));
        }
    }
    let transfers = trace.transfers;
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
        compute_units: units,
        matched,
        created_atas: creations.iter().map(|creation| creation.ata).collect(),
        blockhash: tx.transaction().message.recent_blockhash().clone(),
    }))
}
