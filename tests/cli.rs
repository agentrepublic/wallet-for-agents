//! Calls of the built binary: the envelope, help, `version` and `schema`.

mod common;

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use common::{run, schema};
use serde_json::{Value, json};

#[test]
fn every_call_prints_one_envelope_with_a_matching_exit_code() {
    // (arguments, expected ok). `run` checks the envelope and the exit code.
    let cases: &[(&[&str], bool)] = &[
        (&["version"], true),
        (&["--version"], true),
        (&["schema"], true),
        (&["--help"], true),
        (&["-h"], true),
        (&["help"], true),
        (&["help", "version"], true),
        (&["help", "--help"], true),
        (&["version", "--help"], true),
        (&["schema", "-h"], true),
        (&[], false),
        (&["frobnicate"], false),
        (&["--frobnicate"], false),
        (&["version", "--frobnicate"], false),
        (&["version", "extra"], false),
        (&["help", "frobnicate"], false),
        (&["--version", "schema"], false),
    ];
    for (args, expected_ok) in cases {
        let call = run(*args);
        assert_eq!(call.is_ok(), *expected_ok, "{args:?}: {}", call.envelope);
        if !expected_ok {
            assert_eq!(call.error()["code"], "USAGE", "{args:?}");
            assert_eq!(call.error()["retryable"], false, "{args:?}");
        }
        assert_eq!(call.stderr, "", "{args:?}: nothing is logged");
    }
}

#[cfg(unix)]
#[test]
fn argument_that_is_not_utf8_is_a_usage_error() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let call = run([OsStr::from_bytes(b"\xff\xfe")]);
    assert_eq!(call.error()["code"], "USAGE");
}

#[test]
fn call_without_arguments_points_to_schema() {
    let call = run::<[&str; 0], &str>([]);
    let error = call.error();
    assert_eq!(error["code"], "USAGE");
    assert_eq!(error["hint"], "run: wallet-for-agents schema");
}

#[test]
fn help_command_and_help_flag_print_the_same_text() {
    let pairs: &[(&[&str], &[&str])] = &[
        (&["help"], &["--help"]),
        (&["help", "version"], &["version", "--help"]),
        (&["help", "schema"], &["schema", "--help"]),
        (&["help", "help"], &["help", "--help"]),
    ];
    for (command, flag) in pairs {
        let by_command = run(*command).data()["help"].clone();
        let by_flag = run(*flag).data()["help"].clone();
        let text = by_flag.as_str().expect("help is a string");
        assert!(
            text.contains("Usage: wallet-for-agents"),
            "{flag:?}: {text}"
        );
        assert_eq!(by_command, by_flag, "{command:?} and {flag:?}");
    }
}

/// The commit that `version` must report: `HEAD` of this checkout, or `None`
/// when the package is not the top of a Git working tree.
fn checkout_commit() -> Option<String> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8(output.stdout).ok())
            .flatten()
            .map(|text| text.trim().to_owned())
    };
    let top = git(&["rev-parse", "--show-toplevel"])?;
    if Path::new(&top).canonicalize().ok()? != dir.canonicalize().ok()? {
        return None;
    }
    git(&["rev-parse", "HEAD"])
}

#[test]
fn version_reports_package_version_target_and_commit() {
    let call = run(["version"]);
    let data = call.data();
    assert_eq!(data["version"], env!("CARGO_PKG_VERSION"));
    let target = data["target"].as_str().expect("target is a string");
    assert!(
        target.starts_with(std::env::consts::ARCH),
        "target {target} does not match this machine"
    );
    assert_eq!(data["commit"], json!(checkout_commit()));

    let by_flag = run(["--version"]);
    assert_eq!(by_flag.data(), data);
}

/// The long flags listed under `Options:` in a help text.
fn flags_in_help(help: &str) -> BTreeSet<String> {
    help.lines()
        .skip_while(|line| *line != "Options:")
        .skip(1)
        .take_while(|line| !line.is_empty())
        .flat_map(str::split_whitespace)
        .map(|word| word.trim_end_matches(','))
        .filter(|word| word.starts_with("--"))
        .map(str::to_owned)
        .collect()
}

