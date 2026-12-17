# tower-agent-sandbox 设计与实现

状态：2026-12。**VFS 已拆到 `tower-agent-vfs`，`tower-agent-sandbox` 只保留执行侧（WASI + wasmtime + 命令宿主 `tools::ToolHost`）。**
本文档的 VFS 章节描述 `tower-agent-vfs`；沙箱章节描述 `tower-agent-sandbox`。两者都不依赖 agent/runtime/plugin，也不依赖 bashkit 或 FUSE。

## 1. 定位与边界

| crate | 能力 | 模块 / feature |
|---|---|---|
| `tower-agent-vfs` | 工作区 VFS、执行根、materializer | `path`/`mount`/`backend`/`backends`/`workspace`/`execution`/`materialize`，默认 `opendal` |
| `tower-agent-sandbox` | WASI 文件系统 | `wasi` feature | 把 `Workspace` 实现成 `wasi:filesystem` |
| `tower-agent-sandbox` | wasmtime 通用沙箱 | `wasmtime` feature | 引擎、实例池、资源限制、WASI 宿主状态 |
| `tower-agent-sandbox` | 命令宿主 | 始终可用 | `tools::ToolHost`：把 `tower-agent-command` 注册表适配成沙箱 `exec` 能力（只做注册/分发） |

明确的非目标：

- 不提供 FUSE/WinFsp 视图（已删除 `mounting`、`fuse3`/`winfsp`、`vendor/winfsp-sys`）；
- 不依赖 bashkit（bashkit 适配器在 `tower-agent-plugin-shell` 内）；
- 不实现 agent 编排、工具注册、UI、Provider——这些在 runtime/plugin 层。

依赖方向：

```
tower-agent-command / monty / rquickjs / shell / cli
                │
                ▼
        tower-agent-vfs ──────── tower-agent-sandbox
                │                      ├─ tools::ToolHost（复用 command 注册表）
       std::fs / OpenDAL               ├─ wasi: VfsCommandSandbox / WorkspaceStorage
                                       └─ wasmtime: SandboxEngine / SandboxPool
```

## 2. VFS 分层

```
VfsPath ──► MountTable ──► Workspace ──► Backend ──► 宿主/远端存储
                │              │
                │              ├─ 配额 / 审计 / 锁 / CAS
                │              └─ 命名空间合成 / 包含性检查
                └─ 最长前缀路由 + 读写模式 + host_root
```

### 2.1 `VfsPath`

