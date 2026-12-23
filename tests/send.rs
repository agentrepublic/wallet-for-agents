//! `send` of the native coin: the log of sends and its lock, the checks
//! before a signature, the fee, the broadcast and the wait. The node is the
//! local test node `anvil`; test intermediaries before it lose answers,
//! refuse, lag or hide receipts. Calls with one endpoint go through the
//! binary with `--rpc`; calls that need several endpoints, or the
//! endpoints of the table, go through the library.

mod common;

use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use alloy_primitives::{Address, U256};
use common::node::{self, ANSWERING_CONTRACT, Anvil};
use common::stub::{Reply, Request, Stub, closed_url};
use common::{
    Call, REPEATED_KEYS, RepeatedKey, Scratch, check_output, command, new_wallet, run_command,
};
use serde_json::{Value, json};
use wallet_for_agents::chains::{Chain, Network};
use wallet_for_agents::cli::TokenChoice;
use wallet_for_agents::{send, sends};

/// The chain id of the test node.
const CHAIN: u64 = 31337;
const GWEI: u128 = 1_000_000_000;
const ETHER: u128 = 1_000_000_000_000_000_000;
/// 0.001 of the coin in wei: the amount of most payments here.
const MILLI: u128 = 1_000_000_000_000_000;
/// A final refusal of a node, as `go-ethereum` words it.
const REFUSAL: &str = "insufficient funds for gas * price + value";
const SEND_RAW: &str = "eth_sendRawTransaction";
/// The seconds a call waits when the test expects no receipt.
const SHORT: u64 = 8;
/// The seconds a call waits when the test expects no receipt but checks
/// what every endpoint answered: enough for all requests under load.
const MEDIUM: u64 = 10;
/// The seconds a call may take when the test expects a receipt.
const LONG: u64 = 30;
/// A key that is a development key of `anvil`; it never holds real funds.
const DEV_KEY: &str = "59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d";

/// A recipient that no other payment of the test uses.
fn recipient(number: u32) -> String {
    format!("0x{:040x}", 0xa11c_e000_u64 + u64::from(number))
}

/// A wallet in a new data directory.
struct Wallet {
    _scratch: Scratch,
    home: PathBuf,
    address: String,
}

impl Wallet {
    fn new(name: &str) -> Wallet {
        let scratch = Scratch::new(name);
        let (home, address) = new_wallet(&scratch);
        Wallet {
            _scratch: scratch,
            home,
            address,
        }
    }

    fn stem(&self) -> PathBuf {
        self.home
            .join("sends")
            .join(format!("{CHAIN}-{}", self.address.to_lowercase()))
    }

    fn log(&self) -> PathBuf {
        self.stem().with_extension("jsonl")
    }

    fn lock(&self) -> PathBuf {
        self.stem().with_extension("lock")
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

    /// The `signed` events of the log.
    fn signed(&self) -> Vec<Value> {
        self.lines()
            .into_iter()
            .filter(|line| line["event"] == "signed")
            .collect()
    }

    /// `send` through the binary with one endpoint.
    fn send(&self, url: &str, to: &str, amount: &str, timeout: u64, extra: &[&str]) -> Call {
        let chain = CHAIN.to_string();
        let timeout = timeout.to_string();
        let mut process = command([
            "send",
            "--chain",
            &chain,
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

    /// `send` through the library; `table` marks the endpoints as those of
    /// the table of chains. Returns the envelope the binary would print.
    fn library(
        &self,
        endpoints: &[String],
        table: bool,
        to: &str,
        units: u128,
        seconds: u64,
    ) -> Value {
        let request = send::Request {
            network: Network {
                chain: Chain::other(CHAIN),
                endpoints: endpoints.to_vec(),
            },
            table_endpoints: table,
            home: self.home.clone(),
            env_key: None,
            to: to.parse::<Address>().unwrap(),
            token: TokenChoice::Native,
            amount: send::Amount::Units(U256::from(units)),
            dry_run: false,
            confirm_duplicate: None,
            confirm_leave_tokens: false,
            deadline: Instant::now() + Duration::from_secs(seconds),
        };
        let response = send::send(&request);
        serde_json::to_value(response.envelope()).unwrap()
    }
}

fn code(envelope: &Value) -> &str {
    envelope["error"]["code"].as_str().unwrap_or_default()
}

fn warning_codes(envelope: &Value) -> Vec<String> {
    envelope["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|warning| warning["code"].as_str().unwrap().to_owned())
        .collect()
}

fn warning<'a>(envelope: &'a Value, code: &str) -> &'a str {
    envelope["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|warning| warning["code"] == code)
        .and_then(|warning| warning["message"].as_str())
        .unwrap_or_else(|| panic!("no {code} in {envelope}"))
}

fn quantity(value: &Value) -> u128 {
    u128::from_str_radix(value.as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
}

fn decimal(value: &Value) -> u128 {
    value.as_str().unwrap().parse().unwrap()
}

/// The transaction count of `address` at block `tag`.
fn count(anvil: &Anvil, address: &str, tag: &str) -> u64 {
    quantity(&anvil.call("eth_getTransactionCount", json!([address, tag]))) as u64
}

fn balance(anvil: &Anvil, address: &str) -> u128 {
    quantity(&anvil.call("eth_getBalance", json!([address, "latest"])))
}

fn base_fee(anvil: &Anvil) -> u128 {
    quantity(&anvil.call("eth_getBlockByNumber", json!(["latest", false]))["baseFeePerGas"])
}

fn receipt(anvil: &Anvil, hash: &str) -> Value {
    anvil.call("eth_getTransactionReceipt", json!([hash]))
}

/// Mines one block with base fee `wei`.
fn mine_with_base_fee(anvil: &Anvil, wei: u128) {
    anvil.call(
        "anvil_setNextBlockBaseFeePerGas",
        json!([format!("{wei:#x}")]),
    );
    anvil.mine();
}

fn mine_blocks(anvil: &Anvil, blocks: usize) {
    for _ in 0..blocks {
        anvil.mine();
    }
}

/// Mines a block every half second for `seconds`, in the background.
fn background_miner(url: &str, seconds: u64) -> JoinHandle<()> {
    let url = url.to_owned();
    std::thread::spawn(move || {
        for _ in 0..seconds * 2 {
            std::thread::sleep(Duration::from_millis(500));
            node::call(&url, "evm_mine", json!([]));
        }
    })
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

/// A plain intermediary that passes everything on.
fn relay(url: &str) -> Stub {
    proxy(url, |_| None)
}

fn sends_received(stub: &Stub) -> usize {
    stub.methods()
        .iter()
        .filter(|method| *method == SEND_RAW)
        .count()
}

/// Moves the time of every line of the log `seconds` into the past.
fn age_log(path: &Path, seconds: u64) {
    let text = fs::read_to_string(path).unwrap();
    let mut aged = String::new();
    for line in text.lines() {
        let mut value: Value = serde_json::from_str(line).unwrap();
        let time = sends::parse_time(value["time"].as_str().unwrap()).unwrap();
        value["time"] = json!(sends::format_time(time - seconds));
        aged.push_str(&value.to_string());
        aged.push('\n');
    }
    fs::write(path, aged).unwrap();
}

/// Every file under `dir` with its content and mode; `None` when `dir`
/// does not exist.
fn snapshot(dir: &Path) -> Option<Vec<(PathBuf, Vec<u8>, u32)>> {
    if !dir.exists() {
        return None;
    }
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let mode = fs::metadata(&dir).unwrap().permissions().mode();
        files.push((dir.clone(), Vec::new(), mode));
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                let mode = fs::metadata(&path).unwrap().permissions().mode();
                files.push((path.clone(), fs::read(&path).unwrap(), mode));
            }
        }
    }
    files.sort();
    Some(files)
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// An intermediary that hands every signed transaction to the node and
/// then answers with a final refusal while `refuse` is set: a refusal from
/// one node of several behind one address.
fn forwarding_refuser(url: &str, refuse: &Arc<AtomicBool>) -> Stub {
    let refuse = Arc::clone(refuse);
    let node = url.to_owned();
    proxy(url, move |request| {
        if request.method == SEND_RAW && refuse.load(Ordering::SeqCst) {
            forward(&node, request);
            return Some(Reply::Error(-32000, REFUSAL.to_owned()));
        }
        None
    })
}

// Scenarios: each is one payment that goes wrong in its own way, and
// each checks how many payments the chain holds and what the log says.

#[test]
fn killed_after_signing_then_repeated_pays_once() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("killed");
    anvil.set_balance(&wallet.address, ETHER);
    let to = recipient(1);
    // The intermediary holds the transaction until the test has killed the
    // process; it then drops it, so the node never gets it. On arrival it
    // looks into the log for the transaction it receives.
    let holding = Arc::new(AtomicBool::new(true));
    let arrived = Arc::new(AtomicBool::new(false));
    let logged = Arc::new(AtomicBool::new(false));
    let stub = {
        let (holding, arrived, logged) = (holding.clone(), arrived.clone(), logged.clone());
        let log = wallet.log();
        proxy(&anvil.url, move |request| {
            if request.method != SEND_RAW || !holding.load(Ordering::SeqCst) {
                return None;
            }
            let raw = request.params[0].as_str().unwrap_or_default().to_owned();
            let text = fs::read_to_string(&log).unwrap_or_default();
            logged.store(
                text.contains(&format!("\"raw\":\"{raw}\"")),
                Ordering::SeqCst,
            );
            arrived.store(true, Ordering::SeqCst);
            while holding.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(20));
            }
            Some(Reply::Close)
        })
    };
    let chain = CHAIN.to_string();
    let url = stub.url();
    let mut child = command([
        "send", "--chain", &chain, "--rpc", &url, "--to", &to, "--amount", "0.001",
    ])
    .arg("--home")
    .arg(&wallet.home)
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !arrived.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "the transaction never arrived");
        std::thread::sleep(Duration::from_millis(20));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    holding.store(false, Ordering::SeqCst);

    assert!(
        logged.load(Ordering::SeqCst),
        "the log lacked the signed transaction"
    );
    let signed = wallet.signed();
    assert_eq!(signed.len(), 1);
    assert_eq!(wallet.events(), [(1, "signed".to_owned())]);
    assert_eq!(count(&anvil, &wallet.address, "latest"), 0);

    // The repeat takes the lock the killed process held, and sends the
    // same transaction.
    let call = wallet.send(&stub.url(), &to, "0.001", LONG, &[]);
    let data = call.data();
    assert_eq!(data["status"], "confirmed");
    assert_eq!(data["resumed"], true);
    assert_eq!(data["hash"], signed[0]["hash"]);
    assert_eq!(balance(&anvil, &to), MILLI);
    assert_eq!(count(&anvil, &wallet.address, "latest"), 1);
    assert_eq!(wallet.signed().len(), 1);
}

