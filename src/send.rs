//! `send`: one payment of the native coin or of a token, guarded by the
//! log of sends.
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
use alloy_primitives::{Address, Bytes, TxKind, U256};
use serde_json::{Value, json};

use crate::chains::{Chain, FeeModel, GAS_PRICE_ORACLE, Network};
use crate::cli::{self, TokenChoice};
use crate::erc20::{self, Asset, TokenError};
use crate::keys::{self, WalletSigner};
use crate::output::{self, ErrorCode, Failure, Response, Warning, WarningCode};
use crate::rpc::{self, Broadcast, RpcError, Tried};
use crate::sends::{self, Event, Line, Log, LogError, NATIVE, Outcome, Paths, Record, Transaction};
use crate::tx::{self, FailureKind, L1_FEE_UPPER_BOUND, OPERATOR_FEE, Receipt, TokenPayment};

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

/// The word of `--amount` and of the log for the whole balance.
pub const ALL: &str = "all";

/// The amount of a call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Amount {
    /// Minimal units of the asset.
    Units(U256),
    /// A number in units of the asset, such as `1.5`, parsed with the
    /// decimals that the token contract names.
    Number(String),
    /// The whole balance: of a token; of the native coin, minus the fee
    /// reserve.
    All,
}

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
    /// The asset: the native coin without `--token`.
    pub token: TokenChoice,
    pub amount: Amount,
    pub dry_run: bool,
    /// The hash of `--confirm duplicate:<hash>`, in lower case.
    pub confirm_duplicate: Option<String>,
    /// `--confirm leave-tokens`: all of the native coin may go while
    /// known tokens are left.
    pub confirm_leave_tokens: bool,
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
            .field("token", &self.token)
            .field("amount", &self.amount)
            .field("dry_run", &self.dry_run)
            .field("confirm_duplicate", &self.confirm_duplicate)
            .field("confirm_leave_tokens", &self.confirm_leave_tokens)
            .field("deadline", &self.deadline)
            .finish()
    }
}

/// Runs one `send`. The lock and the log come before anything is read
/// from the chain: a token given by an address that the table does not
/// know is read from its contract only after them.
pub fn send(request: &Request) -> Response {
    let signer = match keys::signer(&request.home, request.env_key.clone()) {
        Ok(signer) => signer,
        Err(error) => return Response::failure(cli::key_failure(error)),
    };
    let owner = signer.address();
    let chain = request.network.chain;
    let paths = Paths::new(&request.home, chain.id, owner);
    let mut client = request.network.client(request.deadline);
    // An asset that needs nothing from the chain is known, and its amount
    // parsed, before the lock; a token given by an address is read from
    // its contract after the lock and the log.
    let early = match &request.token {
        TokenChoice::Contract(contract) => Err(*contract),
        TokenChoice::Native | TokenChoice::Known(_) => match payment(request, &mut client) {
            Ok(payment) => Ok(payment),
            Err(failure) => return Response::failure(failure),
        },
    };
    let _lock = if request.dry_run {
        None
    } else {
        match take_lock(&paths, owner, &chain, request.deadline) {
            Ok(lock) => Some(lock),
            Err(failure) => return Response::failure(failure),
        }
    };
    let log = match read_log(&paths, owner, request.dry_run) {
        Ok(log) => log,
        Err(failure) => return Response::failure(failure),
    };
    let (asset, want) = match early {
        Ok(payment) => payment,
        Err(contract) => match contract_payment(request, contract, &mut client, &log) {
            Ok(payment) => payment,
            Err(failure) => return Response::failure(failure),
        },
    };
    let mut call = Call {
        request,
        paths,
        signer,
        owner,
        chain,
        asset,
        want,
        log,
        writer: None,
        client,
        warnings: Vec::new(),
        hash: None,
        latest: None,
        created: None,
    };
    let result = call.run();
    let mut response = match result {
        Ok(response) => response,
        Err(failure) => Response::failure(with_hash(failure, call.hash.as_deref())),
    };
    let mut warnings = call.warnings;
    warnings.append(&mut response.warnings);
    response.warnings = warnings;
    response
}

