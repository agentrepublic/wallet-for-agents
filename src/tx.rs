//! Transactions: the gas budget that `address --chain` suggests, receipts,
//! and the status of a transaction by its hash.

use alloy_primitives::{Address, U256};
use serde_json::{Value, json};

use crate::chains::{Chain, FeeModel, GAS_PRICE_ORACLE};
use crate::erc20;
use crate::output::{Warning, WarningCode};
use crate::rpc::{self, Client, RpcError};

/// The gas of one payment that the budget assumes.
pub const BUDGET_GAS_PER_PAYMENT: u64 = 70_000;

/// The payments the budget covers: the payment, the return of a token and
/// the return of the native coin.
pub const BUDGET_PAYMENTS: u64 = 3;

/// How many times the current base fee the budget allows for.
pub const BUDGET_BASE_FEE_FACTOR: u64 = 6;

/// How many times the current L1 fee the budget allows for, per payment.
pub const BUDGET_L1_FEE_FACTOR: u64 = 2;

/// The length in bytes of a transaction that the L1 fee of the budget is
/// computed for.
pub const BUDGET_TX_BYTES: u64 = 180;

/// `getL1FeeUpperBound(uint256)` of the `GasPriceOracle`.
pub const L1_FEE_UPPER_BOUND: [u8; 4] = [0xf1, 0xc7, 0xa5, 0x8b];
/// `getOperatorFee(uint256)` of the `GasPriceOracle`.
pub const OPERATOR_FEE: [u8; 4] = [0x27, 0x5a, 0xed, 0xd2];

/// Why the gas budget could not be computed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BudgetError {
    /// The latest block has no `baseFeePerGas`.
    UnsupportedChain,
    /// The oracle did not answer, or the numbers are out of range.
    Unavailable(String),
    Rpc(RpcError),
}

impl From<RpcError> for BudgetError {
    fn from(error: RpcError) -> Self {
        BudgetError::Rpc(error)
    }
}

/// What the latest block says about fees.
enum LatestBlock {
    BaseFee(U256),
    NoBaseFee,
}

/// The native coin, in wei, to send for gas:
/// `3 * 70 000 * (6 * base fee + tip)`, on OP Stack plus
/// `3 * 2 * getL1FeeUpperBound(180)` and `getOperatorFee(210 000)`,
/// rounded up to two significant digits.
pub fn gas_budget(client: &mut Client, chain: &Chain) -> Result<U256, BudgetError> {
    let block = client.call("eth_getBlockByNumber", json!(["latest", false]), |block| {
        let block = block.as_object()?;
        match block.get("baseFeePerGas") {
            None | Some(Value::Null) => Some(LatestBlock::NoBaseFee),
            Some(fee) => rpc::parse_quantity_u256(fee).map(LatestBlock::BaseFee),
        }
    })?;
    let base_fee = match block {
        LatestBlock::BaseFee(fee) => fee,
        LatestBlock::NoBaseFee => return Err(BudgetError::UnsupportedChain),
    };
    let tip = client.call(
        "eth_maxPriorityFeePerGas",
        json!([]),
        rpc::parse_quantity_u256,
    )?;
    let gas = U256::from(BUDGET_PAYMENTS * BUDGET_GAS_PER_PAYMENT);
    let overflow = || BudgetError::Unavailable("the fee is out of range".to_owned());
    let price = base_fee
        .checked_mul(U256::from(BUDGET_BASE_FEE_FACTOR))
        .and_then(|fee| fee.checked_add(tip))
        .ok_or_else(overflow)?;
    let mut total = gas.checked_mul(price).ok_or_else(overflow)?;
    if chain.fee_model == FeeModel::OpStack {
        let l1 = oracle(client, L1_FEE_UPPER_BOUND, U256::from(BUDGET_TX_BYTES))?;
        let operator = oracle(client, OPERATOR_FEE, gas)?;
        let l1 = l1
            .checked_mul(U256::from(BUDGET_PAYMENTS * BUDGET_L1_FEE_FACTOR))
            .ok_or_else(overflow)?;
        total = total
            .checked_add(l1)
            .and_then(|sum| sum.checked_add(operator))
            .ok_or_else(overflow)?;
    }
    Ok(round_up_to_two_digits(total))
}

