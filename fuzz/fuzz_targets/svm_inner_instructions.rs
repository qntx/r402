//! Malformed inner-instruction RPC shapes must never panic the RPC client.

#![no_main]

#[path = "common/rpc.rs"]
mod rpc_common;

use libfuzzer_sys::fuzz_target;
use serde_json::json;
use solana_address::Address;

fn fixed(byte: u8) -> String {
    Address::new_from_array([byte; 32]).to_string()
}

fn rpc_body(result: serde_json::Value) -> Vec<u8> {
    serde_json::to_vec(&json!({"jsonrpc":"2.0","id":1,"result":result})).unwrap_or_default()
}

fuzz_target!(|data: &[u8]| {
    rpc_common::drive_svm_rpc(data.to_vec(), false);

    let mode = data.first().copied().unwrap_or(0) % 6;
    let text = String::from_utf8_lossy(data.get(1..).unwrap_or(&[])).into_owned();
    let instruction = match mode {
        0 => json!({
            "programIdIndex": 0,
            "accounts": data.iter().skip(1).take(8).copied().collect::<Vec<u8>>(),
            "data": text,
        }),
        1 => json!({
            "programId": fixed(1),
            "parsed": {
                "type": "transferChecked",
                "info": {
                    "mint": fixed(2),
                    "destination": fixed(3),
                    "authority": fixed(4),
                    "tokenAmount": {"amount": text, "decimals": 6}
                }
            }
        }),
        2 => json!({
            "programId": fixed(1),
            "parsed": {"type": text, "info": {"wallet": fixed(5)}}
        }),
        3 => json!({
            "programId": fixed(1),
            "accounts": [fixed(5), text],
            "data": text,
        }),
        4 => json!({
            "programId": fixed(1),
            "parsed": text,
        }),
        _ => json!({"unexpected": text}),
    };
    let inner_instructions =
        json!([{"index": data.first().copied().unwrap_or(0), "instructions": [instruction]}]);
    rpc_common::drive_svm_rpc(
        rpc_body(
            json!({"value":{"err":null,"unitsConsumed":1,"innerInstructions":inner_instructions}}),
        ),
        false,
    );
});
