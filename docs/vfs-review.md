# tower-agent VFS 复审（设计与采用度）

复审时间：2026-11-01（在 [`vfs-audit.md`](./vfs-audit.md) 整改完成之后）。
范围：`crates/tower-agent-vfs` 的设计与实现，以及所有 crate 对它的采用程度。

> 现状（2026-11）：FUSE/WinFsp 适配器已移除，本文中的挂载相关内容仅作历史记录；`tower-agent-vfs` 已并入 `tower-agent-sandbox`（`vfs`/`wasm`/`wasi` 三个模块），本文保留为历史复审记录；命令中的 crate 名已过时。
方法：读代码（vfs 源码 4.4k 行 + 各 crate 调用点）、真实 FUSE 挂载、定向探针（临时测试，已删除）。

## 1. 结论

**分层设计成立**：`VfsPath` → `MountTable` → `Workspace`（语义/配额/审计）→ `MountFs`（POSIX 投影）→ `ExecutionRoot`（宿主执行）这条链没有互相渗透，OpenDAL 仍是唯一存储抽象。命名空间合成、每挂载 host root 的包含性检查、CAS、配额、审计、materializer 都已落地且有回归测试。

**但“强制点”仍不统一**：`Workspace` 的边界只在工具与挂载层生效；凡是需要“宿主目录”的执行器（shell、monty、codemode）都绕开 VFS 直接操作宿主路径，只读挂载、配额、审计、符号链接包含性在这些路径上不成立。这是本次复审最主要的结论（详见第 3 节矩阵）。

本次复审修复 9 个实现缺陷（第 2 节），并把 shell / wasmtime 接到执行根（第 4 节第 1、2 项的接线部分）；并发模型单独见 [`vfs-concurrency.md`](./vfs-concurrency.md)。

## 2. 已修复（本次复审）

| # | 问题 | 证据 | 修复 |
|---|---|---|---|
| 1 | 配额的原子预留在提前返回时泄漏 | 配额 10、文件 1 字节，带互斥选项写 5 字节 → `used_bytes` 从 1 变 5（文件仍是 1 字节） | 把选项校验与 `create_parent` 移到 `reserve_quota` 之前；预留后只允许 commit/release |
| 2 | FUSE 目录项 `.`/`..` 重复 | `MountFs::readdir` 与 fuse3 适配器各加一次 | 只保留 `MountFs` 层，适配器直接使用；FUSE 运行态用 `ls -a` 断言各出现一次 |
| 3 | 删除“包含挂载的目录”会留下孤儿挂载 | `remove("/a", true)` 返回 `Ok`，`/a/b` 仍挂载、根后端内容已删 | 新增 `VfsError::MountHasChildren`，删除前检查子挂载 |
| 4 | 递归删除不回收配额 | 写 10 字节到 `d/`，`remove("d", true)` 后 `used_bytes` 仍为 10 | 递归删除前按“本挂载内文件”求和，成功后扣减 |
| 5 | `list` 一个文件返回空列表 | `list("/f.txt")` → `Ok([])`，与“空目录”无法区分 | 空结果 + `stat` 是文件 → `VfsError::NotADirectory`（映射 `ENOTDIR`） |
| 6 | 非递归删除目录语义不一致 | Memory：`Ok` 但目录仍在；Fs：`Backend(directory not empty)` | 目录非空 → `DirectoryNotEmpty`；空目录 → 递归删除清理 `d/` 标记 |
| 7 | `statfs` 总容量只有 4 KiB | `blocks: 1`（`df` 显示 4 KiB） | 有配额按配额、无配额按 1 TiB 报告，`df -k` 断言可用容量 |
| 8 | `MountFs::flush` 与并发写竞争 | flush 快照写回后无条件 `dirty=false`，会丢快照之后到达的写 | 句柄加 `generation`，只有未变化时才清 dirty |
| 9 | `modify` 的路径锁表无限增长 | 每个出现过的路径留一个 `Arc<Mutex>` | 表超过 1024 项时清理无持有者的条目 |

