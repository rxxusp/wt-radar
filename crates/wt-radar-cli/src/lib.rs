//! `wt-radar-cli` library exposing CLI parsing, engine backend abstraction, output formatters,
//! local daemon IPC server/client, opt-in Git `pre-commit` hook manager, Hub gRPC sync client, interactive TUI, and native MCP server.

pub mod cli;
pub mod daemon;
pub mod engine;
pub mod hook;
pub mod hub_client;
pub mod ipc_server;
pub mod mcp;
pub mod output;
pub mod tui;
