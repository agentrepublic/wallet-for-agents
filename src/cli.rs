//! Command-line parsing and the commands of this build.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use alloy_primitives::{Address, U256};
use clap::error::ErrorKind;
use clap::parser::ValueSource;
use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::{Map, Value, json};

use crate::build_info;
use crate::chains::{self, Chain, ChainArg, Network};
use crate::erc20::{self, Asset, TokenError};
use crate::keys::{self, KeyError, Wallet};
use crate::output::{self, ErrorCode, Failure, Response, Warning, WarningCode};
use crate::rpc::{Client, RpcError};
use crate::send;
use crate::sends;
use crate::tx::{self, BudgetError, Status, TokenPayment};

const NAME: &str = "wallet-for-agents";

/// The data directory when `--home` is not given, as help and `schema`
/// show it. The path itself is built from `HOME` at run time.
const DEFAULT_HOME: &str = "$HOME/.wallet-for-agents";

/// The name of the data directory inside `HOME`.
const HOME_DIR_NAME: &str = ".wallet-for-agents";

/// The time of a whole call, in seconds, when `--timeout` is not given.
const DEFAULT_TIMEOUT_SECS: &str = "90";

/// The longest `--timeout`, in seconds: one day.
const MAX_TIMEOUT_SECS: u64 = 86_400;

/// How often a waiting call asks the chain again.
pub const POLL_PERIOD: Duration = Duration::from_secs(3);

/// The hint of `RPC_UNAVAILABLE`.
const RPC_HINT: &str = "pass your own endpoint with --rpc URL";

fn chain_arg(required: bool) -> Arg {
    Arg::new("chain")
        .long("chain")
        .value_name("C")
        .required(required)
        .help(
            "The chain: ethereum, arbitrum, base, ethereum-sepolia, arbitrum-sepolia, \
             base-sepolia, a chain id, or eip155:<chain id>",
        )
}

fn rpc_arg() -> Arg {
    Arg::new("rpc")
        .long("rpc")
        .value_name("URL")
        .requires("chain")
        .help(
            "An http or https RPC endpoint that replaces the endpoints of the chain; \
             with a chain id outside the list, reaches any EVM chain",
        )
}

fn timeout_arg() -> Arg {
    Arg::new("timeout")
        .long("timeout")
        .value_name("SEC")
        .default_value(DEFAULT_TIMEOUT_SECS)
        .value_parser(clap::value_parser!(u64).range(1..=MAX_TIMEOUT_SECS))
        .help("The time of the whole call in seconds, 1 to 86400")
}

/// The command-line definition. `--help` and `schema` are both generated
/// from it, so they describe the same flags.
pub fn command() -> Command {
    Command::new(NAME)
        .about("A wallet for autonomous AI agents. Every call prints one JSON object to stdout.")
        .disable_version_flag(true)
        .disable_help_subcommand(true)
        .arg(
            Arg::new("version")
                .long("version")
                .action(ArgAction::SetTrue)
                .help("Print the version; the same as the version command"),
        )
        .arg(
            Arg::new("home")
                .long("home")
                .value_name("DIR")
                .global(true)
                .default_value(DEFAULT_HOME)
                .help("The data directory, which holds the key file"),
        )
        .subcommand(Command::new("init").about(format!(
            "Create the wallet key unless it exists, and print its address. \
             With {} set, use that key and create nothing",
            keys::KEY_ENV
        )))
        .subcommand(
            Command::new("address")
                .about(format!(
                    "Print the address of the wallet key: {} if set, otherwise the key file. \
                     With --chain, also the assets the chain accepts and the native coin \
                     to send for gas",
                    keys::KEY_ENV
                ))
                .arg(chain_arg(false))
                .arg(rpc_arg())
                .arg(timeout_arg()),
        )
        .subcommand(
            Command::new("balance")
                .about(
                    "Print the balances of the wallet: without --chain, on ethereum, \
                     arbitrum and base",
                )
                .arg(chain_arg(false))
                .arg(
                    Arg::new("token")
                        .long("token")
                        .value_name("TOKEN")
                        .requires("chain")
                        .help("A known token symbol of the chain, or a token contract address"),
                )
                .arg(
                    Arg::new("wait")
                        .long("wait")
                        .action(ArgAction::SetTrue)
                        .requires_all(["chain", "min"])
                        .help("Wait until the balance of one asset reaches --min"),
                )
                .arg(
                    Arg::new("min")
                        .long("min")
                        .value_name("AMOUNT")
                        .requires("wait")
                        .allow_hyphen_values(true)
                        .help("The balance to wait for, in units of the asset, such as 1.5"),
                )
                .arg(rpc_arg())
                .arg(timeout_arg()),
        )
        .subcommand(
            Command::new("tx")
                .about("Print the status of a transaction; it needs no key")
                .arg(
                    Arg::new("hash")
                        .value_name("HASH")
                        .required(true)
                        .help("The transaction hash: 0x and 64 hexadecimal digits"),
                )
                .arg(chain_arg(true))
                .arg(
                    Arg::new("wait")
                        .long("wait")
                        .action(ArgAction::SetTrue)
                        .help("Wait until the transaction is in a block"),
                )
                .arg(rpc_arg())
                .arg(timeout_arg()),
        )
        .subcommand(
            Command::new("send")
                .about(
                    "Send the native coin or a token. A repeat of the same command continues \
                     the same payment while it is open and does not pay the same amount again \
                     once the wallet has seen it paid; a repeat of --amount all sends what is \
                     left",
                )
                .arg(chain_arg(true))
                .arg(
                    Arg::new("to")
                        .long("to")
                        .value_name("ADDRESS")
                        .required(true)
                        .help("The recipient: 0x and 40 hexadecimal digits"),
                )
                .arg(
                    Arg::new("token")
                        .long("token")
                        .value_name("TOKEN")
                        .help(
                            "A known token symbol of the chain, or a token contract address; \
                             without it, the native coin",
                        ),
                )
                .arg(
                    Arg::new("amount")
                        .long("amount")
                        .value_name("AMOUNT")
                        .required(true)
                        .allow_hyphen_values(true)
                        .help(
                            "The amount in units of the asset, such as 0.01, or all: the whole \
                             balance of a token, or the balance of the native coin minus the \
                             fee reserve",
                        ),
                )
                .arg(
                    Arg::new("dry-run")
                        .long("dry-run")
                        .action(ArgAction::SetTrue)
                        .help("Check and calculate without signing, sending or writing anything"),
                )
                .arg(
                    Arg::new("confirm")
                        .long("confirm")
                        .value_name("CASE")
                        .help(
                            "Go on past a stop that the wallet asks to confirm: \
                             duplicate:<hash> or leave-tokens",
                        ),
                )
                .arg(rpc_arg())
                .arg(timeout_arg()),
        )
        .subcommand(
            Command::new("version").about("Print the version, target and commit of this build"),
        )
        .subcommand(Command::new("schema").about(
            "Print a machine-readable description of commands, flags, error codes, warnings and chains",
        ))
        .subcommand(
            Command::new("help")
                .about("Print the help of the program or of one command")
                .arg(
                    Arg::new("command")
                        .value_name("COMMAND")
                        .help("The command to describe"),
                ),
        )
}

