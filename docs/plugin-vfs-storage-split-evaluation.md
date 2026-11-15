# 评估：拆分 tower-agent-vfs / tower-agent-storage，并给插件增加 vfs 能力

状态：评估稿，未实施。日期：2026-11-14。

## 1. 背景

当前状态：

- `tower-agent-vfs` 已并入 `tower-agent-sandbox`：`Workspace`、`MountTable`、`Backend`、配额、审计、锁、执行根、materializer 都在 sandbox 里；
- `tower-agent-storage` 已并入 `tower-agent-plugin-sdk`：`Storage` trait、`Namespace`、config/history/memory/provider/session 适配器、`StoragePlugin`、`StorageManager` 都在 SDK 的 `storage` 模块；
- 插件需要三类数据：
  1. **临时文件**：脚本/工具运行期的 scratch，通常生命周期 = 一次调用或一次插件会话；
  2. **工作区文件**：用户可见的项目文件，读写应受挂载/只读/配额/审计约束；
  3. **结构化数据**：插件私有 KV（配置、记忆、历史、会话），属于 `Storage`。

提出的调整：

1. 把 `tower-agent-vfs` 从 `tower-agent-sandbox` 拆回独立 crate；sandbox 继续依赖并使用它；
2. 把 `tower-agent-storage` 从 `tower-agent-plugin-sdk` 拆出独立 crate；SDK 保留 storage **能力**，并新增 vfs **能力**。

## 2. 结论

**方向正确，建议实施，但需要三个边界条件：**

1. `tower-agent-vfs` 是基础层，**不能反向依赖 sandbox / wasmtime / plugin**；sandbox 依赖 vfs，而不是 vfs 依赖 sandbox。
2. `tower-agent-storage` 是基础层，**不能依赖 `tower-agent-plugin`**；`StoragePlugin`（StaticPlugin 包装）留在 SDK，SDK 用 re-export 保持兼容。
3. 新增的 vfs 能力必须是**按插件作用域、默认只读、显式授权写、不暴露 Workspace/Backend 裸句柄**；临时文件单独处理，不塞进 Storage，也不默认写用户工作区。

## 2.1 已确认的决策（2026-11-14）

- vfs 能力的默认作用域是**整个工作区**（读默认允许；写仍需显式授权）；
- 动态插件必须支持**大文件流式读写**，不能只提供整文件 `Vec<u8>`；
- temp 是 **vfs 的一种语义**，不是额外挂载，也不是 `TempDir` 后端：实现者只需提供一个目录路径，VFS 负责创建、隔离、生命周期与递归清理；S3/OpenDAL/本地/内存都走同一套 `list` + `remove`，S3 不需要“tmp 实现”；
- `StorageManager` / `StorageBackendRegistration` 放 `tower-agent-storage` 核心，`StoragePlugin` 留在 `tower-agent-plugin-sdk`。

### 2.2 vfs 能力的最终 API 形态

```rust
pub struct VfsLayout {
    pub workspace: VfsPath,   // 整个工作区，默认 "/"
    pub temp: VfsPath,        // 实现者提供的 temp 目录，例如 "/.tower-agent/tmp/<session>"
}

pub trait VfsCapability: Send + Sync {
    fn layout(&self) -> &VfsLayout;

    // 小文件便利接口
    fn read(&self, path: &VfsPath) -> BoxFuture<'_, Result<Vec<u8>, VfsError>>;
    fn stat(&self, path: &VfsPath) -> BoxFuture<'_, Result<VfsMetadata, VfsError>>;
    fn read_dir(&self, path: &VfsPath) -> BoxFuture<'_, Result<Vec<VfsEntry>, VfsError>>;

    // 大文件流式接口
    fn open_read(&self, path: &VfsPath) -> BoxFuture<'_, Result<Box<dyn VfsReader>, VfsError>>;
    fn open_write(
        &self,
        path: &VfsPath,
        options: VfsOpenOptions,   // create / truncate / append
    ) -> BoxFuture<'_, Result<Box<dyn VfsWriter>, VfsError>>;

    fn create_dir(&self, path: &VfsPath) -> BoxFuture<'_, Result<(), VfsError>>;
    fn remove(&self, path: &VfsPath, recursive: bool) -> BoxFuture<'_, Result<(), VfsError>>;
    fn rename(&self, from: &VfsPath, to: &VfsPath) -> BoxFuture<'_, Result<(), VfsError>>;
}

pub trait VfsReader: Send {
    fn read_chunk(&mut self, max: usize) -> BoxFuture<'_, Result<Option<Vec<u8>>, VfsError>>;
    fn seek(&mut self, offset: u64) -> BoxFuture<'_, Result<(), VfsError>>;
    fn close(&mut self) -> BoxFuture<'_, Result<(), VfsError>>;
}

pub trait VfsWriter: Send {
    fn write_chunk(&mut self, data: Vec<u8>) -> BoxFuture<'_, Result<(), VfsError>>;
    fn flush(&mut self) -> BoxFuture<'_, Result<(), VfsError>>;
    fn close(&mut self) -> BoxFuture<'_, Result<(), VfsError>>;
}
```

