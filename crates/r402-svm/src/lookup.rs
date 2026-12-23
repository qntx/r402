//! Address lookup table resolution for version-0 transactions.

use r402_core::error::{Fault, Rejection};
use solana_address::Address;

use crate::error::SvmErrorCode;
use crate::programs::{LOOKUP_TABLE_PROGRAM, parse_lookup_table};
use crate::provider::Provider;
use crate::transaction::DecodedTransaction;

fn resolution_failed() -> Rejection {
    SvmErrorCode::SmartWalletAltResolutionNotAvailable.rejection()
}

/// Resolves the runtime account-key order of a transaction.
///
/// The result is static keys, then writable lookup entries in lookup order,
/// then readonly lookup entries in lookup order.
///
/// # Errors
/// The outer error is a chain/provider fault. The inner rejection is the
/// payment-visible `smart_wallet_alt_resolution_not_available` result.
pub(crate) async fn resolve_account_keys(
    decoded: &DecodedTransaction,
    provider: &dyn Provider,
) -> Result<Result<Vec<Address>, Rejection>, Fault> {
    let static_keys = decoded.transaction().message.static_account_keys();
    let mut account_keys = static_keys.to_vec();
    let Some(lookups) = decoded.transaction().message.address_table_lookups() else {
        return Ok(Ok(account_keys));
    };
    if lookups.is_empty() {
        return Ok(Ok(account_keys));
    }

    let mut writable = Vec::new();
    let mut readonly = Vec::new();
    for lookup in lookups {
        let Some(account) = provider.account(&lookup.account_key).await? else {
            return Ok(Err(resolution_failed()));
        };
        if account.owner != LOOKUP_TABLE_PROGRAM {
            return Ok(Err(resolution_failed()));
        }
        let Some(table) = parse_lookup_table(&account.data) else {
            return Ok(Err(resolution_failed()));
        };
        for index in &lookup.writable_indexes {
            let Some(address) = table.get(usize::from(*index)) else {
                return Ok(Err(resolution_failed()));
            };
            writable.push(*address);
        }
        for index in &lookup.readonly_indexes {
            let Some(address) = table.get(usize::from(*index)) else {
                return Ok(Err(resolution_failed()));
            };
            readonly.push(*address);
        }
    }
    account_keys.extend(writable);
    account_keys.extend(readonly);
    Ok(Ok(account_keys))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use base64::Engine as _;

    use r402_core::BoxFuture;
    use r402_core::error::FaultKind;
    use solana_hash::Hash;
    use solana_message::VersionedMessage;
    use solana_message::v0::MessageAddressTableLookup;
    use solana_signature::Signature;
    use solana_transaction::versioned::VersionedTransaction;

    use super::*;
    use crate::provider::{
        Account, Commitment, ConfirmedTransactionEvidence, LatestBlockhash, SignatureStatus,
        Simulation,
    };

    struct MapProvider {
        accounts: BTreeMap<Address, Account>,
    }

    impl Provider for MapProvider {
        fn account<'a>(
            &'a self,
            address: &'a Address,
        ) -> BoxFuture<'a, Result<Option<Account>, Fault>> {
            let account = self.accounts.get(address).cloned();
            Box::pin(async move { Ok(account) })
        }

        fn latest_blockhash(&self) -> BoxFuture<'_, Result<LatestBlockhash, Fault>> {
            Box::pin(async { Err(Fault::bare(FaultKind::Network)) })
        }

        fn block_height(&self, _commitment: Commitment) -> BoxFuture<'_, Result<u64, Fault>> {
            Box::pin(async { Err(Fault::bare(FaultKind::Network)) })
        }

        fn simulate<'a>(
            &'a self,
            _transaction: &'a [u8],
            _sig_verify: bool,
            _inner_instructions: bool,
        ) -> BoxFuture<'a, Result<Simulation, Fault>> {
            Box::pin(async { Err(Fault::bare(FaultKind::Network)) })
        }

        fn signature_status<'a>(
            &'a self,
            _signature: &'a Signature,
        ) -> BoxFuture<'a, Result<Option<SignatureStatus>, Fault>> {
            Box::pin(async { Err(Fault::bare(FaultKind::Network)) })
        }

        fn confirmed_transaction<'a>(
            &'a self,
            _signature: &'a Signature,
            _commitment: Commitment,
        ) -> BoxFuture<'a, Result<Option<ConfirmedTransactionEvidence>, Fault>> {
            Box::pin(async { Err(Fault::bare(FaultKind::Network)) })
        }

        fn minimum_balance(&self, _space: u64) -> BoxFuture<'_, Result<u64, Fault>> {
            Box::pin(async { Err(Fault::bare(FaultKind::Network)) })
        }
        fn genesis_hash(&self) -> BoxFuture<'_, Result<Hash, Fault>> {
            Box::pin(async { Err(Fault::bare(FaultKind::Network)) })
        }

        fn balance<'a>(&'a self, _address: &'a Address) -> BoxFuture<'a, Result<u64, Fault>> {
            Box::pin(async { Err(Fault::bare(FaultKind::Network)) })
        }
    }

    fn table_account(addresses: &[Address]) -> Account {
        let mut data = vec![0_u8; 56];
        for address in addresses {
            data.extend_from_slice(address.as_ref());
        }
        Account {
            owner: LOOKUP_TABLE_PROGRAM,
            lamports: 1,
            data,
        }
    }

    fn decoded_with_lookups(lookups: &[(Address, Vec<u8>, Vec<u8>)]) -> DecodedTransaction {
        let payer = Address::new_from_array([1; 32]);
        let mut message = solana_message::v0::Message::try_compile(
            &payer,
            &[],
            &[],
            Hash::new_from_array([2; 32]),
        )
        .unwrap();
        for (account_key, writable_indexes, readonly_indexes) in lookups {
            message
                .address_table_lookups
                .push(MessageAddressTableLookup {
                    account_key: *account_key,
                    writable_indexes: writable_indexes.clone(),
                    readonly_indexes: readonly_indexes.clone(),
                });
        }
        let transaction = VersionedTransaction::new_unsigned(VersionedMessage::V0(message));
        let wire = wincode::serialize(&transaction).unwrap();
        crate::transaction::decode(&base64::engine::general_purpose::STANDARD.encode(wire)).unwrap()
    }

    fn decoded_with_lookup(
        table: Address,
        writable_indexes: Vec<u8>,
        readonly_indexes: Vec<u8>,
    ) -> DecodedTransaction {
        decoded_with_lookups(&[(table, writable_indexes, readonly_indexes)])
    }

    #[test]
    fn parse_lookup_table_requires_packed_addresses_after_the_header() {
        assert_eq!(parse_lookup_table(&[]), None);
        assert_eq!(parse_lookup_table(&[0_u8; 55]), None);
        assert_eq!(parse_lookup_table(&[0_u8; 56]), Some(Vec::new()));
        assert_eq!(parse_lookup_table(&[0_u8; 57]), None);
        let address = Address::new_from_array([3; 32]);
        let mut data = vec![0_u8; 56];
        data.extend_from_slice(address.as_ref());
        assert_eq!(parse_lookup_table(&data), Some(vec![address]));
    }

    #[tokio::test]
    async fn lookup_resolution_orders_writable_then_readonly_across_tables() {
        let first_table = Address::new_from_array([11; 32]);
        let second_table = Address::new_from_array([21; 32]);
        let first_writable = Address::new_from_array([12; 32]);
        let first_readonly = Address::new_from_array([13; 32]);
        let second_writable = Address::new_from_array([22; 32]);
        let second_readonly = Address::new_from_array([23; 32]);
        let decoded = decoded_with_lookups(&[
            (first_table, vec![0], vec![1]),
            (second_table, vec![0], vec![1]),
        ]);
        let provider = MapProvider {
            accounts: BTreeMap::from([
                (
                    first_table,
                    table_account(&[first_writable, first_readonly]),
                ),
                (
                    second_table,
                    table_account(&[second_writable, second_readonly]),
                ),
            ]),
        };
        let keys = resolve_account_keys(&decoded, &provider)
            .await
            .unwrap()
            .unwrap();
        let static_len = decoded.transaction().message.static_account_keys().len();
        assert_eq!(
            keys.get(static_len..),
            Some(
                [
                    first_writable,
                    second_writable,
                    first_readonly,
                    second_readonly
                ]
                .as_slice()
            )
        );
    }

    #[tokio::test]
    async fn lookup_resolution_fails_closed_for_missing_wrong_owner_malformed_or_out_of_range() {
        let table = Address::new_from_array([11; 32]);
        for (account, indexes) in [
            (None, vec![0]),
            (
                Some(Account {
                    owner: Address::new_from_array([9; 32]),
                    lamports: 1,
                    data: vec![0_u8; 56],
                }),
                vec![0],
            ),
            (
                Some(Account {
                    owner: LOOKUP_TABLE_PROGRAM,
                    lamports: 1,
                    data: vec![0_u8; 57],
                }),
                vec![0],
            ),
            (Some(table_account(&[])), vec![0]),
        ] {
            let decoded = decoded_with_lookup(table, indexes, Vec::new());
            let mut accounts = BTreeMap::new();
            accounts.extend(account.map(|account| (table, account)));
            let provider = MapProvider { accounts };
            let rejection = resolve_account_keys(&decoded, &provider)
                .await
                .unwrap()
                .unwrap_err();
            assert!(rejection.is(&SvmErrorCode::SmartWalletAltResolutionNotAvailable));
        }
    }
}
