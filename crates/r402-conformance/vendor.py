#!/usr/bin/env python3
"""Vendor the stage-0 slice of the x402 research dossier into this crate.

Usage: python3 crates/r402-conformance/vendor.py <dossier-dir>

Writes, relative to this file:

- requirements/in-scope.json: the in-scope requirement entries (verbatim
  from dossier/requirements.json) and the sources of the error-code table.
- vectors/<file>.json: verbatim copies of every dossier/wire-vectors file,
  plus vectors/provenance.json (upstream commit, sha256 of each copy).
- vectors/verdicts.json: one entry per vector stating how the replay test
  treats it (decode / header / code / extensions / excluded), the verdict
  chosen and, where it differs from the dossier's, why.
- the disputed-vector table between the markers in src/lib.rs.

Re-running against the same dossier reproduces the files byte for byte.
"""

import hashlib
import json
import re
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent

# Stage-0 scope: every CORE entry, the header-codec entries of the HTTP
# transport and the body-shape entries of the facilitator API.
HTTP_CODEC = {"HTTP-002", "HTTP-003", "HTTP-005", "HTTP-007", "HTTP-008", "HTTP-009", "HTTP-010"}
FAC_SHAPE = {"FAC-010", "FAC-016", "FAC-017", "FAC-018", "FAC-019", "FAC-020", "FAC-021",
             "FAC-023", "FAC-024", "FAC-025", "FAC-026", "FAC-027", "FAC-028", "FAC-029"}

# Codes outside core section 9 that core must know by name, with the entry
# that defines each.
EXTRA_CODES = {
    "duplicate_settlement": "SCHEME-EXACT-SVM-216",
    "permit2_allowance_required": "SCHEME-EXACT-EVM-036",
}

CORE_TYPES = {"PaymentRequired", "PaymentRequirements", "PaymentPayload", "VerifyRequest",
              "SettleRequest", "VerifyResponse", "SettleResponse", "SupportedResponse"}
HEADERS = {"PAYMENT-REQUIRED", "PAYMENT-SIGNATURE", "PAYMENT-RESPONSE", "EXTENSION-RESPONSES"}
EXCLUDED_TYPES = {
    "Unparseable": "not JSON: a documentation block with elisions or comments, not a wire message",
    "SchemePayload": "scheme-specific fragment; replayed by the mechanism crate of its scheme (stage 1 and later)",
    "Other": "scheme-specific or extension-specific object outside the core types; replayed by its owning crate (stage 1 and later)",
    "MCPEnvelope": "MCP transport envelope; replayed by r402-mcp (stage 3)",
    "A2AEnvelope": "A2A transport envelope; replayed by r402-a2a (stage 3)",
    "DiscoveryResponse": "discovery API (DISC-*), outside the stage-0 scope",
    "ExtensionPayload": "extension-specific payload; replayed by r402-extensions (stage 3)",
}

# Verdicts chosen against the dossier's flag, each with its reason.
ACCEPT_OVERRIDES = {
    "SPEC-SCHEME-EXACT-HEDERA-001": "facilitator clients parse /supported leniently: missing extensions and signers read as empty (open question Q12)",
    "SPEC-SCHEME-EXACT-ALGO-005": "errorReason: null is read as absent (Q15, Q16), so this is a plain success",
}

CORE_CODES = None


