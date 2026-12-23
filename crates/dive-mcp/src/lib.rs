//! Platform-independent MCP server configuration and client contracts.
//!
//! Phase 0 provides the `mcp_servers.json` schema, its validation and the
//! pinned-tool budget constant; the `rmcp`-based client and Tool Router arrive
//! in Phase 3.

pub mod config;
pub mod error;

pub use config::{McpServerConfig, McpServersFile, McpTransport, DEFAULT_MAX_PINNED_TOOLS};
pub use error::McpError;
