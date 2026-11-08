//! 独立构建的 shell 插件端到端冒烟测试。
//!
//! 将 `TPA_SHELL_PLUGIN` 设置为构建后的动态库路径：
//!
//! ```text
//! cargo build -p tower-agent-plugin-shell
//! TPA_SHELL_PLUGIN=target/debug/libtower_agent_plugin_shell.so \
//!   cargo test -p tower-agent-plugin --features dynamic --test shell_dynamic
//! ```

#![cfg(feature = "dynamic")]
#![allow(unsafe_code)] // 加载原生插件必须使用 dlopen。

use std::path::PathBuf;

use tower_agent_plugin::{
    AbiToolCall, AbiValue, ArchivedAbiToolResult, HostDispatch, LoadedPlugin, PluginState,
};

struct RootHost(PathBuf);

impl HostDispatch for RootHost {
    fn call(
        &self,
        function: &str,
        _args: &tower_agent_plugin::ArchivedAbiValue,
    ) -> Result<AbiValue, String> {
        if function == "workspace_root" {
            return Ok(AbiValue::from_json(
                &serde_json::json!(self.0.to_string_lossy()),
            ));
        }
        Ok(AbiValue::null())
    }
}

fn plugin_path() -> Option<PathBuf> {
    std::env::var_os("TPA_SHELL_PLUGIN").map(PathBuf::from)
}

#[test]
fn loads_shell_plugin_metadata_and_runs_a_command() {
    let Some(path) = plugin_path() else {
        eprintln!("skipping: set TPA_SHELL_PLUGIN to the built shell plugin");
        return;
    };
    // 宿主提供的执行根会构成本地 Workspace；guest 的 `/` 就是它。
    let root = tempfile::tempdir().expect("temp dir");
    let root_path = root.path().to_path_buf();
    let host_root = root_path.clone();
    let plugin = unsafe {
        LoadedPlugin::load(&path, move |_| {
            Some(std::sync::Arc::new(RootHost(host_root.clone()))
                as std::sync::Arc<dyn HostDispatch>)
        })
    }
    .expect("load shell plugin");
    assert_eq!(plugin.manifest().name, "shell");
    assert_eq!(plugin.lifecycle().state(), PluginState::Started);
    let descriptor = plugin.tool_descriptor("shell").expect("shell descriptor");
    assert!(descriptor.description.contains("bash-compatible"));
    assert!(descriptor.parameters_json.contains("\"command\""));

    let call = AbiToolCall {
        id: "shell-dynamic-1".to_owned(),
        tool: "shell".to_owned(),
        args: AbiValue::from_json(&serde_json::json!({
            "command": "printf 'dynamic-shell\\n'"
        })),
    };
    let request = rkyv::to_bytes::<rkyv::rancor::Error>(&call).expect("archive request");
    let response = plugin.call_archived(&request).expect("call plugin");
    let result = rkyv::access::<ArchivedAbiToolResult, rkyv::rancor::Error>(&response)
        .expect("access response");
    assert!(result.ok, "{}", result.content.as_str());
    assert_eq!(result.content.as_str(), "dynamic-shell\n");

    // 同一个插件进程里再跑 `pwd`：工作目录来自宿主函数 `workspace_root`。
    let call = AbiToolCall {
        id: "shell-root-1".to_owned(),
        tool: "shell".to_owned(),
        args: AbiValue::from_json(&serde_json::json!({ "command": "pwd" })),
    };
    let request = rkyv::to_bytes::<rkyv::rancor::Error>(&call).expect("archive request");
    let response = plugin.call_archived(&request).expect("call plugin");
    let result = rkyv::access::<ArchivedAbiToolResult, rkyv::rancor::Error>(&response)
        .expect("access response");
    assert!(result.ok, "{}", result.content.as_str());
    assert_eq!(
        result.content.as_str().trim(),
        "/",
        "shell 的 `/` 是宿主提供的 workspace root"
    );

    // 同一条会话上变量跨命令保留。
    let call = AbiToolCall {
        id: "shell-state-1".to_owned(),
        tool: "shell".to_owned(),
        args: AbiValue::from_json(&serde_json::json!({
            "command": "X=persisted"
        })),
    };
    let request = rkyv::to_bytes::<rkyv::rancor::Error>(&call).expect("archive request");
    let response = plugin.call_archived(&request).expect("call plugin");
    let result = rkyv::access::<ArchivedAbiToolResult, rkyv::rancor::Error>(&response)
        .expect("access response");
    assert!(result.ok, "{}", result.content.as_str());

    let call = AbiToolCall {
        id: "shell-state-2".to_owned(),
        tool: "shell".to_owned(),
        args: AbiValue::from_json(&serde_json::json!({
            "command": "printf '%s\n' \"$X\""
        })),
    };
    let request = rkyv::to_bytes::<rkyv::rancor::Error>(&call).expect("archive request");
    let response = plugin.call_archived(&request).expect("call plugin");
    let result = rkyv::access::<ArchivedAbiToolResult, rkyv::rancor::Error>(&response)
        .expect("access response");
    assert!(result.ok, "{}", result.content.as_str());
    assert_eq!(result.content.as_str(), "persisted\n");

    // cwd 不跨命令保留。
    let call = AbiToolCall {
        id: "shell-cwd-1".to_owned(),
        tool: "shell".to_owned(),
        args: AbiValue::from_json(&serde_json::json!({
            "command": "mkdir -p /d && cd /d && pwd"
        })),
    };
    let request = rkyv::to_bytes::<rkyv::rancor::Error>(&call).expect("archive request");
    let response = plugin.call_archived(&request).expect("call plugin");
    let result = rkyv::access::<ArchivedAbiToolResult, rkyv::rancor::Error>(&response)
        .expect("access response");
    assert!(result.ok, "{}", result.content.as_str());
    assert_eq!(result.content.as_str().trim(), "/d");
    assert!(root_path.join("d").is_dir(), "shell 的 /d 应落到 workspace root");

    let call = AbiToolCall {
        id: "shell-cwd-2".to_owned(),
        tool: "shell".to_owned(),
        args: AbiValue::from_json(&serde_json::json!({ "command": "pwd" })),
    };
    let request = rkyv::to_bytes::<rkyv::rancor::Error>(&call).expect("archive request");
    let response = plugin.call_archived(&request).expect("call plugin");
    let result = rkyv::access::<ArchivedAbiToolResult, rkyv::rancor::Error>(&response)
        .expect("access response");
    assert!(result.ok, "{}", result.content.as_str());
    assert_eq!(result.content.as_str().trim(), "/");

    plugin.stop().expect("stop");
    plugin.unload().expect("unload");
}

