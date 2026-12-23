//! Calls of the built binary that read chains: `address --chain`,
//! `balance` and `tx`, on the local test node `anvil` and on stub
//! endpoints.

mod common;

use std::process::{Child, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use common::node::{
    self as node, Anvil, DEV_ACCOUNT, L1_FEE_UPPER_BOUND, OPERATOR_FEE, abi_string, bytes32, word,
};
use common::stub::{Reply, Stub, closed_url};
use common::{
    Call, REPEATED_KEYS, RepeatedKey, Scratch, check_output, command, new_wallet, run_command,
    run_in,
};
use serde_json::{Value, json};

const ETHEREUM_USDC: &str = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48";
const ETHEREUM_USDT: &str = "0xdAC17F958D2ee523a2206206994597C13D831ec7";
const ARBITRUM_USDC: &str = "0xaf88d065e77c8cC2239327C5EDb3A432268e5831";
const BASE_USDC: &str = "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913";
const GAS_PRICE_ORACLE: &str = "0x420000000000000000000000000000000000000F";

/// An address that holds no code on a fresh node.
const NO_CODE: &str = "0x00000000000000000000000000000000000000AA";

fn run(args: &[&str]) -> Call {
    run_command(&mut command(args))
}

fn warning_codes(call: &Call) -> Vec<String> {
    call.envelope["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|warning| warning["code"].as_str().unwrap().to_owned())
        .collect()
}

/// Starts the binary in the background; [`finish`] collects its call.
fn spawn<S: AsRef<std::ffi::OsStr>>(home: &std::path::Path, args: &[S]) -> Child {
    command(args)
        .arg("--home")
        .arg(home)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the binary starts")
}

fn finish(child: Child) -> Call {
    check_output(child.wait_with_output().expect("the binary ends"))
}

fn eth(symbol: &str, amount: &str, units: &str) -> Value {
    json!({"symbol": symbol, "contract": null, "decimals": 18, "amount": amount, "units": units})
}

fn usd(symbol: &str, contract: &str, amount: &str, units: &str) -> Value {
    json!({"symbol": symbol, "contract": contract, "decimals": 6, "amount": amount, "units": units})
}

/// A stub of `chain_id` on which every balance is zero and no transaction
/// has a receipt.
fn empty_chain(chain_id: u64) -> Stub {
    Stub::chain(chain_id, |request| match request.method.as_str() {
        "eth_getBalance" => Reply::Result(json!("0x0")),
        "eth_call" => Reply::Result(json!(format!("0x{:064x}", 0))),
        "eth_getBlockByNumber" => Reply::Result(json!({"number": "0x1", "baseFeePerGas": "0x1"})),
        "eth_maxPriorityFeePerGas" => Reply::Result(json!("0x0")),
        "eth_getTransactionReceipt" => Reply::Result(Value::Null),
        _ => Reply::Error(-32601, "method not found".to_owned()),
    })
}

/// A stub that answers the fee questions of `address --chain` with
/// numbers recorded from public endpoints on 2026-12-04, and with
/// `operator_fee` wei from `getOperatorFee`.
fn recorded_chain(chain_id: u64, base_fee: &str, tip: &str, operator_fee: u64) -> Stub {
    let (base_fee, tip) = (base_fee.to_owned(), tip.to_owned());
    Stub::chain(chain_id, move |request| match request.method.as_str() {
        "eth_getBlockByNumber" => {
            Reply::Result(json!({"number": "0x10", "baseFeePerGas": base_fee}))
        }
        "eth_maxPriorityFeePerGas" => Reply::Result(json!(tip)),
        "eth_call" => {
            let data = request.params[0]["data"].as_str().unwrap();
            if data.starts_with("0xf1c7a58b") {
                // getL1FeeUpperBound on Base: 2 674 480 576 390 wei.
                Reply::Result(json!(format!("0x{:064x}", 0x26e_b376_f786_u64)))
            } else if data.starts_with("0x275aedd2") {
                // getOperatorFee; the answer recorded on Base is zero.
                Reply::Result(json!(format!("0x{operator_fee:064x}")))
            } else {
                Reply::Error(3, "execution reverted".to_owned())
            }
        }
        _ => Reply::Error(-32601, "method not found".to_owned()),
    })
}

#[test]
fn gas_budget_follows_the_formula_on_answers_recorded_from_three_chains() {
    let scratch = Scratch::new("budget");
    let (home, address) = new_wallet(&scratch);
    // 3 payments x 70 000 gas x (6 x base fee + tip), rounded up to two
    // significant digits; on Base plus 3 x 2 x the L1 fee and the operator fee.
    let cases = [
        // 210 000 x (6 x 492 557 620 + 1 350) = 620 622 884 700 000.
        (
            "ethereum",
            1,
            "0x1d5bd534",
            "0x546",
            0,
            "0.00063",
            "630000000000000",
        ),
        // 210 000 x (6 x 20 103 872 + 0) = 25 330 878 720 000.
        (
            "arbitrum",
            42161,
            "0x132c2c0",
            "0x0",
            0,
            "0.000026",
            "26000000000000",
        ),
        // 210 000 x (6 x 5 000 000 + 1 000 000) + 6 x 2 674 480 576 390 + 0
        // = 22 556 883 458 340.
        (
            "base",
            8453,
            "0x4c4b40",
            "0xf4240",
            0,
            "0.000023",
            "23000000000000",
        ),
        // The same with an operator fee chosen for this test:
        // 22 556 883 458 340 + 5 000 000 000 000 = 27 556 883 458 340.
        (
            "base",
            8453,
            "0x4c4b40",
            "0xf4240",
            5_000_000_000_000,
            "0.000028",
            "28000000000000",
        ),
    ];
    for (name, chain_id, base_fee, tip, operator_fee, amount, units) in cases {
        let stub = recorded_chain(chain_id, base_fee, tip, operator_fee);
        let call = run_in(&home, &["address", "--chain", name, "--rpc", &stub.url()]);
        let data = call.data();
        assert_eq!(data["address"], address.as_str());
        assert_eq!(data["chain"], format!("eip155:{chain_id}"));
        assert_eq!(
            data["gas_budget"],
            eth("ETH", amount, units),
            "{name}, operator fee {operator_fee}"
        );
        assert_eq!(warning_codes(&call), Vec::<String>::new());
        let oracle_calls: Vec<String> = stub
            .requests()
            .iter()
            .filter(|request| request.method == "eth_call")
            .map(|request| {
                assert_eq!(request.params[0]["to"], GAS_PRICE_ORACLE);
                request.params[0]["data"].as_str().unwrap().to_owned()
            })
            .collect();
        if name == "base" {
            // The arguments: 180 bytes, and 210 000 gas.
            assert_eq!(
                oracle_calls,
                [
                    format!("0xf1c7a58b{:064x}", 180),
                    format!("0x275aedd2{:064x}", 210_000),
                ]
            );
        } else {
            assert!(oracle_calls.is_empty(), "{name}: {oracle_calls:?}");
        }
    }
}

#[test]
fn address_on_a_chain_lists_the_assets_it_accepts() {
    let scratch = Scratch::new("accepts");
    let (home, _) = new_wallet(&scratch);
    let stub = recorded_chain(1, "0x1d5bd534", "0x546", 0);
    let call = run_in(&home, &["address", "--chain", "1", "--rpc", &stub.url()]);
    assert_eq!(
        call.data()["accepts"],
        json!([
            {"symbol": "ETH", "contract": null, "decimals": 18},
            {"symbol": "USDC", "contract": ETHEREUM_USDC, "decimals": 6},
            {"symbol": "USDT", "contract": ETHEREUM_USDT, "decimals": 6},
        ])
    );
    assert_eq!(call.data()["key_source"], "file");
}

#[test]
fn address_on_an_unreachable_chain_still_gives_the_address() {
    let scratch = Scratch::new("budget-down");
    let (home, address) = new_wallet(&scratch);
    let call = run_in(
        &home,
        &["address", "--chain", "base", "--rpc", &closed_url()],
    );
    let data = call.data();
    assert_eq!(data["address"], address.as_str());
    assert_eq!(data["chain"], "eip155:8453");
    assert_eq!(data["gas_budget"], Value::Null);
    assert_eq!(warning_codes(&call), ["GAS_ESTIMATE_UNAVAILABLE"]);
}

#[test]
fn address_on_a_chain_without_a_base_fee_is_unsupported() {
    let scratch = Scratch::new("no-base-fee");
    let (home, _) = new_wallet(&scratch);
    let stub = Stub::chain(56, |request| match request.method.as_str() {
        "eth_getBlockByNumber" => Reply::Result(json!({"number": "0x10"})),
        _ => Reply::Result(json!("0x0")),
    });
    let call = run_in(&home, &["address", "--chain", "56", "--rpc", &stub.url()]);
    assert_eq!(call.error()["code"], "UNSUPPORTED_CHAIN");
}

/// A node of Ethereum with both known tokens of the table.
fn ethereum_node() -> Anvil {
    let anvil = Anvil::start(1, &[]);
    anvil.install_token(ETHEREUM_USDC, 6, Some(abi_string("USDC")));
    anvil.install_token(ETHEREUM_USDT, 6, Some(abi_string("USDT")));
    anvil
}

#[test]
fn balance_lists_the_native_coin_and_every_known_token_even_at_zero() {
    let scratch = Scratch::new("balance");
    let (home, address) = new_wallet(&scratch);
    let anvil = ethereum_node();
    anvil.set_balance(&address, 2_500_000_000_000_000_000);
    anvil.set_token_balance(ETHEREUM_USDC, &address, 1_500_000);
    let call = run_in(
        &home,
        &["balance", "--chain", "ethereum", "--rpc", &anvil.url],
    );
    assert_eq!(
        call.data(),
        &json!({
            "address": address,
            "chains": [{
                "chain": "eip155:1",
                "balances": [
                    eth("ETH", "2.5", "2500000000000000000"),
                    usd("USDC", ETHEREUM_USDC, "1.5", "1500000"),
                    usd("USDT", ETHEREUM_USDT, "0", "0"),
                ],
            }],
        })
    );
    let only_usdt = run_in(
        &home,
        &[
            "balance", "--chain", "1", "--token", "usdt", "--rpc", &anvil.url,
        ],
    );
    assert_eq!(
        only_usdt.data()["chains"][0]["balances"],
        json!([usd("USDT", ETHEREUM_USDT, "0", "0")])
    );
}

#[test]
fn balance_wait_returns_on_arrival_at_equality_and_after_the_timeout() {
    let scratch = Scratch::new("wait");
    let (home, address) = new_wallet(&scratch);
    let anvil = ethereum_node();
    anvil.set_token_balance(ETHEREUM_USDC, &address, 2_000_000);
    let wait = |min: &str, timeout: &str| {
        vec![
            "balance".to_owned(),
            "--chain".to_owned(),
            "ethereum".to_owned(),
            "--token".to_owned(),
            "USDC".to_owned(),
            "--wait".to_owned(),
            "--min".to_owned(),
            min.to_owned(),
            "--timeout".to_owned(),
            timeout.to_owned(),
            "--rpc".to_owned(),
            anvil.url.clone(),
        ]
    };

    // Equal to the minimum: reached at once, long before the time runs out.
    let started = Instant::now();
    let equal = run_in(&home, &wait("2", "5"));
    assert_eq!(equal.data()["wait"]["reached"], true);
    assert!(started.elapsed() < Duration::from_secs(4));
    assert_eq!(
        equal.data()["wait"]["min"],
        usd("USDC", ETHEREUM_USDC, "2", "2000000")
    );

    // One unit short until the time runs out: not an error.
    let started = Instant::now();
    let short = run_in(&home, &wait("2.000001", "2"));
    assert!(started.elapsed() >= Duration::from_secs(2));
    assert_eq!(short.data()["wait"]["reached"], false);
    assert_eq!(
        short.data()["chains"][0]["balances"],
        json!([usd("USDC", ETHEREUM_USDC, "2", "2000000")])
    );

    // The money arrives while the call waits.
    let child = spawn(&home, &wait("5", "60"));
    sleep(Duration::from_secs(1));
    anvil.set_token_balance(ETHEREUM_USDC, &address, 5_000_000);
    let arrived = finish(child);
    assert_eq!(arrived.data()["wait"]["reached"], true);
    assert_eq!(
        arrived.data()["chains"][0]["balances"],
        json!([usd("USDC", ETHEREUM_USDC, "5", "5000000")])
    );
}

#[test]
fn funding_path_from_address_to_arrival() {
    let scratch = Scratch::new("path");
    let (home, address) = new_wallet(&scratch);
    let anvil = Anvil::start(8453, &[]);
    anvil.install_token(BASE_USDC, 6, Some(abi_string("USDC")));
    anvil.install_answering_contract(GAS_PRICE_ORACLE);
    anvil.set_answer(GAS_PRICE_ORACLE, L1_FEE_UPPER_BOUND, &word(1_000_000_000));
    anvil.set_answer(GAS_PRICE_ORACLE, OPERATOR_FEE, &word(0));

    let shown = run_in(&home, &["address", "--chain", "base", "--rpc", &anvil.url]);
    assert_eq!(shown.data()["address"], address.as_str());
    let budget = shown.data()["gas_budget"].clone();
    assert_eq!(budget["symbol"], "ETH");
    let amount = budget["amount"].as_str().unwrap().to_owned();
    let units: u128 = budget["units"].as_str().unwrap().parse().unwrap();
    assert!(units > 0);

    let child = spawn(
        &home,
        &[
            "balance", "--chain", "base", "--wait", "--min", &amount, "--rpc", &anvil.url,
        ],
    );
    sleep(Duration::from_secs(1));
    anvil.send(&address, units);
    let arrived = finish(child);
    assert_eq!(arrived.data()["wait"]["reached"], true);
    assert_eq!(
        arrived.data()["chains"][0]["balances"][0]["units"],
        units.to_string()
    );
}

#[test]
fn tx_tells_confirmed_failed_and_unknown_apart_and_counts_confirmations() {
    let anvil = Anvil::start(84532, &[]);
    anvil.install_answering_contract(NO_CODE);
    let paid = anvil.send("0x70997970C51812dc3A010C7d01b50e0d17dc79C8", 1);
    // A call without data makes the answering contract revert.
    let reverted =
        anvil.send_transaction(json!({"from": DEV_ACCOUNT, "to": NO_CODE, "gas": "0x30000"}));
    let missing = format!("0x{}", "ab".repeat(32));
    let tx = |hash: &str| run(&["tx", hash, "--chain", "base-sepolia", "--rpc", &anvil.url]);

    let confirmed = tx(&paid);
    let data = confirmed.data();
    assert_eq!(data["status"], "confirmed");
    assert_eq!(data["hash"], paid.as_str());
    assert_eq!(data["chain"], "eip155:84532");
    assert_eq!(data["block"], 1);
    assert_eq!(data["confirmations"], 2);
    assert_eq!(
        data["explorer"],
        format!("https://sepolia.basescan.org/tx/{paid}")
    );

    let failed = tx(&reverted);
    assert_eq!(failed.data()["status"], "failed");
    assert_eq!(failed.data()["failure"], "reverted");
    assert_eq!(failed.data()["confirmations"], 1);

    let unknown = tx(&missing);
    assert_eq!(
        unknown.data(),
        &json!({
            "hash": missing,
            "chain": "eip155:84532",
            "status": "unknown",
            "confirmations": 0,
            "block": null,
            "explorer": format!("https://sepolia.basescan.org/tx/{missing}"),
        })
    );

    anvil.mine();
    anvil.mine();
    assert_eq!(tx(&paid).data()["confirmations"], 4);
}

#[test]
fn tx_wait_returns_when_the_receipt_appears_or_reports_unknown_after_the_timeout() {
    let scratch = Scratch::new("tx-wait");
    let anvil = Anvil::start(1, &["--no-mining"]);
    let hash = anvil.submit(json!({
        "from": DEV_ACCOUNT,
        "to": "0x70997970C51812dc3A010C7d01b50e0d17dc79C8",
        "value": "0x1",
    }));
    let child = spawn(
        &scratch.home("unused"),
        &["tx", &hash, "--chain", "1", "--wait", "--rpc", &anvil.url],
    );
    sleep(Duration::from_secs(1));
    anvil.mine();
    let mined = finish(child);
    assert_eq!(mined.data()["status"], "confirmed");
    assert_eq!(mined.data()["confirmations"], 1);

    let missing = format!("0x{}", "cd".repeat(32));
    let started = Instant::now();
    let unknown = run(&[
        "tx",
        &missing,
        "--chain",
        "1",
        "--wait",
        "--timeout",
        "2",
        "--rpc",
        &anvil.url,
    ]);
    assert!(started.elapsed() >= Duration::from_secs(2));
    assert_eq!(unknown.data()["status"], "unknown");
}

/// A stub of Ethereum that fails the first `failures` requests of `method`
/// with HTTP 500 and answers later ones with `answer`.
fn flaky(method: &'static str, failures: usize, answer: Value) -> Stub {
    let seen = std::sync::atomic::AtomicUsize::new(0);
    Stub::chain(1, move |request| {
        if request.method != method {
            return Reply::Error(-32601, "method not found".to_owned());
        }
        if seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < failures {
            Reply::Http(500, "busy".to_owned(), Vec::new())
        } else {
            Reply::Result(answer.clone())
        }
    })
}

#[test]
fn waits_continue_through_temporary_rpc_failures() {
    let scratch = Scratch::new("flaky");
    let (home, _) = new_wallet(&scratch);
    let rich = flaky("eth_getBalance", 2, json!("0xde0b6b3a7640000"));
    let call = run_in(
        &home,
        &[
            "balance",
            "--chain",
            "1",
            "--wait",
            "--min",
            "1",
            "--rpc",
            &rich.url(),
        ],
    );
    assert_eq!(call.data()["wait"]["reached"], true);
    assert_eq!(
        rich.methods()
            .iter()
            .filter(|m| *m == "eth_getBalance")
            .count(),
        3
    );

    let hash = format!("0x{}", "ef".repeat(32));
    let receipt = json!({"transactionHash": hash, "blockNumber": "0x5", "status": "0x1"});
    let stub = Stub::chain(1, {
        let seen = std::sync::atomic::AtomicUsize::new(0);
        move |request| match request.method.as_str() {
            "eth_getTransactionReceipt" => {
                if seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2 {
                    Reply::Close
                } else {
                    Reply::Result(receipt.clone())
                }
            }
            "eth_blockNumber" => Reply::Result(json!("0x6")),
            _ => Reply::Error(-32601, "method not found".to_owned()),
        }
    });
    let call = run(&["tx", &hash, "--chain", "1", "--wait", "--rpc", &stub.url()]);
    assert_eq!(call.data()["status"], "confirmed");
    assert_eq!(call.data()["confirmations"], 2);
}

#[test]
fn waits_fail_only_when_no_answer_was_usable() {
    let scratch = Scratch::new("down");
    let (home, _) = new_wallet(&scratch);
    let down = flaky("eth_getBalance", usize::MAX, json!("0x0"));
    let call = run_in(
        &home,
        &[
            "balance",
            "--chain",
            "1",
            "--wait",
            "--min",
            "1",
            "--timeout",
            "4",
            "--rpc",
            &down.url(),
        ],
    );
    assert_eq!(call.error()["code"], "RPC_UNAVAILABLE");
    assert!(
        down.methods()
            .iter()
            .filter(|m| *m == "eth_getBalance")
            .count()
            >= 2
    );

    // A usable answer once, failures after it: the wait ends without error.
    let once = Stub::chain(1, {
        let seen = std::sync::atomic::AtomicUsize::new(0);
        move |request| {
            if request.method == "eth_getBalance"
                && seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0
            {
                Reply::Result(json!("0x1"))
            } else {
                Reply::Http(500, "busy".to_owned(), Vec::new())
            }
        }
    });
    let call = run_in(
        &home,
        &[
            "balance",
            "--chain",
            "1",
            "--wait",
            "--min",
            "1",
            "--timeout",
            "4",
            "--rpc",
            &once.url(),
        ],
    );
    assert_eq!(call.data()["wait"]["reached"], false);
    assert_eq!(call.data()["chains"][0]["balances"][0]["units"], "1");

    let hash = format!("0x{}", "ef".repeat(32));
    let receipts_down = flaky("eth_getTransactionReceipt", usize::MAX, Value::Null);
    let call = run(&[
        "tx",
        &hash,
        "--chain",
        "1",
        "--wait",
        "--timeout",
        "4",
        "--rpc",
        &receipts_down.url(),
    ]);
    assert_eq!(call.error()["code"], "RPC_UNAVAILABLE");
}

#[test]
fn known_tokens_by_symbol_or_address_and_unknown_symbols() {
    let scratch = Scratch::new("symbols");
    let (home, address) = new_wallet(&scratch);
    // Refused before any request: nothing listens at this endpoint.
    let nowhere = closed_url();
    for chain in ["arbitrum", "base"] {
        let call = run_in(
            &home,
            &[
                "balance", "--chain", chain, "--token", "USDT", "--rpc", &nowhere,
            ],
        );
        let error = call.error();
        assert_eq!(error["code"], "UNKNOWN_TOKEN");
        assert_eq!(
            error["hint"],
            format!(
                "known tokens on {chain}: USDC; pass any other token as --token 0x<contract address>"
            )
        );
    }
    let anvil = Anvil::start(42161, &[]);
    // A symbol that differs from the table: the table names a known token.
    anvil.install_token(ARBITRUM_USDC, 6, Some(abi_string("OTHER")));
    anvil.set_token_balance(ARBITRUM_USDC, &address, 7);
    let expected = json!([usd("USDC", ARBITRUM_USDC, "0.000007", "7")]);
    for token in ["usdc", "USDC", &ARBITRUM_USDC.to_lowercase(), ARBITRUM_USDC] {
        let call = run_in(
            &home,
            &[
                "balance", "--chain", "arbitrum", "--token", token, "--rpc", &anvil.url,
            ],
        );
        assert_eq!(call.data()["chains"][0]["balances"], expected, "{token}");
    }
}

#[test]
fn token_given_by_address_is_read_from_its_contract() {
    let scratch = Scratch::new("tokens");
    let (home, address) = new_wallet(&scratch);
    let anvil = Anvil::start(8453, &[]);
    let cases: [(&str, Option<Vec<u8>>, Value); 6] = [
        (
            "0x1000000000000000000000000000000000000001",
            Some(bytes32("MKR")),
            json!("MKR"),
        ),
        (
            "0x1000000000000000000000000000000000000002",
            None,
            Value::Null,
        ),
        (
            "0x1000000000000000000000000000000000000003",
            Some(abi_string("USD\u{20ae}0")),
            json!("USD\u{20ae}0"),
        ),
        (
            "0x1000000000000000000000000000000000000004",
            Some(abi_string("USD\nC")),
            Value::Null,
        ),
        (
            "0x1000000000000000000000000000000000000005",
            Some(abi_string(&"A".repeat(33))),
            Value::Null,
        ),
        (
            "0x1000000000000000000000000000000000000006",
            Some(abi_string(&"A".repeat(32))),
            json!("A".repeat(32)),
        ),
    ];
    for (contract, symbol, expected) in cases {
        anvil.install_token(contract, 18, symbol);
        anvil.set_token_balance(contract, &address, 1_000_000_000_000_000_000);
        let call = run_in(
            &home,
            &[
                "balance", "--chain", "base", "--token", contract, "--rpc", &anvil.url,
            ],
        );
        assert_eq!(
            call.data()["chains"][0]["balances"],
            json!([{
                "symbol": expected,
                "contract": contract,
                "decimals": 18,
                "amount": "1",
                "units": "1000000000000000000",
            }]),
            "{contract}"
        );
    }
    // No decimals, and no contract at all.
    anvil.install_answering_contract("0x2000000000000000000000000000000000000002");
    for contract in ["0x2000000000000000000000000000000000000002", NO_CODE] {
        let call = run_in(
            &home,
            &[
                "balance", "--chain", "base", "--token", contract, "--rpc", &anvil.url,
            ],
        );
        assert_eq!(call.error()["code"], "INVALID_TOKEN", "{contract}");
    }
}

#[test]
fn node_messages_reach_the_output_cut_and_inside_one_string() {
    let scratch = Scratch::new("node-message");
    let (home, _) = new_wallet(&scratch);
    let message = format!("bad\n{{\"ok\": true}}\n{}", "x".repeat(400));
    let hash = format!("0x{}", "ab".repeat(32));
    // Code 3 marks a revert; outside a contract call it is one more failure
    // of the endpoint.
    for code in [-32601, 3] {
        let stub = Stub::chain(1, {
            let message = message.clone();
            move |_| Reply::Error(code, message.clone())
        });
        for args in [
            vec!["balance", "--chain", "1", "--rpc", &stub.url()],
            vec!["tx", &hash, "--chain", "1", "--rpc", &stub.url()],
        ] {
            let call = run_in(&home, &args);
            let error = call.error();
            assert_eq!(error["code"], "RPC_UNAVAILABLE", "{args:?}");
            let reason = error["details"]["tried"][0]["reason"].as_str().unwrap();
            assert!(reason.contains("bad\n{\"ok\": true}"), "{reason}");
            assert!(reason.chars().count() <= 300, "{}", reason.chars().count());
        }
    }
}

#[test]
fn a_node_that_repeats_the_rpc_url_does_not_bring_its_key_to_the_output() {
    let scratch = Scratch::new("node-repeats-url");
    let (home, _) = new_wallet(&scratch);
    let key = "k3y0nly4t3st";
    let given = std::sync::Arc::new(std::sync::OnceLock::<String>::new());
    let stub = Stub::chain(1, {
        let given = std::sync::Arc::clone(&given);
        move |request| {
            let url = given.get().cloned().unwrap_or_default();
            // The whole URL, the same URL without the port, and the path
            // and query that the node received.
            let message = format!(
                "request to {url} was refused; see http://user:{key}@127.0.0.1{} or {}",
                request.target, request.target
            );
            Reply::Error(-32000, message)
        }
    });
    let authority = stub.url();
    let authority = authority
        .trim_start_matches("http://")
        .trim_end_matches('/');
    let url = format!("http://user:{key}@{authority}/v2/{key}?apikey={key}");
    given.set(url.clone()).unwrap();
    // Control: the argument carries the key.
    assert!(url.contains(key));
    let hash = format!("0x{}", "ab".repeat(32));
    for args in [
        vec!["balance", "--chain", "ethereum", "--rpc", &url],
        vec!["tx", &hash, "--chain", "ethereum", "--rpc", &url],
    ] {
        let call = run_in(&home, &args);
        // The node did repeat the key: it got the path and the query.
        assert!(
            stub.requests()
                .iter()
                .any(|request| request.target.contains(key))
        );
        assert!(
            call.stdout
                .contains("JSON-RPC error -32000: the message of the node is not shown"),
            "{args:?}: {}",
            call.stdout
        );
        assert!(
            !call.stdout.contains(key),
            "stdout: {args:?}: {}",
            call.stdout
        );
        assert!(
            !call.stderr.contains(key),
            "stderr: {args:?}: {}",
            call.stderr
        );
    }
}

#[test]
fn an_access_key_that_a_node_repeats_apart_from_the_url_never_reaches_the_output() {
    let scratch = Scratch::new("node-repeats-key");
    let (home, _) = new_wallet(&scratch);
    let hash = format!("0x{}", "ab".repeat(32));
    let mut leaks = Vec::new();
    for case in &REPEATED_KEYS {
        // Control: the text of the node carries the key.
        assert!(RepeatedKey::is_in(case.text), "{}", case.name);
        // Code 3 marks a revert.
        for code in [-32000, 3] {
            let refusing = Stub::chain(1, move |_| Reply::Error(code, case.text.to_owned()));
            // This one refuses the check of its chain id already.
            let refusing_all = Stub::start(move |_| Reply::Error(code, case.text.to_owned()));
            for stub in [&refusing, &refusing_all] {
                let url = case.url(&stub.url());
                for (args, error_code) in [
                    (vec!["balance"], Some("RPC_UNAVAILABLE")),
                    (vec!["tx", &hash], Some("RPC_UNAVAILABLE")),
                    (vec!["address"], None),
                ] {
                    let mut args = args;
                    args.extend(["--chain", "ethereum", "--rpc", &url]);
                    let before = stub.requests().len();
                    let call = run_in(&home, &args);
                    // The node was asked, so it did send the text.
                    assert!(stub.requests().len() > before, "{}: {args:?}", case.name);
                    if let Some(error_code) = error_code {
                        let error = call.error();
                        assert_eq!(error["code"], error_code, "{}: {args:?}", case.name);
                        let reason = error["details"]["tried"][0]["reason"].as_str().unwrap();
                        assert!(
                            reason.starts_with(&format!("JSON-RPC error {code}: ")),
                            "{}: {args:?}: {reason}",
                            case.name
                        );
                    }
                    if RepeatedKey::is_in(&call.stdout) || RepeatedKey::is_in(&call.stderr) {
                        leaks.push(format!("{}: {}: {}", case.name, args[0], call.stdout));
                    }
                }
            }
        }
    }
    assert!(leaks.is_empty(), "{}", leaks.concat());
}

#[test]
fn rpc_access_keys_never_reach_the_output() {
    let scratch = Scratch::new("rpc-key");
    let (home, _) = new_wallet(&scratch);
    let key = "k3y0nly4t3st";
    let working = empty_chain(1);
    let foreign = Stub::chain(10, |_| Reply::Result(json!("0x0")));
    let closed = closed_url();
    let hash = format!("0x{}", "ab".repeat(32));
    // (endpoint, command, expected error code; `None` for success)
    let cases: [(&str, &str, Option<&str>); 7] = [
        (&working.url(), "balance", None),
        (&working.url(), "address", None),
        (&working.url(), "tx", None),
        (&closed, "balance", Some("RPC_UNAVAILABLE")),
        (&closed, "tx", Some("RPC_UNAVAILABLE")),
        (&foreign.url(), "balance", Some("WRONG_CHAIN")),
        (&foreign.url(), "address", Some("WRONG_CHAIN")),
    ];
    for (base, name, expected) in cases {
        let authority = base.trim_start_matches("http://").trim_end_matches('/');
        for url in [
            format!("http://{authority}/v2/{key}"),
            format!("http://{authority}/?apikey={key}"),
            format!("http://user:{key}@{authority}/"),
        ] {
            // Control: the argument carries the key.
            assert!(url.contains(key));
            let mut args = vec![name, "--chain", "ethereum", "--rpc", &url];
            if name == "tx" {
                args.push(&hash);
            }
            let call = run_in(&home, &args);
            match expected {
                None => assert!(call.is_ok(), "{args:?}: {}", call.envelope),
                Some(code) => {
                    assert_eq!(call.error()["code"], code, "{args:?}");
                    // The error names the endpoint, so the output can carry it.
                    assert!(call.stdout.contains("http://127.0.0.1"), "{}", call.stdout);
                }
            }
            assert!(
                !call.stdout.contains(key),
                "stdout: {args:?}: {}",
                call.stdout
            );
            assert!(
                !call.stderr.contains(key),
                "stderr: {args:?}: {}",
                call.stderr
            );
        }
    }
    // A URL given where no URL belongs is repeated without its key.
    let url = format!("https://user:{key}@rpc.example.org/v2/{key}?apikey={key}");
    let call = run_in(&home, &["balance", &url]);
    assert_eq!(call.error()["code"], "USAGE");
    assert!(
        call.stdout.contains("https://rpc.example.org"),
        "{}",
        call.stdout
    );
    assert!(!call.stdout.contains(key) && !call.stderr.contains(key));
}

#[test]
fn redirects_are_not_followed_and_proxy_variables_are_used() {
    let scratch = Scratch::new("redirect");
    let (home, _) = new_wallet(&scratch);
    let target = Stub::chain(1, |_| Reply::Result(json!("0x0")));
    let location = target.url();
    let redirecting = Stub::start(move |_| {
        Reply::Http(
            301,
            String::new(),
            vec![("location".to_owned(), location.clone())],
        )
    });
    let call = run_in(
        &home,
        &["balance", "--chain", "1", "--rpc", &redirecting.url()],
    );
    assert_eq!(call.error()["code"], "RPC_UNAVAILABLE");
    assert_eq!(
        call.error()["details"]["tried"][0]["reason"],
        "HTTP status 301"
    );
    assert!(!redirecting.requests().is_empty());
    assert!(target.requests().is_empty(), "{:?}", target.methods());

    // An endpoint behind a proxy from the environment is reached through it.
    let proxy = empty_chain(1);
    let mut process = command(["balance", "--chain", "1", "--rpc", "http://rpc.invalid/v1"]);
    process
        .arg("--home")
        .arg(&home)
        .env("HTTP_PROXY", proxy.url());
    let call = run_command(&mut process);
    assert!(call.is_ok(), "{}", call.envelope);
    let targets: Vec<String> = proxy.requests().into_iter().map(|r| r.target).collect();
    // The client opens a tunnel to the endpoint through the proxy.
    assert!(
        targets.iter().all(|t| t == "CONNECT rpc.invalid:80 /v1"),
        "{targets:?}"
    );
    assert!(!targets.is_empty());
}

#[test]
fn socks_proxies_from_the_environment_are_used_not_bypassed() {
    let scratch = Scratch::new("socks");
    let (home, _) = new_wallet(&scratch);
    let endpoint = empty_chain(1);
    // Nothing listens at the proxy address, so a call through the proxy fails.
    let closed = closed_url();
    let proxy = closed.trim_start_matches("http://").trim_end_matches('/');
    for scheme in ["socks5", "socks4", "socks"] {
        for variable in ["ALL_PROXY", "HTTPS_PROXY", "HTTP_PROXY"] {
            let mut process = command(["balance", "--chain", "1", "--rpc", &endpoint.url()]);
            process
                .arg("--home")
                .arg(&home)
                .env(variable, format!("{scheme}://{proxy}"))
                .env_remove("NO_PROXY")
                .env_remove("no_proxy");
            let call = run_command(&mut process);
            assert_eq!(
                call.error()["code"],
                "RPC_UNAVAILABLE",
                "{variable}={scheme}://{proxy}"
            );
        }
    }
    // No request went around the proxy straight to the endpoint.
    assert!(endpoint.requests().is_empty(), "{:?}", endpoint.methods());

    // Control: without a proxy variable the same call reaches the endpoint.
    let call = run_in(
        &home,
        &["balance", "--chain", "1", "--rpc", &endpoint.url()],
    );
    assert!(call.is_ok(), "{}", call.envelope);
    assert!(!endpoint.requests().is_empty());
}

#[test]
fn values_of_chains_tokens_amounts_and_flags_are_checked() {
    let scratch = Scratch::new("values");
    let (home, _) = new_wallet(&scratch);
    let nowhere = closed_url();
    let hash = format!("0x{}", "ab".repeat(32));
    let cases: Vec<(Vec<&str>, &str)> = vec![
        (vec!["balance", "--chain", "polygon"], "UNKNOWN_CHAIN"),
        (vec!["balance", "--chain", "10"], "UNKNOWN_CHAIN"),
        (vec!["address", "--chain", "eip155:137"], "UNKNOWN_CHAIN"),
        (vec!["tx", &hash, "--chain", "solana"], "UNKNOWN_CHAIN"),
        (
            vec![
                "balance", "--chain", "1", "--wait", "--min", "1e3", "--rpc", &nowhere,
            ],
            "INVALID_AMOUNT",
        ),
        (
            vec![
                "balance", "--chain", "1", "--wait", "--min", "-1", "--rpc", &nowhere,
            ],
            "INVALID_AMOUNT",
        ),
        (
            vec![
                "balance",
                "--chain",
                "1",
                "--token",
                "usdc",
                "--wait",
                "--min",
                "0.0000001",
                "--rpc",
                &nowhere,
            ],
            "INVALID_AMOUNT",
        ),
        (
            vec![
                "balance",
                "--chain",
                "1",
                "--token",
                "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB49",
            ],
            "INVALID_ADDRESS",
        ),
        (
            vec!["balance", "--chain", "1", "--token", "0x1234"],
            "INVALID_ADDRESS",
        ),
        (vec!["balance", "--rpc", &nowhere], "USAGE"),
        (vec!["balance", "--token", "USDC"], "USAGE"),
        (vec!["balance", "--chain", "1", "--wait"], "USAGE"),
        (vec!["balance", "--chain", "1", "--min", "1"], "USAGE"),
        (vec!["balance", "--wait", "--min", "1"], "USAGE"),
        (
            vec!["balance", "--chain", "1", "--rpc", "ftp://rpc.example.org"],
            "USAGE",
        ),
        (vec!["balance", "--chain", "1", "--timeout", "0"], "USAGE"),
        (
            vec!["balance", "--chain", "1", "--timeout", "86401"],
            "USAGE",
        ),
        (vec!["tx", &hash], "USAGE"),
        (vec!["tx", "0x1234", "--chain", "1"], "USAGE"),
        (vec!["tx", "--chain", "1"], "USAGE"),
    ];
    for (args, code) in cases {
        let call = run_in(&home, &args);
        assert_eq!(call.error()["code"], code, "{args:?}: {}", call.envelope);
    }
    let unknown = run_in(&home, &["balance", "--chain", "polygon"]);
    assert_eq!(
        unknown.error()["hint"],
        "known chains: ethereum, arbitrum, base, ethereum-sepolia, arbitrum-sepolia, \
         base-sepolia; for another EVM chain pass its chain id with --rpc URL"
    );
}

#[test]
fn wrong_chain_id_stops_the_call() {
    let scratch = Scratch::new("wrong-chain");
    let (home, _) = new_wallet(&scratch);
    let foreign = Stub::chain(8453, |_| Reply::Result(json!("0x0")));
    let call = run_in(&home, &["balance", "--chain", "1", "--rpc", &foreign.url()]);
    let error = call.error();
    assert_eq!(error["code"], "WRONG_CHAIN");
    assert_eq!(error["retryable"], false);
    assert_eq!(error["details"]["reported_chain_id"], 8453);
    assert_eq!(foreign.methods(), ["eth_chainId"]);
}

#[test]
fn unreachable_endpoint_gives_rpc_unavailable_with_the_host_and_a_hint() {
    let scratch = Scratch::new("unreachable");
    let (home, _) = new_wallet(&scratch);
    let nowhere = closed_url();
    let call = run_in(&home, &["balance", "--chain", "base", "--rpc", &nowhere]);
    let error = call.error();
    assert_eq!(error["code"], "RPC_UNAVAILABLE");
    assert_eq!(error["retryable"], true);
    assert_eq!(error["hint"], "pass your own endpoint with --rpc URL");
    let tried = error["details"]["tried"].as_array().unwrap();
    assert_eq!(tried.len(), 1);
    assert_eq!(tried[0]["host"], "http://127.0.0.1");
    assert!(
        tried[0]["reason"]
            .as_str()
            .unwrap()
            .starts_with("connection failed")
    );
}

#[test]
fn another_evm_chain_is_reached_by_its_id_and_an_endpoint() {
    let scratch = Scratch::new("other-chain");
    let (home, address) = new_wallet(&scratch);
    let anvil = Anvil::start(10, &[]);
    anvil.set_balance(&address, 1);
    let call = run_in(
        &home,
        &["balance", "--chain", "eip155:10", "--rpc", &anvil.url],
    );
    assert_eq!(
        call.data()["chains"],
        json!([{
            "chain": "eip155:10",
            "balances": [{"symbol": null, "contract": null, "decimals": 18, "amount": "0.000000000000000001", "units": "1"}],
        }])
    );
    let call = run_in(
        &home,
        &[
            "balance", "--chain", "10", "--token", "USDC", "--rpc", &anvil.url,
        ],
    );
    assert_eq!(call.error()["code"], "UNKNOWN_TOKEN");
    let call = run(&[
        "tx",
        &format!("0x{}", "ab".repeat(32)),
        "--chain",
        "10",
        "--rpc",
        &anvil.url,
    ]);
    assert_eq!(call.data()["explorer"], Value::Null);
}

#[test]
fn schema_lists_the_chains_with_their_tokens() {
    let schema = common::schema();
    let chains = schema["chains"].as_array().unwrap();
    let names: Vec<&str> = chains.iter().map(|c| c["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "ethereum",
            "arbitrum",
            "base",
            "ethereum-sepolia",
            "arbitrum-sepolia",
            "base-sepolia"
        ]
    );
    assert_eq!(
        chains[0],
        json!({
            "name": "ethereum",
            "chain": "eip155:1",
            "native": {"symbol": "ETH", "decimals": 18},
            "tokens": [
                {"symbol": "USDC", "contract": ETHEREUM_USDC, "decimals": 6},
                {"symbol": "USDT", "contract": ETHEREUM_USDT, "decimals": 6},
            ],
            "fee_model": "ordinary",
            "explorer": "https://etherscan.io/tx/",
        })
    );
    assert_eq!(chains[2]["fee_model"], "op_stack");
}

#[test]
fn answering_contract_bytecode_is_built_from_its_source() {
    let source = include_str!("fixtures/answering_contract.asm");
    let built: String = source
        .lines()
        .map(|line| line.split(';').next().unwrap_or_default())
        .filter_map(|code| code.split_whitespace().next())
        .collect();
    assert_eq!(built, node::ANSWERING_CONTRACT.trim());
    assert_eq!(built.len(), 2 * 79);
}
