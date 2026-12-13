# Shell 嵌入与 VFS 对接：bashkit vs brush-core

目标：为 `tower-agent-plugin-shell` 选型/改造，回答“shell 如何经过 VFS”这个问题。

> 落地结论（2026-11）：shell 工具已从 brush 切到 **bashkit + `tower-agent-sandbox::WorkspaceFs`**；FUSE/WinFsp 视图已完全移除，服务器 wasip2 解释器路线见 [`wasi-vfs-design.md`](./wasi-vfs-design.md)。
对照对象：`everruns/bashkit`（自研解释器 + VFS trait）与 `brush-core`（本仓库当前使用的 bash 实现）。

## 1. 问题拆成三层

shell 与 VFS 的对接不是一件事，而是三层：

| 层 | 内容 | 能否绕过 VFS |
|---|---|---|
| 路径语义 | `cd`、相对路径、`~`、glob、PATH 查找 | 取决于解释器如何解析路径 |
| 文件操作 | 重定向、内建命令读写、`test -f`、`[[ -e ]]` | 取决于内建命令是否走 FS 抽象 |
| 进程执行 | 外部命令、管道、子 shell | 进程只认宿主路径，必须落到真实目录（或 FUSE/materialize） |

结论：**只要允许“执行外部命令”，VFS 最终必须投影成宿主路径**（FUSE 或 materialize）；如果坚持“解释器内 VFS”，就必须禁止外部命令、把所有文件操作内建化。

## 2. brush-core 的嵌入模型

现状（本仓库 `tower-agent-plugin-shell`）：

- `Shell::builder().working_dir(cwd).fds(...).default_builtins(BuiltinSet::BashMode)`，`cwd` 由宿主执行根注入（`workspace_root`）。
- `brush-core` 负责 bash 语法、展开、重定向、作业控制；`brush-builtins` 只提供 bash 内建（`cd`/`echo`/`printf`/`test`/`read`…）。
- `cat`/`ls`/`grep`/`sed` 等**不是内建**：它们走 PATH，`commands.rs` 用 `std::process::Command`/`tokio::process` 启动宿主进程（`kill_external_commands_on_drop(true)` 就是为这些子进程准备的）。`brush-coreutils-builtins` 也只是“重新 exec 自身二进制”的 bundled 分发，仍是进程。
- 文件访问：`brush-core/src/sys/fs.rs` 是平台真实文件系统（`std::fs`/`tokio::fs`）的薄封装；`openfiles` 只抽象 fd，不抽象路径。没有 `FileSystem` trait。
- 因此 brush 只有两种 VFS 对接方式：
  1. **把 VFS 投影成宿主目录**：FUSE 挂载点或 `materialize` 出来的临时目录，brush 完全不用改；
  2. **fork/patch brush**：把 `sys::fs`、内建命令、重定向、glob、PATH 查找全部改成 FS trait，并处理外部命令的“无宿主路径”问题——工作量接近重写。

补充：brush 支持 `ShellBuilder::builtin(name, Registration)` 注册自定义内建。可以做一个“混合体”：保留 brush 的解释器，把 `cat`/`ls`/`grep` 等注册成走 VFS 的内建，同时把 PATH 清空、禁止外部命令。代价是要自己实现一批 coreutils，且 shell 语义（管道、重定向到 fd、`exec`）仍要逐项验证。

## 3. bashkit 的嵌入模型

- 自研 bash 解释器 + 167 个内建命令，**不 spawn 进程、默认不碰宿主 FS/网络**。
- VFS 是显式的 trait 层：
  - `FsBackend`（原始存储：read/write/append/mkdir/remove/stat/read_dir/exists/rename…）
  - `PosixFs`（在 backend 上补 POSIX 语义）
  - `FileSystem`（更完整的接口：`read_file`/`write_file`/`append_file`/`mkdir`/`remove`/`stat`/`lstat`/`read_dir`/`exists`/`rename`/`copy`/`symlink`/`read_link`/`chmod` + 默认 `usage`/`limits`/`snapshot`）
- 现成实现：`InMemoryFs`、`OverlayFs`（whiteout）、`MountableFs`（活挂载、最长前缀）、`NamespaceFs`（静态命名空间、缺失祖先合成）、`ReadOnlyFs`、`RealFs`（可选，只读/读写）、`RootFs`（只读系统层 `/etc`/`/proc`/`/dev`/`/bin` stub）。
- 资源限制：`ExecutionLimits`（work units、聚合输入字节、live 中间字节、命令数、循环、函数深度、输出）+ `SessionLimits`；另有 parser fuel、FS 大小限制。
- 快照：shell 状态 + VFS（分块 delta / fork）。
- 限制：**没有外部命令**。`cargo`、`git`、`npm`、`python`、`rustc` 这些真实工具链跑不了；要支持只能靠 `RealFs`/容器另开通道。

### 把 tower-agent VFS 接到 bashkit

适配器实现 `FileSystem`（13 个必需方法）即可：

```rust
struct WorkspaceFs { workspace: Workspace }   // 虚拟路径 "/" ↔ 工作区根
#[async_trait]
impl FileSystem for WorkspaceFs {
    async fn read_file(&self, path: &Path) -> Result<Vec<u8>> { workspace.read(&vpath(path)?) }
    async fn write_file(&self, path: &Path, content: &[u8]) -> ... { workspace.write(...) }
    // mkdir/remove/stat/lstat/read_dir/exists/rename/copy/symlink/read_link/chmod
    fn usage(&self) -> FsUsage { /* quota used_bytes */ }
    fn limits(&self) -> FsLimits { /* WorkspaceQuota */ }
    fn backend_kind(&self) -> &'static str { "tower-agent-sandbox" }
}
```

