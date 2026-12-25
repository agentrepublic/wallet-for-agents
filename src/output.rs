//! The response envelope, error and warning codes, and helpers that make
//! text from outside the program safe to print.
//!
//! Every call prints exactly one envelope to stdout:
//!
//! ```json
//! {"ok": true, "data": {}, "warnings": []}
//! {"ok": false, "error": {"code": "USAGE", "message": "...", "hint": "...", "retryable": false, "details": {}}, "warnings": []}
//! ```

// A wildcard arm would let a new code skip a decision, for example whether
// it is retryable. These lints make every match on a code list each variant.
#![deny(
    clippy::wildcard_enum_match_arm,
    clippy::match_wildcard_for_single_variants
)]

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use alloy_primitives::U256;
use serde::Serialize;
use serde_json::{Map, Value};

/// Defines a code enum and its complete list from one variant list, so that
/// a code cannot exist without being listed.
macro_rules! code_list {
    ($(#[$meta:meta])* pub enum $name:ident { $($variant:ident),* $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
        #[serde(rename_all = "SCREAMING_SNAKE_CASE")]
        pub enum $name {
            $($variant),*
        }

        impl $name {
            /// Every code of this kind, in declaration order.
            pub const ALL: &'static [$name] = &[$($name::$variant),*];
        }
    };
}

code_list! {
    /// The code of a failed call. Agents branch on this value.
    pub enum ErrorCode {
        Usage,
        Internal,
        IoError,
        NoWallet,
        InvalidKey,
        UnknownChain,
        UnknownToken,
        InvalidToken,
        InvalidAmount,
        InvalidAddress,
        RpcUnavailable,
        WrongChain,
        UnsupportedChain,
        ForbiddenRecipient,
        InsufficientFunds,
        InsufficientGas,
        TransferWouldFail,
        DuplicatePayment,
        Busy,
        PreviousSendPending,
        PreviousSendUnresolved,
        SendRejected,
        TxFailed,
        LogUnreadable,
        TokensLeftBehind,
    }
}

code_list! {
    /// The code of a warning attached to a response.
    pub enum WarningCode {
        InsecurePermissions,
        GasEstimateUnavailable,
        PreviousSendFinished,
        StatusUnknown,
        ReplacementUnaffordable,
        RecipientIsSelf,
        AmountDiffers,
    }
}

impl ErrorCode {
    /// Whether the same command, unchanged, can succeed later.
    pub const fn retryable(self) -> bool {
        match self {
            ErrorCode::Usage
            | ErrorCode::Internal
            | ErrorCode::IoError
            | ErrorCode::NoWallet
            | ErrorCode::InvalidKey
            | ErrorCode::UnknownChain
            | ErrorCode::UnknownToken
            | ErrorCode::InvalidToken
            | ErrorCode::InvalidAmount
            | ErrorCode::InvalidAddress
            | ErrorCode::WrongChain
            | ErrorCode::UnsupportedChain
            | ErrorCode::ForbiddenRecipient
            | ErrorCode::InsufficientFunds
            | ErrorCode::InsufficientGas
            | ErrorCode::TransferWouldFail
            | ErrorCode::DuplicatePayment
            | ErrorCode::SendRejected
            | ErrorCode::TxFailed
            | ErrorCode::LogUnreadable
            | ErrorCode::TokensLeftBehind => false,
            ErrorCode::RpcUnavailable
            | ErrorCode::Busy
            | ErrorCode::PreviousSendPending
            | ErrorCode::PreviousSendUnresolved => true,
        }
    }
}

/// A warning attached to a response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Warning {
    pub code: WarningCode,
    pub message: String,
}

/// The error part of a failed response.
#[derive(Clone, Debug, PartialEq)]
pub struct Failure {
    pub code: ErrorCode,
    pub message: String,
    pub hint: String,
    pub details: Map<String, Value>,
}

impl Failure {
    pub fn new(code: ErrorCode, message: impl Into<String>, hint: impl Into<String>) -> Self {
        Failure {
            code,
            message: message.into(),
            hint: hint.into(),
            details: Map::new(),
        }
    }
}

/// The result of one call, before it is printed.
#[derive(Clone, Debug, PartialEq)]
pub struct Response {
    pub result: Result<Value, Failure>,
    pub warnings: Vec<Warning>,
}

impl Response {
    pub fn success(data: Value) -> Self {
        Response {
            result: Ok(data),
            warnings: Vec::new(),
        }
    }

    pub fn failure(failure: Failure) -> Self {
        Response {
            result: Err(failure),
            warnings: Vec::new(),
        }
    }

    pub fn is_ok(&self) -> bool {
        self.result.is_ok()
    }

