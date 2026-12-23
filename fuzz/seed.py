#!/usr/bin/env python3
"""Generate the seed corpora for the r402 fuzz targets.

Reads the vendored wire vectors in crates/r402-conformance/vectors/*.json
and writes seeds into fuzz/corpus/<target>/seed-<name>:

- wire targets: compact JSON of every vector whose type maps to a target;
- header_decode: header vector values prefixed with the type selector byte
  (PAYMENT-REQUIRED=0, PAYMENT-SIGNATURE=1, PAYMENT-RESPONSE=2,
  EXTENSION-RESPONSES=3, case-insensitive);
- network / amount: every distinct network / amount string found anywhere
  in vector JSON, named by sha1 prefix;
- price: a fixed list of decimal edge cases;
- wire_extension_responses: a few hand-written extension objects;
- http_seller_headers / http_buyer_headers / facilitator_bodies: valid fake-mechanism
  header and endpoint bodies;
- ledger_sqlite_row: the golden rows of every state of the SQLite ledger.

At most 60 seeds per target, chosen deterministically (sorted by id).
"""

import base64
import hashlib
import json
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
VECTORS = ROOT / "crates" / "r402-conformance" / "vectors"
CORPUS = ROOT / "fuzz" / "corpus"
CAP = 60

WIRE_TYPES = {
    "PaymentRequired": "wire_payment_required",
    "PaymentPayload": "wire_payment_payload",
    "VerifyRequest": "wire_payment_request",
    "SettleRequest": "wire_payment_request",
    "VerifyResponse": "wire_verify_response",
    "SettleResponse": "wire_settle_response",
    "SupportedResponse": "wire_supported_response",
}

HEADER_SELECTORS = {
    "payment-required": 0,
    "payment-signature": 1,
    "payment-response": 2,
    "extension-responses": 3,
}

PRICE_SEEDS = [
    "$0.01",
    "0.01",
    "10",
    "1.50",
    "0.000001",
    "340282366920938463463374607431768211455",
    "1e3",
    "$",
    ".5",
]

EXTENSION_SEEDS = ["{}", '{"bazaar":{"status":"ok"}}', '{"unknown":{"nested":[1,2,{"x":null}]}}']

EVM_EXTRA_SEEDS = [
    '{"name":"USDC","version":"2"}',
    '{"assetTransferMethod":"permit2"}',
    '{"assetTransferMethod":"unknown","name":"USDC","version":"2"}',
]

EVM_PAYLOAD_SEEDS = [
    '{"signature":"0x000000000000000000000000000000000000000000000000000000000000000100000000000000000000000000000000000000000000000000000000000000011b","authorization":{"from":"0x0000000000000000000000000000000000000000","to":"0x0000000000000000000000000000000000000000","value":"1","validAfter":"0","validBefore":"1","nonce":"0x0000000000000000000000000000000000000000000000000000000000000000"}}',
    '{"signature":"0x1234","permit2Authorization":{"permitted":{"token":"0x0000000000000000000000000000000000000000","amount":"1"},"from":"0x0000000000000000000000000000000000000000","spender":"0x0000000000000000000000000000000000000000","nonce":"0","deadline":"1","witness":{"to":"0x0000000000000000000000000000000000000000","validAfter":"0"}}}',
]

EVM_SIGNATURE_SEEDS = [
    bytes([1]) * 64 + bytes([27]),
    bytes([7]) * 64,
    bytes.fromhex("00" * 32) + bytes.fromhex("6492649264926492649264926492649264926492649264926492649264926492"),
]

VECTOR_FILES = [
    "spec-examples.json",
    "sdk-tests-go.json",
    "sdk-tests-py.json",
    "sdk-tests-ts.json",
]


def find_strings(node, key):
    found = []

    def walk(value):
        if isinstance(value, dict):
            for k, v in value.items():
                if k == key and isinstance(v, str):
                    found.append(v)
                walk(v)
        elif isinstance(value, list):
            for item in value:
                walk(item)

    walk(node)
    return found


