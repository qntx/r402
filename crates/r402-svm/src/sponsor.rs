//! Per-payer sponsorship allowances for associated-token-account creation.

use r402_core::BoxFuture;
use r402_core::error::Fault;
use r402_core::network::Network;
use solana_address::Address;

/// A per-payer allowance of sponsored associated-token-account creations.
///
/// Consulted by settlement only (verification is read-only and never asks):
/// `prepare` calls `charge` once, after simulation and immediately before it
/// returns the signed transaction, i.e. after the ledger reservation (so two
/// concurrent settlements of one payment never both charge) and before the
/// write-ahead record. `charge` must check and charge atomically.
///
/// A charge is never refunded. A prepare whose record write then fails, a
/// transaction the node refuses, a crash after the charge and a transaction
/// that expires unlanded all keep their charge, and a retried settlement of
/// the same payment charges again. Implementations therefore scope charges
/// to a bounded accounting window (for example a UTC day): a creation that
/// never landed costs that payer's allowance until its window ends, never
/// longer. Refunding would need a crash-safe link between a charge and the
/// transaction's final state that the mechanism does not have after a
/// restart. Only the payer whose signature authorised the transaction is
/// charged, so no other party can exhaust an allowance.
pub trait SponsorBudget: Send + Sync {
    /// Charges `accounts` sponsored creations to `payer` on `network` if the
    /// allowance permits and answers whether it did.
    fn charge<'a>(
        &'a self,
        network: &'a Network,
        payer: &'a Address,
        accounts: usize,
    ) -> BoxFuture<'a, Result<bool, Fault>>;
}

/// Whether a sponsorship was granted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sponsorship {
    /// The creations are sponsored.
    Granted,
    /// The allowance refused the charge.
    Refused,
}

/// A behaviorless observer of sponsorship decisions (no payer, no address).
pub trait SponsorObserver: Send + Sync {
    /// `prepare` decided to sponsor (or not) `accounts` creations on `network`.
    fn sponsorship(&self, network: &Network, accounts: usize, decision: Sponsorship);
}
