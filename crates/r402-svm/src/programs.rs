//! Fixed Solana program addresses and byte layouts used by Path 1.

use solana_address::Address;

/// SPL Token program.
pub const TOKEN_PROGRAM: Address =
    Address::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
/// Token-2022 program.
pub const TOKEN_2022_PROGRAM: Address =
    Address::from_str_const("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");
/// Associated Token Account program.
pub const ATA_PROGRAM: Address =
    Address::from_str_const("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");
/// Compute Budget program.
pub const COMPUTE_BUDGET_PROGRAM: Address =
    Address::from_str_const("ComputeBudget111111111111111111111111111111");
/// SPL Memo program.
pub const MEMO_PROGRAM: Address =
    Address::from_str_const("MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr");
/// Lighthouse assertion program.
pub const LIGHTHOUSE_PROGRAM: Address =
    Address::from_str_const("L2TExMFKdjpN9kozasaurPirfHy9P8sbXoAN1qA3S95");
/// System program.
pub const SYSTEM_PROGRAM: Address = Address::from_str_const("11111111111111111111111111111111");
/// Address lookup table program.
pub const LOOKUP_TABLE_PROGRAM: Address =
    Address::from_str_const("AddressLookupTab1e1111111111111111111111111");

/// `SetComputeUnitLimit` discriminator.
pub const COMPUTE_LIMIT_DISCRIMINATOR: u8 = 2;
/// `SetComputeUnitPrice` discriminator.
pub const COMPUTE_PRICE_DISCRIMINATOR: u8 = 3;
/// `TransferChecked` discriminator.
pub const TRANSFER_CHECKED_DISCRIMINATOR: u8 = 12;
/// ATA `CreateIdempotent` discriminator.
pub const CREATE_IDEMPOTENT_DISCRIMINATOR: u8 = 1;

fn le_u32(bytes: &[u8]) -> Option<u32> {
    <[u8; 4]>::try_from(bytes).ok().map(u32::from_le_bytes)
}

fn le_u64(bytes: &[u8]) -> Option<u64> {
    <[u8; 8]>::try_from(bytes).ok().map(u64::from_le_bytes)
}

/// Decodes a `SetComputeUnitLimit` instruction body of exactly five bytes.
#[must_use]
pub fn decode_compute_unit_limit(data: &[u8]) -> Option<u32> {
    if data.len() == 5 && data.first() == Some(&COMPUTE_LIMIT_DISCRIMINATOR) {
        data.get(1..5).and_then(le_u32)
    } else {
        None
    }
}

/// Encodes a `SetComputeUnitLimit` instruction body.
#[must_use]
pub fn encode_compute_unit_limit(units: u32) -> [u8; 5] {
    let mut out = [0; 5];
    out[0] = COMPUTE_LIMIT_DISCRIMINATOR;
    out[1..5].copy_from_slice(&units.to_le_bytes());
    out
}

/// Decodes a `SetComputeUnitPrice` instruction body of exactly nine bytes.
#[must_use]
pub fn decode_compute_unit_price(data: &[u8]) -> Option<u64> {
    if data.len() == 9 && data.first() == Some(&COMPUTE_PRICE_DISCRIMINATOR) {
        data.get(1..9).and_then(le_u64)
    } else {
        None
    }
}

/// Encodes a `SetComputeUnitPrice` instruction body.
#[must_use]
pub fn encode_compute_unit_price(price: u64) -> [u8; 9] {
    let mut out = [0; 9];
    out[0] = COMPUTE_PRICE_DISCRIMINATOR;
    out[1..9].copy_from_slice(&price.to_le_bytes());
    out
}

/// A decoded `TransferChecked` instruction body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransferCheckedData {
    /// Token amount in base units.
    pub amount: u64,
    /// Mint decimals carried by the instruction.
    pub decimals: u8,
}

/// Decodes a `TransferChecked` instruction body of exactly ten bytes.
#[must_use]
pub fn decode_transfer_checked(data: &[u8]) -> Option<TransferCheckedData> {
    if data.len() != 10 || data.first() != Some(&TRANSFER_CHECKED_DISCRIMINATOR) {
        return None;
    }
    let amount = data.get(1..9).and_then(le_u64)?;
    let decimals = data.get(9).copied()?;
    Some(TransferCheckedData { amount, decimals })
}

