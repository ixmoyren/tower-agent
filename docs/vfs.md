# 工作区虚拟文件系统（VFS）

状态：**alpha（Phase 1 语义基本成型，仍在整改）**。设计审计与整改进度见 [`vfs-audit.md`](./vfs-audit.md)，整改后的复审（含各 crate 采用度）见 [`vfs-review.md`](./vfs-review.md)，并发模型见 [`vfs-concurrency.md`](./vfs-concurrency.md)，与 bashkit / eryx 的沙箱对照见 [`sandbox-comparison.md`](./sandbox-comparison.md)，wasmtime/WASI 文件系统方案见 [`wasi-vfs-design.md`](./wasi-vfs-design.md)。工具、wasmtime、CLI/axum 的接入按下面的阶段继续。

## 目标

工作区不是宿主路径，也不是 `cwd` 的别名，而是一个带命名空间、挂载和能力的虚拟文件系统：

- 工具只看到 `/src/main.rs` 这样的虚拟路径；
- CLI 的默认后端是原生 `std::fs`，root = 启动目录；
- axum 可以按租户提供 `Memory` / `S3` / 其他 OpenDAL service（`opendal` feature）；
- wasmtime 解释器通过 `tower-agent-sandbox::wasi` 直接以 `wasi:filesystem` 访问 VFS；只认宿主目录的执行器使用 `Direct` 或物化到临时目录。**不提供 FUSE/WinFsp 视图**。

## VFS 命名空间：workspace / temp / config / cache

`VfsLayout` 现在包含五个目录：

| 命名空间 | 默认路径 | 语义 | 清理 |
|---|---|---|---|
| workspace | `/` | 项目文件，默认只读 | 不自动清理 |
| temp | `/.tower-agent/tmp` | 临时文件，按 owner 子目录隔离 | `TempRoot::cleanup` / TTL GC |
| config | `/.tower-agent/config` | 持久配置，按 scope 隔离 | 不自动清理 |
| data | `/.tower-agent/data` | 持久数据文件，权威 | 不自动清理 |
| cache | `/.tower-agent/cache` | 可重建缓存 | `gc_cache` TTL GC |

- 子目录 scope（`/tenants/a`）下五者自动映射为 `/tenants/a/...`；
- temp/config/cache 在只读 workspace scope 下仍可写；
- 五者都有独立配额（`WorkspaceQuota`），不计入 workspace 配额；
- 动态插件通过 `vfs_layout` 或 `vfs_config_root` / `vfs_data_root` / `vfs_cache_root` 获取路径；
- config 不自动清理，cache 可由宿主启动时调用 `gc_vfs_cache` 清理。

命名空间语义详见 [`vfs-namespaces.md`](./vfs-namespaces.md)。

## 分层

```text
tower-agent-vfs
├─ VfsPath                 虚拟绝对路径
├─ MountTable              / → (Backend, prefix, mode)
├─ Workspace               挂载 + 权限 + 能力 + 配额 + 审计 + 命名空间
├─ Backend                 存储抽象
│  ├─ StdFsBackend         本地默认（tokio::fs，直接落宿主目录）
│  └─ OpenDalBackend       Memory / S3 …（optional "opendal" feature）
└─ 工具层                  只依赖 Workspace
   └─ tower-agent-command    cat/grep/sed/find/ls/cp/base64/sha256sum/…（58 个，沙箱的 exec 宿主实现）
```

**`Workspace` 是工作区语义层，`Backend` 是存储抽象**：本地默认用原生 `std::fs`
（真实权限位、流式读写、tmp+rename 原子写）；需要对象存储时启用 `opendal`
feature，把任意 `Operator` 包成 `OpenDalBackend`。wasmtime 解释器走 WASI
（`tower-agent-sandbox::wasi`）；其他只认宿主路径的执行器使用 `Direct` 或物化临时目录。

采用情况：`tools`、`shell`（bashkit `WorkspaceFs`）、`codemode`（命令层 + JS guest）、`monty` 的脚本 OS 调用都已统一走 `Workspace`；
`monty` 的 `/work` 直接映射到工作区根（不再经过宿主执行根路径）。

后端能力覆盖：`read`/`read_range`/`stat`/`list`/`write`/`write_at`/`set_len`/
`create_dir`/`delete`/`rename`/`set_times`/`set_mode`/`symlink`/`read_link`；
不支持的操作返回 `Unsupported`，由上层决定降级或报错。

## 已实现（Phase 1 + 工具/CLI 接线）

