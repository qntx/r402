# Justfile for the r402 workspace

# Pinned nightly for rustfmt, clippy, rustdoc JSON and cargo-fuzz
nightly := `cat .github/nightly-toolchain`

# Format Rust with nightly rustfmt and TOML with taplo
fmt:
    cargo +{{nightly}} fmt --all
    npx --yes @taplo/cli@0.7.0 fmt

# Check Rust formatting with the pinned nightly rustfmt
fmt-check:
    cargo +{{nightly}} fmt --all -- --check

# Check TOML formatting with taplo
taplo:
    npx --yes @taplo/cli@0.7.0 fmt --check

# Run clippy with the pinned nightly and the pinned stable toolchain
# (CI runs both; their lint sets differ)
lint:
    cargo +{{nightly}} clippy --workspace --all-targets --all-features -- -D warnings
    cargo clippy --workspace --all-targets --all-features -- -D warnings

# Run all tests with all features enabled
test:
    cargo test --workspace --all-features

# Check every crate with each feature in isolation
features:
    cargo hack check --each-feature --no-dev-deps --workspace

# Generate documentation with warnings denied
doc:
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features

# Run cargo-deny license, ban and advisory checks
deny:
    cargo deny check

# Build and lint r402-core for wasm32-unknown-unknown
wasm:
    cargo build -p r402-core --target wasm32-unknown-unknown
    cargo clippy -p r402-core --target wasm32-unknown-unknown -- -D warnings

# Check that every in-scope requirement has a test or a waiver
reqcheck:
    cargo run -q -p r402-conformance --bin reqcheck

# Check the workspace dependency direction rules
deps:
    python3 tools/check-deps.py

# Count panicking constructs, unsafe code and async-trait usage
census:
    python3 tools/census.py

# Verify the crate READMEs match their crate-level docs
readme:
    python3 tools/readme.py --check

# Print the public API listing of r402-core
api:
    python3 tools/public-api.py r402-core r402-evm

# Regenerate the frozen public API listing crates/r402-core/public-api.txt
api-write:
    python3 tools/public-api.py --write r402-core r402-evm

# Check the public API of r402-core against its frozen listing
api-check:
    python3 tools/public-api.py --check r402-core r402-evm

# Fuzz one target for `secs` seconds (nightly + cargo-fuzz required)
fuzz target secs='60':
    cargo +{{nightly}} fuzz run {{target}} --fuzz-dir fuzz -- -max_total_time={{secs}}

# Smoke-fuzz every target for `secs` seconds each
fuzz-smoke secs='60':
    for t in fuzz/fuzz_targets/*.rs; do \
        just fuzz "$(basename "$t" .rs)" {{secs}}; \
    done

# Run the full local gate in CI order
ci: fmt-check taplo lint test features doc deny wasm reqcheck deps census readme api-check