def sha256(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def section9_codes(requirements):
    codes = []
    for r in requirements:
        if r["id"].startswith("CORE-") and r["section"].endswith("9. Error Handling"):
            m = re.match(r"\*\*`([a-z0-9_]+)`\*\*", r["quote"])
            if m:
                codes.append((m.group(1), r))
    return codes


def vendor_requirements(dossier):
    data = json.loads((dossier / "requirements.json").read_text())
    reqs = data["requirements"]
    by_id = {r["id"]: r for r in reqs}
    scope = [r for r in reqs if r["id"].startswith("CORE-") or r["id"].startswith("SCHEME-EXACT-EVM-") or r["id"] in HTTP_CODEC or r["id"] in FAC_SHAPE]
    codes = [{"code": c, "requirement": r["id"], "quote": r["quote"]} for c, r in section9_codes(reqs)]
    for code, rid in EXTRA_CODES.items():
        r = by_id[rid]
        codes.append({"code": code, "requirement": rid, "quote": r["quote"]})
    out = {
        "upstream": data["upstream"],
        "source": "x402-research/dossier/requirements.json",
        "generated_by": "crates/r402-conformance/vendor.py",
        "scope": "CORE-*; SCHEME-EXACT-EVM-*; HTTP header codec entries "
        + ", ".join(sorted(HTTP_CODEC))
        + "; FAC body-shape entries " + ", ".join(sorted(FAC_SHAPE)),
        "requirements": scope,
        "error_codes": codes,
    }
    write_json(HERE / "requirements" / "in-scope.json", out)
    global CORE_CODES
    CORE_CODES = {c["code"] for c in codes} | {"invalid_scheme"}
    return out


def upstream_tree(dossier):
    """The pinned upstream checkout beside the dossier, verified by commit."""
    data = json.loads((dossier / "requirements.json").read_text())
    expected = data["upstream"]["commit"]
    tree = dossier.parent / "x402"
    import subprocess
    actual = subprocess.run(
        ["git", "-C", str(tree), "rev-parse", "HEAD"],
        check=True, capture_output=True, text=True,
    ).stdout.strip()
    if actual != expected:
        raise SystemExit(f"upstream checkout is {actual}, dossier requires {expected}")
    return tree, actual, data


def vendor_evm_codes(dossier):
    tree, commit, data = upstream_tree(dossier)
    spec = []
    for r in data["requirements"]:
        for code in re.findall(r"`(invalid_exact_evm_[a-z0-9_]+)`", r["quote"]):
            spec.append({
                "code": code,
                "requirement": r["id"],
                "quote": r["quote"],
                "source": r["source"],
            })
    rel = "typescript/packages/mechanisms/evm/src/exact/facilitator/errors.ts"
    text = (tree / rel).read_text()
    reference = [
        {"constant": name, "code": code}
        for name, code in re.findall(r"export const (\w+) = \"([^\"]+)\";", text)
    ]
    out = {
        "upstream": {"repo": data["upstream"]["repo"], "commit": commit},
        "generated_by": "crates/r402-conformance/vendor.py",
        "spec_source": "specs/x402-specification-v2.md and specs/schemes/exact/scheme_exact_evm.md",
        "reference_source": {"path": rel, "commit": commit},
        "spec_codes": spec,
        "reference_codes": reference,
    }
    write_json(HERE / "requirements" / "evm-codes.json", out)
    write_json(HERE.parent / "r402-evm" / "tests" / "data" / "evm-codes.json", out)


def vendor_evm_default_assets(dossier):
    tree, commit, data = upstream_tree(dossier)
    rel = "typescript/packages/mechanisms/evm/src/defaultAssets.ts"
    text = (tree / rel).read_text()
    entries = []
    network_re = re.compile(r'"(eip155:(\d+))":\s*\[\s*\{(.*?)\}', re.DOTALL)
    field_re = {
        "asset": re.compile(r'asset:\s*"([^"]+)"'),
        "name": re.compile(r'name:\s*"([^"]+)"'),
        "version": re.compile(r'version:\s*"([^"]+)"'),
        "decimals": re.compile(r'decimals:\s*(\d+)'),
        "symbol": re.compile(r'symbol:\s*"([^"]+)"'),
        "assetTransferMethod": re.compile(r'assetTransferMethod:\s*"([^"]+)"'),
        "supportsEip2612": re.compile(r'supportsEip2612:\s*(true|false)'),
    }
    for match in network_re.finditer(text):
        network, chain, body = match.groups()
        fields = {}
        for key, pattern in field_re.items():
            found = pattern.search(body)
            if found:
                raw = found.group(1)
                if key in {"asset", "name", "version", "symbol", "assetTransferMethod"}:
                    raw = json.loads("\"" + raw + "\"")
                fields[key] = raw
        required = ["asset", "name", "version", "decimals", "symbol"]
        if any(key not in fields for key in required):
            raise SystemExit(f"could not parse index-0 default asset for {network}")
        entries.append({
            "network": network,
            "chainId": int(chain),
            "asset": fields["asset"],
            "name": fields["name"],
            "version": fields["version"],
            "decimals": int(fields["decimals"]),
            "symbol": fields["symbol"],
            "assetTransferMethod": fields.get("assetTransferMethod", "eip3009"),
            "supportsEip2612": fields.get("supportsEip2612") == "true",
        })
    if not entries:
        raise SystemExit("parsed no default-asset networks")
    out = {
        "upstream": {"repo": data["upstream"]["repo"], "commit": commit},
        "generated_by": "crates/r402-conformance/vendor.py",
        "source": {"path": rel, "commit": commit, "selection": "index-0 entry per network"},
        "networks": entries,
    }
    write_json(HERE.parent / "r402-evm" / "tests" / "data" / "default-assets.json", out)


def write_json(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=1, ensure_ascii=False) + "\n")


