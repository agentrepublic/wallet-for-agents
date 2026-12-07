//! `send` of a token and of the whole balance (`--amount all`): the call of
//! `transfer`, the `Transfer` event that shows the payment, the checks of
//! both balances, the tokens left behind and the replacement of a payment
//! of all of the native coin. The node is `anvil`; the tokens are the test
//! token of `tests/fixtures/test_token.asm` at the addresses of the table
//! of chains.

mod common;

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::node::{self, Anvil, L1_FEE_UPPER_BOUND, OPERATOR_FEE, mode, word};
use common::stub::{Reply, Request, Stub, closed_url};
use common::{Call, Scratch, command, new_wallet, run_command};
use serde_json::{Value, json};

const ETHER: u128 = 1_000_000_000_000_000_000;
const GWEI: u128 = 1_000_000_000;
/// One USDC or USDT in minimal units.
const DOLLAR: u128 = 1_000_000;
const ETHEREUM_USDC: &str = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48";
const ETHEREUM_USDT: &str = "0xdAC17F958D2ee523a2206206994597C13D831ec7";
const BASE_USDC: &str = "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913";
const ORACLE: &str = "0x420000000000000000000000000000000000000F";
const SEND_RAW: &str = "eth_sendRawTransaction";
/// The seconds a call waits when the test expects no receipt.
const SHORT: u64 = 8;
/// The seconds a call may take when the test expects a receipt.
const LONG: u64 = 30;

/// A recipient that no other payment of the test uses.
fn recipient(number: u32) -> String {
    format!("0x{:040x}", 0xb0b0_0000_u64 + u64::from(number))
}

/// A wallet in a new data directory, for one chain.
struct Wallet {
    _scratch: Scratch,
    home: PathBuf,
    address: String,
    chain: &'static str,
    chain_id: u64,
}

impl Wallet {
    fn new(name: &str, chain: &'static str, chain_id: u64) -> Wallet {
        let scratch = Scratch::new(name);
        let (home, address) = new_wallet(&scratch);
        Wallet {
            _scratch: scratch,
            home,
            address,
            chain,
            chain_id,
        }
    }

    fn log(&self) -> PathBuf {
        self.home.join("sends").join(format!(
            "{}-{}.jsonl",
            self.chain_id,
            self.address.to_lowercase()
        ))
    }

