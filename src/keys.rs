//! The wallet key: where it comes from, how it is created, and the address
//! it controls.
//!
//! The key comes from the environment variable [`KEY_ENV`] when it is set,
//! and otherwise from the file [`KEY_FILE`] in the data directory. The key
//! itself never leaves this module: callers get the address only.

use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use alloy_consensus::{SignableTransaction, Signed, TxEip1559};
use alloy_primitives::Address;
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;

/// The environment variable that holds the key. When it is set, the key
/// file is not used.
pub const KEY_ENV: &str = "WALLET_FOR_AGENTS_KEY";

/// The name of the key file in the data directory.
pub const KEY_FILE: &str = "key";

/// The mode of a data directory that `init` creates.
const DIR_MODE: u32 = 0o700;

/// The mode of a key file that `init` creates.
const FILE_MODE: u32 = 0o600;

/// Permission bits for the group and for others.
const SHARED_BITS: u32 = 0o077;

/// The number of hexadecimal digits in a key.
const KEY_DIGITS: usize = 64;

/// The action of [`KeyError::Io`] when the data directory cannot be
/// created. Only the last directory of the path is created; a missing
/// parent gives this action with [`ErrorKind::NotFound`].
pub const CREATE_HOME: &str = "create the data directory";

/// Where the key of a call came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeySource {
    Env,
    File,
}

impl KeySource {
    /// The name of the source in a response.
    pub const fn name(self) -> &'static str {
        match self {
            KeySource::Env => "env",
            KeySource::File => "file",
        }
    }
}

/// The wallet that a call found or created.
#[derive(Debug)]
pub struct Wallet {
    /// The address, with the EIP-55 checksum.
    pub address: String,
    pub source: KeySource,
    /// Whether this call created the key.
    pub created: bool,
    /// The data directory and key file that the group or others can access.
    pub exposed: Vec<Exposed>,
}

/// A path that the group or others can access, and the mode it should have.
#[derive(Debug)]
pub struct Exposed {
    pub path: PathBuf,
    pub private_mode: u32,
}

/// Why a call could not get the key. No variant holds the key or any part
/// of it.
#[derive(Debug)]
pub enum KeyError {
    /// The variable is not set and the key file does not exist.
    NoWallet { file: PathBuf },
    /// The variable is set but does not hold a valid key.
    InvalidKeyInEnv,
    /// The key file does not hold a valid key.
    InvalidKeyInFile { file: PathBuf },
    /// A directory or file could not be read or written.
    Io {
        action: &'static str,
        path: PathBuf,
        error: io::Error,
    },
}

fn io_error(action: &'static str, path: &Path) -> impl FnOnce(io::Error) -> KeyError {
    let path = path.to_path_buf();
    move |error| KeyError::Io {
        action,
        path,
        error,
    }
}

/// Returns the wallet of the key in `env_key` (the value of [`KEY_ENV`]) or,
/// when that is `None`, in the key file of `home`. Never touches the
/// network or writes anything.
pub fn load(home: &Path, env_key: Option<OsString>) -> Result<Wallet, KeyError> {
    if let Some(value) = env_key {
        return from_env(&value);
    }
    let file = home.join(KEY_FILE);
    match read_key_file(&file)? {
        Some(signer) => Ok(file_wallet(&signer, false, exposed(home, &file)?)),
        None => Err(KeyError::NoWallet { file }),
    }
}

/// Returns the wallet like [`load`], and creates the data directory and the
/// key file when the variable is not set and there is no key file yet.
///
/// The key file appears whole or not at all, and concurrent calls agree on
/// one key. Before this returns, the key file and the directory entries
/// are flushed to disk.
pub fn init(home: &Path, env_key: Option<OsString>) -> Result<Wallet, KeyError> {
    if let Some(value) = env_key {
        return from_env(&value);
    }
    let created_home = create_home(home)?;
    let file = home.join(KEY_FILE);
    let (signer, created) = match read_key_file(&file)? {
        Some(signer) => (signer, false),
        None => match create_key_file(home, &file)? {
            Some(signer) => (signer, true),
            // Another call created the key first.
            None => {
                let signer = read_key_file(&file)?.ok_or_else(|| KeyError::Io {
                    action: "read the key file",
                    path: file.clone(),
                    error: io::Error::new(ErrorKind::NotFound, "the key file disappeared"),
                })?;
                (signer, false)
            }
        },
    };
    // The key file may come from a concurrent call that has not flushed the
    // directory yet; the address goes out only after this flush.
    sync_dir(home)?;
    // A directory this call created is private by construction.
    let exposed = if created_home {
        exposed_file(&file)?.into_iter().collect()
    } else {
        exposed(home, &file)?
    };
    Ok(file_wallet(&signer, created, exposed))
}

