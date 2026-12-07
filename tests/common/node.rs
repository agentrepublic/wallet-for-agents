//! The local test node `anvil` (Foundry), and a plain JSON-RPC client that
//! prepares its state. The client does not use the code under test.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// The first development account of `anvil`, which holds test ether and
/// signs `eth_sendTransaction` without a key.
pub const DEV_ACCOUNT: &str = "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266";

/// The bytecode of `tests/fixtures/answering_contract.asm`.
pub const ANSWERING_CONTRACT: &str = include_str!("../fixtures/answering_contract.hex");

/// The bytecode of `tests/fixtures/test_token.asm`.
pub const TEST_TOKEN: &str = include_str!("../fixtures/test_token.hex");

/// Modes of the test token, the bits of its storage slot 1.
pub mod mode {
    /// It logs no `Transfer` event.
    pub const NO_EVENT: u64 = 1;
    /// It returns no value, as USDT on Ethereum does.
    pub const NO_RETURN: u64 = 2;
    /// The `Transfer` event comes from the contract in slot 3.
    pub const FOREIGN_EVENT: u64 = 4;
}

/// A running `anvil`, killed when dropped.
pub struct Anvil {
    child: Child,
    pub url: String,
}

impl Anvil {
    /// Starts `anvil` for chain `chain_id` with `extra` flags. Panics when
    /// `anvil` is not in `PATH`: the tests need it and must not pass
    /// without it.
    pub fn start(chain_id: u64, extra: &[&str]) -> Anvil {
        let mut child = Command::new("anvil")
            .args(["--port", "0", "--chain-id", &chain_id.to_string()])
            .args(extra)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("anvil (Foundry) must be in PATH to run these tests");
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let address = loop {
            let line = lines
                .next()
                .expect("anvil reports where it listens")
                .expect("anvil output is text");
            if let Some(address) = line.strip_prefix("Listening on ") {
                break address.trim().to_owned();
            }
        };
        // anvil logs every request; reading the rest keeps its pipe from
        // filling up.
        std::thread::spawn(move || for _ in lines {});
        Anvil {
            child,
            url: format!("http://{address}/"),
        }
    }

    /// Calls `method` and returns its result; panics on a JSON-RPC error.
    pub fn call(&self, method: &str, params: Value) -> Value {
        let reply = call(&self.url, method, params);
        assert!(reply.get("error").is_none(), "{method}: {reply}");
        reply["result"].clone()
    }

    /// Mines one block.
    pub fn mine(&self) {
        self.call("evm_mine", json!([]));
    }

    /// Sets the native balance of `address`, in wei.
    pub fn set_balance(&self, address: &str, wei: u128) {
        self.call("anvil_setBalance", json!([address, format!("{wei:#x}")]));
    }

    /// Sends wei from the development account and waits until its block is
    /// visible; returns the hash.
    pub fn send(&self, to: &str, wei: u128) -> String {
        self.send_transaction(json!({"from": DEV_ACCOUNT, "to": to, "value": format!("{wei:#x}")}))
    }

    /// Sends a transaction with `eth_sendTransaction` and waits until its
    /// block is visible; returns the hash.
    pub fn send_transaction(&self, transaction: Value) -> String {
        let hash = self.submit(transaction);
        assert!(
            !self.mined_receipt(&hash).is_null(),
            "the block of {hash} is not visible after 10 s"
        );
        hash
    }