def version_code(obj):
    if not isinstance(obj, dict):
        return None
    paths = [["x402Version"], ["paymentPayload", "x402Version"]]
    for path in paths:
        v = obj
        for key in path:
            v = v.get(key) if isinstance(v, dict) else None
        if v is not None and not (isinstance(v, int) and not isinstance(v, bool) and v == 2):
            return "invalid_x402_version"
    return None


def malformed_code(kind, obj):
    if len(json.dumps(obj, separators=(",", ":"))) > 256 * 1024:
        return "invalid_payload"
    code = version_code(obj)
    if code:
        return code
    if kind == "PaymentRequirements":
        return "invalid_payment_requirements"
    if kind in ("VerifyRequest", "SettleRequest") and isinstance(obj, dict):
        req = obj.get("paymentRequirements")
        if not looks_like_requirements(req):
            return "invalid_payment_requirements"
    return "invalid_payload"


def looks_like_requirements(r):
    caip2 = re.compile(r"^[-a-z0-9]{3,8}:[-_a-zA-Z0-9]{1,32}$")
    return (isinstance(r, dict)
            and all(isinstance(r.get(k), str) and r.get(k) for k in ("scheme", "asset", "payTo"))
            and isinstance(r.get("network"), str) and caip2.match(r["network"])
            and isinstance(r.get("amount"), str) and re.fullmatch(r"[0-9]{1,78}", r["amount"])
            and isinstance(r.get("maxTimeoutSeconds"), int) and r["maxTimeoutSeconds"] >= 1)