    /// The lines of the log, parsed.
    fn lines(&self) -> Vec<Value> {
        fs::read_to_string(self.log())
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).expect("a line of the log is JSON"))
            .collect()
    }

    /// The events of the log as `(id, event)`.
    fn events(&self) -> Vec<(u64, String)> {
        self.lines()
            .iter()
            .map(|line| {
                (
                    line["id"].as_u64().unwrap(),
                    line["event"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }

    fn signed(&self) -> Vec<Value> {
        self.lines()
            .into_iter()
            .filter(|line| line["event"] == "signed")
            .collect()
    }

    /// `send` through the binary with one endpoint.
    fn send(&self, url: &str, to: &str, amount: &str, timeout: u64, extra: &[&str]) -> Call {
        let timeout = timeout.to_string();
        let mut process = command([
            "send",
            "--chain",
            self.chain,
            "--rpc",
            url,
            "--to",
            to,
            "--amount",
            amount,
            "--timeout",
            &timeout,
        ]);
        process.args(extra).arg("--home").arg(&self.home);
        run_command(&mut process)
    }

    /// `tx` of `hash` through the binary, with the log of this wallet.
    fn tx(&self, url: &str, hash: &str) -> Call {
        tx_in(&self.home, self.chain, url, hash)
    }
}

fn tx_in(home: &Path, chain: &str, url: &str, hash: &str) -> Call {
    run_command(
        command(["tx", hash, "--chain", chain, "--rpc", url])
            .arg("--home")
            .arg(home),
    )
}

fn quantity(value: &Value) -> u128 {
    u128::from_str_radix(value.as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
}

fn decimal(value: &Value) -> u128 {
    value.as_str().unwrap().parse().unwrap()
}

fn balance(anvil: &Anvil, address: &str) -> u128 {
    quantity(&anvil.call("eth_getBalance", json!([address, "latest"])))
}

fn count(anvil: &Anvil, address: &str) -> u64 {
    quantity(&anvil.call("eth_getTransactionCount", json!([address, "latest"]))) as u64
}

fn receipt(anvil: &Anvil, hash: &str) -> Value {
    anvil.call("eth_getTransactionReceipt", json!([hash]))
}

/// What the wallet paid for the transaction `hash`: gas used x price.
fn gas_paid(anvil: &Anvil, hash: &str) -> u128 {
    let receipt = receipt(anvil, hash);
    quantity(&receipt["gasUsed"]) * quantity(&receipt["effectiveGasPrice"])
}

fn warning_codes(call: &Call) -> Vec<String> {
    call.envelope["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|warning| warning["code"].as_str().unwrap().to_owned())
        .collect()
}

fn warning<'a>(call: &'a Call, code: &str) -> &'a str {
    call.envelope["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|warning| warning["code"] == code)
        .and_then(|warning| warning["message"].as_str())
        .unwrap_or_else(|| panic!("no {code} in {}", call.envelope))
}

/// Chain 1 with both known tokens as test tokens in `token_mode`, and `ether`
/// and `dollars` (minimal units) for the wallet.
fn ethereum(wallet: &Wallet, token_mode: u64, ether: u128, dollars: u128) -> Anvil {
    let anvil = Anvil::start(1, &[]);
    anvil.install_test_token(ETHEREUM_USDC, 6, "USDC", token_mode);
    anvil.install_test_token(ETHEREUM_USDT, 6, "USDT", token_mode);
    anvil.set_balance(&wallet.address, ether);
    anvil.set_token_balance(ETHEREUM_USDC, &wallet.address, dollars);
    anvil
}

/// Passes `request` to the node at `url` and returns its answer.
fn forward(url: &str, request: &Request) -> Reply {
    let reply = node::call(url, &request.method, request.params.clone());
    match reply.get("error") {
        Some(error) => Reply::Error(
            error["code"].as_i64().unwrap_or(-32000),
            error["message"].as_str().unwrap_or_default().to_owned(),
        ),
        None => Reply::Result(reply["result"].clone()),
    }
}

/// A test intermediary before the node at `url`: `rule` answers a request
/// itself, or returns `None` to pass it on.
fn proxy(url: &str, rule: impl Fn(&Request) -> Option<Reply> + Send + Sync + 'static) -> Stub {
    let url = url.to_owned();
    Stub::start(move |request| rule(request).unwrap_or_else(|| forward(&url, request)))
}

fn sends_received(stub: &Stub) -> usize {
    stub.methods()
        .iter()
        .filter(|method| *method == SEND_RAW)
        .count()
}

/// Every file under `dir` with its content; `None` when `dir` does not
/// exist.
fn snapshot(dir: &Path) -> Option<Vec<(PathBuf, Vec<u8>)>> {
    if !dir.exists() {
        return None;
    }
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        files.push((dir.clone(), Vec::new()));
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.push((path.clone(), fs::read(&path).unwrap()));
            }
        }
    }
    files.sort();
    Some(files)
}

// Payments of a token.

#[test]
fn token_payment_calls_transfer_and_the_recipient_gets_the_amount() {
    let wallet = Wallet::new("token-transfer", "ethereum", 1);
    let anvil = ethereum(&wallet, 0, ETHER, 10 * DOLLAR);
    let to = recipient(1);

    let call = wallet.send(&anvil.url, &to, "1.5", LONG, &["--token", "USDC"]);
    let data = call.data();
    assert_eq!(data["status"], "confirmed");
    assert_eq!(
        data["sent"],
        json!({"symbol": "USDC", "contract": ETHEREUM_USDC, "decimals": 6,
               "amount": "1.5", "units": "1500000"})
    );
    assert_eq!(anvil.token_balance(ETHEREUM_USDC, &to), 1_500_000);
    assert_eq!(
        anvil.token_balance(ETHEREUM_USDC, &wallet.address),
        10 * DOLLAR - 1_500_000
    );
    // The transaction calls transfer(to, units) of the contract and
    // carries no coin.
    let hash = data["hash"].as_str().unwrap();
    let transaction = anvil.call("eth_getTransactionByHash", json!([hash]));
    assert_eq!(
        transaction["to"].as_str().unwrap().to_lowercase(),
        ETHEREUM_USDC.to_lowercase()
    );
    assert_eq!(quantity(&transaction["value"]), 0);
    assert_eq!(
        transaction["input"],
        format!(
            "0xa9059cbb{:0>64}{:064x}",
            to.trim_start_matches("0x"),
            1_500_000
        )
    );
    let signed = wallet.signed();
    assert_eq!(signed.len(), 1);
    assert_eq!(signed[0]["asset"], ETHEREUM_USDC);
    assert_eq!(signed[0]["to"].as_str().unwrap().to_lowercase(), to);
    assert_eq!(signed[0]["amount"], "1500000");
    assert_eq!(signed[0]["units"], "1500000");
    assert_eq!(wallet.events().last().unwrap().1, "confirmed");

    // A token given by an address that the table does not know: its
    // decimals come from the contract.
    let other = recipient(2);
    let contract = recipient(3);
    anvil.install_test_token(&contract, 2, "TWO", 0);
    anvil.set_token_balance(&contract, &wallet.address, 1_000);
    let call = wallet.send(&anvil.url, &other, "0.5", LONG, &["--token", &contract]);
    assert_eq!(call.data()["sent"]["units"], "50");
    assert_eq!(call.data()["sent"]["symbol"], "TWO");
    assert_eq!(anvil.token_balance(&contract, &other), 50);
    let call = wallet.send(&anvil.url, &other, "0.505", LONG, &["--token", &contract]);
    assert_eq!(call.error()["code"], "INVALID_AMOUNT");
}

#[test]
fn token_without_a_return_value_is_paid() {
    let wallet = Wallet::new("token-silent", "ethereum", 1);
    let anvil = ethereum(&wallet, mode::NO_RETURN, ETHER, 0);
    anvil.set_token_balance(ETHEREUM_USDT, &wallet.address, 5 * DOLLAR);
    let to = recipient(4);
    // The token really returns nothing.
    let data = format!("0xa9059cbb{:0>64}{:064x}", to.trim_start_matches("0x"), 1);
    let answer = anvil.call(
        "eth_call",
        json!([{"from": wallet.address, "to": ETHEREUM_USDT, "data": data}, "latest"]),
    );
    assert_eq!(answer, "0x");

    let call = wallet.send(&anvil.url, &to, "2", LONG, &["--token", "USDT"]);
    assert_eq!(call.data()["status"], "confirmed");
    assert_eq!(call.data()["sent"]["units"], "2000000");
    assert_eq!(anvil.token_balance(ETHEREUM_USDT, &to), 2 * DOLLAR);
}

#[test]
fn token_payment_without_a_transfer_event_fails() {
    let wallet = Wallet::new("token-no-event", "ethereum", 1);
    let anvil = ethereum(&wallet, mode::NO_EVENT, ETHER, 10 * DOLLAR);
    let to = recipient(5);

    let call = wallet.send(&anvil.url, &to, "1", LONG, &["--token", "USDC"]);
    let error = call.error();
    assert_eq!(error["code"], "TX_FAILED");
    assert_eq!(error["details"]["failure"], "no_transfer_event");
    // The wallet does not claim that nothing was paid: a token may move
    // funds without its event.
    let message = error["message"].as_str().unwrap();
    assert!(
        message.ends_with("the wallet cannot confirm the payment"),
        "{message}"
    );
    assert!(
        error["hint"]
            .as_str()
            .unwrap()
            .starts_with("check the balance of the recipient before you repeat the payment"),
        "{error}"
    );
    let hash = error["details"]["hash"].as_str().unwrap().to_owned();
    assert_eq!(
        error["details"]["fee"]["units"],
        gas_paid(&anvil, &hash).to_string()
    );
    // The chain shows a successful execution; the log shows a failure.
    assert_eq!(receipt(&anvil, &hash)["status"], "0x1");
    assert_eq!(
        wallet.events(),
        [
            (1, "signed".to_owned()),
            (1, "accepted".to_owned()),
            (1, "failed".to_owned())
        ]
    );

    // tx of the hash, with the log: failed, for the same reason.
    let data = wallet.tx(&anvil.url, &hash).data().clone();
    assert_eq!(data["status"], "failed");
    assert_eq!(data["failure"], "no_transfer_event");
    assert_eq!(data["requested_hash"], hash.as_str());
    // Without the log, tx knows no payment, only the execution.
    let scratch = Scratch::new("token-no-event-other");
    let (home, _) = new_wallet(&scratch);
    assert_eq!(
        tx_in(&home, "ethereum", &anvil.url, &hash).data()["status"],
        "confirmed"
    );

    // A failed payment does not stop a repeat as a duplicate.
    anvil.set_token_mode(ETHEREUM_USDC, 0);
    let repeat = wallet.send(&anvil.url, &to, "1", LONG, &["--token", "USDC"]);
    assert_eq!(repeat.data()["status"], "confirmed");
}

#[test]
fn transfer_event_of_another_contract_is_not_the_payment() {
    let wallet = Wallet::new("token-foreign-event", "ethereum", 1);
    let anvil = ethereum(&wallet, mode::FOREIGN_EVENT, ETHER, 10 * DOLLAR);
    let emitter = recipient(6);
    anvil.install_test_token(&emitter, 6, "FAKE", 0);
    anvil.set_emitter(ETHEREUM_USDC, &emitter);
    let to = recipient(7);

    let call = wallet.send(&anvil.url, &to, "1", LONG, &["--token", "USDC"]);
    let error = call.error();
    assert_eq!(error["code"], "TX_FAILED");
    assert_eq!(error["details"]["failure"], "no_transfer_event");
    // The receipt holds a Transfer from the wallet to the recipient of the
    // right amount, logged by the other contract.
    let hash = error["details"]["hash"].as_str().unwrap();
    let logs = receipt(&anvil, hash)["logs"].clone();
    assert_eq!(logs.as_array().unwrap().len(), 1, "{logs}");
    assert_eq!(logs[0]["address"].as_str().unwrap().to_lowercase(), emitter);
    assert_eq!(quantity(&logs[0]["data"]), DOLLAR);
    assert_eq!(wallet.events().last().unwrap().1, "failed");
    assert_eq!(
        wallet.tx(&anvil.url, hash).data()["failure"],
        "no_transfer_event"
    );
}

#[test]
fn token_with_a_holdback_is_paid_with_amount_differs() {
    let wallet = Wallet::new("token-holdback", "ethereum", 1);
    let anvil = ethereum(&wallet, 0, ETHER, 10 * DOLLAR);
    anvil.set_holdback(ETHEREUM_USDC, 10_000);
    let to = recipient(8);

    let call = wallet.send(&anvil.url, &to, "1", LONG, &["--token", "USDC"]);
    let data = call.data();
    assert_eq!(data["status"], "confirmed");
    assert_eq!(data["sent"]["units"], "990000");
    assert_eq!(data["sent"]["amount"], "0.99");
    assert_eq!(warning_codes(&call), ["AMOUNT_DIFFERS"]);
    assert!(warning(&call, "AMOUNT_DIFFERS").contains("0.99 USDC"));
    assert_eq!(anvil.token_balance(ETHEREUM_USDC, &to), 990_000);
    assert_eq!(wallet.events().last().unwrap().1, "confirmed");

    // The payment is done: a repeat would be a second one.
    let repeat = wallet.send(&anvil.url, &to, "1", LONG, &["--token", "USDC"]);
    assert_eq!(repeat.error()["code"], "DUPLICATE_PAYMENT");
    assert_eq!(anvil.token_balance(ETHEREUM_USDC, &to), 990_000);
}

#[test]
fn token_holdback_after_a_lost_answer_is_reported_by_the_repeat_and_by_tx() {
    let wallet = Wallet::new("token-holdback-lost", "ethereum", 1);
    let anvil = Anvil::start(1, &["--no-mining"]);
    anvil.install_test_token(ETHEREUM_USDC, 6, "USDC", 0);
    anvil.install_test_token(ETHEREUM_USDT, 6, "USDT", 0);
    anvil.set_balance(&wallet.address, ETHER);
    anvil.set_token_balance(ETHEREUM_USDC, &wallet.address, 10 * DOLLAR);
    anvil.set_holdback(ETHEREUM_USDC, 10_000);
    let to = recipient(23);

    // No block while the first call waits: its answer has no outcome.
    let first = wallet.send(&anvil.url, &to, "1", SHORT, &["--token", "USDC"]);
    assert_eq!(first.data()["status"], "unknown");
    let hash = first.data()["hash"].as_str().unwrap().to_owned();
    anvil.mine();
    assert_eq!(anvil.token_balance(ETHEREUM_USDC, &to), 990_000);

    // The repeat finds the payment done, and the amount it moved.
    let repeat = wallet.send(&anvil.url, &to, "1", LONG, &["--token", "USDC"]);
    assert_eq!(repeat.error()["code"], "DUPLICATE_PAYMENT");
    assert_eq!(
        warning_codes(&repeat),
        ["PREVIOUS_SEND_FINISHED", "AMOUNT_DIFFERS"]
    );
    assert!(warning(&repeat, "AMOUNT_DIFFERS").contains("moved 0.99 USDC"));
    assert_eq!(wallet.events().last().unwrap().1, "confirmed");
    assert_eq!(anvil.token_balance(ETHEREUM_USDC, &to), 990_000);

    // tx of the hash, with the log, shows the same.
    let shown = wallet.tx(&anvil.url, &hash);
    let data = shown.data();
    assert_eq!(data["status"], "confirmed");
    assert_eq!(data["sent"]["units"], "990000");
    assert_eq!(data["sent"]["amount"], "0.99");
    assert_eq!(data["sent"]["symbol"], "USDC");
    assert_eq!(warning_codes(&shown), ["AMOUNT_DIFFERS"]);
    assert!(warning(&shown, "AMOUNT_DIFFERS").contains("moved 0.99 USDC"));
}

#[test]
fn token_payment_that_reverts_fails_as_reverted() {
    let wallet = Wallet::new("token-revert", "ethereum", 1);
    let anvil = Anvil::start(1, &["--no-mining"]);
    anvil.install_test_token(ETHEREUM_USDC, 6, "USDC", 0);
    anvil.install_test_token(ETHEREUM_USDT, 6, "USDT", 0);
    anvil.set_balance(&wallet.address, ETHER);
    anvil.set_token_balance(ETHEREUM_USDC, &wallet.address, DOLLAR);
    let to = recipient(22);

    // Once the payment waits in the pool, the token balance of the wallet
    // drops below the amount, and then a block takes the payment: the
    // call of transfer reverts.
    let call = std::thread::scope(|scope| {
        scope.spawn(|| {
            for _ in 0..80 {
                std::thread::sleep(Duration::from_millis(250));
                let pending = anvil.call(
                    "eth_getTransactionCount",
                    json!([wallet.address, "pending"]),
                );
                if quantity(&pending) == 1 {
                    anvil.set_token_balance(ETHEREUM_USDC, &wallet.address, DOLLAR / 2);
                    anvil.mine();
                    return;
                }
            }
        });
        wallet.send(&anvil.url, &to, "1", LONG, &["--token", "USDC"])
    });
    let error = call.error();
    assert_eq!(error["code"], "TX_FAILED");
    assert_eq!(error["details"]["failure"], "reverted");
    let hash = error["details"]["hash"].as_str().unwrap().to_owned();
    assert_eq!(receipt(&anvil, &hash)["status"], "0x0");
    assert_eq!(
        wallet.events(),
        [
            (1, "signed".to_owned()),
            (1, "accepted".to_owned()),
            (1, "failed".to_owned())
        ]
    );
    assert_eq!(anvil.token_balance(ETHEREUM_USDC, &to), 0);
    // tx of the hash, with the log: failed, for the same reason.
    let data = wallet.tx(&anvil.url, &hash).data().clone();
    assert_eq!(data["status"], "failed");
    assert_eq!(data["failure"], "reverted");
}

#[test]
fn token_shortfall_is_counted_in_token_units() {
    let wallet = Wallet::new("token-short", "ethereum", 1);
    let anvil = ethereum(&wallet, 0, ETHER, DOLLAR);
    let stub = proxy(&anvil.url, |_| None);
    let to = recipient(9);

    let call = wallet.send(&stub.url(), &to, "1.5", LONG, &["--token", "USDC"]);
    let error = call.error();
    assert_eq!(error["code"], "INSUFFICIENT_FUNDS");
    assert_eq!(
        error["details"]["missing"],
        json!({"symbol": "USDC", "contract": ETHEREUM_USDC, "decimals": 6,
               "amount": "0.5", "units": "500000"})
    );
    assert_eq!(error["details"]["fee_reserve"]["symbol"], "ETH");
    assert_ne!(error["details"]["fee_reserve"]["units"], "0");
    assert_eq!(
        error["hint"],
        format!("send at least 0.5 USDC on ethereum to {}", wallet.address)
    );
    assert_eq!(sends_received(&stub), 0);
    assert!(wallet.lines().is_empty());
}

#[test]
fn token_payment_without_the_gas_reserve_is_refused_with_insufficient_gas() {
    let wallet = Wallet::new("token-gas", "ethereum", 1);
    let anvil = ethereum(&wallet, 0, ETHER, 10 * DOLLAR);
    let stub = proxy(&anvil.url, |_| None);
    let to = recipient(10);
    let dry = wallet.send(
        &stub.url(),
        &to,
        "1",
        LONG,
        &["--token", "USDC", "--dry-run"],
    );
    let reserve = decimal(&dry.data()["fee_reserve"]["units"]);
    let gas_limit = u128::from(dry.data()["gas_limit"].as_u64().unwrap());
    assert_eq!(reserve, gas_limit * decimal(&dry.data()["max_fee"]));

    anvil.set_balance(&wallet.address, 0);
    let call = wallet.send(&stub.url(), &to, "1", LONG, &["--token", "USDC"]);
    let error = call.error();
    assert_eq!(error["code"], "INSUFFICIENT_GAS");
    assert_eq!(error["details"]["missing"]["symbol"], "ETH");
    assert_eq!(error["details"]["missing"]["units"], reserve.to_string());
    anvil.set_balance(&wallet.address, reserve - 1);
    let call = wallet.send(&stub.url(), &to, "1", LONG, &["--token", "USDC"]);
    assert_eq!(call.error()["code"], "INSUFFICIENT_GAS");
    assert_eq!(call.error()["details"]["missing"]["units"], "1");
    assert_eq!(sends_received(&stub), 0);

    anvil.set_balance(&wallet.address, reserve);
    let call = wallet.send(&stub.url(), &to, "1", LONG, &["--token", "USDC"]);
    assert_eq!(call.data()["status"], "confirmed");
    assert_eq!(anvil.token_balance(ETHEREUM_USDC, &to), DOLLAR);
}

#[test]
fn token_all_sends_the_exact_balance_and_a_zero_balance_is_refused() {
    let wallet = Wallet::new("token-all", "ethereum", 1);
    let anvil = ethereum(&wallet, 0, ETHER, 2_345_678);
    let to = recipient(11);

    let call = wallet.send(&anvil.url, &to, "all", LONG, &["--token", "USDC"]);
    assert_eq!(call.data()["status"], "confirmed");
    assert_eq!(call.data()["sent"]["units"], "2345678");
    assert_eq!(anvil.token_balance(ETHEREUM_USDC, &to), 2_345_678);
    assert_eq!(anvil.token_balance(ETHEREUM_USDC, &wallet.address), 0);
    let signed = wallet.signed();
    assert_eq!(signed[0]["amount"], "all");
    assert_eq!(signed[0]["units"], "2345678");

    let empty = wallet.send(&anvil.url, &to, "all", LONG, &["--token", "USDC"]);
    let error = empty.error();
    assert_eq!(error["code"], "INSUFFICIENT_FUNDS");
    assert_eq!(error["details"]["missing"]["units"], "1");
    assert_eq!(wallet.signed().len(), 1);
}

#[test]
fn all_after_a_done_all_with_a_new_deposit_goes_through() {
    let wallet = Wallet::new("all-again", "ethereum", 1);
    let anvil = ethereum(&wallet, 0, ETHER, 3 * DOLLAR);
    let to = recipient(12);
    let first = wallet.send(&anvil.url, &to, "all", LONG, &["--token", "USDC"]);
    assert_eq!(first.data()["sent"]["units"], "3000000");

    anvil.set_token_balance(ETHEREUM_USDC, &wallet.address, 2 * DOLLAR);
    let second = wallet.send(&anvil.url, &to, "all", LONG, &["--token", "USDC"]);
    assert_eq!(second.data()["status"], "confirmed");
    assert_eq!(second.data()["sent"]["units"], "2000000");
    assert_eq!(anvil.token_balance(ETHEREUM_USDC, &to), 5 * DOLLAR);
    assert_eq!(wallet.signed().len(), 2);
}

// All of the native coin.

#[test]
fn native_all_sends_the_balance_minus_the_reserve() {
    let wallet = Wallet::new("native-all", "ethereum", 1);
    let anvil = ethereum(&wallet, 0, ETHER, 0);
    let to = recipient(13);

    let dry = wallet.send(&anvil.url, &to, "all", LONG, &["--dry-run"]);
    let reserve = decimal(&dry.data()["fee_reserve"]["units"]);
    assert_eq!(reserve, 21_000 * decimal(&dry.data()["max_fee"]));
    assert_eq!(decimal(&dry.data()["sent"]["units"]), ETHER - reserve);

    let call = wallet.send(&anvil.url, &to, "all", LONG, &[]);
    let data = call.data();
    assert_eq!(data["status"], "confirmed");
    assert_eq!(decimal(&data["sent"]["units"]), ETHER - reserve);
    assert_eq!(balance(&anvil, &to), ETHER - reserve);
    let hash = data["hash"].as_str().unwrap();
    // What stays is the reserve minus the fee paid.
    assert_eq!(
        balance(&anvil, &wallet.address),
        reserve - gas_paid(&anvil, hash)
    );
    assert_eq!(wallet.signed()[0]["amount"], "all");
}

#[test]
fn native_all_with_the_balance_at_the_reserve_is_refused_with_the_exact_shortfall() {
    let wallet = Wallet::new("native-all-edge", "ethereum", 1);
    let anvil = ethereum(&wallet, 0, ETHER, 0);
    let stub = proxy(&anvil.url, |_| None);
    let to = recipient(14);
    let dry = wallet.send(&stub.url(), &to, "all", LONG, &["--dry-run"]);
    let reserve = decimal(&dry.data()["fee_reserve"]["units"]);

    // Less than the reserve of one transfer.
    anvil.set_balance(&wallet.address, reserve / 2);
    let call = wallet.send(&stub.url(), &to, "all", LONG, &[]);
    assert_eq!(call.error()["code"], "INSUFFICIENT_GAS");
    assert_eq!(
        decimal(&call.error()["details"]["missing"]["units"]),
        reserve + 1 - reserve / 2
    );
    anvil.set_balance(&wallet.address, reserve);
    let call = wallet.send(&stub.url(), &to, "all", LONG, &[]);
    assert_eq!(call.error()["code"], "INSUFFICIENT_GAS");
    assert_eq!(call.error()["details"]["missing"]["units"], "1");
    assert_eq!(
        decimal(&call.error()["details"]["fee_reserve"]["units"]),
        reserve
    );
    assert_eq!(sends_received(&stub), 0);

    anvil.set_balance(&wallet.address, reserve + 1);
    let call = wallet.send(&stub.url(), &to, "all", LONG, &[]);
    assert_eq!(call.data()["status"], "confirmed");
    assert_eq!(call.data()["sent"]["units"], "1");
    assert_eq!(balance(&anvil, &to), 1);
}

/// Chain 8453 with the answering contract as the gas price oracle: an L1
/// fee bound of `l1` and an operator fee of `operator`. `anvil` charges an
/// L1 fee of its own as the base network, below 2 x 10^13 wei for a
/// transfer, so the bound is 10^13.
fn base_with_oracle(wallet: &Wallet, l1: u64, operator: u64) -> Anvil {
    let anvil = Anvil::start(8453, &[]);
    anvil.install_answering_contract(ORACLE);
    anvil.set_answer(ORACLE, L1_FEE_UPPER_BOUND, &word(l1));
    anvil.set_answer(ORACLE, OPERATOR_FEE, &word(operator));
    anvil.install_test_token(BASE_USDC, 6, "USDC", 0);
    anvil.set_balance(&wallet.address, ETHER);
    anvil
}

#[test]
fn native_all_on_op_stack_keeps_the_l1_fee_and_the_operator_fee_in_the_reserve() {
    let l1 = 10_000_000_000_000;
    let operator = 7_000_000;
    let wallet = Wallet::new("native-all-base", "base", 8453);
    let anvil = base_with_oracle(&wallet, l1, operator);
    let to = recipient(15);

    let dry = wallet.send(&anvil.url, &to, "all", LONG, &["--dry-run"]);
    let data = dry.data();
    let gas = 21_000 * decimal(&data["max_fee"]);
    let reserve = decimal(&data["fee_reserve"]["units"]);
    assert_eq!(reserve, gas + 2 * u128::from(l1) + u128::from(operator));
    assert_eq!(decimal(&data["sent"]["units"]), ETHER - reserve);

    anvil.set_balance(&wallet.address, reserve);
    let call = wallet.send(&anvil.url, &to, "all", LONG, &[]);
    assert_eq!(call.error()["code"], "INSUFFICIENT_GAS");
    assert_eq!(call.error()["details"]["missing"]["units"], "1");

    anvil.set_balance(&wallet.address, reserve + 1);
    let call = wallet.send(&anvil.url, &to, "all", LONG, &[]);
    assert_eq!(call.data()["status"], "confirmed");
    assert_eq!(call.data()["sent"]["units"], "1");
    assert_eq!(balance(&anvil, &to), 1);
}

#[test]
fn native_all_stops_while_known_tokens_are_left() {
    let wallet = Wallet::new("tokens-left", "ethereum", 1);
    let anvil = ethereum(&wallet, 0, ETHER, 5 * DOLLAR);
    let stub = proxy(&anvil.url, |_| None);
    let to = recipient(16);

    let call = wallet.send(&stub.url(), &to, "all", LONG, &[]);
    let error = call.error();
    assert_eq!(error["code"], "TOKENS_LEFT_BEHIND");
    assert_eq!(error["retryable"], false);
    assert_eq!(
        error["hint"],
        "send the tokens first, or pass --confirm leave-tokens"
    );
    assert_eq!(
        error["details"]["tokens"],
        json!([{"symbol": "USDC", "contract": ETHEREUM_USDC, "decimals": 6,
                "amount": "5", "units": "5000000"}])
    );
    assert_eq!(sends_received(&stub), 0);
    assert!(wallet.lines().is_empty());

    let call = wallet.send(
        &stub.url(),
        &to,
        "all",
        LONG,
        &["--confirm", "leave-tokens"],
    );
    assert_eq!(call.data()["status"], "confirmed");
    assert_eq!(
        anvil.token_balance(ETHEREUM_USDC, &wallet.address),
        5 * DOLLAR
    );
}

#[test]
fn native_all_fails_when_a_token_balance_cannot_be_read() {
    let wallet = Wallet::new("tokens-unread", "ethereum", 1);
    let anvil = ethereum(&wallet, 0, ETHER, 0);
    // The node answers every call of balanceOf of USDT with an error.
    let usdt = ETHEREUM_USDT.to_lowercase();
    let stub = proxy(&anvil.url, move |request| {
        let to = request.params[0]["to"]
            .as_str()
            .unwrap_or_default()
            .to_lowercase();
        (request.method == "eth_call" && to == usdt)
            .then(|| Reply::Error(-32000, "header not found".to_owned()))
    });
    let to = recipient(17);

    let call = wallet.send(&stub.url(), &to, "all", LONG, &[]);
    let error = call.error();
    assert_eq!(error["code"], "RPC_UNAVAILABLE");
    assert!(
        error["details"]["tried"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("header not found"),
        "{error}"
    );
    assert_eq!(sends_received(&stub), 0);
    assert!(wallet.lines().is_empty());
}

#[test]
fn native_all_fails_when_a_token_balance_answer_is_empty_short_or_reverted() {
    let wallet = Wallet::new("tokens-garbled", "ethereum", 1);
    let anvil = ethereum(&wallet, 0, ETHER, 0);
    let to = recipient(21);
    // balanceOf of USDT answers with no data, with less than a word, or
    // with a revert.
    type Answer = fn() -> Reply;
    let cases: [(&str, Answer); 3] = [
        ("no data", || Reply::Result(json!("0x"))),
        ("two bytes", || Reply::Result(json!("0x1234"))),
        ("a revert", || {
            Reply::Error(3, "execution reverted".to_owned())
        }),
    ];
    for (shown, reply) in cases {
        let usdt = ETHEREUM_USDT.to_lowercase();
        let stub = proxy(&anvil.url, move |request| {
            let to = request.params[0]["to"]
                .as_str()
                .unwrap_or_default()
                .to_lowercase();
            (request.method == "eth_call" && to == usdt).then(reply)
        });

        let call = wallet.send(&stub.url(), &to, "all", LONG, &[]);
        let error = call.error();
        assert_eq!(error["code"], "RPC_UNAVAILABLE", "{shown}");
        assert_eq!(
            error["details"]["tried"][0]["reason"], "the balance of USDT could not be read",
            "{shown}"
        );
        assert_eq!(sends_received(&stub), 0, "{shown}");
        assert!(wallet.lines().is_empty(), "{shown}");
    }
    assert_eq!(balance(&anvil, &to), 0);
}

#[test]
fn recipient_that_is_the_token_contract_is_forbidden() {
    let wallet = Wallet::new("token-to-itself", "ethereum", 1);
    let anvil = ethereum(&wallet, 0, ETHER, 5 * DOLLAR);
    let stub = proxy(&anvil.url, |_| None);
    for extra in [
        &["--token", "USDC"][..],
        &["--token", "USDC", "--confirm", "leave-tokens"],
        &["--token", ETHEREUM_USDC, "--dry-run"],
    ] {
        let call = wallet.send(&stub.url(), ETHEREUM_USDC, "1", LONG, extra);
        assert_eq!(call.error()["code"], "FORBIDDEN_RECIPIENT", "{extra:?}");
        let all = wallet.send(&stub.url(), ETHEREUM_USDC, "all", LONG, extra);
        assert_eq!(all.error()["code"], "FORBIDDEN_RECIPIENT", "{extra:?}");
    }
    assert_eq!(sends_received(&stub), 0);
    assert!(wallet.lines().is_empty());
    // The contract of another token is an ordinary recipient.
    let call = wallet.send(&stub.url(), ETHEREUM_USDT, "1", LONG, &["--token", "USDC"]);
    assert_eq!(call.data()["status"], "confirmed");
}

// A token given by an address that the table does not know: the lock and
// the log come before its contract is read.

/// A contract outside the table of every chain.
const OTHER_TOKEN: &str = "0x1000000000000000000000000000000000000077";

/// Chain 1 without mining, the test token at `OTHER_TOKEN` with 6
/// decimals, and coins and tokens for the wallet.
fn other_token_node(wallet: &Wallet) -> Anvil {
    let anvil = Anvil::start(1, &["--no-mining"]);
    anvil.install_test_token(OTHER_TOKEN, 6, "TUSD", 0);
    anvil.set_balance(&wallet.address, ETHER);
    anvil.set_token_balance(OTHER_TOKEN, &wallet.address, 5 * DOLLAR);
    anvil
}

#[test]
fn token_given_by_address_waits_for_a_held_lock_without_the_network() {
    let wallet = Wallet::new("other-token-busy", "ethereum", 1);
    fs::create_dir_all(wallet.home.join("sends")).unwrap();
    let lock = File::create(wallet.log().with_extension("lock")).unwrap();
    lock.lock().unwrap();
    for amount in ["1.5", "all"] {
        let started = Instant::now();
        let extra = ["--token", OTHER_TOKEN];
        let call = wallet.send(&closed_url(), &recipient(40), amount, 2, &extra);
        assert_eq!(call.error()["code"], "BUSY", "{amount}");
        assert!(started.elapsed() >= Duration::from_secs(2), "{amount}");
        assert_eq!(call.error()["retryable"], true);
    }
    lock.unlock().unwrap();
}

#[test]
fn repeat_of_a_token_payment_given_by_address_reports_its_hash_with_the_network_down() {
    let wallet = Wallet::new("other-token-down", "ethereum", 1);
    let anvil = other_token_node(&wallet);
    let extra = ["--token", OTHER_TOKEN];
    let to = recipient(41);
    let first = wallet.send(&anvil.url, &to, "all", SHORT, &extra);
    assert_eq!(first.data()["status"], "unknown");
    let hash = first.data()["hash"].clone();

    let call = wallet.send(&closed_url(), &to, "all", SHORT, &extra);
    assert_eq!(call.error()["code"], "RPC_UNAVAILABLE");
    assert_eq!(call.error()["details"]["hash"], hash);
    // Control: a payment with other parameters has no hash to report.
    let call = wallet.send(&closed_url(), &recipient(42), "all", SHORT, &extra);
    assert_eq!(call.error()["code"], "RPC_UNAVAILABLE");
    assert_eq!(call.error()["details"].get("hash"), None);
}

#[test]
fn log_and_recipient_of_a_token_given_by_address_are_checked_without_the_network() {
    let wallet = Wallet::new("other-token-local", "ethereum", 1);
    let extra = ["--token", OTHER_TOKEN];
    let zero = format!("0x{}", "0".repeat(40));
    for amount in ["1.5", "all"] {
        for to in [zero.as_str(), OTHER_TOKEN] {
            let call = wallet.send(&closed_url(), to, amount, SHORT, &extra);
            assert_eq!(call.error()["code"], "FORBIDDEN_RECIPIENT", "{amount} {to}");
        }
    }
    assert!(wallet.lines().is_empty());

    fs::write(wallet.log(), "not a line\n").unwrap();
    for amount in ["1.5", "all"] {
        let call = wallet.send(&closed_url(), &recipient(43), amount, SHORT, &extra);
        assert_eq!(call.error()["code"], "LOG_UNREADABLE", "{amount}");
    }
}

#[test]
fn open_payment_of_a_token_given_by_address_blocks_another_payment_with_its_amount() {
    let wallet = Wallet::new("other-token-pending", "ethereum", 1);
    let anvil = other_token_node(&wallet);
    let second_token = "0x1000000000000000000000000000000000000078";
    anvil.install_test_token(second_token, 2, "TWO", 0);
    let first = wallet.send(
        &anvil.url,
        &recipient(44),
        "1.5",
        SHORT,
        &["--token", OTHER_TOKEN],
    );
    assert_eq!(first.data()["status"], "unknown");
    let hash = first.data()["hash"].clone();

    // The native coin, a token of the table and another token given by its
    // address: the token of the open payment is known to none of them.
    for extra in [&[][..], &["--token", "USDC"], &["--token", second_token]] {
        let call = wallet.send(&anvil.url, &recipient(45), "0.01", SHORT, extra);
        let error = call.error();
        assert_eq!(error["code"], "PREVIOUS_SEND_PENDING", "{extra:?}");
        assert_eq!(error["details"]["hash"], hash);
        assert_eq!(
            error["details"]["amount"],
            json!({"symbol": "TUSD", "contract": OTHER_TOKEN, "decimals": 6,
                   "amount": "1.5", "units": "1500000"}),
            "{extra:?}"
        );
    }
    assert_eq!(wallet.signed().len(), 1);
}

#[test]
fn payment_to_the_wallet_itself_goes_with_a_warning() {
    let wallet = Wallet::new("to-itself", "ethereum", 1);
    let anvil = ethereum(&wallet, 0, ETHER, 5 * DOLLAR);
    let me = wallet.address.clone();

    let native = wallet.send(&anvil.url, &me, "0.001", LONG, &[]);
    assert_eq!(native.data()["status"], "confirmed");
    assert_eq!(warning_codes(&native), ["RECIPIENT_IS_SELF"]);
    let token = wallet.send(&anvil.url, &me, "1", LONG, &["--token", "USDC"]);
    assert_eq!(token.data()["status"], "confirmed");
    assert_eq!(warning_codes(&token), ["RECIPIENT_IS_SELF"]);
    assert_eq!(anvil.token_balance(ETHEREUM_USDC, &me), 5 * DOLLAR);
}

#[test]
fn replacement_of_native_all_pays_the_balance_minus_the_new_reserve() {
    let wallet = Wallet::new("native-all-replace", "ethereum", 1);
    let anvil = Anvil::start(1, &["--no-mining"]);
    anvil.install_test_token(ETHEREUM_USDC, 6, "USDC", 0);
    anvil.install_test_token(ETHEREUM_USDT, 6, "USDT", 0);
    anvil.set_balance(&wallet.address, ETHER);
    let to = recipient(18);

    let first = wallet.send(&anvil.url, &to, "all", SHORT, &[]);
    assert_eq!(first.data()["status"], "unknown");
    let first_units = decimal(&wallet.signed()[0]["units"]);
    // A block whose base fee is far above the first transaction leaves it
    // out.
    anvil.call(
        "anvil_setNextBlockBaseFeePerGas",
        json!([format!("{:#x}", 100 * GWEI)]),
    );
    anvil.mine();
    // Tokens that arrive now do not stop the open payment: that check is
    // for a new one.
    anvil.set_token_balance(ETHEREUM_USDC, &wallet.address, DOLLAR);

    let url = anvil.url.clone();
    let miner = std::thread::spawn(move || {
        for _ in 0..16 {
            std::thread::sleep(Duration::from_millis(500));
            node::call(&url, "evm_mine", json!([]));
        }
    });
    let second = wallet.send(&anvil.url, &to, "all", LONG, &[]);
    miner.join().unwrap();
    let data = second.data();
    assert_eq!(data["status"], "confirmed");
    assert_eq!(data["resumed"], true);
    let signed = wallet.signed();
    assert_eq!(signed.len(), 2);
    assert_eq!(signed[0]["id"], signed[1]["id"]);
    let max_fee = decimal(&signed[1]["max_fee"]);
    let second_units = decimal(&signed[1]["units"]);
    // The new reserve is computed with the new fees, and the amount from
    // it.
    assert_eq!(second_units, ETHER - 21_000 * max_fee);
    assert!(second_units < first_units);
    assert_eq!(decimal(&data["sent"]["units"]), second_units);
    assert_eq!(balance(&anvil, &to), second_units);
    assert_eq!(count(&anvil, &wallet.address), 1);
    let hash = data["hash"].as_str().unwrap();
    assert_eq!(
        balance(&anvil, &wallet.address),
        21_000 * max_fee - gas_paid(&anvil, hash)
    );
}

#[test]
fn dry_run_of_a_token_and_of_all_signs_sends_and_writes_nothing() {
    let wallet = Wallet::new("dry-run-token", "ethereum", 1);
    let anvil = ethereum(&wallet, 0, ETHER, 4 * DOLLAR);
    let stub = proxy(&anvil.url, |_| None);
    let to = recipient(19);
    let before = snapshot(&wallet.home);

    let token = wallet.send(
        &stub.url(),
        &to,
        "1",
        LONG,
        &["--token", "USDC", "--dry-run"],
    );
    let data = token.data();
    assert_eq!(data["dry_run"], true);
    assert_eq!(data["action"], "new");
    assert_eq!(data["sent"]["units"], "1000000");
    assert_eq!(data["sent"]["symbol"], "USDC");
    assert_eq!(data["fee_reserve"]["symbol"], "ETH");
    let token_all = wallet.send(
        &stub.url(),
        &to,
        "all",
        LONG,
        &["--token", "USDC", "--dry-run"],
    );
    assert_eq!(token_all.data()["sent"]["units"], "4000000");
    let native_all = wallet.send(
        &stub.url(),
        &to,
        "all",
        LONG,
        &["--confirm", "leave-tokens", "--dry-run"],
    );
    let data = native_all.data();
    assert_eq!(
        decimal(&data["sent"]["units"]) + decimal(&data["fee_reserve"]["units"]),
        ETHER
    );
    // The stops are the same as those of a real call.
    let left = wallet.send(&stub.url(), &to, "all", LONG, &["--dry-run"]);
    assert_eq!(left.error()["code"], "TOKENS_LEFT_BEHIND");

    assert_eq!(snapshot(&wallet.home), before);
    assert_eq!(sends_received(&stub), 0);
    assert_eq!(
        anvil.token_balance(ETHEREUM_USDC, &wallet.address),
        4 * DOLLAR
    );
    assert_eq!(balance(&anvil, &wallet.address), ETHER);
}

#[test]
fn user_sends_a_token_then_all_of_it_then_all_of_the_native_coin() {
    let wallet = Wallet::new("token-path", "ethereum", 1);
    let anvil = ethereum(&wallet, 0, ETHER / 100, 10 * DOLLAR);
    let to = recipient(20);

    let token = wallet.send(&anvil.url, &to, "2.5", LONG, &["--token", "USDC"]);
    assert_eq!(token.data()["status"], "confirmed");
    let token_all = wallet.send(&anvil.url, &to, "all", LONG, &["--token", "USDC"]);
    assert_eq!(token_all.data()["sent"]["units"], "7500000");
    assert_eq!(anvil.token_balance(ETHEREUM_USDC, &to), 10 * DOLLAR);
    let native_all = wallet.send(&anvil.url, &to, "all", LONG, &[]);
    let data = native_all.data();
    assert_eq!(data["status"], "confirmed");
    let hash = data["hash"].as_str().unwrap();
    assert_eq!(wallet.tx(&anvil.url, hash).data()["status"], "confirmed");

    // Only dust stays: the reserve of the last payment minus its fee.
    let dust = balance(&anvil, &wallet.address);
    let reserve = 21_000 * decimal(&wallet.signed()[2]["max_fee"]);
    assert_eq!(dust, reserve - gas_paid(&anvil, hash));
    assert!(dust < reserve, "{dust}");
    eprintln!("dust left after all of the native coin: {dust} wei, reserve {reserve} wei");
}
