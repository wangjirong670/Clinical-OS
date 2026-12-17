pub mod client;
pub mod config;
pub mod manager;
pub mod process;
pub mod spill;
pub mod transport;
pub mod transport_http;
pub mod transport_stdio;

pub use client::{McpClient, McpToolDef};
pub use config::{
    discover_mcp_configs, McpConfigDiagnostic, McpConfigOutcome, McpConfigSource, McpServerConfig,
    McpTransportConfig,
};
pub use manager::{
    build_mcp_tool_name, McpManager, McpProxyTool, McpServerSummary, McpSummary,
};
