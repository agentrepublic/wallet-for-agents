//! `send`: one payment of the native coin, guarded by the log of sends.
//!
//! The order of a call: lock, reconciliation of the log with the chain,
//! checks and the fee, signature, `signed` written to the log and flushed,
//! broadcast to every endpoint whose chain id was checked, wait for a
//! receipt, answer. A repeat of the same command continues the same record
//! with the same nonce, so it cannot pay twice.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Instant;

use alloy_consensus::{SignableTransaction, TxEip1559};
use alloy_primitives::{Address, TxKind, U256};
use serde_json::{Value, json};

use crate::chains::{Chain, FeeModel, GAS_PRICE_ORACLE, Network};
use crate::cli;
use crate::erc20::Asset;
use crate::keys::{self, WalletSigner};
use crate::output::{self, ErrorCode, Failure, Response, Warning, WarningCode};
use crate::rpc::{self, Broadcast, RpcError, Tried};
use crate::sends::{self, Event, Line, Log, LogError, NATIVE, Outcome, Paths, Record, Transaction};
use crate::tx::{self, L1_FEE_UPPER_BOUND, OPERATOR_FEE, Receipt};

const PROGRAM: &str = "wallet-for-agents";

/// How many times the base fee of the latest block `max_fee` allows for.
pub const BASE_FEE_FACTOR: u128 = 2;

/// How many times `getL1FeeUpperBound` the reserve holds on OP Stack.
pub const L1_FEE_FACTOR: u64 = 2;

/// Within this time after the first signature with a nonce, an answer
/// `null` of an endpoint of the table proves that the transactions with
/// it are not in a block, once the endpoint shows the nonce finalized.
pub const DISPLACEMENT_WINDOW_SECS: u64 = 24 * 60 * 60;

/// The age of the last transaction of a record after which a higher tip
/// of the node is a reason to replace it.
pub const TIP_REPLACEMENT_AGE_SECS: u64 = 60;

/// One call of `send`. Its `Debug` form leaves out the key variable.
pub struct Request {
    pub network: Network,
    /// Whether the endpoints are those of the table of chains, not one
    /// given with `--rpc`. Only they prove a transaction displaced by an
    /// answer `null`.
    pub table_endpoints: bool,
    pub home: PathBuf,
    /// The value of the key variable, when it is set.
    pub env_key: Option<OsString>,
    pub to: Address,
    /// The amount in wei.
    pub units: U256,
    pub dry_run: bool,
    /// The hash of `--confirm duplicate:<hash>`, in lower case.
    pub confirm_duplicate: Option<String>,
    pub deadline: Instant,
}

impl std::fmt::Debug for Request {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Request")
            .field("network", &self.network)
            .field("table_endpoints", &self.table_endpoints)
            .field("home", &self.home)
            .field("env_key", &self.env_key.as_ref().map(|_| "set"))
            .field("to", &self.to)
            .field("units", &self.units)
            .field("dry_run", &self.dry_run)
            .field("confirm_duplicate", &self.confirm_duplicate)
            .field("deadline", &self.deadline)
            .finish()
    }
}

/// Runs one `send`.
pub fn send(request: &Request) -> Response {
    let signer = match keys::signer(&request.home, request.env_key.clone()) {
        Ok(signer) => signer,
        Err(error) => return Response::failure(cli::key_failure(error)),
    };
    let owner = signer.address();
    let chain = request.network.chain;
    let mut call = Call {
        request,
        paths: Paths::new(&request.home, chain.id, owner),
        signer,
        owner,
        chain,
        log: Log::default(),
        writer: None,
        client: request.network.client(request.deadline),
        warnings: Vec::new(),
        hash: None,
        latest: None,
        created: None,
    };
    let result = call.run();
    let mut response = match result {
        Ok(response) => response,
        Err(mut failure) => {
            if let Some(hash) = &call.hash
                && !failure.details.contains_key("hash")
                && !failure.details.contains_key("hashes")
            {
                failure.details.insert("hash".to_owned(), json!(hash));
            }
            Response::failure(failure)
        }
    };
    let mut warnings = call.warnings;
    warnings.append(&mut response.warnings);
    response.warnings = warnings;
    response
}

/// The fees of a transaction: `max_fee = 2 x base fee + tip` and the tip
/// of the node. With `previous`, the largest fees the log signed with the
/// same nonce, each is also at least 110 % of the previous one rounded up
/// and at least 1 wei more. `None` when a number overflows.
pub fn fees(
    base_fee: u128,
    node_tip: u128,
    previous: Option<(u128, u128)>,
) -> Option<(u128, u128)> {
    let mut max_fee = base_fee
        .checked_mul(BASE_FEE_FACTOR)?
        .checked_add(node_tip)?;
    let mut tip = node_tip;
    if let Some((old_fee, old_tip)) = previous {
        max_fee = max_fee.max(bump(old_fee)?);
        tip = tip.max(bump(old_tip)?);
    }
    Some((max_fee.max(tip), tip))
}

/// At least 110 % of `value` rounded up, and at least `value + 1`.
fn bump(value: u128) -> Option<u128> {
    value.checked_add(value.div_ceil(10).max(1))
}

/// What the endpoints did with the broadcast of this call.
#[derive(Default)]
struct Spread {
    accepted: bool,
    /// Hosts that refused for good, with the text of the node.
    refusals: Vec<(String, String)>,
    /// Hosts that gave no answer that counts, with the reason.
    silent: Vec<(String, String)>,
}

/// What the receipts of one nonce showed.
enum Found {
    Receipt {
        id: u64,
        hash: String,
        receipt: Receipt,
    },
    /// An endpoint of the table proved that no transaction of the log
    /// with this nonce is in a block.
    Displacement,
    Nothing,
}