/// The wallet key, able to sign transactions. Neither its `Debug` form nor
/// any of its methods shows the key.
pub struct WalletSigner {
    signer: PrivateKeySigner,
}

impl std::fmt::Debug for WalletSigner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WalletSigner")
            .field("address", &self.signer.address())
            .finish()
    }
}

impl WalletSigner {
    /// The address of the key.
    pub fn address(&self) -> Address {
        self.signer.address()
    }

    /// Signs `transaction`. Fails only when the signature cannot be made;
    /// the error names no part of the key.
    pub fn sign(&self, transaction: TxEip1559) -> Result<Signed<TxEip1559>, String> {
        let hash = transaction.signature_hash();
        let signature = self
            .signer
            .sign_hash_sync(&hash)
            .map_err(|_| "the transaction could not be signed".to_owned())?;
        Ok(transaction.into_signed(signature))
    }
}

/// The key of [`load`], able to sign: from `env_key` (the value of
/// [`KEY_ENV`]) when that is `Some`, otherwise from the key file of
/// `home`. Never touches the network or writes anything.
pub fn signer(home: &Path, env_key: Option<OsString>) -> Result<WalletSigner, KeyError> {
    let signer = match env_key {
        Some(value) => value
            .to_str()
            .and_then(parse_key)
            .ok_or(KeyError::InvalidKeyInEnv)?,
        None => {
            let file = home.join(KEY_FILE);
            read_key_file(&file)?.ok_or(KeyError::NoWallet { file })?
        }
    };
    Ok(WalletSigner { signer })
}

fn from_env(value: &OsString) -> Result<Wallet, KeyError> {
    let signer = value
        .to_str()
        .and_then(parse_key)
        .ok_or(KeyError::InvalidKeyInEnv)?;
    Ok(Wallet {
        address: address_of(&signer),
        source: KeySource::Env,
        created: false,
        exposed: Vec::new(),
    })
}

fn file_wallet(signer: &PrivateKeySigner, created: bool, exposed: Vec<Exposed>) -> Wallet {
    Wallet {
        address: address_of(signer),
        source: KeySource::File,
        created,
        exposed,
    }
}

fn address_of(signer: &PrivateKeySigner) -> String {
    signer.address().to_checksum(None)
}

/// Parses a key: 64 hexadecimal digits with or without `0x`, with white
/// space around them ignored. Returns `None` for anything else, and for a
/// number that is not a valid secp256k1 private key (zero, or not below
/// the order of the curve).
fn parse_key(text: &str) -> Option<PrivateKeySigner> {
    let text = text.trim();
    let digits = text.strip_prefix("0x").unwrap_or(text);
    if digits.len() != KEY_DIGITS || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut bytes = [0u8; KEY_DIGITS / 2];
    let (pairs, _) = digits.as_bytes().as_chunks::<2>();
    for (byte, [high, low]) in bytes.iter_mut().zip(pairs) {
        let high = char::from(*high).to_digit(16)?;
        let low = char::from(*low).to_digit(16)?;
        *byte = u8::try_from(high * 16 + low).ok()?;
    }
    PrivateKeySigner::from_slice(&bytes).ok()
}

/// Reads the key file. Returns `None` when it does not exist.
fn read_key_file(file: &Path) -> Result<Option<PrivateKeySigner>, KeyError> {
    let text = match fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error("read the key file", file)(error)),
    };
    let signer = std::str::from_utf8(&text)
        .ok()
        .and_then(parse_key)
        .ok_or_else(|| KeyError::InvalidKeyInFile {
            file: file.to_path_buf(),
        })?;
    Ok(Some(signer))
}