#[test]
fn node_took_the_payment_but_the_answer_was_lost_then_repeated_pays_once() {
    let anvil = Anvil::start(CHAIN, &["--no-mining"]);
    let wallet = Wallet::new("lost-answer");
    anvil.set_balance(&wallet.address, ETHER);
    let to = recipient(2);
    let node = anvil.url.clone();
    let stub = proxy(&anvil.url, move |request| {
        (request.method == SEND_RAW).then(|| {
            forward(&node, request);
            Reply::Close
        })
    });

    let first = wallet.send(&stub.url(), &to, "0.001", SHORT, &[]);
    let hash = first.data()["hash"].clone();
    assert_eq!(first.data()["status"], "unknown");
    assert!(warning_codes(&first.envelope).contains(&"STATUS_UNKNOWN".to_owned()));
    assert_eq!(count(&anvil, &wallet.address, "pending"), 1);

    let second = wallet.send(&stub.url(), &to, "0.001", SHORT, &[]);
    assert_eq!(second.data()["hash"], hash);
    assert_eq!(second.data()["resumed"], true);
    assert_eq!(wallet.signed().len(), 1);

    anvil.mine();
    let third = wallet.send(&stub.url(), &to, "0.001", LONG, &[]);
    assert_eq!(third.error()["code"], "DUPLICATE_PAYMENT");
    assert_eq!(third.error()["details"]["hash"], hash);
    assert!(warning(&third.envelope, "PREVIOUS_SEND_FINISHED").contains("confirmed"));
    assert_eq!(balance(&anvil, &to), MILLI);
    assert_eq!(count(&anvil, &wallet.address, "latest"), 1);
}

#[test]
fn replacement_after_the_base_fee_rose_pays_once() {
    let anvil = Anvil::start(CHAIN, &["--no-mining"]);
    let wallet = Wallet::new("base-fee-rose");
    anvil.set_balance(&wallet.address, ETHER);
    let to = recipient(3);

    let first = wallet.send(&anvil.url, &to, "0.001", SHORT, &[]);
    assert_eq!(first.data()["status"], "unknown");
    let first_hash = first.data()["hash"].as_str().unwrap().to_owned();
    // A block whose base fee is far above the first transaction leaves it
    // out.
    mine_with_base_fee(&anvil, 100 * GWEI);
    assert!(receipt(&anvil, &first_hash).is_null());

    let miner = background_miner(&anvil.url, 8);
    let second = wallet.send(&anvil.url, &to, "0.001", LONG, &[]);
    miner.join().unwrap();
    let data = second.data();
    assert_eq!(data["status"], "confirmed");
    assert_eq!(data["resumed"], true);
    assert_eq!(data["nonce"], 0);
    let second_hash = data["hash"].as_str().unwrap().to_owned();
    assert_ne!(second_hash, first_hash);

    let signed = wallet.signed();
    assert_eq!(signed.len(), 2);
    assert_eq!(signed[0]["id"], signed[1]["id"]);
    assert_eq!(signed[0]["nonce"], signed[1]["nonce"]);
    for field in ["max_fee", "tip"] {
        let (old, new) = (decimal(&signed[0][field]), decimal(&signed[1][field]));
        assert!(new * 10 >= old * 11 && new > old, "{field}: {old} -> {new}");
    }
    assert!(receipt(&anvil, &first_hash).is_null());
    assert_eq!(balance(&anvil, &to), MILLI);
    assert_eq!(count(&anvil, &wallet.address, "latest"), 1);

    // The status of the first hash is the status of its record: the
    // replacement went through.
    let call = run_command(
        command(["tx", &first_hash, "--chain", "31337", "--rpc", &anvil.url])
            .arg("--home")
            .arg(&wallet.home),
    );
    assert_eq!(call.data()["hash"], second_hash.as_str());
    assert_eq!(call.data()["requested_hash"], first_hash.as_str());
    assert_eq!(call.data()["status"], "confirmed");
}

#[test]
fn tx_of_a_replaced_payment_is_unavailable_while_the_replacement_gets_no_answer() {
    let anvil = Anvil::start(CHAIN, &["--no-mining"]);
    let wallet = Wallet::new("replacement-unanswered");
    anvil.set_balance(&wallet.address, ETHER);
    let to = recipient(40);

    let first = wallet.send(&anvil.url, &to, "0.001", SHORT, &[]);
    let first_hash = first.data()["hash"].as_str().unwrap().to_owned();
    mine_with_base_fee(&anvil, 100 * GWEI);
    let second = wallet.send(&anvil.url, &to, "0.001", SHORT, &[]);
    let second_hash = second.data()["hash"].as_str().unwrap().to_owned();
    assert_ne!(first_hash, second_hash);
    anvil.mine();
    assert!(receipt(&anvil, &first_hash).is_null());
    assert_eq!(receipt(&anvil, &second_hash)["status"], "0x1");

    // The endpoint answers null for the first hash and is rate limited on
    // the replacement, which is the one in a block.
    let asked = second_hash.clone();
    let limited = proxy(&anvil.url, move |request| {
        let receipt_of_replacement = request.method == "eth_getTransactionReceipt"
            && request.params[0]
                .as_str()
                .is_some_and(|hash| hash.eq_ignore_ascii_case(&asked));
        receipt_of_replacement.then(|| Reply::Http(429, "rate limited".to_owned(), Vec::new()))
    });
    let tx = |hash: &str, extra: &[&str]| {
        let mut process = command(["tx", hash, "--chain", "31337", "--rpc", &limited.url()]);
        process.args(extra).arg("--home").arg(&wallet.home);
        run_command(&mut process)
    };
    for (hash, extra) in [
        (&second_hash, &[][..]),
        (&first_hash, &[]),
        (&first_hash, &["--wait", "--timeout", "2"]),
    ] {
        let call = tx(hash, extra);
        assert_eq!(call.error()["code"], "RPC_UNAVAILABLE", "{extra:?}");
        assert_eq!(call.error()["retryable"], true);
    }

    // Control: with an answer for the replacement, the record is confirmed.
    let call = run_command(
        command(["tx", &first_hash, "--chain", "31337", "--rpc", &anvil.url])
            .arg("--home")
            .arg(&wallet.home),
    );
    assert_eq!(call.data()["status"], "confirmed");
    assert_eq!(call.data()["hash"], second_hash.as_str());
}

#[test]
fn original_included_after_its_replacement_is_confirmed_with_the_first_hash() {
    let anvil = Anvil::start(CHAIN, &["--no-mining"]);
    let wallet = Wallet::new("original-included");
    anvil.set_balance(&wallet.address, ETHER);
    let to = recipient(4);

    let first = wallet.send(&anvil.url, &to, "0.001", SHORT, &[]);
    let first_hash = first.data()["hash"].as_str().unwrap().to_owned();
    mine_with_base_fee(&anvil, 100 * GWEI);
    let second = wallet.send(&anvil.url, &to, "0.001", SHORT, &[]);
    let second_hash = second.data()["hash"].as_str().unwrap().to_owned();
    assert_ne!(first_hash, second_hash);

    // The node forgets the replacement, gets the first transaction again
    // and includes it.
    anvil.call("anvil_dropTransaction", json!([second_hash]));
    let raw = wallet.signed()[0]["raw"].clone();
    anvil.call(
        "anvil_setNextBlockBaseFeePerGas",
        json!([format!("{GWEI:#x}")]),
    );
    anvil.call(SEND_RAW, json!([raw]));
    anvil.mine();
    assert!(!receipt(&anvil, &first_hash).is_null());

    let third = wallet.send(&anvil.url, &to, "0.001", LONG, &[]);
    assert_eq!(third.error()["code"], "DUPLICATE_PAYMENT");
    assert_eq!(third.error()["details"]["hash"], first_hash.as_str());
    let finished = warning(&third.envelope, "PREVIOUS_SEND_FINISHED");
    assert!(
        finished.contains(&first_hash) && finished.contains("confirmed"),
        "{finished}"
    );
    let confirmed: Vec<Value> = wallet
        .lines()
        .into_iter()
        .filter(|line| line["event"] == "confirmed")
        .collect();
    assert_eq!(confirmed.len(), 1);
    assert_eq!(confirmed[0]["hash"], first_hash.as_str());
    assert!(receipt(&anvil, &second_hash).is_null());
    assert_eq!(balance(&anvil, &to), MILLI);
}

#[test]
fn open_payment_blocks_a_payment_with_other_parameters() {
    let anvil = Anvil::start(CHAIN, &["--no-mining"]);
    let wallet = Wallet::new("pending");
    anvil.set_balance(&wallet.address, ETHER);
    let stub = relay(&anvil.url);
    let (to, other) = (recipient(5), recipient(6));

    let first = wallet.send(&stub.url(), &to, "0.001", SHORT, &[]);
    let hash = first.data()["hash"].as_str().unwrap().to_owned();
    let open: [(u64, String); 2] = [(1, "signed".into()), (1, "accepted".into())];
    assert_eq!(wallet.events(), open);
    for (to, amount) in [(to.as_str(), "0.002"), (other.as_str(), "0.001")] {
        let call = wallet.send(&stub.url(), to, amount, SHORT, &[]);
        let error = call.error();
        assert_eq!(error["code"], "PREVIOUS_SEND_PENDING");
        assert_eq!(error["retryable"], true);
        assert_eq!(error["details"]["hash"], hash.as_str());
        assert_eq!(error["details"]["amount"]["units"], MILLI.to_string());
        assert_eq!(
            error["hint"],
            format!(
                "repeat that send, or wait: wallet-for-agents tx {hash} --chain eip155:{CHAIN} --wait"
            )
        );
        // The refusal adds nothing to the log.
        assert_eq!(wallet.events(), open);
    }
    assert_eq!(sends_received(&stub), 1);
    assert_eq!(count(&anvil, &wallet.address, "pending"), 1);

    // Once the first is in a block, the other payment goes.
    anvil.mine();
    anvil.call("evm_setAutomine", json!([true]));
    let call = wallet.send(&stub.url(), &other, "0.001", LONG, &[]);
    assert_eq!(call.data()["status"], "confirmed");
    assert_eq!(call.data()["nonce"], 1);
    assert!(warning_codes(&call.envelope).contains(&"PREVIOUS_SEND_FINISHED".to_owned()));
    assert_eq!(balance(&anvil, &to) + balance(&anvil, &other), 2 * MILLI);
    assert_eq!(
        wallet.events(),
        [
            (1, "signed".into()),
            (1, "accepted".into()),
            (1, "confirmed".into()),
            (2, "signed".into()),
            (2, "accepted".into()),
            (2, "confirmed".into())
        ]
    );
}

#[test]
fn repeat_of_a_done_payment_is_refused_unless_confirmed_with_its_hash() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("duplicate");
    anvil.set_balance(&wallet.address, ETHER);
    let to = recipient(7);

    // Each payment is one record in the log; a refusal adds nothing.
    let done = |id: u64| ["signed", "accepted", "confirmed"].map(|event| (id, event.to_owned()));
    let one = done(1).to_vec();
    let two = [done(1), done(2)].concat();

    let first = wallet.send(&anvil.url, &to, "0.001", LONG, &[]);
    let first_hash = first.data()["hash"].as_str().unwrap().to_owned();
    assert_eq!(wallet.events(), one);
    // The same amount written another way is the same payment.
    let repeat = wallet.send(&anvil.url, &to, "0.0010", LONG, &[]);
    let error = repeat.error();
    assert_eq!(error["code"], "DUPLICATE_PAYMENT");
    assert_eq!(error["details"]["hash"], first_hash.as_str());
    assert!(error["details"]["time"].as_str().unwrap().ends_with('Z'));
    assert_eq!(
        error["hint"],
        format!(
            "this payment is already done; if you were retrying, stop here. To pay again: \
             --confirm duplicate:{first_hash}"
        )
    );
    assert_eq!(balance(&anvil, &to), MILLI);
    assert_eq!(wallet.events(), one);

    let wrong = format!("duplicate:0x{}", "ab".repeat(32));
    let call = wallet.send(&anvil.url, &to, "0.001", LONG, &["--confirm", &wrong]);
    assert_eq!(call.error()["code"], "DUPLICATE_PAYMENT");
    assert_eq!(wallet.events(), one);
    // A case of another stop changes nothing; an unknown case is a usage
    // error.
    let call = wallet.send(
        &anvil.url,
        &to,
        "0.001",
        LONG,
        &["--confirm", "leave-tokens"],
    );
    assert_eq!(call.error()["code"], "DUPLICATE_PAYMENT");
    let call = wallet.send(&anvil.url, &to, "0.001", LONG, &["--confirm", "leave-all"]);
    assert_eq!(call.error()["code"], "USAGE");
    assert_eq!(balance(&anvil, &to), MILLI);
    assert_eq!(wallet.events(), one);

    let confirm = format!(
        "duplicate:{}",
        first_hash.to_uppercase().replace("0X", "0x")
    );
    let second = wallet.send(&anvil.url, &to, "0.001", LONG, &["--confirm", &confirm]);
    let second_hash = second.data()["hash"].as_str().unwrap().to_owned();
    assert_eq!(balance(&anvil, &to), 2 * MILLI);
    assert_eq!(wallet.events(), two);
    // The same confirmation again pays no third time.
    let again = wallet.send(&anvil.url, &to, "0.001", LONG, &["--confirm", &confirm]);
    assert_eq!(again.error()["code"], "DUPLICATE_PAYMENT");
    assert_eq!(again.error()["details"]["hash"], second_hash.as_str());
    assert_eq!(balance(&anvil, &to), 2 * MILLI);
    assert_eq!(wallet.events(), two);
}

