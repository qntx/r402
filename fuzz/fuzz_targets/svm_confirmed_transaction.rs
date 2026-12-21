//! Malformed confirmed-transaction RPC shapes must never panic the RPC client.

#![no_main]

#[path = "common/rpc.rs"]
mod rpc_common;

use base64::Engine;
use libfuzzer_sys::fuzz_target;
use serde_json::json;
use solana_address::Address;
use solana_message::VersionedMessage;

fn transaction_base64() -> Option<String> {
    let mut message = solana_message::Message::default();
    message.header.num_required_signatures = 1;
    message.account_keys.push(Address::new_from_array([1; 32]));
    let transaction = solana_transaction::versioned::VersionedTransaction::new_unsigned(
        VersionedMessage::Legacy(message),
    );
    wincode::serialize(&transaction)
        .ok()
        .map(|wire| base64::engine::general_purpose::STANDARD.encode(wire))
}

fn rpc_body(result: serde_json::Value) -> Vec<u8> {
    serde_json::to_vec(&json!({"jsonrpc":"2.0","id":1,"result":result})).unwrap_or_default()
}

fuzz_target!(|data: &[u8]| {
    rpc_common::drive_svm_rpc(data.to_vec(), true);

    let Some(encoded) = transaction_base64() else {
        return;
    };
    let mode = data.first().copied().unwrap_or(0) % 4;
    let text = String::from_utf8_lossy(data.get(1..).unwrap_or(&[])).into_owned();
    let index = data.get(1).copied().unwrap_or(0);
    let row = json!({
        "accountIndex": index,
        "mint": Address::new_from_array([2; 32]).to_string(),
        "owner": Address::new_from_array([3; 32]).to_string(),
        "programId": Address::new_from_array([4; 32]).to_string(),
        "uiTokenAmount": {"amount": text, "decimals": 6}
    });
    let meta = match mode {
        0 => json!({
            "loadedAddresses": {"writable": [], "readonly": []},
            "innerInstructions": [],
            "preTokenBalances": [row],
            "postTokenBalances": []
        }),
        1 => json!({
            "loadedAddresses": {"writable": text, "readonly": []},
            "innerInstructions": null,
            "preTokenBalances": null,
            "postTokenBalances": null
        }),
        2 => json!({
            "innerInstructions": [{"index": index, "instructions": []}],
            "preTokenBalances": [],
            "postTokenBalances": [row]
        }),
        _ => json!(text),
    };
    rpc_common::drive_svm_rpc(
        rpc_body(json!({
            "slot": 1,
            "transaction": [encoded, "base64"],
            "meta": meta
        })),
        true,
    );
});