- `VfsPath`：`\` 规范化、`.` 折叠、拒绝越根 `..`、`/` 根。
- `MountMode` / `Mount` / `MountTable`：最长前缀匹配、每挂载 prefix、只读模式、重复挂载拒绝。
- `Workspace::local(cwd)`：原生 `StdFsBackend`，root 为 cwd，`host_root()` 供物化 fast path。
- `Workspace::memory()`：`OpenDalBackend`（`services::Memory`，`opendal` feature）。
- `read` / `write` / `stat` / `list` / `create_dir` / `remove` / `rename` / `copy`。
- `WriteOptions { create_parent, overwrite, atomic, if_match }`：
  - `overwrite: false` 映射到 OpenDAL `if_not_exists(true)`，已存在则返回条件失败（默认仍是覆盖，保持历史行为）；
  - `if_match` 走 OpenDAL `write_with().if_match(etag)`；
  - `atomic: true` 在本地后端上是「同目录临时文件 + rename」；OpenDAL 后端由服务端的单对象原子性保证。临时文件/历史遗留的 `.tower-agent-atomic/` 对命名空间隐藏。
- 配额按**当前占用**计算：覆盖成更短内容、删除都会回收；写入前做原子 reservation，并发写不会共同越限（进程内，不持久化）。可用 `Workspace::used_bytes()` 查询。
- `VfsMetadata::last_modified` 是 `Option<SystemTime>`（原生后端来自 `metadata.modified()`，OpenDAL 后端由 `Timestamp` 转换），挂载层取 Unix 秒作为 mtime。
- `WorkspaceCapabilities`：从 `Backend::capabilities()` 读取后端能力，再叠加挂载读写模式。
- 单元测试：路径规范化、挂载最长前缀、Memory 往返、Fs 后端、只读拒绝。
- **七个内置工具都走 `Workspace`**：`read/write/edit/grep/find/ls/command` 的构造器接受 `Workspace`；`command` 直接把 SDK 的 `command` 能力（coreutils 命令集）包成工具。
- `HostPlugins::new(cwd)` 现在构造本地 `Workspace`，`HostPlugins::with_workspace` 供自定义工作区接入。
- **CLI 已接线**：`Session` 持有 `Workspace`；`--mount <dir>[:<guest>][:ro|rw]` 把额外宿主目录挂进工作区（缺省 guest 为 `/mnt/<name>`）；`Session::with_workspace_and_codemode` 是新的装配入口，`cwd` 只作为兼容/显示字段。
- `ConfigScope` 在本地 Fs 工作区继续用规范化 cwd（兼容既有记录），纯虚拟工作区用 `WorkspaceId`。
- **执行根**：`Workspace::execution_root()` 只在「单根挂载 + 可写 + 该挂载的 `host_root` 与工作区根一致」时返回 `Direct`；其他情况返回 `Unsupported`，调用方用 `materialize_execution_root()` 导出到临时目录（`Materialized`，`flush_back` 写回）。**已移除 FUSE/WinFsp 适配器**（`mount-*` feature、`MountFs`、`MountHandle`、`vendor/winfsp-sys`）。
- **执行根接线**：`workspace_root` 宿主函数把 `Direct` 路径（或物化目录）交给动态 shell 插件；shell 用它构造 `Workspace::local`，命令读写仍走 bashkit `WorkspaceFs` → VFS。codemode 的 wasmtime 已走 WASI VFS，不再需要宿主挂载点。
- **权限位**：`VfsMetadata::mode` 在本地 `Fs` 上返回真实 POSIX 权限（含 exec 位）；对象存储为 `None`，回退 0o644/0o755。
- **物化执行根**：`Workspace::materialize` 把任意工作区导出成宿主临时目录（`MaterializedWorkspace`，Drop 自动清理），`flush_back` 写回新增/修改的文件；`ExecutionRoot::Materialized` 与 `Workspace::materialize_execution_root` 让只认宿主路径的执行器可用，本地安全单根工作区仍然直接 `Direct`。
- **monty 文件权限已移出解释器，且已删除 `monty-fs`**：`ModManager` 只保存 `Workspace` 的执行根；`fs::handle_os_call` 直接映射 `OsFunctionCall` 到 `/work`，路径越界/`..` 由宿主拒绝；`ScriptPermissions.fs` 对 monty 不再生效；wasmtime 仅负责 CPU/内存/trap 隔离。
- **能力降级**：`read_range` 在远端不支持 range 时整文件读取再切片；`rename` 跨挂载或后端不支持时退化为 copy + delete；`copy` 支持目录递归；`WriteOptions.if_match` 由后端实现（OpenDAL `write_with.if_match`；原生 `std::fs` 不具备 ETag，报告为不支持）。
- **安全问题**：每个 `Mount` 可携带自己的 `host_root`；`read/read_range/stat/list/write/create_dir/remove/rename/copy/host_path` 全部经过同一个包含性检查（canonicalize 最近存在的祖先），拒绝符号链接逃出**该挂载**的宿主根。工作区根和每个挂载根都拒绝被修改/删除；`rename`/`copy` 拒绝自嵌套。
- **挂载命名空间**：`stat`/`list` 合成挂载点及其祖先目录，隐藏被更深挂载 shadow 的根后端条目；`list` 可递归进入子挂载。存在额外挂载时 `host_path()` 返回 `None`，`find`/`grep` 因此走虚拟路径遍历，不会读到被遮挡的宿主内容。
- **路径解析**：`Workspace::resolve` 把落在某个挂载 `host_root` 之下的宿主绝对路径映射回虚拟路径（最长匹配，嵌套挂载优先于根挂载）；普通绝对路径和相对路径仍按虚拟路径处理。
- **挂载表生命周期**：`Workspace::mounts()` 列出挂载点，`Workspace::unmount(path)` 卸载；根挂载和仍有子挂载的挂载点会被拒绝，避免孤儿挂载。
- **能力**：`WorkspaceCapabilities` 的 `rename`/`copy` 表示逻辑能力（fallback 已实现，可写时恒为 `true`），`native_rename`/`native_copy`/`write_if_not_exists` 反映后端原生支持；`tests/capabilities.rs` 逐项验证声明与实际行为一致。
- **读-改-写**：`Workspace::modify(path, attempts, f)` 在进程内按路径互斥；后端支持 `write_with_if_match` 时再带 ETag 重试（`ConditionNotMatch`），冲突不会被静默覆盖。`edit` 工具已经改用它。
- **物化执行根**：`Workspace::materialize` 把任意工作区导出成宿主临时目录（`MaterializedWorkspace`，Drop 自动清理），`flush_back` 写回新增/修改的文件；`ExecutionRoot::Materialized` 与 `Workspace::materialize_execution_root` 让只认宿主路径的执行器可用，本地安全单根工作区仍然直接 `Direct`。
- **可观测性**：`tracing` 事件覆盖写/删/改名/复制/挂载/配额超限；`audit_sink` 提供结构化审计回调。
- **审计**：`WorkspaceBuilder::audit_sink` 注入回调，`write`/`create_dir`/`remove`/`rename`/`copy`/`mount`/`unmount` 每次尝试（含被拒绝的越权尝试）都会产生 `VfsAuditEvent { operation, path, target }`。
- **并发**：`Workspace` 内部有两层锁——进程级路径锁（「后端作用域 + key」，`Weak` 回收，30s 超时返回 `LockTimeout`）与本地跨进程 `flock`（锁文件在临时目录，advisory）。`write`/`edit`/`remove`/`create_dir`/`rename` 都经过它；同一宿主目录上的多个 `Workspace`（多会话 / subagent）和多个 `tower-agent` 进程不会丢更新。本地后端另有弱 ETag（len+mtime+inode）让 `modify` 发现非协作写者的冲突。`copy` 与读取不加锁。详见 [`vfs-concurrency.md`](./vfs-concurrency.md)。
- **VFS `.gitignore`**：`find` / `grep` 的非宿主分支会加载 Workspace 内的 `.gitignore`，使用 `ignore::gitignore` 匹配虚拟路径；深层规则优先，支持 `!` 取反。

## 未实现（后续阶段）

1. **axum 示例**：`Workspace::memory()` / S3 per-tenant、上传下载、配额、快照。
2. **P2 剩余项**：axum per-tenant registry、配额持久化、上传下载、快照/回滚。
4. **P1 剩余项**：Windows 的跨进程锁（`LockFileEx`）尚未实现；OpenDAL 后端在支持 `write_with_if_match` 时已有条件写。非 UTF-8 的完整支持仍受限于 UTF-8 虚拟路径。

## 约束

- 对象存储没有真正的目录、硬链接、POSIX 权限；`create_dir` 可能 no-op，`rename` 可能非原子；`rmdir` 非空时返回 `DirectoryNotEmpty`（ENOTEMPTY），空目录用递归删除以清理对象存储的目录标记。
- 包含性检查只认 `Mount::with_host_root`（`WorkspaceBuilder::host_root` 仅用于 `host_root()` 查询与物化 fast path）；手工构造本地工作区必须用 `add_mount` + `with_host_root`。
- 符号链接包含性检查是「最佳努力」：canonicalize 与随后 I/O 之间仍有 TOCTOU 窗口，且不阻止挂载内部的硬链接。
- 配额是进程内计数，不随重启持久化，也不统计既有文件；跨进程共享同一工作区时不会互相约束。
- `write` 是整对象覆盖，不支持随机写；`edit` 用 read-modify-write，没有 CAS（只有进程内按文件串行）。
- 虚拟路径是 UTF-8 字符串，非 UTF-8 文件名无法表示：原生后端列目录时直接跳过这类名字（不做有损折叠）。
- Windows 保留名（`CON`/`NUL` 等）在 Windows 构建上由 `VfsPath::parse` 拒绝；非 Windows 构建允许（宿主文件系统本身允许）。
- 绝对路径仍按虚拟路径解析（宿主路径只能通过 `host_path()` 获取）。
- `WorkspaceId::memory()` 固定为 `"memory"`，多个内存工作区会共享同一个 `ConfigScope`。
- `Workspace` 是 cheap clone；挂载表用 `RwLock`，运行时可以追加授权挂载。
