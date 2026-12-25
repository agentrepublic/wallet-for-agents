//! The table of chains: identifiers, RPC endpoints, explorers and known
//! tokens, and the parsing of the `--chain` value.

/// How a chain charges for a transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeeModel {
    /// EIP-1559 gas only.
    Ordinary,
    /// EIP-1559 gas plus the L1 data fee and the operator fee of the
    /// `GasPriceOracle` contract.
    OpStack,
}

impl FeeModel {
    /// The name of the model in `schema`.
    pub const fn name(self) -> &'static str {
        match self {
            FeeModel::Ordinary => "ordinary",
            FeeModel::OpStack => "op_stack",
        }
    }
}

/// A token that the wallet knows by its symbol on one chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token {
    pub symbol: &'static str,
    /// The contract address with the EIP-55 checksum.
    pub contract: &'static str,
    pub decimals: u8,
}

/// A chain: a row of the table, or a chain outside it that is reached
/// through `--rpc`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chain {
    /// The name of a chain in the table; `None` outside it.
    pub name: Option<&'static str>,
    pub id: u64,
    /// The symbol of the native coin; `None` outside the table.
    pub native_symbol: Option<&'static str>,
    pub fee_model: FeeModel,
    /// The explorer page of a transaction is this prefix and the hash.
    pub explorer: Option<&'static str>,
    pub tokens: &'static [Token],
    /// The RPC endpoints, tried in this order.
    pub rpc: &'static [&'static str],
}

/// The decimals of the native coin on every chain.
pub const NATIVE_DECIMALS: u8 = 18;

/// The address of the `GasPriceOracle` contract on OP Stack chains.
pub const GAS_PRICE_ORACLE: &str = "0x420000000000000000000000000000000000000F";

/// The chains that `balance` reads when no `--chain` is given.
pub const MAIN_CHAINS: [&str; 3] = ["ethereum", "arbitrum", "base"];

/// Every chain the wallet knows by name.
pub const CHAINS: &[Chain] = &[
    Chain {
        name: Some("ethereum"),
        id: 1,
        native_symbol: Some("ETH"),
        fee_model: FeeModel::Ordinary,
        explorer: Some("https://etherscan.io/tx/"),
        tokens: &[
            Token {
                symbol: "USDC",
                contract: "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48",
                decimals: 6,
            },
            Token {
                symbol: "USDT",
                contract: "0xdAC17F958D2ee523a2206206994597C13D831ec7",
                decimals: 6,
            },
        ],
        rpc: &[
            "https://ethereum-rpc.publicnode.com",
            "https://ethereum.public.blockpi.network/v1/rpc/public",
        ],
    },
    Chain {
        name: Some("arbitrum"),
        id: 42161,
        native_symbol: Some("ETH"),
        fee_model: FeeModel::Ordinary,
        explorer: Some("https://arbiscan.io/tx/"),
        tokens: &[Token {
            symbol: "USDC",
            contract: "0xaf88d065e77c8cC2239327C5EDb3A432268e5831",
            decimals: 6,
        }],
        rpc: &[
            "https://arb1.arbitrum.io/rpc",
            "https://arbitrum.drpc.org",
            "https://arbitrum-one-rpc.publicnode.com",
        ],
    },
    Chain {
        name: Some("base"),
        id: 8453,
        native_symbol: Some("ETH"),
        fee_model: FeeModel::OpStack,
        explorer: Some("https://basescan.org/tx/"),
        tokens: &[Token {
            symbol: "USDC",
            contract: "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913",
            decimals: 6,
        }],
        rpc: &[
            "https://mainnet.base.org",
            "https://base.drpc.org",
            "https://base-rpc.publicnode.com",
        ],
    },
    Chain {
        name: Some("ethereum-sepolia"),
        id: 11155111,
        native_symbol: Some("ETH"),
        fee_model: FeeModel::Ordinary,
        explorer: Some("https://sepolia.etherscan.io/tx/"),
        tokens: &[Token {
            symbol: "USDC",
            contract: "0x1c7D4B196Cb0C7B01d743Fbc6116a902379C7238",
            decimals: 6,
        }],
        rpc: &[
            "https://ethereum-sepolia-rpc.publicnode.com",
            "https://rpc.sepolia.ethpandaops.io",
        ],
    },
    Chain {
        name: Some("arbitrum-sepolia"),
        id: 421614,
        native_symbol: Some("ETH"),
        fee_model: FeeModel::Ordinary,
        explorer: Some("https://sepolia.arbiscan.io/tx/"),
        tokens: &[Token {
            symbol: "USDC",
            contract: "0x75faf114eafb1BDbe2F0316DF893fd58CE46AA4d",
            decimals: 6,
        }],
        rpc: &[
            "https://sepolia-rollup.arbitrum.io/rpc",
            "https://arbitrum-sepolia-rpc.publicnode.com",
        ],
    },
    Chain {
        name: Some("base-sepolia"),
        id: 84532,
        native_symbol: Some("ETH"),
        fee_model: FeeModel::OpStack,
        explorer: Some("https://sepolia.basescan.org/tx/"),
        tokens: &[Token {
            symbol: "USDC",
            contract: "0x036CbD53842c5426634e7929541eC2318f3dCF7e",
            decimals: 6,
        }],
        rpc: &[
            "https://sepolia.base.org",
            "https://base-sepolia-rpc.publicnode.com",
        ],
    },
];

