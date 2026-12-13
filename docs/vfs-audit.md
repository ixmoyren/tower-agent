# tower-agent-vfs 审计与整改计划

状态：**（历史记录：文中 `tower-agent-plugin-tools` 已于 2026-12 并入 `tower-agent-command`）P0 全部完成，P1 全部完成，P2 部分完成（materializer 已落地；FUSE/WinFsp 适配器已于 2026-11 移除，下文挂载内容仅作历史记录）**。本文记录对 `crates/tower-agent-vfs` 及其接线（CLI / 工具 / monty）的设计审计、已验证缺陷和整改顺序；结论已回写到 [`vfs.md`](./vfs.md)。

审计时间：2026-11-01。进度与验证命令结果见第 4 节执行记录。整改完成后的再次审查（设计与各 crate 采用度）见 [`vfs-review.md`](./vfs-review.md)。

> 说明：第 0、1 节保留**修复前**的审计原文，用于说明问题来源；其中列出的缺陷除特别标注外均已在第 2、4 节对应步骤修复。

## 0. 总体判断

分层方向正确：OpenDAL 做存储抽象，`Workspace` 做工作区语义，FUSE/WinFsp 做宿主投影。但当前实现更接近 **Phase 1 alpha**，不能按文档里的“Phase 1 已落地”理解：

- 默认 feature 的单测可以通过，但 `mount-unix` 目前编译不过；`mount-windows` 没有构建验证。
- 路径包含性只覆盖少数操作，且只覆盖根挂载；嵌套挂载没有自己的 host root。
- 执行根仍直接暴露宿主目录，shell/monty 看不到挂载表，也绕过只读、配额和 symlink 检查。
- 挂载层是“路径 API + 整文件缓冲”，不满足 create/truncate/stat/fsync 等基本 POSIX 语义。
- 配额、能力、审计没有形成统一强制入口。

## 1. 已验证的缺陷

以下问题除特别说明外，均用临时集成测试在本机验证过（测试已删除，不留在仓库）。

### P0-1 路径包含性不是统一入口

- `read_range()` 没有调用 `ensure_host_contained()`。
- `create_dir()`、`remove()`、`rename()`、`copy()` 也没有检查。
- `ensure_host_contained()` 只读取 `Workspace` 的根 `host_root`，通过 `mount_host()` 挂进来的目录没有独立 host root。

实测：

- `read_range()` 通过 symlink 读到工作区外的 secret。
- `remove()` 通过 symlink 删除了工作区外的文件。
- 通过 symlink 写 `link/newdir/file`，在工作区外创建了目录和文件。
- 在 `/data` 挂载另一个宿主目录后，`/data/link/secret` 读到该宿主目录外的 secret。

相关位置：`workspace.rs` 的 `read_range`、`ensure_host_contained`、`create_dir`、`remove`、`rename`、`copy`；`mount.rs` 的 `Mount`/`Resolved`。

### P0-2 根路径与 mount 根没有保护

- `remove("/", true)` 对含内容的工作区会删除全部内容并返回 `Ok`。
- `create_dir("/")` 会创建 `Unknown` mode 的根 entry；之后再 `remove("/", true)` 会在 OpenDAL 内部 panic。
- `rename`/`copy` 没有拒绝根或 mount 根作为源/目标。

### P0-3 mount feature 编译失败

`cargo check -p tower-agent-vfs --features mount-unix` 报 10 个错误：

- `fuse3::path::reply::SetAttr` 不存在（应为 `fuse3::path::SetAttr`）。
- `unsafe_code = deny` 拒绝 `libc::getuid/getgid`。
- `VfsError` 没有到 `fuse3::Errno` 的转换。
- `ReplyData.data` 需要 `Bytes`，当前传 `Vec<u8>`。

`mount-windows` 在 Linux 上无法交叉验证；没有 Windows CI。

### P0-4 卸载会删除用户 mountpoint

`MountHandle` 的 Drop 无条件 `remove_dir_all(mountpoint)`：