#[test]
fn final_refusal_then_top_up_and_repeat_pays_with_the_same_nonce() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("refused");
    anvil.set_balance(&wallet.address, ETHER / 10);
    let to = recipient(8);
    let refuse = Arc::new(AtomicBool::new(true));
    let stub = {
        let refuse = refuse.clone();
        proxy(&anvil.url, move |request| {
            (request.method == SEND_RAW && refuse.load(Ordering::SeqCst))
                .then(|| Reply::Error(-32000, REFUSAL.to_owned()))
        })
    };

    let first = wallet.send(&stub.url(), &to, "0.001", LONG, &[]);
    let error = first.error();
    assert_eq!(error["code"], "SEND_REJECTED");
    let hash = error["details"]["hash"].as_str().unwrap().to_owned();
    let refusals = error["details"]["refusals"].as_array().unwrap();
    assert_eq!(refusals.len(), 1);
    assert_eq!(refusals[0]["host"], "http://127.0.0.1");
    assert_eq!(refusals[0]["message"], REFUSAL);
    assert_eq!(
        error["hint"],
        format!(
            "fix the cause and repeat the same command: it cannot pay twice. Before paying \
             another way check: wallet-for-agents tx {hash} --chain eip155:{CHAIN}"
        )
    );
    assert_eq!(
        wallet.events(),
        [(1, "signed".into()), (1, "rejected".into())]
    );

    anvil.set_balance(&wallet.address, ETHER);
    refuse.store(false, Ordering::SeqCst);
    let second = wallet.send(&stub.url(), &to, "0.001", LONG, &[]);
    assert_eq!(second.data()["status"], "confirmed");
    assert_eq!(second.data()["nonce"], 0);
    assert_ne!(second.data()["hash"], hash.as_str());
    let third = wallet.send(&stub.url(), &to, "0.002", LONG, &[]);
    assert_eq!(third.data()["nonce"], 1);
    assert_eq!(balance(&anvil, &to), 3 * MILLI);
}

#[test]
fn refusal_from_an_endpoint_that_passed_the_payment_on_is_settled_by_its_receipt() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("false-refusal");
    anvil.set_balance(&wallet.address, ETHER);
    let to = recipient(9);
    let refuse = Arc::new(AtomicBool::new(true));
    let stub = forwarding_refuser(&anvil.url, &refuse);

    let first = wallet.send(&stub.url(), &to, "0.001", LONG, &[]);
    assert_eq!(first.error()["code"], "SEND_REJECTED");
    let hash = first.error()["details"]["hash"]
        .as_str()
        .unwrap()
        .to_owned();
    // The node took the transaction; its block follows the answer.
    assert!(
        !anvil.mined_receipt(&hash).is_null(),
        "the node has no receipt of {hash}"
    );

    let second = wallet.send(&stub.url(), &to, "0.001", LONG, &[]);
    assert_eq!(second.error()["code"], "DUPLICATE_PAYMENT");
    assert_eq!(second.error()["details"]["hash"], hash.as_str());
    assert!(warning_codes(&second.envelope).contains(&"PREVIOUS_SEND_FINISHED".to_owned()));
    assert_eq!(
        wallet.events(),
        [
            (1, "signed".into()),
            (1, "rejected".into()),
            (1, "confirmed".into())
        ]
    );
    assert_eq!(balance(&anvil, &to), MILLI);
}

#[test]
fn nonce_used_without_a_visible_receipt_stops_every_send_until_the_receipt_shows() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("hidden-receipt");
    anvil.set_balance(&wallet.address, ETHER);
    let to = recipient(10);
    let hide = Arc::new(AtomicBool::new(true));
    let node = anvil.url.clone();
    let stub = {
        let hide = hide.clone();
        proxy(&anvil.url, move |request| match request.method.as_str() {
            SEND_RAW => {
                forward(&node, request);
                Some(Reply::Error(-32000, REFUSAL.to_owned()))
            }
            "eth_getTransactionReceipt" if hide.load(Ordering::SeqCst) => {
                Some(Reply::Result(Value::Null))
            }
            _ => None,
        })
    };

    let first = wallet.send(&stub.url(), &to, "0.001", LONG, &[]);
    assert_eq!(first.error()["code"], "SEND_REJECTED");
    let hash = first.error()["details"]["hash"]
        .as_str()
        .unwrap()
        .to_owned();
    // The node took the transaction; its block follows the answer.
    assert!(
        !anvil.mined_receipt(&hash).is_null(),
        "the node has no receipt of {hash}"
    );
    assert_eq!(count(&anvil, &wallet.address, "latest"), 1);

    let log = wallet.log().display().to_string();
    for amount in ["0.001", "0.002"] {
        let call = wallet.send(&stub.url(), &to, amount, LONG, &[]);
        let error = call.error();
        assert_eq!(error["code"], "PREVIOUS_SEND_UNRESOLVED");
        assert_eq!(error["details"]["hashes"], json!([hash]));
        assert_eq!(error["details"]["file"], log.as_str());
        assert_eq!(
            error["hint"],
            format!(
                "look up the hashes in a block explorer. If one is there, the payment went \
                 through: repeat with --rpc of an endpoint that shows its receipt. If none is \
                 there, move {log} away and repeat. Without this file the wallet cannot \
                 recognize earlier payments"
            )
        );
    }
    assert_eq!(wallet.signed().len(), 1);

    hide.store(false, Ordering::SeqCst);
    let last = wallet.send(&stub.url(), &to, "0.001", LONG, &[]);
    assert_eq!(last.error()["code"], "DUPLICATE_PAYMENT");
    assert_eq!(balance(&anvil, &to), MILLI);
    assert_eq!(wallet.signed().len(), 1);
}

#[test]
fn reverted_payment_fails_and_a_repeat_is_not_a_duplicate() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("reverted");
    anvil.set_balance(&wallet.address, ETHER);
    let to = recipient(11);
    // After the estimate, the recipient becomes a contract that refuses
    // the payment.
    let revert = Arc::new(AtomicBool::new(true));
    let stub = {
        let revert = revert.clone();
        let (node, to) = (anvil.url.clone(), to.clone());
        proxy(&anvil.url, move |request| {
            if request.method == SEND_RAW && revert.load(Ordering::SeqCst) {
                let code = format!("0x{}", ANSWERING_CONTRACT.trim());
                node::call(&node, "anvil_setCode", json!([to, code]));
            }
            None
        })
    };

    let first = wallet.send(&stub.url(), &to, "0.001", LONG, &[]);
    let error = first.error();
    assert_eq!(error["code"], "TX_FAILED");
    let hash = error["details"]["hash"].as_str().unwrap().to_owned();
    assert_eq!(error["details"]["failure"], "reverted");
    assert_ne!(error["details"]["fee"]["units"], "0");
    assert_eq!(quantity(&receipt(&anvil, &hash)["status"]), 0);
    assert!(wallet.events().contains(&(1, "failed".into())));

    revert.store(false, Ordering::SeqCst);
    anvil.call("anvil_setCode", json!([to, "0x"]));
    let second = wallet.send(&stub.url(), &to, "0.001", LONG, &[]);
    assert_eq!(second.data()["status"], "confirmed");
    assert_eq!(second.data()["nonce"], 1);
    assert_eq!(balance(&anvil, &to), MILLI);
}

#[test]
fn repeat_while_the_node_makes_no_blocks_replaces_with_the_same_nonce() {
    let anvil = Anvil::start(CHAIN, &["--no-mining"]);
    let wallet = Wallet::new("no-blocks");
    anvil.set_balance(&wallet.address, ETHER);
    let to = recipient(12);
    let refuse = Arc::new(AtomicBool::new(true));
    let stub = forwarding_refuser(&anvil.url, &refuse);

    let first = wallet.send(&stub.url(), &to, "0.001", LONG, &[]);
    assert_eq!(first.error()["code"], "SEND_REJECTED");
    let first_hash = first.error()["details"]["hash"]
        .as_str()
        .unwrap()
        .to_owned();
    // The node holds the first transaction in its pool: the counts differ.
    assert_eq!(count(&anvil, &wallet.address, "latest"), 0);
    assert_eq!(count(&anvil, &wallet.address, "pending"), 1);

    refuse.store(false, Ordering::SeqCst);
    let second = wallet.send(&stub.url(), &to, "0.001", SHORT, &[]);
    assert_eq!(second.data()["nonce"], 0);
    assert_eq!(second.data()["status"], "unknown");
    let second_hash = second.data()["hash"].as_str().unwrap().to_owned();
    let signed = wallet.signed();
    assert_eq!(signed.len(), 2);
    for field in ["max_fee", "tip"] {
        let (old, new) = (decimal(&signed[0][field]), decimal(&signed[1][field]));
        assert!(new * 10 >= old * 11 && new > old, "{field}: {old} -> {new}");
    }

    anvil.mine();
    assert!(!receipt(&anvil, &second_hash).is_null());
    assert!(receipt(&anvil, &first_hash).is_null());
    assert_eq!(count(&anvil, &wallet.address, "latest"), 1);
    let third = wallet.send(&stub.url(), &to, "0.001", LONG, &[]);
    assert_eq!(third.error()["code"], "DUPLICATE_PAYMENT");
    assert_eq!(balance(&anvil, &to), MILLI);
}

