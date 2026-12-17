# tower-agent 文档索引

本文档面向使用者、宿主集成者和插件作者。根目录 [`README.md`](../README.md) 提供项目概览
与快速开始；本目录保存架构、扩展协议、存储和运行期的详细说明。

## 当前指南

| 文档 | 内容 |
|------|------|
| [`design.md`](./design.md) | 总体设计、tower 映射、运行时契约与关键决策 |
| [`tower-agent-architecture.md`](./tower-agent-architecture.md) | 当前 crate 分层、装配方式、feature 与依赖规则 |
| [`architecture-division.md`](./architecture-division.md) | 库 / 本地应用 / 服务器形态的职责边界与后续补齐方向 |
| [`plugins.md`](./plugins.md) | 静态、动态与 JIT 插件的注册、解析、生命周期和 SDK 边界 |
| [`extension-limits.md`](./extension-limits.md) | 动态插件与 JIT 插件当前能改 / 不能改哪些 agent 能力及执行点 |
| [`providers.md`](./providers.md) | 内置 Provider、配置发现、Sidecar 与动态 Provider |
| [`mcp.md`](./mcp.md) | MCP client 静态插件：最新协议、服务发现、懒连接、心跳、空闲释放与远端工具调用 |
| [`sdk.md`](./sdk.md) | `tower-agent-plugin-sdk` 的 feature、扩展点和脚本能力 |
| [`codemode.md`](./codemode.md) | codemode 与 JIT 的统一定位、解释器路由、能力面与脚本存储 |
| [`skill.md`](./skill.md) | `tower-agent-plugin-skill`：skill 与 `AGENT.md` 的本地/storage 读写、全局/工作区作用域和动态加载卸载 |
| [`storage.md`](./storage.md) | Storage 插件、命名空间、单活动后端与迁移 |
| [`observability.md`](./observability.md) | 结构化日志、OpenTelemetry trace/metrics、传播与配置 |
| [`graceful-shutdown.md`](./graceful-shutdown.md) | 请求排空、强制取消、资源 Hook 与 Axum 接入 |
| [`vfs.md`](./vfs.md) | 工作区虚拟文件系统、挂载、配额、审计与执行根 |
| [`vfs-namespaces.md`](./vfs-namespaces.md) | workspace / config / data / cache / temp 命名空间语义 |
| [`vfs-concurrency.md`](./vfs-concurrency.md) | 进程内路径锁、跨进程 `flock` 与 ETag/条件写 |
| [`sandbox-design.md`](./sandbox-design.md) | `tower-agent-vfs` / `tower-agent-sandbox` 的分层、WASI VFS 与 wasmtime 沙箱 |
| [`roadmap.md`](./roadmap.md) | 尚未完成的能力和后续优先级 |

## 后续规划（暂缓）

| 文档 | 内容 |
|------|------|
| [`module-deployment.md`](./module-deployment.md) | 模块独立部署、IPC/tonic/xDS 与运行期切换决策；当前暂缓，等 axum / CLI 成熟后再实施 |

## 组件说明

- [`tower-agent-plugin-shell`](../crates/tower-agent-plugin-shell/README.md)：动态 shell
  插件的构建、安装和缺失时的宿主行为。
- [`monty-sandbox`](../wasm/monty-sandbox/README.md)：monty WIT 接口、资源限制和组件重建。
- [`coreutils-wasm`](../wasm/coreutils-wasm/README.md)：WASI VFS 端到端测试夹具（生产命令层在
  `tower-agent-command`）。
- [`rquickjs-sandbox`](../wasm/rquickjs-sandbox/README.md)：JavaScript 沙箱接口、资源限制和组件重建。
- [`examples/observability`](../examples/observability/README.md)：本地 Collector + Jaeger 示例。

## 维护约定

- 文件名使用稳定的英文短横线形式，正文使用中文。
- 当前能力写入“当前指南”；尚未完成的事项只写入 `roadmap.md`。
- 历史评审、一次性评估和已被后续实现取代的快照不再保留在 `docs/`，避免与当前实现冲突。
- Rust 手写代码的注释使用中文；`wit-bindgen` 生成的 `bindings.rs` 保持工具输出原文。
- 修改 crate 名称、feature 或宿主装配方式时，同步检查根 README、本索引和相关设计文档。