/// Calls a function of the `GasPriceOracle` with one `uint256` argument.
fn oracle(client: &mut Client, selector: [u8; 4], argument: U256) -> Result<U256, BudgetError> {
    let mut data = selector.to_vec();
    data.extend_from_slice(&argument.to_be_bytes::<32>());
    let contract = Address::parse_checksummed(GAS_PRICE_ORACLE, None)
        .expect("a unit test of the chains module checks this address");
    let answer = erc20::eth_call(
        client,
        contract,
        format!("0x{}", alloy_primitives::hex::encode(data)),
    )?;
    answer
        .as_deref()
        .and_then(|bytes| bytes.get(..32))
        .map(U256::from_be_slice)
        .ok_or_else(|| BudgetError::Unavailable("the gas price oracle did not answer".to_owned()))
}

/// Rounds up to two significant decimal digits: 123 456 becomes 130 000.
pub fn round_up_to_two_digits(value: U256) -> U256 {
    let hundred = U256::from(100);
    if value < hundred {
        return value;
    }
    let mut unit = U256::from(1);
    while value / unit >= hundred {
        unit *= U256::from(10);
    }
    let quotient = value / unit;
    let rounded = if value % unit == U256::ZERO {
        quotient
    } else {
        quotient + U256::from(1)
    };
    rounded.saturating_mul(unit)
}

/// Why the wallet does not count a transaction in a block as a payment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    /// The execution reverted.
    Reverted,
    /// The execution succeeded, but the token contract logged no
    /// `Transfer` from the wallet to the recipient.
    NoTransferEvent,
}

impl FailureKind {
    /// The value of `failure` in a response.
    pub const fn name(self) -> &'static str {
        match self {
            FailureKind::Reverted => "reverted",
            FailureKind::NoTransferEvent => "no_transfer_event",
        }
    }
}

/// The status of a transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// A receipt shows a successful execution.
    Confirmed { block: u64, confirmations: u64 },
    /// A receipt does not show the payment.
    Failed {
        block: u64,
        confirmations: u64,
        failure: FailureKind,
    },
    /// No endpoint showed a receipt.
    Unknown,
}

impl Status {
    /// The fields of a `tx` response for this status.
    pub fn fields(&self) -> Value {
        match self {
            Status::Confirmed {
                block,
                confirmations,
            } => json!({"status": "confirmed", "confirmations": confirmations, "block": block}),
            Status::Failed {
                block,
                confirmations,
                failure,
            } => json!({
                "status": "failed",
                "failure": failure.name(),
                "confirmations": confirmations,
                "block": block,
            }),
            Status::Unknown => json!({"status": "unknown", "confirmations": 0, "block": null}),
        }
    }
}

/// `Transfer(address,address,uint256)`: the first topic of the event.
pub const TRANSFER_TOPIC: [u8; 32] = [
    0xdd, 0xf2, 0x52, 0xad, 0x1b, 0xe2, 0xc8, 0x9b, 0x69, 0xc2, 0xb0, 0x68, 0xfc, 0x37, 0x8d, 0xaa,
    0x95, 0x2b, 0xa7, 0xf1, 0x63, 0xc4, 0xa1, 0x16, 0x28, 0xf5, 0x5a, 0x4d, 0xf5, 0x23, 0xb3, 0xef,
];

/// A payment of a token: the `Transfer` event that shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TokenPayment {
    pub contract: Address,
    pub from: Address,
    pub to: Address,
}

/// What a receipt says about a transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Receipt {
    pub block: u64,
    /// Whether the execution succeeded (`status` 1).
    pub success: bool,
    /// The fee paid: `gasUsed x effectiveGasPrice`, plus, where the
    /// receipt has them (OP Stack), `l1Fee` and the operator fee. `None`
    /// when the receipt lacks a field.
    pub fee: Option<U256>,
    /// For a token payment, the sum of the `Transfer` events of its
    /// contract from the wallet to the recipient; `None` when there is no
    /// such event, and for a payment of the native coin.
    pub transferred: Option<U256>,
}

impl Receipt {
    /// Why the receipt does not show the payment, or `None` when it does. A
    /// token payment needs its `Transfer` event besides a successful
    /// execution.
    pub fn failure(&self, token: Option<&TokenPayment>) -> Option<FailureKind> {
        if !self.success {
            Some(FailureKind::Reverted)
        } else if token.is_some() && self.transferred.is_none() {
            Some(FailureKind::NoTransferEvent)
        } else {
            None
        }
    }
}