/// Creates the data directory with mode 0700 unless it exists. Returns
/// whether this call created it. An existing directory keeps its mode.
fn create_home(home: &Path) -> Result<bool, KeyError> {
    match DirBuilder::new().mode(DIR_MODE).create(home) {
        Ok(()) => {
            // The umask can clear bits of the mode given to mkdir.
            fs::set_permissions(home, Permissions::from_mode(DIR_MODE))
                .map_err(io_error("set the mode of the data directory", home))?;
            if let Some(parent) = home.parent() {
                sync_dir(parent)?;
            }
            Ok(true)
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            let metadata = fs::metadata(home).map_err(io_error("read the data directory", home))?;
            if metadata.is_dir() {
                Ok(false)
            } else {
                Err(KeyError::Io {
                    action: "use the data directory",
                    path: home.to_path_buf(),
                    error: io::Error::new(ErrorKind::NotADirectory, "it is not a directory"),
                })
            }
        }
        Err(error) => Err(io_error(CREATE_HOME, home)(error)),
    }
}

/// Creates the key file with a new key. Returns `None` when another call
/// created the key file first; the key of this call is then dropped unused.
///
/// The key is written to a temporary file, flushed, and then linked to the
/// final name. A link, unlike a rename, fails when the name exists, so the
/// first key stays and every call reads that one.
fn create_key_file(home: &Path, file: &Path) -> Result<Option<PrivateKeySigner>, KeyError> {
    let mut random = [0u8; KEY_DIGITS / 2 + 8];
    let source = Path::new("/dev/urandom");
    File::open(source)
        .and_then(|mut device| device.read_exact(&mut random))
        .map_err(io_error("read random bytes from", source))?;
    let (key, suffix) = random.split_at(KEY_DIGITS / 2);
    // Zero and numbers not below the order of the curve are not keys; the
    // chance to draw one is below 2^-127.
    let signer = PrivateKeySigner::from_slice(key).map_err(|_| KeyError::Io {
        action: "create a key from",
        path: source.to_path_buf(),
        error: io::Error::new(
            ErrorKind::InvalidData,
            "the random bytes are not a valid key",
        ),
    })?;

    let mut text = String::from("0x");
    push_hex(&mut text, key);
    text.push('\n');
    let mut name = String::from(".key.");
    push_hex(&mut name, suffix);
    name.push_str(".tmp");
    let temporary = home.join(name);

    let mut handle = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(FILE_MODE)
        .open(&temporary)
        .map_err(io_error("create a temporary key file", &temporary))?;
    let written = handle
        // The umask can clear bits of the mode given to open.
        .set_permissions(Permissions::from_mode(FILE_MODE))
        .and_then(|()| handle.write_all(text.as_bytes()))
        .and_then(|()| handle.sync_all())
        .map_err(io_error("write the temporary key file", &temporary))
        .and_then(|()| match fs::hard_link(&temporary, file) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(io_error("create the key file", file)(error)),
        });
    drop(handle);
    let removed =
        fs::remove_file(&temporary).map_err(io_error("remove the temporary key file", &temporary));
    let linked = written?;
    removed?;
    Ok(linked.then_some(signer))
}