- 虚拟绝对路径，总是 `/` 开头；根是 `/`；
- `\` 规范化为 `/`；折叠 `.`；拒绝越根 `..`；
- 拒绝 NUL；Windows 构建拒绝 `CON`/`NUL` 等保留名；
- OpenDAL key 是不带前导 `/` 的形式，根为空字符串；
- 支持 `join` / `parent` / `file_name` / `starts_with_mount` / `strip_mount`。

### 2.2 `Backend` trait

最小存储契约（async，`Send + Sync + Debug`）：

| 方法 | 说明 |
|---|---|
| `read` / `read_range` | 整读 / 区间读；默认区间读可退化为整读切片 |
| `stat` / `list` | 元数据 / 目录项（key 相对后端根） |
| `write` | 整对象写，带 `WriteOptions`（`overwrite`/`atomic`/`if_match`） |
| `create_dir` / `delete` | 目录创建、文件/目录删除 |
| `write_at` / `set_len` | 偏移写 / 截断扩展；默认读-改-写，`StdFsBackend` 直接 seek |
| `set_times` / `set_mode` | utimes / chmod；默认 Unsupported |
| `symlink` / `read_link` | 符号链接；默认 Unsupported |
| `rename` | 原生重命名；不支持时 `Workspace` 退化为 copy + delete |
| `capabilities` | 能力位（原生 rename、if-match、if-not-exists 等） |
| `host_root` | 本地后端对应的宿主根（包含性检查、执行根、宿主路径映射用） |
| `lock_scope` | 路径锁作用域（默认用 `WorkspaceId`） |
| `cross_process_lock` | 跨进程 advisory 锁（默认 `None`） |

`BackendEntry.key` 是后端相对 key；`Workspace` 负责虚拟路径、配额、审计与命名空间。

### 2.3 `StdFsBackend`（默认本地后端）

- 基于 `tokio::fs`，root 必须存在（`Workspace::local` 会 canonicalize）；
- **弱 ETag**：`v1:<len>:<mtime_sec>.<mtime_nsec>:<inode>`（Unix；其他平台用长度+mtime），用于 `modify` 的条件写；
- **原子写**：`atomic` 或带 `if_match` 时写同目录临时文件再 `rename`；临时名 `.tower-agent-tmp-*` 在命名空间里隐藏；
- `if_match` 先 stat 比较弱 ETag；`overwrite=false` 用 `create_new` 原子创建；
- `write_at`/`set_len` 直接 seek/truncate，不整文件重写；
- `set_times` 用 `FileTimes`；`set_mode`/`symlink`/`read_link` 仅 Unix；
- `lock_scope` 是 canonicalize 后的宿主根；`cross_process_lock` 用临时目录下的 `flock`。

### 2.4 `OpenDalBackend`（`opendal` feature）

- 包装任意 `opendal::Operator`（Memory/S3/GCS…）；
- `read_range` 优先 `range`，不支持时退化为整读切片；
- stat 对目录做 `key/` 回退；能力位直接映射 `operator.info().capability()`；
- `write` 支持 `if_match`（`write_with_if_match`）与 `if_not_exists`；
- 没有 host root、没有跨进程锁、没有 chmod/symlink；`write_at`/`set_len` 走默认读-改-写。

### 2.5 `Mount` / `MountTable`

- 一个挂载 = `VfsPath` + `Backend` + `MountMode`（ReadOnly/ReadWrite）+ 可选 key 前缀 + 可选 `host_root`；
- 路由：最长前缀匹配；根挂载 `/` 必须存在；
- `mounts()` 返回排序后的挂载点；`unmount` 拒绝根和仍有子挂载的点；
- `Workspace::mount_host` 把宿主目录 canonicalize 后挂成 `StdFsBackend`，并记录 `host_root`；
- `host_root` 是两条安全链路的基础：包含性检查、宿主绝对路径 → 虚拟路径映射。

### 2.6 `Workspace`

`Workspace` 是 cheap clone（`Arc<Inner>`），可跨任务共享。构造方式：

- `Workspace::local(root)`：本地 `std::fs`，根可写，自动建目录并 canonicalize；
- `Workspace::memory()`：OpenDAL Memory（`opendal` feature）；
- `WorkspaceBuilder`：`mount` / `mount_backend` / `add_mount` / `mount_with_prefix` / `quota` / `audit_sink` / `host_root`。

`Workspace` 的职责：

1. **路径解析**：`resolve` 把宿主绝对路径按最长 host_root 映射回虚拟路径（嵌套挂载优先），其余按虚拟路径；
2. **命名空间合成**：挂载点及其祖先目录在根后端不存在时合成目录；`list` 隐藏被更深挂载 shadow 的条目，并递归进入子挂载；
3. **只读与根保护**：根、挂载根不可修改/删除；只读挂载拒绝写；
4. **包含性检查**：本地挂载从目标向上找最近的已存在祖先 canonicalize，拒绝 symlink 逃出该挂载的 host_root；
5. **配额**：当前占用 + 原子 reservation，带符号 delta 提交；覆盖更短/删除会回收；
6. **审计**：每次修改尝试（含被拒绝的）触发 `VfsAuditEvent { operation, path, target }`；
7. **锁**：进程级路径锁 + 本地 `flock`；
8. **CAS**：`modify(path, attempts, f)` 读-改-写，支持 ETag 条件写重试；
9. **组合操作**：`rename` 跨挂载/后端不支持时退化为 copy + delete；`copy` 递归复制目录；目标下含只读子挂载时提前拒绝。

### 2.7 并发与一致性

- **进程内**：`locks::global_lock(key)`，key = 后端 `lock_scope` + `\0` + 后端 key；`Weak` 表，4096 项阈值清理；单路径最多等 30s，超时 `LockTimeout`；
- **多路径**（rename）：按 key 排序后依次获取，避免 ABBA 死锁；
- **跨进程**：`StdFsBackend::cross_process_lock` 在 `$TMPDIR/tower-agent-locks-<uid>/<fnv64>.lock` 上 `flock(LOCK_EX)`，5ms 轮询；临时目录不可写或平台不支持时退化为 `Ok(None)`；
- **读**不加锁；`copy` 不加锁（文档化）；`write`/`set_len`/`write_at`/`set_times`/`set_mode`/`remove`/`create_dir`/`rename`/`modify` 加锁；
- **弱 ETag** 只保证“发现冲突”，不保证跨进程原子；`flock` 是 advisory，shell/编辑器不遵守。

### 2.8 错误

`VfsError`：`InvalidPath` / `NotFound` / `PermissionDenied` / `ReadOnly` / `ConditionNotMatch` / `NotADirectory` / `IsADirectory` / `MountHasChildren` / `DirectoryNotEmpty` / `Unsupported` / `LockTimeout` / `QuotaExceeded` / `Backend` / `InvalidMount`。

## 3. 执行根与物化

`ExecutionRoot` 只有两种：

```rust
pub enum ExecutionRoot {
    Direct(PathBuf),                       // 单根、可写、host_root 与挂载一致
    Materialized(MaterializedWorkspace),   // 临时目录副本
}
```

- `Workspace::execution_root()` 只在“单根 + 可写 + host_root 等于根挂载”时返回 `Direct`，否则 `Unsupported`；
- `Workspace::materialize_execution_root(options)` 失败时回退物化；
- `materialize` 按 `list(recursive)` 重建目录树，文件内容走 `read`，目录 0755、文件尽量沿用 mode；
- `MaterializedWorkspace::flush_back()` 只写回新增/修改文件，**不删除**工作区里副本缺失的文件；只读物化会拒绝 flush；
- `Drop` 清理临时目录，`into_path()` 保留。

用途：只认宿主路径的本地执行器（例如动态 shell 插件拿 `workspace_root`）；wasmtime/WASI 不需要它。

## 4. WASI 文件系统（feature `wasi`）

### 4.1 结构

`src/wasi/` 是本地实现的 `wasi:filesystem` host，WIT 在 `wit/`：

| 文件 | 作用 |
|---|---|
| `bindings.rs` | `bindgen!` 生成 `wasi:filesystem/types` + `preopens`，映射到本地 descriptor/stream 类型 |
| `wasi_impl.rs` | `VfsCtx`、`VfsDescriptor`、`VfsReaddirIterator`、error-code 映射、时间转换 |
| `host.rs` | `types` / `preopens` 的 Host trait 实现（open-at/stat/read/write/readdir/rename/set-times…） |
| `streams.rs` | VFS `InputStream`/`OutputStream`（非阻塞 + blocking，取消安全） |
| `linker.rs` | `VfsView` + `add_vfs_to_linker`（覆盖 wasmtime-wasi 的 filesystem） |
| `perms.rs` | `DirPerms` / `FilePerms` |
| `error.rs` | WASI 专用 `VfsError` 与 `VfsResult` |
| `storage.rs` | 本地 `VfsStorage` trait + `DirEntry`/`Metadata` |
| `workspace_storage.rs` | `WorkspaceStorage`：`Workspace` → `VfsStorage`；`vfs_ctx()` 生成 preopen |
| `runner.rs` | `VfsCommandSandbox`：运行 wasip2 `wasi:cli/command` 组件 |

实现从 eryx-vfs 移植（MIT OR Apache-2.0，见 `NOTICE.md`），去掉了 hybrid real-dir、scrubbing、InMemoryStorage，只保留纯 VFS 路径。

### 4.2 语义

- guest 的 `/` 是工作区根；额外挂载按虚拟路径 preopen；
- 只读挂载使用 `DirPerms::READ` / `FilePerms::READ`，写操作在 descriptor 层和 `Workspace` 层双重拒绝；
- `read`/`read_at` → `Workspace::read`/`read_range`；
- `write`/`write_at` → `Workspace::write`/`write_at`；
- `set_size` → `Workspace::set_len`；
- `stat`/`read_dir` → `Workspace::stat`/`list`；
- `mkdir`/`rmdir`/`rename`/`set_times` → 对应 `Workspace` 操作；
- `QuotaExceeded` → WASI `InsufficientSpace`（guest 看到 ENOSPC）；
- symlink / read_link 已通过 `VfsStorage` 暴露给 guest（`symlink_at` / `readlink_at`）；
  chmod 在 `wasi:filesystem` 里没有对应能力，无法暴露。

### 4.3 覆盖方式

```rust
wasmtime_wasi::p2::add_to_linker_async(&mut linker)?;
linker.allow_shadowing(true);
tower_agent_sandbox::wasi::add_vfs_to_linker::<State>(&mut linker)?;
linker.allow_shadowing(false);
```

`wasi:filesystem` 被替换，clocks/random/stdio/sockets 仍用 `wasmtime-wasi`。WIT 版本必须与 `wasmtime-wasi` 对齐（`wit/deps`）。

### 4.4 `VfsCommandSandbox`

- 编译一次 wasip2 `wasi:cli/command` 组件，每次 `run` 新建 `Store`；
- `WasiCtx`：args/env、stdin/stdout/stderr 内存管道（各 8 MiB 上限）；
- 内存上限 `StoreLimits`；epoch 中断（50ms tick）+ `tokio::time::timeout`；
- `VfsCtx` 按 `Workspace` 挂载表生成 preopen；
- 支持每次调用的 `timeout` 覆盖。

```rust
let sandbox = VfsCommandSandbox::new(coreutils_wasm, VfsSandboxOptions::default())?;
let out = sandbox
    .run(&workspace, &["cat".into(), "/a.txt".into()], &[], Vec::new(), None)
    .await?;