def classify(v, origin):
    vid, vtype = v["id"], v["type"]
    base, _, header = vtype.partition(":")
    entry = {"id": vid, "file": origin}
    if vid == "SPEC-SCHEME-EXACT-EVM-001":
        return {**entry, "kind": "evm_payload", "expect": "accept", "upstream": v["valid"]}
    if vid == "SPEC-SCHEME-EXACT-EVM-002":
        return {**entry, "kind": "excluded",
                "reason": "invalid JSON in the spec block: an inline `//` comment inside permit2Authorization and a missing comma after the accepted object; the hand-repaired copy is replayed in r402-evm"}
    if vid == "SPEC-SCHEME-EXACT-EVM-003":
        return {**entry, "kind": "excluded",
                "reason": "ERC-7710 exact-EVM example; ERC-7710 is not shipped in the reference facilitator (dossier Q20) and the payload contains elided placeholder values"}
    notes = v.get("notes")
    notes = "; ".join(notes) if isinstance(notes, list) else (notes or "")
    if base in EXCLUDED_TYPES:
        return {**entry, "kind": "excluded", "reason": EXCLUDED_TYPES[base]}
    if base == "HTTPHeader":
        name = header.upper()
        if name not in HEADERS:
            return {**entry, "kind": "excluded", "reason": f"{header} is a protocol v1 header; v1 is a non-goal"}
        upstream = v["valid"]
        if upstream is None:
            return {**entry, "kind": "header", "header": name, "expect": "reject", "code": "invalid_payload",
                    "upstream": None, "disputed": f"dossier: {notes}"}
        decoded = v.get("json")
        if upstream and is_v1(decoded_header(v)):
            return {**entry, "kind": "header", "header": name, "expect": "reject", "code": "invalid_x402_version",
                    "upstream": True, "differs": "protocol v1 value; v1 is a non-goal"}
        reason = core_rule(decoded_header(v)) if upstream else None
        if reason:
            return {**entry, "kind": "header", "header": name, "expect": "reject", "code": "invalid_payload",
                    "upstream": True, "differs": reason}
        expect = "accept" if upstream else "reject"
        out = {**entry, "kind": "header", "header": name, "expect": expect, "upstream": upstream}
        if expect == "reject":
            out["code"] = "invalid_payload"
        if decoded is not None and v.get("decoded_matches_block"):
            out["roundtrip"] = True
        return out
    if base == "ExtensionsObject":
        return {**entry, "kind": "extensions", "expect": "accept" if v["valid"] is not False else "reject", "upstream": v["valid"]}
    if base not in CORE_TYPES:
        return {**entry, "kind": "excluded", "reason": f"type {vtype} is not a core wire type"}
    obj = v.get("json")
    kind = "PaymentRequest" if base in ("VerifyRequest", "SettleRequest") else base
    upstream = v["valid"]
    if origin != "spec-examples.json" and base in ("VerifyResponse", "SettleResponse"):
        return outcome(entry, base, obj, v)
    if upstream is None:
        if vid in ACCEPT_OVERRIDES:
            return {**entry, "kind": "decode", "type": kind, "expect": "accept", "upstream": None,
                    "disputed": ACCEPT_OVERRIDES[vid]}
        return {**entry, "kind": "decode", "type": kind, "expect": "reject", "code": malformed_code(base, obj),
                "upstream": None, "disputed": f"dossier: {notes}"}
    if upstream and is_v1(obj):
        return {**entry, "kind": "decode", "type": kind, "expect": "reject", "code": malformed_code(base, obj),
                "upstream": True, "differs": "protocol v1 shape; v1 is a non-goal"}
    if upstream is False and "V1 should return false for V2" in (v.get("test_name") or ""):
        return {**entry, "kind": "decode", "type": kind, "expect": "accept", "upstream": False,
                "note": "the upstream test asserts that this v2 value is not a v1 value; as a v2 message it is valid"}
    if upstream is False and "/mechanisms/" in v["provenance"]["file"] and core_rule(obj):
        return {**entry, "kind": "decode", "type": kind, "expect": "reject", "code": malformed_code(base, obj),
                "upstream": False, "note": "rejected upstream by the mechanism; core already rejects the message: " + core_rule(obj)}
    if upstream is False and "/mechanisms/" in v["provenance"]["file"]:
        return {**entry, "kind": "decode", "type": kind, "expect": "accept", "upstream": False,
                "note": "mechanism-level rejection of a well-formed message; the rejection is replayed by the mechanism crate (stage 1 and later)"}
    reason = core_rule(obj) if upstream else None
    if reason:
        return {**entry, "kind": "decode", "type": kind, "expect": "reject", "code": malformed_code(base, obj),
                "upstream": True, "differs": reason}
    out = {**entry, "kind": "decode", "type": kind, "expect": "accept" if upstream else "reject", "upstream": upstream}
    if not upstream:
        out["code"] = malformed_code(base, obj)
    return out


