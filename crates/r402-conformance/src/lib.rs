//! `r402-conformance` — requirement-linked tests and wire-vector replay
//! for r402 (`publish = false`).
//!
//! `requirements/in-scope.json` is the current implementation slice of the
//! research dossier's normative catalogue (every `CORE-*`, `HTTP-*` and
//! `FAC-*` entry plus the exact-EVM, exact-SVM, generic-upto and upto-EVM
//! slices selected by `vendor.py`), vendored with its upstream commit.
//! `requirements/ids.lock` gives every entry a persistent requirement ID:
//! re-vendoring against a new upstream pin matches requirements by the
//! hash of their whitespace-normalised quote, so renumbered-but-unchanged
//! entries keep their IDs, changed text retires the old ID and allocates
//! a fresh one (numbers are never reused), and entries absent at the pin
//! retire as `removed` or `out-of-scope`.
//! Tests anywhere in the workspace link to an entry with a `/// req: <ID>`
//! line above `#[test]`; `waivers.toml` records the entries that are a
//! real ambiguity of the specification or belong to a later stage.
//! `cargo run -p r402-conformance --bin reqcheck` fails when an enforced
//! entry (MUST, SHOULD, REQUIRED or implied) has neither, when a `req:` id
//! or waiver cites an ID unknown or retired in the lock (printing the
//! retirement reason and the replacement candidates by source range), and
//! when a waiver is stale.
//!
//! `vectors/` holds verbatim copies of every dossier wire-vector file with
//! their provenance, and `vectors/verdicts.json` states for each vector how
//! `tests/vectors.rs` replays it. Vectors that are not core messages
//! (scheme payloads, transport envelopes, protocol v1) are listed there as
//! excluded with the stage that replays them; none is skipped silently.
//!
//! Vectors whose upstream verdict is disputed (the dossier marks the
//! example inconsistent) or that this implementation judges differently:
//!
//! <!-- disputed:start -->
//! | Vector | Upstream flag | Verdict chosen | Why |
//! |---|---|---|---|
//! | `GO-0011` | valid | reject (`invalid_payload`) | accepted carries only scheme+network; r402 wire decode requires complete PaymentRequirements |
//! | `GO-0012` | valid | reject (`invalid_payload`) | no resource and incomplete accepts entries; r402 wire decode requires a complete PaymentRequired |
//! | `GO-0014` | invalid | evm_outcome | reference-only code; r402-evm uses the spec spelling invalid_exact_evm_payload_authorization_value_mismatch |
//! | `GO-0015` | invalid | evm_outcome | reference-only code; r402-evm uses the spec spelling invalid_exact_evm_payload_authorization_value_mismatch |
//! | `GO-0017` | invalid | evm_outcome | TypeScript reference spelling; r402-evm emits the spec spelling invalid_exact_evm_payload_signature |
//! | `GO-0024` | invalid | code `invalid_exact_svm_payload_amount_mismatch` | invalid_exact_solana_payload_amount_mismatch -> invalid_exact_svm_payload_amount_mismatch: Go spelling of the invalid_exact_svm_ prefix (scheme_exact_svm.md §3.1) |
//! | `GO-0025` | invalid | code `invalid_exact_svm_fee_payer_mismatch` | invalid_exact_solana_fee_payer_mismatch -> invalid_exact_svm_fee_payer_mismatch: Go spelling of the invalid_exact_svm_ prefix (scheme_exact_svm.md §3.1) |
//! | `GO-0026` | invalid | accept | invalid_exact_solana_payload_transaction_instructions_compute_limit_instruction_too_high -> invalid_exact_svm_payload_transaction_instructions_compute_limit_instruction_too_high: Go spelling of the invalid_exact_svm_ prefix (scheme_exact_svm.md §3.1) |
//! | `GO-0027` | invalid | accept | invalid_exact_solana_payload_transaction_instructions_compute_limit_instruction_too_high -> invalid_exact_svm_payload_transaction_instructions_compute_limit_instruction_too_high: Go spelling of the invalid_exact_svm_ prefix (scheme_exact_svm.md §3.1) |
//! | `GO-0034` | invalid | accept | invalid_exact_solana_payload_memo_mismatch -> invalid_exact_svm_payload_memo_mismatch: Go spelling of the invalid_exact_svm_ prefix (scheme_exact_svm.md §3.1) |
//! | `GO-0035` | invalid | accept | invalid_exact_solana_payload_transaction_size_exceeded -> invalid_exact_svm_payload_transaction_size_exceeded: Go spelling of the invalid_exact_svm_ prefix (scheme_exact_svm.md §3.1) |
//! | `GO-0037` | invalid | accept | invalid_exact_solana_fee_payer_mismatch -> invalid_exact_svm_fee_payer_mismatch: Go spelling of the invalid_exact_svm_ prefix (scheme_exact_svm.md §3.1) |
//! | `GO-0038` | invalid | accept | invalid_exact_solana_payload_excessive_signers -> invalid_exact_svm_payload_excessive_signers: Go spelling of the invalid_exact_svm_ prefix (scheme_exact_svm.md §3.1) |
//! | `GO-0039` | invalid | accept | invalid_exact_solana_payload_transaction_instructions_order -> invalid_exact_svm_payload_transaction_instructions_order: Go spelling of the invalid_exact_svm_ prefix (scheme_exact_svm.md §3.1) |
//! | `GO-0040` | invalid | accept | invalid_exact_solana_payload_unknown_instruction -> invalid_exact_svm_payload_unknown_instruction: Go spelling of the invalid_exact_svm_ prefix (scheme_exact_svm.md §3.1) |
//! | `GO-0041` | invalid | accept | invalid_exact_solana_payload_amount_mismatch -> invalid_exact_svm_payload_amount_mismatch: Go spelling of the invalid_exact_svm_ prefix (scheme_exact_svm.md §3.1) |
//! | `GO-0047` | invalid | evm_outcome | reference-only code; r402-evm uses the core unsupported_scheme rejection |
//! | `GO-0048` | invalid | evm_outcome | reference-only code; r402-evm uses the core invalid_network rejection |
//! | `PY-0006` | invalid | evm_outcome | reference-only code; r402-evm uses the spec spelling invalid_exact_evm_payload_authorization_value_mismatch |
//! | `PY-0010` | valid | reject (`invalid_payload`) | no resource; r402 wire decode requires a complete PaymentRequired |
//! | `PY-0016` | invalid | evm_outcome | reference-only simulation diagnostic; r402-evm detects the wrong EIP-712 domain through signature verification or the generic simulation-failure code |
//! | `PY-0017` | invalid | evm_outcome | reference-only simulation diagnostic; r402-evm detects the wrong EIP-712 domain through signature verification or the generic simulation-failure code |
//! | `PY-0022` | invalid | evm_outcome | reference-only simulation diagnostic; r402-evm uses the core insufficient_funds rejection |
//! | `PY-0025` | invalid | evm_outcome | reference-only malformed-payload spelling; r402-evm uses the core invalid_payload rejection |
//! | `PY-0034` | invalid | code `invalid_exact_svm_transaction_failed` | transaction_failed -> invalid_exact_svm_transaction_failed: Python spelling |
//! | `PY-0041` | invalid | accept | invalid_exact_svm_payload_unknown_optional_instruction -> invalid_exact_svm_payload_unknown_instruction: deprecated positional TypeScript code (errors.ts: no longer returned); identity classification answers unknown_instruction |
//! | `PY-0047` | invalid | accept | invalid_exact_svm_smart_wallet_fee_payer_not_isolated -> invalid_exact_svm_payload_transaction_fee_payer_transferring_funds: Python's static split path emits the Path 2 code; r402 Path 1 uses the Path 1 isolation code |
//! | `PY-0048` | invalid | accept | transaction_simulation_failed -> invalid_exact_svm_transaction_simulation_failed: Python spelling |
//! | `PY-0052` | invalid | evm_outcome | reference-only code; r402-evm uses the core unsupported_scheme rejection |
//! | `PY-0053` | invalid | evm_outcome | reference-only code; r402-evm uses the core invalid_network rejection |
//! | `TS-0001` | valid | reject (`invalid_payment_requirements`) | protocol v1 shape; v1 is a non-goal |
//! | `TS-0005` | valid | reject (`invalid_x402_version`) | protocol v1 shape; v1 is a non-goal |
//! | `TS-0008` | valid | reject (`invalid_payload`) | protocol v1 shape; v1 is a non-goal |
//! | `TS-0010` | valid | reject (`invalid_x402_version`) | protocol v1 shape; v1 is a non-goal |
//! | `TS-0012` | valid | reject (`invalid_payment_requirements`) | protocol v1 shape; v1 is a non-goal |
//! | `TS-0014` | valid | reject (`invalid_x402_version`) | protocol v1 shape; v1 is a non-goal |
//! | `TS-0016` | valid | reject (`invalid_x402_version`) | protocol v1 shape; v1 is a non-goal |
//! | `TS-0040` | valid | reject (`invalid_payment_requirements`) | protocol v1 shape; v1 is a non-goal |
//! | `TS-0043` | valid | reject (`invalid_x402_version`) | protocol v1 shape; v1 is a non-goal |
//! | `TS-0046` | valid | reject (`invalid_x402_version`) | protocol v1 shape; v1 is a non-goal |
//! | `TS-0054` | invalid | reject (`unsupported_scheme`) | core check_accepted catches the accepted/requirements scheme mismatch and answers unsupported_scheme (open question Q3); TypeScript names it invalid_exact_svm_unsupported_scheme |
//! | `TS-0057` | invalid | reject (`invalid_exact_svm_payload_transaction_could_not_be_decoded`) | the fixture's feePayer and payTo placeholders are not Solana addresses; the replay substitutes the facilitator's own fee payer and a valid payTo so the transaction-decoding failure the upstream test asserts is reached (upstream asserts a prefix: invalid_exact_svm_payload_transaction*) |
//! | `TS-0067` | invalid | evm_outcome | reference-only code; r402-evm uses the core invalid_network rejection |
//! | `TS-0074` | invalid | evm_outcome | reference-only terminal signer code; r402-evm uses invalid_transaction_state for mined reverts and simulation-specific codes before broadcast |
//! | `TS-0077` | invalid | evm_outcome | TypeScript reference spelling; r402-evm emits the spec spelling invalid_exact_evm_payload_signature |
//! | `TS-0081` | invalid | evm_outcome | TypeScript reference spelling; r402-evm emits the spec spelling invalid_exact_evm_payload_signature |
//! | `TS-0082` | invalid | evm_outcome | reference-only code; r402-evm uses the core unsupported_scheme rejection |
//! | `TS-0083` | invalid | evm_outcome | reference-only code; r402-evm uses the core invalid_network rejection |
//! | `TS-0091` | invalid | accept | invalid_exact_svm_network_mismatch -> invalid_payment_requirements: core check_accepted answers invalid_payment_requirements for an accepted/requirements network mismatch (Q5) |
//! | `TS-0111` | invalid | evm_outcome | TypeScript reference spelling; r402-evm emits the spec spelling invalid_exact_evm_payload_signature |
//! | `TS-0112` | invalid | evm_outcome | reference-only terminal signer code; r402-evm uses invalid_transaction_state for mined reverts and simulation-specific codes before broadcast |
//! | `TS-0113` | invalid | evm_outcome | TypeScript reference spelling; r402-evm emits the spec spelling invalid_exact_evm_payload_signature |
//! | `TS-0114` | invalid | evm_outcome | reference-only terminal signer code; r402-evm uses invalid_transaction_state for mined reverts and simulation-specific codes before broadcast |
//! | `TS-0116` | invalid | evm_outcome | reference-only terminal signer code; r402-evm uses invalid_transaction_state for mined reverts and simulation-specific codes before broadcast |
//! | `TS-0117` | invalid | evm_outcome | reference-only terminal signer code; r402-evm uses invalid_transaction_state for mined reverts and simulation-specific codes before broadcast |
//! | `TS-0118` | invalid | evm_outcome | reference-only terminal signer code; r402-evm uses invalid_transaction_state for mined reverts and simulation-specific codes before broadcast |
//! | `TS-0120` | invalid | evm_outcome | reference-only terminal signer code; r402-evm uses invalid_transaction_state for mined reverts and simulation-specific codes before broadcast |
//! | `TS-0122` | invalid | evm_outcome | reference-only terminal signer code; r402-evm uses invalid_transaction_state for mined reverts and simulation-specific codes before broadcast |
//! | `SPEC-X402-SPECIFICATION-V2-004` | inconsistent | reject (`invalid_payment_requirements`) | dossier: block is tagged json but only parses after stripping comments/trailing commas (Expecting property name enclosed in double quotes); paymentRequirements: missing core-required field `scheme` (core v2 5.1.2); paymentRequirements: missing core-required field `network` (core v2 5.1.2); paymentRequirements: missing core-required field `amount` (core v2 5.1.2); paymentRequirements: missing core-required field `asset` (core v2 5.1.2); paymentRequirements: missing core-required field `payTo` (core v2 5.1.2); paymentRequirements: missing core-required field `maxTimeoutSeconds` (core v2 5.1.2) |
//! | `SPEC-EIP2612-GAS-SPONSORING-001` | inconsistent | reject (`invalid_x402_version`) | dossier: block is tagged json but only parses after stripping comments/trailing commas (Expecting ',' delimiter); x402Version is '2', core v2 requires 2; missing required `resource` (core v2 5.1.2) |
//! | `SPEC-EIP2612-GAS-SPONSORING-002` | inconsistent | reject (`invalid_x402_version`) | dossier: x402Version is '2', core v2 requires 2; missing required `resource` (core v2 5.1.2) |
//! | `SPEC-ERC20-GAS-SPONSORING-001` | inconsistent | reject (`invalid_x402_version`) | dossier: block is tagged json but only parses after stripping comments/trailing commas (Expecting ',' delimiter); x402Version is '2', core v2 requires 2; missing required `resource` (core v2 5.1.2) |
//! | `SPEC-ERC20-GAS-SPONSORING-002` | inconsistent | reject (`invalid_x402_version`) | dossier: x402Version is '2', core v2 requires 2; missing required `resource` (core v2 5.1.2) |
//! | `SPEC-EXTENSION-AUTH-HINTS-001` | inconsistent | reject (`invalid_payload`) | dossier: placeholder or truncated header value; not decodable by design |
//! | `SPEC-EXTENSION-AUTH-HINTS-003` | inconsistent | reject (`invalid_payload`) | dossier: placeholder or truncated header value; not decodable by design |
//! | `SPEC-EXTENSION-OFFER-AND-RECEIPT-007` | inconsistent | reject (`invalid_x402_version`) | dossier: contains elided placeholder values ("0x..."/"..."); structural vector only; x402Version is 1, core v2 requires 2; missing required `resource` (core v2 5.1.2); accepts\[0\]: missing core-required field `amount` (core v2 5.1.2); accepts\[0\]: network `base` is not CAIP-2; accepts\[0\]: uses v1 field `maxAmountRequired` |
//! | `SPEC-EXTENSION-OFFER-AND-RECEIPT-009` | inconsistent | reject (`invalid_x402_version`) | dossier: x402Version is 1, core v2 requires 2; missing required `resource` (core v2 5.1.2); accepts\[0\]: missing core-required field `amount` (core v2 5.1.2); accepts\[0\]: network `base` is not CAIP-2; accepts\[0\]: uses v1 field `maxAmountRequired` |
//! | `SPEC-EXTENSION-OFFER-AND-RECEIPT-011` | valid | reject (`invalid_payload`) | protocol v1 shape; v1 is a non-goal |
//! | `SPEC-EXTENSION-OFFER-AND-RECEIPT-013` | valid | reject (`invalid_payload`) | protocol v1 shape; v1 is a non-goal |
//! | `SPEC-HTTP-MESSAGE-SIGNATURES-002` | inconsistent | reject (`invalid_payload`) | dossier: missing required `success` (core v2 5.3.2); missing required `transaction` (core v2 5.3.2); missing required `network` (core v2 5.3.2); decoded header differs from the JSON block at lines \[104, 127\]: only in header \['amount', 'asset'\], only in block \[\], different values \['extensions'\] |
//! | `SPEC-SIGN-IN-WITH-X-001` | inconsistent | reject (`invalid_x402_version`) | dossier: x402Version is '2', core v2 requires 2; missing required `resource` (core v2 5.1.2) |
//! | `SPEC-SCHEME-AUTH-CAPTURE-EVM-001` | inconsistent | reject (`invalid_payload`) | dossier: missing required `resource` (core v2 5.1.2) |
//! | `SPEC-SCHEME-AUTH-CAPTURE-EVM-002` | inconsistent | reject (`invalid_payload`) | dossier: contains elided placeholder values ("0x..."/"..."); structural vector only; accepted: missing core-required field `network` (core v2 5.1.2); accepted: missing core-required field `amount` (core v2 5.1.2); accepted: missing core-required field `asset` (core v2 5.1.2); accepted: missing core-required field `payTo` (core v2 5.1.2); accepted: missing core-required field `maxTimeoutSeconds` (core v2 5.1.2) |
//! | `SPEC-SCHEME-AUTH-CAPTURE-EVM-004` | inconsistent | reject (`invalid_payload`) | dossier: contains elided placeholder values ("0x..."/"..."); structural vector only; accepted: missing core-required field `network` (core v2 5.1.2); accepted: missing core-required field `amount` (core v2 5.1.2); accepted: missing core-required field `asset` (core v2 5.1.2); accepted: missing core-required field `payTo` (core v2 5.1.2); accepted: missing core-required field `maxTimeoutSeconds` (core v2 5.1.2) |
//! | `SPEC-SCHEME-AUTH-CAPTURE-EVM-007` | inconsistent | reject (`invalid_payload`) | dossier: contains elided placeholder values ("0x..."/"..."); structural vector only; accepted: missing core-required field `network` (core v2 5.1.2); accepted: missing core-required field `amount` (core v2 5.1.2); accepted: missing core-required field `asset` (core v2 5.1.2); accepted: missing core-required field `payTo` (core v2 5.1.2); accepted: missing core-required field `maxTimeoutSeconds` (core v2 5.1.2) |
//! | `SPEC-SCHEME-AUTH-CAPTURE-EVM-008` | inconsistent | reject (`invalid_payload`) | dossier: contains elided placeholder values ("0x..."/"..."); structural vector only; accepted: missing core-required field `network` (core v2 5.1.2); accepted: missing core-required field `amount` (core v2 5.1.2); accepted: missing core-required field `asset` (core v2 5.1.2); accepted: missing core-required field `payTo` (core v2 5.1.2); accepted: missing core-required field `maxTimeoutSeconds` (core v2 5.1.2) |
//! | `SPEC-SCHEME-AUTH-CAPTURE-EVM-009` | inconsistent | reject (`invalid_payload`) | dossier: contains elided placeholder values ("0x..."/"..."); structural vector only; accepted: missing core-required field `network` (core v2 5.1.2); accepted: missing core-required field `amount` (core v2 5.1.2); accepted: missing core-required field `asset` (core v2 5.1.2); accepted: missing core-required field `payTo` (core v2 5.1.2); accepted: missing core-required field `maxTimeoutSeconds` (core v2 5.1.2) |
//! | `SPEC-SCHEME-BATCH-SETTLEMENT-CLOUDFLARE-001` | inconsistent | reject (`invalid_payload`) | dossier: header value base64-decodes to an elided JSON fragment (contains `...`) |
//! | `SPEC-SCHEME-BATCH-SETTLEMENT-CLOUDFLARE-002` | inconsistent | reject (`invalid_payload`) | dossier: accepts\[0\]: missing core-required field `maxTimeoutSeconds` (core v2 5.1.2); accepts\[0\]: network `cloudflare:402` is not CAIP-2 |
//! | `SPEC-SCHEME-BATCH-SETTLEMENT-CLOUDFLARE-003` | inconsistent | reject (`invalid_payload`) | dossier: accepted: network `cloudflare:402` is not CAIP-2 |
//! | `SPEC-SCHEME-BATCH-SETTLEMENT-CLOUDFLARE-004` | inconsistent | reject (`invalid_payload`) | dossier: accepted: network `cloudflare:402` is not CAIP-2 |
//! | `SPEC-SCHEME-BATCH-SETTLEMENT-CLOUDFLARE-005` | valid | reject (`invalid_payload`) | network `cloudflare:402` is not CAIP-2 (open question Q8: strict CAIP-2) |
//! | `SPEC-SCHEME-BATCH-SETTLEMENT-CLOUDFLARE-006` | valid | reject (`invalid_payload`) | network `cloudflare:402` is not CAIP-2 (open question Q8: strict CAIP-2) |
//! | `SPEC-SCHEME-BATCH-SETTLEMENT-CLOUDFLARE-007` | inconsistent | reject (`invalid_payload`) | dossier: header value base64-decodes to an elided JSON fragment (contains `...`) |
//! | `SPEC-SCHEME-BATCH-SETTLEMENT-CLOUDFLARE-008` | inconsistent | reject (`invalid_payload`) | dossier: header value does not base64-decode to JSON: JSONDecodeError |
//! | `SPEC-SCHEME-BATCH-SETTLEMENT-EVM-003` | inconsistent | reject (`invalid_payload`) | dossier: contains elided placeholder values ("0x..."/"..."); structural vector only; accepted: missing core-required field `scheme` (core v2 5.1.2); accepted: missing core-required field `network` (core v2 5.1.2); accepted: missing core-required field `amount` (core v2 5.1.2); accepted: missing core-required field `asset` (core v2 5.1.2); accepted: missing core-required field `payTo` (core v2 5.1.2); accepted: missing core-required field `maxTimeoutSeconds` (core v2 5.1.2) |
//! | `SPEC-SCHEME-BATCH-SETTLEMENT-EVM-004` | inconsistent | reject (`invalid_payload`) | dossier: contains elided placeholder values ("0x..."/"..."); structural vector only; accepted: missing core-required field `scheme` (core v2 5.1.2); accepted: missing core-required field `network` (core v2 5.1.2); accepted: missing core-required field `amount` (core v2 5.1.2); accepted: missing core-required field `asset` (core v2 5.1.2); accepted: missing core-required field `payTo` (core v2 5.1.2); accepted: missing core-required field `maxTimeoutSeconds` (core v2 5.1.2) |
//! | `SPEC-SCHEME-BATCH-SETTLEMENT-EVM-016` | inconsistent | reject (`invalid_payload`) | dossier: missing required `resource` (core v2 5.1.2); accepts\[0\]: missing core-required field `network` (core v2 5.1.2); accepts\[0\]: missing core-required field `amount` (core v2 5.1.2); accepts\[0\]: missing core-required field `asset` (core v2 5.1.2); accepts\[0\]: missing core-required field `payTo` (core v2 5.1.2); accepts\[0\]: missing core-required field `maxTimeoutSeconds` (core v2 5.1.2) |
//! | `SPEC-SCHEME-BATCH-SETTLEMENT-SVM-019` | inconsistent | reject (`invalid_payload`) | dossier: missing required `resource` (core v2 5.1.2) |
//! | `SPEC-SCHEME-EXACT-ALGO-005` | inconsistent | accept | errorReason: null is read as absent (Q15, Q16), so this is a plain success |
//! | `SPEC-SCHEME-EXACT-CANTON-004` | inconsistent | reject (`invalid_payload`) | dossier: missing required `network` (core v2 5.3.2) |
//! | `SPEC-SCHEME-EXACT-HEDERA-001` | inconsistent | accept | facilitator clients parse /supported leniently: missing extensions and signers read as empty (open question Q12) |
//! | `SPEC-SCHEME-EXACT-HEDERA-005` | inconsistent | reject (`invalid_payload`) | dossier: missing required `transaction` (core v2 5.3.2) |
//! | `SPEC-SCHEME-EXACT-NEARINTENTS-004` | inconsistent | reject (`invalid_payload`) | dossier: accepted: missing core-required field `scheme` (core v2 5.1.2); accepted: missing core-required field `network` (core v2 5.1.2); accepted: missing core-required field `amount` (core v2 5.1.2); accepted: missing core-required field `asset` (core v2 5.1.2); accepted: missing core-required field `payTo` (core v2 5.1.2); accepted: missing core-required field `maxTimeoutSeconds` (core v2 5.1.2) |
//! | `SPEC-SCHEME-EXACT-NEARINTENTS-005` | inconsistent | reject (`invalid_payload`) | dossier: accepted: missing core-required field `scheme` (core v2 5.1.2); accepted: missing core-required field `network` (core v2 5.1.2); accepted: missing core-required field `amount` (core v2 5.1.2); accepted: missing core-required field `asset` (core v2 5.1.2); accepted: missing core-required field `payTo` (core v2 5.1.2); accepted: missing core-required field `maxTimeoutSeconds` (core v2 5.1.2) |
//! | `SPEC-SCHEME-EXACT-TRANSACTION-PROOF-005` | valid | reject (`invalid_payload`) | protocol v1 shape; v1 is a non-goal |
//! | `SPEC-SCHEME-EXACT-XRPL-002` | valid | reject (`invalid_payment_requirements`) | amount `10.5` is not an atomic-unit integer string (open question Q9; XRPL IOU decimals are an open point for the XRPL stage) |
//! | `SPEC-SCHEME-EXACT-XRPL-004` | inconsistent | reject (`invalid_payload`) | dossier: contains elided placeholder values ("0x..."/"..."); structural vector only; accepted: amount '10.5' is not a decimal atomic-unit string |
//! | `SPEC-SCHEME-UPTO-EVM-004` | valid | reject | the spec example violates the spec's own Permit2 wire format: permit2Authorization.nonce is a 0x-hex string while uint256 fields are decimal strings, and witness.facilitator `0xFacilitatorAddress1234567890123456789012` is not a hex address; the reference TypeScript validator rejects it for the same reasons |
//! | `SPEC-SCHEME-UPTO-SVM-003` | inconsistent | reject (`invalid_payment_requirements`) | dossier: paymentRequirements: missing core-required field `maxTimeoutSeconds` (core v2 5.1.2); paymentPayload.accepted differs from paymentRequirements in \['amount', 'asset', 'payTo'\] |
//! | `SPEC-MCP-004` | valid | accept | spec example elides accepts inside content\[0\].text; the two representations cannot be identical as printed |
//! <!-- disputed:end -->
#![forbid(unsafe_code)]
#![cfg_attr(
    test,
    allow(
        unused_crate_dependencies,
        clippy::indexing_slicing,
        clippy::assert_is_empty,
        reason = "dev-dependencies are exercised by the integration tests; unit tests index fixture tables directly"
    )
)]

pub mod reqcheck;