- 调用方传入已有目录时，卸载后会删掉目录原有内容。
- `fusermount3 -u` 失败（busy）时，会通过仍然挂载的 FUSE 递归删除工作区内容。
- WinFsp 适配器同样 `remove_dir_all`；Windows 上传入盘符或已有目录时风险更大。

### P0-5 mount 的 create/truncate 语义错误

- `OpenDalMountFs::open(read=true, write=true, truncate=true)` 会先 `workspace.read()`；新文件直接 `NotFound`，所以 FUSE/WinFsp 的 `create` 无法创建新文件。
- `set_len` 直接改 Workspace 对象，但同一 handle 的 dirty buffer 还在；`release` 时旧 buffer 整文件写回，truncate 丢失。
- `rmdir` 直接递归删除非空目录并返回 `Ok`，违反 POSIX `ENOTEMPTY`。

### P0-6 rename/copy 允许进入自己的子树

`rename("/d", "/d/sub")` 返回 `Ok`，随后源和目标的文件都消失。`copy`/`rename` 没有 same-path/descendant 保护；跨 mount 的 copy+delete fallback 也没有回滚。

### P1 级问题

- 挂载点目录不可见：`stat("/mnt")` 为 `NotFound`，`list("/")` 为空，FUSE `lookup` 也无法逐级进入。
- 本地 `execution_root()` 直接返回宿主根；shell/monty 看不到额外挂载，也绕过 VFS 检查。
- `WriteOptions.overwrite` 默认 `false` 但实现永远覆盖；`atomic` 被静默忽略（`write` 工具传了 `atomic: true`）。
- 配额是累计写入，删除不回收；并发检查不是原子的。
- `Memory` 的 `rename`/`copy` capability 报 false，但 fallback 实际可用；工具层没有消费 capability。
- `last_modified` 存成字符串，mount 层用 `parse::<i64>()` 永远失败，FUSE 把 mtime 显示为当前时间。
- 工具描述支持“absolute path”，但 `VfsPath::parse` 把宿主绝对路径当虚拟路径。
- FUSE 路径转换使用 `to_string_lossy()`，非 UTF-8 文件名可能映射到错误文件。
- write/edit 的 mutation queue 各自独立；edit 是 read-modify-write，没有 CAS。
- `WorkspaceId::memory()` 固定为 `"memory"`，多个内存工作区共享 ConfigScope。
- `WorkspaceBuilder::host_root` 是公开 setter，memory 工作区可被误标成 host root。
- `find`/`grep` 的 host fast path 绕过包含性检查，也看不到额外挂载。
- 错误类型缺少 `AlreadyExists`/`IsADirectory`/`NotEmpty`/`PreconditionFailed` 等。
- 没有 Reader/Writer 流式接口、读大小上限、tracing/audit。

## 2. 整改顺序

### P0（边界正确、不丢数据）

- [x] P0-1 统一包含性检查：每条 `Mount` 保存 `host_root`；所有操作经过同一检查；修复嵌套挂载和 TOCTOU 风险（至少拒绝 symlink 逃逸）。
- [x] P0-2 拒绝根/mount 根的 mutating 操作；拒绝 `rename`/`copy` 的 self/descendant。
- [x] P0-3 修复 `mount-unix` 编译；新增 `.github/workflows/ci.yml`（Linux 跑 `--features mount-unix` 测试，Windows 跑 `--features mount-windows` 编译检查）。本机仍未装 Windows target，Windows 侧只保证 CI 覆盖；另有 best-effort 的 `fuse-runtime` job 跑真实挂载测试（失败不阻塞合并）。
- [x] P0-4 mountpoint 生命周期：只清理库自己创建的临时目录；卸载失败不删除；卸载移到独立线程并带超时（`MountHandle::unmount_async`、`DEFAULT_UNMOUNT_TIMEOUT`），Drop 超时后不再阻塞调用方。
- [x] P0-5 修复 MountFs 的 open/create/truncate/set_len/rmdir 语义，补回归测试。
- [x] P0-6 执行根策略：只有“单根挂载、可写、无额外 mount”才允许 `Direct`；否则走 mount/materializer。

