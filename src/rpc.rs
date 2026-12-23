//! A small JSON-RPC client over HTTP: endpoints in order, a check of each
//! endpoint's chain id, and the classification of failures.
//!
//! An endpoint is left for the next one on a network error, a timeout, any
//! HTTP status other than 200, a body that is not a JSON-RPC answer, and any
//! JSON-RPC error except a substantive one: a revert or missing funds in
//! answer to a contract call or a gas estimate, which is an answer about the
//! request itself.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::{chains, output};

/// The longest time one request may take.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// The largest response body that is read, in bytes.
const MAX_BODY: u64 = 4 * 1024 * 1024;

/// An endpoint that was tried and why it gave no usable answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tried {
    /// The scheme and host of the endpoint; never its path or query.
    pub host: String,
    pub reason: String,
}

/// Why a request got no usable answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RpcError {
    /// No endpoint gave a usable answer.
    Unavailable { tried: Vec<Tried> },
    /// An endpoint reported another chain id. Nothing more is asked.
    WrongChain { host: String, reported: u64 },
    /// The node answered that the contract call or the gas estimate
    /// reverts or lacks funds.
    Substantive { message: String },
}

/// What one endpoint did with one request.
enum Attempt<T> {
    Answer(T),
    /// The endpoint gave no usable answer; the reason is for `Tried`.
    Unusable(String),
    WrongChain(u64),
    Substantive(String),
}

struct Endpoint {
    url: String,
    host: String,
    /// Whether `eth_chainId` of this endpoint has been checked.
    checked: bool,
}

/// A client for one chain: its endpoints in order, and the deadline of the
/// whole call. After the deadline no new request starts; a request already
/// started runs to its own [`REQUEST_TIMEOUT`].
pub struct Client {
    chain_id: u64,
    endpoints: Vec<Endpoint>,
    /// The endpoint that answered last; requests start there.
    current: usize,
    deadline: Instant,
    agent: ureq::Agent,
    /// Set once an endpoint reports another chain: the call stops, and no
    /// endpoint is asked anything more.
    stopped: Option<RpcError>,
}

impl Client {
    /// A client for the chain `chain_id` over `urls`, tried in this order.
    /// Every URL must be an `http` or `https` URL with a host.
    pub fn new(chain_id: u64, urls: &[String], deadline: Instant) -> Client {
        let config = ureq::Agent::config_builder()
            // A status other than 200 is a reason to try the next endpoint,
            // not an error of the request itself.
            .http_status_as_error(false)
            // A redirect would send the request to an address outside the list.
            .max_redirects(0)
            .timeout_global(Some(REQUEST_TIMEOUT))
            .build();
        let endpoints = urls
            .iter()
            .map(|url| Endpoint {
                url: url.clone(),
                host: output::rpc_endpoint_for_display(url)
                    .unwrap_or_else(|| "an invalid endpoint".to_owned()),
                checked: false,
            })
            .collect();
        Client {
            chain_id,
            endpoints,
            current: 0,
            deadline,
            agent: config.into(),
            stopped: None,
        }
    }

    /// The deadline of the whole call.
    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    /// The number of endpoints.
    pub fn len(&self) -> usize {
        self.endpoints.len()
    }

    /// Whether the client has no endpoints.
    pub fn is_empty(&self) -> bool {
        self.endpoints.is_empty()
    }

    /// Sends `method` to the endpoints, starting with the one that answered
    /// last, until one gives a usable answer that `decode` accepts.
    pub fn call<T>(
        &mut self,
        method: &str,
        params: Value,
        decode: impl Fn(&Value) -> Option<T>,
    ) -> Result<T, RpcError> {
        self.check_stopped()?;
        let mut tried = Vec::new();
        let count = self.endpoints.len();
        for step in 0..count {
            let index = (self.current + step) % count;
            match self.attempt(index, method, &params, &decode) {
                Attempt::Answer(value) => {
                    self.current = index;
                    return Ok(value);
                }
                Attempt::Unusable(reason) => tried.push(Tried {
                    host: self.endpoints[index].host.clone(),
                    reason,
                }),
                Attempt::WrongChain(reported) => return Err(self.stop(index, reported)),
                Attempt::Substantive(message) => {
                    self.current = index;
                    return Err(RpcError::Substantive { message });
                }
            }
        }
        Err(RpcError::Unavailable { tried })
    }