回归测试：`security.rs` +5、`mounting.rs` 单测 +1、`fuse_runtime.rs` 增加 `ls -a`/`df` 断言。

## 3. 各 crate 采用程度

图例：● 完全走 VFS；◐ 部分走 VFS/有宿主旁路；○ 不使用；— 不涉及文件系统。

| crate | 依赖 vfs | 采用方式 | 程度 | 缺口 |
|---|---|---|---|---|
| `tower-agent-vfs` | 本体 | 定义 `Workspace`/`MountTable`/`MountFs`/`ExecutionRoot`/materializer | ● | 见第 4 节 |
| `tower-agent-command`（原 plugin-tools） | 是 | `read/write/edit/ls` 全部走 `Workspace`；`write` 用 `atomic` + `write_with`，`edit` 用 `Workspace::modify`（CAS），`create_parent` 走 VFS | ● | `find`/`grep` 在“无额外挂载”时用 `host_path()` 走 `ignore` 遍历，绕过审计/配额（只读，风险低）；`read` 整文件读取，未用 `read_range` |
| `tower-agent-plugin-monty` | 是 | 通过 `ExecutionRoot` 拿 `/work`；本地单根 → `Direct`，其余 → `Materialized`；`mount_workspace_or_materialize` + `flush_materialized_workspace` | ◐ | `fs.rs` 直接 `std::fs`，路径只做词法包含（`root.join` + `starts_with`），符号链接可逃逸；只读工作区物化后仍可写（写后丢弃） |
| `tower-agent-plugin-rquickjs`（codemode） | 否 | 把执行根（可含 FUSE 挂载点）**只读**挂进 wasm `/work`；挂载来自 `codemode::Mount` | ◐ | 执行根可见 VFS 挂载视图；但 codemode 的额外挂载仍是独立配置，配额/审计不可见 |
| `tower-agent-plugin-shell` | 否（经宿主函数） | brush shell；每次调用前通过宿主函数 `workspace_root` 把 cwd 切到执行根 | ◐ | 执行根是 FUSE 挂载点时，写入经 `MountFs` → `Workspace`，配额/审计/只读全部生效；回退到 `Direct`（宿主目录）时绕过 VFS（见第 4 节） |
| `tower-agent-cli` | 是 | `build_workspace(cwd, --mount)` 构造工作区；`--features fuse` 时 `mount_execution_root()` 并把挂载点交给 shell/codemode；`Session` 持有 `Workspace` 与执行根 | ●（带 fuse） | 默认构建（无 `fuse`）仍回退宿主目录 |
| `tower-agent`（assembly） | 是 | `HostPlugins` 持有 `Workspace` 与 `exec_root`；`host()` 把执行根注入 `Host` 和 codemode | ◐ | 非本地工作区（Memory/S3）仍被 `with_workspace` 拒绝；未调用 `with_exec_root` 的宿主回退 `cwd` |
| `tower-agent-plugin-sdk` | 否 | codemode 会话根与 `Mount`（宿主目录） | — | 与 VFS 无交集 |
| `tower-agent-core` / `runtime` / `protocol` / `provider` / `plugin` / `plugin-host` / `mcp` / `turso` / `ui` / `tui` / `plugin-providers` | 否 | 不接触文件系统或只接触自己的配置目录 | — | 无需接入 |

统计：19 个 crate 中 **5 个**依赖 `tower-agent-vfs`（vfs 自身、tools、monty、cli、tower-agent）；其中真正“每次都经过 VFS”的只有 tools；monty 走执行根；cli/assembly 只做装配。

## 4. 风险与接线

### 已接线（本次）