### P1（补齐工作区语义）

- [x] 挂载点目录合成、跨 mount 的 `list`/`stat`/`lookup`、`mounts()`/`unmount()` 生命周期。
- [x] 实现 `overwrite`/`atomic`/`if_none_match`，接入 OpenDAL `if_match`（Reader/Writer、retry/timeout 层仍在 P2）。
- [x] 配额改为当前 usage + 原子 reservation；能力区分 logical/native；审计回调（`WorkspaceBuilder::audit_sink`）+ `tracing` 事件。
- [x] `last_modified` 类型化；Windows 保留名在 `VfsPath::parse` 拒绝；`VfsMetadata::mode` 带 POSIX/exec 位（本地 Fs）；FUSE 适配器拒绝非 UTF-8 文件名（`EILSEQ`）。
- [x] 统一绝对路径解析；`host_path` 的 containment 已在 P0-1 修复；共享 mutation queue；`Workspace::modify` 的读-改-写（进程内路径互斥 + 后端支持时 `if_match` 重试）。
- [x] 补测试矩阵和文档（`audit`/`capabilities`/`cas`/`materialize`/`namespace`/`paths`/`security` 七个集成测试文件 + `vfs.md` 已按 alpha 现状修订）。

### P2（产品化）

- [ ] axum per-tenant registry、配额持久化、上传下载、快照/回滚（本仓库目前没有 axum 依赖，未开始）。
- [x] materializer：`Workspace::materialize` / `materialize_execution_root`（只读导出 + `flush_back` 写回），`ExecutionRoot::Materialized`；monty 的 `mount_workspace_or_materialize` 已接线。
- [x] FUSE 的 `opendir`/`readdirplus`/flush/`statfs`/权限位；Windows 侧仍未运行时验证，`access`/`cleanup` 未实现（内核可退化）。

## 3. 验收命令

```sh
cargo test -p tower-agent-vfs
cargo check -p tower-agent-vfs --features mount-unix
cargo test -p tower-agent-vfs --features mount-unix
cargo test --workspace
```

FUSE/WinFsp 的运行时验证需要平台环境；至少在 CI 中保证 feature 编译不被遗漏。

## 4. 执行记录

