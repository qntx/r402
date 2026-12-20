//! The reference implementation's default-asset table and chain-id parsing.
//!
//! The x402 specification names no token table; this is the upstream
//! TypeScript reference table, vendored byte-for-byte into
//! `tests/data/default-assets.json`. The Rust table is a subset of the
//! upstream rows with equal values, in upstream order: adding a network is
//! a product decision, not a vendoring event. Chain-id parsing itself is
//! generic CAIP-2 `eip155` parsing and is not limited to the table.

use alloy_primitives::{Address, B256, address, b256};
use r402_core::network::Network;

use crate::wire::AssetTransferMethod;

/// Canonical Permit2 contract address.
pub const PERMIT2: Address = address!("000000000022D473030F116dDEE9F6B43aC78BA3");
/// Canonical x402 exact Permit2 proxy address.
pub const EXACT_PERMIT2_PROXY: Address = address!("402085c248EeA27D92E8b30b2C58ed07f9E20001");

/// Canonical x402 upto-Permit2 proxy.
pub const UPTO_PERMIT2_PROXY: Address = address!("4020A4f3b7b90ccA423B9fabCc0CE57C6C240002");
/// Canonical x402 upto ERC-3009 proxy.
pub const UPTO_ERC3009_PROXY: Address = address!("4020ddd34dA855d0f7C1ab62f92C304015840006");
/// Canonical Multicall3 address used for atomic ERC-6492 deployment and transfer.
pub const MULTICALL3: Address = address!("cA11bde05977b3631167028862bE2a173976CA11");
/// ERC-6492 magic suffix.
pub const ERC6492_MAGIC: B256 =
    b256!("6492649264926492649264926492649264926492649264926492649264926492");
/// ERC-1271 success magic value.
pub const ERC1271_MAGIC: [u8; 4] = [0x16, 0x26, 0xba, 0x7e];

/// A default USD-pegged asset of one network.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DefaultAsset {
    /// Token contract address.
    pub address: Address,
    /// EIP-712 domain name.
    pub name: &'static str,
    /// EIP-712 domain version.
    pub version: &'static str,
    /// Token decimals.
    pub decimals: u8,
    /// Ticker symbol.
    pub symbol: &'static str,
    /// Transfer method of the index-0 asset.
    pub method: AssetTransferMethod,
    /// Whether the token supports EIP-2612 permits.
    pub supports_eip2612: bool,
}

/// One network row of the reference default-asset table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvmNetwork {
    /// CAIP-2 network identifier.
    pub network: &'static str,
    /// EIP-155 chain id.
    pub chain_id: u64,
    /// Index-0 default asset.
    pub default_asset: DefaultAsset,
}

