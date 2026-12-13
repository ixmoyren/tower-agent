# 沙箱与 VFS 设计对照：bashkit / eryx / tower-agent

对照对象：

- **bashkit**（`../../everruns/bashkit`）：纯 Rust、进程内重实现的 bash + VFS，默认不碰宿主文件系统/网络/进程。
- **eryx**（`../../eryx-org/eryx`）：WASM Component + CPython，定制 `wasi:filesystem`，默认无 FS/网络，能力由宿主显式授予。
- **tower-agent**（本仓库）：面向编码 agent 的工作区 VFS（原生 `std::fs` / OpenDAL 后端），shell/monty/codemode 通过执行根接入。

一句话结论：**bashkit 和 eryx 把 VFS 当作沙箱边界本身；tower-agent 把 VFS 当作工作区抽象，沙箱边界在进程/权限层。** 这决定了两类系统在威胁模型、资源限制和宿主桥接上的根本差异。

## 1. 总览

| 维度 | bashkit | eryx | tower-agent |
|---|---|---|---|
| 定位 | 进程内虚拟 bash 沙箱 | WASM 里的不可信 Python | 编码 agent 的工作区 + 执行器 |
| 隔离边界 | Rust 解释器 + `FileSystem` trait（无宿主 syscall） | WASM 实例 + 定制 WASI filesystem | 宿主进程；VFS 是库，shell 可直连宿主 |
| 默认 FS | `InMemoryFs` | 内存 `VfsStorage`（KV），无宿主目录 | 宿主目录（`StdFsBackend`）/ OpenDAL |
| 默认网络 | 拒绝（HTTP allowlist） | 拒绝（宿主 callback 授予） | 无约束（shell 直接使用宿主网络） |
| 进程创建 | 无 `fork`/`exec`（167 个命令 Rust 重实现） | 无（WASM 内 CPython） | brush 会 spawn 宿主外部命令 |
| 资源限制 | 命令数/循环/函数深度/输出/FS 大小/解析 fuel | memory/fuel/timeout + VFS 条目与字节上限 | wasm memory/epoch timeout；VFS 仅字节配额 |
| 快照 | shell 状态 + VFS（分块 delta / fork） | pickle 状态快照 | materializer 导出目录；无 shell 状态 |
| 多租户 | 每 `Bash` 实例独立 | Sandbox / pool，每实例独立 | 每会话 `Workspace`；跨会话共享锁与配额需显式共享 |
| Windows | 专门处理 `vfs_join`、UNC/device、大小写 | WASI 跨平台 | 部分处理（保留名/大小写）；无 FUSE/WinFsp 投影（已移除） |

## 2. VFS 抽象对照

### 2.1 bashkit：两层 trait + 可组合 FS 栈

- `FsBackend`（原始存储）+ `PosixFs`（POSIX 语义包装）两层，自定义后端只需实现原始存储。
- 实现：`InMemoryFs`（默认）、`OverlayFs`（copy-on-write + whiteout）、`MountableFs`（最长前缀、活挂载）、`NamespaceFs`（静态命名空间，缺失祖先合成）、`ReadOnlyFs`（拒绝一切修改）、`RealFs`（可选，`realfs` feature，只读/读写两种模式）。
- 栈式组合：`FollowFs → MountableFs → ReadOnlyFs → OverlayFs → RootFs → 基座`。
- `RootFs`：只读的系统层（`/etc`、`/proc`、`/dev`、`/bin` stub），让 agent 的探测命令有真实反馈，同时不碰宿主。
- 路径规则：VFS 永远用 `/`，专门的 `vfs_join`；`normalize_path` 在每个后端入口执行；Windows 的盘符/UNC/device 语法在归一化时丢弃。
- POSIX 合同写得很硬：不允许文件/目录同名、类型安全、父目录要求、失败写入/复制/重命名必须保持原状、跨后端 rename 要么回滚要么提前拒绝。
- `RealFs` 的包含性：canonicalize + root 前缀检查；**对不存在的子路径，先 canonicalize 最近的已存在祖先再拼接后缀**；替换写/追加/复制都先写 sibling 临时文件再 rename。

### 2.2 eryx：把 `wasi:filesystem` 换成自己的实现