    /// The receipt of `hash` once its block is visible, or `null` when it
    /// is not within 10 s. With automatic mining, `anvil` answers a sent
    /// transaction as soon as its pool holds it and mines the block in a
    /// task of its own: a read right after the answer can find no receipt
    /// yet, and the new block may not show in `eth_blockNumber` yet.
    pub fn mined_receipt(&self, hash: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let receipt = self.call("eth_getTransactionReceipt", json!([hash]));
            if let Some(block) = receipt["blockNumber"].as_str() {
                let block = u64::from_str_radix(block.trim_start_matches("0x"), 16).unwrap();
                if self.block_number() >= block {
                    return receipt;
                }
            }
            if Instant::now() >= deadline {
                return Value::Null;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Sends a transaction with `eth_sendTransaction` and returns its hash
    /// at once, without waiting for a block; for a node that does not mine
    /// by itself.
    pub fn submit(&self, transaction: Value) -> String {
        let hash = self.call("eth_sendTransaction", json!([transaction]));
        hash.as_str().unwrap().to_owned()
    }

    /// The number of the latest block.
    pub fn block_number(&self) -> u64 {
        let number = self.call("eth_blockNumber", json!([]));
        u64::from_str_radix(number.as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
    }

    /// Puts the answering contract at `address`.
    pub fn install_answering_contract(&self, address: &str) {
        self.call(
            "anvil_setCode",
            json!([address, format!("0x{}", ANSWERING_CONTRACT.trim())]),
        );
    }

    fn set_slot(&self, contract: &str, slot: [u8; 32], value: [u8; 32]) {
        self.call(
            "anvil_setStorageAt",
            json!([contract, hex(&slot), hex(&value)]),
        );
    }

    /// Makes the answering contract at `contract` return `answer` (at most
    /// 128 bytes) for the function with `selector`.
    pub fn set_answer(&self, contract: &str, selector: [u8; 4], answer: &[u8]) {
        assert!(
            answer.len() <= 128,
            "the contract answers at most 128 bytes"
        );
        let base = u64::from(u32::from_be_bytes(selector)) << 8;
        self.set_slot(contract, word(base), word(answer.len() as u64));
        let mut padded = answer.to_vec();
        padded.resize(128, 0);
        for (index, chunk) in padded.chunks(32).enumerate() {
            let mut value = [0u8; 32];
            value.copy_from_slice(chunk);
            self.set_slot(contract, word(base + 1 + index as u64), value);
        }
    }

    /// Makes the answering contract at `contract` a token with `decimals`
    /// and the `symbol` answer `symbol_answer` (`None` for no `symbol()`).
    pub fn install_token(&self, contract: &str, decimals: u8, symbol_answer: Option<Vec<u8>>) {
        self.install_answering_contract(contract);
        self.set_answer(contract, DECIMALS, &word(u64::from(decimals)));
        if let Some(answer) = symbol_answer {
            self.set_answer(contract, SYMBOL, &answer);
        }
    }

    /// Makes `contract` the test token with `decimals` and `symbol`, in
    /// `mode`, without balances.
    pub fn install_test_token(&self, contract: &str, decimals: u8, symbol: &str, mode: u64) {
        self.call(
            "anvil_setCode",
            json!([contract, format!("0x{}", TEST_TOKEN.trim())]),
        );
        self.set_answer(contract, DECIMALS, &word(u64::from(decimals)));
        self.set_answer(contract, SYMBOL, &abi_string(symbol));
        self.set_token_mode(contract, mode);
    }

    /// Sets the mode bits of the test token.
    pub fn set_token_mode(&self, contract: &str, mode: u64) {
        self.set_slot(contract, word(1), word(mode));
    }

    /// Makes the test token give recipients `units` less than it takes.
    pub fn set_holdback(&self, contract: &str, units: u64) {
        self.set_slot(contract, word(2), word(units));
    }

    /// Makes the test token at `contract` have the contract at `emitter`
    /// log its `Transfer` events in mode [`mode::FOREIGN_EVENT`].
    pub fn set_emitter(&self, contract: &str, emitter: &str) {
        let mut value = [0u8; 32];
        value[12..].copy_from_slice(&address_bytes(emitter));
        self.set_slot(contract, word(3), value);
    }

    /// The token balance of `owner`, as `balanceOf` answers.
    pub fn token_balance(&self, contract: &str, owner: &str) -> u128 {
        let data = format!("0x70a08231{:0>64}", owner.trim_start_matches("0x"));
        let answer = self.call(
            "eth_call",
            json!([{"to": contract, "data": data}, "latest"]),
        );
        u128::from_str_radix(answer.as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
    }

    /// Sets the token balance of `owner` in the answering contract or the test
    /// token.
    pub fn set_token_balance(&self, contract: &str, owner: &str, units: u128) {
        let mut slot = [0u8; 32];
        slot[12..].copy_from_slice(&address_bytes(owner));
        let mut value = [0u8; 32];
        value[16..].copy_from_slice(&units.to_be_bytes());
        self.set_slot(contract, slot, value);
    }
}

impl Drop for Anvil {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `decimals()`.
pub const DECIMALS: [u8; 4] = [0x31, 0x3c, 0xe5, 0x67];
/// `symbol()`.
pub const SYMBOL: [u8; 4] = [0x95, 0xd8, 0x9b, 0x41];
/// `getL1FeeUpperBound(uint256)`.
pub const L1_FEE_UPPER_BOUND: [u8; 4] = [0xf1, 0xc7, 0xa5, 0x8b];
/// `getOperatorFee(uint256)`.
pub const OPERATOR_FEE: [u8; 4] = [0x27, 0x5a, 0xed, 0xd2];

/// A number as one 32-byte big-endian word.
pub fn word(value: u64) -> [u8; 32] {
    let mut word = [0u8; 32];
    word[24..].copy_from_slice(&value.to_be_bytes());
    word
}

/// The ABI encoding of a `string` return value.
pub fn abi_string(text: &str) -> Vec<u8> {
    let mut data = word(32).to_vec();
    data.extend_from_slice(&word(text.len() as u64));
    let mut bytes = text.as_bytes().to_vec();
    bytes.resize(text.len().div_ceil(32) * 32, 0);
    data.extend(bytes);
    data
}

/// A `bytes32` return value holding `text` and trailing zeros.
pub fn bytes32(text: &str) -> Vec<u8> {
    let mut data = text.as_bytes().to_vec();
    data.resize(32, 0);
    data
}

fn address_bytes(address: &str) -> Vec<u8> {
    let digits = address.trim_start_matches("0x");
    (0..digits.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&digits[at..at + 2], 16).unwrap())
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    let digits: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("0x{digits}")
}

/// Sends one JSON-RPC request over plain HTTP and returns the whole answer.
pub fn call(url: &str, method: &str, params: Value) -> Value {
    let authority = url
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_owned();
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
    let mut stream = TcpStream::connect(&authority).expect("the node accepts connections");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    write!(
        stream,
        "POST / HTTP/1.1\r\nhost: {authority}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).unwrap();
    let text = String::from_utf8(response).expect("the answer is UTF-8");
    let (head, body) = text.split_once("\r\n\r\n").expect("an HTTP answer");
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        dechunk(body)
    } else {
        body.to_owned()
    };
    serde_json::from_str(&body).unwrap_or_else(|error| panic!("{method}: {error}: {body}"))
}

fn dechunk(mut body: &str) -> String {
    let mut out = String::new();
    loop {
        let (size, rest) = body.split_once("\r\n").expect("a chunk size");
        let size = usize::from_str_radix(size.trim(), 16).expect("a hexadecimal chunk size");
        if size == 0 {
            return out;
        }
        out.push_str(&rest[..size]);
        body = &rest[size + 2..];
    }
}