    /// Sends `method` to every endpoint in list order until one gives an
    /// answer that `found` accepts. Returns `Ok(None)` when at least one
    /// endpoint gave a usable answer and none was accepted, for example
    /// when every endpoint answered `null`.
    pub fn search<T>(
        &mut self,
        method: &str,
        params: Value,
        decode: impl Fn(&Value) -> Option<Option<T>>,
    ) -> Result<Option<(usize, T)>, RpcError> {
        self.check_stopped()?;
        let mut tried = Vec::new();
        let mut usable = false;
        for index in 0..self.endpoints.len() {
            match self.attempt(index, method, &params, &decode) {
                Attempt::Answer(Some(value)) => return Ok(Some((index, value))),
                Attempt::Answer(None) => usable = true,
                Attempt::Unusable(reason) => tried.push(Tried {
                    host: self.endpoints[index].host.clone(),
                    reason,
                }),
                Attempt::WrongChain(reported) => return Err(self.stop(index, reported)),
                Attempt::Substantive(message) => return Err(RpcError::Substantive { message }),
            }
        }
        if usable {
            Ok(None)
        } else {
            Err(RpcError::Unavailable { tried })
        }
    }

    /// Sends `method` to the endpoint `index` only.
    pub fn call_at<T>(
        &mut self,
        index: usize,
        method: &str,
        params: Value,
        decode: impl Fn(&Value) -> Option<T>,
    ) -> Result<T, RpcError> {
        self.check_stopped()?;
        match self.attempt(index, method, &params, &decode) {
            Attempt::Answer(value) => Ok(value),
            Attempt::Unusable(reason) => Err(RpcError::Unavailable {
                tried: vec![Tried {
                    host: self.endpoints[index].host.clone(),
                    reason,
                }],
            }),
            Attempt::WrongChain(reported) => Err(self.stop(index, reported)),
            Attempt::Substantive(message) => Err(RpcError::Substantive { message }),
        }
    }

    /// The scheme and host of endpoint `index`.
    pub fn host(&self, index: usize) -> &str {
        &self.endpoints[index].host
    }

    /// Whether the chain id of endpoint `index` has been checked in this call.
    pub fn is_checked(&self, index: usize) -> bool {
        self.endpoints[index].checked
    }

    /// Sends a signed transaction to endpoint `index` and classifies the
    /// answer. Only an endpoint whose chain id was checked is asked; any
    /// other gets no request and counts as [`Broadcast::Unknown`].
    pub fn send_raw_at(&mut self, index: usize, raw: &str) -> Broadcast {
        if self.stopped.is_some() || !self.endpoints[index].checked {
            return Broadcast::Unknown("not asked: its chain id was not checked".to_owned());
        }
        match self.request(index, "eth_sendRawTransaction", &json!([raw])) {
            Ok(Ok(Value::String(_))) => Broadcast::Accepted,
            Ok(Ok(_)) => Broadcast::Unknown("the answer is not a transaction hash".to_owned()),
            Ok(Err(error)) => {
                let shown = shown_error(&error, &self.endpoints[index].url, &REFUSED_TEXTS);
                let shown = output::node_message(&shown);
                match classify_send_error(error_message(&error)) {
                    SendClass::Accepted => Broadcast::Accepted,
                    SendClass::Refused => Broadcast::Refused(shown),
                    SendClass::Unknown => Broadcast::Unknown(shown),
                }
            }
            Err(reason) => Broadcast::Unknown(reason),
        }
    }

