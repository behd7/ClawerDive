//! MCP Tool Router: pins curated tools, lazily activates discovered tools by
//! keyword search and routes tool calls to the owning server client.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde_json::Value;

use crate::client::{connect_from_config, BoxFuture, McpClient};
use crate::config::{McpServersFile, DEFAULT_MAX_PINNED_TOOLS};
use crate::error::{bounded_message, McpError};
use crate::protocol::{CallToolResult, McpToolDescriptor};

/// Default cap for active (pinned + discovered) tools in one session.
pub const DEFAULT_MAX_ACTIVE_TOOLS: usize = 32;
/// Upper bound for a single `discover_mcp_tools` request.
pub const MAX_DISCOVER_LIMIT: usize = 16;

/// Connection/registration status of one configured MCP server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerStatus {
    pub name: String,
    pub transport: String,
    pub pinned: bool,
    pub connected: bool,
    pub tool_count: usize,
    pub error: Option<String>,
}

/// Aggregates MCP servers, their tool catalogs and the active tool budget.
pub struct McpToolRouter {
    max_pinned_tools: usize,
    max_active_tools: usize,
    clients: BTreeMap<String, Arc<dyn McpClient>>,
    catalog: Vec<McpToolDescriptor>,
    active: BTreeSet<String>,
    pinned: BTreeSet<String>,
    statuses: Vec<McpServerStatus>,
    transports: BTreeMap<String, String>,
}

impl McpToolRouter {
    /// Create an empty router with explicit pinned/active budgets.
    pub fn new(max_pinned_tools: usize, max_active_tools: usize) -> Self {
        Self {
            max_pinned_tools,
            max_active_tools,
            clients: BTreeMap::new(),
            catalog: Vec::new(),
            active: BTreeSet::new(),
            pinned: BTreeSet::new(),
            statuses: Vec::new(),
            transports: BTreeMap::new(),
        }
    }

    /// Create an empty router with the PLAN.md §4.2 defaults.
    pub fn default_router() -> Self {
        Self::new(DEFAULT_MAX_PINNED_TOOLS, DEFAULT_MAX_ACTIVE_TOOLS)
    }

    /// Connect every configured server, tolerating per-server failures.
    pub async fn connect_all(config: &McpServersFile, max_pinned_tools: usize) -> Self {
        let mut router = Self::new(max_pinned_tools, DEFAULT_MAX_ACTIVE_TOOLS);
        for (name, server_config) in &config.mcp_servers {
            let transport = server_config.transport.as_str().to_owned();
            router.transports.insert(name.clone(), transport.clone());
            match connect_from_config(name, server_config).await {
                Ok(client) => {
                    router.register_client(client, server_config.pinned).await;
                }
                Err(error) => {
                    router.statuses.push(McpServerStatus {
                        name: name.clone(),
                        transport,
                        pinned: server_config.pinned,
                        connected: false,
                        tool_count: 0,
                        error: Some(bounded_message(&error.to_string())),
                    });
                }
            }
        }
        router
    }

    /// Enumerate the server's tools and register them in the catalog.
    ///
    /// When `pinned` is true, tools are added to the active set while the
    /// pinned budget (`max_pinned_tools`) and active budget allow. Failures
    /// are recorded in the status list and never panic.
    pub async fn register_client(
        &mut self,
        client: Arc<dyn McpClient>,
        pinned: bool,
    ) -> McpServerStatus {
        let name = client.server_name().to_owned();
        let transport = self
            .transports
            .get(&name)
            .cloned()
            .unwrap_or_else(|| "unknown".to_owned());
        match client.list_tools().await {
            Ok(mut tools) => {
                tools.sort_by(|left, right| left.wire_name.cmp(&right.wire_name));
                for tool in &mut tools {
                    let can_pin = pinned
                        && self.pinned.len() < self.max_pinned_tools
                        && self.active.len() < self.max_active_tools;
                    if can_pin {
                        self.pinned.insert(tool.wire_name.clone());
                        self.active.insert(tool.wire_name.clone());
                        tool.pinned = true;
                    } else {
                        tool.pinned = false;
                    }
                }
                let tool_count = tools.len();
                self.catalog.extend(tools);
                self.catalog
                    .sort_by(|left, right| left.wire_name.cmp(&right.wire_name));
                self.clients.insert(name.clone(), client);
                let status = McpServerStatus {
                    name,
                    transport,
                    pinned,
                    connected: true,
                    tool_count,
                    error: None,
                };
                self.statuses.push(status.clone());
                status
            }
            Err(error) => {
                let status = McpServerStatus {
                    name,
                    transport,
                    pinned,
                    connected: false,
                    tool_count: 0,
                    error: Some(bounded_message(&error.to_string())),
                };
                self.statuses.push(status.clone());
                status
            }
        }
    }

