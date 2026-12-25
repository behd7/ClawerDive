//! Platform-independent MCP server configuration, pure-Rust JSON-RPC 2.0
//! clients (`stdio` + Streamable HTTP) and the MCP Tool Router.

pub mod client;
pub mod config;
pub mod error;
pub mod protocol;
pub mod router;

pub use client::{
    connect_from_config, BoxFuture, McpClient, StdioMcpClient, StreamableHttpMcpClient,
};
pub use config::{
    resolve_placeholders, McpServerConfig, McpServersFile, McpTransport, DEFAULT_MAX_PINNED_TOOLS,
    DEFAULT_MCP_TIMEOUT_MS,
};
pub use error::McpError;
pub use protocol::{
    make_wire_name, CallToolResult, McpToolDescriptor, MAX_TEXT_SUMMARY_CHARS, MAX_WIRE_NAME_LEN,
};
pub use router::{McpServerStatus, McpToolRouter, DEFAULT_MAX_ACTIVE_TOOLS, MAX_DISCOVER_LIMIT};
