#![allow(
    dead_code,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::missing_assert_message,
    clippy::panic,
    clippy::print_stdout,
    clippy::unwrap_used,
    reason = "test-side chain setup helpers"
)]

use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use r402_core::settle::Spawn;
use r402_core::time::{Clock, Sleeper, UnixTime};
use r402_svm::programs::{
    ATA_PROGRAM, LOOKUP_TABLE_PROGRAM, SYSTEM_PROGRAM, TOKEN_2022_PROGRAM, associated_token_address,
};
use serde_json::{Value, json};
use solana_address::Address;
use solana_hash::Hash;
use solana_keypair::{Keypair, Signer as _};
use solana_signature::Signature;
use solana_transaction::{AccountMeta, Instruction};

static BASE: std::sync::LazyLock<u16> = std::sync::LazyLock::new(|| {
    for _ in 0..64 {
        let socket = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let base = socket.local_addr().unwrap().port();
        if base <= u16::MAX - 30
            && (base + 1..=base + 30).all(|port| {
                std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
                    && std::net::UdpSocket::bind(("127.0.0.1", port)).is_ok()
            })
        {
            return base;
        }
    }
    panic!("no free validator port range");
});

pub(crate) fn rpc_url() -> &'static str {
    static URL: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| format!("http://127.0.0.1:{}", *BASE));
    &URL
}

/// The validator's network: `solana:` plus the first 32 characters of its
/// genesis hash, the CAIP-2 reference the client gate checks.
pub(crate) async fn validator_network(test_rpc: &TestRpc) -> r402_core::network::Network {
    let hash = test_rpc
        .call("getGenesisHash", json!([]))
        .await
        .expect("genesis hash");
    let text = hash.as_str().expect("genesis hash text");
    format!("solana:{}", &text[..32])
        .parse()
        .expect("validator network")
}
pub(crate) const SKIP_MESSAGE: &str = "skipped: solana-test-validator not found (set R402_SOLANA_TEST_VALIDATOR to the pinned Agave v4.4.2 binary)";

fn status_is_confirmed(status: &Value, signature: &Signature) -> bool {
    if status.is_null() {
        return false;
    }
    if let Some(error) = status.get("err").filter(|error| !error.is_null()) {
        panic!("transaction {signature} failed: {error}");
    }
    let commitment = status.get("confirmationStatus").and_then(Value::as_str);
    matches!(commitment, Some("confirmed" | "finalized"))
}

#[derive(Debug)]
pub(crate) struct TestRpc {
    http: reqwest::Client,
    url: String,
}

impl TestRpc {
    pub(crate) fn new(url: &str) -> Self {
        Self {
            http: reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("test http client"),
            url: url.to_owned(),
        }
    }