    /// Tools currently active (pinned or discovered), sorted by wire name.
    pub fn active_tools(&self) -> Vec<McpToolDescriptor> {
        let mut tools: Vec<McpToolDescriptor> = self
            .catalog
            .iter()
            .filter(|tool| self.active.contains(&tool.wire_name))
            .cloned()
            .collect();
        tools.sort_by(|left, right| left.wire_name.cmp(&right.wire_name));
        tools
    }

    /// Every registered tool across all connected servers.
    pub fn catalog_tools(&self) -> Vec<McpToolDescriptor> {
        let mut tools = self.catalog.clone();
        tools.sort_by(|left, right| left.wire_name.cmp(&right.wire_name));
        tools
    }

    /// Whether `wire_name` belongs to any registered MCP tool.
    pub fn is_mcp_tool(&self, wire_name: &str) -> bool {
        self.catalog.iter().any(|tool| tool.wire_name == wire_name)
    }

    /// Keyword-search the catalog and activate the best matches.
    ///
    /// The query is tokenized on whitespace and matched case-insensitively
    /// against tool name, description and server name (all tokens must match
    /// some field). At most `limit.clamp(1, 16)` matches are returned and
    /// inserted into the active set while `max_active_tools` allows.
    pub fn discover_tools(&mut self, query: &str, limit: usize) -> Vec<McpToolDescriptor> {
        let limit = limit.clamp(1, MAX_DISCOVER_LIMIT);
        let tokens: Vec<String> = query
            .split_whitespace()
            .map(str::to_lowercase)
            .filter(|token| !token.is_empty())
            .collect();
        let mut scored: Vec<(i64, McpToolDescriptor)> = Vec::new();
        if tokens.is_empty() {
            for tool in &self.catalog {
                if !self.active.contains(&tool.wire_name) {
                    scored.push((0, tool.clone()));
                }
            }
        } else {
            for tool in &self.catalog {
                let tool_name = tool.tool_name.to_lowercase();
                let wire_name = tool.wire_name.to_lowercase();
                let description = tool.description.to_lowercase();
                let server = tool.server_name.to_lowercase();
                let mut score = 0i64;
                let mut all_match = true;
                for token in &tokens {
                    let mut hit = 0i64;
                    if tool_name == *token {
                        hit += 10;
                    } else if tool_name.contains(token.as_str()) {
                        hit += 6;
                    }
                    if wire_name.contains(token.as_str()) && !tool_name.contains(token.as_str()) {
                        hit += 2;
                    }
                    if description.contains(token.as_str()) {
                        hit += 2;
                    }
                    if server.contains(token.as_str()) {
                        hit += 1;
                    }
                    if hit == 0 {
                        all_match = false;
                        break;
                    }
                    score += hit;
                }
                if all_match {
                    scored.push((score, tool.clone()));
                }
            }
        }
        scored.sort_by(|left, right| {
            right
                .0
                .cmp(&left.0)
                .then_with(|| left.1.wire_name.cmp(&right.1.wire_name))
        });
        let selected: Vec<McpToolDescriptor> = scored
            .into_iter()
            .take(limit)
            .map(|(_, tool)| tool)
            .collect();
        for tool in &selected {
            if self.active.len() < self.max_active_tools {
                self.active.insert(tool.wire_name.clone());
            }
        }
        selected
    }

    fn resolve_active(&self, wire_name: &str) -> Result<(Arc<dyn McpClient>, String), McpError> {
        let Some(tool) = self.catalog.iter().find(|tool| tool.wire_name == wire_name) else {
            return Err(McpError::ToolNotFound(format!(
                "MCP tool `{wire_name}` is not registered; call discover_mcp_tools to find available tools"
            )));
        };
        if !self.active.contains(wire_name) {
            return Err(McpError::ToolNotFound(format!(
                "MCP tool `{wire_name}` is not active yet; call discover_mcp_tools first to activate it"
            )));
        }
        let Some(client) = self.clients.get(&tool.server_name).cloned() else {
            return Err(McpError::ServerNotFound(format!(
                "MCP server `{}` is not connected",
                tool.server_name
            )));
        };
        Ok((client, tool.tool_name.clone()))
    }

