//! Chain tests against a local `solana-test-validator`.

#![cfg(all(
    feature = "rpc",
    feature = "keypair",
    feature = "client",
    feature = "server",
    feature = "facilitator"
))]
#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "single test file")]
#![allow(
    clippy::unwrap_used,
    clippy::missing_assert_message,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout,
    reason = "test assertions and scenario output"
)]

#[path = "common/chain.rs"]
mod chain;

use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use chain::{
    SKIP_MESSAGE, SystemClock, TestRpc, TestToken, TokioSleeper, Validator, create_lookup_table,
    extend_lookup_table, rpc_url, send_instructions, setup_token, setup_token_without_merchant,
    setup_transfer_fee_token, setup_transfer_hook_token, validator_network,
};
use r402_core::error::ErrorCode;
use r402_core::ledger::MemoryLedger;
use r402_core::mechanism::{
    ClientMechanism, FacilitatorMechanism, PayloadContext, ServerMechanism, Verified, VerifyContext,
};
use r402_core::settle::{self, Backoff, SettleJob, spawn_settle};
use r402_core::settlement::{ClaimantKey, Prepare, Reservation, SettleContext, SettlementLedger};
use r402_core::time::{Clock, Sleeper};
use r402_core::version::X402Version;
use r402_core::wire::{
    PaymentPayload, PaymentRequest, PaymentRequirements, SettleResponse, SupportedKind,
};
use r402_svm::client::{ClientConfig, ExactSvmClient};
use r402_svm::error::SvmErrorCode;
use r402_svm::facilitator::{ExactSvmFacilitator, FacilitatorConfig};
use r402_svm::programs::{
    COMPUTE_BUDGET_PROGRAM, MEMO_PROGRAM, TOKEN_2022_PROGRAM, TOKEN_PROGRAM,
    encode_compute_unit_price, encode_transfer_checked,
};
use r402_svm::provider::{Provider, Submitter};
use r402_svm::rpc::{RpcClient, RpcConfig, RpcSubmitter};
use r402_svm::server::ExactSvmServer;
use r402_svm::signer::{LocalSigner, Signer};
use r402_svm::verify::SmartWalletPolicy;
use r402_transport::{Endpoint as RpcEndpoint, ReqwestTransport};
use serde_json::{Map, Value, json};
use solana_address::Address;
use solana_keypair::{Keypair, Signer as _};
use solana_message::{AddressLookupTableAccount, VersionedMessage};
use solana_signature::Signature;
use solana_transaction::{AccountMeta, Instruction, versioned::VersionedTransaction};

fn rpc_config() -> RpcConfig {
    RpcConfig {
        timeout: Duration::from_secs(10),
        read_retries: 2,
        max_response_bytes: 1024 * 1024,
        sleeper: Arc::new(TokioSleeper),
        entropy: Arc::new(r402_core::entropy::OsEntropy),
    }
}

fn local_signer(keypair: &Keypair) -> Arc<dyn Signer> {
    let mut bytes = keypair.insecure_clone().to_bytes();
    Arc::new(LocalSigner::from_keypair_bytes(&mut bytes).unwrap())
}

struct ChainActors {
    network: r402_core::network::Network,
    buyer: Keypair,
    merchant: Keypair,
    fee: Keypair,
    fee_address: Address,
    client: ExactSvmClient,
    mechanism: Arc<dyn FacilitatorMechanism>,
    clock: Arc<SystemClock>,
    rpc: Arc<RpcClient>,
}

fn mechanism_for(
    rpc: &Arc<RpcClient>,
    fee: &Keypair,
    clock: &Arc<SystemClock>,
    config: FacilitatorConfig,
    network: &r402_core::network::Network,
) -> Arc<dyn FacilitatorMechanism> {
    let provider: Arc<dyn Provider> = Arc::<RpcClient>::clone(rpc);
    let submitter: Arc<dyn Submitter> = Arc::new(RpcSubmitter::new(
        Arc::<RpcClient>::clone(rpc),
        vec![local_signer(fee)],
    ));
    let clock_trait: Arc<dyn Clock> = Arc::<SystemClock>::clone(clock);
    Arc::new(
        ExactSvmFacilitator::new(network.clone(), provider, submitter, clock_trait, config)
            .unwrap(),
    )
}

async fn actors() -> ChainActors {
    actors_with_config(FacilitatorConfig::default()).await
}

async fn actors_with_config(config: FacilitatorConfig) -> ChainActors {
    let buyer = Keypair::new();
    let merchant = Keypair::new();
    let fee = Keypair::new();
    let fee_address = fee.pubkey();
    let test_rpc = TestRpc::new(rpc_url());
    test_rpc.airdrop(&buyer.pubkey(), 2_000_000_000).await;
    test_rpc.airdrop(&fee.pubkey(), 2_000_000_000).await;

    let network = validator_network(&test_rpc).await;
    let rpc = Arc::new(
        RpcClient::new(
            &network,
            vec![RpcEndpoint::parse(rpc_url()).unwrap()],
            Arc::new(ReqwestTransport::new().unwrap()),
            rpc_config(),
        )
        .unwrap(),
    );
    let clock = Arc::new(SystemClock);
    let mechanism = mechanism_for(&rpc, &fee, &clock, config, &network);
    let provider: Arc<dyn Provider> = Arc::<RpcClient>::clone(&rpc);
    let client = ExactSvmClient::new(
        local_signer(&buyer),
        provider,
        Arc::new(r402_core::entropy::OsEntropy),
        ClientConfig::default(),
    )
    .unwrap();
    ChainActors {
        network,
        buyer,
        merchant,
        fee,
        fee_address,
        client,
        mechanism,
        clock,
        rpc,
    }
}

fn fresh_mechanism(actors: &ChainActors) -> Arc<dyn FacilitatorMechanism> {
    mechanism_for(
        &actors.rpc,
        &actors.fee,
        &actors.clock,
        FacilitatorConfig::default(),
        &actors.network,
    )
}

fn requirements(
    actors: &ChainActors,
    token: &TestToken,
    amount: u64,
    extra: Option<Map<String, Value>>,
) -> PaymentRequirements {
    let network = actors.network.clone();
    let draft = PaymentRequirements {
        scheme: "exact".parse().unwrap(),
        network,
        amount: amount.into(),
        asset: token.mint.to_string(),
        pay_to: actors.merchant.pubkey().to_string(),
        max_timeout_seconds: 60,
        extra,
    };
    let server = ExactSvmServer::new().unwrap();
    let kind = SupportedKind {
        x402_version: X402Version,
        scheme: draft.scheme.clone(),
        network: draft.network.clone(),
        extra: actors.mechanism.kind_extra(&draft.network),
    };
    server.finish_requirements(draft, &kind).unwrap()
}

async fn request(actors: &ChainActors, finished: PaymentRequirements) -> PaymentRequest {
    let now = actors.clock.now();
    let payload = actors
        .client
        .create_payload(
            &finished,
            &PayloadContext {
                now,
                extensions: None,
            },
        )
        .await
        .unwrap();
    PaymentRequest {
        x402_version: X402Version,
        payment_payload: PaymentPayload {
            x402_version: X402Version,
            resource: None,
            accepted: finished.clone(),
            payload: payload.payload,
            extensions: None,
        },
        payment_requirements: finished,
    }
}

async fn verify_payment(
    mechanism: &Arc<dyn FacilitatorMechanism>,
    clock: &Arc<SystemClock>,
    request: &PaymentRequest,
) -> Result<Verified, r402_core::error::Rejection> {
    mechanism
        .verify(request, &VerifyContext { now: clock.now() })
        .await
        .unwrap()
}

async fn settle_on_ledger_with_deadline(
    mechanism: &Arc<dyn FacilitatorMechanism>,
    clock: &Arc<SystemClock>,
    request: &PaymentRequest,
    ledger: &Arc<MemoryLedger>,
    deadline: r402_core::time::UnixTime,
) -> SettleResponse {
    let ledger_trait: Arc<dyn SettlementLedger> = Arc::<MemoryLedger>::clone(ledger);
    let claimant = ClaimantKey::new("svm-chain-settle").unwrap();
    settle::settle(
        request,
        Some(&claimant),
        mechanism.settlement(),
        ledger_trait.as_ref(),
        clock.as_ref(),
        &TokioSleeper,
        deadline,
        Backoff {
            initial: Duration::from_millis(250),
            max: Duration::from_secs(1),
        },
    )
    .await
    .unwrap()
}

async fn settle_on_ledger(
    mechanism: &Arc<dyn FacilitatorMechanism>,
    clock: &Arc<SystemClock>,
    request: &PaymentRequest,
    ledger: &Arc<MemoryLedger>,
) -> SettleResponse {
    settle_on_ledger_with_deadline(
        mechanism,
        clock,
        request,
        ledger,
        clock.now().saturating_add(Duration::from_secs(30)),
    )
    .await
}