/// The asset and the amount of a request. A token given by an address
/// that the table does not know is read from its contract, and the amount
/// is parsed with its decimals.
fn payment(request: &Request, client: &mut rpc::Client) -> Result<(Asset, Want), Failure> {
    let chain = &request.network.chain;
    let asset = cli::resolve(chain, client, &request.token)?;
    let want = match &request.amount {
        Amount::All => Want::All,
        Amount::Units(units) => Want::Units(*units),
        Amount::Number(text) => Want::Units(
            cli::parse_amount(text, asset.decimals())
                .ok_or_else(|| cli::invalid_amount("--amount", asset.decimals()))?,
        ),
    };
    Ok((asset, want))
}

/// The asset and the amount of a payment of the token `contract`, given by
/// an address that the table does not know, once the lock is held and the
/// log is read. Without an unresolved record in the log the call can only
/// make a new record, so its recipient is checked before the contract is
/// read. A failure to read the contract carries the hash of the live
/// record of the same payment when the amount needs no decimals to compare.
fn contract_payment(
    request: &Request,
    contract: Address,
    client: &mut rpc::Client,
    log: &Log,
) -> Result<(Asset, Want), Failure> {
    if log.unresolved().is_empty() {
        check_recipient(request.to, Some(contract))?;
    }
    payment(request, client).map_err(|failure| {
        let amount = match &request.amount {
            Amount::All => Some(ALL.to_owned()),
            Amount::Units(units) => Some(units.to_string()),
            Amount::Number(_) => None,
        };
        let asset = contract.to_checksum(None);
        let hash = amount.and_then(|amount| live_hash(log, request.to, &asset, &amount));
        with_hash(failure, hash.as_deref())
    })
}

/// The last hash of the live record of the payment of `amount` of `asset`
/// to `to`, as the log keeps them.
fn live_hash(log: &Log, to: Address, asset: &str, amount: &str) -> Option<String> {
    log.live()
        .filter(|live| live.same_payment(to, asset, amount))
        .map(|live| live.last().hash.clone())
}

/// `failure` with `hash` in its details, unless it already names a hash.
fn with_hash(mut failure: Failure, hash: Option<&str>) -> Failure {
    if let Some(hash) = hash
        && !failure.details.contains_key("hash")
        && !failure.details.contains_key("hashes")
    {
        failure.details.insert("hash".to_owned(), json!(hash));
    }
    failure
}

/// The recipients that no new payment may go to: the zero address, and
/// the contract of the token paid.
fn check_recipient(to: Address, contract: Option<Address>) -> Result<(), Failure> {
    if to == Address::ZERO {
        return Err(Failure::new(
            ErrorCode::ForbiddenRecipient,
            "the recipient is the zero address; a payment there is lost",
            "check the recipient address",
        ));
    }
    if contract == Some(to) {
        return Err(Failure::new(
            ErrorCode::ForbiddenRecipient,
            "the recipient is the contract of the token itself; tokens sent there are lost",
            "check the recipient address",
        ));
    }
    Ok(())
}

fn io_failure(paths: &Paths, action: &str, error: &std::io::Error) -> Failure {
    Failure::new(
        ErrorCode::IoError,
        format!(
            "cannot {action} the log of sends {}: {error}",
            paths.log.display()
        ),
        "",
    )
}

/// The lock of the log of `owner` on `chain`, waited for until `deadline`.
fn take_lock(
    paths: &Paths,
    owner: Address,
    chain: &Chain,
    deadline: Instant,
) -> Result<sends::Lock, Failure> {
    sends::prepare(paths).map_err(|error| io_failure(paths, "prepare", &error))?;
    sends::lock(paths, deadline).map_err(|error| match error {
        sends::LockError::Busy => Failure::new(
            ErrorCode::Busy,
            format!(
                "another send of {} on {} held the lock until the time of the call ran out",
                owner.to_checksum(None),
                chain.label()
            ),
            "repeat the command when the other send has finished",
        ),
        sends::LockError::Io(error) => io_failure(paths, "lock", &error),
    })
}

