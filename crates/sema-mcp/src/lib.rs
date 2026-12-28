//! Model Context Protocol (MCP) JSON-RPC 2.0 stdio bridge server for Sema.

pub mod protocol;
pub mod server;

pub use server::McpServer;
