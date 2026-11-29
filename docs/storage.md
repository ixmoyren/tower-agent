# 存储能力与切换

`tower-agent` 通过 `tower-agent-plugin-sdk` 的 `storage` feature 提供一套**通用
命名空间键值存储**。后端（默认 `tower-agent-plugin-turso`）只保存
`(namespace, key) -> JSON value`，除 `memory` 的中文检索索引外不感知配置、会话、
脚本等具体业务；业务域由 SDK 在各自声明的命名空间之上适配。

运行时同一时间只能有一个活动后端；所有数据都从该后端读取并写入该后端。

## 通用能力

插件先声明自己的命名空间，再做单值 / 批量读写、查询、更新与删除：

```rust
use tower_agent_plugin_sdk::storage::{Namespace, Storage, StorageEntry};
use serde_json::json;

let namespace = Namespace::new("my-plugin.state")?;
storage.put(&namespace, "counter", json!(1)).await?;
let entry = storage.get(&namespace, "counter").await?;

storage.put_many(
    &namespace,
    vec![
        StorageEntry::new("a", json!({ "enabled": true })),
        StorageEntry::new("b", json!([1, 2, 3])),
    ],
).await?;
let rows = storage.list(&namespace, Some("a")).await?; // 按前缀查询
storage.update(&namespace, "a", json!({ "note": "hi" })).await?; // JSON Merge Patch
storage.delete(&namespace, "a").await?;
```

命名空间是隔离边界：同一个 key 在不同命名空间里互不影响。名称由点分隔的稳定标识
组成（`[a-z0-9._~%-]`），写入持久化后不应再改。插件的典型命名空间是自己名字下的
一个数据域，例如 `my-plugin.state`。

`Storage` 的全部操作：

| 操作 | 说明 |
|------|------|
| `get` / `get_many` | 读取单值 / 批量读取（顺序与 keys 一致） |
| `put` / `put_many` | 写入或覆盖单值 / 一批值 |
| `update` / `update_many` | 对已存在的值应用 JSON Merge Patch；缺失返回 `NotFound` |
| `delete` / `delete_many` | 删除单值 / 批量删除（不存在视为成功） |
| `list` / `list_keys` | 按 key 排序列出值 / key，可带前缀过滤 |
| `search` | 在命名空间内做关键词 / 全文检索；默认子串匹配，后端可覆盖为 FTS |
| `list_namespaces` | 列出当前非空的命名空间 |
| `contains` | key 是否存在 |
| `clear_namespace` / `clear_all` | 清空一个命名空间 / 全部数据 |
| `export_snapshot` / `import_snapshot` | 完整快照导出 / 导入 |
| `flush` | 等待后端已接受的写入全部落盘 |

后端只需实现六个基础方法：`get`、`put`、`delete`、`list`、`list_namespaces`、
`flush`。批量、更新、检索、快照与清理都有默认实现，后端可按需覆盖（例如把
`put_many` 实现为事务，或让 `search` 走全文索引）。

默认 `search` 是子串匹配；Turso 对 `memory` 命名空间额外维护 FTS 索引
（`entry_search.body`，`USING fts … WITH (tokenizer = 'jieba')`），因此记忆召回
不会退化成全表扫描。中文分词由 Turso 内建的 `jieba` 分词器在索引与查询两侧统一
完成，插件本身不做分词。其他命名空间不建索引，避免把凭据等敏感值写进检索表。
### Turso 与 VFS

`tower-agent-plugin-turso` 的数据库文件不再通过 `tokio::fs` 直接读写。Turso
的同步 `IO`/`File` 接口由 `vfs::TursoVfs` 桥接到 `tower-agent-vfs::Workspace`：

```rust
let storage = TursoStorage::open_in_workspace(
    scoped_workspace,           // tower_agent_plugin_sdk::vfs::ScopedWorkspace
    VfsPath::parse("/data")?,
    "storage.db",
).await?;
```

- 数据库、WAL、journal 全部落在 VFS 路径下；
- `Workspace` 的挂载、只读、配额、审计、锁对数据库文件同样生效；
- `TursoStorage::open(host_path)` 保留兼容：它只把父目录准备成 Workspace，
  文件 I/O 仍走 VFS；
- 插件只依赖 `tower-agent-plugin-sdk`（`storage` + `vfs` feature），不直接依赖 `tower-agent-vfs`；
- 没有 `tokio::fs` 依赖。


## 业务域命名空间

