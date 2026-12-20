# Chain-test contract fixtures

The Solidity sources in `src/` are test fixtures written for this repository.
They are compiled ahead of time; chain tests read only the committed bytecode
in `artefacts/` and never require solc or forge at test time.

## Fixture toolchain and settings

- forge: v1.8.6 (`~/.foundry/bin/forge`)
- solc: `0.8.24+commit.e11b9ed9.Darwin.appleclang`
- optimizer: enabled, 200 runs
- `via_ir`: false
- `bytecode_hash`: none
- `cbor_metadata`: false

The exact rebuild command is:

```sh
crates/r402-evm/tests/contracts/rebuild.sh
```

The script runs, from `crates/r402-evm/tests/contracts/`:

```sh
"$HOME/.foundry/bin/forge" build --use 0.8.24
jq -r '.bytecode.object' "out/$contract.sol/$contract.json" > "artefacts/$contract.hex"
```

for `TestUSDC`, `TestUSDCPermit`, `TestWallet` and `TestWalletFactory`.

## Committed fixture creation-bytecode hashes

Hashes are Ethereum keccak-256 of the raw bytes decoded from each complete
hex artefact.

- `TestUSDC.hex`: `0x51793d95700215e4aa7a63c54108f6e4f69153beb57733016ce8d2247ec552b6`
- `TestUSDCPermit.hex`: `0x78b635a400415fdcbb8b3a7850e0d6c0e31e9546fb7e2aad76c1eba76855d04f`
- `TestWallet.hex`: `0x165431c7f02bb00486b013c7ee113f0aed4bd782cd6109bb17a8040f2e8d0194`
- `TestWalletFactory.hex`: `0x04201120029276882a9dd6d1dfc4f369d5cda0d0c3fcf6449bba2c5014023124`

`TestUSDC` implements the ERC-20 surface needed by settlement plus both
EIP-3009 `transferWithAuthorization` and `receiveWithAuthorization` overloads.
The `receiveWithAuthorization` overloads enforce `msg.sender == to`, matching
the caller check of production ERC-3009 tokens such as USDC. Its EIP-712 domain uses
`EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)`
with constructor-supplied name/version, and ECDSA signatures enforce low-`s`
and `v` 27/28. Contract signers are accepted through ERC-1271.

`TestUSDCPermit` is `TestUSDC` plus the EIP-2612 surface — a `nonces`
mapping, `PERMIT_TYPEHASH` and `permit()` with ecrecover, low-`s` and `v`
27/28 enforcement — and nothing else. It exists as a separate fixture so
that `TestUSDC` stays byte-identical and serves as the token that does not
implement `IERC20Permit` in negative gas-sponsoring tests.

## Canonical contract provenance

### Permit2

- Source repository: `https://github.com/Uniswap/permit2`
- Commit: `cc56ad0f3439c502c246fc5cfcc3db92bb8b7219`
- Submodules: initialized with `git submodule update --init --recursive`
- Configuration: the repository's own `foundry.toml`
- solc: `0.8.17+commit.8df45f5f.Darwin.appleclang`
- optimizer: enabled, 1,000,000 runs
- `via_ir`: true
- `bytecode_hash`: none
- Build command run in the clone: `~/.foundry/bin/forge build src/Permit2.sol --use 0.8.17`
- Artefact source: `out/Permit2.sol/Permit2.json`, `.bytecode.object`
- `Permit2.hex` keccak-256: `0xe2be1e05eedf35dacd66c65c862f8150ff9ab4b6b24b9bbe62be71b6b16cf0f8`
- CREATE2 salt: `0x0000000000000000000000000000000000000000d3af2663da51c10215000000` from `script/DeployPermit2.s.sol`
- CREATE2 deployer: `0x4e59b44847b379578588920cA78FbF26c0B4956C`, predeployed by anvil
- Canonical address asserted by the chain harness: `0x000000000022D473030F116dDEE9F6B43aC78BA3`

Only `src/Permit2.sol` is compiled because the repository's historical test
sources combine two incompatible nested forge-std versions under the current
compiler. The production source build uses the repository's own compilation
settings and produces the canonical CREATE2 address, which is the required
byte-identity check.

### Exact Permit2 proxy

- Creation-code source: upstream x402 `contracts/evm/script/data/exact-proxy-initcode.hex`
- `ExactProxy.hex` keccak-256: `0xe774d1d5a07218946ab54efe010b300481478b86861bb17d69c98a57f68a604c`
- CREATE2 salt: `0x0000000000000000000000000000000000000000000000003000000007263b0e` from upstream `contracts/evm/script/Deploy.s.sol`
- CREATE2 deployer: `0x4e59b44847b379578588920cA78FbF26c0B4956C`, predeployed by anvil
- Canonical address asserted by the chain harness: `0x402085c248EeA27D92E8b30b2C58ed07f9E20001`

