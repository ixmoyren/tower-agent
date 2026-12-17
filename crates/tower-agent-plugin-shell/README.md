# tower-agent-plugin-shell

`shell` 工具作为独立动态插件（`cdylib`）发布，不在 `tower-agent-plugin-tools` 的静态工具集合中。插件内部使用 bashkit（Rust bash 解释器），文件系统通过插件内的
`workspace_fs::WorkspaceFs` 走 `tower-agent-plugin-sdk` 暴露的工作区 VFS；变量 / 函数 / 别名等
shell 状态跨命令保留，`cd` 只影响当前命令。

注意：bashkit 是纯 Rust 的虚拟 shell，**不会启动宿主进程**，因此 `cargo`、`git`、`node` 这类
外部可执行文件不可用；需要真实工具链时应改用容器/宿主执行路线。

## 构建

```sh
cargo build -p tower-agent-plugin-shell --release
```

产物名为 `libtower_agent_plugin_shell.so`（macOS 为 `.dylib`，Windows 为 `.dll`）。

## 安装

CLI 从工作区 VFS 的 `.tower-agent/data/plugins` 加载动态插件（宿主会先把 VFS 中的库复制到
临时目录再 `dlopen`）：

```sh
mkdir -p <workspace>/.tower-agent/data/plugins
cp target/release/libtower_agent_plugin_shell.so \
  <workspace>/.tower-agent/data/plugins/
```

宿主启动时加载它并注册 `tool.shell`。其他宿主也可以直接调用
`Host::install_from_dir(<dir>)` 从宿主目录加载。

如果没有找到这个动态库，`tower-agent` **不会退出**：其他工具继续可用，TUI 会显示一条 notice，
`--print` 模式会向 stderr 输出安装提示。