SDK 的业务适配器都建立在通用能力之上，任何 `Storage` 自动获得这些方法：

| 适配器 | 命名空间 | key |
|--------|----------|-----|
| `ConfigStore` | `config.user` / `config.project.<百分号编码的项目 id>` | 配置 key |
| `ProviderStore` | `provider` | provider 名 |
| `SessionStore` | `session` | 会话 id |
| `HistoryStore` | `history` | 会话 id（值为消息数组） |
| `MemoryStore` | `memory` | 记忆 id（Turso 用 `jieba` 分词器维护 FTS） |
| codemode / JIT `ScriptStore` | `codemode.scripts.user` / `codemode.scripts.project.<id>` | 脚本名 |

CLI 的 JIT 脚本使用 VFS 上的 `VfsScriptStore`（`.tower-agent/config/scripts`）；`ScriptStore` 仍可绑定任意 `Storage` 后端，其他宿主可按需选择。

脚本域不在 `storage.rs` 中：`ScriptRecord` 与 `ScriptStore` 由
`tower_agent_plugin_sdk::codemode::storage` 声明（JIT 通过 `jit::storage` 复用），
因为它只属于 codemode / JIT 这两个模式。脚本写入后会 `flush`，保证紧接着的
`jit_list` 能读到新状态。

`ConfigScope` 同时用于配置和脚本作用域；项目级覆盖用户级的规则只在
`resolve_config` / `effective_config` 一处实现。

## 选择

CLI 等上层组件从插件装配层接收 `StorageBackendRegistration`。如果存在多个可用后端，
且尚未配置活动后端，前端必须要求用户选择一个后端。选择结果应保存在独立的控制配置
文件中，而不是保存在待选择的存储后端内。

使用 `StorageManager::new(backends, active)` 强制落实“单活动后端”规则。
`CliStore::from_manager` 和其他宿主可以通过通用 `Storage` trait 使用该管理器。

CLI 将选择状态保存在：

```text
~/.config/tower-agent/storage.toml
```

```toml
[storage]
active = "turso"
disabled = []
```

环境变量 `TOWER_AGENT_STORAGE_CONTROL` 可以覆盖此路径。文件按
`临时文件 → fsync → rename → 目录 fsync` 的顺序写入；选择状态从不存放在存储后端中，
因此切换后端时不会连同选择状态一起迁移。

启动时，如果只有一个已启用后端，系统会自动选择它。如果存在多个已启用后端，交互式
终端会提示用户选择；非交互式进程必须通过 `--storage <name>` 指定后端，否则会以候选
后端列表作为错误信息退出。选择已经存在时，`--storage` 只能用于确认该选择。更改现有
选择必须执行下文的显式迁移命令。

## CLI 命令

```sh
tower-agent storage list
tower-agent storage status
tower-agent storage switch <name>
tower-agent storage disable <name>
tower-agent storage enable <name>
```

`switch` 会在命令进程中执行迁移，不需要守护进程、独立维护进程，也不需要重启
`tower-agent`。独占复制快照期间，管理器会阻塞存储读写，但进程本身不会停止。活动后端
不能被禁用。

## 切换流程

`StorageManager::switch_to_with(target, persist_selection)` 在同一进程内执行迁移：

1. 获取管理器的独占锁，新的存储读写开始等待。
2. 等待所有在途存储操作完成，并刷新源后端。
3. 要求目标后端为空。
4. 导出一份包含全部命名空间条目的完整快照。
5. 将快照导入目标后端并刷新。
6. 再次导出目标后端，并比较标准化后的快照。
7. 持久化新的后端选择。
8. 切换内存中的活动后端。

迁移不做双写。如果复制、校验或选择状态持久化失败，活动后端仍保持为源后端，并尽力
清理暂存数据。

切换成功后，源后端仍然保留。之后可以通过
`StorageManager::set_backend_enabled(name, false)` 禁用它；禁用活动后端会被拒绝。

## 快照格式

`StorageSnapshot` 的当前格式版本是 `2`：

```rust
pub struct StorageSnapshot {
    pub format_version: u32,        // 2
    pub entries: Vec<StorageRecord> // namespace + key + value
}
```

旧版六域快照（格式 `1`）不兼容，`import_snapshot` 会以迁移错误拒绝。Turso 后端的
`entry` 表也是新表；旧版本的 `config` / `provider` / `session` / `message` /
`script` / `memory` 表不再读写。