```

## 5. wasmtime 通用沙箱（feature `wasmtime`）

### 5.1 `SandboxEngine`

- 组件模型 + `max_wasm_stack`；
- epoch 中断：仅配置了 `epoch_timeout` 时开启滴答线程（100ms），每次调用 `set_epoch_deadline`；
- JIT 缓存：平台缓存目录（`dirs::cache_dir()/tower-agent/wasmtime`），可用 `cache_dir` 覆盖；缓存不可用则静默退化为每次编译；
- linker：同步/异步 WASI（`p2::add_to_linker_sync/async`）；`wasi` feature 且 `vfs=Some` 时再覆盖 filesystem。

### 5.2 `HostState`

```rust
pub struct HostState {
    pub ctx: WasiCtx,
    pub table: ResourceTable,
    pub limits: StoreLimits,
    #[cfg(feature = "wasi")] pub vfs: Option<VfsCtx<WorkspaceStorage>>,
}
```

- WASI 默认**不挂 preopen**；
- `with_vfs(workspace)` 注入 VFS；`new_store_with_ctx(ctx)` 同时应用内存上限与 VFS。

### 5.3 `Sandbox<I>` / `SandboxPool`

- `Sandbox<I>`：拥有 `Store<HostState>` + 调用方 `bindgen!` 生成的实例 `I`，暴露 `store`/`instance`/`parts_mut`/`with`；
- `SandboxPool<E, T>`：惰性引擎、`warmup`、`acquire`/`release`、`max_idle`；用于 monty 等解释器复用编译产物。

## 6. 使用示例

```rust
use tower_agent_sandbox::{
    MountMode, VfsPath, Workspace, WorkspaceBuilder, WorkspaceId, WorkspaceQuota,
};