/// Parses the arguments, including the program name, and runs the command.
pub fn run<I, T>(args: I) -> Response
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let matches = match command().try_get_matches_from(args) {
        Ok(matches) => matches,
        Err(error) => return parse_failure(&error),
    };
    let version_flag = matches.get_flag("version");
    match (matches.subcommand(), version_flag) {
        (Some(("version", _)), false) | (None, true) => Response::success(version()),
        (Some(("schema", _)), false) => Response::success(schema()),
        (Some(("init", sub)), false) => wallet_command(sub, keys::init, true),
        (Some(("address", sub)), false) => address(sub),
        (Some(("balance", sub)), false) => balance(sub),
        (Some(("tx", sub)), false) => tx(sub),
        (Some(("send", sub)), false) => send(sub),
        (Some(("help", help_matches)), false) => help(
            help_matches
                .get_one::<String>("command")
                .map(String::as_str),
        ),
        (None, false) => Response::failure(Failure::new(
            ErrorCode::Usage,
            "no command given",
            format!("run: {NAME} schema"),
        )),
        (Some(_), true) => Response::failure(Failure::new(
            ErrorCode::Usage,
            "--version cannot be combined with a command",
            format!("run: {NAME} version"),
        )),
        (Some((other, _)), false) => {
            // Every subcommand of `command()` has an arm above; clap rejects
            // names that are not subcommands before this point.
            Response::failure(Failure::new(
                ErrorCode::Internal,
                format!("command {other} has no handler"),
                "",
            ))
        }
    }
}

/// The help of the program, or of `name` when given. It is the same text
/// that `--help` prints.
fn help(name: Option<&str>) -> Response {
    let mut root = command();
    root.build();
    let text = match name {
        None => root.render_help(),
        Some(name) => match root.find_subcommand_mut(name) {
            Some(sub) => sub.render_help(),
            None => {
                return Response::failure(Failure::new(
                    ErrorCode::Usage,
                    // The name is an argument; it may be a key passed by mistake.
                    shown_argument(&format!("unknown command '{name}'")),
                    format!("run: {NAME} help"),
                ));
            }
        },
    };
    Response::success(json!({ "help": text.to_string() }))
}

fn parse_failure(error: &clap::Error) -> Response {
    let rendered = error.to_string();
    if error.kind() == ErrorKind::DisplayHelp {
        return Response::success(json!({ "help": rendered }));
    }
    let first_line = rendered.lines().next().unwrap_or_default();
    let message = first_line.strip_prefix("error: ").unwrap_or(first_line);
    Response::failure(Failure::new(
        ErrorCode::Usage,
        // The message repeats arguments; one may be a key or an RPC URL
        // with an access key, passed by mistake.
        shown_argument(message),
        format!("run: {NAME} --help"),
    ))
}

/// Text from the command line as a message may repeat it: without keys and
/// without the path, query or user part of URLs.
fn shown_argument(text: &str) -> String {
    keys::hide_keys(&output::hide_urls(text))
}

/// Runs `init` or `address`: both take the data directory and the key
/// variable, and print the same fields; `init` also prints `created`.
fn wallet_command(
    matches: &ArgMatches,
    action: fn(&Path, Option<OsString>) -> Result<Wallet, KeyError>,
    report_created: bool,
) -> Response {
    match wallet_data(matches, action, report_created) {
        Ok(response) => response,
        Err(failure) => Response::failure(failure),
    }
}

fn wallet_data(
    matches: &ArgMatches,
    action: fn(&Path, Option<OsString>) -> Result<Wallet, KeyError>,
    report_created: bool,
) -> Result<Response, Failure> {
    let home = home(matches)?;
    let wallet = action(&home, std::env::var_os(keys::KEY_ENV)).map_err(key_failure)?;
    let mut data = json!({
        "address": wallet.address,
        "home": home.to_str(),
        "key_source": wallet.source.name(),
    });
    if report_created {
        data["created"] = json!(wallet.created);
    }
    let mut response = Response::success(data);
    response.warnings = wallet
        .exposed
        .iter()
        .map(|exposed| Warning {
            code: WarningCode::InsecurePermissions,
            message: format!(
                "{path} can be accessed by other users; run: chmod {mode:o} {quoted}",
                path = exposed.path.display(),
                mode = exposed.private_mode,
                quoted = shell_quote(&exposed.path.display().to_string()),
            ),
        })
        .collect();
    Ok(response)
}