- `VfsStorage` trait（KV 语义）+ `InMemoryStorage`，通过自定义 WASI filesystem 暴露给 guest；`InMemoryStorage` 有 `MAX_ENTRIES = 65536`、`DEFAULT_MAX_BYTES = 64MiB`、每项 64B 开销和 255B 名字上限。
- `HybridVfsCtx`：在 VFS 下挂真实宿主目录（`RealDir { host_path, guest_path, dir_perms, file_perms }`），权限是**每个 preopen 的 `DirPerms`/`FilePerms`**，默认最小权限。
- `ScrubbingStorage`：写文件时把 secret 占位符替换掉，支持按路径策略（`All` / `None` / `Except` / `Only`）；目录 rename 被拒绝，文件 rename 到受 scrub 路径会重新 scrub。
- 没有“进程内路径拼接”这层：guest 只能通过 WASI 能力访问 preopen 的目录，越界由 WASI 能力模型拒绝。

### 2.3 tower-agent：挂载表 + 后端 + 命名空间合成

- `Backend` trait（`read/read_range/stat/list/write/create_dir/delete/rename/capabilities`），实现有 `StdFsBackend`（`tokio::fs`）与 `OpenDalBackend`（Memory/S3，`opendal` feature）。
- `MountTable` 最长前缀匹配；`Workspace` 负责虚拟路径、只读挂载、配额、审计、CAS、命名空间合成（挂载点与祖先目录合成、shadow、递归进入子挂载）。
- 宿主桥接：`ExecutionRoot::{Direct, Materialized(临时目录)}`；只认宿主路径的执行器（monty、动态 shell）拿 `Direct` 或物化副本，wasmtime/WASI 解释器直接走 `tower-agent-sandbox::wasi`。FUSE/WinFsp 投影已于 2026-11 移除。
- 路径安全：每挂载 `host_root` + `ensure_contained`（canonicalize 最近存在的祖先），根/mount 根保护、rename/copy 自嵌套拒绝。
- 并发：进程级路径锁 + 本地 `flock` + 弱 ETag（`docs/vfs-concurrency.md`）。

对照要点：

- bashkit/eryx 的 VFS 是**能力边界**（guest 没有 VFS 之外的 syscall）；tower-agent 的 VFS 是**语义层**（宿主程序仍可直接 `open("/etc/passwd")`）。
- bashkit 有 `OverlayFs`/`RootFs`/`NamespaceFs` 这类“组合语义”；tower-agent 有 `OpenDAL` 远端后端和一条 `wasi:filesystem` 投影（`tower-agent-sandbox::wasi`），这是两者互补的方向。
- bashkit 的 `RealFs` 与 tower-agent 的 `StdFsBackend` 解决同一个问题（宿主目录安全映射），bashkit 对 Windows/符号链接/失败回滚写得更细。

## 3. 执行与沙箱边界

| 执行器 | bashkit | eryx | tower-agent |
|---|---|---|---|
| shell | 进程内 Rust 解释器 | 无 | brush 进程内解释器，**可 spawn 宿主命令** |
| 文件访问 | VFS trait | WASI VFS | shell 直接宿主 FS（`Direct`）或 bashkit `WorkspaceFs`；monty 经宿主函数；codemode 经 WASI preopen |
| 网络 | allowlist + 宿主 egress | 宿主 callback | shell 直连 |
| 内存/CPU | 解释器内预算 | wasm memory/fuel/timeout | wasm memory/epoch；shell 只有 timeout |

tower-agent 的 shell 已切到 bashkit + `WorkspaceFs`（进程内，文件操作全部走 `Workspace`）；本地“用户本机 shell”形态保留 brush 时 `ExecutionRoot::Direct` 直接拿到宿主目录，绕过 VFS 的只读/配额/审计。FUSE/WinFsp 投影已移除，因此“额外挂载 / 只读 / 配额 / 审计”只能靠 bashkit `WorkspaceFs` 或物化副本（`flush_back` 写回）表达。

monty 是 WASM 组件，但它的 OS 调用由宿主函数 `fs::handle` 直接服务，路径只做词法包含（`root.join(relative).starts_with(root)`），没有 canonicalize/符号链接校验；只读工作区物化后可写（写后丢弃）。

codemode 的 JS `fs.*` 限制在会话根；`exec` 的 coreutils 是 WASM 组件，preopen 带 `DirPerms/FilePerms`；这部分最接近 eryx 的模型。