动态插件侧通过 `HostCall` 分块：

- `vfs_open_read` / `vfs_read_chunk(handle, max)` / `vfs_close_read`
- `vfs_open_write(path, mode)` / `vfs_write_chunk(handle, data_base64)` / `vfs_flush` / `vfs_close_write`
- 宿主维护每插件句柄表，限制最大打开数；单块默认 64 KiB、上限 1 MiB；二进制用 base64；
- 每个 open/close/flush 做权限与审计，不在每个 chunk 上刷审计。

实现层：

- `VfsReader`/`VfsWriter` 由 `Workspace` 新增的 `open_read`/`open_write` 提供；本地后端用真实文件句柄，OpenDAL 用 `read_range`/`write_at` 分块；
- temp 目录是 **VFS 内的一个普通目录**（同一后端、或实现者选择的其他挂载），不是 `tempfile::TempDir` 挂载；`TempRoot` 句柄负责：
  - 创建唯一子目录（例如 `<temp_root>/<owner-id>`）；
  - 把插件访问限制在该子目录；
  - 生命周期结束时 `list(true)` + `remove(recursive)` 递归清理——对 S3 就是删除前缀下的对象，无需额外后端；
- temp 可选配置为独立 mount（例如本地快盘），但这是优化，不是语义要求；
- 写默认拒绝；写授权可以限定到 `temp` 或某个子目录，但默认 scope 仍是整个工作区。

### 2.3 temp 语义的实现边界

```rust
pub struct VfsLayout {
    pub workspace: VfsPath,
    pub temp: VfsPath,
}

pub struct TempRoot {
    workspace: Workspace,
    path: VfsPath,     // 本 owner 的独占子目录
    cleanup: CleanupPolicy,
}

impl TempRoot {
    pub async fn create(workspace: &Workspace, layout: &VfsLayout, owner: &str)
        -> Result<Self, VfsError>;
    pub fn path(&self) -> &VfsPath;
    /// 显式清理；host 在插件卸载 / session 结束 / 请求收尾时 await。
    pub async fn cleanup(self) -> Result<(), VfsError>;
}
```

约束：

- 清理只用 VFS 公开操作（`list(recursive)` + `remove(recursive)`），因此不依赖具体后端；
- async 清理不能放在 `Drop` 里可靠完成：host 必须显式 `cleanup().await`；`Drop` 只能做 best-effort 日志/兜底；
- 崩溃残留：建议 session 启动时按 `owner`/TTL 清理 `temp` 下的陈旧目录（GC）；
- temp 目录可以位于 workspace 的保留前缀下并对用户隐藏（类似 `.tower-agent-atomic`），也可以映射到独立挂载；是否计入 workspace 配额需要在实现时定策略（建议 temp 独立计量，避免大临时文件触发工作区 ENOSPC）；
- 动态插件拿到的 temp 是 **VFS 路径**，不是宿主路径；需要真实宿主路径的库应显式申请一个 direct-disk 挂载，而不是把 temp 当成宿主目录。

## 3. 拆分后的依赖图

```
                         tower-agent-plugin
                          ▲              ▲
                          │              │
tower-agent-storage ──────┼── tower-agent-plugin-sdk ──► tower-agent-vfs
        ▲                 │              ▲                     ▲
        │                 │              │                     │
   plugin-turso           │        plugin-host / cli       tower-agent-sandbox
                          │                                    (wasi / wasmtime)
                          └──────────── tools / monty / rquickjs / shell
```

约束：

- `tower-agent-vfs` 不依赖 sandbox、storage、plugin、wasmtime；
- `tower-agent-storage` 不依赖 plugin、vfs、sandbox；
- `tower-agent-sandbox` 依赖 vfs，只保留 WASI 文件系统、wasmtime 引擎/池；
- `tower-agent-plugin-sdk` 的 `storage` / `vfs` 都是可选 feature，分别依赖 storage / vfs；
- `tower-agent-plugin-shell` 继续直接依赖 vfs + bashkit（`WorkspaceFs` 留在 shell 内）。

