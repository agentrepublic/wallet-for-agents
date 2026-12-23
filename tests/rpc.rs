//! The order of RPC endpoints through the library: a list of several
//! endpoints, which `--rpc` cannot give the binary.

mod common;

use std::time::{Duration, Instant};

use common::stub::{Reply, Stub, closed_url};
use serde_json::{Value, json};
use wallet_for_agents::chains::{self, Network};
use wallet_for_agents::cli;
use wallet_for_agents::rpc::{Broadcast, Client, RpcError, SendClass};

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(60)
}

fn block_number(client: &mut Client) -> Result<Value, RpcError> {
    client.call("eth_blockNumber", json!([]), |value| Some(value.clone()))
}

/// A stub of Ethereum that answers `eth_blockNumber` with `0x7`.
fn healthy() -> Stub {
    Stub::chain(1, |request| match request.method.as_str() {
        "eth_blockNumber" => Reply::Result(json!("0x7")),
        _ => Reply::Error(-32601, "method not found".to_owned()),
    })
}

/// A way for an endpoint to fail one request.
type Failure = dyn Fn() -> Reply + Send + Sync;

#[test]
fn every_kind_of_failure_moves_on_to_the_next_endpoint() {
    let failures: Vec<(&str, Box<Failure>)> = vec![
        ("closed connection", Box::new(|| Reply::Close)),
        (
            "429",
            Box::new(|| Reply::Http(429, "rate limited".to_owned(), Vec::new())),
        ),
        (
            "403 with a JSON-RPC body",
            Box::new(|| {
                Reply::Http(
                    403,
                    json!({"jsonrpc": "2.0", "id": 1, "result": "0x99"}).to_string(),
                    Vec::new(),
                )
            }),
        ),
        (
            "500",
            Box::new(|| Reply::Http(500, "internal".to_owned(), Vec::new())),
        ),
        (
            "empty body",
            Box::new(|| Reply::Http(200, String::new(), Vec::new())),
        ),
        (
            "method not found",
            Box::new(|| Reply::Error(-32601, "the method does not exist".to_owned())),
        ),
    ];
    for (name, failure) in failures {
        let first = Stub::chain(1, move |_| failure());
        let second = healthy();
        let mut client = Client::new(1, &[first.url(), second.url()], soon());
        assert_eq!(block_number(&mut client), Ok(json!("0x7")), "{name}");
        assert_eq!(
            first.methods(),
            ["eth_chainId", "eth_blockNumber"],
            "{name}"
        );
        assert_eq!(
            second.methods(),
            ["eth_chainId", "eth_blockNumber"],
            "{name}"
        );
    }
    // A failed chain id check moves on as well.
    let first = Stub::start(|_| Reply::Http(502, String::new(), Vec::new()));
    let second = healthy();
    let mut client = Client::new(1, &[first.url(), second.url()], soon());
    assert_eq!(block_number(&mut client), Ok(json!("0x7")));
}

#[test]
fn a_revert_is_an_answer_and_does_not_move_on() {
    let first = Stub::chain(1, |_| Reply::Error(3, "execution reverted".to_owned()));
    let second = healthy();
    let mut client = Client::new(1, &[first.url(), second.url()], soon());
    let answer = client.call("eth_call", json!([]), |value| Some(value.clone()));
    assert_eq!(
        answer,
        Err(RpcError::Substantive {
            message: "execution reverted".to_owned()
        })
    );
    assert!(second.requests().is_empty(), "{:?}", second.methods());

    // A gas estimate that lacks funds is an answer as well.
    let first = Stub::chain(1, |_| {
        Reply::Error(
            -32000,
            "insufficient funds for gas * price + value".to_owned(),
        )
    });
    let second = healthy();
    let mut client = Client::new(1, &[first.url(), second.url()], soon());
    let answer = client.call("eth_estimateGas", json!([]), |value| Some(value.clone()));
    assert!(
        matches!(answer, Err(RpcError::Substantive { .. })),
        "{answer:?}"
    );
    assert!(second.requests().is_empty(), "{:?}", second.methods());
}

