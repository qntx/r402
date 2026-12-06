//! Arbitrary bytes must never panic transaction decoding or static inspection.

#![no_main]

use base64::Engine;
use libfuzzer_sys::fuzz_target;
use r402_svm::inspect::{Terms, inspect};
use r402_svm::transaction::decode;
use r402_svm::wire::Leg;
use solana_address::Address;

fuzz_target!(|data: &[u8]| {
    let encoded = base64::engine::general_purpose::STANDARD.encode(data);
    let Ok(tx) = decode(&encoded) else { return };
    let owner = Address::new_from_array([9; 32]);
    let fee_payer = Address::new_from_array([9; 32]);
    let terms = Terms {
        amount: 1,
        legs: vec![Leg { owner, amount: 1, primary: true, ata_creation_required: false }],
        asset: Address::new_from_array([8; 32]),
        memo: None,
        fee_payer: fee_payer.clone(),
        signers: vec![fee_payer],
        max_priority_fee_micro_lamports: 10_000,
        max_compute_units: 400_000,
        max_required_signatures: 4,
        max_splits: 0,
        ata_creation_sponsored: false,
        preflight: Vec::new(),
        postflight: Vec::new(),
    };
    let _ = inspect(&tx, &terms);
});