/// The first transaction of a nonce goes into a block while a repeat waits
/// for its own: with `same` the repeat asks for the same payment.
fn first_transaction_included_while_the_repeat_waits(same: bool) {
    let anvil = Anvil::start(CHAIN, &["--no-mining"]);
    let wallet = Wallet::new("included-while-waiting");
    anvil.set_balance(&wallet.address, ETHER);
    let to = recipient(13);
    // The first transaction reaches the node, which answers with a
    // refusal; the second is said to be known but never reaches it, and a
    // block follows a second later.
    let sent = Arc::new(AtomicU8::new(0));
    let node = anvil.url.clone();
    let stub = {
        let sent = sent.clone();
        proxy(&anvil.url, move |request| {
            if request.method != SEND_RAW {
                return None;
            }
            match sent.fetch_add(1, Ordering::SeqCst) {
                0 => {
                    forward(&node, request);
                    return Some(Reply::Error(-32000, REFUSAL.to_owned()));
                }
                1 => {}
                _ => return None,
            }
            let node = node.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(1));
                node::call(&node, "evm_mine", json!([]));
            });
            Some(Reply::Error(-32000, "already known".to_owned()))
        })
    };

    let first = wallet.send(&stub.url(), &to, "0.001", LONG, &[]);
    let first_hash = first.error()["details"]["hash"]
        .as_str()
        .unwrap()
        .to_owned();
    let amount = if same { "0.001" } else { "0.002" };
    let second = wallet.send(&stub.url(), &to, amount, LONG, &[]);
    let data = second.data();
    assert_eq!(data["nonce"], 0);
    if same {
        assert_eq!(data["status"], "confirmed");
        assert_eq!(data["hash"], first_hash.as_str());
    } else {
        assert_eq!(data["status"], "unknown");
        assert!(warning_codes(&second.envelope).contains(&"STATUS_UNKNOWN".to_owned()));
    }
    let events = wallet.events();
    assert!(events.contains(&(1, "confirmed".into())), "{events:?}");
    assert!(events.contains(&(2, "displaced".into())), "{events:?}");
    assert_eq!(balance(&anvil, &to), MILLI);

    if !same {
        // The repeat of the other payment sends it with the next nonce.
        anvil.call("evm_setAutomine", json!([true]));
        let third = wallet.send(&stub.url(), &to, amount, LONG, &[]);
        assert_eq!(third.data()["nonce"], 1);
        assert_eq!(third.data()["status"], "confirmed");
        assert_eq!(balance(&anvil, &to), 3 * MILLI);
    }
}

#[test]
fn first_transaction_included_while_the_repeat_waits_answers_with_its_receipt() {
    first_transaction_included_while_the_repeat_waits(true);
}

#[test]
fn first_transaction_included_while_another_payment_waits_leaves_that_payment_for_a_repeat() {
    first_transaction_included_while_the_repeat_waits(false);
}

#[test]
fn refusal_by_one_endpoint_and_silence_of_another_leave_the_payment_open() {
    let anvil = Anvil::start(CHAIN, &["--no-mining"]);
    let wallet = Wallet::new("refused-and-silent");
    anvil.set_balance(&wallet.address, ETHER);
    let to = recipient(14);
    let refusing = proxy(&anvil.url, |request| {
        (request.method == SEND_RAW).then(|| Reply::Error(-32000, REFUSAL.to_owned()))
    });
    let node = anvil.url.clone();
    let silent = proxy(&anvil.url, move |request| {
        (request.method == SEND_RAW).then(|| {
            forward(&node, request);
            Reply::Close
        })
    });
    let endpoints = [refusing.url(), silent.url()];

    let first = wallet.library(&endpoints, false, &to, MILLI, MEDIUM);
    assert_eq!(first["ok"], true, "{first}");
    assert_eq!(first["data"]["status"], "unknown");
    let text = warning(&first, "STATUS_UNKNOWN");
    assert!(
        text.contains(&format!("refused by: http://127.0.0.1 ({REFUSAL})")),
        "{text}"
    );
    assert!(
        text.contains("; no answer from: http://127.0.0.1"),
        "{text}"
    );
    assert_eq!(wallet.events(), [(1, "signed".into())]);

    let other = wallet.library(&endpoints, false, &to, 2 * MILLI, SHORT);
    assert_eq!(code(&other), "PREVIOUS_SEND_PENDING");

    anvil.mine();
    let again = wallet.library(&endpoints, false, &to, MILLI, LONG);
    assert_eq!(code(&again), "DUPLICATE_PAYMENT");
    assert_eq!(balance(&anvil, &to), MILLI);
}

// Displacement: a transaction outside the log took the nonce of an open
// payment.

/// An open payment with nonce 0 whose transaction never reached the node,
/// and a transaction outside the log with the same nonce in a block.
/// Returns the intermediary, which lets transactions through once `pass`
/// is set.
fn open_payment_and_a_transaction_outside_the_log(
    anvil: &Anvil,
    wallet: &Wallet,
    to: &str,
    through_binary: bool,
) -> (Stub, Arc<AtomicBool>) {
    anvil.set_balance(&wallet.address, ETHER);
    let pass = Arc::new(AtomicBool::new(false));
    let stub = {
        let pass = pass.clone();
        proxy(&anvil.url, move |request| {
            (request.method == SEND_RAW && !pass.load(Ordering::SeqCst)).then_some(Reply::Close)
        })
    };
    let first = if through_binary {
        wallet.send(&stub.url(), to, "0.001", SHORT, &[]).envelope
    } else {
        wallet.library(&[stub.url()], true, to, MILLI, SHORT)
    };
    assert_eq!(first["data"]["status"], "unknown", "{first}");
    anvil.call("anvil_impersonateAccount", json!([wallet.address]));
    let outside =
        json!({"from": wallet.address, "to": recipient(99), "value": "0x5", "nonce": "0x0"});
    anvil.send_transaction(outside);
    assert_eq!(count(anvil, &wallet.address, "latest"), 1);
    assert_eq!(count(anvil, &wallet.address, "finalized"), 0);
    (stub, pass)
}

#[test]
fn transaction_outside_the_log_displaces_an_open_payment_only_once_final() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("displaced");
    let to = recipient(20);
    let (stub, pass) = open_payment_and_a_transaction_outside_the_log(&anvil, &wallet, &to, false);
    let endpoints = [stub.url()];

    // Before the block is final, the repeat only waits.
    let waiting = wallet.library(&endpoints, true, &to, MILLI, SHORT);
    assert_eq!(waiting["data"]["status"], "unknown", "{waiting}");
    assert_eq!(wallet.signed().len(), 1);
    assert_eq!(sends_received(&stub), 1);

    mine_blocks(&anvil, 64);
    assert_eq!(count(&anvil, &wallet.address, "finalized"), 1);
    pass.store(true, Ordering::SeqCst);
    let paid = wallet.library(&endpoints, true, &to, MILLI, LONG);
    assert_eq!(paid["data"]["status"], "confirmed", "{paid}");
    assert_eq!(paid["data"]["nonce"], 1);
    assert!(warning(&paid, "PREVIOUS_SEND_FINISHED").contains("displaced"));
    let events = wallet.events();
    assert!(events.contains(&(1, "displaced".into())), "{events:?}");
    assert!(events.contains(&(2, "confirmed".into())), "{events:?}");
    assert_eq!(balance(&anvil, &to), MILLI);
}

#[test]
fn displacement_needs_both_answers_from_the_same_endpoint() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("split-answers");
    let to = recipient(21);
    let (stub, _pass) = open_payment_and_a_transaction_outside_the_log(&anvil, &wallet, &to, false);
    mine_blocks(&anvil, 64);
    // One endpoint gives only the final count, the other only the answers
    // `null` about the hashes.
    let counting = proxy(&anvil.url, |request| {
        (request.method == "eth_getTransactionReceipt")
            .then(|| Reply::Error(-32000, "unavailable".to_owned()))
    });
    let answering = proxy(&anvil.url, |request| {
        (request.method == "eth_getTransactionCount" && request.params[1] == "finalized")
            .then(|| Reply::Error(-32000, "unavailable".to_owned()))
    });

    let call = wallet.library(
        &[counting.url(), answering.url()],
        true,
        &to,
        2 * MILLI,
        LONG,
    );
    assert_eq!(code(&call), "PREVIOUS_SEND_UNRESOLVED", "{call}");
    assert_eq!(wallet.signed().len(), 1);
    assert_eq!(sends_received(&counting) + sends_received(&answering), 0);

    // Control: an endpoint that gives both answers proves it.
    let call = wallet.library(&[counting.url(), stub.url()], true, &to, 2 * MILLI, LONG);
    assert_eq!(call["data"]["status"], "confirmed", "{call}");
    assert!(wallet.events().contains(&(1, "displaced".into())));
}

#[test]
fn signature_older_than_a_day_proves_no_displacement() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("old-signature");
    let to = recipient(22);
    let (stub, _pass) = open_payment_and_a_transaction_outside_the_log(&anvil, &wallet, &to, false);
    mine_blocks(&anvil, 64);
    age_log(&wallet.log(), 25 * 60 * 60);

    for units in [MILLI, 2 * MILLI] {
        let call = wallet.library(&[stub.url()], true, &to, units, LONG);
        assert_eq!(code(&call), "PREVIOUS_SEND_UNRESOLVED", "{call}");
        assert!(
            call["error"]["hint"]
                .as_str()
                .unwrap()
                .starts_with("look up the hashes in a block explorer")
        );
    }
    assert_eq!(wallet.signed().len(), 1);
    assert!(
        !wallet
            .events()
            .iter()
            .any(|(_, event)| event == "displaced")
    );
}

#[test]
fn nonce_ahead_of_a_lagging_receipt_keeps_the_payment_open() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("lagging-receipt");
    anvil.set_balance(&wallet.address, ETHER);
    let to = recipient(23);
    let hide = Arc::new(AtomicBool::new(true));
    let stub = {
        let hide = hide.clone();
        proxy(&anvil.url, move |request| {
            (request.method == "eth_getTransactionReceipt" && hide.load(Ordering::SeqCst))
                .then_some(Reply::Result(Value::Null))
        })
    };
    let endpoints = [stub.url()];

    let first = wallet.library(&endpoints, true, &to, MILLI, SHORT);
    assert_eq!(first["data"]["status"], "unknown", "{first}");
    assert_eq!(count(&anvil, &wallet.address, "latest"), 1);
    let repeat = wallet.library(&endpoints, true, &to, MILLI, SHORT);
    assert_eq!(repeat["data"]["status"], "unknown", "{repeat}");
    let other = wallet.library(&endpoints, true, &to, 2 * MILLI, SHORT);
    assert_eq!(code(&other), "PREVIOUS_SEND_UNRESOLVED", "{other}");
    assert_eq!(
        other["error"]["hint"],
        "the previous payment may have gone through; repeat this command in 30 minutes and \
         do not pay another way before that"
    );
    assert_eq!(wallet.signed().len(), 1);
    assert_eq!(sends_received(&stub), 1);

    hide.store(false, Ordering::SeqCst);
    let last = wallet.library(&endpoints, true, &to, MILLI, LONG);
    assert_eq!(code(&last), "DUPLICATE_PAYMENT", "{last}");
    assert_eq!(balance(&anvil, &to), MILLI);
}

#[test]
fn endpoint_given_by_flag_never_proves_displacement() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("flag-endpoint");
    let to = recipient(24);
    let (stub, pass) = open_payment_and_a_transaction_outside_the_log(&anvil, &wallet, &to, true);
    mine_blocks(&anvil, 64);
    pass.store(true, Ordering::SeqCst);
    let log = wallet.log().display().to_string();
    for amount in ["0.001", "0.002"] {
        let call = wallet.send(&stub.url(), &to, amount, LONG, &[]);
        assert_eq!(call.error()["code"], "PREVIOUS_SEND_UNRESOLVED");
        assert!(
            call.error()["hint"]
                .as_str()
                .unwrap()
                .contains(&format!("move {log} away"))
        );
    }
    assert_eq!(wallet.signed().len(), 1);
    assert_eq!(sends_received(&stub), 1);
}

