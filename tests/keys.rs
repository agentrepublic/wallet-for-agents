//! Calls of the built binary: `init`, `address` and the wallet key.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

use common::node::Anvil;
use common::stub::{Reply, Stub, closed_url};
use common::{BINARY, Call, PROXY_VARIABLES, Scratch, check_output, run_command};
use serde_json::Value;

const KEY_ENV: &str = "WALLET_FOR_AGENTS_KEY";

/// A recipient for test payments.
const RECIPIENT: &str = "0x000000000000000000000000000000000000dEaD";

/// Publicly known development keys of the local test node `anvil`
/// (Foundry), with their addresses as Foundry lists them. They never hold
/// real funds. The addresses are not computed by this program.
const KNOWN_PAIRS: [(&str, &str); 2] = [
    (
        "ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266",
    ),
    (
        "59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d",
        "0x70997970C51812dc3A010C7d01b50e0d17dc79C8",
    ),
];

/// The order of the secp256k1 curve; this number and above are not keys.
const CURVE_ORDER: &str = "fffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141";

/// A command of the binary with `--home` and without the key variable,
/// unless `key` gives its value.
fn wallet(command: &str, home: &Path, key: Option<&str>) -> Command {
    let mut process = Command::new(BINARY);
    process.arg(command).arg("--home").arg(home);
    process.env_remove(KEY_ENV);
    if let Some(key) = key {
        process.env(KEY_ENV, key);
    }
    process
}

fn call(command: &str, home: &Path, key: Option<&str>) -> Call {
    run_command(&mut wallet(command, home, key))
}

/// The same call, started by a shell that first sets `umask`.
fn call_with_umask(umask: &str, command: &str, home: &Path) -> Call {
    let mut process = Command::new("sh");
    process
        .args(["-c", &format!("umask {umask} && exec \"$0\" \"$@\"")])
        .arg(BINARY)
        .arg(command)
        .arg("--home")
        .arg(home)
        .env_remove(KEY_ENV);
    run_command(&mut process)
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path)
        .expect("the path exists")
        .permissions()
        .mode()
        & 0o777
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("the mode is set");
}