async fn settle_payment(actors: &ChainActors, request: &PaymentRequest) -> (String, String) {
    let verified = verify_payment(&actors.mechanism, &actors.clock, request)
        .await
        .unwrap();
    let payer = verified.payer.unwrap();
    let clock_trait: Arc<dyn Clock> = Arc::<SystemClock>::clone(&actors.clock);
    let ledger = Arc::new(MemoryLedger::new(8, clock_trait));
    let response = settle_on_ledger(&actors.mechanism, &actors.clock, request, &ledger).await;
    assert!(response.success, "{response:?}");
    assert!(response.transaction.parse::<Signature>().is_ok());
    (payer, response.transaction)
}

fn payload_transaction(request: &PaymentRequest) -> VersionedTransaction {
    let encoded = request
        .payment_payload
        .payload
        .get("transaction")
        .and_then(Value::as_str)
        .unwrap();
    let wire = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .unwrap();
    wincode::deserialize_exact::<VersionedTransaction>(&wire).unwrap()
}

fn replace_payload_transaction(request: &mut PaymentRequest, transaction: &VersionedTransaction) {
    let wire = wincode::serialize(transaction).unwrap();
    let encoded = base64::engine::general_purpose::STANDARD.encode(wire);
    request
        .payment_payload
        .payload
        .insert("transaction".to_owned(), Value::String(encoded));
}

fn edit_v0_message(
    request: &mut PaymentRequest,
    buyer: &Keypair,
    edit: impl FnOnce(&mut solana_message::v0::Message),
) {
    let mut transaction = payload_transaction(request);
    let VersionedMessage::V0(message) = &mut transaction.message else {
        panic!("client payload is not v0");
    };
    edit(message);
    let message_bytes = transaction.message.serialize();
    let buyer_key = buyer.pubkey();
    let buyer_index = transaction
        .message
        .static_account_keys()
        .iter()
        .position(|key| key == &buyer_key)
        .unwrap();
    *transaction.signatures.get_mut(buyer_index).unwrap() = buyer.sign_message(&message_bytes);
    replace_payload_transaction(request, &transaction);
}

fn memo_program_index(message: &solana_message::v0::Message) -> u8 {
    u8::try_from(
        message
            .account_keys
            .iter()
            .position(|key| key == &MEMO_PROGRAM)
            .unwrap(),
    )
    .unwrap()
}

fn remove_memo_instructions(request: &mut PaymentRequest, buyer: &Keypair) {
    edit_v0_message(request, buyer, |message| {
        let memo_index = memo_program_index(message);
        let before = message.instructions.len();
        message
            .instructions
            .retain(|instruction| instruction.program_id_index != memo_index);
        assert_ne!(before, message.instructions.len());
    });
}

fn corrupt_memo_instruction(request: &mut PaymentRequest, buyer: &Keypair) {
    edit_v0_message(request, buyer, |message| {
        let memo_index = memo_program_index(message);
        let mut corrupted = false;
        for instruction in &mut message.instructions {
            if instruction.program_id_index == memo_index {
                instruction.data = b"wrong-chain-memo".to_vec();
                corrupted = true;
            }
        }
        assert!(corrupted);
    });
}

fn set_memo(requirements: &mut PaymentRequirements, memo: &str) {
    requirements
        .extra
        .get_or_insert_with(Map::new)
        .insert("memo".to_owned(), Value::String(memo.to_owned()));
}

fn require_memo_after_creation(request: &mut PaymentRequest, memo: &str) {
    set_memo(&mut request.payment_requirements, memo);
    set_memo(&mut request.payment_payload.accepted, memo);
}