#[test]
fn only_an_answer_null_counts_as_no_receipt() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("only-null");
    let to = recipient(25);
    let (_stub, _pass) =
        open_payment_and_a_transaction_outside_the_log(&anvil, &wallet, &to, false);
    mine_blocks(&anvil, 64);
    // 0: HTTP 403; 1: a JSON-RPC error; 2: a closed connection; 3: the
    // answer of the node, which is null.
    let mode = Arc::new(AtomicU8::new(0));
    let stub = {
        let mode = mode.clone();
        proxy(&anvil.url, move |request| {
            if request.method != "eth_getTransactionReceipt" {
                return None;
            }
            match mode.load(Ordering::SeqCst) {
                0 => Some(Reply::Http(403, "forbidden".to_owned(), Vec::new())),
                1 => Some(Reply::Error(-32000, "unavailable".to_owned())),
                2 => Some(Reply::Close),
                _ => None,
            }
        })
    };
    for answer in 0..3 {
        mode.store(answer, Ordering::SeqCst);
        let call = wallet.library(&[stub.url()], true, &to, 2 * MILLI, LONG);
        assert_eq!(
            code(&call),
            "PREVIOUS_SEND_UNRESOLVED",
            "answer {answer}: {call}"
        );
    }
    assert_eq!(wallet.signed().len(), 1);
    mode.store(3, Ordering::SeqCst);
    let call = wallet.library(&[stub.url()], true, &to, 2 * MILLI, LONG);
    assert_eq!(call["data"]["status"], "confirmed", "{call}");
}

// The lock and the log.

#[test]
fn parallel_sends_take_turns_and_use_two_nonces() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("parallel");
    anvil.set_balance(&wallet.address, ETHER);
    let to = recipient(30);
    // A slow answer about the nonce widens the window in which two calls
    // without a lock would both take nonce 0.
    let stub = proxy(&anvil.url, |request| {
        if request.method == "eth_getTransactionCount" {
            std::thread::sleep(Duration::from_millis(700));
        }
        None
    });
    let chain = CHAIN.to_string();
    let url = stub.url();
    let children: Vec<_> = ["0.001", "0.002"]
        .into_iter()
        .map(|amount| {
            command([
                "send",
                "--chain",
                &chain,
                "--rpc",
                &url,
                "--to",
                &to,
                "--amount",
                amount,
                "--timeout",
                "60",
            ])
            .arg("--home")
            .arg(&wallet.home)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
        })
        .collect();
    let mut nonces: Vec<u64> = children
        .into_iter()
        .map(|child| {
            let call = check_output(child.wait_with_output().unwrap());
            assert_eq!(call.data()["status"], "confirmed");
            call.data()["nonce"].as_u64().unwrap()
        })
        .collect();
    nonces.sort_unstable();
    assert_eq!(nonces, [0, 1]);
    assert_eq!(balance(&anvil, &to), 3 * MILLI);
}

#[test]
fn held_lock_ends_the_call_with_busy_after_its_timeout_and_sends_nothing() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("busy");
    anvil.set_balance(&wallet.address, ETHER);
    let stub = relay(&anvil.url);
    let to = recipient(31);
    fs::create_dir_all(wallet.home.join("sends")).unwrap();
    let lock = File::create(wallet.lock()).unwrap();
    lock.lock().unwrap();

    let started = Instant::now();
    let call = wallet.send(&stub.url(), &to, "0.001", 2, &[]);
    assert!(started.elapsed() >= Duration::from_secs(2));
    assert_eq!(call.error()["code"], "BUSY");
    assert_eq!(call.error()["retryable"], true);
    assert!(stub.requests().is_empty(), "{:?}", stub.methods());

    lock.unlock().unwrap();
    let call = wallet.send(&stub.url(), &to, "0.001", LONG, &[]);
    assert_eq!(call.data()["status"], "confirmed");
}

#[test]
fn unwritable_data_directory_or_log_sends_nothing() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("unwritable");
    anvil.set_balance(&wallet.address, ETHER);
    let stub = relay(&anvil.url);
    let to = recipient(32);

    set_mode(&wallet.home, 0o500);
    let call = wallet.send(&stub.url(), &to, "0.001", LONG, &[]);
    set_mode(&wallet.home, 0o700);
    assert_eq!(call.error()["code"], "IO_ERROR");
    assert_eq!(sends_received(&stub), 0);

    let call = wallet.send(&stub.url(), &to, "0.001", LONG, &[]);
    assert_eq!(call.data()["status"], "confirmed");
    let before = fs::read(wallet.log()).unwrap();
    set_mode(&wallet.log(), 0o400);
    let call = wallet.send(&stub.url(), &to, "0.002", LONG, &[]);
    set_mode(&wallet.log(), 0o600);
    assert_eq!(call.error()["code"], "IO_ERROR");
    assert!(call.error()["details"]["hash"].is_string());
    assert_eq!(sends_received(&stub), 1);
    assert_eq!(fs::read(wallet.log()).unwrap(), before);
    assert_eq!(balance(&anvil, &to), MILLI);
}

#[test]
fn log_files_are_private() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("private-log");
    anvil.set_balance(&wallet.address, ETHER);
    let call = wallet.send(&anvil.url, &recipient(33), "0.001", LONG, &[]);
    assert_eq!(call.data()["status"], "confirmed");
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&wallet.home.join("sends")), 0o700);
    assert_eq!(mode(&wallet.log()), 0o600);
    assert_eq!(mode(&wallet.lock()), 0o600);
    let lines = wallet.lines();
    let signed = &lines[0];
    for key in [
        "v",
        "time",
        "id",
        "event",
        "nonce",
        "hash",
        "to",
        "asset",
        "amount",
        "units",
        "gas_limit",
        "max_fee",
        "tip",
        "raw",
    ] {
        assert!(signed.get(key).is_some(), "{key}: {signed}");
    }
    assert_eq!(signed["asset"], "native");
    assert_eq!(signed["amount"], MILLI.to_string());
    assert_eq!(lines.last().unwrap()["event"], "confirmed");
    assert!(lines.last().unwrap()["block"].is_u64());
}

#[test]
fn torn_last_line_is_dropped_and_cut_before_the_next_send() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("torn");
    anvil.set_balance(&wallet.address, ETHER);
    let to = recipient(34);
    wallet.send(&anvil.url, &to, "0.001", LONG, &[]).data();
    let mut text = fs::read_to_string(wallet.log()).unwrap();
    text.push_str("{\"v\":1,\"time\":\"2026");
    fs::write(wallet.log(), &text).unwrap();

    let call = wallet.send(&anvil.url, &to, "0.002", LONG, &[]);
    assert_eq!(call.data()["status"], "confirmed");
    let text = fs::read_to_string(wallet.log()).unwrap();
    assert!(text.ends_with('\n'));
    assert!(!text.contains("\"time\":\"2026{"));
    assert_eq!(wallet.lines().len(), 6);
    assert_eq!(balance(&anvil, &to), 3 * MILLI);
}

#[test]
fn unreadable_line_or_newer_format_stops_before_signing() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("unreadable");
    anvil.set_balance(&wallet.address, ETHER);
    let stub = relay(&anvil.url);
    let to = recipient(35);
    wallet.send(&stub.url(), &to, "0.001", LONG, &[]).data();
    let good = fs::read_to_string(wallet.log()).unwrap();
    let lines: Vec<&str> = good.lines().collect();
    let mut newer: Value = serde_json::from_str(lines[2]).unwrap();
    newer["v"] = json!(2);
    let broken_middle = format!("{}\nnot a line\n{}\n", lines[0], lines[2]);
    let newer_version = format!("{good}{newer}\n");
    let file = wallet.log().display().to_string();
    for (text, line) in [(broken_middle, 2), (newer_version, 4)] {
        fs::write(wallet.log(), &text).unwrap();
        let call = wallet.send(&stub.url(), &to, "0.002", LONG, &[]);
        let error = call.error();
        assert_eq!(error["code"], "LOG_UNREADABLE");
        assert_eq!(error["details"]["file"], file.as_str());
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains(&format!("line {line}"))
        );
        assert_eq!(
            error["hint"],
            format!(
                "compare the recent transactions of {} in a block explorer with the payments \
                 you meant to make; then move {file} away and repeat. Without this file the \
                 wallet cannot recognize earlier payments",
                wallet.address
            )
        );
        assert_eq!(fs::read_to_string(wallet.log()).unwrap(), text);
    }
    assert_eq!(sends_received(&stub), 1);
}

#[test]
fn repeat_with_the_network_down_reports_the_hash_of_the_open_payment() {
    let anvil = Anvil::start(CHAIN, &["--no-mining"]);
    let wallet = Wallet::new("network-down");
    anvil.set_balance(&wallet.address, ETHER);
    let to = recipient(36);
    let first = wallet.send(&anvil.url, &to, "0.001", SHORT, &[]);
    let hash = first.data()["hash"].clone();
    let call = wallet.send(&closed_url(), &to, "0.001", SHORT, &[]);
    assert_eq!(call.error()["code"], "RPC_UNAVAILABLE");
    assert_eq!(call.error()["details"]["hash"], hash);
}

#[test]
fn open_payment_after_an_identical_done_one_is_continued_without_confirmation() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("continued");
    anvil.set_balance(&wallet.address, ETHER);
    let to = recipient(37);
    let first = wallet.send(&anvil.url, &to, "0.001", LONG, &[]);
    let first_hash = first.data()["hash"].as_str().unwrap().to_owned();
    anvil.call("evm_setAutomine", json!([false]));
    let confirm = format!("duplicate:{first_hash}");
    let second = wallet.send(&anvil.url, &to, "0.001", SHORT, &["--confirm", &confirm]);
    let second_hash = second.data()["hash"].clone();
    let third = wallet.send(&anvil.url, &to, "0.001", SHORT, &[]);
    assert_eq!(third.data()["resumed"], true);
    assert_eq!(third.data()["hash"], second_hash);
    anvil.mine();
    assert_eq!(balance(&anvil, &to), 2 * MILLI);
}

#[test]
fn user_sends_checks_the_hash_and_repeats_without_paying_twice() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("user-path");
    anvil.set_balance(&wallet.address, ETHER);
    let to = recipient(38);
    let paid = wallet.send(&anvil.url, &to, "0.001", LONG, &[]);
    let data = paid.data();
    assert_eq!(data["status"], "confirmed");
    assert_eq!(data["from"], wallet.address.as_str());
    assert_eq!(data["sent"]["units"], MILLI.to_string());
    assert_eq!(data["resumed"], false);
    assert!(data["confirmations"].as_u64().unwrap() >= 1);
    let fee = decimal(&data["fee"]["units"]);
    let hash = data["hash"].as_str().unwrap().to_owned();
    let tx_receipt = receipt(&anvil, &hash);
    assert_eq!(
        fee,
        quantity(&tx_receipt["gasUsed"]) * quantity(&tx_receipt["effectiveGasPrice"])
    );

    let status = run_command(
        command(["tx", &hash, "--chain", "31337", "--rpc", &anvil.url])
            .arg("--home")
            .arg(&wallet.home),
    );
    assert_eq!(status.data()["status"], "confirmed");
    assert_eq!(status.data()["hash"], hash.as_str());

    let repeat = wallet.send(&anvil.url, &to, "0.001", LONG, &[]);
    assert_eq!(repeat.error()["code"], "DUPLICATE_PAYMENT");
    assert_eq!(balance(&anvil, &to), MILLI);
}

// Checks before a signature.