// 本地工作区
let workspace = Workspace::local("/srv/workspace")?;
workspace.write(&VfsPath::parse("/a.txt")?, b"hi").await?;

// 内存根 + 只读宿主挂载 + 配额
let mut workspace = WorkspaceBuilder::new(WorkspaceId::new("tenant-1"))
    .mount(VfsPath::root(), tower_agent_sandbox::memory_operator(), MountMode::ReadWrite)?
    .quota(WorkspaceQuota {
        max_write_bytes: Some(1 << 20),
        max_total_bytes: Some(1 << 30),
    })
    .build()?;
workspace.mount_host(
    "/srv/shared",
    VfsPath::parse("/shared")?,
    MountMode::ReadOnly,
)?;
```

## 7. 测试与验证

| 测试 | 覆盖 |
|---|---|
| `tests/paths.rs` / `namespace.rs` | 路径规范化、挂载最长前缀、合成目录 |
| `tests/backend.rs` | 本地/后端、弱 ETag 条件写、扩展操作、symlink |
| `tests/security.rs` | 越界、symlink 逃逸、根保护、只读 |
| `tests/capabilities.rs` / `tests/capability.rs` | 能力声明与实际行为 |
| `tests/cas.rs` | ETag 条件写（`opendal`） |
| `tests/concurrency.rs` | 并发 modify、write vs modify、跨挂载 rename |
| `tests/materialize.rs` | 物化/写回/只读/保留目录 |
| `tests/audit.rs` | 审计事件 |
| `tests/trace.rs` | `vfs.op` tracing span |
| `tests/wasi_storage.rs` | WASI 适配器读写/offset/truncate/配额/只读/utimes |
| `tests/wasi_coreutils.rs` | wasip2 coreutils 端到端 + 宿主逃逸拒绝 |
| `crates/tower-agent-command/tests/commands.rs` | 命令面 58 个内建命令的行为测试 |

## 7.1 插件 vfs 能力

- `tower-agent-vfs::ScopedWorkspace`：作用域根 + 只读/可写；默认整个工作区只读；
- 流式 `VfsReader`/`VfsWriter`（块大小 64 KiB 默认、1 MiB 上限）；
- `VfsLayout` + `TempRoot`：temp 是 VFS 语义，清理走普通 `list + remove`，不依赖具体后端；
- SDK `vfs` feature + `Capability::Vfs`；
- 动态插件经 `plugin-host` 的 `vfs_*` host 函数访问；宿主维护句柄表，插件默认只读；写需 `Host::set_vfs_writable(plugin, true)`；`VfsAuditEvent` 带 `actor`，宿主可注入审计回调；
- `ScopedWorkspace::with_root` + `Host::set_vfs_scope(plugin, "/sub")`：子目录级 scope；temp 自动落到 `<scope>/.tower-agent/tmp`；
- `ScopedWorkspace::with_temp_quota` / `Host::set_vfs_temp_quota`：temp 独立配额，不计入 workspace；temp 在任意 scope 下可写；
- 插件从注册表消失后，`resolve_and_apply` 自动调度 `cleanup_plugin_vfs`；`cleanup_plugin_vfs` 清理句柄与 temp；`unload_plugin(name)` 在清理后从注册表移除；`gc_vfs_temps(max_age)` 清理陈旧 temp；`vfs_layout` 返回 `protocol_version = 1`。

## 8. 已知限制

- **WASI 能力面**：`VfsStorage` 已有 symlink / read_link；chmod、hard link 仍不支持
  （前者 `wasi:filesystem` 没有对应调用，后者 `Workspace` 本身没有硬链接概念）。
- **配额**：进程内、不持久化；不统计工作区里既有的文件；多个进程共享同一目录时各自计数。
- **一致性**：包含性检查是 canonicalize + 随后的 I/O，存在 TOCTOU 窗口；`flock` 是 advisory，不覆盖 shell/编辑器；弱 ETag 不是强一致性。
- **非 UTF-8**：虚拟路径是 UTF-8，本地后端列目录时跳过非 UTF-8 名字。
- **大文件**：OpenDAL 的 `write_at`/`set_len` 是读-改-写；`Workspace::write` 是整对象覆盖。
- **物化写回**：只写回新增/修改，不删除；适合“导出执行”而不是双向同步。
- **WIT 耦合**：`wit/deps` 的 `wasi:filesystem` 版本必须与 wasmtime-wasi 一致，升级 wasmtime 需同步更新。
- **没有 FUSE/WinFsp**：只认宿主路径的执行器需要 `Direct` 或物化目录；不能在任意宿主程序里“看到 VFS”。