impl Chain {
    /// A chain outside the table, known only by its id. It has no known
    /// tokens and no explorer, and its fee model is ordinary.
    pub const fn other(id: u64) -> Chain {
        Chain {
            name: None,
            id,
            native_symbol: None,
            fee_model: FeeModel::Ordinary,
            explorer: None,
            tokens: &[],
            rpc: &[],
        }
    }

    /// The CAIP-2 identifier, as responses name the chain.
    pub fn caip2(&self) -> String {
        format!("eip155:{}", self.id)
    }

    /// The name in the table, or the CAIP-2 identifier outside it.
    pub fn label(&self) -> String {
        match self.name {
            Some(name) => name.to_owned(),
            None => self.caip2(),
        }
    }

    /// The known token with this symbol, compared without case.
    pub fn token_by_symbol(&self, symbol: &str) -> Option<&'static Token> {
        self.tokens
            .iter()
            .find(|token| token.symbol.eq_ignore_ascii_case(symbol))
    }

    /// The known token with this contract address, compared without case.
    pub fn token_by_contract(&self, contract: &str) -> Option<&'static Token> {
        self.tokens
            .iter()
            .find(|token| token.contract.eq_ignore_ascii_case(contract))
    }
}

/// The chain of the table with this name.
pub fn by_name(name: &str) -> Option<&'static Chain> {
    CHAINS.iter().find(|chain| chain.name == Some(name))
}

/// The chain of the table with this id.
pub fn by_id(id: u64) -> Option<&'static Chain> {
    CHAINS.iter().find(|chain| chain.id == id)
}

/// Whether `url` is an RPC endpoint of the table. Those are public: no
/// part of them is an access key.
pub fn is_table_endpoint(url: &str) -> bool {
    CHAINS.iter().any(|chain| chain.rpc.contains(&url))
}

/// What a `--chain` value names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChainArg {
    /// A chain of the table, by name or by id.
    Known(&'static Chain),
    /// An id that the table does not have.
    OtherId(u64),
    /// Neither a name of the table nor an id.
    Unknown,
}

/// Parses a `--chain` value: a name of the table, a decimal id, or
/// `eip155:<id>`.
pub fn parse(text: &str) -> ChainArg {
    if let Some(chain) = by_name(text) {
        return ChainArg::Known(chain);
    }
    let digits = text.strip_prefix("eip155:").unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return ChainArg::Unknown;
    }
    match digits.parse::<u64>() {
        Ok(id) => match by_id(id) {
            Some(chain) => ChainArg::Known(chain),
            None => ChainArg::OtherId(id),
        },
        Err(_) => ChainArg::Unknown,
    }
}