### 3.1 vfs 拆分

需要移动的模块：

- `path`、`mount`、`backend`、`backends/{std_fs,opendal}`、`workspace`、`error`、`locks`、`execution`、`materialize`；
- 对应集成测试：`paths`、`namespace`、`backend`、`security`、`capabilities`、`cas`、`concurrency`、`materialize`、`audit`。

留在 sandbox：

- `wasi/`（`WorkspaceStorage`、`VfsCommandSandbox`、WASI host 实现）；
- `wasm/`（`SandboxEngine`、`HostState`、`Sandbox`、`SandboxPool`）；
- `SandboxOptions::vfs` / `HostState::vfs` 改为引用 `tower_agent_vfs::Workspace`。

影响面：tools、monty、rquickjs、shell、cli、`tower-agent` facade 的 import 与 Cargo 依赖；`tower-agent-sandbox` 的 WASI 测试改为依赖 vfs 的测试工具。

### 3.2 storage 拆分

建议拆成**纯核心 + SDK 适配**：

- `tower-agent-storage`：
  - `Storage` trait、`Namespace`、`StorageEntry`/`StorageRecord`/`StorageSnapshot`、`StorageError`；
  - `ConfigStore`/`HistoryStore`/`MemoryStore`/`ProviderStore`/`SessionStore`、`ConfigScope`；
  - `StorageBackendRegistration`、`StorageManager`（它们只依赖核心类型，不依赖 plugin）；
- `tower-agent-plugin-sdk::storage`：
  - 保留 `StoragePlugin`（`StaticPlugin` 包装）与插件注册相关逻辑；
  - `pub use tower_agent_storage::*` 兼容旧路径；
  - feature `storage = ["dep:tower-agent-storage", ...]`。

这样避免 `storage → plugin` 的反向依赖；`plugin-turso` 可以只依赖 storage（trait）和 sdk（`StoragePlugin` 包装），或由 sdk re-export 保持现状。

## 4. 新增 vfs 能力的设计选项

### 4.1 能力形态

建议在 SDK 增加 `vfs` feature，定义**面向插件的 scoped 接口**，而不是直接暴露 `Workspace`：

```rust
pub trait VfsCapability: Send + Sync {
    fn read(&self, path: &str) -> BoxFuture<'_, Result<Vec<u8>, VfsError>>;
    fn read_dir(&self, path: &str) -> BoxFuture<'_, Result<Vec<VfsEntry>, VfsError>>;
    fn stat(&self, path: &str) -> BoxFuture<'_, Result<VfsMetadata, VfsError>>;
    // 写操作单独授权；未授权时返回 PermissionDenied
    fn write(&self, path: &str, data: Vec<u8>) -> BoxFuture<'_, Result<(), VfsError>>;
    fn remove(&self, path: &str, recursive: bool) -> BoxFuture<'_, Result<(), VfsError>>;
    fn rename(&self, from: &str, to: &str) -> BoxFuture<'_, Result<(), VfsError>>;
    fn layout(&self) -> &VfsLayout;
    fn temp_root(&self, owner: &str) -> BoxFuture<'_, Result<TempRoot, VfsError>>;
}
```

实现分两类：

- **静态插件**：宿主直接传一个 `ScopedWorkspace`（内部持有 `Workspace` + 作用域根 + 读写模式），插件调用 trait；
- **动态插件**：通过 `HostCall` 的 JSON 函数（`vfs_read` / `vfs_list` / `vfs_write` / `vfs_temp_root` …）由 `plugin-host` 分发；`HostCall` 已有通用协议，不必改 ABI 结构，但需要新增 host 函数与权限检查；若要版本化，`PROTOCOL_VERSION`/插件 ABI 的 minor 需要 bump。

### 4.2 作用域与权限

- 每个插件一个 `VfsScope`：`root: VfsPath`（例如 `/` 或 `/plugins/<name>`）、`read_only: bool`、可选允许的挂载子集；
- 路径解析统一走 `Workspace::resolve` + 包含性检查；拒绝 `..` 越出 scope；
- 默认只读；写能力需要 manifest 声明 / 宿主授权（`PermissionPolicy`）；
- 所有操作带 plugin id 审计（当前 `VfsAuditEvent` 没有 actor 字段，需要增加 `actor: Option<String>` 或由 host 包一层审计）；
- 动态插件是 `dlopen` 的可信代码，vfs scope 是**防误用/审计**，不是对抗恶意代码的安全边界；不可信插件仍需进程/ wasm 隔离。