/// Reads the log of `owner`. Unless this is a dry run, a torn last line is
/// cut off: its transaction was never sent.
fn read_log(paths: &Paths, owner: Address, dry_run: bool) -> Result<Log, Failure> {
    let log = Log::read(&paths.log).map_err(|error| match error {
        LogError::Io(error) => io_failure(paths, "read", &error),
        LogError::Unreadable { line } => {
            let mut failure = Failure::new(
                ErrorCode::LogUnreadable,
                format!(
                    "line {line} of the log of sends {} cannot be read, or is newer than this \
                     program; nothing was signed",
                    paths.log.display()
                ),
                format!(
                    "compare the recent transactions of {} in a block explorer with the \
                     payments you meant to make; then move {} away and repeat. Without this \
                     file the wallet cannot recognize earlier payments",
                    owner.to_checksum(None),
                    paths.log.display()
                ),
            );
            failure
                .details
                .insert("file".to_owned(), json!(paths.log.display().to_string()));
            failure
        }
    })?;
    if log.torn && !dry_run {
        // Its transaction was never sent: the line is cut before the next
        // one is written.
        sends::truncate(&paths.log, log.complete_len)
            .map_err(|error| io_failure(paths, "repair", &error))?;
    }
    Ok(log)
}

/// What a payment asks for once its asset is known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Want {
    Units(U256),
    All,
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
    /// The balance of the native coin.
    balance: U256,
    /// The balance of the token of a new token payment.
    token_balance: Option<U256>,
    /// The units the transaction pays; for all of the native coin, the
    /// balance minus the reserve, or zero when the reserve takes it all.
    units: U256,
    transaction: TxEip1559,
    reserve: U256,
    /// The known tokens of the chain that the wallet holds, when asked.
    tokens_left: Vec<(Asset, U256)>,
}

/// What the tokens of a transaction are: a number of units, or the whole
/// balance of the asset.
#[derive(Clone, Copy)]
enum Pay {
    Units(U256),
    All,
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
    asset: Asset,
    want: Want,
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
    /// The requested amount as the log keeps it.
    fn amount(&self) -> String {
        match self.want {
            Want::Units(units) => units.to_string(),
            Want::All => ALL.to_owned(),
        }
    }

    /// The asset as the log keeps it.
    fn asset_key(&self) -> String {
        match self.contract() {
            None => NATIVE.to_owned(),
            Some(contract) => contract.to_checksum(None),
        }
    }

    /// The token contract of this payment.
    fn contract(&self) -> Option<Address> {
        match &self.asset {
            Asset::Native { .. } => None,
            Asset::Token { contract, .. } => Some(*contract),
        }
    }

    fn pay(&self) -> Pay {
        match self.want {
            Want::Units(units) => Pay::Units(units),
            Want::All => Pay::All,
        }
    }

    fn native(&self) -> Asset {
        Asset::native(&self.chain)
    }

