//! An MCP server over stdio that reads the messages on the BlueBubbles or Petrel server. It
//! asks the server directly and never opens the app's cache, so it works the same whether or not
//! the app runs, and `reader.rs` and `petrel.rs` are the only files that talk to the network.

pub mod codes;
pub mod config;
pub mod petrel;
pub mod reader;
pub mod server;
pub mod wait;
