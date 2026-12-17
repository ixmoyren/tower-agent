# codemode 与 JIT 脚本

`tower-agent` 用同一套脚本基础设施提供两种模式：

- **codemode**：LLM 写一段程序完成一次复杂操作，执行后只把结果带回上下文。
- **JIT**：LLM 写一个小插件并加载进 `PluginRegistry`，在运行期注册工具 / Hook / UI / 状态，
  可热重载。

两者共享语言标识、权限、能力面、解释器目录、脚本存储和 Wasmtime 沙箱，区别在生命周期与
目标：

| 维度 | codemode | JIT |
|---|---|---|
| 入口 | `codemode` 工具（rquickjs）/ codemode SDK 契约 | `jit_write` / `jit_reload` 等作者工具 + `JitHost` |
| 生命周期 | 单次执行，结果返回 agent | 持久插件，注册到 `PluginRegistry`（`PluginKind::Jit`） |
| 产物 | 返回值、stdout、命令流水 | 工具、Hook、UI 贡献、私有状态 |
| 热重载 | 每次重新提交脚本 | `jit_reload` / `ScriptStore` 更新，失败保留旧版本 |

## 1. 解释器与选择

两个解释器都实现 `CodemodeExecutor` 与 `JitRuntime`：

| 解释器 | 语言 | crate | 沙箱组件 |
|---|---|---|---|
| monty | Python 子集 | `tower-agent-plugin-monty` | `wasm/monty-sandbox`（内嵌到该 crate 的 assets） |
| rquickjs | JavaScript | `tower-agent-plugin-rquickjs` | `wasm/rquickjs-sandbox`（内嵌到该 crate 的 assets） |

SDK 通过 `ScriptRuntimeCatalog` / `ScriptRuntimeRouter` 汇总解释器描述、按语言和模式路由。
`ScriptMetadata.language` 可以覆盖宿主默认值。

进程级默认引擎的解析优先级（`codemode::EngineSelection`）：

```text
脚本元数据 language > --codemode-engine（CLI）> codemode.engine（有效配置）> 默认 JavaScript
```

CLI 相关开关：

```text
--codemode                                  显式启用 JavaScript codemode 沙箱
--no-codemode                               关闭全部 codemode 宿主、工具与沙箱
--codemode-engine <monty|js>                设置进程默认引擎
--codemode-session <name>                   使用持久化会话根（默认临时目录，会话即焚）
--codemode-mount <dir>[:<guest>][:ro|rw]    追加挂载（可重复；默认 guest=/work、只读）
--codemode-sessions                         列出持久化会话后退出
--codemode-session-clear <name>             删除持久化会话及产物后退出
--codemode-export [dir]                     导出脚本（默认 <cwd>/.tower-agent/codemode/）
--codemode-import [dir]                     导入脚本（默认按文件 scope）
--codemode-script-scope <user|project>      导出作用域 / 覆盖导入目标作用域
```

`--codemode` 打开时，CLI 的默认挂载布局是：工作区只读挂在 `/work`，会话根可写（guest 的 `/`；
`SessionRoot::Ephemeral` 默认临时目录，或 `Persistent(<config>/tower-agent/codemode/sessions/<name>)`）。
`--mount <dir>[:<guest>][:ro|rw]` 把额外宿主目录挂进工作区 VFS。

## 2. 沙箱与能力面

### 2.1 隔离

- 脚本编译为 `wasm32-wasip2` 组件，由 `tower-agent-sandbox` 的 wasmtime 引擎执行；trap、
  超时、资源超限只影响本次执行，实例不复用或丢弃后重建。
- **rquickjs**：`wasm/rquickjs-sandbox` 内嵌 QuickJS；默认脚本超时 30s、单条命令默认 10s
  （`exec` 的 `timeoutMs` 可覆盖）；JS 堆上限 64 MiB、JS 栈 64 KiB；guest 的 `sandbox.exec`
  运行在专用 worker 线程上。
- **monty**：`wasm/monty-sandbox` 是宿主驱动的 REPL 状态机（`start` + `resume-*`），组件内
  强制单次 feed / turn 超时、递归深度 200、挂起次数 10000；实例池默认 4，预热可后台进行。
- 网络默认不可用；文件系统访问统一落到 `Workspace`（挂载、只读、配额、审计、路径锁生效）。
- `wasm/coreutils-wasm`（uutils multicall，60 个 util）**只作为 WASI VFS 端到端测试夹具**；
  生产命令层只有一份实现：`tower-agent-command` 的 58 个命令，经 `Workspace` 执行。

### 2.2 共享能力面（`CapabilitySurface`）

`tower-agent-plugin-sdk` 的 `codemode` feature 定义引擎无关契约：

- `ScriptLanguage`：`monty` / `javascript`（解析时接受 `js` 别名）。
- `ScriptPermissions`（9 个开关）：`exec`、`fs`、`vfs`、`tools`、`register_tools`、`hooks`、
  `slash_commands`、`ui`、`state`。默认 `allow_all()`；可用 `deny_all()` 或逐项收窄。
- 每个 `CapabilitySurface` 方法先 `authorize(Capability::*)`，未授权返回结构化
  `CapabilityError::Unauthorized`，不会静默忽略。
- `CapabilityError` 区分未授权、未知能力、引擎错误、超时、取消、非法请求等，并可 JSON 序列化
  回传脚本。

宿主函数（具体名称随引擎略有差异，`codemode::prompt` 生成提示词时会列全）：