fn object(value: &Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

fn smart_wallet_chain_config() -> FacilitatorConfig {
    let mut config = FacilitatorConfig::default();
    let mut smart_wallet = SmartWalletPolicy {
        max_compute_units: 403_000,
        ..SmartWalletPolicy::default()
    };
    smart_wallet.allowed_programs.push(TOKEN_PROGRAM);
    config.policy.smart_wallet = Some(smart_wallet);
    config
}

fn path2_payment_transaction(
    actors: &ChainActors,
    token: &TestToken,
    amount: u64,
    blockhash: solana_hash::Hash,
    lookup_tables: &[AddressLookupTableAccount],
) -> VersionedTransaction {
    let instructions = vec![
        Instruction {
            program_id: COMPUTE_BUDGET_PROGRAM,
            accounts: Vec::new(),
            data: encode_compute_unit_price(1).to_vec(),
        },
        Instruction {
            program_id: token.program,
            accounts: vec![
                AccountMeta::new(token.buyer_ata, false),
                AccountMeta::new_readonly(token.mint, false),
                AccountMeta::new(token.merchant_ata, false),
                AccountMeta::new_readonly(actors.buyer.pubkey(), true),
            ],
            data: encode_transfer_checked(amount, 6).to_vec(),
        },
        Instruction {
            program_id: MEMO_PROGRAM,
            accounts: Vec::new(),
            data: b"chain-path2-payment".to_vec(),
        },
    ];
    let message = solana_message::v0::Message::try_compile(
        &actors.fee_address,
        &instructions,
        lookup_tables,
        blockhash,
    )
    .unwrap();
    let message = VersionedMessage::V0(message);
    let message_bytes = message.serialize();
    let mut transaction = VersionedTransaction::new_unsigned(message);
    let buyer_index = transaction
        .message
        .static_account_keys()
        .iter()
        .position(|key| key == &actors.buyer.pubkey())
        .unwrap();
    *transaction.signatures.get_mut(buyer_index).unwrap() =
        actors.buyer.sign_message(&message_bytes);
    assert_eq!(transaction.signatures.first(), Some(&Signature::default()));
    transaction
}

fn replace_with_path2_payment(
    request: &mut PaymentRequest,
    actors: &ChainActors,
    token: &TestToken,
    amount: u64,
    blockhash: solana_hash::Hash,
) {
    let transaction = path2_payment_transaction(actors, token, amount, blockhash, &[]);
    replace_payload_transaction(request, &transaction);
}

async fn processed_slot(rpc: &TestRpc) -> u64 {
    rpc.call("getSlot", json!([{"commitment":"processed"}]))
        .await
        .unwrap()
        .as_u64()
        .unwrap()
}

async fn account_data(rpc: &TestRpc, address: &Address) -> Option<Vec<u8>> {
    let value = rpc
        .call(
            "getAccountInfo",
            json!([address.to_string(),{"encoding":"base64","commitment":"confirmed"}]),
        )
        .await
        .unwrap();
    let encoded = value
        .get("value")
        .and_then(|account| account.get("data"))
        .and_then(Value::as_array)
        .and_then(|data| data.first())
        .and_then(Value::as_str)?;
    Some(
        base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap(),
    )
}

async fn create_active_lookup_table(
    rpc: &TestRpc,
    authority: &Keypair,
    addresses: Vec<Address>,
) -> (Address, Vec<Address>) {
    let recent_slot = processed_slot(rpc).await.saturating_sub(1);
    let authority_address = authority.pubkey();
    let (create, table) = create_lookup_table(&authority_address, &authority_address, recent_slot);
    let extend = extend_lookup_table(table, &authority_address, &authority_address, &addresses);
    send_instructions(rpc, authority, &[], vec![create, extend]).await;
    for _ in 0..120 {
        let slot = processed_slot(rpc).await;
        if let Some(data) = account_data(rpc, &table).await {
            let last_extended = data
                .get(12..20)
                .map(|bytes| u64::from_le_bytes(bytes.try_into().unwrap()));
            if last_extended.is_some_and(|last_extended| slot > last_extended) {
                return (table, addresses);
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("lookup table {table} did not activate");
}

async fn reject_nonce(
    rpc: &TestRpc,
    actors: &ChainActors,
    token: &TestToken,
    request: &PaymentRequest,
    amount: u64,
) {
    use r402_svm::programs::SYSTEM_PROGRAM;
    let nonce = Keypair::new();
    let rent = rpc.rent_exemption(80).await;
    let recent = Address::from_str_const("SysvarRecentB1ockHashes11111111111111111111");
    let initialize = Instruction {
        program_id: SYSTEM_PROGRAM,
        accounts: vec![
            AccountMeta::new(nonce.pubkey(), false),
            AccountMeta::new_readonly(recent, false),
            AccountMeta::new_readonly(
                Address::from_str_const("SysvarRent111111111111111111111111111111111"),
                false,
            ),
        ],
        data: [&6u32.to_le_bytes()[..], actors.buyer.pubkey().as_ref()].concat(),
    };
    send_instructions(
        rpc,
        &actors.buyer,
        &[&nonce],
        vec![
            chain::create_account(
                &actors.buyer.pubkey(),
                &nonce.pubkey(),
                rent,
                80,
                &SYSTEM_PROGRAM,
            ),
            initialize,
        ],
    )
    .await;
    let state = account_data(rpc, &nonce.pubkey()).await.unwrap();
    let hash = solana_hash::Hash::new_from_array(state.get(40..72).unwrap().try_into().unwrap());
    let mut ix = vec![
        Instruction {
            program_id: SYSTEM_PROGRAM,
            accounts: vec![
                AccountMeta::new(nonce.pubkey(), false),
                AccountMeta::new_readonly(recent, false),
                AccountMeta::new_readonly(actors.buyer.pubkey(), true),
            ],
            data: 4u32.to_le_bytes().to_vec(),
        },
        Instruction {
            program_id: COMPUTE_BUDGET_PROGRAM,
            accounts: vec![],
            data: r402_svm::programs::encode_compute_unit_limit(100_000).to_vec(),
        },
        Instruction {
            program_id: COMPUTE_BUDGET_PROGRAM,
            accounts: vec![],
            data: encode_compute_unit_price(1).to_vec(),
        },
        Instruction {
            program_id: token.program,
            accounts: vec![
                AccountMeta::new(token.buyer_ata, false),
                AccountMeta::new_readonly(token.mint, false),
                AccountMeta::new(token.merchant_ata, false),
                AccountMeta::new_readonly(actors.buyer.pubkey(), true),
            ],
            data: encode_transfer_checked(amount, 6).to_vec(),
        },
    ];
    ix.push(Instruction {
        program_id: MEMO_PROGRAM,
        accounts: vec![],
        data: b"chain-path2-payment".to_vec(),
    });
    let message = VersionedMessage::V0(
        solana_message::v0::Message::try_compile(&actors.fee_address, &ix, &[], hash).unwrap(),
    );
    let mut tx = VersionedTransaction::try_new(message, &[&actors.fee, &actors.buyer]).unwrap();
    assert!(tx.uses_durable_nonce());
    let simulation = actors
        .rpc
        .simulate(&wincode::serialize(&tx).unwrap(), true, false)
        .await
        .unwrap();
    assert_eq!(simulation.error, None);
    *tx.signatures.first_mut().unwrap() = Signature::default();
    let mut request = request.clone();
    replace_payload_transaction(&mut request, &tx);
    reject_nonce_policies(actors, &request).await;
}

async fn reject_nonce_policies(actors: &ChainActors, request: &PaymentRequest) {
    use r402_svm::programs::SYSTEM_PROGRAM;
    for tuple in [false, true] {
        let mut config = smart_wallet_chain_config();
        config
            .policy
            .smart_wallet
            .as_mut()
            .unwrap()
            .allowed_programs
            .push(SYSTEM_PROGRAM);
        if tuple {
            config
                .policy
                .preflight
                .push(vec![r402_svm::inspect::InstructionIdentity {
                    program: SYSTEM_PROGRAM,
                    discriminator: 4u32.to_le_bytes().to_vec(),
                }]);
        }
        let mechanism = mechanism_for(
            &actors.rpc,
            &actors.fee,
            &actors.clock,
            config,
            &actors.network,
        );
        assert!(
            verify_payment(&mechanism, &actors.clock, request)
                .await
                .unwrap_err()
                .is(&SvmErrorCode::UnknownInstruction)
        );
        assert!(
            mechanism
                .settlement()
                .valid_until(request)
                .unwrap_err()
                .is(&SvmErrorCode::UnknownInstruction)
        );
    }
}

async fn chain_smart_wallet_top_level_payment_verifies_and_settles() {
    const INITIAL: u64 = 1_000_000;
    const AMOUNT: u64 = 91_000;
    let rpc = TestRpc::new(rpc_url());
    let actors = actors_with_config(smart_wallet_chain_config()).await;
    let token = setup_token(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        TOKEN_PROGRAM,
        INITIAL,
    )
    .await;
    let finished = requirements(&actors, &token, AMOUNT, None);
    let mut request = request(&actors, finished).await;
    let blockhash = rpc.latest_blockhash().await;
    replace_with_path2_payment(&mut request, &actors, &token, AMOUNT, blockhash);
    reject_nonce(&rpc, &actors, &token, &request, AMOUNT).await;
    let mut priced =
        path2_payment_transaction(&actors, &token, AMOUNT, rpc.latest_blockhash().await, &[])
            .message;
    let mut fees = Vec::new();
    for price in [0, 10_000] {
        let VersionedMessage::V0(v0) = &mut priced else {
            panic!("v0")
        };
        v0.instructions.first_mut().unwrap().data = encode_compute_unit_price(price).to_vec();
        let encoded = base64::engine::general_purpose::STANDARD.encode(priced.serialize());
        let result = rpc
            .call(
                "getFeeForMessage",
                json!([encoded,{"commitment":"processed"}]),
            )
            .await
            .unwrap();
        fees.push(result.get("value").unwrap().as_u64().unwrap());
    }
    assert_eq!(fees.last().unwrap() - fees.first().unwrap(), 4030);
    let merchant_before = rpc.token_balance(&token.merchant_ata).await;
    let buyer_before = rpc.token_balance(&token.buyer_ata).await;
    let (payer, transaction) = settle_payment(&actors, &request).await;
    assert_eq!(payer, actors.buyer.pubkey().to_string());
    assert_eq!(
        rpc.token_balance(&token.merchant_ata).await - merchant_before,
        AMOUNT
    );
    assert_eq!(
        buyer_before - rpc.token_balance(&token.buyer_ata).await,
        AMOUNT
    );
    rpc.confirm(&transaction.parse().unwrap()).await;
    println!(
        "scenario chain-smart-wallet-top-level: ok transaction={transaction} merchant +{AMOUNT}"
    );
}

async fn chain_smart_wallet_disabled_preserves_static_rejection() {
    const INITIAL: u64 = 1_000_000;
    const AMOUNT: u64 = 92_000;
    let rpc = TestRpc::new(rpc_url());
    let actors = actors().await;
    let token = setup_token(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        TOKEN_PROGRAM,
        INITIAL,
    )
    .await;
    let finished = requirements(&actors, &token, AMOUNT, None);
    let mut request = request(&actors, finished).await;
    let blockhash = rpc.latest_blockhash().await;
    replace_with_path2_payment(&mut request, &actors, &token, AMOUNT, blockhash);
    let rejection = verify_payment(&actors.mechanism, &actors.clock, &request)
        .await
        .unwrap_err();
    assert!(
        rejection.is(&SvmErrorCode::InstructionsOrder),
        "got {}",
        rejection.code()
    );
    println!(
        "scenario chain-smart-wallet-disabled: ok rejection={}",
        rejection.code()
    );
}

fn expected_lookup_addresses(
    transaction: &VersionedTransaction,
    table: &Address,
    table_addresses: &[Address],
    token: &TestToken,
) -> (Vec<String>, Vec<String>) {
    let VersionedMessage::V0(message) = &transaction.message else {
        panic!("path 2 ALT payment is not v0");
    };
    assert!(!message.account_keys.contains(&token.merchant_ata));
    assert!(!message.account_keys.contains(&token.buyer_ata));
    assert!(!message.account_keys.contains(&token.mint));
    assert_eq!(message.address_table_lookups.len(), 1);
    let lookup = message.address_table_lookups.first().unwrap();
    assert_eq!(&lookup.account_key, table);
    let addresses = |indexes: &[u8]| {
        indexes
            .iter()
            .map(|index| {
                table_addresses
                    .get(usize::from(*index))
                    .unwrap()
                    .to_string()
            })
            .collect::<Vec<_>>()
    };
    let writable = addresses(&lookup.writable_indexes);
    let readonly = addresses(&lookup.readonly_indexes);
    assert!(writable.contains(&token.merchant_ata.to_string()));
    (writable, readonly)
}

async fn confirmed_loaded_addresses(rpc: &TestRpc, signature: &str) -> (Vec<String>, Vec<String>) {
    let confirmed = rpc
        .call(
            "getTransaction",
            json!([signature,{"encoding":"json","commitment":"confirmed","maxSupportedTransactionVersion":0}]),
        )
        .await
        .unwrap();
    let loaded = confirmed
        .get("meta")
        .and_then(|meta| meta.get("loadedAddresses"))
        .unwrap();
    let addresses = |key| {
        loaded
            .get(key)
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .map(|address| address.as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    (addresses("writable"), addresses("readonly"))
}

async fn chain_v0_alt_resolution_is_visible() {
    const INITIAL: u64 = 1_000_000;
    const AMOUNT: u64 = 93_000;
    let rpc = TestRpc::new(rpc_url());
    let actors = actors_with_config(smart_wallet_chain_config()).await;
    let token = setup_token(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        TOKEN_PROGRAM,
        INITIAL,
    )
    .await;
    let table_addresses = vec![token.buyer_ata, token.merchant_ata, token.mint];
    let (table, table_addresses) =
        create_active_lookup_table(&rpc, &actors.buyer, table_addresses).await;
    let lookup_table = AddressLookupTableAccount {
        key: table,
        addresses: table_addresses.clone(),
    };
    let finished = requirements(&actors, &token, AMOUNT, None);
    let mut request = request(&actors, finished).await;
    let blockhash = rpc.latest_blockhash().await;
    let transaction =
        path2_payment_transaction(&actors, &token, AMOUNT, blockhash, &[lookup_table]);
    replace_payload_transaction(&mut request, &transaction);
    let merchant_before = rpc.token_balance(&token.merchant_ata).await;
    let buyer_before = rpc.token_balance(&token.buyer_ata).await;
    let (payer, signature) = settle_payment(&actors, &request).await;
    assert_eq!(payer, actors.buyer.pubkey().to_string());
    assert_eq!(
        rpc.token_balance(&token.merchant_ata).await - merchant_before,
        AMOUNT
    );
    assert_eq!(
        buyer_before - rpc.token_balance(&token.buyer_ata).await,
        AMOUNT
    );

    let (expected_writable, expected_readonly) =
        expected_lookup_addresses(&transaction, &table, &table_addresses, &token);
    let (loaded_writable, loaded_readonly) = confirmed_loaded_addresses(&rpc, &signature).await;
    assert_eq!(loaded_writable, expected_writable);
    assert_eq!(loaded_readonly, expected_readonly);
    println!(
        "scenario chain-v0-alt-resolution: ok transaction={signature} writable={loaded_writable:?} readonly={loaded_readonly:?}"
    );
}

async fn spl_token_happy_path() {
    const INITIAL: u64 = 1_000_000;
    const AMOUNT: u64 = 123_456;
    let rpc = TestRpc::new(rpc_url());
    let actors = actors().await;
    let token = setup_token(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        TOKEN_PROGRAM,
        INITIAL,
    )
    .await;
    let merchant_before = rpc.token_balance(&token.merchant_ata).await;
    let buyer_before = rpc.token_balance(&token.buyer_ata).await;
    let finished = requirements(&actors, &token, AMOUNT, None);
    let request = request(&actors, finished).await;
    let (payer, transaction) = settle_payment(&actors, &request).await;
    assert_eq!(payer, actors.buyer.pubkey().to_string());
    let merchant_after = rpc.token_balance(&token.merchant_ata).await;
    let buyer_after = rpc.token_balance(&token.buyer_ata).await;
    assert_eq!(merchant_after - merchant_before, AMOUNT);
    assert_eq!(buyer_before - buyer_after, AMOUNT);
    rpc.confirm(&transaction.parse().unwrap()).await;
    println!("scenario spl-token: ok transaction={transaction} merchant +{AMOUNT} payer -{AMOUNT}");
}

async fn token_2022_happy_path() {
    const INITIAL: u64 = 1_000_000;
    const AMOUNT: u64 = 222_222;
    let rpc = TestRpc::new(rpc_url());
    let actors = actors().await;
    let token = setup_token(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        TOKEN_2022_PROGRAM,
        INITIAL,
    )
    .await;
    let merchant_before = rpc.token_balance(&token.merchant_ata).await;
    let buyer_before = rpc.token_balance(&token.buyer_ata).await;
    let finished = requirements(&actors, &token, AMOUNT, None);
    let request = request(&actors, finished).await;
    let (payer, transaction) = settle_payment(&actors, &request).await;
    assert_eq!(payer, actors.buyer.pubkey().to_string());
    let merchant_after = rpc.token_balance(&token.merchant_ata).await;
    let buyer_after = rpc.token_balance(&token.buyer_ata).await;
    assert_eq!(merchant_after - merchant_before, AMOUNT);
    assert_eq!(buyer_before - buyer_after, AMOUNT);
    rpc.confirm(&transaction.parse().unwrap()).await;
    println!(
        "scenario token-2022: ok transaction={transaction} merchant +{AMOUNT} payer -{AMOUNT}"
    );
}

async fn ata_creation_sponsored(wallet: bool) {
    const INITIAL: u64 = 1_000_000;
    const AMOUNT: u64 = 75_000;
    let rpc = TestRpc::new(rpc_url());
    let mut config = if wallet {
        smart_wallet_chain_config()
    } else {
        FacilitatorConfig::default()
    };
    config.policy.ata_creation_sponsored = true;
    let actors = actors_with_config(config).await;
    let token = setup_token_without_merchant(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        TOKEN_PROGRAM,
        INITIAL,
    )
    .await;
    let rent = rpc.rent_exemption(165).await;
    let fee_before = rpc.lamports(&actors.fee_address).await;
    let extra = Some(object(&json!({"ataCreationRequired": true})));
    let finished = requirements(&actors, &token, AMOUNT, extra);
    let mut request = request(&actors, finished).await;
    if wallet {
        // Price before limit is executable but requires the simulation path.
        edit_v0_message(&mut request, &actors.buyer, |message| {
            message.instructions.swap(0, 1);
        });
    }
    let (_payer, transaction) = settle_payment(&actors, &request).await;
    let merchant_after = rpc.token_balance(&token.merchant_ata).await;
    let fee_after = rpc.lamports(&actors.fee_address).await;
    assert_eq!(merchant_after, AMOUNT);
    let fee_delta = fee_before - fee_after;
    assert!(fee_delta > rent, "fee delta {fee_delta}, rent {rent}");
    rpc.confirm(&transaction.parse().unwrap()).await;
    println!(
        "scenario ata-creation-sponsored wallet={wallet}: ok transaction={transaction} ata_rent={rent} fee_delta={fee_delta}"
    );
}

/// Budget and observer wiring for sponsored ATA creation: a granting
/// budget sees the ATA created on chain, a refusing budget fails the settle
/// with `split_ata_creation_not_authorized` and the ATA never exists.
#[allow(clippy::too_many_lines, reason = "one end-to-end scenario per case")]
async fn ata_sponsorship_budget() {
    use r402_svm::sponsor::{SponsorBudget, SponsorObserver, Sponsorship};

    struct Budget(bool);
    impl SponsorBudget for Budget {
        fn charge<'a>(
            &'a self,
            _: &'a r402_core::network::Network,
            _: &'a Address,
            _: usize,
        ) -> r402_core::BoxFuture<'a, Result<bool, r402_core::error::Fault>> {
            let answer = self.0;
            Box::pin(async move { Ok(answer) })
        }
    }

    #[derive(Default)]
    struct Sightings {
        decisions: std::sync::Mutex<Vec<(usize, Sponsorship)>>,
    }
    impl SponsorObserver for Sightings {
        fn sponsorship(
            &self,
            _: &r402_core::network::Network,
            accounts: usize,
            decision: Sponsorship,
        ) {
            self.decisions.lock().unwrap().push((accounts, decision));
        }
    }

    async fn sponsored_actors(granting: bool, sightings: Arc<Sightings>) -> ChainActors {
        const INITIAL_AIRDROP: u64 = 2_000_000_000;
        let buyer = Keypair::new();
        let merchant = Keypair::new();
        let fee = Keypair::new();
        let fee_address = fee.pubkey();
        let test_rpc = TestRpc::new(rpc_url());
        test_rpc.airdrop(&buyer.pubkey(), INITIAL_AIRDROP).await;
        test_rpc.airdrop(&fee.pubkey(), INITIAL_AIRDROP).await;
        let network = validator_network(&test_rpc).await;
        let rpc = Arc::new(
            RpcClient::new(
                &network,
                vec![RpcEndpoint::parse(rpc_url()).unwrap()],
                Arc::new(ReqwestTransport::new().unwrap()),
                rpc_config(),
            )
            .unwrap(),
        );
        let clock = Arc::new(SystemClock);
        let provider: Arc<dyn Provider> = Arc::<RpcClient>::clone(&rpc);
        let submitter: Arc<dyn Submitter> = Arc::new(RpcSubmitter::new(
            Arc::<RpcClient>::clone(&rpc),
            vec![local_signer(&fee)],
        ));
        let clock_trait: Arc<dyn Clock> = Arc::<SystemClock>::clone(&clock);
        let mut config = FacilitatorConfig::default();
        config.policy.ata_creation_sponsored = true;
        let mechanism: Arc<dyn FacilitatorMechanism> = Arc::new(
            ExactSvmFacilitator::new(network.clone(), provider, submitter, clock_trait, config)
                .unwrap()
                .sponsor_budget(Arc::new(Budget(granting)))
                .sponsor_observer(sightings),
        );
        let provider2: Arc<dyn Provider> = Arc::<RpcClient>::clone(&rpc);
        let client = ExactSvmClient::new(
            local_signer(&buyer),
            provider2,
            Arc::new(r402_core::entropy::OsEntropy),
            ClientConfig::default(),
        )
        .unwrap();
        ChainActors {
            network,
            buyer,
            merchant,
            fee,
            fee_address,
            client,
            mechanism,
            clock,
            rpc,
        }
    }

    const INITIAL: u64 = 1_000_000;
    const AMOUNT: u64 = 75_000;
    let rpc = TestRpc::new(rpc_url());

    // Granting: the ATA is created on chain and the observer saw Granted.
    let sightings = Arc::new(Sightings::default());
    let actors = sponsored_actors(true, Arc::clone(&sightings)).await;
    let token = setup_token_without_merchant(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        TOKEN_PROGRAM,
        INITIAL,
    )
    .await;
    let extra = Some(object(&json!({"ataCreationRequired": true})));
    let finished = requirements(&actors, &token, AMOUNT, extra);
    let granted_request = request(&actors, finished).await;
    let (_payer, transaction) = settle_payment(&actors, &granted_request).await;
    assert_eq!(rpc.token_balance(&token.merchant_ata).await, AMOUNT);
    rpc.confirm(&transaction.parse().unwrap()).await;
    assert_eq!(
        sightings.decisions.lock().unwrap().as_slice(),
        &[(1, Sponsorship::Granted)]
    );
    println!("scenario ata-sponsorship-granted: ok observer granted 1");

    // Refusing: the settle fails with the code and the ATA never exists.
    let refused_sightings = Arc::new(Sightings::default());
    let refused_actors = sponsored_actors(false, Arc::clone(&refused_sightings)).await;
    let refused_token = setup_token_without_merchant(
        &rpc,
        &refused_actors.buyer,
        &refused_actors.merchant.pubkey(),
        TOKEN_PROGRAM,
        INITIAL,
    )
    .await;
    let refused_extra = Some(object(&json!({"ataCreationRequired": true})));
    let refused_finished = requirements(&refused_actors, &refused_token, AMOUNT, refused_extra);
    let refused_request = request(&refused_actors, refused_finished).await;
    let verified = verify_payment(
        &refused_actors.mechanism,
        &refused_actors.clock,
        &refused_request,
    )
    .await
    .unwrap();
    assert!(verified.payer.is_some());
    let clock_trait: Arc<dyn Clock> = Arc::<SystemClock>::clone(&refused_actors.clock);
    let ledger = Arc::new(MemoryLedger::new(8, clock_trait));
    let response = settle_on_ledger(
        &refused_actors.mechanism,
        &refused_actors.clock,
        &refused_request,
        &ledger,
    )
    .await;
    assert!(!response.success, "{response:?}");
    assert!(
        response
            .error_reason
            .as_deref()
            .unwrap_or("")
            .contains("split_ata_creation_not_authorized"),
        "got {:?}",
        response.error_reason
    );
    let account = rpc
        .call(
            "getAccountInfo",
            json!([refused_token.merchant_ata.to_string(),{"encoding":"base64"}]),
        )
        .await
        .unwrap();
    assert!(account.get("value").is_none_or(Value::is_null), "{account}");
    assert_eq!(
        refused_sightings.decisions.lock().unwrap().as_slice(),
        &[(1, Sponsorship::Refused)]
    );
    println!("scenario ata-sponsorship-refused: ok code split_ata_creation_not_authorized");
}

async fn recipient_ata_missing_unmarked() {
    const INITIAL: u64 = 1_000_000;
    const AMOUNT: u64 = 75_000;
    let rpc = TestRpc::new(rpc_url());
    let actors = actors().await;
    let token = setup_token_without_merchant(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        TOKEN_PROGRAM,
        INITIAL,
    )
    .await;
    let finished = requirements(&actors, &token, AMOUNT, None);
    let request = request(&actors, finished).await;
    let rejection = verify_payment(&actors.mechanism, &actors.clock, &request)
        .await
        .unwrap_err();
    assert!(
        rejection.is(&SvmErrorCode::RecipientAtaMissing),
        "got {}",
        rejection.code()
    );
    println!(
        "scenario ata-missing-unmarked: ok rejection={}",
        rejection.code()
    );
}

async fn memo_cases() {
    const INITIAL: u64 = 1_000_000;
    const AMOUNT: u64 = 64_000;
    const MEMO: &str = "chain-required-memo";
    let rpc = TestRpc::new(rpc_url());
    let actors = actors().await;
    let token = setup_token(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        TOKEN_PROGRAM,
        INITIAL,
    )
    .await;

    let extra = Some(object(&json!({"memo": MEMO})));
    let finished = requirements(&actors, &token, AMOUNT, extra);
    let present = request(&actors, finished).await;
    let (_payer, transaction) = settle_payment(&actors, &present).await;
    rpc.confirm(&transaction.parse().unwrap()).await;
    println!("scenario memo-required-present: ok transaction={transaction}");

    let missing_requirements = requirements(&actors, &token, AMOUNT, None);
    let mut missing = request(&actors, missing_requirements).await;
    remove_memo_instructions(&mut missing, &actors.buyer);
    require_memo_after_creation(&mut missing, MEMO);
    let missing_rejection = verify_payment(&actors.mechanism, &actors.clock, &missing)
        .await
        .unwrap_err();
    assert!(
        missing_rejection.is(&SvmErrorCode::MemoCount),
        "got {}",
        missing_rejection.code()
    );
    println!(
        "scenario memo-required-missing: ok rejection={}",
        missing_rejection.code()
    );

    let wrong_requirements = requirements(&actors, &token, AMOUNT, None);
    let mut wrong = request(&actors, wrong_requirements).await;
    corrupt_memo_instruction(&mut wrong, &actors.buyer);
    require_memo_after_creation(&mut wrong, MEMO);
    let wrong_rejection = verify_payment(&actors.mechanism, &actors.clock, &wrong)
        .await
        .unwrap_err();
    assert!(
        wrong_rejection.is(&SvmErrorCode::MemoMismatch),
        "got {}",
        wrong_rejection.code()
    );
    println!(
        "scenario memo-required-wrong: ok rejection={}",
        wrong_rejection.code()
    );
}

async fn replayed_transaction() {
    const INITIAL: u64 = 1_000_000;
    const AMOUNT: u64 = 81_000;
    let rpc = TestRpc::new(rpc_url());
    let actors = actors().await;
    let token = setup_token(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        TOKEN_PROGRAM,
        INITIAL,
    )
    .await;
    let finished = requirements(&actors, &token, AMOUNT, None);
    let request = request(&actors, finished).await;
    let buyer_initial = rpc.token_balance(&token.buyer_ata).await;
    let clock_trait: Arc<dyn Clock> = Arc::<SystemClock>::clone(&actors.clock);
    let ledger = Arc::new(MemoryLedger::new(8, clock_trait));

    let first = settle_on_ledger(&actors.mechanism, &actors.clock, &request, &ledger).await;
    assert!(first.success, "{first:?}");
    let second = settle_on_ledger(&actors.mechanism, &actors.clock, &request, &ledger).await;
    assert!(second.success, "{second:?}");
    assert_eq!(second.transaction, first.transaction);
    let buyer_after_replays = rpc.token_balance(&token.buyer_ata).await;

    let fresh = fresh_mechanism(&actors);
    let fresh_clock_trait: Arc<dyn Clock> = Arc::<SystemClock>::clone(&actors.clock);
    let fresh_ledger = Arc::new(MemoryLedger::new(8, fresh_clock_trait));
    let replayed = settle_on_ledger(&fresh, &actors.clock, &request, &fresh_ledger).await;
    assert!(!replayed.success, "{replayed:?}");
    assert_eq!(
        replayed.error_reason.as_deref(),
        Some(SvmErrorCode::TransactionSimulationFailed.as_str())
    );
    let buyer_final = rpc.token_balance(&token.buyer_ata).await;
    assert_eq!(buyer_final, buyer_after_replays);
    assert_eq!(buyer_initial - buyer_final, AMOUNT);
    println!(
        "scenario replayed-transaction: ok same_ledger_transaction={} fresh_ledger_rejection={} one_landing",
        first.transaction,
        replayed.error_reason.unwrap()
    );
}

async fn insufficient_funds() {
    const AMOUNT: u64 = 99_999;
    let rpc = TestRpc::new(rpc_url());
    let actors = actors().await;
    let token = setup_token(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        TOKEN_PROGRAM,
        AMOUNT - 1,
    )
    .await;
    let finished = requirements(&actors, &token, AMOUNT, None);
    let request = request(&actors, finished).await;
    let rejection = verify_payment(&actors.mechanism, &actors.clock, &request)
        .await
        .unwrap_err();
    assert!(
        rejection.is(&ErrorCode::InsufficientFunds),
        "got {}",
        rejection.code()
    );
    println!(
        "scenario insufficient-funds: ok rejection={}",
        rejection.code()
    );
}

async fn deadline_pending_then_reconciled() {
    const INITIAL: u64 = 1_000_000;
    const AMOUNT: u64 = 71_000;
    let rpc = TestRpc::new(rpc_url());
    let actors = actors().await;
    let token = setup_token(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        TOKEN_PROGRAM,
        INITIAL,
    )
    .await;
    let finished = requirements(&actors, &token, AMOUNT, None);
    let request = request(&actors, finished).await;
    let buyer_before = rpc.token_balance(&token.buyer_ata).await;
    let clock_trait: Arc<dyn Clock> = Arc::<SystemClock>::clone(&actors.clock);
    let ledger = Arc::new(MemoryLedger::new(8, clock_trait));
    let first = settle_on_ledger_with_deadline(
        &actors.mechanism,
        &actors.clock,
        &request,
        &ledger,
        actors.clock.now(),
    )
    .await;
    assert!(!first.success, "{first:?}");
    assert_eq!(
        first.error_reason.as_deref(),
        Some(ErrorCode::SettlementPending.as_str())
    );
    assert_ne!(first.transaction, "");
    tokio::time::sleep(Duration::from_secs(2)).await;
    let second = settle_on_ledger(&actors.mechanism, &actors.clock, &request, &ledger).await;
    assert!(second.success, "{second:?}");
    assert_eq!(second.transaction, first.transaction);
    let buyer_after = rpc.token_balance(&token.buyer_ata).await;
    assert_eq!(buyer_before - buyer_after, AMOUNT);
    println!(
        "scenario deadline-pending-reconciled: ok pending={} reconciled={} one_landing",
        first.transaction, second.transaction
    );
}

async fn concurrent_spawn_settles() {
    const INITIAL: u64 = 1_000_000;
    const AMOUNT: u64 = 69_000;
    let rpc = TestRpc::new(rpc_url());
    let actors = actors().await;
    let token = setup_token(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        TOKEN_PROGRAM,
        INITIAL,
    )
    .await;
    let finished = requirements(&actors, &token, AMOUNT, None);
    let request = request(&actors, finished).await;
    let buyer_before = rpc.token_balance(&token.buyer_ata).await;
    let clock_trait: Arc<dyn Clock> = Arc::<SystemClock>::clone(&actors.clock);
    let ledger = Arc::new(MemoryLedger::new(8, Arc::<dyn Clock>::clone(&clock_trait)));
    let ledger_trait: Arc<dyn SettlementLedger> = ledger;
    let sleeper: Arc<dyn Sleeper> = Arc::new(TokioSleeper);
    let deadline = actors.clock.now().saturating_add(Duration::from_secs(20));
    let job = |claimant: &'static str| SettleJob {
        request: request.clone(),
        claimant: Some(ClaimantKey::new(claimant).unwrap()),
        mechanism: Arc::<dyn FacilitatorMechanism>::clone(&actors.mechanism),
        ledger: Arc::<dyn SettlementLedger>::clone(&ledger_trait),
        clock: Arc::<dyn Clock>::clone(&clock_trait),
        sleeper: Arc::<dyn Sleeper>::clone(&sleeper),
        deadline,
        backoff: Backoff {
            initial: Duration::from_millis(250),
            max: Duration::from_secs(1),
        },
    };
    let first_handle = spawn_settle(&chain::TokioSpawn, job("svm-chain-settle-first"));
    let second_handle = spawn_settle(&chain::TokioSpawn, job("svm-chain-settle-second"));
    let (first, second) = tokio::join!(first_handle, second_handle);
    let first = first.unwrap();
    let second = second.unwrap();
    let successes = [first.success, second.success]
        .into_iter()
        .filter(|success| *success)
        .count();
    let duplicate = [&first, &second].into_iter().any(|response| {
        response.error_reason.as_deref() == Some(ErrorCode::DuplicateSettlement.as_str())
    });
    assert_eq!(successes, 1, "first={first:?} second={second:?}");
    assert!(duplicate, "first={first:?} second={second:?}");
    let buyer_after = rpc.token_balance(&token.buyer_ata).await;
    assert_eq!(buyer_before - buyer_after, AMOUNT);
    println!(
        "scenario concurrent-spawn-settles: ok successes={successes} duplicate={duplicate} one_landing"
    );
}

async fn wait_finalized_above(rpc: &TestRpc, target: u64) -> (u64, u64) {
    let started = Instant::now();
    let mut last_height = 0;
    let mut last_progress = Instant::now();
    loop {
        let height = rpc.block_height("finalized").await;
        if height > target {
            return (height, started.elapsed().as_secs());
        }
        if height > last_height {
            last_height = height;
            last_progress = Instant::now();
        }
        let stalled = last_progress.elapsed().as_secs();
        let elapsed = started.elapsed().as_secs();
        assert!(
            stalled <= 30,
            "finalized height stalled at {height} for {stalled}s (target {target}, elapsed {elapsed}s)"
        );
        assert!(
            elapsed <= 600,
            "finalized height {height} did not pass {target} in 600s (elapsed {elapsed}s)"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[allow(
    clippy::cognitive_complexity,
    reason = "the crash matrix intentionally walks the reservation, expiry, restart, and verification states in order"
)]
async fn crash_record_before_submit_expiry() {
    const INITIAL: u64 = 1_000_000;
    const AMOUNT: u64 = 67_000;
    let rpc = TestRpc::new(rpc_url());
    let actors = actors().await;
    let token = setup_token(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        TOKEN_PROGRAM,
        INITIAL,
    )
    .await;
    let finished = requirements(&actors, &token, AMOUNT, None);
    let request = request(&actors, finished).await;
    let settlement = actors.mechanism.settlement();
    let key = settlement.key(&request).unwrap();
    let valid_until = settlement.valid_until(&request).unwrap();
    let ttl = valid_until.saturating_since(actors.clock.now());
    let clock_trait: Arc<dyn Clock> = Arc::<SystemClock>::clone(&actors.clock);
    let ledger = Arc::new(MemoryLedger::new(8, clock_trait));
    let ledger_trait: Arc<dyn SettlementLedger> = Arc::<MemoryLedger>::clone(&ledger);
    let Reservation::Acquired(lease) = ledger_trait.reserve(&key, None, ttl).await.unwrap() else {
        panic!("fresh crash ledger was not acquired");
    };
    let prepared = settlement
        .prepare(
            &request,
            &SettleContext {
                now: actors.clock.now(),
                deadline: actors.clock.now().saturating_add(Duration::from_secs(30)),
            },
        )
        .await
        .unwrap()
        .unwrap();
    let Prepare::Transaction(prepared) = prepared else {
        panic!("exact SVM always prepares a transaction");
    };
    let broadcast = prepared.broadcast().clone();
    ledger_trait
        .record_broadcast(&lease, &broadcast)
        .await
        .unwrap();

    let pending = settle_on_ledger_with_deadline(
        &actors.mechanism,
        &actors.clock,
        &request,
        &ledger,
        actors.clock.now(),
    )
    .await;
    assert_eq!(
        pending.error_reason.as_deref(),
        Some(ErrorCode::SettlementPending.as_str())
    );
    assert_eq!(pending.transaction, broadcast.tx.as_str());

    let (_hash, prepare_last_valid) = rpc.latest_blockhash_details().await;
    let conservative_bound = prepare_last_valid.saturating_add(150);
    let (expiry_height, wait_secs) = wait_finalized_above(&rpc, conservative_bound).await;

    let expired = settle_on_ledger_with_deadline(
        &actors.mechanism,
        &actors.clock,
        &request,
        &ledger,
        actors.clock.now().saturating_add(Duration::from_secs(1)),
    )
    .await;
    assert!(!expired.success, "{expired:?}");
    assert_eq!(
        expired.error_reason.as_deref(),
        Some(ErrorCode::SettlementPending.as_str())
    );

    let fresh = fresh_mechanism(&actors);
    let fresh_settlement = fresh.settlement();
    let fresh_key = fresh_settlement.key(&request).unwrap();
    assert_eq!(fresh_key, key);
    let restart = settle_on_ledger_with_deadline(
        &fresh,
        &actors.clock,
        &request,
        &ledger,
        actors.clock.now().saturating_add(Duration::from_secs(1)),
    )
    .await;
    assert_eq!(
        restart.error_reason.as_deref(),
        Some(ErrorCode::SettlementPending.as_str())
    );
    assert_eq!(restart.transaction, broadcast.tx.as_str());

    let rejection = verify_payment(&actors.mechanism, &actors.clock, &request)
        .await
        .unwrap_err();
    assert!(
        rejection.is(&SvmErrorCode::TransactionSimulationFailed),
        "got {}",
        rejection.code()
    );
    assert_eq!(rejection.message(), Some("blockhash not found"));
    println!(
        "scenario crash-record-before-submit: ok j1={} j2={} j3={}/{} expiry_height={expiry_height} wait_secs={wait_secs}",
        expired.error_reason.clone().unwrap(),
        restart.error_reason.clone().unwrap(),
        rejection.code(),
        rejection.message().unwrap()
    );
}

async fn token_2022_transfer_fee() {
    const INITIAL: u64 = 1_000_000;
    const AMOUNT: u64 = 100_000;
    const BASIS_POINTS: u64 = 100;
    let rpc = TestRpc::new(rpc_url());
    let actors = actors().await;
    let token = setup_transfer_fee_token(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        INITIAL,
        u16::try_from(BASIS_POINTS).unwrap(),
        u64::MAX,
    )
    .await;
    let merchant_before = rpc.token_balance(&token.merchant_ata).await;
    let buyer_before = rpc.token_balance(&token.buyer_ata).await;
    let finished = requirements(&actors, &token, AMOUNT, None);
    let request = request(&actors, finished).await;
    let (_payer, transaction) = settle_payment(&actors, &request).await;
    let merchant_after = rpc.token_balance(&token.merchant_ata).await;
    let buyer_after = rpc.token_balance(&token.buyer_ata).await;
    let fee = AMOUNT * BASIS_POINTS / 10_000;
    let received = AMOUNT - fee;
    // The spec defines the outcome by the TransferChecked amount: the buyer
    // spends AMOUNT and the transfer-fee extension credits the merchant net of fee.
    assert_eq!(buyer_before - buyer_after, AMOUNT);
    assert_eq!(merchant_after - merchant_before, received);
    rpc.confirm(&transaction.parse().unwrap()).await;
    println!(
        "scenario token-2022-transfer-fee: ok transaction={transaction} amount={AMOUNT} fee={fee} merchant_received={received}"
    );
}

async fn token_2022_transfer_hook() {
    const INITIAL: u64 = 1_000_000;
    const AMOUNT: u64 = 50_000;
    let rpc = TestRpc::new(rpc_url());
    let actors = actors().await;
    let token = setup_transfer_hook_token(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        INITIAL,
        &TOKEN_PROGRAM,
    )
    .await;
    let finished = requirements(&actors, &token, AMOUNT, None);
    let request = request(&actors, finished).await;
    let rejection = verify_payment(&actors.mechanism, &actors.clock, &request)
        .await
        .unwrap_err();
    assert!(
        rejection.is(&SvmErrorCode::TransactionSimulationFailed),
        "got {}",
        rejection.code()
    );
    println!(
        "scenario token-2022-transfer-hook: ok rejection={} chain_error={}",
        rejection.code(),
        rejection.message().unwrap_or("unknown")
    );
}

/// req: SCHEME-EXACT-SVM-016
/// req: SCHEME-EXACT-SVM-017
/// req: SCHEME-EXACT-SVM-052
/// req: SCHEME-EXACT-SVM-097
/// req: SCHEME-EXACT-SVM-157
/// req: SCHEME-EXACT-SVM-187
/// req: SCHEME-EXACT-SVM-188
/// req: SCHEME-EXACT-SVM-214
/// req: SCHEME-EXACT-SVM-215
/// req: SCHEME-EXACT-SVM-216
/// req: SCHEME-EXACT-SVM-217
/// req: SCHEME-EXACT-SVM-218
/// req: SCHEME-EXACT-SVM-219
#[tokio::test(flavor = "multi_thread")]
async fn validator_chain_scenarios() {
    let Some(mut validator) = Validator::start() else {
        println!("{SKIP_MESSAGE}");
        return;
    };
    let rpc = TestRpc::new(rpc_url());
    validator.wait_ready(&rpc).await;
    spl_token_happy_path().await;
    chain_smart_wallet_top_level_payment_verifies_and_settles().await;
    chain_smart_wallet_disabled_preserves_static_rejection().await;
    chain_v0_alt_resolution_is_visible().await;
    token_2022_happy_path().await;
    ata_creation_sponsored(false).await;
    ata_creation_sponsored(true).await;
    ata_sponsorship_budget().await;
    endpoint_failover_and_identity().await;
    wrong_chain_reference_fails_closed().await;
    sponsorship_budget_fault_then_retry().await;
    sponsorship_no_creation_replay_and_concurrency().await;
    recipient_ata_missing_unmarked().await;
    memo_cases().await;
    replayed_transaction().await;
    insufficient_funds().await;
    deadline_pending_then_reconciled().await;
    concurrent_spawn_settles().await;
    crash_record_before_submit_expiry().await;
    token_2022_transfer_fee().await;
    token_2022_transfer_hook().await;
}

// ---- endpoint failover, chain identity and sponsorship budget scenarios ----

/// Builds actors whose rpc client uses `endpoint_urls` in order. When
/// `rpc_network` is given, the rpc client is fenced for that reference
/// instead of the network the mechanism serves.
async fn budget_actors(
    network: r402_core::network::Network,
    endpoint_urls: &[&str],
    config: FacilitatorConfig,
    budget: Option<Arc<CountingBudget>>,
    observer: Option<Arc<dyn r402_svm::sponsor::SponsorObserver>>,
    rpc_network: Option<r402_core::network::Network>,
) -> ChainActors {
    let buyer = Keypair::new();
    let merchant = Keypair::new();
    let fee = Keypair::new();
    let fee_address = fee.pubkey();
    let test_rpc = TestRpc::new(rpc_url());
    test_rpc.airdrop(&buyer.pubkey(), 2_000_000_000).await;
    test_rpc.airdrop(&fee.pubkey(), 2_000_000_000).await;
    let endpoints = endpoint_urls
        .iter()
        .map(|url| RpcEndpoint::parse(url).unwrap())
        .collect();
    let rpc = Arc::new(
        RpcClient::new(
            rpc_network.as_ref().unwrap_or(&network),
            endpoints,
            Arc::new(ReqwestTransport::new().unwrap()),
            rpc_config(),
        )
        .unwrap(),
    );
    let clock = Arc::new(SystemClock);
    let provider: Arc<dyn Provider> = Arc::<RpcClient>::clone(&rpc);
    let submitter: Arc<dyn Submitter> = Arc::new(RpcSubmitter::new(
        Arc::<RpcClient>::clone(&rpc),
        vec![local_signer(&fee)],
    ));
    let clock_trait: Arc<dyn Clock> = Arc::<SystemClock>::clone(&clock);
    let mut mechanism =
        ExactSvmFacilitator::new(network.clone(), provider, submitter, clock_trait, config)
            .unwrap();
    if let Some(budget) = budget {
        mechanism = mechanism.sponsor_budget(budget);
    }
    if let Some(observer) = observer {
        mechanism = mechanism.sponsor_observer(observer);
    }
    let mechanism: Arc<dyn FacilitatorMechanism> = Arc::new(mechanism);
    let provider2: Arc<dyn Provider> = Arc::<RpcClient>::clone(&rpc);
    let client = ExactSvmClient::new(
        local_signer(&buyer),
        provider2,
        Arc::new(r402_core::entropy::OsEntropy),
        ClientConfig::default(),
    )
    .unwrap();
    ChainActors {
        network,
        buyer,
        merchant,
        fee,
        fee_address,
        client,
        mechanism,
        clock,
        rpc,
    }
}

/// A client whose first endpoint refuses connections settles end to end
/// through the second, and identity probes answer the validator's values.
async fn endpoint_failover_and_identity() {
    const INITIAL: u64 = 1_000_000;
    const AMOUNT: u64 = 75_000;
    let rpc = TestRpc::new(rpc_url());
    let network = validator_network(&rpc).await;
    let actors = budget_actors(
        network,
        &[
            &format!(
                "http://{}",
                std::net::TcpListener::bind(("127.0.0.1", 0))
                    .unwrap()
                    .local_addr()
                    .unwrap()
            ),
            rpc_url(),
        ],
        FacilitatorConfig::default(),
        None,
        None,
        None,
    )
    .await;
    let genesis_raw = rpc.call("getGenesisHash", json!([])).await.unwrap();
    assert_eq!(
        actors.rpc.genesis_hash().await.unwrap().to_string(),
        genesis_raw.as_str().unwrap()
    );
    let balance_raw = rpc
        .call(
            "getBalance",
            json!([actors.fee_address.to_string(),{"commitment":"confirmed"}]),
        )
        .await
        .unwrap();
    assert_eq!(
        actors.rpc.balance(&actors.fee_address).await.unwrap(),
        balance_raw.get("value").and_then(Value::as_u64).unwrap()
    );
    let token = setup_token(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        TOKEN_PROGRAM,
        INITIAL,
    )
    .await;
    let merchant_before = rpc.token_balance(&token.merchant_ata).await;
    let finished = requirements(&actors, &token, AMOUNT, None);
    let request = request(&actors, finished).await;
    let (_payer, transaction) = settle_payment(&actors, &request).await;
    assert_eq!(
        rpc.token_balance(&token.merchant_ata).await - merchant_before,
        AMOUNT
    );
    rpc.confirm(&transaction.parse().unwrap()).await;
    println!("scenario endpoint-failover: ok settled through the second endpoint");
}

/// A mechanism whose rpc client is configured for another chain reference
/// fails closed: verify answers a fault and settle transmits nothing.
async fn wrong_chain_reference_fails_closed() {
    const INITIAL: u64 = 1_000_000;
    const AMOUNT: u64 = 75_000;
    let rpc = TestRpc::new(rpc_url());
    let wrong: r402_core::network::Network =
        "solana:AtWTRABZaYq6iMfeYKouRu166VU2xqa1".parse().unwrap();
    // correct actors build the payment; only the mechanism's rpc client is
    // misconfigured for another chain reference, sharing the fee keypair so
    // the payload is otherwise acceptable
    let good = actors().await;
    let token = setup_token(
        &rpc,
        &good.buyer,
        &good.merchant.pubkey(),
        TOKEN_PROGRAM,
        INITIAL,
    )
    .await;
    let merchant_before = rpc.token_balance(&token.merchant_ata).await;
    let fee_before = rpc.lamports(&good.fee_address).await;
    let network = validator_network(&rpc).await;
    let wrong_rpc = Arc::new(
        RpcClient::new(
            &wrong,
            vec![RpcEndpoint::parse(rpc_url()).unwrap()],
            Arc::new(ReqwestTransport::new().unwrap()),
            rpc_config(),
        )
        .unwrap(),
    );
    let provider: Arc<dyn Provider> = Arc::<RpcClient>::clone(&wrong_rpc);
    let submitter: Arc<dyn Submitter> = Arc::new(RpcSubmitter::new(
        Arc::<RpcClient>::clone(&wrong_rpc),
        vec![local_signer(&good.fee)],
    ));
    let clock_trait: Arc<dyn Clock> = Arc::<SystemClock>::clone(&good.clock);
    let mechanism: Arc<dyn FacilitatorMechanism> = Arc::new(
        ExactSvmFacilitator::new(
            network,
            provider,
            submitter,
            clock_trait,
            FacilitatorConfig::default(),
        )
        .unwrap(),
    );
    let finished = requirements(&good, &token, AMOUNT, None);
    let request = request(&good, finished).await;
    let outcome = mechanism
        .verify(
            &request,
            &VerifyContext {
                now: good.clock.now(),
            },
        )
        .await;
    assert!(outcome.is_err(), "verify must fault, got {outcome:?}");
    let ledger_clock: Arc<dyn Clock> = Arc::<SystemClock>::clone(&good.clock);
    let ledger = Arc::new(MemoryLedger::new(8, ledger_clock));
    let ledger_trait: Arc<dyn SettlementLedger> = Arc::<MemoryLedger>::clone(&ledger);
    let claimant = ClaimantKey::new("svm-chain-settle-wrong").unwrap();
    let settled = settle::settle(
        &request,
        Some(&claimant),
        mechanism.settlement(),
        ledger_trait.as_ref(),
        good.clock.as_ref(),
        &TokioSleeper,
        good.clock.now().saturating_add(Duration::from_secs(10)),
        Backoff {
            initial: Duration::from_millis(100),
            max: Duration::from_millis(200),
        },
    )
    .await;
    assert!(settled.is_err(), "settle must fault, got {settled:?}");
    assert_eq!(
        rpc.token_balance(&token.merchant_ata).await,
        merchant_before
    );
    assert_eq!(rpc.lamports(&good.fee_address).await, fee_before);
    println!("scenario wrong-chain-reference: ok verify and settle fault, nothing sent");
}

/// A counting budget for the sponsorship scenarios.
struct CountingBudget {
    charges: std::sync::Mutex<usize>,
    fault_first: bool,
}

impl r402_svm::sponsor::SponsorBudget for CountingBudget {
    fn charge<'a>(
        &'a self,
        _: &'a r402_core::network::Network,
        _: &'a Address,
        _: usize,
    ) -> r402_core::BoxFuture<'a, Result<bool, r402_core::error::Fault>> {
        let mut charges = self.charges.lock().unwrap();
        *charges += 1;
        let fault = self.fault_first && *charges == 1;
        drop(charges);
        Box::pin(async move {
            if fault {
                Err(r402_core::error::Fault::bare(
                    r402_core::error::FaultKind::Network,
                ))
            } else {
                Ok(true)
            }
        })
    }
}

fn sponsored_config() -> FacilitatorConfig {
    let mut config = FacilitatorConfig::default();
    config.policy.ata_creation_sponsored = true;
    config
}

async fn sponsored_request(actors: &ChainActors, rpc: &TestRpc) -> (TestToken, PaymentRequest) {
    const INITIAL: u64 = 1_000_000;
    const AMOUNT: u64 = 75_000;
    let token = setup_token_without_merchant(
        rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        TOKEN_PROGRAM,
        INITIAL,
    )
    .await;
    let extra = Some(object(&json!({"ataCreationRequired": true})));
    let finished = requirements(actors, &token, AMOUNT, extra);
    let request = request(actors, finished).await;
    (token, request)
}

async fn settle_direct(
    actors: &ChainActors,
    request: &PaymentRequest,
    ledger: &Arc<MemoryLedger>,
) -> Result<SettleResponse, r402_core::error::Fault> {
    let ledger_trait: Arc<dyn SettlementLedger> = Arc::<MemoryLedger>::clone(ledger);
    let claimant = ClaimantKey::new("svm-chain-settle-budget").unwrap();
    settle::settle(
        request,
        Some(&claimant),
        actors.mechanism.settlement(),
        ledger_trait.as_ref(),
        actors.clock.as_ref(),
        &TokioSleeper,
        actors.clock.now().saturating_add(Duration::from_secs(30)),
        Backoff {
            initial: Duration::from_millis(250),
            max: Duration::from_secs(1),
        },
    )
    .await
}

/// A budget fault in prepare faults the settle, sends nothing and releases
/// the reservation: a retry on the same ledger then succeeds and charges
/// again.
async fn sponsorship_budget_fault_then_retry() {
    let rpc = TestRpc::new(rpc_url());
    let network = validator_network(&rpc).await;
    let budget = Arc::new(CountingBudget {
        charges: std::sync::Mutex::new(0),
        fault_first: true,
    });
    let actors = budget_actors(
        network,
        &[rpc_url()],
        sponsored_config(),
        Some(Arc::clone(&budget)),
        None,
        None,
    )
    .await;
    let (_token, request) = sponsored_request(&actors, &rpc).await;
    verify_payment(&actors.mechanism, &actors.clock, &request)
        .await
        .unwrap();
    let clock_trait: Arc<dyn Clock> = Arc::<SystemClock>::clone(&actors.clock);
    let ledger = Arc::new(MemoryLedger::new(8, clock_trait));
    let first = settle_direct(&actors, &request, &ledger).await;
    assert!(first.is_err(), "the faulting budget faults the settle");
    let second = settle_direct(&actors, &request, &ledger).await;
    assert!(
        second.as_ref().is_ok_and(|response| response.success),
        "the retry on the same ledger succeeds: {second:?}"
    );
    assert_eq!(*budget.charges.lock().unwrap(), 2);
    println!("scenario sponsorship-budget-fault: ok retry charged once more on the same ledger");
}

/// A payment without ata creation never consults the budget; a replay of a
/// settled payment does not charge again; concurrent settles charge once.
#[allow(
    clippy::cognitive_complexity,
    reason = "three independent counting-budget scenarios in one validator boot"
)]
async fn sponsorship_no_creation_replay_and_concurrency() {
    const INITIAL: u64 = 1_000_000;
    const AMOUNT: u64 = 75_000;
    let rpc = TestRpc::new(rpc_url());
    let network = validator_network(&rpc).await;

    // no creation: the merchant ata exists, the budget is never called
    let budget = Arc::new(CountingBudget {
        charges: std::sync::Mutex::new(0),
        fault_first: false,
    });
    let actors = budget_actors(
        network.clone(),
        &[rpc_url()],
        sponsored_config(),
        Some(Arc::clone(&budget)),
        None,
        None,
    )
    .await;
    let token = setup_token(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        TOKEN_PROGRAM,
        INITIAL,
    )
    .await;
    let finished = requirements(&actors, &token, AMOUNT, None);
    let plain_request = request(&actors, finished).await;
    verify_payment(&actors.mechanism, &actors.clock, &plain_request)
        .await
        .unwrap();
    let clock_trait: Arc<dyn Clock> = Arc::<SystemClock>::clone(&actors.clock);
    let plain_ledger = Arc::new(MemoryLedger::new(8, clock_trait));
    let plain = settle_direct(&actors, &plain_request, &plain_ledger).await;
    assert!(plain.is_ok_and(|response| response.success));
    assert_eq!(*budget.charges.lock().unwrap(), 0, "no creation, no charge");

    // replay: same payment, same ledger — the duplicate never reaches prepare
    let replay_budget = Arc::new(CountingBudget {
        charges: std::sync::Mutex::new(0),
        fault_first: false,
    });
    let replay_actors = budget_actors(
        network,
        &[rpc_url()],
        sponsored_config(),
        Some(Arc::clone(&replay_budget)),
        None,
        None,
    )
    .await;
    let (_replay_token, replay_request) = sponsored_request(&replay_actors, &rpc).await;
    verify_payment(
        &replay_actors.mechanism,
        &replay_actors.clock,
        &replay_request,
    )
    .await
    .unwrap();
    let replay_clock: Arc<dyn Clock> = Arc::<SystemClock>::clone(&replay_actors.clock);
    let replay_ledger = Arc::new(MemoryLedger::new(8, replay_clock));
    let first = settle_direct(&replay_actors, &replay_request, &replay_ledger).await;
    assert!(first.is_ok_and(|response| response.success));
    assert_eq!(*replay_budget.charges.lock().unwrap(), 1);
    let replayed = settle_direct(&replay_actors, &replay_request, &replay_ledger).await;
    assert!(replayed.is_ok(), "replay resolves: {replayed:?}");
    assert_eq!(
        *replay_budget.charges.lock().unwrap(),
        1,
        "a replay of the settled payment does not charge again"
    );

    // concurrency: two settles of one payment on one ledger charge once
    let concurrent_budget = Arc::new(CountingBudget {
        charges: std::sync::Mutex::new(0),
        fault_first: false,
    });
    let concurrent_actors = budget_actors(
        validator_network(&rpc).await,
        &[rpc_url()],
        sponsored_config(),
        Some(Arc::clone(&concurrent_budget)),
        None,
        None,
    )
    .await;
    let (_concurrent_token, concurrent_request) = sponsored_request(&concurrent_actors, &rpc).await;
    verify_payment(
        &concurrent_actors.mechanism,
        &concurrent_actors.clock,
        &concurrent_request,
    )
    .await
    .unwrap();
    let concurrent_clock: Arc<dyn Clock> = Arc::<SystemClock>::clone(&concurrent_actors.clock);
    let concurrent_ledger = Arc::new(MemoryLedger::new(8, concurrent_clock));
    let (one, two) = tokio::join!(
        settle_direct(&concurrent_actors, &concurrent_request, &concurrent_ledger),
        settle_direct(&concurrent_actors, &concurrent_request, &concurrent_ledger),
    );
    let one_ok = one.is_ok_and(|response| response.success);
    let two_ok = two.is_ok_and(|response| response.success);
    assert!(one_ok || two_ok, "at least one concurrent settle succeeds");
    assert_eq!(
        *concurrent_budget.charges.lock().unwrap(),
        1,
        "two concurrent settles of one payment charge once"
    );
    println!("scenario sponsorship-counting: ok no-creation 0, replay 1, concurrent 1");
}