/// Parses an answer to `eth_getTransactionReceipt` for `hash`: `Some(None)`
/// for `null`, `None` when the answer is not usable. A receipt is usable
/// only when its `transactionHash` is `hash`, in upper or lower case. For a
/// payment of `token`, it is usable only when its logs can be read.
pub fn parse_receipt(
    hash: &str,
    value: &Value,
    token: Option<&TokenPayment>,
) -> Option<Option<Receipt>> {
    if value.is_null() {
        return Some(None);
    }
    let receipt = value.as_object()?;
    if !receipt
        .get("transactionHash")?
        .as_str()?
        .eq_ignore_ascii_case(hash)
    {
        return None;
    }
    let block = rpc::parse_quantity_u64(receipt.get("blockNumber")?)?;
    let success = match receipt.get("status")?.as_str()? {
        "0x1" => true,
        "0x0" => false,
        _ => return None,
    };
    let quantity = |key: &str| receipt.get(key).and_then(rpc::parse_quantity_u256);
    let gas_fee = quantity("gasUsed")
        .zip(quantity("effectiveGasPrice"))
        .and_then(|(gas, price)| gas.checked_mul(price));
    let l1_fee = match receipt.get("l1Fee") {
        None | Some(Value::Null) => Some(U256::ZERO),
        Some(l1) => rpc::parse_quantity_u256(l1),
    };
    let fee = gas_fee
        .zip(l1_fee)
        .and_then(|(gas, l1)| gas.checked_add(l1))
        .zip(quantity("gasUsed").and_then(|gas| operator_fee(receipt, gas)))
        .and_then(|(fee, operator)| fee.checked_add(operator));
    let transferred = match token {
        Some(token) => transferred(receipt.get("logs")?, token)?,
        None => None,
    };
    Some(Some(Receipt {
        block,
        success,
        fee,
        transferred,
    }))
}

/// The operator fee of OP Stack that a receipt shows, for `gas` used; zero
/// when the receipt has neither `operatorFeeScalar` nor
/// `operatorFeeConstant`. As op-geth charges it (`core/types/rollup_cost.go`,
/// `NewOperatorCostFunc`): from the Jovian upgrade, the receipt of which
/// carries `daFootprintGasScalar`, `gas x scalar x 100 + constant`; before
/// it, `gas x scalar / 1 000 000 + constant`. `None` when one field is
/// missing or is not a number.
fn operator_fee(receipt: &serde_json::Map<String, Value>, gas: U256) -> Option<U256> {
    let field = |key: &str| match receipt.get(key) {
        None | Some(Value::Null) => Some(None),
        Some(value) => rpc::parse_quantity_u256(value).map(Some),
    };
    let (scalar, constant) = match (field("operatorFeeScalar")?, field("operatorFeeConstant")?) {
        (None, None) => return Some(U256::ZERO),
        (Some(scalar), Some(constant)) => (scalar, constant),
        _ => return None,
    };
    let scaled = gas.checked_mul(scalar)?;
    let variable = if field("daFootprintGasScalar")?.is_some() {
        scaled.checked_mul(U256::from(100))?
    } else {
        scaled / U256::from(1_000_000)
    };
    variable.checked_add(constant)
}

/// The sum of the `Transfer` events of `token.contract` from `token.from`
/// to `token.to` in the logs of a receipt: `Some(None)` when there is none,
/// `None` when the logs cannot be read.
fn transferred(logs: &Value, token: &TokenPayment) -> Option<Option<U256>> {
    let mut sum: Option<U256> = None;
    for log in logs.as_array()? {
        let log = log.as_object()?;
        let contract: Address = log.get("address")?.as_str()?.parse().ok()?;
        let topics = log
            .get("topics")?
            .as_array()?
            .iter()
            .map(|topic| rpc::parse_data(topic).filter(|bytes| bytes.len() == 32))
            .collect::<Option<Vec<Vec<u8>>>>()?;
        let data = rpc::parse_data(log.get("data")?)?;
        let is_transfer = topics.len() == 3 && topics[0] == TRANSFER_TOPIC && data.len() == 32;
        if !is_transfer || contract != token.contract {
            continue;
        }
        let from = Address::from_slice(&topics[1][12..]);
        let to = Address::from_slice(&topics[2][12..]);
        if from == token.from && to == token.to {
            let amount = U256::from_be_slice(&data);
            sum = Some(sum.unwrap_or(U256::ZERO).checked_add(amount)?);
        }
    }
    Some(sum)
}

