//! Shared in-memory transport driver for the SVM RPC fuzz targets.

use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use r402_core::entropy::Entropy;
use r402_core::error::Fault;
use r402_core::network::Network;
use r402_core::time::UnixTime;
use r402_svm::networks::SOLANA_DEVNET;
use r402_svm::provider::Provider;
use r402_svm::rpc::{RpcClient, RpcConfig};
use r402_testkit::runtime::ManualRuntime;
use r402_testkit::time::ManualClock;
use r402_transport::{Endpoint, HttpTransport, Request, Response, TransportError};
use solana_keypair::{Keypair, Signer as _};

struct ZeroEntropy;

impl Entropy for ZeroEntropy {
    fn fill(&self, out: &mut [u8]) -> Result<(), Fault> {
        out.fill(0);
        Ok(())
    }
}

struct BodyTransport {
    body: Vec<u8>,
    calls: AtomicUsize,
}

impl BodyTransport {
    fn new(body: Vec<u8>) -> Self {
        Self {
            body,
            calls: AtomicUsize::new(0),
        }
    }
}

impl HttpTransport for BodyTransport {
    fn send<'a>(
        &'a self,
        _request: Request<'a>,
    ) -> r402_core::BoxFuture<'a, Result<Response, TransportError>> {
        let call = self.calls.fetch_add(1, Ordering::Relaxed);
        let body = if call == 0 {
            let reference = SOLANA_DEVNET
                .strip_prefix("solana:")
                .unwrap_or(SOLANA_DEVNET);
            serde_json::to_vec(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": reference,
            }))
            .unwrap_or_default()
        } else {
            self.body.clone()
        };
        Box::pin(async move { Ok(Response { status: 200, body }) })
    }
}

fn drive_rpc(body: Vec<u8>, confirmed_transaction: bool) {
    let clock = Arc::new(ManualClock::new(UnixTime::from_secs(0)));
    let runtime = ManualRuntime::new(Arc::clone(&clock));
    runtime.block_on(async move {
        let Ok(network) = Network::from_str(SOLANA_DEVNET) else {
            return;
        };
        let Ok(endpoint) = Endpoint::parse("http://127.0.0.1") else {
            return;
        };
        let transport = Arc::new(BodyTransport::new(body));
        let config = RpcConfig {
            timeout: Duration::from_millis(10),
            read_retries: 0,
            max_response_bytes: 1_048_576,
            sleeper: clock,
            entropy: Arc::new(ZeroEntropy),
        };
        let Ok(client) = RpcClient::new(&network, vec![endpoint], transport, config) else {
            return;
        };
        if confirmed_transaction {
            let signature =
                Keypair::new_from_array([7; 32]).sign_message(&fixture_message().serialize());
            let _ = client
                .confirmed_transaction(&signature, r402_svm::provider::Commitment::Confirmed)
                .await;
        } else {
            let _ = client.simulate(b"transaction", false, true).await;
        }
    });
}

/// Drives an SVM evidence RPC method through `RpcClient` with `body` as
/// the response returned after the chain-identity gate.
pub fn drive_svm_rpc(body: Vec<u8>, confirmed_transaction: bool) {
    drive_rpc(body, confirmed_transaction);
}

pub fn fixture_message() -> solana_message::VersionedMessage {
    let mut message = solana_message::Message::default();
    message.header.num_required_signatures = 1;
    message
        .account_keys
        .push(Keypair::new_from_array([7; 32]).pubkey());
    solana_message::VersionedMessage::Legacy(message)
}