1. **shell 与 wasmtime 现在使用执行根**。`Host` 新增宿主函数 `workspace_root`；`HostPlugins::with_exec_root` 把执行根注入宿主；shell 插件的 worker 在每次调用前把 cwd 切到该路径，codemode 的 `/work` 也用它。CLI 在 `--features fuse` 下会先 `mount_execution_root()`（额外挂载时得到 FUSE 挂载点），失败时回退宿主目录。
   验证：
   - `cargo test -p tower-agent-cli --features fuse --bin tower-agent execution_root -- --ignored`：真实 FUSE 挂载，`/data/note.txt` 经挂载点可见；
   - `TPA_SHELL_PLUGIN=target/debug/libtower_agent_plugin_shell.so cargo test -p tower-agent-plugin --features dynamic --test shell_dynamic`：加载真实 shell 动态库，`pwd` 输出宿主提供的执行根（不是进程 cwd）；
   - `tower-agent-plugin-host` 的 `bridge_answers_workspace_root` 覆盖插件→宿主的同步查询（`AbiHostCall` → `AbiHostResult`）。
   注意：默认构建不带 FUSE；非 CLI 宿主（axum、测试）需要自己调用 `mount_execution_root()` 并传给 `HostPlugins::with_exec_root`。
   **写入是否记账取决于执行根形态**：FUSE 挂载点上的写入经 `MountFs` 缓冲后调用 `Workspace::write`，因此配额（`used_bytes`）和审计事件都生效——`mount_quota.rs` 断言了 `used_bytes == 5`、存在 `write /a.txt` 事件、超额写入返回 `ENOSPC` 且不落数据。`Direct`（单根本地工作区、无额外挂载）直接给宿主目录，外部进程绕过 VFS 的配额/审计/只读检查，这是 `Direct` 的固有代价。
### P0（安全性/一致性）

2. **monty `fs.rs` 的符号链接逃逸**。`path_arg` 只做词法检查；执行根里若有一个指向外部的 symlink（本地工作区很常见），脚本可通过 `/work/link/secret` 读到工作区外文件。建议：复用 `Workspace::ensure_contained` 的 canonicalize 逻辑，或在 `Direct` 根上先做一次包含性校验。
3. **只读工作区在 monty 里“写得进去但被丢弃”**。`materialize` 出来的副本总是可写，`read_only` 只阻止 `flush_back`；脚本的写操作成功返回，用户却看不到落盘。建议：物化只读时把文件设为 0o444，或把 `flush_back` 的拒绝提前成写失败。

### P1（语义）

4. **codemode 与 VFS 脱节（部分）**：额外挂载、只读模式、配额、审计对 codemode 不可见；`assembly` 也因缺少 host root 拒绝非本地工作区。建议：codemode 的 `/work` 改用 `materialize_execution_root()` 的结果，并把 VFS 挂载表映射成 codemode `Mount`。
5. **跨挂载 copy/rename 不保留属性，且无回滚**：copy 逐文件读写（丢 mode/mtime），rename 失败时可能留下副本。建议：copy 复用 `VfsMetadata::mode`，rename 记录已完成步骤并在失败时清理。
6. **`find`/`grep` 的宿主快路径**：绕过审计与配额（只读），且与 VFS 的 `list` 行为（隐藏内部目录、命名空间合成）不同。建议：至少在快路径上写审计事件，或在有 `audit_sink` 时禁用快路径。

### P2（性能/体验）

7. **`MountFs` 是“整文件缓冲”**：`open` 读入整个文件，`flush`/`release` 重写整个对象；大文件（100 MB+）会带来内存峰值和写放大。这是当前 FUSE/WinFsp 适配的结构性限制，若要产品化应改为按块/按区间读写或直接走 materializer。
8. `materialize` 全量读入内存逐文件写，超大工作区会 OOM；`flush_back` 不删除工作区多出的文件（已文档化）。
9. `Workspace::resolve` 对“宿主绝对路径”和“虚拟绝对路径”存在歧义（同名时会映射到宿主解释），已在文档标注。
10. `used_bytes` 不含工作区既有内容（只统计本进程写入），重启后配额从 0 开始。