/// Looks for the receipt of `hash`, a payment of `token` when given, on
/// every endpoint in order; returns the endpoint that showed it. An answer
/// `null` from one endpoint is not final: the next one is asked.
pub fn find_receipt(
    client: &mut Client,
    hash: &str,
    token: Option<&TokenPayment>,
) -> Result<Option<(usize, Receipt)>, RpcError> {
    client.search("eth_getTransactionReceipt", json!([hash]), |value| {
        parse_receipt(hash, value, token)
    })
}

/// The confirmations of a receipt in `block`, counted on endpoint `index`:
/// the latest block minus `block` plus one, at least one.
pub fn confirmations(client: &mut Client, index: usize, block: u64) -> Result<u64, RpcError> {
    let latest = client.call_at(index, "eth_blockNumber", json!([]), rpc::parse_quantity_u64)?;
    Ok(latest.saturating_sub(block).saturating_add(1).max(1))
}

/// The receipt of `hash` and its confirmations, both from the first
/// endpoint in order that shows them. An answer `null` from one endpoint is
/// not final, and an endpoint that shows the receipt but gives no usable
/// latest block is left for the next one. `Ok(None)` when an endpoint
/// answered `null` and none showed a receipt; when one showed it but no
/// endpoint could count its confirmations, the call is unavailable.
fn receipt_with_confirmations(
    client: &mut Client,
    hash: &str,
    token: Option<&TokenPayment>,
) -> Result<Option<(Receipt, u64)>, RpcError> {
    let mut tried = Vec::new();
    let mut answered_null = false;
    let mut seen = false;
    for index in 0..client.len() {
        let found = client.call_at(index, "eth_getTransactionReceipt", json!([hash]), |value| {
            parse_receipt(hash, value, token)
        });
        match found {
            Ok(Some(receipt)) => match confirmations(client, index, receipt.block) {
                Ok(count) => return Ok(Some((receipt, count))),
                Err(RpcError::Unavailable { tried: more }) => {
                    seen = true;
                    tried.extend(more);
                }
                Err(error) => return Err(error),
            },
            Ok(None) => answered_null = true,
            Err(RpcError::Unavailable { tried: more }) => tried.extend(more),
            Err(error) => return Err(error),
        }
    }
    if answered_null && !seen {
        Ok(None)
    } else {
        Err(RpcError::Unavailable { tried })
    }
}

/// The status of the first of `hashes` that has a receipt, and that hash;
/// [`Status::Unknown`] with the first hash when an endpoint answered
/// `null` for every one of them. When no endpoint gave a usable answer
/// for one of `hashes` and none has a receipt, the status is not known:
/// that hash may be the one in a block, so the error is returned. For a
/// payment of `token`, a successful receipt without its `Transfer` event
/// is [`FailureKind::NoTransferEvent`], and a confirmed one comes with the
/// amount its `Transfer` events moved. An answer `null` from one endpoint
/// is not final: the next one is asked. The confirmations are counted on
/// the endpoint that showed the receipt; one that fails to count them is
/// left for the next endpoint.
pub fn status_of_any(
    client: &mut Client,
    hashes: &[String],
    token: Option<&TokenPayment>,
) -> Result<(Status, String, Option<U256>), RpcError> {
    let mut last_error = None;
    for hash in hashes {
        match receipt_with_confirmations(client, hash, token) {
            Ok(Some((receipt, confirmations))) => {
                let (status, moved) = match receipt.failure(token) {
                    None => (
                        Status::Confirmed {
                            block: receipt.block,
                            confirmations,
                        },
                        receipt.transferred,
                    ),
                    Some(failure) => (
                        Status::Failed {
                            block: receipt.block,
                            confirmations,
                            failure,
                        },
                        None,
                    ),
                };
                return Ok((status, hash.clone(), moved));
            }
            Ok(None) => {}
            Err(RpcError::Unavailable { tried }) => {
                last_error = Some(RpcError::Unavailable { tried });
            }
            Err(error) => return Err(error),
        }
    }
    match last_error {
        Some(error) => Err(error),
        None => Ok((
            Status::Unknown,
            hashes.first().cloned().unwrap_or_default(),
            None,
        )),
    }
}