def walk(obj):
    yield obj
    if isinstance(obj, dict):
        for value in obj.values():
            yield from walk(value)
    elif isinstance(obj, list):
        for value in obj:
            yield from walk(value)


def core_rule(obj):
    """The core rule an upstream-valid example breaks, if any."""
    caip2 = re.compile(r"^[-a-z0-9]{3,8}:[-_a-zA-Z0-9]{1,32}$")
    for node in walk(obj):
        if not isinstance(node, dict):
            continue
        network = node.get("network")
        if isinstance(network, str) and not caip2.match(network):
            return f"network `{network}` is not CAIP-2 (open question Q8: strict CAIP-2)"
        resource = node.get("resource")
        if isinstance(resource, dict) and resource.get("url") == "":
            return "resource.url is empty; core requires a non-empty URL, as the TypeScript schema does"
        amount = node.get("amount")
        if "scheme" in node and isinstance(amount, str) and not re.fullmatch(r"[0-9]+", amount):
            return f"amount `{amount}` is not an atomic-unit integer string (open question Q9; XRPL IOU decimals are an open point for the XRPL stage)"
    return None


def decoded_header(v):
    import base64
    try:
        return json.loads(base64.b64decode(v["header"]["value"]))
    except Exception:
        return None


def is_v1(obj):
    if not isinstance(obj, dict):
        return False
    if obj.get("x402Version") == 1:
        return True
    return "maxAmountRequired" in json.dumps(obj) or (isinstance(obj.get("network"), str) and ":" not in obj["network"])


def outcome(entry, base, obj, v):
    flag = "isValid" if base == "VerifyResponse" else "success"
    reason_field = "invalidReason" if base == "VerifyResponse" else "errorReason"
    complete = base == "VerifyResponse" or ("transaction" in obj and "network" in obj)
    code = v.get("expected_error")
    provenance_file = v.get("provenance", {}).get("file", "")
    exact_evm = ("/mechanisms/evm/exact/" in provenance_file
                 or "/mechanisms/evm/test/unit/exact/" in provenance_file
                 or provenance_file == "python/x402/tests/unit/mechanisms/evm/test_facilitator.py")
    if exact_evm and isinstance(code, str) and (code.startswith("eip2612_") or code.startswith("erc20_")):
        return {**entry, "kind": "excluded",
                "reason": f"gas-sponsoring extension code `{code}`; extensions are replayed by r402-extensions (stage 3)"}
    if exact_evm:
        out = {**entry, "kind": "evm_outcome", "type": base, "outcome": v["valid"],
               "upstream": v["valid"], "note": "exact-EVM SDK outcome assertion replayed as an outcome fragment"}
        if code is not None:
            if obj.get(reason_field) != code:
                return {**entry, "kind": "excluded", "reason": "assertion fragment whose reason field differs from expected_error"}
            out["scheme_code"] = code
            divergences = {
                "invalid_exact_evm_signature": "TypeScript reference spelling; r402-evm emits the spec spelling invalid_exact_evm_payload_signature",
                "invalid_exact_evm_required_amount": "reference-only code; r402-evm uses the spec spelling invalid_exact_evm_payload_authorization_value_mismatch",
                "invalid_exact_evm_transaction_failed": "reference-only terminal signer code; r402-evm uses invalid_transaction_state for mined reverts and simulation-specific codes before broadcast",
                "invalid_exact_evm_scheme": "reference-only code; r402-evm uses the core unsupported_scheme rejection",
                "invalid_exact_evm_network_mismatch": "reference-only code; r402-evm uses the core invalid_network rejection",
                "invalid_exact_evm_payload": "reference-only malformed-payload spelling; r402-evm uses the core invalid_payload rejection",
                "invalid_exact_evm_token_name_mismatch": "reference-only simulation diagnostic; r402-evm detects the wrong EIP-712 domain through signature verification or the generic simulation-failure code",
                "invalid_exact_evm_token_version_mismatch": "reference-only simulation diagnostic; r402-evm detects the wrong EIP-712 domain through signature verification or the generic simulation-failure code",
                "invalid_exact_evm_insufficient_balance": "reference-only simulation diagnostic; r402-evm uses the core insufficient_funds rejection",
            }
            if code in divergences:
                out["differs"] = divergences[code]
        return out
    out = {**entry, "kind": "code" if not complete else "decode", "type": base, "outcome": v["valid"],
           "upstream": v["valid"], "note": "SDK outcome assertion: valid is the payment outcome, the message itself is well formed"}
    if complete:
        out["expect"] = "accept"
    if v.get("materialized") is False or any(isinstance(x, str) and x.startswith("<dynamic") for x in obj.values()):
        out["note"] += "; dynamic placeholder values are opaque strings"
    if code is not None:
        if obj.get(reason_field) != code:
            return {**entry, "kind": "excluded", "reason": "assertion fragment whose reason field differs from expected_error"}
        if code not in CORE_CODES:
            if not complete:
                return {**entry, "kind": "excluded",
                        "reason": f"scheme-defined code `{code}` in an assertion fragment; replayed by the mechanism crate (stage 1 and later)"}
            out["scheme_code"] = code
        else:
            out["code"] = code
    elif not complete:
        return {**entry, "kind": "excluded",
                "reason": "assertion fragment without the required transaction and network; the full response is the mechanism's (stage 1)"}
    return out


