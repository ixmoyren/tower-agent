//! CLI 的 MCP 配置发现。

use tower_agent::mcp::McpPlugin;
use tower_agent::plugin_sdk::storage::ConfigStore;

/// 从 SDK storage 加载配置并构造尽力连接的 MCP 插件。
pub async fn load_plugin(
    store: Option<&dyn ConfigStore>,
    project: &str,
) -> Result<Option<McpPlugin>, String> {
    let Some(store) = store else {
        return Ok(None);
    };
    McpPlugin::connect_from_store_best_effort(store, project)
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
        let store = CliStore::in_memory(&runtime).expect("store");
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

            let plugin = load_plugin(Some(&store as &dyn ConfigStore), "/work/demo")
                .await
                .expect("load")
                .expect("plugin");
            assert_eq!(plugin.failures().len(), 1);
            assert_eq!(plugin.failures()[0].server, "demo");
            assert!(plugin.tool_names().is_empty());
        });
    }
}
