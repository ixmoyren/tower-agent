//! MCP 静态内置插件与 facade 装配的集成测试。

#![cfg(feature = "mcp")]

use std::sync::Arc;

use schemars::JsonSchema;
use serde::Deserialize;
use tower_agent::assembly::HostPlugins;
use tower_agent::mcp::McpPlugin;
use tower_mcp::{
    CallToolResult, McpRouter, ToolBuilder,
    client::{ChannelTransport, McpClient},
};

#[derive(Debug, Deserialize, JsonSchema)]
struct EchoInput {
    text: String,
}

#[tokio::test]
async fn facade_assembles_the_builtin_mcp_plugin() {
    let tool = ToolBuilder::new("echo")
        .description("回显文本")
        .handler(|input: EchoInput| async move { Ok(CallToolResult::text(input.text)) })
        .build();
    let router = McpRouter::new().server_info("test", "1.0.0").tool(tool);
    let client = McpClient::connect(ChannelTransport::new(router))
        .await
        .expect("connect");
    let plugin = Arc::new(
        McpPlugin::from_client("demo", client, std::time::Duration::from_secs(5))
            .await
            .expect("MCP plugin"),
    );

    let cwd = tempfile::tempdir().expect("work dir");
    let tools = HostPlugins::new(cwd.path())
        .with_mcp(Arc::clone(&plugin))
        .tools()
        .expect("assemble");
    assert!(tools.iter().any(|tool| tool.name() == "mcp__demo__echo"));

    assert!(plugin.shutdown().await.is_empty());
}