/// How the gas limit of a transaction is found.
#[derive(Clone, Copy)]
enum Gas {
    Estimate,
    Given(u64),
}

/// The numbers of one decision, all from one endpoint.
struct Quote {
    index: usize,
    base_fee: u128,
    node_tip: u128,
    balance: U256,
    transaction: TxEip1559,
    reserve: U256,
}

/// Why an endpoint gave no quote.
enum Step {
    /// Ask the next endpoint.
    Next(Vec<Tried>),
    /// The call ends with this failure.
    Stop(Failure),
}

struct Call<'a> {
    request: &'a Request,
    paths: Paths,
    signer: WalletSigner,
    owner: Address,
    chain: Chain,
    log: Log,
    writer: Option<sends::Writer>,
    client: rpc::Client,
    /// `PREVIOUS_SEND_FINISHED` and other warnings of the call.
    warnings: Vec<Warning>,
    /// The hash that a failure of the call carries: of the record this call
    /// signed, or of the live record of the same payment.
    hash: Option<String>,
    /// The largest transaction count in `latest` among the endpoints.
    latest: Option<u64>,
    /// The record this call created.
    created: Option<u64>,
}

impl Call<'_> {
    fn amount(&self) -> String {
        self.request.units.to_string()
    }

    fn native(&self) -> Asset {
        Asset::native(&self.chain)
    }

    fn symbol(&self) -> &'static str {
        self.chain.native_symbol.unwrap_or("of the native coin")
    }

    fn run(&mut self) -> Result<Response, Failure> {
        let _lock = if self.request.dry_run {
            None
        } else {
            Some(self.take_lock()?)
        };
        self.read_log()?;
        self.note_live_hash();
        let blocked = self.reconcile()?;
        self.note_live_hash();
        if let Some(nonce) = blocked {
            return self.unresolved(nonce);
        }
        let amount = self.amount();
        match self.log.live().cloned() {
            Some(live) if live.same_payment(self.request.to, NATIVE, &amount) => self.resume(&live),
            Some(live) => Err(self.pending_failure(&live)),
            None => self.new_record(),
        }
    }

    /// Keeps the last hash of the live record of the same payment for a
    /// failure: a call that found it has a hash to report.
    fn note_live_hash(&mut self) {
        let amount = self.amount();
        self.hash = self
            .log
            .live()
            .filter(|live| live.same_payment(self.request.to, NATIVE, &amount))
            .map(|live| live.last().hash.clone());
    }

    fn take_lock(&self) -> Result<sends::Lock, Failure> {
        sends::prepare(&self.paths).map_err(|error| self.io_failure("prepare", &error))?;
        sends::lock(&self.paths, self.request.deadline).map_err(|error| match error {
            sends::LockError::Busy => Failure::new(
                ErrorCode::Busy,
                format!(
                    "another send of {} on {} held the lock until the time of the call ran out",
                    self.owner.to_checksum(None),
                    self.chain.label()
                ),
                "repeat the command when the other send has finished",
            ),
            sends::LockError::Io(error) => self.io_failure("lock", &error),
        })
    }

    fn io_failure(&self, action: &str, error: &std::io::Error) -> Failure {
        Failure::new(
            ErrorCode::IoError,
            format!(
                "cannot {action} the log of sends {}: {error}",
                self.paths.log.display()
            ),
            "",
        )
    }

    fn read_log(&mut self) -> Result<(), Failure> {
        let log = Log::read(&self.paths.log).map_err(|error| match error {
            LogError::Io(error) => self.io_failure("read", &error),
            LogError::Unreadable { line } => {
                let mut failure = Failure::new(
                    ErrorCode::LogUnreadable,
                    format!(
                        "line {line} of the log of sends {} cannot be read, or is newer than \
                         this program; nothing was signed",
                        self.paths.log.display()
                    ),
                    format!(
                        "compare the recent transactions of {} in a block explorer with the \
                         payments you meant to make; then move {} away and repeat. Without this \
                         file the wallet cannot recognize earlier payments",
                        self.owner.to_checksum(None),
                        self.paths.log.display()
                    ),
                );
                failure.details.insert(
                    "file".to_owned(),
                    json!(self.paths.log.display().to_string()),
                );
                failure
            }
        })?;
        if log.torn && !self.request.dry_run {
            // Its transaction was never sent: the line is cut before the
            // next one is written.
            sends::truncate(&self.paths.log, log.complete_len)
                .map_err(|error| self.io_failure("repair", &error))?;
        }
        self.log = log;
        Ok(())
    }

    /// Appends `line` to the log, flushed to disk, unless this is a dry
    /// run; the records follow it in both cases.
    fn append(&mut self, line: Line) -> Result<(), Failure> {
        if !self.request.dry_run {
            if self.writer.is_none() {
                let writer = sends::Writer::open(&self.paths)
                    .map_err(|error| self.io_failure("write", &error))?;
                self.writer = Some(writer);
            }
            if let Some(writer) = &mut self.writer {
                writer
                    .append(&line)
                    .map_err(|error| self.io_failure("write", &error))?;
            }
        }
        if self.log.apply(&line) {
            Ok(())
        } else {
            Err(Failure::new(
                ErrorCode::Internal,
                "a line of the log of sends does not fit its records",
                "",
            ))
        }
    }

    fn owner_param(&self) -> String {
        self.owner.to_checksum(None)
    }

    fn may_displace(&self, nonce: u64) -> bool {
        self.request.table_endpoints
            && self
                .log
                .first_signed(nonce)
                .is_some_and(|first| sends::now().saturating_sub(first) < DISPLACEMENT_WINDOW_SECS)
    }

    fn unresolved_nonces(&self) -> BTreeSet<u64> {
        self.log
            .unresolved()
            .into_iter()
            .filter_map(|id| self.log.record(id))
            .map(|record| record.nonce)
            .collect()
    }

    /// Looks for the receipts of every unresolved record and settles what
    /// they show. Returns the nonce of an unresolved record that the chain
    /// already used in `latest` without a receipt of the log: no signature
    /// may follow.
    fn reconcile(&mut self) -> Result<Option<u64>, Failure> {
        for nonce in self.unresolved_nonces() {
            let hashes = self.log.unresolved_hashes(nonce);
            let may_displace = self.may_displace(nonce);
            match self.search(nonce, &hashes, may_displace)? {
                Found::Receipt { id, hash, receipt } => {
                    self.settle(nonce, id, &hash, &receipt, true)?;
                }
                Found::Displacement => self.displace(nonce, None, true)?,
                Found::Nothing => {}
            }
        }
        let remaining = self.unresolved_nonces();
        if remaining.is_empty() {
            return Ok(None);
        }
        let latest = self.latest_count()?;
        Ok(remaining.into_iter().find(|nonce| latest > *nonce))
    }

    /// Asks every endpoint for the receipt of each hash. With
    /// `may_displace`, an endpoint is first asked for the transaction count
    /// at the finalized block: if that count is above `nonce` and the same
    /// endpoint then answers `null` for every hash, the transactions of
    /// the log with this nonce are displaced. Answers of different
    /// endpoints are not combined.
    fn search(
        &mut self,
        nonce: u64,
        hashes: &[(u64, String)],
        may_displace: bool,
    ) -> Result<Found, Failure> {
        let mut proof = false;
        for index in 0..self.client.len() {
            let finalized_above = may_displace
                && match self.client.call_at(
                    index,
                    "eth_getTransactionCount",
                    json!([self.owner_param(), "finalized"]),
                    rpc::parse_quantity_u64,
                ) {
                    Ok(count) => count > nonce,
                    Err(error @ RpcError::WrongChain { .. }) => {
                        return Err(cli::rpc_failure(&self.chain, error));
                    }
                    Err(_) => false,
                };
            let mut all_null = true;
            for (id, hash) in hashes {
                match self.client.call_at(
                    index,
                    "eth_getTransactionReceipt",
                    json!([hash]),
                    |value| tx::parse_receipt(hash, value),
                ) {
                    Ok(Some(receipt)) => {
                        return Ok(Found::Receipt {
                            id: *id,
                            hash: hash.clone(),
                            receipt,
                        });
                    }
                    Ok(None) => {}
                    Err(error @ RpcError::WrongChain { .. }) => {
                        return Err(cli::rpc_failure(&self.chain, error));
                    }
                    Err(_) => all_null = false,
                }
            }
            proof |= finalized_above && all_null;
        }
        Ok(if proof {
            Found::Displacement
        } else {
            Found::Nothing
        })
    }

    /// The record `id` is in a block with `hash`; every other unresolved
    /// record with its nonce is displaced.
    fn settle(
        &mut self,
        nonce: u64,
        id: u64,
        hash: &str,
        receipt: &Receipt,
        report: bool,
    ) -> Result<(), Failure> {
        let others: Vec<u64> = self
            .log
            .records
            .iter()
            .filter(|record| {
                record.nonce == nonce && record.id != id && self.log.is_unresolved(record)
            })
            .map(|record| record.id)
            .collect();
        let event = if receipt.success {
            Event::Confirmed {
                block: receipt.block,
            }
        } else {
            Event::Failed {
                block: receipt.block,
            }
        };
        self.append(Line {
            time: sends::now(),
            id,
            nonce,
            hash: hash.to_owned(),
            event,
        })?;
        if report {
            self.report_finished(id);
        }
        self.displace(nonce, Some(&others), report)
    }

    /// Writes `displaced` for the records `only`, or for every unresolved
    /// record with `nonce`.
    fn displace(&mut self, nonce: u64, only: Option<&[u64]>, report: bool) -> Result<(), Failure> {
        let ids: Vec<u64> = match only {
            Some(ids) => ids.to_vec(),
            None => self
                .log
                .records
                .iter()
                .filter(|record| record.nonce == nonce && self.log.is_unresolved(record))
                .map(|record| record.id)
                .collect(),
        };
        for id in ids {
            let Some(hash) = self.log.record(id).map(|record| record.last().hash.clone()) else {
                continue;
            };
            self.append(Line {
                time: sends::now(),
                id,
                nonce,
                hash,
                event: Event::Displaced,
            })?;
            if report {
                self.report_finished(id);
            }
        }
        Ok(())
    }

    /// Adds `PREVIOUS_SEND_FINISHED` for record `id`, unless this call
    /// created it.
    fn report_finished(&mut self, id: u64) {
        if self.created == Some(id) {
            return;
        }
        let Some(record) = self.log.record(id) else {
            return;
        };
        let (outcome, hash) = match &record.outcome {
            Some(Outcome::Confirmed { hash, .. }) => ("confirmed", hash.clone()),
            Some(Outcome::Failed { hash, .. }) => ("failed", hash.clone()),
            Some(Outcome::Displaced) => ("displaced", record.last().hash.clone()),
            Some(Outcome::Rejected) | None => return,
        };
        let sent = record_units(record).map_or_else(
            || record.amount.clone(),
            |units| output::format_units(units, crate::chains::NATIVE_DECIMALS),
        );
        let message = format!(
            "an earlier send of {sent} {} to {} with nonce {} finished: {outcome}, hash {hash}",
            self.symbol(),
            record.to.to_checksum(None),
            record.nonce,
        );
        self.warnings.push(Warning {
            code: WarningCode::PreviousSendFinished,
            message,
        });
    }

    /// The largest transaction count in `latest` among the endpoints that
    /// answered.
    fn latest_count(&mut self) -> Result<u64, Failure> {
        if let Some(count) = self.latest {
            return Ok(count);
        }
        let mut best: Option<u64> = None;
        let mut tried = Vec::new();
        for index in 0..self.client.len() {
            match self.client.call_at(
                index,
                "eth_getTransactionCount",
                json!([self.owner_param(), "latest"]),
                rpc::parse_quantity_u64,
            ) {
                Ok(count) => best = Some(best.map_or(count, |best| best.max(count))),
                Err(RpcError::Unavailable { tried: more }) => tried.extend(more),
                Err(RpcError::Substantive { message }) => tried.push(Tried {
                    host: self.client.host(index).to_owned(),
                    reason: message,
                }),
                Err(error @ RpcError::WrongChain { .. }) => {
                    return Err(cli::rpc_failure(&self.chain, error));
                }
            }
        }
        let count =
            best.ok_or_else(|| cli::rpc_failure(&self.chain, RpcError::Unavailable { tried }))?;
        self.latest = Some(count);
        Ok(count)
    }

    /// An unresolved record whose nonce the chain already used without a
    /// receipt of the log: the call with the same payment only waits while
    /// the table may still prove a displacement; any other call fails.
    fn unresolved(&mut self, nonce: u64) -> Result<Response, Failure> {
        let may_wait = self.may_displace(nonce);
        let amount = self.amount();
        if may_wait
            && let Some(live) = self.log.live().cloned()
            && live.nonce == nonce
            && live.same_payment(self.request.to, NATIVE, &amount)
        {
            if self.request.dry_run {
                let last = live.last().transaction.clone();
                return Ok(self.dry_run_response("resume", &last, nonce, None));
            }
            return self.wait(live.id, &Spread::default(), true);
        }
        let hashes: Vec<String> = self
            .log
            .unresolved_hashes(nonce)
            .into_iter()
            .map(|(_, hash)| hash)
            .collect();
        let hint = if may_wait {
            "the previous payment may have gone through; repeat this command in 30 minutes and do \
             not pay another way before that"
                .to_owned()
        } else {
            format!(
                "look up the hashes in a block explorer. If one is there, the payment went \
                 through: repeat with --rpc of an endpoint that shows its receipt. If none is \
                 there, move {} away and repeat. Without this file the wallet cannot recognize \
                 earlier payments",
                self.paths.log.display()
            )
        };
        let mut failure = Failure::new(
            ErrorCode::PreviousSendUnresolved,
            format!(
                "an earlier send with nonce {nonce} may have gone through: the chain has used \
                 that nonce, and no endpoint shows a receipt of its transactions"
            ),
            hint,
        );
        failure.details.insert("hashes".to_owned(), json!(hashes));
        failure.details.insert(
            "file".to_owned(),
            json!(self.paths.log.display().to_string()),
        );
        Err(failure)
    }

    fn pending_failure(&self, live: &Record) -> Failure {
        let hash = live.last().hash.clone();
        let sent = record_units(live).map(|units| self.native().amount(units));
        let mut failure = Failure::new(
            ErrorCode::PreviousSendPending,
            format!(
                "an earlier send to {} with other parameters is not finished",
                live.to.to_checksum(None)
            ),
            format!(
                "repeat that send, or wait: {PROGRAM} tx {hash} --chain {} --wait",
                self.chain.label()
            ),
        );
        failure.details.insert("hash".to_owned(), json!(hash));
        failure
            .details
            .insert("to".to_owned(), json!(live.to.to_checksum(None)));
        failure
            .details
            .insert("amount".to_owned(), sent.unwrap_or(Value::Null));
        failure
    }

    /// Continues the live record of the same payment: sends its last
    /// transaction again, or a replacement when the fees call for one.
    fn resume(&mut self, live: &Record) -> Result<Response, Failure> {
        let last = live.last().clone();
        let units = last.transaction.units;
        let mut action = "resume";
        let mut shown = last.transaction.clone();
        let mut reserve = None;
        let mut replacement = None;
        match self.quote(live.nonce, Gas::Given(last.transaction.gas_limit), units) {
            Ok(quote) => {
                let age = sends::now().saturating_sub(last.time);
                let needed = last.transaction.max_fee
                    < quote.base_fee.saturating_add(quote.node_tip)
                    || (age >= TIP_REPLACEMENT_AGE_SECS && quote.node_tip > last.transaction.tip);
                if needed {
                    let total = units.checked_add(quote.reserve);
                    match total {
                        Some(total) if quote.balance >= total => {
                            action = "replace";
                            reserve = Some(quote.reserve);
                            shown = transaction_fields(&quote.transaction, &last.transaction);
                            replacement = Some(quote.transaction);
                        }
                        _ => {
                            let missing = units
                                .saturating_add(quote.reserve)
                                .saturating_sub(quote.balance);
                            self.warnings.push(Warning {
                                code: WarningCode::ReplacementUnaffordable,
                                message: format!(
                                    "the fees have risen, but a replacement needs {} {} more; \
                                     the transaction already signed is sent again",
                                    output::format_units(missing, crate::chains::NATIVE_DECIMALS),
                                    self.symbol()
                                ),
                            });
                        }
                    }
                }
                if reserve.is_none() {
                    let unsigned = unsigned_of(&self.chain, live.nonce, &last.transaction);
                    reserve = self.reserve_at(quote.index, &unsigned).ok();
                }
            }
            Err(failure) if failure.code == ErrorCode::WrongChain => return Err(failure),
            // Without the numbers there is no replacement.
            Err(_) => {}
        }
        if self.request.dry_run {
            return Ok(self.dry_run_response(action, &shown, live.nonce, reserve));
        }
        if let Some(transaction) = replacement {
            self.sign_and_log(live.id, transaction)?;
        }
        self.broadcast_and_wait(live.id, false, true)
    }

    /// A new record: the checks before a signature, the fee, the signature.
    fn new_record(&mut self) -> Result<Response, Failure> {
        let to = self.request.to;
        let units = self.request.units;
        let amount = self.amount();
        if to == Address::ZERO {
            return Err(Failure::new(
                ErrorCode::ForbiddenRecipient,
                "the recipient is the zero address; a payment there is lost",
                "check the recipient address",
            ));
        }
        if let Some((record, hash)) = self.log.last_payment(to, NATIVE, &amount)
            && self.request.confirm_duplicate.as_deref() != Some(hash)
        {
            let time = record
                .signatures
                .iter()
                .find(|signature| signature.hash == hash)
                .map(|signature| sends::format_time(signature.time));
            let mut failure = Failure::new(
                ErrorCode::DuplicatePayment,
                format!(
                    "the same payment of {} {} to {} is already done",
                    output::format_units(units, crate::chains::NATIVE_DECIMALS),
                    self.symbol(),
                    to.to_checksum(None)
                ),
                format!(
                    "this payment is already done; if you were retrying, stop here. To pay \
                     again: --confirm duplicate:{hash}"
                ),
            );
            failure.details.insert("hash".to_owned(), json!(hash));
            failure.details.insert("time".to_owned(), json!(time));
            return Err(failure);
        }
        let latest = self.latest_count()?;
        let nonce = latest.max(self.log.next_nonce());
        let quote = self.quote(nonce, Gas::Estimate, units)?;
        let needed = units.saturating_add(quote.reserve);
        if quote.balance < needed {
            let code = if quote.balance < units {
                ErrorCode::InsufficientFunds
            } else {
                ErrorCode::InsufficientGas
            };
            return Err(self.shortfall(code, needed - quote.balance, quote.reserve, quote.balance));
        }
        if self.request.dry_run {
            let shown = transaction_fields(
                &quote.transaction,
                &Transaction {
                    to,
                    asset: NATIVE.to_owned(),
                    amount,
                    units,
                    gas_limit: 0,
                    max_fee: 0,
                    tip: 0,
                    raw: String::new(),
                },
            );
            return Ok(self.dry_run_response("new", &shown, nonce, Some(quote.reserve)));
        }
        let id = self.log.next_id();
        self.created = Some(id);
        self.sign_and_log(id, quote.transaction)?;
        self.broadcast_and_wait(id, true, false)
    }

    fn shortfall(&self, code: ErrorCode, missing: U256, reserve: U256, balance: U256) -> Failure {
        let native = self.native();
        let missing_text = output::format_units(missing, crate::chains::NATIVE_DECIMALS);
        let what = if code == ErrorCode::InsufficientFunds {
            "the amount"
        } else {
            "the amount and the fee reserve"
        };
        let mut failure = Failure::new(
            code,
            format!(
                "the balance of {} {} is below {what}",
                output::format_units(balance, crate::chains::NATIVE_DECIMALS),
                self.symbol()
            ),
            format!(
                "send at least {missing_text} {} on {} to {}",
                self.symbol(),
                self.chain.label(),
                self.owner.to_checksum(None)
            ),
        );
        failure
            .details
            .insert("missing".to_owned(), native.amount(missing));
        failure
            .details
            .insert("fee_reserve".to_owned(), native.amount(reserve));
        failure
    }

    /// The numbers of one decision, all from one endpoint whose latest
    /// block is not older than the last block of the log; an endpoint that
    /// lags behind it, or fails a request, is left for the next one.
    fn quote(&mut self, nonce: u64, gas: Gas, units: U256) -> Result<Quote, Failure> {
        let mut tried = Vec::new();
        for index in 0..self.client.len() {
            match self.quote_at(index, nonce, gas, units) {
                Ok(quote) => return Ok(quote),
                Err(Step::Next(more)) => tried.extend(more),
                Err(Step::Stop(failure)) => return Err(failure),
            }
        }
        Err(cli::rpc_failure(
            &self.chain,
            RpcError::Unavailable { tried },
        ))
    }

    fn step(&self, index: usize, error: RpcError) -> Step {
        match error {
            RpcError::Unavailable { tried } => Step::Next(tried),
            RpcError::Substantive { message } => Step::Next(vec![Tried {
                host: self.client.host(index).to_owned(),
                reason: message,
            }]),
            error @ RpcError::WrongChain { .. } => Step::Stop(cli::rpc_failure(&self.chain, error)),
        }
    }

    fn next(&self, index: usize, reason: impl Into<String>) -> Step {
        Step::Next(vec![Tried {
            host: self.client.host(index).to_owned(),
            reason: reason.into(),
        }])
    }

    fn quote_at(&mut self, index: usize, nonce: u64, gas: Gas, units: U256) -> Result<Quote, Step> {
        let min_block = self.log.last_block().unwrap_or(0);
        let (number, base_fee) = self
            .client
            .call_at(
                index,
                "eth_getBlockByNumber",
                json!(["latest", false]),
                parse_block,
            )
            .map_err(|error| self.step(index, error))?;
        let Some(base_fee) = base_fee else {
            return Err(Step::Stop(Failure::new(
                ErrorCode::UnsupportedChain,
                format!(
                    "the latest block of {} has no base fee: the wallet supports only chains with \
                     EIP-1559 fees",
                    self.chain.label()
                ),
                "",
            )));
        };
        if number < min_block {
            return Err(self.next(
                index,
                format!(
                    "its latest block {number} is older than block {min_block} of an earlier send"
                ),
            ));
        }
        let node_tip = self
            .client
            .call_at(
                index,
                "eth_maxPriorityFeePerGas",
                json!([]),
                rpc::parse_quantity_u256,
            )
            .map_err(|error| self.step(index, error))?;
        let balance = self
            .client
            .call_at(
                index,
                "eth_getBalance",
                json!([self.owner_param(), "latest"]),
                rpc::parse_quantity_u256,
            )
            .map_err(|error| self.step(index, error))?;
        let gas_limit = match gas {
            Gas::Given(limit) => limit,
            Gas::Estimate => {
                // With a value above the balance the node refuses the
                // estimate; it then serves only the shortfall.
                let value = if balance >= units { units } else { U256::ZERO };
                let params = json!([{
                    "from": self.owner_param(),
                    "to": self.request.to.to_checksum(None),
                    "value": format!("{value:#x}"),
                }]);
                match self
                    .client
                    .call_at(index, "eth_estimateGas", params, rpc::parse_quantity_u64)
                {
                    Ok(limit) => limit,
                    // Not a revert: the estimate cannot serve, and the
                    // checks below need it.
                    Err(RpcError::Substantive { message })
                        if message.to_ascii_lowercase().contains("insufficient funds") =>
                    {
                        return Err(self.next(index, message));
                    }
                    Err(RpcError::Substantive { message }) => {
                        let mut failure = Failure::new(
                            ErrorCode::TransferWouldFail,
                            format!("the node expects the transfer to fail: {message}"),
                            "check the recipient; a contract may refuse the payment",
                        );
                        failure.details.insert("reason".to_owned(), json!(message));
                        return Err(Step::Stop(failure));
                    }
                    Err(error) => return Err(self.step(index, error)),
                }
            }
        };
        let out_of_range = |call: &Self| call.next(index, "a fee is out of range");
        let base = u128::try_from(base_fee).map_err(|_| out_of_range(self))?;
        let tip = u128::try_from(node_tip).map_err(|_| out_of_range(self))?;
        let (max_fee, signed_tip) =
            fees(base, tip, self.log.largest_fees(nonce)).ok_or_else(|| out_of_range(self))?;
        let transaction = TxEip1559 {
            chain_id: self.chain.id,
            nonce,
            gas_limit,
            max_fee_per_gas: max_fee,
            max_priority_fee_per_gas: signed_tip,
            to: TxKind::Call(self.request.to),
            value: units,
            ..TxEip1559::default()
        };
        let reserve = self.reserve_at(index, &transaction)?;
        Ok(Quote {
            index,
            base_fee: base,
            node_tip: tip,
            balance,
            transaction,
            reserve,
        })
    }

    /// The reserve of `transaction`: gas limit x `max_fee`; on OP Stack
    /// plus 2 x `getL1FeeUpperBound(length of the unsigned transaction)`
    /// and `getOperatorFee(gas limit)` of the `GasPriceOracle`, asked at
    /// endpoint `index`.
    fn reserve_at(&mut self, index: usize, transaction: &TxEip1559) -> Result<U256, Step> {
        let out_of_range = |call: &Self| call.next(index, "the fee reserve is out of range");
        let mut reserve = U256::from(transaction.gas_limit)
            .checked_mul(U256::from(transaction.max_fee_per_gas))
            .ok_or_else(|| out_of_range(self))?;
        if self.chain.fee_model == FeeModel::OpStack {
            let length = transaction.encoded_for_signing().len();
            let l1 = self.oracle_at(index, L1_FEE_UPPER_BOUND, U256::from(length))?;
            let operator =
                self.oracle_at(index, OPERATOR_FEE, U256::from(transaction.gas_limit))?;
            reserve = l1
                .checked_mul(U256::from(L1_FEE_FACTOR))
                .and_then(|l1| reserve.checked_add(l1))
                .and_then(|sum| sum.checked_add(operator))
                .ok_or_else(|| out_of_range(self))?;
        }
        Ok(reserve)
    }

    fn oracle_at(&mut self, index: usize, selector: [u8; 4], argument: U256) -> Result<U256, Step> {
        let mut data = selector.to_vec();
        data.extend_from_slice(&argument.to_be_bytes::<32>());
        let params = json!([{
            "to": GAS_PRICE_ORACLE,
            "data": format!("0x{}", alloy_primitives::hex::encode(data)),
        }, "latest"]);
        let answer = match self
            .client
            .call_at(index, "eth_call", params, rpc::parse_data)
        {
            Ok(answer) => answer,
            Err(RpcError::Substantive { .. }) => {
                return Err(self.next(index, "the gas price oracle did not answer"));
            }
            Err(error) => return Err(self.step(index, error)),
        };
        answer
            .get(..32)
            .map(U256::from_be_slice)
            .ok_or_else(|| self.next(index, "the gas price oracle did not answer"))
    }

    /// Signs `transaction` for record `id` and writes its `signed` event,
    /// flushed to disk, before anything is sent.
    fn sign_and_log(&mut self, id: u64, transaction: TxEip1559) -> Result<(), Failure> {
        let nonce = transaction.nonce;
        let fields = Transaction {
            to: self.request.to,
            asset: NATIVE.to_owned(),
            amount: self.amount(),
            units: transaction.value,
            gas_limit: transaction.gas_limit,
            max_fee: transaction.max_fee_per_gas,
            tip: transaction.max_priority_fee_per_gas,
            raw: String::new(),
        };
        let signed = self
            .signer
            .sign(transaction)
            .map_err(|message| Failure::new(ErrorCode::Internal, message, ""))?;
        let mut raw = Vec::new();
        signed.eip2718_encode(&mut raw);
        let hash = format!(
            "0x{}",
            alloy_primitives::hex::encode(signed.hash().as_slice())
        );
        self.hash = Some(hash.clone());
        self.append(Line {
            time: sends::now(),
            id,
            nonce,
            hash,
            event: Event::Signed(Transaction {
                raw: format!("0x{}", alloy_primitives::hex::encode(raw)),
                ..fields
            }),
        })
    }

    /// Sends the last transaction of record `id` to every endpoint whose
    /// chain id was checked in this call, then waits for a receipt.
    fn broadcast_and_wait(
        &mut self,
        id: u64,
        created_now: bool,
        resumed: bool,
    ) -> Result<Response, Failure> {
        let record = self.record(id)?;
        let last = record.last().clone();
        let participants: Vec<usize> = (0..self.client.len())
            .filter(|index| self.client.is_checked(*index))
            .collect();
        let mut spread = Spread::default();
        for &index in &participants {
            let host = self.client.host(index).to_owned();
            match self.client.send_raw_at(index, &last.transaction.raw) {
                Broadcast::Accepted => spread.accepted = true,
                Broadcast::Refused(text) => spread.refusals.push((host, text)),
                Broadcast::Unknown(reason) => spread.silent.push((host, reason)),
            }
        }
        if spread.accepted && !record.accepted.contains(&last.hash) {
            self.append(Line {
                time: sends::now(),
                id,
                nonce: record.nonce,
                hash: last.hash.clone(),
                event: Event::Accepted,
            })?;
        }
        let ever_accepted = spread.accepted || !record.accepted.is_empty();
        let all_refused = !participants.is_empty() && spread.refusals.len() == participants.len();
        let whole_list = participants.len() == self.client.len();
        if !ever_accepted && all_refused && (created_now || whole_list) {
            self.append(Line {
                time: sends::now(),
                id,
                nonce: record.nonce,
                hash: last.hash.clone(),
                event: Event::Rejected,
            })?;
            let refusals: Vec<Value> = spread
                .refusals
                .iter()
                .map(|(host, text)| json!({"host": host, "message": text}))
                .collect();
            let listed: Vec<String> = spread
                .refusals
                .iter()
                .map(|(host, text)| format!("{host}: {text}"))
                .collect();
            let mut failure = Failure::new(
                ErrorCode::SendRejected,
                format!(
                    "every endpoint refused the transaction: {}",
                    listed.join("; ")
                ),
                format!(
                    "fix the cause and repeat the same command: it cannot pay twice. Before \
                     paying another way check: {PROGRAM} tx {} --chain {}",
                    last.hash,
                    self.chain.label()
                ),
            );
            failure.details.insert("hash".to_owned(), json!(last.hash));
            failure
                .details
                .insert("refusals".to_owned(), json!(refusals));
            return Err(failure);
        }
        self.wait(id, &spread, resumed)
    }

    fn record(&self, id: u64) -> Result<Record, Failure> {
        self.log
            .record(id)
            .cloned()
            .ok_or_else(|| Failure::new(ErrorCode::Internal, "a record of the log is missing", ""))
    }

    /// Waits for a receipt of any transaction the log signed with the
    /// nonce of record `id`, until the deadline.
    fn wait(&mut self, id: u64, spread: &Spread, resumed: bool) -> Result<Response, Failure> {
        let nonce = self.record(id)?.nonce;
        loop {
            for (owner, hash) in self.log.unresolved_hashes(nonce) {
                // A failed request does not end the wait.
                if let Ok(Some((index, receipt))) = tx::find_receipt(&mut self.client, &hash) {
                    return self.finish(id, owner, &hash, index, &receipt, spread, resumed);
                }
            }
            if !cli::pause(self.request.deadline) {
                break;
            }
        }
        self.unknown(id, spread, resumed)
    }

    /// A receipt of `hash`, a transaction of record `owner`, appeared while
    /// record `id` waited.
    #[allow(clippy::too_many_arguments)]
    fn finish(
        &mut self,
        id: u64,
        owner: u64,
        hash: &str,
        index: usize,
        receipt: &Receipt,
        spread: &Spread,
        resumed: bool,
    ) -> Result<Response, Failure> {
        let current = self.record(id)?;
        self.settle(current.nonce, owner, hash, receipt, false)?;
        let passed = self.record(owner)?;
        if owner != id && !passed.same_payment(current.to, &current.asset, &current.amount) {
            // Another payment took the nonce; a repeat sends this one with
            // the next nonce.
            return self.unknown(id, spread, resumed);
        }
        let native = self.native();
        let units = passed
            .signatures
            .iter()
            .find(|signature| signature.hash == hash)
            .map_or(self.request.units, |signature| signature.transaction.units);
        let fee = receipt.fee.map(|fee| native.amount(fee));
        if !receipt.success {
            let mut failure = Failure::new(
                ErrorCode::TxFailed,
                format!(
                    "the transaction is in block {} but reverted; nothing was paid",
                    receipt.block
                ),
                "check the recipient; a contract may refuse the payment",
            );
            failure.details.insert("hash".to_owned(), json!(hash));
            failure
                .details
                .insert("failure".to_owned(), json!("reverted"));
            failure
                .details
                .insert("fee".to_owned(), fee.unwrap_or(Value::Null));
            return Err(failure);
        }
        let confirmations = tx::confirmations(&mut self.client, index, receipt.block).unwrap_or(1);
        Ok(Response::success(json!({
            "hash": hash,
            "chain": self.chain.caip2(),
            "status": "confirmed",
            "confirmations": confirmations,
            "block": receipt.block,
            "explorer": self.explorer(hash),
            "from": self.owner.to_checksum(None),
            "to": passed.to.to_checksum(None),
            "sent": native.amount(units),
            "fee": fee,
            "nonce": passed.nonce,
            "resumed": resumed,
        })))
    }

    fn explorer(&self, hash: &str) -> Option<String> {
        self.chain.explorer.map(|prefix| format!("{prefix}{hash}"))
    }

    /// The answer when no receipt appeared in time: the hash, status
    /// `unknown` and `STATUS_UNKNOWN`.
    fn unknown(&mut self, id: u64, spread: &Spread, resumed: bool) -> Result<Response, Failure> {
        let record = self.record(id)?;
        let last = record.last().clone();
        let mut message = format!(
            "not confirmed yet; repeating the same command is safe; check with: {PROGRAM} tx {} \
             --chain {} --wait",
            last.hash,
            self.chain.label()
        );
        if !spread.refusals.is_empty() {
            let refused: Vec<String> = spread
                .refusals
                .iter()
                .map(|(host, text)| format!("{host} ({text})"))
                .collect();
            message.push_str(&format!("; refused by: {}", refused.join(", ")));
            if !spread.silent.is_empty() {
                let silent: Vec<&str> = spread
                    .silent
                    .iter()
                    .map(|(host, _)| host.as_str())
                    .collect();
                message.push_str(&format!("; no answer from: {}", silent.join(", ")));
            }
        }
        let mut response = Response::success(json!({
            "hash": last.hash,
            "chain": self.chain.caip2(),
            "status": "unknown",
            "confirmations": 0,
            "block": null,
            "explorer": self.explorer(&last.hash),
            "from": self.owner.to_checksum(None),
            "to": record.to.to_checksum(None),
            "sent": self.native().amount(last.transaction.units),
            "fee": null,
            "nonce": record.nonce,
            "resumed": resumed,
        }));
        response.warnings.push(Warning {
            code: WarningCode::StatusUnknown,
            message,
        });
        Ok(response)
    }

    fn dry_run_response(
        &self,
        action: &str,
        transaction: &Transaction,
        nonce: u64,
        reserve: Option<U256>,
    ) -> Response {
        let native = self.native();
        Response::success(json!({
            "dry_run": true,
            "action": action,
            "sent": native.amount(transaction.units),
            "fee_reserve": reserve.map(|reserve| native.amount(reserve)),
            "gas_limit": transaction.gas_limit,
            "max_fee": transaction.max_fee.to_string(),
            "tip": transaction.tip.to_string(),
            "nonce": nonce,
        }))
    }
}

