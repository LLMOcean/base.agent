//! MCP client (feature `mcp`): connect to MCP servers and offer their tools to the model.
//!
//! ```yaml
//! agent:
//!   mcp:
//!     servers:
//!       - name: files                      # tool names become files__<tool>
//!         command: npx
//!         args: ["-y", "@modelcontextprotocol/server-filesystem", "/srv/docs"]
//!       - name: tickets
//!         url: https://mcp.example.org/mcp  # streamable HTTP
//!         allowed_tools: [search, get]      # optional allowlist
//! ```
//!
//! Servers run locally (stdio child processes) or over HTTP; tool calls never leave the agent
//! except to the configured server. Their tool results go to the model, never to logs.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;

use crate::{Tool, ToolContext, ToolOutput};
use async_trait::async_trait;
use rmcp::ServiceExt;
use rmcp::model::CallToolRequestParams;
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::{ConfigureCommandExt, StreamableHttpClientTransport, TokioChildProcess};
use serde::Deserialize;
use serde_json::Value;

/// `mcp:` config section.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct McpConfig {
    pub servers: Vec<McpServerConfig>,
}

/// One MCP server: either `command` (stdio) or `url` (streamable HTTP).
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct McpServerConfig {
    /// Short name; prefixes tool names (`<name>__<tool>`).
    pub name: String,
    pub command: Option<String>,
    pub args: Vec<String>,
    /// Extra environment for the child process (values may come from `BASE_AGENT__…`).
    pub env: HashMap<String, String>,
    pub url: Option<String>,
    /// Only expose these tools (by the server's tool name). Empty: all.
    pub allowed_tools: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum McpError {
    #[error("mcp server `{server}`: {message}")]
    Server { server: String, message: String },
}

fn server_err(server: &str, message: impl std::fmt::Display) -> McpError {
    McpError::Server {
        server: server.to_owned(),
        message: message.to_string(),
    }
}

type Client = RunningService<RoleClient, ()>;

/// Connected MCP servers. Keep it alive as long as the tools are used.
pub struct McpTools {
    tools: Vec<Arc<dyn Tool>>,
}

impl McpTools {
    /// Connect to every configured server and collect its tools.
    pub async fn connect(config: &McpConfig) -> Result<Self, McpError> {
        let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
        for server in &config.servers {
            let client = Arc::new(connect_one(server).await?);
            let listed = client
                .list_all_tools()
                .await
                .map_err(|e| server_err(&server.name, e))?;
            let mut names = Vec::new();
            for tool in listed {
                if !server.allowed_tools.is_empty()
                    && !server.allowed_tools.iter().any(|t| t == tool.name.as_ref())
                {
                    continue;
                }
                let exposed = tool_name(&server.name, &tool.name);
                names.push(exposed.clone());
                tools.push(Arc::new(McpTool {
                    client: Arc::clone(&client),
                    server: server.name.clone(),
                    remote_name: tool.name.to_string(),
                    name: exposed,
                    description: tool.description.as_deref().unwrap_or_default().to_owned(),
                    schema: Value::Object((*tool.input_schema).clone()),
                }));
            }
            tracing::info!(server = %server.name, tools = ?names, "mcp server connected");
        }
        Ok(Self { tools })
    }

    /// The tools, ready for a [`ToolSet`](crate::ToolSet).
    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.tools.clone()
    }
}

async fn connect_one(server: &McpServerConfig) -> Result<Client, McpError> {
    match (&server.command, &server.url) {
        (Some(command), None) => {
            let cmd = tokio::process::Command::new(command).configure(|c| {
                c.args(&server.args).envs(&server.env).kill_on_drop(true);
            });
            // The server's stderr is its log; don't mix it into ours.
            let (transport, _stderr) = TokioChildProcess::builder(cmd)
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| server_err(&server.name, format!("spawning `{command}`: {e}")))?;
            ().serve(transport)
                .await
                .map_err(|e| server_err(&server.name, e))
        }
        (None, Some(url)) => {
            ().serve(StreamableHttpClientTransport::from_uri(url.as_str()))
                .await
                .map_err(|e| server_err(&server.name, e))
        }
        _ => Err(server_err(
            &server.name,
            "set exactly one of `command` or `url`",
        )),
    }
}

/// `<server>__<tool>`, restricted to the characters and length the API accepts.
fn tool_name(server: &str, tool: &str) -> String {
    let raw = format!("{server}__{tool}");
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect()
}

struct McpTool {
    client: Arc<Client>,
    server: String,
    remote_name: String,
    name: String,
    description: String,
    schema: Value,
}

#[async_trait]
impl Tool for McpTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn input_schema(&self) -> Value {
        self.schema.clone()
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> ToolOutput {
        let mut params = CallToolRequestParams::new(self.remote_name.clone());
        if let Value::Object(args) = input {
            params = params.with_arguments(args);
        }
        match self.client.call_tool(params).await {
            Ok(result) => {
                let text: Vec<String> = result
                    .content
                    .iter()
                    .filter_map(|c| c.as_text().map(|t| t.text.clone()))
                    .collect();
                let mut text = text.join("\n");
                if text.is_empty()
                    && let Some(structured) = &result.structured_content
                {
                    text = structured.to_string();
                }
                if result.is_error == Some(true) {
                    ToolOutput::error(text)
                } else {
                    ToolOutput::ok(text)
                }
            }
            Err(e) => {
                tracing::warn!(server = %self.server, tool = %self.remote_name, error = %e, "mcp call failed");
                ToolOutput::error(format!("tool call failed: {e}"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_names_are_api_safe() {
        assert_eq!(tool_name("files", "read_file"), "files__read_file");
        assert_eq!(tool_name("my server", "get.thing"), "my_server__get_thing");
        assert_eq!(tool_name(&"s".repeat(40), &"t".repeat(40)).len(), 64);
    }
}
