//! An MCP server over stdio that reads the messages on the BlueBubbles server. It asks the
//! server directly and never opens the app's cache, so it works the same whether or not the
//! app runs, and `reader.rs` is the only file that talks to the network.

pub mod codes;
pub mod config;
pub mod reader;
pub mod server;
mod service;
pub mod wait;
