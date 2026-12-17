# 未完成事项（Roadmap）

| 项目 | 值 |
|------|-----|
| 状态 | 更新于 2026-12；**本文档是"还没做"的单一入口**，完成后移入对应设计文档 |
| 关联 | [`design.md`](./design.md)、[`plugins.md`](./plugins.md)、[`codemode.md`](./codemode.md)、[`sdk.md`](./sdk.md) |

图例：✅ 已完成（留痕） · ◐ 部分完成 · ❌ 未开始；**优先级** P0 阻塞后续 / P1 影响体验 / P2 锦上添花。

---

## 1. codemode / JIT 与扩展点

✅ 已完成：统一 `codemode` 能力层（`ScriptLanguage` / `ScriptPermissions` / `CapabilitySurface` /
`CapabilityError`）；`PromptBuilder` 与 `EngineSelection` 三级优先级；feature 收敛为
`codemode` + `jit` + `monty` + `rquickjs`；`ScriptStore` 与 CLI 导出/导入；扩展点 v0
（工具注册 + `tool_call`/`tool_result` Hook）；`PermissionPolicy` 与无人值守默认拒绝；
两个解释器 `exec` 都走 `tower-agent-command` + `Workspace`。

- ◐ **能力面补齐**：`exec` / `fs` / `vfs` / `tools` / `register_tools` / `hooks` / `state` / `ui`
  已在两引擎打通；`slash_commands` 只有能力定义与提示词，交互式命令注册表接线待补。 **P1**
- ❌ **脚本内高级 UI**：确认框 / 输入框 / 渲染器注册（当前只有 `ui_status` / `ui_panel` /
  `ui_clear` / `ui_tool_render`）。 **P1**
- ❌ **runtime 事件面**：现在 10 个 `AgentEvent`、纯通知；脚本 Hook 仅 `tool_call` /
  `tool_result`。见 [`extension-limits.md`](./extension-limits.md)。 **P0（限制"脚本改行为"）**
- ❌ **JIT 依赖 / 跨形态能力调用补齐**：能力中介在 `HostApi` 已落地，但“非工具能力”（例如跨插件
  读取 storage）还没有统一调用路径。 **P2**

## 2. 上下文管理（compaction 剩余项）

✅ 已完成：核心压缩器（阈值自动 / 手动 / 溢出与长度恢复）、`CompactionHook`（before / after /
failed）、持久化与续接恢复、CLI 配置项读取。

- ❌ **分支摘要**（pi 的 branch summarization）：`/tree` 离开分支时把旧分支总结后注入新分支。
  **依赖 §3 的会话树**。 **P1**
- ❌ **真实 token 用量**：`tokens_before` 仍是字符数估算；应优先使用 provider usage。 **P1**
- ❌ **压缩钩子接入插件体系**：目前是 `tower-agent-runtime::CompactionHook`，尚未暴露到 SDK/脚本。 **P1**
- ◐ **压缩条目语义**：压缩状态存在 `session.metadata.compaction`，不进入 transcript；导出/回放
  看不到“何时压缩过”。 **P2**
- ❌ **扩展钩子字段对齐**：`BeforeCompact` 缺少分支 / 重试等上下文。 **P2**

## 3. 会话

✅ 已完成：transcript 持久化（`HistoryStore`）、按项目归属（`metadata.cwd`）、
`--continue` / `--session <id>` / `--no-session`、`/new` 开新会话、`/session` 显示 id、
压缩状态随会话持久化。

- ❌ **会话树**：当前消息是线性存储，不支持分支；这是 `/tree`、`/fork`、`/clone`、分支摘要的
  共同前置。 **P1**
- ❌ **`/resume`**（会话选择器：搜索 / 重命名 / 删除 / 排序）。 **P1**
- ❌ **`/export` / `/import` / `/share`**（会话导出 / 导入 / 分享）。 **P2**
- ❌ **`/name`**（会话重命名）：`SessionRecord.title` 已存在，缺命令入口。 **P2**
- ❌ **`/fork` / `/clone`**（依赖会话树）。 **P2**
- ◐ **会话删除**：storage 有 `delete_session`（连历史一起删），CLI 无入口。 **P2**
- ❌ **每项目独立会话目录**：目前靠 `metadata.cwd` 过滤，导出/清理按项目不方便。 **P2**

## 4. 扩展与协议

✅ 已完成：静态 / 动态 / JIT 三种插件形态、能力注册表（依赖 / 版本 / 覆盖 / `protected`）、
生命周期与热更、权限提示、`HostApi` 中介调用、内置工具插件化、MCP client（stdio / Streamable
HTTP）、插件与 CLI/TUI 优雅停机。

