//! Fuzz target: the shared SQL ledger's stored-row decoder never panics, and a
//! row it accepts encodes back to exactly the same columns (the stored
//! format is canonical).
//!
//! Input: holder, reconcile, expires and since as little-endian `i64`, the
//! state as one signed byte, a byte whose low five bits say which of
//! claimant, transaction, payer, outcome and context are present, then the key and
//! the present text columns separated by `0x00`.

#![no_main]

use libfuzzer_sys::fuzz_target;
use r402_ledger_sql::format::{Columns, Row};

fn int(data: &[u8], at: usize) -> Option<i64> {
    Some(i64::from_le_bytes(data.get(at..at + 8)?.try_into().ok()?))
}

fn columns(data: &[u8]) -> Option<Columns> {
    let holder = int(data, 0)?;
    let reconcile = int(data, 8)?;
    let expires = int(data, 16)?;
    let since = int(data, 24)?;
    let state = i64::from(i8::from_le_bytes([*data.get(32)?]));
    let present = *data.get(33)?;
    let text = std::str::from_utf8(data.get(34..)?).ok()?;
    let mut fields = text.split('\0');
    let key = fields.next()?.to_owned();
    let mut optional = |bit: u8| {
        if present & bit == 0 {
            None
        } else {
            fields.next().map(str::to_owned)
        }
    };
    let claimant = optional(1);
    let tx = optional(2);
    let payer = optional(4);
    let outcome = optional(8);
    Some(Columns {
        key,
        holder,
        reconcile,
        claimant,
        state,
        tx,
        payer,
        outcome,
        context: optional(16),
        expires,
        since,
    })
}

fuzz_target!(|data: &[u8]| {
    let Some(columns) = columns(data) else {
        return;
    };
    if let Ok(row) = Row::decode(&columns) {
        assert_eq!(row.encode().as_ref(), Ok(&columns));
    }
});
