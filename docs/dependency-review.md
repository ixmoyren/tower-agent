# tower-agent crate 依赖关系审查

审查时间：2026-11。数据来源：`cargo metadata --no-deps` 的 normal / optional / dev 依赖，以及 `cargo tree`。

## 1. 结论

- 21 个 crate 构成一个**无环 DAG**；
- 基础设施叶子是 `tower-agent-provider`、`tower-agent-vfs`、`tower-agent-protocol`；
- `tower-agent-core`、`tower-agent-storage`、`tower-agent-sandbox` 是最低层业务原语；
- `tower-agent-runtime` 是 agent 执行核心；
- `tower-agent-plugin` 是插件注册/生命周期核心；
- `tower-agent-plugin-sdk` 是插件作者面，`tower-agent-plugin-host` 是宿主聚合；
- `tower-agent` 是 facade + assembly，`tower-agent-cli`/`tui` 是应用层。

没有发现循环依赖。主要问题不是“环”，而是**feature 粒度与重复依赖**。

## 2. 分层

```text
L0   provider      vfs      protocol
       │            │
L1   core ────── storage    sandbox
       │            │          │
L2   runtime ───────┘          │
       │                       │
L3   plugin                    │
       │                       │
L4   plugin-sdk ◀──────────────┘   (可选 sandbox/vfs/storage/core/provider)
       │
L5   plugin-host   plugin-tools   plugin-providers   plugin-ui
     plugin-mcp    plugin-turso
       │
L6   plugin-shell  plugin-monty  plugin-rquickjs   tui
       │
L7   tower-agent (facade + assembly)
       │
L8   tower-agent-cli
```

## 3. 直接依赖（normal，省略外部 crate）

| crate | 内部依赖 |
|---|---|
| `tower-agent-provider` | — |
| `tower-agent-vfs` | — |
| `tower-agent-protocol` | — |
| `tower-agent-core` | provider |
| `tower-agent-storage` | core |
| `tower-agent-sandbox` | vfs |
| `tower-agent-runtime` | core, provider |
| `tower-agent-plugin` | runtime |
| `tower-agent-plugin-sdk` | plugin, runtime；可选 core/provider/sandbox/storage/vfs |
| `tower-agent-plugin-host` | core, plugin(dynamic), sdk(jit/vfs), provider, runtime |
| `tower-agent-plugin-tools` | sdk(vfs), provider, runtime |
| `tower-agent-plugin-providers` | sdk(provider), provider |
| `tower-agent-plugin-ui` | core, sdk, provider, runtime |
| `tower-agent-plugin-mcp` | sdk(storage), provider, runtime |
| `tower-agent-plugin-turso` | sdk(storage/vfs) |
| `tower-agent-plugin-shell` | sdk(dynamic/vfs), plugin-tools, provider, runtime |
| `tower-agent-plugin-monty` | core, plugin-host, sdk(jit/vfs), provider, runtime, sandbox |
| `tower-agent-plugin-rquickjs` | core, plugin-host, sdk(jit/vfs), provider, sandbox |
| `tower-agent-tui` | plugin-ui |
| `tower-agent` | core, plugin, plugin-host, plugin-providers, sdk(provider), plugin-tools, provider, runtime, sandbox, vfs；可选 mcp/monty/rquickjs/turso/ui/protocol |
| `tower-agent-cli` | tower-agent + core, plugin, plugin-host, sdk, plugin-turso, plugin-ui, provider, runtime, tui, vfs；可选 monty/rquickjs |

## 4. 扇入（被多少 crate 直接依赖）

| crate | 扇入 |
|---|---:|
| `tower-agent-provider` | 12 |
| `tower-agent-plugin-sdk` | 11 |
| `tower-agent-runtime` | 10 |
| `tower-agent-core` | 8 |
| `tower-agent-plugin` | 4 |
| `tower-agent-plugin-host` | 4 |
| `tower-agent-sandbox` | 3 |
| `tower-agent-vfs` | 3 |

高扇入本身不是问题：provider/runtime/core 是契约层。需要关注的是 **SDK 和 host 把大量实现耦合进每个插件**。

## 5. 发现

### F1（高）`tower-agent-plugin-host` 没有 feature 粒度

`plugin-host` 的依赖固定为：

```toml
tower-agent-plugin = { features = ["dynamic"] }
tower-agent-plugin-sdk = { features = ["jit", "vfs"] }
```

即使嵌入方只需要 VFS 能力或只加载静态插件，也会拉入：

- 动态插件 ABI / `dlopen`；
- SDK `jit` → `codemode` → `wasmtime`；
- 所有 JIT/codemode 存储依赖。

建议：

```toml
[features]
default = []
dynamic = ["tower-agent-plugin/dynamic"]
jit = ["tower-agent-plugin-sdk/jit"]
vfs = ["tower-agent-plugin-sdk/vfs"]
```

并把 `tower-agent` 对应 feature 向下传递。