- ◐ **扩展点补齐**：tool / hook / Provider / MCP client 已落地；快捷键、virtual model、
  会话控制、资源发现等仍按 [`sdk.md`](./sdk.md) §3 推进。 **P1**
- ❌ **MCP server**：作为后续宿主/门面适配层实现，不进入 agent runtime。 **P2**
- ❌ **axum / tonic 适配**：独立宿主 crate，复用 `AgentPool` 与 `assembly`。 **P1**

## 5. 存储

✅ 已完成：通用命名空间键值存储（单值/批量、前缀查询、Merge Patch、快照迁移、搜索）；`ConfigStore`
（user / project 作用域 + 解析优先级）、`ProviderStore`、`SessionStore`、`HistoryStore`、
`MemoryStore`；Turso 默认后端（写队列、`flush`、`memory` 中文 FTS）；多 backend 选择、迁移与停用；
JIT 脚本的 VFS `ScriptStore`。

- ❌ **配置导出 / 导入（JSON）**：便于人工编辑 / 提交 / 迁移。 **P2**
- ◐ **迁移**：明确不做向后兼容，schema 改动直接重建库。 **——**

## 6. Provider

✅ 已完成：anthropic / openai（兼容）/ openai-responses / google / deepseek；`Models` 路由 +
目录刷新；认证 / 重试 / 超时 / 观测层；OpenAI 兼容配置、sidecar 与动态 Provider；模型
`ModelCost` / 分层计费类型已在协议层与 provider 内参与 usage 成本计算。

- ❌ bedrock-converse（需要 SigV4 与事件流签名）、vertex、mistral-conversations、pi-messages、
  cloudflare。 **P2**
- ❌ **完整价格目录**：内置 `model_for` 的 context/max_tokens 与计价仍是占位元数据。 **P2**

## 7. 工具与沙箱

✅ 已完成：7 个静态内置工具（`read` / `edit` / `write` / `grep` / `find` / `ls` / `command`），
动态 shell 插件 `tower-agent-plugin-shell`（bashkit + Workspace VFS）；
`tower-agent-command` **58 个命令**（`cat` / `grep` / `sed` / `find` / `ls` / `cp` / `base64` /
校验和 / 文本处理等）；monty / rquickjs 两个 wasmtime 沙箱；`wasm/coreutils-wasm` 仅保留为
WASI VFS 端到端测试夹具。

- ◐ **命令面缺口**：`tower-agent-command` 仍缺 `awk` / `xargs` / `diff` / `tar` 等重活；需要时按
  「一个 `impl Command` + 注册 + 测试」补充。 **P1**
- ❌ **沙箱网络能力**（当前无网络，符合默认安全）。 **——**
- ❌ **沙箱文件系统 overlay / 快照**：当前 JS/monty 已统一走 `Workspace`，但没有 overlay 与快照/回滚。 **P2**
- ❌ **Windows 跨进程锁**：VFS 本地后端只有 Unix `flock`。 **P2**

## 8. 工程与文档

- ❌ **ratatui 依赖**：根 `Cargo.toml` 的 `[patch.crates-io]` 把 `ratatui-core` /
  `ratatui-widgets` / `ratatui-termina` 重定向到 git 仍是临时手段；正解是让
  `ixmoyren/ratatui-textarea` 依赖同一份 git ratatui 后删除 patch。 **P1**
- ✅ **文档整理**：索引 `docs/overview.md` 已收拢为当前指南；已删除历史评审/评估快照，根 README、
  可观测性、codemode 与 crate 说明已同步当前实现。
- ◐ **CI**：`.github/workflows/ci.yml` 已运行 `cargo xtask check-deps`、Linux workspace 测试与
  Windows `cargo check`；尚未覆盖 `fmt`、`clippy`、observability feature 组合与文档检查。 **P2**
- ❌ **压测 / 长会话**：compaction 与 transcript 的边界（几千轮之后）没有基准。 **P2**
- ❌ **模块独立部署 / IPC 演进**：模块拆分、tonic/gRPC、xDS proxyless 服务发现与运行期切换决策已整理到 [`module-deployment.md`](./module-deployment.md)；当前**暂缓**，等 axum / 云端宿主和 CLI 完善后再启动。 **P2**

---

## 9. 建议顺序

| 顺序 | 事项 | 理由 |
|------|------|------|
| 1 | runtime 事件面补齐（§4）+ SDK 扩展点 | 没有它，“脚本改行为”无从谈起 |
| 2 | 会话树 → `/resume` → 分支摘要 | 一串强依赖，做完才能补齐会话体验 |
| 3 | 压缩真实 token 用量与钩子插件化 | 提升长会话质量 |
| 4 | axum / tonic 宿主适配与 CI 增强 | 面向服务端落地 |