/// `text` as one shell word: in single quotes, each `'` written as `'\''`.
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// The absolute data directory: `--home`, or `$HOME/.wallet-for-agents`.
fn home(matches: &ArgMatches) -> Result<PathBuf, Failure> {
    let given = match matches.value_source("home") {
        Some(ValueSource::CommandLine) => matches.get_one::<String>("home").cloned(),
        _ => None,
    };
    let path = match given {
        Some(text) if text.is_empty() => {
            return Err(Failure::new(
                ErrorCode::Usage,
                "--home is empty",
                format!("run: {NAME} --help"),
            ));
        }
        Some(text) => PathBuf::from(text),
        None => match std::env::var("HOME") {
            Ok(home) if !home.is_empty() => PathBuf::from(home).join(HOME_DIR_NAME),
            _ => {
                return Err(Failure::new(
                    ErrorCode::Usage,
                    "HOME is not set, and --home is not given",
                    "pass the data directory with --home DIR",
                ));
            }
        },
    };
    let absolute = std::path::absolute(&path).map_err(|error| {
        Failure::new(
            ErrorCode::IoError,
            format!("cannot make {} absolute: {error}", path.display()),
            "",
        )
    })?;
    if absolute.to_str().is_none() {
        return Err(Failure::new(
            ErrorCode::Usage,
            "the data directory path is not valid UTF-8",
            "pass the data directory with --home DIR",
        ));
    }
    Ok(absolute)
}

pub fn key_failure(error: KeyError) -> Failure {
    match error {
        KeyError::NoWallet { file } => Failure::new(
            ErrorCode::NoWallet,
            format!(
                "there is no wallet key: {} is not set and {} does not exist",
                keys::KEY_ENV,
                file.display()
            ),
            format!("run: {NAME} init"),
        ),
        KeyError::InvalidKeyInEnv => Failure::new(
            ErrorCode::InvalidKey,
            format!("{} is set but does not hold a valid key", keys::KEY_ENV),
            "a key is 64 hexadecimal digits, with or without 0x, of a valid secp256k1 private key",
        ),
        KeyError::InvalidKeyInFile { file } => Failure::new(
            ErrorCode::InvalidKey,
            format!("{} does not hold a valid key", file.display()),
            "a key is 64 hexadecimal digits, with or without 0x, of a valid secp256k1 private key",
        ),
        KeyError::Io {
            action,
            path,
            error,
        } => {
            let hint = if action == keys::CREATE_HOME && error.kind() == io::ErrorKind::NotFound {
                "create the parent directory first; only the last directory of the path is created"
            } else {
                ""
            };
            Failure::new(
                ErrorCode::IoError,
                format!("cannot {action} {}: {error}", path.display()),
                hint,
            )
        }
    }
}

fn version() -> Value {
    json!({
        "version": build_info::VERSION,
        "target": build_info::TARGET,
        "commit": build_info::commit(),
    })
}

/// The machine-readable description of this build.
pub fn schema() -> Value {
    let mut root = command();
    root.build();
    let commands: Vec<Value> = root
        .get_subcommands()
        .map(|sub| {
            json!({
                "name": sub.get_name(),
                "about": sub.get_about().map(ToString::to_string).unwrap_or_default(),
                "flags": flags(sub),
            })
        })
        .collect();
    let errors: Vec<Value> = ErrorCode::ALL
        .iter()
        .map(|code| json!({ "code": code, "retryable": code.retryable() }))
        .collect();
    json!({
        "name": NAME,
        "version": build_info::VERSION,
        "global_flags": flags(&root),
        "commands": commands,
        "errors": errors,
        "warnings": WarningCode::ALL,
        "chains": chains::CHAINS.iter().map(chain_schema).collect::<Vec<_>>(),
    })
}

fn chain_schema(chain: &Chain) -> Value {
    json!({
        "name": chain.name,
        "chain": chain.caip2(),
        "native": {"symbol": chain.native_symbol, "decimals": chains::NATIVE_DECIMALS},
        "tokens": chain
            .tokens
            .iter()
            .map(|token| json!({
                "symbol": token.symbol,
                "contract": token.contract,
                "decimals": token.decimals,
            }))
            .collect::<Vec<_>>(),
        "fee_model": chain.fee_model.name(),
        "explorer": chain.explorer,
    })
}

fn flags(command: &Command) -> Vec<Value> {
    command
        .get_arguments()
        .filter(|arg| !arg.is_positional() && !arg.is_hide_set())
        .map(|arg| {
            let takes_value = arg.get_action().takes_values();
            // A switch has no value to default to; clap stores "false" for it.
            let default = match arg.get_default_values() {
                _ if !takes_value => Value::Null,
                [] => Value::Null,
                [one] => json!(one.to_string_lossy()),
                many => json!(
                    many.iter()
                        .map(|value| value.to_string_lossy())
                        .collect::<Vec<_>>()
                ),
            };
            json!({
                "name": arg.get_long().map(|long| format!("--{long}")),
                "short": arg.get_short().map(|short| format!("-{short}")),
                "takes_value": takes_value,
                "default": default,
                "about": arg.get_help().map(ToString::to_string).unwrap_or_default(),
            })
        })
        .collect()
}

