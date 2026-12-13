# 扩展边界：JIT 插件与动态插件能改多少 agent 的能力

> 状态：当前实现（2026-12）。本文回答一个具体问题：**一个 JIT 插件或动态插件，到底能改 agent 的什么、不能改什么**，
> 以及每条边界的**执行点**在代码哪里。
> 关联：[`plugins.md`](./plugins.md)（插件体系与解析规则）、[`sdk.md`](./sdk.md)（作者 API 与能力面）、
> [`codemode.md`](./codemode.md)（脚本运行时）。

## 1. 一句话结论

两种插件都只能给 agent **加能力**（工具 / Hook / UI / 状态 / 命令 / VFS / Provider），
**几乎改不了 agent 的决策结构**（系统提示词、模型与 Provider 路由、上下文压缩、会话存储、工具调度、事件语义）。

差别不在"权限大小"，而在**形态**：

- **动态插件** = 进程内的 Rust 代码：能注册 **工具 + Provider**，但 ABI 只给了「工具回调 + 宿主函数调用」两个口子；
- **JIT 插件** = wasmtime 里的脚本：能力面更窄（无 Provider、无中间件层），但**能注册 Hook**、能运行期热更、崩溃不波及宿主。

## 2. 两条扩展面

| | JIT 插件 | 动态插件 |
|---|---|---|
| 载体 | monty / rquickjs 脚本，宿主生成组件 | `cdylib`，`libloading` 加载 |
| 入口 | `jit_write` → `ScriptStore` → `JitHost` → `PluginRegistry`（`PluginKind::Jit`） | `__tpa_plugin_entry` → `PluginVTable`（`PluginKind::Dynamic`） |
| 注册什么 | 工具、Hook、UI、状态 | 工具、Provider |
| 怎么调宿主 | 脚本函数 → 宿主函数表（`Host::dispatch`） | `HostDispatch` → 同一张宿主函数表 |
| 隔离 | wasmtime（内存 / epoch / stdio 上限），trap 只毁一次 `Store` | 进程内受信代码（能崩宿主） |

两者**共用同一个 `PluginRegistry`**，因此覆盖优先级、能力级覆盖、依赖图、版本收敛、遮蔽记录、停机语义对三者一致
（`crates/tower-agent-plugin/src/registry.rs`）。

## 3. 能力矩阵