### 4.3 临时文件

不要用 Storage KV 存临时文件，也不建议默认写用户工作区。按确认的决策，temp 是 vfs 的语义：

- VFS 提供 `layout.temp`（实现者给的目录）与 `TempRoot` 生命周期包装；
- 插件只看到 VFS 路径（例如 `<temp>/<owner>/...`），读写仍走 vfs 能力；
- host 在插件卸载 / session 结束 / 请求收尾时 `TempRoot::cleanup().await`；启动时做陈旧目录 GC；
- 不需要 `tempfile::TempDir` 或“临时后端”；S3 上就是普通对象前缀，清理走 `list` + `delete`；
- 如果实现者希望 temp 更快/更隔离，可以把 `layout.temp` 指向另一个 mount；这是实现选择，不影响插件 API。

### 4.4 storage vs vfs 的边界

| 数据 | 归属 | 理由 |
|---|---|---|
| 插件配置、记忆、历史、会话、结构化结果 | `Storage`（namespace KV） | 持久、可查询、与工作区文件解耦 |
| 用户项目文件、需要挂载/只读/配额/审计 | `Vfs` | 用户可见、受工作区策略约束 |
| 一次运行的 scratch / 解压临时目录 | `vfs.layout.temp` + `TempRoot` | 生命周期短、可能很大、不应持久化；清理走 VFS 语义 |

## 5. 收益 / 成本 / 风险

### 5.1 收益

- **依赖更干净**：只读工作区的插件不再被迫编译 wasmtime/WASI；只用 Storage 的插件不拉 vfs/OpenDAL；sandbox 只做执行适配。
- **可复用**：`tower-agent-vfs` 可被 CLI、服务端、测试、其他 agent 复用；`tower-agent-storage` 可被 CLI/config/session 复用。
- **插件能力更完整**：插件终于有正式的 workspace 读/写与临时目录 API，不再各自用 `workspace_root` + `std::fs` 绕过审计。
- **审计/配额统一**：vfs 能力的操作可以统一走 `Workspace` 的审计、包含性检查和配额。

### 5.2 成本

- **机械迁移大**：vfs 约 6k 行 + 10 个消费者/测试；storage 约 1.7k 行 + 15 个消费者；需要更新 import、Cargo feature、docs、CI。
- **vfs 能力是新 API**：静态/动态两套实现、作用域、权限、审计、temp 清理、错误映射，需要设计评审与测试。
- **动态插件 host 函数**：新增 `vfs_*` 分发与权限检查；如果走 `HostCall` JSON，ABI 兼容性较好，但仍需协议/版本策略。
- **兼容层**：SDK 的 `storage` re-export、sandbox 的 vfs re-export（过渡期）会短暂保留两套路径。

### 5.3 风险

| 风险 | 等级 | 缓解 |
|---|---|---|
| vfs 反向依赖 sandbox/plugin | 中 | 依赖图 CI/`cargo tree` 检查；vfs 只依赖 std/opendal/tokio |
| storage → plugin 循环依赖 | 中 | `StoragePlugin` 留在 SDK，storage 只放纯核心 |
| 插件通过 vfs 越界/误删 | 高 | scope + 包含性检查；默认只读；写显式授权；审计 |
| 临时目录泄漏 | 中 | `TempRoot` 生命周期绑定插件/session；卸载/收尾时 `cleanup().await`，启动时 GC 陈旧目录 |
| 动态插件权限提升 | 中 | 权限策略 + capability 检查；不可信插件用隔离 |
| 迁移期间 API 破碎 | 中 | 先加 re-export，后 deprecate；分 crate 提交 |
| feature 统一导致编译膨胀 | 中 | vfs/storage 都用 optional feature；sdk 的 vfs 用 `default-features=false` 视需求 |

## 6. 实施顺序建议