    pub(crate) async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let body = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
        let response = self
            .http
            .post(&self.url)
            .timeout(Duration::from_secs(5))
            .json(&body)
            .send()
            .await
            .map_err(|error| error.to_string())?;
        let response_body: Value = response.json().await.map_err(|error| error.to_string())?;
        if let Some(error) = response_body.get("error") {
            return Err(format!("{method}: {error}"));
        }
        response_body
            .get("result")
            .cloned()
            .ok_or_else(|| format!("{method}: missing result"))
    }

    pub(crate) async fn airdrop(&self, address: &Address, lamports: u64) {
        let result = self
            .call("requestAirdrop", json!([address.to_string(), lamports]))
            .await
            .expect("airdrop request");
        let signature = result
            .as_str()
            .expect("airdrop signature")
            .parse::<Signature>()
            .expect("parse airdrop signature");
        self.confirm(&signature).await;
    }

    pub(crate) async fn rent_exemption(&self, space: u64) -> u64 {
        self.call("getMinimumBalanceForRentExemption", json!([space]))
            .await
            .expect("rent exemption")
            .as_u64()
            .expect("rent exemption number")
    }

    pub(crate) async fn latest_blockhash_details(&self) -> (Hash, u64) {
        let value = self
            .call("getLatestBlockhash", json!([{"commitment":"confirmed"}]))
            .await
            .expect("latest blockhash");
        let blockhash = value
            .get("value")
            .and_then(|value| value.get("blockhash"))
            .and_then(Value::as_str)
            .expect("blockhash field")
            .parse()
            .expect("parse blockhash");
        let last_valid = value
            .get("value")
            .and_then(|value| value.get("lastValidBlockHeight"))
            .and_then(Value::as_u64)
            .expect("last valid block height");
        (blockhash, last_valid)
    }

    pub(crate) async fn latest_blockhash(&self) -> Hash {
        self.latest_blockhash_details().await.0
    }

    pub(crate) async fn block_height(&self, commitment: &str) -> u64 {
        self.call("getBlockHeight", json!([{"commitment":commitment}]))
            .await
            .expect("block height")
            .as_u64()
            .expect("block height number")
    }

    pub(crate) async fn confirm(&self, signature: &Signature) {
        for _ in 0..120 {
            let result = self
                .call(
                    "getSignatureStatuses",
                    json!([[signature.to_string()],{"searchTransactionHistory":true}]),
                )
                .await
                .expect("signature status");
            let status = result
                .get("value")
                .and_then(Value::as_array)
                .and_then(|statuses| statuses.first())
                .cloned()
                .unwrap_or(Value::Null);
            if status_is_confirmed(&status, signature) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        panic!("transaction {signature} was not confirmed within 30 seconds");
    }

    pub(crate) async fn send_and_confirm(
        &self,
        transaction: &solana_transaction::versioned::VersionedTransaction,
    ) -> Signature {
        let wire = wincode::serialize(transaction).expect("serialize transaction");
        let encoded = base64::engine::general_purpose::STANDARD.encode(wire);
        let result = self
            .call(
                "sendTransaction",
                json!([encoded,{"encoding":"base64","skipPreflight":false,"preflightCommitment":"confirmed"}]),
            )
            .await
            .expect("send transaction");
        let signature: Signature = result
            .as_str()
            .expect("transaction signature")
            .parse()
            .expect("parse transaction signature");
        self.confirm(&signature).await;
        signature
    }

    pub(crate) async fn token_balance(&self, account: &Address) -> u64 {
        self.call(
            "getTokenAccountBalance",
            json!([account.to_string(),{"commitment":"confirmed"}]),
        )
        .await
        .expect("token balance")
        .get("value")
        .and_then(|value| value.get("amount"))
        .and_then(Value::as_str)
        .expect("token amount")
        .parse()
        .expect("parse token amount")
    }

    pub(crate) async fn lamports(&self, account: &Address) -> u64 {
        self.call(
            "getBalance",
            json!([account.to_string(),{"commitment":"confirmed"}]),
        )
        .await
        .expect("SOL balance")
        .get("value")
        .and_then(Value::as_u64)
        .expect("SOL balance number")
    }
}

#[derive(Debug)]
struct LedgerDir {
    path: PathBuf,
}

impl LedgerDir {
    fn new() -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time before epoch")
            .as_nanos();
        let path = env::temp_dir().join(format!("r402-svm-chain-{}-{stamp}", std::process::id()));
        fs::create_dir(&path).expect("create validator ledger directory");
        Self { path }
    }
}

impl Drop for LedgerDir {
    fn drop(&mut self) {
        let _result = fs::remove_dir_all(&self.path);
    }
}

#[derive(Debug)]
pub(crate) struct Validator {
    child: Child,
    ledger: LedgerDir,
}

impl Validator {
    pub(crate) fn start() -> Option<Self> {
        let configured_binary =
            env::var_os("R402_SOLANA_TEST_VALIDATOR").filter(|value| !value.is_empty());
        let binary = configured_binary
            .as_deref()
            .unwrap_or_else(|| OsStr::new("solana-test-validator"));
        let ledger = LedgerDir::new();
        let child = Command::new(binary)
            .arg("--ledger")
            .arg(&ledger.path)
            .arg("--reset")
            .arg("--quiet")
            .arg("--bind-address")
            .arg("127.0.0.1")
            .arg("--rpc-port")
            .arg(BASE.to_string())
            .arg("--faucet-port")
            .arg((*BASE + 2).to_string())
            .arg("--gossip-port")
            .arg((*BASE + 3).to_string())
            .arg("--dynamic-port-range")
            .arg(format!("{}-{}", *BASE + 4, *BASE + 30))
            .arg("--ticks-per-slot")
            .arg("32")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn();
        match child {
            Ok(child) => Some(Self { child, ledger }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Some(configured_binary) = configured_binary {
                    panic!(
                        "R402_SOLANA_TEST_VALIDATOR is set to missing solana-test-validator binary: {}",
                        Path::new(&configured_binary).display()
                    );
                }
                None
            }
            Err(error) => panic!("cannot start solana-test-validator: {error}"),
        }
    }