    /// The envelope to print for this response.
    pub fn envelope(&self) -> impl Serialize + '_ {
        match &self.result {
            Ok(data) => Envelope::Success {
                ok: true,
                data,
                warnings: &self.warnings,
            },
            Err(failure) => Envelope::Failure {
                ok: false,
                error: ErrorBody {
                    code: failure.code,
                    message: &failure.message,
                    hint: &failure.hint,
                    retryable: failure.code.retryable(),
                    details: &failure.details,
                },
                warnings: &self.warnings,
            },
        }
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum Envelope<'a> {
    Success {
        ok: bool,
        data: &'a Value,
        warnings: &'a [Warning],
    },
    Failure {
        ok: bool,
        error: ErrorBody<'a>,
        warnings: &'a [Warning],
    },
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    code: ErrorCode,
    message: &'a str,
    hint: &'a str,
    retryable: bool,
    details: &'a Map<String, Value>,
}

/// Set once an envelope starts going to stdout, so that a later failure does
/// not print a second one.
static PRINTED: AtomicBool = AtomicBool::new(false);

/// Prints the envelope of `response` to stdout as one line of JSON.
///
/// Prints nothing if an envelope was already printed by this process.
pub fn print(response: &Response) -> io::Result<()> {
    if PRINTED.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    let text = envelope_line(response)?;
    let mut stdout = io::stdout().lock();
    stdout.write_all(text.as_bytes())?;
    stdout.flush()
}

/// The envelope of `response` as one line of JSON with its line feed.
/// JSON allows U+2028 and U+2029 inside a string, but readers that split
/// text into lines by Unicode rules take them for line breaks; they are
/// written as the escapes `\u2028` and `\u2029`, which decode to the same
/// characters.
pub fn envelope_line(response: &Response) -> io::Result<String> {
    let text = serde_json::to_string(&response.envelope())?;
    let mut line = text
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    line.push('\n');
    Ok(line)
}

/// Makes a panic produce an `INTERNAL` envelope when nothing was printed yet.
///
/// The panic report goes to stderr. The process then exits with a non-zero
/// code, also when the build aborts on panic.
pub fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default_hook(info);
        let failure = Failure::new(ErrorCode::Internal, "the program failed unexpectedly", "");
        // The process is about to exit; there is nowhere to report a failed write.
        let _ = print(&Response::failure(failure));
        std::process::exit(1);
    }));
}

/// The longest node message, in characters, that a response may contain.
pub const NODE_MESSAGE_MAX_CHARS: usize = 300;

/// The longest token symbol, in characters, that a response may contain.
pub const TOKEN_SYMBOL_MAX_CHARS: usize = 32;

/// Returns a message received from a node, cut to the length a response may
/// contain. The result is meant only for a JSON string value.
pub fn node_message(text: &str) -> String {
    text.chars().take(NODE_MESSAGE_MAX_CHARS).collect()
}

/// Returns a token symbol as it may appear in a response, or `None` when the
/// symbol is too long or contains a control character.
pub fn token_symbol(text: &str) -> Option<String> {
    let too_long = text.chars().count() > TOKEN_SYMBOL_MAX_CHARS;
    if too_long || text.chars().any(char::is_control) {
        None
    } else {
        Some(text.to_owned())
    }
}

/// Returns the scheme and host of an RPC URL, which is all a response or a
/// log may show of it: the path, the query and the user part often carry an
/// access key. Returns `None` when the text is not an `http` or `https` URL
/// with a host.
pub fn rpc_endpoint_for_display(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host_and_port = match authority.rfind('@') {
        Some(at) => &authority[at + 1..],
        None => authority,
    };
    let host = if host_and_port.starts_with('[') {
        let close = host_and_port.find(']')?;
        &host_and_port[..=close]
    } else {
        host_and_port.split(':').next().unwrap_or_default()
    };
    if host.is_empty() {
        return None;
    }
    Some(format!("{scheme}://{host}"))
}

/// Removes an RPC URL from text that a node sent: the whole `url` becomes
/// its scheme and host, and its user part, path, query and fragment,
/// wherever else they stand in `text`, become `<hidden>`. A node may
/// repeat the address it was asked at in an error message, and these parts
/// often carry an access key.
pub fn hide_rpc_url(text: &str, url: &str) -> String {
    let display = rpc_endpoint_for_display(url).unwrap_or_else(|| "<hidden>".to_owned());
    let mut shown = text.replace(url, &display);
    let mut parts = url_parts(url);
    // A longer part first, so that a shorter one inside it cannot leave the
    // rest of it behind.
    parts.sort_by_key(|part| std::cmp::Reverse(part.len()));
    for part in parts {
        shown = shown.replace(part, "<hidden>");
    }
    shown
}

/// Whether an RPC URL has a part that can carry an access key: a user
/// part, a path, a query or a fragment.
pub fn rpc_url_can_hold_key(url: &str) -> bool {
    !url_parts(url).is_empty()
}