/// A chain and the RPC endpoints to ask, in order: the endpoints of the
/// table, or the one that `--rpc` gives.
#[derive(Clone, PartialEq, Eq)]
pub struct Network {
    pub chain: Chain,
    pub endpoints: Vec<String>,
}

/// Shows only the scheme and host of each endpoint: the path, the query and
/// the user part of a URL from `--rpc` often carry an access key.
impl std::fmt::Debug for Network {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let endpoints: Vec<String> = self
            .endpoints
            .iter()
            .map(|url| {
                crate::output::rpc_endpoint_for_display(url)
                    .unwrap_or_else(|| "an invalid endpoint".to_owned())
            })
            .collect();
        formatter
            .debug_struct("Network")
            .field("chain", &self.chain)
            .field("endpoints", &endpoints)
            .finish()
    }
}

impl Network {
    /// A chain with the endpoints of the table.
    pub fn from_table(chain: &Chain) -> Network {
        Network {
            chain: *chain,
            endpoints: chain.rpc.iter().map(|url| (*url).to_owned()).collect(),
        }
    }

    /// A client for this chain and these endpoints, for a call that ends at
    /// `deadline`.
    pub fn client(&self, deadline: std::time::Instant) -> crate::rpc::Client {
        crate::rpc::Client::new(self.chain.id, &self.endpoints, deadline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::Address;

    #[test]
    fn chain_values_name_rows_of_the_table() {
        let base = by_name("base").unwrap();
        for text in ["base", "8453", "eip155:8453", "eip155:08453"] {
            assert_eq!(parse(text), ChainArg::Known(base), "{text}");
        }
        assert_eq!(parse("10"), ChainArg::OtherId(10));
        assert_eq!(parse("eip155:10"), ChainArg::OtherId(10));
        for text in [
            "",
            "Base",
            "polygon",
            "eip155:",
            "eip155:x",
            "+1",
            "-1",
            "1.0",
            "eip155:99999999999999999999999",
        ] {
            assert_eq!(parse(text), ChainArg::Unknown, "{text:?}");
        }
    }

    #[test]
    fn table_addresses_carry_a_valid_checksum() {
        for chain in CHAINS {
            for token in chain.tokens {
                let parsed = Address::parse_checksummed(token.contract, None)
                    .unwrap_or_else(|error| panic!("{}: {error}", token.contract));
                assert_eq!(parsed.to_checksum(None), token.contract);
            }
        }
        let oracle = Address::parse_checksummed(GAS_PRICE_ORACLE, None).unwrap();
        assert_eq!(oracle.to_checksum(None), GAS_PRICE_ORACLE);
    }

    #[test]
    fn the_debug_form_of_a_network_shows_only_scheme_and_host() {
        let key = "k3y0nly4test";
        let network = Network {
            chain: *by_name("base").unwrap(),
            endpoints: vec![
                format!("https://user:{key}@rpc.example.org/v2/{key}?apikey={key}"),
                format!("not a url {key}"),
            ],
        };
        // Control: the endpoints carry the key.
        assert!(network.endpoints.iter().all(|url| url.contains(key)));
        let shown = format!("{network:?}");
        assert!(!shown.contains(key), "{shown}");
        assert!(
            shown.contains(r#"endpoints: ["https://rpc.example.org", "an invalid endpoint"]"#),
            "{shown}"
        );
        assert!(shown.contains("id: 8453"), "{shown}");
    }

    #[test]
    fn every_chain_has_at_least_two_https_endpoints() {
        for chain in CHAINS {
            assert!(chain.rpc.len() >= 2, "{:?}", chain.name);
            for url in chain.rpc {
                assert!(url.starts_with("https://"), "{url}");
            }
        }
    }
}