/// The chain and endpoints that `--chain` and `--rpc` name, or `None`
/// without `--chain`.
fn network(matches: &ArgMatches) -> Result<Option<Network>, Failure> {
    let Some(text) = matches.get_one::<String>("chain") else {
        return Ok(None);
    };
    let rpc = matches.get_one::<String>("rpc");
    if let Some(url) = rpc
        && output::rpc_endpoint_for_display(url).is_none()
    {
        return Err(Failure::new(
            ErrorCode::Usage,
            "--rpc must be an http or https URL with a host",
            format!("run: {NAME} --help"),
        ));
    }
    let chain = match chains::parse(text) {
        ChainArg::Known(chain) => *chain,
        ChainArg::OtherId(id) if rpc.is_some() => Chain::other(id),
        ChainArg::OtherId(_) | ChainArg::Unknown => {
            return Err(Failure::new(
                ErrorCode::UnknownChain,
                shown_argument(&format!("unknown chain '{text}'")),
                format!(
                    "known chains: {}; for another EVM chain pass its chain id with --rpc URL",
                    chains::CHAINS
                        .iter()
                        .filter_map(|chain| chain.name)
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ));
        }
    };
    let endpoints = match rpc {
        Some(url) => vec![url.clone()],
        None => chain.rpc.iter().map(|url| (*url).to_owned()).collect(),
    };
    Ok(Some(Network { chain, endpoints }))
}

/// The deadline of the whole call, from `--timeout`.
fn deadline(matches: &ArgMatches) -> Instant {
    let seconds = matches.get_one::<u64>("timeout").copied().unwrap_or(90);
    Instant::now() + Duration::from_secs(seconds)
}

/// The failure for an RPC error of a call on `chain`.
pub fn rpc_failure(chain: &Chain, error: RpcError) -> Failure {
    match error {
        RpcError::Unavailable { tried } => {
            let mut failure = Failure::new(
                ErrorCode::RpcUnavailable,
                format!("no RPC endpoint of {} gave a usable answer", chain.label()),
                RPC_HINT,
            );
            let tried: Vec<Value> = tried
                .into_iter()
                .map(|tried| json!({"host": tried.host, "reason": tried.reason}))
                .collect();
            failure.details.insert("tried".to_owned(), json!(tried));
            failure
        }
        RpcError::WrongChain { host, reported } => {
            let mut failure = Failure::new(
                ErrorCode::WrongChain,
                format!(
                    "the RPC endpoint {host} serves chain {reported}, not {} ({})",
                    chain.id,
                    chain.label()
                ),
                "pass an endpoint of this chain with --rpc URL, or the matching --chain",
            );
            failure.details.insert("host".to_owned(), json!(host));
            failure
                .details
                .insert("reported_chain_id".to_owned(), json!(reported));
            failure
        }
        RpcError::Substantive { message } => Failure::new(
            ErrorCode::RpcUnavailable,
            format!("the node refused a read request: {message}"),
            RPC_HINT,
        ),
    }
}

pub(crate) fn invalid_token(contract: Address) -> Failure {
    Failure::new(
        ErrorCode::InvalidToken,
        format!(
            "{} holds no token contract with decimals and balanceOf",
            contract.to_checksum(None)
        ),
        "check the token contract address for this chain",
    )
}

fn token_failure(chain: &Chain, contract: Address, error: TokenError) -> Failure {
    match error {
        TokenError::Invalid => invalid_token(contract),
        TokenError::Rpc(error) => rpc_failure(chain, error),
    }
}

/// Parses an address: `0x` and 40 hexadecimal digits. Mixed case must carry
/// a valid EIP-55 checksum; one case is accepted as is.
pub fn parse_address(text: &str) -> Option<Address> {
    let digits = text.strip_prefix("0x")?;
    if digits.len() != 40 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let has_lower = digits.bytes().any(|byte| byte.is_ascii_lowercase());
    let has_upper = digits.bytes().any(|byte| byte.is_ascii_uppercase());
    if has_lower && has_upper {
        Address::parse_checksummed(text, None).ok()
    } else {
        digits.parse().ok()
    }
}

/// Parses an amount of an asset with `decimals`: digits with an optional
/// fraction, without sign, exponent, spaces or commas. More fraction
/// digits than `decimals`, zero, and 2^256 or more are refused.
pub fn parse_amount(text: &str, decimals: u8) -> Option<U256> {
    let (whole, fraction) = match text.split_once('.') {
        Some((whole, fraction)) => (whole, fraction),
        None => (text, ""),
    };
    let digits_only = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
    if whole.is_empty() || !digits_only(whole) || !digits_only(fraction) {
        return None;
    }
    if text.contains('.') && fraction.is_empty() {
        return None;
    }
    let decimals = usize::from(decimals);
    if fraction.len() > decimals {
        return None;
    }
    let scale = U256::from(10).checked_pow(U256::from(decimals))?;
    let whole: U256 = whole.parse().ok()?;
    let fraction_units: U256 = if fraction.is_empty() {
        U256::ZERO
    } else {
        let padded = format!("{fraction:0<decimals$}");
        padded.parse().ok()?
    };
    let units = whole.checked_mul(scale)?.checked_add(fraction_units)?;
    (units > U256::ZERO).then_some(units)
}

pub(crate) fn invalid_amount(flag: &str, decimals: u8) -> Failure {
    Failure::new(
        ErrorCode::InvalidAmount,
        format!(
            "{flag} must be a number above zero, such as 1.5, with at most {decimals} digits \
             after the point"
        ),
        "write digits with an optional point; no sign, exponent, spaces or commas",
    )
}

/// What `--token` names before anything is read from the chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenChoice {
    Native,
    Known(Asset),
    Contract(Address),
}

fn token_choice(chain: &Chain, text: Option<&String>) -> Result<TokenChoice, Failure> {
    let Some(text) = text else {
        return Ok(TokenChoice::Native);
    };
    if text.starts_with("0x") {
        let contract = parse_address(text).ok_or_else(|| {
            Failure::new(
                ErrorCode::InvalidAddress,
                "--token is not a valid address",
                "an address is 0x and 40 hexadecimal digits; mixed case must carry a valid \
                 EIP-55 checksum",
            )
        })?;
        let known = chain.token_by_contract(&contract.to_checksum(None));
        return Ok(match known {
            Some(token) => TokenChoice::Known(Asset::known(token)),
            None => TokenChoice::Contract(contract),
        });
    }
    match chain.token_by_symbol(text) {
        Some(token) => Ok(TokenChoice::Known(Asset::known(token))),
        None => {
            let known: Vec<&str> = chain.tokens.iter().map(|token| token.symbol).collect();
            let known = if known.is_empty() {
                "none".to_owned()
            } else {
                known.join(", ")
            };
            Err(Failure::new(
                ErrorCode::UnknownToken,
                shown_argument(&format!("{text} is not a known token on {}", chain.label())),
                format!(
                    "known tokens on {}: {known}; pass any other token as --token 0x<contract address>",
                    chain.label()
                ),
            ))
        }
    }
}

