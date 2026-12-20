//! Shared upto facilitator test fixtures.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use alloy_primitives::{Address, B256, Bytes, U256, address, keccak256};
use alloy_signer::SignerSync as _;
use alloy_signer_local::PrivateKeySigner;
use r402_core::BoxFuture;
use r402_core::error::Fault;
use r402_core::mechanism::VerifyContext;
use r402_core::settlement::SettleContext;
use r402_core::time::UnixTime;
use r402_core::wire::{PaymentPayload, PaymentRequest, PaymentRequirements};

use crate::provider::{
    CallOutcome, CallRequest, FeeData, Log, Provider, Receipt, SendOutcome, SendRejection,
};
use crate::submitter::{AccountSubmitter, FacilitatorAccount, FeePolicy, SignedTx, TxRequest};
use crate::upto::verify::UptoEvmFacilitator;
use crate::wire::{
    Eip3009Authorization, TokenPermissions, UptoEip3009Payload, UptoPermit2Authorization,
    UptoPermit2Payload, UptoPermit2Witness, upto_eip3009_nonce_commitment,
};

pub(crate) const PAYER: Address = address!("f39Fd6e51aad88F6F4ce6aB8827279cffFb92266");
pub(crate) const FACILITATOR: Address = address!("70997970C51812dc3A010C7d01b50e0d17dc79C8");
pub(crate) const OTHER_ACCOUNT: Address = address!("3C44CdDdB6a900fa2b585dd299e03d12FA4293BC");
pub(crate) const ASSET: Address = address!("036CbD53842c5426634e7929541eC2318f3dCF7e");
pub(crate) const PAY_TO: Address = address!("209693Bc6afc0C5328bA36FaF03C514EF312287C");
pub(crate) const PAYER_KEY: &str =
    "ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
pub(crate) const FACILITATOR_KEY: &str =
    "59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d";
pub(crate) const OTHER_KEY: &str =
    "5de4111afa1a4b94908f83103eb1f1706367c2e68ca870fc3fb9a804cdab365a";
pub(crate) const MAX_AMOUNT: u64 = 10_000;
pub(crate) const NOW: u64 = 100;

#[derive(Clone)]
pub(crate) struct ProviderState {
    pub(crate) codes: BTreeMap<Address, Bytes>,
    pub(crate) responses: BTreeMap<[u8; 4], Bytes>,
    pub(crate) exact_responses: BTreeMap<Bytes, Bytes>,
    pub(crate) reverts: BTreeSet<[u8; 4]>,
    pub(crate) estimate: Result<u64, Bytes>,
    pub(crate) estimate_calls: usize,
    pub(crate) estimate_froms: Vec<Option<Address>>,
    pub(crate) send_outcome: SendOutcome,
    pub(crate) sent: usize,
    pub(crate) raws: Vec<Bytes>,
    pub(crate) receipt: Option<Receipt>,
    pub(crate) input: Option<(Address, Bytes)>,
    pub(crate) head: u64,
    pub(crate) nonces: BTreeMap<Address, u64>,
    pub(crate) calls: Vec<(Address, Option<Address>, [u8; 4], Bytes)>,
}

pub(crate) struct TestProvider {
    pub(crate) state: Mutex<ProviderState>,
}

impl Default for TestProvider {
    fn default() -> Self {
        let mut codes = BTreeMap::new();
        for address in [
            ASSET,
            crate::networks::UPTO_PERMIT2_PROXY,
            crate::networks::UPTO_ERC3009_PROXY,
            crate::networks::PERMIT2,
        ] {
            codes.insert(address, Bytes::from_static(&[1]));
        }
        Self {
            state: Mutex::new(ProviderState {
                codes,
                responses: BTreeMap::new(),
                exact_responses: BTreeMap::new(),
                reverts: BTreeSet::new(),
                estimate: Ok(50_000),
                estimate_calls: 0,
                estimate_froms: Vec::new(),
                send_outcome: SendOutcome::Accepted,
                sent: 0,
                raws: Vec::new(),
                receipt: None,
                input: None,
                head: 20,
                nonces: BTreeMap::new(),
                calls: Vec::new(),
            }),
        }
    }
}

impl TestProvider {
    pub(crate) fn set_code(&self, address: Address, code: Bytes) {
        self.state.lock().unwrap().codes.insert(address, code);
    }

    pub(crate) fn set_word(&self, signature: &str, word: U256) {
        self.state.lock().unwrap().responses.insert(
            crate::settle::selector(signature),
            Bytes::from(word.to_be_bytes::<32>().to_vec()),
        );
    }

