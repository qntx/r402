//! Property tests for wire shapes and decoding.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "single test file")]
#![allow(
    clippy::unwrap_used,
    clippy::missing_assert_message,
    clippy::shadow_unrelated,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test assertions and builders"
)]

use base64::Engine;
use proptest::prelude::*;
use r402_svm::error::SvmErrorCode;
use r402_svm::programs::{TOKEN_2022_PROGRAM, TOKEN_PROGRAM, associated_token_address};
use r402_svm::smart_wallet::{ObservedTransfer, match_transfers};
use r402_svm::transaction::decode;
use r402_svm::wire::{ExactSvmPayload, Leg, TransactionVersions};
use serde_json::json;
use solana_address::Address;

const fn address(seed: u8) -> Address {
    Address::new_from_array([seed; 32])
}

const fn leg(owner: Address, amount: u64, primary: bool) -> Leg {
    Leg {
        owner,
        amount,
        primary,
        ata_creation_required: false,
    }
}

const fn token_program(use_2022: bool) -> Address {
    if use_2022 {
        TOKEN_2022_PROGRAM
    } else {
        TOKEN_PROGRAM
    }
}

fn transfer_to(
    program: Address,
    mint: Address,
    owner: Address,
    amount: u64,
    authority: Address,
) -> ObservedTransfer {
    ObservedTransfer {
        program,
        amount,
        mint,
        destination: associated_token_address(&owner, &mint, &program).unwrap(),
        authority,
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn payload_round_trip(transaction in "[A-Za-z0-9+/=]{0,128}") {
        let payload = ExactSvmPayload { transaction };
        let again = ExactSvmPayload::from_object(&payload.to_object()).unwrap();
        prop_assert_eq!(payload, again);
    }

    #[test]
    fn decode_never_panics(bytes in prop::collection::vec(any::<u8>(), 0..6000)) {
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        drop(decode(&encoded));
    }

    #[test]
    fn decode_never_panics_on_text(text in ".*{0,256}") {
        drop(decode(&text));
    }

    #[test]
    fn versions_round_trip(v0 in any::<bool>(), v1 in any::<bool>()) {
        prop_assume!(v0 || v1);
        let mut values = Vec::new();
        if v0 { values.push(json!(0)); }
        if v1 { values.push(json!(1)); }
        let parsed = TransactionVersions::parse(&serde_json::Value::Array(values)).unwrap();
        prop_assert_eq!(parsed.contains(0), v0);
        prop_assert_eq!(parsed.contains(1), v1);
    }

    #[test]
    fn one_transfer_never_satisfies_two_legs(
        primary_amount in any::<u64>(),
        split_amount in any::<u64>(),
        use_2022 in any::<bool>(),
        same_owner in any::<bool>(),
    ) {
        let asset = address(10);
        let authority = address(3);
        let primary_owner = address(1);
        let split_owner = if same_owner { primary_owner } else { address(2) };
        let program = token_program(use_2022);
        let primary = leg(primary_owner, primary_amount, true);
        let split = leg(split_owner, split_amount, false);
        let transfer = transfer_to(program, asset, primary_owner, primary_amount, authority);
        prop_assert!(match_transfers(&[transfer], &[primary, split], &asset).is_err());
    }

    #[test]
    fn exact_split_legs_never_overpay_or_underpay(
        primary_amount in any::<u64>(),
        split_amount in any::<u64>(),
        overpay in any::<bool>(),
        use_2022 in any::<bool>(),
    ) {
        let altered = if overpay {
            split_amount.checked_add(1)
        } else {
            split_amount.checked_sub(1)
        };
        prop_assume!(altered.is_some());
        let asset = address(10);
        let authority = address(3);
        let program = token_program(use_2022);
        let primary_owner = address(1);
        let split_owner = address(2);
        let legs = [
            leg(primary_owner, primary_amount, true),
            leg(split_owner, split_amount, false),
        ];
        let transfers = [
            transfer_to(program, asset, primary_owner, primary_amount, authority),
            transfer_to(program, asset, split_owner, altered.unwrap(), authority),
        ];
        prop_assert!(match_transfers(&transfers, &legs, &asset).is_err());
    }

    #[test]
    fn primary_overpayment_passes_only_for_the_matching_token_account(
        required in 0..1_000_000_u64,
        extra in 1..1_000_u64,
        use_2022 in any::<bool>(),
        wrong_mint in any::<bool>(),
        wrong_destination in any::<bool>(),
        wrong_token_program_pair in any::<bool>(),
    ) {
        let asset = address(10);
        let other_mint = address(11);
        let owner = address(1);
        let other_owner = address(4);
        let authority = address(3);
        let program = token_program(use_2022);
        let other_program = token_program(!use_2022);
        let destination_program = if wrong_token_program_pair {
            other_program
        } else {
            program
        };
        let destination_owner = if wrong_destination { other_owner } else { owner };
        let transfer = ObservedTransfer {
            program,
            amount: required + extra,
            mint: if wrong_mint { other_mint } else { asset },
            destination: associated_token_address(&destination_owner, &asset, &destination_program)
                .unwrap(),
            authority,
        };
        let result = match_transfers(&[transfer], &[leg(owner, required, true)], &asset);
        prop_assert_eq!(
            result.is_ok(),
            !(wrong_mint || wrong_destination || wrong_token_program_pair)
        );
    }

    #[test]
    fn duplicate_matching_transfers_never_verify(
        primary_amount in 1..1_000_000_u64,
        split_amount in 1..1_000_000_u64,
        use_2022 in any::<bool>(),
    ) {
        let asset = address(10);
        let authority = address(3);
        let program = token_program(use_2022);
        let primary_owner = address(1);
        let split_owner = address(2);
        let primary_leg = leg(primary_owner, primary_amount, true);
        let primary = transfer_to(program, asset, primary_owner, primary_amount, authority);
        let duplicate_single = match_transfers(&[primary, primary], &[primary_leg], &asset)
            .unwrap_err();
        prop_assert!(duplicate_single.is(&SvmErrorCode::SmartWalletMultipleMatchingTransfers));

        let split_leg = leg(split_owner, split_amount, false);
        let split = transfer_to(program, asset, split_owner, split_amount, authority);
        let duplicate_split = match_transfers(
            &[primary, split, split],
            &[primary_leg, split_leg],
            &asset,
        )
        .unwrap_err();
        prop_assert!(duplicate_split.is(&SvmErrorCode::SmartWalletMultipleMatchingTransfers));
    }
}