def vendor_vectors(dossier):
    src = dossier / "wire-vectors"
    files = sorted(p.name for p in src.glob("*.json"))
    provenance = {"upstream": None, "source": "x402-research/dossier/wire-vectors", "files": {}}
    verdicts = []
    for name in files:
        text = (src / name).read_text()
        (HERE / "vectors" / name).write_text(text)
        data = json.loads(text)
        provenance["upstream"] = data.get("upstream", provenance["upstream"])
        provenance["files"][name] = {"sha256": sha256(src / name), "vectors": len(data["vectors"])}
        verdicts += [classify(v, name) for v in data["vectors"]]
    write_json(HERE / "vectors" / "provenance.json", provenance)
    write_json(HERE / "vectors" / "verdicts.json", verdicts)
    return verdicts


def disputed_table(verdicts):
    rows = ["| Vector | Upstream flag | Verdict chosen | Why |", "|---|---|---|---|"]
    for v in verdicts:
        why = v.get("disputed") or v.get("differs")
        if not why:
            continue
        verdict = v.get("expect", v["kind"]) + (f" (`{v['code']}`)" if v.get("code") else "")
        flag = {True: "valid", False: "invalid", None: "inconsistent"}[v.get("upstream")]
        why = why.replace("|", "\\|").replace("\n", " ").replace("[", "\\[").replace("]", "\\]")
        rows.append(f"| `{v['id']}` | {flag} | {verdict} | {why} |")
    return rows


def write_table(verdicts):
    lib = HERE / "src" / "lib.rs"
    text = lib.read_text()
    start, end = "//! <!-- disputed:start -->\n", "//! <!-- disputed:end -->\n"
    head, _, rest = text.partition(start)
    _, _, tail = rest.partition(end)
    body = "".join("//! " + row + "\n" for row in disputed_table(verdicts))
    lib.write_text(head + start + body + end + tail)


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    dossier = Path(sys.argv[1]).resolve()
    vendor_requirements(dossier)
    verdicts = vendor_vectors(dossier)
    write_table(verdicts)
    vendor_evm_codes(dossier)
    vendor_evm_default_assets(dossier)
    kinds = {}
    for v in verdicts:
        kinds[v["kind"]] = kinds.get(v["kind"], 0) + 1
    print(f"vectors: {len(verdicts)} {kinds}")


if __name__ == "__main__":
    main()
