//! Runs the built binary and checks the rules every call must follow.
//!
//! Every test that runs the binary goes through [`run`], so each call is
//! checked for one envelope on stdout, an exit code that agrees with `ok`, and
//! error and warning codes that `schema` lists.

// Each test file uses its own part of these helpers.
#![allow(dead_code)]

pub mod node;
pub mod stub;

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Map, Value};

/// The outcome of one call of the binary.
pub struct Call {
    pub envelope: Value,
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
}

impl Call {
    pub fn is_ok(&self) -> bool {
        self.envelope["ok"] == Value::Bool(true)
    }

    /// The `data` object of a successful call.
    pub fn data(&self) -> &Value {
        assert!(self.is_ok(), "expected success, got {}", self.envelope);
        &self.envelope["data"]
    }

    /// The `error` object of a failed call.
    pub fn error(&self) -> &Value {
        assert!(!self.is_ok(), "expected failure, got {}", self.envelope);
        &self.envelope["error"]
    }
}

/// A temporary folder for one test, removed when the test ends.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(name: &str) -> Scratch {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let number = NEXT.fetch_add(1, Ordering::SeqCst);
        let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("{name}-{}-{number}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("the scratch folder is created");
        Scratch(path)
    }

    /// A data directory inside the scratch folder; it does not exist yet.
    pub fn home(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The proxy variables that the HTTP client of the binary reads.
pub const PROXY_VARIABLES: [&str; 6] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
];

/// A command of the binary with `args`, without the key variable and
/// without proxy variables, so that local test endpoints are reached
/// directly.
pub fn command<I, S>(args: I) -> Command
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut process = Command::new(BINARY);
    process.args(args).env_remove("WALLET_FOR_AGENTS_KEY");
    for name in PROXY_VARIABLES {
        process.env_remove(name);
    }
    process
}

/// Creates a wallet in a new data directory of `scratch`; returns the
/// directory and the address.
pub fn new_wallet(scratch: &Scratch) -> (PathBuf, String) {
    let home = scratch.home("wallet");
    let call = run_command(command(["init", "--home"]).arg(&home));
    let address = call.data()["address"].as_str().unwrap().to_owned();
    (home, address)
}

/// Runs the binary with `args` and `--home <home>`.
pub fn run_in<S: AsRef<OsStr>>(home: &Path, args: &[S]) -> Call {
    run_command(command(args).arg("--home").arg(home))
}

/// The path of the built binary.
pub const BINARY: &str = env!("CARGO_BIN_EXE_wallet-for-agents");

/// Runs the binary with `args` and checks the rules of every call.
pub fn run<I, S>(args: I) -> Call
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_command(Command::new(BINARY).args(args))
}

/// Runs a prepared command of the binary and checks the rules of every call.
pub fn run_command(command: &mut Command) -> Call {
    check_output(command.output().expect("the binary starts"))
}

/// Checks the output of a finished call of the binary against the rules of
/// every call.
pub fn check_output(output: Output) -> Call {
    let call = check_envelope_and_exit_code(output);
    check_codes_are_in_schema(&call.envelope);
    call
}

/// Runs the binary and checks the envelope and the exit code, but not the
/// codes against `schema`. Used to read `schema` itself.
fn run_unchecked<I, S>(args: I) -> Call
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    check_envelope_and_exit_code(
        Command::new(BINARY)
            .args(args)
            .output()
            .expect("the binary starts"),
    )
}

fn check_envelope_and_exit_code(output: Output) -> Call {
    let stdout = String::from_utf8(output.stdout).expect("stdout is UTF-8");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    let line = stdout
        .strip_suffix('\n')
        .unwrap_or_else(|| panic!("stdout must end with a newline: {stdout:?}"));
    assert!(
        !line.contains('\n'),
        "stdout must hold exactly one line: {stdout:?}"
    );
    // Readers that split text by Unicode rules break lines there too.
    assert!(
        !line.contains(['\u{2028}', '\u{2029}']),
        "stdout must not hold a raw line or paragraph separator: {stdout:?}"
    );
    let envelope: Value = serde_json::from_str(line)
        .unwrap_or_else(|error| panic!("stdout is not one JSON value ({error}): {stdout:?}"));
    check_envelope_shape(&envelope);

    let call = Call {
        envelope,
        stdout,
        stderr,
        exit_code: output.status.code(),
    };
    if call.is_ok() {
        assert_eq!(call.exit_code, Some(0), "ok: true needs exit code 0");
    } else {
        assert!(
            call.exit_code.is_some_and(|code| code != 0),
            "ok: false needs a non-zero exit code, got {:?}",
            call.exit_code
        );
    }
    call
}