## 4. 资源限制与配额

| 能力 | bashkit | eryx | tower-agent |
|---|---|---|---|
| 命令数/循环/递归 | 有（ExecutionLimits / SessionLimits） | 由 Python 自身 + wasm fuel/timeout | 无（shell 只有 timeout） |
| 输出/中间字节 | 有（aggregate input/live bytes） | 有（fuel + memory） | shell 输出截断；codemode 单命令 8MiB 管道 |
| 内存 | 解释器内预算 | wasm memory limit | wasm 256MiB 默认；shell 无 |
| FS 大小/条目数 | 有（filesystem size、parser fuel） | `MAX_ENTRIES`、`DEFAULT_MAX_BYTES` | 只有 `WorkspaceQuota { max_write_bytes, max_total_bytes }`，无条目/名字上限 |
| 网络 | 域名 allowlist + 凭据注入 | 宿主 callback | 无 |

## 5. 快照与会话

- bashkit：shell 状态 + VFS 快照（分块二进制 delta、fork、版本/能力规则），适合 checkpoint/resume。
- eryx：pickle 序列化 Python 状态，Sandbox/Session 可 snapshot/restore；VFS 存储可跨执行持久化。
- tower-agent：`materialize`/`flush_back` 导出目录；codemode 有持久会话目录；没有“shell 状态 + VFS”一体化快照。

## 6. 对 tower-agent 的启示（按优先级）

1. **明确威胁模型**：如果 shell 只服务本机用户，当前设计可接受，但要在文档里写清“shell 不是沙箱”；如果要支持不可信租户/subagent 隔离，必须把 shell 换成 WASM/进程内解释器（bashkit 路线），或至少用 namespace/cgroup + 只读 FUSE + 网络策略包裹。
2. **monty 的 FS 收口到 VFS**：不要让 `fs::handle` 直接 `std::fs`；改成走 `Workspace` API（获得挂载、配额、审计、symlink 包含性），或像 eryx 一样在 WASI 层做 VFS。
3. **补 VFS 资源限制**：条目数、单文件名长度、聚合字节；bashkit/eryx 都有，我们只有字节配额。
4. **权限粒度**：目前只有 mount 级只读；可加 per-mount `DirPerms/FilePerms`（eryx 风格）与 `ReadOnlyFs` 式包装（bashkit 风格），并对 secret 做 scrubbing。
5. **路径安全**：把 `canonicalize + nearest ancestor` 升级为 `openat2(RESOLVE_BENEATH)`（Linux）或等价机制，消除 TOCTOU；Windows 侧参考 bashkit 的 `vfs_join`/UNC/device 规则。
6. **快照**：如果要 checkpoint/resume，需要 Workspace 级快照（文件树 + 元数据）而不是只导出目录；可参考 bashkit 的分块 delta。
7. **网络**：shell 直连网络与“沙箱”定位冲突；若要受限，加 domain allowlist/egress 代理（bashkit 的 HTTP transport 思路）。

## 7. 结论

- bashkit 适合**强隔离、可快照、纯内存/虚拟 FS** 的场景；代价是重实现 167 个命令、宿主 FS 只能通过 `RealFs` 显式打开。
- eryx 适合**不可信 Python + WASI 能力模型**；代价是 CPython/WASM 体积、原生扩展的 late-linking 复杂度。
- tower-agent 适合**编码 agent 操作真实工作区**；优势是 OpenDAL 远端后端、WASI VFS 投影、与工具/审计/配额的一体化；短板是 shell/monty 的宿主旁路（`Direct`）与资源限制不足。

三者可以组合：用 tower-agent 的 Workspace 做工作区语义与远端存储，把 shell 类执行器换成 bashkit 式进程内解释器，把 Python/JS 执行器放到 eryx 式 WASI VFS 后面；这需要在 `ExecutionRoot` 之外再加一个“解释器内 VFS 桥”。

**已选方向（2026-11）**：shell 已切到 bashkit + `WorkspaceFs`；wasip2 解释器走 `tower-agent-sandbox::wasi` 的 WASI VFS。FUSE/WinFsp 已完全移除，设计见 [`wasi-vfs-design.md`](./wasi-vfs-design.md)。