### Upto Permit2 proxy

Upstream ships no pre-built initcode for `x402UptoPermit2Proxy`; the deploy
script builds it from source (`cbor_metadata = false` makes the build
deterministic). The artefact is the full CREATE2 initcode:
`abi.encodePacked(type(x402UptoPermit2Proxy).creationCode, abi.encode(permit2))`
with the canonical Permit2 address as the constructor argument.

- Source repository: upstream x402 `contracts/evm`
- Commit: `b2028c6ab75149c8baaf6bcb9195bbd74452bcdf` (the pinned upstream)
- Configuration: the repository's own `contracts/evm/foundry.toml`
  (`evm_version = "cancun"`, optimizer enabled, 200 runs, `via_ir = false`,
  `cbor_metadata = false`, `bytecode_hash = "none"`)
- solc: `0.8.28+commit.7893614a`
- Build command run in the upstream tree: `~/.foundry/bin/forge build src/x402UptoPermit2Proxy.sol --use 0.8.28`
- Artefact source: `out/x402UptoPermit2Proxy.sol/x402UptoPermit2Proxy.json`, `.bytecode.object`, plus the 32-byte ABI-encoded canonical Permit2 constructor argument
- `UptoProxy.hex` keccak-256: `0x74f7a29cbc3c55f87cdef7f7c551643189e8bb62eed9de67753aebc402b83797`
- CREATE2 salt: `0x000000000000000000000000000000000000000000000000b000000001db633d` from upstream `contracts/evm/script/Deploy.s.sol` (`UPTO_SALT`)
- CREATE2 deployer: `0x4e59b44847b379578588920cA78FbF26c0B4956C`, predeployed by anvil
- Canonical address asserted by the chain harness: `0x4020a4f3b7b90ccA423B9fabCc0CE57C6C240002`

Rebuilding at the pinned commit with the same compiler reproduces the artefact
byte for byte; the harness asserts the CREATE2 prediction equals the canonical
address before deploying, which is the required byte-identity check.

### Upto ERC-3009 proxy

`x402UptoERC3009Proxy` is stateless and has no constructor; the artefact is
the bare creation code. The upstream deploy script pins the expected initcode
hash `UPTO_ERC3009_INIT_CODE_HASH`, which the build below reproduces exactly.

- Source repository: upstream x402 `contracts/evm`
- Commit: `b2028c6ab75149c8baaf6bcb9195bbd74452bcdf` (the pinned upstream)
- Configuration: the repository's own `contracts/evm/foundry.toml`
  (`evm_version = "cancun"`, optimizer enabled, 200 runs, `via_ir = false`,
  `cbor_metadata = false`, `bytecode_hash = "none"`)
- solc: `0.8.28+commit.7893614a`
- Build command run in the upstream tree: `~/.foundry/bin/forge build src/x402UptoERC3009Proxy.sol --use 0.8.28`
- Artefact source: `out/x402UptoERC3009Proxy.sol/x402UptoERC3009Proxy.json`, `.bytecode.object` (no constructor arguments)
- `UptoERC3009Proxy.hex` keccak-256: `0x67e9be896442100f53169be97953ce811ce19bce9a97ac088d4d91580892e9b7`, equal to `UPTO_ERC3009_INIT_CODE_HASH` in upstream `contracts/evm/script/Deploy.s.sol`
- CREATE2 salt: `0x00000000000000000000000000000000000000000000000080000000107b139b` from upstream `contracts/evm/script/Deploy.s.sol` (`UPTO_ERC3009_SALT`)
- CREATE2 deployer: `0x4e59b44847b379578588920cA78FbF26c0B4956C`, predeployed by anvil
- Canonical address asserted by the chain harness: `0x4020ddd34dA855d0f7C1ab62f92C304015840006`

### Multicall3

Anvil v1.8.6 does not predeploy Multicall3 (`eth_getCode` at the canonical
address is empty). The harness therefore installs canonical runtime code with
`anvil_setCode`.

- Canonical address: `0xcA11bde05977b3631167028862bE2a173976CA11`
- Fetch RPC: `https://ethereum-rpc.publicnode.com`
- Ethereum mainnet block: `26571388`
- Fetch command: `cast code 0xcA11bde05977b3631167028862bE2a173976CA11 --rpc-url https://ethereum-rpc.publicnode.com --block 26571388`
- Verified node-reported codehash: `0xd5c15df687b16f2ff992fc8d767b4216323184a2bbc6ee2f9c398c318e770891`
- `Multicall3-runtime.hex` keccak-256: `0xd5c15df687b16f2ff992fc8d767b4216323184a2bbc6ee2f9c398c318e770891`