/// The units of the record's transactions, when it asked for a number.
fn record_units(record: &Record) -> Option<U256> {
    record.amount.parse().ok()
}

/// The fields of `unsigned` as the log keeps them, with the payment of
/// `base`.
fn transaction_fields(unsigned: &TxEip1559, base: &Transaction) -> Transaction {
    Transaction {
        units: unsigned.value,
        gas_limit: unsigned.gas_limit,
        max_fee: unsigned.max_fee_per_gas,
        tip: unsigned.max_priority_fee_per_gas,
        ..base.clone()
    }
}

/// The unsigned transaction that the log describes.
fn unsigned_of(chain: &Chain, nonce: u64, transaction: &Transaction) -> TxEip1559 {
    TxEip1559 {
        chain_id: chain.id,
        nonce,
        gas_limit: transaction.gas_limit,
        max_fee_per_gas: transaction.max_fee,
        max_priority_fee_per_gas: transaction.tip,
        to: TxKind::Call(transaction.to),
        value: transaction.units,
        ..TxEip1559::default()
    }
}

/// The number and the base fee of a block; the base fee is `None` when
/// the block has none.
fn parse_block(value: &Value) -> Option<(u64, Option<U256>)> {
    let block = value.as_object()?;
    let number = rpc::parse_quantity_u64(block.get("number")?)?;
    let base_fee = match block.get("baseFeePerGas") {
        None | Some(Value::Null) => None,
        Some(fee) => Some(rpc::parse_quantity_u256(fee)?),
    };
    Some((number, base_fee))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fees_follow_the_base_fee_and_the_tip_of_the_node() {
        assert_eq!(fees(100, 7, None), Some((207, 7)));
        assert_eq!(fees(100, 0, None), Some((200, 0)));
        assert_eq!(fees(u128::MAX, 0, None), None);
    }

    #[test]
    fn fees_of_a_used_nonce_rise_by_a_tenth_rounded_up_and_at_least_one_wei() {
        // Previous tip 0 and 1: at least 1 and 2.
        assert_eq!(fees(100, 0, Some((200, 0))), Some((220, 1)));
        assert_eq!(fees(100, 0, Some((200, 1))), Some((220, 2)));
        // 110 % of 205 is 225.5, rounded up to 226; of 11 it is 12.1 -> 13.
        assert_eq!(fees(100, 5, Some((205, 11))), Some((226, 13)));
        // The current numbers win when they are higher.
        assert_eq!(fees(1000, 50, Some((205, 11))), Some((2050, 50)));
        // The tip never exceeds max_fee.
        assert_eq!(fees(0, 0, Some((10, 10))), Some((11, 11)));
    }
}