    pub(crate) async fn wait_ready(&mut self, rpc: &TestRpc) {
        for _ in 0..240 {
            if let Some(status) = self.child.try_wait().expect("poll validator process") {
                panic!("solana-test-validator exited before becoming healthy: {status}");
            }
            if rpc.call("getHealth", json!([])).await.is_ok()
                && rpc
                    .call("getSlot", json!([]))
                    .await
                    .ok()
                    .and_then(|value| value.as_u64())
                    .is_some_and(|slot| slot > 0)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        panic!("solana-test-validator did not become healthy within 60 seconds");
    }
}

impl Drop for Validator {
    fn drop(&mut self) {
        let _kill = self.child.kill();
        let _wait = self.child.wait();
    }
}

pub(crate) fn create_account(
    payer: &Address,
    account: &Address,
    lamports: u64,
    space: u64,
    owner: &Address,
) -> Instruction {
    let mut data = Vec::with_capacity(52);
    data.extend_from_slice(&0_u32.to_le_bytes());
    data.extend_from_slice(&lamports.to_le_bytes());
    data.extend_from_slice(&space.to_le_bytes());
    data.extend_from_slice(owner.as_ref());
    Instruction {
        program_id: SYSTEM_PROGRAM,
        accounts: vec![
            AccountMeta::new(*payer, true),
            AccountMeta::new(*account, true),
        ],
        data,
    }
}

pub(crate) fn create_lookup_table(
    authority: &Address,
    payer: &Address,
    recent_slot: u64,
) -> (Instruction, Address) {
    let (table, bump) = Address::find_program_address(
        &[authority.as_ref(), &recent_slot.to_le_bytes()],
        &LOOKUP_TABLE_PROGRAM,
    );
    let mut data = Vec::with_capacity(13);
    data.extend_from_slice(&0_u32.to_le_bytes());
    data.extend_from_slice(&recent_slot.to_le_bytes());
    data.push(bump);
    (
        Instruction {
            program_id: LOOKUP_TABLE_PROGRAM,
            accounts: vec![
                AccountMeta::new(table, false),
                AccountMeta::new_readonly(*authority, false),
                AccountMeta::new(*payer, true),
                AccountMeta::new_readonly(SYSTEM_PROGRAM, false),
            ],
            data,
        },
        table,
    )
}

pub(crate) fn extend_lookup_table(
    table: Address,
    authority: &Address,
    payer: &Address,
    addresses: &[Address],
) -> Instruction {
    let address_count = u64::try_from(addresses.len()).expect("lookup-table address count");
    let mut data = Vec::with_capacity(12 + 32 * addresses.len());
    data.extend_from_slice(&2_u32.to_le_bytes());
    data.extend_from_slice(&address_count.to_le_bytes());
    for address in addresses {
        data.extend_from_slice(address.as_ref());
    }
    Instruction {
        program_id: LOOKUP_TABLE_PROGRAM,
        accounts: vec![
            AccountMeta::new(table, false),
            AccountMeta::new_readonly(*authority, true),
            AccountMeta::new(*payer, true),
            AccountMeta::new_readonly(SYSTEM_PROGRAM, false),
        ],
        data,
    }
}

pub(crate) fn initialize_mint2(
    mint: &Address,
    authority: &Address,
    decimals: u8,
    token_program: &Address,
) -> Instruction {
    let mut data = Vec::with_capacity(35);
    data.push(20);
    data.push(decimals);
    data.extend_from_slice(authority.as_ref());
    data.push(0);
    Instruction {
        program_id: *token_program,
        accounts: vec![AccountMeta::new(*mint, false)],
        data,
    }
}

pub(crate) fn mint_to(
    mint: &Address,
    destination: &Address,
    authority: &Address,
    amount: u64,
    token_program: &Address,
) -> Instruction {
    let mut data = Vec::with_capacity(9);
    data.push(7);
    data.extend_from_slice(&amount.to_le_bytes());
    Instruction {
        program_id: *token_program,
        accounts: vec![
            AccountMeta::new(*mint, false),
            AccountMeta::new(*destination, false),
            AccountMeta::new_readonly(*authority, true),
        ],
        data,
    }
}

pub(crate) fn initialize_transfer_fee_config(
    mint: &Address,
    authority: &Address,
    basis_points: u16,
    maximum_fee: u64,
    token_program: &Address,
) -> Instruction {
    // spl-token-2022-interface transfer_fee/instruction.rs: prefix 26,
    // Initialize subinstruction 0, COption authorities, then u16/u64 LE.
    let mut data = Vec::with_capacity(78);
    data.extend_from_slice(&[26, 0, 1]);
    data.extend_from_slice(authority.as_ref());
    data.push(1);
    data.extend_from_slice(authority.as_ref());
    data.extend_from_slice(&basis_points.to_le_bytes());
    data.extend_from_slice(&maximum_fee.to_le_bytes());
    Instruction {
        program_id: *token_program,
        accounts: vec![AccountMeta::new(*mint, false)],
        data,
    }
}

pub(crate) fn initialize_transfer_hook(
    mint: &Address,
    authority: &Address,
    hook_program: &Address,
    token_program: &Address,
) -> Instruction {
    // spl-token-2022-interface transfer_hook/instruction.rs: prefix 36,
    // Initialize subinstruction 0, then MaybeNull authority and program id.
    let mut data = Vec::with_capacity(66);
    data.extend_from_slice(&[36, 0]);
    data.extend_from_slice(authority.as_ref());
    data.extend_from_slice(hook_program.as_ref());
    Instruction {
        program_id: *token_program,
        accounts: vec![AccountMeta::new(*mint, false)],
        data,
    }
}

pub(crate) fn create_ata_idempotent(
    payer: &Address,
    ata: &Address,
    owner: &Address,
    mint: &Address,
    token_program: &Address,
) -> Instruction {
    Instruction {
        program_id: ATA_PROGRAM,
        accounts: vec![
            AccountMeta::new(*payer, true),
            AccountMeta::new(*ata, false),
            AccountMeta::new_readonly(*owner, false),
            AccountMeta::new_readonly(*mint, false),
            AccountMeta::new_readonly(SYSTEM_PROGRAM, false),
            AccountMeta::new_readonly(*token_program, false),
        ],
        data: vec![1],
    }
}

pub(crate) async fn send_instructions(
    rpc: &TestRpc,
    payer: &Keypair,
    extra_signers: &[&Keypair],
    instructions: Vec<Instruction>,
) -> Signature {
    let blockhash = rpc.latest_blockhash().await;
    let message = solana_message::Message::new_with_blockhash(
        &instructions,
        Some(&payer.pubkey()),
        &blockhash,
    );
    let mut signers = vec![payer];
    signers.extend(extra_signers.iter().copied());
    let transaction = solana_transaction::versioned::VersionedTransaction::try_new(
        solana_message::VersionedMessage::Legacy(message),
        &signers,
    )
    .expect("sign setup transaction");
    rpc.send_and_confirm(&transaction).await
}

#[derive(Clone)]
pub(crate) struct TestToken {
    pub(crate) mint: Address,
    pub(crate) buyer_ata: Address,
    pub(crate) merchant_ata: Address,
    pub(crate) program: Address,
}

pub(crate) async fn setup_token(
    rpc: &TestRpc,
    buyer: &Keypair,
    merchant: &Address,
    token_program: Address,
    buyer_balance: u64,
) -> TestToken {
    setup_token_inner(
        rpc,
        buyer,
        merchant,
        token_program,
        buyer_balance,
        true,
        MintExtension::None,
    )
    .await
}

pub(crate) async fn setup_token_without_merchant(
    rpc: &TestRpc,
    buyer: &Keypair,
    merchant: &Address,
    token_program: Address,
    buyer_balance: u64,
) -> TestToken {
    setup_token_inner(
        rpc,
        buyer,
        merchant,
        token_program,
        buyer_balance,
        false,
        MintExtension::None,
    )
    .await
}

pub(crate) async fn setup_transfer_fee_token(
    rpc: &TestRpc,
    buyer: &Keypair,
    merchant: &Address,
    buyer_balance: u64,
    basis_points: u16,
    maximum_fee: u64,
) -> TestToken {
    setup_token_inner(
        rpc,
        buyer,
        merchant,
        TOKEN_2022_PROGRAM,
        buyer_balance,
        true,
        MintExtension::TransferFee {
            basis_points,
            maximum_fee,
        },
    )
    .await
}

pub(crate) async fn setup_transfer_hook_token(
    rpc: &TestRpc,
    buyer: &Keypair,
    merchant: &Address,
    buyer_balance: u64,
    hook_program: &Address,
) -> TestToken {
    setup_token_inner(
        rpc,
        buyer,
        merchant,
        TOKEN_2022_PROGRAM,
        buyer_balance,
        true,
        MintExtension::TransferHook {
            program: *hook_program,
        },
    )
    .await
}

enum MintExtension {
    None,
    TransferFee { basis_points: u16, maximum_fee: u64 },
    TransferHook { program: Address },
}

impl MintExtension {
    const fn mint_space(&self) -> u64 {
        match self {
            Self::None => 82,
            Self::TransferFee { .. } => 278,
            Self::TransferHook { .. } => 234,
        }
    }