/// Encodes a `TransferChecked` instruction body.
#[must_use]
pub fn encode_transfer_checked(amount: u64, decimals: u8) -> [u8; 10] {
    let mut out = [0; 10];
    out[0] = TRANSFER_CHECKED_DISCRIMINATOR;
    out[1..9].copy_from_slice(&amount.to_le_bytes());
    out[9] = decimals;
    out
}

/// Derives the associated token address of `owner` for `mint` under
/// `token_program`.
///
/// The return is optional because PDA derivation can in
/// principle fail to find an off-curve bump; callers must reject rather than
/// panic.
#[must_use]
pub fn associated_token_address(
    owner: &Address,
    mint: &Address,
    token_program: &Address,
) -> Option<Address> {
    Address::try_find_program_address(
        &[owner.as_ref(), token_program.as_ref(), mint.as_ref()],
        &ATA_PROGRAM,
    )
    .map(|(address, _bump)| address)
}

/// The parsed base fields of an SPL Token or Token-2022 mint account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mint {
    /// Mint decimals.
    pub decimals: u8,
}

/// Parses the shared 82-byte base layout of SPL Token and Token-2022 mints.
#[must_use]
pub fn parse_mint(data: &[u8]) -> Option<Mint> {
    if data.len() < 82 || data.get(45) != Some(&1) {
        return None;
    }
    data.get(44).copied().map(|decimals| Mint { decimals })
}

const LOOKUP_TABLE_META_BYTES: usize = 56;

/// Parses the packed address section of an address lookup table account.
///
/// The fixed 56-byte metadata header is followed by packed 32-byte addresses.
/// Truncated or partially packed data is rejected.
#[must_use]
pub fn parse_lookup_table(data: &[u8]) -> Option<Vec<Address>> {
    if data.len() < LOOKUP_TABLE_META_BYTES
        || !(data.len() - LOOKUP_TABLE_META_BYTES).is_multiple_of(32)
    {
        return None;
    }
    data.get(LOOKUP_TABLE_META_BYTES..)?
        .as_chunks::<32>()
        .0
        .iter()
        .map(|chunk| Some(Address::new_from_array(*chunk)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_round_trip() {
        assert_eq!(
            decode_compute_unit_limit(&encode_compute_unit_limit(42)),
            Some(42)
        );
        assert_eq!(
            decode_compute_unit_price(&encode_compute_unit_price(43)),
            Some(43)
        );
        assert_eq!(
            decode_transfer_checked(&encode_transfer_checked(44, 6)),
            Some(TransferCheckedData {
                amount: 44,
                decimals: 6
            })
        );
        assert_eq!(decode_compute_unit_limit(&[2, 1]), None);
    }

    #[test]
    fn mint_layout_reads_decimals() {
        let mut data = [0u8; 82];
        data[44] = 6;
        data[45] = 1;
        assert_eq!(parse_mint(&data), Some(Mint { decimals: 6 }));
        data[45] = 0;
        assert_eq!(parse_mint(&data), None);
    }

    /// Independent vectors generated with:
    /// `node --input-type=module -e 'import {findAssociatedTokenPda} from "@solana-program/token"; const owner="2wKupLR9q6wXYppw8Gr2NvWxKBUqm4PPJKkQfoxHDBg4",mint="EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"; console.log((await findAssociatedTokenPda({owner,mint,tokenProgram:"TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA"}))[0]); console.log((await findAssociatedTokenPda({owner,mint,tokenProgram:"TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb"}))[0]);'`
    #[test]
    fn usdc_ata_matches_known_vector() {
        let owner = Address::from_str_const("2wKupLR9q6wXYppw8Gr2NvWxKBUqm4PPJKkQfoxHDBg4");
        let mint = Address::from_str_const("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v");
        let ata = associated_token_address(&owner, &mint, &TOKEN_PROGRAM).unwrap();
        assert_eq!(
            ata.to_string(),
            "3XZXfFJHF5ox3yPop16oqYfSWxLpkjsEuvTe2S67G2rj"
        );
        let ata2022 = associated_token_address(&owner, &mint, &TOKEN_2022_PROGRAM).unwrap();
        assert_eq!(
            ata2022.to_string(),
            "H7BrdQ48x8XkXh3UXs7pvPxxF8Z5Ej1WyBwU2ZryzTBL"
        );
    }
}