这样挂载表、只读挂载、配额、审计、命名空间合成都会自动生效（因为都走 `Workspace`）。缺口：

- `symlink`/`read_link`/`chmod`/`mkfifo`：当前 VFS 没有对应能力，先返回 `Unsupported`（bashkit 的 `lstat`/`symlink` 调用会失败，需要确认哪些命令依赖）；
- `stat` 的 uid/gid/权限位：`VfsMetadata` 只有 mode，需要补 uid/gid 或固定 1000；
- `FileSystem` 是 async + `Send + Sync`，`Workspace` 满足；
- bashkit 期望 `/` 是根，`/tmp`、`/home`、`/dev` 有默认布局；可以 `RootFs` + `WorkspaceFs` 组合，或把 workspace 挂到 `/work`。

## 4. 对照表

| 维度 | brush-core（当前） | bashkit |
|---|---|---|
| bash 语法/展开 | 完整（brush-parser） | 完整（自研，POSIX 目标） |
| 内建命令 | bash 内建 | 167 个（含 coreutils 语义） |
| 外部命令 | 支持（宿主进程） | 不支持（设计如此） |
| VFS 可插拔 | 否（真实 FS + fd 抽象） | 是（`FileSystem`/`FsBackend`） |
| VFS 对接方式 | FUSE/materialize，或 fork | 实现 trait，直接嵌入 |
| 宿主逃逸 | `cd /`、PATH 外部命令都可逃出 cwd | 无宿主路径，默认无逃逸 |
| 资源限制 | 只有 timeout/输出截断（`ulimit` 内建不算宿主强制） | 命令数/循环/递归/输出/FS 大小/fuel |
| 快照 | 无 | 有（shell + VFS） |
| 真实工具链 | 支持 | 不支持（除非 RealFs/容器另开） |
| 多租户适用 | 需容器/namespace 包裹 | 默认适合 |
| 接入成本 | 低（现状） | 中（VFS 适配器）+ 命令覆盖/语义验证 |
| 维护成本 | 跟随 upstream brush | 跟随 upstream bashkit |

## 5. 对 tower-agent shell 的建议

按“本地可信”与“服务器不可信”分两条路径：

### 5.1 本地/可信（保留 brush）

- 继续用 brush，`cwd` = 执行根；
- **默认构建没有 FUSE**：额外挂载 / 只读 / 配额 / 审计需求要么改用 bashkit + `WorkspaceFs`（进程内，全部走 `Workspace`），要么接受物化副本（`flush_back` 写回）；`Direct` 只适合“单根可写本地工作区”这种零开销场景；
- 明确文档：**shell 不是沙箱**——`cd /` 可离开 cwd，外部命令直接使用宿主 PATH；FUSE 只保证“从 cwd 出发的相对路径”受 VFS 约束；
- 补 shell 侧的硬限制：输出上限（已有截断）、超时（已有）、可选 cgroup/rlimit；
- 若要“shell 只能看到工作区”，必须容器化或换 bashkit。

### 5.2 服务器/不可信（两条路线）

| 路线 | 做法 | 优点 | 代价 |
|---|---|---|---|
| A. bashkit + WorkspaceFs | 实现 `FileSystem` 适配器，`BashBuilder` 用 WorkspaceFs + RootFs | 进程内、无宿主逃逸、资源限制/快照齐全、配额审计自动生效 | 无真实工具链；适配器 + 命令语义验证；symlink/chmod 需补 |
| B. brush + 容器 | 每租户一个容器/namespace，只挂工作区（FUSE 或 volume），网络策略 | 保留完整 bash + cargo/git/python；隔离由 OS 保证 | 容器编排/镜像/启动成本；FUSE 在容器内的权限与性能 |
| C. brush + 自定义内建 | 清空 PATH，注册走 VFS 的 `cat`/`ls`/`grep`… | 进程内、保留 brush 语法 | 要自己实现一批 coreutils；`exec`/管道/重定向语义要逐项验证 |

推荐：**服务器默认 B（容器）用于编码类 agent；A 用于纯数据/运维类不可信脚本；C 只作为过渡**。本地保持 brush。

### 5.3 若选 A，适配器的最小闭环

1. 路径映射：`/` ↔ `Workspace` 根；保留 `/tmp` 映射到临时目录（可写在 workspace 内）；
2. 实现 13 个必需方法，`symlink`/`read_link`/`chmod` 先 `Unsupported`；
3. `limits()` 从 `WorkspaceQuota` 映射（`max_total_bytes`/`max_write_bytes`），`usage()` 用 `used_bytes`；
4. 用 bashkit 的 `BashBuilder` 挂 `WorkspaceFs` 作为基座 + `RootFs`（提供 `/etc`/`/proc`/`/dev`）；
5. 跑 bashkit 的 conformance/oils 子集 + 我们的工具语料（`ls`/`cat`/`grep`/`sed`/`find` 常见用法）对比 brush 输出；
6. 补 VFS 的 symlink/chmod 能力（或明确不支持）。

## 6. 结论

- **brush-core 不是 VFS 可插拔的**：它把路径和文件操作交给真实 OS；要做 VFS，只能投影成宿主目录（FUSE/materialize）或 fork。
- **bashkit 是 VFS-first**：`FileSystem` trait 就是边界，适配器可以把我们的 `Workspace` 直接接进去，代价是失去外部命令。
- 对 tower-agent：本地继续 brush；服务器按“是否需要真实工具链”在容器（B）与 bashkit（A）之间二选一。无论哪条，**“shell 是沙箱”这个假设都必须由隔离层（容器）或解释器（bashkit）保证，FUSE 只提供视图，不提供边界**。
