//! Solana CAIP-2 network constants and default assets.

use r402_core::network::Network;
/// Solana mainnet-beta.
pub const SOLANA_MAINNET: &str = "solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp";
/// Solana devnet.
pub const SOLANA_DEVNET: &str = "solana:EtWTRABZaYq6iMfeYKouRu166VU2xqa1";
/// Solana testnet. This constant is not named by the specification text; it
/// is the network constant used by the TypeScript, Go and Python references.
pub const SOLANA_TESTNET: &str = "solana:4uhcVJyU9pJkvQyS88uRDiswHXSCkY3z";

/// A default asset for one Solana network.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DefaultAsset {
    /// CAIP-2 network identifier.
    pub network: &'static str,
    /// Token mint address.
    pub mint: &'static str,
    /// Token decimals.
    pub decimals: u8,
    /// Ticker symbol.
    pub symbol: &'static str,
    /// Token program address.
    pub token_program: &'static str,
}

/// USDC defaults for the three conventional Solana public clusters.
pub const DEFAULT_ASSETS: &[DefaultAsset] = &[
    DefaultAsset {
        network: SOLANA_MAINNET,
        mint: "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
        decimals: 6,
        symbol: "USDC",
        token_program: TOKEN_PROGRAM_TEXT,
    },
    DefaultAsset {
        network: SOLANA_DEVNET,
        mint: "4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU",
        decimals: 6,
        symbol: "USDC",
        token_program: TOKEN_PROGRAM_TEXT,
    },
    DefaultAsset {
        network: SOLANA_TESTNET,
        mint: "4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU",
        decimals: 6,
        symbol: "USDC",
        token_program: TOKEN_PROGRAM_TEXT,
    },
];

const TOKEN_PROGRAM_TEXT: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";

/// Returns the default asset of `network`, when one is known.
#[must_use]
pub fn default_asset(network: &Network) -> Option<&'static DefaultAsset> {
    DEFAULT_ASSETS
        .iter()
        .find(|asset| asset.network == network.as_str())
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use r402_core::network::Network;
    use solana_address::Address;

    use super::{DEFAULT_ASSETS, SOLANA_DEVNET, SOLANA_MAINNET, SOLANA_TESTNET, default_asset};

    #[test]
    fn constants_and_assets_parse() {
        for network in [SOLANA_MAINNET, SOLANA_DEVNET, SOLANA_TESTNET] {
            let network = Network::from_str(network).unwrap();
            let asset = default_asset(&network).unwrap();
            Address::from_str(asset.mint).unwrap();
            assert_eq!(
                asset.token_program,
                crate::programs::TOKEN_PROGRAM.to_string()
            );
        }
        assert_eq!(DEFAULT_ASSETS.len(), 3);
    }
}
