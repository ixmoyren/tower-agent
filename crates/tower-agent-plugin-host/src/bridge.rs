//! 动态库插件（`cdylib`）到宿主的回调桥。
//!
//! 插件回调是同步 `extern "C"`；桥把它转成 `mpsc` 消息，由宿主 runtime 上的任务调用
//! [`Host::dispatch`]。这与具体解释器无关，CLI / axum / 测试共用同一实现。

use std::sync::Arc;

use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tower_agent_plugin::{AbiValue, ArchivedAbiValue, HostDispatch};

use crate::{Host, HostCall};

type HostRequest = (String, AbiValue, oneshot::Sender<Result<AbiValue, String>>);

struct ChannelHost {
    tx: mpsc::UnboundedSender<HostRequest>,
}

impl HostDispatch for ChannelHost {
    fn call(&self, function: &str, args: &ArchivedAbiValue) -> Result<AbiValue, String> {
        let value = AbiValue::from_archived(args);
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send((function.to_owned(), value, reply_tx))
            .map_err(|_| "plugin host is gone".to_string())?;
        // 调用发生在 `spawn_blocking` 线程（工具调用）或加载线程（插件 init）上；
        // 后者必须由宿主放进阻塞上下文，否则 `blocking_recv` 会 panic。
        reply_rx
            .blocking_recv()
            .map_err(|_| "plugin host is gone".to_string())?
    }
}

/// 为某个插件建通道桥并启动异步派发任务；任务在通道关闭（插件释放）后自然结束。
pub(crate) fn host_bridge(
    host: &Arc<Host>,
    plugin: &str,
    handle: &tokio::runtime::Handle,
) -> Arc<dyn HostDispatch> {
    let (tx, mut rx) = mpsc::unbounded_channel::<HostRequest>();
    let host = Arc::clone(host);
    let plugin = plugin.to_string();
    handle.spawn(async move {
        while let Some((function, args, reply)) = rx.recv().await {
            let json = args.to_json();
            // 对象参数按关键字参数处理，其他值作为单个位置参数（与插件 ABI 约定一致）。
            let (positional, kwargs) = match json {
                Value::Object(map) => (Vec::new(), map),
                other => (vec![other], serde_json::Map::new()),
            };
            let call = HostCall {
                function,
                args: positional,
                kwargs: kwargs.into_iter().collect(),
                setup: false,
                plugin: plugin.clone(),
            };
            let result = host
                .dispatch(call)
                .await
                .map(|value| AbiValue::from_json(&value));
            let _ = reply.send(result);
        }
    });
    Arc::new(ChannelHost { tx })
}

#[cfg(test)]
mod tests {
    use tower_agent_core::UiState;
    use tower_agent_plugin::{AbiValue, ArchivedAbiValue};
    use tower_agent_plugin_sdk::PluginRegistry;

    use super::host_bridge;
    use crate::Host;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bridge_answers_workspace_root_for_dynamic_plugins() {
        let host = Host::new(UiState::new(), PluginRegistry::new());
        host.set_workspace_root("/tmp/exec-root");
        let dispatch = host_bridge(&host, "shell", &tokio::runtime::Handle::current());

        // 插件侧是同步调用：放在阻塞线程里，避免 `blocking_recv` 在 async 上下文 panic。
        let reply = tokio::task::spawn_blocking(move || {
            let request = AbiValue::from_json(&serde_json::json!({}));
            let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&request).expect("archive");
            let archived = rkyv::access::<ArchivedAbiValue, rkyv::rancor::Error>(&bytes)
                .expect("access");
            dispatch.call("workspace_root", archived)
        })
        .await
        .expect("join")
        .expect("host reply");

        assert_eq!(reply.to_json(), serde_json::json!("/tmp/exec-root"));
    }
}
