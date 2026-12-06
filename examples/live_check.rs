//! Checks the chain table against the live chains, read-only: every RPC
//! endpoint must report the chain id of its row, and every known token must
//! answer `symbol()` and `decimals()` as the table says. A temporary failure
//! is retried. Exits with 1 when anything does not match or stays
//! unreachable.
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

/// Attempts of each check before a temporary failure counts.
const ATTEMPTS: u32 = 3;
/// The pause between attempts.
const PAUSE: Duration = Duration::from_secs(10);

/// The outcome of one check.
enum Outcome {
    Matches,
    /// The answer differs from the table; retrying will not help.
    Mismatch(String),
    /// No usable answer this time.
    Unreachable(String),
}

fn main() -> ExitCode {
    let mut failures = 0;
    for chain in CHAINS {
        let name = chain.name.unwrap_or_default();
        for url in chain.rpc {
            let outcome = retried(|| endpoint_chain_id(chain, url));
            failures += report(
                &format!("{name} endpoint {url}: chain id {}", chain.id),
                outcome,
            );
        }
        for token in chain.tokens {
            let outcome = retried(|| token_answers(chain, token));
            failures += report(
                &format!(
                    "{name} token {} {}: symbol and {} decimals",
                    token.symbol, token.contract, token.decimals
                ),
                outcome,
            );
        }
    }
    if failures == 0 {
        println!("all checks passed");
        ExitCode::SUCCESS
    } else {
        println!("{failures} checks failed");
        ExitCode::FAILURE
    }
}

/// Runs `check` until it gives an answer, at most [`ATTEMPTS`] times.
fn retried(check: impl Fn() -> Outcome) -> Outcome {
    let mut attempt = 1;
    loop {
        match check() {
            Outcome::Unreachable(reason) if attempt < ATTEMPTS => {
                println!("  attempt {attempt}: {reason}; retrying");
                attempt += 1;
                sleep(PAUSE);
            }
            outcome => return outcome,
        }
    }
}

/// Prints the outcome; returns 1 for a failure.
fn report(what: &str, outcome: Outcome) -> u32 {
    match outcome {
        Outcome::Matches => {
            println!("ok        {what}");
            0
        }
        Outcome::Mismatch(detail) => {
            println!("MISMATCH  {what}: {detail}");
            1
        }
        Outcome::Unreachable(reason) => {
            println!("FAILED    {what}: no usable answer after {ATTEMPTS} attempts: {reason}");
            1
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
