//! Assets and their balances: the native coin, and ERC-20 tokens read
//! through `balanceOf`, `decimals` and `symbol`.

use alloy_primitives::{Address, U256};
use serde_json::{Value, json};

use crate::chains::{Chain, NATIVE_DECIMALS};
use crate::output;
use crate::rpc::{self, Client, RpcError};

/// `balanceOf(address)`: the first four bytes of its Keccak-256 hash.
pub const BALANCE_OF: [u8; 4] = [0x70, 0xa0, 0x82, 0x31];
/// `decimals()`.
pub const DECIMALS: [u8; 4] = [0x31, 0x3c, 0xe5, 0x67];
/// `symbol()`.
pub const SYMBOL: [u8; 4] = [0x95, 0xd8, 0x9b, 0x41];
/// `transfer(address,uint256)`.
pub const TRANSFER: [u8; 4] = [0xa9, 0x05, 0x9c, 0xbb];

/// An asset whose balance the wallet shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Asset {
    /// The native coin of the chain.
    Native { symbol: Option<&'static str> },
    /// A token contract.
    Token {
        contract: Address,
        /// The symbol as the contract names it, or `None` when it has none
        /// that a response may show.
        symbol: Option<String>,
        decimals: u8,
    },
}

impl Asset {
    /// The native coin of `chain`.
    pub fn native(chain: &Chain) -> Asset {
        Asset::Native {
            symbol: chain.native_symbol,
        }
    }

    /// A known token of the table.
    pub fn known(token: &crate::chains::Token) -> Asset {
        Asset::Token {
            contract: Address::parse_checksummed(token.contract, None)
                .expect("a unit test of the chains module checks every table address"),
            symbol: Some(token.symbol.to_owned()),
            decimals: token.decimals,
        }
    }

    pub fn decimals(&self) -> u8 {
        match self {
            Asset::Native { .. } => NATIVE_DECIMALS,
            Asset::Token { decimals, .. } => *decimals,
        }
    }

    /// The asset without an amount: symbol, contract and decimals.
    pub fn describe(&self) -> Value {
        match self {
            Asset::Native { symbol } => {
                json!({"symbol": symbol, "contract": null, "decimals": NATIVE_DECIMALS})
            }
            Asset::Token {
                contract,
                symbol,
                decimals,
            } => json!({
                "symbol": symbol,
                "contract": contract.to_checksum(None),
                "decimals": decimals,
            }),
        }
    }

    /// The amount object of `units` of this asset.
    pub fn amount(&self, units: U256) -> Value {
        let mut value = self.describe();
        value["amount"] = json!(output::format_units(units, self.decimals()));
        value["units"] = json!(units.to_string());
        value
    }
}

/// Why a token could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenError {
    /// The address holds no contract that answers `decimals` and
    /// `balanceOf`.
    Invalid,
    Rpc(RpcError),
}

impl From<RpcError> for TokenError {
    fn from(error: RpcError) -> Self {
        TokenError::Rpc(error)
    }
}

/// The call data of `transfer(to, units)`.
pub fn transfer_data(to: Address, units: U256) -> Vec<u8> {
    let mut data = TRANSFER.to_vec();
    data.extend_from_slice(&[0u8; 12]);
    data.extend_from_slice(to.as_slice());
    data.extend_from_slice(&units.to_be_bytes::<32>());
    data
}

/// The call data of `balanceOf(owner)`.
pub fn balance_of_data(owner: Address) -> String {
    call_data(BALANCE_OF, Some(owner))
}

fn call_data(selector: [u8; 4], argument: Option<Address>) -> String {
    let mut data = selector.to_vec();
    if let Some(address) = argument {
        data.extend_from_slice(&[0u8; 12]);
        data.extend_from_slice(address.as_slice());
    }
    format!("0x{}", alloy_primitives::hex::encode(data))
}