/// The asset of a choice; a token given by its address is read from the
/// contract.
pub(crate) fn resolve(
    chain: &Chain,
    client: &mut Client,
    choice: &TokenChoice,
) -> Result<Asset, Failure> {
    match choice {
        TokenChoice::Native => Ok(Asset::native(chain)),
        TokenChoice::Known(asset) => Ok(asset.clone()),
        TokenChoice::Contract(contract) => erc20::read_token(client, *contract)
            .map_err(|error| token_failure(chain, *contract, error)),
    }
}

/// The wallet address of a call that reads balances.
fn wallet_address(matches: &ArgMatches) -> Result<Address, Failure> {
    let home = home(matches)?;
    let wallet = keys::load(&home, std::env::var_os(keys::KEY_ENV)).map_err(key_failure)?;
    wallet.address.parse().map_err(|_| {
        Failure::new(
            ErrorCode::Internal,
            "the wallet address could not be read back",
            "",
        )
    })
}

fn address(matches: &ArgMatches) -> Response {
    let network = match network(matches) {
        Ok(network) => network,
        Err(failure) => return Response::failure(failure),
    };
    let mut response = match wallet_data(matches, keys::load, false) {
        Ok(response) => response,
        Err(failure) => return Response::failure(failure),
    };
    let Some(network) = network else {
        return response;
    };
    let deadline = deadline(matches);
    match address_on_chain(&network, deadline) {
        Ok((fields, warning)) => {
            if let Ok(data) = &mut response.result {
                for (key, value) in fields {
                    data[key] = value;
                }
            }
            response.warnings.extend(warning);
            response
        }
        Err(failure) => Response::failure(failure),
    }
}

/// The fields that `address --chain` adds: `chain`, `accepts` and
/// `gas_budget`, and a warning when the budget could not be computed.
pub fn address_on_chain(
    network: &Network,
    deadline: Instant,
) -> Result<(Map<String, Value>, Option<Warning>), Failure> {
    let chain = &network.chain;
    let native = Asset::native(chain);
    let mut accepts = vec![native.describe()];
    accepts.extend(
        chain
            .tokens
            .iter()
            .map(|token| Asset::known(token).describe()),
    );
    let mut fields = Map::new();
    fields.insert("chain".to_owned(), json!(chain.caip2()));
    fields.insert("accepts".to_owned(), json!(accepts));
    let mut client = network.client(deadline);
    let (budget, warning) = match tx::gas_budget(&mut client, chain) {
        Ok(wei) => (native.amount(wei), None),
        Err(BudgetError::UnsupportedChain) => {
            return Err(Failure::new(
                ErrorCode::UnsupportedChain,
                format!(
                    "the latest block of {} has no base fee: the wallet supports only chains \
                     with EIP-1559 fees",
                    chain.label()
                ),
                "",
            ));
        }
        Err(BudgetError::Rpc(RpcError::WrongChain { host, reported })) => {
            return Err(rpc_failure(chain, RpcError::WrongChain { host, reported }));
        }
        Err(BudgetError::Rpc(error)) => {
            let reason = match rpc_failure(chain, error).message {
                message if message.is_empty() => "no answer".to_owned(),
                message => message,
            };
            (Value::Null, Some(budget_warning(&reason)))
        }
        Err(BudgetError::Unavailable(reason)) => (Value::Null, Some(budget_warning(&reason))),
    };
    fields.insert("gas_budget".to_owned(), budget);
    Ok((fields, warning))
}

fn budget_warning(reason: &str) -> Warning {
    Warning {
        code: WarningCode::GasEstimateUnavailable,
        message: format!(
            "the gas budget could not be estimated ({reason}); the address is correct"
        ),
    }
}

fn balance(matches: &ArgMatches) -> Response {
    match balance_result(matches) {
        Ok(response) => response,
        Err(failure) => Response::failure(failure),
    }
}

fn balance_result(matches: &ArgMatches) -> Result<Response, Failure> {
    let network = network(matches)?;
    let owner = wallet_address(matches)?;
    let deadline = deadline(matches);
    let token = matches.get_one::<String>("token");
    let Some(network) = network else {
        let networks: Vec<Network> = chains::MAIN_CHAINS
            .iter()
            .filter_map(|name| chains::by_name(name))
            .map(Network::from_table)
            .collect();
        return Ok(balances(&networks, owner, deadline));
    };
    let choice = token_choice(&network.chain, token)?;
    if matches.get_flag("wait") {
        let min = matches
            .get_one::<String>("min")
            .map(String::as_str)
            .unwrap_or_default();
        return Ok(wait_for_balance(&network, owner, choice, min, deadline));
    }
    if token.is_none() {
        // Without --token: the native coin and every known token.
        let balances = chain_balances(&network, owner, deadline)?;
        return Ok(Response::success(json!({
            "address": owner.to_checksum(None),
            "chains": [{"chain": network.chain.caip2(), "balances": balances}],
        })));
    }
    let mut client = network.client(deadline);
    let asset = resolve(&network.chain, &mut client, &choice)?;
    let units = erc20::balance(&mut client, owner, &asset)
        .map_err(|error| asset_failure(&network.chain, &asset, error))?;
    Ok(Response::success(json!({
        "address": owner.to_checksum(None),
        "chains": [{"chain": network.chain.caip2(), "balances": [asset.amount(units)]}],
    })))
}