    fn instructions(&self, mint: &Address, authority: &Address) -> Vec<Instruction> {
        match self {
            Self::None => Vec::new(),
            Self::TransferFee {
                basis_points,
                maximum_fee,
            } => vec![initialize_transfer_fee_config(
                mint,
                authority,
                *basis_points,
                *maximum_fee,
                &TOKEN_2022_PROGRAM,
            )],
            Self::TransferHook { program } => vec![initialize_transfer_hook(
                mint,
                authority,
                program,
                &TOKEN_2022_PROGRAM,
            )],
        }
    }
}

async fn setup_token_inner(
    rpc: &TestRpc,
    buyer: &Keypair,
    merchant: &Address,
    token_program: Address,
    buyer_balance: u64,
    create_merchant: bool,
    extension: MintExtension,
) -> TestToken {
    let mint = Keypair::new();
    let mint_address = mint.pubkey();
    let buyer_address = buyer.pubkey();
    let buyer_ata =
        associated_token_address(&buyer_address, &mint_address, &token_program).expect("buyer ATA");
    let merchant_ata =
        associated_token_address(merchant, &mint_address, &token_program).expect("merchant ATA");
    let mint_space = extension.mint_space();
    let rent = rpc.rent_exemption(mint_space).await;
    let mut instructions = vec![create_account(
        &buyer_address,
        &mint_address,
        rent,
        mint_space,
        &token_program,
    )];
    instructions.extend(extension.instructions(&mint_address, &buyer_address));
    instructions.extend([
        initialize_mint2(&mint_address, &buyer_address, 6, &token_program),
        create_ata_idempotent(
            &buyer_address,
            &buyer_ata,
            &buyer_address,
            &mint_address,
            &token_program,
        ),
    ]);
    if create_merchant {
        instructions.push(create_ata_idempotent(
            &buyer_address,
            &merchant_ata,
            merchant,
            &mint_address,
            &token_program,
        ));
    }
    instructions.push(mint_to(
        &mint_address,
        &buyer_ata,
        &buyer_address,
        buyer_balance,
        &token_program,
    ));
    send_instructions(rpc, buyer, &[&mint], instructions).await;
    TestToken {
        mint: mint_address,
        buyer_ata,
        merchant_ata,
        program: token_program,
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> UnixTime {
        UnixTime::from_duration(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time before epoch"),
        )
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct TokioSleeper;

impl Sleeper for TokioSleeper {
    fn sleep(&self, duration: Duration) -> r402_core::BoxFuture<'_, ()> {
        Box::pin(async move {
            tokio::time::sleep(duration).await;
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct TokioSpawn;

impl Spawn for TokioSpawn {
    fn spawn(&self, task: r402_core::BoxFuture<'static, ()>) {
        drop(tokio::spawn(task));
    }
}
