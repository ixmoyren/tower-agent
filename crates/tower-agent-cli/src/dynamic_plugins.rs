//! 宿主的动态插件接入：提供 [`HostDispatch`] 桥，并把加载器返回的插件注册进
//! `ModManager` 的统一注册表。
//!
//! `.so` / `.dll` / `.dylib` 的扫描、ABI 校验、工具适配都在
//! `tower-agent-plugin` 的 [`load_dynamic_plugins`] 里；CLI 只负责宿主侧的回调桥与
//! 注册表归属，不再自己实现加载流程。

use std::{path::Path, sync::Arc};

use serde_json::Value;
use tower_agent_plugin_monty::{HostCall, ModManager};
use tower_agent_plugin_sdk::{
    AbiValue, ArchivedAbiValue, HostDispatch, PluginError, PluginManifest,
    load_dynamic_plugins_into,
};

/// 插件 -> 宿主的通道桥：回调在阻塞线程发请求，异步任务在 runtime 上派发。
///
/// 这样与 runtime flavor 无关：插件线程阻塞等待时，runtime 仍在推进派发任务。
type HostRequest = (
    String,
    AbiValue,
    tokio::sync::oneshot::Sender<Result<AbiValue, String>>,
);

struct ChannelHost {
    tx: tokio::sync::mpsc::UnboundedSender<HostRequest>,
}

impl HostDispatch for ChannelHost {
    fn call(&self, function: &str, args: &ArchivedAbiValue) -> Result<AbiValue, String> {
        let value = AbiValue::from_archived(args);
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.tx
            .send((function.to_string(), value, reply_tx))
            .map_err(|_| "mods host is gone".to_string())?;
        // 安全说明（行为层面）：本方法运行在 `spawn_blocking` 线程上，阻塞是预期行为。
        reply_rx
            .blocking_recv()
            .map_err(|_| "mods host is gone".to_string())?
    }
}

/// 为某个插件建通道桥并启动异步派发任务；任务在通道关闭（插件释放）后自然结束。
fn host_bridge(
    manager: &Arc<ModManager>,
    plugin: &str,
    handle: &tokio::runtime::Handle,
) -> Arc<dyn HostDispatch> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<HostRequest>();
    let manager = Arc::clone(manager);
    let plugin = plugin.to_string();
    handle.spawn(async move {
        while let Some((function, args, reply)) = rx.recv().await {
            let result = manager
                .dispatch(host_call(function, args, plugin.clone()))
                .await
                .map(|value| AbiValue::from_json(&value));
            let _ = reply.send(result);
        }
    });
    Arc::new(ChannelHost { tx })
}

/// 把插件的结构化调用转成宿主的 `HostCall`（对象参数 -> 关键字参数）。
fn host_call(function: String, args: AbiValue, plugin: String) -> HostCall {
    let json = args.to_json();
    let (positional, kwargs) = match json {
        Value::Object(map) => (Vec::new(), map),
        other => (vec![other], serde_json::Map::new()),
    };
    HostCall {
        function,
        args: positional,
        kwargs: kwargs.into_iter().collect(),
        setup: false,
        plugin,
    }
}

/// 宿主回调工厂：加载器按插件清单创建一个 [`HostDispatch`]。
fn host_factory(
    manager: &Arc<ModManager>,
) -> impl Fn(&PluginManifest) -> Option<Arc<dyn HostDispatch>> + '_ {
    let handle = tokio::runtime::Handle::try_current().ok();
    move |manifest| {
        handle
            .as_ref()
            .map(|handle| host_bridge(manager, &manifest.name, handle))
    }
}

/// 从目录安装动态插件。扫描、dlopen、ABI 适配与注册都在
/// [`load_dynamic_plugins_into`] 中；这里只解析配置目录并提供宿主回调。
///
/// # Safety
///
/// 目录里的库会被 dlopen 并执行，调用方必须保证它们可信。
#[allow(unsafe_code)]
pub unsafe fn install_from_dir(
    dir: impl AsRef<Path>,
    manager: &Arc<ModManager>,
) -> Result<Vec<String>, PluginError> {
    let loaded = manager.with_registry_mut(|registry| unsafe {
        load_dynamic_plugins_into(registry, dir, host_factory(manager))
    })?;
    if !loaded.is_empty() {
        manager.resolve_and_apply()?;
    }
    Ok(loaded)
}

/// 从 `dirs` 的 config 目录（`tower-agent/plugins`）安装动态插件。
///
/// # Safety
///
/// 同上：库会被加载并执行。
#[allow(unsafe_code)]
pub unsafe fn install_from_config_dir(
    manager: &Arc<ModManager>,
) -> Result<Vec<String>, PluginError> {
    let Some(dir) = dirs::config_dir().map(|dir| dir.join("tower-agent").join("plugins")) else {
        return Ok(Vec::new());
    };
    unsafe { install_from_dir(dir, manager) }
}