1. **storage 拆分**（低风险）：✅ 已完成初版——`tower-agent-storage` 已独立，`StoragePlugin` 留在 SDK，旧路径通过 re-export 兼容；turso/storage 测试通过。
2. **vfs 拆分**（机械）：✅ 已完成初版——`tower-agent-vfs` 独立，sandbox 依赖它；工具/monty/rquickjs/shell/cli 已切到 vfs；vfs 与 WASI 测试通过。
3. **SDK vfs 能力**：✅ 已落地——`tower-agent-vfs` 新增 `ScopedWorkspace`、流式 `VfsReader`/`VfsWriter`、`VfsLayout`/`TempRoot`；SDK 新增 `vfs` feature 与 `Capability::Vfs`（`ScriptPermissions.vfs`）。
4. **动态插件 vfs host 函数**：✅ 已接线首版——`plugin-host` 支持 `vfs_layout/read/stat/read_dir/open_read/read_chunk/open_write/write_chunk/close/create_dir/remove/rename/temp_root`；句柄表 + 每插件隔离 + `Capability::Vfs` 授权；写授权按插件 `set_vfs_writable` 控制；`VfsAuditEvent` 增加 `actor`，host 可注入 `set_vfs_audit_sink`；Host 关闭时后台清理 TempRoot；新增 `cleanup_plugin_vfs(plugin)`（插件卸载调用）与 `gc_vfs_temps(max_age)`（启动 GC），`vfs_layout` 返回 `protocol_version = 1`。temp 已独立计量：`Workspace` 增加 temp 配额状态，`ScopedWorkspace::with_temp_quota` 配置，`Host::set_vfs_temp_quota` 下发给插件；temp 写入不计入 workspace 配额。子目录 scope 已支持：`ScopedWorkspace::with_root` + `Host::set_vfs_scope(plugin, "/tenants/a")`；temp 也按 scope 隔离（`<scope>/.tower-agent/tmp`），独立配额；插件从注册表消失时 `resolve_and_apply` 会自动排队 `cleanup_plugin_vfs`。剩余：vfs 请求显式版本校验。
5. **temp 语义**：✅ `VfsLayout.temp` + `TempRoot`（创建/隔离/递归清理）已实现，不引入临时后端；host 侧卸载/收尾 await cleanup 与陈旧 GC 待接入；
6. **兼容与文档**：SDK storage re-export、sandbox vfs re-export 过渡；更新 README/架构文档/CI。

工作量粗估（单人）：storage 1–2 天，vfs 2–3 天，vfs 能力 + 动态 ABI 3–5 天，测试/文档 1–2 天；总计约 1–1.5 周（不含大规模回归）。

## 7. 待决问题

1. vfs 能力的**默认作用域**：整个工作区，还是 `/plugins/<name>` 子目录？建议默认整个工作区只读；写需显式授权到子目录。
2. 动态插件是否需要**二进制流式读写**（大文件）？如果只做 `Vec<u8>`，大文件会放大内存；建议先提供 `read_range`/分块，或限制单次大小。
3. `VfsAuditEvent` 是否加 `actor`/`plugin` 字段？建议加，否则无法区分插件与内置工具的写入。
4. ~~temp 是 `vfs.temp_dir()` 还是独立 `temp` 能力？~~ 已确认：temp 是 vfs 语义，`layout.temp` + `TempRoot`；实现者只提供目录，清理由 VFS 负责。
5. storage 拆分后 `StorageManager`/`StorageBackendRegistration` 放哪？建议 storage 核心；`StoragePlugin` 留 SDK。
6. 是否保留 `tower-agent-sandbox` 对 vfs 的 re-export 过渡？建议保留一个 minor 版本，之后移除。

## 8. 最终建议

**可以按这个想法做，但不要一次性大爆炸：**

- 认可 vfs/storage 独立成基础 crate，sandbox 依赖 vfs、SDK 依赖两者；
- storage 拆分必须把 `StoragePlugin` 留在 SDK，避免 storage→plugin 反向依赖；
- vfs 能力按插件作用域设计，默认只读、写授权、临时目录独立；
- 先做 storage，再做 vfs，再做 vfs 能力；每一步保持 `cargo test --workspace` 绿。

## 7. config / data / cache 命名空间

`VfsLayout` 从 workspace/temp 扩展为五个命名空间：

- `workspace`：项目文件，默认只读；
- `temp`：按 owner 隔离、自动清理；
- `config`：持久配置，按 scope 隔离，不自动清理；
- `data`：持久数据文件，权威、不自动清理；
- `cache`：可重建缓存，允许 TTL GC。

五者都有独立配额，且在只读 workspace scope 下 config/data/cache/temp 仍可写。动态插件通过 `vfs_layout`、`vfs_config_root`、`vfs_data_root`、`vfs_cache_root` 获取路径；宿主用 `Host::gc_vfs_cache` 清理陈旧缓存。