    pub(crate) fn set_bytes(&self, signature: &str, bytes: Bytes) {
        self.state
            .lock()
            .unwrap()
            .responses
            .insert(crate::settle::selector(signature), bytes);
    }

    pub(crate) fn set_exact_response(&self, data: Bytes, response: Bytes) {
        self.state
            .lock()
            .unwrap()
            .exact_responses
            .insert(data, response);
    }

    pub(crate) fn revert_selector(&self, signature: &str) {
        self.state
            .lock()
            .unwrap()
            .reverts
            .insert(crate::settle::selector(signature));
    }

    pub(crate) fn state(&self) -> ProviderState {
        self.state.lock().unwrap().clone()
    }
}

pub(crate) const UPTO_SETTLE_SIGNATURE: &str =
    "settle(((address,uint256),uint256,uint256),uint256,address,(address,address,uint256),bytes)";

impl Provider for TestProvider {
    fn chain_id(&self) -> BoxFuture<'_, Result<u64, Fault>> {
        Box::pin(async { Ok(84_532) })
    }

    fn balance(&self, _: Address) -> BoxFuture<'_, Result<U256, Fault>> {
        Box::pin(async { Ok(U256::from(1_000_000_000_000_000_000_u128)) })
    }

    fn code(&self, address: Address) -> BoxFuture<'_, Result<Bytes, Fault>> {
        let value = self
            .state
            .lock()
            .unwrap()
            .codes
            .get(&address)
            .cloned()
            .unwrap_or_default();
        Box::pin(async move { Ok(value) })
    }

    fn call<'a>(&'a self, request: &'a CallRequest) -> BoxFuture<'a, Result<CallOutcome, Fault>> {
        let selector = request
            .data
            .get(..4)
            .and_then(|part| <[u8; 4]>::try_from(part).ok())
            .unwrap_or([0; 4]);
        let (reverted, response) = {
            let state = self.state.lock().unwrap();
            let reverted = state.reverts.contains(&selector);
            let response = state
                .exact_responses
                .get(&request.data)
                .cloned()
                .or_else(|| state.responses.get(&selector).cloned());
            drop(state);
            self.state.lock().unwrap().calls.push((
                request.to,
                request.from,
                selector,
                request.data.clone(),
            ));
            (reverted, response)
        };
        Box::pin(async move {
            if reverted {
                return Ok(CallOutcome::Reverted(Bytes::new()));
            }
            if let Some(response) = response {
                return Ok(CallOutcome::Success(response));
            }
            let allowance = crate::settle::selector("allowance(address,address)");
            let balance = crate::settle::selector("balanceOf(address)");
            if selector == allowance || selector == balance {
                return Ok(CallOutcome::Success(Bytes::from(
                    U256::from(1_000_000_u64).to_be_bytes::<32>().to_vec(),
                )));
            }
            Ok(CallOutcome::Success(Bytes::from(
                U256::ZERO.to_be_bytes::<32>().to_vec(),
            )))
        })
    }

    fn estimate_gas<'a>(
        &'a self,
        request: &'a CallRequest,
    ) -> BoxFuture<'a, Result<Result<u64, Bytes>, Fault>> {
        let estimate = {
            let mut state = self.state.lock().unwrap();
            state.estimate_calls += 1;
            state.estimate_froms.push(request.from);
            state.estimate.clone()
        };
        Box::pin(async move { Ok(estimate) })
    }

    fn fees(&self) -> BoxFuture<'_, Result<FeeData, Fault>> {
        Box::pin(async {
            Ok(FeeData {
                base_fee: Some(1),
                priority_fee: 1,
                gas_price: 2,
            })
        })
    }

    fn nonce(&self, account: Address, _: bool) -> BoxFuture<'_, Result<u64, Fault>> {
        let nonce = self
            .state
            .lock()
            .unwrap()
            .nonces
            .get(&account)
            .copied()
            .unwrap_or(0);
        Box::pin(async move { Ok(nonce) })
    }

    fn send_raw<'a>(&'a self, raw: &'a Bytes) -> BoxFuture<'a, Result<SendOutcome, Fault>> {
        let outcome = {
            let mut state = self.state.lock().unwrap();
            state.sent += 1;
            state.raws.push(raw.clone());
            state.send_outcome
        };
        Box::pin(async move { Ok(outcome) })
    }

    fn transaction_input(&self, _: B256) -> BoxFuture<'_, Result<Option<(Address, Bytes)>, Fault>> {
        let input = self.state.lock().unwrap().input.clone();
        Box::pin(async move { Ok(input) })
    }

    fn receipt(&self, _: B256) -> BoxFuture<'_, Result<Option<Receipt>, Fault>> {
        let receipt = self.state.lock().unwrap().receipt.clone();
        Box::pin(async move { Ok(receipt) })
    }

    fn block_number(&self) -> BoxFuture<'_, Result<u64, Fault>> {
        let head = self.state.lock().unwrap().head;
        Box::pin(async move { Ok(head) })
    }
}