    fn symbol(&self) -> &'static str {
        self.chain.native_symbol.unwrap_or("of the native coin")
    }

    /// The name of `asset` after an amount in a message.
    fn name_of(&self, asset: &Asset) -> String {
        match asset {
            Asset::Native { .. } => self.symbol().to_owned(),
            Asset::Token {
                symbol: Some(symbol),
                ..
            } => symbol.clone(),
            Asset::Token { contract, .. } => {
                format!("of the token {}", contract.to_checksum(None))
            }
        }
    }

    /// The asset of `record`, when its decimals are known: the native
    /// coin, a token of the table, or the token of this call.
    fn asset_of(&self, record: &Record) -> Option<Asset> {
        match record.token_contract() {
            None => Some(self.native()),
            Some(contract) => match self.chain.token_by_contract(&contract.to_checksum(None)) {
                Some(token) => Some(Asset::known(token)),
                None => (self.contract() == Some(contract)).then(|| self.asset.clone()),
            },
        }
    }

    /// `units` of the asset of `record` in words.
    fn sent_text(&self, record: &Record, units: U256) -> String {
        match (self.asset_of(record), record.token_contract()) {
            (Some(asset), _) => format!(
                "{} {}",
                output::format_units(units, asset.decimals()),
                self.name_of(&asset)
            ),
            (None, Some(contract)) => format!(
                "{units} minimal units of the token {}",
                contract.to_checksum(None)
            ),
            (None, None) => units.to_string(),
        }
    }

    /// The token payment of record `id`, which needs its `Transfer` event.
    fn payment_of(&self, id: u64) -> Option<TokenPayment> {
        let record = self.log.record(id)?;
        record.token_contract().map(|contract| TokenPayment {
            contract,
            from: self.owner,
            to: record.to,
        })
    }

    /// The call after the lock and the log: reconciliation, then the
    /// payment.
    fn run(&mut self) -> Result<Response, Failure> {
        self.note_live_hash();
        let blocked = self.reconcile()?;
        self.note_live_hash();
        if let Some(nonce) = blocked {
            return self.unresolved(nonce);
        }
        let amount = self.amount();
        let asset = self.asset_key();
        match self.log.live().cloned() {
            Some(live) if live.same_payment(self.request.to, &asset, &amount) => self.resume(&live),
            Some(live) => Err(self.pending_failure(&live)),
            None => self.new_record(),
        }
    }

    /// Keeps the last hash of the live record of the same payment for a
    /// failure: a call that found it has a hash to report.
    fn note_live_hash(&mut self) {
        self.hash = live_hash(
            &self.log,
            self.request.to,
            &self.asset_key(),
            &self.amount(),
        );
    }

    fn io_failure(&self, action: &str, error: &std::io::Error) -> Failure {
        io_failure(&self.paths, action, error)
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
                let payment = self.payment_of(*id);
                match self.client.call_at(
                    index,
                    "eth_getTransactionReceipt",
                    json!([hash]),
                    |value| tx::parse_receipt(hash, value, payment.as_ref()),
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
        let done = receipt.failure(self.payment_of(id).as_ref()).is_none();
        let event = if done {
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
            if done {
                self.report_amount_differs(id, hash, receipt);
            }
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
        let sent = self.sent_text(record, record.units_of(&hash));
        let message = format!(
            "an earlier send of {sent} to {} with nonce {} finished: {outcome}, hash {hash}",
            record.to.to_checksum(None),
            record.nonce,
        );
        self.warnings.push(Warning {
            code: WarningCode::PreviousSendFinished,
            message,
        });
    }

    /// Adds `AMOUNT_DIFFERS` for record `id`, a token payment done by its
    /// transaction `hash`, when its `Transfer` events moved another amount
    /// than that transaction asked for.
    fn report_amount_differs(&mut self, id: u64, hash: &str, receipt: &Receipt) {
        let Some(record) = self.log.record(id) else {
            return;
        };
        let Some(moved) = receipt
            .transferred
            .filter(|_| record.token_contract().is_some())
        else {
            return;
        };
        let asked = record.units_of(hash);
        if moved != asked {
            let warning = tx::amount_differs(
                &self.sent_text(record, moved),
                &self.sent_text(record, asked),
                record.to,
            );
            self.warnings.push(warning);
        }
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
        let asset = self.asset_key();
        if may_wait
            && let Some(live) = self.log.live().cloned()
            && live.nonce == nonce
            && live.same_payment(self.request.to, &asset, &amount)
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

    /// The asset of `record`; a token that neither the table nor this call
    /// knows is read from its contract. `None` when the contract no longer
    /// answers its decimals.
    fn read_asset_of(&mut self, record: &Record) -> Result<Option<Asset>, Failure> {
        if let Some(asset) = self.asset_of(record) {
            return Ok(Some(asset));
        }
        let Some(contract) = record.token_contract() else {
            return Ok(None);
        };
        match erc20::read_token(&mut self.client, contract) {
            Ok(asset) => Ok(Some(asset)),
            Err(TokenError::Invalid) => Ok(None),
            Err(TokenError::Rpc(error)) => Err(cli::rpc_failure(&self.chain, error)),
        }
    }

    /// `PREVIOUS_SEND_PENDING` for `live`, the live record of another
    /// payment, with its amount; or the failure to read its token.
    fn pending_failure(&mut self, live: &Record) -> Failure {
        let hash = live.last().hash.clone();
        let sent = match self.read_asset_of(live) {
            Ok(asset) => asset.map(|asset| asset.amount(live.last().transaction.units)),
            Err(failure) => return failure,
        };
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
    /// transaction again, or a replacement when the fees call for one. A
    /// replacement of all of the native coin pays the balance minus its
    /// own reserve.
    fn resume(&mut self, live: &Record) -> Result<Response, Failure> {
        let last = live.last().clone();
        let pay = match self.want {
            Want::All if self.contract().is_none() => Pay::All,
            Want::Units(_) | Want::All => Pay::Units(last.transaction.units),
        };
        let mut action = "resume";
        let mut shown = last.transaction.clone();
        let mut reserve = None;
        let mut replacement = None;
        match self.quote(
            live.nonce,
            Gas::Given(last.transaction.gas_limit),
            pay,
            false,
        ) {
            Ok(quote) => {
                let age = sends::now().saturating_sub(last.time);
                let needed = last.transaction.max_fee
                    < quote.base_fee.saturating_add(quote.node_tip)
                    || (age >= TIP_REPLACEMENT_AGE_SECS && quote.node_tip > last.transaction.tip);
                if needed {
                    match self.native_missing(&quote, pay) {
                        None => {
                            action = "replace";
                            reserve = Some(quote.reserve);
                            shown = transaction_fields(
                                &quote.transaction,
                                &last.transaction,
                                quote.units,
                            );
                            replacement = Some((quote.transaction, quote.units));
                        }
                        Some(missing) => {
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
        if let Some((transaction, units)) = replacement {
            self.sign_and_log(live.id, transaction, units)?;
        }
        self.broadcast_and_wait(live.id, false, true)
    }

    /// The native coin missing for the transaction of `quote`, or `None`
    /// when the balance covers it: the units and the reserve for the native
    /// coin, the reserve alone for a token. All of the native coin needs
    /// at least one wei above the reserve.
    fn native_missing(&self, quote: &Quote, pay: Pay) -> Option<U256> {
        let needed = match (self.contract(), pay) {
            (Some(_), _) => quote.reserve,
            (None, Pay::Units(units)) => units.saturating_add(quote.reserve),
            (None, Pay::All) => quote.reserve.saturating_add(U256::from(1)),
        };
        (quote.balance < needed).then(|| needed - quote.balance)
    }

    /// A new record: the checks before a signature, the fee, the signature.
    fn new_record(&mut self) -> Result<Response, Failure> {
        let to = self.request.to;
        let amount = self.amount();
        check_recipient(to, self.contract())?;
        if let Want::Units(units) = self.want
            && let Some((record, hash)) = self.log.last_payment(to, &self.asset_key(), &amount)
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
                    output::format_units(units, self.asset.decimals()),
                    self.name_of(&self.asset),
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
        let check_tokens = self.contract().is_none()
            && self.want == Want::All
            && !self.request.confirm_leave_tokens;
        let pay = self.pay();
        let quote = self.quote(nonce, Gas::Estimate, pay, check_tokens)?;
        self.check_funds(&quote, pay)?;
        if !quote.tokens_left.is_empty() {
            return Err(self.tokens_left_behind(&quote.tokens_left));
        }
        if to == self.owner {
            self.warnings.push(Warning {
                code: WarningCode::RecipientIsSelf,
                message: format!(
                    "the recipient {} is this wallet itself; only the fee leaves it",
                    to.to_checksum(None)
                ),
            });
        }
        if self.request.dry_run {
            let shown = transaction_fields(
                &quote.transaction,
                &Transaction {
                    to,
                    asset: self.asset_key(),
                    amount,
                    units: quote.units,
                    gas_limit: 0,
                    max_fee: 0,
                    tip: 0,
                    raw: String::new(),
                },
                quote.units,
            );
            return Ok(self.dry_run_response("new", &shown, nonce, Some(quote.reserve)));
        }
        let id = self.log.next_id();
        self.created = Some(id);
        self.sign_and_log(id, quote.transaction, quote.units)?;
        self.broadcast_and_wait(id, true, false)
    }

    /// The checks of the balances before a signature: the asset must cover
    /// the amount, and the native coin the reserve.
    fn check_funds(&self, quote: &Quote, pay: Pay) -> Result<(), Failure> {
        let native = self.native();
        match (quote.token_balance, pay) {
            (Some(balance), Pay::Units(units)) if balance < units => {
                return Err(self.shortfall(
                    ErrorCode::InsufficientFunds,
                    &self.asset,
                    units - balance,
                    quote.reserve,
                    balance,
                    "the amount",
                ));
            }
            (Some(balance), Pay::All) if balance.is_zero() => {
                return Err(self.shortfall(
                    ErrorCode::InsufficientFunds,
                    &self.asset,
                    U256::from(1),
                    quote.reserve,
                    balance,
                    "the smallest amount",
                ));
            }
            _ => {}
        }
        let Some(missing) = self.native_missing(quote, pay) else {
            return Ok(());
        };
        let (code, what) = match (self.contract(), pay) {
            (Some(_), _) => (ErrorCode::InsufficientGas, "the fee reserve"),
            (None, Pay::Units(units)) if quote.balance < units => {
                (ErrorCode::InsufficientFunds, "the amount")
            }
            (None, Pay::Units(_)) => (ErrorCode::InsufficientGas, "the amount and the fee reserve"),
            (None, Pay::All) => (
                ErrorCode::InsufficientGas,
                "the fee reserve and one minimal unit",
            ),
        };
        Err(self.shortfall(code, &native, missing, quote.reserve, quote.balance, what))
    }

    fn tokens_left_behind(&self, tokens: &[(Asset, U256)]) -> Failure {
        let listed: Vec<String> = tokens
            .iter()
            .map(|(asset, units)| {
                format!(
                    "{} {}",
                    output::format_units(*units, asset.decimals()),
                    self.name_of(asset)
                )
            })
            .collect();
        let mut failure = Failure::new(
            ErrorCode::TokensLeftBehind,
            format!(
                "the wallet still holds {}; without the native coin it cannot move them",
                listed.join(", ")
            ),
            "send the tokens first, or pass --confirm leave-tokens",
        );
        failure.details.insert(
            "tokens".to_owned(),
            json!(
                tokens
                    .iter()
                    .map(|(asset, units)| asset.amount(*units))
                    .collect::<Vec<_>>()
            ),
        );
        failure
    }

    fn shortfall(
        &self,
        code: ErrorCode,
        asset: &Asset,
        missing: U256,
        reserve: U256,
        balance: U256,
        what: &str,
    ) -> Failure {
        let name = self.name_of(asset);
        let mut failure = Failure::new(
            code,
            format!(
                "the balance of {} {name} is below {what}",
                output::format_units(balance, asset.decimals()),
            ),
            format!(
                "send at least {} {name} on {} to {}",
                output::format_units(missing, asset.decimals()),
                self.chain.label(),
                self.owner.to_checksum(None)
            ),
        );
        failure
            .details
            .insert("missing".to_owned(), asset.amount(missing));
        failure
            .details
            .insert("fee_reserve".to_owned(), self.native().amount(reserve));
        failure
    }

    /// The numbers of one decision, all from one endpoint whose latest
    /// block is not older than the last block of the log; an endpoint that
    /// lags behind it, or fails a request, is left for the next one. With
    /// `check_tokens`, the balances of the known tokens of the chain too.
    fn quote(
        &mut self,
        nonce: u64,
        gas: Gas,
        pay: Pay,
        check_tokens: bool,
    ) -> Result<Quote, Failure> {
        let mut tried = Vec::new();
        for index in 0..self.client.len() {
            match self.quote_at(index, nonce, gas, pay, check_tokens) {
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

    /// The balance of the wallet in the token `contract` at endpoint
    /// `index`; `None` when the contract refuses the call.
    fn token_balance_at(&mut self, index: usize, contract: Address) -> Result<Option<U256>, Step> {
        let params = json!([{
            "to": contract.to_checksum(None),
            "data": erc20::balance_of_data(self.owner),
        }, "latest"]);
        match self
            .client
            .call_at(index, "eth_call", params, rpc::parse_data)
        {
            Ok(answer) => Ok(erc20::first_word(&answer)),
            Err(RpcError::Substantive { .. }) => Ok(None),
            Err(error) => Err(self.step(index, error)),
        }
    }

    /// The balances of the known tokens of the chain that are not zero.
    /// A balance that cannot be read leaves the endpoint: the check is
    /// never skipped.
    fn tokens_left_at(&mut self, index: usize) -> Result<Vec<(Asset, U256)>, Step> {
        let mut left = Vec::new();
        for token in self.chain.tokens {
            let asset = Asset::known(token);
            let Asset::Token { contract, .. } = asset else {
                continue;
            };
            match self.token_balance_at(index, contract)? {
                Some(units) if units.is_zero() => {}
                Some(units) => left.push((asset, units)),
                None => {
                    return Err(self.next(
                        index,
                        format!("the balance of {} could not be read", token.symbol),
                    ));
                }
            }
        }
        Ok(left)
    }

    fn quote_at(
        &mut self,
        index: usize,
        nonce: u64,
        gas: Gas,
        pay: Pay,
        check_tokens: bool,
    ) -> Result<Quote, Step> {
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
        let contract = self.contract();
        // The balance of the token matters to a new payment only.
        let token_balance = match (contract, gas) {
            (Some(contract), Gas::Estimate) => match self.token_balance_at(index, contract)? {
                Some(units) => Some(units),
                None => return Err(Step::Stop(cli::invalid_token(contract))),
            },
            _ => None,
        };
        let tokens_left = if check_tokens {
            self.tokens_left_at(index)?
        } else {
            Vec::new()
        };
        // The units of a token payment; of the native coin, the value
        // that the estimate and the reserve are computed with.
        let units = match (pay, token_balance) {
            (Pay::Units(units), _) => units,
            (Pay::All, Some(token_balance)) => token_balance,
            (Pay::All, None) => balance,
        };
        let to = self.request.to;
        let (target, value, input) = match contract {
            None => (to, units, Bytes::new()),
            Some(contract) => (
                contract,
                U256::ZERO,
                Bytes::from(erc20::transfer_data(to, units)),
            ),
        };
        let gas_limit = match gas {
            Gas::Given(limit) => limit,
            Gas::Estimate => {
                // With an amount above the balance the node refuses the
                // estimate; it then serves only the shortfall.
                let (value, data) = match (contract, token_balance) {
                    (None, _) if balance < value => (U256::ZERO, input.clone()),
                    (Some(_), Some(held)) if held < units => {
                        (value, Bytes::from(erc20::transfer_data(to, U256::ZERO)))
                    }
                    _ => (value, input.clone()),
                };
                let mut params = json!({
                    "from": self.owner_param(),
                    "to": target.to_checksum(None),
                    "value": format!("{value:#x}"),
                });
                if !data.is_empty() {
                    params["data"] = json!(data.to_string());
                }
                match self.client.call_at(
                    index,
                    "eth_estimateGas",
                    json!([params]),
                    rpc::parse_quantity_u64,
                ) {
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
        let mut transaction = TxEip1559 {
            chain_id: self.chain.id,
            nonce,
            gas_limit,
            max_fee_per_gas: max_fee,
            max_priority_fee_per_gas: signed_tip,
            to: TxKind::Call(target),
            value,
            input,
            ..TxEip1559::default()
        };
        // For all of the native coin the reserve is computed with the
        // whole balance as the value: the encoding of a smaller value is
        // not longer, so the L1 fee of the signed transaction is covered.
        let reserve = self.reserve_at(index, &transaction)?;
        let units = match (contract, pay) {
            (None, Pay::All) => {
                let units = balance.saturating_sub(reserve);
                transaction.value = units;
                units
            }
            _ => units,
        };
        Ok(Quote {
            index,
            base_fee: base,
            node_tip: tip,
            balance,
            token_balance,
            units,
            transaction,
            reserve,
            tokens_left,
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

    /// Signs `transaction`, which pays `units`, for record `id` and writes
    /// its `signed` event, flushed to disk, before anything is sent.
    fn sign_and_log(
        &mut self,
        id: u64,
        transaction: TxEip1559,
        units: U256,
    ) -> Result<(), Failure> {
        let nonce = transaction.nonce;
        let fields = Transaction {
            to: self.request.to,
            asset: self.asset_key(),
            amount: self.amount(),
            units,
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
                let payment = self.payment_of(owner);
                if let Ok(Some((index, receipt))) =
                    tx::find_receipt(&mut self.client, &hash, payment.as_ref())
                {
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
        let units = passed.units_of(hash);
        let fee = receipt.fee.map(|fee| self.native().amount(fee));
        let payment = self.payment_of(owner);
        if let Some(kind) = receipt.failure(payment.as_ref()) {
            let (message, hint) = match kind {
                FailureKind::Reverted => (
                    format!(
                        "the transaction is in block {} but reverted; nothing was paid",
                        receipt.block
                    ),
                    "check the recipient; a contract may refuse the payment",
                ),
                FailureKind::NoTransferEvent => (
                    format!(
                        "the transaction is in block {}, but the token contract shows no \
                         transfer from the wallet to the recipient; the wallet cannot confirm \
                         the payment",
                        receipt.block
                    ),
                    "check the balance of the recipient before you repeat the payment: the \
                     token may have moved it without the event, and a repeat would pay again",
                ),
            };
            let mut failure = Failure::new(ErrorCode::TxFailed, message, hint);
            failure.details.insert("hash".to_owned(), json!(hash));
            failure
                .details
                .insert("failure".to_owned(), json!(kind.name()));
            failure
                .details
                .insert("fee".to_owned(), fee.unwrap_or(Value::Null));
            return Err(failure);
        }
        // A token payment counts what its Transfer events moved.
        let sent = match receipt.transferred.filter(|_| payment.is_some()) {
            Some(moved) => {
                if moved != units {
                    let in_words = |units: U256| {
                        format!(
                            "{} {}",
                            output::format_units(units, self.asset.decimals()),
                            self.name_of(&self.asset)
                        )
                    };
                    let warning = tx::amount_differs(&in_words(moved), &in_words(units), passed.to);
                    self.warnings.push(warning);
                }
                moved
            }
            None => units,
        };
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
            "sent": self.asset.amount(sent),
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
            "sent": self.asset.amount(last.transaction.units),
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
            "sent": self.asset.amount(transaction.units),
            "fee_reserve": reserve.map(|reserve| native.amount(reserve)),
            "gas_limit": transaction.gas_limit,
            "max_fee": transaction.max_fee.to_string(),
            "tip": transaction.tip.to_string(),
            "nonce": nonce,
        }))
    }
}

/// The fields of `unsigned`, which pays `units`, as the log keeps them,
/// with the payment of `base`.
fn transaction_fields(unsigned: &TxEip1559, base: &Transaction, units: U256) -> Transaction {
    Transaction {
        units,
        gas_limit: unsigned.gas_limit,
        max_fee: unsigned.max_fee_per_gas,
        tip: unsigned.max_priority_fee_per_gas,
        ..base.clone()
    }
}

/// The unsigned transaction that the log describes: a payment of the
/// native coin, or a call of `transfer` of the token contract.
fn unsigned_of(chain: &Chain, nonce: u64, transaction: &Transaction) -> TxEip1559 {
    let (to, value, input) = match sends::token_contract(&transaction.asset) {
        None => (transaction.to, transaction.units, Bytes::new()),
        Some(contract) => (
            contract,
            U256::ZERO,
            Bytes::from(erc20::transfer_data(transaction.to, transaction.units)),
        ),
    };
    TxEip1559 {
        chain_id: chain.id,
        nonce,
        gas_limit: transaction.gas_limit,
        max_fee_per_gas: transaction.max_fee,
        max_priority_fee_per_gas: transaction.tip,
        to: TxKind::Call(to),
        value,
        input,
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
