//! The log of sends: one JSON line per event in a file per chain and
//! address, and the lock that lets one send of that pair run at a time.
//!
//! A record is one payment. Its first `signed` event fixes the nonce and
//! the parameters; a later `signed` with the same id is a replacement. The
//! state of a record follows from its events: it is live until it gets
//! `confirmed`, `failed`, `displaced` or `rejected`, and after `rejected`
//! a later `confirmed`, `failed` or `displaced` takes effect.

use std::fs::{self, DirBuilder, File, OpenOptions, Permissions, TryLockError};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use alloy_primitives::{Address, U256};
use serde_json::{Map, Value, json};

/// The version of the line format that this program writes and reads.
pub const VERSION: u64 = 1;

/// The directory of the logs inside the data directory.
pub const DIR: &str = "sends";

/// The asset of a payment in the native coin.
pub const NATIVE: &str = "native";

const DIR_MODE: u32 = 0o700;
const FILE_MODE: u32 = 0o600;

/// How often a waiting call tries the lock again.
const LOCK_POLL: Duration = Duration::from_millis(50);

/// The files of one chain and address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    pub home: PathBuf,
    pub dir: PathBuf,
    pub log: PathBuf,
    pub lock: PathBuf,
}

impl Paths {
    /// `<home>/sends/<chain id>-<address in lower case>.jsonl` and the
    /// `.lock` file next to it.
    pub fn new(home: &Path, chain_id: u64, address: Address) -> Paths {
        let dir = home.join(DIR);
        let stem = format!(
            "{chain_id}-0x{}",
            alloy_primitives::hex::encode(address.as_slice())
        );
        Paths {
            home: home.to_path_buf(),
            log: dir.join(format!("{stem}.jsonl")),
            lock: dir.join(format!("{stem}.lock")),
            dir,
        }
    }
}

/// What a line of the log records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Signed(Transaction),
    Accepted,
    Confirmed { block: u64 },
    Failed { block: u64 },
    Displaced,
    Rejected,
}

/// One signed transaction of a record, as its `signed` event holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transaction {
    pub to: Address,
    /// `native` or a token contract.
    pub asset: String,
    /// The amount the call asked for, in minimal units, or `all`.
    pub amount: String,
    /// The units in the transaction.
    pub units: U256,
    pub gas_limit: u64,
    pub max_fee: u128,
    pub tip: u128,
    /// The signed transaction, `0x` and hexadecimal digits.
    pub raw: String,
}

/// One line of the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    /// Seconds since the Unix epoch.
    pub time: u64,
    pub id: u64,
    pub nonce: u64,
    pub hash: String,
    pub event: Event,
}

impl Line {
    /// The line as JSON text, without the line feed.
    pub fn to_text(&self) -> String {
        let mut object = Map::new();
        object.insert("v".to_owned(), json!(VERSION));
        object.insert("time".to_owned(), json!(format_time(self.time)));
        object.insert("id".to_owned(), json!(self.id));
        let name = match &self.event {
            Event::Signed(_) => "signed",
            Event::Accepted => "accepted",
            Event::Confirmed { .. } => "confirmed",
            Event::Failed { .. } => "failed",
            Event::Displaced => "displaced",
            Event::Rejected => "rejected",
        };
        object.insert("event".to_owned(), json!(name));
        object.insert("nonce".to_owned(), json!(self.nonce));
        object.insert("hash".to_owned(), json!(self.hash));
        match &self.event {
            Event::Signed(transaction) => {
                object.insert("to".to_owned(), json!(transaction.to.to_checksum(None)));
                object.insert("asset".to_owned(), json!(transaction.asset));
                object.insert("amount".to_owned(), json!(transaction.amount));
                object.insert("units".to_owned(), json!(transaction.units.to_string()));
                object.insert("gas_limit".to_owned(), json!(transaction.gas_limit));
                object.insert("max_fee".to_owned(), json!(transaction.max_fee.to_string()));
                object.insert("tip".to_owned(), json!(transaction.tip.to_string()));
                object.insert("raw".to_owned(), json!(transaction.raw));
            }
            Event::Confirmed { block } | Event::Failed { block } => {
                object.insert("block".to_owned(), json!(block));
            }
            Event::Accepted | Event::Displaced | Event::Rejected => {}
        }
        Value::Object(object).to_string()
    }

