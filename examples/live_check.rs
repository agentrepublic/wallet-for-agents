//! Checks the chain table against the live chains, read-only: every RPC
//! endpoint must report the chain id of its row, and every known token must
//! answer `symbol()` and `decimals()` as the table says. A check without a
//! usable answer is retried after 10, 30 and 60 seconds.
//!
//! Exit codes:
//!
//! - 0: every check matches the table.
//! - 1: at least one answer differs from the table (`MISMATCH`). The table
//!   is wrong; fix it now.
//! - 2: nothing differs, but at least one check got no usable answer even
//!   after the retries (`UNCHECKED`). Run again; when the same endpoint
//!   stays unchecked in two runs in a row, replace it.
//!
//! Run with: cargo run --locked --example live_check

use std::process::ExitCode;
use std::thread::sleep;
use std::time::{Duration, Instant};

use alloy_primitives::Address;
use serde_json::json;
use wallet_for_agents::chains::{CHAINS, Chain, Network, Token};
use wallet_for_agents::erc20::{self, TokenError};
use wallet_for_agents::rpc::{self, Client, RpcError};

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
    /// The answer differs from the table; retrying will not help.
    Mismatch(String),
    /// No usable answer this time.
    Unreachable(String),
}

/// The counts of checks that differ from the table and of checks without a
/// usable answer.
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
    let Totals {
        mismatches,
        unchecked,
    } = totals;
    println!("{mismatches} checks differ from the table, {unchecked} checks got no usable answer");
    if mismatches > 0 {
        println!("result: MISMATCH, the table is wrong");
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