fn keys(object: &Map<String, Value>) -> Vec<&str> {
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    keys
}

fn check_envelope_shape(envelope: &Value) {
    let object = envelope.as_object().expect("the envelope is a JSON object");
    let warnings = object["warnings"].as_array().expect("warnings is an array");
    for warning in warnings {
        let warning = warning.as_object().expect("a warning is an object");
        assert_eq!(keys(warning), ["code", "message"], "{envelope}");
        assert!(warning["code"].is_string() && warning["message"].is_string());
    }
    match object.get("ok") {
        Some(Value::Bool(true)) => {
            assert_eq!(keys(object), ["data", "ok", "warnings"], "{envelope}");
        }
        Some(Value::Bool(false)) => {
            assert_eq!(keys(object), ["error", "ok", "warnings"], "{envelope}");
            let error = object["error"].as_object().expect("error is an object");
            assert_eq!(
                keys(error),
                ["code", "details", "hint", "message", "retryable"],
                "{envelope}"
            );
            assert!(error["code"].is_string(), "{envelope}");
            assert!(error["message"].is_string(), "{envelope}");
            assert!(error["hint"].is_string(), "{envelope}");
            assert!(error["retryable"].is_boolean(), "{envelope}");
            assert!(error["details"].is_object(), "{envelope}");
        }
        other => panic!("ok must be true or false, got {other:?}"),
    }
}

/// The `data` of `schema`, read once per test binary.
pub fn schema() -> &'static Value {
    static SCHEMA: OnceLock<Value> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        let call = run_unchecked(["schema"]);
        call.data().clone()
    })
}

fn check_codes_are_in_schema(envelope: &Value) {
    let schema = schema();
    if let Some(error) = envelope.get("error") {
        let listed = schema["errors"]
            .as_array()
            .expect("schema lists errors")
            .iter()
            .find(|entry| entry["code"] == error["code"])
            .unwrap_or_else(|| panic!("error code {} is not in schema", error["code"]));
        assert_eq!(
            listed["retryable"], error["retryable"],
            "retryable of {} differs from schema",
            error["code"]
        );
    }
    let listed_warnings = schema["warnings"]
        .as_array()
        .expect("schema lists warnings");
    for warning in envelope["warnings"].as_array().into_iter().flatten() {
        assert!(
            listed_warnings.contains(&warning["code"]),
            "warning code {} is not in schema",
            warning["code"]
        );
    }
}

/// An RPC URL with an access key, and a text in which the node repeats the
/// key or a part of it apart from the URL.
pub struct RepeatedKey {
    pub name: &'static str,
    /// The user part with its `@`, or nothing.
    user: &'static str,
    /// The path and the query.
    target: &'static str,
    pub text: &'static str,
}

impl RepeatedKey {
    /// The URL of the endpoint at `base`, which is `http://<authority>/`.
    pub fn url(&self, base: &str) -> String {
        let authority = base.trim_start_matches("http://").trim_end_matches('/');
        format!("http://{}{authority}{}", self.user, self.target)
    }

    /// Whether `output` holds the key or a part of it, in any case.
    pub fn is_in(output: &str) -> bool {
        output.to_ascii_lowercase().contains("k3yonly4")
    }
}

/// The ways in which a node can repeat an access key.
pub const REPEATED_KEYS: [RepeatedKey; 7] = [
    RepeatedKey {
        name: "the last segment of the path",
        user: "",
        target: "/v2/K3yOnly4T3st",
        text: "invalid api key K3yOnly4T3st",
    },
    RepeatedKey {
        name: "the path without its last slash",
        user: "",
        target: "/K3yOnly4T3st/",
        text: "no such endpoint /K3yOnly4T3st",
    },
    RepeatedKey {
        name: "the value of a parameter",
        user: "",
        target: "/?apikey=K3yOnly4T3st",
        text: "invalid api key K3yOnly4T3st",
    },
    RepeatedKey {
        name: "the password",
        user: "user:K3yOnly4T3st@",
        target: "/",
        text: "bad password K3yOnly4T3st",
    },
    RepeatedKey {
        name: "the key in another case",
        user: "",
        target: "/v2/K3yOnly4T3st",
        text: "invalid api key k3yonly4t3st",
    },
    RepeatedKey {
        name: "the key without its percent encoding",
        user: "",
        target: "/v2/K3y%4Fnly4T3st",
        text: "invalid api key K3yOnly4T3st",
    },
    RepeatedKey {
        name: "a part of the key",
        user: "",
        target: "/v2/K3yOnly4T3st",
        text: "invalid api key K3yOnly4...",
    },
];