/// Appends `bytes` to `text` as lowercase hexadecimal digits.
fn push_hex(text: &mut String, bytes: &[u8]) {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    for byte in bytes {
        text.push(char::from(DIGITS[usize::from(byte >> 4)]));
        text.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
}

fn sync_dir(dir: &Path) -> Result<(), KeyError> {
    File::open(dir)
        .and_then(|handle| handle.sync_all())
        .map_err(io_error("flush the directory", dir))
}

/// Those of the data directory and the key file that the group or others
/// can access.
fn exposed(home: &Path, file: &Path) -> Result<Vec<Exposed>, KeyError> {
    let metadata = fs::metadata(home).map_err(io_error("read the data directory", home))?;
    let mut paths = Vec::new();
    if metadata.permissions().mode() & SHARED_BITS != 0 {
        paths.push(Exposed {
            path: home.to_path_buf(),
            private_mode: DIR_MODE,
        });
    }
    paths.extend(exposed_file(file)?);
    Ok(paths)
}

fn exposed_file(file: &Path) -> Result<Option<Exposed>, KeyError> {
    let metadata = fs::metadata(file).map_err(io_error("read the key file", file))?;
    Ok(
        (metadata.permissions().mode() & SHARED_BITS != 0).then(|| Exposed {
            path: file.to_path_buf(),
            private_mode: FILE_MODE,
        }),
    )
}

/// Whether `text` is the wallet key: the key in `env_key` (the value of
/// [`KEY_ENV`]) or in the key file of `home`, whichever of them exists.
/// Text is compared, not keys: case, `0x` and white space around are
/// ignored. A variable or key file that cannot be read is skipped. Used
/// before a command sends `text` to a node, so that the key passed by
/// mistake goes nowhere.
pub fn is_wallet_key(text: &str, home: Option<&Path>, env_key: Option<OsString>) -> bool {
    let wanted = key_text(text);
    if wanted.is_empty() {
        return false;
    }
    let from_env = env_key
        .as_deref()
        .and_then(|value| value.to_str())
        .map(key_text);
    let from_file = home
        .and_then(|home| fs::read(home.join(KEY_FILE)).ok())
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .map(|text| key_text(&text));
    [from_env, from_file]
        .into_iter()
        .flatten()
        .any(|key| key == wanted)
}

/// Key text as [`is_wallet_key`] compares it: trimmed, in lower case and
/// without `0x`.
fn key_text(text: &str) -> String {
    let lower = text.trim().to_ascii_lowercase();
    lower.strip_prefix("0x").unwrap_or(&lower).to_owned()
}

/// Replaces every run of 64 or more hexadecimal digits in `text` with
/// `<hidden>`. Used on text that repeats arguments back, so that a key
/// passed by mistake as an argument is not printed.
pub fn hide_keys(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    let mut run = String::new();
    for character in text.chars() {
        if character.is_ascii_hexdigit() {
            run.push(character);
            continue;
        }
        flush_run(&mut shown, &mut run);
        shown.push(character);
    }
    flush_run(&mut shown, &mut run);
    shown
}

fn flush_run(shown: &mut String, run: &mut String) {
    if run.len() >= KEY_DIGITS {
        shown.push_str("<hidden>");
    } else {
        shown.push_str(run);
    }
    run.clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_text_forms() {
        let digits = "ab".repeat(32);
        let accepted = [
            digits.clone(),
            format!("0x{digits}"),
            format!("  0x{digits}\n"),
            digits.to_uppercase(),
            format!("\t{}\r\n", digits.to_uppercase()),
        ];
        for text in &accepted {
            assert!(parse_key(text).is_some(), "{text:?}");
        }
        let rejected = [
            String::new(),
            "0x".to_owned(),
            "ab".repeat(31) + "a",
            "ab".repeat(33),
            format!("0X{digits}"),
            format!("0x0x{digits}"),
            format!("{}g", "ab".repeat(31) + "a"),
            format!("+{}", "ab".repeat(31) + "a"),
            format!("{} {}", "ab".repeat(16), "ab".repeat(16)),
        ];
        for text in &rejected {
            assert!(parse_key(text).is_none(), "{text:?}");
        }
    }

    #[test]
    fn debug_form_of_the_signer_shows_the_address_and_not_the_key() {
        let key = "ab".repeat(32);
        let signer = signer(Path::new("/nowhere"), Some(OsString::from(&key))).unwrap();
        let shown = format!("{signer:?}");
        assert!(!shown.to_lowercase().contains(&key), "{shown}");
        assert!(shown.starts_with("WalletSigner"), "{shown}");
        assert!(
            shown.contains(&format!("{:?}", signer.address())),
            "{shown}"
        );
    }

    #[test]
    fn hide_keys_hides_runs_of_64_digits_or_more() {
        let key = "ab".repeat(32);
        assert_eq!(hide_keys(&format!("'{key}'")), "'<hidden>'");
        assert_eq!(hide_keys(&format!("'0x{key}'")), "'0x<hidden>'");
        assert_eq!(hide_keys(&format!("--key={key}1")), "--key=<hidden>");
        let short = "ab".repeat(31) + "a";
        assert_eq!(hide_keys(&short), short);
        assert_eq!(
            hide_keys("unexpected argument 'frobnicate' found"),
            "unexpected argument 'frobnicate' found"
        );
    }
}