#[test]
fn a_long_revert_message_is_cut_and_stays_inside_one_string() {
    let message = format!("bad\n{{\"ok\": true}}\n\"{}", "x".repeat(500));
    let stub = Stub::chain(1, {
        let message = message.clone();
        move |_| Reply::Error(3, message.clone())
    });
    let mut client = Client::new(1, &[stub.url()], soon());
    let error = client
        .call("eth_call", json!([]), |value| Some(value.clone()))
        .unwrap_err();
    let cut: String = message.chars().take(300).collect();
    assert_eq!(
        error,
        RpcError::Substantive {
            message: cut.clone()
        }
    );

    // As a response prints it: one line of JSON, the message whole inside it.
    let failure = cli::rpc_failure(chains::by_name("ethereum").unwrap(), error);
    let response = wallet_for_agents::output::Response::failure(failure);
    let printed = serde_json::to_string(&response.envelope()).unwrap();
    assert!(!printed.contains('\n'), "{printed}");
    let parsed: Value = serde_json::from_str(&printed).unwrap();
    assert_eq!(
        parsed["error"]["message"],
        format!("the node refused a read request: {cut}")
    );
}

#[test]
fn a_revert_outside_a_contract_call_moves_on_to_the_next_endpoint() {
    let address = "0x70997970C51812dc3A010C7d01b50e0d17dc79C8";
    // Codes and words of a revert or missing funds, in answer to requests
    // that are not a contract call or a gas estimate.
    let refusals = [
        (3, "execution reverted"),
        (-32000, "insufficient funds for gas * price + value"),
        (-32005, "insufficient funds in your plan"),
        (-32005, "request reverted: over the limit of your plan"),
    ];
    for (code, message) in refusals {
        let first = Stub::chain(1, move |_| Reply::Error(code, message.to_owned()));
        let second = Stub::chain(1, |request| match request.method.as_str() {
            "eth_getBalance" => Reply::Result(json!("0x5")),
            _ => Reply::Error(-32601, "method not found".to_owned()),
        });
        let mut client = Client::new(1, &[first.url(), second.url()], soon());
        let balance = client.call("eth_getBalance", json!([address, "latest"]), |value| {
            Some(value.clone())
        });
        assert_eq!(balance, Ok(json!("0x5")), "{code} {message}");
        assert_eq!(
            second.methods(),
            ["eth_chainId", "eth_getBalance"],
            "{code} {message}"
        );

        // The same answer to the chain id check moves on as well.
        let first = Stub::start(move |_| Reply::Error(code, message.to_owned()));
        let second = healthy();
        let mut client = Client::new(1, &[first.url(), second.url()], soon());
        assert_eq!(
            block_number(&mut client),
            Ok(json!("0x7")),
            "{code} {message}"
        );
        assert_eq!(first.methods(), ["eth_chainId"], "{code} {message}");
    }
}

#[test]
fn a_revert_message_from_an_endpoint_with_a_key_is_not_shown() {
    let key = "k3y0nly4t3st";
    let given = std::sync::Arc::new(std::sync::OnceLock::<String>::new());
    let stub = Stub::chain(1, {
        let given = std::sync::Arc::clone(&given);
        move |request| {
            let url = given.get().cloned().unwrap_or_default();
            Reply::Error(
                3,
                format!(
                    "execution reverted at {url}, path and query {}",
                    request.target
                ),
            )
        }
    });
    let authority = stub.url();
    let authority = authority
        .trim_start_matches("http://")
        .trim_end_matches('/');
    let url = format!("http://user:{key}@{authority}/v2/{key}?apikey={key}");
    given.set(url.clone()).unwrap();
    let mut client = Client::new(1, &[url], soon());
    let answer = client.call("eth_call", json!([]), |value| Some(value.clone()));
    // Control: the node did receive the key in the path and the query.
    assert!(stub.requests()[1].target.contains(key));
    assert_eq!(
        answer,
        Err(RpcError::Substantive {
            message: "revert (the message of the node is not shown: it could repeat the \
                      access key of the RPC URL)"
                .to_owned()
        })
    );
}

#[test]
fn the_whole_message_decides_the_class_when_it_is_not_shown() {
    let long = "x".repeat(400);
    // (message of the node, class of the answer to a sent transaction)
    let cases = [
        ("already known".to_owned(), SendClass::Accepted),
        (
            "transaction already imported".to_owned(),
            SendClass::Accepted,
        ),
        (format!("{long} already known"), SendClass::Accepted),
        (format!("{long} insufficient funds"), SendClass::Refused),
        ("invalid api key".to_owned(), SendClass::Unknown),
    ];
    for (message, expected) in cases {
        let stub = Stub::chain(1, {
            let message = message.clone();
            move |request| match request.method.as_str() {
                "eth_blockNumber" => Reply::Result(json!("0x7")),
                _ => Reply::Error(-32000, message.clone()),
            }
        });
        let url = format!("{}v2/k3y0nly4t3st", stub.url());
        let mut client = Client::new(1, &[url], soon());
        // Only an endpoint whose chain id was checked is sent anything.
        assert_eq!(block_number(&mut client), Ok(json!("0x7")));
        let class = match client.send_raw_at(0, "0x00") {
            Broadcast::Accepted => SendClass::Accepted,
            Broadcast::Refused(_) => SendClass::Refused,
            Broadcast::Unknown(_) => SendClass::Unknown,
        };
        assert_eq!(class, expected, "{message}");
    }

    // A revert named past the length of an answer is still an answer
    // about the call itself.
    let stub = Stub::chain(1, move |_| {
        Reply::Error(-32000, format!("{long} execution reverted"))
    });
    let url = format!("{}v2/k3y0nly4t3st", stub.url());
    let mut client = Client::new(1, &[url], soon());
    let answer = client.call("eth_call", json!([]), |value| Some(value.clone()));
    assert!(
        matches!(answer, Err(RpcError::Substantive { .. })),
        "{answer:?}"
    );
}