def main():
    vectors = []
    for name in VECTOR_FILES:
        vectors.extend(json.loads((VECTORS / name).read_text())["vectors"])

    seeds = {}

    def add(target, seed_id, data):
        seeds.setdefault(target, {})[seed_id] = data

    networks = set()
    amounts = set()
    for vector in vectors:
        vid = vector.get("id", "unknown")
        doc = vector.get("json")
        vtype = vector.get("type", "")
        if doc is not None and vtype in WIRE_TYPES:
            compact = json.dumps(doc, separators=(",", ":"), ensure_ascii=False).encode()
            add(WIRE_TYPES[vtype], vid, compact)
        header = vector.get("header")
        if header and header.get("value"):
            selector = HEADER_SELECTORS.get(header["name"].lower())
            if selector is not None:
                add("header_decode", vid, bytes([selector]) + header["value"].encode())
        for node in (doc, vector.get("materialized")):
            if node is not None:
                networks.update(find_strings(node, "network"))
                amounts.update(find_strings(node, "amount"))

    for value in sorted(networks):
        digest = hashlib.sha1(value.encode()).hexdigest()[:12]
        add("network", digest, value.encode())
    for value in sorted(amounts):
        digest = hashlib.sha1(value.encode()).hexdigest()[:12]
        add("amount", digest, value.encode())
    for i, value in enumerate(PRICE_SEEDS):
        add("price", f"fixed-{i:02d}", value.encode())
    for i, value in enumerate(EXTENSION_SEEDS):
        add("wire_extension_responses", f"fixed-{i:02d}", value.encode())
    for i, value in enumerate(EVM_EXTRA_SEEDS):
        add("evm_extra", f"fixed-{i:02d}", value.encode())
    for i, value in enumerate(EVM_PAYLOAD_SEEDS):
        add("evm_payload", f"fixed-{i:02d}", value.encode())
    for i, value in enumerate(EVM_SIGNATURE_SEEDS):
        add("evm_signature", f"fixed-{i:02d}", value)

    requirements = {
        "scheme": "fake",
        "network": "fake:1",
        "amount": "1000",
        "asset": "FAKE",
        "payTo": "merchant",
        "maxTimeoutSeconds": 60,
    }
    payload = {
        "x402Version": 2,
        "accepted": requirements,
        "payload": {"nonce": "seed", "validBefore": "1800000060"},
    }
    required = {
        "x402Version": 2,
        "resource": {"url": "http://example.test/paid"},
        "accepts": [requirements],
    }
    receipt = {
        "success": True,
        "transaction": "seed-tx",
        "network": "fake:1",
        "payer": "payer",
    }
    request = {
        "x402Version": 2,
        "paymentPayload": payload,
        "paymentRequirements": requirements,
    }

    def compact(value):
        return json.dumps(value, separators=(",", ":")).encode()

    def header(value):
        return base64.b64encode(compact(value))

    for index in range(3):
        nonce = f"seed-{index}"
        payload["payload"]["nonce"] = nonce
        payload["payload"]["validBefore"] = str(1_800_000_060 + index)
        receipt["transaction"] = f"seed-tx-{index}"
        request["paymentPayload"] = payload
        add(
            "http_seller_headers",
            f"fixed-valid-signature-{index}",
            b"payment-signature\0" + header(payload) + b"\0",
        )
        add(
            "http_buyer_headers",
            f"fixed-valid-offer-receipt-{index}",
            header(required) + b"\0" + header(receipt),
        )
        add("facilitator_bodies", f"fixed-verify-valid-{index}", b"\0" + compact(request))
        add("facilitator_bodies", f"fixed-settle-valid-{index}", b"\1" + compact(request))
    key = b"seed-key"
    keyed = bytes([4, len(key)]) + key + compact(request)
    repeated = bytes([7, len(key)]) + key + compact(request)
    add("facilitator_bodies", "fixed-settle-valid-one-key", keyed)
    add("facilitator_bodies", "fixed-settle-valid-two-keys", repeated)
    add("facilitator_bodies", "fixed-supported", b"\2")
    svm_wire = [
        b"{}",
        b'{"feePayer":"11111111111111111111111111111111"}',
        b'{"transaction":""}',
        b'{"feePayer":"11111111111111111111111111111111","transactionVersions":[0],"splits":[]}',
    ]
    for i, value in enumerate(svm_wire):
        add("svm_wire", f"fixed-{i:02d}", value)
    for i, value in enumerate([b"", b"AAAA", b"____", bytes(range(64))]):
        add("svm_transaction", f"fixed-{i:02d}", value)
    lookup_seeds = [
        b"",
        bytes(55),
        bytes(56),
        bytes(57),
        bytes(56) + bytes(range(32)),
        bytes(56) + bytes(range(64)),
    ]
    for i, value in enumerate(lookup_seeds):
        add("svm_lookup_table", f"fixed-{i:02d}", value)
    inner_seeds = [
        b"\x00",
        b"\x01123",
        b"\x02other",
        b"\x03malformed",
        b"\x01\xff\xff",
        b"\x04memo",
    ]
    for i, value in enumerate(inner_seeds):
        add("svm_inner_instructions", f"fixed-{i:02d}", value)
    confirmed_seeds = [
        b"\x00\x001",
        b"\x01bad",
        b"\x02\x001",
        b"\x03junk",
    ]
    for i, value in enumerate(confirmed_seeds):
        add("svm_confirmed_transaction", f"fixed-{i:02d}", value)

    idempotency_seeds = {
        "hex-32": b"0123456789abcdef0123456789abcdef",
        "uuid": b"550e8400-e29b-41d4-a716-446655440000",
        "longest-valid": b"a" * 128,
        "too-long": b"a" * 129,
        "empty": b"",
        "space": b"a b",
        "delete": b"\x7f",
        "non-ascii": b"\x80",
    }
    for seed_id, data in idempotency_seeds.items():
        add("idempotency_key", f"fixed-{seed_id}", data)

    t0 = 1_700_000_000 * 10**9
    confirmed = '{"v":1,"result":"confirmed","amount":"1000"}'
    failed = (
        '{"v":1,"result":"failed","code":"invalid_transaction_state",'
        '"message":"execution reverted","payer":"0xpayer"}'
    )
    ledger_rows = {
        "reserved": (0, 1, t0, 0, ["golden/reserved", "A"], 1),
        "pending": (2, 3, t0, 1, ["golden/pending", "0xpending", "0xpayer"], 6),
        "confirmed": (4, 5, t0, 2, ["golden/confirmed", "request-1", "0xconfirmed", "0xpayer", confirmed], 15),
        "finalized": (8, 9, t0, 3, ["golden/finalized", "tx", failed, json.dumps({"binding": [0]*32, "evidence": [1]}, separators=(",", ":"))], 26),
        "failed": (6, 7, t0, 2, ["golden/failed", "0xfailed", failed], 10),
    }
    for seed_id, (holder, reconcile, expires, state, texts, present) in ledger_rows.items():
        data = (
            holder.to_bytes(8, "little", signed=True)
            + reconcile.to_bytes(8, "little", signed=True)
            + expires.to_bytes(8, "little", signed=True)
            + t0.to_bytes(8, "little", signed=True)
            + bytes([state, present])
            + "\0".join(texts).encode()
        )
        add("ledger_sqlite_row", f"fixed-{seed_id}", data)

    counts = {}
    for target, entries in sorted(seeds.items()):
        chosen = sorted(entries.items())[:CAP]
        directory = CORPUS / target
        directory.mkdir(parents=True, exist_ok=True)
        counts[target] = len(chosen)
        for seed_id, data in chosen:
            safe = "".join(c if c.isalnum() or c in "-_" else "_" for c in seed_id)
            (directory / f"seed-{safe}").write_bytes(data)

    for target in sorted(counts):
        print(f"{target}: {counts[target]} seeds")


if __name__ == "__main__":
    main()
