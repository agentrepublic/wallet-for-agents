//! Checks the chain table against the live chains, read-only: every RPC
//! endpoint must report the chain id of its row, and every known token must
//! answer `symbol()` and `decimals()` as the table says. On each main chain
//! a dry run of `send` from a new, empty wallet must end with
//! `INSUFFICIENT_FUNDS` and a fee reserve above zero; a dry run signs and
//! sends nothing, and the key of that wallet is never printed. A check
//! without a usable answer is retried after 10, 30 and 60 seconds.
//!
//! Exit codes:
//!
//! - 0: every check gives what is expected.
//! - 1: at least one check differs from what is expected (`MISMATCH`): an
//!   answer differs from the table, a dry run of `send` ends another way,
//!   or the wallet for the dry runs cannot be created. The line of each such
//!   check says what differs; fix the table, the code or the environment
//!   now.
//! - 2: nothing differs, but at least one check got no usable answer even
//!   after the retries (`UNCHECKED`). Run again; when the same endpoint
//!   stays unchecked in two runs in a row, replace it.
//!
//! Run with: cargo run --locked --example live_check

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread::sleep;
use std::time::{Duration, Instant};

use alloy_primitives::{Address, U256};
use serde_json::json;
use wallet_for_agents::chains::{self, CHAINS, Chain, MAIN_CHAINS, Network, Token};
use wallet_for_agents::cli::TokenChoice;
use wallet_for_agents::erc20::{self, TokenError};
use wallet_for_agents::output::ErrorCode;
use wallet_for_agents::rpc::{self, Client, RpcError};
use wallet_for_agents::{keys, send};

/// The recipient of the dry runs.
const RECIPIENT: &str = "0x000000000000000000000000000000000000dEaD";

/// The amount of the dry runs: 0.001 of the coin, in wei.
const DRY_RUN_UNITS: u64 = 1_000_000_000_000_000;

/// The pauses before the second, third and fourth attempt of a check that
/// got no usable answer. A rate limit of a public endpoint can last longer
/// than a few seconds.
const PAUSES: [Duration; 3] = [
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(60),
];

/// The outcome of one check.
enum Outcome {
    Matches,
    /// The check differs from what is expected; it is not retried.
    Mismatch(String),
    /// No usable answer this time.
    Unreachable(String),
}

/// The counts of checks that differ from what is expected and of checks
/// without a usable answer.
#[derive(Default)]
struct Totals {
    mismatches: u32,
    unchecked: u32,
}

fn main() -> ExitCode {
    let mut totals = Totals::default();
    for chain in CHAINS {
        let name = chain.name.unwrap_or_default();
        for url in chain.rpc {
            let outcome = retried(|| endpoint_chain_id(chain, url));
            totals.report(
                &format!("{name} endpoint {url}: chain id {}", chain.id),
                outcome,
            );
        }
        for token in chain.tokens {
            let outcome = retried(|| token_answers(chain, token));
            totals.report(
                &format!(
                    "{name} token {} {}: symbol and {} decimals",
                    token.symbol, token.contract, token.decimals
                ),
                outcome,
            );
        }
    }
    match Wallet::create() {
        Ok(wallet) => {
            for name in MAIN_CHAINS {
                let Some(chain) = chains::by_name(name) else {
                    totals.report(
                        &format!("{name}: in the table"),
                        Outcome::Mismatch("the main chain is missing".to_owned()),
                    );
                    continue;
                };
                let outcome = retried(|| empty_wallet_dry_run(chain, &wallet.home));
                totals.report(
                    &format!("{name} send --dry-run from an empty wallet: INSUFFICIENT_FUNDS"),
                    outcome,
                );
            }
        }
        Err(reason) => totals.report(
            "send --dry-run: a new wallet",
            Outcome::Mismatch(format!("no wallet was created: {reason}")),
        ),
    }
    let Totals {
        mismatches,
        unchecked,
    } = totals;
    println!(
        "{mismatches} checks differ from what is expected, {unchecked} checks got no usable answer"
    );
    if mismatches > 0 {
        println!("result: MISMATCH, a check differs from what is expected");
        ExitCode::from(1)
    } else if unchecked > 0 {
        println!("result: UNCHECKED, run again; replace an endpoint unchecked twice in a row");
        ExitCode::from(2)
    } else {
        println!("result: all checks passed");
        ExitCode::SUCCESS
    }
}

/// Runs `check` until it gives an answer, waiting [`PAUSES`] between
/// attempts.
fn retried(check: impl Fn() -> Outcome) -> Outcome {
    let mut pauses = PAUSES.iter();
    let mut attempt = 1;
    loop {
        match check() {
            Outcome::Unreachable(reason) => match pauses.next() {
                Some(pause) => {
                    println!(
                        "  attempt {attempt}: {reason}; retrying in {} s",
                        pause.as_secs()
                    );
                    attempt += 1;
                    sleep(*pause);
                }
                None => return Outcome::Unreachable(reason),
            },
            outcome => return outcome,
        }
    }
}