| 能力 | JIT（monty / rquickjs 脚本） | 动态（cdylib） | 执行点 |
|---|---|---|---|
| 新增模型可见工具 | ✅ `tool_register(name, fn, desc, params)` → `tool.<name>` | ✅ manifest `provides: tool.x` + `tool_descriptors` + `AbiToolCall` | `plugin-host/src/host.rs` 的 `dispatch`；`plugin/src/static_plugin.rs:64` |
| 顶替同名内置工具 | ✅ 同名 JIT 优先于 static（`read`/`grep`/`ls`/… 都能被顶替） | ✅ 同名 dynamic 优先于 static | `plugin/src/model.rs:21`（`Static=0 < Dynamic=1 < Jit=2`），`registry.rs` 的 `provider_rank` |
| 顶替 `protected` 插件（`codemode`、`jit_*` 地基） | ❌ 注册期即拒绝 | ❌ 同 | `registry.rs:248` `ensure_not_protected`；`registry.rs` 的 `select_providers`（受保护能力只认受保护实现） |
| 拦 / 改工具调用 | ✅ `on("tool_call")`：`false` / 字符串 / `{action:"block"}` → 阻断；`{arguments:…}` → 改写参数 | ❌ `on` / `register_hook` 对动态插件静默忽略 | `cli/src/session.rs:446`；`runtime/src/agent_loop.rs:954` |
| 改工具结果 | ✅ `on("tool_result")`：字符串 / `{text, is_error}` 替换 | ❌ 同 | `cli/src/session.rs:447` |
| 其他事件（消息 / 回合 / 压缩 / 恢复…） | ❌ 只有 `tool_call` / `tool_result` 两个脚本事件 | ❌ ABI 无注册入口 | `sdk/src/codemode/hook.rs:18` |
| agent 级 / 工具级中间件（tower `Layer`） | ❌ | ❌ | 只有 Rust 静态插件：`static_plugin.rs:87`、`:92` |
| 纯通知事件处理器 | ❌ | ❌ | 只有 Rust 静态插件：`static_plugin.rs:97` |
| UI 贡献 | ✅ `ui_status` / `ui_panel` / `ui_clear` / `ui_tool_render` | ✅ 经宿主函数表（`Capability::Ui`） | `host.rs` 的 `ui_*` 分支 |
| 私有状态 / 日志 | ✅ `state_get` / `state_set` / `log` | ✅ 同 | `host.rs` 的 `state_*` / `log` 分支 |
| 跑命令 / 调其他工具 | ✅ `exec` / `tool_call` / `tool_list` | ✅ 同 | `host.rs:536` 的 `dispatch`，`exec` 分支在 `host.rs:538` |
| 访问 VFS（插件作用域） | ✅ `vfs_*`（默认只读） | ✅ 同 | `host.rs` 的 `vfs_*` 分支 |
| 注册 Provider（新增模型来源） | ❌ | ✅（`provider` + `dynamic` feature 的 `DynamicProviderPlugin`） | `sdk/src/provider/`、`plugin/src/static_plugin.rs:105`（extension slot） |
| 热更 | ✅ `jit_reload` / `jit_persist` / `jit_discard`（运行期） | ◐ 加载期登记，覆盖/卸载走注册表生命周期 | `sdk/src/jit.rs` |
| 改系统提示词 | ❌ | ❌ | 装配期一次成型（`cli/src/session.rs` 的 `system_prompt`） |
| 改模型 / Provider 选择与路由 | ❌ | ❌（只能新增 Provider，不能改选择逻辑） | `provider` 层不在注册表解析范围 |
| 改压缩 / 记忆 / 会话存储 | ❌ | ❌ | `runtime/src/compaction.rs`、`storage` 层 |
| 改工具调度（并行度、顺序、超时） | ❌ | ❌ | `runtime/src/agent_loop.rs` |

## 4. 三道硬约束

### 4.1 注册表解析

- 形态优先级：`static(0) < dynamic(1) < JIT(2)`，排序在后者胜出（`plugin/src/model.rs:21`）。
- 能力级覆盖 `CapabilityOverride` 更细：只改被点名的 `tool.x`，其余仍走插件级规则（`registry.rs` 的 `select_providers`）。
- `protected` 组**永不被遮蔽**：注册同名直接报错（`ensure_not_protected`），解析时受保护能力只在受保护实现里选。
  当前带 `protected` 的是 `codemode`（`plugin-rquickjs/src/plugin.rs:84`）与 JIT 地基插件（`plugin-monty/src/lib.rs:581`）。
  **注意：内置工具（`read`/`grep`/…）没有 `protected`，因此可以被 JIT 或动态插件同名顶替。**

### 4.2 权限

- **脚本侧是硬边界**：9 个开关（`ScriptPermissions`：`exec` / `fs` / `vfs` / `tools` / `register_tools` /
  `hooks` / `slash_commands` / `ui` / `state`），每个宿主函数入口 `authorize(Capability::*)`（`host.rs:472`）。
  **注意默认是「全开」**：`JitScriptOptions.permissions` 缺省为 `ScriptPermissions::default()`
  （= `allow_all`，`sdk/src/jit.rs:223`）。要收窄必须显式传 `jit_write` 的 `permissions`。
