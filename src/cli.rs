//! Command-line parsing and the commands of this build.

use std::ffi::OsString;

use clap::error::ErrorKind;
use clap::{Arg, ArgAction, Command};
use serde_json::{Value, json};

use crate::build_info;
use crate::output::{ErrorCode, Failure, Response, WarningCode};

const NAME: &str = "wallet-for-agents";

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
                    format!("unknown command '{name}'"),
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
        message,
        format!("run: {NAME} --help"),
    ))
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