pub(crate) struct RecordingSubmitter {
    inner: AccountSubmitter,
    requests: Mutex<Vec<TxRequest>>,
}

impl RecordingSubmitter {
    pub(crate) fn new(provider: Arc<TestProvider>) -> Option<Self> {
        let accounts = [FACILITATOR_KEY, OTHER_KEY]
            .into_iter()
            .filter_map(|key| FacilitatorAccount::from_hex(key).ok())
            .collect();
        let inner = AccountSubmitter::new(
            accounts,
            provider,
            FeePolicy {
                max_fee_per_gas: 1_000,
                max_priority_fee_per_gas: 100,
                legacy: false,
            },
            &"eip155:84532".parse().ok()?,
        )?;
        Some(Self {
            inner,
            requests: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn requests(&self) -> Vec<TxRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl crate::submitter::Submitter for RecordingSubmitter {
    fn accounts(&self) -> Vec<Address> {
        self.inner.accounts()
    }

    fn chain_id(&self) -> u64 {
        self.inner.chain_id()
    }

    fn sign<'a>(
        &'a self,
        request: &'a TxRequest,
        ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<SignedTx, Fault>> {
        Box::pin(async move {
            self.requests.lock().unwrap().push(request.clone());
            self.inner.sign(request, ctx).await
        })
    }

    fn send<'a>(
        &'a self,
        tx: &'a SignedTx,
        ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Result<(), SendRejection>, Fault>> {
        self.inner.send(tx, ctx)
    }
}

pub(crate) fn authorization() -> UptoPermit2Authorization {
    UptoPermit2Authorization {
        permitted: TokenPermissions {
            token: ASSET,
            amount: U256::from(MAX_AMOUNT),
        },
        from: PAYER,
        spender: crate::networks::UPTO_PERMIT2_PROXY,
        nonce: U256::from(7),
        deadline: U256::from(200),
        witness: UptoPermit2Witness {
            to: PAY_TO,
            facilitator: FACILITATOR,
            valid_after: U256::from(90),
        },
    }
}

pub(crate) fn signed_payload(authorization: UptoPermit2Authorization) -> UptoPermit2Payload {
    let typed = crate::eip712::TypedData::upto_permit2(84_532, &authorization);
    let key = alloy_primitives::hex::decode_to_array::<_, 32>(PAYER_KEY).unwrap();
    let signer = PrivateKeySigner::from_slice(&key).unwrap();
    let signature = signer.sign_hash_sync(&typed.signing_hash()).unwrap();
    UptoPermit2Payload {
        signature: Bytes::copy_from_slice(&signature.as_bytes()),
        permit2_authorization: authorization,
    }
}

pub(crate) fn payload() -> UptoPermit2Payload {
    signed_payload(authorization())
}

pub(crate) const EIP3009_SALT: B256 = B256::new([7; 32]);

/// The default EIP-3009 upto authorization: value 10 000, validAfter 90 and
/// validBefore 200 with the committed nonce. Both bounds are exclusive, so
/// the valid instants are 91..=199.
pub(crate) fn eip3009_authorization() -> Eip3009Authorization {
    Eip3009Authorization {
        from: PAYER,
        to: crate::networks::UPTO_ERC3009_PROXY,
        value: U256::from(MAX_AMOUNT),
        valid_after: U256::from(90),
        valid_before: U256::from(200),
        nonce: upto_eip3009_nonce_commitment(84_532, ASSET, PAY_TO, FACILITATOR, EIP3009_SALT),
    }
}

pub(crate) fn signed_eip3009_payload(authorization: Eip3009Authorization) -> UptoEip3009Payload {
    let typed = crate::eip712::TypedData::upto_eip3009(
        "USDC".to_owned(),
        "2".to_owned(),
        84_532,
        ASSET,
        &authorization,
    );
    let key = alloy_primitives::hex::decode_to_array::<_, 32>(PAYER_KEY).unwrap();
    let signer = PrivateKeySigner::from_slice(&key).unwrap();
    let signature = signer.sign_hash_sync(&typed.signing_hash()).unwrap();
    UptoEip3009Payload {
        signature: Bytes::copy_from_slice(&signature.as_bytes()),
        authorization,
        salt: EIP3009_SALT,
    }
}

pub(crate) fn eip3009_payload() -> UptoEip3009Payload {
    signed_eip3009_payload(eip3009_authorization())
}

fn eip3009_requirements_amounts(
    accepted_amount: &str,
    requirements_amount: &str,
) -> (PaymentRequirements, PaymentRequirements) {
    let (mut accepted, mut requirements) =
        requirements_amounts(accepted_amount, requirements_amount, Some("eip3009"));
    for extra in [
        accepted.extra.as_mut().unwrap(),
        requirements.extra.as_mut().unwrap(),
    ] {
        extra.insert(
            "name".to_owned(),
            serde_json::Value::String("USDC".to_owned()),
        );
        extra.insert(
            "version".to_owned(),
            serde_json::Value::String("2".to_owned()),
        );
    }
    (accepted, requirements)
}

pub(crate) fn eip3009_request_with_amounts(
    payload: UptoEip3009Payload,
    accepted_amount: &str,
    requirements_amount: &str,
) -> PaymentRequest {
    let (accepted, requirements) =
        eip3009_requirements_amounts(accepted_amount, requirements_amount);
    PaymentRequest {
        x402_version: Default::default(),
        payment_payload: PaymentPayload {
            x402_version: Default::default(),
            resource: None,
            accepted,
            payload: payload.to_object(),
            extensions: None,
        },
        payment_requirements: requirements,
    }
}

pub(crate) fn eip3009_request(payload: UptoEip3009Payload) -> PaymentRequest {
    eip3009_request_with_amounts(payload, "10000", "10000")
}

pub(crate) fn eip3009_settle_request(payload: UptoEip3009Payload, amount: &str) -> PaymentRequest {
    eip3009_request_with_amounts(payload, "10000", amount)
}

fn requirements_amounts(
    accepted_amount: &str,
    requirements_amount: &str,
    method: Option<&str>,
) -> (PaymentRequirements, PaymentRequirements) {
    let mut extra = serde_json::Map::new();
    if let Some(method) = method {
        extra.insert(
            "assetTransferMethod".to_owned(),
            serde_json::Value::String(method.to_owned()),
        );
    }
    extra.insert(
        "facilitatorAddress".to_owned(),
        serde_json::Value::String(FACILITATOR.to_string()),
    );
    let mut accepted = PaymentRequirements {
        scheme: "upto".parse().unwrap(),
        network: "eip155:84532".parse().unwrap(),
        amount: accepted_amount.parse().unwrap(),
        asset: ASSET.to_string(),
        pay_to: PAY_TO.to_string(),
        max_timeout_seconds: 60,
        extra: Some(extra.clone()),
    };
    let mut requirements = accepted.clone();
    requirements.amount = requirements_amount.parse().unwrap();
    accepted.amount = accepted_amount.parse().unwrap();
    (accepted, requirements)
}

pub(crate) fn request_with_amounts(
    payload: UptoPermit2Payload,
    accepted_amount: &str,
    requirements_amount: &str,
    method: Option<&str>,
) -> PaymentRequest {
    let (accepted, requirements) =
        requirements_amounts(accepted_amount, requirements_amount, method);
    PaymentRequest {
        x402_version: Default::default(),
        payment_payload: PaymentPayload {
            x402_version: Default::default(),
            resource: None,
            accepted,
            payload: payload.to_object(),
            extensions: None,
        },
        payment_requirements: requirements,
    }
}

pub(crate) fn request(payload: UptoPermit2Payload) -> PaymentRequest {
    request_with_amounts(payload, "10000", "10000", Some("permit2"))
}

pub(crate) fn settle_request(payload: UptoPermit2Payload, amount: &str) -> PaymentRequest {
    request_with_amounts(payload, "10000", amount, Some("permit2"))
}

pub(crate) fn make_facilitator(
    provider: Arc<TestProvider>,
) -> (UptoEvmFacilitator, Arc<RecordingSubmitter>) {
    let submitter = Arc::new(RecordingSubmitter::new(provider.clone()).unwrap());
    let facilitator = UptoEvmFacilitator::new(
        "eip155:84532".parse().unwrap(),
        crate::verify::ChainConfig {
            provider,
            confirmations: 1,
            legacy: false,
            max_fee_per_gas: 1_000,
            max_priority_fee_per_gas: 100,
            gas_cap: 1_000_000,
        },
        submitter.clone(),
    )
    .unwrap();
    (facilitator, submitter)
}

pub(crate) const fn verify_ctx(now: u64) -> VerifyContext {
    VerifyContext {
        now: UnixTime::from_secs(now),
    }
}

pub(crate) const fn settle_ctx(now: u64) -> SettleContext {
    SettleContext {
        now: UnixTime::from_secs(now),
        deadline: UnixTime::from_secs(now + 30),
    }
}

pub(crate) fn topic(address: Address) -> B256 {
    let mut word = [0_u8; 32];
    word[12..].copy_from_slice(address.as_slice());
    B256::from(word)
}

pub(crate) fn settled_log() -> Log {
    Log {
        address: crate::networks::UPTO_PERMIT2_PROXY,
        topics: vec![keccak256(b"Settled()")],
        data: Bytes::new(),
    }
}

pub(crate) fn transfer_log(token: Address, from: Address, to: Address, value: U256) -> Log {
    Log {
        address: token,
        topics: vec![
            keccak256("Transfer(address,address,uint256)".as_bytes()),
            topic(from),
            topic(to),
        ],
        data: Bytes::from(value.to_be_bytes::<32>().to_vec()),
    }
}

pub(crate) const fn receipt(logs: Vec<Log>) -> Receipt {
    Receipt {
        status: true,
        from: FACILITATOR,
        to: Some(crate::networks::UPTO_PERMIT2_PROXY),
        block_number: 10,
        logs,
    }
}

pub(crate) fn upto_input(amount: U256) -> Bytes {
    crate::upto::settle::upto_permit2_settle(&authorization(), amount, Bytes::from(vec![7; 65]))
}

/// The proxy's rich `Settled` event log for an EIP-3009 upto settlement.
pub(crate) fn eip3009_settled_log(
    token: Address,
    payer: Address,
    pay_to: Address,
    nonce: B256,
    amount: U256,
    refund: U256,
) -> Log {
    let mut data = nonce.as_slice().to_vec();
    data.extend_from_slice(&amount.to_be_bytes::<32>());
    data.extend_from_slice(&refund.to_be_bytes::<32>());
    Log {
        address: crate::networks::UPTO_ERC3009_PROXY,
        topics: vec![
            keccak256(b"Settled(address,address,address,bytes32,uint256,uint256)"),
            topic(token),
            topic(payer),
            topic(pay_to),
        ],
        data: Bytes::from(data),
    }
}

/// A settlement receipt for a transaction to the canonical ERC-3009 proxy.
pub(crate) const fn eip3009_receipt(logs: Vec<Log>) -> Receipt {
    Receipt {
        status: true,
        from: FACILITATOR,
        to: Some(crate::networks::UPTO_ERC3009_PROXY),
        block_number: 10,
        logs,
    }
}

/// Calldata of the default authorization settled for `amount`.
pub(crate) fn eip3009_input(amount: U256) -> Bytes {
    crate::upto::settle::upto_eip3009_settle(
        ASSET,
        &eip3009_authorization(),
        PAY_TO,
        FACILITATOR,
        EIP3009_SALT,
        amount,
        Bytes::from(vec![7; 65]),
    )
}

/// A valid receipt for the default authorization settled for `amount`:
/// pull, payment and — when partial — refund legs plus the rich `Settled`.
pub(crate) fn eip3009_valid_receipt(amount: u64) -> Receipt {
    let value = U256::from(MAX_AMOUNT);
    let amount = U256::from(amount);
    let refund = value - amount;
    let mut logs = vec![
        eip3009_settled_log(
            ASSET,
            PAYER,
            PAY_TO,
            eip3009_authorization().nonce,
            amount,
            refund,
        ),
        transfer_log(ASSET, PAYER, crate::networks::UPTO_ERC3009_PROXY, value),
        transfer_log(ASSET, crate::networks::UPTO_ERC3009_PROXY, PAY_TO, amount),
    ];
    if refund != U256::ZERO {
        logs.push(transfer_log(
            ASSET,
            crate::networks::UPTO_ERC3009_PROXY,
            PAYER,
            refund,
        ));
    }
    eip3009_receipt(logs)
}