#[test]
fn no_usable_endpoint_lists_every_host_with_its_reason() {
    let refusing = Stub::chain(1, |_| Reply::Http(429, String::new(), Vec::new()));
    let networks = [Network {
        chain: *chains::by_name("ethereum").unwrap(),
        endpoints: vec![refusing.url(), closed_url()],
    }];
    let response = cli::balances(&networks, Default::default(), soon());
    let envelope = serde_json::to_value(response.envelope()).unwrap();
    let error = &envelope["error"];
    assert_eq!(error["code"], "RPC_UNAVAILABLE");
    assert_eq!(error["retryable"], true);
    assert_eq!(error["hint"], "pass your own endpoint with --rpc URL");
    let tried = error["details"]["tried"].as_array().unwrap();
    assert_eq!(tried.len(), 2);
    assert_eq!(tried[0]["host"], "http://127.0.0.1");
    assert_eq!(tried[0]["reason"], "HTTP status 429");
    assert!(
        tried[1]["reason"]
            .as_str()
            .unwrap()
            .starts_with("connection failed")
    );
}

#[test]
fn a_foreign_chain_id_stops_the_call_without_asking_further() {
    // The first endpoint serves the chain but fails the request; the second
    // serves another chain; a third would answer.
    let first = Stub::chain(1, |_| Reply::Http(500, String::new(), Vec::new()));
    let foreign = Stub::chain(10, |_| Reply::Result(json!("0x7")));
    let third = healthy();
    let mut client = Client::new(1, &[first.url(), foreign.url(), third.url()], soon());
    assert_eq!(
        block_number(&mut client),
        Err(RpcError::WrongChain {
            host: "http://127.0.0.1".to_owned(),
            reported: 10
        })
    );
    // A later request of the same call does not reach the foreign endpoint.
    let _ = block_number(&mut client);
    assert_eq!(foreign.methods(), ["eth_chainId"]);
    assert!(third.requests().is_empty(), "{:?}", third.methods());

    // A foreign first endpoint stops the call before a good second one.
    let foreign = Stub::chain(10, |_| Reply::Result(json!("0x7")));
    let second = healthy();
    let mut client = Client::new(1, &[foreign.url(), second.url()], soon());
    assert!(matches!(
        block_number(&mut client),
        Err(RpcError::WrongChain { reported: 10, .. })
    ));
    assert!(second.requests().is_empty());
}

#[test]
fn a_null_receipt_from_one_endpoint_is_not_final() {
    let hash = format!("0x{}", "ab".repeat(32));
    let without = || {
        Stub::chain(1, |request| match request.method.as_str() {
            "eth_getTransactionReceipt" => Reply::Result(Value::Null),
            _ => Reply::Result(json!("0x9")),
        })
    };
    let with = Stub::chain(1, |request| match request.method.as_str() {
        "eth_getTransactionReceipt" => Reply::Result(json!({
            "transactionHash": request.params[0],
            "blockNumber": "0x5",
            "status": "0x1",
        })),
        "eth_blockNumber" => Reply::Result(json!("0x9")),
        _ => Reply::Error(-32601, "method not found".to_owned()),
    });
    let first = without();
    let network = Network {
        chain: *chains::by_name("ethereum").unwrap(),
        endpoints: vec![first.url(), with.url()],
    };
    let response = cli::transaction(&network, &hash, false, soon());
    let data = serde_json::to_value(response.envelope()).unwrap()["data"].clone();
    assert_eq!(data["status"], "confirmed");
    assert_eq!(data["block"], 5);
    // 9 - 5 + 1, counted on the endpoint that showed the receipt.
    assert_eq!(data["confirmations"], 5);
    assert_eq!(
        first.methods(),
        ["eth_chainId", "eth_getTransactionReceipt"]
    );

    // Control: when every endpoint answers null, the status is unknown.
    let (one, two) = (without(), without());
    let network = Network {
        chain: *chains::by_name("ethereum").unwrap(),
        endpoints: vec![one.url(), two.url()],
    };
    let response = cli::transaction(&network, &hash, false, soon());
    let data = serde_json::to_value(response.envelope()).unwrap()["data"].clone();
    assert_eq!(data["status"], "unknown");
    assert_eq!(two.methods(), ["eth_chainId", "eth_getTransactionReceipt"]);
}