    /// The error that stopped the call, if an endpoint reported another chain.
    fn check_stopped(&self) -> Result<(), RpcError> {
        match &self.stopped {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }

    /// Stops the call: endpoint `index` reported the chain `reported`.
    fn stop(&mut self, index: usize, reported: u64) -> RpcError {
        let error = RpcError::WrongChain {
            host: self.endpoints[index].host.clone(),
            reported,
        };
        self.stopped = Some(error.clone());
        error
    }

    /// One request to one endpoint, after checking its chain id once.
    fn attempt<T>(
        &mut self,
        index: usize,
        method: &str,
        params: &Value,
        decode: &impl Fn(&Value) -> Option<T>,
    ) -> Attempt<T> {
        if !self.endpoints[index].checked {
            match self.request(index, "eth_chainId", &json!([])) {
                Ok(Ok(result)) => match parse_quantity_u64(&result) {
                    Some(id) if id == self.chain_id => self.endpoints[index].checked = true,
                    Some(id) => return Attempt::WrongChain(id),
                    None => return Attempt::Unusable("the chain id is not a number".to_owned()),
                },
                Ok(Err(error)) => {
                    return error_attempt("eth_chainId", &error, &self.endpoints[index].url);
                }
                Err(reason) => return Attempt::Unusable(reason),
            }
        }
        match self.request(index, method, params) {
            Ok(Ok(result)) => match decode(&result) {
                Some(value) => Attempt::Answer(value),
                None => Attempt::Unusable(format!("the answer to {method} is not usable")),
            },
            Ok(Err(error)) => error_attempt(method, &error, &self.endpoints[index].url),
            Err(reason) => Attempt::Unusable(reason),
        }
    }

    /// Sends one JSON-RPC request. Returns the `result` or the `error`
    /// object, or the reason why there is neither.
    fn request(
        &self,
        index: usize,
        method: &str,
        params: &Value,
    ) -> Result<Result<Value, Value>, String> {
        if Instant::now() >= self.deadline {
            return Err("not asked: the time of the call ran out".to_owned());
        }
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let sent = self
            .agent
            .post(&self.endpoints[index].url)
            .header("content-type", "application/json")
            .send(body.to_string());
        let mut response = sent.map_err(|error| transport_reason(&error))?;
        let status = response.status().as_u16();
        if status != 200 {
            return Err(format!("HTTP status {status}"));
        }
        let text = response
            .body_mut()
            .with_config()
            .limit(MAX_BODY)
            .read_to_string()
            .map_err(|error| transport_reason(&error))?;
        let answer: Value =
            serde_json::from_str(&text).map_err(|_| "the answer is not JSON".to_owned())?;
        let Some(object) = answer.as_object() else {
            return Err("the answer is not a JSON-RPC object".to_owned());
        };
        if let Some(error) = object.get("error") {
            return Ok(Err(error.clone()));
        }
        match object.get("result") {
            Some(result) => Ok(Ok(result.clone())),
            None => Err("the answer has neither result nor error".to_owned()),
        }
    }
}

/// Methods whose JSON-RPC error can be an answer about the request itself.
const SUBSTANTIVE_METHODS: [&str; 2] = ["eth_call", "eth_estimateGas"];

/// Texts of an answer about the request itself: missing funds or a revert.
/// The first one found names the cause, and `send` looks for the first.
const SUBSTANTIVE_TEXTS: [&str; 2] = ["insufficient funds", "revert"];

/// The attempt that a JSON-RPC `error` object in answer to `method` stands
/// for. Only a contract call or a gas estimate can be refused for a revert
/// or missing funds; any other error moves on to the next endpoint. The
/// whole message of the node decides; what a response may hold of it is
/// up to [`shown_error`].
fn error_attempt<T>(method: &str, error: &Value, url: &str) -> Attempt<T> {
    // Code 3 is the execution error of a reverted call (EIP-1474 and the
    // execution API); nodes that use another code still say "revert".
    let refusal = error.get("code").and_then(Value::as_i64) == Some(3)
        || first_text(error_message(error), &SUBSTANTIVE_TEXTS).is_some();
    let shown = shown_error(error, url, &SUBSTANTIVE_TEXTS);
    if refusal && SUBSTANTIVE_METHODS.contains(&method) {
        return Attempt::Substantive(output::node_message(&shown));
    }
    Attempt::Unusable(output::node_message(&format!(
        "JSON-RPC error {}: {shown}",
        error_code(error)
    )))
}

/// The message of a JSON-RPC `error` object, as the node sent it.
fn error_message(error: &Value) -> &str {
    error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// The code of a JSON-RPC `error` object, for a reason.
fn error_code(error: &Value) -> String {
    error
        .get("code")
        .and_then(Value::as_i64)
        .map_or_else(|| "without a code".to_owned(), |code| code.to_string())
}

/// The first of `texts` that `message` contains, without case.
fn first_text(message: &str, texts: &[&'static str]) -> Option<&'static str> {
    let lower = message.to_ascii_lowercase();
    texts.iter().copied().find(|text| lower.contains(text))
}

/// What a response may show of the message of `error` from the endpoint
/// `url`.
///
/// When `url` can carry an access key, no word of the node is shown: it
/// can repeat the key alone, in another case, decoded or cut, and no
/// search for the parts of the URL finds all of these. The answer then
/// names the first of `texts` that the message contains; these words are
/// from this program. The endpoints of the table carry no key.
fn shown_error(error: &Value, url: &str, texts: &[&'static str]) -> String {
    let message = error_message(error);
    if !output::rpc_url_can_hold_key(url) || chains::is_table_endpoint(url) {
        return output::hide_rpc_url(message, url);
    }
    match first_text(message, texts) {
        Some(text) => format!("{text} ({MESSAGE_NOT_SHOWN})"),
        None => MESSAGE_NOT_SHOWN.to_owned(),
    }
}

/// Stands for the message of a node that could repeat an access key.
const MESSAGE_NOT_SHOWN: &str =
    "the message of the node is not shown: it could repeat the access key of the RPC URL";

/// What an endpoint did with a signed transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Broadcast {
    /// It returned a hash, or said the transaction is already known.
    Accepted,
    /// It refused for good; the text of the node.
    Refused(String),
    /// Anything else: silence, a broken connection, a status other than
    /// 200, an unfamiliar text; the reason or the text of the node.
    Unknown(String),
}

/// The class of a JSON-RPC error text in answer to `eth_sendRawTransaction`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendClass {
    Accepted,
    Refused,
    Unknown,
}

/// Texts that mean the node already has the transaction.
const ACCEPTED_TEXTS: [&str; 2] = ["already known", "already imported"];

/// Texts that mean the node refused the transaction for good. Sources:
/// go-ethereum v1.17.11 (`core/error.go`, `core/txpool/errors.go`), reth
/// v2.11.0 (`rpc-eth-types`), anvil v1.10.1.
const REFUSED_TEXTS: [&str; 9] = [
    "insufficient funds",
    "intrinsic gas too low",
    "insufficient gas for floor data gas cost",
    "exceeds block gas limit",
    "exceeds max transaction gas limit",
    "transaction gas limit too high",
    "exceeds the configured cap",
    "sender not an eoa",
    "invalid sender",
];

/// Classifies the error text of `eth_sendRawTransaction` by the phrases it
/// contains, without case. An unfamiliar text is unknown: a wrong guess
/// that way costs a repeated command, the other way a payment made twice.
pub fn classify_send_error(message: &str) -> SendClass {
    if first_text(message, &ACCEPTED_TEXTS).is_some() {
        SendClass::Accepted
    } else if first_text(message, &REFUSED_TEXTS).is_some() {
        SendClass::Refused
    } else {
        SendClass::Unknown
    }
}

/// A short reason for a transport failure. It names no part of the URL.
fn transport_reason(error: &ureq::Error) -> String {
    match error {
        ureq::Error::Timeout(_) => "no answer in time".to_owned(),
        ureq::Error::HostNotFound => "host not found".to_owned(),
        ureq::Error::ConnectionFailed => "connection failed".to_owned(),
        ureq::Error::Io(io) => format!("connection failed: {}", io.kind()),
        ureq::Error::Tls(_) | ureq::Error::Rustls(_) | ureq::Error::Pem(_) => {
            "TLS failed".to_owned()
        }
        ureq::Error::BodyExceedsLimit(_) => "the answer is too large".to_owned(),
        ureq::Error::ConnectProxyFailed(_) | ureq::Error::InvalidProxyUrl => {
            "the proxy failed".to_owned()
        }
        _ => "the request failed".to_owned(),
    }
}

/// The hexadecimal digits of a JSON-RPC quantity: `0x` and 1 to `max`
/// hexadecimal digits, nothing else. The parsers of the standard library
/// and of `U256` would also take a sign or `_`.
fn quantity_digits(value: &Value, max: usize) -> Option<&str> {
    let digits = value.as_str()?.strip_prefix("0x")?;
    let valid = !digits.is_empty()
        && digits.len() <= max
        && digits.bytes().all(|byte| byte.is_ascii_hexdigit());
    valid.then_some(digits)
}

/// Parses a JSON-RPC quantity (`"0x..."`; leading zeros are accepted) that
/// fits in 64 bits.
pub fn parse_quantity_u64(value: &Value) -> Option<u64> {
    u64::from_str_radix(quantity_digits(value, 16)?, 16).ok()
}

/// Parses a JSON-RPC quantity of up to 256 bits.
pub fn parse_quantity_u256(value: &Value) -> Option<alloy_primitives::U256> {
    alloy_primitives::U256::from_str_radix(quantity_digits(value, 64)?, 16).ok()
}

/// Parses JSON-RPC data (`"0x..."`, an even number of hexadecimal digits).
pub fn parse_data(value: &Value) -> Option<Vec<u8>> {
    let digits = value.as_str()?.strip_prefix("0x")?;
    alloy_primitives::hex::decode(digits).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantities_and_data() {
        assert_eq!(parse_quantity_u64(&json!("0x2105")), Some(8453));
        assert_eq!(parse_quantity_u64(&json!("0x0")), Some(0));
        assert_eq!(
            parse_quantity_u64(&json!("0xffffffffffffffff")),
            Some(u64::MAX)
        );
        assert_eq!(
            parse_quantity_u256(&json!("0xde0b6b3a7640000")),
            Some(alloy_primitives::U256::from(1_000_000_000_000_000_000u64))
        );
        assert_eq!(
            parse_quantity_u256(&json!(format!("0x{}", "f".repeat(64)))),
            Some(alloy_primitives::U256::MAX)
        );
        let bad = [
            json!("2105"),
            json!("0x"),
            json!(8453),
            json!("0xg"),
            json!("0x+1"),
            json!("0x-1"),
            json!("0x1_0"),
            json!("0x_1"),
            json!("0x1_"),
            json!("0x 1"),
            json!("0X1"),
        ];
        for value in &bad {
            assert_eq!(parse_quantity_u64(value), None, "{value}");
            assert_eq!(parse_quantity_u256(value), None, "{value}");
        }
        assert_eq!(parse_quantity_u64(&json!("0x1ffffffffffffffff")), None);
        assert_eq!(
            parse_quantity_u256(&json!(format!("0x1{}", "0".repeat(64)))),
            None
        );
        assert_eq!(parse_data(&json!("0x")), Some(vec![]));
        assert_eq!(parse_data(&json!("0x0a0b")), Some(vec![10, 11]));
        assert_eq!(parse_data(&json!("0x0")), None);
    }

    #[test]
    fn answers_to_a_sent_transaction_are_classified_by_their_text() {
        let cases = [
            ("already known", SendClass::Accepted),
            ("transaction already imported", SendClass::Accepted),
            ("ALREADY KNOWN", SendClass::Accepted),
            (
                "insufficient funds for gas * price + value",
                SendClass::Refused,
            ),
            (
                "Insufficient funds for gas * price + value",
                SendClass::Refused,
            ),
            ("intrinsic gas too low", SendClass::Refused),
            (
                "insufficient gas for floor data gas cost",
                SendClass::Refused,
            ),
            ("exceeds block gas limit", SendClass::Refused),
            ("exceeds max transaction gas limit", SendClass::Refused),
            ("transaction gas limit too high", SendClass::Refused),
            (
                "tx fee (1.00 ether) exceeds the configured cap (1.00 ether)",
                SendClass::Refused,
            ),
            ("sender not an eoa", SendClass::Refused),
            ("invalid sender", SendClass::Refused),
            ("nonce too low", SendClass::Unknown),
            ("replacement transaction underpriced", SendClass::Unknown),
            ("transaction underpriced", SendClass::Unknown),
            (
                "max fee per gas less than block base fee",
                SendClass::Unknown,
            ),
            ("txpool is full", SendClass::Unknown),
            ("internal error", SendClass::Unknown),
            ("", SendClass::Unknown),
        ];
        for (text, class) in cases {
            assert_eq!(classify_send_error(text), class, "{text}");
        }
    }

    #[test]
    fn the_message_of_a_node_is_shown_only_when_its_url_carries_no_key() {
        let long = format!("{} Insufficient Funds, key", "x".repeat(400));
        let error = json!({"code": -32000, "message": long});
        for url in ["https://rpc.example.org", "https://rpc.example.org:8545/"] {
            assert_eq!(shown_error(&error, url, &SUBSTANTIVE_TEXTS), long, "{url}");
        }
        // Every endpoint of the table, also one with a path.
        let table: Vec<&str> = chains::CHAINS
            .iter()
            .flat_map(|chain| chain.rpc.iter().copied())
            .collect();
        assert!(table.iter().any(|url| output::rpc_url_can_hold_key(url)));
        for url in table {
            assert_eq!(shown_error(&error, url, &SUBSTANTIVE_TEXTS), long, "{url}");
        }
        // Any part of another URL can carry a key. The whole message is
        // searched for the known texts, past the length of an answer.
        for url in [
            "https://rpc.example.org/key",
            "https://rpc.example.org/?key",
            "https://rpc.example.org/#key",
            "https://key@rpc.example.org/",
            "https://mainnet.base.org/key",
        ] {
            assert_eq!(
                shown_error(&error, url, &SUBSTANTIVE_TEXTS),
                format!("insufficient funds ({MESSAGE_NOT_SHOWN})"),
                "{url}"
            );
            let unfamiliar = json!({"code": -32000, "message": "bad key"});
            assert_eq!(
                shown_error(&unfamiliar, url, &SUBSTANTIVE_TEXTS),
                MESSAGE_NOT_SHOWN,
                "{url}"
            );
        }
        // The words of this program must not read as a cause.
        for texts in [&ACCEPTED_TEXTS[..], &REFUSED_TEXTS, &SUBSTANTIVE_TEXTS] {
            assert_eq!(first_text(MESSAGE_NOT_SHOWN, texts), None);
        }
    }

    #[test]
    fn json_rpc_errors_are_substantive_only_for_reverts_and_missing_funds() {
        let reverted = json!({"code": 3, "message": "execution reverted"});
        let cases = [
            ("eth_call", reverted.clone(), true),
            ("eth_estimateGas", reverted.clone(), true),
            (
                "eth_call",
                json!({"code": -32000, "message": "execution reverted"}),
                true,
            ),
            (
                "eth_estimateGas",
                json!({"code": -32000, "message": "insufficient funds for gas * price + value"}),
                true,
            ),
            (
                "eth_call",
                json!({"code": -32601, "message": "the method does not exist"}),
                false,
            ),
            (
                "eth_call",
                json!({"code": -32005, "message": "rate limit"}),
                false,
            ),
            ("eth_call", json!({"message": "no code"}), false),
            // Other methods are never refused for a revert or missing funds.
            ("eth_chainId", reverted.clone(), false),
            ("eth_getBalance", reverted.clone(), false),
            ("eth_getTransactionReceipt", reverted, false),
            (
                "eth_blockNumber",
                json!({"code": -32005, "message": "insufficient funds in your plan"}),
                false,
            ),
        ];
        for (method, error, substantive) in cases {
            let attempt: Attempt<()> = error_attempt(method, &error, "https://rpc.example.org");
            assert_eq!(
                matches!(attempt, Attempt::Substantive(_)),
                substantive,
                "{method}: {error}"
            );
        }
    }
}