/// The user part, the path, the query and the fragment of a URL, those
/// that are not empty; a path of only `/` is left out.
fn url_parts(url: &str) -> Vec<&str> {
    let Some((_, rest)) = url.split_once("://") else {
        return Vec::new();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, rest) = rest.split_at(authority_end);
    let (before_fragment, fragment) = rest.split_once('#').unwrap_or((rest, ""));
    let (path, query) = before_fragment
        .split_once('?')
        .unwrap_or((before_fragment, ""));
    let user = authority.rfind('@').map_or("", |at| &authority[..at]);
    [user, path, query, fragment]
        .into_iter()
        .filter(|part| !part.is_empty() && *part != "/")
        .collect()
}

/// Replaces every `http` or `https` URL in `text` with its scheme and host,
/// so that a message that repeats an argument does not show an access key
/// in the path, the query or the user part of an RPC URL.
pub fn hide_urls(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = find_url(rest) {
        shown.push_str(&rest[..start]);
        let url = &rest[start..];
        let end = url
            .find(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '`' | '<' | '>'))
            .unwrap_or(url.len());
        match rpc_endpoint_for_display(&url[..end]) {
            Some(display) => shown.push_str(&display),
            None => shown.push_str("<url>"),
        }
        rest = &url[end..];
    }
    shown.push_str(rest);
    shown
}

/// The byte index of the first `http://` or `https://`, in any case.
fn find_url(text: &str) -> Option<usize> {
    let lower = text.to_ascii_lowercase();
    [lower.find("http://"), lower.find("https://")]
        .into_iter()
        .flatten()
        .min()
}

