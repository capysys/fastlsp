// Library code reports failures as `FastLspError`. Tests may panic.
#![cfg_attr(not(test), warn(clippy::expect_used, clippy::unwrap_used))]

pub mod bench;
pub mod cli;
pub mod daemon;
pub mod environment;
pub mod error;
pub mod install;
pub mod ipc;
pub mod lsp;
pub mod mcp;
pub mod stats;
pub mod tools;
pub mod ui;
pub mod update;

/// Wire protocol version between the CLI/MCP shim and the persistent daemon.
pub const PROTOCOL_VERSION: u32 = 1;

/// Semantic version of this `fastlsp` binary.
pub const BINARY_VERSION: &str = env!("CARGO_PKG_VERSION");
