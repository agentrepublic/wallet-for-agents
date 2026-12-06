//! Command-line parsing and the commands of this build.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use clap::error::ErrorKind;
use clap::parser::ValueSource;
use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::{Value, json};

use crate::build_info;
use crate::keys::{self, KeyError, Wallet};
use crate::output::{ErrorCode, Failure, Response, Warning, WarningCode};

const NAME: &str = "wallet-for-agents";

/// The data directory when `--home` is not given, as help and `schema`
/// show it. The path itself is built from `HOME` at run time.
const DEFAULT_HOME: &str = "$HOME/.wallet-for-agents";

/// The name of the data directory inside `HOME`.
const HOME_DIR_NAME: &str = ".wallet-for-agents";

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
        .subcommand(Command::new("address").about(format!(
            "Print the address of the wallet key: {} if set, otherwise the key file",
            keys::KEY_ENV
        )))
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
        (Some(("address", sub)), false) => wallet_command(sub, keys::load, false),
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
                    keys::hide_keys(&format!("unknown command '{name}'")),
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
        // The message repeats arguments; one may be a key passed by mistake.
        keys::hide_keys(message),
        format!("run: {NAME} --help"),
    ))
}

/// Runs `init` or `address`: both take the data directory and the key
/// variable, and print the same fields; `init` also prints `created`.
fn wallet_command(
    matches: &ArgMatches,
    action: fn(&Path, Option<OsString>) -> Result<Wallet, KeyError>,
    report_created: bool,
) -> Response {
    let home = match home(matches) {
        Ok(home) => home,
        Err(failure) => return Response::failure(failure),
    };
    let wallet = match action(&home, std::env::var_os(keys::KEY_ENV)) {
        Ok(wallet) => wallet,
        Err(error) => return Response::failure(key_failure(error)),
    };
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
    response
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

fn key_failure(error: KeyError) -> Failure {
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
        "chains": [],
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