    /// Parses one line; `None` when it is not a line of this format.
    pub fn parse(text: &str) -> Option<Line> {
        let value: Value = serde_json::from_str(text).ok()?;
        let object = value.as_object()?;
        if object.get("v")?.as_u64()? != VERSION {
            return None;
        }
        let time = parse_time(object.get("time")?.as_str()?)?;
        let id = object.get("id")?.as_u64()?;
        let nonce = object.get("nonce")?.as_u64()?;
        let hash = object.get("hash")?.as_str()?;
        if !is_hash(hash) {
            return None;
        }
        let block = || object.get("block").and_then(Value::as_u64);
        let event = match object.get("event")?.as_str()? {
            "signed" => {
                let text = |key: &str| object.get(key).and_then(Value::as_str);
                let to = text("to")?.parse::<Address>().ok()?;
                let asset = text("asset")?.to_owned();
                if asset != NATIVE && asset.parse::<Address>().is_err() {
                    return None;
                }
                let amount = text("amount")?.to_owned();
                if amount != "all" && !is_units(&amount) {
                    return None;
                }
                let units = units(text("units")?)?;
                let gas_limit = object.get("gas_limit")?.as_u64()?;
                let max_fee = decimal_u128(text("max_fee")?)?;
                let tip = decimal_u128(text("tip")?)?;
                let raw = text("raw")?;
                let digits = raw.strip_prefix("0x")?;
                if digits.is_empty() || alloy_primitives::hex::decode(digits).is_err() {
                    return None;
                }
                Event::Signed(Transaction {
                    to,
                    asset,
                    amount,
                    units,
                    gas_limit,
                    max_fee,
                    tip,
                    raw: raw.to_owned(),
                })
            }
            "accepted" => Event::Accepted,
            "confirmed" => Event::Confirmed { block: block()? },
            "failed" => Event::Failed { block: block()? },
            "displaced" => Event::Displaced,
            "rejected" => Event::Rejected,
            _ => return None,
        };
        Some(Line {
            time,
            id,
            nonce,
            hash: hash.to_owned(),
            event,
        })
    }
}

fn is_hash(text: &str) -> bool {
    text.strip_prefix("0x").is_some_and(|digits| {
        digits.len() == 64
            && digits
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

fn is_units(text: &str) -> bool {
    !text.is_empty()
        && text.bytes().all(|byte| byte.is_ascii_digit())
        && (text == "0" || !text.starts_with('0'))
}

fn units(text: &str) -> Option<U256> {
    if !is_units(text) {
        return None;
    }
    text.parse().ok()
}

fn decimal_u128(text: &str) -> Option<u128> {
    if !is_units(text) {
        return None;
    }
    text.parse().ok()
}

/// A signed transaction of a record and when it was signed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signature {
    pub hash: String,
    pub time: u64,
    pub transaction: Transaction,
}

/// How a record ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Confirmed { hash: String, block: u64 },
    Failed { hash: String, block: u64 },
    Displaced,
    Rejected,
}

/// One payment and every transaction signed for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub id: u64,
    pub nonce: u64,
    pub to: Address,
    pub asset: String,
    pub amount: String,
    /// In the order they were signed; never empty.
    pub signatures: Vec<Signature>,
    /// The hashes that an endpoint accepted.
    pub accepted: Vec<String>,
    /// The last of `confirmed`, `failed`, `displaced` and `rejected`.
    pub outcome: Option<Outcome>,
}

impl Record {
    /// The transaction signed last.
    pub fn last(&self) -> &Signature {
        self.signatures
            .last()
            .expect("a record starts with a signed event")
    }

    pub fn is_live(&self) -> bool {
        self.outcome.is_none()
    }

    /// Whether the record asks for the same payment: recipient, asset and
    /// requested amount.
    pub fn same_payment(&self, to: Address, asset: &str, amount: &str) -> bool {
        self.to == to && self.asset == asset && self.amount == amount
    }

    pub fn hashes(&self) -> impl Iterator<Item = &str> {
        self.signatures
            .iter()
            .map(|signature| signature.hash.as_str())
    }

    pub fn has_hash(&self, hash: &str) -> bool {
        self.hashes().any(|known| known == hash)
    }