fn flags_in_schema(flags: &Value) -> BTreeSet<String> {
    flags
        .as_array()
        .expect("flags is an array")
        .iter()
        .map(|flag| flag["name"].as_str().expect("a flag has a name").to_owned())
        .collect()
}

#[test]
fn schema_lists_every_flag_that_help_shows() {
    let schema = schema();
    let root_help = run(["--help"]).data()["help"].as_str().unwrap().to_owned();
    let root_flags = flags_in_help(&root_help);
    assert!(root_flags.contains("--version"), "{root_help}");
    assert!(root_flags.contains("--home"), "{root_help}");
    let home = schema["global_flags"]
        .as_array()
        .unwrap()
        .iter()
        .find(|flag| flag["name"] == "--home")
        .expect("schema lists --home");
    assert_eq!(home["default"], "$HOME/.wallet-for-agents");
    assert_eq!(flags_in_schema(&schema["global_flags"]), root_flags);

    let commands = schema["commands"].as_array().expect("commands is an array");
    let names: BTreeSet<&str> = commands
        .iter()
        .map(|command| command["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        BTreeSet::from([
            "address", "balance", "help", "init", "schema", "send", "tx", "version"
        ])
    );
    for command in commands {
        let name = command["name"].as_str().unwrap();
        let help = run([name, "--help"]).data()["help"]
            .as_str()
            .unwrap()
            .to_owned();
        let shown = flags_in_help(&help);
        assert!(shown.contains("--help"), "{name}: {help}");
        assert_eq!(flags_in_schema(&command["flags"]), shown, "{name}");
    }
}

#[test]
fn schema_lists_error_codes_with_retryable() {
    let schema = schema();
    assert_eq!(
        schema["errors"],
        json!([
            {"code": "USAGE", "retryable": false},
            {"code": "INTERNAL", "retryable": false},
            {"code": "IO_ERROR", "retryable": false},
            {"code": "NO_WALLET", "retryable": false},
            {"code": "INVALID_KEY", "retryable": false},
            {"code": "UNKNOWN_CHAIN", "retryable": false},
            {"code": "UNKNOWN_TOKEN", "retryable": false},
            {"code": "INVALID_TOKEN", "retryable": false},
            {"code": "INVALID_AMOUNT", "retryable": false},
            {"code": "INVALID_ADDRESS", "retryable": false},
            {"code": "RPC_UNAVAILABLE", "retryable": true},
            {"code": "WRONG_CHAIN", "retryable": false},
            {"code": "UNSUPPORTED_CHAIN", "retryable": false},
            {"code": "FORBIDDEN_RECIPIENT", "retryable": false},
            {"code": "INSUFFICIENT_FUNDS", "retryable": false},
            {"code": "INSUFFICIENT_GAS", "retryable": false},
            {"code": "TRANSFER_WOULD_FAIL", "retryable": false},
            {"code": "DUPLICATE_PAYMENT", "retryable": false},
            {"code": "BUSY", "retryable": true},
            {"code": "PREVIOUS_SEND_PENDING", "retryable": true},
            {"code": "PREVIOUS_SEND_UNRESOLVED", "retryable": true},
            {"code": "SEND_REJECTED", "retryable": false},
            {"code": "TX_FAILED", "retryable": false},
            {"code": "LOG_UNREADABLE", "retryable": false},
            {"code": "TOKENS_LEFT_BEHIND", "retryable": false},
        ])
    );
    assert_eq!(
        schema["warnings"],
        json!([
            "INSECURE_PERMISSIONS",
            "GAS_ESTIMATE_UNAVAILABLE",
            "PREVIOUS_SEND_FINISHED",
            "STATUS_UNKNOWN",
            "REPLACEMENT_UNAFFORDABLE",
            "RECIPIENT_IS_SELF",
            "AMOUNT_DIFFERS"
        ])
    );
    assert_eq!(schema["version"], env!("CARGO_PKG_VERSION"));
}