/// Writes `units` of an asset with `decimals` as a decimal number: no
/// trailing zeros after the point, no point for a whole number, and no
/// exponent.
pub fn format_units(units: U256, decimals: u8) -> String {
    let digits = units.to_string();
    let decimals = usize::from(decimals);
    if decimals == 0 {
        return digits;
    }
    let padded = format!("{digits:0>width$}", width = decimals + 1);
    let (whole, fraction) = padded.split_at(padded.len() - decimals);
    let fraction = fraction.trim_end_matches('0');
    if fraction.is_empty() {
        whole.to_owned()
    } else {
        format!("{whole}.{fraction}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn to_json(response: &Response) -> Value {
        serde_json::to_value(response.envelope()).unwrap()
    }

    #[test]
    fn success_envelope_has_the_documented_shape() {
        let response = Response::success(json!({"version": "1"}));
        assert_eq!(
            to_json(&response),
            json!({"ok": true, "data": {"version": "1"}, "warnings": []})
        );
    }

    #[test]
    fn failure_envelope_has_the_documented_shape() {
        let response = Response::failure(Failure::new(ErrorCode::Usage, "bad flag", "run: x"));
        assert_eq!(
            to_json(&response),
            json!({
                "ok": false,
                "error": {
                    "code": "USAGE",
                    "message": "bad flag",
                    "hint": "run: x",
                    "retryable": false,
                    "details": {}
                },
                "warnings": []
            })
        );
    }

    #[test]
    fn node_message_is_cut_to_300_characters() {
        // A two-byte character, so that a cut by bytes would give another length.
        let long = "\u{e9}".repeat(NODE_MESSAGE_MAX_CHARS + 1);
        assert_eq!(node_message(&long).chars().count(), 300);
        assert_eq!(node_message("short"), "short");
    }

    #[test]
    fn node_message_with_quotes_and_newlines_stays_inside_one_json_string() {
        let hostile = "x\"}, \"ok\": true\n{\"injected\": 1}";
        let response = Response::success(json!({ "node_message": node_message(hostile) }));
        let printed = serde_json::to_string(&to_json(&response)).unwrap();
        assert!(!printed.contains('\n'));
        let parsed: Value = serde_json::from_str(&printed).unwrap();
        assert_eq!(parsed["data"]["node_message"], json!(hostile));
        assert_eq!(parsed.as_object().unwrap().len(), 3);
    }

    #[test]
    fn line_separators_are_printed_as_escapes() {
        let text = "a\u{2028}b\u{2029}c";
        let response = Response::success(json!({ "node_message": text }));
        let line = envelope_line(&response).unwrap();
        assert!(
            !line.contains('\u{2028}') && !line.contains('\u{2029}'),
            "{line}"
        );
        assert!(line.contains("a\\u2028b\\u2029c"), "{line}");
        assert_eq!(line.lines().count(), 1);
        let parsed: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["data"]["node_message"], json!(text));
    }

    #[test]
    fn token_symbol_rules() {
        let cases: &[(&str, Option<&str>)] = &[
            ("USDC", Some("USDC")),
            ("USD\u{20AE}0", Some("USD\u{20AE}0")),
            ("USD\nC", None),
            ("US\u{7}DC", None),
            // A control character outside ASCII (NEXT LINE).
            ("USD\u{85}C", None),
            (&"A".repeat(32), Some(&"A".repeat(32))),
            (&"A".repeat(33), None),
            // The limit counts characters, not bytes: 11 characters, 33 bytes.
            (&"\u{20AE}".repeat(11), Some(&"\u{20AE}".repeat(11))),
        ];
        for (input, expected) in cases {
            assert_eq!(token_symbol(input).as_deref(), *expected, "input {input:?}");
        }
    }

    #[test]
    fn rpc_endpoint_shows_only_scheme_and_host() {
        let key = "k3y0nly4test";
        let cases = [
            (
                format!("https://rpc.example.org/v2/{key}"),
                "https://rpc.example.org",
            ),
            (
                format!("https://rpc.example.org/?auth={key}"),
                "https://rpc.example.org",
            ),
            (
                format!("https://user:{key}@rpc.example.org/"),
                "https://rpc.example.org",
            ),
            (format!("HTTP://{key}@127.0.0.1:8545"), "http://127.0.0.1"),
            (format!("http://[::1]:8545/{key}"), "http://[::1]"),
            (
                format!("https://rpc.example.org#{key}"),
                "https://rpc.example.org",
            ),
            (
                format!("https://rpc.example.org?auth={key}"),
                "https://rpc.example.org",
            ),
        ];
        for (url, expected) in &cases {
            // Control: the input carries the key, so its absence below means something.
            assert!(url.contains(key), "{url}");
            let shown = rpc_endpoint_for_display(url).unwrap();
            assert_eq!(shown, *expected);
            assert!(!shown.contains(key), "{shown}");
        }
    }

    #[test]
    fn urls_in_messages_show_only_scheme_and_host() {
        let key = "k3y0nly4test";
        let text = format!(
            "unexpected argument 'https://user:{key}@rpc.example.org/v2/{key}?a={key}' found, \
             and HTTP://rpc.example.org/{key} too"
        );
        let shown = hide_urls(&text);
        assert!(!shown.contains(key), "{shown}");
        assert_eq!(
            shown,
            "unexpected argument 'https://rpc.example.org' found, and http://rpc.example.org too"
        );
        assert_eq!(hide_urls("no url here"), "no url here");
        assert_eq!(hide_urls(&format!("https://{key}")), "https://k3y0nly4test");
        assert_eq!(hide_urls(&format!("x https:///{key}")), "x <url>");
    }

    #[test]
    fn node_text_does_not_repeat_the_rpc_url_or_its_parts() {
        let key = "k3y0nly4test";
        let url = format!("https://user:{key}@rpc.example.org:8545/v2/{key}?apikey={key}#{key}");
        let text = format!(
            "refused {url}; also https://user:{key}@rpc.example.org/v2/{key}?apikey={key} \
             and /v2/{key} and apikey={key} for user:{key}"
        );
        // Control: the text carries the key.
        assert!(text.contains(key));
        let shown = hide_rpc_url(&text, &url);
        assert!(!shown.contains(key), "{shown}");
        assert_eq!(
            shown,
            "refused https://rpc.example.org; also https://<hidden>@rpc.example.org<hidden>?<hidden> \
             and <hidden> and <hidden> for <hidden>"
        );
        // A URL without a user part, path or query leaves the text as it is.
        let plain = "https://rpc.example.org/";
        assert_eq!(
            hide_rpc_url("rate limited at /v1", plain),
            "rate limited at /v1"
        );
        assert_eq!(
            hide_rpc_url("refused https://rpc.example.org/", plain),
            "refused https://rpc.example.org"
        );
    }

    #[test]
    fn units_are_written_without_trailing_zeros_or_exponent() {
        let cases: &[(u128, u8, &str)] = &[
            (1_500_000, 6, "1.5"),
            (1, 6, "0.000001"),
            (0, 6, "0"),
            (1_000_000, 6, "1"),
            (10_000_000, 6, "10"),
            (123, 0, "123"),
            (1_000_000_000_000_000_000, 18, "1"),
            (1_230_000_000_000_000, 18, "0.00123"),
        ];
        for (units, decimals, expected) in cases {
            assert_eq!(format_units(U256::from(*units), *decimals), *expected);
        }
        assert_eq!(
            format_units(U256::MAX, 18),
            "115792089237316195423570985008687907853269984665640564039457.584007913129639935"
        );
    }

    #[test]
    fn rpc_endpoint_rejects_other_schemes_and_missing_hosts() {
        for url in [
            "ws://rpc.example.org",
            "rpc.example.org",
            "https://",
            "https:///path",
            "http://user@",
        ] {
            assert_eq!(rpc_endpoint_for_display(url), None, "{url}");
        }
    }
}