/// The failure of reading the balance of `asset`.
fn asset_failure(chain: &Chain, asset: &Asset, error: TokenError) -> Failure {
    match error {
        TokenError::Rpc(error) => rpc_failure(chain, error),
        TokenError::Invalid => invalid_token(known_contract(asset)),
    }
}

fn known_contract(asset: &Asset) -> Address {
    match asset {
        Asset::Token { contract, .. } => *contract,
        Asset::Native { .. } => Address::ZERO,
    }
}

/// The balances of the native coin and every known token on each network,
/// read at the same time. A network that fails gets `error` instead of
/// `balances`; the call fails only when every network fails.
pub fn balances(networks: &[Network], owner: Address, deadline: Instant) -> Response {
    let results: Vec<Result<Value, Failure>> = std::thread::scope(|scope| {
        let handles: Vec<_> = networks
            .iter()
            .map(|network| scope.spawn(move || chain_balances(network, owner, deadline)))
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle.join().unwrap_or_else(|_| {
                    Err(Failure::new(
                        ErrorCode::Internal,
                        "a balance read failed",
                        "",
                    ))
                })
            })
            .collect()
    });
    let mut entries = Vec::new();
    let mut first_failure = None;
    let mut any_ok = false;
    for (network, result) in networks.iter().zip(results) {
        let chain = network.chain.caip2();
        match result {
            Ok(balances) => {
                any_ok = true;
                entries.push(json!({"chain": chain, "balances": balances}));
            }
            Err(failure) => {
                entries.push(json!({"chain": chain, "error": failure_json(&failure)}));
                first_failure.get_or_insert(failure);
            }
        }
    }
    match first_failure {
        Some(mut failure) if !any_ok => {
            failure.details.insert("chains".to_owned(), json!(entries));
            Response::failure(failure)
        }
        _ => Response::success(json!({"address": owner.to_checksum(None), "chains": entries})),
    }
}

fn chain_balances(network: &Network, owner: Address, deadline: Instant) -> Result<Value, Failure> {
    let chain = &network.chain;
    let mut client = network.client(deadline);
    let mut assets = vec![Asset::native(chain)];
    assets.extend(chain.tokens.iter().map(Asset::known));
    let mut balances = Vec::new();
    for asset in assets {
        let units = erc20::balance(&mut client, owner, &asset)
            .map_err(|error| asset_failure(chain, &asset, error))?;
        balances.push(asset.amount(units));
    }
    Ok(json!(balances))
}

/// The error object of a failure, as the envelope prints it.
fn failure_json(failure: &Failure) -> Value {
    json!({
        "code": failure.code,
        "message": failure.message,
        "hint": failure.hint,
        "retryable": failure.code.retryable(),
        "details": failure.details,
    })
}

/// Sleeps until the next poll. Returns `false` when the deadline has
/// passed, so that no new request starts.
pub fn pause(deadline: Instant) -> bool {
    let now = Instant::now();
    if now >= deadline {
        return false;
    }
    std::thread::sleep(POLL_PERIOD.min(deadline - now));
    Instant::now() < deadline
}

/// `balance --wait`: polls until the balance of one asset reaches `min` or
/// the deadline passes. A failed poll does not end the wait; the call fails
/// with `RPC_UNAVAILABLE` only when no poll read a balance.
fn wait_for_balance(
    network: &Network,
    owner: Address,
    choice: TokenChoice,
    min: &str,
    deadline: Instant,
) -> Response {
    let chain = &network.chain;
    let mut client = network.client(deadline);
    let mut asset = match &choice {
        TokenChoice::Native => Some(Asset::native(chain)),
        TokenChoice::Known(asset) => Some(asset.clone()),
        TokenChoice::Contract(_) => None,
    };
    let mut threshold = match &asset {
        Some(asset) => match parse_amount(min, asset.decimals()) {
            Some(units) => Some(units),
            None => return Response::failure(invalid_amount("--min", asset.decimals())),
        },
        None => None,
    };
    let mut last: Option<U256> = None;
    let mut last_error = None;
    loop {
        if asset.is_none() {
            match resolve(chain, &mut client, &choice) {
                Ok(resolved) => {
                    match parse_amount(min, resolved.decimals()) {
                        Some(units) => threshold = Some(units),
                        None => {
                            return Response::failure(invalid_amount("--min", resolved.decimals()));
                        }
                    }
                    asset = Some(resolved);
                }
                Err(failure) if failure.code == ErrorCode::RpcUnavailable => {
                    last_error = Some(failure);
                }
                Err(failure) => return Response::failure(failure),
            }
        }
        if let (Some(asset), Some(threshold)) = (&asset, threshold) {
            match erc20::balance(&mut client, owner, asset) {
                Ok(units) => {
                    last = Some(units);
                    if units >= threshold {
                        return wait_response(chain, owner, asset, units, threshold, true);
                    }
                }
                Err(TokenError::Rpc(RpcError::Unavailable { tried })) => {
                    last_error = Some(rpc_failure(chain, RpcError::Unavailable { tried }));
                }
                Err(TokenError::Rpc(error)) => {
                    return Response::failure(rpc_failure(chain, error));
                }
                Err(TokenError::Invalid) => {
                    return Response::failure(invalid_token(known_contract(asset)));
                }
            }
        }
        if !pause(deadline) {
            break;
        }
    }
    match (asset, threshold, last) {
        (Some(asset), Some(threshold), Some(units)) => {
            wait_response(chain, owner, &asset, units, threshold, false)
        }
        _ => Response::failure(
            last_error
                .unwrap_or_else(|| rpc_failure(chain, RpcError::Unavailable { tried: Vec::new() })),
        ),
    }
}

fn wait_response(
    chain: &Chain,
    owner: Address,
    asset: &Asset,
    units: U256,
    min: U256,
    reached: bool,
) -> Response {
    Response::success(json!({
        "address": owner.to_checksum(None),
        "chains": [{"chain": chain.caip2(), "balances": [asset.amount(units)]}],
        "wait": {"reached": reached, "min": asset.amount(min)},
    }))
}