impl Totals {
    /// Prints the outcome of one check and counts it.
    fn report(&mut self, what: &str, outcome: Outcome) {
        match outcome {
            Outcome::Matches => println!("ok         {what}"),
            Outcome::Mismatch(detail) => {
                println!("MISMATCH   {what}: {detail}");
                self.mismatches += 1;
            }
            Outcome::Unreachable(reason) => {
                println!(
                    "UNCHECKED  {what}: no usable answer after {} attempts: {reason}",
                    PAUSES.len() + 1
                );
                self.unchecked += 1;
            }
        }
    }
}

fn client(chain: &Chain, urls: Vec<String>) -> Client {
    Client::new(chain.id, &urls, Instant::now() + Duration::from_secs(60))
}

fn endpoint_chain_id(chain: &Chain, url: &str) -> Outcome {
    // The client checks the chain id of an endpoint before its first request.
    let mut client = client(chain, vec![url.to_owned()]);
    match client.call("eth_blockNumber", json!([]), rpc::parse_quantity_u64) {
        Ok(_) => Outcome::Matches,
        Err(error) => rpc_outcome(error),
    }
}

fn token_answers(chain: &Chain, token: &Token) -> Outcome {
    let contract: Address = match token.contract.parse() {
        Ok(contract) => contract,
        Err(_) => return Outcome::Mismatch("the table address does not parse".to_owned()),
    };
    let mut client = client(chain, Network::from_table(chain).endpoints);
    let decimals = match erc20::decimals(&mut client, contract) {
        Ok(decimals) => decimals,
        Err(TokenError::Invalid) => {
            return Outcome::Mismatch("the contract does not answer decimals()".to_owned());
        }
        Err(TokenError::Rpc(error)) => return rpc_outcome(error),
    };
    let symbol = match erc20::symbol(&mut client, contract) {
        Ok(symbol) => symbol,
        Err(error) => return rpc_outcome(error),
    };
    if decimals == token.decimals && symbol.as_deref() == Some(token.symbol) {
        Outcome::Matches
    } else {
        Outcome::Mismatch(format!(
            "the contract answers symbol {symbol:?} and {decimals} decimals"
        ))
    }
}

/// A new wallet in a temporary directory, removed when dropped. Only its
/// address is ever shown.
struct Wallet {
    home: PathBuf,
}

impl Wallet {
    fn create() -> Result<Wallet, String> {
        let home = std::env::temp_dir().join(format!(
            "wallet-for-agents-live-check-{}",
            std::process::id()
        ));
        keys::init(&home, None).map_err(|_| "init failed".to_owned())?;
        Ok(Wallet { home })
    }
}

impl Drop for Wallet {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn empty_wallet_dry_run(chain: &Chain, home: &Path) -> Outcome {
    let request = send::Request {
        network: Network::from_table(chain),
        table_endpoints: true,
        home: home.to_path_buf(),
        env_key: None,
        to: RECIPIENT.parse().expect("the recipient parses"),
        token: TokenChoice::Native,
        amount: send::Amount::Units(U256::from(DRY_RUN_UNITS)),
        dry_run: true,
        confirm_duplicate: None,
        confirm_leave_tokens: false,
        deadline: Instant::now() + Duration::from_secs(60),
    };
    let response = send::send(&request);
    match response.result {
        Err(failure) if failure.code == ErrorCode::InsufficientFunds => {
            match failure.details["fee_reserve"]["units"].as_str() {
                Some(units) if units != "0" => Outcome::Matches,
                other => Outcome::Mismatch(format!("the fee reserve is {other:?}")),
            }
        }
        Err(failure) if failure.code == ErrorCode::RpcUnavailable => {
            Outcome::Unreachable(failure.message)
        }
        Err(failure) => Outcome::Mismatch(format!(
            "{}: {}",
            serde_json::to_value(failure.code).unwrap_or_default(),
            failure.message
        )),
        Ok(data) => Outcome::Mismatch(format!("the dry run succeeded: {data}")),
    }
}

fn rpc_outcome(error: RpcError) -> Outcome {
    match error {
        RpcError::WrongChain { host, reported } => {
            Outcome::Mismatch(format!("{host} reports chain id {reported}"))
        }
        RpcError::Substantive { message } => {
            Outcome::Mismatch(format!("the node refuses the call: {message}"))
        }
        RpcError::Unavailable { tried } => Outcome::Unreachable(
            tried
                .iter()
                .map(|tried| format!("{}: {}", tried.host, tried.reason))
                .collect::<Vec<_>>()
                .join("; "),
        ),
    }
}