#[test]
fn checks_before_signing_refuse_with_the_exact_shortfall() {
    // Chain 1, so that the answers name the coin and the chain.
    let anvil = Anvil::start(1, &[]);
    let wallet = Wallet::new("checks");
    let stub = relay(&anvil.url);
    let to = recipient(40);
    let send = |to: &str, extra: &[&str]| {
        let mut process = command([
            "send",
            "--chain",
            "ethereum",
            "--rpc",
            &stub.url(),
            "--to",
            to,
            "--amount",
            "0.001",
            "--timeout",
            "30",
        ]);
        process.args(extra).arg("--home").arg(&wallet.home);
        run_command(&mut process)
    };

    let zero = send("0x0000000000000000000000000000000000000000", &[]);
    assert_eq!(zero.error()["code"], "FORBIDDEN_RECIPIENT");

    let tip = quantity(&anvil.call("eth_maxPriorityFeePerGas", json!([])));
    let reserve = 21_000 * (2 * base_fee(&anvil) + tip);
    let empty = send(&to, &[]);
    let error = empty.error();
    assert_eq!(error["code"], "INSUFFICIENT_FUNDS");
    assert_eq!(
        error["details"]["fee_reserve"]["units"],
        reserve.to_string()
    );
    assert_eq!(
        error["details"]["missing"]["units"],
        (MILLI + reserve).to_string()
    );
    let missing = error["details"]["missing"]["amount"].as_str().unwrap();
    assert_eq!(
        error["hint"],
        format!(
            "send at least {missing} ETH on ethereum to {}",
            wallet.address
        )
    );

    anvil.set_balance(&wallet.address, MILLI + reserve - 1);
    let short = send(&to, &["--dry-run"]);
    assert_eq!(short.error()["code"], "INSUFFICIENT_GAS");
    assert_eq!(short.error()["details"]["missing"]["units"], "1");
    assert_eq!(
        short.error()["details"]["fee_reserve"]["units"],
        reserve.to_string()
    );

    anvil.set_balance(&wallet.address, MILLI + reserve);
    let exact = send(&to, &[]);
    assert_eq!(exact.data()["status"], "confirmed");
    assert_eq!(sends_received(&stub), 1);

    // A recipient that refuses the payment in the estimate.
    let contract = recipient(41);
    anvil.install_answering_contract(&contract);
    anvil.set_balance(&wallet.address, ETHER);
    let refused = send(&contract, &[]);
    assert_eq!(refused.error()["code"], "TRANSFER_WOULD_FAIL");
    assert!(refused.error()["details"]["reason"].is_string());
    assert_eq!(sends_received(&stub), 1);
}

#[test]
fn dry_run_signs_sends_and_writes_nothing() {
    let anvil = Anvil::start(CHAIN, &["--no-mining"]);
    let stub = relay(&anvil.url);
    let to = recipient(42);

    // No data directory at all: the key comes from the variable.
    let scratch = Scratch::new("dry-run-nothing");
    let home = scratch.home("none");
    let chain = CHAIN.to_string();
    let url = stub.url();
    let call = run_command(
        command([
            "send",
            "--chain",
            &chain,
            "--rpc",
            &url,
            "--to",
            &to,
            "--amount",
            "0.001",
            "--dry-run",
        ])
        .arg("--home")
        .arg(&home)
        .env("WALLET_FOR_AGENTS_KEY", DEV_KEY),
    );
    let data = call.data();
    assert_eq!(data["dry_run"], true);
    assert_eq!(data["action"], "new");
    assert_eq!(data["gas_limit"], 21_000);
    assert_eq!(data["nonce"], 0);
    assert_eq!(data["sent"]["units"], MILLI.to_string());
    assert_ne!(data["fee_reserve"]["units"], "0");
    assert!(!home.exists());

    // An open payment: a dry run continues it, or would replace it.
    let wallet = Wallet::new("dry-run");
    anvil.set_balance(&wallet.address, ETHER);
    let first = wallet.send(&stub.url(), &to, "0.001", SHORT, &[]);
    assert_eq!(first.data()["status"], "unknown");
    let first_fee = decimal(&wallet.signed()[0]["max_fee"]);
    let first_raw = wallet.signed()[0]["raw"].clone();
    let mut text = fs::read_to_string(wallet.log()).unwrap();
    text.push_str("{\"v\":1");
    fs::write(wallet.log(), &text).unwrap();
    let before = snapshot(&wallet.home);

    let resume = wallet.send(&stub.url(), &to, "0.001", SHORT, &["--dry-run"]);
    assert_eq!(resume.data()["action"], "resume");
    let other = wallet.send(&stub.url(), &to, "0.002", SHORT, &["--dry-run"]);
    assert_eq!(other.error()["code"], "PREVIOUS_SEND_PENDING");
    mine_with_base_fee(&anvil, 100 * GWEI);
    let replace = wallet.send(&stub.url(), &to, "0.001", SHORT, &["--dry-run"]);
    assert_eq!(replace.data()["action"], "replace");
    assert!(decimal(&replace.data()["max_fee"]) > first_fee);
    // The first transaction goes into a block: a dry run finds it and
    // answers as a real call, still without writing. The node left it out
    // of its pool at the high base fee; the test hands it over again.
    anvil.call(
        "anvil_setNextBlockBaseFeePerGas",
        json!([format!("{GWEI:#x}")]),
    );
    anvil.call(SEND_RAW, json!([first_raw]));
    anvil.mine();
    let done = wallet.send(&stub.url(), &to, "0.001", SHORT, &["--dry-run"]);
    assert_eq!(done.error()["code"], "DUPLICATE_PAYMENT");
    assert!(warning_codes(&done.envelope).contains(&"PREVIOUS_SEND_FINISHED".to_owned()));

    assert_eq!(snapshot(&wallet.home), before);
    assert_eq!(sends_received(&stub), 1);
}

// The fee, on answers that nodes of the three main chains gave.

/// The answers recorded on 2026-12-06 from the first endpoint of the
/// table of each main chain, read only.
fn recorded() -> Value {
    serde_json::from_str(include_str!("fixtures/recorded_fees.json")).unwrap()
}

/// The length of an unsigned EIP-1559 transfer, encoded here without the
/// code under test: `0x02 || rlp([chain id, nonce, tip, max fee, gas,
/// to, value, data, access list])`.
fn unsigned_length(
    chain_id: u64,
    nonce: u64,
    tip: u128,
    max_fee: u128,
    gas: u64,
    value: u128,
) -> usize {
    fn integer(value: u128) -> usize {
        match value {
            0..=0x7f => 1,
            _ => 1 + (128 - value.leading_zeros() as usize).div_ceil(8),
        }
    }
    let payload = integer(chain_id.into())
        + integer(nonce.into())
        + integer(tip)
        + integer(max_fee)
        + integer(gas.into())
        + 21
        + integer(value)
        + 1
        + 1;
    let header = if payload < 56 { 1 } else { 2 };
    1 + header + payload
}

/// A node of `chain` that gives the recorded answers, with `changes` in
/// place of some of them; it records the arguments of the oracle calls.
fn recorded_node(chain: &str, changes: Value, oracle: Arc<Mutex<Vec<String>>>) -> Stub {
    let mut answers = recorded()[chain].clone();
    for (key, value) in changes.as_object().unwrap() {
        answers[key] = value.clone();
    }
    let chain_id = answers["chain_id"].as_u64().unwrap();
    Stub::chain(chain_id, move |request| match request.method.as_str() {
        "eth_getBlockByNumber" => Reply::Result(answers["block"].clone()),
        "eth_maxPriorityFeePerGas" => Reply::Result(answers["tip"].clone()),
        "eth_estimateGas" => Reply::Result(answers["estimate"].clone()),
        "eth_getBalance" => Reply::Result(json!(format!("{:#x}", 1000 * ETHER))),
        "eth_getTransactionCount" => Reply::Result(json!("0x0")),
        "eth_call" => {
            let data = request.params[0]["data"].as_str().unwrap_or_default();
            oracle.lock().unwrap().push(data.to_owned());
            let key = if data.starts_with("0xf1c7a58b") {
                "l1_fee_upper_bound"
            } else {
                "operator_fee"
            };
            match &answers[key] {
                Value::Null => Reply::Error(3, "execution reverted".to_owned()),
                answer => Reply::Result(answer.clone()),
            }
        }
        _ => Reply::Error(-32601, "method not found".to_owned()),
    })
}

fn dry_run_on(chain: &str, node: &Stub) -> Call {
    let wallet = Wallet::new("recorded");
    run_command(
        command([
            "send",
            "--chain",
            chain,
            "--rpc",
            &node.url(),
            "--to",
            "0x000000000000000000000000000000000000dEaD",
            "--amount",
            "0.001",
            "--dry-run",
        ])
        .arg("--home")
        .arg(&wallet.home),
    )
}

#[test]
fn fees_follow_the_recorded_answers_of_the_main_chains() {
    for chain in ["ethereum", "arbitrum", "base"] {
        let answers = recorded()[chain].clone();
        let oracle = Arc::new(Mutex::new(Vec::new()));
        let node = recorded_node(chain, json!({}), oracle.clone());
        let call = dry_run_on(chain, &node);
        let data = call.data();
        let base = quantity(&answers["block"]["baseFeePerGas"]);
        let tip = quantity(&answers["tip"]);
        let gas = quantity(&answers["estimate"]);
        let max_fee = 2 * base + tip;
        assert_eq!(data["gas_limit"].as_u64().unwrap() as u128, gas, "{chain}");
        assert_eq!(decimal(&data["tip"]), tip, "{chain}");
        assert_eq!(decimal(&data["max_fee"]), max_fee, "{chain}");
        let mut reserve = gas * max_fee;
        if chain == "base" {
            let length = unsigned_length(8453, 0, tip, max_fee, gas as u64, MILLI);
            assert_eq!(length as u64, answers["unsigned_length"].as_u64().unwrap());
            let calls = oracle.lock().unwrap().clone();
            assert_eq!(
                calls,
                [
                    format!("0xf1c7a58b{length:064x}"),
                    format!("0x275aedd2{gas:064x}")
                ]
            );
            reserve +=
                2 * quantity(&answers["l1_fee_upper_bound"]) + quantity(&answers["operator_fee"]);
        } else {
            assert!(oracle.lock().unwrap().is_empty(), "{chain}");
        }
        assert_eq!(decimal(&data["fee_reserve"]["units"]), reserve, "{chain}");
    }
    // The recorded tip of arbitrum is zero.
    assert_eq!(quantity(&recorded()["arbitrum"]["tip"]), 0);
}

#[test]
fn gas_limit_is_the_estimate_of_the_node_not_a_fixed_number() {
    let node = recorded_node("arbitrum", json!({"estimate": "0x5b01"}), Arc::default());
    let call = dry_run_on("arbitrum", &node);
    assert_eq!(call.data()["gas_limit"], 23_297);
}

#[test]
fn operator_fee_counts_in_the_reserve_and_a_silent_oracle_stops_the_send() {
    let answers = recorded()["base"].clone();
    let operator = 12_345u128;
    let node = recorded_node(
        "base",
        json!({"operator_fee": format!("0x{operator:064x}")}),
        Arc::default(),
    );
    let with_operator = decimal(&dry_run_on("base", &node).data()["fee_reserve"]["units"]);
    let node = recorded_node("base", json!({}), Arc::default());
    let without = decimal(&dry_run_on("base", &node).data()["fee_reserve"]["units"]);
    assert_eq!(with_operator - without, operator);
    assert_eq!(quantity(&answers["operator_fee"]), 0);

    let node = recorded_node("base", json!({"l1_fee_upper_bound": null}), Arc::default());
    let call = dry_run_on("base", &node);
    assert_eq!(call.error()["code"], "RPC_UNAVAILABLE");
}

