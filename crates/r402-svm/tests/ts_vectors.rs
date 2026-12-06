//! Offline replay of payment payloads produced by the TypeScript x402 client.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "single test file")]
#![allow(
    clippy::unwrap_used,
    clippy::missing_assert_message,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test assertions and fixed mint layouts"
)]

mod common;

use std::str::FromStr;
use std::sync::Arc;

use common::FakeProvider;
use r402_core::version::X402Version;
use r402_core::wire::{PaymentPayload, PaymentRequest, PaymentRequirements};
use r402_svm::inspect::inspect;
use r402_svm::networks::SOLANA_DEVNET;
use r402_svm::provider::{Account, LatestBlockhash, Provider};
use r402_svm::transaction::decode;
use r402_svm::verify::{Policy, Verifier};
use r402_svm::wire::ExactSvmPayload;
use serde_json::Value;
use solana_address::Address;
use solana_hash::Hash;

fn field<'a>(case: &'a Value, key: &str) -> &'a Value {
    case.get(key).unwrap_or_else(|| panic!("missing {key}"))
}

fn string<'a>(value: &'a Value, key: &str) -> &'a str {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("missing string field {key}"))
}

/// req: SCHEME-EXACT-SVM-007
/// req: SCHEME-EXACT-SVM-009
/// req: SCHEME-EXACT-SVM-010
/// req: SCHEME-EXACT-SVM-101
#[tokio::test]
async fn typescript_client_vectors_decode_inspect_and_verify() {
    let vectors: Value = serde_json::from_str(include_str!("vectors/ts-client.json")).unwrap();
    let cases = vectors
        .get("cases")
        .and_then(Value::as_array)
        .expect("vector cases");
    assert_eq!(cases.len(), 3);

    for case in cases {
        let name = string(case, "name");
        let requirements: PaymentRequirements =
            serde_json::from_value(field(case, "requirements").clone()).unwrap();
        let payload_object = field(case, "payload").as_object().unwrap().clone();
        let buyer = Address::from_str(string(case, "buyer")).unwrap();
        let fee_payer = Address::from_str(string(case, "feePayer")).unwrap();
        let mint = field(case, "mint");
        let mint_address = Address::from_str(string(mint, "address")).unwrap();
        let mint_program = Address::from_str(string(mint, "program")).unwrap();
        let decimals = u8::try_from(
            mint.get("decimals")
                .and_then(Value::as_u64)
                .expect("mint decimals"),
        )
        .unwrap();

        let wire_payload = ExactSvmPayload::from_object(&payload_object).unwrap();
        let decoded = decode(&wire_payload.transaction).unwrap();
        let provider = Arc::new(FakeProvider::new(LatestBlockhash {
            blockhash: Hash::new_from_array([9; 32]),
            last_valid_block_height: 100,
        }));
        let provider_trait: Arc<dyn Provider> = Arc::<FakeProvider>::clone(&provider);
        let verifier = Verifier::new(
            SOLANA_DEVNET.parse().unwrap(),
            provider_trait,
            vec![fee_payer],
            Policy::default(),
        );
        let extra = r402_svm::wire::ExactSvmExtra::parse(requirements.extra.as_ref()).unwrap();
        let terms = verifier.terms(&requirements, &extra).unwrap();
        let inspection = inspect(&decoded, &terms).unwrap();
        assert_eq!(inspection.payer, buyer, "{name}");

        let mut mint_data = vec![0_u8; 82];
        mint_data[44] = decimals;
        mint_data[45] = 1;
        provider.set_account(
            mint_address,
            Account {
                owner: mint_program,
                lamports: 1,
                data: mint_data,
            },
        );
        let request = PaymentRequest {
            x402_version: X402Version,
            payment_payload: PaymentPayload {
                x402_version: X402Version,
                resource: None,
                accepted: requirements.clone(),
                payload: payload_object,
                extensions: None,
            },
            payment_requirements: requirements,
        };
        let checked = verifier.check(&request).await.unwrap().unwrap();
        assert_eq!(checked.payer, buyer, "{name}");
    }
}