- **动态插件在宿主函数层默认全权**：`Host::permissions(name)` 没有记录时返回
  `ScriptPermissions::default()`（= `allow_all`，`host.rs:446`），目前只有 monty 会为脚本 `set_permissions`。
  manifest 的 `requires` 是 **SDK 中介层（`HostApi` / `PluginAccess`）的协作约束**，不是 ABI 硬校验 ——
  绕过 `HostApi` 直接 `HostDispatch` 的插件不会被拦。
- 两条路径最终都过 `PermissionPolicy`（可接审批提示），且实际文件范围仍由挂载表决定。

### 4.3 隔离

- JIT：wasmtime 内存上限 + epoch 超时 + stdio 上限；trap / 超时只丢弃那一次 `Store`。
- 动态：进程内 `dlopen`，与宿主同权限 —— 能做任何 Rust 能做的事（自己 `std::fs`、自己开 socket、崩掉进程）。
  **这是两者最重要的不对称：JIT 更安全但更受限，动态更自由但更危险。**
  也就是说，动态插件的边界**只对遵守协议的实现有效**：安全承诺来自「它是你安装的代码」，不来自 ABI。

## 5. 改不了的部分，以及为什么

| 改不了 | 原因 | 位置 |
|---|---|---|
| 系统提示词 | 装配期由「工具清单 + 解释器目录 + 能力说明书」拼好，之后不再变 | `cli/src/session.rs` 的 `system_prompt` |
| 模型 / Provider 选择与路由 | Provider 注册只是「多一个候选」，选择逻辑在 CLI / provider 栈 | `tower-agent-cli::provider` |
| 压缩策略、记忆 | 运行时内部实现，没有插件注入点 | `runtime/src/compaction.rs` |
| 工具调度（并行度、顺序、超时） | `agent_loop` 内部策略 | `runtime/src/agent_loop.rs` |
| 事件语义 | 当前事件是纯通知，不可 transform / block；注册入口仅 Rust 静态插件可用 | `plugin/src/static_plugin.rs:97` |
| 会话 / 历史存储 | `storage` 层契约，插件只能通过 storage 能力读写自己的命名空间 | `tower-agent-storage` |

一句话：**这些都在「装配结果」里，插件拿不到注入点。** 判断标准是——你要改的是「agent 手上有哪些工具」，
还是「agent 怎么思考、用哪个模型、怎么管上下文」？前者基本开放（除 `protected`），后者几乎全闭。

## 6. 确实要改决策结构时的四条路

1. **写 Rust 静态插件**：用 `register_agent_layer` / `register_tool_layer` / `register_event_handler`
   （`plugin/src/static_plugin.rs:87`、`:92`、`:97`），可以包住整条 `AgentService` / 工具服务。
2. **改宿主装配**：提示词、模型选择、压缩参数都在 `cli/src/session.rs` / `tower-agent/src/assembly.rs`，
   属于宿主职责，不是插件能力。
3. **新增 SDK 扩展点**：例如「运行时事件面」（可 transform / block 的事件），需要先扩 `AgentEvent`
   与注册协议，再向 JIT 暴露（当前只在 roadmap 里）。
4. **Provider 插件**：想换模型来源就注册 Provider（动态插件已支持），而不是改路由。

## 7. 自检清单（确认边界没被绕过）

- 新增插件时：`provides` 是否只声明了真实能力？`requires` 是否最小？
- 是否与 `protected` 名字冲突（注册会被拒）？
- JIT 脚本是否显式收窄 `permissions`？**默认 `allow_all`**，不传就等于把 `exec` / `fs` / `vfs` / `tools` 全打开。
- 动态插件是否经由 `HostApi` 中介调用（而不是自己开文件/网络）？——**它有能力绕**，
  那样审计与配额就失效了；这是「约定」而非「强制」，所以动态插件必须按受信代码对待。
- 若插件改写了工具参数/结果，确认 `on("tool_call")` / `on("tool_result")` 的返回值形状符合
  `cli/src/session.rs` 的约定（`false` / 字符串 / `{action:"block"}` / `{arguments}` / `{text,is_error}`）。
