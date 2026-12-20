//! Buyer-side `eip2612GasSponsoring` support shared by the exact and upto
//! clients.
//!
//! The extension is opportunistic: the client adds permit data only when
//! the server declared the extension, the buyer configured a chain reader,
//! the requirements carry the token domain, and the Permit2 allowance is
//! insufficient. Every other case — including read and signer failures —
//! falls back to the plain payload silently, matching upstream's
//! warn-and-continue semantics: a buyer without reads simply cannot use
//! gas sponsoring, and the payment remains payable whenever allowance
//! exists.

use alloy_primitives::{Address, U256};
use r402_core::wire::{Extensions, Object};
use serde_json::Value;

use crate::client::Signer;
use crate::eip712::{Eip2612PermitMessage, TypedData};
use crate::networks::PERMIT2;
use crate::provider::{CallOutcome, CallRequest, Provider};

/// Reads one 32-byte word. Any failure — transport, revert or a short
/// response — is `None`: the extension is skipped, never hard errors.
async fn read_u256(
    provider: &dyn Provider,
    to: Address,
    data: alloy_primitives::Bytes,
) -> Option<U256> {
    let outcome = provider
        .call(&CallRequest {
            from: None,
            to,
            data,
        })
        .await
        .ok()?;
    let CallOutcome::Success(bytes) = outcome else {
        return None;
    };
    let word = bytes
        .get(..32)
        .and_then(|part| <[u8; 32]>::try_from(part).ok())?;
    Some(U256::from_be_bytes(word))
}

/// Builds the extension overlay for one permit2 payload, or `None` when the
/// extension does not apply. See the module documentation for the exact
/// fallback semantics.
#[allow(
    clippy::too_many_arguments,
    reason = "each argument is a distinct field of the permit being built"
)]
pub(crate) async fn eip2612_overlay<S: Signer>(
    signer: &S,
    provider: &dyn Provider,
    server_extensions: Option<&Extensions>,
    domain_name: Option<String>,
    domain_version: Option<String>,
    chain_id: u64,
    asset: Address,
    amount: U256,
    deadline: U256,
) -> Option<Extensions> {
    let declared = server_extensions.is_some_and(|extensions| {
        extensions
            .0
            .contains_key(r402_extensions::eip2612_gas::EIP2612_GAS_SPONSORING_KEY)
    });
    if !declared {
        return None;
    }
    let (Some(name), Some(version)) = (domain_name, domain_version) else {
        return None;
    };
    let payer = signer.address();
    let allowance = read_u256(provider, asset, crate::encode::allowance(payer, PERMIT2)).await?;
    if allowance >= amount {
        return None;
    }
    let nonce = read_u256(provider, asset, crate::encode::eip2612_nonces(payer)).await?;
    let message = Eip2612PermitMessage {
        owner: payer,
        spender: PERMIT2,
        value: amount,
        nonce,
        deadline,
    };
    let typed = TypedData::eip2612_permit(name, version, chain_id, asset, &message);
    let signature = signer.sign_typed_data(&typed).await.ok()?;

    let mut info = Object::new();
    let mut field = |key: &str, value: String| {
        info.insert(key.to_owned(), Value::String(value));
    };
    field("from", payer.to_string());
    field("asset", asset.to_string());
    field("spender", PERMIT2.to_string());
    field("amount", amount.to_string());
    field("nonce", nonce.to_string());
    field("deadline", deadline.to_string());
    field(
        "signature",
        format!("0x{}", alloy_primitives::hex::encode(signature)),
    );
    field("version", "1".to_owned());

    let mut extension = Object::new();
    extension.insert("info".to_owned(), Value::Object(info));
    let mut overlay = Object::new();
    overlay.insert(
        r402_extensions::eip2612_gas::EIP2612_GAS_SPONSORING_KEY.to_owned(),
        Value::Object(extension),
    );
    Some(Extensions(overlay))
}