/// Calls a view function of `contract` at the latest block. A revert is
/// `Ok(None)`.
pub fn eth_call(
    client: &mut Client,
    contract: Address,
    data: String,
) -> Result<Option<Vec<u8>>, RpcError> {
    let params = json!([{"to": contract.to_checksum(None), "data": data}, "latest"]);
    match client.call("eth_call", params, rpc::parse_data) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(RpcError::Substantive { .. }) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Reads a token given by its address: `decimals` and `symbol` from the
/// contract.
pub fn read_token(client: &mut Client, contract: Address) -> Result<Asset, TokenError> {
    let decimals = decimals(client, contract)?;
    let symbol = symbol(client, contract)?;
    Ok(Asset::Token {
        contract,
        symbol,
        decimals,
    })
}

/// `decimals()` of a contract. No answer, a revert, or a value above 255 is
/// [`TokenError::Invalid`].
pub fn decimals(client: &mut Client, contract: Address) -> Result<u8, TokenError> {
    let answer = eth_call(client, contract, call_data(DECIMALS, None))?;
    let word = answer
        .as_deref()
        .and_then(first_word)
        .ok_or(TokenError::Invalid)?;
    u8::try_from(word).map_err(|_| TokenError::Invalid)
}

/// `symbol()` of a contract, as a response may show it. A string and a
/// `bytes32` are both read; a revert, an unreadable answer, or a symbol
/// that [`output::token_symbol`] refuses is `None`.
pub fn symbol(client: &mut Client, contract: Address) -> Result<Option<String>, RpcError> {
    let answer = eth_call(client, contract, call_data(SYMBOL, None))?;
    Ok(answer
        .as_deref()
        .and_then(decode_symbol)
        .filter(|text| !text.is_empty())
        .and_then(|text| output::token_symbol(&text)))
}

/// The balance of `owner` in `asset`.
pub fn balance(client: &mut Client, owner: Address, asset: &Asset) -> Result<U256, TokenError> {
    match asset {
        Asset::Native { .. } => {
            let params = json!([owner.to_checksum(None), "latest"]);
            Ok(client.call("eth_getBalance", params, rpc::parse_quantity_u256)?)
        }
        Asset::Token { contract, .. } => {
            let answer = eth_call(client, *contract, call_data(BALANCE_OF, Some(owner)))?;
            answer
                .as_deref()
                .and_then(first_word)
                .ok_or(TokenError::Invalid)
        }
    }
}

/// The first 32-byte word of ABI-encoded data as a number.
pub fn first_word(data: &[u8]) -> Option<U256> {
    let word = data.get(..32)?;
    Some(U256::from_be_slice(word))
}

/// The text of a `symbol()` answer: an ABI-encoded `string`, or a
/// `bytes32` with trailing zero bytes.
pub fn decode_symbol(data: &[u8]) -> Option<String> {
    let bytes = if data.len() == 32 {
        let end = data
            .iter()
            .rposition(|byte| *byte != 0)
            .map_or(0, |at| at + 1);
        data[..end].to_vec()
    } else {
        let offset = usize::try_from(first_word(data)?).ok()?;
        let length_end = offset.checked_add(32)?;
        let length = usize::try_from(U256::from_be_slice(data.get(offset..length_end)?)).ok()?;
        data.get(length_end..length_end.checked_add(length)?)?
            .to_vec()
    };
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::keccak256;

    #[test]
    fn selectors_are_the_hashes_of_the_signatures() {
        for (selector, signature) in [
            (BALANCE_OF, "balanceOf(address)"),
            (DECIMALS, "decimals()"),
            (SYMBOL, "symbol()"),
            (TRANSFER, "transfer(address,uint256)"),
        ] {
            assert_eq!(selector, keccak256(signature)[..4], "{signature}");
        }
    }

    #[test]
    fn transfer_data_is_the_selector_and_two_words() {
        let to = Address::repeat_byte(0xab);
        let data = transfer_data(to, U256::from(0x1234));
        assert_eq!(data.len(), 4 + 32 + 32);
        assert_eq!(data[..4], TRANSFER);
        assert_eq!(data[4..16], [0u8; 12]);
        assert_eq!(&data[16..36], to.as_slice());
        assert_eq!(data[66..], [0x12, 0x34]);
        assert!(data[36..66].iter().all(|byte| *byte == 0));
    }

    fn abi_string(text: &str) -> Vec<u8> {
        let mut data = vec![0u8; 64];
        data[31] = 0x20;
        data[63] = u8::try_from(text.len()).unwrap();
        let mut padded = text.as_bytes().to_vec();
        padded.resize(text.len().div_ceil(32) * 32, 0);
        data.extend(padded);
        data
    }

    #[test]
    fn symbols_in_both_encodings() {
        assert_eq!(decode_symbol(&abi_string("USDC")).as_deref(), Some("USDC"));
        let long = "A".repeat(33);
        assert_eq!(decode_symbol(&abi_string(&long)), Some(long));
        let mut bytes32 = [0u8; 32];
        bytes32[..3].copy_from_slice(b"MKR");
        assert_eq!(decode_symbol(&bytes32).as_deref(), Some("MKR"));
        assert_eq!(decode_symbol(&[0u8; 32]).as_deref(), Some(""));
        // Too short, a length past the end, an offset past the end.
        assert_eq!(decode_symbol(&[0u8; 5]), None);
        let mut cut = abi_string("USDC");
        cut.truncate(66);
        assert_eq!(decode_symbol(&cut), None);
        let mut far = abi_string("USDC");
        far[31] = 0xff;
        assert_eq!(decode_symbol(&far), None);
        // Not UTF-8.
        let mut invalid = [0u8; 32];
        invalid[0] = 0xff;
        assert_eq!(decode_symbol(&invalid), None);
    }
}