    /// Call an already-active MCP tool by its wire name.
    ///
    /// Tools that are not active yet (neither pinned nor discovered) are
    /// rejected with [`McpError::ToolNotFound`].
    pub fn call_tool<'a>(
        &'a self,
        wire_name: &'a str,
        arguments: Value,
    ) -> BoxFuture<'a, Result<CallToolResult, McpError>> {
        let resolved = self.resolve_active(wire_name);
        Box::pin(async move {
            let (client, tool_name) = resolved?;
            client.call_tool(&tool_name, arguments).await
        })
    }

    /// Registration status of every server seen so far.
    pub fn statuses(&self) -> &[McpServerStatus] {
        &self.statuses
    }

    /// Shut down every connected client.
    pub async fn shutdown_all(&self) {
        for client in self.clients.values() {
            client.shutdown().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;
    use crate::protocol::make_wire_name;

    struct MockClient {
        name: String,
        tools: Vec<(String, String)>,
        fail_list: bool,
        calls: Mutex<Vec<(String, Value)>>,
    }

    impl MockClient {
        fn new(name: &str, tools: &[(&str, &str)]) -> Self {
            Self {
                name: name.to_owned(),
                tools: tools
                    .iter()
                    .map(|(tool, description)| ((*tool).to_owned(), (*description).to_owned()))
                    .collect(),
                fail_list: false,
                calls: Mutex::new(Vec::new()),
            }
        }

        fn failing(name: &str) -> Self {
            Self {
                name: name.to_owned(),
                tools: Vec::new(),
                fail_list: true,
                calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<(String, Value)> {
            self.calls
                .lock()
                .map(|guard| guard.clone())
                .unwrap_or_default()
        }

        fn into_arc(self) -> Arc<dyn McpClient> {
            Arc::new(self)
        }
    }

    impl McpClient for MockClient {
        fn server_name(&self) -> &str {
            &self.name
        }

        fn list_tools(&self) -> BoxFuture<'_, Result<Vec<McpToolDescriptor>, McpError>> {
            let name = self.name.clone();
            let fail = self.fail_list;
            let tools: Vec<McpToolDescriptor> = self
                .tools
                .iter()
                .map(|(tool, description)| McpToolDescriptor {
                    server_name: name.clone(),
                    tool_name: tool.clone(),
                    wire_name: make_wire_name(&name, tool),
                    description: description.clone(),
                    input_schema: json!({"type": "object"}),
                    pinned: false,
                })
                .collect();
            Box::pin(async move {
                if fail {
                    return Err(McpError::Transport(format!(
                        "mock server `{name}` refused to connect"
                    )));
                }
                Ok(tools)
            })
        }

        fn call_tool(
            &self,
            tool_name: &str,
            arguments: Value,
        ) -> BoxFuture<'_, Result<CallToolResult, McpError>> {
            if let Ok(mut guard) = self.calls.lock() {
                guard.push((tool_name.to_owned(), arguments.clone()));
            }
            let name = self.name.clone();
            let tool = tool_name.to_owned();
            Box::pin(async move {
                Ok(CallToolResult {
                    content: vec![json!({"type": "text", "text": format!("{name}:{tool}")})],
                    structured_content: None,
                    is_error: false,
                })
            })
        }

        fn shutdown(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    fn many_tools(prefix: &str, count: usize) -> Vec<(String, String)> {
        (0..count)
            .map(|index| {
                (
                    format!("{prefix}_{index:02}"),
                    format!("tool number {index}"),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn pinned_budget_caps_active_tools_at_max_pinned() {
        let mut router = McpToolRouter::new(DEFAULT_MAX_PINNED_TOOLS, DEFAULT_MAX_ACTIVE_TOOLS);
        let mock = MockClient {
            name: "big".to_owned(),
            tools: many_tools("bulk", 20),
            fail_list: false,
            calls: Mutex::new(Vec::new()),
        };
        let status = router.register_client(mock.into_arc(), true).await;
        assert!(status.connected);
        assert_eq!(status.tool_count, 20);
        assert!(status.pinned);
        let active = router.active_tools();
        assert_eq!(active.len(), 16, "pinned budget must cap at 16");
        assert!(active.iter().all(|tool| tool.pinned));
        assert_eq!(router.catalog_tools().len(), 20);
        assert!(router.is_mcp_tool("mcp__big__bulk_00"));
        assert!(router.is_mcp_tool("mcp__big__bulk_19"));
    }

    #[tokio::test]
    async fn same_tool_name_across_servers_routes_without_conflict() {
        let mut router = McpToolRouter::default_router();
        let alpha = Arc::new(MockClient::new("alpha", &[("read_file", "read")]));
        let beta = Arc::new(MockClient::new("beta", &[("read_file", "read")]));
        router.register_client(alpha.clone(), true).await;
        router.register_client(beta.clone(), true).await;
        let active = router.active_tools();
        assert_eq!(active.len(), 2);
        let wire_names: Vec<&str> = active.iter().map(|tool| tool.wire_name.as_str()).collect();
        assert!(wire_names.contains(&"mcp__alpha__read_file"));
        assert!(wire_names.contains(&"mcp__beta__read_file"));

        let alpha_result = router
            .call_tool("mcp__alpha__read_file", json!({"path": "a"}))
            .await
            .expect("alpha call");
        assert_eq!(alpha_result.text_summary(), "alpha:read_file");
        let beta_result = router
            .call_tool("mcp__beta__read_file", json!({"path": "b"}))
            .await
            .expect("beta call");
        assert_eq!(beta_result.text_summary(), "beta:read_file");

        assert_eq!(alpha.calls().len(), 1);
        assert_eq!(beta.calls().len(), 1);
        assert_eq!(alpha.calls()[0].0, "read_file");
        assert_eq!(beta.calls()[0].1, json!({"path": "b"}));
    }

    #[tokio::test]
    async fn discover_tools_scores_and_activates_only_allowed_tools() {
        let mut router = McpToolRouter::new(16, 32);
        let mock = Arc::new(MockClient::new(
            "notes",
            &[
                ("read_file", "Read a file from disk"),
                ("write_file", "Write a file to disk"),
                ("web_search", "Search the web for pages"),
            ],
        ));
        router.register_client(mock.clone(), false).await;

        // Not active before discovery: calls must be rejected.
        let error = router
            .call_tool("mcp__notes__read_file", json!({}))
            .await
            .expect_err("inactive tool must be rejected");
        assert!(matches!(error, McpError::ToolNotFound(_)));
        assert!(error.to_string().contains("discover_mcp_tools"));
        assert!(mock.calls().is_empty());

        let results = router.discover_tools("web search", 5);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].wire_name, "mcp__notes__web_search");

        let results = router.discover_tools("file", 2);
        assert_eq!(results.len(), 2);
        assert!(results
            .iter()
            .any(|tool| tool.wire_name == "mcp__notes__read_file"));

        let result = router
            .call_tool("mcp__notes__read_file", json!({"path": "notes.txt"}))
            .await
            .expect("activated tool call succeeds");
        assert_eq!(result.text_summary(), "notes:read_file");
        assert_eq!(mock.calls().len(), 1);

        // Rejected non-matching query yields no tools.
        assert!(router.discover_tools("zzz-nothing", 5).is_empty());
    }

    #[tokio::test]
    async fn discover_tools_respects_max_active_budget_and_empty_query() {
        let mut router = McpToolRouter::new(1, 2);
        let mock = MockClient {
            name: "tools".to_owned(),
            tools: many_tools("item", 5),
            fail_list: false,
            calls: Mutex::new(Vec::new()),
        };
        router.register_client(mock.into_arc(), false).await;
        // Empty query lists unactivated tools and activates within budget.
        let results = router.discover_tools("  ", 10);
        assert_eq!(results.len(), 5);
        assert_eq!(router.active_tools().len(), 2);
        // Already active tools are not returned again by an empty query.
        let results = router.discover_tools("", 10);
        assert_eq!(results.len(), 3);
        assert_eq!(router.active_tools().len(), 2);
    }

    #[tokio::test]
    async fn failed_server_registration_is_isolated_from_healthy_servers() {
        let mut router = McpToolRouter::default_router();
        let good = MockClient::new("good", &[("ping", "health check")]);
        let status = router.register_client(good.into_arc(), true).await;
        assert!(status.connected);
        assert_eq!(status.error, None);

        let broken = MockClient::failing("broken");
        let status = router.register_client(broken.into_arc(), true).await;
        assert!(!status.connected);
        assert_eq!(status.tool_count, 0);
        assert!(status
            .error
            .as_deref()
            .is_some_and(|message| message.contains("refused to connect")));
        assert_eq!(router.statuses().len(), 2);
        assert_eq!(router.active_tools().len(), 1);
        assert!(router
            .call_tool("mcp__broken__anything", json!({}))
            .await
            .is_err());
        let result = router
            .call_tool("mcp__good__ping", json!({}))
            .await
            .expect("healthy server still routable");
        assert_eq!(result.text_summary(), "good:ping");
        router.shutdown_all().await;
    }

    #[tokio::test]
    async fn unknown_tool_names_are_rejected_with_tool_not_found() {
        let router = McpToolRouter::default_router();
        let error = router
            .call_tool("mcp__missing__tool", json!({}))
            .await
            .expect_err("unknown wire name");
        assert!(matches!(error, McpError::ToolNotFound(_)));
        assert!(!router.is_mcp_tool("mcp__missing__tool"));
    }
}