#[test]
fn block_without_a_base_fee_is_an_unsupported_chain() {
    let node = recorded_node(
        "ethereum",
        json!({"block": {"number": "0x10"}}),
        Arc::default(),
    );
    let call = dry_run_on("ethereum", &node);
    assert_eq!(call.error()["code"], "UNSUPPORTED_CHAIN");
}

// Replacements.

/// An intermediary that names `tip` as the tip of the node, or fails that
/// request when `tip` is zero-length.
fn tip_override(url: &str, tip: &Arc<Mutex<Option<String>>>) -> Stub {
    let tip = Arc::clone(tip);
    proxy(url, move |request| {
        if request.method != "eth_maxPriorityFeePerGas" {
            return None;
        }
        match tip.lock().unwrap().clone() {
            Some(tip) if tip.is_empty() => Some(Reply::Error(-32000, "unavailable".to_owned())),
            Some(tip) => Some(Reply::Result(json!(tip))),
            None => None,
        }
    })
}

#[test]
fn open_payment_is_replaced_only_when_the_fees_call_for_it() {
    let anvil = Anvil::start(CHAIN, &["--no-mining"]);
    let wallet = Wallet::new("replace-rules");
    anvil.set_balance(&wallet.address, ETHER);
    let to = recipient(50);
    let tip = Arc::new(Mutex::new(None));
    let stub = tip_override(&anvil.url, &tip);
    let send = || wallet.send(&stub.url(), &to, "0.001", SHORT, &[]);

    let first = send();
    let hash = first.data()["hash"].clone();
    // Nothing changed.
    assert_eq!(send().data()["hash"], hash);
    // A higher tip, but the transaction is younger than a minute.
    *tip.lock().unwrap() = Some(format!("{:#x}", 2 * GWEI));
    assert_eq!(send().data()["hash"], hash);
    // Older than a minute, but the tip is not higher.
    age_log(&wallet.log(), 61);
    *tip.lock().unwrap() = None;
    assert_eq!(send().data()["hash"], hash);
    assert_eq!(wallet.signed().len(), 1);
    // Older than a minute and a higher tip.
    *tip.lock().unwrap() = Some(format!("{:#x}", 2 * GWEI));
    let replaced = send();
    assert_ne!(replaced.data()["hash"], hash);
    let signed = wallet.signed();
    assert_eq!(signed.len(), 2);
    assert_eq!(decimal(&signed[1]["tip"]), 2 * GWEI);

    // The base fee rose, but the fee cannot be calculated: the last
    // transaction is sent again.
    mine_with_base_fee(&anvil, 100 * GWEI);
    *tip.lock().unwrap() = Some(String::new());
    let again = send();
    assert_eq!(again.data()["hash"], replaced.data()["hash"]);
    assert_eq!(wallet.signed().len(), 2);
}

#[test]
fn replacement_fees_rise_by_a_tenth_rounded_up_from_a_tip_of_zero_or_one() {
    let anvil = Anvil::start(CHAIN, &["--no-mining"]);
    for (number, old_tip, new_tip) in [(0u32, 0u128, 1u128), (1, 1, 2)] {
        let wallet = Wallet::new("replace-small-tip");
        anvil.set_balance(&wallet.address, ETHER);
        let to = recipient(51 + number);
        let tip = Arc::new(Mutex::new(Some(format!("{old_tip:#x}"))));
        let stub = tip_override(&anvil.url, &tip);
        let first = wallet.send(&stub.url(), &to, "0.001", SHORT, &[]);
        assert_eq!(first.data()["status"], "unknown");
        let base = base_fee(&anvil);
        mine_with_base_fee(&anvil, 10 * base);
        // The node names the same tip: only the rule of the rise lifts it.
        wallet.send(&stub.url(), &to, "0.001", SHORT, &[]).data();
        let signed = wallet.signed();
        assert_eq!(signed.len(), 2);
        assert_eq!(decimal(&signed[0]["tip"]), old_tip);
        assert_eq!(decimal(&signed[1]["tip"]), new_tip);
        let (old_fee, new_fee) = (
            decimal(&signed[0]["max_fee"]),
            decimal(&signed[1]["max_fee"]),
        );
        assert!(new_fee >= (old_fee * 11).div_ceil(10) && new_fee > old_fee);
        // Back to a low base fee for the next wallet.
        mine_with_base_fee(&anvil, base);
    }
}

#[test]
fn unaffordable_replacement_sends_the_signed_transaction_again() {
    let anvil = Anvil::start(CHAIN, &["--no-mining"]);
    let wallet = Wallet::new("unaffordable");
    let to = recipient(53);
    let tip = quantity(&anvil.call("eth_maxPriorityFeePerGas", json!([])));
    let reserve = 21_000 * (2 * base_fee(&anvil) + tip);
    anvil.set_balance(&wallet.address, MILLI + reserve);
    let first = wallet.send(&anvil.url, &to, "0.001", SHORT, &[]);
    let hash = first.data()["hash"].clone();
    mine_with_base_fee(&anvil, 100 * GWEI);

    let second = wallet.send(&anvil.url, &to, "0.001", SHORT, &[]);
    assert_eq!(second.data()["hash"], hash);
    assert!(warning(&second.envelope, "REPLACEMENT_UNAFFORDABLE").contains("more"));
    assert_eq!(wallet.signed().len(), 1);
}

#[test]
fn new_payment_on_a_rejected_nonce_that_cannot_afford_the_rise_is_refused() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("rejected-unaffordable");
    let to = recipient(54);
    let tip = quantity(&anvil.call("eth_maxPriorityFeePerGas", json!([])));
    let reserve = 21_000 * (2 * base_fee(&anvil) + tip);
    anvil.set_balance(&wallet.address, MILLI + reserve);
    let stub = proxy(&anvil.url, |request| {
        (request.method == SEND_RAW).then(|| Reply::Error(-32000, REFUSAL.to_owned()))
    });
    let first = wallet.send(&stub.url(), &to, "0.001", LONG, &[]);
    assert_eq!(first.error()["code"], "SEND_REJECTED");
    let second = wallet.send(&stub.url(), &to, "0.001", LONG, &[]);
    assert_eq!(second.error()["code"], "INSUFFICIENT_GAS");
    assert_eq!(sends_received(&stub), 1);
    assert_eq!(wallet.signed().len(), 1);
}

// Several endpoints.

#[test]
fn decision_skips_an_endpoint_behind_the_last_payment() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("lagging");
    anvil.set_balance(&wallet.address, ETHER);
    let to = recipient(60);
    let current = relay(&anvil.url);
    let first = wallet.library(&[current.url()], false, &to, MILLI, LONG);
    assert_eq!(first["data"]["status"], "confirmed", "{first}");

    // One block behind, with the balance before any funds arrived.
    let node = anvil.url.clone();
    let lagging = proxy(&anvil.url, move |request| match request.method.as_str() {
        "eth_getBlockByNumber" => {
            let Reply::Result(mut block) = forward(&node, request) else {
                return None;
            };
            let number = quantity(&block["number"]) - 1;
            block["number"] = json!(format!("{number:#x}"));
            Some(Reply::Result(block))
        }
        "eth_getBalance" => Some(Reply::Result(json!("0x0"))),
        _ => None,
    });
    let second = wallet.library(&[lagging.url(), current.url()], false, &to, 2 * MILLI, LONG);
    assert_eq!(second["data"]["status"], "confirmed", "{second}");
    assert!(
        lagging
            .methods()
            .contains(&"eth_getBlockByNumber".to_owned())
    );
    assert!(!lagging.methods().contains(&"eth_getBalance".to_owned()));
    assert_eq!(balance(&anvil, &to), 3 * MILLI);
}

#[test]
fn acceptance_by_one_endpoint_keeps_the_payment_open_despite_a_refusal() {
    let anvil = Anvil::start(CHAIN, &["--no-mining"]);
    let wallet = Wallet::new("one-accepted");
    anvil.set_balance(&wallet.address, ETHER);
    let refusing = proxy(&anvil.url, |request| {
        (request.method == SEND_RAW).then(|| Reply::Error(-32000, REFUSAL.to_owned()))
    });
    let accepting = relay(&anvil.url);
    let call = wallet.library(
        &[refusing.url(), accepting.url()],
        false,
        &recipient(61),
        MILLI,
        SHORT,
    );
    assert_eq!(call["data"]["status"], "unknown", "{call}");
    assert_eq!(
        wallet.events(),
        [(1, "signed".into()), (1, "accepted".into())]
    );
}

#[test]
fn continued_payment_is_rejected_only_when_the_whole_list_refused() {
    let anvil = Anvil::start(CHAIN, &["--no-mining"]);
    let wallet = Wallet::new("whole-list");
    anvil.set_balance(&wallet.address, ETHER);
    let to = recipient(62);
    let dropping = proxy(&anvil.url, |request| {
        (request.method == SEND_RAW).then_some(Reply::Close)
    });
    let first = wallet.library(&[dropping.url()], false, &to, MILLI, SHORT);
    assert_eq!(first["data"]["status"], "unknown", "{first}");

    let refuser = || {
        proxy(&anvil.url, |request| {
            (request.method == SEND_RAW).then(|| Reply::Error(-32000, REFUSAL.to_owned()))
        })
    };
    let (one, two) = (refuser(), refuser());
    // The second endpoint of the list is silent: it takes no part.
    let partial = wallet.library(&[one.url(), closed_url()], false, &to, MILLI, MEDIUM);
    assert_eq!(partial["data"]["status"], "unknown", "{partial}");
    assert!(warning(&partial, "STATUS_UNKNOWN").contains(REFUSAL));
    assert_eq!(wallet.events(), [(1, "signed".into())]);

    let whole = wallet.library(&[one.url(), two.url()], false, &to, MILLI, MEDIUM);
    assert_eq!(code(&whole), "SEND_REJECTED", "{whole}");
    assert_eq!(
        whole["error"]["details"]["refusals"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        wallet.events(),
        [(1, "signed".into()), (1, "rejected".into())]
    );
}

#[test]
fn open_payment_accepted_by_a_call_before_is_never_rejected_by_a_later_refusal() {
    let anvil = Anvil::start(CHAIN, &["--no-mining"]);
    let wallet = Wallet::new("accepted-before");
    anvil.set_balance(&wallet.address, ETHER);
    let to = recipient(90);
    let first = wallet.library(&[relay(&anvil.url).url()], false, &to, MILLI, SHORT);
    assert_eq!(first["data"]["status"], "unknown", "{first}");
    assert_eq!(
        wallet.events(),
        [(1, "signed".into()), (1, "accepted".into())]
    );

    // Now the whole list refuses the same transaction: the acceptance of
    // the call before still keeps the payment open.
    let refuser = proxy(&anvil.url, |request| {
        (request.method == SEND_RAW).then(|| Reply::Error(-32000, REFUSAL.to_owned()))
    });
    let second = wallet.library(&[refuser.url()], false, &to, MILLI, MEDIUM);
    assert_eq!(second["data"]["status"], "unknown", "{second}");
    assert!(warning(&second, "STATUS_UNKNOWN").contains(REFUSAL));
    assert_eq!(
        wallet.events(),
        [(1, "signed".into()), (1, "accepted".into())]
    );
}

#[test]
fn new_payment_refused_by_every_participant_is_rejected_although_another_endpoint_is_silent() {
    let anvil = Anvil::start(CHAIN, &["--no-mining"]);
    let wallet = Wallet::new("created-now");
    anvil.set_balance(&wallet.address, ETHER);
    let refuser = proxy(&anvil.url, |request| {
        (request.method == SEND_RAW).then(|| Reply::Error(-32000, REFUSAL.to_owned()))
    });
    // The second endpoint of the list is silent: it takes no part, and the
    // record was created by this call.
    let call = wallet.library(
        &[refuser.url(), closed_url()],
        false,
        &recipient(93),
        MILLI,
        MEDIUM,
    );
    assert_eq!(code(&call), "SEND_REJECTED", "{call}");
    assert_eq!(
        wallet.events(),
        [(1, "signed".into()), (1, "rejected".into())]
    );
    assert_eq!(count(&anvil, &wallet.address, "pending"), 0);
}

#[test]
fn request_debug_form_does_not_show_the_key() {
    let request = send::Request {
        network: Network {
            chain: Chain::other(CHAIN),
            endpoints: vec![closed_url()],
        },
        table_endpoints: false,
        home: PathBuf::from("/nowhere"),
        env_key: Some(DEV_KEY.into()),
        to: Address::ZERO,
        token: TokenChoice::Native,
        amount: send::Amount::Units(U256::from(1)),
        dry_run: true,
        confirm_duplicate: None,
        confirm_leave_tokens: false,
        deadline: Instant::now(),
    };
    let text = format!("{request:?}");
    assert!(!text.contains(DEV_KEY), "{text}");
    assert!(text.contains("env_key"));
}

#[test]
fn nonce_of_a_new_payment_is_the_largest_count_among_the_endpoints() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("largest-count");
    anvil.set_balance(&wallet.address, ETHER);
    // A transaction outside the log takes nonce 0; the first endpoint has
    // not seen it yet.
    anvil.call("anvil_impersonateAccount", json!([wallet.address]));
    anvil.send_transaction(json!({"from": wallet.address, "to": recipient(70), "value": "0x5"}));
    let lagging = proxy(&anvil.url, |request| {
        (request.method == "eth_getTransactionCount").then_some(Reply::Result(json!("0x0")))
    });
    let current = relay(&anvil.url);
    let to = recipient(71);
    let call = wallet.library(&[lagging.url(), current.url()], false, &to, MILLI, LONG);
    assert_eq!(call["data"]["status"], "confirmed", "{call}");
    assert_eq!(call["data"]["nonce"], 1);
    assert_eq!(balance(&anvil, &to), MILLI);
}

