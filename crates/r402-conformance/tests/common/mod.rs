//! Fixtures shared by the requirement-linked tests: the core specification's
//! own examples (x402-specification-v2.md §5 and §7).

#![allow(dead_code, reason = "each test binary uses a subset of the fixtures")]

use serde_json::{Value, json};

pub(crate) fn requirements() -> Value {
    json!({
        "scheme": "exact",
        "network": "eip155:84532",
        "amount": "10000",
        "asset": "0x036CbD53842c5426634e7929541eC2318f3dCF7e",
        "payTo": "0x209693Bc6afc0C5328bA36FaF03C514EF312287C",
        "maxTimeoutSeconds": 60,
        "extra": {"name": "USDC", "version": "2"}
    })
}

pub(crate) fn resource() -> Value {
    json!({
        "url": "https://api.example.com/premium-data",
        "description": "Access to premium market data",
        "mimeType": "application/json"
    })
}

pub(crate) fn payment_required() -> Value {
    json!({
        "x402Version": 2,
        "error": "PAYMENT-SIGNATURE header is required",
        "resource": resource(),
        "accepts": [requirements()],
        "extensions": {}
    })
}

pub(crate) fn payment_payload() -> Value {
    json!({
        "x402Version": 2,
        "resource": resource(),
        "accepted": requirements(),
        "payload": {
            "signature": "0x2d6a7588d6acca505cbf0d9a4a227e0c52c6c34008c8e8986a1283259764173608a2ce6496642e377d6da8dbbf5836e9bd15092f9ecab05ded3d6293af148b571c",
            "authorization": {
                "from": "0x857b06519E91e3A54538791bDbb0E22373e36b66",
                "to": "0x209693Bc6afc0C5328bA36FaF03C514EF312287C",
                "value": "10000",
                "validAfter": "1740672089",
                "validBefore": "1740672154",
                "nonce": "0xf3746613c2d920b5fdabc0856f2aeb2d4f88ee6037b8cc5d04a71a4462f13480"
            }
        },
        "extensions": {}
    })
}

pub(crate) fn payment_request() -> Value {
    json!({"x402Version": 2, "paymentPayload": payment_payload(), "paymentRequirements": requirements()})
}

pub(crate) fn settle_success() -> Value {
    json!({
        "success": true,
        "transaction": "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
        "network": "eip155:84532",
        "payer": "0x857b06519E91e3A54538791bDbb0E22373e36b66"
    })
}

pub(crate) fn supported() -> Value {
    json!({
        "kinds": [
            {"x402Version": 2, "scheme": "exact", "network": "eip155:84532"},
            {"x402Version": 2, "scheme": "exact", "network": "eip155:8453"}
        ],
        "extensions": [],
        "signers": {
            "eip155:*": ["0x1234567890abcdef1234567890abcdef12345678"],
            "solana:*": ["CKPKJWNdJEqa81x7CkZ14BVPiY6y16Sxs7owznqtWYp5"]
        }
    })
}

pub(crate) fn bytes(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_default()
}

/// `value` with the member at `path` removed.
pub(crate) fn without(mut value: Value, path: &[&str]) -> Value {
    if let Some((last, parents)) = path.split_last() {
        let mut node = &mut value;
        for key in parents {
            node = &mut node[*key];
        }
        if let Some(object) = node.as_object_mut() {
            object.remove(*last);
        }
    }
    value
}

/// `value` with the member at `path` set to `new`.
pub(crate) fn with(mut value: Value, path: &[&str], new: Value) -> Value {
    let mut node = &mut value;
    for key in path {
        node = &mut node[*key];
    }
    *node = new;
    value
}