## 5. 建议的下一步

1. 给 monty `fs.rs` 加包含性校验（P0，安全）。
2. non-CLI 宿主（axum）也走 `mount_execution_root()` + `with_exec_root`（P0，把接线推广到所有宿主）。
3. codemode 接 materializer / VFS 挂载表（P1）。
4. copy/rename 属性保留与回滚（P1）。
5. 评估 `MountFs` 大文件策略（P2）。

## 6. 验证

```sh
cargo test -p tower-agent-vfs                     # lib 26 + 7 套集成（audit/capabilities/cas/materialize/namespace/paths/security）
cargo test -p tower-agent-vfs --features mount-unix --test fuse_runtime -- --ignored   # 6 项真实挂载
cargo test --workspace --no-fail-fast
cargo clippy -p tower-agent-vfs --all-targets --features mount-unix
```

结果：全部通过，`mount | grep tower-agent-vfs` 无残留；clippy 无警告。

## 7. 第二轮复审（2026-11-02）

重点检查最近改动（执行根接线、挂载配额、命名空间合成）之后的回归与遗漏。又修了 9 处：

| # | 问题 | 证据 | 修复 |
|---|---|---|---|
| 1 | `list` 对不存在路径返回 `Ok([])` | Memory/Fs 对缺失路径的 `list` 都是空列表，“不存在”和“空目录”无法区分 | 空结果且非合成目录时 `stat` 判定：文件 → `NotADirectory`，缺失 → `NotFound` |
| 2 | `copy`/`rename` 写进含只读子挂载的目标会中途失败 | 复制 `/a` → `/b`（`/b/ro` 只读）时，前面的文件已写入，之后才报错，留下半成品 | 新增 `ensure_destination_writable`，复制前检查目标子树的挂载模式 |
| 3 | `materialize` 写回缺父目录 | 副本里新建 `new/nested/file` 后 `flush_back` 在本地 Fs 上失败（父目录不存在） | `flush_back` 改用 `create_parent: true` |
| 4 | FUSE `create` 把 open flags 原样回给内核 | `O_WRONLY=1` 与 `FOPEN_DIRECT_IO=1` 位重叠，可能意外开启 direct IO | `ReplyCreated.flags = 0` |
| 5 | FUSE 目录项名用 `to_string_lossy` | 非 UTF-8 文件名会被折叠成另一个路径（例如 unlink 到错文件） | 新增 `join_name`：非 UTF-8 → `EILSEQ`；`MountFs::lookup` 同样严格 |
| 6 | `unlink` 可能删掉目录 | 内核不应对目录发 unlink，但并发/异常下会落到 `remove(path,false)`（空目录会被删） | 先 `stat`：目录 → `IsADirectory`（`EISDIR`） |
| 7 | 删除既有内容导致 `used_bytes` 下溢 | `used_bytes` 只统计本进程写入；删除一个外部创建的大文件时 `fetch_sub` 回绕成 `u64::MAX` | 改为饱和 `try_update` |
| 8 | OpenDAL 的目录错误都落到 `Backend` | `read(dir)`/`list(file)` 报 `Backend(...)`，工具错误码显示 EIO | 新增 `VfsError::IsADirectory`，`IsADirectory`/`NotADirectory` 分别映射 `EISDIR`/`ENOTDIR` |
| 9 | `remove` 对同一路径 stat 两次、`set_len` 有冗余分支、两处 clippy 告警 | 可读性/静态检查 | 合并为一次 stat、清理冗余分支与告警 |

新增回归测试 4 项：`list` 缺失路径、只读子挂载复制预检、`flush_back` 建父目录、外部内容删除不下溢。

### 仍然存在（按优先级）