| 日期 | 步骤 | 结果 |
|------|------|------|
| 2026-11-01 | 审计 | 发现问题并记录，见上 |
| 2026-11-01 | P0-1 统一包含性 | `Mount`/`Resolved` 增加 `host_root`；`Workspace` 新增 `ensure_contained`（按每个挂载自己的 host root canonicalize，含“向上找首个存在的祖先”防 TOCTOU）与 `ensure_not_root`；`read/read_range/stat/list/write/create_dir/remove/rename/copy/host_path` 全部接入。`ensure_host_contained` 旧实现删除。 |
| 2026-11-01 | P0-2 根保护 | 根与 mount 根的 mutating 操作返回 `InvalidPath`；`rename`/`copy` 拒绝 `from == to` 之外的 self/descendant（`to.starts_with_mount(from)` → `InvalidPath`），`from == to` 直接返回 `Ok`。 |
| 2026-11-01 | P0-3 mount feature | `fuse3` 适配改用 `fuse3::SetAttr`、`rustix::process::getuid/getgid`（`unsafe_code = "deny"` 下可用），补 `impl From<VfsError> for fuse3::Errno`；`mount-unix = ["dep:fuse3", "dep:rustix"]`。`cargo check -p tower-agent-vfs --features mount-unix` 通过。Windows 侧 `winfsp_init()` 上报错误，但未做交叉编译验证（target 未安装）。 |
| 2026-11-01 | P0-4 mountpoint 生命周期 | 新增 `prepare_mountpoint()`：库自建临时目录才标记 owned 并在卸载成功后 `remove_dir`；卸载失败只告警并保留目录，绝不 `remove_dir_all`；显式路径必须已存在。异步卸载/超时仍未实现。 |
| 2026-11-01 | P0-5 MountFs 语义 | `open(&self, path, read, write, truncate, create)` 支持 create/O_TRUNC，缺文件且不带 create 返回 `NotFound`；`read`/`write` 带越界检查，dirty handle 有合成属性；`flush` 落盘；`set_len` 同步所有打开句柄；`rmdir` 非空返回新增的 `DirectoryNotEmpty`（映射 `ENOTEMPTY`）；`statfs` 补齐。新增回归测试 8 项。 |
| 2026-11-01 | P0-6 执行根策略 | `execution_root()`/`mount_execution_root()` 先走 `direct_execution_root()`：仅当单根挂载、根挂载可写、且该挂载 `host_root` 与工作区根一致时返回 `Direct`，否则 `Unsupported`，强制调用方走 `mount_execution_root()`。 |
| 2026-11-01 | P1 首批：挂载命名空间 | `stat`/`list` 合成挂载点及其祖先目录（`is_namespace_dir`/`child_mount_dirs`/`synthetic_dir`），隐藏被更深挂载 shadow 的根后端条目（`is_shadowed_by_child_mount`），递归 `list` 进入子挂载（`Box::pin` 打破递归 future）；有额外挂载时 `host_path()` 返回 `None`，迫使 find/grep 走虚拟路径遍历。`stat`/`remove` 对 NotFound 回退 `"{key}/"`，`list` 统一用 `"{key}/"`。新增 `tests/namespace.rs` 3 项与单元测试 1 项。 |
| 2026-11-01 | P1 写语义 | `WriteOptions` 新增显式 `Default`（`overwrite: true` 保持历史行为）；`overwrite: false` 映射 OpenDAL `if_not_exists(true)`，与 `if_match`/`atomic` 互斥时返回 `InvalidPath`；`if_match` 走 `write_with().if_match(etag)`。`Workspace::local` 的 `Fs` 后端设置 `atomic_write_dir`（工作区内 `.tower-agent-atomic/`），`atomic: true` 因此真正原子；该目录在 `stat`/`list` 中被隐藏（`is_hidden_internal`）。新增回归测试 4 项（overwrite 拒绝/创建、原子写、隐藏临时目录）。 |
| 2026-11-01 | P1 配额 | 配额语义从「累计写入」改为「当前占用」：`used_bytes` 公开查询，覆盖成更短内容按带符号 delta 回收，删除回收；写入前 `reserve_quota` 用 CAS 原子预留，失败 `release_quota`，成功 `commit_quota`。新增 `quota_counts_usage_and_reclaims_on_delete`。 |
| 2026-11-01 | P1 元数据 | `VfsMetadata::last_modified` 从 `Option<String>` 改为 `Option<opendal::raw::Timestamp>`；`mounting.rs` 的 mtime 直接取 `into_inner().as_second()`，不再依赖 `parse::<i64>()`。 |
| 2026-11-01 | P1 路径与挂载表 | `Workspace::resolve` 现在把落在某个挂载 `host_root` 之下的宿主绝对路径映射回虚拟路径（最长匹配、Windows 大小写折叠只用于比较）；新增 `Workspace::mounts()` 与 `Workspace::unmount()`，`MountTable::remove` 拒绝根挂载和仍有子挂载的挂载点。新增 `tests/paths.rs` 4 项。 |
| 2026-11-01 | P1 并发与能力 | `edit`/`write` 插件现在共用同一个 `FileMutationQueue`（新增 `create_*_tool_with_queue`、`with_queue`、`queue()`），避免 read-modify-write 与整文件覆盖互相丢更新；`WorkspaceCapabilities` 拆分逻辑能力与 `native_rename`/`native_copy`/`write_if_not_exists`，`rename`/`copy` 在可写时恒为逻辑可用（fallback 已实现）。 |
| 2026-11-01 | P1 审计 | 新增 `VfsAuditEvent` / `AuditSink` 与 `WorkspaceBuilder::audit_sink`；`write`/`create_dir`/`remove`/`rename`/`copy`/`mount`/`unmount` 入口触发（含被拒绝的尝试），组合操作内部复用 `write_inner` 避免重复子事件。新增 `tests/audit.rs` 2 项。 |
| 2026-11-01 | P1 文件名与文档 | `VfsPath::parse` 在 Windows 上拒绝 `CON`/`PRN`/`AUX`/`NUL`/`COM1-9`/`LPT1-9`（含带扩展名与尾随空格的形式，`COM0` 放行）；`vfs.md` 从「Phase 1 已落地」降级为 alpha，补齐 symlink 包含性、挂载命名空间、配额语义、mountpoint 生命周期、绝对路径解析、审计与并发约束。 |
| 2026-11-01 | P2 materializer 接线 | `ModManager::mount_workspace_or_materialize` 在 `execution_root()` 不可用时回退到物化执行根（`WorkspaceMount` 说明来源），`flush_materialized_workspace` 把脚本改动写回；新增 3 项单测。CLI 的 `expect` 文案同步更新。 |
| 2026-11-01 | P2 materializer | 新增 `MaterializeOptions`/`MaterializedWorkspace`/`MaterializeReport`：`Workspace::materialize` 按递归 `list` 重建目录树并写文件（保留 POSIX 权限位），`flush_back` 只写回新增/变化文件（不删除）、只读导出拒绝写回，Drop 清理临时目录；`ExecutionRoot::Materialized` + `Workspace::materialize_execution_root`。新增 `tests/materialize.rs` 7 项。 |
| 2026-11-01 | P1 收尾 | `Workspace::modify`（CAS：进程内按路径互斥 + 后端支持 `if_match` 时带 ETag 重试，`ConditionNotMatch` 新错误变体映射 EAGAIN）；`VfsMetadata::mode` 与挂载层权限位；FUSE `path_from_os` 对非 UTF-8 返回 `EILSEQ`；`tracing` 事件接入写/删/改名/复制/挂载；`MountHandle` 卸载超时与 `unmount_async`；新增 `.github/workflows/ci.yml`；新增 `tests/cas.rs` 4 项、`tests/capabilities.rs` 3 项、`tests/paths.rs` 1 项、`mounting` 卸载单测 3 项；`edit` 工具改用 `Workspace::modify`。 |
| 2026-11-01 | FUSE 运行时验证 | 开发机装好 `fusermount3` 后跑通真实挂载。修复三个只有运行时才暴露的问题：① `fuse3` 未启用 `unprivileged` feature，非 root 直接 `mount(2)` 得到 EPERM；② 缺 `opendir`/`readdirplus`，`read_dir` 直接 ENOSYS；③ busy 挂载点卸载失败。对应改动：非 root 走 `mount_with_unprivileged`、实现 `opendir`/`readdirplus` 并返回 `.`/`..`、卸载失败退化为 `fusermount3 -u -z`。新增 `tests/fuse_runtime.rs` 6 项（`#[ignore]`）：读写、mkdir/readdir/rmdir、rename、truncate、O_TRUNC、删除、只读拒绝、300 KiB 多块写、追加写、busy 挂载点卸载、shell 在挂载点内执行、嵌套挂载可见性；连续 3 次运行全绿、无残留挂载。 |
| 2026-11-01 | 验证（最终） | `cargo clippy -p tower-agent-vfs -p tower-agent-plugin-tools -p tower-agent-plugin-monty --all-targets`（含 `--features mount-unix`）无警告。`cargo test -p tower-agent-vfs`：lib 25 + `audit` 2 + `capabilities` 3 + `cas` 4 + `materialize` 7 + `namespace` 3 + `paths` 5 + `security` 13 = 62 项全过；`cargo test -p tower-agent-vfs --features mount-unix` 同上。`cargo test -p tower-agent-plugin-monty` 32 项、`cargo test -p tower-agent-plugin-tools` 37+13 项全过。`cargo test --workspace --no-fail-fast`：全部测试目标 `ok`，0 失败（含 doc-tests）。`cargo test -p tower-agent-vfs --features mount-unix --test fuse_runtime -- --ignored`：6 项真实 FUSE 挂载测试通过（连续 3 次，无残留挂载）。 |
