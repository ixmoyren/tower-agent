# tower-agent 文档索引

本文档面向使用者、宿主集成者和插件作者。根目录 [`README.md`](../README.md) 提供项目概览
与快速开始；本目录保存架构、扩展协议、存储和运行期的详细说明。

## 当前指南

| 文档 | 内容 |
|------|------|
| [`design.md`](./design.md) | 总体设计、tower 映射、运行时契约与关键决策 |
| [`tower-agent-architecture.md`](./tower-agent-architecture.md) | 当前 crate 分层、装配方式和演进方向 |
| [`plugins.md`](./plugins.md) | 静态、动态与 JIT 插件的注册、解析、生命周期和 SDK 边界 |
| [`providers.md`](./providers.md) | 内置 Provider、配置发现、Sidecar 与动态 Provider |
| [`mcp.md`](./mcp.md) | MCP client 静态插件、storage 配置和远端工具适配 |
| [`sdk.md`](./sdk.md) | `tower-agent-plugin-sdk` 的 feature、扩展点和脚本能力 |
| [`storage.md`](./storage.md) | Storage 插件选择、单活动后端和停机迁移 |
| [`graceful-shutdown.md`](./graceful-shutdown.md) | Axum、CLI、TUI 与插件的优雅停机 |

## 设计与实现记录

| 文档 | 内容 |
|------|------|
| [`codemode.md`](./codemode.md) | codemode/JIT 的统一定位、解释器路由及两个 Wasm 实现的详细记录 |
| [`roadmap.md`](./roadmap.md) | 尚未完成的能力和后续优先级 |

`codemode.md` 保留了早期 JavaScript 实现的设计与测量记录。开头“当前设计”是观察当前
代码时应首先阅读的部分，后续章节用于追溯实现取舍。

## 历史记录

| 文档 | 内容 |
|------|------|
| [`architecture-review.md`](./architecture-review.md) | 重构前的架构评审快照，仅用于了解演进过程 |

历史文档中的 crate 名称、未决问题和阶段状态不代表当前实现。发生冲突时，以当前指南、
`Cargo.toml` 和源码为准。

## 组件说明

- [`tower-agent-plugin-shell`](../crates/tower-agent-plugin-shell/README.md)：动态 shell
  插件的构建、安装和缺失时的宿主行为。
- [`monty-sandbox`](../wasm/monty-sandbox/README.md)：monty WIT 接口、资源限制和组件重建。
- [`coreutils-wasm`](../wasm/coreutils-wasm/README.md)：codemode 命令层的宿主契约和命令清单。
- [`rquickjs-sandbox`](../wasm/rquickjs-sandbox/README.md)：JavaScript 沙箱接口、资源限制和组件重建。

## 维护约定

- 文件名使用稳定的英文短横线形式，正文使用中文。
- 当前能力写入“当前指南”；尚未完成的事项只写入 `roadmap.md`。
- 历史决策保留原貌，但必须在文首标记历史状态。
- Rust 手写代码的注释使用中文；`wit-bindgen` 生成的 `bindings.rs` 保持工具输出原文。
- 修改 crate 名称、feature 或宿主装配方式时，同步检查根 README、本索引和相关设计文档。