#[test]
fn nonce_of_a_new_payment_follows_the_log_when_every_endpoint_lags() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("lagging-all");
    anvil.set_balance(&wallet.address, ETHER);
    let first = wallet.send(&anvil.url, &recipient(91), "0.001", LONG, &[]);
    assert_eq!(first.data()["status"], "confirmed");
    assert_eq!(first.data()["nonce"], 0);

    // The only endpoint answers the count of `latest` as it was before the
    // first payment, although the log holds that payment as confirmed.
    let lagging = proxy(&anvil.url, |request| {
        (request.method == "eth_getTransactionCount").then_some(Reply::Result(json!("0x0")))
    });
    let to = recipient(92);
    let second = wallet.send(&lagging.url(), &to, "0.002", LONG, &[]);
    assert_eq!(second.data()["status"], "confirmed");
    assert_eq!(second.data()["nonce"], 1);
    assert_eq!(balance(&anvil, &to), 2 * MILLI);
}

#[test]
fn receipt_of_another_transaction_does_not_settle_the_payment() {
    let anvil = Anvil::start(CHAIN, &["--no-mining"]);
    let wallet = Wallet::new("foreign-receipt");
    anvil.set_balance(&wallet.address, ETHER);
    let to = recipient(94);
    let first = wallet.library(&[relay(&anvil.url).url()], false, &to, MILLI, SHORT);
    assert_eq!(first["data"]["status"], "unknown", "{first}");

    // The endpoint answers every request for a receipt with the receipt of
    // another transaction.
    let confused = proxy(&anvil.url, |request| {
        (request.method == "eth_getTransactionReceipt").then(|| {
            Reply::Result(json!({
                "transactionHash": format!("0x{}", "11".repeat(32)),
                "blockNumber": "0x1",
                "status": "0x1",
                "gasUsed": "0x5208",
                "effectiveGasPrice": "0x3b9aca00",
            }))
        })
    });
    let second = wallet.library(&[confused.url()], false, &to, MILLI, SHORT);
    assert_eq!(second["data"]["status"], "unknown", "{second}");
    assert_eq!(
        wallet.events(),
        [(1, "signed".into()), (1, "accepted".into())]
    );
}

/// The first line of `call` that shows an access key, for a failed test.
fn key_shown(call: &Call) -> Option<String> {
    [&call.stdout, &call.stderr]
        .into_iter()
        .find(|text| RepeatedKey::is_in(text))
        .cloned()
}

#[test]
fn an_access_key_that_a_node_repeats_never_reaches_the_answer_of_send_or_its_log() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("send-repeats-key");
    anvil.set_balance(&wallet.address, ETHER);
    // (method that fails, code, words before the repeated key, error code,
    // words of the cause that the answer still names)
    let failures = [
        (
            "eth_getTransactionCount",
            -32000,
            "",
            "RPC_UNAVAILABLE",
            "-32000",
        ),
        (
            "eth_estimateGas",
            3,
            "execution reverted: ",
            "TRANSFER_WOULD_FAIL",
            "revert",
        ),
        (
            "eth_estimateGas",
            -32000,
            "Insufficient funds for gas: ",
            "RPC_UNAVAILABLE",
            "insufficient funds",
        ),
        (
            SEND_RAW,
            -32000,
            "Insufficient funds for gas: ",
            "SEND_REJECTED",
            "insufficient funds",
        ),
    ];
    let mut leaks = Vec::new();
    for case in &REPEATED_KEYS {
        for (method, code, words, error_code, cause) in failures {
            let stub = proxy(&anvil.url, move |request| {
                (request.method == method)
                    .then(|| Reply::Error(code, format!("{words}{}", case.text)))
            });
            let url = case.url(&stub.url());
            let call = wallet.send(&url, &recipient(96), "0.001", LONG, &[]);
            assert_eq!(
                call.error()["code"],
                error_code,
                "{}: {method}: {}",
                case.name,
                call.envelope
            );
            assert!(
                call.stdout.to_ascii_lowercase().contains(cause),
                "{}: {method}: {}",
                case.name,
                call.stdout
            );
            leaks.extend(key_shown(&call).map(|text| format!("{}: {method}: {text}", case.name)));
        }
    }
    assert!(leaks.is_empty(), "{}", leaks.concat());
    let log = fs::read_to_string(wallet.log()).unwrap();
    // Control: the refused payments are in the log.
    assert!(log.contains("rejected"), "{log}");
    assert!(!RepeatedKey::is_in(&log), "{log}");
}

#[test]
fn an_access_key_in_a_late_refusal_stays_out_of_the_warning_of_an_open_payment() {
    let anvil = Anvil::start(CHAIN, &["--no-mining"]);
    let wallet = Wallet::new("late-refusal-repeats-key");
    anvil.set_balance(&wallet.address, ETHER);
    let case = &REPEATED_KEYS[0];
    let to = recipient(97);
    let first = wallet.send(&relay(&anvil.url).url(), &to, "0.001", SHORT, &[]);
    assert_eq!(first.data()["status"], "unknown");
    let refuser = proxy(&anvil.url, move |request| {
        (request.method == SEND_RAW)
            .then(|| Reply::Error(-32000, format!("{REFUSAL}: {}", case.text)))
    });
    let second = wallet.send(&case.url(&refuser.url()), &to, "0.001", MEDIUM, &[]);
    assert_eq!(second.data()["status"], "unknown");
    assert!(sends_received(&refuser) > 0);
    let text = warning(&second.envelope, "STATUS_UNKNOWN");
    assert!(text.contains("refused by: http://127.0.0.1 ("), "{text}");
    assert!(text.contains("insufficient funds"), "{text}");
    assert_eq!(key_shown(&second), None);
}

#[test]
fn line_and_paragraph_separators_of_a_node_are_printed_as_escapes() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("separators");
    anvil.set_balance(&wallet.address, ETHER);
    let text = "execution reverted: first\u{2028}second\u{2029}third";
    let stub = proxy(&anvil.url, move |request| {
        (request.method == "eth_estimateGas").then(|| Reply::Error(3, text.to_owned()))
    });
    let call = wallet.send(&stub.url(), &recipient(95), "0.001", LONG, &[]);
    assert_eq!(call.error()["code"], "TRANSFER_WOULD_FAIL");
    // The text reaches the answer whole, written with escapes.
    assert_eq!(call.error()["details"]["reason"], text);
    assert!(
        call.stdout.contains("first\\u2028second\\u2029third"),
        "{}",
        call.stdout
    );
    assert!(!call.stdout.contains(['\u{2028}', '\u{2029}']));
}

#[test]
fn fee_of_a_payment_holds_the_l1_fee_and_the_operator_fee_of_its_receipt() {
    let anvil = Anvil::start(CHAIN, &[]);
    let wallet = Wallet::new("operator-fee");
    anvil.set_balance(&wallet.address, ETHER);
    // The receipts gain the fields of OP Stack: an L1 fee of 7 000 wei and
    // an operator fee of scalar 2 500 000 and constant 300; with
    // `daFootprintGasScalar` as after the Jovian upgrade when `jovian` is
    // set.
    let jovian = Arc::new(AtomicBool::new(false));
    let node = anvil.url.clone();
    let stub = {
        let jovian = Arc::clone(&jovian);
        proxy(&anvil.url, move |request| {
            if request.method != "eth_getTransactionReceipt" {
                return None;
            }
            let Reply::Result(mut receipt) = forward(&node, request) else {
                return None;
            };
            if receipt.is_object() {
                receipt["l1Fee"] = json!("0x1b58");
                receipt["operatorFeeScalar"] = json!("0x2625a0");
                receipt["operatorFeeConstant"] = json!("0x12c");
                if jovian.load(Ordering::SeqCst) {
                    receipt["operatorFeeScalar"] = json!("0x3");
                    receipt["daFootprintGasScalar"] = json!("0x190");
                }
            }
            Some(Reply::Result(receipt))
        })
    };
    for (number, jovian_receipt) in [false, true].into_iter().enumerate() {
        jovian.store(jovian_receipt, Ordering::SeqCst);
        let amount = format!("0.00{}", number + 1);
        let call = wallet.send(&stub.url(), &recipient(96), &amount, LONG, &[]);
        let data = call.data();
        assert_eq!(data["status"], "confirmed");
        let receipt = receipt(&anvil, data["hash"].as_str().unwrap());
        let gas = quantity(&receipt["gasUsed"]);
        let paid = gas * quantity(&receipt["effectiveGasPrice"]);
        // Isthmus: gas x scalar / 10^6 + constant; Jovian: gas x scalar x
        // 100 + constant.
        let operator = if jovian_receipt {
            gas * 3 * 100 + 300
        } else {
            gas * 2_500_000 / 1_000_000 + 300
        };
        assert_eq!(
            decimal(&data["fee"]["units"]),
            paid + 7_000 + operator,
            "jovian: {jovian_receipt}"
        );
    }
}