fn warning_codes(call: &Call) -> Vec<String> {
    call.envelope["warnings"]
        .as_array()
        .expect("warnings is an array")
        .iter()
        .map(|warning| warning["code"].as_str().unwrap().to_owned())
        .collect()
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .expect("the directory is readable")
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Checks the text that `init` writes: `0x`, 64 lowercase digits, newline.
fn check_key_file_text(text: &str) {
    let digits = text
        .strip_prefix("0x")
        .and_then(|rest| rest.strip_suffix('\n'))
        .unwrap_or_else(|| panic!("unexpected key file layout: {} bytes", text.len()));
    assert_eq!(digits.len(), 64);
    assert!(
        digits
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );
}

#[test]
fn init_then_address_report_the_same_new_wallet() {
    let scratch = Scratch::new("user-path");
    let home = scratch.home("wallet");
    let init = call("init", &home, None);
    let data = init.data();
    assert_eq!(data["created"], true);
    assert_eq!(data["key_source"], "file");
    assert_eq!(data["home"], home.to_str().unwrap());
    let address = data["address"].as_str().unwrap().to_owned();
    assert!(
        address.starts_with("0x") && address.len() == 42,
        "{address}"
    );

    let shown = call("address", &home, None);
    assert_eq!(shown.data()["address"], address.as_str());
    assert_eq!(shown.data()["key_source"], "file");
    assert_eq!(shown.data()["home"], home.to_str().unwrap());
    assert!(shown.data().get("created").is_none());
    assert_eq!(entries(&home), ["key"]);
    check_key_file_text(&fs::read_to_string(home.join("key")).unwrap());

    // The key file holds the key of that address.
    let text = fs::read_to_string(home.join("key")).unwrap();
    let by_variable = call("address", &scratch.home("empty"), Some(&text));
    assert_eq!(by_variable.data()["address"], address.as_str());

    // Another wallet gets another key.
    let other = call("init", &scratch.home("other"), None);
    assert_ne!(other.data()["address"], address.as_str());
}

#[test]
fn init_creates_a_private_directory_and_key_file_under_any_umask() {
    let scratch = Scratch::new("umask");
    for umask in ["000", "022", "077", "277"] {
        let home = scratch.home(&format!("wallet-{umask}"));
        let call = call_with_umask(umask, "init", &home);
        assert_eq!(call.data()["created"], true, "umask {umask}");
        assert_eq!(mode(&home), 0o700, "directory, umask {umask}");
        assert_eq!(mode(&home.join("key")), 0o600, "key file, umask {umask}");
        assert!(warning_codes(&call).is_empty(), "umask {umask}");
    }
}

#[test]
fn repeated_init_keeps_the_key() {
    let scratch = Scratch::new("repeat");
    let home = scratch.home("wallet");
    let first = call("init", &home, None);
    let before = fs::read(home.join("key")).unwrap();
    let second = call("init", &home, None);
    assert_eq!(second.data()["created"], false);
    assert_eq!(second.data()["address"], first.data()["address"]);
    assert_eq!(fs::read(home.join("key")).unwrap(), before);
}

#[test]
fn concurrent_init_creates_exactly_one_key() {
    const PROCESSES: usize = 8;
    const ROUNDS: usize = 20;
    let scratch = Scratch::new("concurrent");
    for round in 0..ROUNDS {
        let home = scratch.home(&format!("wallet-{round}"));
        let go = scratch.0.join(format!("go-{round}"));
        // Each shell waits for the start file, so that all processes start
        // `init` at nearly the same moment.
        let children: Vec<_> = (0..PROCESSES)
            .map(|_| {
                Command::new("sh")
                    .args([
                        "-c",
                        "while [ ! -e \"$1\" ]; do :; done; shift; exec \"$@\"",
                        "sh",
                    ])
                    .arg(&go)
                    .arg(BINARY)
                    .args(["init", "--home"])
                    .arg(&home)
                    .env_remove(KEY_ENV)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .expect("the shell starts")
            })
            .collect();
        fs::write(&go, "").unwrap();
        let calls: Vec<Call> = children
            .into_iter()
            .map(|child| check_output(child.wait_with_output().unwrap()))
            .collect();

        let addresses: Vec<&Value> = calls.iter().map(|call| &call.data()["address"]).collect();
        assert!(
            addresses.iter().all(|address| *address == addresses[0]),
            "round {round}: {addresses:?}"
        );
        let created = calls
            .iter()
            .filter(|call| call.data()["created"] == true)
            .count();
        assert_eq!(created, 1, "round {round}");
        assert_eq!(entries(&home), ["key"], "round {round}");
        check_key_file_text(&fs::read_to_string(home.join("key")).unwrap());
        assert_eq!(
            call("address", &home, None).data()["address"],
            *addresses[0]
        );
    }
}

#[test]
fn key_variable_wins_over_the_key_file() {
    let scratch = Scratch::new("variable");
    let home = scratch.home("wallet");
    let from_file = call("init", &home, None).data()["address"].clone();
    let file_before = fs::read(home.join("key")).unwrap();
    let (key, expected) = KNOWN_PAIRS[0];
    for command in ["address", "init"] {
        let call = call(command, &home, Some(key));
        assert_eq!(call.data()["address"], expected, "{command}");
        assert_eq!(call.data()["key_source"], "env", "{command}");
        assert_ne!(call.data()["address"], from_file, "{command}");
    }
    assert_eq!(fs::read(home.join("key")).unwrap(), file_before);

    // With the variable set, `init` creates neither the directory nor a file.
    let fresh = scratch.home("fresh");
    let init = call("init", &fresh, Some(key));
    assert_eq!(init.data()["created"], false);
    assert_eq!(init.data()["key_source"], "env");
    assert!(!fresh.exists());
}

#[test]
fn addresses_match_known_key_pairs_in_every_accepted_form() {
    let scratch = Scratch::new("known");
    for (key, expected) in KNOWN_PAIRS {
        let forms = [
            key.to_owned(),
            format!("0x{key}"),
            format!("  0x{}\n", key.to_uppercase()),
        ];
        for form in &forms {
            let by_variable = call("address", &scratch.home("none"), Some(form));
            assert_eq!(by_variable.data()["address"], expected, "variable {form:?}");

            let home = scratch.home("file");
            fs::create_dir_all(&home).unwrap();
            set_mode(&home, 0o700);
            fs::write(home.join("key"), form).unwrap();
            set_mode(&home.join("key"), 0o600);
            let by_file = call("address", &home, None);
            assert_eq!(by_file.data()["address"], expected, "file {form:?}");
            assert_eq!(by_file.data()["key_source"], "file");
        }
    }
}

#[test]
fn invalid_key_variable_is_refused_without_falling_back_to_the_file() {
    let scratch = Scratch::new("invalid");
    let home = scratch.home("wallet");
    call("init", &home, None);
    let zero = "0".repeat(64);
    let values = [
        String::new(),
        "   ".to_owned(),
        "ab".repeat(31) + "a",
        "ab".repeat(32) + "a",
        "ab".repeat(31) + "ag",
        zero.clone(),
        format!("0x{zero}"),
        CURVE_ORDER.to_owned(),
        format!("0x{}", CURVE_ORDER.to_uppercase()),
    ];
    for value in &values {
        for command in ["address", "init"] {
            let call = call(command, &home, Some(value));
            assert_eq!(call.error()["code"], "INVALID_KEY", "{command} {value:?}");
        }
        let fresh = scratch.home("fresh");
        call("init", &fresh, Some(value));
        assert!(!fresh.exists(), "{value:?}");
    }
}

#[test]
fn invalid_key_file_is_refused_and_kept() {
    let scratch = Scratch::new("invalid-file");
    let home = scratch.home("wallet");
    fs::create_dir_all(&home).unwrap();
    set_mode(&home, 0o700);
    let text = format!("0x{CURVE_ORDER}\n");
    fs::write(home.join("key"), &text).unwrap();
    set_mode(&home.join("key"), 0o600);
    for command in ["address", "init"] {
        let call = call(command, &home, None);
        assert_eq!(call.error()["code"], "INVALID_KEY", "{command}");
    }
    assert_eq!(fs::read_to_string(home.join("key")).unwrap(), text);
}

/// Whether `text` contains `digits` in lower or upper case.
fn contains_key(text: &str, digits: &str) -> bool {
    text.contains(&digits.to_lowercase()) || text.contains(&digits.to_uppercase())
}

/// Checks that no output of `call` and no file under `home` other than the
/// key file contains `digits`; the files of subdirectories are read too.
fn check_not_printed(call: &Call, home: &Path, digits: &str, what: &str) {
    assert!(!contains_key(&call.stdout, digits), "stdout: {what}");
    assert!(!contains_key(&call.stderr, digits), "stderr: {what}");
    if home.is_dir() {
        let mut pending = vec![home.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for name in entries(&dir) {
                let path = dir.join(&name);
                if path == home.join("key") {
                    continue;
                }
                if path.is_dir() {
                    pending.push(path);
                    continue;
                }
                let content = fs::read(&path).unwrap();
                let content = String::from_utf8_lossy(&content);
                assert!(
                    !contains_key(&content, digits),
                    "file {}: {what}",
                    path.display()
                );
            }
        }
    }
}

/// A `send` of the binary to `node` with `--home` and the key variable
/// `key`, without proxy variables.
fn send(home: &Path, key: Option<&str>, node: &str, args: &[&str]) -> Call {
    let mut process = wallet("send", home, key);
    process.args(["--chain", "31337", "--rpc", node, "--timeout", "20"]);
    process.args(args);
    for name in PROXY_VARIABLES {
        process.env_remove(name);
    }
    run_command(&mut process)
}

#[test]
fn key_is_never_printed() {
    let scratch = Scratch::new("secret");

    // A key that this program created.
    let home = scratch.home("wallet");
    let calls = [
        call("init", &home, None),
        call("init", &home, None),
        call("address", &home, None),
    ];
    let text = fs::read_to_string(home.join("key")).unwrap();
    let digits = text.trim().trim_start_matches("0x");
    // Control: the search finds the key where it is.
    assert!(contains_key(&text, digits));
    for (number, call) in calls.iter().enumerate() {
        check_not_printed(call, &home, digits, &format!("created key, call {number}"));
    }

    // A key from the variable, valid and invalid.
    let (key, _) = KNOWN_PAIRS[1];
    let invalid = &key[..63];
    for command in ["init", "address"] {
        for value in [key.to_owned(), format!("0x{key}")] {
            let call = call(command, &home, Some(&value));
            assert!(call.is_ok());
            check_not_printed(&call, &home, key, &format!("{command} with the variable"));
        }
        let call = call(command, &home, Some(invalid));
        assert_eq!(call.error()["code"], "INVALID_KEY");
        check_not_printed(
            &call,
            &home,
            invalid,
            &format!("{command} with an invalid variable"),
        );
    }

    // Commands that do not use the key, run with the variable set to a
    // valid and to an invalid key, with and without 0x.
    let other_commands: [&[&str]; 8] = [
        &["version"],
        &["--version"],
        &["schema"],
        &["help"],
        &["help", "init"],
        &["init", "--help"],
        &["address", "--help"],
        &["send", "--help"],
    ];
    for args in other_commands {
        for (value, digits) in [
            (key.to_owned(), key),
            (format!("0x{key}"), key),
            (invalid.to_owned(), invalid),
            (format!("0x{invalid}"), invalid),
        ] {
            let mut process = Command::new(BINARY);
            process.args(args).env(KEY_ENV, &value);
            let call = run_command(&mut process);
            assert!(call.is_ok(), "{args:?}");
            check_not_printed(&call, &home, digits, &format!("{args:?} with the variable"));
        }
    }

    // Sends sign with the key and write the log of sends: with the key file
    // and with the variable, with and without 0x; a dry run and a payment.
    let node = Anvil::start(31337, &[]);
    let paying = scratch.home("paying");
    let created = crate::call("init", &paying, None);
    let paying_address = created.data()["address"].as_str().unwrap().to_owned();
    node.set_balance(&paying_address, 10u128.pow(18));
    let paying_text = fs::read_to_string(paying.join("key")).unwrap();
    let paying_digits = paying_text.trim().trim_start_matches("0x").to_owned();
    let with_0x = format!("0x{key}");
    let keys: [(Option<&str>, &str); 3] = [
        (None, &paying_digits),
        (Some(key), key),
        (Some(&with_0x), key),
    ];
    for (number, (variable, digits)) in keys.into_iter().enumerate() {
        let amount = format!("0.00{}", number + 1);
        for extra in [&["--dry-run"][..], &[]] {
            let mut args = vec!["--to", RECIPIENT, "--amount", &amount];
            args.extend_from_slice(extra);
            let answer = send(&paying, variable, &node.url, &args);
            assert!(answer.is_ok(), "{}", answer.envelope);
            check_not_printed(&answer, &paying, digits, &format!("send {args:?}"));
        }
    }
    let answer = send(
        &paying,
        Some(invalid),
        &node.url,
        &["--to", RECIPIENT, "--amount", "1"],
    );
    assert_eq!(answer.error()["code"], "INVALID_KEY");
    check_not_printed(&answer, &paying, invalid, "send with an invalid variable");
    // Control: the logs of both keys hold signed transactions.
    let logs = entries(&paying.join("sends"));
    let signed: usize = logs
        .iter()
        .filter(|name| name.ends_with(".jsonl"))
        .map(|name| {
            let text = fs::read_to_string(paying.join("sends").join(name)).unwrap();
            text.matches("\"raw\"").count()
        })
        .sum();
    assert_eq!(signed, 3, "{logs:?}");

    // An invalid key file whose text is almost a key.
    let broken = scratch.home("broken");
    fs::create_dir_all(&broken).unwrap();
    set_mode(&broken, 0o700);
    fs::write(broken.join("key"), format!("0x{invalid}g\n")).unwrap();
    set_mode(&broken.join("key"), 0o600);
    for command in ["init", "address"] {
        let call = call(command, &broken, None);
        assert_eq!(call.error()["code"], "INVALID_KEY");
        check_not_printed(
            &call,
            &broken,
            invalid,
            &format!("{command} with an invalid file"),
        );
    }

    // A key passed by mistake as an argument is refused and not repeated.
    let arguments: [Vec<String>; 6] = [
        vec!["init".into(), key.into()],
        vec!["init".into(), format!("0x{key}")],
        vec!["address".into(), "--key".into(), key.into()],
        vec!["init".into(), format!("--key=0x{key}")],
        vec![key.into()],
        vec!["help".into(), key.into()],
    ];
    for args in &arguments {
        let mut process = Command::new(BINARY);
        process.args(args).env_remove(KEY_ENV);
        let call = run_command(&mut process);
        assert_eq!(call.error()["code"], "USAGE", "{args:?}");
        check_not_printed(&call, &home, key, &format!("argument {args:?}"));
    }
}

#[test]
fn existing_directory_keeps_its_mode_and_exposed_key_is_reported() {
    let scratch = Scratch::new("exposed");

    let open_home = scratch.home("open");
    fs::create_dir_all(&open_home).unwrap();
    set_mode(&open_home, 0o755);
    for command in ["init", "address"] {
        let call = call(command, &open_home, None);
        assert!(call.is_ok(), "{command}");
        assert_eq!(warning_codes(&call), ["INSECURE_PERMISSIONS"], "{command}");
    }
    assert_eq!(mode(&open_home), 0o755);
    assert_eq!(mode(&open_home.join("key")), 0o600);

    let home = scratch.home("private");
    call("init", &home, None);
    assert!(warning_codes(&call("address", &home, None)).is_empty());
    set_mode(&home.join("key"), 0o644);
    for command in ["init", "address"] {
        let call = call(command, &home, None);
        assert!(call.is_ok(), "{command}");
        assert_eq!(warning_codes(&call), ["INSECURE_PERMISSIONS"], "{command}");
    }
    assert_eq!(mode(&home.join("key")), 0o644);
    assert_eq!(mode(&home), 0o700);
}

#[test]
fn permission_warnings_give_a_shell_command_that_works_for_any_path() {
    let scratch = Scratch::new("quoted");
    // A neighbor that an unquoted path with a space would also name.
    let neighbor = scratch.home("my");
    fs::create_dir_all(&neighbor).unwrap();
    set_mode(&neighbor, 0o755);

    for name in ["my wallet", "it's my wallet"] {
        let home = scratch.home(name);
        call("init", &home, None);
        set_mode(&home, 0o755);
        set_mode(&home.join("key"), 0o644);

        let exposed = call("address", &home, None);
        assert_eq!(
            warning_codes(&exposed),
            ["INSECURE_PERMISSIONS", "INSECURE_PERMISSIONS"]
        );
        let quoted = |path: &Path| format!("'{}'", path.to_str().unwrap().replace('\'', r"'\''"));
        let messages: Vec<&str> = exposed.envelope["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|warning| warning["message"].as_str().unwrap())
            .collect();
        assert!(
            messages[0].ends_with(&format!("; run: chmod 700 {}", quoted(&home))),
            "{}",
            messages[0]
        );
        assert!(
            messages[1].ends_with(&format!("; run: chmod 600 {}", quoted(&home.join("key")))),
            "{}",
            messages[1]
        );

        // The suggested commands, run by a shell, fix exactly these paths.
        for message in messages {
            let (_, command) = message.split_once("; run: ").unwrap();
            let status = Command::new("sh")
                .args(["-c", command])
                .stdin(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "{command}");
        }
        assert_eq!(mode(&home), 0o700, "{name}");
        assert_eq!(mode(&home.join("key")), 0o600, "{name}");
        assert!(warning_codes(&call("address", &home, None)).is_empty());
    }
    assert_eq!(mode(&neighbor), 0o755);
}

#[test]
fn address_without_a_chain_makes_no_network_request() {
    let scratch = Scratch::new("offline");
    let home = scratch.home("wallet");
    let created = call("init", &home, None);
    // Every proxy variable points to a stub that records what reaches it.
    let proxy = Stub::start(|_| Reply::Error(-32601, "method not found".to_owned()));
    let through_proxy = |args: &[&str]| {
        let mut process = wallet("address", &home, None);
        process.args(args);
        for name in PROXY_VARIABLES {
            process.env(name, proxy.url());
        }
        run_command(&mut process)
    };
    let shown = through_proxy(&[]);
    assert_eq!(shown.data()["address"], created.data()["address"]);
    assert!(proxy.requests().is_empty(), "{:?}", proxy.requests());

    // Control: a call that does use the network reaches the same proxy.
    let on_chain = through_proxy(&["--chain", "ethereum", "--rpc", "http://rpc.invalid/"]);
    assert_eq!(on_chain.data()["address"], created.data()["address"]);
    assert!(!proxy.requests().is_empty());
}

#[test]
fn key_is_never_printed_by_token_payments_and_payments_of_all() {
    // Chain 1 with the test token as both known tokens; the wallet key is
    // in a key file, and in the variable, with and without 0x.
    let node = Anvil::start(1, &[]);
    let usdc = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48";
    let usdt = "0xdAC17F958D2ee523a2206206994597C13D831ec7";
    node.install_test_token(usdc, 6, "USDC", 0);
    node.install_test_token(usdt, 6, "USDT", 0);
    let scratch = Scratch::new("secret-token");
    let paying = scratch.home("paying");
    let created = call("init", &paying, None);
    let file_address = created.data()["address"].as_str().unwrap().to_owned();
    let file_text = fs::read_to_string(paying.join("key")).unwrap();
    let file_digits = file_text.trim().trim_start_matches("0x").to_owned();
    let (key, key_address) = KNOWN_PAIRS[1];
    let with_0x = format!("0x{key}");
    let keys: [(Option<&str>, &str, &str); 3] = [
        (None, &file_digits, &file_address),
        (Some(key), key, key_address),
        (Some(&with_0x), key, key_address),
    ];
    for (number, (variable, digits, address)) in keys.into_iter().enumerate() {
        // The last two keys are one wallet: each round pays its own
        // recipient.
        let to = format!("0x{:040x}", 0xdead_0000_u64 + number as u64);
        node.set_balance(address, 10u128.pow(18));
        node.set_token_balance(usdc, address, 5_000_000);
        node.set_token_balance(usdt, address, 0);
        node.set_holdback(usdc, 0);
        node.set_token_mode(usdc, 0);
        let send = |args: &[&str]| {
            let mut process = wallet("send", &paying, variable);
            process.args(["--chain", "ethereum", "--rpc", &node.url, "--timeout", "20"]);
            process.args(["--to", &to]).args(args);
            for name in PROXY_VARIABLES {
                process.env_remove(name);
            }
            run_command(&mut process)
        };
        let mut calls = Vec::new();
        // A token payment, its dry run, and one with AMOUNT_DIFFERS.
        calls.push(send(&["--token", "USDC", "--amount", "1", "--dry-run"]));
        calls.push(send(&["--token", "USDC", "--amount", "1"]));
        node.set_holdback(usdc, 1);
        calls.push(send(&["--token", "USDC", "--amount", "2"]));
        node.set_holdback(usdc, 0);
        // A payment without its Transfer event.
        node.set_token_mode(usdc, 1);
        calls.push(send(&["--token", "USDC", "--amount", "0.5"]));
        node.set_token_mode(usdc, 0);
        // All of the native coin with a token left, then all of the token,
        // then all of the native coin.
        calls.push(send(&["--amount", "all"]));
        calls.push(send(&["--token", "USDC", "--amount", "all", "--dry-run"]));
        calls.push(send(&["--token", "USDC", "--amount", "all"]));
        calls.push(send(&["--amount", "all", "--dry-run"]));
        calls.push(send(&["--amount", "all"]));
        // tx of the payment with AMOUNT_DIFFERS, which the log knows.
        let hash = calls[2].data()["hash"].as_str().unwrap().to_owned();
        let mut tx = wallet("tx", &paying, variable);
        tx.args([&hash, "--chain", "ethereum", "--rpc", &node.url]);
        for name in PROXY_VARIABLES {
            tx.env_remove(name);
        }
        calls.push(run_command(&mut tx));
        let codes: Vec<&str> = calls
            .iter()
            .map(|call| {
                call.envelope["error"]["code"]
                    .as_str()
                    .or_else(|| call.envelope["warnings"][0]["code"].as_str())
                    .unwrap_or("ok")
            })
            .collect();
        assert_eq!(
            codes,
            [
                "ok",
                "ok",
                "AMOUNT_DIFFERS",
                "TX_FAILED",
                "TOKENS_LEFT_BEHIND",
                "ok",
                "ok",
                "ok",
                "ok",
                "AMOUNT_DIFFERS"
            ],
            "{digits}"
        );
        // Control: the answers carry the new fields.
        assert!(calls[4].stdout.contains("\"tokens\""));
        assert!(calls[3].stdout.contains("no_transfer_event"));
        assert!(calls[9].stdout.contains("\"sent\""));
        for (number, call) in calls.iter().enumerate() {
            check_not_printed(call, &paying, digits, &format!("token call {number}"));
        }
    }
    // Control: the log holds the signed token payments of each key.
    let logs = entries(&paying.join("sends"));
    assert_eq!(
        logs.iter().filter(|name| name.ends_with(".jsonl")).count(),
        2,
        "{logs:?}"
    );
}

#[test]
fn key_in_chain_token_or_hash_arguments_is_not_printed() {
    let scratch = Scratch::new("key-arguments");
    let home = scratch.home("wallet");
    call("init", &home, None);
    // The key is the wallet key of the variable, so that a hash of its form
    // is refused as well. Nothing listens at the endpoint.
    let (key, _) = KNOWN_PAIRS[1];
    let nowhere = closed_url();
    let hash = format!("0x{}", "ab".repeat(32));
    // (value, the error code of --token with it)
    for (value, token_code) in [
        (key.to_owned(), "UNKNOWN_TOKEN"),
        (format!("0x{key}"), "INVALID_ADDRESS"),
    ] {
        let confirm = format!("duplicate:{value}");
        let cases: [(Vec<&str>, &str); 10] = [
            (vec!["balance", "--chain", &value], "UNKNOWN_CHAIN"),
            (vec!["address", "--chain", &value], "UNKNOWN_CHAIN"),
            (vec!["tx", &hash, "--chain", &value], "UNKNOWN_CHAIN"),
            (
                vec![
                    "balance", "--chain", "1", "--token", &value, "--rpc", &nowhere,
                ],
                token_code,
            ),
            (
                vec!["tx", &value, "--chain", "1", "--rpc", &nowhere],
                "USAGE",
            ),
            (
                vec![
                    "send", "--chain", &value, "--to", RECIPIENT, "--amount", "1",
                ],
                "UNKNOWN_CHAIN",
            ),
            (
                vec![
                    "send", "--chain", "1", "--rpc", &nowhere, "--to", &value, "--amount", "1",
                ],
                "INVALID_ADDRESS",
            ),
            (
                vec![
                    "send", "--chain", "1", "--rpc", &nowhere, "--to", RECIPIENT, "--amount",
                    &value,
                ],
                "INVALID_AMOUNT",
            ),
            (
                vec![
                    "send", "--chain", "1", "--rpc", &nowhere, "--to", RECIPIENT, "--amount", "1",
                    "--token", &value,
                ],
                token_code,
            ),
            (
                vec![
                    "send",
                    "--chain",
                    "1",
                    "--rpc",
                    &nowhere,
                    "--to",
                    RECIPIENT,
                    "--amount",
                    "1",
                    "--confirm",
                    &confirm,
                ],
                "USAGE",
            ),
        ];
        for (args, code) in cases {
            // Control: the arguments carry the key.
            assert!(contains_key(&args.join(" "), key));
            let mut process = wallet(args[0], &home, Some(key));
            process.args(&args[1..]);
            for name in PROXY_VARIABLES {
                process.env_remove(name);
            }
            let call = run_command(&mut process);
            assert_eq!(call.error()["code"], code, "{args:?}");
            check_not_printed(&call, &home, key, &format!("{args:?}"));
        }
    }
}

#[test]
fn wallet_key_given_as_a_transaction_hash_is_refused_and_not_sent() {
    let scratch = Scratch::new("key-as-hash");
    let node = Stub::chain(1, |_| Reply::Result(Value::Null));
    let tx = |home: &Path, key: Option<&str>, hash: &str| {
        let mut process = wallet("tx", home, key);
        process.args([hash, "--chain", "1", "--rpc", &node.url()]);
        for name in PROXY_VARIABLES {
            process.env_remove(name);
        }
        run_command(&mut process)
    };

    // The key in the variable, with and without 0x; no data directory.
    let (env_key, _) = KNOWN_PAIRS[1];
    let no_home = scratch.home("none");
    // The key in a key file: as init writes it, with 0x, and without 0x.
    let created = scratch.home("created");
    call("init", &created, None);
    let created_text = fs::read_to_string(created.join("key")).unwrap();
    let created_key = created_text.trim().trim_start_matches("0x").to_owned();
    let (bare_key, _) = KNOWN_PAIRS[0];
    let bare = scratch.home("bare");
    fs::create_dir_all(&bare).unwrap();
    set_mode(&bare, 0o700);
    fs::write(bare.join("key"), format!("{bare_key}\n")).unwrap();
    set_mode(&bare.join("key"), 0o600);
    // Control: the file of init holds the key with 0x.
    assert!(created_text.starts_with("0x") && created_key.len() == 64);

    let env_with_0x = format!("0x{env_key}");
    let cases: [(&Path, Option<&str>, &str); 4] = [
        (&no_home, Some(env_key), env_key),
        (&no_home, Some(&env_with_0x), env_key),
        (&created, None, &created_key),
        (&bare, None, bare_key),
    ];
    let confirm = |home: &Path, key: Option<&str>, hash: &str| {
        let mut process = wallet("send", home, key);
        process.args(["--chain", "1", "--rpc", &node.url(), "--to", RECIPIENT]);
        process.args(["--amount", "1", "--dry-run", "--confirm"]);
        process.arg(format!("duplicate:{hash}"));
        for name in PROXY_VARIABLES {
            process.env_remove(name);
        }
        run_command(&mut process)
    };
    for (home, variable, key) in cases {
        for hash in [format!("0x{key}"), format!("0x{}", key.to_uppercase())] {
            let call = tx(home, variable, &hash);
            assert_eq!(call.error()["code"], "USAGE", "{hash}");
            check_not_printed(&call, home, key, &format!("tx {hash}"));
            let call = confirm(home, variable, &hash);
            assert_eq!(call.error()["code"], "USAGE", "{hash}");
            check_not_printed(&call, home, key, &format!("send --confirm {hash}"));
        }
    }
    assert!(node.requests().is_empty(), "{:?}", node.methods());

    // Control: another hash of the same form is sent and printed.
    let other = format!("0x{}", "ab".repeat(32));
    let call = tx(&created, Some(env_key), &other);
    assert_eq!(call.data()["hash"], other.as_str());
    assert!(!node.requests().is_empty());
    let before = node.requests().len();
    let call = confirm(&created, Some(env_key), &other);
    assert_ne!(call.envelope["error"]["code"], "USAGE", "{}", call.envelope);
    assert!(node.requests().len() > before);
}

#[test]
fn missing_wallet_and_unusable_paths_are_reported_with_their_codes() {
    let scratch = Scratch::new("errors");

    let none = call("address", &scratch.home("none"), None);
    assert_eq!(none.error()["code"], "NO_WALLET");
    assert_eq!(none.error()["hint"], "run: wallet-for-agents init");

    let file = scratch.home("file");
    fs::write(&file, "").unwrap();
    for command in ["init", "address"] {
        assert_eq!(
            call(command, &file, None).error()["code"],
            "IO_ERROR",
            "{command}"
        );
    }
    let missing_parent = scratch.home("missing").join("wallet");
    let call_without_parent = call("init", &missing_parent, None);
    assert_eq!(call_without_parent.error()["code"], "IO_ERROR");
    assert_eq!(
        call_without_parent.error()["hint"],
        "create the parent directory first; only the last directory of the path is created"
    );
    assert!(!scratch.home("missing").exists());

    let key_is_a_directory = scratch.home("key-dir");
    fs::create_dir_all(key_is_a_directory.join("key")).unwrap();
    for command in ["init", "address"] {
        let call = call(command, &key_is_a_directory, None);
        assert_eq!(call.error()["code"], "IO_ERROR", "{command}");
    }
}

#[test]
fn data_directory_comes_from_home_flag_or_home_variable() {
    let scratch = Scratch::new("home");

    // Without --home: $HOME/.wallet-for-agents.
    let mut process = Command::new(BINARY);
    process
        .arg("init")
        .env_remove(KEY_ENV)
        .env("HOME", &scratch.0);
    let call = run_command(&mut process);
    let expected = scratch.0.join(".wallet-for-agents");
    assert_eq!(call.data()["home"], expected.to_str().unwrap());
    assert!(expected.join("key").is_file());

    // --home before the command, and a relative path made absolute.
    let mut process = Command::new(BINARY);
    process
        .args(["--home", "relative", "init"])
        .env_remove(KEY_ENV)
        .current_dir(&scratch.0);
    let call = run_command(&mut process);
    let expected = scratch.0.join("relative");
    assert_eq!(call.data()["home"], expected.to_str().unwrap());
    assert!(expected.join("key").is_file());

    // Neither --home nor HOME, and an empty --home.
    for (args, home) in [
        (vec!["address"], None),
        (vec!["address", "--home", ""], Some("/")),
    ] {
        let mut process = Command::new(BINARY);
        process.args(&args).env_remove(KEY_ENV).env_remove("HOME");
        if let Some(home) = home {
            process.env("HOME", home);
        }
        assert_eq!(
            run_command(&mut process).error()["code"],
            "USAGE",
            "{args:?}"
        );
    }
}
