//! `wallet-for-agents`: a command-line wallet for autonomous AI agents.
//!
//! The binary prints exactly one JSON envelope per call; see [`output`].

pub mod chains;
pub mod cli;
pub mod erc20;
pub mod keys;
pub mod output;
pub mod rpc;
pub mod send;
pub mod sends;
pub mod tx;

/// Facts about this build, recorded at compile time.
pub mod build_info {
    /// The package version.
    pub const VERSION: &str = env!("CARGO_PKG_VERSION");

    /// The target triple the binary was built for.
    pub const TARGET: &str = env!("WALLET_FOR_AGENTS_TARGET");

    const COMMIT: &str = env!("WALLET_FOR_AGENTS_COMMIT");

    /// The Git commit the binary was built from, or `None` when the build
    /// did not run in a Git checkout of this package (for example, from
    /// crates.io).
    pub fn commit() -> Option<&'static str> {
        (!COMMIT.is_empty()).then_some(COMMIT)
    }
}