| 能力 | 作用 |
|---|---|
| `exec` | 运行 `tower-agent-command` 命令，返回 `{code, stdout, stderr}`；只经 `Workspace` 访问文件 |
| `fs` | 会话挂载上的文件读写 / 列目录 / 存在性 / mkdir / rm |
| `vfs` | 按作用域访问 `Workspace`、流式读写、temp/config/data/cache 根与缓存 key |
| `tools` | `tool_call` / `tool_list` |
| `register_tools` | `tool_register` / `tool_unregister` |
| `hooks` | `on("tool_call" \| "tool_result", handler)`：可阻断 / 改写工具调用与结果 |
| `slash_commands` | `register_command(name, handler)` |
| `ui` | `ui_status` / `ui_panel` / `ui_clear` / `ui_tool_render` |
| `state` | `state_get` / `state_set` / `log` |

### 2.3 命令与脚本门面

- JS（rquickjs）的 `commands()` 直接来自 `tower-agent-sandbox::tools::ToolHost` →
  `tower-agent-command` 注册表，提示词、guest 命令表和实际分发同源；JS 侧提供命令函数、
  thenable `Cmd` 链式管道（每段 stdout 作为下一段 stdin，非零退出中断）与 `exec` 逃生口。
- monty 通过 `exec(name, args, opts)` 调用同一个 `tower-agent-command` 命令集；`exec` 是 Python
  内建，prelude 把它绑定到宿主函数 `__codemode_exec`。
- 两个引擎的 `exec` 最终都走 `Host::dispatch` → `CapabilitySurface::exec` →
  `ExecService` → `ToolHost` → `tower-agent-command`，不 spawn 进程，也不投影宿主路径。
- `ExecCapabilitySurface::exec` 目前拒绝 `cwd`（`ExecOptions.cwd` 保留在契约里，返回
  `InvalidRequest`）；命令的当前目录使用会话工作区根。

### 2.4 提示词生成

`PromptBuilder` / `PromptOptions` 根据实际授予的权限、挂载、命令集与限额生成模型可见文本
（`PromptDocument { tool_description, instructions }`）：

- 只列出已授权的 host function；
- `exec` 的命令清单来自 `tower_agent_command::builtin_names()`；
- 挂载来自宿主布局（CLI 默认 `/work` 只读、`/output` 可写）；
- 默认限制：单次超时 30s、内存 128 MiB、无网络；
- 两种语言只改变语法示例段，能力表同源。
- 已落地的快照测试位于 `crates/tower-agent-plugin-sdk/tests/snapshots/`。

## 3. JIT 插件与脚本存储

- `tower-agent-plugin-sdk` 的 `jit` feature 提供 `JitRuntime`、`JitRegistry`、`JitHost`、
  `ScriptRuntimeRouter` 与作者工具；`codemode` 与 `jit` 的公共契约都在 plugin-sdk。
- 作者工具（由受 `protected` 保护的 JIT 地基插件注册）：

| 工具 | 作用 |
|---|---|
| `jit_write` | 创建 / 写入脚本并加载；支持 `language`、`enabled`、`scope`、`permissions`、`requires` |
| `jit_reload` | 热重载已加载脚本；校验通过才替换，失败保留旧版本 |
| `jit_list` | 列出当前项目有效脚本（项目覆盖用户）及启用/加载状态 |
| `jit_remove` | 从指定作用域删除脚本并卸载 |
| `jit_persist` | 确保脚本以启用状态保存到 `ScriptStore` |
| `jit_discard` | 从当前项目删除脚本记录并卸载 |

- 脚本记录 `ScriptRecord` 包含名称、语言、作用域、源码、权限、enabled、元数据（含 `requires`）、
  源码哈希与时间戳。`ScriptStore` 建立在通用 `Storage` 之上，命名空间为
  `codemode.scripts.user` / `codemode.scripts.project.<id>`。
- CLI 的 JIT 脚本使用 `VfsScriptStore`，落点在工作区 VFS 的 `.tower-agent/config/scripts`
  （namespace 目录 + 十六进制 key 的 JSON 文件）；启动时加载 `enabled=true` 的项目脚本，项目同名
  覆盖用户脚本。脚本变更后 `flush`，保证紧接着的列表读取能看到新状态。
- CLI 导出 / 导入格式是每脚本一个 `<安全名>-<哈希>.codemode` 文件：头部是 JSON 元数据
  （含 `version: 1`、`language`、`scope`、`permissions`、`source_hash` 等），分隔线后是源码。
  导入校验版本与源码哈希，按「同名同作用域覆盖」执行；导出会清理目标目录中已不存在的
  `.codemode` 文件，不触碰其他扩展名。
- `JitHost` 负责持久化、作者工具、把 JIT 插件注册进 `PluginRegistry`（`PluginKind::Jit`，
  受 `protected` 规则约束）、预热与停机；`JitScriptOptions.permissions` 默认
  `ScriptPermissions::default()`（全开），需要收窄时必须显式传入。
- 语言路由：已加载的 JIT 插件绑定其解释器，不能在另一解释器上重载；同名脚本依赖 / 提供
  能力由通用插件注册表做解析和遮蔽检查。

## 4. 当前限制

- 脚本 hook 事件目前只有 `tool_call` / `tool_result` 两个；其余 runtime 事件仍是纯通知，
  不能由脚本 transform / block（详见 [`extension-limits.md`](./extension-limits.md)）。
- `slash_commands` 与部分 UI 能力在能力面中有定义，交互式前端接入仍按
  [`roadmap.md`](./roadmap.md) 推进。
- monty / JS 的 `exec` 不解析 shell 语法，也不支持 guest 内并发命令；组合逻辑写在脚本语言里。
- 沙箱默认无网络；脚本不能直接访问宿主路径，只能看到挂载的虚拟路径。
- `wasm/coreutils-wasm` 与宿主命令层不是同一实现：前者仅用于 `tower-agent-sandbox` 的 WASI
  VFS 端到端测试，新增命令请改 `tower-agent-command` 并补 `--list-tools` / 提示词快照测试。