/// Looks for the receipt of `hash` on every endpoint in order. An answer
/// `null` from one endpoint is not final: the next one is asked. The
/// confirmations are counted on the endpoint that showed the receipt.
pub fn status(client: &mut Client, hash: &str) -> Result<Status, RpcError> {
    status_of_any(client, &[hash.to_owned()], None).map(|(status, _, _)| status)
}

/// `AMOUNT_DIFFERS` for a done token payment to `to` whose `Transfer`
/// events moved `moved` instead of the `asked` amount, both in words.
pub fn amount_differs(moved: &str, asked: &str, to: Address) -> Warning {
    Warning {
        code: WarningCode::AmountDiffers,
        message: format!(
            "the token contract moved {moved} to {}, not the {asked} asked for; the payment is \
             done, and a repeat would be a second one",
            to.to_checksum(None)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::keccak256;

    #[test]
    fn oracle_selectors_are_the_hashes_of_the_signatures() {
        assert_eq!(
            L1_FEE_UPPER_BOUND,
            keccak256("getL1FeeUpperBound(uint256)")[..4]
        );
        assert_eq!(OPERATOR_FEE, keccak256("getOperatorFee(uint256)")[..4]);
    }

    #[test]
    fn receipt_counts_only_for_the_hash_that_was_asked() {
        let hash = format!("0x{}", "ab".repeat(32));
        let receipt = |transaction_hash: Value| {
            json!({
                "transactionHash": transaction_hash,
                "blockNumber": "0x10",
                "status": "0x1",
                "gasUsed": "0x5208",
                "effectiveGasPrice": "0x3b9aca00",
            })
        };
        let expected = Receipt {
            block: 16,
            success: true,
            fee: Some(U256::from(21_000_000_000_000_u64)),
            transferred: None,
        };
        assert_eq!(
            parse_receipt(&hash, &receipt(json!(hash)), None),
            Some(Some(expected.clone()))
        );
        assert_eq!(
            parse_receipt(
                &hash,
                &receipt(json!(hash.to_uppercase().replace("0X", "0x"))),
                None
            ),
            Some(Some(expected))
        );
        assert_eq!(parse_receipt(&hash, &Value::Null, None), Some(None));
        let other = format!("0x{}", "11".repeat(32));
        for unusable in [json!(other), json!(null), json!(7), json!("")] {
            assert_eq!(
                parse_receipt(&hash, &receipt(unusable.clone()), None),
                None,
                "{unusable}"
            );
        }
        let mut without = receipt(json!(hash));
        without.as_object_mut().unwrap().remove("transactionHash");
        assert_eq!(parse_receipt(&hash, &without, None), None);
    }

    #[test]
    fn transfer_topic_is_the_hash_of_the_event_signature() {
        assert_eq!(
            TRANSFER_TOPIC,
            keccak256("Transfer(address,address,uint256)").0
        );
    }

    /// A receipt of `hash` with `gasUsed` 50 000, a gas price of 1 000 wei
    /// and the fields of `extra`.
    fn receipt_with(hash: &str, extra: Value) -> Value {
        let mut receipt = json!({
            "transactionHash": hash,
            "blockNumber": "0x10",
            "status": "0x1",
            "gasUsed": "0xc350",
            "effectiveGasPrice": "0x3e8",
            "logs": [],
        });
        for (key, value) in extra.as_object().unwrap() {
            receipt[key] = value.clone();
        }
        receipt
    }

    #[test]
    fn fee_paid_on_op_stack_holds_the_l1_fee_and_the_operator_fee() {
        let hash = format!("0x{}", "cd".repeat(32));
        let fee = |extra: Value| {
            parse_receipt(&hash, &receipt_with(&hash, extra), None)
                .unwrap()
                .unwrap()
                .fee
        };
        // Gas alone: 50 000 x 1 000.
        assert_eq!(fee(json!({})), Some(U256::from(50_000_000_u64)));
        // With an L1 fee of 7 000.
        assert_eq!(
            fee(json!({"l1Fee": "0x1b58"})),
            Some(U256::from(50_007_000_u64))
        );
        // Isthmus: 50 000 x 2 500 000 / 1 000 000 + 300 = 125 300.
        assert_eq!(
            fee(json!({
                "l1Fee": "0x1b58",
                "operatorFeeScalar": "0x2625a0",
                "operatorFeeConstant": "0x12c",
            })),
            Some(U256::from(50_000_000_u64 + 7_000 + 125_300))
        );
        // Jovian, whose receipts carry daFootprintGasScalar:
        // 50 000 x 3 x 100 + 300 = 15 000 300.
        assert_eq!(
            fee(json!({
                "l1Fee": "0x1b58",
                "operatorFeeScalar": "0x3",
                "operatorFeeConstant": "0x12c",
                "daFootprintGasScalar": "0x190",
            })),
            Some(U256::from(50_000_000_u64 + 7_000 + 15_000_300))
        );
        // One of the two operator fields alone, or a field that is not a
        // number: the fee is not known.
        assert_eq!(fee(json!({"operatorFeeScalar": "0x3"})), None);
        assert_eq!(
            fee(json!({"operatorFeeScalar": "0x3", "operatorFeeConstant": 5})),
            None
        );
    }

    #[test]
    fn token_payment_counts_only_transfers_of_its_contract_from_the_wallet_to_its_recipient() {
        let hash = format!("0x{}", "ef".repeat(32));
        let contract: Address = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"
            .parse()
            .unwrap();
        let other: Address = "0xdAC17F958D2ee523a2206206994597C13D831ec7"
            .parse()
            .unwrap();
        let wallet = Address::repeat_byte(0x11);
        let recipient = Address::repeat_byte(0x22);
        let token = TokenPayment {
            contract,
            from: wallet,
            to: recipient,
        };
        let topic = |address: Address| format!("0x{:0>64}", alloy_primitives::hex::encode(address));
        let transfer = |contract: Address, from: Address, to: Address, amount: u64| {
            json!({
                "address": contract.to_checksum(None),
                "topics": [
                    format!("0x{}", alloy_primitives::hex::encode(TRANSFER_TOPIC)),
                    topic(from),
                    topic(to),
                ],
                "data": format!("0x{amount:064x}"),
            })
        };
        let parse = |logs: Value| {
            parse_receipt(
                &hash,
                &receipt_with(&hash, json!({"logs": logs})),
                Some(&token),
            )
        };
        let paid = |logs: Value| parse(logs).unwrap().unwrap().transferred;
        assert_eq!(
            paid(json!([transfer(contract, wallet, recipient, 5)])),
            Some(U256::from(5))
        );
        // Two events add up; events of another contract, sender or
        // recipient do not count.
        assert_eq!(
            paid(json!([
                transfer(contract, wallet, recipient, 5),
                transfer(other, wallet, recipient, 100),
                transfer(contract, other, recipient, 100),
                transfer(contract, recipient, wallet, 100),
                transfer(contract, wallet, other, 100),
                transfer(contract, wallet, recipient, 2),
            ])),
            Some(U256::from(7))
        );
        assert_eq!(paid(json!([transfer(other, wallet, recipient, 5)])), None);
        // A transfer of the token to the recipient from someone else is
        // not a payment of the wallet.
        assert_eq!(paid(json!([transfer(contract, other, recipient, 5)])), None);
        assert_eq!(paid(json!([])), None);
        let receipt = parse(json!([])).unwrap().unwrap();
        assert_eq!(
            receipt.failure(Some(&token)),
            Some(FailureKind::NoTransferEvent)
        );
        assert_eq!(receipt.failure(None), None);
        // Logs that cannot be read leave the receipt unusable.
        assert_eq!(parse(json!("none")), None);
        assert_eq!(parse(json!([{"address": "0x12"}])), None);
    }

    #[test]
    fn rounding_up_keeps_two_significant_digits() {
        let cases: &[(u128, u128)] = &[
            (0, 0),
            (7, 7),
            (99, 99),
            (100, 100),
            (101, 110),
            (110, 110),
            (123_456, 130_000),
            (990, 990),
            (991, 1_000),
            (999, 1_000),
            (1_000_001, 1_100_000),
        ];
        for (value, expected) in cases {
            assert_eq!(
                round_up_to_two_digits(U256::from(*value)),
                U256::from(*expected),
                "{value}"
            );
        }
    }
}