    /// The token contract of the payment; `None` for the native coin.
    pub fn token_contract(&self) -> Option<Address> {
        token_contract(&self.asset)
    }

    /// The units of the transaction with `hash`, or of the last one.
    pub fn units_of(&self, hash: &str) -> U256 {
        self.signatures
            .iter()
            .find(|signature| signature.hash == hash)
            .unwrap_or_else(|| self.last())
            .transaction
            .units
    }
}

/// The token contract that the `asset` of a log names; `None` for the
/// native coin.
pub fn token_contract(asset: &str) -> Option<Address> {
    if asset == NATIVE {
        None
    } else {
        asset.parse().ok()
    }
}

/// Why a log could not be used.
#[derive(Debug)]
pub enum LogError {
    Io(io::Error),
    /// Line `line` (from 1) cannot be read, or is newer than this program.
    Unreadable {
        line: usize,
    },
}

/// The records of one log.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Log {
    pub records: Vec<Record>,
    /// The length in bytes of the complete lines; a last line without a
    /// line feed lies beyond it.
    pub complete_len: u64,
    /// Whether the file ends with a line without a line feed.
    pub torn: bool,
}

impl Log {
    /// Reads the log at `path`; a missing file is an empty log. A last line
    /// without a line feed is left out: its transaction was never sent.
    pub fn read(path: &Path) -> Result<Log, LogError> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Log::default()),
            Err(error) => return Err(LogError::Io(error)),
        };
        let complete_len = bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |at| at + 1);
        let mut log = Log {
            torn: complete_len < bytes.len(),
            complete_len: complete_len as u64,
            records: Vec::new(),
        };
        // The text after the last line feed is the empty piece that `take`
        // leaves out.
        let lines = count_lines(&bytes[..complete_len]);
        for (number, line) in bytes[..complete_len]
            .split(|byte| *byte == b'\n')
            .take(lines)
            .enumerate()
        {
            let parsed = std::str::from_utf8(line).ok().and_then(Line::parse);
            let applied = parsed.is_some_and(|line| log.apply(&line));
            if !applied {
                return Err(LogError::Unreadable { line: number + 1 });
            }
        }
        Ok(log)
    }

    /// Adds `line` to the records; `false` when it does not fit them:
    /// an event of an unknown record, a replacement with another nonce or
    /// payment, or a hash that is not one of the record.
    pub fn apply(&mut self, line: &Line) -> bool {
        let existing = self.records.iter().position(|record| record.id == line.id);
        match (&line.event, existing) {
            (Event::Signed(transaction), None) => {
                self.records.push(Record {
                    id: line.id,
                    nonce: line.nonce,
                    to: transaction.to,
                    asset: transaction.asset.clone(),
                    amount: transaction.amount.clone(),
                    signatures: vec![Signature {
                        hash: line.hash.clone(),
                        time: line.time,
                        transaction: transaction.clone(),
                    }],
                    accepted: Vec::new(),
                    outcome: None,
                });
                true
            }
            (_, None) => false,
            (event, Some(index)) => {
                let record = &mut self.records[index];
                if record.nonce != line.nonce {
                    return false;
                }
                match event {
                    Event::Signed(transaction) => {
                        if !record.same_payment(
                            transaction.to,
                            &transaction.asset,
                            &transaction.amount,
                        ) || record.has_hash(&line.hash)
                        {
                            return false;
                        }
                        record.signatures.push(Signature {
                            hash: line.hash.clone(),
                            time: line.time,
                            transaction: transaction.clone(),
                        });
                        return true;
                    }
                    _ if !record.has_hash(&line.hash) => return false,
                    Event::Accepted => {
                        if !record.accepted.contains(&line.hash) {
                            record.accepted.push(line.hash.clone());
                        }
                    }
                    Event::Confirmed { block } => {
                        record.outcome = Some(Outcome::Confirmed {
                            hash: line.hash.clone(),
                            block: *block,
                        });
                    }
                    Event::Failed { block } => {
                        record.outcome = Some(Outcome::Failed {
                            hash: line.hash.clone(),
                            block: *block,
                        });
                    }
                    Event::Displaced => record.outcome = Some(Outcome::Displaced),
                    Event::Rejected => record.outcome = Some(Outcome::Rejected),
                }
                true
            }
        }
    }

    pub fn record(&self, id: u64) -> Option<&Record> {
        self.records.iter().find(|record| record.id == id)
    }

    /// The live record, if there is one.
    pub fn live(&self) -> Option<&Record> {
        self.records.iter().rev().find(|record| record.is_live())
    }

    /// Whether a record with `nonce` is in a block.
    fn nonce_in_block(&self, nonce: u64) -> bool {
        self.records.iter().any(|record| {
            record.nonce == nonce
                && matches!(
                    record.outcome,
                    Some(Outcome::Confirmed { .. } | Outcome::Failed { .. })
                )
        })
    }

    /// Whether the outcome of `record` is still open: it is live, or it
    /// was rejected and no record with its nonce is in a block.
    pub fn is_unresolved(&self, record: &Record) -> bool {
        match record.outcome {
            None => true,
            Some(Outcome::Rejected) => !self.nonce_in_block(record.nonce),
            Some(_) => false,
        }
    }

    /// The ids of the unresolved records.
    pub fn unresolved(&self) -> Vec<u64> {
        self.records
            .iter()
            .filter(|record| self.is_unresolved(record))
            .map(|record| record.id)
            .collect()
    }

    /// Every hash of the unresolved records with `nonce`, with its record.
    pub fn unresolved_hashes(&self, nonce: u64) -> Vec<(u64, String)> {
        self.records
            .iter()
            .filter(|record| record.nonce == nonce && self.is_unresolved(record))
            .flat_map(|record| {
                record
                    .hashes()
                    .map(|hash| (record.id, hash.to_owned()))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// The largest `max_fee` and the largest `tip` that the log signed
    /// with `nonce`, each on its own.
    pub fn largest_fees(&self, nonce: u64) -> Option<(u128, u128)> {
        self.records
            .iter()
            .filter(|record| record.nonce == nonce)
            .flat_map(|record| record.signatures.iter())
            .map(|signature| (signature.transaction.max_fee, signature.transaction.tip))
            .reduce(|(fee, tip), (other_fee, other_tip)| (fee.max(other_fee), tip.max(other_tip)))
    }

    /// When the log first signed a transaction with `nonce`.
    pub fn first_signed(&self, nonce: u64) -> Option<u64> {
        self.records
            .iter()
            .filter(|record| record.nonce == nonce)
            .flat_map(|record| record.signatures.iter())
            .map(|signature| signature.time)
            .min()
    }

    /// The block of the last record that is in a block.
    pub fn last_block(&self) -> Option<u64> {
        self.records
            .iter()
            .filter_map(|record| match &record.outcome {
                Some(Outcome::Confirmed { block, .. } | Outcome::Failed { block, .. }) => {
                    Some(*block)
                }
                _ => None,
            })
            .max()
    }

    /// The nonce after the last one that a record took: in a block or
    /// displaced. A rejected record takes no nonce.
    pub fn next_nonce(&self) -> u64 {
        self.records
            .iter()
            .filter(|record| {
                matches!(
                    record.outcome,
                    Some(Outcome::Confirmed { .. } | Outcome::Failed { .. } | Outcome::Displaced)
                )
            })
            .map(|record| record.nonce.saturating_add(1))
            .max()
            .unwrap_or(0)
    }

    /// The last confirmed record of the same payment, with the hash that
    /// went through.
    pub fn last_payment(&self, to: Address, asset: &str, amount: &str) -> Option<(&Record, &str)> {
        self.records
            .iter()
            .filter(|record| record.same_payment(to, asset, amount))
            .filter_map(|record| match &record.outcome {
                Some(Outcome::Confirmed { hash, .. }) => Some((record, hash.as_str())),
                _ => None,
            })
            .max_by_key(|(record, _)| record.id)
    }

    /// The id for a new record.
    pub fn next_id(&self) -> u64 {
        self.records
            .iter()
            .map(|record| record.id)
            .max()
            .unwrap_or(0)
            + 1
    }

    /// The record that holds `hash`.
    pub fn record_with_hash(&self, hash: &str) -> Option<&Record> {
        self.records.iter().find(|record| record.has_hash(hash))
    }
}

/// The record that holds `hash` in a log of sends of chain `chain_id`
/// under `home`, with the wallet address of its log. Reads only: a torn
/// last line is left out, not cut; a log that cannot be read is skipped.
pub fn find_record(home: &Path, chain_id: u64, hash: &str) -> Option<(Address, Record)> {
    let prefix = format!("{chain_id}-0x");
    let entries = fs::read_dir(home.join(DIR)).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(owner) = name
            .strip_prefix(&prefix)
            .and_then(|rest| rest.strip_suffix(".jsonl"))
            .and_then(|digits| format!("0x{digits}").parse::<Address>().ok())
        else {
            continue;
        };
        let Ok(log) = Log::read(&entry.path()) else {
            continue;
        };
        if let Some(record) = log.record_with_hash(hash) {
            return Some((owner, record.clone()));
        }
    }
    None
}

/// The number of line feeds in `bytes`.
fn count_lines(bytes: &[u8]) -> usize {
    bytes.iter().filter(|byte| **byte == b'\n').count()
}

/// Creates the data directory and the directory of the logs when they are
/// missing, private, and flushes the directories that got a new name.
/// Only the last directory of the data directory path is created.
pub fn prepare(paths: &Paths) -> io::Result<()> {
    for dir in [&paths.home, &paths.dir] {
        match DirBuilder::new().mode(DIR_MODE).create(dir) {
            Ok(()) => {
                // The umask can clear bits of the mode given to mkdir.
                fs::set_permissions(dir, Permissions::from_mode(DIR_MODE))?;
                if let Some(parent) = dir.parent() {
                    sync_dir(parent)?;
                }
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists && dir.is_dir() => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Opens `path` to append when `append` is set, and otherwise to read and
/// write; creates it with mode 0600, and a new file is flushed into its
/// directory before this returns.
fn open_private(path: &Path, append: bool) -> io::Result<File> {
    let created = !path.exists();
    let file = OpenOptions::new()
        .read(!append)
        .write(true)
        .append(append)
        .create(true)
        .mode(FILE_MODE)
        .open(path)?;
    if created {
        file.set_permissions(Permissions::from_mode(FILE_MODE))?;
        file.sync_all()?;
        if let Some(parent) = path.parent() {
            sync_dir(parent)?;
        }
    }
    Ok(file)
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// The exclusive lock of one chain and address. The system releases it
/// when the process ends, also when it is killed.
#[derive(Debug)]
pub struct Lock {
    _file: File,
}

/// Why the lock was not taken.
#[derive(Debug)]
pub enum LockError {
    /// Another call held it until the deadline.
    Busy,
    Io(io::Error),
}

/// Takes the lock of `paths`, waiting for it until `deadline`.
pub fn lock(paths: &Paths, deadline: Instant) -> Result<Lock, LockError> {
    let file = open_private(&paths.lock, false).map_err(LockError::Io)?;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Lock { _file: file }),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(error)) => return Err(LockError::Io(error)),
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(LockError::Busy);
        }
        std::thread::sleep(LOCK_POLL.min(deadline - now));
    }
}

/// Cuts the log to its complete lines, so that a torn last line does not
/// stay before the next one; flushed to disk.
pub fn truncate(path: &Path, len: u64) -> io::Result<()> {
    let file = OpenOptions::new().write(true).open(path)?;
    file.set_len(len)?;
    file.sync_all()
}

/// Appends lines to the log of a call.
#[derive(Debug)]
pub struct Writer {
    file: File,
}

impl Writer {
    /// Opens the log for appending, creating it when it is missing.
    pub fn open(paths: &Paths) -> io::Result<Writer> {
        Ok(Writer {
            file: open_private(&paths.log, true)?,
        })
    }

    /// Writes `line` and a line feed, and flushes the file to disk.
    pub fn append(&mut self, line: &Line) -> io::Result<()> {
        let mut text = line.to_text();
        text.push('\n');
        self.file.write_all(text.as_bytes())?;
        self.file.sync_all()
    }
}

/// The current time in seconds since the Unix epoch.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Writes seconds since the Unix epoch as RFC 3339 in UTC:
/// `YYYY-MM-DDTHH:MM:SSZ`.
pub fn format_time(seconds: u64) -> String {
    let days = i64::try_from(seconds / 86_400).unwrap_or(i64::MAX / 2);
    let rest = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// Parses the form that [`format_time`] writes.
pub fn parse_time(text: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    if bytes.len() != 20 {
        return None;
    }
    let number = |range: std::ops::Range<usize>| -> Option<u64> {
        let part = text.get(range)?;
        if !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        part.parse().ok()
    };
    let separators = [
        (4, b'-'),
        (7, b'-'),
        (10, b'T'),
        (13, b':'),
        (16, b':'),
        (19, b'Z'),
    ];
    if separators.iter().any(|(at, byte)| bytes[*at] != *byte) {
        return None;
    }
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || year < 1970 {
        return None;
    }
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let days = days_from_civil(i64::try_from(year).ok()?, month, day);
    let seconds = u64::try_from(days).ok()? * 86_400 + hour * 3600 + minute * 60 + second;
    // A day past the end of its month gives another text.
    (format_time(seconds) == text).then_some(seconds)
}

/// The date of a day number since 1970-01-01 (H. Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u64, u64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month as u64, day as u64)
}

/// The day number since 1970-01-01 of a date.
fn days_from_civil(year: i64, month: u64, day: u64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let month = month as i64;
    let shifted_month = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day as i64 - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A line of record `id` with `nonce`; the hash follows from both.
    fn line(id: u64, nonce: u64, event: Event) -> Line {
        Line {
            time: 1_700_000_000,
            id,
            nonce,
            hash: format!("0x{:064x}", id * 1_000 + nonce),
            event,
        }
    }

    fn signed(id: u64, nonce: u64) -> Line {
        line(
            id,
            nonce,
            Event::Signed(Transaction {
                to: Address::repeat_byte(0x11),
                asset: NATIVE.to_owned(),
                amount: id.to_string(),
                units: U256::from(id),
                gas_limit: 21_000,
                max_fee: 2,
                tip: 1,
                raw: "0x02".to_owned(),
            }),
        )
    }

    /// A log of records `(nonce, last event)`, with ids from 1; `None` is
    /// a live record.
    fn log_of(records: &[(u64, Option<Event>)]) -> Log {
        let mut log = Log::default();
        for (id, (nonce, event)) in (1..).zip(records) {
            assert!(log.apply(&signed(id, *nonce)));
            if let Some(event) = event {
                assert!(log.apply(&line(id, *nonce, event.clone())));
            }
        }
        log
    }

    #[test]
    fn next_nonce_follows_records_in_a_block_or_displaced_but_not_rejected_or_live() {
        assert_eq!(Log::default().next_nonce(), 0);
        let taken = [
            Event::Confirmed { block: 9 },
            Event::Failed { block: 9 },
            Event::Displaced,
        ];
        for event in taken {
            // The record that takes the nonce has the largest one.
            let log = log_of(&[
                (0, Some(Event::Confirmed { block: 8 })),
                (4, Some(event.clone())),
            ]);
            assert_eq!(log.next_nonce(), 5, "{event:?}");
        }
        for event in [Some(Event::Rejected), Some(Event::Accepted), None] {
            let log = log_of(&[(0, Some(Event::Confirmed { block: 8 })), (4, event.clone())]);
            assert_eq!(log.next_nonce(), 1, "{event:?}");
        }
        // A rejected record whose nonce a later record took.
        let log = log_of(&[
            (3, Some(Event::Rejected)),
            (3, Some(Event::Confirmed { block: 9 })),
        ]);
        assert_eq!(log.next_nonce(), 4);
    }

    #[test]
    fn times_are_written_and_read_as_rfc_3339_in_utc() {
        let cases = [
            (0, "1970-01-01T00:00:00Z"),
            (951_782_400, "2000-02-29T00:00:00Z"),
            (1_700_000_000, "2023-11-14T22:13:20Z"),
            (4_102_444_799, "2099-12-31T23:59:59Z"),
        ];
        for (seconds, text) in cases {
            assert_eq!(format_time(seconds), text);
            assert_eq!(parse_time(text), Some(seconds), "{text}");
        }
        for text in [
            "2023-02-29T00:00:00Z",
            "2023-11-14 22:13:20Z",
            "2023-11-14T22:13:20+00:00",
            "2023-11-14T24:00:00Z",
            "2023-13-01T00:00:00Z",
            "1969-12-31T23:59:59Z",
            "",
        ] {
            assert_eq!(parse_time(text), None, "{text}");
        }
    }
}