/// The prefix of `--confirm` that allows a repeat of a done payment.
const CONFIRM_DUPLICATE: &str = "duplicate:";

/// The case of `--confirm` that allows sending all of the native coin
/// while tokens are left.
const CONFIRM_LEAVE_TOKENS: &str = "leave-tokens";

fn send(matches: &ArgMatches) -> Response {
    match send_request(matches) {
        Ok(request) => send::send(&request),
        Err(failure) => Response::failure(failure),
    }
}

fn send_request(matches: &ArgMatches) -> Result<send::Request, Failure> {
    let network = network(matches)?.ok_or_else(|| {
        Failure::new(
            ErrorCode::Usage,
            "send needs --chain",
            format!("run: {NAME} send --help"),
        )
    })?;
    let home = home(matches)?;
    let env_key = std::env::var_os(keys::KEY_ENV);
    let text = |name: &str| {
        matches
            .get_one::<String>(name)
            .map(String::as_str)
            .unwrap_or_default()
    };
    // A wallet key has the form of a hash. Passed by mistake, it must reach
    // neither a node nor the output.
    let mut confirm_leave_tokens = false;
    let confirm_duplicate = match matches.get_one::<String>("confirm") {
        None => None,
        Some(case) if case == CONFIRM_LEAVE_TOKENS => {
            confirm_leave_tokens = true;
            None
        }
        Some(case) => {
            let hash = case.strip_prefix(CONFIRM_DUPLICATE).filter(|hash| {
                hash.strip_prefix("0x").is_some_and(|digits| {
                    digits.len() == 64 && digits.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
            });
            let Some(hash) = hash else {
                return Err(Failure::new(
                    ErrorCode::Usage,
                    "unknown --confirm case; the cases are duplicate:<hash> and leave-tokens",
                    format!("run: {NAME} send --help"),
                ));
            };
            if keys::is_wallet_key(hash, Some(&home), env_key.clone()) {
                return Err(Failure::new(
                    ErrorCode::Usage,
                    "the value is the wallet key, not a transaction hash; nothing was sent",
                    format!("pass the hash that DUPLICATE_PAYMENT names; run: {NAME} send --help"),
                ));
            }
            Some(hash.to_ascii_lowercase())
        }
    };
    let to = parse_address(text("to")).ok_or_else(|| {
        Failure::new(
            ErrorCode::InvalidAddress,
            "--to is not a valid address",
            "an address is 0x and 40 hexadecimal digits; mixed case must carry a valid EIP-55 \
             checksum",
        )
    })?;
    let token = token_choice(&network.chain, matches.get_one::<String>("token"))?;
    // The decimals of a contract that the table does not know are read
    // from the chain; its amount is parsed then.
    let amount = match (text("amount"), &token) {
        ("all", _) => send::Amount::All,
        (number, TokenChoice::Contract(_)) => send::Amount::Number(number.to_owned()),
        (number, TokenChoice::Native) => send::Amount::Units(
            parse_amount(number, chains::NATIVE_DECIMALS)
                .ok_or_else(|| invalid_amount("--amount", chains::NATIVE_DECIMALS))?,
        ),
        (number, TokenChoice::Known(asset)) => send::Amount::Units(
            parse_amount(number, asset.decimals())
                .ok_or_else(|| invalid_amount("--amount", asset.decimals()))?,
        ),
    };
    Ok(send::Request {
        table_endpoints: matches.get_one::<String>("rpc").is_none(),
        network,
        home,
        env_key,
        to,
        token,
        amount,
        dry_run: matches.get_flag("dry-run"),
        confirm_duplicate,
        confirm_leave_tokens,
        deadline: deadline(matches),
    })
}

fn tx(matches: &ArgMatches) -> Response {
    let network = match network(matches) {
        Ok(Some(network)) => network,
        Ok(None) => {
            return Response::failure(Failure::new(
                ErrorCode::Usage,
                "tx needs --chain",
                format!("run: {NAME} tx --help"),
            ));
        }
        Err(failure) => return Response::failure(failure),
    };
    let hash = matches
        .get_one::<String>("hash")
        .map(String::as_str)
        .unwrap_or_default();
    let digits = hash.strip_prefix("0x").unwrap_or_default();
    if digits.len() != 64 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Response::failure(Failure::new(
            ErrorCode::Usage,
            "the hash must be 0x and 64 hexadecimal digits",
            format!("run: {NAME} tx --help"),
        ));
    }
    // A wallet key has the form of a hash. Passed by mistake, it must reach
    // neither a node nor the output. Without a data directory, only the
    // variable is compared.
    let home = home(matches).ok();
    if keys::is_wallet_key(hash, home.as_deref(), std::env::var_os(keys::KEY_ENV)) {
        return Response::failure(Failure::new(
            ErrorCode::Usage,
            "the value is the wallet key, not a transaction hash; nothing was sent",
            format!("pass the hash of a transaction; run: {NAME} tx --help"),
        ));
    }
    let hash = format!("0x{}", digits.to_ascii_lowercase());
    // A hash of the log of sends stands for its whole record: a
    // replacement may be the one that went through. A token payment needs
    // its Transfer event.
    let found = home
        .as_deref()
        .and_then(|home| sends::find_record(home, network.chain.id, &hash));
    let record = found.as_ref().map(|(owner, record)| LogRecord {
        hashes: record.hashes().map(str::to_owned).collect(),
        units: record
            .signatures
            .iter()
            .map(|signature| signature.transaction.units)
            .collect(),
        token: record.token_contract().map(|contract| TokenPayment {
            contract,
            from: *owner,
            to: record.to,
        }),
    });
    transaction_of(
        &network,
        &hash,
        record.as_ref(),
        matches.get_flag("wait"),
        deadline(matches),
    )
}

/// `tx`: the status of `hash`; with `wait`, polls until a receipt appears
/// or the deadline passes. A failed poll does not end the wait; the call
/// fails with `RPC_UNAVAILABLE` only when no poll got a usable answer.
pub fn transaction(network: &Network, hash: &str, wait: bool, deadline: Instant) -> Response {
    transaction_of(network, hash, None, wait, deadline)
}

/// The record of a hash in the log of sends, as `tx` needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogRecord {
    /// Every hash of the record, in the order they were signed.
    pub hashes: Vec<String>,
    /// The units each transaction of `hashes` asked for, in the same order.
    pub units: Vec<U256>,
    /// The payment of a token, which needs its `Transfer` event.
    pub token: Option<TokenPayment>,
}