#[test]
fn a_failed_latest_block_moves_on_to_the_next_endpoint() {
    let hash = format!("0x{}", "ab".repeat(32));
    // An endpoint that shows the receipt in block 5 and answers the latest
    // block 9, or is rate limited on it.
    let endpoint = |rate_limited: bool| {
        Stub::chain(1, move |request| match request.method.as_str() {
            "eth_getTransactionReceipt" => Reply::Result(json!({
                "transactionHash": request.params[0],
                "blockNumber": "0x5",
                "status": "0x1",
            })),
            "eth_blockNumber" if rate_limited => {
                Reply::Http(429, "rate limited".to_owned(), Vec::new())
            }
            "eth_blockNumber" => Reply::Result(json!("0x9")),
            _ => Reply::Error(-32601, "method not found".to_owned()),
        })
    };
    let limited = || endpoint(true);
    let envelope = |endpoints: &[&Stub]| {
        let network = Network {
            chain: *chains::by_name("ethereum").unwrap(),
            endpoints: endpoints.iter().map(|stub| stub.url()).collect(),
        };
        serde_json::to_value(cli::transaction(&network, &hash, false, soon()).envelope()).unwrap()
    };

    let (first, second) = (limited(), endpoint(false));
    let data = envelope(&[&first, &second])["data"].clone();
    assert_eq!(data["status"], "confirmed");
    assert_eq!(data["block"], 5);
    // 9 - 5 + 1, counted on the endpoint that gave the latest block.
    assert_eq!(data["confirmations"], 5);
    assert_eq!(
        second.methods(),
        [
            "eth_chainId",
            "eth_getTransactionReceipt",
            "eth_blockNumber"
        ]
    );

    // A receipt that one endpoint showed is never reported as unknown:
    // when no endpoint counts its confirmations, the call is unavailable.
    let without = Stub::chain(1, |request| match request.method.as_str() {
        "eth_getTransactionReceipt" => Reply::Result(Value::Null),
        _ => Reply::Result(json!("0x9")),
    });
    for (first, second) in [(limited(), limited()), (limited(), without)] {
        let error = envelope(&[&first, &second])["error"].clone();
        assert_eq!(error["code"], "RPC_UNAVAILABLE");
        assert_eq!(error["retryable"], true);
        assert_eq!(error["details"]["tried"][0]["reason"], "HTTP status 429");
        assert!(
            second
                .methods()
                .contains(&"eth_getTransactionReceipt".to_owned())
        );
    }
}

#[test]
fn balance_of_several_chains_reports_a_failed_chain_inside_the_answer() {
    let ethereum = Stub::chain(1, |request| match request.method.as_str() {
        "eth_getBalance" => Reply::Result(json!("0xde0b6b3a7640000")),
        "eth_call" => Reply::Result(json!(format!("0x{:064x}", 0))),
        _ => Reply::Error(-32601, "method not found".to_owned()),
    });
    let networks = [
        Network {
            chain: *chains::by_name("ethereum").unwrap(),
            endpoints: vec![ethereum.url()],
        },
        Network {
            chain: *chains::by_name("base").unwrap(),
            endpoints: vec![closed_url()],
        },
    ];
    let response = cli::balances(&networks, Default::default(), soon());
    let envelope = serde_json::to_value(response.envelope()).unwrap();
    assert_eq!(envelope["ok"], true);
    let entries = envelope["data"]["chains"].as_array().unwrap();
    assert_eq!(entries[0]["chain"], "eip155:1");
    assert_eq!(entries[0]["balances"][0]["amount"], "1");
    assert_eq!(entries[0]["balances"].as_array().unwrap().len(), 3);
    assert_eq!(entries[1]["chain"], "eip155:8453");
    assert_eq!(entries[1]["error"]["code"], "RPC_UNAVAILABLE");
    assert!(entries[1].get("balances").is_none());
}