/// The supported upstream index-0 default assets, in upstream table order.
pub const NETWORKS: &[EvmNetwork] = &[
    EvmNetwork {
        network: "eip155:8453",
        chain_id: 8453,
        default_asset: DefaultAsset {
            address: address!("0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913"),
            name: "USD Coin",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:84532",
        chain_id: 84532,
        default_asset: DefaultAsset {
            address: address!("0x036CbD53842c5426634e7929541eC2318f3dCF7e"),
            name: "USDC",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:1",
        chain_id: 1,
        default_asset: DefaultAsset {
            address: address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"),
            name: "USD Coin",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:11155111",
        chain_id: 11_155_111,
        default_asset: DefaultAsset {
            address: address!("0x1c7D4B196Cb0C7B01d743Fbc6116a902379C7238"),
            name: "USDC",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:43114",
        chain_id: 43114,
        default_asset: DefaultAsset {
            address: address!("0xB97EF9Ef8734C71904D8002F8b6Bc66Dd9c48a6E"),
            name: "USD Coin",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:43113",
        chain_id: 43113,
        default_asset: DefaultAsset {
            address: address!("0x5425890298aed601595a70AB815c96711a31Bc65"),
            name: "USD Coin",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:4326",
        chain_id: 4326,
        default_asset: DefaultAsset {
            address: address!("0xFAfDdbb3FC7688494971a79cc65DCa3EF82079E7"),
            name: "MegaUSD",
            version: "1",
            decimals: 18,
            symbol: "MegaUSD",
            method: AssetTransferMethod::Permit2,
            supports_eip2612: true,
        },
    },
    EvmNetwork {
        network: "eip155:143",
        chain_id: 143,
        default_asset: DefaultAsset {
            address: address!("0x754704Bc059F8C67012fEd69BC8A327a5aafb603"),
            name: "USDC",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:10143",
        chain_id: 10143,
        default_asset: DefaultAsset {
            address: address!("0x534b2f3A21130d7a60830c2Df862319e593943A3"),
            name: "USDC",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:988",
        chain_id: 988,
        default_asset: DefaultAsset {
            address: address!("0x779Ded0c9e1022225f8E0630b35a9b54bE713736"),
            name: "USDT0",
            version: "1",
            decimals: 6,
            symbol: "USDT0",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:2201",
        chain_id: 2201,
        default_asset: DefaultAsset {
            address: address!("0x78Cf24370174180738C5B8E352B6D14c83a6c9A9"),
            name: "USDT0",
            version: "1",
            decimals: 6,
            symbol: "USDT0",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:137",
        chain_id: 137,
        default_asset: DefaultAsset {
            address: address!("0x3c499c542cEF5E3811e1192ce70d8cC03d5c3359"),
            name: "USD Coin",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:80002",
        chain_id: 80002,
        default_asset: DefaultAsset {
            address: address!("0x41E94Eb019C0762f9Bfcf9Fb1E58725BfB0e7582"),
            name: "USDC",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:42161",
        chain_id: 42161,
        default_asset: DefaultAsset {
            address: address!("0xaf88d065e77c8cC2239327C5EDb3A432268e5831"),
            name: "USD Coin",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:421614",
        chain_id: 421_614,
        default_asset: DefaultAsset {
            address: address!("0x75faf114eafb1BDbe2F0316DF893fd58CE46AA4d"),
            name: "USD Coin",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:31612",
        chain_id: 31612,
        default_asset: DefaultAsset {
            address: address!("0xdD468A1DDc392dcdbEf6db6e34E89AA338F9F186"),
            name: "Mezo USD",
            version: "1",
            decimals: 18,
            symbol: "mUSD",
            method: AssetTransferMethod::Permit2,
            supports_eip2612: true,
        },
    },
    EvmNetwork {
        network: "eip155:31611",
        chain_id: 31611,
        default_asset: DefaultAsset {
            address: address!("0x118917a40FAF1CD7a13dB0Ef56C86De7973Ac503"),
            name: "Mezo USD",
            version: "1",
            decimals: 18,
            symbol: "mUSD",
            method: AssetTransferMethod::Permit2,
            supports_eip2612: true,
        },
    },
    EvmNetwork {
        network: "eip155:723487",
        chain_id: 723_487,
        default_asset: DefaultAsset {
            address: address!("0x33ad9e4BD16B69B5BFdED37D8B5D9fF9aba014Fb"),
            name: "Stable Coin",
            version: "1",
            decimals: 6,
            symbol: "SBC",
            method: AssetTransferMethod::Permit2,
            supports_eip2612: true,
        },
    },
    EvmNetwork {
        network: "eip155:72344",
        chain_id: 72344,
        default_asset: DefaultAsset {
            address: address!("0x33ad9e4BD16B69B5BFdED37D8B5D9fF9aba014Fb"),
            name: "Stable Coin",
            version: "1",
            decimals: 6,
            symbol: "SBC",
            method: AssetTransferMethod::Permit2,
            supports_eip2612: true,
        },
    },
    EvmNetwork {
        network: "eip155:36900",
        chain_id: 36900,
        default_asset: DefaultAsset {
            address: address!("0x9cb8142aEBBcdc60AF7c97Af897A67A8f3CA71C2"),
            name: "USDC.e",
            version: "2",
            decimals: 6,
            symbol: "USDC.e",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:190415",
        chain_id: 190_415,
        default_asset: DefaultAsset {
            address: address!("0x401eCb1D350407f13ba348573E5630B83638E30D"),
            name: "Bridged USDC",
            version: "2",
            decimals: 6,
            symbol: "USDC.e",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:181228",
        chain_id: 181_228,
        default_asset: DefaultAsset {
            address: address!("0x401eCb1D350407f13ba348573E5630B83638E30D"),
            name: "Bridged USDC",
            version: "2",
            decimals: 6,
            symbol: "USDC.e",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:50",
        chain_id: 50,
        default_asset: DefaultAsset {
            address: address!("0xfA2958CB79b0491CC627c1557F441eF849Ca8eb1"),
            name: "USDC",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:51",
        chain_id: 51,
        default_asset: DefaultAsset {
            address: address!("0xb5AB69F7bBada22B28e79C8FFAECe55eF1c771D4"),
            name: "USDC",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:38833",
        chain_id: 38833,
        default_asset: DefaultAsset {
            address: address!("0xA5b8BF902b2844dA17d4506cc827F7F1681735E7"),
            name: "USDC",
            version: "1",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Permit2,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:14",
        chain_id: 14,
        default_asset: DefaultAsset {
            address: address!("0xe7cd86e13AC4309349F30B3435a9d337750fC82D"),
            name: "USD₮0",
            version: "1",
            decimals: 6,
            symbol: "USDT0",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:42220",
        chain_id: 42220,
        default_asset: DefaultAsset {
            address: address!("0xcebA9300f2b948710d2653dD7B07f33A8B32118C"),
            name: "USDC",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:11142220",
        chain_id: 11_142_220,
        default_asset: DefaultAsset {
            address: address!("0x01C5C0122039549AD1493B8220cABEdD739BC44E"),
            name: "USDC",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:1329",
        chain_id: 1329,
        default_asset: DefaultAsset {
            address: address!("0xe15fC38F6D8c56aF07bbCBe3BAf5708A2Bf42392"),
            name: "USDC",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:1328",
        chain_id: 1328,
        default_asset: DefaultAsset {
            address: address!("0x4fCF1784B31630811181f670Aea7A7bEF803eaED"),
            name: "USDC",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:5042",
        chain_id: 5042,
        default_asset: DefaultAsset {
            address: address!("0x3600000000000000000000000000000000000000"),
            name: "USDC",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:5042002",
        chain_id: 5_042_002,
        default_asset: DefaultAsset {
            address: address!("0x3600000000000000000000000000000000000000"),
            name: "USDC",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:4663",
        chain_id: 4663,
        default_asset: DefaultAsset {
            address: address!("0x5fc5360D0400a0Fd4f2af552ADD042D716F1d168"),
            name: "Global Dollar",
            version: "1",
            decimals: 6,
            symbol: "USDG",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:43111",
        chain_id: 43111,
        default_asset: DefaultAsset {
            address: address!("0xad11a8BEb98bbf61dbb1aa0F6d6F2ECD87b35afA"),
            name: "Bridged USDC (Stargate)",
            version: "2",
            decimals: 6,
            symbol: "USDC.e",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:743111",
        chain_id: 743_111,
        default_asset: DefaultAsset {
            address: address!("0xD47971C7F5B1067d25cd45d30b2c9eb60de96443"),
            name: "USDC.e",
            version: "1",
            decimals: 6,
            symbol: "USDC.e",
            method: AssetTransferMethod::Permit2,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:480",
        chain_id: 480,
        default_asset: DefaultAsset {
            address: address!("0x79A02482A880bCE3F13e09Da970dC34db4CD24d1"),
            name: "USDC",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:4801",
        chain_id: 4801,
        default_asset: DefaultAsset {
            address: address!("0x66145f38cBAC35Ca6F1Dfb4914dF98F1614aeA88"),
            name: "USDC",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:10",
        chain_id: 10,
        default_asset: DefaultAsset {
            address: address!("0x0b2C639c533813f4Aa9D7837CAf62653d097Ff85"),
            name: "USD Coin",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:11155420",
        chain_id: 11_155_420,
        default_asset: DefaultAsset {
            address: address!("0x5fd84259d66Cd46123540766Be93DFE6D43130D7"),
            name: "USDC",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:130",
        chain_id: 130,
        default_asset: DefaultAsset {
            address: address!("0x078D782b760474a361dDA0AF3839290b0EF57AD6"),
            name: "USDC",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:146",
        chain_id: 146,
        default_asset: DefaultAsset {
            address: address!("0x29219dd400f2Bf60E5a23d13Be72B486D4038894"),
            name: "USDC",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:999",
        chain_id: 999,
        default_asset: DefaultAsset {
            address: address!("0xb88339CB7199b77E23DB6E890353E22632Ba630f"),
            name: "USDC",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:57073",
        chain_id: 57073,
        default_asset: DefaultAsset {
            address: address!("0x2D270e6886d130D724215A266106e6832161EAEd"),
            name: "USDC",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:59144",
        chain_id: 59144,
        default_asset: DefaultAsset {
            address: address!("0x176211869cA2b568f2A7D4EE941E073a821EE1ff"),
            name: "USDC",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:81224",
        chain_id: 81224,
        default_asset: DefaultAsset {
            address: address!("0xd996633a415985DBd7D6D12f4A4343E31f5037cf"),
            name: "USDC",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
    EvmNetwork {
        network: "eip155:98866",
        chain_id: 98866,
        default_asset: DefaultAsset {
            address: address!("0x222365EF19F7947e5484218551B56bb3965Aa7aF"),
            name: "USDC",
            version: "2",
            decimals: 6,
            symbol: "USDC",
            method: AssetTransferMethod::Eip3009,
            supports_eip2612: false,
        },
    },
];

/// Parses the chain id of any canonical `eip155:<decimal>` network.
///
/// Leading zeros are not canonical and references above `u64::MAX` are not
/// representable by EVM tooling, so both return `None`.
#[must_use]
pub fn chain_id(network: &Network) -> Option<u64> {
    if network.namespace() != "eip155" {
        return None;
    }
    let reference = network.reference();
    if reference.len() > 1 && reference.starts_with('0') {
        return None;
    }
    reference.parse().ok()
}

/// The table row of `network`, when it is one of the reference networks.
#[must_use]
pub fn network_row(network: &Network) -> Option<&'static EvmNetwork> {
    let name = network.as_str();
    NETWORKS.iter().find(|row| row.network == name)
}

#[cfg(test)]
mod tests {
    use super::{NETWORKS, chain_id, network_row};

    /// req: CORE-140
    #[test]
    fn specification_networks_are_present() {
        for network in [
            "eip155:84532",
            "eip155:8453",
            "eip155:43113",
            "eip155:43114",
        ] {
            let parsed = network.parse().unwrap();
            assert!(network_row(&parsed).is_some(), "{network}");
        }
    }

    #[test]
    fn parses_canonical_eip155_references() {
        let network = "eip155:84532".parse().unwrap();
        assert_eq!(chain_id(&network), Some(84532));
        let other = "eip155:18446744073709551615".parse().unwrap();
        assert_eq!(chain_id(&other), Some(u64::MAX));
        for bad in ["eip155:08453", "eip155:18446744073709551616"] {
            let parsed = bad.parse().unwrap();
            assert_eq!(chain_id(&parsed), None, "{bad}");
        }
        let solana = "solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp".parse().unwrap();
        assert_eq!(chain_id(&solana), None);
    }

    #[test]
    fn rust_table_is_a_subset_of_the_vendored_reference_table() {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Row {
            network: String,
            chain_id: u64,
            asset: String,
            name: String,
            version: String,
            decimals: u8,
            symbol: String,
            asset_transfer_method: String,
            supports_eip2612: bool,
        }
        #[derive(serde::Deserialize)]
        struct Table {
            networks: Vec<Row>,
        }
        let table: Table =
            serde_json::from_str(include_str!("../tests/data/default-assets.json")).unwrap();
        let mut upstream = table.networks.iter();
        for rust in NETWORKS {
            let Some(json) = upstream.find(|row| row.network == rust.network) else {
                panic!(
                    "{} is absent upstream or out of upstream order",
                    rust.network
                );
            };
            assert_eq!(json.chain_id, rust.chain_id);
            assert_eq!(
                json.asset.to_ascii_lowercase(),
                format!("{:?}", rust.default_asset.address)
            );
            assert_eq!(json.name, rust.default_asset.name);
            assert_eq!(json.version, rust.default_asset.version);
            assert_eq!(json.decimals, rust.default_asset.decimals);
            assert_eq!(json.symbol, rust.default_asset.symbol);
            assert_eq!(
                json.asset_transfer_method,
                rust.default_asset.method.as_str()
            );
            assert_eq!(json.supports_eip2612, rust.default_asset.supports_eip2612);
        }
    }
}
