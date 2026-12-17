//! CLI 的 MCP 配置发现。

use std::sync::Arc;

use tower_agent::{mcp::McpPlugin, plugin_sdk::storage::ConfigStore};

/// 从 SDK storage 发现 MCP server 配置并构造懒连接插件（保留 storage 引用以支持运行期刷新）。
pub async fn load_plugin(
    store: Option<Arc<dyn ConfigStore>>,
    project: &str,
) -> Result<Option<McpPlugin>, String> {
    let Some(store) = store else {
        return Ok(None);
    };
    McpPlugin::from_store_best_effort(store, project)
        .await
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::CliStore;

    #[test]
    fn loads_mcp_servers_from_effective_storage_config() {
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let store = Arc::new(CliStore::in_memory(&runtime).expect("store"));
        runtime.block_on(async {
            store
                .set_config(
                    &tower_agent::plugin_sdk::storage::ConfigScope::User,
                    tower_agent::mcp::CONFIG_KEY,
                    serde_json::json!({
                        "demo": {
                            "command": "demo-mcp",
                            "args": []
                        }
                    }),
                )
                .await
                .expect("write config");
            store.flush().await.expect("flush config");

            let config_store: Arc<dyn ConfigStore> = store.clone();
            let plugin = load_plugin(Some(config_store), "/work/demo")
                .await
                .expect("load")
                .expect("plugin");
            assert!(plugin.failures().is_empty());
            assert_eq!(plugin.server_names(), ["demo"]);
            assert_eq!(plugin.tool_names(), tower_agent::mcp::META_TOOL_NAMES);
            let status = plugin.status("demo").expect("status");
            assert_eq!(
                status.state,
                tower_agent::mcp::McpConnectionState::Disconnected
            );
            assert!(plugin.connections().iter().all(|connection| {
                connection.status().state == tower_agent::mcp::McpConnectionState::Disconnected
            }));
        });
    }
}
