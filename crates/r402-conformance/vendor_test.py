#!/usr/bin/env python3
"""Unit tests for vendor.py's persistent requirement-ID registry."""

import unittest

import vendor

OLD = "ab40a491a32de8378f86017e680190c52ebb6bfb"
NEW = "b2028c6ab75149c8baaf6bcb9195bbd74452bcdf"


def requirement(identifier, quote, file="specs/test.md", line=1):
    return {
        "id": identifier,
        "quote": quote,
        "source": {"file": file, "lines": [line, line]},
        "section": "Test",
    }


def live_entry(identifier, quote, dossier_id=None, line=1):
    return {
        "id": identifier,
        "quote_sha256": vendor.quote_sha256(quote),
        "since": OLD,
        "dossier_id": dossier_id or identifier,
        "source": {"file": "specs/test.md", "lines": [line, line]},
    }


def lock(live=None, retired=None):
    return {
        "generated_by": "crates/r402-conformance/vendor.py",
        "live": live or [],
        "retired": retired or [],
    }


class RegistryTests(unittest.TestCase):
    def migrate(self, initial, scoped, all_requirements=None):
        return vendor.migrate_registry(
            initial,
            scoped,
            scoped if all_requirements is None else all_requirements,
            NEW,
        )

    def test_unchanged_text_keeps_id(self):
        req = requirement("CORE-001", "Clients MUST pay exactly once.")
        result, assignments, allocated, retired = self.migrate(
            lock([live_entry("CORE-001", req["quote"])]),
            [req],
        )
        self.assertEqual(assignments, {"CORE-001": "CORE-001"})
        self.assertEqual(result["live"][0]["id"], "CORE-001")
        self.assertEqual(result["live"][0]["since"], OLD)
        self.assertEqual(allocated, [])
        self.assertEqual(retired, [])

    def test_renumbered_only_keeps_id(self):
        req = requirement("CORE-002", "Clients MUST pay exactly once.")
        result, assignments, allocated, retired = self.migrate(
            lock([live_entry("CORE-001", req["quote"], dossier_id="CORE-001")]),
            [req],
        )
        self.assertEqual(assignments, {"CORE-002": "CORE-001"})
        self.assertEqual(result["live"][0]["dossier_id"], "CORE-002")
        self.assertEqual(allocated, [])
        self.assertEqual(retired, [])

    def test_changed_text_retires_and_allocates(self):
        old = requirement("CORE-001", "Clients MUST skip a paymentFlow they do not recognize.")
        new = requirement(
            "CORE-001",
            "Clients MUST skip an assetTransferMethod they do not implement or a paymentFlow they do not recognize.",
        )
        result, assignments, allocated, retired = self.migrate(
            lock([live_entry("CORE-001", old["quote"])]),
            [new],
            [new],
        )
        self.assertEqual(assignments, {"CORE-001": "CORE-002"})
        self.assertEqual(allocated, ["CORE-002"])
        self.assertEqual(retired[0]["id"], "CORE-001")
        self.assertEqual(retired[0]["reason"], "text-changed")
        self.assertEqual(result["retired"][0]["retired"], NEW)

    def test_removed_text_retires_as_removed(self):
        result, assignments, allocated, retired = self.migrate(
            lock([live_entry("CORE-007", "This requirement no longer exists.")]),
            [],
            [],
        )
        self.assertEqual(assignments, {})
        self.assertEqual(allocated, [])
        self.assertEqual(retired[0]["reason"], "removed")
        self.assertEqual(result["live"], [])

    def test_retired_number_is_never_reused(self):
        retired_entry = {
            "id": "CORE-001",
            "quote_sha256": vendor.quote_sha256("The retired text."),
            "retired": OLD,
            "reason": "removed",
        }
        req = requirement("CORE-001", "A different new requirement.")
        result, assignments, allocated, _ = self.migrate(
            lock([], [retired_entry]),
            [req],
        )
        self.assertEqual(assignments, {"CORE-001": "CORE-002"})
        self.assertEqual(allocated, ["CORE-002"])
        self.assertEqual([entry["id"] for entry in result["retired"]], ["CORE-001"])

    def test_whitespace_only_change_keeps_id(self):
        old_quote = "Clients MUST\n  pay exactly   once."
        new_quote = "Clients MUST pay exactly once."
        req = requirement("CORE-001", new_quote)
        result, assignments, allocated, retired = self.migrate(
            lock([live_entry("CORE-001", old_quote)]),
            [req],
        )
        self.assertEqual(assignments, {"CORE-001": "CORE-001"})
        self.assertEqual(allocated, [])
        self.assertEqual(retired, [])
        self.assertEqual(result["live"][0]["quote_sha256"], vendor.quote_sha256(new_quote))

    def test_seeding_uses_dossier_ids(self):
        scoped = [
            requirement("SCHEME-EXACT-023", "First selected requirement.", line=23),
            requirement("SCHEME-EXACT-048", "Second selected requirement.", line=48),
        ]
        result, assignments, allocated, _ = self.migrate(lock(), scoped)
        self.assertEqual(
            assignments,
            {
                "SCHEME-EXACT-023": "SCHEME-EXACT-023",
                "SCHEME-EXACT-048": "SCHEME-EXACT-048",
            },
        )
        self.assertEqual(allocated, [])
        self.assertEqual([entry["id"] for entry in result["live"]], ["SCHEME-EXACT-023", "SCHEME-EXACT-048"])

    def test_out_of_scope_text_retires_as_out_of_scope(self):
        req = requirement("SCHEME-EXACT-001", "This text remains in the dossier outside the scope.")
        _, _, _, retired = self.migrate(
            lock([live_entry("SCHEME-EXACT-001", req["quote"])]),
            [],
            [req],
        )
        self.assertEqual(retired[0]["reason"], "out-of-scope")

    def test_upto_scope_is_generic_and_evm_only(self):
        rows = [
            requirement("SCHEME-UPTO-001", "Generic upto requirement."),
            requirement("SCHEME-UPTO-EVM-001", "EVM upto requirement."),
            requirement("SCHEME-UPTO-SVM-001", "SVM upto requirement."),
            requirement("SCHEME-UPTO-XRPL-001", "XRPL upto requirement."),
            requirement("SCHEME-UPTO-CASPER-001", "Casper upto requirement."),
        ]
        scoped = vendor.scope_requirements(rows)
        self.assertEqual(
            [r["id"] for r in scoped],
            ["SCHEME-UPTO-001", "SCHEME-UPTO-EVM-001"],
        )

    def test_typescript_upto_outcome_is_an_evm_outcome_fragment(self):
        vector = {
            "id": "TS-0082",
            "type": "VerifyResponse",
            "valid": False,
            "expected_error": "invalid_upto_evm_scheme",
            "json": {
                "isValid": False,
                "invalidReason": "invalid_upto_evm_scheme",
                "payer": "0x857b06519E91e3A54538791bDbb0E22373e36b66",
            },
            "provenance": {
                "file": "typescript/packages/mechanisms/evm/test/unit/upto/facilitator.test.ts"
            },
        }
        verdict = vendor.outcome(
            {"id": vector["id"], "file": "sdk-tests-ts.json"},
            "VerifyResponse",
            vector["json"],
            vector,
        )
        self.assertEqual(verdict["kind"], "evm_outcome")
        self.assertEqual(verdict["scheme_code"], "invalid_upto_evm_scheme")
        self.assertIn("unsupported_scheme", verdict["differs"])

    def test_identical_quotes_keep_their_order(self):
        quote = "The same sentence appears twice."
        scoped = [
            requirement("SCHEME-EXACT-EVM-009", quote, line=73),
            requirement("SCHEME-EXACT-EVM-011", quote, line=74),
        ]
        initial = lock([
            live_entry("SCHEME-EXACT-EVM-009", quote, line=72),
            live_entry("SCHEME-EXACT-EVM-011", quote, line=73),
        ])
        _, assignments, _, _ = self.migrate(initial, scoped)
        self.assertEqual(
            assignments,
            {
                "SCHEME-EXACT-EVM-009": "SCHEME-EXACT-EVM-009",
                "SCHEME-EXACT-EVM-011": "SCHEME-EXACT-EVM-011",
            },
        )


if __name__ == "__main__":
    unittest.main()