/// `tx` for `hash`; with `record`, its record in the log of sends: the
/// status of whichever of its hashes is in a block, and `hash` as
/// `requested_hash`.
pub fn transaction_of(
    network: &Network,
    hash: &str,
    record: Option<&LogRecord>,
    wait: bool,
    deadline: Instant,
) -> Response {
    let chain = &network.chain;
    let mut client = network.client(deadline);
    let hashes = record.map_or_else(|| vec![hash.to_owned()], |record| record.hashes.clone());
    let token = record.and_then(|record| record.token.as_ref());
    let answer = |shown: &str, status: &Status| {
        let mut response = tx_response(chain, shown, status);
        if record.is_some()
            && let Ok(data) = &mut response.result
        {
            data["requested_hash"] = json!(hash);
        }
        response
    };
    let mut answered = false;
    let mut last_error = None;
    loop {
        match tx::status_of_any(&mut client, &hashes, token) {
            Ok((Status::Unknown, _, _)) => answered = true,
            Ok((status, shown, moved)) => {
                let mut response = answer(&shown, &status);
                if let (Some(record), Some(moved)) = (record, moved) {
                    amount_differs(chain, record, &shown, moved, &mut response);
                }
                return response;
            }
            Err(RpcError::Unavailable { tried }) => {
                last_error = Some(RpcError::Unavailable { tried });
            }
            Err(error) => return Response::failure(rpc_failure(chain, error)),
        }
        if !wait || !pause(deadline) {
            break;
        }
    }
    match (answered, last_error) {
        (false, Some(error)) => Response::failure(rpc_failure(chain, error)),
        _ => answer(hash, &Status::Unknown),
    }
}

/// For a token payment of the log that its transaction `shown` did, when
/// its `Transfer` events moved another amount than `shown` asked for:
/// `AMOUNT_DIFFERS`, and `sent` with the moved amount when the token is in
/// the table of the chain.
fn amount_differs(
    chain: &Chain,
    record: &LogRecord,
    shown: &str,
    moved: U256,
    response: &mut Response,
) {
    let Some(token) = &record.token else {
        return;
    };
    let Some(asked) = record
        .hashes
        .iter()
        .position(|hash| hash == shown)
        .and_then(|at| record.units.get(at))
    else {
        return;
    };
    if moved == *asked {
        return;
    }
    let contract = token.contract.to_checksum(None);
    let known = chain.token_by_contract(&contract).map(Asset::known);
    let in_words = |units: U256| match &known {
        Some(
            asset @ Asset::Token {
                symbol: Some(symbol),
                ..
            },
        ) => format!("{} {symbol}", output::format_units(units, asset.decimals())),
        _ => format!("{units} minimal units of the token {contract}"),
    };
    response.warnings.push(tx::amount_differs(
        &in_words(moved),
        &in_words(*asked),
        token.to,
    ));
    if let (Some(asset), Ok(data)) = (&known, &mut response.result) {
        data["sent"] = asset.amount(moved);
    }
}

fn tx_response(chain: &Chain, hash: &str, status: &Status) -> Response {
    let mut data = json!({
        "hash": hash,
        "chain": chain.caip2(),
        "explorer": chain.explorer.map(|prefix| format!("{prefix}{hash}")),
    });
    if let Value::Object(fields) = status.fields() {
        for (key, value) in fields {
            data[key] = value;
        }
    }
    Response::success(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_are_digits_with_an_optional_fraction_within_the_decimals() {
        let max = "115792089237316195423570985008687907853269984665640564039457584007913129639935";
        let cases: [(&str, u8, Option<U256>); 14] = [
            ("1.5", 6, Some(U256::from(1_500_000))),
            ("0.000001", 6, Some(U256::from(1))),
            ("0.0000001", 6, None),
            ("1e3", 6, None),
            ("-1", 6, None),
            ("0", 6, None),
            ("0.000000", 6, None),
            ("1,5", 6, None),
            (" 1", 6, None),
            ("1.", 6, None),
            (".5", 6, None),
            (max, 0, Some(U256::MAX)),
            (
                "115792089237316195423570985008687907853269984665640564039457584007913129639936",
                0,
                None,
            ),
            (
                "115792089237316195423570985008687907853269984665640564039457584007913129639935",
                1,
                None,
            ),
        ];
        for (text, decimals, expected) in cases {
            assert_eq!(
                parse_amount(text, decimals),
                expected,
                "{text} with {decimals}"
            );
        }
    }

    #[test]
    fn addresses_need_a_valid_checksum_when_their_case_is_mixed() {
        let valid = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48";
        let expected: Address = valid.parse().unwrap();
        assert_eq!(parse_address(valid), Some(expected));
        assert_eq!(parse_address(&valid.to_lowercase()), Some(expected));
        assert_eq!(
            parse_address(&format!("0x{}", valid[2..].to_uppercase())),
            Some(expected)
        );
        for broken in [
            "0xa0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48",
            "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB4",
            "A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48",
            "0xG0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48",
            "vitalik.eth",
            "",
        ] {
            assert_eq!(parse_address(broken), None, "{broken}");
        }
    }
}