1. **Windows 适配器错误映射粗糙**：WinFsp 几乎所有失败都返回 `STATUS_OBJECT_NAME_NOT_FOUND`（读写只读挂载、配额超限都报“找不到”）；`get_volume_info` 固定 1 GiB。没有 Windows 运行环境，本轮未改。
2. **`Direct` 执行根绕过配额/审计**（见第 4 节）：单根本地工作区直接给宿主目录，shell/monty 的写不记账。
3. **`copy` 语义**：不保留 mode/mtime，目标目录已存在时静默合并，失败无回滚。
4. **`MountFs` 整文件缓冲**：大文件 `open` 读全量、`flush` 重写整对象。
5. **`setattr` 静默忽略 chmod/chown/utimes**：返回当前属性，调用方以为成功。
6. **`materialize` 全量内存**：逐文件 `read` 后写盘，超大工作区有 OOM 风险。
7. **运行时挂载不做 I/O 校验**：`Workspace::mount` 允许把新挂载放到一个已存在的文件路径上，直到第一次访问才报错。

### 验证

```sh
cargo test -p tower-agent-vfs --features mount-unix      # lib 26 + 7 套集成
cargo test -p tower-agent-vfs --features mount-unix --test fuse_runtime -- --ignored
cargo test -p tower-agent-vfs --features mount-unix --test mount_quota -- --ignored
cargo test --workspace --no-fail-fast
cargo clippy -p tower-agent-vfs -p tower-agent-command --all-targets --features tower-agent-vfs/mount-unix
```

结果：全部通过；`mount | grep tower-agent-vfs` 无残留；clippy 零警告。

## 8. 后端抽象重构（2026-11-02）

按「默认 `std::fs`、OpenDAL 可选」的模型落地：

- 新增 `Backend` trait（`read` / `read_range` / `stat` / `list` / `write` / `create_dir` / `delete` / `rename` / `capabilities`），`Workspace` 只依赖它。
- `StdFsBackend`：`tokio::fs` 直连宿主目录——真实权限位、流式 range 读、同目录 tmp+rename 原子写、跨设备 rename 返回 `Unsupported` 交给 copy+delete。`Workspace::local` 与 `mount_host` 默认用它。
- `OpenDalBackend`：包任意 `Operator`，保留原有的 `if_not_exists` / `if_match` / 目录 fallback；Memory/S3 等走这里。
- `opendal` 变成可选 feature（默认开启）；`--no-default-features` 只编本地后端。`Workspace::memory`、`memory_operator`、`WorkspaceBuilder::mount(Operator)` 都在 feature 下。
- `VfsMetadata::last_modified` 从 OpenDAL `Timestamp` 改为 `SystemTime`，公共 API 不再泄漏 OpenDAL 类型。
- `Mount`/`Resolved` 持有 `Arc<dyn Backend>`；FUSE/WinFsp、materializer、配额、审计、CAS、命名空间合成全部不变。
- 原生后端列目录跳过非 UTF-8 名字；临时文件 `.tower-agent-tmp-*` 与历史 `.tower-agent-atomic/` 对命名空间隐藏。

验证：

```sh
cargo test -p tower-agent-vfs                                   # 默认（含 opendal）
cargo test -p tower-agent-vfs --no-default-features --test backend
cargo test -p tower-agent-vfs --features mount-unix --test fuse_runtime -- --ignored   # 6 项真实挂载
cargo test -p tower-agent-vfs --features mount-unix --test mount_quota -- --ignored
cargo test --workspace --no-fail-fast
cargo clippy -p tower-agent-vfs --all-targets --features mount-unix
```

结果全部通过；`--no-default-features` 也能编译并运行本地后端测试；FUSE 测试在新后端上仍然通过。

### 遗留

- 本地后端没有 ETag，`if_match` / CAS 只对 OpenDAL 后端生效（进程内仍有路径锁）。
- `mount_with_prefix` 的 prefix 对原生后端意味着「宿主根下的子目录」；两种后端的语义一致，但文档需要说清楚。
- WinFsp 仍只有编译检查。