### F2（高）facade 的 `plugin-sdk = []` 是空 feature

`tower-agent` 里：

```toml
plugin-sdk = []
tower-agent-plugin-sdk = { workspace = true, features = ["provider"] }
```

SDK 已经是非可选依赖，空 feature 容易误导为“可选能力”。建议删除，或把 SDK 改成 optional 并由 `plugin-sdk` 开启。

同时 `tower-agent` 默认 feature 打开全部解释器/存储，嵌入方必须显式 `default-features = false` 才能裁剪；文档应明确。

### F3（中）CLI 重复依赖 facade 已依赖的 crate

`tower-agent-cli` 同时依赖：

- `tower-agent`；
- `core`、`plugin`、`plugin-host`、`sdk`、`provider`、`runtime`、`vfs`、`plugin-turso`、`plugin-ui`、`tui`。

这会造成：

- 依赖声明漂移（facade 改 feature 后 CLI 不一定同步）；
- 编译图重复；
- 版本/feature 不一致难以发现。

建议 CLI 只依赖 `tower-agent` + `tower-agent-tui` + `tower-agent-protocol`，其余通过 facade re-export 或 facade features 使用。

### F4（中）`plugin-shell` 仅为 `truncate` 依赖 `plugin-tools`

shell 使用 `tower_agent_plugin_tools::truncate` 做输出截断。这让“shell 插件”依赖“内置工具插件”，层次倒置。

建议把 `truncate` 移到 `tower-agent-plugin-sdk`（或 `tower-agent-core` 的文本工具模块），shell 只依赖 SDK。

### F5（中）monty/rquickjs 依赖 `plugin-host`

两个解释器依赖 `tower-agent-plugin-host::Host`，而 host 不依赖它们（无环）。这是“引擎实现依赖宿主聚合”的方向：

- 单独使用 monty/rquickjs 必须拉入完整 Host；
- Host 的 feature 变化会波及所有引擎。

可以接受，但应明确：**它们不是纯插件，而是宿主侧运行时**；如果希望独立复用，需要把 `HostApi`/`HostCall` 抽到 SDK，引擎只依赖 SDK。

### F6（低）`plugin-monty` 的 dev 依赖重复

`tower-agent-plugin-host` 同时出现在 `[dependencies]` 和 `[dev-dependencies]`，dev 区可删。

### F7（低）TUI 的依赖面偏大

`tower-agent-tui` 生产依赖 `plugin-ui`，而 `plugin-ui` 依赖 SDK → runtime/provider。TUI 本身只做渲染，若追求最小化，可把 UI 模型/命令类型下沉到 `core`，TUI 只依赖 core + tui 库。

## 6. 建议优先级

**P1**

1. 给 `plugin-host` 加 `dynamic` / `jit` / `vfs` feature，并让 `tower-agent` 传递；
2. 删除 facade 的空 `plugin-sdk` feature，或真正把 SDK 设为 optional；
3. 文档明确 `tower-agent` 默认拉全量插件，库嵌入应使用 `default-features = false`。

**P2**

4. CLI 去掉与 facade 重复的直接依赖；
5. 把 `truncate` 从 plugin-tools 下沉到 SDK，解除 shell → tools；
6. 删除 monty 的重复 dev 依赖。

**P3**

7. 评估把 `HostApi`/`HostCall` 抽到 SDK，降低引擎对 host 的耦合；
8. 把 UI 模型下沉到 core，缩小 TUI 依赖面；
9. CI 增加依赖方向检查（禁止插件反向依赖 `tower-agent`/CLI，禁止 VFS 反向依赖 sandbox/plugin）。

## 7. 复现命令

```bash
cargo metadata --no-deps --format-version 1
cargo tree -p tower-agent --edges normal
cargo tree -p tower-agent-cli --edges normal
```

## 8. 整改进度

已完成：

- P1.2：删除 facade 空 `plugin-sdk` feature；SDK 通过 `storage-turso` / `codemode` / `jit` 条件再导出；
- P1.3：README 增加 `default-features = false` 说明（见“库嵌入”段落）；
- P2.4：CLI 只直接依赖 `tower-agent`、`tower-agent-tui`、测试用 providers；`storage-turso`/`ui`/`dynamic` 通过 facade feature 转发；
- P2.5：`truncate` 下沉到 `tower-agent-plugin-sdk`，shell 不再依赖 plugin-tools；
- P2.6：删除 monty 重复 dev 依赖；
- P3.9：新增 `scripts/check-deps.py` 与 CI 依赖方向检查。

仍待做：

- P1.1（部分）：`plugin-host` 已拆出 `dynamic` feature（`default-features = false` 可去掉动态库加载）；`jit`/`vfs` 仍与 HostCall/codemode 能力面耦合，尚未拆分；
- P3.7：把 `HostApi`/`HostCall` 抽到 SDK，降低引擎对 host 的耦合；
- P3.8：把 UI 模型下沉到 core，缩小 TUI 依赖面。
